//! Where a jail runs. A `jailed` block and a service's own jail send their code to a
//! [`JailHost`] as a [`Start`], and take back how it ended as [`Jailed`]. [`InProcessJail`], the
//! default, runs the code on a thread of this process, as a child interpreter over a memory
//! link, which the calling thread serves with a [`JailServer`]; a host in another process would
//! carry the same frames over a link of its own.

use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

use super::{Ctl, Evaluator, Interpreter, RUN_STACK};
use crate::action::ActionHandle;
use crate::context::{HeldLane, RunContext, RunToken};
use crate::control::ControlHandle;
use crate::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use crate::inbox::Inbox;
use crate::jail::client::{JailClient, StopMirror};
use crate::jail::link::{JailLink, MemoryLink};
use crate::jail::proxy::{
    channel_mask, ChannelActions, ChannelControl, ChannelCounts, ChannelInbox, ChannelLanes,
    ChannelLog, ChannelPluginCalls, ChannelReporter, ChannelTrace, ChannelWorker, RemotePlace,
};
use crate::jail::server::{JailServer, OWN_NODE};
use crate::jail::wire::{Done, Ended, Program, Start, StartBody};
use crate::log::CapturedOutput;
use crate::queue::LaneHost;
use crate::report::ReportHandle;
use crate::sync::{lock, StopToken};
use crate::trace::TraceHandle;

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
        .with_tools(interp.tools);
        Jailed(server.serve(link, self.start, self.ctx))
    }

    /// The stop of the scope the jail runs for.
    pub(crate) fn stop(&self) -> &StopToken {
        &self.ctx.stop
    }

    /// A jail that could not be started, for `why`: the failure is on the scope's trace node, as
    /// a serve that fails leaves it.
    pub(crate) fn cannot_start(&self, why: String) -> Jailed {
        self.ctx.trace.failed(self.ctx.trace_node, why.clone());
        Jailed(Err(why))
    }

    /// The jail's side, which holds the interpreter and the context only: the start crosses to it
    /// as frames, never as a value.
    pub(crate) fn child_side(&self) -> JailChild<'j, 'a> {
        JailChild {
            interp: self.interp,
            ctx: self.ctx,
        }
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
        let (daemon_end, jail_end) = MemoryLink::pair();
        let jail_end: Arc<dyn JailLink> = Arc::new(jail_end);
        let child = jail.child_side();
        let mirror = StopMirror::child_of(jail.stop());
        std::thread::scope(|scope| {
            let end = Arc::clone(&jail_end);
            let spawned = std::thread::Builder::new()
                .name("jail".to_owned())
                .stack_size(RUN_STACK)
                .spawn_scoped(scope, move || {
                    let _closing = CloseOnDrop(Arc::clone(&end));
                    child.run(end, mirror);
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
            skill_prep: interp.skill_prep.clone(),
        }
    }
}

/// The jail's side of an in-process channel: the interpreter and the context of the scope it
/// runs for, whose local seams it borrows and whose clock, log clock and prefix it takes.
pub(crate) struct JailChild<'j, 'a> {
    interp: &'j Interpreter<'a>,
    ctx: &'j RunContext,
}

impl JailChild<'_, '_> {
    /// Connects over `link`, rebuilds the context and the interpreter from the start the daemon
    /// sends, runs its body and sends how it ended. A start that never comes ends the jail
    /// there, which the serve takes as a link that ended.
    pub(crate) fn run(self, link: Arc<dyn JailLink>, mirror: StopMirror) {
        let Ok((client, start)) = JailClient::connect(link, mirror) else {
            return;
        };
        let parent = self.interp;
        let Start {
            program,
            body,
            context: snapshot,
            spent,
        } = start;
        let stop = client.stop().clone();
        let service = snapshot.service.clone().unwrap_or_default();

        let dialer = Arc::new(ReportDialer(self.ctx.report.clone()));
        let reporter = ChannelReporter::new(Arc::clone(&client), dialer);
        let trace = TraceHandle::new(
            Arc::new(ChannelTrace::new(Arc::clone(&client))),
            service.clone(),
            self.ctx.trace.clock(),
        );
        let mask = channel_mask(Arc::clone(&client));
        mask.extend(&snapshot.mask);
        let captured_output = self
            .ctx
            .captured_output
            .as_ref()
            .filter(|_| snapshot.capture)
            .map(|capture| CapturedOutput {
                sink: Arc::new(ChannelLog::capture(Arc::clone(&client))),
                prefix: Arc::clone(&capture.prefix),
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
            backing_store: snapshot.backing_store,
            stop,
            report: ReportHandle::new(Arc::new(reporter), service),
            control: if snapshot.control {
                ControlHandle::ported(Arc::new(ChannelControl::new(Arc::clone(&client))))
            } else {
                ControlHandle::noop()
            },
            service: snapshot.service,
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
            counts: Arc::new(ChannelCounts::new(
                Arc::clone(&client),
                &snapshot.run_token,
                snapshot.branch_seq,
                snapshot.session_seq,
            )),
        }
        .masked();

        let worker = ChannelWorker::new(parent.worker, Arc::clone(&client));
        let plugin_calls = ChannelPluginCalls::new(Arc::clone(&client));
        let lanes = ChannelLanes::new(Arc::clone(&client));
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
            skill_prep: &program.skill_prep,
            queues: &program.queues,
            lanes: parent.lanes.map(|_| &lanes as &dyn LaneHost),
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
        // A daemon that cannot be reached has the serve's own failure to show for it.
        let _ = client.done(done);
    }
}
