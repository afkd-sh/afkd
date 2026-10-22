//! The interpreter's leaves the std namespaces run (lang-v2 §14.2-§14.4, §14.8): the
//! `fs` writes, `time.sleep` and the `daemon.*` controls, each as its own trace node
//! with its `[RUN]`/`[OK]`/`[ERR]` narration, its fault the caller's error `message`.

use std::time::Duration;

use afkd_lang::{instance_base, LifecycleAction};

use super::node::{Flow, Node};
use super::Interpreter;
use crate::context::RunContext;
use crate::control::{LifecycleOutcome, ServiceControl, QUIT_REFUSAL};
use crate::narrate;
use crate::signal::Signal;
use crate::trace::NodeKind;

/// Whether the service `name` a lifecycle action addresses — as a family base —
/// includes the service the run is executing under (ADR-0047 decision #8).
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

/// The `Fs` node a filesystem leaf of verb `verb` on `path` opens.
fn fs_node(verb: &str, path: &str) -> Option<Node> {
    Some((NodeKind::Fs, format!("{verb} {path}"), String::new()))
}

impl Interpreter<'_> {
    /// `fs.make_dir` (§14.2): bare a strict `mkdir`, faulting if a parent is missing or
    /// `path` already exists (ADR-0033 §6); `create_parents` is `mkdir -p` (creates
    /// parents, idempotent over an existing dir; an existing **file** at the path still
    /// faults — `create_dir_all` errors on a non-dir). The fault, or `None`.
    pub(super) fn create_dir(
        &self,
        path: &str,
        create_parents: bool,
        ctx: &RunContext,
    ) -> Option<String> {
        let (flow, _) = self.traced(fs_node("create_dir", path), ctx, |ctx| {
            let resolved = ctx.resolve_path(path);
            self.narrate(ctx, "RUN", &format!("create_dir {path}"));
            let start = self.clock.now();
            let outcome = if create_parents {
                self.fs.create_dir_all(&resolved)
            } else {
                self.fs.create_dir(&resolved)
            };
            let dur = self.clock.now().saturating_duration_since(start);
            match outcome {
                Ok(()) => {
                    self.narrate(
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
                    self.narrate(ctx, "ERR", &format!("create_dir {path} ({e})"));
                    Flow::of(Signal::Fault(format!("could not create {path}: {e}"))).timed(dur)
                }
            }
        });
        flow.fault()
    }

    /// `fs.remove_file` (§14.2), a fallible operation (ADR-0033 §6): bare it faults when
    /// the target is absent, is not a file, or removal fails. `force` makes a *missing*
    /// target a no-op (the `rm -f` reading) — absence only; a removal error on an
    /// existing target still faults. The fault, or `None`.
    pub(super) fn delete_file(&self, path: &str, force: bool, ctx: &RunContext) -> Option<String> {
        let (flow, _) = self.traced(fs_node("delete_file", path), ctx, |ctx| {
            let resolved = ctx.resolve_path(path);
            self.narrate(ctx, "RUN", &format!("delete_file {path}"));
            let start = self.clock.now();
            // A directory is never a deletable file.
            if self.fs.is_dir(&resolved) {
                self.narrate(ctx, "ERR", &format!("delete_file {path} (not a file)"));
                return Flow::of(Signal::Fault(format!("not a file: {path}")));
            }
            // Always attempt the delete (so the attempt is recorded), then read
            // the outcome: Ok ⇒ removed; NotFound ⇒ absent (a no-op under
            // `force`, else a fault); any other error ⇒ fault.
            let outcome = self.fs.delete(&resolved);
            let dur = self.clock.now().saturating_duration_since(start);
            match outcome {
                Ok(()) => {
                    self.narrate(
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
                        self.narrate(ctx, "OK", &format!("delete_file {path} (absent)"));
                        Flow::proceed().timed(dur)
                    } else {
                        self.narrate(ctx, "ERR", &format!("delete_file {path} (absent)"));
                        Flow::of(Signal::Fault(format!("file not found: {path}"))).timed(dur)
                    }
                }
                Err(e) => {
                    self.narrate(ctx, "ERR", &format!("delete_file {path} ({e})"));
                    Flow::of(Signal::Fault(format!("could not delete {path}: {e}"))).timed(dur)
                }
            }
        });
        flow.fault()
    }

    /// `fs.remove_dir` (§14.2): bare a strict `rmdir` (ADR-0033 §6), faulting on absent,
    /// non-empty, not-a-dir, or a removal error. `recurse` removes a non-empty tree;
    /// `force` makes a missing target a no-op (absence only). The fault, or `None`.
    pub(super) fn delete_dir(
        &self,
        path: &str,
        recurse: bool,
        force: bool,
        ctx: &RunContext,
    ) -> Option<String> {
        let (flow, _) = self.traced(fs_node("delete_dir", path), ctx, |ctx| {
            let resolved = ctx.resolve_path(path);
            self.narrate(ctx, "RUN", &format!("delete_dir {path}"));
            let start = self.clock.now();
            if !self.fs.exists(&resolved) {
                return if force {
                    self.narrate(ctx, "OK", &format!("delete_dir {path} (absent)"));
                    Flow::proceed()
                } else {
                    self.narrate(ctx, "ERR", &format!("delete_dir {path} (absent)"));
                    Flow::of(Signal::Fault(format!("directory not found: {path}")))
                };
            }
            if !self.fs.is_dir(&resolved) {
                self.narrate(ctx, "ERR", &format!("delete_dir {path} (not a directory)"));
                return Flow::of(Signal::Fault(format!("not a directory: {path}")));
            }
            let outcome = if recurse {
                self.fs.remove_dir_all(&resolved)
            } else {
                self.fs.remove_dir(&resolved)
            };
            let dur = self.clock.now().saturating_duration_since(start);
            match outcome {
                Ok(()) => {
                    self.narrate(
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
                    self.narrate(ctx, "ERR", &format!("delete_dir {path} ({e})"));
                    Flow::of(Signal::Fault(format!("could not delete {path}: {e}"))).timed(dur)
                }
            }
        });
        flow.fault()
    }

    /// `time.sleep(dur)` (§14.8): a bounded, shutdown-interruptible delay (ADR-0009 §7).
    /// It rides the `Clock`/`StopToken` interruptible-wait seam — the SAME wait the
    /// interval trigger uses — never `std::thread::sleep`: a stop wakes the waiter
    /// instantly, so a sleep never blocks graceful drain. `FakeClock` drives it in tests,
    /// so a sleep test does not actually sleep.
    ///
    /// Either outcome proceeds: a completed wait obviously does, and a stop-interrupted
    /// wait does too — shutdown is not a run failure, so the sleep simply stops early and
    /// lets the code wind down (the forced-kill path handles "too slow").
    pub(super) fn sleep_for(&self, dur: Duration, ctx: &RunContext) {
        let label = format!("sleep {}", narrate::format_duration(dur));
        let node = Some((NodeKind::Sleep, label.clone(), String::new()));
        self.traced(node, ctx, |ctx| {
            self.narrate(ctx, "RUN", &label);
            let start = self.clock.now();
            let _ = self.clock.wait(dur, &ctx.stop);
            let measured = self.clock.now().saturating_duration_since(start);
            self.narrate(
                ctx,
                "OK",
                &format!("{label} ({})", narrate::format_duration(measured)),
            );
            Flow::proceed().timed(measured)
        });
    }

    /// `daemon.quit()` (§14.3): raise daemon-wide quit intent and return immediately
    /// (ADR-0049 §4). It must NOT drain-and-exit inline: its own service is a member of
    /// the drain set, so blocking on the drain would wait for itself — a self-deadlock.
    /// It only breadcrumbs; the drive loop folds the observer event onto the same
    /// interrupt/StopToken path `q` uses. The daemon drains and exits 0; the process
    /// manager (`Restart=always`) relaunches it into the freshly-installed binary.
    pub(super) fn quit(&self, ctx: &RunContext) {
        ctx.report.quit_requested();
    }

    /// `daemon.reload()` (§14.3): raise reload intent onto the existing coalescing
    /// channel (the one SIGHUP / the wire `reload` feed) and return immediately. It must
    /// NOT reconcile inline: code reloading the config that defines its own running
    /// service would swap the world mid-run — a reentrancy hazard. It only breadcrumbs;
    /// the main loop applies the reload between runs (ADR-0028), so the in-flight run
    /// finishes against its original config and the new one lands on the next run.
    /// A quitting daemon queues nothing and says why (ADR-0026's 2026-10-07
    /// amendment): the restart reads the config anyway, and the code that asked is the
    /// caller who must see it. The fault, or `None`.
    pub(super) fn reload(&self, ctx: &RunContext) -> Option<String> {
        match ctx.report.reload_requested() {
            Ok(()) => None,
            Err(reason) => {
                self.narrate(ctx, "ERR", &format!("afkd_reload (refused: {reason})"));
                Some(format!("daemon.reload: {reason}"))
            }
        }
    }

    /// `daemon.set_capacity` (§14.4, ADR-0052 §11): ask the front-end to retune the lane
    /// `queue` to `capacity`, which it does **inline** — unlike quit and reload, this
    /// one applies and returns. Neither of their hazards is present: setting a capacity
    /// takes the slot's own state lock for a `usize` write and a `notify_all`, and this
    /// code holds a queue *guard*, not that lock, so a service on `build` narrowing
    /// `build` cannot deadlock against itself, and the guard it holds is untouched by the
    /// narrowing (a narrowed lane runs its in-flight runs to their own end and simply
    /// stops granting).
    ///
    /// Its node shares the lifecycle kind, as an afkd control verb, and shows the lane it
    /// moved plus the capacity it asked for, which is the whole of what it did.
    pub(super) fn set_queue_capacity(&self, queue: &str, capacity: usize, ctx: &RunContext) {
        let node = Some((
            NodeKind::Lifecycle,
            format!("afkd_queue {queue}"),
            format!("capacity {capacity}"),
        ));
        self.traced(node, ctx, |ctx| {
            // One `OK` line, not a `RUN`/`OK` pair: there is no duration to bracket —
            // there is no wait and nothing to time out.
            self.narrate(
                ctx,
                "OK",
                &format!("afkd_queue {queue} (capacity {capacity})"),
            );
            ctx.report.queue_capacity_requested(queue, capacity);
            Flow::proceed()
        });
    }

    /// Sends the lifecycle `action` on the service `name` — every live copy of it — and
    /// waits for it per `wait`, bounded by `timeout` (ADR-0052 §4/§5a):
    /// `None` when it was queued without waiting, else how the wait ended.
    pub(super) fn lifecycle(
        &self,
        action: LifecycleAction,
        name: String,
        wait: Option<bool>,
        timeout: Option<Duration>,
        ctx: &RunContext,
    ) -> Option<LifecycleOutcome> {
        // ADR-0052 §5/§5a: enqueue the verb's `ServiceControl` onto the channel
        // the supervisor's select loop drains. `wait false` returns at once;
        // `wait true` blocks on the completion handle the supervisor resolves from
        // the beats it already runs.
        //
        // The supervisor is free to dispatch a queued `Stop`/`Restart` of a family the
        // run belongs to *while* this run is still in flight — the select loop and the
        // service thread are concurrent. It is safe anyway because `dispatch_control`
        // only flips the service's `StopToken` and off-loads the join to a joiner
        // thread, and that token is read at the trigger's drive-loop boundary, so the
        // in-flight run always finishes through `cleanup`. Nothing re-enters this code.
        let keyword = action.keyword();
        // The default turns on the **target**, not the verb (§4): another service
        // waits, and an action naming its own service does not.
        //
        // The test is the **family**, not the name (ADR-0047 decision #8): running
        // as `bosse.2`, a stop of `bosse` fans out over a family that contains
        // `bosse.2`, so a default `wait true` would park this thread on its own
        // join, which could only ever report `Interrupted`.
        let targets_self = targets_self(ctx, &name);
        let command = control_of(action, name.clone());
        if !wait.unwrap_or(!targets_self) {
            // One `OK` line, not a `RUN`/`OK` pair: the action has no duration to
            // bracket — it hands the command off and returns.
            self.narrate(ctx, "OK", &format!("{keyword} {name} (queued)"));
            ctx.control.send_family(command);
            return None;
        }
        // A waiting action narrates once, when it resolves — there is nothing to
        // report until then. A detached handle has no supervisor to answer, so the
        // command is `Undelivered` and the action proceeds (`ControlHandle`'s
        // "inert, never fatal" contract).
        let outcome = match ctx.control.send_family_awaiting(command, &ctx.stop) {
            Some(waiter) => waiter.wait(self.clock, &ctx.stop, timeout),
            None => LifecycleOutcome::Undelivered,
        };
        let verdict = match outcome {
            LifecycleOutcome::Completed => "completed",
            LifecycleOutcome::NoOp => "no-op",
            LifecycleOutcome::Superseded => "superseded",
            LifecycleOutcome::Interrupted => "stopping",
            LifecycleOutcome::Undelivered => "not delivered",
            // The one outcome that fails the action. Every other outcome proceeds:
            // shutdown is not a run failure, a control reaching no supervisor is
            // inert, and a supersede is another actor's decision.
            LifecycleOutcome::TimedOut => {
                // Only a bounded wait can time out, so `timeout` is `Some` here.
                let bound = timeout.map_or_else(String::new, narrate::format_duration);
                self.narrate(
                    ctx,
                    "ERR",
                    &format!("{keyword} {name} (timed out after {bound})"),
                );
                return Some(outcome);
            }
            // The other outcome that fails the action: a quitting daemon refused it.
            LifecycleOutcome::Refused => {
                self.narrate(
                    ctx,
                    "ERR",
                    &format!("{keyword} {name} (refused: {QUIT_REFUSAL})"),
                );
                return Some(outcome);
            }
        };
        self.narrate(ctx, "OK", &format!("{keyword} {name} ({verdict})"));
        Some(outcome)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::control::{control_channel, ControlHandle, ControlScope};
    use crate::eval::fixture::{ctx, Parts};
    use crate::log::{CapturedOutput, LogSink};
    use crate::testutil::RecordingSink;
    use crate::trace::TraceEvent;

    // ---- the per-service lifecycle verbs (ADR-0052 §5/§5a/§6) ---------------

    /// What one lifecycle send did: how its wait ended, the commands the supervisor
    /// would have received, how each was addressed, and the narration it emitted.
    struct Dispatched {
        outcome: Option<LifecycleOutcome>,
        sent: Vec<ServiceControl>,
        /// One per `sent` entry — how it was addressed: a lifecycle operand is a family
        /// base, which addresses every live copy (ADR-0047 decision #8).
        scopes: Vec<ControlScope>,
        /// One per `sent` entry: whether the request carried an ack, i.e. whether the
        /// send waited. The tell for the `wait` default, read off the request rather than
        /// off the wall clock.
        awaited: Vec<bool>,
        lines: Vec<String>,
    }

    /// Send `action` on `name` (as a family, waiting per `wait`) from a run
    /// of `service` against an attached handle, **draining** the control channel on a
    /// helper thread that resolves every ack with `resolved`.
    ///
    /// Draining is what lets a waiting send finish at all: its request's `AckSender`
    /// would otherwise sit in the mpsc buffer, neither resolved nor dropped, and the send
    /// would park forever. The ctx is dropped before the join so its `ControlSender`
    /// closes the channel and the drainer exits.
    fn dispatched_resolving(
        action: LifecycleAction,
        name: &str,
        wait: Option<bool>,
        service: Option<&str>,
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
        let captured = RecordingSink::shared();
        let mut c = ctx()
            .with_control(ControlHandle::new(tx))
            .with_narration(Some(CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn LogSink>,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            }));
        if let Some(service) = service {
            c = c.with_service(service);
        }
        let outcome = p
            .interp()
            .lifecycle(action, name.to_string(), wait, None, &c);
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

    /// [`dispatched_resolving`] for a family operand from a run of `me`, every awaited
    /// request resolving `Completed` — the supervisor's happy path.
    fn dispatched(action: LifecycleAction, name: &str) -> Dispatched {
        dispatched_resolving(action, name, None, Some("me"), LifecycleOutcome::Completed)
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
                Some(false),
                Completed,
                None,
                "[OK] afkd_restart db (queued)",
            ),
            (
                Stop,
                None,
                Completed,
                Some(Completed),
                "[OK] afkd_stop db (completed)",
            ),
            (Stop, None, NoOp, Some(NoOp), "[OK] afkd_stop db (no-op)"),
            (
                Stop,
                None,
                Superseded,
                Some(Superseded),
                "[OK] afkd_stop db (superseded)",
            ),
            (
                Start,
                None,
                Refused,
                Some(Refused),
                "[ERR] afkd_start db (refused: the daemon is shutting down)",
            ),
        ];
        for (action, wait, resolved, outcome, line) in rows {
            let d = dispatched_resolving(action, "db", wait, Some("me"), resolved);
            assert_eq!(
                (d.outcome, d.lines),
                (outcome, vec![format!("[svc] {line}")])
            );
        }

        let p = Parts::new();
        let lines = p.narrated(|interp, c| {
            let outcome = interp.lifecycle(Stop, "db".into(), None, None, c);
            assert_eq!(outcome, Some(Undelivered));
        });
        assert_eq!(lines, ["[svc] [OK] afkd_stop db (not delivered)"]);

        assert_eq!(
            p.narrated(|interp, c| interp.set_queue_capacity("ops.媒体-lane", 12, c)),
            vec!["[svc] [OK] afkd_queue ops.媒体-lane (capacity 12)"],
        );
        let opened: Vec<(NodeKind, String, String)> = p
            .traced(|interp, c| interp.set_queue_capacity("ops.媒体-lane", 12, c))
            .into_iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some((node.kind, node.label, node.detail)),
                _ => None,
            })
            .collect();
        assert_eq!(
            opened,
            vec![(
                NodeKind::Lifecycle,
                "afkd_queue ops.媒体-lane".to_string(),
                "capacity 12".to_string(),
            )],
        );
    }

    /// Another service waits by default; the executing service named by its own name
    /// does not (ADR-0052 §4/§8). The tell is whether the request carries an ack, so the
    /// assertion reads it off the request rather than off the wall clock.
    #[test]
    fn the_wait_default_turns_on_whether_the_target_is_the_executing_service() {
        let awaited = |name: &str| {
            let d = dispatched_resolving(
                LifecycleAction::Stop,
                name,
                None,
                Some("me"),
                LifecycleOutcome::Completed,
            );
            d.awaited
        };
        assert_eq!(
            awaited("db"),
            [true],
            "another service: the default is to wait"
        );
        assert_eq!(
            awaited("me"),
            [false],
            "the service's own name: the default is fire-and-forget"
        );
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
            let d = dispatched_resolving(
                action,
                "bosse",
                None,
                Some("deploy"),
                LifecycleOutcome::Completed,
            );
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
    }

    /// The anti-deadlock half of decision #8: running **as a copy**, a stop of its base
    /// fans out over a family that contains this very copy — so a defaulted wait would
    /// park the send's own thread on its own join. The default drops to false for every
    /// member, copy 0 included, and the send still addresses the whole family.
    #[test]
    fn a_copy_naming_its_own_base_does_not_wait_on_its_own_join() {
        let stop_bosse = |me: &str| {
            dispatched_resolving(
                LifecycleAction::Stop,
                "bosse",
                None,
                Some(me),
                LifecycleOutcome::Completed,
            )
        };
        for me in ["bosse", "bosse.0", "bosse.2", "bosse.9"] {
            let d = stop_bosse(me);
            assert_eq!(d.scopes, [ControlScope::Family], "as {me}");
            assert_eq!(
                d.awaited,
                [false],
                "as {me}: a wait here could only ever observe this copy's own join"
            );
            assert_eq!(
                d.lines,
                ["[svc] [OK] afkd_stop bosse (queued)"],
                "as {me}: the narration names the operand, which is the family"
            );
        }
        // The widening is *lexical*, not "any suffixed name": a copy of another family, a
        // name that merely starts with the operand, and a suffix no mint produces all
        // still wait.
        for me in ["bossey.1", "bosse_2", "bosse.10", "deploy"] {
            assert_eq!(
                stop_bosse(me).awaited,
                [true],
                "as {me}: another service's family, so the default is to wait"
            );
        }
    }
}
