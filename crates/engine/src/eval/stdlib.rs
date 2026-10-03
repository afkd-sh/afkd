//! The std namespaces (lang-v2 §14.2-§14.5) and `sleep`, `float` and `int` (§14.1): each
//! over the seam or the v1 step that already does the same, its outcome a value, an
//! `afkd.Result` or an `afkd.Process_Result`.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use afkd_config::{
    LifecycleAction, SettingsEntry, SettingsTree, SettingsValue, Step, MAX_QUEUE_PARALLELISM,
};
use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, DefRef};
use afkd_lang::Float;

use super::frame::Frame;
use super::value::{shell_quote, CallResult, Val};
use super::{expected, ms, spelled, Evaluator, Fault, SelfAction};
use crate::command::ShellRequest;
use crate::context::RunContext;
use crate::control::LifecycleOutcome;
use crate::interp::{control_of, targets_self};
use crate::signal::Signal;
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus};

impl Evaluator<'_, '_> {
    /// `fs.read(path)`: the file's text, or why it could not be read (§14.2). A fault
    /// is an argument the checker rules out.
    pub(super) fn fs_read(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Result<String, Unread>, Fault> {
        let [path] = self.bind(frame, args, ["path"], ctx)?;
        let path = ctx.resolve_path(&string(frame, path, "fs.read's path")?);
        Ok(self.seams.fs.read(&path).map_err(|err| Unread {
            reason: read_reason(&err),
            path,
        }))
    }

    /// Calls the std function `name` of namespace `ns`, or of the prelude when `ns` is
    /// `None`, that `sh`, `len` and `delete_key` aside.
    pub(super) fn std(
        &self,
        frame: &mut Frame,
        ns: Option<&str>,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        match (ns, name) {
            (None, "sleep") => self.sleep(frame, args, ctx),
            (None, "float") => match self.bind(frame, args, ["x"], ctx)? {
                [Some(Val::Int(n))] => Ok(Val::Float(Float::from_int(n))),
                [other] => Err(frame.fault(expected_opt("float's argument", "an int", other))),
            },
            (None, "int") => match self.bind(frame, args, ["x"], ctx)? {
                [Some(Val::Float(f))] => f.to_int().map(Val::Int).ok_or_else(|| {
                    frame.fault(format!("int: {f} is outside the 64-bit integer range"))
                }),
                [other] => Err(frame.fault(expected_opt("int's argument", "a float", other))),
            },
            (Some("fs"), "read") => {
                self.fs_read(frame, args, ctx)?
                    .map(Val::Str)
                    .map_err(|Unread { path, reason }| {
                        frame.fault(format!("fs.read: cannot read {}: {reason}", path.display()))
                    })
            }
            (Some("fs"), "is_file" | "is_dir" | "exists") => {
                let [path] = self.bind(frame, args, ["path"], ctx)?;
                let path = ctx.resolve_path(&string(frame, path, "the path")?);
                let fs = self.seams.fs;
                Ok(Val::Bool(match name {
                    "is_file" => fs.is_file(&path),
                    "is_dir" => fs.is_dir(&path),
                    _ => fs.exists(&path),
                }))
            }
            (Some("fs"), "make_dir") => {
                let [path, parents] = self.bind(frame, args, ["path", "parents"], ctx)?;
                let step = Step::CreateDir {
                    path: string(frame, path, "the path")?,
                    props: props(&[("create_parents", flag(frame, parents, "parents")?)]),
                };
                Ok(self.stepped(&step, ctx))
            }
            (Some("fs"), "remove_file") => {
                let [path, force] = self.bind(frame, args, ["path", "force"], ctx)?;
                let step = Step::DeleteFile {
                    path: string(frame, path, "the path")?,
                    props: props(&[("force", flag(frame, force, "force")?)]),
                };
                Ok(self.stepped(&step, ctx))
            }
            (Some("fs"), "remove_dir") => {
                let [path, recursive, force] =
                    self.bind(frame, args, ["path", "recursive", "force"], ctx)?;
                let step = Step::DeleteDir {
                    path: string(frame, path, "the path")?,
                    props: props(&[
                        ("recurse", flag(frame, recursive, "recursive")?),
                        ("force", flag(frame, force, "force")?),
                    ]),
                };
                Ok(self.stepped(&step, ctx))
            }
            (Some("daemon"), "start") => {
                self.service_action(frame, LifecycleAction::Start, name, args, ctx)
            }
            (Some("daemon"), "stop") => {
                self.service_action(frame, LifecycleAction::Stop, name, args, ctx)
            }
            (Some("daemon"), "restart") => {
                self.service_action(frame, LifecycleAction::Restart, name, args, ctx)
            }
            (Some("daemon"), "run") => {
                self.service_action(frame, LifecycleAction::Trigger, name, args, ctx)
            }
            (Some("daemon"), "reload") => {
                self.bind(frame, args, [], ctx)?;
                Ok(self.stepped(&Step::AfkdReload { line: frame.line }, ctx))
            }
            (Some("daemon"), "quit") => {
                self.bind(frame, args, [], ctx)?;
                Ok(self.stepped(&Step::AfkdQuit { line: frame.line }, ctx))
            }
            (Some("daemon"), "set_slots") => {
                let [queue, slots] = self.bind(frame, args, ["q", "slots"], ctx)?;
                let queue = def(frame, queue, DefKind::Queue)?;
                let slots = match slots {
                    Some(Val::Int(slots)) => slots,
                    other => return Err(frame.fault(expected_opt("slots", "an int", other))),
                };
                Ok(self.set_slots("daemon.set_slots", queue, slots, frame, ctx))
            }
            (Some("daemon"), "reset_slots") => {
                let [queue] = self.bind(frame, args, ["q"], ctx)?;
                let queue = def(frame, queue, DefKind::Queue)?;
                let declared = self.seams.queues.iter().find(|q| q.name == queue);
                Ok(match declared {
                    Some(declared) => {
                        let slots = i64::try_from(declared.parallelism).unwrap_or(i64::MAX);
                        self.set_slots("daemon.reset_slots", queue, slots, frame, ctx)
                    }
                    None => failed(
                        "daemon.reset_slots",
                        format!("no queue {queue} is declared"),
                    ),
                })
            }
            (Some("git"), "fetch") => {
                let [remote, reference] = self.bind(frame, args, ["remote", "ref"], ctx)?;
                let line = format!(
                    "git fetch {} {}",
                    shell_quote(&string(frame, remote, "the remote")?),
                    shell_quote(&string(frame, reference, "the ref")?),
                );
                Ok(Val::Result(Box::new(self.git(line, ctx))))
            }
            (Some("git"), "is_merged") => {
                let [commit, into] = self.bind(frame, args, ["commit", "into"], ctx)?;
                let line = format!(
                    "git merge-base --is-ancestor {} {}",
                    shell_quote(&string(frame, commit, "the commit")?),
                    shell_quote(&string(frame, into, "into")?),
                );
                let result = self.git(line, ctx);
                match result.code {
                    _ if result.ok => Ok(Val::Bool(true)),
                    1 => Ok(Val::Bool(false)),
                    _ => {
                        let stderr = result.stderr.trim();
                        let mut message = format!("git.is_merged: {}", result.error);
                        if !stderr.is_empty() {
                            message.push_str(": ");
                            message.push_str(stderr);
                        }
                        Err(frame.fault(message))
                    }
                }
            }
            // The withables are values only `with` takes, which reads them itself.
            (None, "sandbox") | (Some("git"), "worktree") | (Some("env"), "vars") => {
                Err(frame.fault("an afkd.Scope is only valid directly after with (lang-v2 §15.1)"))
            }
            (ns, name) => {
                let (qualified, section) = match ns {
                    None => (name.to_string(), "14.1"),
                    Some(ns) => (format!("{ns}.{name}"), std_section(ns, name)),
                };
                Err(frame.fault(format!("`{qualified}` cannot run yet (lang-v2 §{section})")))
            }
        }
    }

    /// `sleep(d)` (§14.1): v1's `sleep` step, which a stop ends early.
    fn sleep(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [dur] = self.bind(frame, args, ["d"], ctx)?;
        let dur = match dur {
            Some(Val::Duration(ms)) => Duration::from_millis(
                u64::try_from(ms)
                    .map_err(|_| frame.fault("sleep's duration cannot be negative"))?,
            ),
            other => {
                return Err(frame.fault(expected_opt("sleep's duration", "a duration", other)))
            }
        };
        self.seams.interp.call(&Step::Sleep { dur }, ctx);
        Ok(Val::Unit)
    }

    /// `daemon.<verb>(s, ~wait, ~timeout)` (§14.3): v1's lifecycle send as a `Lifecycle`
    /// node, or, on the running service, the action deferred until the code ends.
    fn service_action(
        &self,
        frame: &mut Frame,
        action: LifecycleAction,
        verb: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [service, wait, timeout] = self.bind(frame, args, ["s", "wait", "timeout"], ctx)?;
        let name = def(frame, service, DefKind::Service)?;
        let wait = match wait {
            None => None,
            Some(Val::Bool(wait)) => Some(wait),
            Some(other) => return Err(frame.fault(expected("wait", "a bool", &other))),
        };
        let timeout = match timeout {
            None => None,
            Some(Val::Duration(ms)) => {
                Some(Duration::from_millis(u64::try_from(ms).map_err(|_| {
                    frame.fault(format!("daemon.{verb}'s timeout cannot be negative"))
                })?))
            }
            Some(other) => return Err(frame.fault(expected("timeout", "a duration", &other))),
        };
        let label = format!("daemon.{verb} {name}");
        if targets_self(ctx, &name, true) {
            if wait == Some(true) {
                return Err(
                    frame.fault(format!("daemon.{verb} cannot wait on the running service"))
                );
            }
            let id = ctx.trace.opened(
                ctx.trace_node,
                NodeKind::Lifecycle,
                label,
                "deferred".to_string(),
            );
            ctx.trace
                .closed(id, NodeStatus::Ok, 0, None, None, None, None);
            // Named by its family base, the action reaches every copy; as itself,
            // this copy alone.
            let family = ctx.service.as_deref() != Some(name.as_str());
            lock(&self.deferred).push(SelfAction {
                command: control_of(action, name),
                family,
            });
            return Ok(done(Duration::ZERO));
        }
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Lifecycle, label, String::new());
        let started = self.seams.clock.now();
        let outcome = self.seams.interp.lifecycle(
            action,
            name.clone(),
            true,
            wait,
            timeout,
            &ctx.with_node(id),
        );
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let timed_out = outcome == Some(LifecycleOutcome::TimedOut);
        let status = if timed_out {
            NodeStatus::Failed
        } else {
            NodeStatus::Ok
        };
        ctx.trace
            .closed(id, status, super::millis(elapsed), None, None, None, None);
        if !timed_out {
            return Ok(done(elapsed));
        }
        let error = format!("timed out after {}", spelled(timeout.unwrap_or_default()));
        Ok(Val::Result(Box::new(CallResult {
            failure: format!("daemon.{verb} {name}: {error}"),
            duration_ms: ms(elapsed),
            ..not_ok(error)
        })))
    }

    /// Sets `queue`'s slots to `slots` through v1's `afkd_queue`, or fails `function`
    /// outside `0..=MAX_QUEUE_PARALLELISM` (§14.4).
    fn set_slots(
        &self,
        function: &str,
        queue: String,
        slots: i64,
        frame: &Frame,
        ctx: &RunContext,
    ) -> Val {
        let parallelism = usize::try_from(slots)
            .ok()
            .filter(|&slots| slots <= MAX_QUEUE_PARALLELISM);
        let Some(parallelism) = parallelism else {
            let error = format!("slots must be 0 to {MAX_QUEUE_PARALLELISM}, not {slots}");
            return failed(function, error);
        };
        let step = Step::AfkdQueue {
            queue,
            parallelism,
            line: frame.line,
        };
        self.stepped(&step, ctx)
    }

    /// Runs v1's `step` as its own node: an ok `afkd.Result`, or one whose error, and
    /// unused failure, is the step's fault.
    fn stepped(&self, step: &Step, ctx: &RunContext) -> Val {
        let called = self.seams.interp.call(step, ctx);
        match called.signal {
            Signal::Proceed | Signal::Break => done(called.elapsed),
            Signal::Fault(error) => Val::Result(Box::new(CallResult {
                failure: error.clone(),
                duration_ms: ms(called.elapsed),
                ..not_ok(error)
            })),
        }
    }

    /// Runs the git command `line` in the current directory, captured.
    fn git(&self, line: String, ctx: &RunContext) -> CallResult {
        self.shell(captured(line), &BTreeMap::new(), ctx)
    }
}

/// `cmd` run in the current directory, captured, with no timeout: `sh`'s defaults.
pub(super) fn captured(cmd: String) -> ShellRequest {
    ShellRequest {
        cmd,
        cwd: None,
        timeout: None,
        capture: true,
        detached: false,
    }
}

/// An ok `afkd.Result` of a call that took `elapsed` and ran no process.
fn done(elapsed: Duration) -> Val {
    Val::Result(Box::new(CallResult {
        failure: String::new(),
        ok: true,
        code: 0,
        stdout: String::new(),
        stderr: String::new(),
        error: String::new(),
        duration_ms: ms(elapsed),
    }))
}

/// A failed `afkd.Result` of `function` that ran nothing, failing the run as
/// `<function>: <error>` when unused.
fn failed(function: &str, error: String) -> Val {
    Val::Result(Box::new(CallResult {
        failure: format!("{function}: {error}"),
        ..not_ok(error)
    }))
}

/// An `afkd.Result` that failed with `error` and no exit status, in no time.
fn not_ok(error: String) -> CallResult {
    CallResult {
        failure: String::new(),
        ok: false,
        code: -1,
        stdout: String::new(),
        stderr: String::new(),
        error,
        duration_ms: 0,
    }
}

/// v1 props setting each of `flags` that is on.
fn props(flags: &[(&str, bool)]) -> SettingsTree {
    SettingsTree::from_entries(
        flags
            .iter()
            .filter(|(_, on)| *on)
            .map(|(key, _)| SettingsEntry {
                key: (*key).to_string(),
                line: 0,
                value: Some(SettingsValue::Scalar("true".to_string())),
                block: None,
            })
            .collect(),
    )
}

/// A file `fs.read` could not read, and why.
pub(super) struct Unread {
    pub(super) path: PathBuf,
    /// `fs.read`'s second value (§14.2).
    pub(super) reason: String,
}

/// Why a file could not be read, in the language's words: `no such file`, `permission
/// denied`, `is a directory`, `not UTF-8 text`, else the host's own text.
fn read_reason(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "no such file".to_string(),
        io::ErrorKind::PermissionDenied => "permission denied".to_string(),
        io::ErrorKind::IsADirectory => "is a directory".to_string(),
        io::ErrorKind::InvalidData => "not UTF-8 text".to_string(),
        _ => err.to_string(),
    }
}

/// A string argument, which the checker requires.
pub(super) fn string(frame: &Frame, value: Option<Val>, what: &str) -> Result<String, Fault> {
    match value {
        Some(Val::Str(text)) => Ok(text),
        other => Err(frame.fault(expected_opt(what, "a string", other))),
    }
}

/// A named-only bool argument, `false` when left out.
fn flag(frame: &Frame, value: Option<Val>, what: &str) -> Result<bool, Fault> {
    match value {
        None => Ok(false),
        Some(Val::Bool(on)) => Ok(on),
        Some(other) => Err(frame.fault(expected(what, "a bool", &other))),
    }
}

/// The identity of a definition argument of kind `kind`.
pub(super) fn def(frame: &Frame, value: Option<Val>, kind: DefKind) -> Result<String, Fault> {
    match value {
        Some(Val::Def(DefRef {
            kind: found,
            identity,
        })) if found == kind => Ok(identity),
        other => {
            let article = format!("a {}", kind.as_str());
            Err(frame.fault(expected_opt("the argument", &article, other)))
        }
    }
}

/// [`expected`] of an argument that may be missing, which the checker rules out.
fn expected_opt(what: &str, kind: &str, got: Option<Val>) -> String {
    match got {
        Some(got) => expected(what, kind, &got),
        None => format!("{what} is missing"),
    }
}

/// The section of lang-v2 std function `ns.name` is specified in.
fn std_section(ns: &str, name: &str) -> &'static str {
    match (ns, name) {
        ("fs", _) => "14.2",
        ("daemon", "start" | "stop" | "restart" | "run") => "14.3",
        ("daemon", _) => "14.4",
        ("git", _) => "14.5",
        ("env", _) => "14.6",
        _ => "14",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_reason_names_each_failure() {
        let reason = |kind| read_reason(&io::Error::from(kind));
        assert_eq!(reason(io::ErrorKind::NotFound), "no such file");
        assert_eq!(reason(io::ErrorKind::PermissionDenied), "permission denied");
        assert_eq!(reason(io::ErrorKind::IsADirectory), "is a directory");
        assert_eq!(reason(io::ErrorKind::InvalidData), "not UTF-8 text");
        assert_eq!(
            read_reason(&io::Error::other("disk on fire")),
            "disk on fire"
        );
    }
}
