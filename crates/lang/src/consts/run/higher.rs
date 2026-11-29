//! The `list` functions that take a proc at load (reference §14.24): the procs a call that
//! calls its proc runs, found where the call writes them, so the scan, a constant's
//! dependencies and the reach check see them as they see a direct call; and the call run
//! through its library twin, which hands each proc of the program back here to run as a
//! direct call runs it.

use std::collections::HashMap;

use super::{Callee, Flow, ProcAt, Stop};
use crate::ast::{Arg, Expr, ExprKind};
use crate::consts::{call_with_procs_at_load, LoadHost, ProcRef, Value};
use crate::package::FileId;
use crate::resolve::Resolver;
use crate::stdlib::StdFn;

/// A call of a top-level proc at load: the proc, and its arguments, each with its name when
/// it is named.
type ProcCall<'p> = (ProcAt<'p>, Vec<(Option<&'p str>, Value)>);

impl<'p> Resolver<'p, '_> {
    /// The top-level procs `expr`, a proc a `list` function is passed in `file`, runs when it
    /// is called (§14.24), a name `is_local` holds being a local's: a proc by its name, the proc
    /// of an `fn.partial`, or the procs of an `fn.compose` of those. `None` for anything else:
    /// a proc value held in a local, a parameter, a constant or a field, which a call at load
    /// cannot follow, and a std value, which is not known at load (§6.4).
    pub(super) fn fn_procs(
        &self,
        file: FileId,
        is_local: &dyn Fn(&str) -> bool,
        expr: &'p Expr,
    ) -> Option<Vec<ProcAt<'p>>> {
        let expr = expr.unparen();
        if let ExprKind::Call { callee, args } = &expr.kind {
            return match self.callee(file, is_local, callee) {
                Callee::Builtin("partial") => self.fn_procs(file, is_local, &args.first()?.value),
                Callee::Std(f) if f.higher() && !f.calls_its_proc() => {
                    let mut procs = Vec::new();
                    for arg in args {
                        procs.extend(self.fn_procs(file, is_local, &arg.value)?);
                    }
                    Some(procs)
                }
                _ => None,
            };
        }
        match self.callee(file, is_local, expr) {
            Callee::Proc(proc) => Some(vec![proc]),
            _ => None,
        }
    }

    /// The procs `f`, a `list` function that calls its proc, runs when called in `file` with
    /// `args` ([`fn_procs`](Self::fn_procs) of each proc argument); `Err` with the first
    /// proc argument that writes no proc a call at load can follow.
    pub(super) fn higher_procs(
        &self,
        file: FileId,
        is_local: &dyn Fn(&str) -> bool,
        f: &StdFn,
        args: &'p [Arg],
    ) -> Result<Vec<ProcAt<'p>>, &'p Expr> {
        let params = f.signature().params;
        let takes: Vec<usize> = f.takes().map(|(index, _)| index).collect();
        let mut procs = Vec::new();
        let mut next = 0;
        for arg in args {
            let index = if let Some(name) = &arg.name {
                params.iter().position(|p| p.name == name.name)
            } else {
                next += 1;
                Some(next - 1)
            };
            if index.is_some_and(|index| takes.contains(&index)) {
                let found = self.fn_procs(file, is_local, &arg.value);
                procs.extend(found.ok_or(&arg.value)?);
            }
        }
        Ok(procs)
    }

    /// What `f`, a `list` function that calls its proc, gives for `passed` at load (§14.24),
    /// through its library twin, each proc of the program it calls run as a direct call runs
    /// it: one of `procs`, by identity, bound or not. A `fail` in one is the call's, and any
    /// other stop, the load's steps among them, stops the call.
    pub(super) fn higher_call(
        &mut self,
        f: &StdFn,
        procs: &[ProcAt<'p>],
        passed: Vec<(Option<&'p str>, Value)>,
    ) -> Flow<Value> {
        let by_identity: HashMap<String, ProcAt<'p>> = procs
            .iter()
            .map(|&proc| (self.proc_identity(proc), proc))
            .collect();
        // The host borrows only the options, so the proc call below may borrow `self`.
        let opts = self.opts;
        let host = LoadHost {
            env: opts.env,
            hostname: opts.hostname,
            zone: opts.zone,
        };
        let mut stopped = None;
        let given = {
            let mut call = |value: &Value, items: Vec<Value>| {
                let (proc, args) = proc_args(&by_identity, value, items)?;
                match self.run_proc(proc, args) {
                    Ok(mut values) if values.len() == 1 => values.pop().map(Ok),
                    Ok(_) => None,
                    Err(Stop::Fail(reason)) => Some(Err(reason)),
                    Err(stop) => {
                        stopped = Some(stop);
                        None
                    }
                }
            };
            call_with_procs_at_load(f.ns, f.name, passed, &host, &mut call)
        };
        if let Some(stop) = stopped {
            return Err(stop);
        }
        match given {
            Some(Ok(value)) => Ok(value),
            Some(Err(reason)) => Err(Stop::Fail(reason)),
            None => Err(Stop::Stuck),
        }
    }
}

/// The proc of `procs` that `value`, a proc or an `fn.partial` of one, holds, with its
/// arguments: each of `items` for the next positional parameter the partial left unset and each
/// value it set for its own, all by name, so a parameter it set before the ones the call passes
/// takes its bound value. `None` for a proc not in `procs`, a local one, or items its
/// parameters do not take, which the checker rules out.
fn proc_args<'p>(
    procs: &HashMap<String, ProcAt<'p>>,
    value: &Value,
    items: Vec<Value>,
) -> Option<ProcCall<'p>> {
    let (identity, bound) = match value {
        Value::Proc(ProcRef::Named(identity)) => (identity, None),
        Value::Bound(bound) => match &bound.proc {
            ProcRef::Named(identity) => (identity, Some(&bound.values)),
            ProcRef::Local(..) => return None,
        },
        _ => return None,
    };
    let proc = *procs.get(identity)?;
    let mut items = items.into_iter();
    let mut args = Vec::new();
    for param in &proc.proc.params {
        let name = param.name.name.as_str();
        if let Some(value) = bound.and_then(|values| values.get(name)) {
            args.push((Some(name), value.clone()));
        } else if param.named_only.is_none() {
            if let Some(item) = items.next() {
                args.push((Some(name), item));
            }
        }
    }
    items.next().is_none().then_some((proc, args))
}
