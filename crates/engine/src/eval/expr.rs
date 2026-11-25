//! Expressions (reference §3): each evaluated to a [`Val`] in a frame, a runtime
//! failure (§3.2, §3.6) a located [`Fault`].

use std::collections::BTreeMap;
use std::env::VarError;
use std::time::Duration;

use afkd_lang::ast::{BinaryOp, DefKind};
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, Part};
use afkd_lang::Value;

use super::frame::{missing_key, not_passed, out_of_range, Frame};
use super::value::{binary, outcome, process, unary, BoundVal, CallError, MemberVal, Val};
use super::{millis, self_ref, written_arg, Evaluator, Fault};
use crate::action::Made;
use crate::context::RunContext;
use crate::trace::{NodeKind, NodeStatus};

impl Evaluator<'_, '_> {
    /// `expr`'s value. A missing map key and an unset `env.get(name)` are `nil` (§5.7).
    pub(super) fn eval(
        &self,
        frame: &mut Frame,
        expr: &Expr,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        // A field or item of a value known at load converts only what it reads.
        if let Some(value) = constant(expr) {
            return Ok(Val::from_value(value));
        }
        let value = match expr {
            Expr::Value(value) => Val::from_value(value),
            Expr::Local(name) => match frame.get(name) {
                Some(value) => value.clone(),
                None if frame.is_unpassed(name) => return Err(frame.fault(not_passed(name))),
                None => return Err(frame.fault(format!("unknown local {name}"))),
            },
            Expr::SelfRef => self_ref(ctx)
                .ok_or_else(|| frame.fault("self is not available outside a service run"))?,
            Expr::Def(def) => Val::Def(def.clone()),
            // A proc written inline (§6.4): the hidden proc it was lifted to, with each local it
            // reads copied as it is now, so a later change to the local is not seen.
            Expr::Inline { proc, copies } if copies.is_empty() => Val::Proc(proc.clone()),
            Expr::Inline { proc, copies } => {
                let mut values = BTreeMap::new();
                for name in copies {
                    let copy = match frame.get(name) {
                        Some(value) => value.clone(),
                        None if frame.is_unpassed(name) => {
                            return Err(frame.fault(not_passed(name)));
                        }
                        None => return Err(frame.fault(format!("unknown local {name}"))),
                    };
                    values.insert(name.clone(), copy);
                }
                Val::Bound(Box::new(BoundVal {
                    proc: proc.clone(),
                    values,
                }))
            }
            Expr::Agent(made) => self.make_agent(frame, made, ctx)?,
            Expr::If(stmt) => self.if_value(frame, stmt, ctx)?,
            Expr::Match { value, arms } => self.match_value(frame, value, arms, ctx)?,
            Expr::With { scope, body } => self.with_value(frame, scope, body, ctx)?,
            Expr::Jailed { jail, body } => self.jailed_value(frame, jail, body, ctx)?,
            Expr::Ok(value) => Val::Ok(Box::new(self.eval(frame, value, ctx)?)),
            // A plugin struct's secret field: masked from the moment it holds its value.
            Expr::Secret(value) => {
                let value = self.eval(frame, value, ctx)?;
                if let Val::Str(text) = &value {
                    ctx.mask.add(text);
                }
                value
            }
            Expr::Member { name, values } => Val::Member(Box::new(MemberVal {
                name: name.clone(),
                values: values
                    .iter()
                    .map(|value| self.eval(frame, value, ctx))
                    .collect::<Result<_, _>>()?,
            })),
            Expr::Err(error) => Val::Err(Box::new(self.eval(frame, error, ctx)?)),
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
            } => match self.eval(frame, lhs, ctx)? {
                Val::Nil => self.eval(frame, rhs, ctx)?,
                value => value,
            },
            // A result gives its `.Ok` value, or the fallback on `.Err` (§5.4).
            Expr::UnwrapOr { result, fallback } => match self.eval(frame, result, ctx)? {
                Val::Ok(value) => *value,
                Val::Err(_) => self.eval(frame, fallback, ctx)?,
                other => {
                    return Err(frame.fault(format!("?? takes a result, not {}", other.describe())));
                }
            },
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
                Val::Map(mut entries) => entries.remove(name).unwrap_or(Val::Nil),
                Val::Result(result) => match name.as_str() {
                    "stdout" => Val::Str(result.stdout),
                    "stderr" => Val::Str(result.stderr),
                    "duration" => Val::Duration(result.duration_ms),
                    _ => return Err(frame.fault(format!("a call's result has no field {name}"))),
                },
                Val::Error(mut error) => match error.fields.remove(name) {
                    Some(value) => value,
                    None => return Err(frame.fault(format!("an error has no field {name}"))),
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
                Val::Made(made) if name == "name" => Val::Str(made.agent.name.clone()),
                Val::Instance(instance) => match instance.fields.get(name) {
                    Some(value) => Val::from_value(value),
                    None => return Err(frame.fault(missing_key(name))),
                },
                // What an agent's or a session's sends have spent this run.
                other => {
                    let spent = match &other {
                        Val::Def(DefRef {
                            kind: DefKind::Agent,
                            identity,
                        }) => self.spent(identity, None, name),
                        Val::Made(made) => self.spent(&made.agent.name, None, name),
                        Val::Session(session) => {
                            self.spent(&session.agent, Some(&session.key), name)
                        }
                        _ => None,
                    };
                    let Some(spent) = spent else {
                        let fault = format!("{} has no field {name}", other.describe());
                        return Err(frame.fault(fault));
                    };
                    spent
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
                    (Val::Map(mut entries), Val::Str(key)) => {
                        entries.remove(&key).unwrap_or(Val::Nil)
                    }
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
                    name: "exec",
                } => self.exec(frame, args, ctx)?,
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
                Callee::Std {
                    ns: Some("list"),
                    name: "push",
                } => self.list_push(frame, args, ctx)?,
                Callee::Std {
                    ns: Some("fn"),
                    name: "partial",
                } => self.partial_proc(frame, args, ctx)?,
                Callee::Std { ns, name } => self.std(frame, *ns, name, args, ctx)?,
                Callee::Plugin { install, action } => {
                    self.plugin_action(frame, install, action, args, ctx)?
                }
                Callee::Slot { instance, slot } => match self.eval(frame, instance, ctx)? {
                    Val::Instance(instance) => {
                        if let Some(identity) = instance.slots.get(slot) {
                            self.call_proc(frame, identity, args, ctx)?
                        } else {
                            // A slot the instance leaves out does nothing (§5.11); its
                            // arguments are still evaluated, as a call's are.
                            for arg in args {
                                self.eval(frame, &arg.value, ctx)?;
                            }
                            Val::Unit
                        }
                    }
                    other => {
                        return Err(frame.fault(format!("{} has no slot {slot}", other.describe())))
                    }
                },
                // A value of a proc type (§8.1): the proc it holds runs as a static call
                // of it would, its node under its own identity (§8.5).
                Callee::Value(value) => match self.eval(frame, value, ctx)? {
                    Val::Proc(identity) => self.call_proc(frame, &identity, args, ctx)?,
                    Val::Bound(bound) => self.call_bound(frame, &bound, args, ctx)?,
                    // `fn.compose`'s value takes one argument, by its place (§14.21).
                    composed @ Val::Composed(_) => {
                        let call = self.call_args(frame, args, ctx)?;
                        self.call_value(frame, &composed, call.positional, ctx)?
                    }
                    other => {
                        return Err(frame.fault(format!("{} is not callable", other.describe())))
                    }
                },
            },
            // §14.6: `env.get(name)` reads the daemon's own environment now; an unset one is `nil`.
            Expr::EnvGet(name) => {
                let name = self.text(frame, name, ctx)?;
                match std::env::var(&name) {
                    Ok(value) => Val::Str(value),
                    Err(VarError::NotUnicode(_)) => {
                        return Err(frame.fault(format!(
                            "the environment variable {name} is not valid unicode"
                        )))
                    }
                    Err(VarError::NotPresent) => Val::Nil,
                }
            }
            Expr::JsonDecode { text, shape } => self.json_decode(frame, text, shape, ctx)?,
            Expr::JsonEncode {
                value,
                indent,
                shape,
            } => self.json_encode(frame, value, indent.as_deref(), shape, ctx)?,
            Expr::Send {
                agent,
                prompt,
                settings,
                tools,
            } => self.send(frame, agent, prompt, settings, tools.as_ref(), ctx)?,
            Expr::Shell(line) => process(self.dollar_value(frame, line, ctx)?),
            Expr::Fail(reason) => return Err(self.fail(frame, reason.as_deref(), ctx)),
        };
        Ok(value)
    }

    /// `install.action(args)` (§16.3), sent over the context's trigger child when it
    /// serves `install`, and to a child of its own through the per-call seam otherwise:
    /// each argument evaluated to data, an enum value as its member's name. The plugin's
    /// answer is a result: `.Ok` of the handle, the list of handles or the value it made, or
    /// of `nil` for an action that makes none, and otherwise `.Err` of its `<leaf>.Error`,
    /// whose `message` is the plugin's error. Each secret the call's arguments and its reply
    /// held is masked from then on.
    fn plugin_action(
        &self,
        frame: &mut Frame,
        install: &str,
        action: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (values, written) = self.plugin_args(frame, install, action, args, ctx)?;
        let started = self.seams.clock.now();
        let end = if ctx.actions.serves(install) {
            ctx.actions.call(install, action, values)
        } else {
            self.seams.plugin_calls.call(install, action, values, ctx)
        };
        let end = match end {
            Ok(end) => end,
            Err(message) => {
                // The call never reached the plugin: its node still shows where it failed.
                let span = self.seams.clock.now().saturating_duration_since(started);
                let fault = frame.fault(&message).traced();
                let label = plugin_label(install, action, &written);
                plugin_node(ctx, label, Some(&fault.reason), span);
                return Err(fault);
            }
        };
        ctx.mask.extend(&end.secrets);
        let (reason, span) = (end.error.clone(), end.duration);
        let result = match (end.made, end.ok) {
            (Made::Nothing, true) => Ok(Val::Nil),
            (Made::Handle(Some(item)), true) => Ok(super::slot::handle(&item)),
            (Made::Handles(Some(items)), true) => {
                Ok(Val::List(items.iter().map(super::slot::handle).collect()))
            }
            (Made::Value(Some(value)), true) => Ok(Val::from_value(&value)),
            (Made::Nothing | Made::Handle(_) | Made::Handles(_) | Made::Value(_), _) => {
                Err(CallError::new(end.error))
            }
        };
        // Opened only now, once the secrets the reply held are masked, so the label cannot
        // show one an argument carried.
        let label = plugin_label(install, action, &written);
        plugin_node(ctx, label, result.is_err().then_some(&reason), span);
        Ok(outcome(result))
    }

    /// The arguments of a call of plugin `install`'s action or withable `name`, in written
    /// order: each evaluated to data, an enum value as its member's name, with the arguments
    /// as written ([`written_arg`]), in the same order.
    pub(super) fn plugin_args(
        &self,
        frame: &mut Frame,
        install: &str,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<(PluginArgs, String), Fault> {
        let mut values = Vec::with_capacity(args.len());
        let mut written = Vec::with_capacity(args.len());
        for arg in args {
            let value = self.eval(frame, &arg.value, ctx)?;
            written.push(written_arg(arg, &value, ctx));
            let value = value.to_data().ok_or_else(|| {
                frame.fault(format!(
                    "{install}.{name}: {} is not a value a plugin takes",
                    value.describe()
                ))
            })?;
            values.push((arg.name.clone(), value));
        }
        Ok((values, written.join(", ")))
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
                    text.push_str(&self.interp(frame, &value)?);
                }
            }
        }
        Ok(text)
    }
}

/// A plugin call's arguments as data, in written order, each with the name it was passed by.
pub(super) type PluginArgs = Vec<(Option<String>, Value)>;

/// The `Call` node of a plugin call that has returned: opened and closed at once, with the
/// `span` the call took, and when it failed (`failure`), why.
fn plugin_node(ctx: &RunContext, label: String, failure: Option<&String>, span: Duration) {
    let id = ctx
        .trace
        .opened(ctx.trace_node, NodeKind::Call, label, String::new());
    let status = match failure {
        None => NodeStatus::Ok,
        Some(reason) => {
            ctx.trace.failed(Some(id), reason.clone());
            NodeStatus::Failed
        }
    };
    ctx.trace
        .closed(id, status, millis(span), None, None, None, None);
}

/// The label of a call of plugin `install`'s `action` as written with `args`:
/// `kanban.move_to("card-7", at="Top")`, its install's leaf for the name the config binds
/// it under, which the IR does not keep.
pub(super) fn plugin_label(install: &str, action: &str, args: &str) -> String {
    let leaf = install.rsplit('/').next().unwrap_or(install);
    format!("{leaf}.{action}({args})")
}

/// The load-time value `expr` reads when it and every base and index under it are
/// known at load and the read finds it; `None` otherwise, for the evaluator to fail
/// or find `nil`.
fn constant(expr: &Expr) -> Option<&Value> {
    match expr {
        Expr::Value(value) => Some(value),
        Expr::Field { base, name } => match constant(base)? {
            Value::Map(entries)
            | Value::Struct {
                fields: entries, ..
            } => entries.get(name),
            Value::Instance(instance) => instance.fields.get(name),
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
