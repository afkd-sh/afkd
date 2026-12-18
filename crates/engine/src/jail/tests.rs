//! Tests of the jail channel: the messages round-trip, a scripted jail's every message reaches
//! the handle it is for and gets its reply, and a scope fails when the jail does not keep to
//! the message set. [`child`] pairs the jail's own end with a real server.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use afkd_lang::ir;
use afkd_lang::{LifecycleAction, Queue, Secrets, SettingsTree, Value, Workflow};
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::leaf::{LeafGrant, RemoteLeaves};
use super::link::{decode, encode, JailLink, MemoryLink};
use super::server::JailServer;
use super::wire::{
    Ask, CallFrame, ContextSnapshot, Done, Down, Ended, Event, Program, Reply, ReportEvent, Start,
    StartBody, StopKind, Up, WireTask,
};
use crate::action::{
    ActionEnd, ActionHandle, Made, PluginActions, PluginCalls, PluginScope, PostRun,
};
use crate::context::{RunContext, RunToken};
use crate::control::{control_channel, ControlHandle, ControlRequest, LifecycleOutcome, Roster};
use crate::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use crate::eval::{Ctl, Frame, SelfAction, Spending, Usage, Val};
use crate::log::{CapturedOutput, LogSink, LogStream};
use crate::logclock::EpochLogClock;
use crate::payload::{Item, Payload};
use crate::queue::{HeldPlace, Place, QueueRegistry};
use crate::report::{ReportHandle, Reporter};
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::{LocalSkills, SkillPrep};
use crate::sync::{lock, StopToken};
use crate::testutil::{agent, send_stmt, shell_stmt, FakeClock, MockFs, Recorded, RecordingSink};
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceSink};
use crate::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use crate::worktree::{BackingStore, Worktree};

mod child;

/// The plugin install whose trigger the context serves.
const SERVED: &str = "@acme/kanban";

/// The plugin install no trigger serves.
const OTHER: &str = "@acme/other";

/// The lane the scripted jails take places on.
const LANE: &str = "ops/重い";

/// How long a wait for something another thread does may take before the test fails.
const WITHIN: Duration = Duration::from_secs(10);

// ---- the recording handles ------------------------------------------------------------

/// A [`Reporter`] that records every call it is told of or asked, and answers a machine's name
/// and the lines a user types.
#[derive(Default)]
struct RecordingReporter {
    events: Mutex<Vec<String>>,
    recorded: Condvar,
    typed: Mutex<VecDeque<String>>,
}

impl RecordingReporter {
    fn push(&self, event: String) {
        lock(&self.events).push(event);
        self.recorded.notify_all();
    }

    fn events(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    /// Waits until an event starts with `prefix`, failing the test after [`WITHIN`].
    fn wait_for(&self, prefix: &str) {
        let mut events = lock(&self.events);
        let deadline = std::time::Instant::now() + WITHIN;
        while !events.iter().any(|event| event.starts_with(prefix)) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "no event {prefix:?} in {events:?}");
            events = self
                .recorded
                .wait_timeout(events, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Reporter for RecordingReporter {
    fn service_armed(&self, _service: &str) {}
    fn service_paused(&self, _service: &str, _paused: bool) {}
    fn service_stopping(&self, _service: &str) {}
    fn run_started(&self, _service: &str) {}
    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.push(format!("step:{service}:{breadcrumb}"));
    }
    fn run_ok(&self, _service: &str, _elapsed: Duration) {}
    fn run_failed(&self, _service: &str, _reason: &str, _elapsed: Duration) {}
    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.push(format!("agent:{service}:{turns:?}:{tokens:?}:{cost:?}"));
    }
    fn service_error(&self, service: &str, reason: &str) {
        self.push(format!("error:{service}:{reason}"));
    }
    fn service_crashed(&self, _service: &str, _reason: &str) {}
    fn quit_requested(&self, service: &str) -> Result<(), String> {
        self.push(format!("quit:{service}"));
        Ok(())
    }
    fn reload_requested(&self, service: &str) -> Result<(), String> {
        self.push(format!("reload:{service}"));
        Err("the daemon is shutting down".to_owned())
    }
    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        self.push(format!("capacity:{service}:{queue}:{capacity}"));
    }
    fn read_line(&self, service: &str, prompt: &str, _stop: &StopToken) -> Option<String> {
        self.push(format!("read:{service}:{prompt}"));
        lock(&self.typed).pop_front()
    }
    fn daemon_call(
        &self,
        service: &str,
        _target: DaemonTarget<'_>,
        request: &DaemonRequest,
        _stop: &StopToken,
    ) -> DaemonReply {
        self.push(format!("daemon:{service}:{}", request.call_name()));
        Ok(Some(3))
    }
    fn machine(&self, _service: &str) -> Option<String> {
        Some("orion".to_owned())
    }
    fn run_queue_waiting(&self, service: &str, queue: &str) {
        self.push(format!("queued:{service}:{queue}"));
    }
    fn run_queue_entered(&self, service: &str) {
        self.push(format!("entered:{service}"));
    }
}

/// A [`TraceSink`] that keeps every event.
#[derive(Default)]
struct RecordingTrace(Mutex<Vec<TraceEvent>>);

impl TraceSink for RecordingTrace {
    fn emit(&self, ev: TraceEvent) {
        lock(&self.0).push(ev);
    }
}

impl RecordingTrace {
    /// Each event as one line, without the stamp an open carries.
    fn lines(&self) -> Vec<String> {
        lock(&self.0)
            .iter()
            .map(|event| match event {
                TraceEvent::Opened { node, .. } => format!(
                    "opened {} {:?} {:?} {} | {}",
                    node.id, node.parent, node.kind, node.label, node.detail
                ),
                TraceEvent::Closed {
                    id,
                    status,
                    elapsed_ms,
                    out,
                    cost,
                    turns,
                    tokens,
                } => format!(
                    "closed {id} {status:?} {elapsed_ms} {out:?} {cost:?} {turns:?} {tokens:?}"
                ),
                TraceEvent::Relabeled { id, label } => format!("relabeled {id} {label}"),
                TraceEvent::Said { parent, text } => format!("said {parent:?} {text}"),
                TraceEvent::Failed { id, error } => format!("failed {id:?} {error}"),
            })
            .collect()
    }
}

/// The scope a [`RecordingActions`] or a [`RecordingCalls`] set up, which records its exit.
struct RecordingScope {
    name: String,
    exits: Arc<Mutex<Vec<String>>>,
}

impl PluginScope for RecordingScope {
    fn exit(self: Box<Self>) -> Result<(), String> {
        lock(&self.exits).push(format!("exit {}", self.name));
        Ok(())
    }
}

/// An action that went well, with a secret in its reply.
fn ended() -> ActionEnd {
    ActionEnd {
        ok: true,
        error: String::new(),
        made: Made::Handle(Some(Item::new("カード-7", "kanban:カード-7"))),
        duration: Duration::from_millis(40),
        secrets: ["tok-ü".to_owned()].into_iter().collect(),
    }
}

/// The plugin actions of a trigger child, serving [`SERVED`] alone; each call and each scope is
/// recorded.
#[derive(Default)]
struct RecordingActions {
    seen: Arc<Mutex<Vec<String>>>,
}

impl PluginActions for RecordingActions {
    fn serves(&self, install: &str) -> bool {
        install == SERVED
    }

    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        lock(&self.seen).push(format!("call {install}.{action} {args:?}"));
        Ok(ended())
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        lock(&self.seen).push(format!("enter {install}.{withable} {args:?}"));
        Ok(Box::new(RecordingScope {
            name: format!("{install}.{withable}"),
            exits: Arc::clone(&self.seen),
        }))
    }
}

/// What a plugin call or scope was run with.
#[derive(Debug, PartialEq, Eq)]
struct CallSeen {
    what: String,
    working_dir: PathBuf,
    run_token: String,
    trace_node: Option<u64>,
    env: BTreeMap<String, String>,
    backing_store: BackingStore,
}

/// The plugin calls of the parent: each is recorded with the context it ran in, and each scope
/// records its exit.
#[derive(Default)]
struct RecordingCalls {
    seen: Mutex<Vec<CallSeen>>,
    exits: Arc<Mutex<Vec<String>>>,
}

impl RecordingCalls {
    fn record(&self, what: String, ctx: &RunContext) {
        lock(&self.seen).push(CallSeen {
            what,
            working_dir: ctx.working_dir.clone(),
            run_token: ctx.run_token.as_str().to_owned(),
            trace_node: ctx.trace_node,
            env: ctx.extra_env.clone(),
            backing_store: ctx.backing_store.clone(),
        });
    }
}

impl PluginCalls for RecordingCalls {
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        self.record(format!("call {install}.{action} {args:?}"), ctx);
        Ok(ended())
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        self.record(format!("enter {install}.{withable} {args:?}"), ctx);
        Ok(Box::new(RecordingScope {
            name: format!("{install}.{withable}"),
            exits: Arc::clone(&self.exits),
        }))
    }
}

/// A worker that records each task and finishes it.
#[derive(Default)]
struct ScriptedWorker {
    seen: Mutex<Vec<WorkerTask>>,
}

impl Worker for ScriptedWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        lock(&self.seen).push(task.clone());
        Ok(RunOutcome::finished())
    }
}

// ---- the rig a scope is served in -----------------------------------------------------

/// The handles a scope is served over, each a recorder, and the context stamped with them.
struct Rig {
    reporter: Arc<RecordingReporter>,
    trace: Arc<RecordingTrace>,
    log: Arc<RecordingSink>,
    capture: Arc<RecordingSink>,
    control: Mutex<Receiver<ControlRequest>>,
    actions: Arc<RecordingActions>,
    calls: RecordingCalls,
    registry: Arc<QueueRegistry>,
    worker: ScriptedWorker,
    clock: FakeClock,
    ctx: RunContext,
}

impl Rig {
    /// A rig whose scope's own trace node is `own`, serving a daemon of the service `db`.
    fn new(own: Option<u64>) -> Self {
        let reporter = Arc::new(RecordingReporter::default());
        lock(&reporter.typed).push_back("Zoë".to_owned());
        let trace = Arc::new(RecordingTrace::default());
        let log = RecordingSink::shared();
        let capture = RecordingSink::shared();
        let actions = Arc::new(RecordingActions::default());
        let (sender, control) = control_channel();
        let roster = Roster::default();
        roster.insert("db".to_owned());
        let mut ctx = RunContext::new("/work/プロジェクト", "/scratch/run1", RunToken::new("run1"))
            .with_report(ReportHandle::new(
                Arc::clone(&reporter) as Arc<dyn Reporter>,
                "svc",
            ))
            .with_trace(TraceHandle::new(
                Arc::clone(&trace) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(EpochLogClock),
            ))
            .with_control(ControlHandle::new(sender, roster))
            .with_inbox(crate::inbox::Inbox::attached())
            .with_service("svc");
        ctx.trace_node = own;
        ctx.log = Arc::clone(&log) as Arc<dyn LogSink>;
        ctx.captured_output = Some(CapturedOutput {
            sink: Arc::clone(&capture) as Arc<dyn LogSink>,
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        });
        ctx.actions = ActionHandle::new(Arc::clone(&actions) as Arc<dyn PluginActions>);
        Self {
            reporter,
            trace,
            log,
            capture,
            control: Mutex::new(control),
            actions,
            calls: RecordingCalls::default(),
            registry: QueueRegistry::new(),
            worker: ScriptedWorker::default(),
            clock: FakeClock::new([]),
            ctx,
        }
    }

    /// A server over the rig's parent handles, with the lanes only when `lanes` is true.
    fn server(&self, lanes: bool) -> JailServer<'_> {
        JailServer::new(
            &self.worker,
            &self.calls,
            lanes.then_some(&*self.registry as &dyn crate::queue::LaneHost),
            &self.clock,
        )
    }

    /// Serves `start` to a jail that runs `script`, and gives what the serve returned with what
    /// the script did. A script that ends without the jail being done leaves its link to drop,
    /// which fails the serve.
    fn run<R>(
        &self,
        lanes: bool,
        start: &Start,
        script: impl FnOnce(&Jail) -> R,
    ) -> (Result<Done, String>, R) {
        let (daemon_end, jail_end) = MemoryLink::pair();
        let server = self.server(lanes);
        std::thread::scope(|scope| {
            let serving = scope.spawn(|| server.serve(&daemon_end, start, &self.ctx));
            let scripted = script(&Jail {
                link: jail_end,
                pending: RefCell::default(),
            });
            let outcome = serving.join().expect("the serve did not panic");
            (outcome, scripted)
        })
    }

    /// The slot of the lane [`LANE`], minted.
    fn slot(&self) -> Arc<crate::queue::QueueSlot> {
        self.registry.slot(LANE)
    }
}

/// The jail's end of the link, which a test scripts.
struct Jail {
    link: MemoryLink,
    /// The frames read while another was waited for, with the descriptors they carried.
    pending: RefCell<Vec<(Down, Vec<OwnedFd>)>>,
}

impl Jail {
    fn send(&self, up: &Up) {
        self.link.send(&encode(up)).expect("the daemon end is open");
    }

    fn event(&self, event: Event) {
        self.send(&Up::Event(event));
    }

    fn ask(&self, id: u64, ask: Ask) {
        self.send(&Up::Ask { id, ask });
    }

    fn done(&self, done: Done) {
        self.send(&Up::Done(Box::new(done)));
    }

    /// The first frame, as the daemon wrote it.
    fn start_frame(&self) -> Vec<u8> {
        self.link.recv().expect("the daemon sent the start").bytes
    }

    /// The first frame read, or already read, that `wanted` holds of, with its descriptors.
    fn pull_fds(&self, wanted: impl Fn(&Down) -> bool) -> (Down, Vec<OwnedFd>) {
        loop {
            let found = self
                .pending
                .borrow()
                .iter()
                .position(|(down, _)| wanted(down));
            if let Some(at) = found {
                return self.pending.borrow_mut().remove(at);
            }
            let frame = self
                .link
                .recv()
                .expect("the link ended while the jail waited");
            let down = decode(&frame.bytes).expect("a frame of the set");
            self.pending.borrow_mut().push((down, frame.fds));
        }
    }

    /// The first frame read, or already read, that `wanted` holds of.
    fn pull(&self, wanted: impl Fn(&Down) -> bool) -> Down {
        self.pull_fds(wanted).0
    }

    /// The reply to the request `id`.
    fn reply(&self, id: u64) -> Reply {
        self.reply_fds(id).0
    }

    /// The reply to the request `id`, with the descriptors its frame carried.
    fn reply_fds(&self, id: u64) -> (Reply, Vec<OwnedFd>) {
        match self.pull_fds(|down| matches!(down, Down::Reply { id: got, .. } if *got == id)) {
            (Down::Reply { reply, .. }, fds) => (reply, fds),
            (other, _) => panic!("a reply was wanted, not {other:?}"),
        }
    }

    /// The replies to every request of `ids`, by id.
    fn replies(&self, ids: &[u64]) -> BTreeMap<u64, Reply> {
        ids.iter().map(|&id| (id, self.reply(id))).collect()
    }

    /// Asks `ask` as the request `id` and waits for its reply.
    fn call(&self, id: u64, ask: Ask) -> Reply {
        self.ask(id, ask);
        self.reply(id)
    }

    /// Asks `ask` as the request `id` and waits for its reply, with its descriptors.
    fn call_fds(&self, id: u64, ask: Ask) -> (Reply, Vec<OwnedFd>) {
        self.ask(id, ask);
        self.reply_fds(id)
    }

    /// The next stop the daemon told of.
    fn stop(&self) -> StopKind {
        match self.pull(|down| matches!(down, Down::Stop(_))) {
            Down::Stop(kind) => kind,
            other => panic!("a stop was wanted, not {other:?}"),
        }
    }

    /// Reads until the link has ended, which it does once the daemon closes its end.
    fn until_closed(&self) {
        while self.link.recv().is_some() {}
    }
}

// ---- fixtures -------------------------------------------------------------------------

/// A value `levels` deep, past what `serde_json` reads with its own limit.
fn deep(levels: usize) -> Val {
    (0..levels).fold(Val::Str("ünï 日本".to_owned()), |inner, _| {
        Val::List(vec![inner])
    })
}

/// A `Val::Time` read from its JSON, so it holds what a run's clock reading does: `mono` is the
/// age of the reading, in whole seconds before now, or none.
fn time(mono: Option<u64>) -> Val {
    let mono = match mono {
        Some(secs) => format!("{{\"Since\":{{\"secs\":{secs},\"nanos\":0}}}}"),
        None => "null".to_owned(),
    };
    let text = format!(
        "{{\"Time\":{{\"mono\":{mono},\"unix\":1700000000,\"text\":\"2023-11-14T23:13:20+01:00\"}}}}"
    );
    serde_json::from_str(&text).expect("a time as its JSON writes it")
}

/// What agents and a conversation have spent, as the JSON of a [`Spending`] writes it.
fn spending() -> Spending {
    let text = r#"{"agents":{"写手":{"usage":{"cost":0.25,"turns":4,"tokens":1200},"duration_ms":3500}},
        "sessions":[[["写手","thread/ü-1"],{"usage":{"cost":0.125,"turns":null,"tokens":null},"duration_ms":1000}]]}"#;
    serde_json::from_str(text).expect("a spending as its JSON writes it")
}

/// Usage as the JSON of a [`Usage`] writes it.
fn usage() -> Usage {
    serde_json::from_str(r#"{"cost":0.5,"turns":3,"tokens":900}"#).expect("a usage")
}

/// A code slot with a command and a send, in a file named in unicode.
fn code() -> ir::Code {
    ir::Code {
        file: PathBuf::from("デーモン/daemon.afk"),
        name: "on_run".to_owned(),
        line: 12,
        params: Vec::new(),
        slot_params: vec![Some("実行".to_owned())],
        passed_run: true,
        body: ir::Block {
            stmts: vec![
                shell_stmt("echo ünï 日本"),
                send_stmt("写手", "Größe — prüfen"),
            ],
        },
    }
}

/// The secrets holding `texts`.
fn secrets_of(texts: &[&str]) -> Secrets {
    let mut secrets = Secrets::new();
    for text in texts {
        secrets.add(text);
    }
    secrets
}

/// A realistic start: a program of a proc, an agent, a jail, a queue, a secret and skill
/// preparation, a block with unicode locals, a deep value and a time with no monotonic reading,
/// and the context of a run that holds a place on a lane.
fn start() -> Start {
    let mut secrets = Secrets::new();
    secrets.add("hunter2-é");
    let mut frame = Frame::slot(
        PathBuf::from("デーモン/daemon.afk"),
        12,
        &[Some("実行".to_owned())],
        vec![Val::Str("Größe ✓".to_owned())],
    );
    frame.push();
    frame.declare("ünï 日本", Val::Str("ünï 日本".to_owned()));
    frame.declare("deep", deep(300));
    frame.declare("at", time(None));
    let slot = QueueRegistry::new().slot(LANE);
    let mut ctx = RunContext::new("/work/プロジェクト", "/scratch/run1", RunToken::new("run1"))
        .with_service("svc")
        .with_lane_held(HeldPlace::new(
            slot,
            "svc",
            Place::default(),
            StopToken::new(),
        ))
        .with_post_run(PostRun {
            ok: false,
            duration: Duration::from_secs(3),
            error: "falló — 失敗".to_owned(),
        })
        .with_payload(Payload::Changes(vec!["ünï/日本.rs".to_owned()]))
        .with_worktree_held(&Worktree::new(
            "/repos/prøject",
            "/tmp/wt/日本語",
            "afkd/run-é",
        ))
        .with_lock_held(std::path::Path::new("/work/ロック"));
    ctx.claim = Some("カード-7".to_owned());
    ctx.slot_values = vec![Value::Str("ünï".to_owned())];
    ctx.extra_env
        .insert("LANG".to_owned(), "de_DE.UTF-8".to_owned());
    ctx.mask.add("hunter2-é");
    ctx.control = ControlHandle::new(control_channel().0, Roster::default());
    ctx.next_session();
    ctx.next_branch_token();
    Start {
        program: Program {
            procs: vec![Workflow {
                name: "helper".to_owned(),
                namespace: String::new(),
                line: 3,
                code: Arc::new(code()),
                tools: Vec::new(),
            }],
            agents: vec![agent("写手")],
            jails: vec![(
                "strict".to_owned(),
                SandboxPolicy::new(SettingsTree::default()).named("strict"),
            )],
            queues: vec![Queue {
                name: LANE.to_owned(),
                namespace: "ops".to_owned(),
                capacity: 2,
                line: 5,
                file: PathBuf::from("daemon.afk"),
                order: 0,
            }],
            secrets,
            daemon_kinds: BTreeMap::from([(
                "@acme/echoer.echoer".to_owned(),
                BTreeMap::from([("ünï".to_owned(), Value::Str("leer — 空".to_owned()))]),
            )]),
            lanes: true,
        },
        body: StartBody::Block {
            block: code().body,
            frame,
            value_used: true,
        },
        context: ContextSnapshot::of(&ctx),
        spent: spending(),
    }
}

/// A start of a slot's code, for a scope the test only serves.
fn slot_start(ctx: &RunContext) -> Start {
    Start {
        program: Program {
            procs: Vec::new(),
            agents: Vec::new(),
            jails: Vec::new(),
            queues: Vec::new(),
            secrets: Secrets::new(),
            daemon_kinds: BTreeMap::new(),
            lanes: false,
        },
        body: StartBody::Slot(code()),
        context: ContextSnapshot::of(ctx),
        spent: Spending::default(),
    }
}

/// A done that ends on `value`, with nothing deferred.
fn done_with(value: Val) -> Done {
    Done {
        ended: Ok(Ended::Value(value)),
        usage: usage(),
        spending: spending(),
        deferred: Vec::new(),
    }
}

/// One deferred action of each verb, as the running copy and as its family.
fn every_action() -> Vec<SelfAction> {
    [
        LifecycleAction::Start,
        LifecycleAction::Stop,
        LifecycleAction::Restart,
        LifecycleAction::Trigger,
    ]
    .into_iter()
    .flat_map(|action| {
        [false, true].map(|family| SelfAction {
            action,
            name: "svc ü".to_owned(),
            family,
        })
    })
    .collect()
}

/// The frame of the call of a plugin run in another directory, under the jail's node `node`.
fn frame_in(node: Option<u64>) -> CallFrame {
    CallFrame {
        node,
        working_dir: PathBuf::from("/other/ディレクトリ"),
        run_token: "run1+9".to_owned(),
        extra_env: BTreeMap::from([("LANG".to_owned(), "de_DE.UTF-8".to_owned())]),
        sandbox: crate::sandbox::SandboxStack::default(),
        backing_store: BackingStore::new(
            vec![PathBuf::from("/repos/prøject/.git")],
            vec![PathBuf::from("/repos/prøject/.git/hooks")],
        ),
    }
}

/// A task of an agent, as the jail sends it: its trace parent is the jail's node `parent`.
fn wire_task(parent: Option<u64>, traced: bool, captured: bool) -> WireTask {
    WireTask {
        agent_name: "写手".to_owned(),
        prompt: "Größe — prüfen".to_owned(),
        trace_parent: parent,
        traced,
        captured,
        claim: Some("カード-7".to_owned()),
        service_name: Some("svc".to_owned()),
        ..WireTask::of(&WorkerTask::new(
            "写手",
            "test-worker",
            "",
            "/work/プロジェクト",
        ))
    }
}

/// Every event, with a deep value, unicode and a byte that is no UTF-8 in a line.
fn every_event() -> Vec<Event> {
    vec![
        Event::Opened {
            id: 7,
            parent: Some(0),
            kind: NodeKind::Cmd,
            label: "echo ünï 日本".to_owned(),
            detail: String::new(),
        },
        Event::Closed {
            id: 7,
            status: NodeStatus::Killed,
            elapsed_ms: 12,
            out: Some(OutSize::Diff {
                added: 3,
                removed: 1,
            }),
            cost: Some(0.1),
            turns: Some(2),
            tokens: Some(900),
        },
        Event::Failed {
            id: Some(7),
            error: "fehlgeschlagen — 失敗".to_owned(),
        },
        Event::Relabeled {
            id: 7,
            label: "echo (2)".to_owned(),
        },
        Event::Said {
            parent: None,
            text: "héllo".to_owned(),
        },
        Event::Report(ReportEvent::StepEntered {
            breadcrumb: "▶ 写手".to_owned(),
        }),
        Event::Report(ReportEvent::AgentFinished {
            turns: Some(2),
            tokens: None,
            cost: Some(0.5),
        }),
        Event::Report(ReportEvent::RunQueueWaiting {
            queue: LANE.to_owned(),
        }),
        Event::Report(ReportEvent::RunQueueEntered),
        Event::Report(ReportEvent::ServiceError {
            reason: "kaputt".to_owned(),
        }),
        Event::Log {
            stream: LogStream::Stderr,
            line: vec![b'[', 0xff, b']', b'\n'],
            node: Some(7),
        },
        Event::Captured {
            stream: LogStream::Stdout,
            line: "日本\n".as_bytes().to_vec(),
            node: None,
        },
        Event::Output {
            stream: LogStream::Stderr,
            line: "[svc] 日本\n".as_bytes().to_vec(),
            node: Some(7),
        },
        Event::Mask(secrets_of(&["hunter2-é"])),
        Event::StepAside { place: 1 },
        Event::Deferred(every_action()),
    ]
}

/// Every ask, each of a kind once.
fn every_ask(ctx: &RunContext) -> Vec<Ask> {
    let args = vec![
        (None, Value::Str("ü".to_owned())),
        (Some("名前".to_owned()), Value::Int(3)),
    ];
    vec![
        Ask::Machine,
        Ask::ReadLine {
            prompt: "Name? ".to_owned(),
        },
        Ask::TryWriteLine {
            stream: LogStream::Stdout,
            line: b"hi\n".to_vec(),
            node: Some(7),
        },
        Ask::Take {
            lane: LANE.to_owned(),
            member: "svc".to_owned(),
            place: Place::default(),
            node: Some(0),
        },
        Ask::Leave {
            place: 1,
            signal: Signal::Fault("kaputt".to_owned()),
        },
        Ask::StepBack { place: 1 },
        Ask::Lifecycle {
            action: LifecycleAction::Restart,
            name: "db".to_owned(),
            wait: true,
            timeout: Duration::from_secs(600),
        },
        Ask::IsStopping,
        Ask::Quit,
        Ask::Reload,
        Ask::SetCapacity {
            queue: LANE.to_owned(),
            capacity: 3,
        },
        Ask::GetCapacity {
            queue: LANE.to_owned(),
        },
        Ask::NextBranch,
        Ask::NextSession,
        Ask::DrainInbox,
        Ask::TriggerServes {
            install: SERVED.to_owned(),
        },
        Ask::TriggerCall {
            install: SERVED.to_owned(),
            action: "move".to_owned(),
            args: args.clone(),
        },
        Ask::TriggerEnter {
            install: SERVED.to_owned(),
            withable: "lock".to_owned(),
            args: args.clone(),
        },
        Ask::TriggerExit { scope: 1 },
        Ask::PluginCall {
            install: OTHER.to_owned(),
            action: "ping".to_owned(),
            args: args.clone(),
            frame: CallFrame::of(ctx, Some(7)),
        },
        Ask::PluginEnter {
            install: OTHER.to_owned(),
            withable: "jail".to_owned(),
            args,
            frame: frame_in(None),
        },
        Ask::PluginExit { scope: 2 },
        Ask::Worker(Box::new(wire_task(Some(8), true, false))),
        Ask::DaemonCall(DaemonRequest::Lifecycle {
            action: LifecycleAction::Stop,
            service: "db".to_owned(),
            wait: true,
            timeout: Duration::from_secs(30),
        }),
        Ask::LeafEnter {
            token: "run1+2/ü".to_owned(),
            memory: Some(64 << 20),
            swap: None,
        },
        Ask::LeafLeft { leaf: 3 },
        Ask::LeafReleased { leaf: 3 },
        Ask::StageSkills {
            worker_kind: "claude".to_owned(),
            skills: vec!["@afkd/kanban/kanban".to_owned(), "技能/ü".to_owned()],
        },
    ]
}

/// Every reply, each of a kind once, and each outcome of a lifecycle command.
fn every_reply() -> Vec<Reply> {
    let mut replies = vec![
        Reply::Text(Some("Zoë".to_owned())),
        Reply::Text(None),
        Reply::Written(Err("a closed pipe".to_owned())),
        Reply::Taken(Some(1)),
        Reply::Taken(None),
        Reply::Ack,
        Reply::Stepped {
            held: true,
            waited: true,
        },
        Reply::Flag(true),
        Reply::Requested(Err("the daemon is shutting down".to_owned())),
        Reply::Capacity(Some(3)),
        Reply::Capacity(None),
        Reply::Token("run1+3".to_owned()),
        Reply::Count(2),
        Reply::Messages(vec!["first — 最初".to_owned()]),
        Reply::Action(Ok(ended())),
        Reply::Action(Err("no plugin".to_owned())),
        Reply::Scope(Ok(4)),
        Reply::Scope(Err("refused".to_owned())),
        Reply::Exited(Ok(())),
        Reply::Ran(Ok(RunOutcome::finished())),
        Reply::Ran(Err(WorkerError::Unavailable("kein Anbieter".to_owned()))),
        Reply::Ran(Err(WorkerError::MockExhausted)),
        Reply::Daemon(Ok(Some(3))),
        Reply::Daemon(Err("afkd.stop: this run reaches no daemon".to_owned())),
        Reply::Lifecycle(None),
        Reply::Leaf(Ok(Some(4))),
        Reply::Leaf(Ok(None)),
        Reply::Leaf(Err("a jail here sets a memory ceiling".to_owned())),
        Reply::Left(Ok(Some(64 << 20))),
        Reply::Left(Ok(None)),
        Reply::Left(Err("unknown leaf 9".to_owned())),
        Reply::Released(Ok(())),
        Reply::Released(Err("unknown leaf 9".to_owned())),
        Reply::Staged(Some(PathBuf::from("/scratch/run1/zoë/claude-plugin"))),
        Reply::Staged(None),
    ];
    replies.extend(
        [
            LifecycleOutcome::Completed,
            LifecycleOutcome::NoOp,
            LifecycleOutcome::Superseded,
            LifecycleOutcome::Interrupted,
            LifecycleOutcome::Undelivered,
            LifecycleOutcome::TimedOut,
            LifecycleOutcome::Refused,
        ]
        .map(|outcome| Reply::Lifecycle(Some(outcome))),
    );
    replies
}

/// A fault the way a located failure is made.
fn fault() -> crate::eval::Fault {
    Frame::new(PathBuf::from("デーモン/daemon.afk"), 4).fault("boom — 失敗")
}

/// Asserts that `message` encodes to a frame that decodes to a message that encodes to the
/// same frame.
fn assert_round_trips<T: Serialize + DeserializeOwned + std::fmt::Debug>(message: &T) {
    let frame = encode(message);
    let back: T = decode(&frame).unwrap_or_else(|why| panic!("{message:?}: {why}"));
    assert_eq!(encode(&back), frame, "{message:?}");
}

// ---- the messages ---------------------------------------------------------------------

#[test]
fn a_start_and_every_message_round_trip_to_the_same_bytes() {
    let ctx = Rig::new(Some(40)).ctx;
    assert_round_trips(&Down::Start(Box::new(start())));
    for event in every_event() {
        assert_round_trips(&Up::Event(event));
    }
    for (id, ask) in (1..).zip(every_ask(&ctx)) {
        assert_round_trips(&Up::Ask { id, ask });
    }
    for (id, reply) in (1..).zip(every_reply()) {
        assert_round_trips(&Down::Reply { id, reply });
    }
    for kind in [StopKind::WindDown, StopKind::Abandon] {
        assert_round_trips(&Down::Stop(kind));
    }
    let ends = [
        Ok(Ended::Value(deep(300))),
        Ok(Ended::Ctl(Ctl::Return(Some(deep(300))))),
        Ok(Ended::Ctl(Ctl::Next)),
        Ok(Ended::Ctl(Ctl::Break)),
        Ok(Ended::Ctl(Ctl::Continue)),
        Err(fault()),
    ];
    for ended in ends {
        assert_round_trips(&Up::Done(Box::new(Done {
            ended,
            usage: usage(),
            spending: spending(),
            deferred: every_action(),
        })));
    }
}

#[test]
fn a_start_decodes_to_what_it_carried() {
    let frame = encode(&Down::Start(Box::new(start())));
    let Down::Start(read) = decode(&frame).unwrap() else {
        panic!("a start decodes to a start");
    };
    let StartBody::Block {
        block,
        frame,
        value_used,
    } = read.body
    else {
        panic!("a block decodes to a block");
    };
    assert!(value_used);
    assert_eq!(block, code().body);
    assert_eq!(
        frame.get("ünï 日本"),
        Some(&Val::Str("ünï 日本".to_owned()))
    );
    assert_eq!(frame.get("deep"), Some(&deep(300)));
    assert_eq!(frame.get("at"), Some(&time(None)));
    assert_eq!(read.program.queues[0].name, LANE);
    assert_eq!(read.program.agents[0].name, "写手");
    assert!(read.program.secrets.contains("hunter2-é"));
    assert_eq!(read.context.lanes, [(1, LANE.to_owned(), false)]);
    assert_eq!(read.context.service.as_deref(), Some("svc"));
    assert_eq!(read.context.claim.as_deref(), Some("カード-7"));
    assert_eq!((read.context.branch_seq, read.context.session_seq), (1, 1));
    assert!(read.context.mask.contains("hunter2-é"));
    assert!(read.context.control && !read.context.inbox && read.context.capture.is_none());
    assert_eq!(read.context.worktrees.len(), 1);
    assert_eq!(read.context.locks, [PathBuf::from("/work/ロック")]);
    assert_eq!(read.program.daemon_kinds.len(), 1);
    assert!(read.program.lanes);
}

#[test]
fn a_snapshot_round_trips_a_multibyte_capture_prefix() {
    let rig = Rig::new(None);
    let prefix = "[日本 ✓]  ".as_bytes();
    let mut ctx = rig.ctx.clone();
    ctx.captured_output = Some(CapturedOutput {
        sink: Arc::clone(&rig.capture) as Arc<dyn LogSink>,
        prefix: Arc::from(prefix),
        node: None,
    });
    let frame = encode(&Down::Start(Box::new(slot_start(&ctx))));
    let Down::Start(read) = decode(&frame).unwrap() else {
        panic!("a start decodes to a start");
    };
    assert_eq!(read.context.capture.as_deref(), Some(prefix));
    // A context with none says none.
    ctx.captured_output = None;
    assert_eq!(ContextSnapshot::of(&ctx).capture, None);
}

#[test]
fn a_snapshot_names_every_path_absolutely() {
    let cwd = std::env::current_dir().unwrap();
    let mut ctx = Rig::new(None).ctx;
    ctx.working_dir = PathBuf::from("./.afkd/worktrees/wörker/261018-073511");
    ctx.scratch_dir = PathBuf::from("./scratch/日本");
    ctx.locks_held = vec![
        PathBuf::from("./日本.lock"),
        PathBuf::from("/work/held.lock"),
    ];
    let snapshot = ContextSnapshot::of(&ctx);
    assert_eq!(
        snapshot.working_dir,
        cwd.join("./.afkd/worktrees/wörker/261018-073511")
    );
    assert_eq!(snapshot.scratch_dir, cwd.join("./scratch/日本"));
    assert_eq!(
        snapshot.locks,
        vec![cwd.join("./日本.lock"), PathBuf::from("/work/held.lock")]
    );
    // A path that is absolute already passes through unchanged.
    ctx.working_dir = PathBuf::from("/work");
    ctx.scratch_dir = PathBuf::from("/work/scratch");
    let snapshot = ContextSnapshot::of(&ctx);
    assert_eq!(snapshot.working_dir, PathBuf::from("/work"));
    assert_eq!(snapshot.scratch_dir, PathBuf::from("/work/scratch"));
}

#[test]
fn a_message_prints_neither_an_environments_values_nor_a_secrets_text() {
    const VALUE: &str = "env-value-7f3a";
    const SECRET: &str = "mask-text-9c1e";
    let env = BTreeMap::from([("API_KEY".to_owned(), VALUE.to_owned())]);
    let mut ctx = Rig::new(None).ctx;
    ctx.extra_env = env.clone();
    let mut begun = start();
    begun.context.extra_env = env.clone();
    let task = WorkerTask {
        extra_env: env,
        ..WorkerTask::new("写手", "claude", "do it", "/work")
    };
    let shown = [
        format!("{:?}", CallFrame::of(&ctx, None)),
        format!("{:?}", ContextSnapshot::of(&ctx)),
        format!("{:?}", Ask::Worker(Box::new(WireTask::of(&task)))),
        format!("{:?}", Down::Start(Box::new(begun))),
        format!("{:?}", Up::Event(Event::Mask(secrets_of(&[SECRET])))),
    ];
    for text in &shown {
        assert!(!text.contains(VALUE), "{text}");
        assert!(!text.contains(SECRET), "{text}");
    }
    assert!(shown[0].contains("API_KEY"), "{}", shown[0]);
    assert!(shown[2].contains("API_KEY"), "{}", shown[2]);
}

#[test]
fn a_time_with_a_monotonic_reading_comes_back_within_a_second_of_it() {
    let sent = time(Some(5));
    let read: Val = decode(&encode(&sent)).unwrap();
    let (Val::Time(sent), Val::Time(read)) = (sent, read) else {
        panic!("a time decodes to a time");
    };
    assert_eq!((read.unix, &read.text), (sent.unix, &sent.text));
    let (sent, read) = (sent.mono.unwrap(), read.mono.unwrap());
    let apart = sent.max(read).duration_since(sent.min(read));
    assert!(apart < Duration::from_secs(1), "{apart:?} apart");
}

#[test]
fn a_frame_decodes_a_value_nested_past_serde_jsons_limit() {
    let value = deep(300);
    let frame = encode(&value);
    assert!(
        serde_json::from_slice::<Val>(&frame).is_err(),
        "serde_json's own limit refuses it"
    );
    assert_eq!(decode::<Val>(&frame).unwrap(), value);
}

#[test]
fn a_frame_is_read_whole_and_as_one_message() {
    let frame = encode(&Down::Stop(StopKind::Abandon));
    for foreign in [
        b"".to_vec(),
        b"not json".to_vec(),
        br#"{"Mystery":{"x":1}}"#.to_vec(),
        [frame.as_slice(), b" x"].concat(),
        [frame.as_slice(), &frame].concat(),
    ] {
        assert!(
            decode::<Down>(&foreign).is_err(),
            "{}",
            String::from_utf8_lossy(&foreign)
        );
    }
    assert!(decode::<Down>(&[frame.as_slice(), b" \n"].concat()).is_ok());
}

#[test]
fn a_memory_link_moves_frames_in_order_and_ends_when_the_far_end_closes() {
    let (a, b) = MemoryLink::pair();
    a.send(b"one").unwrap();
    a.send(b"two").unwrap();
    b.send(b"back").unwrap();
    assert_eq!(b.recv().map(|f| f.bytes).as_deref(), Some(&b"one"[..]));
    assert_eq!(b.recv().map(|f| f.bytes).as_deref(), Some(&b"two"[..]));
    assert_eq!(a.recv().map(|f| f.bytes).as_deref(), Some(&b"back"[..]));
    a.close();
    a.close();
    assert!(a.send(b"late").is_err(), "a closed link sends nothing");
    assert!(b.recv().is_none(), "the far end sees it end");
    assert!(b.send(b"still open").is_ok(), "the other direction is open");
}

#[test]
fn a_memory_link_hands_the_far_end_the_descriptors_a_frame_was_sent_with() {
    use std::io::{Read, Write};

    let (a, b) = MemoryLink::pair();
    let (read, write) = std::io::pipe().expect("a pipe");
    a.send_fds(b"with a pipe", vec![OwnedFd::from(write)])
        .unwrap();
    a.send(b"without").unwrap();
    let frame = b.recv().expect("the frame arrives");
    assert_eq!(frame.bytes, b"with a pipe");
    let [fd] = <[OwnedFd; 1]>::try_from(frame.fds).expect("its one descriptor");
    // The far end writes through the descriptor it was handed; the pipe's read end hears it.
    let mut writer = std::fs::File::from(fd);
    writer.write_all(b"through").unwrap();
    drop(writer);
    let mut heard = String::new();
    std::fs::File::from(OwnedFd::from(read))
        .read_to_string(&mut heard)
        .unwrap();
    assert_eq!(heard, "through");
    assert!(b.recv().expect("the next frame").fds.is_empty());
}

// ---- a scripted jail ------------------------------------------------------------------

/// A scripted jail sends every event and every ask, and each reaches the handle it is for with
/// the nodes it names remapped, and each request gets its reply.
fn scripted_jail_reaches_every_handle(own: Option<u64>) {
    let rig = Rig::new(own);
    rig.ctx.inbox.push("first — 最初");
    rig.ctx.inbox.push("second");
    let start = slot_start(&rig.ctx);
    let slot = rig.slot();
    // The real handle numbers the nodes the jail opens from 1.
    let (first, second) = (1, 2);
    let (served, ()) = rig.run(true, &start, |jail| {
        let frame = jail.start_frame();
        let down: Down = decode(&frame).unwrap();
        assert!(matches!(down, Down::Start(_)), "{down:?}");
        assert_eq!(encode(&down), frame, "the start is written as a Down");

        // Events: nodes opened under the scope's own and under each other.
        jail.event(Event::Opened {
            id: 7,
            parent: Some(0),
            kind: NodeKind::Cmd,
            label: "echo ünï 日本".to_owned(),
            detail: String::new(),
        });
        jail.event(Event::Opened {
            id: 8,
            parent: Some(7),
            kind: NodeKind::Agent,
            label: "写手".to_owned(),
            detail: "Größe…".to_owned(),
        });
        jail.event(Event::Said {
            parent: Some(8),
            text: "héllo".to_owned(),
        });
        jail.event(Event::Said {
            parent: Some(0),
            text: "on the scope".to_owned(),
        });
        jail.event(Event::Relabeled {
            id: 7,
            label: "echo (2)".to_owned(),
        });
        jail.event(Event::Failed {
            id: Some(8),
            error: "boom".to_owned(),
        });
        jail.event(Event::Failed {
            id: Some(0),
            error: "on the scope".to_owned(),
        });
        jail.event(Event::Failed {
            id: None,
            error: "on the run".to_owned(),
        });
        jail.event(Event::Closed {
            id: 8,
            status: NodeStatus::Ok,
            elapsed_ms: 12,
            out: Some(OutSize::Lines(3)),
            cost: Some(0.5),
            turns: Some(2),
            tokens: Some(900),
        });
        for report in [
            ReportEvent::StepEntered {
                breadcrumb: "▶ 写手".to_owned(),
            },
            ReportEvent::AgentFinished {
                turns: Some(2),
                tokens: Some(900),
                cost: Some(0.5),
            },
            ReportEvent::RunQueueWaiting {
                queue: LANE.to_owned(),
            },
            ReportEvent::RunQueueEntered,
            ReportEvent::ServiceError {
                reason: "kaputt".to_owned(),
            },
        ] {
            jail.event(Event::Report(report));
        }
        for (stream, line, node) in [
            (
                LogStream::Stdout,
                "[svc] eins\n".as_bytes().to_vec(),
                Some(7),
            ),
            (LogStream::Stderr, vec![b'[', 0xff, b']', b'\n'], Some(0)),
            (LogStream::Stdout, b"[svc] none\n".to_vec(), None),
        ] {
            jail.event(Event::Log { stream, line, node });
        }
        jail.event(Event::Captured {
            stream: LogStream::Stderr,
            line: vec![0xff, b'\n'],
            node: Some(8),
        });
        jail.event(Event::Mask(secrets_of(&["s3cr3t-ü"])));
        jail.event(Event::Deferred(vec![
            SelfAction {
                action: LifecycleAction::Restart,
                name: "svc".to_owned(),
                family: false,
            },
            SelfAction {
                action: LifecycleAction::Stop,
                name: "svc".to_owned(),
                family: true,
            },
        ]));

        // Asks that need no other: each is answered on a thread of its own.
        let ten = Duration::from_secs(600);
        let asks = [
            (1, Ask::Machine),
            (
                2,
                Ask::ReadLine {
                    prompt: "Name? ".to_owned(),
                },
            ),
            (
                3,
                Ask::TryWriteLine {
                    stream: LogStream::Stdout,
                    line: b"hi\n".to_vec(),
                    node: Some(8),
                },
            ),
            (4, Ask::IsStopping),
            (5, Ask::Quit),
            (6, Ask::Reload),
            (
                7,
                Ask::SetCapacity {
                    queue: LANE.to_owned(),
                    capacity: 3,
                },
            ),
            (8, Ask::NextBranch),
            (9, Ask::NextBranch),
            (10, Ask::NextSession),
            (11, Ask::DrainInbox),
            (
                12,
                Ask::TriggerServes {
                    install: SERVED.to_owned(),
                },
            ),
            (
                13,
                Ask::TriggerServes {
                    install: OTHER.to_owned(),
                },
            ),
            (
                14,
                Ask::Lifecycle {
                    action: LifecycleAction::Start,
                    name: "db".to_owned(),
                    wait: false,
                    timeout: ten,
                },
            ),
            (
                15,
                Ask::Lifecycle {
                    action: LifecycleAction::Stop,
                    name: "ghost".to_owned(),
                    wait: false,
                    timeout: ten,
                },
            ),
            (
                16,
                Ask::GetCapacity {
                    queue: "never minted".to_owned(),
                },
            ),
        ];
        let ids: Vec<u64> = asks.iter().map(|(id, _)| *id).collect();
        for (id, ask) in asks {
            jail.ask(id, ask);
        }
        let replies = jail.replies(&ids);
        let shown = |id: u64| format!("{:?}", replies[&id]);
        assert_eq!(shown(1), r#"Text(Some("orion"))"#);
        assert_eq!(shown(2), r#"Text(Some("Zoë"))"#);
        assert_eq!(shown(3), "Written(Ok(()))");
        assert_eq!(shown(4), "Flag(false)");
        assert_eq!(shown(5), "Requested(Ok(()))");
        assert_eq!(shown(6), r#"Requested(Err("the daemon is shutting down"))"#);
        assert_eq!(shown(7), "Ack");
        let mut tokens = [shown(8), shown(9)];
        tokens.sort();
        assert_eq!(tokens, [r#"Token("run1+1")"#, r#"Token("run1+2")"#]);
        assert_eq!(shown(10), "Count(1)");
        assert_eq!(shown(11), r#"Messages(["first — 最初", "second"])"#);
        assert_eq!(shown(12), "Flag(true)");
        assert_eq!(shown(13), "Flag(false)");
        assert_eq!(shown(14), "Lifecycle(None)");
        assert_eq!(shown(15), "Lifecycle(Some(NoOp))");
        assert_eq!(shown(16), "Capacity(None)");
        assert_eq!(
            format!("{:?}", jail.call(17, Ask::DrainInbox)),
            "Messages([])",
            "the inbox gives each message once"
        );

        // A place on a lane: taken, stepped aside from, stepped back to, and left.
        let taken = jail.call(
            18,
            Ask::Take {
                lane: LANE.to_owned(),
                member: "svc".to_owned(),
                place: Place::default(),
                node: Some(8),
            },
        );
        assert_eq!(format!("{taken:?}"), "Taken(Some(1))");
        assert_eq!(slot.held(), 1, "the place is held in the daemon");
        jail.event(Event::StepAside { place: 1 });
        // A reply to a later ask means the step aside, which came first, is applied.
        assert_eq!(format!("{:?}", jail.call(19, Ask::NextSession)), "Count(2)");
        assert_eq!(slot.held(), 0, "stepping aside gave the place back");
        let back = jail.call(20, Ask::StepBack { place: 1 });
        assert_eq!(format!("{back:?}"), "Stepped { held: true, waited: false }");
        assert_eq!(slot.held(), 1, "stepping back took it again");
        assert_eq!(
            format!(
                "{:?}",
                jail.call(
                    21,
                    Ask::GetCapacity {
                        queue: LANE.to_owned()
                    }
                )
            ),
            "Capacity(Some(1))"
        );
        let left = jail.call(
            22,
            Ask::Leave {
                place: 1,
                signal: Signal::Proceed,
            },
        );
        assert_eq!(format!("{left:?}"), "Ack");
        assert_eq!(
            slot.held(),
            0,
            "the leave was answered once the place was released"
        );

        // The trigger child's plugin and another plugin's calls and scopes.
        let args = vec![(None, Value::Str("ü".to_owned()))];
        let called = jail.call(
            23,
            Ask::TriggerCall {
                install: SERVED.to_owned(),
                action: "move".to_owned(),
                args: args.clone(),
            },
        );
        assert!(
            matches!(called, Reply::Action(Ok(ref end)) if end.ok),
            "{called:?}"
        );
        let entered = jail.call(
            24,
            Ask::TriggerEnter {
                install: SERVED.to_owned(),
                withable: "lock".to_owned(),
                args: args.clone(),
            },
        );
        assert_eq!(format!("{entered:?}"), "Scope(Ok(1))");
        let exited = jail.call(25, Ask::TriggerExit { scope: 1 });
        assert_eq!(format!("{exited:?}"), "Exited(Ok(()))");
        let called = jail.call(
            26,
            Ask::PluginCall {
                install: OTHER.to_owned(),
                action: "ping".to_owned(),
                args: args.clone(),
                frame: frame_in(Some(7)),
            },
        );
        assert!(
            matches!(called, Reply::Action(Ok(ref end)) if end.ok),
            "{called:?}"
        );
        let entered = jail.call(
            27,
            Ask::PluginEnter {
                install: OTHER.to_owned(),
                withable: "jail".to_owned(),
                args,
                frame: frame_in(Some(0)),
            },
        );
        assert_eq!(format!("{entered:?}"), "Scope(Ok(2))");
        let exited = jail.call(28, Ask::PluginExit { scope: 2 });
        assert_eq!(format!("{exited:?}"), "Exited(Ok(()))");

        // The worker, with and without the handles of the run.
        for (id, task) in [
            (29, wire_task(Some(8), true, true)),
            (30, wire_task(Some(0), false, false)),
        ] {
            let ran = jail.call(id, Ask::Worker(Box::new(task)));
            assert!(
                matches!(ran, Reply::Ran(Ok(RunOutcome::Finished { .. }))),
                "{ran:?}"
            );
        }

        // The stop of the run, wound down and then cancelled, is told to the jail.
        rig.ctx.stop.wind_down();
        assert_eq!(jail.stop(), StopKind::WindDown);
        assert_eq!(
            format!("{:?}", jail.call(31, Ask::IsStopping)),
            "Flag(true)"
        );
        rig.ctx.stop.stop();
        assert_eq!(jail.stop(), StopKind::Abandon);

        jail.done(Done {
            deferred: vec![SelfAction {
                action: LifecycleAction::Trigger,
                name: "svc".to_owned(),
                family: false,
            }],
            ..done_with(Val::Int(7))
        });
    });

    // Done is what the jail ended on, with what it deferred left for the caller.
    let done = served.unwrap();
    assert!(
        matches!(done.ended, Ok(Ended::Value(Val::Int(7)))),
        "{:?}",
        done.ended
    );
    assert_eq!(done.deferred.len(), 1);

    // The trace: ids are the ones the real handle gave, and 0 is the scope's own node.
    assert_eq!(
        rig.trace.lines(),
        [
            format!("opened {first} {own:?} Cmd echo ünï 日本 | "),
            format!("opened {second} Some({first}) Agent 写手 | Größe…"),
            format!("said Some({second}) héllo"),
            format!("said {own:?} on the scope"),
            format!("relabeled {first} echo (2)"),
            format!("failed Some({second}) boom"),
            format!("failed {own:?} on the scope"),
            "failed None on the run".to_owned(),
            format!("closed {second} Ok 12 Some(Lines(3)) Some(0.5) Some(2) Some(900)"),
            // The jail was done with this node still open, which is closed as killed.
            format!("closed {first} Killed 0 None None None None"),
        ],
        "the trace of a scope whose own node is {own:?}"
    );

    // The observer, the log and the capture, each line tagged with the node mapped.
    let reported = rig.reporter.events();
    assert_eq!(
        reported[..5],
        [
            "step:svc:▶ 写手",
            "agent:svc:Some(2):Some(900):Some(0.5)",
            "queued:svc:ops/重い",
            "entered:svc",
            "error:svc:kaputt",
        ]
    );
    for ask in [
        "read:svc:Name? ",
        "quit:svc",
        "reload:svc",
        "capacity:svc:ops/重い:3",
    ] {
        assert!(
            reported.iter().any(|event| event == ask),
            "{ask} in {reported:?}"
        );
    }
    let record = |stream, line: &[u8], node| Recorded {
        stream,
        line: line.to_vec(),
        node,
    };
    assert_eq!(
        rig.log.records(),
        [
            record(LogStream::Stdout, "[svc] eins\n".as_bytes(), Some(first)),
            record(LogStream::Stderr, &[b'[', 0xff, b']', b'\n'], own),
            record(LogStream::Stdout, b"[svc] none\n", None),
            record(LogStream::Stdout, b"hi\n", Some(second)),
        ]
    );
    assert_eq!(
        rig.capture.records(),
        [record(LogStream::Stderr, &[0xff, b'\n'], Some(second))]
    );
    assert_eq!(
        rig.ctx.mask.mask("a s3cr3t-ü b"),
        "a *** b",
        "a secret the jail met is masked in the daemon"
    );

    // The control channel: the deferred actions, then the lifecycle command that was sent.
    let sent: Vec<String> = lock(&rig.control)
        .try_iter()
        .map(|request| format!("{:?} {:?}", request.command, request.scope))
        .collect();
    assert_eq!(
        sent,
        [
            r#"Restart { name: "svc" } One"#.to_owned(),
            r#"Stop("svc") Family"#.to_owned(),
            r#"Start { name: "db", recipe: None } Family"#.to_owned(),
        ]
    );

    // The trigger's plugin, the other plugin's calls with the frames' contexts, and the worker.
    let arg = r#"[(None, Str("ü"))]"#;
    assert_eq!(
        *lock(&rig.actions.seen),
        [
            format!("call {SERVED}.move {arg}"),
            format!("enter {SERVED}.lock {arg}"),
            format!("exit {SERVED}.lock"),
        ]
    );
    let frame = frame_in(None);
    let seen = |what: &str, node| CallSeen {
        what: format!(
            "{what} {OTHER}.{} {arg}",
            if what == "call" { "ping" } else { "jail" }
        ),
        working_dir: frame.working_dir.clone(),
        run_token: frame.run_token.clone(),
        trace_node: node,
        env: frame.extra_env.clone(),
        backing_store: frame.backing_store.clone(),
    };
    assert_eq!(
        *lock(&rig.calls.seen),
        [seen("call", Some(first)), seen("enter", own)]
    );
    assert_eq!(*lock(&rig.calls.exits), [format!("exit {OTHER}.jail")]);
    let tasks = lock(&rig.worker.seen);
    assert_eq!(tasks.len(), 2);
    let ids: Vec<_> = tasks
        .iter()
        .map(|task| (task.trace.is_some(), task.trace_parent))
        .collect();
    assert!(ids.contains(&(true, Some(second))), "{ids:?}");
    assert!(ids.contains(&(false, own)), "{ids:?}");
    for task in tasks.iter() {
        assert_eq!(task.agent_name, "写手");
        assert_eq!(task.prompt, "Größe — prüfen");
        assert_eq!(task.claim.as_deref(), Some("カード-7"));
        assert_eq!(
            task.inbox, rig.ctx.inbox,
            "the task carries the run's inbox"
        );
        match task.trace_parent {
            parent if parent == Some(second) => {
                assert_eq!(
                    task.log_capture.as_ref().map(|c| c.node),
                    Some(Some(second))
                );
                assert_eq!(task.trace, Some(rig.ctx.trace.clone()));
            }
            _ => assert!(task.log_capture.is_none() && task.trace.is_none()),
        }
    }
    assert_eq!(slot.held(), 0, "no place is left held");
}

#[test]
fn a_scripted_jail_reaches_every_handle_of_a_scope_with_a_trace_node() {
    scripted_jail_reaches_every_handle(Some(40));
}

#[test]
fn a_scripted_jail_reaches_every_handle_of_a_scope_with_no_trace_node() {
    scripted_jail_reaches_every_handle(None);
}

#[test]
fn a_place_the_jail_still_holds_when_it_is_done_is_given_back() {
    let rig = Rig::new(Some(40));
    let slot = rig.slot();
    let (served, ()) = rig.run(true, &slot_start(&rig.ctx), |jail| {
        jail.start_frame();
        let taken = jail.call(
            1,
            Ask::Take {
                lane: LANE.to_owned(),
                member: "svc".to_owned(),
                place: Place::default(),
                node: None,
            },
        );
        assert_eq!(format!("{taken:?}"), "Taken(Some(1))");
        assert_eq!(slot.held(), 1);
        jail.done(done_with(Val::Unit));
    });
    served.unwrap();
    assert_eq!(slot.held(), 0, "the serve ended with the place released");
}

#[test]
fn a_scope_the_jail_never_exits_is_torn_down_when_it_is_done() {
    let rig = Rig::new(None);
    let (served, ()) = rig.run(true, &slot_start(&rig.ctx), |jail| {
        jail.start_frame();
        let entered = jail.call(
            1,
            Ask::PluginEnter {
                install: OTHER.to_owned(),
                withable: "jail".to_owned(),
                args: Vec::new(),
                frame: frame_in(None),
            },
        );
        assert_eq!(format!("{entered:?}"), "Scope(Ok(1))");
        jail.done(done_with(Val::Unit));
    });
    served.unwrap();
    assert_eq!(*lock(&rig.calls.exits), [format!("exit {OTHER}.jail")]);
}

#[test]
fn a_take_a_stop_cuts_answers_that_no_place_was_taken() {
    let rig = Rig::new(Some(40));
    let slot = rig.slot();
    let held = slot.hold();
    let (served, ()) = rig.run(true, &slot_start(&rig.ctx), |jail| {
        jail.start_frame();
        jail.ask(
            1,
            Ask::Take {
                lane: LANE.to_owned(),
                member: "svc".to_owned(),
                place: Place::default(),
                node: Some(0),
            },
        );
        rig.reporter.wait_for("queued:svc:ops/重い");
        // A drain leaves the take waiting for its place: the jail is told, and the take stays
        // unanswered with the place still queued.
        rig.ctx.stop.wind_down();
        assert_eq!(jail.stop(), StopKind::WindDown);
        std::thread::sleep(crate::sync::STOP_POLL * 4);
        assert_eq!(slot.waiting(), 1, "a drain cut the take");
        // A cancel cuts it, and the jail is told to abandon before it reads the answer.
        rig.ctx.stop.stop();
        assert_eq!(format!("{:?}", jail.reply(1)), "Taken(None)");
        assert_eq!(jail.stop(), StopKind::Abandon);
        jail.done(done_with(Val::Unit));
    });
    served.unwrap();
    drop(held);
    assert!(
        rig.reporter.events().contains(&"entered:svc".to_owned()),
        "the wait the stop cut was closed: {:?}",
        rig.reporter.events()
    );
    assert_eq!(slot.held(), 0);
}

#[test]
fn a_trigger_request_for_an_install_the_context_does_not_serve_is_refused() {
    let rig = Rig::new(Some(40));
    let (served, ()) = rig.run(true, &slot_start(&rig.ctx), |jail| {
        jail.start_frame();
        let called = jail.call(
            1,
            Ask::TriggerCall {
                install: OTHER.to_owned(),
                action: "move".to_owned(),
                args: vec![(None, Value::Str("ü".to_owned()))],
            },
        );
        assert_eq!(
            format!("{called:?}"),
            r#"Action(Err("@acme/other.move: no plugin trigger serves this context"))"#
        );
        let entered = jail.call(
            2,
            Ask::TriggerEnter {
                install: OTHER.to_owned(),
                withable: "lock".to_owned(),
                args: Vec::new(),
            },
        );
        assert_eq!(
            format!("{entered:?}"),
            r#"Scope(Err("@acme/other.lock: no plugin trigger serves this context"))"#
        );
        jail.done(done_with(Val::Unit));
    });
    served.unwrap();
    assert_eq!(
        *lock(&rig.actions.seen),
        Vec::<String>::new(),
        "the handle was not called"
    );
}

// ---- a jail that does not keep to the set ---------------------------------------------

/// Serves a jail that sends `frames` and then waits for the link to end, with lanes unless
/// `lanes` is false, and checks that the serve failed with a reason holding `reason`, recorded
/// it as a failure on the scope's node and closed the link.
fn assert_the_scope_fails(lanes: bool, frames: &[Vec<u8>], reason: &str) {
    for own in [Some(40), None] {
        let rig = Rig::new(own);
        let (served, ()) = rig.run(lanes, &slot_start(&rig.ctx), |jail| {
            jail.start_frame();
            for frame in frames {
                jail.link.send(frame).unwrap();
            }
            if frames.is_empty() {
                jail.link.close();
            }
            jail.until_closed();
        });
        let why = served.expect_err("the scope fails");
        assert!(why.contains(reason), "{why:?} holds {reason:?}");
        assert_eq!(
            rig.trace.lines().last(),
            Some(&format!("failed {own:?} {why}")),
            "the failure is on the scope's node"
        );
    }
}

fn up(up: &Up) -> Vec<u8> {
    encode(up)
}

#[test]
fn bytes_outside_the_message_set_fail_the_scope() {
    for foreign in [
        &b"\xff\xfe not json"[..],
        br#"{"Mystery":{"x":1}}"#,
        br#"{"Event":{"Mystery":1}}"#,
        br#"{"Event":{"Mask":[]}} trailing"#,
        b"",
    ] {
        assert_the_scope_fails(true, &[foreign.to_vec()], "a frame outside the set");
    }
}

#[test]
fn a_frame_that_is_a_down_frame_fails_the_scope() {
    assert_the_scope_fails(
        true,
        &[encode(&Down::Stop(StopKind::Abandon))],
        "a frame outside the set",
    );
}

#[test]
fn a_closed_for_a_child_id_never_opened_fails_the_scope() {
    let closed = Up::Event(Event::Closed {
        id: 99,
        status: NodeStatus::Ok,
        elapsed_ms: 1,
        out: None,
        cost: None,
        turns: None,
        tokens: None,
    });
    assert_the_scope_fails(true, &[up(&closed)], "unknown trace node 99");
}

#[test]
fn a_link_that_ends_without_done_fails_the_scope() {
    assert_the_scope_fails(true, &[], "ended before it was done");
}

#[test]
fn a_link_that_ends_asks_the_server_why_the_process_ended_and_records_that() {
    let rig = Rig::new(Some(40));
    let why = || "the jail's process ended: exit status: 3".to_owned();
    let jail_server = rig.server(false).with_ended(&why);
    let (served, ()) = serve_over(&rig, &jail_server, |jail| {
        jail.start_frame();
        jail.link.close();
        jail.until_closed();
    });
    assert_eq!(
        served.expect_err("the scope fails"),
        "the jail's process ended: exit status: 3"
    );
    assert_eq!(
        rig.trace.lines().last(),
        Some(&"failed Some(40) the jail's process ended: exit status: 3".to_owned()),
        "the reason is on the scope's node"
    );
}

/// Serves `server` over a link whose jail end is gone before the serve starts, so the Start
/// frame cannot be sent.
fn serve_to_a_closed_jail(rig: &Rig, server: &JailServer<'_>) -> Result<Done, String> {
    let (daemon_end, jail_end) = MemoryLink::pair();
    drop(jail_end);
    let start = slot_start(&rig.ctx);
    server.serve(&daemon_end, &start, &rig.ctx)
}

#[test]
fn a_start_that_cannot_be_sent_asks_the_server_why_the_process_ended_and_records_that() {
    let rig = Rig::new(Some(40));
    let why = || "the jail's process ended: exit status: 1 日本".to_owned();
    let jail_server = rig.server(false).with_ended(&why);
    assert_eq!(
        serve_to_a_closed_jail(&rig, &jail_server).expect_err("the scope fails"),
        "the jail's process ended: exit status: 1 日本"
    );
    assert_eq!(
        rig.trace.lines().last(),
        Some(&"failed Some(40) the jail's process ended: exit status: 1 日本".to_owned()),
        "the reason is on the scope's node"
    );
}

#[test]
fn a_start_that_cannot_be_sent_to_a_server_without_ended_says_the_jail_cannot_be_started() {
    let rig = Rig::new(Some(40));
    let jail_server = rig.server(false);
    let err = serve_to_a_closed_jail(&rig, &jail_server).expect_err("the scope fails");
    assert!(err.starts_with("the jail cannot be started: "), "{err}");
    assert_eq!(
        rig.trace.lines().last(),
        Some(&format!("failed Some(40) {err}")),
        "the reason is on the scope's node"
    );
}

#[test]
fn the_nodes_a_jail_leaves_open_are_closed_killed_newest_first_before_the_failure() {
    let rig = Rig::new(Some(40));
    let (served, ()) = rig.run(false, &slot_start(&rig.ctx), |jail| {
        jail.start_frame();
        for (id, parent) in [(1, 0), (2, 1), (3, 2)] {
            jail.event(Event::Opened {
                id,
                parent: Some(parent),
                kind: NodeKind::Cmd,
                label: format!("ノード{id}"),
                detail: String::new(),
            });
        }
        jail.event(Event::Closed {
            id: 3,
            status: NodeStatus::Ok,
            elapsed_ms: 5,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        });
        jail.link.close();
        jail.until_closed();
    });
    let why = served.expect_err("the scope fails");
    assert_eq!(
        rig.trace.lines()[3..],
        [
            "closed 3 Ok 5 None None None None".to_owned(),
            "closed 2 Killed 0 None None None None".to_owned(),
            "closed 1 Killed 0 None None None None".to_owned(),
            format!("failed Some(40) {why}"),
        ]
    );
}

#[test]
fn a_plugin_scope_whose_link_ends_without_done_is_exited() {
    let rig = Rig::new(None);
    let (served, ()) = rig.run(true, &slot_start(&rig.ctx), |jail| {
        jail.start_frame();
        let entered = jail.call(
            1,
            Ask::PluginEnter {
                install: OTHER.to_owned(),
                withable: "jail".to_owned(),
                args: Vec::new(),
                frame: frame_in(None),
            },
        );
        assert_eq!(format!("{entered:?}"), "Scope(Ok(1))");
        jail.link.close();
        jail.until_closed();
    });
    served.expect_err("the scope fails");
    assert_eq!(*lock(&rig.calls.exits), [format!("exit {OTHER}.jail")]);
}

#[test]
fn an_unknown_child_place_or_scope_or_a_reused_child_fails_the_scope() {
    let opened = |id, parent| {
        up(&Up::Event(Event::Opened {
            id,
            parent,
            kind: NodeKind::Cmd,
            label: "x".to_owned(),
            detail: String::new(),
        }))
    };
    let ask = |ask| up(&Up::Ask { id: 1, ask });
    let rows: [(Vec<Vec<u8>>, &str); 12] = [
        (vec![opened(7, Some(3))], "unknown trace node 3"),
        (
            vec![opened(7, None), opened(7, None)],
            "trace node 7 is opened twice",
        ),
        (vec![opened(0, None)], "trace node 0 is opened twice"),
        (
            vec![up(&Up::Event(Event::Relabeled {
                id: 5,
                label: "x".to_owned(),
            }))],
            "unknown trace node 5",
        ),
        (
            vec![up(&Up::Event(Event::Log {
                stream: LogStream::Stdout,
                line: b"x".to_vec(),
                node: Some(5),
            }))],
            "unknown trace node 5",
        ),
        (
            vec![ask(Ask::Worker(Box::new(wire_task(Some(5), false, false))))],
            "unknown trace node 5",
        ),
        (
            vec![up(&Up::Event(Event::StepAside { place: 9 }))],
            "unknown place 9",
        ),
        (
            vec![ask(Ask::Leave {
                place: 9,
                signal: Signal::Proceed,
            })],
            "unknown place 9",
        ),
        (vec![ask(Ask::StepBack { place: 9 })], "unknown place 9"),
        (vec![ask(Ask::TriggerExit { scope: 3 })], "unknown scope 3"),
        (vec![ask(Ask::PluginExit { scope: 3 })], "unknown scope 3"),
        (
            vec![
                ask(Ask::PluginEnter {
                    install: OTHER.to_owned(),
                    withable: "jail".to_owned(),
                    args: Vec::new(),
                    frame: frame_in(None),
                }),
                up(&Up::Ask {
                    id: 2,
                    ask: Ask::TriggerExit { scope: 1 },
                }),
            ],
            "unknown scope 1",
        ),
    ];
    for (frames, reason) in rows {
        assert_the_scope_fails(true, &frames, reason);
    }
}

#[test]
fn a_take_with_no_lanes_to_take_it_on_fails_the_scope() {
    let take = up(&Up::Ask {
        id: 1,
        ask: Ask::Take {
            lane: LANE.to_owned(),
            member: "svc".to_owned(),
            place: Place::default(),
            node: None,
        },
    });
    assert_the_scope_fails(false, &[take], "no lanes to take it on");
}

// ---- the jailed entries: the daemon's own record of the scope ---------------------------

/// What a jailed entry saw of a context.
#[derive(Debug, PartialEq, Eq)]
struct ContextSeen {
    working_dir: PathBuf,
    scratch_dir: PathBuf,
    run_token: String,
    trace_node: Option<u64>,
    sandbox: crate::sandbox::SandboxStack,
}

impl ContextSeen {
    fn of(ctx: &RunContext) -> Self {
        Self {
            working_dir: ctx.working_dir.clone(),
            scratch_dir: ctx.scratch_dir.clone(),
            run_token: ctx.run_token.as_str().to_owned(),
            trace_node: ctx.trace_node,
            sandbox: ctx.sandbox.clone(),
        }
    }
}

/// Plugin calls that serve only their jailed entries, which record the context the body sent and
/// the daemon's record of the scope, and the stop of that record.
#[derive(Default)]
struct JailedCalls {
    seen: Mutex<Vec<(String, ContextSeen, ContextSeen)>>,
    stops: Mutex<Vec<StopToken>>,
    exits: Arc<Mutex<Vec<String>>>,
}

impl JailedCalls {
    fn record(&self, what: String, sent: &RunContext, record: &RunContext) {
        lock(&self.seen).push((what, ContextSeen::of(sent), ContextSeen::of(record)));
        lock(&self.stops).push(record.stop.clone());
    }
}

impl PluginCalls for JailedCalls {
    fn call(
        &self,
        _install: &str,
        _action: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        Err("the plain entry was used for a jailed request".to_owned())
    }

    fn enter(
        &self,
        _install: &str,
        _withable: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        Err("the plain entry was used for a jailed request".to_owned())
    }

    fn call_jailed(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<ActionEnd, String> {
        self.record(format!("call {install}.{action} {args:?}"), sent, record);
        Ok(ended())
    }

    fn enter_jailed(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        self.record(format!("enter {install}.{withable} {args:?}"), sent, record);
        Ok(Box::new(RecordingScope {
            name: format!("{install}.{withable}"),
            exits: Arc::clone(&self.exits),
        }))
    }
}

/// A worker that serves only its jailed entry, which records the record of the scope and the tool
/// server directory it was given.
#[derive(Default)]
struct JailedWorker {
    seen: Mutex<Vec<(String, ContextSeen, Option<PathBuf>)>>,
}

impl Worker for JailedWorker {
    fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        Err(WorkerError::Prepare(
            "the plain entry was used for a jailed task".to_owned(),
        ))
    }

    fn run_jailed(
        &self,
        task: &WorkerTask,
        record: &RunContext,
        tools_dir: Option<&std::path::Path>,
    ) -> Result<RunOutcome, WorkerError> {
        lock(&self.seen).push((
            task.agent_name.clone(),
            ContextSeen::of(record),
            tools_dir.map(std::path::Path::to_path_buf),
        ));
        Ok(RunOutcome::finished())
    }
}

/// Serves a jail that runs `script` over `server`, the rig's own handles otherwise.
fn serve_over<R>(
    rig: &Rig,
    server: &JailServer<'_>,
    script: impl FnOnce(&Jail) -> R,
) -> (Result<Done, String>, R) {
    let (daemon_end, jail_end) = MemoryLink::pair();
    let start = slot_start(&rig.ctx);
    std::thread::scope(|scope| {
        let serving = scope.spawn(|| server.serve(&daemon_end, &start, &rig.ctx));
        let scripted = script(&Jail {
            link: jail_end,
            pending: RefCell::default(),
        });
        let outcome = serving.join().expect("the serve did not panic");
        (outcome, scripted)
    })
}

#[test]
fn the_jailed_entries_get_the_scopes_own_policy_as_the_record_whatever_the_frame_says() {
    let mut rig = Rig::new(Some(40));
    let strict = SandboxPolicy::new(SettingsTree::default()).named("strict");
    rig.ctx.sandbox = crate::sandbox::SandboxStack(vec![strict]);
    let calls = JailedCalls::default();
    let server = JailServer::new(&rig.worker, &calls, None, &rig.clock);
    let args = vec![(None, Value::Str("ü".to_owned()))];

    let (ended_ok, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        // The frame names another directory and token, and no sandbox.
        let called = jail.call(
            1,
            Ask::PluginCall {
                install: OTHER.to_owned(),
                action: "ping".to_owned(),
                args: args.clone(),
                frame: frame_in(Some(0)),
            },
        );
        assert!(
            matches!(called, Reply::Action(Ok(ref end)) if end.ok),
            "{called:?}"
        );
        let entered = jail.call(
            2,
            Ask::PluginEnter {
                install: OTHER.to_owned(),
                withable: "jail".to_owned(),
                args: args.clone(),
                frame: frame_in(Some(0)),
            },
        );
        assert_eq!(format!("{entered:?}"), "Scope(Ok(1))");
        let exited = jail.call(3, Ask::PluginExit { scope: 1 });
        assert_eq!(format!("{exited:?}"), "Exited(Ok(()))");
        jail.done(done_with(Val::Unit));
    });
    ended_ok.unwrap();

    let record = ContextSeen::of(&rig.ctx);
    let sent = ContextSeen {
        working_dir: PathBuf::from("/other/ディレクトリ"),
        run_token: "run1+9".to_owned(),
        sandbox: crate::sandbox::SandboxStack::default(),
        ..ContextSeen::of(&rig.ctx)
    };
    let seen = lock(&calls.seen);
    assert_eq!(seen.len(), 2);
    for (index, what) in [
        format!("call {OTHER}.ping {args:?}"),
        format!("enter {OTHER}.jail {args:?}"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(seen[index].0, what);
        assert_eq!(seen[index].1, sent, "the frame's, which is only asked for");
        assert_eq!(
            seen[index].2, record,
            "the scope's own directory, scratch dir, token, sandbox and node"
        );
    }
    assert_eq!(*lock(&calls.exits), [format!("exit {OTHER}.jail")]);
}

#[test]
fn the_records_stop_is_cancelled_once_the_serve_ends() {
    let rig = Rig::new(Some(40));
    let calls = JailedCalls::default();
    let server = JailServer::new(&rig.worker, &calls, None, &rig.clock);
    let (ended_ok, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        for (id, node) in [(1, Some(0)), (2, None)] {
            let called = jail.call(
                id,
                Ask::PluginCall {
                    install: OTHER.to_owned(),
                    action: "ping".to_owned(),
                    args: Vec::new(),
                    frame: frame_in(node),
                },
            );
            assert!(matches!(called, Reply::Action(Ok(_))), "{called:?}");
        }
        // The serve's own, linked to the context's: nothing is cancelled while it runs.
        assert!(lock(&calls.stops).iter().all(|stop| !stop.is_cancelled()));
        jail.done(done_with(Val::Unit));
    });
    ended_ok.unwrap();
    let stops = lock(&calls.stops);
    assert_eq!(stops.len(), 2);
    assert!(stops.iter().all(StopToken::is_cancelled), "{stops:?}");
    assert!(!rig.ctx.stop.is_cancelled(), "the run's own stop is left");
}

#[test]
fn a_worker_tasks_tools_dir_reaches_run_jailed_only_when_the_server_has_it_open() {
    use crate::testutil::{FakeToolHost, FAKE_TOOLS_DIR};
    use crate::tools::{ToolHost, ToolMount};

    let rig = Rig::new(Some(40));
    let worker = JailedWorker::default();
    let calls = JailedCalls::default();
    let host = FakeToolHost::new(Vec::<String>::new());
    let server = JailServer::new(&worker, &calls, None, &rig.clock).with_tools(&host);
    let mounted = |dir: &str| {
        let mut task = wire_task(Some(0), false, false);
        task.tools = Some(ToolMount {
            command: PathBuf::from("/usr/local/bin/afkd"),
            args: vec!["tool-proxy".to_owned()],
            dir: PathBuf::from(dir),
            read_only: Vec::new(),
        });
        task
    };
    let listener = host.open().expect("a server opens");

    let (ended_ok, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        let ask = |id, task: WireTask| {
            let ran = jail.call(id, Ask::Worker(Box::new(task)));
            assert!(
                matches!(ran, Reply::Ran(Ok(RunOutcome::Finished { .. }))),
                "{ran:?}"
            );
        };
        // The dir of a server the host has open.
        ask(1, mounted(FAKE_TOOLS_DIR));
        // Another dir, which a body may name as it likes.
        ask(2, mounted("/tmp/afkd-tools-by-hand"));
        // No tools at all.
        ask(3, wire_task(Some(0), false, false));
        // The same dir once the server is closed.
        drop(listener);
        ask(4, mounted(FAKE_TOOLS_DIR));
        jail.done(done_with(Val::Unit));
    });
    ended_ok.unwrap();

    let seen = lock(&worker.seen);
    let tools: Vec<_> = seen.iter().map(|(_, _, dir)| dir.as_deref()).collect();
    assert_eq!(
        tools,
        [Some(std::path::Path::new(FAKE_TOOLS_DIR)), None, None, None]
    );
    // Whatever the task said, the record is the scope's own, under the node of the task.
    let record = ContextSeen::of(&rig.ctx);
    assert!(seen
        .iter()
        .all(|(_, record_seen, _)| *record_seen == record));
}

// ---- cgroup leaves --------------------------------------------------------------------

/// The memory and swap ceilings of a request, either unset.
type Ceiling = (Option<u64>, Option<u64>);

/// A [`RemoteLeaves`] that records what it is asked, grants a leaf whose `cgroup.procs` is a file,
/// and reports an OOM kill of a ceiling of 4096 bytes for each leaf that is left.
#[derive(Debug)]
struct RecordingLeaves {
    procs: PathBuf,
    asked: Mutex<Vec<(String, Ceiling)>>,
    left: Mutex<Vec<u64>>,
    released: Mutex<Vec<u64>>,
}

impl RemoteLeaves for RecordingLeaves {
    fn enter(
        &self,
        token: &str,
        ceiling: (Option<u64>, Option<u64>),
    ) -> Result<Option<LeafGrant>, String> {
        lock(&self.asked).push((token.to_owned(), ceiling));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&self.procs)
            .map_err(|why| why.to_string())?;
        Ok(Some(LeafGrant {
            number: 9,
            procs: OwnedFd::from(file),
        }))
    }

    fn left(&self, leaf: u64) -> Result<Option<u64>, String> {
        lock(&self.left).push(leaf);
        Ok(Some(4096))
    }

    fn released(&self, leaf: u64) -> Result<(), String> {
        lock(&self.released).push(leaf);
        Ok(())
    }
}

#[test]
fn a_jail_gets_the_leaf_its_server_makes_as_a_number_and_an_fd_and_gives_it_back() {
    use std::io::Write;

    let rig = Rig::new(Some(40));
    let dir = tempfile::tempdir().expect("a temp dir");
    let procs = dir.path().join("cgroup.procs");
    std::fs::write(&procs, "").unwrap();
    let leaves = RecordingLeaves {
        procs: procs.clone(),
        asked: Mutex::default(),
        left: Mutex::default(),
        released: Mutex::default(),
    };
    let server = rig.server(false).with_leaves(&leaves);
    let (ended_ok, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        let enter = Ask::LeafEnter {
            token: "run1+2".to_owned(),
            memory: Some(1 << 30),
            swap: None,
        };
        let (reply, fds) = jail.call_fds(1, enter);
        assert!(matches!(reply, Reply::Leaf(Ok(Some(9)))), "{reply:?}");
        let [fd] = <[OwnedFd; 1]>::try_from(fds).expect("the leaf's cgroup.procs");
        std::fs::File::from(fd).write_all(b"0").unwrap();

        let (reply, fds) = jail.call_fds(2, Ask::LeafLeft { leaf: 9 });
        assert!(matches!(reply, Reply::Left(Ok(Some(4096)))), "{reply:?}");
        assert!(fds.is_empty(), "a left carries no descriptor");
        let (reply, fds) = jail.call_fds(3, Ask::LeafReleased { leaf: 9 });
        assert!(matches!(reply, Reply::Released(Ok(()))), "{reply:?}");
        assert!(fds.is_empty(), "a release carries no descriptor");
        jail.done(done_with(Val::Unit));
    });
    ended_ok.unwrap();
    assert_eq!(std::fs::read_to_string(&procs).unwrap(), "0");
    assert_eq!(
        *lock(&leaves.asked),
        [("run1+2".to_owned(), (Some(1 << 30), None))]
    );
    assert_eq!(*lock(&leaves.left), [9]);
    assert_eq!(*lock(&leaves.released), [9]);
}

#[test]
fn an_output_event_reaches_the_output_sink_under_the_mapped_node_and_with_none_is_dropped() {
    let rig = Rig::new(Some(40));
    let output = RecordingSink::shared();
    let line = "[svc] 日本 ✓\n".as_bytes().to_vec();
    let record = |node| Recorded {
        stream: LogStream::Stderr,
        line: line.clone(),
        node,
    };

    // The real handle numbers the first node the jail opens 1, and the scope's own is 40.
    let server = rig.server(false).with_output(&*output);
    let (ended, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        jail.event(Event::Opened {
            id: 7,
            parent: Some(0),
            kind: NodeKind::Cmd,
            label: "echo".to_owned(),
            detail: String::new(),
        });
        for node in [Some(7), Some(0), None] {
            jail.event(Event::Output {
                stream: LogStream::Stderr,
                line: line.clone(),
                node,
            });
        }
        jail.done(done_with(Val::Unit));
    });
    ended.unwrap();
    assert_eq!(
        output.records(),
        [record(Some(1)), record(Some(40)), record(None)]
    );
    assert!(rig.log.records().is_empty(), "not the run's own log");
    assert!(rig.capture.records().is_empty(), "nor its capture");

    // No sink: the line is dropped, and the scope does not fail.
    let server = rig.server(false);
    let (ended, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        jail.event(Event::Output {
            stream: LogStream::Stdout,
            line: line.clone(),
            node: Some(0),
        });
        jail.done(done_with(Val::Unit));
    });
    ended.unwrap();
    assert!(rig.log.records().is_empty(), "the line went nowhere");

    // A node the jail never opened fails the scope, as for every other event.
    let server = rig.server(false).with_output(&*output);
    let (ended, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        jail.event(Event::Output {
            stream: LogStream::Stdout,
            line: line.clone(),
            node: Some(99),
        });
        jail.until_closed();
    });
    assert_eq!(ended.unwrap_err(), "unknown trace node 99");
}

#[test]
fn a_server_without_leaves_refuses_an_enter_and_an_unknown_left_or_release() {
    let rig = Rig::new(Some(40));
    let server = rig.server(false);
    let (ended_ok, ()) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        let enter = Ask::LeafEnter {
            token: "run1".to_owned(),
            memory: None,
            swap: None,
        };
        let (reply, fds) = jail.call_fds(1, enter);
        assert!(
            matches!(reply, Reply::Leaf(Err(ref why)) if why == "this jail's host makes no cgroup leaves"),
            "{reply:?}"
        );
        assert!(fds.is_empty());
        let reply = jail.call(2, Ask::LeafLeft { leaf: 3 });
        assert!(
            matches!(reply, Reply::Left(Err(ref why)) if why == "unknown leaf 3"),
            "{reply:?}"
        );
        let reply = jail.call(3, Ask::LeafReleased { leaf: 3 });
        assert!(
            matches!(reply, Reply::Released(Err(ref why)) if why == "unknown leaf 3"),
            "{reply:?}"
        );
        jail.done(done_with(Val::Unit));
    });
    ended_ok.unwrap();
}

// ---- skills ---------------------------------------------------------------------------

/// The skill config of the daemon: a `claude` kind staging into `claude-plugin`, and the plugin
/// `@afkd/kanban` installed under `/plugins`, with no root of its own.
fn kanban_prep() -> SkillPrep {
    SkillPrep::new(
        Vec::new(),
        std::collections::HashMap::from([("claude".to_owned(), PathBuf::from("claude-plugin"))]),
    )
    .with_plugin_roots(vec![(
        "@afkd/kanban".to_owned(),
        PathBuf::from("/plugins/@afkd/kanban/skills"),
    )])
}

#[test]
fn a_server_stages_the_skills_a_jail_asks_for_in_the_scratch_and_logs_those_it_cannot_find() {
    let rig = Rig::new(Some(40));
    let prep = kanban_prep();
    let fs = MockFs::new();
    fs.touch("/plugins/@afkd/kanban/skills/kanban/SKILL.md");
    let stager = LocalSkills {
        prep: &prep,
        fs: &fs,
    };
    let server = rig.server(false).with_skills(&stager);
    let (ended, reply) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        let ask = Ask::StageSkills {
            worker_kind: "claude".to_owned(),
            skills: ["@afkd/kanban/kanban", "@afkd/kanban/nope", "../../etc"]
                .map(str::to_owned)
                .to_vec(),
        };
        let reply = jail.call(1, ask);
        jail.done(done_with(Val::Unit));
        reply
    });
    ended.unwrap();
    assert!(
        matches!(&reply, Reply::Staged(Some(dir)) if dir == std::path::Path::new("/scratch/run1/claude-plugin")),
        "{reply:?}"
    );
    assert_eq!(
        fs.linked(),
        [(
            PathBuf::from("/plugins/@afkd/kanban/skills/kanban"),
            PathBuf::from("/scratch/run1/claude-plugin/skills/afkd-kanban-kanban"),
        )]
    );
    let lines = rig.log.texts();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains("skill '@afkd/kanban/nope' was not found")
            && lines[0].contains("/plugins/@afkd/kanban/skills/nope/SKILL.md"),
        "{lines:?}"
    );
    assert!(
        lines[1].contains("skill '../../etc' was not found: it names no place"),
        "{lines:?}"
    );
}

#[test]
fn a_server_without_a_stager_answers_a_skills_ask_with_nothing_staged() {
    let rig = Rig::new(Some(40));
    let server = rig.server(false);
    let (ended, reply) = serve_over(&rig, &server, |jail| {
        jail.start_frame();
        let ask = Ask::StageSkills {
            worker_kind: "claude".to_owned(),
            skills: vec!["@afkd/kanban/kanban".to_owned()],
        };
        let reply = jail.call(1, ask);
        jail.done(done_with(Val::Unit));
        reply
    });
    ended.unwrap();
    assert!(matches!(reply, Reply::Staged(None)), "{reply:?}");
}
