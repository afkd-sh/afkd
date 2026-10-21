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
use crate::trace::NodeKind;

/// A scope `with` enters (§15.2), its argument evaluated.
pub(super) enum Withable {
    /// `sandbox(s)`: the sandbox's identity.
    Sandbox(String),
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
            self.seams.narrate(ctx, "ERR", &reason);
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
        let node = (NodeKind::Worktree, rev.to_string(), String::new());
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

    /// The body of a worktree scope.
    fn worktree_scope(
        &self,
        rev: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report.step_entered("in_worktree");
        // ADR-0015 §3: cut a copy from `rev`, run the body with the working dir
        // switched to it, then tear it down. ADR-0015 Slice 2: the copy also carries
        // its **backing store** (the dirs the copy commits into, which live outside the
        // working tree); under confinement those must be reachable or the body's work
        // is discarded at teardown. Stamp the store onto the body's context so every
        // spawn it makes grants the store read-write (with the adapter's read-only
        // carve-outs) — structural, like the working dir.
        // `[wt]` enter before the copy is cut; the real worktree git
        // commands (add/remove/branch -D) narrate from the adapter, landing
        // between enter and leave on the same ring.
        self.narrate(ctx, "wt", &format!("enter in_worktree {rev}"));
        let worktree = match self.worktrees.create(rev, &ctx.run_token) {
            Ok(worktree) => worktree,
            Err(err) => return Flow::of(Signal::Fault(err.to_string())),
        };
        // Body runs with the working dir switched to the copy and the copy's
        // backing store reachable; the scratch dir still points outside it.
        let inner = RunContext {
            working_dir: worktree.path().to_path_buf(),
            ..ctx.with_backing_store(worktree.backing_store().clone())
        };
        let flow = body(&inner);
        // Teardown always runs and never masks the body's outcome.
        self.worktrees.teardown(worktree);
        self.narrate(ctx, "wt", &format!("leave in_worktree {rev}"));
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
        // ADR-0015 §2: resolve NAME to its opaque policy attachment and push it onto
        // the run's confinement stack for the body's dynamic extent. Composition is
        // lexical nesting → meet (ADR-0011 §2): a nested scope pushes another
        // attachment, so a spawn inside sees the meet of every enclosing
        // scope. The push is key-blind — the engine reads no intent key; the
        // meet runs at the chokepoint (`afkd-sandbox`, ADR-0011 §6).
        //
        // The name is resolved by `validate` at load time, so a miss here is
        // a wiring bug; fault loudly rather than silently run unconfined.
        let Some((_, policy)) = self.sandboxes.iter().find(|(n, _)| n == name) else {
            return Flow::of(Signal::Fault(format!("unknown sandbox '{name}'")));
        };
        // `[sbox]` enter/leave around the body's dynamic extent.
        self.narrate(ctx, "sbox", &format!("enter {name}"));
        let inner = ctx.with_pushed_sandbox(policy.clone());
        let flow = body(&inner);
        self.narrate(ctx, "sbox", &format!("leave {name}"));
        flow
    }
}

/// The `Sandbox` node a sandbox scope named `name` opens.
pub(super) fn sandbox_node(name: &str) -> Node {
    (NodeKind::Sandbox, name.to_string(), String::new())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};

    use super::*;
    use crate::command::{CommandRunner, CommandStatus};
    use crate::eval::fixture::{ctx, Parts};
    use crate::filesystem::FileSystem;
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
    fn in_worktree_switches_working_dir_and_tears_down() {
        let p = Parts::new();
        // The body anchors a relative path; finding it proves the working dir was
        // switched to the copy at /wt/run1.
        p.fs.touch("/wt/run1/marker — 印");
        let signal = p.interp().in_worktree("origin/main", &ctx(), |inner| {
            assert!(p.fs.is_file(&inner.resolve_path("marker — 印")));
            Signal::Proceed
        });
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.worktrees.created(), vec!["origin/main"]);
        assert_eq!(p.worktrees.teardown_count(), 1);
    }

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

    #[test]
    fn in_worktree_tears_down_even_when_body_faults() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let signal = p
            .interp()
            .in_worktree("main", &ctx(), |inner| run(&p, "boom", inner));
        assert_eq!(signal, Signal::Fault("command failed: boom".into()));
        assert_eq!(p.worktrees.teardown_count(), 1);
    }

    #[test]
    fn in_worktree_create_failure_faults_without_teardown() {
        let mut p = Parts::new();
        p.worktrees = MockWorktrees::failing();
        let mut ran = false;
        let signal = p.interp().in_worktree("main", &ctx(), |_| {
            ran = true;
            Signal::Proceed
        });
        assert!(matches!(signal, Signal::Fault(_)));
        assert!(!ran, "the body never runs without its copy");
        assert_eq!(p.worktrees.teardown_count(), 0);
    }

    /// `[wt]` enter/leave around the body, its own lines between them.
    #[test]
    fn in_worktree_emits_wt_enter_leave() {
        let p = Parts::new();
        let lines = p.narrated(|interp, c| {
            interp.in_worktree("origin/日本-main", c, |inner| {
                interp.narrate(inner, "OK", "inside");
                Signal::Proceed
            });
        });
        assert_eq!(
            lines,
            [
                "[svc] [wt] enter in_worktree origin/日本-main",
                "[svc] [OK] inside",
                "[svc] [wt] leave in_worktree origin/日本-main",
            ]
        );
    }

    // ---- with sandbox (ADR-0015 §2) -----------------------------------------

    /// A distinct one-entry policy tree (`network none`), assembled directly as a
    /// sandbox's lowered settings are, so the test policy is a real, non-empty tree.
    fn policy_with_network_none() -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(vec![SettingsEntry {
            key: "network".into(),
            line: 0,
            value: Some(SettingsValue::Scalar("none".into())),
            block: None,
        }]))
    }

    #[test]
    fn in_sandbox_pushes_its_policy_onto_the_run_stack_for_the_body() {
        // A sandbox scope resolves NAME to its opaque policy and pushes it onto the
        // confinement stack for the body's dynamic extent, so a spawn inside carries
        // the pushed stack to the command runner (the chokepoint).
        let mut p = Parts::new();
        let policy = SandboxPolicy::new(SettingsTree::default());
        p.sandboxes.push(("repo-only".into(), policy.clone()));
        let signal = p
            .interp()
            .in_sandbox("repo-only", &ctx(), |inner| run(&p, "build", inner));
        assert_eq!(signal, Signal::Proceed);
        // The body's spawn ran under a one-element stack (the pushed policy); the
        // base context started empty (unsandboxed), so the body is confined.
        assert_eq!(p.commands.sandbox_stacks(), vec![vec![policy]]);
    }

    #[test]
    fn nested_in_sandbox_scopes_stack_outermost_to_innermost() {
        // Lexical nesting → the stack grows outermost → innermost (ADR-0011 §2):
        // a spawn in the inner body carries both attachments, in nesting order.
        let mut p = Parts::new();
        let outer = SandboxPolicy::new(SettingsTree::default());
        let inner = policy_with_network_none();
        p.sandboxes.push(("outer".into(), outer.clone()));
        p.sandboxes.push(("inner".into(), inner.clone()));
        let interp = p.interp();
        let signal = interp.in_sandbox("outer", &ctx(), |c| {
            interp.in_sandbox("inner", c, |c| run(&p, "go", c))
        });
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.sandbox_stacks(), vec![vec![outer, inner]]);
    }

    #[test]
    fn in_sandbox_scope_pops_after_the_body() {
        // The push is scoped to the body: a spawn AFTER the scope carries the original
        // (empty) stack — the scope did not leak.
        let mut p = Parts::new();
        let policy = SandboxPolicy::new(SettingsTree::default());
        p.sandboxes.push(("repo-only".into(), policy.clone()));
        let c = ctx();
        let signal = p
            .interp()
            .in_sandbox("repo-only", &c, |inner| run(&p, "inside", inner));
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(run(&p, "outside", &c), Signal::Proceed);
        // First spawn under the pushed stack; second under the empty base stack.
        assert_eq!(p.commands.sandbox_stacks(), vec![vec![policy], vec![]]);
    }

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

    /// `[sbox]` enter/leave, around an empty body too.
    #[test]
    fn in_sandbox_emits_sbox_enter_leave() {
        let mut p = Parts::new();
        p.sandboxes.push((
            "repo-only".into(),
            SandboxPolicy::new(SettingsTree::default()),
        ));
        let lines = p.narrated(|interp, c| {
            interp.in_sandbox("repo-only", c, |_| Signal::Proceed);
        });
        assert_eq!(
            lines,
            [
                "[svc] [sbox] enter repo-only",
                "[svc] [sbox] leave repo-only",
            ]
        );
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
