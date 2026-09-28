//! The v2 evaluator (lang-v2 §5-§8, §14.1, §19): runs the code a checked program
//! lowers to [`Step::Code`], a proc body or a service slot, against a run's
//! [`RunContext`].
//!
//! It holds locals with value semantics ([`frame`], [`value`]), evaluates §6's
//! expressions ([`expr`]), runs §7's statements, calls procs as `Workflow` trace
//! nodes, runs `$` lines and `sh(...)` through the [`CommandRunner`] seam, and applies
//! §7.9's rule: an unused failed call fails the run, a used one does not.
//!
//! Decisions the spec leaves to the evaluator:
//! - **A fault names where it happened**: `<file>:<line>: <message>`, the line of the
//!   statement running in the frame's own file, so a fault inside a proc names the
//!   proc's line and reaches the caller unchanged. A bare `fail` reads `failed`.
//! - **A proc's trace node is labelled with its identity** (§3.6): `lib.tidy`, or bare
//!   `tidy` in `package main`, of kind [`NodeKind::Workflow`] as v1's `run_workflow`.
//! - **A `$` line's failure names its exit status**, `exit status N`, or `killed by a
//!   signal`: the command seam's status carries no signal number, where `sh`'s result
//!   names it (`killed by SIGTERM`).
//! - **`result.error`** is empty when ok, else `exit status N`, `killed by SIGTERM`,
//!   `timed out after 10m` (the language's own duration spelling) or the host's text;
//!   `code` is -1 whenever there is no exit status, and a detached call that launched
//!   is ok with code 0.
//! - **`??` evaluates its right side only when its left is absent** (§6.4 says what
//!   the value is, not that the unused side runs), and a deferred `run.*` on the left,
//!   never absent, is the value with its right side unresolved.
//! - **Operators are lang's**: over plain data every arithmetic, comparison and `in`
//!   goes through the function the constant evaluator applies, so load and run agree
//!   by construction.
//! - **A stop ends the code between statements** with the fault `stopped`, so a loop
//!   of used `sh` results does not keep spawning after its service is stopped.
//! - **The current directory is the context's working dir** (§19.3), which the
//!   service runner sets to its `work_dir`; a per-call `cwd` resolves against it.
//! - **What a later change builds fails the run** with a located message naming the
//!   construct and its section: `parallel`, `with`, agent sends, plugin actions and
//!   values, `env[…]` and every std function but `sh`, `len` and `delete_key`.

mod expr;
mod frame;
mod value;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::time::Duration;

use afkd_config::{Step, Workflow};
use afkd_lang::ast::DefKind;
use afkd_lang::ir::{self, Arg, Iter, Part, StmtKind};
use afkd_lang::Value;

use crate::clock::Clock;
use crate::command::{CommandRunner, ShellEnd, ShellRequest};
use crate::context::RunContext;
use crate::narrate::signal_name;
use crate::signal::Signal;
use crate::trace::{NodeKind, NodeStatus};

use frame::{located, Frame, PathStep};
use value::{shell_quote, ShResult, Val};

/// The seams and registries the evaluator borrows from its interpreter.
pub(crate) struct Seams<'a> {
    /// Runs `$` lines and `sh(...)`.
    pub(crate) commands: &'a (dyn CommandRunner + Sync),
    /// Times proc calls.
    pub(crate) clock: &'a (dyn Clock + Sync),
    /// Every proc, as the workflow it lowered to: named by identity, its one step
    /// its [`Step::Code`].
    pub(crate) procs: &'a [Workflow],
}

/// Why the code failed, already located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fault(pub(crate) String);

/// How a statement ended, a fault aside.
enum Ctl {
    /// Carry on with the next statement.
    Next,
    /// Leave the innermost `for`.
    Break,
    /// Leave the proc or slot, with the proc's value if it returns one.
    Return(Option<Val>),
}

/// Runs a code slot's body in `ctx`: [`Signal::Proceed`] when it ends or returns,
/// [`Signal::Fault`] with a located reason when it fails.
pub(crate) fn run(seams: &Seams<'_>, code: &ir::Code, ctx: &RunContext) -> Signal {
    if !code.params.is_empty() {
        let Fault(reason) = located(
            &code.file,
            code.line,
            "a proc takes parameters: call it from code",
        );
        return Signal::Fault(reason);
    }
    let mut frame = Frame::new(code.file.clone(), code.line);
    match (Evaluator { seams }).block(&mut frame, &code.body, ctx) {
        Ok(_) => Signal::Proceed,
        Err(Fault(reason)) => Signal::Fault(reason),
    }
}

/// Runs statements and evaluates expressions over the borrowed seams.
struct Evaluator<'s, 'a> {
    seams: &'s Seams<'a>,
}

impl Evaluator<'_, '_> {
    /// Runs `block` in its own scope (§7.1).
    fn block(&self, frame: &mut Frame, block: &ir::Block, ctx: &RunContext) -> Result<Ctl, Fault> {
        frame.push();
        let ctl = self.stmts(frame, &block.stmts, ctx);
        frame.pop();
        ctl
    }

    /// Runs `stmts` in the current scope, until one leaves it.
    fn stmts(&self, frame: &mut Frame, stmts: &[ir::Stmt], ctx: &RunContext) -> Result<Ctl, Fault> {
        for stmt in stmts {
            match self.stmt(frame, stmt, ctx)? {
                Ctl::Next => {}
                ctl => return Ok(ctl),
            }
        }
        Ok(Ctl::Next)
    }

    fn stmt(&self, frame: &mut Frame, stmt: &ir::Stmt, ctx: &RunContext) -> Result<Ctl, Fault> {
        frame.line = stmt.line;
        if ctx.stop.is_stopped() {
            return Err(frame.fault("stopped"));
        }
        match &stmt.kind {
            StmtKind::Let { name, value } => {
                let value = self.eval(frame, value, ctx)?;
                frame.declare(name, value);
            }
            StmtKind::Assign { target, op, value } => {
                let (root, path) = self.target(frame, target, ctx)?;
                let value = self.eval(frame, value, ctx)?;
                frame.assign(root, &path, *op, value, ctx)?;
            }
            StmtKind::If(stmt) => return self.if_(frame, stmt, ctx),
            StmtKind::For(stmt) => return self.for_(frame, stmt, ctx),
            StmtKind::Return(value) => {
                let value = match value {
                    Some(value) => Some(self.eval(frame, value, ctx)?),
                    None => None,
                };
                return Ok(Ctl::Return(value));
            }
            StmtKind::Break => return Ok(Ctl::Break),
            StmtKind::Fail(reason) => {
                let reason = match reason {
                    Some(reason) => self.text(frame, reason, ctx)?,
                    None => "failed".to_string(),
                };
                return Err(frame.fault(reason));
            }
            StmtKind::Block(block) => return self.block(frame, block, ctx),
            // §7.9: a failed result nothing uses fails the run.
            StmtKind::Expr(value) => {
                if let Val::Result(result) = self.eval(frame, value, ctx)? {
                    if !result.ok {
                        return Err(frame
                            .fault(format!("command failed: {} ({})", result.cmd, result.error)));
                    }
                }
            }
            StmtKind::Shell(parts) => self.dollar(frame, parts, ctx)?,
            StmtKind::Parallel { .. } => {
                return Err(frame.fault("`parallel` cannot run yet (lang-v2 §7.7)"))
            }
            StmtKind::With { .. } => {
                return Err(frame.fault("`with` cannot run yet (lang-v2 §7.8)"))
            }
        }
        Ok(Ctl::Next)
    }

    /// `if … else if … else` (§7.4).
    fn if_(&self, frame: &mut Frame, stmt: &ir::If, ctx: &RunContext) -> Result<Ctl, Fault> {
        if self.condition(frame, &stmt.cond, ctx)? {
            return self.block(frame, &stmt.then, ctx);
        }
        match &stmt.else_ {
            Some(ir::Else::If(stmt)) => self.if_(frame, stmt, ctx),
            Some(ir::Else::Block(block)) => self.block(frame, block, ctx),
            None => Ok(Ctl::Next),
        }
    }

    /// `for` (§7.5): the collection or the range bounds evaluated once, before the
    /// first iteration.
    fn for_(&self, frame: &mut Frame, stmt: &ir::For, ctx: &RunContext) -> Result<Ctl, Fault> {
        match &stmt.iter {
            Iter::Range { lo, hi } => {
                let lo = self.int(frame, lo, ctx)?;
                let hi = self.int(frame, hi, ctx)?;
                for i in lo..hi {
                    let index = Val::Int(i.saturating_sub(lo));
                    match self.iteration(frame, stmt, index, Val::Int(i), ctx)? {
                        Ctl::Next => {}
                        Ctl::Break => break,
                        ret @ Ctl::Return(_) => return Ok(ret),
                    }
                }
            }
            Iter::Expr(iter) => {
                let items: Vec<(Val, Val)> = match self.eval(frame, iter, ctx)? {
                    Val::List(items) => items
                        .into_iter()
                        .enumerate()
                        .map(|(i, item)| (Val::Int(i64::try_from(i).unwrap_or(i64::MAX)), item))
                        .collect(),
                    Val::Map(entries) => entries
                        .into_iter()
                        .map(|(key, value)| (Val::Str(key), value))
                        .collect(),
                    other => {
                        return Err(frame.fault(format!("cannot iterate {}", other.describe())))
                    }
                };
                for (key, value) in items {
                    match self.iteration(frame, stmt, key, value, ctx)? {
                        Ctl::Next => {}
                        Ctl::Break => break,
                        ret @ Ctl::Return(_) => return Ok(ret),
                    }
                }
            }
        }
        Ok(Ctl::Next)
    }

    /// One pass of `stmt`'s body with fresh loop variables: one name binds the value,
    /// a second puts the key or index in front.
    fn iteration(
        &self,
        frame: &mut Frame,
        stmt: &ir::For,
        key: Val,
        value: Val,
        ctx: &RunContext,
    ) -> Result<Ctl, Fault> {
        frame.push();
        let bound: Vec<Val> = match stmt.binds.len() {
            1 => vec![value],
            _ => vec![key, value],
        };
        for (name, value) in stmt.binds.iter().zip(bound) {
            if let Some(name) = name {
                frame.declare(name, value);
            }
        }
        let ctl = self.stmts(frame, &stmt.body.stmts, ctx);
        frame.pop();
        ctl
    }

    /// A `$` line (§7.11): the raw text, each `#{…}` shell-quoted as one word, run
    /// through `/bin/sh -c` as a `Cmd` node; anything but a zero exit fails the run.
    fn dollar(&self, frame: &mut Frame, parts: &[Part], ctx: &RunContext) -> Result<(), Fault> {
        let mut line = String::new();
        for part in parts {
            match part {
                Part::Text(text) => line.push_str(text),
                Part::Interp(expr) => {
                    let value = self.eval(frame, expr, ctx)?;
                    let text = value.interp_text().map_err(|m| frame.fault(m))?;
                    line.push_str(&shell_quote(&text));
                }
            }
        }
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Cmd, line.clone(), String::new());
        let outcome = self.seams.commands.run(&line, &ctx.with_node(id));
        let status = if outcome.status.succeeded() {
            NodeStatus::Ok
        } else if outcome.status.was_signalled() {
            NodeStatus::Killed
        } else {
            NodeStatus::Failed
        };
        ctx.trace.closed(
            id,
            status,
            millis(outcome.elapsed),
            Some(outcome.out),
            None,
            None,
            None,
        );
        if outcome.status.succeeded() {
            return Ok(());
        }
        let error = match outcome.status.exit_code() {
            Some(code) => format!("exit status {code}"),
            None => "killed by a signal".to_string(),
        };
        Err(frame.fault(format!("command failed: {line} ({error})")))
    }

    /// A proc call (§8.2) as a `Workflow` node named by its identity (§8.5): its
    /// arguments evaluated left to right in the caller's frame and copied into a
    /// frame of its own.
    fn call_proc(
        &self,
        frame: &mut Frame,
        identity: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let code = self
            .seams
            .procs
            .iter()
            .find(|workflow| workflow.name == identity)
            .and_then(|workflow| match workflow.steps.as_slice() {
                [Step::Code { code }] => Some(code),
                _ => None,
            })
            .ok_or_else(|| frame.fault(format!("unknown proc {identity}")))?;
        let mut positional = Vec::new();
        let mut named = BTreeMap::new();
        for arg in args {
            let value = self.eval(frame, &arg.value, ctx)?;
            match &arg.name {
                Some(name) => {
                    named.insert(name.as_str(), value);
                }
                None => positional.push(value),
            }
        }
        let mut positional = positional.into_iter();
        let mut callee = Frame::new(code.file.clone(), code.line);
        for param in &code.params {
            let passed = if param.named_only {
                named.remove(param.name.as_str())
            } else {
                positional
                    .next()
                    .or_else(|| named.remove(param.name.as_str()))
            };
            let value = match (passed, &param.default) {
                (Some(value), _) => value,
                (None, Some(default)) => {
                    Val::from_value(default, ctx).map_err(|m| frame.fault(m))?
                }
                (None, None) => {
                    return Err(
                        frame.fault(format!("{identity} is missing its argument {}", param.name))
                    )
                }
            };
            callee.declare(&param.name, value);
        }
        let id = ctx.trace.opened(
            ctx.trace_node,
            NodeKind::Workflow,
            identity.to_string(),
            String::new(),
        );
        let started = self.seams.clock.now();
        let ended = self.block(&mut callee, &code.body, &ctx.with_node(id));
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match ended {
            Ok(_) => NodeStatus::Ok,
            Err(_) => NodeStatus::Failed,
        };
        ctx.trace
            .closed(id, status, millis(elapsed), None, None, None, None);
        Ok(match ended? {
            Ctl::Return(Some(value)) => value,
            Ctl::Return(None) | Ctl::Next | Ctl::Break => Val::Unit,
        })
    }

    /// `sh(cmd, ~timeout, ~detached, ~capture, ~cwd, ~env)` (§14.1): a `Cmd` node
    /// whose outcome is a `result` (§5.4), never a fault of its own.
    fn sh(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [cmd, timeout, detached, capture, cwd, env] = self.bind(
            frame,
            args,
            ["cmd", "timeout", "detached", "capture", "cwd", "env"],
            ctx,
        )?;
        let cmd = match cmd {
            Some(Val::Str(cmd)) => cmd,
            _ => return Err(frame.fault("sh takes its command as a string")),
        };
        let timeout = match timeout {
            None => None,
            Some(Val::Duration(ms)) => {
                Some(Duration::from_millis(u64::try_from(ms).map_err(|_| {
                    frame.fault("sh's timeout cannot be negative")
                })?))
            }
            Some(other) => return Err(frame.fault(expected("timeout", "a duration", &other))),
        };
        let flag = |value: Option<Val>, name: &str, default: bool| match value {
            None => Ok(default),
            Some(Val::Bool(value)) => Ok(value),
            Some(other) => Err(frame.fault(expected(name, "a bool", &other))),
        };
        let detached = flag(detached, "detached", false)?;
        let capture = flag(capture, "capture", true)?;
        let cwd = match cwd {
            None => None,
            Some(Val::Str(dir)) => Some(ctx.resolve_path(&dir)),
            Some(other) => return Err(frame.fault(expected("cwd", "a string", &other))),
        };
        let mut vars = BTreeMap::new();
        match env {
            None => {}
            Some(Val::Map(entries)) => {
                for (name, value) in entries {
                    match value {
                        Val::Str(value) => vars.insert(name, value),
                        other => return Err(frame.fault(expected("env", "a string", &other))),
                    };
                }
            }
            Some(other) => return Err(frame.fault(expected("env", "a map", &other))),
        }
        let req = ShellRequest {
            cmd: cmd.clone(),
            cwd,
            timeout,
            capture,
            detached,
        };
        let ctx = ctx.with_env(&vars);
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Cmd, cmd.clone(), String::new());
        let outcome = self.seams.commands.run_shell(&req, &ctx.with_node(id));
        let (status, code, error) = match &outcome.end {
            ShellEnd::Exited(0) | ShellEnd::Launched => (NodeStatus::Ok, 0, String::new()),
            ShellEnd::Exited(code) => (
                NodeStatus::Failed,
                i64::from(*code),
                format!("exit status {code}"),
            ),
            ShellEnd::Signalled(sig) => (
                NodeStatus::Killed,
                -1,
                format!("killed by {}", signal_name(*sig)),
            ),
            ShellEnd::TimedOut => {
                let after = timeout.map_or(0, |t| i64::try_from(t.as_millis()).unwrap_or(i64::MAX));
                let after = Value::Duration(after).interp_text().unwrap_or_default();
                (NodeStatus::Killed, -1, format!("timed out after {after}"))
            }
            ShellEnd::HostFailure(text) => (NodeStatus::Failed, -1, text.clone()),
        };
        let out = (!detached).then_some(outcome.out);
        ctx.trace
            .closed(id, status, millis(outcome.elapsed), out, None, None, None);
        Ok(Val::Result(Box::new(ShResult {
            cmd,
            ok: status == NodeStatus::Ok,
            code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            error,
            duration_ms: i64::try_from(outcome.elapsed.as_millis()).unwrap_or(i64::MAX),
        })))
    }

    /// `delete_key(m, key)` (§6.7): `m` is a local, or a field or item of one.
    fn delete_key(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [map, key] = args else {
            return Err(frame.fault("delete_key takes a map and a key"));
        };
        let (root, path) = self.target(frame, &map.value, ctx)?;
        let key = self.text(frame, &key.value, ctx)?;
        frame.delete_key(root, &path, &key)?;
        Ok(Val::Unit)
    }

    /// Binds a std function's arguments to its parameters `names`: positional ones in
    /// order, named ones by name, each evaluated left to right; `None` for one not
    /// passed.
    fn bind<const N: usize>(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        names: [&str; N],
        ctx: &RunContext,
    ) -> Result<[Option<Val>; N], Fault> {
        let mut bound: [Option<Val>; N] = std::array::from_fn(|_| None);
        let mut next = 0;
        for arg in args {
            let at = match &arg.name {
                Some(name) => names.iter().position(|n| n == name),
                None => {
                    next += 1;
                    Some(next - 1)
                }
            };
            let value = self.eval(frame, &arg.value, ctx)?;
            match at.and_then(|at| bound.get_mut(at)) {
                Some(slot) => *slot = Some(value),
                None => return Err(frame.fault("an argument the function does not take")),
            }
        }
        Ok(bound)
    }

    /// The place an assignment or `delete_key` writes: its local, then each field and
    /// item, the index and key expressions evaluated left to right (§7.3).
    fn target<'e>(
        &self,
        frame: &mut Frame,
        target: &'e ir::Expr,
        ctx: &RunContext,
    ) -> Result<(&'e str, Vec<PathStep>), Fault> {
        match target {
            ir::Expr::Local(name) => Ok((name, Vec::new())),
            ir::Expr::Field { base, name } => {
                let (root, mut path) = self.target(frame, base, ctx)?;
                path.push(PathStep::Field(name.clone()));
                Ok((root, path))
            }
            ir::Expr::Index { base, index } => {
                let (root, mut path) = self.target(frame, base, ctx)?;
                path.push(match self.eval(frame, index, ctx)? {
                    Val::Int(at) => PathStep::Index(at),
                    Val::Str(key) => PathStep::Key(key),
                    other => {
                        return Err(frame.fault(format!("cannot index by {}", other.describe())))
                    }
                });
                Ok((root, path))
            }
            _ => Err(frame.fault("only a local, or a field or item of one, can be assigned")),
        }
    }

    /// `expr` as a condition (§5.5).
    fn condition(
        &self,
        frame: &mut Frame,
        expr: &ir::Expr,
        ctx: &RunContext,
    ) -> Result<bool, Fault> {
        match self.eval(frame, expr, ctx)? {
            Val::Bool(value) => Ok(value),
            other => Err(frame.fault(format!(
                "a condition must be a bool, not {}",
                other.describe()
            ))),
        }
    }

    fn int(&self, frame: &mut Frame, expr: &ir::Expr, ctx: &RunContext) -> Result<i64, Fault> {
        match self.eval(frame, expr, ctx)? {
            Val::Int(value) => Ok(value),
            other => Err(frame.fault(expected("a range bound", "an int", &other))),
        }
    }

    fn text(&self, frame: &mut Frame, expr: &ir::Expr, ctx: &RunContext) -> Result<String, Fault> {
        match self.eval(frame, expr, ctx)? {
            Val::Str(text) => Ok(text),
            other => Err(frame.fault(format!("expected a string, not {}", other.describe()))),
        }
    }
}

/// `what` given a value of the wrong kind, which the checker rules out.
fn expected(what: &str, kind: &str, got: &Val) -> String {
    format!("{what} must be {kind}, not {}", got.describe())
}

/// A span as a trace node's milliseconds.
fn millis(span: Duration) -> u64 {
    u64::try_from(span.as_millis()).unwrap_or(u64::MAX)
}

/// The service `self` names (§8.4), which the run's context carries.
fn self_ref(ctx: &RunContext) -> Option<Val> {
    ctx.service.as_ref().map(|identity| {
        Val::Def(ir::DefRef {
            kind: DefKind::Service,
            identity: identity.clone(),
        })
    })
}
