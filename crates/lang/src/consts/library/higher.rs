//! The twins of the `list` functions that take a proc (reference §14.24) and of `fn.compose`
//! (§14.21): each over the load-time [`Value`], calling its proc on the items of its list as
//! the engine's call does, in order, and `any`, `all` and `find` no further than the first
//! item that settles them. A std value and an `fn.compose` of procs run here; a proc of the
//! program runs through the caller's [`CallProc`].

use super::{bind, call_at_load, sorted_by, Args, CallProc, Given, LoadHost};
use crate::consts::{std_proc, Composed, ProcRef, Value};

/// What `list.<name>`, or `fn.compose`, gives for `args` (§14.24, §14.21), the procs of the
/// program it calls run through `call`.
pub(super) fn higher(
    name: &str,
    args: Args<'_>,
    host: &LoadHost<'_>,
    call: &mut CallProc<'_>,
) -> Given {
    if name == "compose" {
        let [Some(first), Some(then)] = bind(args, ["f", "g"])? else {
            return None;
        };
        return Some(Ok(Value::Composed(Box::new(Composed { first, then }))));
    }
    let takes = match name {
        "map" => "f",
        "filter" => "keep",
        "sort_by" => "key",
        _ => "test",
    };
    let [Some(Value::List(items)), Some(proc)] = bind(args, ["xs", takes])? else {
        return None;
    };
    let value = match name {
        "map" => {
            let mut mapped = Vec::with_capacity(items.len());
            for item in items {
                match apply(&proc, item, host, call)? {
                    Ok(value) => mapped.push(value),
                    Err(reason) => return Some(Err(reason)),
                }
            }
            Value::List(mapped)
        }
        "filter" => {
            let mut kept = Vec::new();
            for item in items {
                match passes(&proc, &item, host, call)? {
                    Ok(true) => kept.push(item),
                    Ok(false) => {}
                    Err(reason) => return Some(Err(reason)),
                }
            }
            Value::List(kept)
        }
        "sort_by" => {
            let mut keys = Vec::with_capacity(items.len());
            for item in &items {
                match apply(&proc, item.clone(), host, call)? {
                    Ok(key) => keys.push(key),
                    Err(reason) => return Some(Err(reason)),
                }
            }
            Value::List(sorted_by(items, keys)?)
        }
        "any" | "all" | "find" => {
            // `all` is settled by an item that fails, `any` and `find` by one that passes.
            let settles = name != "all";
            for item in items {
                match passes(&proc, &item, host, call)? {
                    Ok(passed) if passed == settles => {
                        let found = if name == "find" {
                            item
                        } else {
                            Value::Bool(settles)
                        };
                        return Some(Ok(found));
                    }
                    Ok(_) => {}
                    Err(reason) => return Some(Err(reason)),
                }
            }
            if name == "find" {
                Value::Nil
            } else {
                Value::Bool(!settles)
            }
        }
        _ => return None,
    };
    Some(Ok(value))
}

/// Whether `proc` passes `item`: the `bool` it returns, or its fault. `None` for an answer
/// that is no `bool`, which the checker rules out.
fn passes(
    proc: &Value,
    item: &Value,
    host: &LoadHost<'_>,
    call: &mut CallProc<'_>,
) -> Option<Result<bool, String>> {
    match apply(proc, item.clone(), host, call)? {
        Ok(Value::Bool(passed)) => Some(Ok(passed)),
        Ok(_) => None,
        Err(reason) => Some(Err(reason)),
    }
}

/// Runs proc value `proc` on `arg`: a std value through its twin, a composed one as its
/// first proc and then its second on what the first gave, and a proc of the program through
/// `call`.
fn apply(proc: &Value, arg: Value, host: &LoadHost<'_>, call: &mut CallProc<'_>) -> Given {
    match proc {
        Value::Proc(ProcRef::Named(identity)) => match std_proc(identity) {
            Some((ns, name)) => call_at_load(Some(ns), name, vec![(None, arg)], host),
            None => call(proc, vec![arg]),
        },
        Value::Composed(composed) => match apply(&composed.first, arg, host, call)? {
            Ok(between) => apply(&composed.then, between, host, call),
            Err(reason) => Some(Err(reason)),
        },
        _ => call(proc, vec![arg]),
    }
}
