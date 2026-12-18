//! The closed message set a jail channel carries. [`Up`] frames go from the jail to the
//! daemon: a fire-and-forget [`Event`], an [`Ask`] that gets exactly one [`Reply`] by its id,
//! and the [`Done`] that ends the run. [`Down`] frames go to the jail: its [`Start`], the
//! replies, and a [`Stop`](Down::Stop). Every message encodes as JSON through the link's codec.
//!
//! A trace node is named by the id the jail gave it, its child id, and 0 is the node of the
//! scope the jail runs for, which the daemon knows by another id or by none.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use afkd_lang::ir;
use afkd_lang::{Agent, LifecycleAction, Queue, ReplyShape, Secrets, Value, Workflow};
use serde::{Deserialize, Serialize};

use crate::action::{ActionEnd, PostRun};
use crate::context::RunContext;
use crate::control::LifecycleOutcome;
use crate::daemoncall::{DaemonReply, DaemonRequest};
use crate::eval::{Ctl, Fault, Frame, SelfAction, Spending, Usage, Val};
use crate::log::LogStream;
use crate::payload::Payload;
use crate::queue::Place;
use crate::sandbox::{SandboxPolicy, SandboxStack};
use crate::signal::Signal;
use crate::tools::ToolMount;
use crate::trace::{NodeKind, NodeStatus, OutSize};
use crate::worker::{RunOutcome, WorkerError, WorkerTask};
use crate::worktree::{BackingStore, Worktree};

/// A frame from the jail to the daemon.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Up {
    /// Something that happened, which nothing answers.
    Event(Event),
    /// A request the daemon answers with one [`Down::Reply`] carrying `id`.
    Ask {
        /// The jail's own number for the request, unique among those it has open.
        id: u64,
        /// What it asks.
        ask: Ask,
    },
    /// How the run ended, the last frame.
    Done(Box<Done>),
}

/// A fire-and-forget message from the jail.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Event {
    /// A trace node opened: [`TraceHandle::opened`](crate::trace::TraceHandle::opened).
    Opened {
        /// The jail's id for the node, new, and never 0.
        id: u64,
        /// The enclosing node.
        parent: Option<u64>,
        /// Which kind of step it is.
        kind: NodeKind,
        /// The headline label.
        label: String,
        /// The secondary detail.
        detail: String,
    },
    /// A trace node closed: [`TraceHandle::closed`](crate::trace::TraceHandle::closed).
    Closed {
        /// The id of the node that closed.
        id: u64,
        /// Its terminal status.
        status: NodeStatus,
        /// The span it took, in milliseconds.
        elapsed_ms: u64,
        /// The size of its output.
        out: Option<OutSize>,
        /// The subtree's agent cost.
        cost: Option<f64>,
        /// The subtree's agent turns.
        turns: Option<u32>,
        /// The subtree's agent tokens.
        tokens: Option<u64>,
    },
    /// Why a step failed: [`TraceHandle::failed`](crate::trace::TraceHandle::failed).
    Failed {
        /// The node of the step, or `None` for the run itself.
        id: Option<u64>,
        /// The error.
        error: String,
    },
    /// An open node's label changed:
    /// [`TraceHandle::relabeled`](crate::trace::TraceHandle::relabeled).
    Relabeled {
        /// The id of the node.
        id: u64,
        /// Its new label.
        label: String,
    },
    /// What an agent said: [`TraceHandle::said`](crate::trace::TraceHandle::said).
    Said {
        /// The node the text belongs to.
        parent: Option<u64>,
        /// The text.
        text: String,
    },
    /// An event for the run's observer.
    Report(ReportEvent),
    /// One line for the run's log sink.
    Log {
        /// The stream it belongs to.
        stream: LogStream,
        /// The line, as raw bytes.
        line: Vec<u8>,
        /// The trace node that wrote it.
        node: Option<u64>,
    },
    /// One line of a child's captured output, for the run's capture sink.
    Captured {
        /// The stream it belongs to.
        stream: LogStream,
        /// The line, as raw bytes.
        line: Vec<u8>,
        /// The trace node the child ran under.
        node: Option<u64>,
    },
    /// One line of a `$` line's or `sh(…)` call's output, for the sink the daemon's command
    /// runner writes its own to.
    Output {
        /// The stream it belongs to.
        stream: LogStream,
        /// The line, as raw bytes, framed with the runner's prefix.
        line: Vec<u8>,
        /// The trace node the command ran under.
        node: Option<u64>,
    },
    /// Secrets the run met, which the daemon's mask learns.
    Mask(Secrets),
    /// The jail gave back its place on a lane for an `unqueue` block.
    StepAside {
        /// The place, as [`Reply::Taken`] or the [`ContextSnapshot`] numbered it.
        place: u64,
    },
    /// Actions on the running service, to send now that the code has ended.
    Deferred(Vec<SelfAction>),
}

/// What a [`ReportHandle`](crate::report::ReportHandle) is told, for the events that answer
/// nothing.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum ReportEvent {
    /// A breadcrumb-worthy step was entered.
    StepEntered {
        /// Its breadcrumb.
        breadcrumb: String,
    },
    /// One agent send finished.
    AgentFinished {
        /// The turns, when confirmed.
        turns: Option<u32>,
        /// The tokens, when confirmed.
        tokens: Option<u64>,
        /// The cost, when confirmed.
        cost: Option<f64>,
    },
    /// A `with queue(…)` block waits in the line for a lane.
    RunQueueWaiting {
        /// The lane.
        queue: String,
    },
    /// The wait the last [`RunQueueWaiting`](Self::RunQueueWaiting) announced has ended.
    RunQueueEntered,
    /// A diagnostic of afkd's own.
    ServiceError {
        /// What went wrong.
        reason: String,
    },
}

/// What a request carries of the context it comes from, for a plugin call, whose child runs
/// under the calling context's directory, token, environment, confinement and backing store.
#[derive(Serialize, Deserialize)]
pub(crate) struct CallFrame {
    /// The trace node the call runs under.
    pub(crate) node: Option<u64>,
    /// The directory the call runs in.
    pub(crate) working_dir: PathBuf,
    /// The run's token.
    pub(crate) run_token: String,
    /// The environment merged over the child's.
    pub(crate) extra_env: BTreeMap<String, String>,
    /// The confinement the child runs under.
    pub(crate) sandbox: SandboxStack,
    /// The backing store a confined child in a worktree body must reach.
    pub(crate) backing_store: BackingStore,
}

impl std::fmt::Debug for CallFrame {
    /// Prints every field, and `extra_env`'s names without their values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallFrame")
            .field("node", &self.node)
            .field("working_dir", &self.working_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env.keys())
            .field("sandbox", &self.sandbox)
            .field("backing_store", &self.backing_store)
            .finish()
    }
}

impl CallFrame {
    /// The frame of `ctx`, its trace node named `node`.
    #[must_use]
    pub(crate) fn of(ctx: &RunContext, node: Option<u64>) -> Self {
        Self {
            node,
            working_dir: ctx.working_dir.clone(),
            run_token: ctx.run_token.as_str().to_owned(),
            extra_env: ctx.extra_env.clone(),
            sandbox: ctx.sandbox.clone(),
            backing_store: ctx.backing_store.clone(),
        }
    }
}

/// A request from the jail; each gets one [`Reply`].
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Ask {
    /// The reporter's name for the machine the run is on: answered by [`Reply::Text`].
    Machine,
    /// A line from the user, shown `prompt`: answered by [`Reply::Text`].
    ReadLine {
        /// The prompt.
        prompt: String,
    },
    /// One line for the log sink, saying whether it was written: answered by
    /// [`Reply::Written`].
    TryWriteLine {
        /// The stream it belongs to.
        stream: LogStream,
        /// The line, as raw bytes.
        line: Vec<u8>,
        /// The trace node that wrote it.
        node: Option<u64>,
    },
    /// A place on the lane `lane`, waited for under the trace node `node`: answered by
    /// [`Reply::Taken`].
    Take {
        /// The lane.
        lane: String,
        /// The member whose pass the place spends.
        member: String,
        /// The level and weight it waits at.
        place: Place,
        /// The trace node the wait is opened under.
        node: Option<u64>,
    },
    /// Gives the place back for good, with the signal its body ended on: answered by
    /// [`Reply::Ack`] once the place is released.
    Leave {
        /// The place.
        place: u64,
        /// How the body that held it ended.
        signal: Signal,
    },
    /// Takes the place again after an `unqueue` block: answered by [`Reply::Stepped`].
    StepBack {
        /// The place.
        place: u64,
    },
    /// An `afkd.start`, `stop`, `restart` or `run` on another service: answered by
    /// [`Reply::Lifecycle`].
    Lifecycle {
        /// The verb.
        action: LifecycleAction,
        /// The service.
        name: String,
        /// Whether to wait for the supervisor's answer.
        wait: bool,
        /// How long the wait may take.
        timeout: Duration,
    },
    /// `afkd.is_stopping`: answered by [`Reply::Flag`].
    IsStopping,
    /// `afkd.quit`: answered by [`Reply::Requested`].
    Quit,
    /// `afkd.reload`: answered by [`Reply::Requested`].
    Reload,
    /// `afkd.set_capacity`, and `afkd.reset_capacity` too, since the jail holds the declared
    /// queues itself: answered by [`Reply::Ack`].
    SetCapacity {
        /// The lane.
        queue: String,
        /// The places it admits.
        capacity: usize,
    },
    /// `afkd.get_capacity`: answered by [`Reply::Capacity`].
    GetCapacity {
        /// The lane.
        queue: String,
    },
    /// The token of the run's next `parallel` branch: answered by [`Reply::Token`].
    NextBranch,
    /// The number of the run's next session: answered by [`Reply::Count`].
    NextSession,
    /// Every message the inbox holds: answered by [`Reply::Messages`].
    DrainInbox,
    /// Whether the plugin `install`'s actions go to the trigger's own child: answered by
    /// [`Reply::Flag`].
    TriggerServes {
        /// The plugin's install name.
        install: String,
    },
    /// An action of the trigger's own plugin: answered by [`Reply::Action`].
    TriggerCall {
        /// The plugin's install name.
        install: String,
        /// The action.
        action: String,
        /// Its arguments, in written order.
        args: Vec<(Option<String>, Value)>,
    },
    /// A withable scope of the trigger's own plugin to set up: answered by [`Reply::Scope`].
    TriggerEnter {
        /// The plugin's install name.
        install: String,
        /// The withable.
        withable: String,
        /// Its arguments, in written order.
        args: Vec<(Option<String>, Value)>,
    },
    /// Tears a trigger scope down: answered by [`Reply::Exited`].
    TriggerExit {
        /// The scope, as [`Reply::Scope`] numbered it.
        scope: u64,
    },
    /// An action of a plugin that no trigger child serves: answered by [`Reply::Action`].
    PluginCall {
        /// The plugin's install name.
        install: String,
        /// The action.
        action: String,
        /// Its arguments, in written order.
        args: Vec<(Option<String>, Value)>,
        /// The context it runs in.
        frame: CallFrame,
    },
    /// A withable scope of a plugin no trigger child serves to set up: answered by
    /// [`Reply::Scope`].
    PluginEnter {
        /// The plugin's install name.
        install: String,
        /// The withable.
        withable: String,
        /// Its arguments, in written order.
        args: Vec<(Option<String>, Value)>,
        /// The context it runs in.
        frame: CallFrame,
    },
    /// Tears a plugin scope down: answered by [`Reply::Exited`].
    PluginExit {
        /// The scope, as [`Reply::Scope`] numbered it.
        scope: u64,
    },
    /// An agent's task to run in the daemon: answered by [`Reply::Ran`].
    Worker(Box<WireTask>),
    /// A call of the local daemon, which a script's run dials through its reporter: answered by
    /// [`Reply::Daemon`].
    DaemonCall(DaemonRequest),
    /// A scope for a child the jail is about to spawn, under the memory and swap ceilings
    /// it composed (`None` for an axis it leaves unset): answered by [`Reply::Leaf`].
    LeafEnter {
        /// The run token the leaf is named for.
        token: String,
        /// The memory ceiling the child asks for, in bytes.
        memory: Option<u64>,
        /// The swap ceiling the child asks for, in bytes.
        swap: Option<u64>,
    },
    /// The child of a leaf has left it: answered by [`Reply::Left`].
    LeafLeft {
        /// The leaf, as [`Reply::Leaf`] numbered it.
        leaf: u64,
    },
    /// The child of a leaf was detached: the leaf is let go of, not ended, and lives until its
    /// last process exits or the daemon's unit stops. Answered by [`Reply::Released`].
    LeafReleased {
        /// The leaf, as [`Reply::Leaf`] numbered it.
        leaf: u64,
    },
    /// The skills an agent of `worker_kind` declares, to resolve and stage in the daemon, which
    /// alone sees the directories they live in: answered by [`Reply::Staged`].
    StageSkills {
        /// The agent's worker kind.
        worker_kind: String,
        /// The skill names as the agent declares them.
        skills: Vec<String>,
    },
}

/// A [`WorkerTask`] as it crosses the channel: every field but the three that are handles of the
/// daemon's, which the daemon fills from the context, the trace, the capture sink and the inbox.
#[derive(Serialize, Deserialize)]
pub(crate) struct WireTask {
    /// [`WorkerTask::agent_name`].
    pub(crate) agent_name: String,
    /// [`WorkerTask::worker_kind`].
    pub(crate) worker_kind: String,
    /// [`WorkerTask::prompt`].
    pub(crate) prompt: String,
    /// [`WorkerTask::working_dir`].
    pub(crate) working_dir: PathBuf,
    /// [`WorkerTask::run_token`].
    pub(crate) run_token: String,
    /// [`WorkerTask::extra_env`].
    pub(crate) extra_env: BTreeMap<String, String>,
    /// [`WorkerTask::granted_dirs`].
    pub(crate) granted_dirs: Vec<PathBuf>,
    /// [`WorkerTask::scratch_dir`].
    pub(crate) scratch_dir: Option<PathBuf>,
    /// [`WorkerTask::read_only_carveouts`].
    pub(crate) read_only_carveouts: Vec<PathBuf>,
    /// [`WorkerTask::read_only_paths`].
    pub(crate) read_only_paths: Vec<PathBuf>,
    /// [`WorkerTask::skill_staging_dir`].
    pub(crate) skill_staging_dir: Option<PathBuf>,
    /// [`WorkerTask::sandbox`].
    pub(crate) sandbox: SandboxStack,
    /// [`WorkerTask::sandbox_context`].
    pub(crate) sandbox_context: BTreeMap<String, String>,
    /// Whether the task carries the run's trace handle.
    pub(crate) traced: bool,
    /// The jail's id of the node [`WorkerTask::trace_parent`] names.
    pub(crate) trace_parent: Option<u64>,
    /// Whether the task carries the run's capture sink, tagged with that node.
    pub(crate) captured: bool,
    /// [`WorkerTask::claim`].
    pub(crate) claim: Option<String>,
    /// [`WorkerTask::service_name`].
    pub(crate) service_name: Option<String>,
    /// [`WorkerTask::session`].
    pub(crate) session: Option<String>,
    /// [`WorkerTask::reply`].
    pub(crate) reply: Option<ReplyShape>,
    /// [`WorkerTask::made`].
    pub(crate) made: Option<std::sync::Arc<Agent>>,
    /// [`WorkerTask::tools`].
    pub(crate) tools: Option<ToolMount>,
}

impl std::fmt::Debug for WireTask {
    /// Prints every field, and `extra_env`'s names without their values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireTask")
            .field("agent_name", &self.agent_name)
            .field("worker_kind", &self.worker_kind)
            .field("prompt", &self.prompt)
            .field("working_dir", &self.working_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env.keys())
            .field("granted_dirs", &self.granted_dirs)
            .field("scratch_dir", &self.scratch_dir)
            .field("read_only_carveouts", &self.read_only_carveouts)
            .field("read_only_paths", &self.read_only_paths)
            .field("skill_staging_dir", &self.skill_staging_dir)
            .field("sandbox", &self.sandbox)
            .field("sandbox_context", &self.sandbox_context)
            .field("traced", &self.traced)
            .field("trace_parent", &self.trace_parent)
            .field("captured", &self.captured)
            .field("claim", &self.claim)
            .field("service_name", &self.service_name)
            .field("session", &self.session)
            .field("reply", &self.reply)
            .field("made", &self.made)
            .field("tools", &self.tools)
            .finish()
    }
}

impl WireTask {
    /// The task `task` as it crosses the channel: its trace parent is a jail id already, and it
    /// is `traced` or `captured` when it carries a handle for either.
    #[must_use]
    pub(crate) fn of(task: &WorkerTask) -> Self {
        Self {
            agent_name: task.agent_name.clone(),
            worker_kind: task.worker_kind.clone(),
            prompt: task.prompt.clone(),
            working_dir: task.working_dir.clone(),
            run_token: task.run_token.clone(),
            extra_env: task.extra_env.clone(),
            granted_dirs: task.granted_dirs.clone(),
            scratch_dir: task.scratch_dir.clone(),
            read_only_carveouts: task.read_only_carveouts.clone(),
            read_only_paths: task.read_only_paths.clone(),
            skill_staging_dir: task.skill_staging_dir.clone(),
            sandbox: task.sandbox.clone(),
            sandbox_context: task.sandbox_context.clone(),
            traced: task.trace.is_some(),
            trace_parent: task.trace_parent,
            captured: task.log_capture.is_some(),
            claim: task.claim.clone(),
            service_name: task.service_name.clone(),
            session: task.session.clone(),
            reply: task.reply.clone(),
            made: task.made.clone(),
            tools: task.tools.clone(),
        }
    }
}

/// The one answer to an [`Ask`], by the kind of thing it answers with.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    /// The machine's name or the line the user typed, or `None`.
    Text(Option<String>),
    /// Whether a line was written, or why not.
    Written(Result<(), String>),
    /// The place taken, or `None` when a cancel cut the wait.
    Taken(Option<u64>),
    /// The request was carried out.
    Ack,
    /// How an `unqueue` block's step back ended.
    Stepped {
        /// Whether the place is held again; `false` only when a stop won the wait.
        held: bool,
        /// Whether the wait for it had to wait.
        waited: bool,
    },
    /// How a lifecycle command ended, `None` when it was queued without waiting.
    Lifecycle(Option<LifecycleOutcome>),
    /// A yes or a no.
    Flag(bool),
    /// A request that may be refused, with the refusal's reason.
    Requested(Result<(), String>),
    /// A lane's capacity, `None` for one never minted.
    Capacity(Option<usize>),
    /// A `parallel` branch's run token.
    Token(String),
    /// A session's number.
    Count(usize),
    /// The messages the inbox held, oldest first.
    Messages(Vec<String>),
    /// How a plugin action ended, or the fault that fails its call site.
    Action(Result<ActionEnd, String>),
    /// The scope set up, as the number the exit asks for, or why not.
    Scope(Result<u64, String>),
    /// How a scope's teardown ended.
    Exited(Result<(), String>),
    /// How an agent's task ended.
    Ran(Result<RunOutcome, WorkerError>),
    /// What a call of the local daemon came to.
    Daemon(DaemonReply),
    /// The leaf made for an [`Ask::LeafEnter`], as the number [`Ask::LeafLeft`] asks for, or
    /// `None` when the daemon caps nothing and nothing was asked, or why not. The frame carries
    /// the leaf's `cgroup.procs` as its one file descriptor exactly when this is `Ok(Some(_))`.
    Leaf(Result<Option<u64>, String>),
    /// How a leaf's removal ended: the memory ceiling, in bytes, of the leaf the OOM killer
    /// killed in, or `None` when it killed nothing.
    Left(Result<Option<u64>, String>),
    /// How a leaf's release ended: `Ok` when the daemon let go of it, or why not.
    Released(Result<(), String>),
    /// The plugin dir the skills of an [`Ask::StageSkills`] were staged into, in the scope's
    /// scratch dir, or `None` when nothing was staged.
    Staged(Option<PathBuf>),
}

/// How a run ended, with what it spent: the last frame the jail sends.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Done {
    /// The value it ended on, or the located fault it failed with.
    pub(crate) ended: Result<Ended, Fault>,
    /// The agent usage of every send it made.
    pub(crate) usage: Usage,
    /// What each agent's and each conversation's sends have spent by the end.
    pub(crate) spending: Spending,
    /// The actions on the running service its code deferred, for the daemon to send.
    pub(crate) deferred: Vec<SelfAction>,
}

/// What a run that did not fault ended on.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Ended {
    /// A slot's code, or a block, ended as a statement does.
    Ctl(Ctl),
    /// A block whose value is used ended on this value.
    Value(Val),
}

/// A frame from the daemon to the jail.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Down {
    /// What to run, the first frame.
    Start(Box<Start>),
    /// The answer to the [`Up::Ask`] numbered `id`.
    Reply {
        /// The request's id.
        id: u64,
        /// The answer.
        reply: Reply,
    },
    /// The run's stop flipped.
    Stop(StopKind),
}

/// How far the run's stop flipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum StopKind {
    /// Take no new work; the run carries on to its end.
    WindDown,
    /// Abandon the work in hand.
    Abandon,
}

/// Everything a jail needs to run a body: the program it runs against, the body, the context it
/// runs in and what the run has spent so far.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Start {
    /// The checked program.
    pub(crate) program: Program,
    /// The code to run.
    pub(crate) body: StartBody,
    /// The context to run it in.
    pub(crate) context: ContextSnapshot,
    /// What the run's sends have spent before this body.
    pub(crate) spent: Spending,
}

/// The checked program a body runs against, which an interpreter borrows.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Program {
    /// Every proc, as the workflow it lowered to.
    pub(crate) procs: Vec<Workflow>,
    /// The agents sends name.
    pub(crate) agents: Vec<Agent>,
    /// The named confinement policies a `jailed` scope resolves against.
    pub(crate) jails: Vec<(String, SandboxPolicy)>,
    /// The declared queue lanes.
    pub(crate) queues: Vec<Queue>,
    /// The texts every run masks from its start.
    pub(crate) secrets: Secrets,
    /// Each agent kind whose worker runs in the daemon, a plugin's, with the reply fields it
    /// declares at their zero: a jail whose own workers lack the kind still sends its tasks up,
    /// and starts a reply from these.
    pub(crate) daemon_kinds: BTreeMap<String, BTreeMap<String, Value>>,
    /// Whether the scope the jail runs for has lanes to take a place on.
    pub(crate) lanes: bool,
}

/// The code a jail runs.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum StartBody {
    /// A service's code slot.
    Slot(ir::Code),
    /// A block of a proc or slot, with a copy of the frame's locals.
    Block {
        /// The block.
        block: ir::Block,
        /// The frame it runs in.
        frame: Frame,
        /// Whether its value is used, so a `return`, `break` or `continue` leaves through it.
        value_used: bool,
    },
}

/// The facts of a [`RunContext`] that are data, which the jail rebuilds its own context from.
/// The handles, the stop and the trace node are the daemon's, and the jail reaches them by
/// asking; the snapshot says only which of three it has.
#[derive(Serialize, Deserialize)]
pub(crate) struct ContextSnapshot {
    /// [`RunContext::working_dir`].
    pub(crate) working_dir: PathBuf,
    /// [`RunContext::scratch_dir`].
    pub(crate) scratch_dir: PathBuf,
    /// [`RunContext::run_token`].
    pub(crate) run_token: String,
    /// [`RunContext::extra_env`].
    pub(crate) extra_env: BTreeMap<String, String>,
    /// [`RunContext::sandbox`].
    pub(crate) sandbox: SandboxStack,
    /// [`RunContext::backing_store`].
    pub(crate) backing_store: BackingStore,
    /// [`RunContext::service`].
    pub(crate) service: Option<String>,
    /// [`RunContext::configuration`].
    pub(crate) configuration: Option<String>,
    /// [`RunContext::claim`].
    pub(crate) claim: Option<String>,
    /// [`RunContext::post_run`].
    pub(crate) post_run: Option<PostRun>,
    /// [`RunContext::payload`].
    pub(crate) payload: Option<Payload>,
    /// [`RunContext::slot_values`].
    pub(crate) slot_values: Vec<Value>,
    /// The texts [`RunContext::mask`] holds.
    pub(crate) mask: Secrets,
    /// The places the context holds on lanes, each as its number, the lane's name and whether it
    /// is shared. A place is numbered from 1, in the order the context holds them.
    pub(crate) lanes: Vec<(u64, String, bool)>,
    /// [`RunContext::locks_held`].
    pub(crate) locks: Vec<PathBuf>,
    /// [`RunContext::worktrees_held`].
    pub(crate) worktrees: Vec<Worktree>,
    /// The proc calls open on the path to the code.
    pub(crate) calls: usize,
    /// The run's `parallel` branch counter as it stands.
    pub(crate) branch_seq: usize,
    /// The run's session counter as it stands.
    pub(crate) session_seq: usize,
    /// Whether the context's control handle is attached.
    pub(crate) control: bool,
    /// Whether the context's inbox is attached.
    pub(crate) inbox: bool,
    /// The prefix [`RunContext::captured_output`] frames each line with, when the context has
    /// captured output attached; its sink is the daemon's.
    pub(crate) capture: Option<Vec<u8>>,
}

impl std::fmt::Debug for ContextSnapshot {
    /// Prints every field, and `extra_env`'s names without their values.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContextSnapshot")
            .field("working_dir", &self.working_dir)
            .field("scratch_dir", &self.scratch_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env.keys())
            .field("sandbox", &self.sandbox)
            .field("backing_store", &self.backing_store)
            .field("service", &self.service)
            .field("configuration", &self.configuration)
            .field("claim", &self.claim)
            .field("post_run", &self.post_run)
            .field("payload", &self.payload)
            .field("slot_values", &self.slot_values.len())
            .field("mask", &self.mask)
            .field("lanes", &self.lanes)
            .field("locks", &self.locks)
            .field("worktrees", &self.worktrees)
            .field("calls", &self.calls)
            .field("branch_seq", &self.branch_seq)
            .field("session_seq", &self.session_seq)
            .field("control", &self.control)
            .field("inbox", &self.inbox)
            .field("capture", &self.capture)
            .finish()
    }
}

/// `path` made absolute against the daemon's working directory, or as written when that cannot
/// be told. The jail's child runs with the scope's working dir as its cwd, not the daemon's, so
/// a relative path sent as it is would be resolved a second time from inside it.
pub(super) fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

impl ContextSnapshot {
    /// The snapshot of `ctx`, with its paths absolute.
    #[must_use]
    pub(crate) fn of(ctx: &RunContext) -> Self {
        Self {
            working_dir: absolute(&ctx.working_dir),
            scratch_dir: absolute(&ctx.scratch_dir),
            run_token: ctx.run_token.as_str().to_owned(),
            extra_env: ctx.extra_env.clone(),
            sandbox: ctx.sandbox.clone(),
            backing_store: ctx.backing_store.clone(),
            service: ctx.service.clone(),
            configuration: ctx.configuration.clone(),
            claim: ctx.claim.clone(),
            post_run: ctx.post_run.clone(),
            payload: ctx.payload.clone(),
            slot_values: ctx.slot_values.clone(),
            mask: ctx.mask.held(),
            lanes: (1..)
                .zip(&ctx.lanes_held)
                .map(|(number, held)| (number, held.place.name().to_owned(), held.shared))
                .collect(),
            locks: ctx
                .locks_held
                .iter()
                .map(PathBuf::as_path)
                .map(absolute)
                .collect(),
            worktrees: ctx.worktrees_held.clone(),
            calls: ctx.calls,
            branch_seq: ctx.counts.branches(),
            session_seq: ctx.counts.sessions(),
            control: ctx.control.is_attached(),
            inbox: ctx.inbox.is_attached(),
            capture: ctx
                .captured_output
                .as_ref()
                .map(|capture| capture.prefix.to_vec()),
        }
    }
}
