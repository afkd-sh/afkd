//! Where a jail runs. A `jailed` block and a service's own jail send their code to a
//! [`JailHost`] as a [`Start`], and take back how it ended as [`Jailed`]. [`InProcessJail`], the
//! default, runs the code on a thread of this process, as a child interpreter over a memory
//! link, which the calling thread serves with a [`JailServer`]; a host in another process
//! carries the same frames over a link of its own, and runs the child side as a
//! [`JailChannel`] over the seams of that process.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use afkd_lang::{Agent, Value};

use super::{Ctl, Evaluator, Interpreter, RUN_STACK};
use crate::action::ActionHandle;
use crate::context::{HeldLane, RunContext, RunToken};
use crate::control::ControlHandle;
use crate::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use crate::filesystem::FileSystem;
use crate::http::HttpClient;
use crate::inbox::Inbox;
use crate::jail::client::{JailClient, StopMirror};
use crate::jail::leaf::RemoteLeaves;
use crate::jail::link::{JailLink, MemoryLink};
use crate::jail::proxy::{
    channel_mask, ChannelActions, ChannelControl, ChannelCounts, ChannelInbox, ChannelLanes,
    ChannelLeaves, ChannelLog, ChannelPluginCalls, ChannelReporter, ChannelSkills, ChannelTrace,
    ChannelWorker, RemotePlace,
};
use crate::jail::server::{JailServer, OWN_NODE};
use crate::jail::wire::{Done, Ended, Program, Start, StartBody};
use crate::log::{CapturedOutput, LogSink};
use crate::logclock::LogClock;
use crate::queue::LaneHost;
use crate::report::ReportHandle;
use crate::sync::{lock, StopToken};
use crate::tools::ToolHost;
use crate::trace::TraceHandle;
use crate::worktree::Worktrees;

/// Runs the code of a jail: a `jailed` block's or a service's own slot's, confined by the
/// policy its start's context carries.
pub trait JailHost: Sync {
    /// Runs `jail`: sends it its start, serves what it asks and tells until it is done, and
    /// gives how it ended. The jail's trace, log and report events, its places on lanes and
    /// its plugin calls reach the handles of the scope it runs for while it is served.
    fn run(&self, jail: &Jail<'_, '_>) -> Jailed;
}

/// A jail to run: the parent interpreter whose seams its code borrows or reaches by asking, the
/// [`Start`] it is sent and the context of the scope it runs for.
pub struct Jail<'j, 'a> {
    interp: &'j Interpreter<'a>,
    start: &'j Start,
    ctx: &'j RunContext,
}

impl std::fmt::Debug for Jail<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jail")
            .field("start", &self.start)
            .finish_non_exhaustive()
    }
}

impl<'j, 'a> Jail<'j, 'a> {
    /// The jail that runs `start` for the scope of `ctx`, over the seams of `interp`.
    pub(crate) fn new(interp: &'j Interpreter<'a>, start: &'j Start, ctx: &'j RunContext) -> Self {
        Self { interp, start, ctx }
    }

    /// Sends `link` the start, and serves the jail over it until it is done.
    pub(crate) fn serve(&self, link: &dyn JailLink) -> Jailed {
        let interp = self.interp;
        let server = JailServer::new(
            interp.worker,
            interp.plugin_calls,
            interp.lanes,
            interp.clock,
        )
        .with_tools(interp.tools)
        .with_skills(interp);
        Jailed(server.serve(link, self.start, self.ctx))
    }

    /// Sends `link` the start, and serves a jail that runs in a process of its own over it until
    /// it is done: as the jail's own would, with the cgroup leaves it asks for made through
    /// `leaves`, the lines its command runner streams written to `output`, and `tools` the host
    /// asked which tool server directories the jail holds open. When the link ends before the
    /// jail is done, `ended` says why its process ended, and the scope fails with that.
    pub fn serve_child(
        &self,
        link: &dyn JailLink,
        leaves: &dyn RemoteLeaves,
        output: &dyn LogSink,
        tools: &(dyn ToolHost + Sync),
        ended: &(dyn Fn() -> String + Sync),
    ) -> Jailed {
        let interp = self.interp;
        let server = JailServer::new(
            interp.worker,
            interp.plugin_calls,
            interp.lanes,
            interp.clock,
        )
        .with_tools(tools)
        .with_leaves(leaves)
        .with_output(output)
        .with_skills(interp)
        .with_ended(ended);
        Jailed(server.serve(link, self.start, self.ctx))
    }

    /// Runs the jail as [`InProcessJail`] does, over the seams of its interpreter but for the
    /// ones `closed` names, which stand in for the daemon's file system, worktrees, http client,
    /// tool host and remote-daemon dialer: the host of a jail whose policy cannot be kept here
    /// has them refuse, and nothing of the block reaches the machine but what the daemon's own
    /// command runner and workers spawn under the policy.
    #[must_use]
    pub fn run_closed(&self, closed: ClosedSeams<'_>) -> Jailed {
        let p = self.interp;
        let interp = Interpreter {
            worker: p.worker,
            commands: p.commands,
            fs: closed.fs,
            worktrees: closed.worktrees,
            process: p.process,
            clock: p.clock,
            unix: p.unix,
            host: p.host,
            random: p.random,
            http: closed.http,
            procs: p.procs,
            agents: p.agents,
            sandboxes: p.sandboxes,
            skill_prep: p.skill_prep,
            skill_stager: p.skill_stager,
            queues: p.queues,
            lanes: p.lanes,
            plugin_calls: p.plugin_calls,
            tools: closed.tools,
            secrets: p.secrets,
            jails: p.jails,
        };
        run_in_process(&Jail::new(&interp, self.start, self.ctx), closed.dialer)
    }

    /// The context of the scope the jail runs for: its stop, which the host watches, its
    /// confinement, working and scratch directories and run token.
    #[must_use]
    pub fn context(&self) -> &RunContext {
        self.ctx
    }

    /// The stop of the scope the jail runs for.
    pub(crate) fn stop(&self) -> &StopToken {
        &self.ctx.stop
    }

    /// A jail that could not be started, for `why`: the failure is on the scope's trace node, as
    /// a serve that fails leaves it.
    #[must_use]
    pub fn cannot_start(&self, why: String) -> Jailed {
        self.ctx.trace.failed(self.ctx.trace_node, why.clone());
        Jailed(Err(why))
    }
}

/// The seams [`Jail::run_closed`] puts in place of the interpreter's own.
#[derive(Clone)]
pub struct ClosedSeams<'a> {
    /// In place of the file system `fs.*` and a scope's directories use.
    pub fs: &'a (dyn FileSystem + Sync),
    /// In place of the worktrees a `git.worktree` scope cuts.
    pub worktrees: &'a (dyn Worktrees + Sync),
    /// In place of the client `net` calls send with.
    pub http: &'a (dyn HttpClient + Sync),
    /// In place of the host a send opens its tool server through.
    pub tools: &'a (dyn ToolHost + Sync),
    /// In place of the dialer a call of a remote daemon is made through.
    pub dialer: Arc<dyn DaemonDialer>,
}

impl std::fmt::Debug for ClosedSeams<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClosedSeams").finish_non_exhaustive()
    }
}

/// How a jail ended: its [`Done`], or why the host could not run it.
#[derive(Debug)]
pub struct Jailed(Result<Done, String>);

impl Jailed {
    /// How it ended: `Err` is why the host failed, which it has recorded on the scope's trace
    /// node already.
    pub(crate) fn into_result(self) -> Result<Done, String> {
        self.0
    }
}

/// The default [`JailHost`]: the jail's code runs in a child interpreter on a thread of this
/// process, over an in-memory link. The child borrows the parent's local seams, reaches the rest
/// through the channel, and runs a jail inside it on this same host.
#[derive(Debug, Clone, Copy, Default)]
pub struct InProcessJail;

impl JailHost for InProcessJail {
    fn run(&self, jail: &Jail<'_, '_>) -> Jailed {
        run_in_process(jail, Arc::new(ReportDialer(jail.ctx.report.clone())))
    }
}

/// Runs `jail` in a child interpreter on a thread of this process over an in-memory link, its
/// calls of a remote daemon dialled through `dialer`.
fn run_in_process(jail: &Jail<'_, '_>, dialer: Arc<dyn DaemonDialer>) -> Jailed {
    let (daemon_end, jail_end) = MemoryLink::pair();
    let jail_end: Arc<dyn JailLink> = Arc::new(jail_end);
    let (interp, ctx) = (jail.interp, jail.ctx);
    let mirror = StopMirror::child_of(jail.stop());
    std::thread::scope(|scope| {
        let end = Arc::clone(&jail_end);
        let spawned = std::thread::Builder::new()
            .name("jail".to_owned())
            .stack_size(RUN_STACK)
            .spawn_scoped(scope, move || {
                let _closing = CloseOnDrop(Arc::clone(&end));
                // A start that never comes ends the jail there, which the serve takes as a
                // link that ended, as does a done that cannot be sent.
                let Ok(channel) = JailChannel::connect_mirrored(end, mirror) else {
                    return;
                };
                let parts = ChildParts {
                    dialer,
                    log_clock: ctx.trace.clock(),
                };
                let _ = channel.run(interp, parts);
            });
        let running = match spawned {
            Ok(running) => running,
            Err(why) => return jail.cannot_start(format!("the jail cannot be started: {why}")),
        };
        let served = catch_unwind(AssertUnwindSafe(|| jail.serve(&daemon_end)));
        daemon_end.close();
        let joined = running.join();
        match (joined, served) {
            (Err(panic), _) | (Ok(()), Err(panic)) => resume_unwind(panic),
            (Ok(()), Ok(jailed)) => jailed,
        }
    })
}

/// Closes the jail's end of a link when dropped, so a child that ends any way at all ends the
/// serve, instead of leaving it to wait for a frame that never comes.
struct CloseOnDrop(Arc<dyn JailLink>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The daemon calls of a remote daemon, dialled through the report handle of the scope the jail
/// runs for, so they never cross the channel.
struct ReportDialer(ReportHandle);

impl DaemonDialer for ReportDialer {
    fn call(
        &self,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.0.daemon_call(target, request, stop)
    }

    fn quit_local(&self) -> Result<(), String> {
        self.0.quit_requested()
    }

    fn reload_local(&self) -> Result<(), String> {
        self.0.reload_requested()
    }
}

impl Program {
    /// The program `interp` runs against, as the jail is sent it.
    pub(crate) fn of(interp: &Interpreter<'_>) -> Self {
        Self {
            procs: interp.procs.to_vec(),
            agents: interp.agents.to_vec(),
            jails: interp.sandboxes.to_vec(),
            queues: interp.queues.to_vec(),
            secrets: interp.secrets.clone(),
            daemon_kinds: interp
                .agents
                .iter()
                .filter(|agent| interp.worker.runs_in_daemon(&agent.worker_kind))
                .map(|agent| {
                    (
                        agent.worker_kind.clone(),
                        interp.worker.blank_reply_fields(&agent.worker_kind),
                    )
                })
                .collect(),
            lanes: interp.lanes.is_some(),
        }
    }
}

/// What the jail's side takes from the process it runs in, which the daemon cannot send: how a
/// remote daemon is dialled, and the clock the trace stamps its nodes from.
pub struct ChildParts {
    /// Dials a call of a remote daemon from inside the jail, so it never crosses the channel.
    pub dialer: Arc<dyn DaemonDialer>,
    /// The clock the jail's trace stamps each node it opens from.
    pub log_clock: Arc<dyn LogClock>,
}

impl std::fmt::Debug for ChildParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildParts").finish_non_exhaustive()
    }
}

/// The jail's side of a channel, connected: the [`Start`] the daemon sent, and the client its
/// requests go through. [`run`](Self::run) runs the body it carries over the seams of the
/// process the jail runs in.
pub struct JailChannel {
    client: Arc<JailClient>,
    start: Start,
}

impl std::fmt::Debug for JailChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JailChannel")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl JailChannel {
    /// Reads the daemon's start off `link`, with a mirror of its stop that only the daemon's
    /// stop flips.
    ///
    /// # Errors
    ///
    /// `Err` is why the jail cannot run: the link ended before the start, the first frame is
    /// no message of the set or no start, or the reader thread could not be started.
    pub fn connect(link: Arc<dyn JailLink>) -> Result<Self, String> {
        Self::connect_mirrored(link, StopMirror::new())
    }

    /// [`connect`](Self::connect) with the mirror of the daemon's stop `mirror`.
    pub(crate) fn connect_mirrored(
        link: Arc<dyn JailLink>,
        mirror: StopMirror,
    ) -> Result<Self, String> {
        let (client, start) = JailClient::connect(link, mirror)?;
        Ok(Self { client, start })
    }

    /// The source of the cgroup leaves this jail's spawns ask the daemon for.
    #[must_use]
    pub fn leaves(&self) -> Arc<dyn RemoteLeaves> {
        Arc::new(ChannelLeaves::new(Arc::clone(&self.client)))
    }

    /// The sink a command runner of this jail streams its output to: the daemon's.
    #[must_use]
    pub fn output(&self) -> Arc<dyn LogSink> {
        Arc::new(ChannelLog::output(Arc::clone(&self.client)))
    }

    /// The agents the program the daemon sent names, which the jail builds its workers over.
    #[must_use]
    pub fn agents(&self) -> &[Agent] {
        &self.start.program.agents
    }

    /// The agent kinds that run in the daemon, whatever the jail's workers know, each with the
    /// reply fields it declares at their zero.
    #[must_use]
    pub fn daemon_kinds(&self) -> &BTreeMap<String, BTreeMap<String, Value>> {
        &self.start.program.daemon_kinds
    }

    /// Rebuilds the context and the interpreter from the start the daemon sent, runs its body
    /// over `seams`, which it borrows for everything the jail does itself, and sends how it
    /// ended.
    ///
    /// # Errors
    ///
    /// `Err` is why the daemon cannot be told how it ended; its serve has its own failure to
    /// show for it.
    pub fn run(self, seams: &Interpreter<'_>, parts: ChildParts) -> Result<(), String> {
        let Self { client, start } = self;
        let parent = seams;
        let Start {
            mut program,
            body,
            context: snapshot,
            spent,
        } = start;
        let stop = client.stop().clone();
        let service = snapshot.service.clone().unwrap_or_default();

        let reporter = ChannelReporter::new(Arc::clone(&client), parts.dialer);
        let trace = TraceHandle::new(
            Arc::new(ChannelTrace::new(Arc::clone(&client))),
            service.clone(),
            parts.log_clock,
        );
        let mask = channel_mask(Arc::clone(&client));
        mask.extend(&snapshot.mask);
        let captured_output = snapshot.capture.map(|prefix| CapturedOutput {
            sink: Arc::new(ChannelLog::capture(Arc::clone(&client))),
            prefix: Arc::from(prefix),
            node: None,
        });
        let lanes_held = snapshot
            .lanes
            .iter()
            .map(|(number, lane, shared)| HeldLane {
                place: RemotePlace::held(Arc::clone(&client), *number, lane, stop.clone()),
                shared: *shared,
            })
            .collect();
        let ctx = RunContext {
            working_dir: snapshot.working_dir,
            scratch_dir: snapshot.scratch_dir,
            run_token: RunToken::new(snapshot.run_token.clone()),
            extra_env: snapshot.extra_env,
            sandbox: snapshot.sandbox,
            // Leave the flag off: a jail host runs inside a jail, never the built-in one, so
            // its stack is not empty.
            unconfined: false,
            backing_store: snapshot.backing_store,
            stop,
            report: ReportHandle::new(Arc::new(reporter), service),
            control: if snapshot.control {
                ControlHandle::ported(Arc::new(ChannelControl::new(Arc::clone(&client))))
            } else {
                ControlHandle::noop()
            },
            service: snapshot.service,
            configuration: snapshot.configuration,
            log: Arc::new(ChannelLog::log(Arc::clone(&client))),
            captured_output,
            trace,
            trace_node: Some(OWN_NODE),
            inbox: if snapshot.inbox {
                Inbox::ported(Arc::new(ChannelInbox::new(Arc::clone(&client))))
            } else {
                Inbox::detached()
            },
            claim: snapshot.claim,
            actions: ActionHandle::new(Arc::new(ChannelActions::new(Arc::clone(&client)))),
            post_run: snapshot.post_run,
            payload: snapshot.payload,
            slot_values: snapshot.slot_values,
            mask,
            lanes_held,
            locks_held: snapshot.locks,
            worktrees_held: snapshot.worktrees,
            calls: snapshot.calls,
            // The jail's evaluator sums its own nodes, and the daemon folds the jail's total
            // into the sums around the block.
            usage_sums: Vec::new(),
            counts: Arc::new(ChannelCounts::new(
                Arc::clone(&client),
                &snapshot.run_token,
                snapshot.branch_seq,
                snapshot.session_seq,
            )),
        }
        .masked();

        let daemon_kinds = std::mem::take(&mut program.daemon_kinds);
        let worker = ChannelWorker::new(parent.worker, Arc::clone(&client), daemon_kinds);
        let plugin_calls = ChannelPluginCalls::new(Arc::clone(&client));
        let lanes = ChannelLanes::new(Arc::clone(&client));
        let skills = ChannelSkills::new(Arc::clone(&client));
        let interp = Interpreter {
            worker: &worker,
            commands: parent.commands,
            fs: parent.fs,
            worktrees: parent.worktrees,
            process: parent.process,
            clock: parent.clock,
            unix: parent.unix,
            host: parent.host,
            random: parent.random,
            http: parent.http,
            procs: &program.procs,
            agents: &program.agents,
            sandboxes: &program.jails,
            // A process jail's is the empty default, which it never uses: its sends stage
            // through `skills`, in the daemon.
            skill_prep: parent.skill_prep,
            skill_stager: Some(&skills),
            queues: &program.queues,
            lanes: program.lanes.then_some(&lanes as &dyn LaneHost),
            plugin_calls: &plugin_calls,
            tools: parent.tools,
            secrets: &program.secrets,
            jails: parent.jails,
        };
        let evaluator = Evaluator {
            seams: &interp,
            usage: Mutex::default(),
            deferred: Mutex::default(),
            sessions: Mutex::default(),
            spent: Mutex::new(spent),
        };
        let ended = match body {
            StartBody::Slot(code) => evaluator
                .slot_code(&code, &ctx)
                .map(|()| Ended::Ctl(Ctl::Next)),
            StartBody::Block {
                block,
                mut frame,
                value_used: true,
            } => evaluator
                .block_value(&mut frame, &block, &ctx)
                .map(Ended::Value),
            StartBody::Block {
                block,
                mut frame,
                value_used: false,
            } => evaluator.block(&mut frame, &block, &ctx).map(Ended::Ctl),
        };
        let done = Done {
            ended,
            usage: *lock(&evaluator.usage),
            spending: lock(&evaluator.spent).clone(),
            deferred: std::mem::take(&mut *lock(&evaluator.deferred)),
        };
        client.done(done)
    }
}
