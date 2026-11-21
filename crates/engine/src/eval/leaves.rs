//! The interpreter's leaves the std namespaces run (reference §14.3, §14.6, §14.7, §14.8): the
//! `fs` writes, `time.sleep` and the `afkd.*` controls, each as its own trace node
//! with its `[RUN]`/`[OK]`/`[ERR]` narration, its fault the caller's error `message`. A
//! script's `afkd.*` controls leave the process for its daemon through the run's reporter.

use std::time::Duration;

use afkd_lang::{instance_base, LifecycleAction};

use super::node::{Flow, Node};
use super::Interpreter;
use crate::context::RunContext;
use crate::control::{LifecycleOutcome, ServiceControl, QUIT_REFUSAL};
use crate::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use crate::narrate;
use crate::signal::Signal;
use crate::trace::{NodeKind, NodeStatus};

/// Whether the service `name` a lifecycle action addresses, as a family base, includes
/// the service the run executes under.
pub(super) fn targets_self(ctx: &RunContext, name: &str) -> bool {
    ctx.service
        .as_deref()
        .is_some_and(|me| me == name || instance_base(me) == Some(name))
}

/// The [`ServiceControl`] a lifecycle `action` on the service `name` sends.
pub(super) fn control_of(action: LifecycleAction, name: String) -> ServiceControl {
    match action {
        LifecycleAction::Start => ServiceControl::Start { name, recipe: None },
        LifecycleAction::Stop => ServiceControl::Stop(name),
        LifecycleAction::Restart => ServiceControl::Restart { name },
        LifecycleAction::Trigger => ServiceControl::Run { name },
    }
}

/// The `Fs` node a filesystem leaf of verb `verb` opens: `fs.<verb>(args)`, `args` as the call
/// writes them.
fn fs_node(verb: &str, written: &str) -> Node {
    (NodeKind::Fs, format!("fs.{verb}({written})"), String::new())
}

/// A leaf's fault as its flow: the signal, and the failure its node says.
fn faulted(reason: String) -> Flow {
    Flow::of(Signal::Fault(reason.clone())).failing(reason)
}

impl Interpreter<'_> {
    /// `fs.make_dir` (§14.2): bare, a strict `mkdir` that faults on a missing parent or an
    /// existing path; `create_parents` is `mkdir -p`, which still faults on an existing file.
    /// The fault, or `None`. `written` is the call's arguments as written.
    pub(super) fn create_dir(
        &self,
        path: &str,
        create_parents: bool,
        written: &str,
        ctx: &RunContext,
    ) -> Option<String> {
        let (flow, _) = self.traced(Some(fs_node("make_dir", written)), ctx, |ctx| {
            let resolved = ctx.resolve_path(path);
            Self::narrate(ctx, "RUN", &format!("create_dir {path}"));
            let start = self.clock.now();
            let outcome = if create_parents {
                self.fs.create_dir_all(&resolved)
            } else {
                self.fs.create_dir(&resolved)
            };
            let dur = self.clock.now().saturating_duration_since(start);
            match outcome {
                Ok(()) => {
                    Self::narrate(
                        ctx,
                        "OK",
                        &format!(
                            "create_dir {path} (created, {})",
                            narrate::format_duration(dur)
                        ),
                    );
                    Flow::proceed().timed(dur)
                }
                Err(e) => {
                    Self::narrate(ctx, "ERR", &format!("create_dir {path} ({e})"));
                    faulted(format!("could not create {path}: {e}")).timed(dur)
                }
            }
        });
        flow.fault()
    }

    /// `fs.remove_file` (§14.2): faults when the target is absent, not a file, or removal
    /// fails; `force` makes only a missing target a no-op. The fault, or `None`.
    pub(super) fn delete_file(
        &self,
        path: &str,
        force: bool,
        written: &str,
        ctx: &RunContext,
    ) -> Option<String> {
        let (flow, _) = self.traced(Some(fs_node("remove_file", written)), ctx, |ctx| {
            let resolved = ctx.resolve_path(path);
            Self::narrate(ctx, "RUN", &format!("delete_file {path}"));
            let start = self.clock.now();
            if self.fs.is_dir(&resolved) {
                Self::narrate(ctx, "ERR", &format!("delete_file {path} (not a file)"));
                return faulted(format!("not a file: {path}"));
            }
            // Always attempt the delete, so the attempt is recorded, then read the outcome.
            let outcome = self.fs.delete(&resolved);
            let dur = self.clock.now().saturating_duration_since(start);
            match outcome {
                Ok(()) => {
                    Self::narrate(
                        ctx,
                        "OK",
                        &format!(
                            "delete_file {path} (deleted, {})",
                            narrate::format_duration(dur)
                        ),
                    );
                    Flow::proceed().timed(dur)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if force {
                        Self::narrate(ctx, "OK", &format!("delete_file {path} (absent)"));
                        Flow::proceed().timed(dur)
                    } else {
                        Self::narrate(ctx, "ERR", &format!("delete_file {path} (absent)"));
                        faulted(format!("file not found: {path}")).timed(dur)
                    }
                }
                Err(e) => {
                    Self::narrate(ctx, "ERR", &format!("delete_file {path} ({e})"));
                    faulted(format!("could not delete {path}: {e}")).timed(dur)
                }
            }
        });
        flow.fault()
    }

    /// `fs.remove_dir` (§14.2): a strict `rmdir`; `recurse` removes a non-empty tree and
    /// `force` makes only a missing target a no-op. The fault, or `None`.
    pub(super) fn delete_dir(
        &self,
        path: &str,
        recurse: bool,
        force: bool,
        written: &str,
        ctx: &RunContext,
    ) -> Option<String> {
        let (flow, _) = self.traced(Some(fs_node("remove_dir", written)), ctx, |ctx| {
            let resolved = ctx.resolve_path(path);
            Self::narrate(ctx, "RUN", &format!("delete_dir {path}"));
            let start = self.clock.now();
            if !self.fs.exists(&resolved) {
                return if force {
                    Self::narrate(ctx, "OK", &format!("delete_dir {path} (absent)"));
                    Flow::proceed()
                } else {
                    Self::narrate(ctx, "ERR", &format!("delete_dir {path} (absent)"));
                    faulted(format!("directory not found: {path}"))
                };
            }
            if !self.fs.is_dir(&resolved) {
                Self::narrate(ctx, "ERR", &format!("delete_dir {path} (not a directory)"));
                return faulted(format!("not a directory: {path}"));
            }
            let outcome = if recurse {
                self.fs.remove_dir_all(&resolved)
            } else {
                self.fs.remove_dir(&resolved)
            };
            let dur = self.clock.now().saturating_duration_since(start);
            match outcome {
                Ok(()) => {
                    Self::narrate(
                        ctx,
                        "OK",
                        &format!(
                            "delete_dir {path} (deleted, {})",
                            narrate::format_duration(dur)
                        ),
                    );
                    Flow::proceed().timed(dur)
                }
                Err(e) => {
                    Self::narrate(ctx, "ERR", &format!("delete_dir {path} ({e})"));
                    faulted(format!("could not delete {path}: {e}")).timed(dur)
                }
            }
        });
        flow.fault()
    }

    /// `time.sleep(dur)` (§14.8) on the interruptible `Clock` wait, never
    /// `std::thread::sleep`, so a stop wakes it at once. A stopped sleep still proceeds:
    /// shutdown is not a run failure.
    pub(super) fn sleep_for(&self, dur: Duration, ctx: &RunContext) {
        let label = format!("sleep {}", narrate::format_duration(dur));
        let node = Some((NodeKind::Sleep, label.clone(), String::new()));
        self.traced(node, ctx, |ctx| {
            Self::narrate(ctx, "RUN", &label);
            let start = self.clock.now();
            let _ = self.clock.wait(dur, &ctx.stop);
            let measured = self.clock.now().saturating_duration_since(start);
            Self::narrate(
                ctx,
                "OK",
                &format!("{label} ({})", narrate::format_duration(measured)),
            );
            Flow::proceed().timed(measured)
        });
    }

    /// `afkd.quit()` (§14.3): raise daemon-wide quit intent and return. Draining inline
    /// would deadlock, since this service is itself in the drain set. A `Lifecycle` node
    /// labelled `label`, the call as written, holds a refusal as its failure. The fault, or
    /// `None`.
    pub(super) fn quit(&self, label: &str, ctx: &RunContext) -> Option<String> {
        self.requested("quit", label, ctx, || ctx.report.quit_requested())
    }

    /// `afkd.reload()` (§14.3): queue a reload and return. Reconciling inline would swap
    /// the config under the running service; the main loop applies it between runs. A
    /// quitting daemon queues nothing and says why. Its node and fault are
    /// [`quit`](Self::quit)'s.
    pub(super) fn reload(&self, label: &str, ctx: &RunContext) -> Option<String> {
        self.requested("reload", label, ctx, || ctx.report.reload_requested())
    }

    /// The daemon-wide request `request` (`quit` or `reload`), as the `Lifecycle` node `label`:
    /// the fault of the refusal `ask` gives, narrated, and the node's failure, or `None`.
    fn requested(
        &self,
        request: &str,
        label: &str,
        ctx: &RunContext,
        ask: impl FnOnce() -> Result<(), String>,
    ) -> Option<String> {
        let node = Some((NodeKind::Lifecycle, label.to_owned(), String::new()));
        let mut fault = None;
        self.traced(node, ctx, |ctx| match ask() {
            Ok(()) => Flow::proceed(),
            Err(reason) => {
                Self::narrate(ctx, "ERR", &format!("afkd_{request} (refused: {reason})"));
                let refused = format!("afkd.{request}: {reason}");
                fault = Some(refused.clone());
                Flow::proceed().status(NodeStatus::Failed).failing(refused)
            }
        });
        fault
    }

    /// `afkd.set_capacity` (§14.4): retune the lane `queue` to `capacity` inline, unlike
    /// quit and reload. It only takes the slot's state lock while this code holds a guard,
    /// so narrowing its own lane cannot deadlock, and the held guard is untouched. Its
    /// `Lifecycle` node is `node`, the call as written.
    pub(super) fn set_queue_capacity(
        &self,
        queue: &str,
        capacity: usize,
        node: Node,
        ctx: &RunContext,
    ) {
        let node = Some(node);
        self.traced(node, ctx, |ctx| {
            // One `OK` line: there is no wait to bracket.
            Self::narrate(
                ctx,
                "OK",
                &format!("afkd_queue {queue} (capacity {capacity})"),
            );
            ctx.report.queue_capacity_requested(queue, capacity);
            Flow::proceed()
        });
    }

    /// Asks the daemon `target` names for `request` through the run's reporter, as the
    /// `Lifecycle` node `node`: a script's daemon call, whose process has no supervisor. It
    /// narrates once, when the daemon has answered: `OK` with the node's label, or `ERR` with
    /// why the call failed, which fails the node.
    pub(super) fn daemon_call(
        &self,
        node: Node,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        ctx: &RunContext,
    ) -> DaemonReply {
        let label = node.1.clone();
        let mut reply = Ok(None);
        self.traced(Some(node), ctx, |ctx| {
            reply = ctx.report.daemon_call(target, request, &ctx.stop);
            match &reply {
                Ok(_) => {
                    Self::narrate(ctx, "OK", &label);
                    Flow::proceed()
                }
                Err(message) => {
                    let prefix = format!("{}: ", request.call_name());
                    let why = message.strip_prefix(&prefix).unwrap_or(message);
                    Self::narrate(ctx, "ERR", &format!("{label} ({why})"));
                    Flow::proceed()
                        .status(NodeStatus::Failed)
                        .failing(why.to_owned())
                }
            }
        });
        reply
    }

    /// Sends the lifecycle `action` to another service `name`, every live copy of it, and
    /// waits for the supervisor's answer when `wait` is true, bounded by `timeout`: `None`
    /// when it was queued without waiting. A name the supervisor has no service by is sent
    /// nowhere and answers `NoOp`, waiting or not. A call on the running service's own
    /// family never comes here: `service_action` defers it until the code has ended.
    pub(super) fn lifecycle(
        &self,
        action: LifecycleAction,
        name: &str,
        wait: bool,
        timeout: Duration,
        ctx: &RunContext,
    ) -> Option<LifecycleOutcome> {
        let keyword = action.keyword();
        // A name the daemon has no service by is a no-op: nothing reaches the supervisor, so
        // it reports no state for a service it does not run.
        if ctx.control.lacks_service(name) {
            Self::narrate_outcome(keyword, name, LifecycleOutcome::NoOp, timeout, ctx);
            return Some(LifecycleOutcome::NoOp);
        }
        let command = control_of(action, name.to_owned());
        if !wait {
            // One `OK` line: the action hands the command off and returns.
            Self::narrate(ctx, "OK", &format!("{keyword} {name} (queued)"));
            ctx.control.send_family(command);
            return None;
        }
        // A waiting action narrates once, when it resolves. A detached handle makes it
        // `Undelivered`, and the action proceeds.
        let outcome = match ctx.control.send_family_awaiting(command, &ctx.stop) {
            Some(waiter) => waiter.wait(self.clock, &ctx.stop, Some(timeout)),
            None => LifecycleOutcome::Undelivered,
        };
        Self::narrate_outcome(keyword, name, outcome, timeout, ctx);
        Some(outcome)
    }

    /// The one line a waited lifecycle send narrates once it resolves: `ERR` for the two
    /// outcomes that fail the action, `OK` with the verdict for the rest.
    fn narrate_outcome(
        keyword: &str,
        name: &str,
        outcome: LifecycleOutcome,
        timeout: Duration,
        ctx: &RunContext,
    ) {
        let verdict = match outcome {
            LifecycleOutcome::Completed => "completed",
            LifecycleOutcome::NoOp => "no-op",
            LifecycleOutcome::Superseded => "superseded",
            LifecycleOutcome::Interrupted => "stopping",
            LifecycleOutcome::Undelivered => "not delivered",
            LifecycleOutcome::TimedOut => {
                let bound = narrate::format_duration(timeout);
                let line = format!("{keyword} {name} (timed out after {bound})");
                return Self::narrate(ctx, "ERR", &line);
            }
            LifecycleOutcome::Refused => {
                let line = format!("{keyword} {name} (refused: {QUIT_REFUSAL})");
                return Self::narrate(ctx, "ERR", &line);
            }
        };
        Self::narrate(ctx, "OK", &format!("{keyword} {name} ({verdict})"));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::control::{control_channel, ControlHandle, ControlScope, Roster};
    use crate::eval::fixture::{ctx, Parts};
    use crate::log::{CapturedOutput, LogSink};
    use crate::testutil::RecordingSink;
    use crate::trace::TraceEvent;

    // ---- the per-service lifecycle verbs (ADR-0052 §5/§5a/§6) ---------------

    /// The bound every waited send in these tests passes, the language's default `timeout`.
    /// The fake clock never runs it out: a send resolves once its ack is answered.
    const TIMEOUT: Duration = Duration::from_mins(10);

    /// What one lifecycle send did: how its wait ended, the commands the supervisor
    /// would have received, how each was addressed, and the narration it emitted.
    struct Dispatched {
        outcome: Option<LifecycleOutcome>,
        sent: Vec<ServiceControl>,
        /// One per `sent` entry — how it was addressed: a lifecycle operand is a family
        /// base, which addresses every live copy (ADR-0047 decision #8).
        scopes: Vec<ControlScope>,
        /// One per `sent` entry: whether the request carried an ack, i.e. whether the
        /// send waited. The tell for whether the send waited, read off the request rather
        /// than off the wall clock.
        awaited: Vec<bool>,
        lines: Vec<String>,
    }

    /// Sends `action` on `name` (as a family, waiting per `wait`) against an attached
    /// handle onto a daemon that runs `db` and `bosse`'s two copies, **draining** the control
    /// channel on a helper thread that resolves every ack with `resolved`.
    ///
    /// Draining is what lets a waiting send finish at all: its request's `AckSender`
    /// would otherwise sit in the mpsc buffer, neither resolved nor dropped, and the send
    /// would park forever. The ctx is dropped before the join so its `ControlSender`
    /// closes the channel and the drainer exits.
    fn dispatched_resolving(
        action: LifecycleAction,
        name: &str,
        wait: bool,
        resolved: LifecycleOutcome,
    ) -> Dispatched {
        let p = Parts::new();
        let (tx, rx) = control_channel();
        let drainer = std::thread::spawn(move || {
            let mut sent = Vec::new();
            let mut scopes = Vec::new();
            let mut awaited = Vec::new();
            for req in rx {
                sent.push(req.command);
                scopes.push(req.scope);
                awaited.push(req.ack.is_some());
                if let Some(ack) = req.ack {
                    ack.resolve(resolved);
                }
            }
            (sent, scopes, awaited)
        });
        let roster = Roster::default();
        for service in ["db", "bosse.0", "bosse.1"] {
            roster.insert(service.into());
        }
        let captured = RecordingSink::shared();
        let c = ctx()
            .with_control(ControlHandle::new(tx, roster))
            .with_narration(Some(CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn LogSink>,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
                level: narrate::NarrationLevel::Every,
            }));
        let outcome = p.interp().lifecycle(action, name, wait, TIMEOUT, &c);
        drop(c);
        let (sent, scopes, awaited) = drainer.join().unwrap();
        Dispatched {
            outcome,
            sent,
            scopes,
            awaited,
            lines: captured.trimmed(),
        }
    }

    /// [`dispatched_resolving`] for a family operand, every awaited request resolving
    /// `Completed` — the supervisor's happy path.
    fn dispatched(action: LifecycleAction, name: &str) -> Dispatched {
        dispatched_resolving(action, name, true, LifecycleOutcome::Completed)
    }

    /// ADR-0052 §5: each verb maps onto exactly one `ServiceControl`, enqueued onto the
    /// channel `dispatch_control` drains. `ServiceControl` is not `PartialEq`, so the
    /// assertion is on the variant + name, as `control.rs`'s own tests do.
    #[test]
    fn each_lifecycle_verb_enqueues_its_control() {
        let d = dispatched(LifecycleAction::Stop, "db");
        assert_eq!(d.outcome, Some(LifecycleOutcome::Completed));
        assert!(
            matches!(d.sent.as_slice(), [ServiceControl::Stop(name)] if name == "db"),
            "got {:?}",
            d.sent
        );
        // A start re-arms from the retained spec: no replacement recipe.
        let d = dispatched(LifecycleAction::Start, "db");
        assert!(
            matches!(
                d.sent.as_slice(),
                [ServiceControl::Start { name, recipe: None }] if name == "db"
            ),
            "got {:?}",
            d.sent
        );
        let d = dispatched(LifecycleAction::Restart, "db");
        assert!(
            matches!(d.sent.as_slice(), [ServiceControl::Restart { name }] if name == "db"),
            "got {:?}",
            d.sent
        );
        // A trigger is exactly the `t`-key path — the same `Run` the dashboard sends, so
        // the `m` manual-run accounting is inherited unchanged.
        let d = dispatched(LifecycleAction::Trigger, "db");
        assert!(
            matches!(d.sent.as_slice(), [ServiceControl::Run { name }] if name == "db"),
            "got {:?}",
            d.sent
        );
    }

    /// A name the daemon has no service by never reaches the supervisor, so it reports no
    /// state for a service it does not run: each verb, waiting or not, sends nothing and
    /// narrates the supervisor's own `no-op` verdict.
    #[test]
    fn a_name_the_daemon_has_no_service_by_is_sent_nowhere() {
        use LifecycleAction::{Restart, Start, Stop, Trigger};
        for action in [Start, Stop, Restart, Trigger] {
            for wait in [false, true] {
                let d = dispatched_resolving(action, "ghost", wait, LifecycleOutcome::Completed);
                let label = format!("{} wait={wait}", action.keyword());
                assert!(d.sent.is_empty(), "{label}: sent {:?}", d.sent);
                assert_eq!(d.outcome, Some(LifecycleOutcome::NoOp), "{label}");
                assert_eq!(
                    d.lines,
                    [format!("[svc] [OK] {} ghost (no-op)", action.keyword())],
                    "{label}"
                );
            }
        }
    }

    /// A control leaf narrates exactly one line per outcome, never a `RUN`/`OK` pair (there
    /// is no duration to bracket). A fire-and-forget send says it queued; a waiting send
    /// prints nothing until the supervisor answers, then the §5a verdict it heard; a
    /// detached one says it was not delivered and proceeds; and a quitting daemon's
    /// refusal (ADR-0026, 2026-10-07) narrates `ERR` with the reason, so the caller sees
    /// why nothing started. `afkd_queue` names the lane it moved and the capacity, and
    /// opens one `Lifecycle` node for `afkd trace`.
    #[test]
    fn a_control_leaf_narrates_once_per_outcome() {
        use LifecycleAction::{Restart, Start, Stop};
        use LifecycleOutcome::{Completed, NoOp, Refused, Superseded, Undelivered};
        let rows = [
            (
                Restart,
                false,
                Completed,
                None,
                "[OK] afkd_restart db (queued)",
            ),
            (
                Stop,
                true,
                Completed,
                Some(Completed),
                "[OK] afkd_stop db (completed)",
            ),
            (Stop, true, NoOp, Some(NoOp), "[OK] afkd_stop db (no-op)"),
            (
                Stop,
                true,
                Superseded,
                Some(Superseded),
                "[OK] afkd_stop db (superseded)",
            ),
            (
                Start,
                true,
                Refused,
                Some(Refused),
                "[ERR] afkd_start db (refused: the daemon is shutting down)",
            ),
        ];
        for (action, wait, resolved, outcome, line) in rows {
            let d = dispatched_resolving(action, "db", wait, resolved);
            assert_eq!(
                (d.outcome, d.lines),
                (outcome, vec![format!("[svc] {line}")])
            );
        }

        let p = Parts::new();
        let lines = p.narrated(|interp, c| {
            let outcome = interp.lifecycle(Stop, "db", true, TIMEOUT, c);
            assert_eq!(outcome, Some(Undelivered));
        });
        assert_eq!(lines, ["[svc] [OK] afkd_stop db (not delivered)"]);

        let capacity_node = || {
            (
                NodeKind::Lifecycle,
                "afkd.set_capacity(\"ops.媒体-lane\", 12)".to_owned(),
                "capacity 12".to_owned(),
            )
        };
        assert_eq!(
            p.narrated(|interp, c| interp.set_queue_capacity(
                "ops.媒体-lane",
                12,
                capacity_node(),
                c
            )),
            vec!["[svc] [OK] afkd_queue ops.媒体-lane (capacity 12)"],
        );
        let opened: Vec<(NodeKind, String, String)> = p
            .traced(|interp, c| interp.set_queue_capacity("ops.媒体-lane", 12, capacity_node(), c))
            .into_iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some((node.kind, node.label, node.detail)),
                _ => None,
            })
            .collect();
        assert_eq!(opened, vec![capacity_node()]);
    }

    /// A send to another service waits only when `wait` is `true` (ADR-0052 §4/§8). The
    /// tell is whether the request carries an ack, so the assertion reads it off the request
    /// rather than off the wall clock.
    #[test]
    fn a_send_waits_only_when_wait_is_true() {
        use LifecycleOutcome::Completed;
        for (wait, awaited, outcome) in [(true, true, Some(Completed)), (false, false, None)] {
            let d = dispatched_resolving(LifecycleAction::Stop, "db", wait, Completed);
            assert_eq!(d.awaited, [awaited], "wait {wait:?}");
            assert_eq!(d.outcome, outcome, "wait {wait:?}");
        }
    }

    /// ADR-0047 decision #8: a family operand addresses the whole instance family, so all
    /// four verbs send [`ControlScope::Family`].
    #[test]
    fn a_named_operand_addresses_the_family() {
        for action in [
            LifecycleAction::Start,
            LifecycleAction::Stop,
            LifecycleAction::Restart,
            LifecycleAction::Trigger,
        ] {
            let d = dispatched_resolving(action, "bosse", true, LifecycleOutcome::Completed);
            assert_eq!(
                d.scopes,
                [ControlScope::Family],
                "{} names a base: the family is the operand",
                action.keyword()
            );
        }
        // `targets_self` reads the operand as a base, which includes its copies.
        let c = ctx().with_service("bosse.2");
        assert!(targets_self(&c, "bosse"));
        assert!(targets_self(&c, "bosse.2"));
        assert!(!targets_self(&ctx(), "bosse"), "no service, no self");
        // Every copy of the base is in its family, copy 0 included.
        for me in ["bosse", "bosse.0", "bosse.9"] {
            assert!(targets_self(&ctx().with_service(me), "bosse"), "as {me}");
        }
        // The widening is *lexical*, not "any suffixed name": a copy of another family, a
        // name that merely starts with the operand, and a suffix no mint produces are not.
        for me in ["bossey.1", "bosse_2", "bosse.10", "deploy"] {
            assert!(!targets_self(&ctx().with_service(me), "bosse"), "as {me}");
        }
    }
}
