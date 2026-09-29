//! Run-time values (lang-v2 §5): what a local holds, how a load-time
//! [`Value`] becomes one against a run, and how one is written into text.

use std::collections::BTreeMap;

use afkd_lang::ast::{BinaryOp, UnaryOp};
use afkd_lang::consts::{apply_binary, apply_unary, OpFault};
use afkd_lang::ir::DefRef;
use afkd_lang::{Deferred, Piece, Value};

use super::ms;
use crate::context::RunContext;

/// A value at run time. `Clone` is the deep copy §5.6 asks for: reading a local
/// yields its own copy, so nothing is shared between names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Val {
    Int(i64),
    Bool(bool),
    Str(String),
    /// Milliseconds.
    Duration(i64),
    List(Vec<Val>),
    /// In byte-wise key order.
    Map(BTreeMap<String, Val>),
    /// What `sh(...)` or another fallible std function returned (§5.4).
    Result(Box<CallResult>),
    /// What an agent send returned (§9.3).
    Reply(Box<Reply>),
    /// A definition, by identity: `self`, a service, an agent.
    Def(DefRef),
    /// What a proc with no `-> T` and `delete_key` return.
    Unit,
}

/// A `result` (§5.4), plus the message its failure fails the run with when nothing
/// uses it (§7.9).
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

/// A `reply` (§9.3), plus the message its failure fails the run with when nothing uses
/// it (§7.9).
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
}

impl Val {
    /// `value` against the run `ctx`: a deferred `run.*` in it resolved (§19.2).
    pub(crate) fn from_value(value: &Value, ctx: &RunContext) -> Result<Val, String> {
        Ok(match value {
            Value::Int(v) => Val::Int(*v),
            Value::Bool(v) => Val::Bool(*v),
            Value::Str(v) => Val::Str(v.clone()),
            Value::Duration(v) => Val::Duration(*v),
            Value::List(items) => Val::List(
                items
                    .iter()
                    .map(|item| Val::from_value(item, ctx))
                    .collect::<Result<_, _>>()?,
            ),
            Value::Map(entries) => Val::Map(
                entries
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), Val::from_value(v, ctx)?)))
                    .collect::<Result<_, String>>()?,
            ),
            Value::Deferred(deferred) => resolve(deferred, ctx)?,
        })
    }

    /// The load-time form of a value that holds only data, for the operators lang
    /// shares; `None` for a result, a reply, a definition or nothing.
    pub(crate) fn to_data(&self) -> Option<Value> {
        Some(match self {
            Val::Int(v) => Value::Int(*v),
            Val::Bool(v) => Value::Bool(*v),
            Val::Str(v) => Value::Str(v.clone()),
            Val::Duration(v) => Value::Duration(*v),
            Val::List(items) => Value::List(items.iter().map(Val::to_data).collect::<Option<_>>()?),
            Val::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|(k, v)| Some((k.clone(), v.to_data()?)))
                    .collect::<Option<_>>()?,
            ),
            Val::Result(_) | Val::Reply(_) | Val::Def(_) | Val::Unit => return None,
        })
    }

    /// The text `#{…}` inserts (§2.6): a string as is, an int in decimal, a bool as
    /// `true` or `false`, a duration in its largest whole unit.
    pub(crate) fn interp_text(&self) -> Result<String, String> {
        match self {
            Val::Int(_) | Val::Bool(_) | Val::Str(_) | Val::Duration(_) => self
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
            Val::Bool(_) => "a bool",
            Val::Str(_) => "a string",
            Val::Duration(_) => "a duration",
            Val::List(_) => "a list",
            Val::Map(_) => "a map",
            Val::Result(_) => "a result",
            Val::Reply(_) => "a reply",
            Val::Def(_) => "a definition",
            Val::Unit => "nothing",
        }
    }
}

/// `op operand` at run time, through the operator the constant evaluator applies.
pub(crate) fn unary(op: UnaryOp, operand: &Val, ctx: &RunContext) -> Result<Val, String> {
    let data = operand.to_data();
    let applied = data.map(|value| apply_unary(op, value));
    settle(applied, ctx, || {
        format!(
            "operator {} does not apply to {}",
            op.as_str(),
            operand.describe()
        )
    })
}

/// `lhs op rhs` at run time, `&&`, `||` and `??` aside: through the operator the
/// constant evaluator applies when both sides are data, and by value for `==`, `!=`
/// and `in` over anything else (a definition, a result).
pub(crate) fn binary(op: BinaryOp, lhs: &Val, rhs: &Val, ctx: &RunContext) -> Result<Val, String> {
    let applied = match (lhs.to_data(), rhs.to_data()) {
        (Some(l), Some(r)) => Some(apply_binary(op, l, r)),
        _ => match (op, rhs) {
            (BinaryOp::Eq, _) => return Ok(Val::Bool(lhs == rhs)),
            (BinaryOp::Ne, _) => return Ok(Val::Bool(lhs != rhs)),
            (BinaryOp::In, Val::List(items)) => return Ok(Val::Bool(items.contains(lhs))),
            _ => None,
        },
    };
    settle(applied, ctx, || {
        format!(
            "operator {} does not apply to {} and {}",
            op.as_str(),
            lhs.describe(),
            rhs.describe()
        )
    })
}

/// An operator's outcome as a value: its fault's own message, or `mismatch` for
/// operands of the wrong types, which the checker rules out.
fn settle(
    applied: Option<Result<Option<Value>, OpFault>>,
    ctx: &RunContext,
    mismatch: impl FnOnce() -> String,
) -> Result<Val, String> {
    match applied {
        Some(Ok(Some(value))) => Val::from_value(&value, ctx),
        Some(Err(fault)) => Err(fault.message().to_string()),
        Some(Ok(None)) | None => Err(mismatch()),
    }
}

/// A deferred value against the run `ctx` (§14.7, §19.2).
fn resolve(deferred: &Deferred, ctx: &RunContext) -> Result<Val, String> {
    match deferred {
        Deferred::Run(field) => run_field(field, ctx),
        Deferred::Interp(pieces) => {
            let mut text = String::new();
            for piece in pieces {
                match piece {
                    Piece::Text(t) => text.push_str(t),
                    Piece::Value(value) => {
                        text.push_str(&Val::from_value(value, ctx)?.interp_text()?)
                    }
                }
            }
            Ok(Val::Str(text))
        }
        Deferred::Unary(op, operand) => unary(*op, &Val::from_value(operand, ctx)?, ctx),
        // A `run.*` is never absent, so the left side is the value, and the right side
        // is never needed: it is not resolved, as `??` does not evaluate it in code.
        Deferred::Binary(BinaryOp::Coalesce, lhs, _) => Val::from_value(lhs, ctx),
        Deferred::Binary(op, lhs, rhs) => binary(
            *op,
            &Val::from_value(lhs, ctx)?,
            &Val::from_value(rhs, ctx)?,
            ctx,
        ),
    }
}

/// `run.<field>` for this run. The post-run fields read the deciding attempt's facts a
/// post-run hook's context carries (§14.7).
fn run_field(field: &str, ctx: &RunContext) -> Result<Val, String> {
    if let (Some(post_run), "duration" | "cost" | "turns") = (&ctx.post_run, field) {
        return Ok(match field {
            "duration" => Val::Duration(ms(post_run.duration)),
            "cost" => Val::Str(dollars(post_run.cost)),
            _ => Val::Int(i64::from(post_run.turns.unwrap_or(0))),
        });
    }
    match field {
        "scratch_dir" => Ok(Val::Str(ctx.scratch_dir.to_string_lossy().into_owned())),
        "id" => ctx
            .run_context_map()
            .remove("name")
            .map(Val::Str)
            .ok_or_else(|| "run.id: this run has no id".to_string()),
        "claim" => ctx
            .claim
            .clone()
            .map(Val::Str)
            .ok_or_else(|| "run.claim: this run claimed nothing".to_string()),
        other => Err(format!("run.{other} is only available in post-run hooks")),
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
