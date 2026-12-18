//! `parallel` (reference §4.11): each branch on a thread of its own, under a run token
//! of its own, at most `max` at once, and the first failure cancelling the rest.

use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use afkd_lang::ir::{self, Iter, ParallelBody};

use super::frame::Frame;
use super::node::close_with_usage;
use super::value::Val;
use super::{bind_loop, expected, Ctl, Evaluator, Fault, UsageSum, RUN_STACK};
use crate::context::{RunContext, RunToken};
use crate::trace::{NodeKind, NodeStatus};

/// How long a cancelled branch's processes have between SIGTERM and SIGKILL (§7.7).
pub(super) const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// One branch, before it starts.
enum Branch<'b> {
    /// A direct statement of `parallel { }`.
    Stmt(&'b ir::Stmt),
    /// One iteration of `parallel for`: its index or key, and its value.
    Item {
        stmt: &'b ir::For,
        key: Val,
        value: Val,
    },
}

/// A branch that ended: its index, how (the value it gave, [`Val::Unit`] when the
/// `parallel`'s value is not used), and how long it ran.
type Ended = (usize, Result<Val, Fault>, Duration);

impl Evaluator<'_, '_> {
    /// `parallel(max=N) { }` or `parallel(max=N) for … { }` used as a value (§4.11): the
    /// value of its one block branch, a [`Val::Values`] of each branch's value, in written
    /// order, for any other number of branches, and a [`Val::List`] of the body's value of
    /// each iteration, in the loop's order, for a `for`.
    pub(super) fn parallel_value(
        &self,
        frame: &mut Frame,
        max: Option<&ir::Expr>,
        body: &ParallelBody,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let mut values = self.parallel(frame, max, body, true, ctx)?;
        Ok(match body {
            ParallelBody::For(_) => Val::List(values),
            ParallelBody::Block(_) if values.len() == 1 => values.remove(0),
            ParallelBody::Block(_) => Val::Values(values),
        })
    }

    /// `parallel(max=N) { }` or `parallel(max=N) for … { }` as a `Parallel` node, failing
    /// with the first failing branch's fault, else giving each branch's value in the order
    /// of the branches: all [`Val::Unit`] when `value_used` is not set.
    pub(super) fn parallel(
        &self,
        frame: &mut Frame,
        max: Option<&ir::Expr>,
        body: &ParallelBody,
        value_used: bool,
        ctx: &RunContext,
    ) -> Result<Vec<Val>, Fault> {
        let max = match max {
            None => None,
            Some(max) => match self.eval(frame, max, ctx)? {
                Val::Int(n) if n >= 1 => Some(usize::try_from(n).unwrap_or(usize::MAX)),
                Val::Int(n) => return Err(frame.fault(format!("max must be at least 1, not {n}"))),
                other => return Err(frame.fault(expected("max", "an int", &other))),
            },
        };
        let branches: Vec<Branch<'_>> = match body {
            ParallelBody::Block(block) => block.stmts.iter().map(Branch::Stmt).collect(),
            ParallelBody::For(stmt) => {
                let pairs = match &stmt.iter {
                    Iter::Expr(iter) => self.pairs(frame, iter, ctx)?,
                    Iter::Range { lo, hi } => {
                        let lo = self.int(frame, lo, ctx)?;
                        let hi = self.int(frame, hi, ctx)?;
                        (lo..hi)
                            .map(|i| (Val::Int(i.saturating_sub(lo)), Val::Int(i)))
                            .collect()
                    }
                };
                pairs
                    .into_iter()
                    .map(|(key, value)| Branch::Item { stmt, key, value })
                    .collect()
            }
        };
        let label = match max {
            Some(max) => format!("parallel(max={max})"),
            None => "parallel".to_owned(),
        };
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Parallel, label, String::new());
        let sum = UsageSum::default();
        let started = self.seams.clock.now();
        let ended = self.branches(
            frame,
            branches,
            max,
            value_used,
            &ctx.with_node(id).summing(&sum),
        );
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match ended {
            Err(_) => NodeStatus::Failed,
            Ok(_) => NodeStatus::Ok,
        };
        close_with_usage(ctx, id, status, elapsed, &sum.total());
        ended
    }

    /// Runs `branches` in written order, at most `max` at once, each from a copy of
    /// `frame`: the first failure, which stops launching and cancels the branches still
    /// running, or the value each branch gave, by its index, once every branch ended ok.
    fn branches(
        &self,
        frame: &Frame,
        branches: Vec<Branch<'_>>,
        max: Option<usize>,
        value_used: bool,
        ctx: &RunContext,
    ) -> Result<Vec<Val>, Fault> {
        // Cancelled by the first failure, and by a service stop on the run's own
        // token; a drain only winds it down, so every branch still launches.
        let stop = ctx.stop.child();
        let total = branches.len();
        let max = max.unwrap_or(total);
        let (tx, rx) = mpsc::channel::<Ended>();
        thread::scope(|scope| {
            let mut pending = branches.into_iter().enumerate();
            let mut launched = 0;
            // Each branch still running: its token, its node, and the sum of its sends.
            let mut running: BTreeMap<usize, (RunToken, u64, UsageSum)> = BTreeMap::new();
            let mut fault: Option<Fault> = None;
            // What each branch gave, by its index, whatever order the branches end in.
            let mut slots: Vec<Option<Val>> = (0..total).map(|_| None).collect();
            loop {
                while fault.is_none() && !stop.is_cancelled() && running.len() < max {
                    let Some((index, branch)) = pending.next() else {
                        break;
                    };
                    let token = ctx.next_branch_token();
                    let branch_ctx = ctx
                        .in_branch()
                        .with_stop(stop.clone())
                        .with_run_token(token.clone());
                    let node = ctx.trace.opened(
                        ctx.trace_node,
                        NodeKind::Parallel,
                        format!("branch {}", index + 1),
                        String::new(),
                    );
                    let branch_sum = UsageSum::default();
                    let branch_ctx = branch_ctx.with_node(node).summing(&branch_sum);
                    let mut branch_frame = frame.clone();
                    branch_frame.push();
                    let branch_tx = tx.clone();
                    let spawned = thread::Builder::new().stack_size(RUN_STACK).spawn_scoped(
                        scope,
                        move || {
                            let tx = branch_tx;
                            let started = self.seams.clock.now();
                            let ran = panic::catch_unwind(AssertUnwindSafe(|| {
                                self.branch(&mut branch_frame, branch, value_used, &branch_ctx)
                            }));
                            let elapsed = self.seams.clock.now().saturating_duration_since(started);
                            match ran {
                                Ok(result) => {
                                    let _ = tx.send((index, result, elapsed));
                                }
                                // Ended, so the coordinator cancels the rest rather than
                                // waiting on it; the scope re-raises the panic on join.
                                Err(panic) => {
                                    let fault = branch_frame.fault("the branch panicked");
                                    let _ = tx.send((index, Err(fault), elapsed));
                                    panic::resume_unwind(panic);
                                }
                            }
                        },
                    );
                    // A branch that cannot start ends at once, as one that failed.
                    if let Err(err) = spawned {
                        let fault = frame.fault(format!("cannot start the branch: {err}"));
                        let _ = tx.send((index, Err(fault), Duration::ZERO));
                    }
                    running.insert(index, (token, node, branch_sum));
                    launched += 1;
                }
                if running.is_empty() {
                    break;
                }
                // The coordinator holds a sender, so this only waits on a branch.
                let Ok((index, result, elapsed)) = rx.recv() else {
                    break;
                };
                let Some((_, node, sum)) = running.remove(&index) else {
                    continue;
                };
                let status = match &result {
                    Ok(_) => NodeStatus::Ok,
                    Err(_) if fault.is_some() => NodeStatus::Killed,
                    Err(_) => NodeStatus::Failed,
                };
                close_with_usage(ctx, node, status, elapsed, &sum.total());
                match result {
                    Ok(value) => slots[index] = Some(value),
                    Err(first) if fault.is_none() => {
                        stop.stop();
                        // One thread per ladder, so a branch that ignores SIGTERM does not
                        // hold back the next one's.
                        for (token, ..) in running.values() {
                            let token = token.clone();
                            scope.spawn(move || {
                                self.seams
                                    .process
                                    .terminate_group(token.as_str(), CANCEL_GRACE);
                            });
                        }
                        fault = Some(first);
                    }
                    Err(_) => {}
                }
            }
            // A service stop that kept branches from starting fails the statement
            // rather than passing it off as done.
            match fault {
                Some(fault) => Err(fault),
                None if launched < total => Err(frame.fault("stopped")),
                None => Ok(slots
                    .into_iter()
                    .map(|slot| slot.unwrap_or(Val::Unit))
                    .collect()),
            }
        })
    }

    /// Runs one branch in its own copy of the frame, giving the value it gives when
    /// `value_used` is set: a bare block's, or its statement's as the last of a block, or
    /// the body's of a `for`'s iteration.
    fn branch(
        &self,
        frame: &mut Frame,
        branch: Branch<'_>,
        value_used: bool,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (ctl, value) = match (branch, value_used) {
            (Branch::Stmt(stmt), false) => (self.stmt(frame, stmt, ctx)?, Val::Unit),
            (Branch::Stmt(stmt), true) => {
                frame.line = stmt.line;
                let value = match &stmt.kind {
                    ir::StmtKind::Block(block) => self.block_value(frame, block, ctx),
                    _ => self.value_of(frame, std::slice::from_ref(stmt), ctx),
                };
                Self::unwound(value)?
            }
            (Branch::Item { stmt, key, value }, false) => {
                bind_loop(frame, stmt, key, value);
                (self.stmts(frame, &stmt.body.stmts, ctx)?, Val::Unit)
            }
            (Branch::Item { stmt, key, value }, true) => {
                bind_loop(frame, stmt, key, value);
                Self::unwound(self.value_of(frame, &stmt.body.stmts, ctx))?
            }
        };
        match ctl {
            Ctl::Next => Ok(value),
            Ctl::Break => Err(frame.fault("`break` cannot leave a parallel branch")),
            Ctl::Continue => Err(frame.fault("`continue` cannot leave a parallel branch")),
            Ctl::Return(_) => Err(frame.fault("`return` cannot leave a parallel branch")),
        }
    }

    /// `value`, a branch's, as how its branch ended: a `return`, `break` or `continue` that
    /// unwound out of it ends the branch as that, which a branch may not do.
    fn unwound(value: Result<Val, Fault>) -> Result<(Ctl, Val), Fault> {
        match value {
            Ok(value) => Ok((Ctl::Next, value)),
            Err(Fault {
                unwinds: Some(ctl), ..
            }) => Ok((*ctl, Val::Unit)),
            Err(fault) => Err(fault),
        }
    }
}
