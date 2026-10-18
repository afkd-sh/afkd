//! `with` (lang-v2 §15): a block run inside a scope, set up before it and torn down
//! after it however it ends.

use std::collections::BTreeMap;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Block, Callee, Expr};
use afkd_lang::Value;

use super::frame::Frame;
use super::stdlib::{def, string};
use super::{vars, Ctl, Evaluator, Fault};
use crate::context::RunContext;
use crate::signal::Signal;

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
            Withable::Sandbox(name) => self.seams.interp.in_sandbox(&name, ctx, run),
            Withable::Worktree(rev) => self.seams.interp.in_worktree(&rev, ctx, run),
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
            self.seams.interp.narrate(ctx, "ERR", &reason);
        }
        signal
    }
}
