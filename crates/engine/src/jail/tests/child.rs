//! Tests of the jail's end of the channel: each proxy over a [`JailClient`] is paired with a
//! real [`JailServer`](crate::jail::server::JailServer) over a memory link, and a call through
//! it reaches the handle of the daemon and comes back with that handle's reply.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use afkd_lang::{LifecycleAction, Value};

use super::{done_with, ended, frame_in, slot_start, CallSeen, Rig, LANE, OTHER, SERVED, WITHIN};
use crate::action::{PluginActions, PluginCalls};
use crate::context::{RunContext, RunToken};
use crate::control::{ControlHandle, ControlPort, LifecycleOutcome};
use crate::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use crate::eval::{ChildParts, JailChannel, Val};
use crate::inbox::{Inbox, InboxPort};
use crate::jail::client::{JailClient, StopMirror, LOST};
use crate::jail::leaf::RemoteLeaves;
use crate::jail::link::{decode, encode, JailLink, MemoryLink};
use crate::jail::proxy::{
    channel_mask, ChannelActions, ChannelControl, ChannelInbox, ChannelLanes, ChannelLeaves,
    ChannelLog, ChannelPluginCalls, ChannelReporter, ChannelSkills, ChannelTrace, ChannelWorker,
    RemotePlace,
};
use crate::jail::wire::{Ask, Down, Program, Reply, StopKind, Up};
use crate::log::{CapturedOutput, LogSink, LogStream};
use crate::logclock::EpochLogClock;
use crate::queue::{HeldPlace, LaneHost, Place};
use crate::report::{ReportHandle, Reporter};
use crate::signal::Signal;
use crate::skills::{LocalSkills, SkillPrep, SkillStager};
use crate::sync::{lock, StopToken};
use crate::testutil::{FakeClock, MockFs, Recorded, RecordingSink};
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceNode};
use crate::worker::{RunOutcome, Worker, WorkerError, WorkerTask};

/// The id the jail's trace handle gives its first node, which no id of the daemon's reaches in
/// these tests, so a node that is mapped to one of the daemon's shows.
const FIRST_JAIL_ID: u64 = 100;

/// The plugin kind whose tasks run in the daemon.
const DAEMON_KIND: &str = "@acme/echoer.echoer";

// ---- doubles and helpers --------------------------------------------------------------

/// A [`DaemonDialer`] that records each call it dials, and answers `Ok(Some(7))`.
#[derive(Default)]
struct RecordingDialer {
    calls: Mutex<Vec<String>>,
}

impl DaemonDialer for RecordingDialer {
    fn call(
        &self,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        _stop: &StopToken,
    ) -> DaemonReply {
        let at = match target {
            DaemonTarget::Local => "local".to_owned(),
            DaemonTarget::Remote { addr, password } => format!(
                "{addr} {}",
                if password.is_some() {
                    "with a password"
                } else {
                    "with none"
                }
            ),
        };
        lock(&self.calls).push(format!("{at}: {}", request.call_name()));
        Ok(Some(7))
    }

    fn quit_local(&self) -> Result<(), String> {
        Ok(())
    }

    fn reload_local(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The worker the jail runs the kinds that stay in the jail on: it records the agent of each task
/// and names [`DAEMON_KIND`] as the kind that runs in the daemon.
#[derive(Default)]
struct LocalWorker {
    seen: Mutex<Vec<String>>,
}

impl Worker for LocalWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        lock(&self.seen).push(task.agent_name.clone());
        Ok(RunOutcome::Unfinished)
    }

    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([(
            format!("{worker_kind}-Feld"),
            Value::Str("leer — 空".to_owned()),
        )])
    }

    fn runs_in_daemon(&self, worker_kind: &str) -> bool {
        worker_kind == DAEMON_KIND
    }
}

/// Closes the jail's end of a link when dropped, so a body that panics ends the serve instead of
/// leaving the test to wait for a jail that is gone.
struct CloseOnDrop(Arc<dyn JailLink>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Rig {
    /// Serves `start` to a jail whose client is connected over the jail's end of a memory link,
    /// the mirror of its stop `mirror`, and runs `body` on it; then sends the done of a jail that
    /// ended on `unit`, and checks that the serve took it. Gives what `body` gave.
    fn run_child_mirrored<R>(
        &self,
        lanes: bool,
        start: &super::Start,
        mirror: StopMirror,
        body: impl FnOnce(&Arc<JailClient>) -> R,
    ) -> R {
        let (daemon_end, jail_end) = MemoryLink::pair();
        let jail_end: Arc<dyn JailLink> = Arc::new(jail_end);
        let server = self.server(lanes);
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| server.serve(&daemon_end, start, &self.ctx));
            let closing = CloseOnDrop(Arc::clone(&jail_end));
            let (client, _) =
                JailClient::connect(jail_end, mirror).expect("the daemon sent the start");
            let result = body(&client);
            client
                .done(done_with(Val::Unit))
                .expect("the daemon end is open");
            serving
                .join()
                .expect("the serve did not panic")
                .expect("the serve took the done");
            drop(closing);
            result
        })
    }

    /// [`run_child_mirrored`](Self::run_child_mirrored) with a mirror only the daemon flips.
    fn run_child<R>(
        &self,
        lanes: bool,
        start: &super::Start,
        body: impl FnOnce(&Arc<JailClient>) -> R,
    ) -> R {
        self.run_child_mirrored(lanes, start, StopMirror::new(), body)
    }
}

/// Waits until `ready` holds, failing the test with `what` after [`WITHIN`].
fn eventually(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WITHIN;
    while !ready() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A trace handle over `client` whose ids start at [`FIRST_JAIL_ID`].
fn jail_trace(client: &Arc<JailClient>) -> TraceHandle {
    let trace = TraceHandle::new(
        Arc::new(ChannelTrace::new(Arc::clone(client))),
        "svc",
        Arc::new(EpochLogClock),
    );
    trace.id_source().store(FIRST_JAIL_ID, Ordering::Relaxed);
    trace
}

/// The context of a jail whose own node is the scope's, 0.
fn jail_ctx(rig: &Rig) -> RunContext {
    RunContext {
        trace_node: Some(0),
        ..rig.ctx.clone()
    }
}

/// A client over the jail's end of a link whose daemon end, which is given too, has sent the
/// start of a scope of `rig` and nothing more.
fn connected(rig: &Rig) -> (MemoryLink, Arc<JailClient>) {
    let (daemon_end, jail_end) = MemoryLink::pair();
    daemon_end
        .send(&encode(&Down::Start(Box::new(slot_start(&rig.ctx)))))
        .expect("the jail end is open");
    let (client, _) = JailClient::connect(Arc::new(jail_end), StopMirror::new())
        .expect("the daemon sent the start");
    (daemon_end, client)
}

/// A client whose link is lost: its daemon end is gone, and the mirror of its stop is cancelled.
fn lost(rig: &Rig) -> Arc<JailClient> {
    let (daemon_end, client) = connected(rig);
    drop(daemon_end);
    eventually("the mirror is cancelled", || client.stop().is_cancelled());
    client
}

/// The arguments of the actions the tests call, one named and one not.
fn args() -> Vec<(Option<String>, Value)> {
    vec![
        (None, Value::Str("ü".to_owned())),
        (Some("名前".to_owned()), Value::Int(3)),
    ]
}

// ---- the client -----------------------------------------------------------------------

#[test]
fn concurrent_asks_from_several_threads_each_get_their_own_reply() {
    let rig = Rig::new(Some(40));
    let counts = rig.run_child(false, &slot_start(&rig.ctx), |client| {
        std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|n| {
                    scope.spawn(move || {
                        let install = if n % 2 == 0 { SERVED } else { OTHER };
                        let mut counts = Vec::new();
                        for _ in 0..25 {
                            let serves = Ask::TriggerServes {
                                install: install.to_owned(),
                            };
                            let reply = client.ask(serves).expect("a reply");
                            assert!(
                                matches!(reply, Reply::Flag(flag) if flag == (n % 2 == 0)),
                                "thread {n} asked of {install} and was answered {reply:?}"
                            );
                            match client.ask(Ask::NextSession).expect("a reply") {
                                Reply::Count(count) => counts.push(count),
                                other => panic!("a count was wanted, not {other:?}"),
                            }
                        }
                        counts
                    })
                })
                .collect();
            threads
                .into_iter()
                .flat_map(|thread| thread.join().expect("the asking thread did not panic"))
                .collect::<Vec<_>>()
        })
    });
    let distinct: BTreeSet<usize> = counts.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        200,
        "each ask got the reply of its own: {counts:?}"
    );
}

#[test]
fn a_stop_the_daemon_tells_of_flips_the_mirror_at_its_level() {
    let rig = Rig::new(Some(40));
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        assert!(!client.stop().is_stopped(), "nothing has stopped yet");
        rig.ctx.stop.wind_down();
        eventually("the mirror winds down", || client.stop().is_stopped());
        assert!(!client.stop().is_cancelled(), "a wind-down is no abandon");
        rig.ctx.stop.stop();
        eventually("the mirror is cancelled", || client.stop().is_cancelled());
    });
}

#[test]
fn a_mirror_born_of_a_stop_flips_when_that_stop_does() {
    let rig = Rig::new(Some(40));
    let parent = StopToken::new();
    rig.run_child_mirrored(
        false,
        &slot_start(&rig.ctx),
        StopMirror::child_of(&parent),
        |client| {
            parent.wind_down();
            assert!(
                client.stop().is_stopped(),
                "the wind-down reached the mirror"
            );
            assert!(!client.stop().is_cancelled(), "and no further");
            parent.stop();
            assert!(client.stop().is_cancelled(), "the cancel reached it too");
        },
    );
}

#[test]
fn a_stop_the_daemon_tells_of_leaves_the_stop_the_mirror_was_born_of_alone() {
    let rig = Rig::new(Some(40));
    let parent = StopToken::new();
    rig.run_child_mirrored(
        false,
        &slot_start(&rig.ctx),
        StopMirror::child_of(&parent),
        |client| {
            rig.ctx.stop.stop();
            eventually("the mirror is cancelled", || client.stop().is_cancelled());
            assert!(!parent.is_stopped(), "a stop never propagates up");
        },
    );
}

#[test]
fn a_daemon_that_goes_away_fails_a_pending_ask_and_a_later_one_and_cancels_the_mirror() {
    let rig = Rig::new(Some(40));
    let (daemon_end, client) = connected(&rig);
    std::thread::scope(|scope| {
        let asking = scope.spawn(|| client.ask(Ask::Machine));
        let frame = daemon_end.recv().expect("the ask reaches the daemon");
        let up: Up = decode(&frame.bytes).expect("a frame of the set");
        assert!(
            matches!(
                up,
                Up::Ask {
                    id: 1,
                    ask: Ask::Machine
                }
            ),
            "{up:?}"
        );
        drop(daemon_end);
        let pending = asking.join().expect("the asking thread did not panic");
        assert_eq!(pending.unwrap_err(), LOST, "the pending ask fails");
    });
    assert_eq!(
        client.ask(Ask::IsStopping).unwrap_err(),
        LOST,
        "a later ask fails at once"
    );
    eventually("the mirror is cancelled", || client.stop().is_cancelled());
    assert!(
        client.done(done_with(Val::Unit)).is_err(),
        "a done cannot be sent"
    );
}

#[test]
fn a_frame_outside_the_set_fails_a_pending_ask_and_cancels_the_mirror() {
    let rig = Rig::new(Some(40));
    let (daemon_end, client) = connected(&rig);
    std::thread::scope(|scope| {
        let asking = scope.spawn(|| client.ask(Ask::Machine));
        daemon_end.recv().expect("the ask reaches the daemon");
        daemon_end
            .send(b"not a frame")
            .expect("the jail end is open");
        let pending = asking.join().expect("the asking thread did not panic");
        assert_eq!(pending.unwrap_err(), LOST, "the pending ask fails");
    });
    eventually("the mirror is cancelled", || client.stop().is_cancelled());
    assert_eq!(client.ask(Ask::Machine).unwrap_err(), LOST);
}

#[test]
fn a_reply_no_one_waits_for_is_dropped_and_the_jail_carries_on() {
    let rig = Rig::new(Some(40));
    let (daemon_end, client) = connected(&rig);
    let stray = Down::Reply {
        id: 99,
        reply: Reply::Ack,
    };
    daemon_end
        .send(&encode(&stray))
        .expect("the jail end is open");
    std::thread::scope(|scope| {
        let asking = scope.spawn(|| client.ask(Ask::Machine));
        daemon_end.recv().expect("the ask reaches the daemon");
        let answer = Down::Reply {
            id: 1,
            reply: Reply::Text(Some("orion".to_owned())),
        };
        daemon_end
            .send(&encode(&answer))
            .expect("the jail end is open");
        let reply = asking.join().expect("the asking thread did not panic");
        assert!(
            matches!(reply, Ok(Reply::Text(Some(ref machine))) if machine == "orion"),
            "{reply:?}"
        );
    });
    assert!(!client.stop().is_cancelled(), "the link is still up");
}

#[test]
fn a_jail_is_not_connected_by_a_first_frame_that_is_no_start() {
    for frame in [
        Some(encode(&Down::Stop(StopKind::WindDown))),
        Some(b"not a frame".to_vec()),
        None,
    ] {
        let (daemon_end, jail_end) = MemoryLink::pair();
        match &frame {
            Some(frame) => daemon_end.send(frame).expect("the jail end is open"),
            None => daemon_end.close(),
        }
        let refused = JailClient::connect(Arc::new(jail_end), StopMirror::new());
        assert!(refused.is_err(), "{frame:?} connected a jail");
    }
}

// ---- trace ----------------------------------------------------------------------------

/// A jail's trace through [`ChannelTrace`] reaches the daemon's trace with each jail id under a
/// distinct id of the daemon's, and each parent mapped, for a scope whose own node is `own`.
fn trace_ids_are_mapped(own: Option<u64>) {
    let rig = Rig::new(own);
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let trace = jail_trace(client);
        let first = trace.opened(
            Some(0),
            NodeKind::Cmd,
            "echo ünï 日本".to_owned(),
            String::new(),
        );
        // A branch opens a node from a clone of the handle on another thread.
        let second = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    trace.clone().opened(
                        Some(first),
                        NodeKind::Agent,
                        "写手".to_owned(),
                        "Größe — prüfen".to_owned(),
                    )
                })
                .join()
                .expect("the branch did not panic")
        });
        // A worker mints its own id from the handle's sequence and emits the node itself.
        let minted = trace.id_source().fetch_add(1, Ordering::Relaxed);
        assert_eq!(
            [first, second, minted],
            [FIRST_JAIL_ID, FIRST_JAIL_ID + 1, FIRST_JAIL_ID + 2],
            "one sequence numbers the handle's nodes and the worker's"
        );
        trace.emit(TraceEvent::Opened {
            node: TraceNode {
                id: minted,
                parent: Some(second),
                kind: NodeKind::Tool,
                label: "Read".to_owned(),
                detail: "src/ü.rs".to_owned(),
            },
            at: trace.clock().now_local(),
        });
        trace.relabeled(first, "echo (2)".to_owned());
        trace.said(Some(second), "héllo".to_owned());
        trace.failed(Some(first), "kaputt".to_owned());
        trace.failed(Some(0), "on the scope".to_owned());
        trace.failed(None, "on the run".to_owned());
        trace.closed(
            minted,
            NodeStatus::Ok,
            7,
            Some(OutSize::Lines(2)),
            None,
            None,
            None,
        );
        trace.closed(
            second,
            NodeStatus::Killed,
            12,
            None,
            Some(0.25),
            Some(2),
            Some(900),
        );
        trace.closed(first, NodeStatus::Ok, 30, None, None, None, None);
    });
    assert_eq!(
        rig.trace.lines(),
        [
            format!("opened 1 {own:?} Cmd echo ünï 日本 | "),
            "opened 2 Some(1) Agent 写手 | Größe — prüfen".to_owned(),
            "opened 3 Some(2) Tool Read | src/ü.rs".to_owned(),
            "relabeled 1 echo (2)".to_owned(),
            "said Some(2) héllo".to_owned(),
            "failed Some(1) kaputt".to_owned(),
            format!("failed {own:?} on the scope"),
            "failed None on the run".to_owned(),
            "closed 3 Ok 7 Some(Lines(2)) None None None".to_owned(),
            "closed 2 Killed 12 None Some(0.25) Some(2) Some(900)".to_owned(),
            "closed 1 Ok 30 None None None None".to_owned(),
        ],
        "the trace of a scope whose own node is {own:?}"
    );
}

#[test]
fn a_jail_trace_reaches_a_scope_with_a_trace_node_under_ids_of_the_daemons() {
    trace_ids_are_mapped(Some(40));
}

#[test]
fn a_jail_trace_reaches_a_scope_with_no_trace_node_under_ids_of_the_daemons() {
    trace_ids_are_mapped(None);
}

// ---- reporter -------------------------------------------------------------------------

#[test]
fn a_reporters_events_and_asks_reach_the_daemons_reporter_and_a_remote_call_only_the_dialer() {
    let rig = Rig::new(Some(40));
    let dialer = Arc::new(RecordingDialer::default());
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let reporter = ReportHandle::new(
            Arc::new(ChannelReporter::new(
                Arc::clone(client),
                Arc::clone(&dialer) as Arc<dyn DaemonDialer>,
            )),
            "jail",
        );
        let stop = StopToken::new();
        reporter.service_armed();
        reporter.run_started();
        reporter.step_entered("▶ 写手");
        reporter.agent_finished(Some(2), None, Some(0.5));
        reporter.service_error("kaputt");
        reporter.run_queue_waiting(LANE);
        reporter.run_queue_entered();
        reporter.run_ok(Duration::from_secs(1));
        assert_eq!(reporter.machine().as_deref(), Some("orion"));
        assert_eq!(reporter.read_line("Name? ", &stop).as_deref(), Some("Zoë"));
        assert_eq!(reporter.quit_requested(), Ok(()));
        assert_eq!(
            reporter.reload_requested(),
            Err("the daemon is shutting down".to_owned())
        );
        reporter.queue_capacity_requested(LANE, 3);
        assert!(
            rig.reporter
                .events()
                .contains(&format!("capacity:svc:{LANE}:3")),
            "the capacity was recorded before the call returned: {:?}",
            rig.reporter.events()
        );
        let quit = DaemonRequest::Quit;
        let remote = DaemonTarget::Remote {
            addr: "orion:8788",
            password: Some("pw-é"),
        };
        assert_eq!(reporter.daemon_call(remote, &quit, &stop), Ok(Some(7)));
        assert_eq!(
            rig.reporter.events().last().map(String::as_str),
            Some("capacity:svc:ops/重い:3"),
            "a remote call never reached the daemon's reporter"
        );
        assert_eq!(
            reporter.daemon_call(DaemonTarget::Local, &quit, &stop),
            Ok(Some(3))
        );
    });
    assert_eq!(
        rig.reporter.events(),
        [
            "step:svc:▶ 写手",
            "agent:svc:Some(2):None:Some(0.5)",
            "error:svc:kaputt",
            "queued:svc:ops/重い",
            "entered:svc",
            "read:svc:Name? ",
            "quit:svc",
            "reload:svc",
            "capacity:svc:ops/重い:3",
            "daemon:svc:afkd.quit",
        ]
    );
    assert_eq!(
        *lock(&dialer.calls),
        ["orion:8788 with a password: afkd.quit"],
        "only the remote call was dialled"
    );
}

// ---- log ------------------------------------------------------------------------------

#[test]
fn log_and_capture_lines_arrive_with_their_jail_nodes_mapped_and_a_tried_write_comes_back_ok() {
    let rig = Rig::new(Some(40));
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let node =
            jail_trace(client).opened(Some(0), NodeKind::Cmd, "echo".to_owned(), String::new());
        let log = ChannelLog::log(Arc::clone(client));
        let capture = ChannelLog::capture(Arc::clone(client));
        log.write_line_tagged(LogStream::Stdout, "[svc] eins\n".as_bytes(), Some(node));
        log.write_line_tagged(LogStream::Stderr, &[b'[', 0xff, b']', b'\n'], Some(0));
        log.write_line(LogStream::Stdout, b"[svc] none\n");
        capture.write_line_tagged(LogStream::Stderr, &[0xff, b'\n'], Some(node));
        capture.write_line(LogStream::Stdout, "日本\n".as_bytes());
        let tried = log.try_write_line_tagged(LogStream::Stdout, b"hi\n", Some(node));
        assert!(tried.is_ok(), "{tried:?}");
        let tried = capture.try_write_line_tagged(LogStream::Stdout, b"ho\n", None);
        assert!(tried.is_ok(), "{tried:?}");
    });
    let record = |stream, line: &[u8], node| Recorded {
        stream,
        line: line.to_vec(),
        node,
    };
    assert_eq!(
        rig.log.records(),
        [
            record(LogStream::Stdout, "[svc] eins\n".as_bytes(), Some(1)),
            record(LogStream::Stderr, &[b'[', 0xff, b']', b'\n'], Some(40)),
            record(LogStream::Stdout, b"[svc] none\n", None),
            record(LogStream::Stdout, b"hi\n", Some(1)),
        ]
    );
    assert_eq!(
        rig.capture.records(),
        [
            record(LogStream::Stderr, &[0xff, b'\n'], Some(1)),
            record(LogStream::Stdout, "日本\n".as_bytes(), None),
            record(LogStream::Stdout, b"ho\n", None),
        ]
    );
}

// ---- plugin actions and calls ---------------------------------------------------------

#[test]
fn trigger_actions_reach_the_triggers_plugin_and_an_unserved_install_is_refused() {
    let rig = Rig::new(Some(40));
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let actions = ChannelActions::new(Arc::clone(client));
        assert!(actions.serves(SERVED));
        assert!(!actions.serves(OTHER));
        let end = actions.call(SERVED, "move", args()).expect("an end");
        assert_eq!(end, ended(), "the end comes back with its secret");
        let scope = actions.enter(SERVED, "lock", args()).expect("a scope");
        scope.exit().expect("the scope exits");
        assert_eq!(
            actions.call(OTHER, "move", args()).unwrap_err(),
            "@acme/other.move: no plugin trigger serves this context"
        );
        assert_eq!(
            actions.enter(OTHER, "lock", args()).err().as_deref(),
            Some("@acme/other.lock: no plugin trigger serves this context")
        );
    });
    let shown = format!("{:?}", args());
    assert_eq!(
        *lock(&rig.actions.seen),
        [
            format!("call {SERVED}.move {shown}"),
            format!("enter {SERVED}.lock {shown}"),
            format!("exit {SERVED}.lock"),
        ]
    );
}

#[test]
fn plugin_calls_reach_the_daemon_with_the_callers_frame_and_trace_node_mapped() {
    let rig = Rig::new(Some(40));
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let calls = ChannelPluginCalls::new(Arc::clone(client));
        let node =
            jail_trace(client).opened(Some(0), NodeKind::Call, "ping".to_owned(), String::new());
        let frame = frame_in(None);
        let mut ctx = jail_ctx(&rig);
        ctx.working_dir = frame.working_dir;
        ctx.run_token = RunToken::new(frame.run_token);
        ctx.extra_env = frame.extra_env;
        ctx.backing_store = frame.backing_store;
        ctx.trace_node = Some(node);
        let end = calls
            .call(OTHER, "ping", args(), &ctx)
            .expect("the daemon's end");
        assert_eq!(end, ended(), "the end comes back with its secret");
        ctx.trace_node = Some(0);
        let scope = calls.enter(OTHER, "jail", args(), &ctx).expect("a scope");
        scope.exit().expect("the scope exits");
    });
    let frame = frame_in(None);
    let shown = format!("{:?}", args());
    let seen = |what: &str, name: &str, node| CallSeen {
        what: format!("{what} {OTHER}.{name} {shown}"),
        working_dir: frame.working_dir.clone(),
        run_token: frame.run_token.clone(),
        trace_node: node,
        env: frame.extra_env.clone(),
        backing_store: frame.backing_store.clone(),
    };
    assert_eq!(
        *lock(&rig.calls.seen),
        [
            seen("call", "ping", Some(1)),
            seen("enter", "jail", Some(40))
        ]
    );
    assert_eq!(*lock(&rig.calls.exits), [format!("exit {OTHER}.jail")]);
}

// ---- lanes ----------------------------------------------------------------------------

#[test]
fn a_place_is_held_in_the_daemon_while_the_body_runs_and_steps_aside_and_back_through_it() {
    let rig = Rig::new(Some(40));
    let slot = rig.slot();
    let signal = rig.run_child(true, &slot_start(&rig.ctx), |client| {
        let lanes = ChannelLanes::new(Arc::clone(client));
        lanes.hold(
            LANE,
            "svc",
            Place::default(),
            client.stop().child(),
            &jail_ctx(&rig),
            &rig.clock,
            Box::new(|held| {
                assert_eq!(held.name(), LANE);
                assert_eq!(slot.held(), 1, "the daemon holds the place for the body");
                held.step_aside();
                eventually("the place is given back", || slot.held() == 0);
                let waited = AtomicBool::new(false);
                assert!(held.step_back(|| waited.store(true, Ordering::SeqCst)));
                assert!(!waited.load(Ordering::SeqCst), "the lane was free");
                assert_eq!(slot.held(), 1, "stepping back took the place again");
                Signal::Fault("kaputt — 失敗".to_owned())
            }),
        )
    });
    assert_eq!(signal, Some(Signal::Fault("kaputt — 失敗".to_owned())));
    assert_eq!(
        slot.held(),
        0,
        "the place was given back when the hold returned"
    );
}

#[test]
fn a_hold_a_stop_cuts_gives_none_and_never_runs_the_body() {
    let rig = Rig::new(Some(40));
    let slot = rig.slot();
    let other = slot.hold();
    let signal = rig.run_child(true, &slot_start(&rig.ctx), |client| {
        let lanes = ChannelLanes::new(Arc::clone(client));
        std::thread::scope(|scope| {
            let holding = scope.spawn(|| {
                lanes.hold(
                    LANE,
                    "svc",
                    Place::default(),
                    client.stop().child(),
                    &jail_ctx(&rig),
                    &rig.clock,
                    Box::new(|_| panic!("the body ran with no place")),
                )
            });
            rig.reporter.wait_for("queued:svc:ops/重い");
            rig.ctx.stop.stop();
            let signal = holding.join().expect("the hold did not panic");
            // The server cancels the mirror before it answers, not when its watcher next
            // polls, so a run reading its stop at the `None` finds it cancelled (§17.6).
            assert!(
                client.stop().is_cancelled(),
                "the mirror was not cancelled when the hold gave None"
            );
            signal
        })
    });
    drop(other);
    assert_eq!(signal, None);
    assert_eq!(slot.held(), 0);
}

#[test]
fn a_retake_a_stop_cuts_gives_false_and_cancels_the_places_retake_stop() {
    let rig = Rig::new(Some(40));
    let slot = rig.slot();
    rig.run_child(true, &slot_start(&rig.ctx), |client| {
        let lanes = ChannelLanes::new(Arc::clone(client));
        let retake = client.stop().child();
        let kept = retake.clone();
        let signal = lanes.hold(
            LANE,
            "svc",
            Place::default(),
            retake,
            &jail_ctx(&rig),
            &rig.clock,
            Box::new(|held| {
                held.step_aside();
                eventually("the place is given back", || slot.held() == 0);
                // Another holder takes the place the body stepped aside from.
                let other = slot.hold();
                let waited = AtomicBool::new(false);
                let back = std::thread::scope(|scope| {
                    let back =
                        scope.spawn(|| held.step_back(|| waited.store(true, Ordering::SeqCst)));
                    eventually("the retake waits in the line", || slot.waiting() == 1);
                    rig.ctx.stop.stop();
                    back.join().expect("the retake did not panic")
                });
                assert!(!back, "the cancel won the wait");
                assert!(waited.load(Ordering::SeqCst), "the daemon said it waited");
                drop(other);
                Signal::Proceed
            }),
        );
        assert_eq!(signal, Some(Signal::Proceed));
        assert!(
            kept.is_cancelled(),
            "the retake that was cut cancelled its stop"
        );
    });
    assert_eq!(slot.held(), 0);
}

#[test]
fn a_place_the_context_holds_steps_aside_and_back_and_the_lanes_capacity_is_read() {
    let mut rig = Rig::new(Some(40));
    let slot = rig.slot();
    let guard = slot.hold();
    rig.ctx = rig.ctx.with_lane_held(HeldPlace::new(
        Arc::clone(&slot),
        "svc",
        Place::default(),
        StopToken::new(),
    ));
    let start = slot_start(&rig.ctx);
    assert_eq!(start.context.lanes, [(1, LANE.to_owned(), false)]);
    rig.run_child(true, &start, |client| {
        let place = RemotePlace::held(Arc::clone(client), 1, LANE, client.stop().clone());
        assert_eq!(place.name(), LANE);
        place.step_aside();
        eventually("the place is given back", || slot.held() == 0);
        assert!(place.step_back(|| {}));
        assert_eq!(slot.held(), 1);
        let lanes = ChannelLanes::new(Arc::clone(client));
        assert_eq!(lanes.capacity(LANE), Some(1));
        assert_eq!(lanes.capacity("never minted"), None);
    });
    drop(guard);
    assert_eq!(slot.held(), 0);
}

// ---- control, inbox and mask ----------------------------------------------------------

#[test]
fn the_control_port_reaches_the_supervisor_and_reads_the_drain() {
    let rig = Rig::new(Some(40));
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let control = ControlHandle::ported(Arc::new(ChannelControl::new(Arc::clone(client))));
        let clock = FakeClock::new([]);
        let stop = StopToken::new();
        let ten = Duration::from_secs(600);
        assert_eq!(
            control.lifecycle(LifecycleAction::Start, "db", false, ten, &clock, &stop),
            None
        );
        assert_eq!(
            control.lifecycle(LifecycleAction::Stop, "ghost", false, ten, &clock, &stop),
            Some(LifecycleOutcome::NoOp)
        );
        assert!(!control.is_stopping(&stop));
        rig.ctx.stop.wind_down();
        eventually("the drain is read", || control.is_stopping(&stop));
    });
    let sent: Vec<String> = lock(&rig.control)
        .try_iter()
        .map(|request| format!("{:?} {:?}", request.command, request.scope))
        .collect();
    assert_eq!(sent, [r#"Start { name: "db", recipe: None } Family"#]);
}

#[test]
fn the_inbox_port_drains_the_daemons_messages_once_oldest_first() {
    let rig = Rig::new(Some(40));
    rig.ctx.inbox.push("first — 最初");
    rig.ctx.inbox.push("second");
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let inbox = Inbox::ported(Arc::new(ChannelInbox::new(Arc::clone(client))));
        assert!(inbox.is_attached());
        assert_eq!(inbox.drain(), ["first — 最初", "second"]);
        assert!(inbox.drain().is_empty(), "each message is given once");
    });
}

#[test]
fn a_secret_added_to_the_channel_mask_is_masked_in_the_daemon_after_the_serve() {
    let rig = Rig::new(Some(40));
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let mask = channel_mask(Arc::clone(client));
        mask.add("s3cr3t-ü");
        mask.add("s3cr3t-ü");
        assert_eq!(
            mask.mask("a s3cr3t-ü b"),
            "a *** b",
            "the jail masks it too"
        );
    });
    assert_eq!(rig.ctx.mask.mask("a s3cr3t-ü b"), "a *** b");
}

// ---- worker ---------------------------------------------------------------------------

#[test]
fn a_task_of_a_kind_that_runs_in_the_daemon_goes_up_and_every_other_runs_locally() {
    let rig = Rig::new(Some(40));
    let local = Arc::new(LocalWorker::default());
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let worker = ChannelWorker::new(
            Arc::clone(&local) as Arc<dyn Worker + Send + Sync>,
            Arc::clone(client),
            BTreeMap::new(),
        );
        let trace = jail_trace(client);
        let parent = trace.opened(Some(0), NodeKind::Agent, "写手".to_owned(), String::new());
        let up = WorkerTask {
            trace: Some(trace),
            trace_parent: Some(parent),
            log_capture: Some(CapturedOutput {
                sink: Arc::new(ChannelLog::capture(Arc::clone(client))),
                prefix: Arc::from(&b"[svc] "[..]),
                node: Some(parent),
            }),
            claim: Some("カード-7".to_owned()),
            service_name: Some("svc".to_owned()),
            ..WorkerTask::new("写手", DAEMON_KIND, "Größe — prüfen", "/work/プロジェクト")
        };
        assert_eq!(
            worker.run(&up).expect("the daemon's worker ran it"),
            RunOutcome::finished()
        );
        let here = WorkerTask::new("写手2", "claude", "prüfen", "/work/プロジェクト");
        assert_eq!(
            worker.run(&here).expect("the local worker ran it"),
            RunOutcome::Unfinished
        );
        assert!(worker.runs_in_daemon(DAEMON_KIND));
        assert!(!worker.runs_in_daemon("claude"));
        assert_eq!(
            worker.blank_reply_fields("claude"),
            local.blank_reply_fields("claude"),
            "the local worker's blank fields"
        );
    });
    assert_eq!(
        *lock(&local.seen),
        ["写手2"],
        "only the other kind ran locally"
    );
    let tasks = lock(&rig.worker.seen);
    assert_eq!(tasks.len(), 1, "only the daemon's kind went up");
    let task = &tasks[0];
    assert_eq!(
        (task.agent_name.as_str(), task.worker_kind.as_str()),
        ("写手", DAEMON_KIND)
    );
    assert_eq!(task.prompt, "Größe — prüfen");
    assert_eq!(task.claim.as_deref(), Some("カード-7"));
    assert_eq!(
        task.trace_parent,
        Some(1),
        "the jail's parent node is mapped"
    );
    assert_eq!(task.trace, Some(rig.ctx.trace.clone()));
    assert_eq!(
        task.log_capture.as_ref().map(|capture| capture.node),
        Some(Some(1))
    );
    assert_eq!(task.inbox, rig.ctx.inbox);
}

// ---- a link that is lost --------------------------------------------------------------

#[test]
fn with_the_link_lost_each_proxy_gives_its_answer_for_a_daemon_not_reached() {
    let rig = Rig::new(Some(40));
    let client = lost(&rig);
    let stop = StopToken::new();
    let ctx = jail_ctx(&rig);

    // The trace, the log and the mask have no one to tell.
    let trace = jail_trace(&client);
    let _ = trace.opened(Some(0), NodeKind::Cmd, "echo".to_owned(), String::new());
    channel_mask(Arc::clone(&client)).add("s3cr3t-ü");
    ChannelLog::capture(Arc::clone(&client)).write_line(LogStream::Stdout, b"line\n");
    let tried = ChannelLog::log(Arc::clone(&client)).try_write_line_tagged(
        LogStream::Stdout,
        b"hi\n",
        None,
    );
    assert_eq!(
        tried.unwrap_err().to_string(),
        LOST,
        "a write is not written"
    );

    // The reporter says no daemon took what it asked; a remote call is dialled as ever.
    let dialer = Arc::new(RecordingDialer::default());
    let reporter = ChannelReporter::new(
        Arc::clone(&client),
        Arc::clone(&dialer) as Arc<dyn DaemonDialer>,
    );
    assert_eq!(reporter.quit_requested("svc"), Err(LOST.to_owned()));
    assert_eq!(reporter.reload_requested("svc"), Err(LOST.to_owned()));
    assert_eq!(reporter.machine("svc"), None);
    assert_eq!(reporter.read_line("svc", "Name? ", &stop), None);
    reporter.queue_capacity_requested("svc", LANE, 3);
    let quit = DaemonRequest::Quit;
    assert_eq!(
        reporter.daemon_call("svc", DaemonTarget::Local, &quit, &stop),
        Err("afkd.quit: this run reaches no daemon".to_owned())
    );
    let remote = DaemonTarget::Remote {
        addr: "orion:8788",
        password: None,
    };
    assert_eq!(
        reporter.daemon_call("svc", remote, &quit, &stop),
        Ok(Some(7))
    );

    // The actions and calls fail the call site, naming it.
    let actions = ChannelActions::new(Arc::clone(&client));
    assert!(!actions.serves(SERVED));
    assert_eq!(
        actions.call(SERVED, "move", args()).unwrap_err(),
        format!("{SERVED}.move: {LOST}")
    );
    assert_eq!(
        actions.enter(SERVED, "lock", args()).err(),
        Some(format!("{SERVED}.lock: {LOST}"))
    );
    let calls = ChannelPluginCalls::new(Arc::clone(&client));
    assert_eq!(
        calls.call(OTHER, "ping", args(), &ctx).unwrap_err(),
        format!("{OTHER}.ping: {LOST}")
    );
    assert_eq!(
        calls.enter(OTHER, "jail", args(), &ctx).err(),
        Some(format!("{OTHER}.jail: {LOST}"))
    );

    // No place is taken, and a place held already is not retaken, which cancels its stop.
    let lanes = ChannelLanes::new(Arc::clone(&client));
    let held = lanes.hold(
        LANE,
        "svc",
        Place::default(),
        StopToken::new(),
        &ctx,
        &rig.clock,
        Box::new(|_| panic!("the body ran with no place")),
    );
    assert_eq!(held, None);
    assert_eq!(lanes.capacity(LANE), None);
    let retake = StopToken::new();
    let place = RemotePlace::held(Arc::clone(&client), 1, LANE, retake.clone());
    place.step_aside();
    assert!(!place.step_back(|| {}));
    assert!(
        retake.is_cancelled(),
        "the retake that cannot be made cancels its stop"
    );

    // The control port reports the command undelivered and reads the mirror's drain.
    let control = ChannelControl::new(Arc::clone(&client));
    let ten = Duration::from_secs(600);
    assert_eq!(
        control.lifecycle(LifecycleAction::Start, "db", true, ten, &stop),
        Some(LifecycleOutcome::Undelivered)
    );
    assert!(control.is_stopping());
    let inbox = ChannelInbox::new(Arc::clone(&client));
    assert_eq!(inbox.drain(), Vec::<String>::new());

    // A task that has to run in the daemon is unavailable; any other runs locally.
    let local = Arc::new(LocalWorker::default());
    let worker = ChannelWorker::new(local, Arc::clone(&client), BTreeMap::new());
    let up = WorkerTask::new("写手", DAEMON_KIND, "prüfen", "/work/プロジェクト");
    assert!(
        matches!(worker.run(&up), Err(WorkerError::Unavailable(ref why)) if why.contains(LOST)),
        "{:?}",
        worker.run(&up)
    );
    let here = WorkerTask::new("写手", "claude", "prüfen", "/work/プロジェクト");
    assert!(matches!(worker.run(&here), Ok(RunOutcome::Unfinished)));
}

// ---- cgroup leaves --------------------------------------------------------------------

/// Runs `ask` over a [`ChannelLeaves`] on a thread while the scripted daemon end reads its one
/// request and answers it with `reply` and `fds`. Gives what `ask` returned and the request.
fn leaves_answered<R: Send>(
    reply: Reply,
    fds: Vec<OwnedFd>,
    ask: impl FnOnce(&ChannelLeaves) -> R + Send,
) -> (R, Up) {
    let rig = Rig::new(Some(40));
    let (daemon_end, client) = connected(&rig);
    let leaves = ChannelLeaves::new(client);
    std::thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&leaves));
        let frame = daemon_end.recv().expect("the ask reaches the daemon");
        let up: Up = decode(&frame.bytes).expect("a frame of the set");
        daemon_end
            .send_fds(&encode(&Down::Reply { id: 1, reply }), fds)
            .expect("the jail end is open");
        (asking.join().expect("the asking thread did not panic"), up)
    })
}

/// A pipe's read end and its write end, which stands for a leaf's `cgroup.procs`.
fn a_pipe() -> (OwnedFd, OwnedFd) {
    let (read, write) = std::io::pipe().expect("a pipe");
    (OwnedFd::from(read), OwnedFd::from(write))
}

#[test]
fn a_leaf_the_daemon_grants_with_its_procs_is_a_grant_the_child_writes_through() {
    use std::io::{Read, Write};

    let (read, write) = a_pipe();
    let (granted, up) = leaves_answered(Reply::Leaf(Ok(Some(5))), vec![write], |leaves| {
        leaves.enter("run1+3", (Some(32 << 20), None))
    });
    let Up::Ask {
        id: 1,
        ask: Ask::LeafEnter {
            token,
            memory,
            swap,
        },
    } = up
    else {
        panic!("a leaf enter was wanted, not {up:?}");
    };
    assert_eq!(
        (token.as_str(), memory, swap),
        ("run1+3", Some(32 << 20), None)
    );
    let grant = granted.unwrap().expect("a leaf");
    assert_eq!(grant.number, 5);
    let mut procs = std::fs::File::from(grant.procs);
    procs.write_all(b"0").unwrap();
    drop(procs);
    let mut heard = String::new();
    std::fs::File::from(read)
        .read_to_string(&mut heard)
        .unwrap();
    assert_eq!(heard, "0");
}

#[test]
fn a_grant_without_exactly_one_fd_is_refused() {
    let (_read, write) = a_pipe();
    let (_read2, write2) = a_pipe();
    for fds in [Vec::new(), vec![write, write2]] {
        let (granted, _) = leaves_answered(Reply::Leaf(Ok(Some(5))), fds, |leaves| {
            leaves.enter("run1", (None, None))
        });
        assert_eq!(
            granted.unwrap_err(),
            "the daemon granted leaf 5 without its cgroup.procs"
        );
    }
}

#[test]
fn no_leaf_and_a_refusal_pass_through_and_another_reply_is_the_wrong_kind() {
    let (none, _) = leaves_answered(Reply::Leaf(Ok(None)), Vec::new(), |leaves| {
        leaves.enter("run1", (None, None))
    });
    assert!(none.unwrap().is_none());
    let (refused, _) = leaves_answered(
        Reply::Leaf(Err("no cgroups".to_owned())),
        Vec::new(),
        |leaves| leaves.enter("run1", (None, None)),
    );
    assert_eq!(refused.unwrap_err(), "no cgroups");
    let (wrong, _) = leaves_answered(Reply::Ack, Vec::new(), |leaves| {
        leaves.enter("run1", (None, None))
    });
    assert_eq!(
        wrong.unwrap_err(),
        "the daemon answered with a reply of the wrong kind"
    );
}

#[test]
fn a_left_is_forwarded_and_gives_the_daemons_oom_ceiling() {
    let (left, up) = leaves_answered(Reply::Left(Ok(Some(1 << 20))), Vec::new(), |leaves| {
        leaves.left(5)
    });
    assert!(
        matches!(
            up,
            Up::Ask {
                id: 1,
                ask: Ask::LeafLeft { leaf: 5 }
            }
        ),
        "{up:?}"
    );
    assert_eq!(left.unwrap(), Some(1 << 20));
    let (wrong, _) = leaves_answered(Reply::Ack, Vec::new(), |leaves| leaves.left(5));
    assert_eq!(
        wrong.unwrap_err(),
        "the daemon answered with a reply of the wrong kind"
    );
}

#[test]
fn a_release_is_forwarded_as_its_own_ask_and_not_as_a_left() {
    let (released, up) = leaves_answered(Reply::Released(Ok(())), Vec::new(), |leaves| {
        leaves.released(5)
    });
    assert!(
        matches!(
            up,
            Up::Ask {
                id: 1,
                ask: Ask::LeafReleased { leaf: 5 }
            }
        ),
        "{up:?}"
    );
    assert_eq!(released, Ok(()));
    let (refused, _) = leaves_answered(
        Reply::Released(Err("unknown leaf 5".to_owned())),
        Vec::new(),
        |leaves| leaves.released(5),
    );
    assert_eq!(refused.unwrap_err(), "unknown leaf 5");
    let (wrong, _) = leaves_answered(Reply::Ack, Vec::new(), |leaves| leaves.released(5));
    assert_eq!(
        wrong.unwrap_err(),
        "the daemon answered with a reply of the wrong kind"
    );
}

#[test]
fn leaves_of_a_daemon_that_goes_away_fail_with_the_lost_link() {
    let rig = Rig::new(Some(40));
    let leaves = ChannelLeaves::new(lost(&rig));
    assert_eq!(leaves.enter("run1", (None, None)).unwrap_err(), LOST);
    assert_eq!(leaves.left(1).unwrap_err(), LOST);
    assert_eq!(leaves.released(1).unwrap_err(), LOST);
}

// ---- skills ---------------------------------------------------------------------------

/// Runs `ask` over a [`ChannelSkills`] on a thread while the scripted daemon end reads its one
/// request and answers it with `reply`, and a [`RecordingSink`] is the context's log. Gives what
/// `ask` returned, the request and the lines the log took.
fn skills_answered<R: Send>(
    reply: Reply,
    ask: impl FnOnce(&ChannelSkills, &RunContext) -> R + Send,
) -> (R, Up, Vec<String>) {
    let rig = Rig::new(Some(40));
    let (daemon_end, client) = connected(&rig);
    let skills = ChannelSkills::new(client);
    let log = RecordingSink::shared();
    let ctx = RunContext {
        log: Arc::clone(&log) as Arc<dyn LogSink>,
        ..jail_ctx(&rig)
    };
    std::thread::scope(|scope| {
        let asking = scope.spawn(|| ask(&skills, &ctx));
        let frame = daemon_end.recv().expect("the ask reaches the daemon");
        let up: Up = decode(&frame.bytes).expect("a frame of the set");
        daemon_end
            .send(&encode(&Down::Reply { id: 1, reply }))
            .expect("the jail end is open");
        let staged = asking.join().expect("the asking thread did not panic");
        (staged, up, log.texts())
    })
}

/// The names `stage_skills` is asked about in the tests.
fn kanban() -> Vec<String> {
    vec!["@afkd/kanban/kanban".to_owned(), "other".to_owned()]
}

#[test]
fn staged_skills_are_the_dir_the_daemon_gives_and_the_request_names_the_kind_and_skills() {
    let dir = PathBuf::from("/scratch/run1/claude-plugin");
    let (staged, up, lines) = skills_answered(Reply::Staged(Some(dir.clone())), |skills, ctx| {
        skills.stage_skills("claude", &kanban(), ctx)
    });
    assert_eq!(staged, Some(dir));
    assert!(
        matches!(
            &up,
            Up::Ask { id: 1, ask: Ask::StageSkills { worker_kind, skills } }
                if worker_kind == "claude" && *skills == kanban()
        ),
        "{up:?}"
    );
    assert!(lines.is_empty(), "{lines:?}");
    let (none, _, lines) = skills_answered(Reply::Staged(None), |skills, ctx| {
        skills.stage_skills("claude", &kanban(), ctx)
    });
    assert_eq!(none, None);
    assert!(lines.is_empty(), "the daemon logged its own: {lines:?}");
}

#[test]
fn a_wrong_reply_to_the_staging_ask_gives_nothing_and_one_line_naming_the_skills() {
    let (staged, _, lines) = skills_answered(Reply::Ack, |skills, ctx| {
        skills.stage_skills("claude", &kanban(), ctx)
    });
    assert_eq!(staged, None);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("@afkd/kanban/kanban")
            && lines[0].contains("claude")
            && lines[0].contains("the daemon answered with a reply of the wrong kind"),
        "{lines:?}"
    );
}

#[test]
fn a_staging_ask_of_a_daemon_that_goes_away_gives_nothing_and_one_line_naming_the_skills() {
    let rig = Rig::new(Some(40));
    let skills = ChannelSkills::new(lost(&rig));
    let log = RecordingSink::shared();
    let ctx = RunContext {
        log: Arc::clone(&log) as Arc<dyn LogSink>,
        ..jail_ctx(&rig)
    };
    assert_eq!(skills.stage_skills("claude", &kanban(), &ctx), None);
    let lines = log.texts();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("@afkd/kanban/kanban") && lines[0].contains(LOST),
        "{lines:?}"
    );
}

// ---- daemon kinds ---------------------------------------------------------------------

/// A worker that knows no plugin kind: it records what it is asked to run, and runs nothing in
/// the daemon.
#[derive(Default)]
struct BareWorker {
    seen: Mutex<Vec<String>>,
    /// The staged skill dir of each task, in the order the tasks ran.
    staged: Mutex<Vec<Option<PathBuf>>>,
}

impl Worker for BareWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        lock(&self.seen).push(task.agent_name.clone());
        lock(&self.staged).push(task.skill_staging_dir.clone());
        Ok(RunOutcome::Unfinished)
    }
}

/// The reply fields the daemon declares for [`DAEMON_KIND`].
fn declared() -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("ünï".to_owned(), Value::Str(String::new())),
        ("日本".to_owned(), Value::Int(0)),
    ])
}

#[test]
fn a_child_whose_worker_lacks_a_plugin_kind_sends_its_task_up_and_gets_the_declared_blanks() {
    let rig = Rig::new(Some(40));
    let bare = Arc::new(BareWorker::default());
    rig.run_child(false, &slot_start(&rig.ctx), |client| {
        let worker = ChannelWorker::new(
            Arc::clone(&bare) as Arc<dyn Worker + Send + Sync>,
            Arc::clone(client),
            BTreeMap::from([(DAEMON_KIND.to_owned(), declared())]),
        );
        assert!(worker.runs_in_daemon(DAEMON_KIND));
        assert!(!worker.runs_in_daemon("claude"));
        assert_eq!(worker.blank_reply_fields(DAEMON_KIND), declared());
        assert!(worker.blank_reply_fields("claude").is_empty());
        let up = WorkerTask::new("写手", DAEMON_KIND, "prüfen", "/work/プロジェクト");
        assert_eq!(worker.run(&up).unwrap(), RunOutcome::finished());
        let here = WorkerTask::new("写手2", "claude", "prüfen", "/work/プロジェクト");
        assert_eq!(worker.run(&here).unwrap(), RunOutcome::Unfinished);
    });
    assert_eq!(
        *lock(&bare.seen),
        ["写手2"],
        "only the built-in kind ran here"
    );
    let tasks = lock(&rig.worker.seen);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].worker_kind, DAEMON_KIND);
}

// ---- a jail channel in a process of its own -------------------------------------------

/// The seams of a jail process that has no parent: a command runner that streams each `$`
/// line's text to the sink it was given, the way a process's own runner streams its child's
/// output, and doubles for the rest.
struct FreshSeams {
    worker: BareWorker,
    commands: StreamingCommands,
    fs: MockFs,
    worktrees: crate::testutil::MockWorktrees,
    process: crate::testutil::MockProcessGroups,
    clock: FakeClock,
    unix: crate::testutil::FakeUnixClock,
    host: crate::testutil::FakeHost,
    random: crate::testutil::FakeRandom,
    http: crate::testutil::FakeHttp,
    skill_prep: SkillPrep,
}

impl FreshSeams {
    fn new(output: Arc<dyn LogSink>) -> Self {
        Self {
            worker: BareWorker::default(),
            commands: StreamingCommands {
                output,
                ran: Mutex::default(),
                waiting: Arc::default(),
            },
            fs: MockFs::new(),
            worktrees: crate::testutil::MockWorktrees::new(),
            process: crate::testutil::MockProcessGroups::new(),
            clock: FakeClock::new([]),
            unix: crate::testutil::FakeUnixClock::default(),
            host: crate::testutil::FakeHost::default(),
            random: crate::testutil::FakeRandom::default(),
            http: crate::testutil::FakeHttp::default(),
            skill_prep: SkillPrep::default(),
        }
    }

    fn interp(&self) -> crate::eval::Interpreter<'_> {
        crate::eval::Interpreter::new(
            &self.worker,
            &self.commands,
            &self.fs,
            &self.worktrees,
            &[],
            &[],
            &self.process,
            &self.clock,
            &self.unix,
            &self.host,
            &self.random,
            &self.http,
            &[],
            &self.skill_prep,
        )
    }
}

/// A command runner whose `$` line `wait` blocks until its run's stop flips, and whose every
/// line is written to `output` as `[svc] <line> ✓`, tagged with the node it runs under.
struct StreamingCommands {
    output: Arc<dyn LogSink>,
    ran: Mutex<Vec<String>>,
    waiting: Arc<AtomicBool>,
}

impl crate::command::CommandRunner for StreamingCommands {
    fn run(
        &self,
        cmd: &str,
        _timeout: Option<Duration>,
        ctx: &RunContext,
    ) -> crate::command::CommandOutcome {
        lock(&self.ran).push(cmd.to_owned());
        self.output.write_line_tagged(
            LogStream::Stdout,
            format!("[svc] {cmd} ✓\n").as_bytes(),
            ctx.trace_node,
        );
        if cmd == "wait" {
            self.waiting.store(true, Ordering::SeqCst);
            while !ctx.stop.is_stopped() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        crate::command::CommandOutcome::ok()
    }

    fn run_shell(
        &self,
        _req: &crate::command::ShellRequest,
        _ctx: &RunContext,
    ) -> crate::command::ShellOutcome {
        crate::command::ShellOutcome::ok()
    }

    fn print(&self, _stream: LogStream, _text: &str, _ctx: &RunContext) -> std::io::Result<()> {
        Ok(())
    }
}

/// A start of the block of `stmts` in the scope of `rig`.
fn block_start(rig: &Rig, stmts: Vec<afkd_lang::ir::Stmt>, value_used: bool) -> super::Start {
    super::Start {
        body: super::StartBody::Block {
            block: afkd_lang::ir::Block { stmts },
            frame: crate::eval::Frame::slot(PathBuf::from("daemon.afk"), 1, &[], Vec::new()),
            value_used,
        },
        ..slot_start(&rig.ctx)
    }
}

/// Serves `start` to a [`JailChannel`] running over fresh seams, as the `jail-eval` process of
/// the daemon does, over a memory link. The server writes the output of the jail's commands to
/// `output` and stages the skills the jail asks for through `skills`. With `abandon`, the scope's
/// stop is cancelled once the jail's `wait` line waits. Gives how the serve ended and the seams
/// the jail ran over, which hold what it did.
fn serve_a_channel(
    rig: &Rig,
    start: &super::Start,
    output: &RecordingSink,
    skills: &dyn SkillStager,
    abandon: bool,
) -> (Result<super::Done, String>, FreshSeams) {
    let (daemon_end, jail_end) = MemoryLink::pair();
    let server = rig.server(false).with_output(output).with_skills(skills);
    std::thread::scope(|scope| {
        let serving = scope.spawn(|| server.serve(&daemon_end, start, &rig.ctx));
        let jail_end: Arc<dyn JailLink> = Arc::new(jail_end);
        let _closing = CloseOnDrop(Arc::clone(&jail_end));
        let channel = JailChannel::connect(jail_end).expect("the daemon sent the start");
        let seams = FreshSeams::new(channel.output());
        let parts = ChildParts {
            dialer: Arc::new(RecordingDialer::default()),
            log_clock: Arc::new(EpochLogClock),
        };
        let waiting = Arc::clone(&seams.commands.waiting);
        let canceller = abandon.then(|| {
            scope.spawn(move || {
                eventually("the wait line waits", || waiting.load(Ordering::SeqCst));
                rig.ctx.stop.stop();
            })
        });
        channel
            .run(&seams.interp(), parts)
            .expect("the daemon took the done");
        if let Some(canceller) = canceller {
            canceller.join().expect("the canceller did not panic");
        }
        let ended = serving.join().expect("the serve did not panic");
        (ended, seams)
    })
}

/// A skill config that resolves nothing, and a file system that holds nothing, for a serve that
/// stages no skill.
fn no_skills() -> (SkillPrep, MockFs) {
    (SkillPrep::default(), MockFs::new())
}

#[test]
fn a_channel_in_a_fresh_process_gives_its_blocks_value_and_streams_its_lines_to_the_servers_output()
{
    use afkd_lang::ir::{Expr, Stmt, StmtKind};
    let rig = Rig::new(Some(40));
    let output = RecordingSink::new();
    let start = block_start(
        &rig,
        vec![
            crate::testutil::shell_stmt("echo 日本"),
            Stmt {
                kind: StmtKind::Expr(Expr::Value(Value::Int(42))),
                line: 2,
            },
        ],
        true,
    );
    let (prep, fs) = no_skills();
    let skills = LocalSkills {
        prep: &prep,
        fs: &fs,
    };
    let (served, seams) = serve_a_channel(&rig, &start, &output, &skills, false);
    let ran = lock(&seams.commands.ran).clone();
    let done = served.expect("the serve took the done");
    assert!(
        matches!(done.ended, Ok(super::Ended::Value(Val::Int(42)))),
        "{:?}",
        done.ended
    );
    assert_eq!(ran, ["echo 日本"]);

    // The line reached the server's output sink under the real node the command ran under.
    let command = lock(&rig.trace.0)
        .iter()
        .find_map(|event| match event {
            TraceEvent::Opened { node, .. } if node.kind == NodeKind::Cmd => Some(node.id),
            _ => None,
        })
        .expect("the command opened a node");
    assert_eq!(
        output.records(),
        [Recorded {
            stream: LogStream::Stdout,
            line: "[svc] echo 日本 ✓\n".as_bytes().to_vec(),
            node: Some(command),
        }]
    );
    assert!(rig.log.records().is_empty(), "not the run's own log");
}

#[test]
fn an_abandon_from_the_daemon_stops_the_body_of_a_channel_in_a_fresh_process() {
    let rig = Rig::new(Some(40));
    let output = RecordingSink::new();
    let start = block_start(
        &rig,
        vec![
            crate::testutil::shell_stmt("wait"),
            crate::testutil::shell_stmt("after"),
        ],
        false,
    );
    let (prep, fs) = no_skills();
    let skills = LocalSkills {
        prep: &prep,
        fs: &fs,
    };
    let (served, seams) = serve_a_channel(&rig, &start, &output, &skills, true);
    served.expect("the serve took the done");
    let ran = lock(&seams.commands.ran).clone();
    assert_eq!(ran, ["wait"], "the statement after the abandon never ran");
}

#[test]
fn a_send_in_a_fresh_process_has_its_skills_staged_by_the_daemon_and_passes_the_staged_dir() {
    use crate::sandbox::{SandboxPolicy, SandboxStack};
    use afkd_lang::SettingsTree;

    // The daemon sees the plugin's skill; the jail's own file system holds nothing, as a
    // `jail-eval` process sees nothing of the config dir.
    let prep = super::kanban_prep();
    let daemon_fs = MockFs::new();
    daemon_fs.touch("/plugins/@afkd/kanban/skills/kanban/SKILL.md");
    let skills = LocalSkills {
        prep: &prep,
        fs: &daemon_fs,
    };

    let mut rig = Rig::new(Some(40));
    // `Rig::new` leaves the confinement empty, which `run_agent` refuses a send under.
    rig.ctx.sandbox = SandboxStack(vec![
        SandboxPolicy::new(SettingsTree::default()).named("box")
    ]);
    let output = RecordingSink::new();
    let start = block_start(
        &rig,
        vec![crate::testutil::worktree_stmt(
            "main",
            vec![crate::testutil::send_stmt("discusser", "talk")],
        )],
        false,
    );
    let start = super::Start {
        program: Program {
            agents: vec![afkd_lang::Agent {
                worker_kind: "claude".to_owned(),
                skills: vec!["@afkd/kanban/kanban".to_owned()],
                ..crate::testutil::agent("discusser")
            }],
            ..start.program
        },
        ..start
    };
    let (served, seams) = serve_a_channel(&rig, &start, &output, &skills, false);
    served.expect("the serve took the done");
    assert_eq!(
        *lock(&seams.worker.staged),
        [Some(PathBuf::from("/scratch/run1/claude-plugin"))]
    );
    assert_eq!(
        daemon_fs.linked(),
        [(
            PathBuf::from("/plugins/@afkd/kanban/skills/kanban"),
            PathBuf::from("/scratch/run1/claude-plugin/skills/afkd-kanban-kanban"),
        )]
    );
    assert!(
        seams.fs.linked().is_empty(),
        "the jail's own file system staged nothing"
    );
}

#[test]
fn a_program_lists_the_plugin_kinds_that_run_in_the_daemon_with_their_blanks_and_no_built_in_kind()
{
    use crate::testutil::agent;
    let seams = FreshSeams::new(RecordingSink::shared());
    let worker = LocalWorker::default();
    let agents = [
        afkd_lang::Agent {
            worker_kind: DAEMON_KIND.to_owned(),
            ..agent("写手")
        },
        afkd_lang::Agent {
            worker_kind: "claude".to_owned(),
            ..agent("reviewer")
        },
    ];
    let interp = crate::eval::Interpreter::new(
        &worker,
        &seams.commands,
        &seams.fs,
        &seams.worktrees,
        &[],
        &agents,
        &seams.process,
        &seams.clock,
        &seams.unix,
        &seams.host,
        &seams.random,
        &seams.http,
        &[],
        &seams.skill_prep,
    );
    let program = Program::of(&interp);
    assert_eq!(
        program.daemon_kinds,
        BTreeMap::from([(
            DAEMON_KIND.to_owned(),
            worker.blank_reply_fields(DAEMON_KIND)
        )])
    );
    assert!(
        !program.lanes,
        "an interpreter with no lanes has none to send"
    );
}
