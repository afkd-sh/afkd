//! The types the checker gives expressions (reference §2.1), and how they relate. [`Type`]
//! is richer than the written type: it also has `afkd.Scope`, which only `with` takes,
//! [`Type::Unknown`] for whatever is already reported, which fits everywhere so it only
//! silences, and [`Type::Never`], `!`, for `fail(…)` and a proc that never returns. Enums,
//! structs are nominal, procs structural, collections covariant since values
//! are copied, and a `T` fits a `T?` but never the reverse.

use std::fmt;
use std::sync::Arc;

use crate::agent::AgentDecl;
use crate::ast::{self, TypeKind};
use crate::diag::Span;
use crate::model::QueuePriority;
use crate::naming::Case;
use crate::package::{leaf, FileId};
use crate::triggers::WEEKDAY_TOKENS;

/// A checked type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// `int`
    Int,
    /// `float`
    Float,
    /// `bool`
    Bool,
    /// `str`
    String,
    /// `duration`
    Duration,
    /// `list[T]`
    List(Box<Self>),
    /// `map[K, V]`: a `K`, a `str` or an enum, to `V`s.
    Map(Box<Self>, Box<Self>),
    /// `result[T, E]` (§5.4): a `T` that `Ok(…)` holds or an `E` that `Err(…)` holds.
    Result(Box<Self>, Box<Self>),
    /// `T?`: a `T` or `nil` (§5.7). Never of an `Optional` or of `Unknown`; build one
    /// with [`Type::optional`].
    Optional(Box<Self>),
    /// An enum (§5.2): a user one, or afkd's or a plugin's set of words.
    Enum(Arc<EnumType>),
    /// A reference to an agent of the kind: `claude.Agent`, `codex.Agent`, a plugin
    /// worker kind's `<leaf>.Agent` or `<leaf>.<Kind>_Agent` (§9.3), and the type of its
    /// reply's value, `str` for one declared without `[T]`.
    Agent(AgentKind, Box<Self>),
    /// `afkd.Jail`
    Sandbox,
    /// `afkd.Queue`
    Queue,
    /// `afkd.Service`
    Service,
    /// `afkd.Daemon`: a daemon a daemon call reaches over its control endpoint, as
    /// `afkd.connect` names it (§14.7). A handle: copies name one daemon.
    Daemon,
    /// `afkd.Run`: what a run slot's first parameter holds (§14.7).
    Run,
    /// `afkd.Outcome`: how a run ended, for a post-run hook (§13.8).
    Outcome,
    /// `webhook.Request`: what a webhook's `on_run` receives (§13.6).
    WebhookRequest,
    /// `time.Time`: one reading of the clock (§14.8).
    Time,
    /// `net.Http_Response`: what an http call got back (§14.17).
    HttpResponse,
    /// `fs.Stat`: what `fs.stat` read of one entry (§14.3).
    FsStat,
    /// A plugin's handle type, such as `kanban.Card`: opaque, its fields `id`, `key` and
    /// the manifest's.
    Handle {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The type's name: `Card`.
        name: String,
    },
    /// A struct a provider plugin declares (§16.3), such as `tracker.Workspace`: built with a
    /// literal whose left-out fields take the manifest's defaults, its fields read and
    /// compared as a declared struct's.
    PluginStruct {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The type's name: `Workspace`.
        name: String,
    },
    /// A struct (§5.8), declared as `name :: struct { … }` in package `pkg`.
    Struct {
        /// The declaring package.
        pkg: String,
        /// The struct's name: `Repo`.
        name: String,
        /// For a local one (§4.4), its file and the start of its name, so two of one
        /// name are two types.
        local: Option<(FileId, usize)>,
        /// The types of its type parameters, by their place, `Box[int]`'s `int`; none for
        /// a struct that takes none.
        args: Vec<Self>,
    },
    /// A package's error type (§5.4): what the `Err` of a fallible call holds, and an
    /// outcome's `error`, an optional that is `nil` when the run worked.
    Error(ErrorOf),
    /// `afkd.Process_Result`: what `sh`, `exec`, `git.fetch` and a `$` value give in their
    /// `Ok` when the program exited 0 (§5.4).
    ProcessResult,
    /// What a call of an agent of a plugin's worker kind that declares reply fields gives
    /// when it worked (§9.3): `<leaf>.Reply` or `<leaf>.<Kind>_Reply`, holding the
    /// plugin's answer as its `value` and the fields the manifest declares.
    Reply(AgentKind),
    /// A conversation with an agent of the kind (§9.5): `claude.Session`,
    /// `codex.Session`, and the type of its replies' values. A handle: copies name one
    /// conversation.
    Session(AgentKind, Box<Self>),
    /// `afkd.Scope`: what a withable returns, for `with` only (§15).
    Scope,
    /// `proc(name: T, …) -> R` (§8.1): what a named proc is as a value.
    Proc(Arc<ProcSig>),
    /// A proc's type parameter, `T` in `first[T] :: proc(…)` (§8.7): inside the proc, a type
    /// it knows nothing of, which fits only itself.
    Var(Arc<TypeVar>),
    /// `!`: what `fail(…)` and a call of a proc declared `-> !` give (§7.10, §8.1); fits
    /// every type, and joins to the other side. Written only after a proc's `->`.
    Never,
    /// `nil`: the value of a result that gives nothing, `result[nil, fs.Error]` (§5.4), whose
    /// one value is `nil`. Written only as a result's value type.
    Nil,
    /// `_`: the value type of a result a proc's parameter takes whatever its value, `res:
    /// result[_, fs.Error]` (§5.4). Every type fits it, and it fits only itself, so the
    /// value is never read. Written only as a result's value type in a parameter's type.
    Discard,
    /// Already reported, or not typeable here; fits everything.
    Unknown,
}

impl Type {
    /// The checked type of a written one, `named` giving a named type's from its name and
    /// the types written in brackets after it, none for a bare name.
    pub fn from_ast(ty: &ast::Type, named: &dyn Fn(&ast::QName, Vec<Self>) -> Self) -> Self {
        match &ty.kind {
            TypeKind::Int => Self::Int,
            TypeKind::Float => Self::Float,
            TypeKind::Bool => Self::Bool,
            TypeKind::String => Self::String,
            TypeKind::Duration => Self::Duration,
            TypeKind::List(item) => Self::List(Box::new(Self::from_ast(item, named))),
            TypeKind::Map(key, value) => Self::Map(
                Box::new(Self::from_ast(key, named)),
                Box::new(Self::from_ast(value, named)),
            ),
            TypeKind::Result(value, error) => Self::Result(
                Box::new(Self::from_ast(value, named)),
                Box::new(Self::from_ast(error, named)),
            ),
            TypeKind::Optional(inner) => Self::optional(Self::from_ast(inner, named)),
            TypeKind::Named(name) => named(name, Vec::new()),
            TypeKind::Applied { name, args } => {
                let args = args.iter().map(|arg| Self::from_ast(arg, named)).collect();
                named(name, args)
            }
            TypeKind::Proc(sig) => Self::Proc(Arc::new(ProcSig {
                params: sig
                    .params
                    .iter()
                    .map(|param| ProcParam {
                        name: param.name.name.clone(),
                        ty: param
                            .ty
                            .as_ref()
                            .map_or(Self::Unknown, |ty| Self::from_ast(ty, named)),
                        mutable: param.mutable.is_some(),
                        named_only: param.named_only.is_some(),
                        optional: param.default.is_some(),
                    })
                    .collect(),
                rets: sig
                    .rets
                    .iter()
                    .map(|ty| Self::from_ast(ty, named))
                    .collect(),
            })),
            TypeKind::Never => Self::Never,
            TypeKind::Nil => Self::Nil,
            TypeKind::Discard => Self::Discard,
            TypeKind::Error => Self::Unknown,
        }
    }

    /// An agent of `kind` whose reply is text: what `claude.Agent` names.
    #[must_use]
    pub fn agent(kind: AgentKind) -> Self {
        Self::Agent(kind, Box::new(Self::String))
    }

    /// The reply of an agent of plugin worker kind `kind`: what `<leaf>.Reply` names.
    #[must_use]
    pub fn reply(kind: AgentKind) -> Self {
        Self::Reply(kind)
    }

    /// A conversation with an agent of `kind` whose reply is text: what `claude.Session`
    /// names.
    #[must_use]
    pub fn session(kind: AgentKind) -> Self {
        Self::Session(kind, Box::new(Self::String))
    }

    /// The enum of the `effort` words declared agent kind `decl` takes (§9.2): what
    /// `claude.Effort` names. Its members are the declaration's `effort` words, as its
    /// schema's are, so the two cannot drift; `None` for a kind with no `effort` setting of
    /// words.
    #[must_use]
    pub fn effort(decl: &AgentDecl) -> Option<Self> {
        let members = decl.words_of(EFFORT)?;
        let kind = &decl.kind;
        Some(Self::Enum(Arc::new(EnumType {
            name: Some((kind.to_owned(), format!("{kind}.{EFFORT_TYPE}"))),
            local: None,
            members: members.iter().map(ToString::to_string).collect(),
            carries: false,
        })))
    }

    /// The day of the week, `std:time`'s enum (§14.8): what `time.Weekday` names,
    /// `time.weekday` returns and `daily`'s and `hourly`'s `day` takes.
    #[must_use]
    pub fn weekday() -> Self {
        Self::Enum(Arc::new(EnumType::weekday()))
    }

    /// A level on a lane, afkd's enum (§9.2): what `afkd.Priority` names and a queue place's
    /// `priority=` takes.
    #[must_use]
    pub fn priority() -> Self {
        Self::Enum(Arc::new(EnumType::priority()))
    }

    /// `T?`: `ty` or `nil`. An optional or `Unknown` is returned as it is.
    #[must_use]
    pub fn optional(ty: Self) -> Self {
        match ty {
            Self::Optional(_) | Self::Never | Self::Unknown => ty,
            ty => Self::Optional(Box::new(ty)),
        }
    }

    /// The type a check or `??` leaves of this one: an optional's `T`, else itself.
    #[must_use]
    pub fn non_nil(&self) -> &Self {
        match self {
            Self::Optional(inner) => inner,
            ty => ty,
        }
    }

    /// Whether this is a `T?`.
    #[must_use]
    pub fn is_optional(&self) -> bool {
        matches!(self, Self::Optional(_))
    }

    /// What a call that runs a program returns (§5.4): `result[afkd.Process_Result,
    /// afkd.Process_Error]`.
    #[must_use]
    pub fn process() -> Self {
        Self::Result(
            Box::new(Self::ProcessResult),
            Box::new(Self::Error(ErrorOf::Process)),
        )
    }

    /// Runtime type `afkd.<name>`, if it is one.
    #[must_use]
    pub fn afkd(name: &str) -> Option<Self> {
        Some(match name {
            "Run" => Self::Run,
            "Outcome" => Self::Outcome,
            "Scope" => Self::Scope,
            "Service" => Self::Service,
            "Jail" => Self::Sandbox,
            "Queue" => Self::Queue,
            "Priority" => Self::priority(),
            "Daemon" => Self::Daemon,
            "Process_Result" => Self::ProcessResult,
            "Process_Error" => Self::Error(ErrorOf::Process),
            "Error" => Self::Error(ErrorOf::Std("afkd")),
            "Daemon_Error" => Self::Error(ErrorOf::Daemon),
            _ => return None,
        })
    }

    /// Whether a value of this type may stand where `expected` is wanted.
    #[must_use]
    pub fn fits(&self, expected: &Self) -> bool {
        match (self, expected) {
            // `_` takes every type; as the actual type it fits only itself, below.
            (Self::Unknown | Self::Never, _) | (_, Self::Unknown | Self::Discard) => true,
            (Self::List(actual), Self::List(expected))
            | (Self::Optional(actual), Self::Optional(expected)) => actual.fits(expected),
            (Self::Map(key, value), Self::Map(want_key, want_value)) => {
                key.fits(want_key) && value.fits(want_value)
            }
            (Self::Result(value, error), Self::Result(want_value, want_error)) => {
                value.fits(want_value) && error.fits(want_error)
            }
            (Self::Optional(_), _) => false,
            (actual, Self::Optional(expected)) => actual.fits(expected),
            (Self::Proc(actual), Self::Proc(expected)) => actual.fits(expected),
            // One struct's types are matched exactly, each fitting the other, as a proc
            // type's are: a field of a proc type would take what it must not (§5.8).
            (Self::Struct { args: actual, .. }, Self::Struct { args: wanted, .. }) => {
                self.same_struct(expected)
                    && actual.len() == wanted.len()
                    && actual.iter().zip(wanted).all(|(a, w)| same_type(a, w))
            }
            (Self::Agent(a, actual), Self::Agent(b, expected))
            | (Self::Session(a, actual), Self::Session(b, expected)) => {
                a == b && actual.fits(expected)
            }
            (actual, expected) => actual == expected,
        }
    }

    /// The one type both `self` and `other` fit, for the items of a list or map and
    /// the two sides of a comparison; `None` when they have none.
    #[must_use]
    pub fn join(&self, other: &Self) -> Option<Self> {
        Some(match (self, other) {
            #[expect(
                clippy::match_same_arms,
                reason = "`Never` is matched first, so it joined with `Unknown` is `Unknown`"
            )]
            (Self::Never, other) | (other, Self::Never) => other.clone(),
            (Self::Unknown, other) | (other, Self::Unknown) => other.clone(),
            (a, b) if a == b => a.clone(),
            (Self::List(a), Self::List(b)) => Self::List(Box::new(a.join(b)?)),
            (Self::Map(k, a), Self::Map(j, b)) => {
                Self::Map(Box::new(k.join(j)?), Box::new(a.join(b)?))
            }
            (Self::Result(a, e), Self::Result(b, f)) => {
                Self::Result(Box::new(a.join(b)?), Box::new(e.join(f)?))
            }
            (Self::Proc(a), Self::Proc(b)) => Self::Proc(Arc::new(a.join(b)?)),
            (
                Self::Struct {
                    pkg,
                    name,
                    local,
                    args: a,
                },
                Self::Struct { args: b, .. },
            ) if self.same_struct(other)
                && a.len() == b.len()
                && a.iter().zip(b).all(|(a, b)| same_type(a, b)) =>
            {
                Self::Struct {
                    pkg: pkg.clone(),
                    name: name.clone(),
                    local: *local,
                    args: a
                        .iter()
                        .zip(b)
                        .map(|(a, b)| a.join(b))
                        .collect::<Option<_>>()?,
                }
            }
            (Self::Agent(k, a), Self::Agent(j, b)) if k == j => {
                Self::Agent(k.clone(), Box::new(a.join(b)?))
            }
            (Self::Session(k, a), Self::Session(j, b)) if k == j => {
                Self::Session(k.clone(), Box::new(a.join(b)?))
            }
            (Self::Optional(_), _) | (_, Self::Optional(_)) => {
                Self::optional(self.non_nil().join(other.non_nil())?)
            }
            _ => return None,
        })
    }

    /// Whether `==` and `!=` take two values of this type (§6.3). A struct's fields
    /// decide for it, which the checker judges.
    #[must_use]
    pub fn comparable(&self) -> bool {
        match self {
            Self::Error(_)
            | Self::Result(..)
            | Self::ProcessResult
            | Self::Reply(..)
            | Self::Scope
            | Self::Run
            | Self::Outcome
            | Self::WebhookRequest
            | Self::HttpResponse
            | Self::FsStat
            | Self::Proc(_)
            | Self::Var(_) => false,
            Self::List(item) | Self::Optional(item) => item.comparable(),
            Self::Map(key, value) => key.comparable() && value.comparable(),
            _ => true,
        }
    }

    /// Whether `<`, `<=`, `>` and `>=` order values of this type (§6.3).
    #[must_use]
    pub fn ordered(&self) -> bool {
        matches!(
            self,
            Self::Int
                | Self::Float
                | Self::Duration
                | Self::String
                | Self::Time
                | Self::Never
                | Self::Unknown
        )
    }

    /// Whether `#{…}` takes a value of this type (§1.8): only a `str`, and `!` and an unknown
    /// type, which stand for any.
    #[must_use]
    pub fn interpolates(&self) -> bool {
        matches!(self, Self::String | Self::Never | Self::Unknown)
    }

    /// The call that writes a value of this type as a `str`, with `shown` as its argument:
    /// `int.to_str(n)`, `float.to_str(…)`, `bool.to_str(…)`, `duration.to_str(…)`,
    /// `time.to_str(…)`, or `str.from_enum(…)` for an enum none of whose members carries a
    /// value (§14). `None` for every other type, which no proc turns into text.
    #[must_use]
    pub fn str_conversion(&self, shown: &str) -> Option<String> {
        let call = match self {
            Self::Int => "int.to_str",
            Self::Float => "float.to_str",
            Self::Bool => "bool.to_str",
            Self::Duration => "duration.to_str",
            Self::Time => "time.to_str",
            Self::Enum(e) if !e.carries => "str.from_enum",
            _ => return None,
        };
        Some(format!("{call}({shown})"))
    }

    /// Whether this and `other` are one struct (§5.8), whatever their types: the same
    /// declaration, of the same package or the same local one.
    #[must_use]
    pub fn same_struct(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Struct {
                    pkg, name, local, ..
                },
                Self::Struct {
                    pkg: other_pkg,
                    name: other_name,
                    local: other_local,
                    ..
                },
            ) => pkg == other_pkg && name == other_name && local == other_local,
            _ => false,
        }
    }

    /// Whether this is a string.
    #[must_use]
    pub fn is_string(&self) -> bool {
        matches!(self, Self::String)
    }

    /// Whether this type nests deeper than `levels`, a list being one level more than its
    /// item and a map one more than its value, its key a leaf, an optional as deep as its
    /// `T`, and any other type one level: the rule a constant's value nests by (§4.1). Looks
    /// at most `levels + 1` lists or maps deep, however deep the type is.
    pub(crate) fn nests_deeper_than(&self, levels: usize) -> bool {
        match self {
            Self::List(item) | Self::Map(_, item) => match levels.checked_sub(1) {
                Some(inner) => item.nests_deeper_than(inner),
                None => true,
            },
            Self::Optional(inner) => inner.nests_deeper_than(levels),
            _ => levels == 0,
        }
    }

    /// Whether an `Unknown` is inside this type's lists, maps and optionals: part of it
    /// was reported already, or is not typeable here.
    pub(crate) fn holds_unknown(&self) -> bool {
        match self {
            Self::List(item) | Self::Optional(item) => item.holds_unknown(),
            Self::Map(key, value) => key.holds_unknown() || value.holds_unknown(),
            ty => *ty == Self::Unknown,
        }
    }

    /// This type with each type parameter of the proc `owner` (§8.7) that `types` gives, by
    /// its place, replaced by that type; one it leaves `None` stays as it is.
    #[must_use]
    pub(crate) fn subst(&self, owner: (FileId, usize), types: &[Option<Self>]) -> Self {
        let sub = |ty: &Self| ty.subst(owner, types);
        match self {
            Self::Var(var) if var.owner == owner => types
                .get(var.index)
                .and_then(Option::as_ref)
                .map_or_else(|| self.clone(), Clone::clone),
            Self::List(item) => Self::List(Box::new(sub(item))),
            Self::Map(key, value) => Self::Map(Box::new(sub(key)), Box::new(sub(value))),
            Self::Result(value, error) => Self::Result(Box::new(sub(value)), Box::new(sub(error))),
            Self::Optional(inner) => Self::optional(sub(inner)),
            Self::Agent(kind, reply) => Self::Agent(kind.clone(), Box::new(sub(reply))),
            Self::Session(kind, reply) => Self::Session(kind.clone(), Box::new(sub(reply))),
            Self::Struct {
                pkg,
                name,
                local,
                args,
            } => Self::Struct {
                pkg: pkg.clone(),
                name: name.clone(),
                local: *local,
                args: args.iter().map(sub).collect(),
            },
            Self::Proc(sig) => Self::Proc(Arc::new(ProcSig {
                params: sig
                    .params
                    .iter()
                    .map(|param| ProcParam {
                        ty: sub(&param.ty),
                        ..param.clone()
                    })
                    .collect(),
                rets: sig.rets.iter().map(sub).collect(),
            })),
            ty => ty.clone(),
        }
    }

    /// Whether a type parameter of the proc `owner` (§8.7) is in this type.
    #[must_use]
    pub(crate) fn has_vars_of(&self, owner: (FileId, usize)) -> bool {
        self.any_part(&|ty| matches!(ty, Self::Var(var) if var.owner == owner))
    }

    /// Whether the type parameter at place `index` of the proc `owner` (§8.7) is in this
    /// type.
    #[must_use]
    pub(crate) fn has_var_of(&self, owner: (FileId, usize), index: usize) -> bool {
        self.any_part(
            &|ty| matches!(ty, Self::Var(var) if var.owner == owner && var.index == index),
        )
    }

    /// The proc that declares the first type parameter (§8.7) in this type, by its file and the
    /// start of its name; `None` for a type that holds none.
    #[must_use]
    pub(crate) fn var_owner(&self) -> Option<(FileId, usize)> {
        let owner = std::cell::Cell::new(None);
        self.any_part(&|ty| match ty {
            Self::Var(var) => {
                owner.set(Some(var.owner));
                true
            }
            _ => false,
        });
        owner.get()
    }

    /// Whether this type nests deeper than `levels`, each list, map, optional, result, proc
    /// type and agent or session reply being one level more than the deepest type it holds,
    /// and any other type one level: the bound a proc's type parameters are built for (§8.7).
    /// Looks at most `levels + 1` levels deep, however deep the type is.
    #[must_use]
    pub(crate) fn holds_deeper_than(&self, levels: usize) -> bool {
        let Some(inner) = levels.checked_sub(1) else {
            return true;
        };
        match self {
            Self::List(item) | Self::Optional(item) => item.holds_deeper_than(inner),
            Self::Agent(_, reply) | Self::Session(_, reply) => reply.holds_deeper_than(inner),
            Self::Map(one, other) | Self::Result(one, other) => {
                one.holds_deeper_than(inner) || other.holds_deeper_than(inner)
            }
            Self::Struct { args, .. } => args.iter().any(|arg| arg.holds_deeper_than(inner)),
            Self::Proc(sig) => {
                sig.params
                    .iter()
                    .any(|param| param.ty.holds_deeper_than(inner))
                    || sig.rets.iter().any(|ret| ret.holds_deeper_than(inner))
            }
            _ => false,
        }
    }

    /// Whether this type is made of more than `parts` types, itself and each type its lists,
    /// maps, optionals, results, proc types and agent or session replies hold counted once:
    /// the bound a proc's type parameters are built for beside their depth (§8.7). Looks at
    /// no more than `parts + 1` of them, however big the type is.
    #[must_use]
    pub(crate) fn holds_more_than(&self, parts: usize) -> bool {
        let mut left = parts;
        self.counts_past(&mut left)
    }

    /// Takes one from `left` for this type and each it holds, as
    /// [`holds_more_than`](Self::holds_more_than) counts them, and whether it ran out first.
    fn counts_past(&self, left: &mut usize) -> bool {
        let Some(rest) = left.checked_sub(1) else {
            return true;
        };
        *left = rest;
        match self {
            Self::List(item) | Self::Optional(item) => item.counts_past(left),
            Self::Agent(_, reply) | Self::Session(_, reply) => reply.counts_past(left),
            Self::Map(one, other) | Self::Result(one, other) => {
                one.counts_past(left) || other.counts_past(left)
            }
            Self::Struct { args, .. } => args.iter().any(|arg| arg.counts_past(left)),
            Self::Proc(sig) => {
                sig.params.iter().any(|param| param.ty.counts_past(left))
                    || sig.rets.iter().any(|ret| ret.counts_past(left))
            }
            _ => false,
        }
    }

    /// Whether an `Unknown` is anywhere in this type, a proc type's parameters and returns
    /// included: part of it was reported already.
    #[must_use]
    pub(crate) fn names_unknown(&self) -> bool {
        self.any_part(&|ty| *ty == Self::Unknown)
    }

    /// Whether this type, or one in its lists, maps, optionals, results, replies or proc
    /// types, is one `which` holds for.
    fn any_part(&self, which: &dyn Fn(&Self) -> bool) -> bool {
        which(self)
            || match self {
                Self::List(item) | Self::Optional(item) => item.any_part(which),
                Self::Agent(_, reply) | Self::Session(_, reply) => reply.any_part(which),
                Self::Map(one, other) | Self::Result(one, other) => {
                    one.any_part(which) || other.any_part(which)
                }
                Self::Struct { args, .. } => args.iter().any(|arg| arg.any_part(which)),
                Self::Proc(sig) => {
                    sig.params.iter().any(|param| param.ty.any_part(which))
                        || sig.rets.iter().any(|ret| ret.any_part(which))
                }
                _ => false,
            }
    }

    /// Whether `?` after this type needs it in parentheses: a proc type that returns
    /// something, whose `?` would bind to that last type.
    fn parenthesized(&self) -> bool {
        matches!(self, Self::Proc(sig) if !sig.rets.is_empty())
    }

    /// This type with the types `args` written in brackets after it: a struct that takes
    /// type parameters with them as its types, when they are as many as it takes (§5.8), or a
    /// declared kind's agent or session type with its reply's value of the one type, as
    /// `claude.Agent[T]` writes it (§9.3). A struct given another count keeps the `Unknown`s it
    /// is named with, and any other type is `Unknown`, whose brackets the checker reports.
    #[must_use]
    pub(crate) fn applied(self, args: Vec<Self>) -> Self {
        match (self, args.as_slice()) {
            (
                Self::Struct {
                    pkg,
                    name,
                    local,
                    args: params,
                },
                _,
            ) if !params.is_empty() => Self::Struct {
                pkg,
                name,
                local,
                args: if args.len() == params.len() {
                    args
                } else {
                    params
                },
            },
            (Self::Agent(kind @ AgentKind::Declared(_), _), [reply]) => {
                Self::Agent(kind, Box::new(reply.clone()))
            }
            (Self::Session(kind @ AgentKind::Declared(_), _), [reply]) => {
                Self::Session(kind, Box::new(reply.clone()))
            }
            _ => Self::Unknown,
        }
    }
}

/// Reads the types of the type parameters of the proc `owner` (§8.7) off `actual`, a type
/// that stands where `pattern`, written with them, is wanted: each parameter not yet read,
/// at its place in `types`, takes the part of `actual` that stands where it stands. The
/// two are walked alike through lists, maps, optionals, results, proc types and replies; a
/// `T` that is not optional reads a `T?`'s `T`. Where they differ, nothing is read: whether
/// `actual` fits is for the caller to judge, and an `Unknown`, `!` or `nil` reads nothing.
pub(crate) fn unify(
    pattern: &Type,
    actual: &Type,
    owner: (FileId, usize),
    types: &mut [Option<Type>],
) {
    match (pattern, actual) {
        (_, Type::Unknown | Type::Never) => {}
        (Type::Var(var), actual) if var.owner == owner => {
            if let Some(slot @ None) = types.get_mut(var.index) {
                if *actual != Type::Nil {
                    *slot = Some(actual.clone());
                }
            }
        }
        (Type::List(pattern), Type::List(actual))
        | (Type::Optional(pattern), Type::Optional(actual)) => unify(pattern, actual, owner, types),
        (Type::Optional(pattern), actual) => unify(pattern, actual, owner, types),
        (Type::Map(key, value), Type::Map(got_key, got)) => {
            unify(key, got_key, owner, types);
            unify(value, got, owner, types);
        }
        (Type::Result(value, error), Type::Result(got, failed)) => {
            unify(value, got, owner, types);
            unify(error, failed, owner, types);
        }
        (Type::Agent(kind, pattern), Type::Agent(other, actual))
        | (Type::Session(kind, pattern), Type::Session(other, actual))
            if kind == other =>
        {
            unify(pattern, actual, owner, types);
        }
        (Type::Struct { args: wanted, .. }, Type::Struct { args: given, .. })
            if pattern.same_struct(actual) =>
        {
            for (want, got) in wanted.iter().zip(given) {
                unify(want, got, owner, types);
            }
        }
        (Type::Proc(pattern), Type::Proc(actual)) => {
            let wanted = pattern.params.iter().filter(|p| !p.named_only);
            let given = actual.params.iter().filter(|p| !p.named_only);
            for (want, got) in wanted.zip(given) {
                unify(&want.ty, &got.ty, owner, types);
            }
            for want in pattern.params.iter().filter(|p| p.named_only) {
                if let Some(got) = actual
                    .params
                    .iter()
                    .find(|p| p.named_only && p.name == want.name)
                {
                    unify(&want.ty, &got.ty, owner, types);
                }
            }
            for (want, got) in pattern.rets.iter().zip(&actual.rets) {
                unify(want, got, owner, types);
            }
        }
        _ => {}
    }
}

/// The type parameters proc `decl`, declared in `file`, takes (§8.7), in order.
pub(crate) fn type_vars(file: FileId, decl: &ast::Decl) -> Vec<Arc<TypeVar>> {
    decl.type_params()
        .iter()
        .enumerate()
        .map(|(index, param)| {
            Arc::new(TypeVar {
                name: param.name.clone(),
                owner: (file, decl.name.span.start),
                index,
                proc: decl.name.name.clone(),
            })
        })
        .collect()
}

/// A proc's type parameter (§8.7): `T` in `first[T] :: proc(…)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeVar {
    /// Its name, as the proc declares it: `T`.
    pub name: String,
    /// The proc that declares it: its file and the start of its name.
    pub owner: (FileId, usize),
    /// Its place among the proc's type parameters.
    pub index: usize,
    /// The name of the proc or struct that declares it, which a hint names it by.
    pub proc: String,
}

/// The hint on a value that does not interpolate: only a `str` does (§1.8, see
/// [`Type::interpolates`]). The checker and the settings check of a settings file share it,
/// and a settings file holds no calls, so it names no proc.
pub(crate) const INTERPOLATES_HINT: &str = "#{…} takes a str";

/// A proc type's signature (§2.7, §8.1): its parameters and its return types. Two are equal
/// when their positional parameters' types are, in order, their named-only parameters' names
/// and types are, in any order, the same parameters may be left out, and their returns are
/// equal. A positional parameter's name never counts.
#[derive(Debug, Clone)]
pub struct ProcSig {
    /// The parameters, the positional ones first, as the type writes them or the proc
    /// declares them.
    pub params: Vec<ProcParam>,
    /// The return types: empty returns nothing; several for a multi-value return.
    pub rets: Vec<Type>,
}

/// A parameter of a [`ProcSig`]: `name: T`, `~name: T`, either with `= _`, or `mut name: T`.
#[derive(Debug, Clone)]
pub struct ProcParam {
    /// Its name, as the type writes it or the proc declares it.
    pub name: String,
    /// Its type.
    pub ty: Type,
    /// Written with `mut`: the caller's variable, passed with `mut`, which is part of the
    /// type.
    pub mutable: bool,
    /// Written with `~`: passed only by name, which is part of the type.
    pub named_only: bool,
    /// Written `= _`: a call may leave it out, and the proc a value holds fills it with its
    /// own default.
    pub optional: bool,
}

impl ProcSig {
    /// Whether this and `other` are one proc type: their parameters stand for each other's
    /// and may be left out alike, each type fitting the other's both ways, so there is no
    /// variance and an `Unknown` part, already reported, adds no mismatch.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.pairs(other, same_type)
            .is_some_and(|pairs| pairs.iter().all(|(a, b)| a.optional == b.optional))
    }

    /// Whether a value of this type may stand where a value of type `expected` is wanted:
    /// one type but for what may be left out, which this type leaves out wherever
    /// `expected` does. A call through `expected` passes every argument it does not mark, so
    /// this type may mark more.
    #[must_use]
    pub fn fits(&self, expected: &Self) -> bool {
        expected.pairs(self, same_type).is_some_and(|pairs| {
            pairs
                .iter()
                .all(|(want, found)| !want.optional || found.optional)
        })
    }

    /// The first parameter, in `expected`'s order, that `expected` marks `= _` and this
    /// type does not, with this type's that stands for it, when the two are otherwise one
    /// type.
    #[must_use]
    pub fn unmet<'s>(&'s self, expected: &'s Self) -> Option<(&'s ProcParam, &'s ProcParam)> {
        expected
            .pairs(self, same_type)?
            .into_iter()
            .find(|(want, found)| want.optional && !found.optional)
            .map(|(want, found)| (found, want))
    }

    /// The one type this and `other` both fit, for the items of a list or map: what both
    /// leave out may be left out. `None` when they are not one type but for that.
    #[must_use]
    pub fn join(&self, other: &Self) -> Option<Self> {
        let pairs = self.pairs(other, same_type)?;
        Some(Self {
            params: pairs
                .into_iter()
                .map(|(a, b)| ProcParam {
                    optional: a.optional && b.optional,
                    ..a.clone()
                })
                .collect(),
            rets: self.rets.clone(),
        })
    }

    /// Each of this type's parameters with the one of `other` that stands for it, the
    /// positional ones in order and the named-only ones by name, when each pair's types and
    /// the returns are `same`. `None` when they are not.
    fn pairs<'s>(
        &'s self,
        other: &'s Self,
        same: impl Fn(&Type, &Type) -> bool,
    ) -> Option<Vec<(&'s ProcParam, &'s ProcParam)>> {
        let positional = |sig: &'s Self| sig.params.iter().filter(|p| !p.named_only);
        let named = |sig: &'s Self| sig.params.iter().filter(|p| p.named_only);
        if positional(self).count() != positional(other).count()
            || named(self).count() != named(other).count()
            || self.rets.len() != other.rets.len()
            || !self.rets.iter().zip(&other.rets).all(|(a, b)| same(a, b))
        {
            return None;
        }
        let mut pairs: Vec<_> = positional(self).zip(positional(other)).collect();
        for param in named(self) {
            pairs.push((param, named(other).find(|p| p.name == param.name)?));
        }
        let covered = named(other).all(|p| named(self).any(|q| q.name == p.name));
        let marked = pairs.iter().all(|(a, b)| a.mutable == b.mutable);
        (covered && marked && pairs.iter().all(|(a, b)| same(&a.ty, &b.ty))).then_some(pairs)
    }
}

/// Whether `a` and `b` each fit the other: one type, an `Unknown` part, already reported,
/// matching anything. Walked once, so a type nested many levels deep costs as many steps,
/// where asking [`Type::fits`] both ways at every level would cost twice as many at each.
pub(crate) fn same_type(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::Unknown, _) | (_, Type::Unknown) => true,
        (Type::List(a), Type::List(b)) | (Type::Optional(a), Type::Optional(b)) => same_type(a, b),
        (Type::Map(key, value), Type::Map(other_key, other_value)) => {
            same_type(key, other_key) && same_type(value, other_value)
        }
        (Type::Result(value, error), Type::Result(other_value, other_error)) => {
            same_type(value, other_value) && same_type(error, other_error)
        }
        (Type::Proc(a), Type::Proc(b)) => a.same(b),
        (Type::Agent(kind, reply), Type::Agent(other, other_reply))
        | (Type::Session(kind, reply), Type::Session(other, other_reply)) => {
            kind == other && same_type(reply, other_reply)
        }
        (Type::Struct { args, .. }, Type::Struct { args: other, .. }) => {
            a.same_struct(b)
                && args.len() == other.len()
                && args.iter().zip(other).all(|(a, b)| same_type(a, b))
        }
        (a, b) => a == b,
    }
}

impl PartialEq for ProcSig {
    fn eq(&self, other: &Self) -> bool {
        self.pairs(other, |a, b| a == b)
            .is_some_and(|pairs| pairs.iter().all(|(a, b)| a.optional == b.optional))
    }
}

impl Eq for ProcSig {}

/// `proc(dir: str) -> bool`, `proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool`,
/// `proc(a: int) -> int, str`, as the type is written.
impl fmt::Display for ProcSig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let params: Vec<String> = self.params.iter().map(ProcParam::to_string).collect();
        write!(f, "proc({})", params.join(", "))?;
        if self.rets.is_empty() {
            return Ok(());
        }
        let rets: Vec<String> = self.rets.iter().map(Type::to_string).collect();
        write!(f, " -> {}", rets.join(", "))
    }
}

/// `name: T`, `mut name: T`, `~name: T = _`, as a proc type writes the parameter.
impl fmt::Display for ProcParam {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.mutable {
            f.write_str("mut ")?;
        }
        if self.named_only {
            f.write_str("~")?;
        }
        write!(f, "{}: {}", self.name, self.ty)?;
        if self.optional {
            f.write_str(" = _")?;
        }
        Ok(())
    }
}

/// The kind an agent or reply type names (§9.2, §9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentKind {
    /// A kind the load declares, of the ai collection: `claude`, `codex`.
    Declared(&'static AgentDecl),
    /// A worker kind of a provider plugin.
    Plugin {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The kind's name in the manifest: `fast`.
        kind: String,
        /// Whether it is the plugin's main kind, written as the bare leaf.
        main: bool,
    },
}

impl AgentKind {
    /// The kind's type `suffix` (`Agent`, a plugin kind's `Reply` or a declared kind's
    /// `Session`) as a file writes it under the package's own name: `claude.Agent`,
    /// `acme.Reply`, `acme.Fast_Reply`.
    #[must_use]
    pub fn type_name(&self, suffix: &str) -> String {
        match self {
            Self::Declared(decl) => format!("{}.{suffix}", decl.kind),
            Self::Plugin {
                install,
                kind,
                main,
            } => format!("{}.{}", leaf(install), worker_type(kind, *main, suffix)),
        }
    }

    /// Whose error a failed call of an agent of the kind gives (§9.3): the vendor's
    /// `claude.Error`, or the plugin's one `<leaf>.Error`, which its actions return too.
    #[must_use]
    pub fn error(&self) -> ErrorOf {
        match self {
            Self::Declared(decl) => ErrorOf::Std(&decl.kind),
            Self::Plugin { install, .. } => ErrorOf::Plugin {
                install: install.clone(),
            },
        }
    }
}

/// The name a plugin's worker kind `kind` gives its type `suffix` (`Agent` or `Reply`),
/// after the plugin's leaf: the bare suffix for its main kind, else the kind in
/// `Ada_Case` before it, `Fast_Agent`.
pub(crate) fn worker_type(kind: &str, main: bool, suffix: &str) -> String {
    if main {
        suffix.to_owned()
    } else {
        format!("{}_{suffix}", Case::Ada.spell(kind))
    }
}

/// The type names afkd reserves for each worker kind (§9.3): a reference to an agent of
/// it, and the reply a call of one gives when it worked, which a plugin's kind has only
/// when its manifest declares reply fields.
pub(crate) const AGENT_TYPES: [&str; 2] = ["Agent", "Reply"];

/// The setting of a declared agent kind that takes its [`EFFORT_TYPE`] (§9.2).
pub(crate) const EFFORT: &str = "effort";

/// The enum type an agent package declares for its kind's `effort` words: `claude.Effort`.
pub(crate) const EFFORT_TYPE: &str = "Effort";

/// Whose error type a [`Type::Error`] is (§5.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorOf {
    /// A package's `<name>.Error`: std's `fs`, `git`, `int` or `json`, an outcome's
    /// `afkd`, or a vendor agent call's `claude` or `codex`.
    Std(&'static str),
    /// `afkd.Process_Error`, what a failed process's result carries.
    Process,
    /// `afkd.Daemon_Error`, what a call of the running daemon returns when it fails.
    Daemon,
    /// `net.Http_Error`, why an http call got no answer (§14.17).
    Http,
    /// A plugin's `<leaf>.Error`, which afkd provides for every imported provider.
    Plugin {
        /// The plugin's install name, `@scope/name`.
        install: String,
    },
}

/// The owning package as a file writes it: `fs`, or a plugin's leaf.
impl fmt::Display for ErrorOf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Std(ns) => f.write_str(ns),
            Self::Process | Self::Daemon => f.write_str("afkd"),
            Self::Http => f.write_str("net"),
            Self::Plugin { install } => f.write_str(leaf(install)),
        }
    }
}

/// An enum's name and members (§5.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumType {
    /// A named enum's package and name: a config's own, a plugin's, an agent package's
    /// `Effort` or `time.Weekday`; `None` for afkd's or a plugin's set of words.
    pub name: Option<(String, String)>,
    /// For a local one (§4.4), its file and the start of its name, so two of one name
    /// are two types.
    pub local: Option<(FileId, usize)>,
    /// The members, in declaration order.
    pub members: Vec<String>,
    /// Whether a member carries values, `failed(str, int)` (§5.2): such an enum's
    /// values are no words, so they neither interpolate nor key a map. Never for afkd's or
    /// a plugin's set of words.
    pub carries: bool,
}

impl EnumType {
    /// `time.Weekday` (§14.8): `std:time`'s enum of [`WEEKDAY_TOKENS`], Monday first, whose
    /// members carry nothing. Its package is the import path, which no config package can
    /// be, so it is never a config's own `Weekday`.
    #[must_use]
    pub fn weekday() -> Self {
        Self {
            name: Some(("std:time".to_owned(), "time.Weekday".to_owned())),
            local: None,
            members: WEEKDAY_TOKENS.iter().map(ToString::to_string).collect(),
            carries: false,
        }
    }

    /// `afkd.Priority` (§9.2): afkd's enum of the [`QueuePriority`] words, lowest first, so
    /// the language's levels and the lane's cannot drift. Its package is the import path, as
    /// `time.Weekday`'s is.
    #[must_use]
    pub fn priority() -> Self {
        Self {
            name: Some((
                crate::collection::RUNTIME.to_owned(),
                "afkd.Priority".to_owned(),
            )),
            local: None,
            members: QueuePriority::ALL
                .iter()
                .map(|level| level.word().to_owned())
                .collect(),
            carries: false,
        }
    }

    /// Whether `member` is one of its members.
    #[must_use]
    pub fn has(&self, member: &str) -> bool {
        self.members.iter().any(|m| m == member)
    }
}

/// The §5.1 spelling: `list[str]`, `Target`, `claude.Agent`, `claude.Session`.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int => f.write_str("int"),
            Self::Float => f.write_str("float"),
            Self::Bool => f.write_str("bool"),
            Self::String => f.write_str("str"),
            Self::Duration => f.write_str("duration"),
            // An empty literal where no collection was expected.
            Self::List(item) if **item == Self::Unknown => f.write_str("list"),
            Self::Map(key, value) if **key == Self::Unknown && **value == Self::Unknown => {
                f.write_str("map")
            }
            Self::List(item) => write!(f, "list[{item}]"),
            Self::Map(key, value) => write!(f, "map[{key}, {value}]"),
            Self::Result(value, error) => write!(f, "result[{value}, {error}]"),
            // `?` binds to the nearest type, so a proc that returns something is
            // parenthesized: `(proc() -> bool)?`, as `afkd fmt` prints it.
            Self::Optional(inner) if inner.parenthesized() => write!(f, "({inner})?"),
            Self::Optional(inner) => write!(f, "{inner}?"),
            Self::Enum(ty) => match &ty.name {
                Some((_, name)) => f.write_str(name),
                None => write!(f, "enum {{ {} }}", ty.members.join(", ")),
            },
            Self::Agent(kind, reply) => typed(f, &kind.type_name("Agent"), reply),
            Self::Sandbox => f.write_str("afkd.Jail"),
            Self::Queue => f.write_str("afkd.Queue"),
            Self::Service => f.write_str("afkd.Service"),
            Self::Daemon => f.write_str("afkd.Daemon"),
            Self::Run => f.write_str("afkd.Run"),
            Self::Outcome => f.write_str("afkd.Outcome"),
            Self::WebhookRequest => f.write_str("webhook.Request"),
            Self::Time => f.write_str("time.Time"),
            Self::HttpResponse => f.write_str("net.Http_Response"),
            Self::FsStat => f.write_str("fs.Stat"),
            Self::Handle { install, name } | Self::PluginStruct { install, name } => {
                write!(f, "{}.{name}", leaf(install))
            }
            // A struct whose types are all already reported is shown by its name alone.
            Self::Struct { name, args, .. } if args.iter().any(|arg| *arg != Self::Unknown) => {
                let args: Vec<String> = args.iter().map(ToString::to_string).collect();
                write!(f, "{name}[{}]", args.join(", "))
            }
            Self::Struct { name, .. } => f.write_str(name),
            Self::Error(ErrorOf::Process) => f.write_str("afkd.Process_Error"),
            Self::Error(ErrorOf::Daemon) => f.write_str("afkd.Daemon_Error"),
            Self::Error(ErrorOf::Http) => f.write_str("net.Http_Error"),
            Self::Error(of) => write!(f, "{of}.Error"),
            Self::ProcessResult => f.write_str("afkd.Process_Result"),
            Self::Reply(kind) => f.write_str(&kind.type_name("Reply")),
            Self::Session(kind, reply) => typed(f, &kind.type_name("Session"), reply),
            Self::Scope => f.write_str("afkd.Scope"),
            Self::Proc(sig) => write!(f, "{sig}"),
            Self::Var(var) => f.write_str(&var.name),
            Self::Never => f.write_str("!"),
            Self::Nil => f.write_str("nil"),
            Self::Discard => f.write_str("_"),
            // Never shown: a mismatch with it is never reported.
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// An agent, session or reply type `name` whose reply is of type `reply`: the name alone
/// for text or any reply type, `claude.Agent[list[Bad_File]]` for another.
fn typed(f: &mut fmt::Formatter<'_>, name: &str, reply: &Type) -> fmt::Result {
    if shows_reply(reply) {
        write!(f, "{name}[{reply}]")
    } else {
        f.write_str(name)
    }
}

/// Whether an agent or session type whose reply is of type `reply` writes it in
/// brackets: every reply type but text, and any.
fn shows_reply(reply: &Type) -> bool {
    !matches!(reply, Type::String | Type::Unknown)
}

/// `ty` with its article: `an int`, `a claude.Agent`, `a list[str]`, `an Item`,
/// `an fs.Error` (said "ef-ess").
pub(crate) fn with_article(ty: &Type) -> String {
    article(&ty.to_string())
}

/// `word` with its article: `an agent`, `a service`, `an fs.Error`, `a net.Http_Error`.
pub(crate) fn article(word: &str) -> String {
    let vowel = word.starts_with(['a', 'e', 'i', 'o', 'u', 'A', 'E', 'I', 'O', 'U']);
    let article = if vowel || word.starts_with("fs.") {
        "an"
    } else {
        "a"
    };
    format!("{article} {word}")
}

/// A kind as written, its segments joined with `.`.
pub(crate) fn kind_text(kind: &ast::QName) -> String {
    let segments: Vec<&str> = kind.segments.iter().map(|s| s.name.as_str()).collect();
    segments.join(".")
}

/// A std type's field or an enum's value, and what it is: its name and one line of text, the
/// way a user's `///` describes theirs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Described {
    /// The field's or value's name.
    pub(crate) name: &'static str,
    /// What it is, one line.
    pub(crate) description: &'static str,
}

impl Described {
    /// A field or value `name` described by `description`.
    pub(crate) const fn new(name: &'static str, description: &'static str) -> Self {
        Self { name, description }
    }
}

/// A std type as its package declares it: its name, what it is, the fields the checker reads
/// off it and, for an enum, its values, each described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StdTypeDoc {
    /// The type's name in its package: `Run`, `Weekday`.
    pub(crate) name: &'static str,
    /// What it is, one line.
    pub(crate) description: &'static str,
    /// Its fields, in the order the checker lists them.
    pub(crate) fields: &'static [Described],
    /// An enum's values, in its order; none for any other type.
    pub(crate) values: &'static [Described],
}

impl StdTypeDoc {
    /// A type `name` described by `description`, with no fields and no values.
    pub(crate) const fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            fields: &[],
            values: &[],
        }
    }

    /// The type with `fields`.
    pub(crate) const fn fields(self, fields: &'static [Described]) -> Self {
        Self { fields, ..self }
    }

    /// The type with `values`.
    pub(crate) const fn values(self, values: &'static [Described]) -> Self {
        Self { values, ..self }
    }
}

/// The `message` of an error type (§2.9): the field every one has.
pub(crate) const MESSAGE: Described = Described::new("message", "Why the call failed, in words.");

/// The runtime types, `afkd.<name>` (§5.1), as [`Type::afkd`] maps them.
pub(crate) const AFKD_TYPES: [StdTypeDoc; 12] = [
    StdTypeDoc::new(
        "Run",
        "One run of a service, whose slots are given these values.",
    )
    .fields(&[
        Described::new("id", "The run's id, unique to it."),
        Described::new(
            "scratch_dir",
            "The run's own scratch directory, which `keep_runs` decides whether to keep after the run.",
        ),
        Described::new("machine", "The name of the machine the run is on."),
        Described::new("service", "The name of the service the run is of."),
        Described::new(
            "instance",
            "The copy's string under `each(LIST)` and its index under `n(N)`.",
        ),
    ]),
    StdTypeDoc::new(
        "Outcome",
        "How a tracker's run ended, handed to its `on_done`, `on_park` and `on_fail` hooks.",
    )
    .fields(&[
        Described::new("duration", "How long the run took."),
        Described::new("error", "Why the run failed, `nil` when it worked."),
    ]),
    StdTypeDoc::new(
        "Scope",
        "A withable's scope, valid only directly after `with`.",
    ),
    StdTypeDoc::new(
        "Service",
        "A reference to a service: `self`, or a service named by its name.",
    )
    .fields(&[Described::new("name", "The service's name.")]),
    StdTypeDoc::new("Jail", "A reference to a jail."),
    StdTypeDoc::new("Queue", "A reference to a queue, a lane services share."),
    StdTypeDoc::new(
        "Priority",
        "A level a service takes on a queue's lane: the highest level waiting goes next.",
    )
    .values(&[
        Described::new("Low", "Goes after every waiting service of a higher level."),
        Described::new("Normal", "The level of a service that names none."),
        Described::new(
            "High",
            "Goes before every waiting service of a lower level.",
        ),
    ]),
    StdTypeDoc::new(
        "Daemon",
        "A daemon a daemon call reaches, as `afkd.connect` names it.",
    ),
    StdTypeDoc::new(
        "Process_Result",
        "What a program that exited 0 gave: the `Ok` of `sh`, `exec`, `git.fetch` and a `$` command.",
    )
    .fields(&[
        Described::new(
            "stdout",
            "The program's output, empty when the call did not capture it.",
        ),
        Described::new(
            "stderr",
            "The program's error output, empty when the call did not capture it.",
        ),
        Described::new("duration", "The call's wall time."),
    ]),
    StdTypeDoc::new(
        "Process_Error",
        "A program that failed or could not run: the `Err` of `sh`, `exec`, `git.fetch` and a `$` command.",
    )
    .fields(&[
        Described::new(
            "message",
            "Why the call failed, such as `exit status 1` or `timed out after 10m`.",
        ),
        Described::new(
            "code",
            "The exit status: 127 for a program that does not exist, 126 for one that is not executable, -1 when there is none.",
        ),
        Described::new(
            "stdout",
            "The program's output before it failed, empty when the call did not capture it.",
        ),
        Described::new(
            "stderr",
            "The program's error output before it failed, empty when the call did not capture it.",
        ),
        Described::new("duration", "The call's wall time."),
    ]),
    StdTypeDoc::new(
        "Error",
        "Why a tracker's run failed: the `error` of an `afkd.Outcome`.",
    )
    .fields(&[MESSAGE]),
    StdTypeDoc::new(
        "Daemon_Error",
        "Why a call to the daemon failed: the `Err` of every `afkd.*` call.",
    )
    .fields(&[
        MESSAGE,
        Described::new(
            "service",
            "The service the call named, `\"\"` for a call that names none.",
        ),
    ]),
];

/// The fields of an `afkd.Service` (§2.8): the checker reads its `name`.
pub(crate) const SERVICE_FIELDS: [&str; 1] = ["name"];

/// The fields of an `afkd.Process_Result`, what a program that exited 0 gave (§5.4).
pub(crate) const PROCESS_RESULT_FIELDS: [&str; 3] = ["stdout", "stderr", "duration"];

/// The fields of an `afkd.Process_Error`, a program that failed: why, its exit status and
/// what it gave (§5.4).
pub(crate) const PROCESS_ERROR_FIELDS: [&str; 5] =
    ["message", "code", "stdout", "stderr", "duration"];

/// The fields of an `fs.Error` and a `json.Error` (§5.4).
pub(crate) const FS_ERROR_FIELDS: [&str; 2] = ["message", "path"];

/// The fields of an `afkd.Daemon_Error` (§5.4).
pub(crate) const DAEMON_ERROR_FIELDS: [&str; 2] = ["message", "service"];

/// The fields of a `csv.Error` (§14.16): its `line` and `column` are ints.
pub(crate) const CSV_ERROR_FIELDS: [&str; 3] = ["message", "line", "column"];

/// The fields of a `git.Error`, a `time.Error`, an `int.Error`, a `float.Error`, a
/// `bool.Error`, a `re.Error`, a `net.Http_Error`, an `afkd.Error`, a vendor's `claude.Error`
/// and a plugin's `<leaf>.Error` (§5.4).
pub(crate) const ERROR_FIELDS: [&str; 1] = ["message"];

/// The fields of an `afkd.Run` (§14.7): its `instance` is a str, the copy's string under
/// `each(LIST)` and its index under `n(N)`.
pub(crate) const RUN_FIELDS: [&str; 5] = ["id", "scratch_dir", "machine", "service", "instance"];

/// The fields of an `afkd.Outcome` (§13.8).
pub(crate) const OUTCOME_FIELDS: [&str; 2] = ["duration", "error"];

/// The fields of a `webhook.Request` (§13.6).
pub(crate) const WEBHOOK_FIELDS: [&str; 4] = ["method", "path", "body", "headers"];

/// The fields of a `net.Http_Response` (§14.17).
pub(crate) const HTTP_RESPONSE_FIELDS: [&str; 3] = ["status", "headers", "body"];

/// The fields of an `fs.Stat` (§14.3).
pub(crate) const FS_STAT_FIELDS: [&str; 6] = [
    "size", "modified", "changed", "is_file", "is_dir", "is_link",
];

/// The type of field `name` of a value of built-in type `ty`, and the fields it has;
/// `None` for a type whose fields are not these.
pub(crate) fn builtin_field(
    ty: &Type,
    name: &str,
) -> Option<(Option<Type>, &'static [&'static str])> {
    Some(match ty {
        Type::ProcessResult => (
            match name {
                "stdout" | "stderr" => Some(Type::String),
                "duration" => Some(Type::Duration),
                _ => None,
            },
            &PROCESS_RESULT_FIELDS,
        ),
        Type::Error(ErrorOf::Process) => (
            match name {
                "message" | "stdout" | "stderr" => Some(Type::String),
                "code" => Some(Type::Int),
                "duration" => Some(Type::Duration),
                _ => None,
            },
            &PROCESS_ERROR_FIELDS,
        ),
        Type::Error(ErrorOf::Std("csv")) => (
            match name {
                "message" => Some(Type::String),
                "line" | "column" => Some(Type::Int),
                _ => None,
            },
            &CSV_ERROR_FIELDS,
        ),
        Type::Error(of) => {
            let fields: &[&str] = match of {
                ErrorOf::Std("fs" | "json") => &FS_ERROR_FIELDS,
                ErrorOf::Daemon => &DAEMON_ERROR_FIELDS,
                ErrorOf::Std(_) | ErrorOf::Http | ErrorOf::Process | ErrorOf::Plugin { .. } => {
                    &ERROR_FIELDS
                }
            };
            (fields.contains(&name).then_some(Type::String), fields)
        }
        Type::Run => (
            match name {
                "id" | "scratch_dir" | "machine" | "service" | "instance" => Some(Type::String),
                _ => None,
            },
            &RUN_FIELDS,
        ),
        Type::Outcome => (
            match name {
                "duration" => Some(Type::Duration),
                "error" => Some(Type::optional(Type::Error(ErrorOf::Std("afkd")))),
                _ => None,
            },
            &OUTCOME_FIELDS,
        ),
        Type::WebhookRequest => (
            match name {
                "method" | "path" | "body" => Some(Type::String),
                "headers" => Some(Type::Map(Box::new(Type::String), Box::new(Type::String))),
                _ => None,
            },
            &WEBHOOK_FIELDS,
        ),
        Type::HttpResponse => (
            match name {
                "status" => Some(Type::Int),
                "headers" => Some(Type::Map(Box::new(Type::String), Box::new(Type::String))),
                "body" => Some(Type::String),
                _ => None,
            },
            &HTTP_RESPONSE_FIELDS,
        ),
        Type::FsStat => (
            match name {
                "size" => Some(Type::Int),
                "modified" | "changed" => Some(Type::Time),
                "is_file" | "is_dir" | "is_link" => Some(Type::Bool),
                _ => None,
            },
            &FS_STAT_FIELDS,
        ),
        _ => return None,
    })
}

/// Whether a value of `ty` reports a failure as its `error`, nil when it worked, and has
/// no `ok` (§5.4, §13.8): an outcome, which a post-run hook is handed rather than a call
/// returns.
pub(crate) fn failure_field(ty: &Type) -> bool {
    matches!(ty, Type::Outcome)
}

/// What an agent of a plugin's worker kind has spent this run (§9.3).
const PLUGIN_AGENT_FIELDS: [&str; 1] = ["duration"];

/// The fields an agent or a session of `kind` has: what its sends have spent this run
/// (§9.3, §9.5).
pub(crate) fn agent_fields(kind: &AgentKind) -> Vec<&'static str> {
    match kind {
        AgentKind::Declared(decl) => decl.spend.iter().map(String::as_str).collect(),
        AgentKind::Plugin { .. } => PLUGIN_AGENT_FIELDS.to_vec(),
    }
}

/// Field `name` of an agent or a session of `kind`, if the kind has it: the sum of its
/// sends' cost, turns or time this run (§9.3, §9.5).
pub(crate) fn agent_field(kind: &AgentKind, name: &str) -> Option<Type> {
    if !agent_fields(kind).contains(&name) {
        return None;
    }
    match name {
        "cost" => Some(Type::Float),
        "turns" => Some(Type::Int),
        _ => Some(Type::Duration),
    }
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
    /// The proc's type parameters (§8.7), which its parameters' and returns' types are
    /// written with; empty for any other callee.
    pub(crate) vars: Vec<Arc<TypeVar>>,
    /// Names some other callee takes, which an argument by one of them is noted as: the
    /// first other declared agent kind's, for the call that makes an agent of one (§9.2), or
    /// the declared kinds' `effort`, for a call to an agent of a plugin kind (§9.3).
    pub(crate) other: Option<OtherKind>,
    /// The signature as `afkd doc` prints it, which a load error about an argument writes
    /// under it; `None` for a callee `afkd doc` has no entry for.
    pub(crate) written: Option<String>,
}

/// Names some other callee takes than a [`Signature`]'s, and how an argument by one of
/// them is noted.
#[derive(Debug, Clone)]
pub(crate) struct OtherKind {
    /// The names.
    pub(crate) params: Vec<String>,
    /// How the note ends, after `name is`: `a parameter of claude.agent`.
    pub(crate) whose: String,
    /// The hint in place of the usual one; `None` keeps it.
    pub(crate) hint: Option<String>,
}

/// `types` as a message shows them: `T` for one, `(A, B)` for several.
pub(crate) fn show_types(types: &[Type]) -> String {
    if let [ty] = types {
        ty.to_string()
    } else {
        let shown: Vec<_> = types.iter().map(Type::to_string).collect();
        format!("({})", shown.join(", "))
    }
}

/// One parameter of a [`Signature`].
#[derive(Debug, Clone)]
pub(crate) struct SigParam {
    /// The parameter's name.
    pub(crate) name: String,
    /// What it takes.
    pub(crate) ty: ParamTy,
    /// Declared with `mut`: the caller's variable, which a call passes with `mut`.
    pub(crate) mutable: bool,
    /// Declared with `~`: passed only by name.
    pub(crate) named_only: bool,
    /// Whether a call may leave it out.
    pub(crate) presence: Presence,
    /// Where a proc declares it.
    pub(crate) at: Option<(FileId, Span)>,
    /// Where its type is written, in the file of `at`: what a mismatch names an alias by
    /// (§5.12).
    pub(crate) ty_at: Option<Span>,
}

/// What a parameter takes.
#[derive(Debug, Clone)]
pub(crate) enum ParamTy {
    /// A value of this type.
    Is(Type),
    /// A list, map or string: `len`'s argument.
    Sized,
    /// A map of any value type: `map.delete`'s, `map.has_key`'s, `map.keys`'s and
    /// `map.values`'s.
    AnyMap,
    /// A map's key, a string or an enum value: `map.delete`'s and `map.has_key`'s.
    Key,
    /// A list of any item type: `list.contains`'s, `list.reverse`'s and `list.slice`'s.
    AnyList,
    /// One item of the list an `AnyList` parameter of the same call takes: `list.contains`'s
    /// `x`.
    Item,
    /// The item `list.push` adds to the list its `AnyList` parameter takes (§14.24), typed as
    /// an assignment to that list's item type, not as `Item`'s symmetric join.
    Added,
    /// The list `list.concat` joins to the list its `AnyList` parameter takes (§14.24), typed
    /// as that list's type.
    Joined,
    /// A list of strings, ints or floats: `list.sort`'s.
    Ordered,
    /// A list whose items compare with `==`: `list.unique`'s.
    ComparableList,
    /// `sh`'s command, a `str`; a list is `exec`'s.
    Command,
    /// `exec`'s command: a `list[str]`, the program and its arguments.
    Argv,
    /// An int or a float: `math.abs`'s.
    Number,
    /// A `list[int]` or a `list[float]`: `math.min`'s, `math.max`'s and `math.sum`'s.
    Numbers,
    /// A value that is JSON data (§7.4): `json.encode`'s `value`.
    JsonData,
    /// A daemon call's service, named by its identity as a string, or `self` (§14.3).
    ServiceName,
    /// A daemon call's queue lane, named by its identity as a string (§14.4).
    LaneName,
    /// An agent's `~tools`, any expression of a list of procs (§9.8).
    Tools,
    /// A proc a `list` function or `fn.compose` takes (§14.24, §14.21), which the call's rule
    /// checks against the shape its parameter writes once every argument is bound.
    Higher,
    /// A result of any value and error type: `ok`'s `r` (§3.5), `result.is_ok`'s and
    /// `result.is_err`'s `r` (§14.26).
    AnyResult,
    /// A value of any enum: `str.from_enum`'s `x` (§14.19).
    Enum,
}

impl SigParam {
    /// The parameter as a proc value's type writes it (§2.7): a default is `= _`.
    pub(crate) fn proc_param(&self) -> ProcParam {
        ProcParam {
            name: self.name.clone(),
            ty: self.ty.ty(),
            mutable: self.mutable,
            named_only: self.named_only,
            optional: self.presence == Presence::Default,
        }
    }
}

impl ParamTy {
    /// The type a proc's parameter of it has as a local or in its proc value's type:
    /// `Unknown` for a kind that is no one type, which only std functions take.
    pub(crate) fn ty(&self) -> Type {
        match self {
            Self::Is(ty) => ty.clone(),
            Self::Sized
            | Self::AnyMap
            | Self::Key
            | Self::AnyList
            | Self::Item
            | Self::Added
            | Self::Joined
            | Self::Ordered
            | Self::ComparableList
            | Self::Number
            | Self::Numbers
            | Self::JsonData
            | Self::Tools
            | Self::Higher
            | Self::AnyResult
            | Self::Enum => Type::Unknown,
            Self::ServiceName | Self::LaneName | Self::Command => Type::String,
            Self::Argv => Type::List(Box::new(Type::String)),
        }
    }
}

/// Whether a call may leave a parameter out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    /// It must be passed.
    Required,
    /// It has a default.
    Default,
    /// A plugin action parameter without a default (§16.3): absent when left out.
    Optional,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_enum(pkg: &str, name: &str, members: &[&str]) -> Type {
        Type::Enum(Arc::new(EnumType {
            name: Some((pkg.into(), name.into())),
            local: None,
            members: members.iter().map(ToString::to_string).collect(),
            carries: false,
        }))
    }

    fn words(members: &[&str]) -> Type {
        Type::Enum(Arc::new(EnumType {
            name: None,
            local: None,
            members: members.iter().map(ToString::to_string).collect(),
            carries: false,
        }))
    }

    fn list(item: Type) -> Type {
        Type::List(Box::new(item))
    }

    fn fast() -> AgentKind {
        AgentKind::Plugin {
            install: "@test/kanban".into(),
            kind: "fast".into(),
            main: false,
        }
    }

    /// The kind `kind` of the fixture agent kinds.
    fn declared(kind: &str) -> AgentKind {
        AgentKind::Declared(crate::agent::find(crate::agent::fixture(), kind).unwrap())
    }

    fn claude_kind() -> AgentKind {
        declared("claude")
    }

    fn codex_kind() -> AgentKind {
        declared("codex")
    }

    #[test]
    fn an_enum_fits_and_joins_only_itself_never_a_string() {
        let verdict = user_enum("main", "Verdict", &["Blocked", "Approved", "Rejected"]);
        let shared = user_enum("shared", "Verdict", &["Blocked", "Approved", "Rejected"]);
        assert!(verdict.fits(&verdict));
        assert!(!verdict.fits(&shared) && !shared.fits(&verdict));
        assert!(!verdict.fits(&Type::String) && !Type::String.fits(&verdict));
        assert!(list(verdict.clone()).fits(&list(verdict.clone())));
        assert!(!list(verdict.clone()).fits(&list(Type::String)));
        assert_eq!(verdict.join(&verdict), Some(verdict.clone()));
        assert_eq!(verdict.join(&shared), None);
        assert_eq!(verdict.join(&Type::String), None);
        assert_eq!(verdict.join(&Type::Unknown), Some(verdict.clone()));
        let at = words(&["Top", "Bottom"]);
        assert!(at.fits(&words(&["Top", "Bottom"])));
        assert!(!at.fits(&words(&["Top"])) && !at.fits(&Type::String));
        assert!(!user_enum("main", "At", &["Top", "Bottom"]).fits(&at));
    }

    #[test]
    fn an_enum_compares_but_neither_interpolates_nor_orders() {
        for ty in [
            user_enum("main", "Target", &["Staging", "Production"]),
            words(&["Top", "Bottom"]),
        ] {
            assert!(ty.comparable() && !ty.interpolates(), "{ty}");
            assert!(!ty.ordered() && !ty.is_string(), "{ty}");
        }
    }

    #[test]
    fn only_a_str_and_the_types_that_stand_for_any_interpolate() {
        for ty in [Type::Int, Type::Bool, Type::Duration] {
            assert!(!ty.interpolates(), "{ty}");
        }
        for ty in [Type::String, Type::Never, Type::Unknown] {
            assert!(ty.interpolates(), "{ty}");
        }
    }

    #[test]
    fn a_conversion_names_the_call_that_writes_a_value_as_text() {
        let call = |ty: &Type| ty.str_conversion("x");
        assert_eq!(call(&Type::Int).as_deref(), Some("int.to_str(x)"));
        assert_eq!(call(&Type::Float).as_deref(), Some("float.to_str(x)"));
        assert_eq!(call(&Type::Bool).as_deref(), Some("bool.to_str(x)"));
        assert_eq!(call(&Type::Duration).as_deref(), Some("duration.to_str(x)"));
        assert_eq!(call(&Type::Time).as_deref(), Some("time.to_str(x)"));
        for ty in [
            user_enum("main", "Target", &["Staging", "Production"]),
            words(&["Top", "Bottom"]),
            Type::weekday(),
        ] {
            assert_eq!(
                ty.str_conversion("a.b").as_deref(),
                Some("str.from_enum(a.b)"),
                "{ty}"
            );
        }
        for ty in [
            Type::String,
            Type::Never,
            Type::Unknown,
            Type::optional(Type::Int),
            list(Type::Int),
        ] {
            assert_eq!(call(&ty), None, "{ty}");
        }
    }

    #[test]
    fn weekday_is_std_times_enum_of_the_day_words() {
        let weekday = Type::weekday();
        assert_eq!(weekday.to_string(), "time.Weekday");
        let Type::Enum(e) = &weekday else {
            panic!("time.Weekday is an enum: {weekday:?}");
        };
        assert_eq!(
            e.members, WEEKDAY_TOKENS,
            "its members are the day words, Monday first"
        );
        assert!(!e.carries, "no member carries a value");
        assert!(weekday.fits(&Type::weekday()), "it fits itself");
        assert!(
            weekday.comparable() && !weekday.interpolates() && !weekday.ordered(),
            "it compares with ==, but neither interpolates, as no enum does, nor is ordered"
        );
        // A config's own enum of the same members is another type.
        let own = user_enum("main", "Weekday", WEEKDAY_TOKENS);
        assert!(!weekday.fits(&own) && !own.fits(&weekday));
        assert!(!weekday.fits(&Type::String) && !weekday.fits(&Type::Int));
    }

    #[test]
    fn priority_is_afkds_enum_of_the_lane_levels() {
        let priority = Type::afkd("Priority").unwrap();
        assert_eq!(priority, Type::priority());
        assert_eq!(priority.to_string(), "afkd.Priority");
        let Type::Enum(e) = &priority else {
            panic!("afkd.Priority is an enum: {priority:?}");
        };
        let words: Vec<&str> = QueuePriority::ALL.iter().map(|l| l.word()).collect();
        assert_eq!(e.members, ["Low", "Normal", "High"]);
        assert_eq!(
            e.members, words,
            "its members are the lane's levels, lowest first"
        );
        assert!(!e.carries, "no member carries a value");
        // A config's own enum of the same members is another type.
        let own = user_enum("main", "Priority", &words);
        assert!(!priority.fits(&own) && !own.fits(&priority));
        assert!(!priority.fits(&Type::String) && !priority.fits(&Type::Int));
    }

    #[test]
    fn agents_and_replies_of_one_kind_fit_no_other_kind() {
        let claude = Type::agent(claude_kind());
        assert!(claude.fits(&Type::agent(claude_kind())));
        assert!(
            !claude.fits(&Type::agent(codex_kind())) && !Type::agent(codex_kind()).fits(&claude)
        );
        assert!(!claude.fits(&Type::agent(fast())));
        assert!(list(claude.clone()).fits(&list(Type::agent(claude_kind()))));
        assert!(!Type::session(claude_kind()).fits(&Type::session(codex_kind())));
        assert!(!Type::session(claude_kind()).fits(&Type::agent(claude_kind())));
        assert!(!Type::agent(claude_kind()).fits(&Type::session(claude_kind())));
        // A session is a handle (§9.5): `==` compares it, `#{…}` does not take it.
        assert!(
            Type::session(claude_kind()).comparable()
                && !Type::session(claude_kind()).interpolates()
        );
        assert!(!Type::reply(fast()).fits(&Type::reply(AgentKind::Plugin {
            install: "@test/kanban".into(),
            kind: "card".into(),
            main: true,
        })));
        assert!(Type::Unknown.fits(&claude));
        // A typed agent fits its own reply type, and an agent of any reply type fits
        // where the reply type is open, as `session_open` takes one.
        let typed = |kind, reply| Type::Agent(kind, Box::new(reply));
        assert!(!typed(claude_kind(), list(Type::Int)).fits(&claude));
        assert!(!claude.fits(&typed(claude_kind(), list(Type::Int))));
        assert!(typed(claude_kind(), list(Type::Int)).fits(&typed(claude_kind(), list(Type::Int))));
        assert!(typed(claude_kind(), list(Type::Int)).fits(&typed(claude_kind(), Type::Unknown)));
        assert!(!typed(codex_kind(), list(Type::Int)).fits(&typed(claude_kind(), Type::Unknown)));
        assert!(Type::Error(ErrorOf::Std("fs")).fits(&Type::Unknown));
        assert!(!Type::Error(ErrorOf::Std("fs")).fits(&Type::Error(ErrorOf::Daemon)));
        assert!(!Type::Int.fits(&Type::Duration));
    }

    #[test]
    fn joins_widen_to_the_common_type() {
        assert_eq!(
            Type::agent(claude_kind()).join(&Type::agent(codex_kind())),
            None
        );
        assert_eq!(
            Type::agent(claude_kind()).join(&Type::agent(claude_kind())),
            Some(Type::agent(claude_kind()))
        );
        assert_eq!(
            Type::reply(fast()).join(&Type::reply(fast())),
            Some(Type::reply(fast()))
        );
        let session = |reply| Type::Session(claude_kind(), Box::new(reply));
        assert_eq!(
            session(Type::Int).join(&session(Type::optional(Type::Int))),
            Some(session(Type::optional(Type::Int)))
        );
        assert_eq!(session(Type::Int).join(&session(Type::String)), None);
        assert_eq!(
            list(list(Type::Unknown)).join(&list(list(Type::Int))),
            Some(list(list(Type::Int)))
        );
        assert_eq!(Type::Int.join(&Type::String), None);
        assert_eq!(list(Type::Int).join(&list(Type::Bool)), None);
    }

    #[test]
    fn a_map_fits_and_joins_a_map_of_its_key_type_only() {
        let map = |key, value| Type::Map(Box::new(key), Box::new(value));
        let target = user_enum("main", "Target", &["Staging", "Production"]);
        let by_target = map(target.clone(), Type::Int);
        let by_name = map(Type::String, Type::Int);
        assert!(by_target.fits(&by_target) && by_name.fits(&by_name));
        assert!(!by_target.fits(&by_name) && !by_name.fits(&by_target));
        assert_eq!(by_target.join(&by_name), None);
        // The value widens as a list's item does, under the one key type.
        assert_eq!(
            by_target.join(&map(target.clone(), Type::optional(Type::Int))),
            Some(map(target.clone(), Type::optional(Type::Int)))
        );
        // An empty `{ }`, of no known key or value, takes both from the other side.
        let empty = map(Type::Unknown, Type::Unknown);
        assert!(empty.fits(&by_target));
        assert_eq!(empty.join(&by_target), Some(by_target.clone()));
        assert!(by_target.comparable() && !map(Type::String, Type::Run).comparable());
    }

    #[test]
    fn types_print_as_written() {
        let map = |key, value| Type::Map(Box::new(key), Box::new(value));
        assert_eq!(
            map(Type::String, list(Type::String)).to_string(),
            "map[str, list[str]]"
        );
        let target = user_enum("shared", "Target", &["Staging", "Production"]);
        assert_eq!(
            map(target.clone(), list(Type::String)).to_string(),
            "map[Target, list[str]]"
        );
        // An empty `{ }` where no map was expected shows neither side.
        assert_eq!(map(Type::Unknown, Type::Unknown).to_string(), "map");
        assert_eq!(target.to_string(), "Target");
        assert_eq!(list(target.clone()).to_string(), "list[Target]");
        assert_eq!(with_article(&target), "a Target");
        let at = words(&["Top", "Bottom", "In_Review"]);
        assert_eq!(at.to_string(), "enum { Top, Bottom, In_Review }");
        assert_eq!(with_article(&at), "an enum { Top, Bottom, In_Review }");
        assert_eq!(Type::agent(claude_kind()).to_string(), "claude.Agent");
        assert_eq!(with_article(&Type::agent(codex_kind())), "a codex.Agent");
        assert_eq!(Type::agent(fast()).to_string(), "kanban.Fast_Agent");
        assert_eq!(Type::reply(fast()).to_string(), "kanban.Fast_Reply");
        let main = AgentKind::Plugin {
            install: "@you/echoer".into(),
            kind: "echoer".into(),
            main: true,
        };
        assert_eq!(Type::reply(main.clone()).to_string(), "echoer.Reply");
        assert_eq!(with_article(&Type::agent(main)), "an echoer.Agent");
        assert_eq!(
            worker_type("deep_think", false, "Reply"),
            "Deep_Think_Reply"
        );
        assert_eq!(Type::WebhookRequest.to_string(), "webhook.Request");
        assert_eq!(Type::Time.to_string(), "time.Time");
        assert_eq!(with_article(&Type::Time), "a time.Time");
        assert_eq!(Type::ProcessResult.to_string(), "afkd.Process_Result");
        let card = Type::Handle {
            install: "@test/kanban".into(),
            name: "Card".into(),
        };
        assert_eq!(card.to_string(), "kanban.Card");
        assert_eq!(Type::session(claude_kind()).to_string(), "claude.Session");
        assert_eq!(
            with_article(&Type::session(codex_kind())),
            "a codex.Session"
        );
        // A typed agent shows its reply type as it is declared; an open one, as a std
        // function's parameter takes it, shows none.
        let files = list(user_enum("main", "Level", &["Low", "High"]));
        let typed = Type::Agent(claude_kind(), Box::new(files.clone()));
        assert_eq!(typed.to_string(), "claude.Agent[list[Level]]");
        assert_eq!(with_article(&typed), "a claude.Agent[list[Level]]");
        assert_eq!(
            Type::optional(typed).to_string(),
            "claude.Agent[list[Level]]?",
            "the brackets close the reply type, so a ? after them needs no parentheses"
        );
        assert_eq!(
            Type::optional(Type::Agent(claude_kind(), Box::new(Type::Int))).to_string(),
            "claude.Agent[int]?"
        );
        assert_eq!(
            Type::Session(claude_kind(), Box::new(files)).to_string(),
            "claude.Session[list[Level]]"
        );
        assert_eq!(
            Type::Agent(codex_kind(), Box::new(Type::Unknown)).to_string(),
            "codex.Agent"
        );
    }

    #[test]
    fn package_errors_print_as_their_package_names_them() {
        let kanban = ErrorOf::Plugin {
            install: "@acme/kanban".into(),
        };
        let shown: Vec<String> = [
            ErrorOf::Std("fs"),
            ErrorOf::Std("git"),
            ErrorOf::Daemon,
            ErrorOf::Std("time"),
            ErrorOf::Std("int"),
            ErrorOf::Std("float"),
            ErrorOf::Std("bool"),
            ErrorOf::Std("json"),
            ErrorOf::Std("re"),
            ErrorOf::Std("csv"),
            ErrorOf::Http,
            kanban,
        ]
        .into_iter()
        .map(|of| Type::Error(of).to_string())
        .collect();
        assert_eq!(
            shown,
            [
                "fs.Error",
                "git.Error",
                "afkd.Daemon_Error",
                "time.Error",
                "int.Error",
                "float.Error",
                "bool.Error",
                "json.Error",
                "re.Error",
                "csv.Error",
                "net.Http_Error",
                "kanban.Error"
            ]
        );
        assert_eq!(
            with_article(&Type::Error(ErrorOf::Std("fs"))),
            "an fs.Error"
        );
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Daemon))),
            "an afkd.Daemon_Error?"
        );
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Std("int")))),
            "an int.Error?"
        );
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Std("bool")))),
            "a bool.Error?"
        );
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Std("json")))),
            "a json.Error?"
        );
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Std("re")))),
            "a re.Error?"
        );
        assert_eq!(
            with_article(&Type::optional(Type::Error(ErrorOf::Std("csv")))),
            "a csv.Error?"
        );
        assert_eq!(
            with_article(&Type::Error(ErrorOf::Http)),
            "a net.Http_Error"
        );
        assert!(!Type::Error(ErrorOf::Std("fs")).comparable());
        assert!(!Type::Error(ErrorOf::Std("fs")).interpolates());
    }

    #[test]
    fn a_float_is_its_own_type_never_an_int() {
        assert_eq!(Type::Float.to_string(), "float");
        assert_eq!(list(Type::Float).to_string(), "list[float]");
        assert!(Type::Float.ordered() && !Type::Float.interpolates() && Type::Float.comparable());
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
            local: None,
            args: Vec::new(),
        };
        let fields = Type::Map(Box::new(Type::String), Box::new(Type::String));
        assert!(repo("main").fits(&repo("main")));
        assert!(!repo("main").fits(&repo("shared")));
        assert!(!repo("main").fits(&fields) && !fields.fits(&repo("main")));
        assert!(list(repo("main")).fits(&list(repo("main"))));
        assert_eq!(repo("main").join(&repo("main")), Some(repo("main")));
        assert_eq!(repo("main").join(&repo("shared")), None);
        assert_eq!(repo("main").join(&Type::Unknown), Some(repo("main")));
        assert_eq!(repo("shared").to_string(), "Repo");
        assert_eq!(
            Type::Map(Box::new(Type::String), Box::new(repo("main"))).to_string(),
            "map[str, Repo]"
        );
        assert!(!repo("main").interpolates() && !repo("main").ordered());
    }

    #[test]
    fn an_optional_fits_one_way_and_joins_to_an_optional() {
        let repo = Type::Struct {
            pkg: "main".into(),
            name: "Repo".into(),
            local: None,
            args: Vec::new(),
        };
        let maybe = |ty: Type| Type::optional(ty);
        assert!(Type::String.fits(&maybe(Type::String)));
        assert!(maybe(Type::String).fits(&maybe(Type::String)));
        assert!(!maybe(Type::String).fits(&Type::String));
        assert!(!maybe(Type::Int).fits(&maybe(Type::String)));
        assert!(maybe(Type::String).fits(&Type::Unknown) && Type::Unknown.fits(&maybe(Type::Int)));
        assert!(Type::agent(claude_kind()).fits(&maybe(Type::agent(claude_kind()))));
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
            Type::Map(Box::new(Type::String), Box::new(maybe(list(repo.clone())))).to_string(),
            "map[str, list[Repo]?]"
        );
        assert_eq!(with_article(&maybe(Type::Int)), "an int?");
        assert!(maybe(repo.clone()).comparable() && !maybe(Type::Run).comparable());
        assert!(!maybe(Type::Int).ordered() && !maybe(Type::String).interpolates());
    }

    #[test]
    fn a_result_fits_and_joins_by_both_its_types() {
        let result = |value: Type, error: Type| Type::Result(Box::new(value), Box::new(error));
        let fs_error = Type::Error(ErrorOf::Std("fs"));
        let read = result(Type::String, fs_error.clone());
        assert!(read.fits(&read) && read.fits(&Type::optional(read.clone())));
        assert!(!Type::optional(read.clone()).fits(&read));
        assert!(!read.fits(&result(Type::String, Type::String)));
        assert!(!read.fits(&result(Type::Int, fs_error.clone())));
        assert!(!read.fits(&Type::String) && !Type::String.fits(&read));
        assert!(result(Type::String, Type::Never).fits(&read));
        assert!(result(Type::Unknown, fs_error.clone()).fits(&read));
        assert!(result(Type::String, Type::Unknown).fits(&read));
        assert!(result(list(Type::String), Type::String)
            .fits(&result(list(Type::optional(Type::String)), Type::String)));
        assert_eq!(
            result(Type::Unknown, fs_error.clone()).join(&result(Type::String, Type::Unknown)),
            Some(read.clone())
        );
        assert_eq!(read.join(&result(Type::Int, fs_error.clone())), None);
        assert_eq!(read.to_string(), "result[str, fs.Error]");
        assert_eq!(
            Type::optional(result(list(Type::Int), Type::String)).to_string(),
            "result[list[int], str]?"
        );
        assert_eq!(with_article(&read), "a result[str, fs.Error]");
        assert!(!read.comparable() && !list(read.clone()).comparable());
        assert!(!read.interpolates() && !read.ordered());
    }

    #[test]
    fn a_result_of_discard_takes_any_value_and_fits_only_itself() {
        let result = |value: Type, error: Type| Type::Result(Box::new(value), Box::new(error));
        let fs_error = Type::Error(ErrorOf::Std("fs"));
        let any = result(Type::Discard, fs_error.clone());
        assert!(result(Type::Nil, fs_error.clone()).fits(&any));
        assert!(result(Type::String, fs_error.clone()).fits(&any));
        assert!(any.fits(&any));
        assert!(!any.fits(&result(Type::String, fs_error.clone())));
        assert!(!result(Type::String, Type::String).fits(&any));
        assert!(!any.fits(&result(Type::Discard, Type::String)));
        assert_eq!(any.to_string(), "result[_, fs.Error]");
    }

    #[test]
    fn never_fits_every_type_and_joins_to_the_other_side() {
        let repo = Type::Struct {
            pkg: "main".into(),
            name: "Repo".into(),
            local: None,
            args: Vec::new(),
        };
        let check = proc_type(&[("dir", Type::String)], vec![Type::Bool]);
        for ty in [
            Type::Int,
            Type::optional(Type::String),
            list(repo),
            check,
            Type::Scope,
            Type::Unknown,
        ] {
            assert!(Type::Never.fits(&ty), "{ty}");
            assert_eq!(Type::Never.join(&ty), Some(ty.clone()), "{ty}");
            assert_eq!(ty.join(&Type::Never), Some(ty.clone()), "{ty}");
        }
        assert!(!Type::Int.fits(&Type::Never) && !Type::optional(Type::Int).fits(&Type::Never));
        assert!(Type::Never.fits(&Type::Never));
        assert_eq!(Type::optional(Type::Never), Type::Never);
        assert!(Type::Never.ordered() && Type::Never.interpolates() && Type::Never.comparable());
        assert_eq!(Type::Never.to_string(), "!");
        assert_eq!(with_article(&Type::Never), "a !");
        let die = proc_type(&[("msg", Type::String)], vec![Type::Never]);
        assert_eq!(die.to_string(), "proc(msg: str) -> !");
        let bail = proc_type(&[("msg", Type::String)], vec![Type::Bool]);
        assert!(die.fits(&die) && !die.fits(&bail) && !bail.fits(&die));
    }

    #[test]
    fn a_daemon_compares_but_neither_interpolates_nor_orders() {
        // A handle: two name one daemon when they are equal, and it never shows in text,
        // which would carry its password.
        let daemon = Type::afkd("Daemon").unwrap();
        assert_eq!(daemon, Type::Daemon);
        assert!(daemon.comparable() && Type::optional(Type::Daemon).comparable());
        assert!(!daemon.interpolates() && !daemon.ordered());
        assert_eq!(with_article(&daemon), "an afkd.Daemon");
        assert!(!Type::Daemon.fits(&Type::String) && !Type::String.fits(&Type::Daemon));
    }

    #[test]
    fn every_afkd_type_round_trips_through_its_name() {
        for name in AFKD_TYPES.map(|doc| doc.name) {
            let ty = Type::afkd(name).unwrap_or_else(|| panic!("afkd.{name} is not mapped"));
            assert_eq!(ty.to_string(), format!("afkd.{name}"));
        }
        assert_eq!(
            Type::afkd("Daemon_Error"),
            Some(Type::Error(ErrorOf::Daemon))
        );
        assert_eq!(Type::afkd("Error"), Some(Type::Error(ErrorOf::Std("afkd"))));
        assert_eq!(Type::afkd("Servce"), None);
        assert_eq!(Type::afkd("Webhook_Request"), None);
        for retired in ["Agent", "Reply", "Claude_Reply", "Codex_Reply"] {
            assert_eq!(Type::afkd(retired), None, "afkd.{retired}");
        }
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
            builtin_field(&Type::Error(ErrorOf::Std("fs")), "code").map(|(ty, _)| ty),
            Some(None)
        );
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Daemon), "service"),
            Some((Some(Type::String), &DAEMON_ERROR_FIELDS[..]))
        );
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Std("git")), "path").map(|(ty, _)| ty),
            Some(None)
        );
        // A csv error says where its fault starts in numbers a program can count with.
        let csv = Type::Error(ErrorOf::Std("csv"));
        for (field, ty) in [
            ("message", Some(Type::String)),
            ("line", Some(Type::Int)),
            ("column", Some(Type::Int)),
            ("path", None),
        ] {
            assert_eq!(
                builtin_field(&csv, field),
                Some((ty, &CSV_ERROR_FIELDS[..])),
                "csv.Error.{field}"
            );
        }
        assert_eq!(
            builtin_field(&Type::ProcessResult, "stdout"),
            Some((Some(Type::String), &PROCESS_RESULT_FIELDS[..]))
        );
        assert_eq!(
            builtin_field(&Type::ProcessResult, "code"),
            Some((None, &PROCESS_RESULT_FIELDS[..]))
        );
    }

    #[test]
    fn a_time_compares_and_orders_but_neither_interpolates_nor_has_fields() {
        let time = Type::Time;
        assert!(time.comparable() && time.ordered() && !time.interpolates());
        assert!(list(Type::Time).comparable() && !list(Type::Time).ordered());
        assert!(!Type::optional(Type::Time).ordered());
        assert!(!Type::optional(Type::Time).interpolates());
        assert!(!time.fits(&Type::Int) && !Type::Int.fits(&time));
        assert!(!time.fits(&Type::Duration) && !Type::Duration.fits(&time));
        assert_eq!(builtin_field(&time, "year"), None);
    }

    #[test]
    fn an_http_response_has_a_status_headers_and_a_body() {
        let resp = Type::HttpResponse;
        assert_eq!(resp.to_string(), "net.Http_Response");
        assert_eq!(with_article(&resp), "a net.Http_Response");
        assert!(!resp.comparable() && !resp.interpolates());
        for (field, ty) in [
            ("status", Some(Type::Int)),
            (
                "headers",
                Some(Type::Map(Box::new(Type::String), Box::new(Type::String))),
            ),
            ("body", Some(Type::String)),
            ("code", None),
        ] {
            assert_eq!(
                builtin_field(&resp, field),
                Some((ty, &HTTP_RESPONSE_FIELDS[..])),
                "net.Http_Response.{field}"
            );
        }
        let error = Type::Error(ErrorOf::Http);
        assert_eq!(builtin_field(&error, "url").map(|(ty, _)| ty), Some(None));
        assert_eq!(
            builtin_field(&error, "message"),
            Some((Some(Type::String), &ERROR_FIELDS[..]))
        );
    }

    #[test]
    fn an_fs_stat_has_a_size_a_modified_and_a_changed_time_and_its_kind() {
        let stat = Type::FsStat;
        assert_eq!(stat.to_string(), "fs.Stat");
        assert_eq!(with_article(&stat), "an fs.Stat");
        assert!(!stat.comparable() && !stat.interpolates());
        for (field, ty) in [
            ("size", Some(Type::Int)),
            ("modified", Some(Type::Time)),
            ("changed", Some(Type::Time)),
            ("is_file", Some(Type::Bool)),
            ("is_dir", Some(Type::Bool)),
            ("is_link", Some(Type::Bool)),
            ("mode", None),
        ] {
            assert_eq!(
                builtin_field(&stat, field),
                Some((ty, &FS_STAT_FIELDS[..])),
                "fs.Stat.{field}"
            );
        }
    }

    fn proc_type(params: &[(&str, Type)], rets: Vec<Type>) -> Type {
        sig(
            params.iter().map(|(n, t)| param(n, t.clone())).collect(),
            rets,
        )
    }

    fn sig(params: Vec<ProcParam>, rets: Vec<Type>) -> Type {
        Type::Proc(Arc::new(ProcSig { params, rets }))
    }

    /// A positional parameter a call must pass.
    fn param(name: &str, ty: Type) -> ProcParam {
        ProcParam {
            name: name.to_owned(),
            ty,
            mutable: false,
            named_only: false,
            optional: false,
        }
    }

    /// `mut`: the parameter is the caller's variable.
    fn mutable(param: ProcParam) -> ProcParam {
        ProcParam {
            mutable: true,
            ..param
        }
    }

    /// `= _`: the parameter may be left out.
    fn marked(param: ProcParam) -> ProcParam {
        ProcParam {
            optional: true,
            ..param
        }
    }

    /// `~`: the parameter is passed by name.
    fn named(param: ProcParam) -> ProcParam {
        ProcParam {
            named_only: true,
            ..param
        }
    }

    #[test]
    fn a_proc_type_marks_its_mut_parameters() {
        let list_of_str = list(Type::String);
        let plain = sig(vec![param("xs", list_of_str.clone())], vec![]);
        let marked = sig(vec![mutable(param("xs", list_of_str))], vec![]);
        assert!(!marked.fits(&plain) && !plain.fits(&marked));
        let (Type::Proc(plain_sig), Type::Proc(marked_sig)) = (&plain, &marked) else {
            panic!("proc types");
        };
        assert!(!marked_sig.same(plain_sig) && !plain_sig.same(marked_sig));
        assert_ne!(plain, marked);
        assert_eq!(plain.join(&marked), None);
        assert!(marked.fits(&marked) && marked_sig.same(marked_sig));
        assert_eq!(marked.to_string(), "proc(mut xs: list[str])");
        assert_eq!(plain.to_string(), "proc(xs: list[str])");
    }

    #[test]
    fn proc_types_are_their_types_whatever_their_names() {
        let by_a = proc_type(&[("a", Type::Int)], vec![Type::Bool]);
        let by_b = proc_type(&[("b", Type::Int)], vec![Type::Bool]);
        assert_eq!(by_a, by_b);
        assert!(by_a.fits(&by_b) && by_b.fits(&by_a));
        assert_eq!(by_a.join(&by_b), Some(by_a.clone()));
        for other in [
            proc_type(&[("a", Type::String)], vec![Type::Bool]),
            proc_type(&[("a", Type::Int), ("b", Type::Int)], vec![Type::Bool]),
            proc_type(&[("a", Type::Int)], vec![]),
            proc_type(&[("a", Type::Int)], vec![Type::Bool, Type::Int]),
            // No variance: an `int` parameter is no `int?` one, either way round.
            proc_type(&[("a", Type::optional(Type::Int))], vec![Type::Bool]),
            proc_type(&[("a", Type::Int)], vec![Type::optional(Type::Bool)]),
        ] {
            assert!(!by_a.fits(&other) && !other.fits(&by_a), "{other}");
            assert_eq!(by_a.join(&other), None, "{other}");
        }
        // An already reported part adds no mismatch.
        assert!(proc_type(&[("a", Type::Unknown)], vec![Type::Bool]).fits(&by_a));
        assert!(by_a.fits(&Type::optional(by_b.clone())));
        assert!(!Type::optional(by_a.clone()).fits(&by_b));
        assert!(!by_a.comparable() && !by_a.interpolates() && !by_a.ordered());
        assert!(!Type::optional(by_a.clone()).comparable());
        assert!(!list(by_a.clone()).comparable());
    }

    #[test]
    fn a_proc_type_counts_named_only_names_and_what_may_be_left_out() {
        let retry = |cmd: &str, tries: &str, pause: &str, pace: &str| {
            sig(
                vec![
                    param(cmd, Type::String),
                    marked(param(tries, Type::Int)),
                    named(marked(param(pause, Type::Duration))),
                    named(param(pace, Type::Int)),
                ],
                vec![Type::Bool],
            )
        };
        let written = retry("cmd", "tries", "pause", "pace");
        assert_eq!(
            written.to_string(),
            "proc(cmd: str, tries: int = _, ~pause: duration = _, ~pace: int) -> bool"
        );
        // A positional parameter's name never counts.
        assert_eq!(written, retry("c", "t", "pause", "pace"));
        // The named-only ones match by name, in any order.
        let reordered = sig(
            vec![
                param("c", Type::String),
                marked(param("t", Type::Int)),
                named(param("pace", Type::Int)),
                named(marked(param("pause", Type::Duration))),
            ],
            vec![Type::Bool],
        );
        assert_eq!(written, reordered);
        assert!(written.fits(&reordered) && reordered.fits(&written));
        // A named-only one's name counts, and so does its `~`.
        for other in [
            retry("cmd", "tries", "pase", "pace"),
            sig(
                vec![
                    param("cmd", Type::String),
                    marked(param("tries", Type::Int)),
                    marked(param("pause", Type::Duration)),
                    named(param("pace", Type::Int)),
                ],
                vec![Type::Bool],
            ),
        ] {
            assert_ne!(written, other, "{other}");
            assert!(!written.fits(&other) && !other.fits(&written), "{other}");
            assert_eq!(written.join(&other), None, "{other}");
        }
        // What may be left out is part of the type, and fits one way: a type that leaves
        // out more stands where one that leaves out less is wanted, never the other way.
        let strict = sig(
            vec![
                param("cmd", Type::String),
                param("tries", Type::Int),
                named(marked(param("pause", Type::Duration))),
                named(param("pace", Type::Int)),
            ],
            vec![Type::Bool],
        );
        assert_ne!(written, strict);
        assert!(written.fits(&strict) && !strict.fits(&written));
        assert_eq!(written.join(&strict), Some(strict.clone()));
        assert_eq!(strict.join(&written), Some(strict.clone()));
        let (Type::Proc(have), Type::Proc(want)) = (&strict, &written) else {
            panic!("proc types");
        };
        let (found, marked) = have.unmet(want).expect("strict lacks the tries default");
        assert_eq!(
            (found.name.as_str(), marked.name.as_str()),
            ("tries", "tries")
        );
        assert!(want.unmet(have).is_none());
    }

    #[test]
    fn proc_types_display_as_fmt_prints_them() {
        // One spelling of each shape, which `afkd fmt` keeps and the checker's messages
        // write the same: `?` binds to the nearest type.
        for written in [
            "proc()",
            "proc(dir: str) -> bool",
            "proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool",
            "proc(~via: str) -> str",
            "proc() -> proc(x: int) -> bool",
            "proc()?",
            "proc() -> bool?",
            "(proc() -> bool)?",
            "proc() -> (proc() -> bool)?",
            "list[(proc(dir: str) -> bool)?]",
        ] {
            let src = format!("p :: proc(t: {written}) {{}}\n");
            assert_eq!(
                crate::format(&src, crate::agent::fixture()).as_deref(),
                Ok(src.as_str()),
                "fmt keeps {written}"
            );
            let parsed = crate::parse(&src, crate::agent::fixture());
            let ast::Item::Decl(decl) = &parsed.file.items[0] else {
                panic!("a declaration");
            };
            let ast::DeclValue::Proc(proc) = &decl.value else {
                panic!("a proc");
            };
            let ty = proc.params[0].ty.as_ref().expect("typed");
            assert_eq!(
                Type::from_ast(ty, &|_, _| Type::Unknown).to_string(),
                written
            );
        }
        // A proc type that returns several values is written bare, and only as an alias's
        // whole value: nested anywhere else it returns one type.
        for written in [
            "proc() -> int, str",
            "proc(a: int, names: list[str]) -> int, str",
            "proc() -> int, list[str], proc() -> int",
            "proc() -> int, (proc() -> bool)?",
        ] {
            let src = format!("P :: {written}\n");
            assert_eq!(
                crate::format(&src, crate::agent::fixture()).as_deref(),
                Ok(src.as_str()),
                "fmt keeps {written}"
            );
            let parsed = crate::parse(&src, crate::agent::fixture());
            let ast::Item::Decl(decl) = &parsed.file.items[0] else {
                panic!("a declaration");
            };
            let ast::DeclValue::Alias(alias) = &decl.value else {
                panic!("an alias");
            };
            assert_eq!(
                Type::from_ast(&alias.ty, &|_, _| Type::Unknown).to_string(),
                written
            );
        }
    }

    /// The type a test names `name` with, the types `args` in brackets after it: the claude
    /// and codex agent and session types, a plugin kind's agent type, and `Unknown` for any
    /// other.
    fn agent_types(name: &ast::QName, args: Vec<Type>) -> Type {
        let named = agent_type(name);
        if args.is_empty() {
            named
        } else {
            named.applied(args)
        }
    }

    /// The type [`agent_types`] names `name` with alone.
    fn agent_type(name: &ast::QName) -> Type {
        let segments: Vec<&str> = name.segments.iter().map(|s| s.name.as_str()).collect();
        let kind = match segments[0] {
            "claude" => claude_kind(),
            "codex" => codex_kind(),
            "kanban" if segments[1] == "Fast_Agent" => return Type::agent(fast()),
            _ => return Type::Unknown,
        };
        match segments[1] {
            "Agent" => Type::agent(kind),
            "Session" => Type::session(kind),
            _ => Type::Unknown,
        }
    }

    /// The checked type of the type `written` as a proc's parameter, and the source that
    /// declares it.
    fn written_param(written: &str) -> (String, Type) {
        let src = format!("p :: proc(t: {written}) {{}}\n");
        let parsed = crate::parse(&src, crate::agent::fixture());
        let ast::Item::Decl(decl) = &parsed.file.items[0] else {
            panic!("a declaration");
        };
        let ast::DeclValue::Proc(proc) = &decl.value else {
            panic!("a proc");
        };
        let ty = proc.params[0].ty.as_ref().expect("typed");
        let checked = Type::from_ast(ty, &agent_types);
        (src, checked)
    }

    #[test]
    fn a_written_reply_type_reads_as_messages_print_it() {
        // One spelling of each shape, which `afkd fmt` keeps and the checker's messages
        // write the same: the reply type in brackets takes a `?` of its own, and so does
        // the type the brackets close.
        for written in [
            "claude.Agent[list[int]]",
            "codex.Session[int?]",
            "claude.Session[list[bool]]?",
            "list[codex.Agent[map[str, int]]?]",
            "proc() -> claude.Agent[int]",
            "map[str, claude.Session[list[map[str, bool?]]]]",
        ] {
            let (src, checked) = written_param(written);
            assert_eq!(
                crate::format(&src, crate::agent::fixture()).as_deref(),
                Ok(src.as_str()),
                "fmt keeps {written}"
            );
            assert_eq!(checked.to_string(), written);
        }
        // `[str]` is the text agent, which the bare name writes.
        assert_eq!(
            written_param("claude.Agent[str]").1,
            Type::agent(claude_kind())
        );
        assert_eq!(
            written_param("codex.Session[str]").1,
            Type::session(codex_kind())
        );
        // A plugin kind's agent and any other type have no reply type to write.
        assert_eq!(written_param("kanban.Fast_Agent[int]").1, Type::Unknown);
        assert_eq!(written_param("Repo[int]").1, Type::Unknown);
        assert_eq!(written_param("list[Repo[int]]").1, list(Type::Unknown));
    }

    #[test]
    fn an_agents_fields_follow_its_kind() {
        assert_eq!(agent_field(&claude_kind(), "cost"), Some(Type::Float));
        assert_eq!(agent_field(&claude_kind(), "turns"), Some(Type::Int));
        assert_eq!(
            agent_field(&claude_kind(), "duration"),
            Some(Type::Duration)
        );
        assert_eq!(agent_field(&codex_kind(), "cost"), None);
        assert_eq!(agent_field(&codex_kind(), "turns"), Some(Type::Int));
        assert_eq!(agent_field(&codex_kind(), "duration"), Some(Type::Duration));
        assert_eq!(agent_field(&fast(), "cost"), None);
        assert_eq!(agent_field(&fast(), "turns"), None);
        assert_eq!(agent_field(&fast(), "duration"), Some(Type::Duration));
        for kind in [claude_kind(), codex_kind(), fast()] {
            assert_eq!(agent_field(&kind, "value"), None, "{kind:?}");
            assert_eq!(agent_field(&kind, "name"), None, "{kind:?}");
        }
        assert_eq!(agent_fields(&codex_kind()), ["turns", "duration"]);
        assert_eq!(agent_fields(&fast()), ["duration"]);
    }

    #[test]
    fn a_failure_is_an_error_of_the_values_own_domain() {
        // An outcome, which a hook is handed, carries its failure as its `error`; a process
        // result, a call's `Ok`, has none, its failure being the call's `Err`.
        assert_eq!(
            builtin_field(&Type::Outcome, "error").map(|(ty, _)| ty),
            Some(Some(Type::optional(Type::Error(ErrorOf::Std("afkd")))))
        );
        assert_eq!(
            builtin_field(&Type::ProcessResult, "error").map(|(ty, _)| ty),
            Some(None)
        );
        assert_eq!(
            builtin_field(&Type::Outcome, "ok").map(|(ty, _)| ty),
            Some(None)
        );
        assert!(failure_field(&Type::Outcome));
        assert!(!failure_field(&Type::ProcessResult));
        assert!(!failure_field(&Type::reply(fast())));
        assert!(!failure_field(&Type::Error(ErrorOf::Process)));
        // A process's error carries its exit status and its output; every other one only
        // its message.
        let process = Type::Error(ErrorOf::Process);
        assert_eq!(
            builtin_field(&process, "code"),
            Some((Some(Type::Int), &PROCESS_ERROR_FIELDS[..]))
        );
        for (field, ty) in [
            ("message", Type::String),
            ("stdout", Type::String),
            ("stderr", Type::String),
            ("duration", Type::Duration),
        ] {
            assert_eq!(
                builtin_field(&process, field).map(|(ty, _)| ty),
                Some(Some(ty)),
                "{field}"
            );
        }
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Std("afkd")), "code"),
            Some((None, &ERROR_FIELDS[..]))
        );
        assert_eq!(
            builtin_field(&Type::Error(ErrorOf::Std("claude")), "message").map(|(ty, _)| ty),
            Some(Some(Type::String))
        );
        assert_eq!(process.to_string(), "afkd.Process_Error");
        assert_eq!(Type::Error(ErrorOf::Std("afkd")).to_string(), "afkd.Error");
        assert_eq!(
            Type::Error(ErrorOf::Std("claude")).to_string(),
            "claude.Error"
        );
        assert_eq!(
            with_article(&Type::optional(process.clone())),
            "an afkd.Process_Error?"
        );
        assert!(!process.fits(&Type::Error(ErrorOf::Std("afkd"))));
        assert!(!process.comparable() && !process.interpolates());
    }

    /// The type parameter `name` of the proc `owner`, at `index`.
    fn var(owner: (FileId, usize), name: &str, index: usize) -> Type {
        Type::Var(Arc::new(TypeVar {
            name: name.into(),
            owner,
            index,
            proc: "first".into(),
        }))
    }

    #[test]
    fn unify_reads_a_type_parameter_off_what_stands_where_it_stands() {
        let owner = (FileId::at(0), 10);
        let (t, u) = (var(owner, "T", 0), var(owner, "U", 1));
        let read = |pattern: &Type, actual: &Type| {
            let mut types = vec![None, None];
            unify(pattern, actual, owner, &mut types);
            types
        };
        let map = |item| Type::Map(Box::new(Type::String), Box::new(item));
        assert_eq!(
            read(&list(map(t.clone())), &list(map(Type::String))),
            [Some(Type::String), None],
            "through a list of maps"
        );
        // A map's value is read, and its key, which a written type never makes a parameter,
        // reads nothing of it.
        let target = user_enum("main", "Target", &["Staging", "Production"]);
        assert_eq!(
            read(
                &Type::Map(Box::new(Type::String), Box::new(t.clone())),
                &Type::Map(Box::new(target), Box::new(list(Type::Int)))
            ),
            [Some(list(Type::Int)), None],
            "off a map's value"
        );
        // A `T?` reads a plain type and an optional's `T` alike, a `T` an optional whole.
        let maybe_t = Type::optional(t.clone());
        assert_eq!(read(&maybe_t, &Type::Int)[0], Some(Type::Int));
        assert_eq!(
            read(&maybe_t, &Type::optional(Type::Int))[0],
            Some(Type::Int)
        );
        assert_eq!(
            read(&t, &Type::optional(Type::Int))[0],
            Some(Type::optional(Type::Int))
        );
        // `nil`, an `Unknown` and a type of another shape read nothing.
        assert_eq!(read(&maybe_t, &Type::Nil)[0], None);
        assert_eq!(read(&t, &Type::Unknown)[0], None);
        assert_eq!(read(&list(t.clone()), &Type::String)[0], None);
        // A proc type's positional parameters read in order, its named-only ones by name.
        let param = |name: &str, ty: Type, named_only| ProcParam {
            name: name.into(),
            ty,
            mutable: false,
            named_only,
            optional: false,
        };
        let sig = |params, rets| Type::Proc(Arc::new(ProcSig { params, rets }));
        let pattern = sig(
            vec![param("x", t.clone(), false), param("by", u.clone(), true)],
            vec![list(t.clone())],
        );
        let actual = sig(
            vec![
                param("text", Type::String, false),
                param("by", Type::Int, true),
            ],
            vec![list(Type::String)],
        );
        assert_eq!(
            read(&pattern, &actual),
            [Some(Type::String), Some(Type::Int)]
        );
        // What is read first stands, and a conflict is the fit's to report.
        let mut types = vec![Some(Type::Int), None];
        unify(&list(t.clone()), &list(Type::String), owner, &mut types);
        assert_eq!(types[0], Some(Type::Int));
        assert!(!list(Type::String).fits(&list(t.clone()).subst(owner, &types)));
        // Another proc's type parameter is read as nothing but itself.
        let other = var((FileId::at(0), 40), "T", 0);
        assert_eq!(read(&other, &Type::Int), [None, None]);
    }

    #[test]
    fn subst_replaces_only_the_type_parameters_given() {
        let owner = (FileId::at(0), 10);
        let (t, u) = (var(owner, "T", 0), var(owner, "U", 1));
        let ty = Type::Result(
            Box::new(list(Type::optional(t.clone()))),
            Box::new(u.clone()),
        );
        // A `T?` given a `str?` is one optional.
        let types = [Some(Type::optional(Type::String)), None];
        assert_eq!(ty.subst(owner, &types).to_string(), "result[list[str?], U]");
        assert!(ty.has_vars_of(owner));
        let all = [Some(Type::Int), Some(Type::Bool)];
        assert!(!ty.subst(owner, &all).has_vars_of(owner));
        // A type parameter fits only itself, and neither compares, orders nor interpolates.
        assert!(t.fits(&t) && !t.fits(&u) && !Type::Int.fits(&t));
        assert!(!t.comparable() && !t.ordered() && !t.interpolates());
    }

    #[test]
    fn var_owner_names_the_proc_of_a_type_parameter_anywhere_in_a_type() {
        let owner = (FileId::at(0), 10);
        let t = var(owner, "T", 0);
        assert_eq!(t.var_owner(), Some(owner));
        let in_a_proc = Type::Proc(Arc::new(ProcSig {
            params: vec![ProcParam {
                name: "x".to_owned(),
                ty: Type::Int,
                mutable: false,
                named_only: false,
                optional: false,
            }],
            rets: vec![Type::Result(Box::new(list(t)), Box::new(Type::String))],
        }));
        assert_eq!(in_a_proc.var_owner(), Some(owner));
        assert_eq!(list(Type::optional(Type::String)).var_owner(), None);
    }

    #[test]
    fn a_type_holds_its_deepest_part_one_level_deeper() {
        // `int` is one level, and each list, map, optional, result, proc type and reply one
        // more than the deepest type it holds.
        assert!(!Type::Int.holds_deeper_than(1));
        assert!(Type::Int.holds_deeper_than(0));
        let mut ty = Type::Int;
        for _ in 1..32 {
            ty = list(ty);
        }
        assert!(!ty.holds_deeper_than(32), "{ty} is 32 levels");
        assert!(list(ty.clone()).holds_deeper_than(32));
        let error_side = Type::Result(Box::new(Type::Int), Box::new(list(list(Type::Int))));
        assert!(error_side.holds_deeper_than(3) && !error_side.holds_deeper_than(4));
        let returned = Type::Proc(Arc::new(ProcSig {
            params: Vec::new(),
            rets: vec![Type::optional(list(Type::String))],
        }));
        assert!(returned.holds_deeper_than(3) && !returned.holds_deeper_than(4));
    }

    #[test]
    fn a_generic_struct_carries_its_types_and_matches_them_exactly() {
        // reference §2.5: `Box[T]` is written and compared with its types, which a type
        // parameter stands in for and `unify` reads, and which match exactly, as a proc
        // type's parameter types do.
        let boxed = |ty: Type| Type::Struct {
            pkg: "main".into(),
            name: "Box".into(),
            local: None,
            args: vec![ty],
        };
        assert_eq!(boxed(list(Type::String)).to_string(), "Box[list[str]]");
        assert!(boxed(Type::Int).fits(&boxed(Type::Int)));
        assert!(!boxed(Type::Int).fits(&boxed(Type::optional(Type::Int))));
        assert!(!boxed(Type::optional(Type::Int)).fits(&boxed(Type::Int)));
        assert!(boxed(Type::Unknown).fits(&boxed(Type::Int)));
        assert_eq!(
            boxed(Type::Int).join(&boxed(Type::Int)),
            Some(boxed(Type::Int))
        );
        assert_eq!(
            boxed(Type::Int).join(&boxed(Type::optional(Type::Int))),
            None
        );
        let owner = (FileId::at(0), 10);
        let t = var(owner, "T", 0);
        assert_eq!(boxed(t.clone()).var_owner(), Some(owner));
        assert_eq!(
            boxed(t.clone()).subst(owner, &[Some(Type::Int)]),
            boxed(Type::Int)
        );
        let mut types = [None];
        unify(&boxed(t), &boxed(Type::String), owner, &mut types);
        assert_eq!(types, [Some(Type::String)]);
        assert!(boxed(Type::Int).holds_deeper_than(1) && !boxed(Type::Int).holds_deeper_than(2));
        assert!(boxed(Type::Int).holds_more_than(1) && !boxed(Type::Int).holds_more_than(2));
    }

    #[test]
    fn a_deeply_nested_type_matches_in_one_walk() {
        // Matching one struct's types, or a proc type's, walks each level once: asking `fits`
        // both ways at every level would take 2^64 steps here and hang the suite.
        let boxed = |ty: Type| Type::Struct {
            pkg: "main".into(),
            name: "Box".into(),
            local: None,
            args: vec![ty],
        };
        let passed = |ty: Type| proc_type(&[("f", ty)], Vec::new());
        let (mut deep_box, mut deep_proc) = (Type::Int, Type::Int);
        for _ in 0..64 {
            deep_box = boxed(deep_box);
            deep_proc = passed(deep_proc);
        }
        assert!(deep_box.fits(&deep_box) && deep_proc.fits(&deep_proc));
        assert_eq!(deep_box.join(&deep_box), Some(deep_box.clone()));
        assert!(!deep_box.fits(&boxed(deep_box.clone())));
    }

    #[test]
    fn a_type_is_made_of_itself_and_every_type_it_holds() {
        // A type that holds `T` twice doubles with each level while it nests one deeper, so
        // its size is bounded apart from its depth.
        assert!(!Type::Int.holds_more_than(1) && Type::Int.holds_more_than(0));
        let pair = Type::Result(Box::new(list(Type::Int)), Box::new(Type::String));
        assert!(!pair.holds_more_than(4) && pair.holds_more_than(3));
        let mut ty = Type::Int;
        for _ in 0..20 {
            ty = Type::Proc(Arc::new(ProcSig {
                params: vec![ProcParam {
                    name: "y".to_owned(),
                    ty: ty.clone(),
                    mutable: false,
                    named_only: false,
                    optional: false,
                }],
                rets: vec![ty],
            }));
        }
        // 2^21 - 1 types, counted no further than the bound.
        assert!(ty.holds_more_than(256));
        assert!(!ty.holds_deeper_than(32));
    }

    #[test]
    fn a_type_nests_as_a_value_of_it_would() {
        let list = |item| Type::List(Box::new(item));
        let map = |item| Type::Map(Box::new(Type::String), Box::new(item));
        // The depth of each type: a list is one more than its item and a map one more than
        // its value, its key a leaf, an optional as deep as its `T`, anything else one.
        let rows = [
            (1, Type::Int),
            (1, Type::optional(Type::String)),
            (1, user_enum("main", "Target", &["Staging"])),
            (2, list(Type::Int)),
            (3, list(map(Type::Bool))),
            (3, Type::optional(list(Type::optional(list(Type::Int))))),
        ];
        for (depth, ty) in rows {
            assert!(!ty.nests_deeper_than(depth), "{ty} is {depth} deep");
            assert!(ty.nests_deeper_than(depth - 1), "{ty} is {depth} deep");
        }
        assert!(!Type::Int.holds_unknown());
        assert!(!list(Type::optional(Type::Duration)).holds_unknown());
        assert!(map(list(Type::Unknown)).holds_unknown());
        assert!(Type::optional(list(Type::Unknown)).holds_unknown());
    }
}
