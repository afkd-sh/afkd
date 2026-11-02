//! `with` (lang-v2 §15): a block run inside a scope, set up before it and torn down
//! after it however it ends.

use std::collections::BTreeMap;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Block, Callee, Expr};
use afkd_lang::Value;

use super::frame::Frame;
use super::node::{Flow, Node};
use super::stdlib::{def, string};
use super::{vars, Ctl, Evaluator, Fault, Interpreter};
use crate::context::RunContext;
use crate::signal::Signal;
use crate::trace::{NodeKind, NodeStatus};

/// A scope `with` enters (§15.2), its argument evaluated.
pub(super) enum Withable {
    /// `sandbox(s)`: the sandbox's identity.
    Sandbox(String),
    /// `queue(q)`: the lane's identity.
    Queue(String),
    /// `git.worktree(rev)`: the revision the worktree is cut from.
    Worktree(String),
    /// `env.vars(vars)`: the variables overlaid.
    Env(BTreeMap<String, String>),
    /// `<leaf>.name(args)`: plugin `install`'s withable `withable`, set up and torn down
    /// by the plugin (§15.2), its arguments evaluated to data.
    Plugin {
        install: String,
        withable: String,
        args: Vec<(Option<String>, Value)>,
    },
}

impl Evaluator<'_, '_> {
    /// `with scope { body }`: the body run inside the scope, whose teardown runs
    /// before the body's end, a `break` or `return` included, leaves it. A scope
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
        let mut ran = None;
        let mut run = |inner: &RunContext| {
            let result = self.block(frame, body, inner);
            let signal = match &result {
                Ok(_) => Signal::Proceed,
                Err(fault) => Signal::Fault(fault.reason.clone()),
            };
            ran = Some(result);
            signal
        };
        let signal = match withable {
            Withable::Sandbox(name) => self.seams.in_sandbox(&name, ctx, run),
            Withable::Queue(lane) => self.seams.in_queue(&lane, ctx, run),
            Withable::Worktree(rev) => self.seams.in_worktree(&rev, ctx, run),
            // Dropping the overlaid context is the teardown.
            Withable::Env(vars) => run(&ctx.with_env(&vars)),
            Withable::Plugin {
                install,
                withable,
                args,
            } => self.in_plugin_scope(&install, &withable, args, ctx, run),
        };
        match (ran, signal) {
            (Some(result), _) => result,
            (None, Signal::Fault(reason)) => Err(frame.fault(reason)),
            (None, _) => Err(frame.fault("the withable did not run its block")),
        }
    }

    /// The `core.Scope` the call `scope` names, its arguments evaluated.
    pub(super) fn withable(
        &self,
        frame: &mut Frame,
        scope: &Expr,
        ctx: &RunContext,
    ) -> Result<Withable, Fault> {
        let Expr::Call { callee, args } = scope else {
            return Err(frame.fault("with takes a core.Scope"));
        };
        match callee {
            Callee::Std {
                ns: None,
                name: "sandbox",
            } => {
                let [sandbox] = self.bind(frame, args, ["s"], ctx)?;
                Ok(Withable::Sandbox(def(frame, sandbox, DefKind::Sandbox)?))
            }
            Callee::Std {
                ns: None,
                name: "queue",
            } => {
                let [queue] = self.bind(frame, args, ["q"], ctx)?;
                Ok(Withable::Queue(def(frame, queue, DefKind::Queue)?))
            }
            Callee::Std {
                ns: Some("git"),
                name: "worktree",
            } => {
                let [rev] = self.bind(frame, args, ["rev"], ctx)?;
                Ok(Withable::Worktree(string(frame, rev, "the revision")?))
            }
            Callee::Std {
                ns: Some("env"),
                name: "vars",
            } => {
                let [vars_arg] = self.bind(frame, args, ["vars"], ctx)?;
                Ok(Withable::Env(vars(frame, vars_arg, "vars")?))
            }
            Callee::Plugin { install, action } => Ok(Withable::Plugin {
                install: install.clone(),
                withable: action.clone(),
                args: self.plugin_args(frame, install, action, args, ctx)?,
            }),
            _ => Err(frame.fault("with takes a core.Scope")),
        }
    }

    /// Runs `body` inside the scope of plugin `install`'s withable `withable` (§15.2):
    /// set up over the route its actions take (§16.3), the context's trigger child when
    /// it serves `install` and a child for the block otherwise, then torn down after
    /// `body` however it ended. A setup the plugin refuses is the fault returned, `body`
    /// not run; a teardown it refuses is narrated, and `body`'s signal stands.
    fn in_plugin_scope(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        let entered = if ctx.actions.serves(install) {
            ctx.actions.enter(install, withable, args)
        } else {
            self.seams.plugin_calls.enter(install, withable, args, ctx)
        };
        let scope = match entered {
            Ok(scope) => scope,
            Err(reason) => return Signal::Fault(reason),
        };
        let signal = body(ctx);
        if let Err(reason) = scope.exit() {
            Interpreter::narrate(ctx, "ERR", &reason);
        }
        signal
    }
}

impl Interpreter<'_> {
    /// Runs `body` inside a worktree cut from `rev` for `with git.worktree(rev)`
    /// (lang-v2 §15.2): a `Worktree` node, its narration and teardown. The node closes by
    /// `body`'s signal; the signal returned is `body`'s, or the fault that kept it from
    /// running.
    pub(super) fn in_worktree(
        &self,
        rev: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        let node = (NodeKind::Worktree, rev.to_owned(), String::new());
        self.traced(Some(node), ctx, |ctx| {
            self.worktree_scope(rev, ctx, |inner| Flow::of(body(inner)))
        })
        .0
        .signal
    }

    /// Runs `body` confined by the sandbox named `name` for `with sandbox(s)`
    /// (lang-v2 §15.2): a `Sandbox` node and its narration, as [`Self::in_worktree`]'s.
    pub(super) fn in_sandbox(
        &self,
        name: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        self.traced(Some(sandbox_node(name)), ctx, |ctx| {
            self.sandbox_scope(name, ctx, |inner| Flow::of(body(inner)))
        })
        .0
        .signal
    }

    /// Runs `body` on one place of the lane `lane` for `with queue(q)` (lang-v2 §15.2): a
    /// `Queue` node and its narration around `body`, the place given back however `body`
    /// ends. A lane the run already holds, through its service or an enclosing block, is
    /// gone straight through, taking no second place.
    ///
    /// A block that has to wait opens a `QueueWait` node and announces the wait to the
    /// reporter until its place is taken. A stop that cuts the wait fails at the `with`,
    /// `body` not run.
    pub(super) fn in_queue(
        &self,
        lane: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        if ctx.holds_lane(lane) {
            return body(ctx);
        }
        // `validate` refuses a queue declaration outside the daemon, so a miss is a wiring bug.
        let Some(lanes) = self.lanes else {
            return Signal::Fault(format!("queue({lane}) has no lanes outside the daemon"));
        };
        let slot = lanes.slot(lane);
        let mut wait = None;
        let guard = slot.acquire_notifying(self.lane_priority, &ctx.stop, || {
            let id = ctx.trace.opened(
                ctx.trace_node,
                NodeKind::QueueWait,
                lane.to_owned(),
                String::new(),
            );
            Self::narrate(&ctx.with_node(id), "queue", &format!("wait {lane}"));
            ctx.report.run_queue_waiting(lane);
            wait = Some((id, self.clock.now()));
        });
        if let Some((id, started)) = wait {
            let status = match guard {
                Some(_) => NodeStatus::Ok,
                None => NodeStatus::Killed,
            };
            let waited = self.clock.now().saturating_duration_since(started);
            ctx.trace.closed(
                id,
                status,
                waited.as_millis() as u64,
                None,
                None,
                None,
                None,
            );
            ctx.report.run_queue_entered();
        }
        // Held to the end of this call, so the place is given back however `body` ends.
        let Some(_place) = guard else {
            return Signal::Fault(format!("stopped while waiting on queue {lane}"));
        };
        let node = (NodeKind::Queue, lane.to_owned(), String::new());
        self.traced(Some(node), ctx, |ctx| {
            ctx.report.step_entered(&format!("queue {lane}"));
            Self::narrate(ctx, "queue", &format!("enter {lane}"));
            let flow = Flow::of(body(&ctx.with_lane_held(lane)));
            Self::narrate(ctx, "queue", &format!("leave {lane}"));
            flow
        })
        .0
        .signal
    }

    /// The body of a worktree scope.
    fn worktree_scope(
        &self,
        rev: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report.step_entered("in_worktree");
        // Run the body with the working dir switched to a copy cut from `rev`, then tear it
        // down. The copy's backing store lives outside the working tree, so it is stamped
        // on the body's context for a confined spawn to reach; otherwise its work is
        // discarded at teardown.
        Self::narrate(ctx, "wt", &format!("enter in_worktree {rev}"));
        let worktree = match self.worktrees.create(rev, &ctx.run_token) {
            Ok(worktree) => worktree,
            Err(err) => return Flow::of(Signal::Fault(err.to_string())),
        };
        // The scratch dir still points outside the copy.
        let inner = RunContext {
            working_dir: worktree.path().to_path_buf(),
            ..ctx.with_backing_store(worktree.backing_store().clone())
        };
        let flow = body(&inner);
        // Teardown always runs and never masks the body's outcome.
        self.worktrees.teardown(worktree);
        Self::narrate(ctx, "wt", &format!("leave in_worktree {rev}"));
        flow
    }

    /// The body of a sandbox scope: a `with sandbox(s)`'s, or a service's own sandbox
    /// around its slot's code.
    pub(super) fn sandbox_scope(
        &self,
        name: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report.step_entered(&format!("in_sandbox {name}"));
        // Push the resolved policy for the body's extent, named, so a spawn inside sees the
        // meet of every enclosing scope and an http refusal names its sandbox. `validate`
        // resolved the name at load, so a miss is a wiring bug: fault rather than silently
        // run unconfined.
        let Some((_, policy)) = self.sandboxes.iter().find(|(n, _)| n == name) else {
            return Flow::of(Signal::Fault(format!("unknown sandbox '{name}'")));
        };
        Self::narrate(ctx, "sbox", &format!("enter {name}"));
        let inner = ctx.with_pushed_sandbox(policy.clone().named(name));
        let flow = body(&inner);
        Self::narrate(ctx, "sbox", &format!("leave {name}"));
        flow
    }
}

/// The `Sandbox` node a sandbox scope named `name` opens.
pub(super) fn sandbox_node(name: &str) -> Node {
    (NodeKind::Sandbox, name.to_owned(), String::new())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use afkd_lang::SettingsTree;

    use super::*;
    use crate::command::CommandRunner;
    use crate::eval::fixture::{ctx, Parts};
    use crate::queue::QueueRegistry;
    use crate::report::ReportHandle;
    use crate::sandbox::SandboxPolicy;
    use crate::testutil::{MockWorktrees, RecordingReporter};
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
        let c = ctx();
        let signal = p
            .interp()
            .in_worktree("main", &c, |inner| run(&p, "inside", inner));
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(run(&p, "outside", &c), Signal::Proceed);
        let stores = p.commands.backing_stores();
        assert_eq!(p.commands.seen(), vec!["inside", "outside"]);
        // The body spawn saw the copy's store; the spawn after the body saw none.
        assert_eq!(stores[0], store, "body spawn carries the backing store");
        assert!(
            stores[1].is_empty(),
            "a spawn outside the worktree body carries no backing store"
        );
    }

    /// Each scope narrates its enter and leave around the body, the body's own lines
    /// between them, around an empty body too.
    #[test]
    fn a_scope_narrates_its_enter_and_leave() {
        let mut p = Parts::new();
        p.sandboxes.push((
            "repo-only".into(),
            SandboxPolicy::new(SettingsTree::default()),
        ));
        let lines = p.narrated(|interp, c| {
            interp.in_worktree("origin/日本-main", c, |inner| {
                Interpreter::narrate(inner, "OK", "inside");
                Signal::Proceed
            });
            interp.in_sandbox("repo-only", c, |_| Signal::Proceed);
        });
        assert_eq!(
            lines,
            [
                "[svc] [wt] enter in_worktree origin/日本-main",
                "[svc] [OK] inside",
                "[svc] [wt] leave in_worktree origin/日本-main",
                "[svc] [sbox] enter repo-only",
                "[svc] [sbox] leave repo-only",
            ]
        );
    }

    // ---- with queue ----------------------------------------------------------

    /// A block that waits narrates the wait, then enters and leaves the lane around its
    /// body, as the other scopes narrate theirs.
    #[test]
    fn a_queue_scope_narrates_its_wait_enter_and_leave() {
        let mut p = Parts::new();
        let lanes = QueueRegistry::new();
        let lane = lanes.slot("ops.重い-lane");
        // Paused, so the block waits until the capacity lets it in.
        lane.set_capacity(0);
        p.lanes = Some(lanes);
        let narrated = p.narrated(|interp, c| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while lane.waiting() == 0 && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    lane.set_capacity(1);
                });
                interp.in_queue("ops.重い-lane", c, |inner| {
                    Interpreter::narrate(inner, "OK", "inside");
                    Signal::Proceed
                });
            });
        });
        assert_eq!(
            narrated,
            [
                "[svc] [queue] wait ops.重い-lane",
                "[svc] [queue] enter ops.重い-lane",
                "[svc] [OK] inside",
                "[svc] [queue] leave ops.重い-lane",
            ]
        );
        assert_eq!(lane.held(), 0);
    }

    /// No program outside the daemon can name a lane, so an interpreter wired with none
    /// faults rather than run the block off the lane.
    #[test]
    fn a_queue_scope_without_lanes_faults() {
        let p = Parts::new();
        let signal = p
            .interp()
            .in_queue("heavy", &ctx(), |inner| run(&p, "x", inner));
        assert_eq!(
            signal,
            Signal::Fault("queue(heavy) has no lanes outside the daemon".into())
        );
        assert!(p.commands.seen().is_empty(), "the block ran off the lane");
    }

    // ---- with sandbox (ADR-0015 §2) -----------------------------------------

    #[test]
    fn in_sandbox_unknown_name_faults() {
        // The name is resolved by `validate` at load time, so a miss is a wiring
        // bug: the interpreter faults loudly rather than running unconfined.
        let p = Parts::new();
        let signal = p
            .interp()
            .in_sandbox("ghost", &ctx(), |inner| run(&p, "x", inner));
        assert_eq!(signal, Signal::Fault("unknown sandbox 'ghost'".into()));
        assert!(p.commands.seen().is_empty(), "nothing ran unconfined");
    }

    // ---- observer breadcrumbs (ADR-0024) ------------------------------------

    #[test]
    fn step_entered_breadcrumbs_flow_through_the_context_handle() {
        // A worktree around a sandbox around a send, run against a context carrying a
        // RecordingReporter, emits `in_worktree`, `in_sandbox <name>` then `▶ coder`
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
        let signal = interp.in_worktree("main", &c, |c| {
            interp.in_sandbox("repo-only", c, |c| {
                interp.send("coder", "review — 日本".into(), None, c);
                Signal::Proceed
            })
        });
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            *events.lock().unwrap(),
            [
                "step:svc:in_worktree",
                "step:svc:in_sandbox repo-only",
                "step:svc:▶ coder",
            ],
        );
    }
}
