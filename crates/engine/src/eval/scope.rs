//! `with` (lang-v2 §15): a block run inside a scope, set up before it and torn down
//! after it however it ends.

use std::collections::BTreeMap;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Block, Callee, Expr};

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
}

impl Evaluator<'_, '_> {
    /// `with scope { body }`: the body run inside the scope, whose teardown runs
    /// before the body's end, a `break` or `return` included, leaves it. A scope
    /// that cannot be set up fails at the `with`, its body not run.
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
                Err(Fault(reason)) => Signal::Fault(reason.clone()),
            };
            ran = Some(result);
            signal
        };
        let signal = match withable {
            Withable::Sandbox(name) => self.seams.interp.in_sandbox(&name, ctx, run),
            Withable::Worktree(rev) => self.seams.interp.in_worktree(&rev, ctx, run),
            // Dropping the overlaid context is the teardown.
            Withable::Env(vars) => run(&ctx.with_env(&vars)),
        };
        match (ran, signal) {
            (Some(result), _) => result,
            (None, Signal::Fault(reason)) => Err(frame.fault(reason)),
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
            // Step 16 runs a plugin's withables through its manifest.
            Callee::Plugin { action, .. } => Err(frame.fault(format!(
                "plugin withable `{action}` cannot run yet (lang-v2 §16.3)"
            ))),
            _ => Err(frame.fault("with takes an afkd.Scope")),
        }
    }
}
