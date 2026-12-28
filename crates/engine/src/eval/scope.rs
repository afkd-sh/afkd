//! `with` (reference §4.12) and `jailed` (§8.2): a block run inside a scope, set up before
//! it and torn down after it however it ends.

use std::collections::BTreeMap;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::Duration;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Block, Callee, DefRef, Expr};
use afkd_lang::{QueuePriority, MAX_QUEUE_WEIGHT};

use super::expr::{plugin_label, PluginArgs};
use super::frame::Frame;
use super::node::{close_with_usage, Flow, Node};
use super::stdlib::{def, optional_string, string, write_reason};
use super::value::Val;
use super::{expected, vars, Ctl, Evaluator, Fault, Interpreter, Jail, Usage, UsageSum};
use crate::context::RunContext;
use crate::jail::wire::{ContextSnapshot, Ended, Program, Start, StartBody};
use crate::queue::{wait_for_lane, Place};
use crate::signal::Signal;
use crate::sync::{lock, StopToken};
use crate::trace::{NodeKind, NodeStatus};
use crate::worktree::Worktree;

/// How long a `with fs.lock(…)` block waits between two tries at a lock someone holds.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Why a jailed block fails when its jail ends with the other kind of end than the block's own.
const WRONG_END: &str = "the jail ended in a way its block cannot";

/// How a scope that may wait for its place ended: the signal its block gave, or the fault of
/// a wait that never gave the block its turn, and whether a stop cut that wait (§17.6).
#[derive(Debug)]
pub(super) struct Waited {
    pub(super) signal: Signal,
    /// A stop cut the wait before the block ran. Never set for a place the run held, a lane
    /// the daemon does not have, a file that would not open or a wait that failed otherwise.
    pub(super) stopped: bool,
}

impl Waited {
    /// What `signal` is, no stop having cut a wait.
    fn of(signal: Signal) -> Self {
        Self {
            signal,
            stopped: false,
        }
    }
}

/// A scope `with` enters (§15.2), its argument evaluated.
pub(super) enum Withable {
    /// `queue(q, ~priority, ~weight)`: the lane's identity, and the place the block takes on
    /// it.
    Queue { lane: String, place: Place },
    /// `unqueue(q)`: the lane's identity, whose place the block gives back.
    Unqueue { lane: String },
    /// `git.worktree(rev, ~repo)`: the revision the worktree is cut from, and the checkout it
    /// is cut in as the call wrote it, `None` for the run's own, with the call's arguments as
    /// written.
    Worktree {
        rev: String,
        repo: Option<String>,
        written: String,
    },
    /// `fs.temp_dir()`.
    TempDir,
    /// `fs.lock(path)`: the path as the call was given it, and the call's arguments as
    /// written.
    Lock { path: String, written: String },
    /// `env.vars(vars)`: the variables overlaid.
    Env(BTreeMap<String, String>),
    /// `<leaf>.name(args)`: plugin `install`'s withable `withable`, set up and torn down
    /// by the plugin (§15.2), its arguments evaluated to data, and as written.
    Plugin {
        install: String,
        withable: String,
        args: PluginArgs,
        written: String,
    },
    /// A config's own proc that returns an `afkd.Scope` (§4.12): its setup run, holding the
    /// `cleanup` proc of the scope it gave.
    Own { cleanup: Val },
}

/// The context a scope's `cleanup` runs under (§17.6): a fresh stop, wound down when the
/// run's has tripped, so the cleanup runs as code does under a drain and not even an abandon
/// cuts its commands short.
fn cleanup_context(ctx: &RunContext) -> RunContext {
    let token = StopToken::new();
    if ctx.stop.is_stopped() {
        token.wind_down();
    }
    ctx.clone().with_stop(token)
}

/// What a `with` gives once its `cleanup` ran with `cleaned`: a cleanup that failed fails the
/// run, unless the block failed on its own, whose fault stands, the cleanup's written to the
/// run's log beside it.
fn after_cleanup<R>(
    result: Result<R, Fault>,
    cleaned: Result<Val, Fault>,
    ctx: &RunContext,
) -> Result<R, Fault> {
    let Err(also) = cleaned else {
        return result;
    };
    match result {
        Err(fault) if fault.unwinds.is_none() => {
            ctx.log_diagnostic(&format!("the scope's cleanup failed too: {}", also.reason));
            Err(fault)
        }
        _ => Err(also),
    }
}

/// The place `with queue(q, ~priority, ~weight)` takes on `lane` (§9.2): `Normal` at weight 1
/// unless the call says otherwise. A weight outside 1 to [`MAX_QUEUE_WEIGHT`], which only a
/// value known at run time reaches past the checker, fails at the `with`.
fn place(
    frame: &Frame,
    lane: &str,
    priority: Option<Val>,
    weight: Option<Val>,
) -> Result<Place, Fault> {
    let priority = match priority {
        None => QueuePriority::Normal,
        Some(Val::Str(word)) => QueuePriority::from_word(&word)
            .ok_or_else(|| frame.fault(format!("queue({lane}): {word} is no priority")))?,
        Some(other) => {
            let fault = expected(
                &format!("queue({lane})'s priority"),
                "an afkd.Priority",
                &other,
            );
            return Err(frame.fault(fault));
        }
    };
    let weight = match weight {
        None => NonZeroU32::MIN,
        Some(Val::Int(n)) => u32::try_from(n)
            .ok()
            .and_then(NonZeroU32::new)
            .filter(|weight| weight.get() <= MAX_QUEUE_WEIGHT)
            .ok_or_else(|| {
                frame.fault(format!(
                    "queue({lane}): weight must be 1 to {MAX_QUEUE_WEIGHT}, not {n}"
                ))
            })?,
        Some(other) => {
            let fault = expected(&format!("queue({lane})'s weight"), "an int", &other);
            return Err(frame.fault(fault));
        }
    };
    Ok(Place::new(priority, weight))
}

impl Evaluator<'_, '_> {
    /// `with scope { body }`: the body run inside the scope, whose teardown runs
    /// before the body's end, a `break`, `continue` or `return` included, leaves it. A scope
    /// that cannot be set up fails at the `with`, its body not run: a plugin that
    /// refuses to set its scope up among them.
    pub(super) fn with_(
        &self,
        frame: &mut Frame,
        scope: &Expr,
        body: &Block,
        ctx: &RunContext,
    ) -> Result<Ctl, Fault> {
        let withable = self.withable(frame, scope, ctx)?;
        self.within(frame, withable, ctx, |this, frame, inner| {
            this.block(frame, body, inner)
        })
    }

    /// `jailed j { body }`: the body run inside the jail `jail`, over the interpreter's jail
    /// host. A block's `return`, `break` and `continue` cannot leave it: the checker refuses
    /// each.
    pub(super) fn jailed_(
        &self,
        frame: &Frame,
        jail: &DefRef,
        body: &Block,
        ctx: &RunContext,
    ) -> Result<Ctl, Fault> {
        match self.jailed(frame, jail, body, false, ctx)? {
            Ended::Ctl(ctl) => Ok(ctl),
            Ended::Value(_) => Err(frame.fault(WRONG_END)),
        }
    }

    /// `with scope { body }` used as a value (§7.8): the body's value, given once the
    /// scope's teardown has run.
    pub(super) fn with_value(
        &self,
        frame: &mut Frame,
        scope: &Expr,
        body: &Block,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let withable = self.withable(frame, scope, ctx)?;
        self.within(frame, withable, ctx, |this, frame, inner| {
            this.block_value(frame, body, inner)
        })
    }

    /// `jailed j { body }` used as a value (§8.2): the body's value, given once the jail is
    /// left.
    pub(super) fn jailed_value(
        &self,
        frame: &Frame,
        jail: &DefRef,
        body: &Block,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        match self.jailed(frame, jail, body, true, ctx)? {
            Ended::Value(value) => Ok(value),
            Ended::Ctl(_) => Err(frame.fault(WRONG_END)),
        }
    }

    /// Runs `body` in the jail `jail`: sends it with a copy of the frame to the interpreter's
    /// jail host, inside the jail's `Sandbox` node, and folds what the jail spent and deferred
    /// into this run's. Gives how it ended, which a fault located already is, a `return`,
    /// `break` or `continue` that left a block whose value is used included. A jail the host
    /// could not run fails at the block, its reason recorded by the host; a jail that is
    /// unknown fails there, unrecorded.
    fn jailed(
        &self,
        frame: &Frame,
        jail: &DefRef,
        body: &Block,
        value_used: bool,
        ctx: &RunContext,
    ) -> Result<Ended, Fault> {
        if jail.identity == afkd_lang::UNCONFINED {
            // The built-in jail (§8.3) runs the body in place, on a copy of the frame, with no
            // jail host, nothing pushed onto the sandbox stack and no spending to fold. Its
            // node and scope always call the body, which leaves the block's result here.
            let mut copy = frame.clone();
            let mut result = Err(frame.fault("the built-in jail did not run its block"));
            self.seams
                .traced(Some(sandbox_node(afkd_lang::UNCONFINED)), ctx, |ctx| {
                    Interpreter::unconfined_scope(ctx, |inner| {
                        Flow::summed(inner, |inner| {
                            result = if value_used {
                                self.block_value(&mut copy, body, inner).map(Ended::Value)
                            } else {
                                self.block(&mut copy, body, inner).map(Ended::Ctl)
                            };
                            match &result {
                                Ok(_) => Signal::Proceed,
                                // A `return`, `break` or `continue` that leaves a value's block
                                // is no failure.
                                Err(fault) if fault.unwinds.is_some() => Signal::Proceed,
                                Err(fault) => Signal::Fault(fault.reason.clone()),
                            }
                        })
                    })
                });
            return result;
        }
        let mut ran = None;
        let signal = self.seams.in_sandbox(&jail.identity, ctx, |inner| {
            let before = lock(&self.spent).clone();
            let start = Start {
                program: Program::of(self.seams),
                body: StartBody::Block {
                    block: body.clone(),
                    frame: frame.clone(),
                    value_used,
                },
                context: ContextSnapshot::of(inner),
                spent: before.clone(),
            };
            let jailed = self.seams.jails.run(&Jail::new(self.seams, &start, inner));
            let (result, flow) = match jailed.into_result() {
                Err(why) => (
                    Err(frame.fault(&why).traced()),
                    Flow::of(Signal::Fault(why)),
                ),
                Ok(done) => {
                    self.fold_usage(done.usage, inner);
                    {
                        // What else the run sent while the jail ran is kept beside its own.
                        let mut spent = lock(&self.spent);
                        let mut end = done.spending;
                        end.absorb(&spent.since(&before));
                        *spent = end;
                    }
                    lock(&self.deferred).extend(done.deferred);
                    let signal = match &done.ended {
                        Ok(_) => Signal::Proceed,
                        // A `return`, `break` or `continue` that leaves a value's block is no
                        // failure.
                        Err(fault) if fault.unwinds.is_some() => Signal::Proceed,
                        Err(fault) => Signal::Fault(fault.reason.clone()),
                    };
                    let flow = Flow {
                        usage: done.usage,
                        ..Flow::of(signal)
                    };
                    (done.ended, flow)
                }
            };
            ran = Some(result);
            flow
        });
        match (ran, signal) {
            (Some(result), _) => result,
            (None, Signal::Fault(reason)) => Err(frame.fault(reason)),
            (None, _) => Err(frame.fault("the jail did not run its block")),
        }
    }

    /// Runs `body` inside `withable`, which tears down once it has run, however it ends,
    /// before what it gives is given.
    fn within<R>(
        &self,
        frame: &mut Frame,
        withable: Withable,
        ctx: &RunContext,
        body: impl FnOnce(&Self, &mut Frame, &RunContext) -> Result<R, Fault>,
    ) -> Result<R, Fault> {
        // The scopes whose node holds why a setup that fails did, where it arose.
        let says_why = matches!(
            withable,
            Withable::Worktree { .. }
                | Withable::TempDir
                | Withable::Lock { .. }
                | Withable::Plugin { .. }
        );
        // The scope whose end waits for something, which a stop can cut after the block ran.
        // That fails the run: only a wait cut before the block ran is a stopped run (§17.6).
        let retakes = matches!(withable, Withable::Unqueue { .. });
        let at = frame.line;
        let mut ran = None;
        let run = |inner: &RunContext| {
            let result = body(self, frame, inner);
            let signal = match &result {
                Ok(_) => Signal::Proceed,
                // A `return`, `break` or `continue` that leaves a value's block is no failure.
                Err(fault) if fault.unwinds.is_some() => Signal::Proceed,
                Err(fault) => Signal::Fault(fault.reason.clone()),
            };
            ran = Some(result);
            signal
        };
        let mut stopped_waiting = false;
        let signal = match withable {
            Withable::Queue { lane, place } => {
                let waited = self
                    .seams
                    .in_queue(&lane, place, ctx, |inner| Flow::summed(inner, run));
                stopped_waiting = waited.stopped;
                waited.signal
            }
            Withable::Unqueue { lane } => self
                .seams
                .in_unqueue(&lane, ctx, |inner| Flow::summed(inner, run)),
            Withable::Worktree { rev, repo, written } => {
                self.seams
                    .in_worktree(&rev, repo.as_deref(), &written, ctx, |inner| {
                        Flow::summed(inner, run)
                    })
            }
            Withable::TempDir => self
                .seams
                .in_temp_dir(ctx, |inner| Flow::summed(inner, run)),
            Withable::Lock { path, written } => {
                let waited = self
                    .seams
                    .in_lock(&path, &written, ctx, |inner| Flow::summed(inner, run));
                stopped_waiting = waited.stopped;
                waited.signal
            }
            // Dropping the overlaid context is the teardown.
            Withable::Env(vars) => run(&ctx.with_env(&vars)),
            Withable::Plugin {
                install,
                withable,
                args,
                written,
            } => self.in_plugin_scope(&install, &withable, args, &written, ctx, run),
            // The setup ran already; the cleanup runs after the block, whatever it gave.
            Withable::Own { cleanup } => {
                let signal = run(ctx);
                let cleaned = self.call_value(frame, &cleanup, Vec::new(), &cleanup_context(ctx));
                ran = ran.map(|result| after_cleanup(result, cleaned, ctx));
                signal
            }
        };
        match (ran, signal) {
            // A place that could not be taken again after the block fails the run, unless the
            // block failed on its own, whose fault stands.
            (Some(result), Signal::Fault(reason))
                if retakes && !matches!(&result, Err(fault) if fault.unwinds.is_none()) =>
            {
                // At the `with`, not at the last statement the block ran.
                frame.line = at;
                Err(frame.fault(reason))
            }
            (Some(result), _) => result,
            (None, Signal::Fault(reason)) => {
                let fault = frame.fault(reason);
                let fault = if says_why { fault.traced() } else { fault };
                Err(if stopped_waiting {
                    fault.stopped_waiting()
                } else {
                    fault
                })
            }
            (None, _) => Err(frame.fault("the withable did not run its block")),
        }
    }

    /// The `afkd.Scope` the call `scope` names, its arguments evaluated.
    pub(super) fn withable(
        &self,
        frame: &mut Frame,
        scope: &Expr,
        ctx: &RunContext,
    ) -> Result<Withable, Fault> {
        let Expr::Call { callee, args } = scope else {
            return Err(frame.fault("with takes an afkd.Scope"));
        };
        match callee {
            Callee::Std {
                ns: None,
                name: "queue",
            } => {
                let [queue, priority, weight] =
                    self.bind(frame, args, ["q", "priority", "weight"], ctx)?;
                let lane = def(frame, queue, DefKind::Queue)?;
                // The lane its configuration declares, the one the daemon's registry holds.
                let lane = ctx.qualified(&lane);
                let place = place(frame, &lane, priority, weight)?;
                Ok(Withable::Queue { lane, place })
            }
            Callee::Std {
                ns: None,
                name: "unqueue",
            } => {
                let [queue] = self.bind(frame, args, ["q"], ctx)?;
                let lane = def(frame, queue, DefKind::Queue)?;
                Ok(Withable::Unqueue {
                    lane: ctx.qualified(&lane),
                })
            }
            Callee::Std {
                ns: Some("git"),
                name: "worktree",
            } => {
                let ([rev, repo], written) =
                    self.bind_written(frame, args, ["rev", "repo"], ctx)?;
                Ok(Withable::Worktree {
                    rev: string(frame, rev, "the revision")?,
                    repo: optional_string(frame, repo, "git.worktree's repo")?,
                    written,
                })
            }
            Callee::Std {
                ns: Some("fs"),
                name: "temp_dir",
            } => {
                self.bind(frame, args, [], ctx)?;
                Ok(Withable::TempDir)
            }
            Callee::Std {
                ns: Some("fs"),
                name: "lock",
            } => {
                let ([path], written) = self.bind_written(frame, args, ["path"], ctx)?;
                Ok(Withable::Lock {
                    path: string(frame, path, "fs.lock's path")?,
                    written,
                })
            }
            Callee::Std {
                ns: Some("env"),
                name: "vars",
            } => {
                let [vars_arg] = self.bind(frame, args, ["vars"], ctx)?;
                Ok(Withable::Env(vars(frame, vars_arg, "vars")?))
            }
            Callee::Plugin { install, action } => {
                let (args, written) = self.plugin_args(frame, install, action, args, ctx)?;
                Ok(Withable::Plugin {
                    install: install.clone(),
                    withable: action.clone(),
                    args,
                    written,
                })
            }
            // A config's own proc: its body is the setup, run now, so a fault in it ends the
            // `with` before any block or cleanup runs.
            Callee::Proc(_) => match self.eval(frame, scope, ctx)? {
                Val::Map(mut fields) => match fields.remove("cleanup") {
                    Some(cleanup) => Ok(Withable::Own { cleanup }),
                    None => Err(frame.fault("with's scope has no cleanup")),
                },
                other => {
                    let fault = expected("with's scope", "an afkd.Scope", &other);
                    Err(frame.fault(fault))
                }
            },
            _ => Err(frame.fault("with takes an afkd.Scope")),
        }
    }

    /// Runs `body` inside the scope of plugin `install`'s withable `withable` (§15.2):
    /// set up over the route its actions take (§16.3), the context's trigger child when
    /// it serves `install` and a child for the block otherwise, then torn down after
    /// `body` however it ended. A setup the plugin refuses is the fault returned, `body`
    /// not run; a teardown it refuses is a `Failed` on the scope's node, and `body`'s signal
    /// stands.
    ///
    /// The scope's `Call` node opens once the setup has returned, so the secrets it
    /// registered are masked in its label, holds the block, and closes after the teardown. A
    /// refused setup opens and closes it failed, holding why. It closes with the usage of the
    /// sends under the block, none for a setup refused.
    fn in_plugin_scope(
        &self,
        install: &str,
        withable: &str,
        args: PluginArgs,
        written: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        let started = self.seams.clock.now();
        let entered = if ctx.actions.serves(install) {
            ctx.actions.enter(install, withable, args)
        } else {
            self.seams.plugin_calls.enter(install, withable, args, ctx)
        };
        let label = plugin_label(install, withable, written);
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Call, label, String::new());
        let scope = match entered {
            Ok(scope) => scope,
            Err(reason) => {
                ctx.trace.failed(Some(id), reason.clone());
                let span = self.seams.clock.now().saturating_duration_since(started);
                close_with_usage(ctx, id, NodeStatus::Failed, span, &Usage::default());
                return Signal::Fault(reason);
            }
        };
        let sum = UsageSum::default();
        let signal = body(&ctx.with_node(id).summing(&sum));
        if let Err(reason) = scope.exit() {
            ctx.trace.failed(Some(id), reason);
        }
        let status = match signal {
            Signal::Fault(_) => NodeStatus::Failed,
            Signal::Proceed | Signal::Break => NodeStatus::Ok,
        };
        let span = self.seams.clock.now().saturating_duration_since(started);
        close_with_usage(ctx, id, status, span, &sum.total());
        signal
    }
}

impl Interpreter<'_> {
    /// Runs `body` inside a worktree cut from `rev` for `with git.worktree(rev, ~repo)`
    /// (reference §4.12), of the checkout at `repo` when it names one: a `Worktree` node and
    /// teardown. The node opens once the copy is cut, labelled with the
    /// call as written, `git.worktree(args)`, the checkout's absolute path its detail; a cut
    /// that is refused still opens it, with no detail, and closes it failed, holding why.
    /// Otherwise the node closes by `body`'s signal; the signal returned is `body`'s, or the
    /// fault that kept it from running. A copy teardown cannot remove is a `Failed` on the
    /// node, and `body`'s signal stands. A worktree inside another of the same repository,
    /// with no `parallel` branch or tool call between the two, fails at the `with`, `body`
    /// not run. The node closes with the usage of `body`'s flow.
    pub(super) fn in_worktree(
        &self,
        rev: &str,
        repo: Option<&str>,
        written: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Signal {
        ctx.report.step_entered("in_worktree");
        // A relative checkout starts at the current directory, as a command's path does.
        let repo = repo.map(|repo| ctx.working_dir.join(repo));
        // Cut the copy knowing the ones the run has open around it, so one of the same
        // repository is refused rather than cleared.
        let created =
            self.worktrees
                .create(rev, repo.as_deref(), &ctx.run_token, &ctx.worktrees_held);
        // A service's working directory can be relative, so the path recorded is made
        // absolute, as `path.abs` does; one that cannot be stays as it is.
        let detail = match &created {
            Ok(worktree) => {
                let path = worktree.path();
                std::path::absolute(path)
                    .unwrap_or_else(|_| path.to_path_buf())
                    .to_string_lossy()
                    .into_owned()
            }
            Err(_) => String::new(),
        };
        let node = (
            NodeKind::Worktree,
            format!("git.worktree({written})"),
            detail,
        );
        self.traced(Some(node), ctx, |ctx| match created {
            Ok(worktree) => self.worktree_scope(worktree, ctx, body),
            Err(err) => Flow::of(Signal::Fault(err.to_string())).failing(err.to_string()),
        })
        .0
        .signal
    }

    /// Runs `body` confined by the jail named `name` for `jailed j`
    /// (reference §8.2): a `Sandbox` node, closed with the usage of `body`'s flow.
    pub(super) fn in_sandbox(
        &self,
        name: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Signal {
        self.traced(Some(sandbox_node(name)), ctx, |ctx| {
            self.sandbox_scope(name, ctx, body)
        })
        .0
        .signal
    }

    /// Runs `body` on one place of the lane `lane` for `with queue(q, …)` (reference §4.12),
    /// waiting at `place` as its service's member of the lane: a `Queue` node around `body`,
    /// the place given back however `body` ends. A lane the run
    /// already holds, through its service or an enclosing block, is gone straight through,
    /// taking no second place.
    ///
    /// A block that has to wait opens a `QueueWait` node and announces the wait to the
    /// reporter until its place is taken. Only a cancel cuts the wait: a drain leaves the run
    /// to finish, so it waits for its place. A cut wait fails at the `with`, `body` not run,
    /// and marks the wait [`Waited::stopped`] when the run's own stop is cancelled, so the run
    /// ends stopped rather than failed (§17.6). The `Queue` node closes with the usage of
    /// `body`'s flow.
    pub(super) fn in_queue(
        &self,
        lane: &str,
        place: Place,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Waited {
        if ctx.holds_lane(lane) {
            return Waited::of(body(ctx).signal);
        }
        // `validate` refuses a queue declaration outside the daemon, so a miss is a wiring bug.
        let Some(lanes) = self.lanes else {
            return Waited::of(Signal::Fault(format!(
                "queue({lane}) has no lanes outside the daemon"
            )));
        };
        // A copy spends its service's share, as the service's own runs on the lane do.
        let member = ctx.service.as_deref().unwrap_or_default();
        let member = afkd_lang::instance_base(member).unwrap_or(member);
        // A retake of the place is cut by this scope's own stop alone, not a tool call's
        // under it, and a cut one cancels that stop. It is a child of the run's, so the
        // cancel ends the body and no more: the run's own token is never cancelled by it.
        let scope_stop = ctx.stop.child();
        // The host holds the place to the end of `body`, so it is given back however it ends.
        let held = lanes.hold(
            lane,
            member,
            place,
            scope_stop.clone(),
            ctx,
            self.clock,
            Box::new(|held| {
                let node = (NodeKind::Queue, lane.to_owned(), String::new());
                self.traced(Some(node), ctx, |ctx| {
                    ctx.report.step_entered(&format!("queue {lane}"));
                    body(&ctx.with_lane_held(held).with_stop(scope_stop))
                })
                .0
                .signal
            }),
        );
        match held {
            Some(signal) => Waited::of(signal),
            // A failed ask of a jail's lane is no stop: only a cancelled stop marks the wait.
            None => Waited {
                signal: Signal::Fault(format!("stopped while waiting on queue {lane}")),
                stopped: ctx.stop.is_cancelled(),
            },
        }
    }

    /// Runs `body` with the run's place on the lane `lane` given back, for `with unqueue(q)`
    /// (reference §4.12): an `Unqueue` node around `body`, and after it the wait for the
    /// place again, at the place's own level and weight, which is the node's last child, a
    /// `QueueWait` when it has to wait. The next waiter on the lane goes meanwhile.
    ///
    /// A script has no lanes, so there `body` only runs. A run that holds no place on the lane
    /// fails at the `with`, and so does one in a `parallel` branch of a place held outside it,
    /// since the other branches still run on it; `body` is not run in either. A cancel that
    /// cuts the wait for the place again fails the run with `stopped while waiting on queue
    /// <lane>`, unless `body` failed, whose fault stands; a drain waits for the place. The run
    /// still fails, not stops, because `body` has run (§17.6). The node closes with the usage
    /// of `body`'s flow.
    pub(super) fn in_unqueue(
        &self,
        lane: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Signal {
        if self.lanes.is_none() {
            return body(ctx).signal;
        }
        let Some(held) = ctx.held_place(lane) else {
            return Signal::Fault(format!("unqueue({lane}): the run holds no place on it"));
        };
        if held.shared {
            return Signal::Fault(format!(
                "unqueue({lane}): the other branches run on this place"
            ));
        }
        let place = held.place.clone();
        let node = (NodeKind::Unqueue, lane.to_owned(), String::new());
        self.traced(Some(node), ctx, |ctx| {
            ctx.report.step_entered(&format!("unqueue {lane}"));
            place.step_aside();
            let flow = body(&ctx.without_lane(lane));
            // Cut by the place's own stop, the run's, not by `ctx.stop`: a tool call's stop
            // ends the call, and the run must not go on without the place it left behind.
            let back = wait_for_lane(lane, ctx, self.clock, |announce| {
                place.step_back(announce).then_some(())
            });
            match (&flow.signal, back) {
                // The block's own fault stands over a stop that cut the wait.
                (Signal::Fault(_), _) | (_, Some(())) => flow,
                (_, None) => {
                    let fault = format!("stopped while waiting on queue {lane}");
                    Flow {
                        usage: flow.usage,
                        ..Flow::of(Signal::Fault(fault.clone()))
                    }
                    .failing(fault)
                }
            }
        })
        .0
        .signal
    }

    /// Runs `body` in a new directory for `with fs.temp_dir()` (reference §4.12): an `Fs` node
    /// labelled `fs.temp_dir()`, and with the directory after it once it is made, `temp-<n>`
    /// under the run's scratch dir with the first free `n` from 1, as the current directory of
    /// `body`, removed after it however it ends. A directory that cannot be made fails at the
    /// `with`, `body` not run; one that cannot be removed is a `Failed` on the node, and
    /// `body`'s signal stands. The node closes with the usage of `body`'s flow.
    pub(super) fn in_temp_dir(
        &self,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Signal {
        let node = (NodeKind::Fs, "fs.temp_dir()".to_owned(), String::new());
        self.traced(Some(node), ctx, |ctx| {
            let dir = match self.make_temp_dir(&ctx.scratch_dir) {
                Ok(dir) => dir,
                Err(fault) => return Flow::of(Signal::Fault(fault.clone())).failing(fault),
            };
            if let Some(id) = ctx.trace_node {
                ctx.trace
                    .relabeled(id, format!("fs.temp_dir() {}", dir.display()));
            }
            let inner = RunContext {
                working_dir: dir.clone(),
                ..ctx.clone()
            };
            let flow = body(&inner);
            // Teardown always runs and never masks the body's outcome.
            if let Err(err) = self.fs.remove_dir_all(&dir) {
                let reason = format!("fs.temp_dir: could not remove {}: {err}", dir.display());
                ctx.trace.failed(ctx.trace_node, reason);
            }
            flow
        })
        .0
        .signal
    }

    /// Makes `temp-<n>` under `scratch`, the first `n` from 1 that is free, or says why it
    /// could not.
    fn make_temp_dir(&self, scratch: &Path) -> Result<PathBuf, String> {
        let mut n = 0_u32;
        loop {
            n += 1;
            let dir = scratch.join(format!("temp-{n}"));
            match self.fs.create_dir(&dir) {
                Ok(()) => return Ok(dir),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    let reason = write_reason(&err);
                    return Err(format!(
                        "fs.temp_dir: could not create {}: {reason}",
                        dir.display()
                    ));
                }
            }
        }
    }

    /// Runs `body` holding an exclusive lock on the file `path` for `with fs.lock(path)`
    /// (reference §4.12): an `Fs` node labelled `fs.lock(args)`, the call as written, around
    /// the wait and `body`, the lock released however `body` ends. A file the run already
    /// holds the lock on, through an enclosing block, is gone straight through, taking no
    /// second lock.
    ///
    /// A lock someone else holds is tried again every [`LOCK_POLL`]. Only a cancel of the
    /// run's stop cuts the wait: a drain leaves the run to finish, so it waits for the lock.
    /// A cut wait, or a file that cannot be opened, fails at the `with`, `body` not run; a cut
    /// wait marks the result [`Waited::stopped`] (§17.6). The node closes with the usage of
    /// `body`'s flow.
    pub(super) fn in_lock(
        &self,
        path: &str,
        written: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Waited {
        let resolved = ctx.resolve_path(path);
        if ctx.holds_lock(&resolved) {
            return Waited::of(body(ctx).signal);
        }
        let node = (NodeKind::Fs, format!("fs.lock({written})"), String::new());
        let flow = self
            .traced(Some(node), ctx, |ctx| {
                // A token nothing flips: what a wait under a wound-down `ctx.stop` parks on, so a
                // drain neither cuts the wait nor makes its poll return at once and spin.
                let calm = StopToken::new();
                // Held to the end of this closure, so the lock is released however `body` ends.
                let _lock = loop {
                    match self.fs.try_lock(&resolved) {
                        Ok(Some(lock)) => break lock,
                        Ok(None) => {}
                        Err(err) => {
                            let reason = write_reason(&err);
                            let fault = format!("fs.lock: could not open {path}: {reason}");
                            return Flow::of(Signal::Fault(fault.clone())).failing(fault);
                        }
                    }
                    // Only a cancel cuts the wait: a drain leaves the run to finish.
                    if ctx.stop.is_cancelled() {
                        let fault = format!("stopped while waiting on lock {path}");
                        return Flow {
                            stopped_waiting: true,
                            ..Flow::of(Signal::Fault(fault.clone()))
                        }
                        .failing(fault);
                    }
                    // Live, `ctx.stop` wakes the wait at once on a cancel; wound down, it would
                    // return at once, so the wait is made on `calm` and the poll still paces.
                    let pace = if ctx.stop.is_stopped() {
                        &calm
                    } else {
                        &ctx.stop
                    };
                    let _ = self.clock.wait(LOCK_POLL, pace);
                };
                body(&ctx.with_lock_held(&resolved))
            })
            .0;
        Waited {
            signal: flow.signal,
            stopped: flow.stopped_waiting,
        }
    }

    /// The body of a worktree scope, inside the node that names the copy `worktree`: `body`
    /// runs with the working dir switched to the copy, which is then torn down.
    fn worktree_scope(
        &self,
        worktree: Worktree,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        // The copy's backing store lives outside the working tree, so it is stamped on the
        // body's context for a confined spawn to reach; otherwise its work is discarded at
        // teardown. The scratch dir still points outside the copy.
        // The copy is the body's current dir, which a jail binds only as its policy grants
        // it, so it joins the store: bound read-write with it, its carve-outs read-only.
        let mut store = worktree.backing_store().clone();
        store.read_write.insert(0, worktree.path().to_path_buf());
        let inner = RunContext {
            working_dir: worktree.path().to_path_buf(),
            ..ctx.with_backing_store(store).with_worktree_held(&worktree)
        };
        let flow = body(&inner);
        // Teardown always runs and never masks the body's outcome: a copy git refuses to
        // remove is a `Failed` on the worktree's own node, as a temp dir's is, and the body's
        // flow stands.
        if let Err(reason) = self.worktrees.teardown(worktree) {
            ctx.trace.failed(ctx.trace_node, reason);
        }
        // A failure the body's own node holds is not the scope's.
        Flow {
            failure: None,
            ..flow
        }
    }

    /// The body of a jail scope: a `jailed j`'s, or a service's own jail
    /// around its slot's code.
    pub(super) fn sandbox_scope(
        &self,
        name: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report.step_entered(&format!("jail {name}"));
        // Push the resolved policy for the body's extent, named, so a spawn inside sees the
        // meet of every enclosing scope and an http refusal names its sandbox. `validate`
        // resolved the name at load, so a miss is a wiring bug: fault rather than silently
        // run unconfined.
        let declared = ctx.qualified(name);
        let Some((_, policy)) = self.sandboxes.iter().find(|(n, _)| *n == declared) else {
            return Flow::of(Signal::Fault(format!("unknown jail '{name}'")));
        };
        let inner = ctx.with_pushed_sandbox(policy.clone().named(name));
        let flow = body(&inner);
        // A failure the body's own node holds is not the scope's.
        Flow {
            failure: None,
            ..flow
        }
    }

    /// The body of the built-in jail `unconfined`'s scope (reference §8.3): announced as a jail
    /// scope is, then run in place. It looks up no policy and pushes none, so the body sees
    /// the host, the daemon's whole environment and any jail around it as it would outside.
    /// The body runs on a copy of the context that is [`unconfined`](RunContext::unconfined),
    /// so an agent may run in it with no jail in force.
    pub(super) fn unconfined_scope(
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report
            .step_entered(&format!("jail {}", afkd_lang::UNCONFINED));
        let flow = body(&ctx.with_unconfined());
        // A failure the body's own node holds is not the scope's.
        Flow {
            failure: None,
            ..flow
        }
    }
}

/// The `Sandbox` node a sandbox scope named `name` opens.
pub(super) fn sandbox_node(name: &str) -> Node {
    (NodeKind::Sandbox, name.to_owned(), String::new())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, PoisonError};

    use afkd_lang::SettingsTree;

    use super::*;
    use crate::command::CommandRunner;
    use crate::eval::fixture::{ctx, traced_ctx, Parts};
    use crate::filesystem::FileSystem;
    use crate::queue::{LaneHost, QueueRegistry};
    use crate::report::ReportHandle;
    use crate::sandbox::SandboxPolicy;
    use crate::sync::StopToken;
    use crate::testutil::{MockWorktrees, RecordingReporter, Tick};
    use crate::trace::TraceEvent;
    use crate::worker::RunOutcome;
    use crate::worktree::BackingStore;

    /// Runs `cmd` through `p`'s command runner in `ctx`, as a body's `$` line would: a
    /// fault unless it exits 0.
    fn run(p: &Parts, cmd: &str, ctx: &RunContext) -> Signal {
        if p.commands.run(cmd, None, ctx).status.succeeded() {
            Signal::Proceed
        } else {
            Signal::Fault(format!("command failed: {cmd}"))
        }
    }

    // ---- with git.worktree (ADR-0015 §3) ------------------------------------

    #[test]
    fn in_worktree_stamps_the_backing_store_onto_body_spawns() {
        // ADR-0015 §5/§6: a spawn inside the worktree body must carry the copy's
        // backing store on its context (granted dirs read-write, carve-outs
        // read-only), so the chokepoint grants the store; a spawn OUTSIDE the body
        // carries an empty store (the surrounding context is unchanged).
        // The engine carries the store blindly, so the example paths are generic
        // (no VCS vocabulary here): a read-write store root with two read-only
        // carve-out subpaths inside it.
        let store = BackingStore::new(
            vec![PathBuf::from("/store")],
            vec![
                PathBuf::from("/store/locked"),
                PathBuf::from("/store/sealed"),
            ],
        );
        let mut p = Parts::new();
        p.worktrees = MockWorktrees::with_backing_store(store.clone());
        let (c, rec) = traced_ctx();
        let signal = p
            .interp()
            .in_worktree("main", None, "\"main\"", &c, |inner| {
                Flow::of(run(&p, "inside", inner))
            });
        assert_eq!(signal, Signal::Proceed);
        let details: Vec<String> = rec
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Worktree => {
                    Some(node.detail.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            details,
            [format!("/wt/{}", c.run_token.as_str())],
            "the node names the copy"
        );
        assert_eq!(run(&p, "outside", &c), Signal::Proceed);
        let stores = p.commands.backing_stores();
        assert_eq!(p.commands.seen(), vec!["inside", "outside"]);
        // The body spawn saw the copy's store with the copy itself first, as the current dir
        // it binds read-write; the spawn after the body saw none.
        let expected = BackingStore::new(
            vec![
                PathBuf::from(format!("/wt/{}", c.run_token.as_str())),
                PathBuf::from("/store"),
            ],
            store.read_only,
        );
        assert_eq!(stores[0], expected, "body spawn carries the backing store");
        assert!(
            stores[1].read_write.is_empty(),
            "a spawn outside the worktree body carries no backing store"
        );
    }

    // ---- with queue ----------------------------------------------------------

    /// A block that waits opens a `QueueWait` node, closed once its place is taken, then a
    /// `Queue` node around the body, and gives the place back.
    #[test]
    fn a_queue_scope_that_waits_opens_a_wait_node_then_its_queue_node() {
        let mut p = Parts::new();
        let lanes = QueueRegistry::new();
        let lane = lanes.slot("ops.重い-lane");
        // Paused, so the block waits until the capacity lets it in.
        lane.set_capacity(0);
        p.lanes = Some(lanes);
        let events = p.traced(|interp, c| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while lane.waiting() == 0 && std::time::Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    lane.set_capacity(1);
                });
                interp.in_queue("ops.重い-lane", Place::default(), c, |_| Flow::proceed());
            });
        });
        let shape: Vec<String> = events
            .iter()
            .map(|ev| match ev {
                TraceEvent::Opened { node, .. } => format!("open {:?} {}", node.kind, node.label),
                TraceEvent::Closed { id, status, .. } => format!("close {id} {status:?}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "open QueueWait ops.重い-lane",
                "close 1 Ok",
                "open Queue ops.重い-lane",
                "close 2 Ok",
            ]
        );
        assert_eq!(lane.held(), 0);
    }

    /// No program outside the daemon can name a lane, so an interpreter wired with none
    /// faults rather than run the block off the lane.
    #[test]
    fn a_queue_scope_without_lanes_faults() {
        let p = Parts::new();
        let waited = p
            .interp()
            .in_queue("heavy", Place::default(), &ctx(), |inner| {
                Flow::of(run(&p, "x", inner))
            });
        assert_eq!(
            waited.signal,
            Signal::Fault("queue(heavy) has no lanes outside the daemon".into())
        );
        assert!(!waited.stopped, "a wiring fault is no stop");
        assert!(p.commands.seen().is_empty(), "the block ran off the lane");
    }

    /// A context whose stop is wound down, as a service's stop leaves it.
    fn wound_down() -> RunContext {
        let stop = StopToken::new();
        stop.wind_down();
        ctx().with_stop(stop)
    }

    /// A context whose stop is cancelled, as an abandon leaves it.
    fn cancelled() -> RunContext {
        let stop = StopToken::new();
        stop.stop();
        ctx().with_stop(stop)
    }

    /// A drain leaves the run to finish: under a wound-down stop a block on a paused lane
    /// keeps waiting until the lane lets it in, then runs, and is not marked stopped.
    #[test]
    fn a_wound_down_stop_leaves_a_queue_wait_to_take_its_place() {
        let mut p = Parts::new();
        let lanes = QueueRegistry::new();
        let lane = lanes.slot("heavy");
        // Paused, so the block waits until the capacity lets it in.
        lane.set_capacity(0);
        p.lanes = Some(lanes);
        let waited = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while lane.waiting() == 0 && std::time::Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(2));
                }
                // Several polls under the wound-down token: still waiting.
                std::thread::sleep(crate::sync::STOP_POLL * 3);
                let still = lane.waiting();
                lane.set_capacity(1);
                still
            });
            let waited = p
                .interp()
                .in_queue("heavy", Place::default(), &wound_down(), |inner| {
                    Flow::of(run(&p, "x", inner))
                });
            assert_eq!(watcher.join().unwrap(), 1, "a drain cut the wait");
            waited
        });
        assert_eq!((waited.signal, waited.stopped), (Signal::Proceed, false));
        assert_eq!(p.commands.seen(), vec!["x"]);
        assert_eq!(lane.held(), 0);
    }

    /// A cancel that cuts the wait for a place ends the wait marked stopped, the block not
    /// run, and a block that ran to its end is never marked.
    #[test]
    fn a_cancel_cutting_a_queue_wait_marks_it_stopped() {
        let mut p = Parts::new();
        let lanes = QueueRegistry::new();
        // Paused, so the block can only wait.
        lanes.slot("heavy").set_capacity(0);
        p.lanes = Some(lanes);
        let waited = p
            .interp()
            .in_queue("heavy", Place::default(), &cancelled(), |inner| {
                Flow::of(run(&p, "x", inner))
            });
        assert_eq!(
            waited.signal,
            Signal::Fault("stopped while waiting on queue heavy".into())
        );
        assert!(waited.stopped);
        assert!(p.commands.seen().is_empty(), "the block did not run");

        // A free lane takes the block in, whatever the stop: it ran, so nothing was cut.
        let mut p = Parts::new();
        p.lanes = Some(QueueRegistry::new());
        let waited = p
            .interp()
            .in_queue("heavy", Place::default(), &ctx(), |inner| {
                Flow::of(run(&p, "x", inner))
            });
        assert_eq!((waited.signal, waited.stopped), (Signal::Proceed, false));
    }

    /// A lane host that gives nothing while the stop is not cancelled, as a jail's channel
    /// does when its ask fails, leaves the fault's text and no mark: the run still fails.
    #[test]
    fn a_failed_lane_ask_under_a_live_stop_is_no_stopped_wait() {
        #[derive(Debug)]
        struct Refusing;
        impl LaneHost for Refusing {
            fn hold(
                &self,
                _lane: &str,
                _member: &str,
                _place: Place,
                _retake_stop: StopToken,
                _ctx: &RunContext,
                _clock: &dyn crate::clock::Clock,
                _body: Box<dyn FnOnce(crate::queue::HeldPlace) -> Signal + '_>,
            ) -> Option<Signal> {
                None
            }
            fn capacity(&self, _lane: &str) -> Option<usize> {
                None
            }
        }
        let refusing = Refusing;
        let p = Parts::new();
        let mut interp = p.interp();
        interp.lanes = Some(&refusing);
        let live = interp.in_queue("heavy", Place::default(), &ctx(), |inner| {
            Flow::of(run(&p, "x", inner))
        });
        assert_eq!(
            live.signal,
            Signal::Fault("stopped while waiting on queue heavy".into())
        );
        assert!(!live.stopped, "the stop had not tripped");
        let down = interp.in_queue("heavy", Place::default(), &wound_down(), |inner| {
            Flow::of(run(&p, "x", inner))
        });
        assert!(!down.stopped, "a drain is no cut of a wait");
        let cut = interp.in_queue("heavy", Place::default(), &cancelled(), |inner| {
            Flow::of(run(&p, "x", inner))
        });
        assert!(
            cut.stopped,
            "the same answer under a cancelled stop is a stop"
        );
        assert!(p.commands.seen().is_empty(), "no block ran");
    }

    /// A script has no lanes, so an `unqueue` there only runs its block, with no node.
    #[test]
    fn an_unqueue_scope_without_lanes_only_runs_its_block() {
        let (c, rec) = traced_ctx();
        let p = Parts::new();
        let signal = p
            .interp()
            .in_unqueue("heavy", &c, |inner| Flow::of(run(&p, "x", inner)));
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["x"]);
        assert!(rec
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());
    }

    // ---- with fs.temp_dir and fs.lock ----------------------------------------

    /// The body runs in `temp-<n>` under the scratch dir, the first `n` free, and the
    /// directory is gone after it, whether it proceeded or faulted.
    #[test]
    fn a_temp_dir_is_the_bodys_current_directory_and_gone_after_it() {
        let p = Parts::new();
        p.fs.mkdir("/scratch/run1");
        let c = ctx();
        let interp = p.interp();
        let mut seen = Vec::new();
        let signal = interp.in_temp_dir(&c, |outer| {
            seen.push(outer.working_dir.clone());
            p.fs.put(outer.working_dir.join("rapport — 日本.md"), "x");
            Flow::of(interp.in_temp_dir(outer, |inner| {
                seen.push(inner.working_dir.clone());
                Flow::of(Signal::Fault("make failed".into()))
            }))
        });
        assert_eq!(signal, Signal::Fault("make failed".into()));
        assert_eq!(
            seen,
            [
                PathBuf::from("/scratch/run1/temp-1"),
                PathBuf::from("/scratch/run1/temp-2")
            ]
        );
        assert_eq!(
            c.working_dir,
            PathBuf::from("/work"),
            "the outer context stays"
        );
        for dir in &seen {
            assert!(!p.fs.exists(dir), "{} is removed", dir.display());
        }
        assert!(!p
            .fs
            .exists(Path::new("/scratch/run1/temp-1/rapport — 日本.md")));
    }

    /// The node opens as `temp_dir`, takes the directory's path once it is made, and holds the
    /// body's nodes.
    #[test]
    fn a_temp_dir_node_is_labelled_with_its_directory_and_holds_the_body() {
        let p = Parts::new();
        p.fs.mkdir("/scratch/run1");
        let events = p.traced(|interp, c| {
            interp.in_temp_dir(c, |inner| {
                let id = inner.trace.opened(
                    inner.trace_node,
                    NodeKind::Cmd,
                    "make".into(),
                    String::new(),
                );
                inner
                    .trace
                    .closed(id, NodeStatus::Ok, 0, None, None, None, None);
                Flow::proceed()
            });
        });
        let opened: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some((node.id, node.parent, node.label.clone())),
                _ => None,
            })
            .collect();
        let [(scope, None, label), (_, Some(parent), make)] = opened.as_slice() else {
            panic!("a scope node and its child: {opened:?}");
        };
        assert_eq!(
            (label.as_str(), make.as_str(), parent),
            ("fs.temp_dir()", "make", scope)
        );
        assert!(events.iter().any(|ev| matches!(
            ev,
            TraceEvent::Relabeled { id, label } if id == scope && label == "fs.temp_dir() /scratch/run1/temp-1"
        )));
    }

    /// A directory that cannot be made, a lock that cannot be opened and a wait a stop cuts
    /// each fail their node once, with why, and a body that fails inside the scope leaves
    /// the scope's node with no `Failed` of its own.
    #[test]
    fn a_scope_that_cannot_be_entered_says_why_on_its_node() {
        let p = Parts::new();
        let events = p.traced(|interp, c| {
            interp.in_temp_dir(c, |inner| Flow::of(run(&p, "x", inner)));
        });
        assert_eq!(
            failures(&events),
            [(
                Some(1),
                "fs.temp_dir: could not create /scratch/run1/temp-1: no such directory".to_owned()
            )]
        );

        let p = Parts::new();
        p.fs.mkdir("/work");
        let events = p.traced(|interp, c| {
            interp.in_lock(
                "gone ✓/build.lock",
                "\"gone ✓/build.lock\"",
                c,
                |inner| Flow::of(run(&p, "x", inner)),
            );
        });
        assert_eq!(
            failures(&events),
            [(
                Some(1),
                "fs.lock: could not open gone ✓/build.lock: no such directory".to_owned()
            )]
        );
        assert_eq!(opened_labels(&events), ["fs.lock(\"gone ✓/build.lock\")"]);

        // A body that fails leaves its own node to say why; the scope adds nothing.
        let p = Parts::new();
        p.fs.mkdir("/scratch/run1");
        let events = p.traced(|interp, c| {
            interp.in_temp_dir(c, |_| Flow::of(Signal::Fault("make failed".into())));
        });
        assert_eq!(failures(&events), []);
    }

    /// The `Failed` events of `events`: the node each is on, and its text.
    fn failures(events: &[TraceEvent]) -> Vec<(Option<u64>, String)> {
        events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Failed { id, error } => Some((*id, error.clone())),
                _ => None,
            })
            .collect()
    }

    /// The label of each node `events` opens, in order.
    fn opened_labels(events: &[TraceEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some(node.label.clone()),
                _ => None,
            })
            .collect()
    }

    /// A worktree's node reads as the call is written, `git.worktree(args)`, with the copy's
    /// absolute path as its detail; one that cannot be cut opens it with no detail and holds
    /// why it failed.
    #[test]
    fn a_worktree_node_is_the_call_as_written_with_the_copys_path() {
        let p = Parts::new();
        let events = p.traced(|interp, c| {
            interp.in_worktree(
                "origin/日本",
                Some("repos/app"),
                "\"origin/日本\", repo=\"repos/app\"",
                c,
                |_| Flow::proceed(),
            );
        });
        let nodes: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => {
                    Some((node.kind, node.label.clone(), node.detail.clone()))
                }
                _ => None,
            })
            .collect();
        let [(NodeKind::Worktree, label, detail)] = nodes.as_slice() else {
            panic!("one worktree node: {nodes:?}");
        };
        assert_eq!(label, "git.worktree(\"origin/日本\", repo=\"repos/app\")");
        assert!(
            detail.starts_with('/') && detail.contains("/wt/"),
            "{detail}"
        );
        assert_eq!(failures(&events), []);

        let mut p = Parts::new();
        p.worktrees = MockWorktrees::failing();
        let mut refused = None;
        let events = p.traced(|interp, c| {
            refused = Some(interp.in_worktree("main", None, "\"main\"", c, |inner| {
                Flow::of(run(&p, "never", inner))
            }));
        });
        let Some(Signal::Fault(why)) = refused else {
            panic!("a refused cut is a fault: {refused:?}");
        };
        assert!(why.contains("mock failure"), "{why}");
        assert_eq!(failures(&events), [(Some(1), why)]);
        assert!(p.commands.seen().is_empty(), "the body did not run");
    }

    /// A copy that teardown cannot remove is a `Failed` on the worktree's own node, holding
    /// the reason in full, and the body's signal stands, whether it proceeded or faulted.
    #[test]
    fn a_worktree_teardown_that_is_refused_is_a_failure_on_its_node_and_the_outcome_stands() {
        let reason = "git.worktree teardown: could not remove /repo — 日本/.afkd/worktrees/x: \
                      fatal: cannot remove a locked working tree"
            .to_owned();
        let call = |body_signal: Signal| {
            let mut p = Parts::new();
            p.worktrees = MockWorktrees::refusing_teardown(reason.clone());
            let mut signal = None;
            let events = p.traced(|interp, c| {
                signal = Some(
                    interp.in_worktree("HEAD", None, "\"HEAD\"", c, |_| Flow::of(body_signal)),
                );
            });
            assert_eq!(p.worktrees.teardown_count(), 1, "the copy was torn down");
            (signal, events)
        };

        let (signal, events) = call(Signal::Proceed);
        assert_eq!(signal, Some(Signal::Proceed));
        assert_eq!(failures(&events), [(Some(1), reason.clone())]);

        let (signal, events) = call(Signal::Fault("make failed".into()));
        assert_eq!(signal, Some(Signal::Fault("make failed".into())));
        assert!(
            failures(&events).contains(&(Some(1), reason.clone())),
            "the teardown's reason is among the failures: {:?}",
            failures(&events)
        );
    }

    /// A directory that cannot be made fails at the `with`, its body not run.
    #[test]
    fn a_temp_dir_that_cannot_be_made_faults_before_the_body() {
        let p = Parts::new();
        let signal = p
            .interp()
            .in_temp_dir(&ctx(), |inner| Flow::of(run(&p, "x", inner)));
        assert_eq!(
            signal,
            Signal::Fault(
                "fs.temp_dir: could not create /scratch/run1/temp-1: no such directory".into()
            )
        );
        assert!(p.commands.seen().is_empty(), "the body did not run");
    }

    /// A directory that cannot be removed after the body is a `Failed` on the scope's node,
    /// and the body's signal stands, whether it proceeded or faulted.
    #[test]
    fn a_temp_dir_that_cannot_be_removed_keeps_the_bodys_signal() {
        for outcome in [Signal::Proceed, Signal::Fault("make failed".into())] {
            let p = Parts::new();
            p.fs.mkdir("/scratch/run1");
            let mut signal = None;
            let events = p.traced(|interp, c| {
                signal = Some(interp.in_temp_dir(c, |inner| {
                    // Take the directory away, so the teardown finds nothing to remove.
                    p.fs.remove_dir_all(&inner.working_dir).unwrap();
                    Flow::of(outcome.clone())
                }));
            });
            assert_eq!(signal, Some(outcome), "the body's signal stands");
            assert_eq!(
                failures(&events),
                [(
                    Some(1),
                    "fs.temp_dir: could not remove /scratch/run1/temp-1: no such directory"
                        .to_owned()
                )]
            );
        }
    }

    /// A lock someone holds is tried again every 25ms; the body then runs holding it, and it
    /// is released after.
    #[test]
    fn a_lock_scope_waits_for_a_held_lock_then_runs_its_body() {
        let p = Parts::with_ticks([Tick::Elapsed, Tick::Elapsed]);
        p.fs.mkdir("/work");
        p.fs.contend("/work/ビルド.lock", 2);
        let waited = p
            .interp()
            .in_lock("ビルド.lock", "\"ビルド.lock\"", &ctx(), |inner| {
                Flow::of(run(&p, "inside", inner))
            });
        assert_eq!((waited.signal, waited.stopped), (Signal::Proceed, false));
        assert_eq!(p.commands.seen(), vec!["inside"]);
        assert_eq!(p.clock.waits(), [LOCK_POLL, LOCK_POLL]);
        assert_eq!(p.fs.lock_calls().len(), 3);
        assert!(
            p.fs.try_lock(Path::new("/work/ビルド.lock"))
                .unwrap()
                .is_some(),
            "the lock is released after the body"
        );
    }

    /// A block inside another on the same file goes straight through, taking no second lock;
    /// another file takes its own.
    #[test]
    fn a_nested_lock_on_the_same_file_takes_no_second_lock() {
        let p = Parts::new();
        p.fs.mkdir("/work");
        let interp = p.interp();
        let waited = interp.in_lock("build.lock", "\"build.lock\"", &ctx(), |outer| {
            let signal = interp
                .in_lock("/work/build.lock", "\"/work/build.lock\"", outer, |inner| {
                    let signal = interp
                        .in_lock("other.lock", "\"other.lock\"", inner, |last| {
                            Flow::of(run(&p, "inside", last))
                        })
                        .signal;
                    Flow::of(signal)
                })
                .signal;
            Flow::of(signal)
        });
        assert_eq!(waited.signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), ["inside"]);
        assert_eq!(
            p.fs.lock_calls(),
            [
                PathBuf::from("/work/build.lock"),
                PathBuf::from("/work/other.lock")
            ]
        );
    }

    /// A cancel during the wait, or a file that cannot be opened, fails at the `with`, the
    /// body not run. A cut wait is marked stopped; a file that cannot be opened never is.
    #[test]
    fn a_lock_scope_faults_on_a_cancel_or_a_file_it_cannot_open() {
        let p = Parts::new();
        p.fs.mkdir("/work");
        let _theirs = p.fs.hold_lock("/work/build.lock");
        let interp = p.interp();
        let stopped = interp.in_lock("build.lock", "\"build.lock\"", &cancelled(), |inner| {
            Flow::of(run(&p, "x", inner))
        });
        assert_eq!(
            stopped.signal,
            Signal::Fault("stopped while waiting on lock build.lock".into())
        );
        assert!(stopped.stopped, "the run's stop was cancelled");
        let unopened = interp.in_lock(
            "gone ✓/build.lock",
            "\"gone ✓/build.lock\"",
            &wound_down(),
            |inner| Flow::of(run(&p, "x", inner)),
        );
        assert_eq!(
            unopened.signal,
            Signal::Fault("fs.lock: could not open gone ✓/build.lock: no such directory".into())
        );
        assert!(!unopened.stopped, "a file that will not open is no stop");
        assert!(p.commands.seen().is_empty(), "no body ran");
    }

    /// A cancel that cuts the wait for a lock marks it stopped, the body not run.
    #[test]
    fn a_cancel_cutting_a_lock_wait_marks_it_stopped() {
        let p = Parts::new();
        p.fs.mkdir("/work");
        let _theirs = p.fs.hold_lock("/work/build.lock");
        let waited = p
            .interp()
            .in_lock("build.lock", "\"build.lock\"", &cancelled(), |inner| {
                Flow::of(run(&p, "x", inner))
            });
        assert_eq!(
            waited.signal,
            Signal::Fault("stopped while waiting on lock build.lock".into())
        );
        assert!(waited.stopped);
        assert!(p.commands.seen().is_empty(), "the body did not run");
    }

    /// A drain leaves the run to finish: under a wound-down stop the wait keeps polling the
    /// lock on the clock, and the body runs once the lock is free, not marked stopped.
    #[test]
    fn a_wound_down_stop_leaves_a_lock_wait_to_take_the_lock() {
        let p = Parts::with_ticks([Tick::Elapsed, Tick::Elapsed]);
        p.fs.mkdir("/work");
        p.fs.contend("/work/build.lock", 2);
        let waited = p
            .interp()
            .in_lock("build.lock", "\"build.lock\"", &wound_down(), |inner| {
                Flow::of(run(&p, "inside", inner))
            });
        assert_eq!((waited.signal, waited.stopped), (Signal::Proceed, false));
        assert_eq!(p.commands.seen(), vec!["inside"]);
        assert_eq!(p.clock.waits(), [LOCK_POLL, LOCK_POLL]);
    }

    // ---- jailed (ADR-0015 §2) -----------------------------------------------

    #[test]
    fn in_sandbox_unknown_name_faults() {
        // The name is resolved by `validate` at load time, so a miss is a wiring
        // bug: the interpreter faults loudly rather than running unconfined.
        let p = Parts::new();
        let signal = p
            .interp()
            .in_sandbox("ghost", &ctx(), |inner| Flow::of(run(&p, "x", inner)));
        assert_eq!(signal, Signal::Fault("unknown jail 'ghost'".into()));
        assert!(p.commands.seen().is_empty(), "nothing ran unconfined");
    }

    // ---- observer breadcrumbs (ADR-0024) ------------------------------------

    #[test]
    fn step_entered_breadcrumbs_flow_through_the_context_handle() {
        // A worktree around a sandbox around a send, run against a context carrying a
        // RecordingReporter, emits `in_worktree`, `jail <name>` then `▶ coder`
        // breadcrumbs, in order — proving the interpreter reads `ctx.report`. NB this
        // hands the reporter via a hand-built context, so it does NOT exercise the
        // system `context_for` carry-forward; the system integration test does.
        let mut p = Parts::new();
        p.agents.push(crate::testutil::agent("coder"));
        p.sandboxes.push((
            "repo-only".into(),
            SandboxPolicy::new(SettingsTree::default()),
        ));
        p.worker.push(RunOutcome::finished());
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let c = ctx().with_report(ReportHandle::new(reporter, "svc"));
        let interp = p.interp();
        let signal = interp.in_worktree("main", None, "\"main\"", &c, |c| {
            Flow::of(interp.in_sandbox("repo-only", c, |c| {
                interp.send("coder", "review — 日本".into(), None, None, None, c);
                Flow::proceed()
            }))
        });
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            *events.lock().unwrap(),
            [
                "step:svc:in_worktree",
                "step:svc:jail repo-only",
                "step:svc:▶ coder",
            ],
        );
    }
}
