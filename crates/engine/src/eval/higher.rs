//! The functions of `std:list` that take a proc, over a run's values (reference §14.24): each
//! calls its proc on the items of its list, in order, as a call through a value does, so each
//! call is a node named after the proc it holds and its failure is the caller's; `any`, `all`
//! and `find` call it no further than the first item that settles them. `std:fn`'s `compose`
//! (§14.21) gives a value of its two procs, which a call runs one after the other.

use std::collections::BTreeMap;

use afkd_lang::consts;
use afkd_lang::ir::Arg;

use super::frame::Frame;
use super::stdlib::to_str;
use super::value::{self, ComposedVal, Val};
use super::{Evaluator, Fault, ProcCall};
use crate::context::RunContext;

impl Evaluator<'_, '_> {
    /// `list.<name>(args)` for the `list` functions that take a proc (§14.24), and
    /// `fn.compose(args)` (§14.21).
    ///
    /// # Errors
    ///
    /// A fault of a call through the proc, or arguments the checker rules out.
    pub(super) fn higher(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        if name == "compose" {
            return match self.bind(frame, args, ["f", "g"], ctx)? {
                [Some(first), Some(then)] => {
                    Ok(Val::Composed(Box::new(ComposedVal { first, then })))
                }
                _ => Err(frame.fault("fn.compose takes two procs")),
            };
        }
        let takes = match name {
            "map" => "f",
            "filter" => "keep",
            "sort_by" => "key",
            _ => "test",
        };
        let [Some(Val::List(items)), Some(proc)] = self.bind(frame, args, ["xs", takes], ctx)?
        else {
            return Err(frame.fault(format!("list.{name} takes a list and a proc")));
        };
        match name {
            "map" => items
                .into_iter()
                .map(|item| self.call_value(frame, &proc, vec![item], ctx))
                .collect::<Result<_, _>>()
                .map(Val::List),
            "filter" => {
                let mut kept = Vec::new();
                for item in items {
                    if self.passes(frame, name, &proc, &item, ctx)? {
                        kept.push(item);
                    }
                }
                Ok(Val::List(kept))
            }
            "sort_by" => {
                let keys = items
                    .iter()
                    .map(|item| self.call_value(frame, &proc, vec![item.clone()], ctx))
                    .collect::<Result<_, _>>()?;
                value::sorted_by(items, keys)
                    .map(Val::List)
                    .map_err(|message| frame.fault(message))
            }
            _ => {
                // `all` is settled by an item that fails, `any` and `find` by one that passes.
                let settles = name != "all";
                for item in items {
                    if self.passes(frame, name, &proc, &item, ctx)? == settles {
                        return Ok(if name == "find" {
                            item
                        } else {
                            Val::Bool(settles)
                        });
                    }
                }
                Ok(if name == "find" {
                    Val::Nil
                } else {
                    Val::Bool(!settles)
                })
            }
        }
    }

    /// Whether `proc`, the proc `list.<name>` was passed, passes `item`: the `bool` it returns.
    fn passes(
        &self,
        frame: &Frame,
        name: &str,
        proc: &Val,
        item: &Val,
        ctx: &RunContext,
    ) -> Result<bool, Fault> {
        match self.call_value(frame, proc, vec![item.clone()], ctx)? {
            Val::Bool(passed) => Ok(passed),
            other => Err(frame.fault(format!(
                "list.{name}'s proc gave {}, not a bool",
                other.describe()
            ))),
        }
    }

    /// A call through proc value `proc` with `positional` (§6.4): the proc it holds, a std
    /// value as a call of it, a bound one with the values it was bound to, and a composed
    /// one as its first proc and then its second on what the first gave, each its own node.
    ///
    /// # Errors
    ///
    /// The proc's fault, or a value that is no proc, which the checker rules out.
    pub(super) fn call_value(
        &self,
        frame: &Frame,
        proc: &Val,
        positional: Vec<Val>,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        match proc {
            Val::Proc(identity) => match consts::std_proc(identity) {
                Some((ns, "to_str")) => to_str(frame, ns, positional.into_iter().next()),
                Some(_) => Err(frame.fault(format!("{identity} is not a value"))),
                None => {
                    let call = ProcCall::made(positional, BTreeMap::new(), &ctx.mask);
                    self.call_proc_with(frame, identity, BTreeMap::new(), call, ctx)
                }
            },
            Val::Bound(bound) => {
                let values = bound.values.clone();
                let call = ProcCall::made(positional, BTreeMap::new(), &ctx.mask);
                self.call_proc_with(frame, &bound.proc, values, call, ctx)
            }
            Val::Composed(composed) => {
                let between = self.call_value(frame, &composed.first, positional, ctx)?;
                self.call_value(frame, &composed.then, vec![between], ctx)
            }
            other => Err(frame.fault(format!("{} is not callable", other.describe()))),
        }
    }
}
