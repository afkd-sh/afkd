//! `parallel` (reference §4.11): each branch on a thread of its own, under a run token
//! of its own, at most `max` at once, and the first failure cancelling the rest.

use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use afkd_lang::ir::{self, Iter, ParallelBody};

use super::frame::Frame;
use super::value::Val;
use super::{bind_loop, expected, millis, Ctl, Evaluator, Fault, RUN_STACK};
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

/// A branch that ended: its index, how, and how long it ran.
type Ended = (usize, Result<(), Fault>, Duration);

impl Evaluator<'_, '_> {
    /// `parallel(max=N) { }` or `parallel(max=N) for … { }` as a `Parallel` node, the
    /// statement failing with the first failing branch's fault.
    pub(super) fn parallel(
        &self,
        frame: &mut Frame,
        max: Option<&ir::Expr>,
        body: &ParallelBody,
        ctx: &RunContext,
    ) -> Result<Ctl, Fault> {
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
        let started = self.seams.clock.now();
        let fault = self.branches(frame, branches, max, &ctx.with_node(id));
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match fault {
            Some(_) => NodeStatus::Failed,
            None => NodeStatus::Ok,
        };
        ctx.trace
            .closed(id, status, millis(elapsed), None, None, None, None);
        match fault {
            Some(fault) => Err(fault),
            None => Ok(Ctl::Next),
        }
    }

    /// Runs `branches` in written order, at most `max` at once, each from a copy of
    /// `frame`: the first failure, which stops launching and cancels the branches still
    /// running, or `None` when every branch ended ok.
    fn branches(
        &self,
        frame: &Frame,
        branches: Vec<Branch<'_>>,
        max: Option<usize>,
        ctx: &RunContext,
    ) -> Option<Fault> {
        // Cancelled by the first failure, and by a service stop on the run's own
        // token; a drain only winds it down, so every branch still launches.
        let stop = ctx.stop.child();
        let total = branches.len();
        let max = max.unwrap_or(total);
        let (tx, rx) = mpsc::channel::<Ended>();
        thread::scope(|scope| {
            let mut pending = branches.into_iter().enumerate();
            let mut launched = 0;
            // Each branch still running: its token, and its node.
            let mut running: BTreeMap<usize, (RunToken, u64)> = BTreeMap::new();
            let mut fault: Option<Fault> = None;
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
                    let branch_ctx = branch_ctx.with_node(node);
                    let mut branch_frame = frame.clone();
                    branch_frame.push();
                    let branch_tx = tx.clone();
                    let spawned = thread::Builder::new().stack_size(RUN_STACK).spawn_scoped(
                        scope,
                        move || {
                            let tx = branch_tx;
                            let started = self.seams.clock.now();
                            let ran = panic::catch_unwind(AssertUnwindSafe(|| {
                                self.branch(&mut branch_frame, branch, &branch_ctx)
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
                    running.insert(index, (token, node));
                    launched += 1;
                }
                if running.is_empty() {
                    break;
                }
                // The coordinator holds a sender, so this only waits on a branch.
                let Ok((index, result, elapsed)) = rx.recv() else {
                    break;
                };
                let Some((_, node)) = running.remove(&index) else {
                    continue;
                };
                let status = match &result {
                    Ok(()) => NodeStatus::Ok,
                    Err(_) if fault.is_some() => NodeStatus::Killed,
                    Err(_) => NodeStatus::Failed,
                };
                ctx.trace
                    .closed(node, status, millis(elapsed), None, None, None, None);
                if let (Err(first), None) = (result, &fault) {
                    stop.stop();
                    // One thread per ladder, so a branch that ignores SIGTERM does not
                    // hold back the next one's.
                    for (token, _) in running.values() {
                        let token = token.clone();
                        scope.spawn(move || {
                            self.seams
                                .process
                                .terminate_group(token.as_str(), CANCEL_GRACE);
                        });
                    }
                    fault = Some(first);
                }
            }
            // A service stop that kept branches from starting fails the statement
            // rather than passing it off as done.
            match fault {
                None if launched < total => Some(frame.fault("stopped")),
                fault => fault,
            }
        })
    }

    /// Runs one branch in its own copy of the frame.
    fn branch(&self, frame: &mut Frame, branch: Branch<'_>, ctx: &RunContext) -> Result<(), Fault> {
        let ctl = match branch {
            Branch::Stmt(stmt) => self.stmt(frame, stmt, ctx)?,
            Branch::Item { stmt, key, value } => {
                bind_loop(frame, stmt, key, value);
                self.stmts(frame, &stmt.body.stmts, ctx)?
            }
        };
        match ctl {
            Ctl::Next => Ok(()),
            Ctl::Break => Err(frame.fault("`break` cannot leave a parallel branch")),
            Ctl::Continue => Err(frame.fault("`continue` cannot leave a parallel branch")),
            Ctl::Return(_) => Err(frame.fault("`return` cannot leave a parallel branch")),
        }
    }
}
