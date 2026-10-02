//! Expressions (lang-v2 §6): each evaluated to a [`Val`] in a frame, a runtime
//! failure (§6.2, §6.5) a located [`Fault`].

use std::collections::BTreeMap;
use std::env::VarError;

use afkd_lang::ast::BinaryOp;
use afkd_lang::ir::{Arg, Callee, Expr, Part};
use afkd_lang::Value;

use super::frame::{missing_key, not_passed, out_of_range, Frame};
use super::value::{binary, unary, CallResult, Val};
use super::{ms, self_ref, Evaluator, Fault};
use crate::context::RunContext;

impl Evaluator<'_, '_> {
    /// `expr`'s value.
    pub(super) fn eval(
        &self,
        frame: &mut Frame,
        expr: &Expr,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        match self.eval_absent(frame, expr, false, ctx)? {
            Some(value) => Ok(value),
            // Only `absent_ok` lets a value be absent.
            None => Err(frame.fault("the value is absent")),
        }
    }

    /// `expr`'s value, which may be absent (`None`) when `absent_ok`: the left side of
    /// `??` (§6.4), where an unset `env.NAME` or a missing map key at the end of a
    /// field or index chain is absent rather than a failure.
    fn eval_absent(
        &self,
        frame: &mut Frame,
        expr: &Expr,
        absent_ok: bool,
        ctx: &RunContext,
    ) -> Result<Option<Val>, Fault> {
        // A field or item of a value known at load converts only what it reads.
        if let Some(value) = constant(expr) {
            return Ok(Some(Val::from_value(value)));
        }
        let value = match expr {
            Expr::Value(value) => Val::from_value(value),
            Expr::Absent if absent_ok => return Ok(None),
            Expr::Absent => return Err(frame.fault("the environment variable is not set")),
            Expr::Local(name) => match frame.get(name) {
                Some(value) => value.clone(),
                None if frame.is_unpassed(name) => return Err(frame.fault(not_passed(name))),
                None => return Err(frame.fault(format!("unknown local {name}"))),
            },
            Expr::SelfRef => self_ref(ctx)
                .ok_or_else(|| frame.fault("self is not available outside a service run"))?,
            Expr::Def(def) => Val::Def(def.clone()),
            Expr::Group(items) => {
                let mut entries = BTreeMap::new();
                for (key, item) in items {
                    let value = self.eval(frame, item, ctx)?;
                    entries.insert(key.clone(), value);
                }
                Val::Map(entries)
            }
            Expr::List(items) => {
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    values.push(self.eval(frame, item, ctx)?);
                }
                Val::List(values)
            }
            Expr::Map(entries) => {
                let mut values = BTreeMap::new();
                for (key, item) in entries {
                    let value = self.eval(frame, item, ctx)?;
                    values.insert(key.clone(), value);
                }
                Val::Map(values)
            }
            Expr::Str(parts) => Val::Str(self.interpolate(frame, parts, ctx)?),
            Expr::Unary { op, operand } => {
                let operand = self.eval(frame, operand, ctx)?;
                unary(*op, &operand).map_err(|m| frame.fault(m))?
            }
            Expr::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
            } => {
                return match self.eval_absent(frame, lhs, true, ctx)? {
                    Some(value) => Ok(Some(value)),
                    None => self.eval_absent(frame, rhs, absent_ok, ctx),
                };
            }
            Expr::Binary {
                op: op @ (BinaryOp::And | BinaryOp::Or),
                lhs,
                rhs,
            } => {
                // Short-circuit (§6.1): the right side runs only when the left leaves
                // the outcome open.
                let left = self.condition(frame, lhs, ctx)?;
                Val::Bool(match op {
                    BinaryOp::And => left && self.condition(frame, rhs, ctx)?,
                    _ => left || self.condition(frame, rhs, ctx)?,
                })
            }
            Expr::Binary { op, lhs, rhs } => {
                let lhs = self.eval(frame, lhs, ctx)?;
                let rhs = self.eval(frame, rhs, ctx)?;
                binary(*op, &lhs, &rhs).map_err(|m| frame.fault(m))?
            }
            Expr::Field { base, name } => match self.eval(frame, base, ctx)? {
                Val::Map(mut entries) => match entries.remove(name) {
                    Some(value) => value,
                    None if absent_ok => return Ok(None),
                    None => return Err(frame.fault(missing_key(name))),
                },
                Val::Result(result) => match name.as_str() {
                    "ok" => Val::Bool(result.ok),
                    "code" => Val::Int(result.code),
                    "stdout" => Val::Str(result.stdout),
                    "stderr" => Val::Str(result.stderr),
                    "error" => Val::Str(result.error),
                    "duration" => Val::Duration(result.duration_ms),
                    _ => return Err(frame.fault(format!("a call's result has no field {name}"))),
                },
                Val::Reply(mut reply) => match name.as_str() {
                    "ok" => Val::Bool(reply.ok),
                    "text" => Val::Str(reply.text),
                    "duration" => Val::Duration(reply.duration_ms),
                    "error" => Val::Str(reply.error),
                    // A plugin kind's own field before the compiled-in kinds' extras, so
                    // a manifest's `turns` is the plugin's and not afkd's zero.
                    _ => match reply.fields.remove(name) {
                        Some(value) => value,
                        None => match name.as_str() {
                            "cost" => Val::Str(reply.cost),
                            "turns" => Val::Int(reply.turns),
                            "session" => Val::Str(reply.session),
                            _ => {
                                return Err(
                                    frame.fault(format!("an agent's reply has no field {name}"))
                                )
                            }
                        },
                    },
                },
                // Fixed at claim time: a field the plugin did not send names it rather
                // than reading as a missing key.
                Val::Handle(mut handle) => match name.as_str() {
                    "id" => Val::Str(handle.id),
                    "key" => Val::Str(handle.key),
                    _ => match handle.fields.remove(name) {
                        Some(Some(value)) => value,
                        Some(None) => return Err(frame.fault(handle.unsent(name))),
                        None => return Err(frame.fault(missing_key(name))),
                    },
                },
                Val::Def(def) if name == "name" => Val::Str(def.identity),
                other => {
                    return Err(frame.fault(format!("{} has no field {name}", other.describe())))
                }
            },
            Expr::Index { base, index } => {
                let base = self.eval(frame, base, ctx)?;
                let index = self.eval(frame, index, ctx)?;
                match (base, index) {
                    (Val::List(mut items), Val::Int(at)) => {
                        let len = items.len();
                        match usize::try_from(at).ok().filter(|&i| i < len) {
                            Some(i) => items.swap_remove(i),
                            None => return Err(frame.fault(out_of_range(at, len))),
                        }
                    }
                    (Val::Map(mut entries), Val::Str(key)) => match entries.remove(&key) {
                        Some(value) => value,
                        None if absent_ok => return Ok(None),
                        None => return Err(frame.fault(missing_key(&key))),
                    },
                    (base, index) => {
                        return Err(frame.fault(format!(
                            "{} cannot be indexed by {}",
                            base.describe(),
                            index.describe()
                        )))
                    }
                }
            }
            Expr::Call { callee, args } => match callee {
                Callee::Proc(identity) => self.call_proc(frame, identity, args, ctx)?,
                Callee::Std {
                    ns: None,
                    name: "sh",
                } => self.sh(frame, args, ctx)?,
                Callee::Std {
                    ns: None,
                    name: "len",
                } => {
                    let [Some(x)] = self.bind(frame, args, ["x"], ctx)? else {
                        return Err(frame.fault("len takes one value"));
                    };
                    let len = match &x {
                        Val::List(items) => items.len(),
                        Val::Map(entries) => entries.len(),
                        // §6.7's characters are Unicode scalar values.
                        Val::Str(text) => text.chars().count(),
                        other => return Err(frame.fault(format!("len of {}", other.describe()))),
                    };
                    Val::Int(i64::try_from(len).unwrap_or(i64::MAX))
                }
                Callee::Std {
                    ns: None,
                    name: "delete_key",
                } => self.delete_key(frame, args, ctx)?,
                Callee::Std { ns, name } => self.std(frame, *ns, name, args, ctx)?,
                Callee::Plugin { install, action } => {
                    self.plugin_action(frame, install, action, args, ctx)?
                }
                Callee::Value(_) => {
                    return Err(frame.fault("only a proc or a function can be called"))
                }
            },
            // The checker admits a bare word only as a plugin action's argument, which
            // `plugin_action` reads without evaluating it.
            Expr::Word(word) => {
                return Err(frame.fault(format!(
                    "the word `{word}` is only a plugin action's argument (lang-v2 §16.3)"
                )))
            }
            Expr::PluginValue { install, name } => {
                let value = ctx
                    .actions
                    .value(install, name)
                    .map_err(|m| frame.fault(m))?;
                Val::from_value(&value)
            }
            // §14.6: the daemon's own environment, read now; unset or empty is absent.
            Expr::EnvIndex(name) => {
                let name = self.text(frame, name, ctx)?;
                match std::env::var(&name) {
                    Ok(value) if !value.is_empty() => Val::Str(value),
                    Err(VarError::NotUnicode(_)) => {
                        return Err(frame.fault(format!(
                            "the environment variable {name} is not valid unicode"
                        )))
                    }
                    Ok(_) | Err(VarError::NotPresent) if absent_ok => return Ok(None),
                    Ok(_) | Err(VarError::NotPresent) => {
                        return Err(
                            frame.fault(format!("the environment variable {name} is not set"))
                        )
                    }
                }
            }
            Expr::Send { agent, prompt } => self.send(frame, agent, prompt, ctx)?,
        };
        Ok(Some(value))
    }

    /// `install.action(args)` (§16.3), sent over the context's trigger child when it
    /// serves `install`, and to a child of its own through the per-call seam otherwise:
    /// each argument evaluated to data, a bare enum word as its text, and the plugin's
    /// answer an `afkd.Result`, carried with `code` 0 when ok and -1 otherwise.
    fn plugin_action(
        &self,
        frame: &mut Frame,
        install: &str,
        action: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            let value = match &arg.value {
                Expr::Word(word) => Value::Str(word.clone()),
                expr => {
                    let value = self.eval(frame, expr, ctx)?;
                    value.to_data().ok_or_else(|| {
                        frame.fault(format!(
                            "{install}.{action}: {} is not a value a plugin takes",
                            value.describe()
                        ))
                    })?
                }
            };
            values.push((arg.name.clone(), value));
        }
        let end = if ctx.actions.serves(install) {
            ctx.actions.call(install, action, values)
        } else {
            self.seams.plugin_calls.call(install, action, values, ctx)
        }
        .map_err(|m| frame.fault(m))?;
        Ok(Val::Result(Box::new(CallResult {
            failure: format!("{install}.{action}: {}", end.error),
            ok: end.ok,
            code: if end.ok { 0 } else { -1 },
            stdout: String::new(),
            stderr: String::new(),
            error: end.error,
            duration_ms: ms(end.duration),
        })))
    }

    /// A string's text, each `#{…}` inserted as is (§2.6).
    fn interpolate(
        &self,
        frame: &mut Frame,
        parts: &[Part],
        ctx: &RunContext,
    ) -> Result<String, Fault> {
        let mut text = String::new();
        for part in parts {
            match part {
                Part::Text(t) => text.push_str(t),
                Part::Interp(expr) => {
                    let value = self.eval(frame, expr, ctx)?;
                    text.push_str(&value.interp_text().map_err(|m| frame.fault(m))?);
                }
            }
        }
        Ok(text)
    }
}

/// The load-time value `expr` reads when it and every base and index under it are
/// known at load and the read finds it; `None` otherwise, for the evaluator to fail
/// or find absent.
fn constant(expr: &Expr) -> Option<&Value> {
    match expr {
        Expr::Value(value) => Some(value),
        Expr::Field { base, name } => match constant(base)? {
            Value::Map(entries)
            | Value::Struct {
                fields: entries, ..
            } => entries.get(name),
            _ => None,
        },
        Expr::Index { base, index } => match (constant(base)?, constant(index)?) {
            (Value::Map(entries), Value::Str(key)) => entries.get(key),
            (Value::List(items), Value::Int(at)) => {
                usize::try_from(*at).ok().and_then(|i| items.get(i))
            }
            _ => None,
        },
        _ => None,
    }
}
