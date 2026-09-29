//! The types the checker gives expressions (lang-v2 §5.1), and how they relate.
//!
//! [`Type`] is the checked type, which is richer than the written one of
//! [`ast::Type`]: it also covers what only a local can hold, `result`, `reply` and
//! `scope`, and [`Type::Unknown`], the type of whatever is already reported or not
//! typeable in this checker (a plugin's members, a setting's bare enum word).
//! `Unknown` fits everywhere, so it only ever silences a report, never adds one.
//!
//! What a slot's parameters carry (§12.6, §14.7) is [`Type::Run`], [`Type::Outcome`],
//! [`Type::WebhookRequest`] and a plugin's [`Type::Handle`]. Their names here are
//! provisional: the types card moves every built-in type into `afkd`, and a plugin's
//! manifest names its handle types and their fields.
//!
//! Decisions the spec leaves to the checker:
//! - **Choices.** A choice value is a string (§5.2): a choice fits `string` and a
//!   narrower choice, while a plain `string` fits no choice.
//! - **Collections are covariant.** `list[a|b]` fits `list[string]`: values are
//!   copied on assignment and call (§5.6), so nothing can write a wider item back.
//! - **Agent kinds narrow.** `agent(claude)` fits `agent`, which exposes only the
//!   reply fields every kind has (§9.3).

use std::collections::BTreeSet;
use std::fmt;

use crate::ast::{self, TypeKind};
use crate::diag::Span;
use crate::package::FileId;

/// A checked type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    /// `int`
    Int,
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
    /// `"a" | "b"`: one of these strings.
    Choice(BTreeSet<String>),
    /// `agent(kind)`, the kind as written (`claude`, `kanban.fast`), or any agent.
    Agent(Option<String>),
    /// `sandbox`
    Sandbox,
    /// `queue`
    Queue,
    /// `service`
    Service,
    /// `afkd.Run`: what a run slot's first parameter holds (§14.7).
    Run,
    /// `afkd.Outcome`: how a run ended, for a post-run hook (§13.8).
    Outcome,
    /// `afkd.Webhook_Request`: what a webhook's `on_run` receives (§13.6).
    WebhookRequest,
    /// A plugin's handle type, such as `kanban.Card`: opaque, its fields open until the
    /// manifest declares them.
    Handle {
        /// The plugin's install name, `@scope/name`.
        install: String,
        /// The type's name: `Card`.
        name: String,
    },
    /// What a command-like call returns (§5.4).
    Result,
    /// What a send to an agent of the kind returns (§9.3), or to any agent.
    Reply(Option<String>),
    /// What a withable returns, for `with` only (§15).
    Scope,
    /// Already reported, or not typeable here; fits everything.
    Unknown,
}

impl Type {
    /// The checked type of a written one, `named` giving a qualified type's.
    pub fn from_ast(ty: &ast::Type, named: &dyn Fn(&ast::QName) -> Type) -> Self {
        match &ty.kind {
            TypeKind::Int => Type::Int,
            TypeKind::Bool => Type::Bool,
            TypeKind::String => Type::String,
            TypeKind::Duration => Type::Duration,
            TypeKind::List(item) => Type::List(Box::new(Type::from_ast(item, named))),
            TypeKind::Map(item) => Type::Map(Box::new(Type::from_ast(item, named))),
            TypeKind::Choice(choices) => {
                Type::Choice(choices.iter().map(|c| c.value.clone()).collect())
            }
            TypeKind::Agent(kind) => Type::Agent(kind.as_ref().map(kind_text)),
            TypeKind::Sandbox => Type::Sandbox,
            TypeKind::Queue => Type::Queue,
            TypeKind::Service => Type::Service,
            TypeKind::Named(name) => named(name),
        }
    }

    /// Built-in type `afkd.<name>`, if it is one.
    pub fn afkd(name: &str) -> Option<Type> {
        Some(match name {
            "Run" => Type::Run,
            "Outcome" => Type::Outcome,
            "Webhook_Request" => Type::WebhookRequest,
            _ => return None,
        })
    }

    /// Whether a value of this type may stand where `expected` is wanted.
    pub fn fits(&self, expected: &Type) -> bool {
        match (self, expected) {
            (Type::Unknown, _) | (_, Type::Unknown) => true,
            (Type::Choice(actual), Type::Choice(expected)) => actual.is_subset(expected),
            (Type::Choice(_), Type::String) => true,
            (Type::Agent(_), Type::Agent(None)) | (Type::Reply(_), Type::Reply(None)) => true,
            (Type::List(actual), Type::List(expected))
            | (Type::Map(actual), Type::Map(expected)) => actual.fits(expected),
            (actual, expected) => actual == expected,
        }
    }

    /// The one type both `self` and `other` fit, for the items of a list or map and
    /// the two sides of a comparison; `None` when they have none.
    pub fn join(&self, other: &Type) -> Option<Type> {
        Some(match (self, other) {
            (Type::Unknown, other) | (other, Type::Unknown) => other.clone(),
            (a, b) if a == b => a.clone(),
            (Type::Choice(a), Type::Choice(b)) => Type::Choice(a.union(b).cloned().collect()),
            (Type::Choice(_), Type::String) | (Type::String, Type::Choice(_)) => Type::String,
            (Type::Agent(_), Type::Agent(_)) => Type::Agent(None),
            (Type::Reply(_), Type::Reply(_)) => Type::Reply(None),
            (Type::List(a), Type::List(b)) => Type::List(Box::new(a.join(b)?)),
            (Type::Map(a), Type::Map(b)) => Type::Map(Box::new(a.join(b)?)),
            _ => return None,
        })
    }

    /// Whether `==` and `!=` take two values of this type (§6.3).
    pub fn comparable(&self) -> bool {
        match self {
            Type::Result
            | Type::Reply(_)
            | Type::Scope
            | Type::Run
            | Type::Outcome
            | Type::WebhookRequest => false,
            Type::List(item) | Type::Map(item) => item.comparable(),
            _ => true,
        }
    }

    /// Whether `<`, `<=`, `>` and `>=` order values of this type (§6.3).
    pub fn ordered(&self) -> bool {
        matches!(
            self,
            Type::Int | Type::Duration | Type::String | Type::Choice(_) | Type::Unknown
        )
    }

    /// Whether `#{…}` takes a value of this type (§2.6).
    pub fn interpolates(&self) -> bool {
        matches!(
            self,
            Type::Int
                | Type::Bool
                | Type::String
                | Type::Choice(_)
                | Type::Duration
                | Type::Unknown
        )
    }

    /// Whether this is a string, of a choice or not.
    pub fn is_string(&self) -> bool {
        matches!(self, Type::String | Type::Choice(_))
    }
}

/// The §5.1 spelling: `list[string]`, `"a" | "b"`, `agent(claude)`, `reply`.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Int => f.write_str("int"),
            Type::Bool => f.write_str("bool"),
            Type::String => f.write_str("string"),
            Type::Duration => f.write_str("duration"),
            // An empty literal where no collection was expected.
            Type::List(item) if **item == Type::Unknown => f.write_str("list"),
            Type::Map(item) if **item == Type::Unknown => f.write_str("map"),
            Type::List(item) => write!(f, "list[{item}]"),
            Type::Map(item) => write!(f, "map[{item}]"),
            Type::Choice(choices) => {
                let choices: Vec<String> = choices.iter().map(|c| format!("\"{c}\"")).collect();
                f.write_str(&choices.join(" | "))
            }
            Type::Agent(None) => f.write_str("agent"),
            Type::Agent(Some(kind)) => write!(f, "agent({kind})"),
            Type::Sandbox => f.write_str("sandbox"),
            Type::Queue => f.write_str("queue"),
            Type::Service => f.write_str("service"),
            Type::Run => f.write_str("afkd.Run"),
            Type::Outcome => f.write_str("afkd.Outcome"),
            Type::WebhookRequest => f.write_str("afkd.Webhook_Request"),
            Type::Handle { install, name } => {
                let leaf = install.rsplit('/').next().unwrap_or(install);
                write!(f, "{leaf}.{name}")
            }
            Type::Result => f.write_str("result"),
            Type::Reply(None) => f.write_str("reply"),
            Type::Reply(Some(kind)) => write!(f, "reply({kind})"),
            Type::Scope => f.write_str("scope"),
            // Never shown: a mismatch with it is never reported.
            Type::Unknown => f.write_str("unknown"),
        }
    }
}

/// A kind as written, its segments joined with `.`.
pub(crate) fn kind_text(kind: &ast::QName) -> String {
    let segments: Vec<&str> = kind.segments.iter().map(|s| s.name.as_str()).collect();
    segments.join(".")
}

/// The fields of a `result` (§5.4).
pub(crate) const RESULT_FIELDS: [&str; 6] = ["ok", "code", "stdout", "stderr", "error", "duration"];

/// The type of `result` field `name`, if it has one.
pub(crate) fn result_field(name: &str) -> Option<Type> {
    Some(match name {
        "ok" => Type::Bool,
        "code" => Type::Int,
        "stdout" | "stderr" | "error" => Type::String,
        "duration" => Type::Duration,
        _ => return None,
    })
}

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
        Type::Result => (result_field(name), &RESULT_FIELDS),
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

/// A `reply` field as a kind reads it (§9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReplyField {
    /// The kind has it, of this type.
    Found(Type),
    /// Only the named kinds have it.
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

/// Field `name` of `reply(kind)`, or of `reply` for any agent when `kind` is `None`.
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
            "claude"
        } else {
            "claude and codex"
        }),
    }
}

/// Whether an agent kind is a plugin's rather than compiled in (§9.2).
fn is_plugin_kind(kind: &str) -> bool {
    !matches!(kind, "claude" | "codex")
}

/// What a call binds its arguments against: a proc's, a prelude function's or a std
/// function's parameters (§6.6, §8.1, §14).
#[derive(Debug, Clone)]
pub(crate) struct Signature {
    /// The parameters, in order.
    pub(crate) params: Vec<SigParam>,
    /// The return type; `None` returns nothing.
    pub(crate) ret: Option<Type>,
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
}

/// Whether a call may leave a parameter out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Presence {
    /// It must be passed.
    Required,
    /// It has a default.
    Default,
    /// A std parameter that is absent when left out (§14.1).
    Optional,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(items: &[&str]) -> Type {
        Type::Choice(items.iter().map(|s| s.to_string()).collect())
    }

    fn list(item: Type) -> Type {
        Type::List(Box::new(item))
    }

    #[test]
    fn a_choice_fits_a_wider_choice_and_a_string_but_not_the_reverse() {
        let verdict = choice(&["blocked", "approved", "rejected"]);
        assert!(choice(&["blocked"]).fits(&verdict));
        assert!(verdict.fits(&verdict));
        assert!(verdict.fits(&Type::String));
        assert!(!verdict.fits(&choice(&["blocked", "approved"])));
        assert!(!Type::String.fits(&verdict));
        assert!(list(choice(&["a"])).fits(&list(Type::String)));
        assert!(!list(Type::String).fits(&list(choice(&["a"]))));
    }

    #[test]
    fn agent_kinds_narrow_and_unknown_fits_everything() {
        let claude = Type::Agent(Some("claude".into()));
        assert!(claude.fits(&Type::Agent(None)));
        assert!(!Type::Agent(None).fits(&claude));
        assert!(!claude.fits(&Type::Agent(Some("kanban.fast".into()))));
        assert!(Type::Unknown.fits(&claude));
        assert!(Type::Result.fits(&Type::Unknown));
        assert!(!Type::Int.fits(&Type::Duration));
    }

    #[test]
    fn joins_widen_to_the_common_type() {
        assert_eq!(
            choice(&["a"]).join(&choice(&["b"])),
            Some(choice(&["a", "b"]))
        );
        assert_eq!(choice(&["a"]).join(&Type::String), Some(Type::String));
        assert_eq!(
            Type::Agent(Some("claude".into())).join(&Type::Agent(Some("codex".into()))),
            Some(Type::Agent(None))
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
        assert_eq!(
            choice(&["staging", "production", "日本"]).to_string(),
            r#""production" | "staging" | "日本""#
        );
        assert_eq!(
            Type::Agent(Some("kanban.fast".into())).to_string(),
            "agent(kanban.fast)"
        );
        assert_eq!(Type::Reply(None).to_string(), "reply");
        assert_eq!(Type::WebhookRequest.to_string(), "afkd.Webhook_Request");
        let card = Type::Handle {
            install: "@test/kanban".into(),
            name: "Card".into(),
        };
        assert_eq!(card.to_string(), "kanban.Card");
        assert_eq!(
            Type::Reply(Some("codex".into())).to_string(),
            "reply(codex)"
        );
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
        assert_eq!(Type::afkd("Service"), None);
        assert_eq!(
            builtin_field(&Type::Outcome, "duration"),
            Some((Some(Type::Duration), &OUTCOME_FIELDS[..]))
        );
        assert_eq!(
            builtin_field(&Type::Run, "cost").map(|(ty, _)| ty),
            Some(None)
        );
        assert_eq!(builtin_field(&card, "id"), None);
    }

    #[test]
    fn reply_fields_follow_the_kind() {
        assert_eq!(
            reply_field(Some("codex"), "turns"),
            ReplyField::Found(Type::Int)
        );
        assert_eq!(
            reply_field(Some("codex"), "cost"),
            ReplyField::NotForKind("claude")
        );
        assert_eq!(
            reply_field(None, "session"),
            ReplyField::NotForKind("claude and codex")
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
