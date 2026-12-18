//! What the jail's context is made of: a proxy for each handle of the daemon the jail reaches,
//! which sends what the handle is told and asks what it is asked over a [`JailClient`]. Where
//! the link is lost, each proxy gives its trait's answer for a daemon that is not reached.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use afkd_lang::{LifecycleAction, Secrets, Value};

use super::client::JailClient;
use super::leaf::{LeafGrant, RemoteLeaves};
use super::wire::{Ask, CallFrame, Event, Reply, ReportEvent, WireTask};
use crate::action::{ActionEnd, PluginActions, PluginCalls, PluginScope};
use crate::clock::Clock;
use crate::context::{RunContext, RunCounts};
use crate::control::{ControlPort, LifecycleOutcome};
use crate::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use crate::inbox::InboxPort;
use crate::log::{LogSink, LogStream};
use crate::queue::{HeldPlace, LaneHost, Place, PlaceSteps};
use crate::report::Reporter;
use crate::secret::Mask;
use crate::signal::Signal;
use crate::skills::SkillStager;
use crate::sync::StopToken;
use crate::trace::{TraceEvent, TraceSink};
use crate::worker::{RunOutcome, Worker, WorkerError, WorkerTask};

/// Why a request fails when the daemon answers it with a reply of another kind.
const WRONG_REPLY: &str = "the daemon answered with a reply of the wrong kind";

/// The arguments of a plugin action or withable, in written order.
type Args = Vec<(Option<String>, Value)>;

// ---- trace ----------------------------------------------------------------------------

/// A [`TraceSink`] that sends each event to the daemon, whose trace it is. The jail's own
/// [`TraceHandle`](crate::trace::TraceHandle) over it numbers the nodes, and so does a worker
/// that mints its own through [`id_source`](crate::trace::TraceHandle::id_source), from the one
/// sequence the handle holds: the daemon maps each of those ids to one of its own.
#[derive(Debug)]
pub(crate) struct ChannelTrace {
    client: Arc<JailClient>,
}

impl ChannelTrace {
    /// A sink that sends over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl TraceSink for ChannelTrace {
    fn emit(&self, ev: TraceEvent) {
        self.client.event(match ev {
            TraceEvent::Opened { node, .. } => Event::Opened {
                id: node.id,
                parent: node.parent,
                kind: node.kind,
                label: node.label,
                detail: node.detail,
            },
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            } => Event::Closed {
                id,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            },
            TraceEvent::Relabeled { id, label } => Event::Relabeled { id, label },
            TraceEvent::Said { parent, text } => Event::Said { parent, text },
            TraceEvent::Failed { id, error } => Event::Failed { id, error },
        });
    }
}

// ---- reporter -------------------------------------------------------------------------

/// A [`Reporter`] that sends what a run reports to the daemon's, and asks it what a run asks.
/// The events of a service's lifecycle are the daemon's own, so it sends none of them. A call of
/// a remote daemon is dialled from here, so it never crosses the channel.
pub(crate) struct ChannelReporter {
    client: Arc<JailClient>,
    dialer: Arc<dyn DaemonDialer>,
}

impl std::fmt::Debug for ChannelReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelReporter")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl ChannelReporter {
    /// A reporter over `client` that dials remote daemons through `dialer`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>, dialer: Arc<dyn DaemonDialer>) -> Self {
        Self { client, dialer }
    }

    /// Sends the daemon `report`.
    fn report(&self, report: ReportEvent) {
        self.client.event(Event::Report(report));
    }

    /// The daemon's verdict on a request that may be refused, `ask`.
    fn requested(&self, ask: Ask) -> Result<(), String> {
        match self.client.ask(ask) {
            Ok(Reply::Requested(verdict)) => verdict,
            Ok(_) => Err(WRONG_REPLY.to_owned()),
            Err(why) => Err(why),
        }
    }

    /// The text the daemon answers `ask` with.
    fn text(&self, ask: Ask) -> Option<String> {
        match self.client.ask(ask) {
            Ok(Reply::Text(text)) => text,
            _ => None,
        }
    }
}

impl Reporter for ChannelReporter {
    fn service_armed(&self, _service: &str) {}
    fn service_paused(&self, _service: &str, _paused: bool) {}
    fn service_stopping(&self, _service: &str) {}
    fn run_started(&self, _service: &str) {}

    fn step_entered(&self, _service: &str, breadcrumb: &str) {
        self.report(ReportEvent::StepEntered {
            breadcrumb: breadcrumb.to_owned(),
        });
    }

    fn run_ok(&self, _service: &str, _elapsed: Duration) {}
    fn run_failed(&self, _service: &str, _reason: &str, _elapsed: Duration) {}

    fn agent_finished(
        &self,
        _service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.report(ReportEvent::AgentFinished {
            turns,
            tokens,
            cost,
        });
    }

    fn service_error(&self, _service: &str, reason: &str) {
        self.report(ReportEvent::ServiceError {
            reason: reason.to_owned(),
        });
    }

    fn service_crashed(&self, _service: &str, _reason: &str) {}

    fn quit_requested(&self, _service: &str) -> Result<(), String> {
        self.requested(Ask::Quit)
    }

    fn reload_requested(&self, _service: &str) -> Result<(), String> {
        self.requested(Ask::Reload)
    }

    fn queue_capacity_requested(&self, _service: &str, queue: &str, capacity: usize) {
        // Wait for the daemon to apply it, so the body that reads the capacity next sees it.
        let _ = self.client.ask(Ask::SetCapacity {
            queue: queue.to_owned(),
            capacity,
        });
    }

    fn read_line(&self, _service: &str, prompt: &str, stop: &StopToken) -> Option<String> {
        // The daemon cuts its own wait for the line when the run's stop flips.
        let _ = stop;
        self.text(Ask::ReadLine {
            prompt: prompt.to_owned(),
        })
    }

    fn daemon_call(
        &self,
        _service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        match target {
            DaemonTarget::Remote { .. } => self.dialer.call(target, request, stop),
            DaemonTarget::Local => match self.client.ask(Ask::DaemonCall(request.clone())) {
                Ok(Reply::Daemon(reply)) => reply,
                _ => Err(format!(
                    "{}: this run reaches no daemon",
                    request.call_name()
                )),
            },
        }
    }

    fn machine(&self, _service: &str) -> Option<String> {
        self.text(Ask::Machine)
    }

    fn run_queue_waiting(&self, _service: &str, queue: &str) {
        self.report(ReportEvent::RunQueueWaiting {
            queue: queue.to_owned(),
        });
    }

    fn run_queue_entered(&self, _service: &str) {
        self.report(ReportEvent::RunQueueEntered);
    }
}

// ---- log ------------------------------------------------------------------------------

/// Which of the daemon's sinks a [`ChannelLog`] writes to.
#[derive(Debug, Clone, Copy)]
enum LogKind {
    /// The run's log sink.
    Log,
    /// The run's capture sink, for a child's output.
    Captured,
    /// The sink the daemon's command runner writes a `$` line's output to.
    Output,
}

/// A [`LogSink`] that sends each line to one of the daemon's sinks, tagged with the jail's id of
/// the node that wrote it.
#[derive(Debug)]
pub(crate) struct ChannelLog {
    client: Arc<JailClient>,
    kind: LogKind,
}

impl ChannelLog {
    /// A sink for the daemon's log sink, over `client`.
    #[must_use]
    pub(crate) fn log(client: Arc<JailClient>) -> Self {
        Self {
            client,
            kind: LogKind::Log,
        }
    }

    /// A sink for the daemon's capture sink, over `client`.
    #[must_use]
    pub(crate) fn capture(client: Arc<JailClient>) -> Self {
        Self {
            client,
            kind: LogKind::Captured,
        }
    }

    /// A sink for the sink the daemon's command runner writes to, over `client`: what a jail's
    /// own command runner streams a `$` line's output through.
    #[must_use]
    pub(crate) fn output(client: Arc<JailClient>) -> Self {
        Self {
            client,
            kind: LogKind::Output,
        }
    }
}

impl LogSink for ChannelLog {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.write_line_tagged(stream, line, None);
    }

    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        let line = line.to_vec();
        self.client.event(match self.kind {
            LogKind::Log => Event::Log { stream, line, node },
            LogKind::Captured => Event::Captured { stream, line, node },
            LogKind::Output => Event::Output { stream, line, node },
        });
    }

    fn try_write_line_tagged(
        &self,
        stream: LogStream,
        line: &[u8],
        node: Option<u64>,
    ) -> std::io::Result<()> {
        if let LogKind::Captured | LogKind::Output = self.kind {
            self.write_line_tagged(stream, line, node);
            return Ok(());
        }
        let tried = Ask::TryWriteLine {
            stream,
            line: line.to_vec(),
            node,
        };
        match self.client.ask(tried) {
            Ok(Reply::Written(written)) => written.map_err(std::io::Error::other),
            Ok(_) => Err(std::io::Error::other(WRONG_REPLY)),
            Err(why) => Err(std::io::Error::other(why)),
        }
    }
}

// ---- plugin actions and calls ---------------------------------------------------------

/// Which asks tear a [`ChannelScope`] down.
#[derive(Debug, Clone, Copy)]
enum ScopeOf {
    /// A scope of the trigger's own plugin.
    Trigger,
    /// A scope of a plugin no trigger child serves.
    Plugin,
}

/// A plugin scope the daemon set up, which tears it down when it is exited.
#[derive(Debug)]
struct ChannelScope {
    client: Arc<JailClient>,
    /// The scope's number, as the daemon gave it.
    number: u64,
    of: ScopeOf,
    /// The withable, as `<install>.<withable>`, which words a failure.
    name: String,
}

impl PluginScope for ChannelScope {
    fn exit(self: Box<Self>) -> Result<(), String> {
        let scope = self.number;
        let exit = match self.of {
            ScopeOf::Trigger => Ask::TriggerExit { scope },
            ScopeOf::Plugin => Ask::PluginExit { scope },
        };
        match self.client.ask(exit) {
            Ok(Reply::Exited(exited)) => exited,
            Ok(_) => Err(format!("{} teardown: {WRONG_REPLY}", self.name)),
            Err(why) => Err(format!("{} teardown: {why}", self.name)),
        }
    }
}

/// How the daemon answered a call of the action `name`, as `<install>.<action>`.
fn action_end(reply: Result<Reply, String>, name: &str) -> Result<ActionEnd, String> {
    match reply {
        Ok(Reply::Action(ended)) => ended,
        Ok(_) => Err(format!("{name}: {WRONG_REPLY}")),
        Err(why) => Err(format!("{name}: {why}")),
    }
}

/// The scope the daemon set up for the withable `name`, as `<install>.<withable>`, or why it did
/// not.
fn entered_scope(
    reply: Result<Reply, String>,
    client: &Arc<JailClient>,
    of: ScopeOf,
    name: String,
) -> Result<Box<dyn PluginScope>, String> {
    match reply {
        Ok(Reply::Scope(Ok(number))) => Ok(Box::new(ChannelScope {
            client: Arc::clone(client),
            number,
            of,
            name,
        })),
        Ok(Reply::Scope(Err(why))) => Err(why),
        Ok(_) => Err(format!("{name}: {WRONG_REPLY}")),
        Err(why) => Err(format!("{name}: {why}")),
    }
}

/// [`PluginActions`] over the child of the plugin whose trigger runs the daemon's scope.
#[derive(Debug)]
pub(crate) struct ChannelActions {
    client: Arc<JailClient>,
}

impl ChannelActions {
    /// Actions over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl PluginActions for ChannelActions {
    fn serves(&self, install: &str) -> bool {
        let serves = Ask::TriggerServes {
            install: install.to_owned(),
        };
        matches!(self.client.ask(serves), Ok(Reply::Flag(true)))
    }

    fn call(&self, install: &str, action: &str, args: Args) -> Result<ActionEnd, String> {
        let call = Ask::TriggerCall {
            install: install.to_owned(),
            action: action.to_owned(),
            args,
        };
        action_end(self.client.ask(call), &format!("{install}.{action}"))
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Args,
    ) -> Result<Box<dyn PluginScope>, String> {
        let enter = Ask::TriggerEnter {
            install: install.to_owned(),
            withable: withable.to_owned(),
            args,
        };
        let name = format!("{install}.{withable}");
        entered_scope(self.client.ask(enter), &self.client, ScopeOf::Trigger, name)
    }
}

/// [`PluginCalls`] the daemon runs for the jail, each under the calling context's directory,
/// token, environment, confinement and backing store.
#[derive(Debug)]
pub(crate) struct ChannelPluginCalls {
    client: Arc<JailClient>,
}

impl ChannelPluginCalls {
    /// Calls over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl PluginCalls for ChannelPluginCalls {
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Args,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        let call = Ask::PluginCall {
            install: install.to_owned(),
            action: action.to_owned(),
            args,
            frame: CallFrame::of(ctx, ctx.trace_node),
        };
        action_end(self.client.ask(call), &format!("{install}.{action}"))
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Args,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        let enter = Ask::PluginEnter {
            install: install.to_owned(),
            withable: withable.to_owned(),
            args,
            frame: CallFrame::of(ctx, ctx.trace_node),
        };
        let name = format!("{install}.{withable}");
        entered_scope(self.client.ask(enter), &self.client, ScopeOf::Plugin, name)
    }
}

// ---- lanes ----------------------------------------------------------------------------

/// A place on a lane that the daemon holds for the jail, which it gives back and takes again by
/// asking.
#[derive(Debug)]
pub(crate) struct RemotePlace {
    client: Arc<JailClient>,
    /// The place's number, as the daemon gave it.
    number: u64,
    /// What cuts a retake, which a retake that is cut cancels.
    retake_stop: StopToken,
}

impl RemotePlace {
    /// The place `number` the daemon holds on the lane `lane`, as a [`HeldPlace`] whose retake is
    /// cut by `retake_stop` alone, as [`HeldPlace::new`] takes it.
    #[must_use]
    pub(crate) fn held(
        client: Arc<JailClient>,
        number: u64,
        lane: &str,
        retake_stop: StopToken,
    ) -> HeldPlace {
        HeldPlace::ported(
            lane,
            Arc::new(Self {
                client,
                number,
                retake_stop,
            }),
        )
    }
}

impl PlaceSteps for RemotePlace {
    fn step_aside(&self) {
        self.client.event(Event::StepAside { place: self.number });
    }

    fn step_back(&self, on_wait: &mut dyn FnMut()) -> bool {
        let back = Ask::StepBack { place: self.number };
        let held = match self.client.ask(back) {
            Ok(Reply::Stepped { held, waited }) => {
                if waited {
                    on_wait();
                }
                held
            }
            _ => false,
        };
        if !held {
            // A place that is not held again ends the run at its next statement.
            self.retake_stop.stop();
        }
        held
    }
}

/// A [`LaneHost`] whose lanes are the daemon's.
#[derive(Debug)]
pub(crate) struct ChannelLanes {
    client: Arc<JailClient>,
}

impl ChannelLanes {
    /// Lanes over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl LaneHost for ChannelLanes {
    fn hold(
        &self,
        lane: &str,
        member: &str,
        place: Place,
        retake_stop: StopToken,
        ctx: &RunContext,
        clock: &dyn Clock,
        body: Box<dyn FnOnce(HeldPlace) -> Signal + '_>,
    ) -> Option<Signal> {
        // The daemon times the wait, on its own clock.
        let _ = clock;
        let take = Ask::Take {
            lane: lane.to_owned(),
            member: member.to_owned(),
            place,
            node: ctx.trace_node,
        };
        let Ok(Reply::Taken(Some(number))) = self.client.ask(take) else {
            return None;
        };
        let held = RemotePlace::held(Arc::clone(&self.client), number, lane, retake_stop);
        let signal = body(held);
        // A daemon that cannot be reached has given the place back already.
        let _ = self.client.ask(Ask::Leave {
            place: number,
            signal: signal.clone(),
        });
        Some(signal)
    }

    fn capacity(&self, lane: &str) -> Option<usize> {
        let capacity = Ask::GetCapacity {
            queue: lane.to_owned(),
        };
        match self.client.ask(capacity) {
            Ok(Reply::Capacity(capacity)) => capacity,
            _ => None,
        }
    }
}

// ---- control, inbox and mask ----------------------------------------------------------

/// A [`ControlPort`] to the daemon's supervisor.
#[derive(Debug)]
pub(crate) struct ChannelControl {
    client: Arc<JailClient>,
}

impl ChannelControl {
    /// A port over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl ControlPort for ChannelControl {
    fn lifecycle(
        &self,
        action: LifecycleAction,
        name: &str,
        wait: bool,
        timeout: Duration,
        stop: &StopToken,
    ) -> Option<LifecycleOutcome> {
        // The daemon cuts its own wait when the run's stop flips.
        let _ = stop;
        let lifecycle = Ask::Lifecycle {
            action,
            name: name.to_owned(),
            wait,
            timeout,
        };
        match self.client.ask(lifecycle) {
            Ok(Reply::Lifecycle(outcome)) => outcome,
            _ => Some(LifecycleOutcome::Undelivered),
        }
    }

    fn is_stopping(&self) -> bool {
        match self.client.ask(Ask::IsStopping) {
            Ok(Reply::Flag(stopping)) => stopping,
            _ => self.client.stop().is_stopped(),
        }
    }
}

/// An [`InboxPort`] to the daemon's inbox.
#[derive(Debug)]
pub(crate) struct ChannelInbox {
    client: Arc<JailClient>,
}

impl ChannelInbox {
    /// A port over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl InboxPort for ChannelInbox {
    fn drain(&self) -> Vec<String> {
        match self.client.ask(Ask::DrainInbox) {
            Ok(Reply::Messages(messages)) => messages,
            _ => Vec::new(),
        }
    }
}

/// A mask that masks as any does, and tells the daemon's mask each text it newly registers.
#[must_use]
pub(crate) fn channel_mask(client: Arc<JailClient>) -> Mask {
    Mask::forwarding(Arc::new(move |text: &str| {
        let mut secrets = Secrets::new();
        secrets.add(text);
        client.event(Event::Mask(secrets));
    }))
}

// ---- counts ---------------------------------------------------------------------------

/// The run's branch and session counters as the daemon holds them, which the jail draws its
/// numbers from through the channel, so no two branches or sessions of the run, in the jail or
/// out of it, share a token or a key.
#[derive(Debug)]
pub(crate) struct ChannelCounts {
    client: Arc<JailClient>,
    /// The token of the scope the jail runs for, which the daemon's branch tokens are built on.
    run_token: String,
    /// The last branch number seen, for a nested jail's snapshot.
    branches: AtomicUsize,
    /// The last session number seen.
    sessions: AtomicUsize,
}

impl ChannelCounts {
    /// Counters over `client`, for the scope whose token is `run_token`, which stood at
    /// `branches` and `sessions` when the jail started.
    #[must_use]
    pub(crate) fn new(
        client: Arc<JailClient>,
        run_token: &str,
        branches: usize,
        sessions: usize,
    ) -> Self {
        Self {
            client,
            run_token: run_token.to_owned(),
            branches: AtomicUsize::new(branches),
            sessions: AtomicUsize::new(sessions),
        }
    }

    /// The next number when the daemon cannot give one. The mirror is abandoned by then, so the
    /// jail ends at its next statement, and this only keeps the numbers it hands out distinct.
    fn unreached(counter: &AtomicUsize) -> usize {
        counter.fetch_add(1, Ordering::Relaxed) + 1
    }
}

impl RunCounts for ChannelCounts {
    fn next_branch(&self) -> usize {
        let number = match self.client.ask(Ask::NextBranch) {
            Ok(Reply::Token(token)) => token
                .strip_prefix(&self.run_token)
                .and_then(|rest| rest.strip_prefix('+'))
                .and_then(|number| number.parse::<usize>().ok()),
            _ => None,
        };
        match number {
            Some(number) => {
                self.branches.fetch_max(number, Ordering::Relaxed);
                number
            }
            None => Self::unreached(&self.branches),
        }
    }

    fn next_session(&self) -> usize {
        match self.client.ask(Ask::NextSession) {
            Ok(Reply::Count(number)) => {
                self.sessions.fetch_max(number, Ordering::Relaxed);
                number
            }
            _ => Self::unreached(&self.sessions),
        }
    }

    fn branches(&self) -> usize {
        self.branches.load(Ordering::Relaxed)
    }

    fn sessions(&self) -> usize {
        self.sessions.load(Ordering::Relaxed)
    }
}

// ---- worker ---------------------------------------------------------------------------

/// A [`Worker`] that runs a task in the daemon when its kind has to run there, and itself runs
/// every other. `L` is how it holds the worker that runs the rest: an owned one behind an
/// [`Arc`], or the parent's, borrowed.
pub(crate) struct ChannelWorker<L = Arc<dyn Worker + Send + Sync>>
where
    L: Deref + Send + Sync,
    L::Target: Worker,
{
    /// The worker that runs the tasks that need not go up.
    local: L,
    client: Arc<JailClient>,
    /// The kinds the daemon runs whatever `local` says, each with its blank reply fields.
    daemon_kinds: BTreeMap<String, BTreeMap<String, Value>>,
}

impl<L> std::fmt::Debug for ChannelWorker<L>
where
    L: Deref + Send + Sync,
    L::Target: Worker,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChannelWorker")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl<L> ChannelWorker<L>
where
    L: Deref + Send + Sync,
    L::Target: Worker,
{
    /// A worker that runs its tasks on `local`, except the kinds `local` says run in the daemon
    /// and those in `daemon_kinds`, which it sends over `client`. A kind in `daemon_kinds` has
    /// the blank reply fields the map gives, as `local` may not know it.
    #[must_use]
    pub(crate) fn new(
        local: L,
        client: Arc<JailClient>,
        daemon_kinds: BTreeMap<String, BTreeMap<String, Value>>,
    ) -> Self {
        Self {
            local,
            client,
            daemon_kinds,
        }
    }
}

impl<L> Worker for ChannelWorker<L>
where
    L: Deref + Send + Sync,
    L::Target: Worker,
{
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        if !self.runs_in_daemon(&task.worker_kind) {
            return self.local.run(task);
        }
        match self.client.ask(Ask::Worker(Box::new(WireTask::of(task)))) {
            Ok(Reply::Ran(ran)) => ran,
            Ok(_) => Err(WorkerError::Unavailable(format!(
                "{}: {WRONG_REPLY}",
                task.worker_kind
            ))),
            Err(why) => Err(WorkerError::Unavailable(format!(
                "{}: the daemon that runs it is not reached: {why}",
                task.worker_kind
            ))),
        }
    }

    fn blank_reply_fields(&self, worker_kind: &str) -> BTreeMap<String, Value> {
        self.daemon_kinds
            .get(worker_kind)
            .cloned()
            .unwrap_or_else(|| self.local.blank_reply_fields(worker_kind))
    }

    fn runs_in_daemon(&self, worker_kind: &str) -> bool {
        self.daemon_kinds.contains_key(worker_kind) || self.local.runs_in_daemon(worker_kind)
    }
}

// ---- skills ---------------------------------------------------------------------------

/// A [`SkillStager`] that asks the daemon to resolve and stage the skills: it alone sees the
/// directories they live in, and the scratch dir the staged copy goes into is bound into every
/// sandbox of the run.
#[derive(Debug)]
pub(crate) struct ChannelSkills {
    client: Arc<JailClient>,
}

impl ChannelSkills {
    /// A stager that asks over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl SkillStager for ChannelSkills {
    fn stage_skills(
        &self,
        worker_kind: &str,
        skills: &[String],
        ctx: &RunContext,
    ) -> Option<PathBuf> {
        let ask = Ask::StageSkills {
            worker_kind: worker_kind.to_owned(),
            skills: skills.to_vec(),
        };
        let why = match self.client.ask(ask) {
            Ok(Reply::Staged(dir)) => return dir,
            Ok(_) => WRONG_REPLY.to_owned(),
            Err(why) => why,
        };
        ctx.log_diagnostic(&format!(
            "skills {skills:?} of an agent of kind '{worker_kind}' could not be staged: {why} (skipped)"
        ));
        None
    }
}

// ---- cgroup leaves --------------------------------------------------------------------

/// A [`RemoteLeaves`] that asks the daemon for each leaf over a [`JailClient`]: the daemon makes
/// it and hands back its open `cgroup.procs`.
#[derive(Debug)]
pub(crate) struct ChannelLeaves {
    client: Arc<JailClient>,
}

impl ChannelLeaves {
    /// A source of leaves that asks over `client`.
    #[must_use]
    pub(crate) fn new(client: Arc<JailClient>) -> Self {
        Self { client }
    }
}

impl RemoteLeaves for ChannelLeaves {
    fn enter(
        &self,
        token: &str,
        ceiling: (Option<u64>, Option<u64>),
    ) -> Result<Option<LeafGrant>, String> {
        let (memory, swap) = ceiling;
        let ask = Ask::LeafEnter {
            token: token.to_owned(),
            memory,
            swap,
        };
        match self.client.ask_fds(ask)? {
            (Reply::Leaf(Ok(Some(number))), fds) => {
                let mut fds = fds.into_iter();
                match (fds.next(), fds.next()) {
                    (Some(procs), None) => Ok(Some(LeafGrant { number, procs })),
                    _ => Err(format!(
                        "the daemon granted leaf {number} without its cgroup.procs"
                    )),
                }
            }
            (Reply::Leaf(Ok(None)), _) => Ok(None),
            (Reply::Leaf(Err(why)), _) => Err(why),
            _ => Err(WRONG_REPLY.to_owned()),
        }
    }

    fn left(&self, leaf: u64) -> Result<Option<u64>, String> {
        match self.client.ask(Ask::LeafLeft { leaf })? {
            Reply::Left(left) => left,
            _ => Err(WRONG_REPLY.to_owned()),
        }
    }

    fn released(&self, leaf: u64) -> Result<(), String> {
        match self.client.ask(Ask::LeafReleased { leaf })? {
            Reply::Released(released) => released,
            _ => Err(WRONG_REPLY.to_owned()),
        }
    }
}
