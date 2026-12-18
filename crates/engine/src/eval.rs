//! The v2 evaluator (reference §2-§4, §6, §7, §14, §17): runs the code a checked program lowers
//! to, a proc body or a service slot, against a run's [`RunContext`]. [`Interpreter`]
//! borrows the seams and never touches the outside world itself. No call or send fails
//! the run by itself (§4.13); only a `$` line, `fail`, a failed proc and the always-fatal
//! faults do. The decisions the spec leaves to the evaluator are pinned in `tests.rs`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub use afkd_lang::stdcore::MAX_TEXT;

use afkd_lang::ast::{BinaryOp, DefKind};
use afkd_lang::consts;
use afkd_lang::ir::{self, Arg, Iter, Pattern, Place, ShellLine, ShellPart, StmtKind};
use afkd_lang::{written_name, Agent, LifecycleAction, Queue, Secrets, Value, Workflow};
use serde::{Deserialize, Serialize};

use crate::action::{NoPluginCalls, PluginCalls};
use crate::clock::Clock;
use crate::command::{shell_quote_in, CommandRunner, ShellCommand, ShellEnd, ShellRequest};
use crate::context::RunContext;
use crate::filesystem::FileSystem;
use crate::host::Host;
use crate::http::HttpClient;
use crate::jail::wire::{ContextSnapshot, Program, Start, StartBody};
use crate::narrate::signal_name;
use crate::process::ProcessGroups;
use crate::queue::{LaneHost, QueueRegistry};
use crate::random::Random;
use crate::sandbox::SandboxPolicy;
use crate::secret::Mask;
use crate::signal::Signal;
use crate::skills::{LocalSkills, SkillPrep, SkillStager};
use crate::step::{Body, RunFacts};
use crate::sync::lock;
use crate::tools::{NoToolHost, ToolHost};
use crate::trace::{NodeKind, NodeStatus};
use crate::wallclock::UnixClock;
use crate::worker::Worker;
use crate::worktree::Worktrees;

pub use jailhost::{ChildParts, ClosedSeams, InProcessJail, Jail, JailChannel, JailHost, Jailed};

pub(crate) use agent::Spending;
pub(crate) use frame::Frame;
pub(crate) use value::Val;

use frame::{located, PathStep};
use node::{add_opt, close_with_usage, Flow};
use scope::sandbox_node;
use stdlib::{bound, SH_TIMEOUT};
use value::{BoundVal, CallResult};

mod agent;
mod expr;
#[cfg(test)]
mod fixture;
mod frame;
mod fs;
mod git;
mod hash;
mod higher;
mod jailhost;
mod json;
mod leaves;
mod math;
mod node;
mod parallel;
mod rnd;
mod scope;
mod slot;
mod stdlib;
mod tools;
mod value;

#[cfg(test)]
mod tests;

/// Runs a service's code slots against a [`RunContext`], over the seams and registries
/// it borrows for one run. Every seam is `Sync` because a `parallel` runs its branches on
/// scoped threads that share the interpreter.
pub struct Interpreter<'a> {
    /// Runs the agents sends name.
    worker: &'a (dyn Worker + Sync),
    /// Runs `$` lines, `sh(...)` and `git.*`.
    commands: &'a (dyn CommandRunner + Sync),
    /// Reads files, answers the `fs.*` predicates and runs the `fs` writes.
    fs: &'a (dyn FileSystem + Sync),
    /// Cuts and tears down the worktrees `with git.worktree(rev)` runs in.
    worktrees: &'a (dyn Worktrees + Sync),
    /// Kills the process group of a send cut short on its deadline, and of a
    /// `parallel`'s cancelled branches.
    process: &'a (dyn ProcessGroups + Sync),
    /// The clock `time.sleep`, an `afkd.*` wait, proc calls and sends are timed on.
    clock: &'a (dyn Clock + Sync),
    /// `time.now`'s wall reading (§14.8), beside the monotonic one `clock` gives.
    unix: &'a (dyn UnixClock + Sync),
    /// The machine `os.hostname`, `os.which` and `path.home` read (§14.12, §14.18).
    host: &'a (dyn Host + Sync),
    /// The source the `rnd` calls draw from (§14.20).
    random: &'a (dyn Random + Sync),
    /// Sends the requests the `net` calls make (§14.17).
    http: &'a (dyn HttpClient + Sync),
    /// Every proc, as the workflow it lowered to: named by identity, holding its code.
    procs: &'a [Workflow],
    /// The agents sends name.
    agents: &'a [Agent],
    /// The named confinement policies a sandbox scope resolves against, each an opaque
    /// [`SandboxPolicy`] the scope pushes onto the run's confinement stack.
    sandboxes: &'a [(String, SandboxPolicy)],
    /// The skill-preparation config a send stages an agent's skills through.
    skill_prep: &'a SkillPrep,
    /// Where a send's skills are staged when not by `skill_prep` and `fs` here: a jail's child
    /// asks the daemon, which alone sees the directories the skills live in.
    pub(crate) skill_stager: Option<&'a dyn SkillStager>,
    /// The declared queue lanes, the ones `afkd.get_capacity` finds and whose capacity
    /// `afkd.reset_capacity` restores.
    queues: &'a [Queue],
    /// The daemon's lanes a `with queue(…)` block takes its place on and
    /// `afkd.get_capacity` reads a lane's capacity off; `None` outside the daemon, where no
    /// lane exists.
    lanes: Option<&'a dyn LaneHost>,
    /// Runs a plugin action no trigger child in the context serves, in a child of its own.
    plugin_calls: &'a (dyn PluginCalls + Sync),
    /// Opens the server of the procs a send hands its agent as tools (reference §7.6).
    tools: &'a (dyn ToolHost + Sync),
    /// The text of each plugin struct's `secret` field the config's values known at load
    /// hold, which every run masks from its start (reference §13.3).
    secrets: &'a Secrets,
    /// Runs the code of a `jailed` block and of a service's own jail, each as a [`Start`] sent
    /// over a channel. A jail's own interpreter uses the same host, so a jail inside it runs
    /// there too.
    jails: &'a dyn JailHost,
}

/// The secrets of an interpreter given none.
static NO_SECRETS: Secrets = Secrets::new();

impl std::fmt::Debug for Interpreter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interpreter")
            .field("procs", &self.procs)
            .field("agents", &self.agents)
            .field("sandboxes", &self.sandboxes)
            .field("skill_prep", &self.skill_prep)
            .field("queues", &self.queues)
            .field("lanes", &self.lanes)
            .field("secrets", &self.secrets)
            .finish_non_exhaustive()
    }
}

impl SkillStager for Interpreter<'_> {
    /// Stages through the stager this interpreter asks, when it has one, and else resolves with
    /// its own skill config over its own file system.
    fn stage_skills(
        &self,
        worker_kind: &str,
        skills: &[String],
        ctx: &RunContext,
    ) -> Option<PathBuf> {
        match self.skill_stager {
            Some(stager) => stager.stage_skills(worker_kind, skills, ctx),
            None => LocalSkills {
                prep: self.skill_prep,
                fs: self.fs,
            }
            .stage_skills(worker_kind, skills, ctx),
        }
    }
}

impl<'a> Interpreter<'a> {
    /// Builds an interpreter over the given seams and registries, one positional per seam.
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per seam and registry the interpreter borrows"
    )]
    pub fn new(
        worker: &'a (dyn Worker + Sync),
        commands: &'a (dyn CommandRunner + Sync),
        fs: &'a (dyn FileSystem + Sync),
        worktrees: &'a (dyn Worktrees + Sync),
        procs: &'a [Workflow],
        agents: &'a [Agent],
        process: &'a (dyn ProcessGroups + Sync),
        clock: &'a (dyn Clock + Sync),
        unix: &'a (dyn UnixClock + Sync),
        host: &'a (dyn Host + Sync),
        random: &'a (dyn Random + Sync),
        http: &'a (dyn HttpClient + Sync),
        sandboxes: &'a [(String, SandboxPolicy)],
        skill_prep: &'a SkillPrep,
    ) -> Self {
        Self {
            worker,
            commands,
            fs,
            worktrees,
            process,
            clock,
            unix,
            host,
            random,
            http,
            procs,
            agents,
            sandboxes,
            skill_prep,
            skill_stager: None,
            queues: &[],
            lanes: None,
            plugin_calls: &NoPluginCalls,
            tools: &NoToolHost,
            secrets: &NO_SECRETS,
            jails: &InProcessJail,
        }
    }

    /// This interpreter running its jails on `jails`, in place of [`InProcessJail`].
    #[must_use]
    pub fn with_jails(mut self, jails: &'a dyn JailHost) -> Self {
        self.jails = jails;
        self
    }

    /// This interpreter masking `secrets`, the config's known at load, in every run from its
    /// start.
    #[must_use]
    pub fn with_secrets(mut self, secrets: &'a Secrets) -> Self {
        self.secrets = secrets;
        self
    }

    /// This interpreter over the declared queue lanes `queues`.
    #[must_use]
    pub fn with_queues(mut self, queues: &'a [Queue]) -> Self {
        self.queues = queues;
        self
    }

    /// This interpreter taking a `with queue(…)` block's place on the lanes of `lanes`.
    #[must_use]
    pub fn with_lanes(mut self, lanes: &'a QueueRegistry) -> Self {
        self.lanes = Some(lanes);
        self
    }

    /// This interpreter with `plugin_calls` as the seam a plugin action outside its
    /// service's own trigger child is sent through.
    #[must_use]
    pub fn with_plugin_calls(mut self, plugin_calls: &'a (dyn PluginCalls + Sync)) -> Self {
        self.plugin_calls = plugin_calls;
        self
    }

    /// This interpreter with `tools` as the seam a send opens its agent's tool server
    /// through.
    #[must_use]
    pub fn with_tools(mut self, tools: &'a (dyn ToolHost + Sync)) -> Self {
        self.tools = tools;
        self
    }

    /// Runs `body` in `ctx` and returns the [`RunFacts`] it produced: its terminal
    /// [`Signal`] plus the summed usage of its sends. A confined body runs inside its
    /// sandbox's `Sandbox` node. `duration` and `run_id` are left for the `ReportingRunner`
    /// and the `ServiceRunner`, which own the run span and the run dir. Every line, trace
    /// node and fault the run writes shows each secret it meets as `***` (reference §13.3).
    #[must_use]
    pub fn run(&self, body: &Body, ctx: &RunContext) -> RunFacts {
        let Some(code) = body.code() else {
            return RunFacts::none();
        };
        ctx.mask.extend(self.secrets);
        let ctx = &ctx.masked();
        let flow = match body.sandbox() {
            None => run_code(self, code, ctx),
            // The built-in jail (§8.3) runs the slot where it stands: no jail host, no policy,
            // nothing pushed onto the sandbox stack.
            Some(afkd_lang::UNCONFINED) => {
                let mut deferred = Vec::new();
                let flow = self
                    .traced(Some(sandbox_node(afkd_lang::UNCONFINED)), ctx, |ctx| {
                        Self::unconfined_scope(ctx, |inner| {
                            let (flow, actions) = run_code_deferring(self, code, inner);
                            deferred = actions;
                            flow
                        })
                    })
                    .0;
                // The node has closed: what the code deferred is sent once it has ended.
                send_deferred(ctx, deferred);
                flow
            }
            Some(name) => {
                let mut deferred = Vec::new();
                let flow = self
                    .traced(Some(sandbox_node(name)), ctx, |ctx| {
                        self.sandbox_scope(name, ctx, |inner| {
                            let start = Start {
                                program: Program::of(self),
                                body: StartBody::Slot(code.clone()),
                                context: ContextSnapshot::of(inner),
                                spent: Spending::default(),
                            };
                            match self
                                .jails
                                .run(&Jail::new(self, &start, inner))
                                .into_result()
                            {
                                Ok(done) => {
                                    deferred = done.deferred;
                                    Flow {
                                        usage: done.usage,
                                        ..slot_flow(done.ended.map(drop), inner)
                                    }
                                }
                                // The server has traced why already.
                                Err(why) => Flow::of(Signal::Fault(why)),
                            }
                        })
                    })
                    .0;
                // The node has closed: what the code deferred is sent once it has ended.
                send_deferred(ctx, deferred);
                flow
            }
        };
        RunFacts {
            outcome: match flow.signal {
                Signal::Fault(reason) => Signal::Fault(ctx.mask.mask(&reason).into_owned()),
                signal => signal,
            },
            duration: Duration::ZERO,
            cost: flow.usage.cost,
            turns: flow.usage.turns,
            tokens: flow.usage.tokens,
            run_id: None,
            parked: false,
            stopped: flow.stopped_waiting,
        }
    }
}

/// The agent usage of one send — its envelope's cost, turns and tokens — or the sum of
/// the sends under a node or a run.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub(crate) struct Usage {
    cost: f64,
    turns: Option<u32>,
    tokens: Option<u64>,
}

impl Usage {
    /// The sum of this usage and `other`'s: the costs added, and the turns and tokens
    /// where either reported them.
    #[must_use]
    fn plus(self, other: Self) -> Self {
        Self {
            cost: self.cost + other.cost,
            turns: add_opt(self.turns, other.turns, u32::saturating_add),
            tokens: add_opt(self.tokens, other.tokens, u64::saturating_add),
        }
    }
}

/// The running sum of the sends under one evaluator node, shared by the `parallel`
/// branches under it, which add to it at the same time.
#[derive(Debug, Clone, Default)]
pub(crate) struct UsageSum(Arc<Mutex<Usage>>);

impl UsageSum {
    /// Adds one send's usage to the sum.
    fn add(&self, sent: Usage) {
        let mut sum = lock(&self.0);
        *sum = sum.plus(sent);
    }

    /// What the sends so far add up to.
    #[must_use]
    pub(crate) fn total(&self) -> Usage {
        *lock(&self.0)
    }
}

/// An `afkd.*` service action on the running service, sent when its code ends (§19.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SelfAction {
    /// The lifecycle verb.
    pub(crate) action: LifecycleAction,
    /// The service it names: the running one, or its family base.
    pub(crate) name: String,
    /// Addressed to the family base the running copy belongs to, so every copy.
    pub(crate) family: bool,
}

/// Why the code failed, already located.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Fault {
    pub(crate) reason: String,
    /// The trace already holds a `Failed` event for this fault, emitted where it arose, so
    /// nothing further up emits another.
    pub(crate) traced: bool,
    /// Not a failure: the run's stdout is gone (§14.11), so it ends here as a success
    /// with nothing said.
    pub(crate) ends_quietly: bool,
    /// Not a failure: a `return`, `break` or `continue` inside a block of an `if`, `match` or
    /// `with` whose value is used, leaving through the expression to the statement around
    /// it, which ends as it (§7.1).
    unwinds: Option<Box<Ctl>>,
    /// A cancel cut the wait for a lane or a lock before that block ran, so the run ends
    /// stopped, not failed (§17.6). Serialized, so it crosses a jail's channel.
    pub(crate) stopped_waiting: bool,
}

impl Fault {
    /// This fault, marked as a stop that cut a wait for a lane or a lock.
    fn stopped_waiting(self) -> Self {
        Self {
            stopped_waiting: true,
            ..self
        }
    }

    /// This fault, marked as one the trace already holds a `Failed` event for.
    fn traced(self) -> Self {
        Self {
            traced: true,
            ..self
        }
    }

    /// This fault, marked as the quiet end a gone stdout makes.
    fn quiet(self) -> Self {
        Self {
            ends_quietly: true,
            ..self
        }
    }

    /// The unwinding `ctl`, a `return`, `break` or `continue`, makes out of a value's block
    /// at `frame`.
    fn unwinding(frame: &Frame, ctl: Ctl) -> Self {
        Self {
            unwinds: Some(Box::new(ctl)),
            ..frame.fault("a return, break or continue left a block whose value is used")
        }
    }
}

/// The place a call's `mut` argument passes (§6.6): the caller's local and the path of fields
/// and items from it, resolved once, at the call.
type MutPlace = (String, Vec<PathStep>);

/// What a returned call sets its `mut` arguments to: each one's place, and the final value
/// of the parameter it was passed to.
type Changed = Vec<(String, Vec<PathStep>, Val)>;

/// Sets each place of `changed`, in `frame`, the caller's, to its value: the copy-out of a
/// call that returned (§6.6).
fn write_back(frame: &mut Frame, changed: Changed) -> Result<(), Fault> {
    for (root, path, value) in changed {
        frame.assign(&root, &path, value)?;
    }
    Ok(())
}

/// The arguments of a proc call, evaluated.
struct ProcCall {
    /// The positional ones, in order.
    positional: Vec<Val>,
    /// The place each positional one was read from when its argument is written with `mut`,
    /// which the callee's final value of its `mut` parameter is written back to; `None` for
    /// any other. As long as `positional`.
    places: Vec<Option<MutPlace>>,
    /// The named ones, by name.
    named: BTreeMap<String, Val>,
    /// The call's arguments as written, in written order: what its node is labelled with.
    written: String,
}

impl ProcCall {
    /// A call no source line wrote, a proc a `list` function or an agent's tool runs, its
    /// arguments written positional first, then the named ones by name. It passes no place,
    /// as no proc a value of a proc type holds there takes a `mut` parameter.
    fn made(positional: Vec<Val>, named: BTreeMap<String, Val>, mask: &Mask) -> Self {
        let written = positional
            .iter()
            .map(|value| value.written(mask))
            .chain(
                named
                    .iter()
                    .map(|(name, value)| format!("{name}={}", value.written(mask))),
            )
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            places: vec![None; positional.len()],
            positional,
            named,
            written,
        }
    }
}

/// How a statement ended, a fault aside.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) enum Ctl {
    /// Carries on with the next statement.
    Next,
    /// Leaves the innermost `for`.
    Break,
    /// Ends the innermost `for`'s iteration, going on with its next.
    Continue,
    /// Leaves the proc or slot, with the proc's value if it returns one.
    Return(Option<Val>),
}

/// Masks from now on the text the place `root` then `path` holds, a plugin struct's `secret`
/// field just assigned (reference §13.3): what it stores, the whole of it after a `+=`.
fn mask_stored(frame: &Frame, root: &str, path: &[PathStep], ctx: &RunContext) {
    if let Some(Val::Str(text)) = frame.stored(root, path) {
        ctx.mask.add(text);
    }
}

/// The `n` values a destructuring takes from `value`, a multi-value proc's return; any
/// other value faults, which the checker rules out.
fn unpack(frame: &Frame, value: Val, n: usize) -> Result<Vec<Val>, Fault> {
    match value {
        Val::Values(values) if values.len() == n => Ok(values),
        other => Err(frame.fault(format!("expected {n} values, not {}", other.describe()))),
    }
}

/// Runs a code slot's body in `ctx`: [`Signal::Proceed`] when it ends or returns,
/// [`Signal::Fault`] with a located reason when it fails, carrying its sends' usage so
/// a node around it closes with that usage. The actions it deferred on its own service
/// are sent once it has ended, either way.
fn run_code(interp: &Interpreter<'_>, code: &ir::Code, ctx: &RunContext) -> Flow {
    let (flow, deferred) = run_code_deferring(interp, code, ctx);
    send_deferred(ctx, deferred);
    flow
}

/// Runs a code slot's body in `ctx` as [`run_code`] does, but hands back the actions it
/// deferred on its own service, in the order they were called, instead of sending them.
fn run_code_deferring(
    interp: &Interpreter<'_>,
    code: &ir::Code,
    ctx: &RunContext,
) -> (Flow, Vec<SelfAction>) {
    let evaluator = Evaluator {
        seams: interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let flow = slot_flow(evaluator.slot_code(code, ctx), ctx);
    let deferred = std::mem::take(&mut *lock(&evaluator.deferred));
    let usage = *lock(&evaluator.usage);
    (Flow { usage, ..flow }, deferred)
}

/// The flow a code slot's run `ended` as, carrying no usage: [`Signal::Proceed`] when it
/// ended, returned or ended quietly, [`Signal::Fault`] with the located reason when it
/// failed, which is recorded on `ctx`'s trace node unless the trace holds it already. A
/// fault a stop cut a wait for a lane or a lock with keeps that mark (§17.6).
fn slot_flow(ended: Result<(), Fault>, ctx: &RunContext) -> Flow {
    match ended {
        Ok(()) => Flow::proceed(),
        // Every scope it unwound through tore down on the way out; nothing is recorded.
        Err(fault) if fault.ends_quietly => Flow::proceed(),
        Err(fault) => {
            if !fault.traced {
                ctx.trace.failed(ctx.trace_node, fault.reason.clone());
            }
            Flow {
                stopped_waiting: fault.stopped_waiting,
                ..Flow::of(Signal::Fault(fault.reason))
            }
        }
    }
}

impl Evaluator<'_, '_> {
    /// Runs a code slot's body in `ctx`, which the slot's own arguments are read from: how it
    /// ended, a failure located but not yet recorded.
    fn slot_code(&self, code: &ir::Code, ctx: &RunContext) -> Result<(), Fault> {
        if !code.params.is_empty() {
            return Err(located(
                &code.file,
                code.line,
                "a proc takes parameters: call it from code",
            ));
        }
        let mut frame = Frame::slot(
            code.file.clone(),
            code.line,
            &code.slot_params,
            slot::slot_args(ctx, code.passed_run, self.seams.host),
        );
        self.block(&mut frame, &code.body, ctx).map(drop)
    }
}

/// Sends the actions a code slot deferred on its own service, in the order they were called,
/// through `ctx`'s control: a family's to every live copy, the rest to the one service.
pub(crate) fn send_deferred(ctx: &RunContext, actions: Vec<SelfAction>) {
    for action in actions {
        let command = crate::control::control_of(action.action, action.name);
        if action.family {
            ctx.control.send_family(command);
        } else {
            ctx.control.send(command);
        }
    }
}

/// Records a fault the run's record does not yet name: a `Failed` event on the current node
/// (the run's root when none is open), so the run reads failed and leaves a trace even when
/// it faulted before any step.
pub fn record_fault(ctx: &RunContext, reason: &str) {
    ctx.trace.failed(ctx.trace_node, reason.to_owned());
}

/// Runs statements and evaluates expressions over the borrowed seams. `Sync`, so the
/// branches of a `parallel` share it.
struct Evaluator<'s, 'a> {
    seams: &'s Interpreter<'a>,
    /// The usage of every send so far, the procs' and the branches' included.
    usage: Mutex<Usage>,
    /// The actions on the running service, in the order they were called.
    deferred: Mutex<Vec<SelfAction>>,
    /// The gates of the conversations the run's session values name (§9.5).
    sessions: Mutex<Gates>,
    /// What each agent's and each conversation's sends have spent so far (§9.3, §9.5).
    spent: Mutex<Spending>,
}

/// One gate per conversation, by agent and key: a send on a session holds its
/// conversation's for the whole send, so the conversation's sends take turns.
type Gates = BTreeMap<(String, String), Arc<Mutex<()>>>;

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

    /// Runs `stmt`. A `return`, `break` or `continue` that unwinds out of a value inside it
    /// ends it as that statement.
    fn stmt(&self, frame: &mut Frame, stmt: &ir::Stmt, ctx: &RunContext) -> Result<Ctl, Fault> {
        match self.run_stmt(frame, stmt, ctx) {
            Err(Fault {
                unwinds: Some(ctl), ..
            }) => Ok(*ctl),
            ended => ended,
        }
    }

    fn run_stmt(&self, frame: &mut Frame, stmt: &ir::Stmt, ctx: &RunContext) -> Result<Ctl, Fault> {
        frame.line = stmt.line;
        if ctx.stop.is_cancelled() {
            return Err(frame.fault("stopped"));
        }
        match &stmt.kind {
            StmtKind::Let { name, value } => {
                let value = self.eval(frame, value, ctx)?;
                frame.declare(name, value);
            }
            StmtKind::LetMany { names, value } => {
                let values = self.eval(frame, value, ctx)?;
                for (name, value) in names.iter().zip(unpack(frame, values, names.len())?) {
                    if let Some(name) = name {
                        frame.declare(name, value);
                    }
                }
            }
            StmtKind::Assign {
                target,
                value,
                secret,
            } => {
                let (root, path) = self.target(frame, target, ctx)?;
                let value = self.eval(frame, value, ctx)?;
                frame.assign(root, &path, value)?;
                if *secret {
                    mask_stored(frame, root, &path, ctx);
                }
            }
            // The targets' indexes first, then the value, as a single assignment.
            StmtKind::AssignMany {
                targets,
                value,
                secret,
            } => {
                let places = targets
                    .iter()
                    .map(|target| match target {
                        Some(target) => self.target(frame, target, ctx).map(Some),
                        None => Ok(None),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let values = self.eval(frame, value, ctx)?;
                for ((place, value), secret) in places
                    .into_iter()
                    .zip(unpack(frame, values, targets.len())?)
                    .zip(secret)
                {
                    if let Some((root, path)) = place {
                        frame.assign(root, &path, value)?;
                        if *secret {
                            mask_stored(frame, root, &path, ctx);
                        }
                    }
                }
            }
            // §7.9: `_ =` drops the value on purpose, and a call or send on its own drops its
            // value; nothing about it fails the run.
            StmtKind::Discard(value) | StmtKind::Expr(value) => {
                self.eval(frame, value, ctx)?;
            }
            StmtKind::If(stmt) => return self.if_(frame, stmt, ctx),
            StmtKind::Match { value, arms } => return self.match_(frame, value, arms, ctx),
            StmtKind::For(stmt) => return self.for_(frame, stmt, ctx),
            StmtKind::Return(values) => {
                let mut values = values
                    .iter()
                    .map(|value| self.eval(frame, value, ctx))
                    .collect::<Result<Vec<_>, _>>()?;
                let value = match values.len() {
                    0 | 1 => values.pop(),
                    _ => Some(Val::Values(values)),
                };
                return Ok(Ctl::Return(value));
            }
            StmtKind::Break => return Ok(Ctl::Break),
            StmtKind::Continue => return Ok(Ctl::Continue),
            StmtKind::Fail(reason) => return Err(self.fail(frame, reason.as_ref(), ctx)),
            StmtKind::Block(block) => return self.block(frame, block, ctx),
            StmtKind::Shell(line) => self.dollar(frame, line, ctx)?,
            StmtKind::Parallel { max, body } => {
                self.parallel(frame, max.as_ref(), body, false, ctx)?;
            }
            StmtKind::With { scope, body } => return self.with_(frame, scope, body, ctx),
            StmtKind::Jailed { jail, body } => return self.jailed_(frame, jail, body, ctx),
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

    /// `if … else if … else` used as a value (§7.4): the value of the block that runs.
    fn if_value(&self, frame: &mut Frame, stmt: &ir::If, ctx: &RunContext) -> Result<Val, Fault> {
        if self.condition(frame, &stmt.cond, ctx)? {
            return self.block_value(frame, &stmt.then, ctx);
        }
        match &stmt.else_ {
            Some(ir::Else::If(stmt)) => self.if_value(frame, stmt, ctx),
            Some(ir::Else::Block(block)) => self.block_value(frame, block, ctx),
            None => Ok(Val::Unit),
        }
    }

    /// The value of `block`, a block whose value is used (§7.1), in a scope of its own.
    fn block_value(
        &self,
        frame: &mut Frame,
        block: &ir::Block,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        frame.push();
        let value = self.value_of(frame, &block.stmts, ctx);
        frame.pop();
        value
    }

    /// The value `stmts` give in the current scope: their last statement's, an
    /// expression where the checker sees they give one. A `return`, `break` or `continue`
    /// among them unwinds out of the expression they are in to the statement around it,
    /// which then runs on from its own line.
    fn value_of(
        &self,
        frame: &mut Frame,
        stmts: &[ir::Stmt],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let line = frame.line;
        let value = match stmts.split_last() {
            Some((
                ir::Stmt {
                    kind: StmtKind::Expr(value),
                    line,
                },
                rest,
            )) => match self.stmts(frame, rest, ctx)? {
                Ctl::Next if ctx.stop.is_cancelled() => Err(frame.fault("stopped")),
                Ctl::Next => {
                    frame.line = *line;
                    self.eval(frame, value, ctx)
                }
                ctl => Err(Fault::unwinding(frame, ctl)),
            },
            // A block that ends its path, which fits any type.
            _ => match self.stmts(frame, stmts, ctx)? {
                Ctl::Next => Ok(Val::Unit),
                ctl => Err(Fault::unwinding(frame, ctl)),
            },
        };
        frame.line = line;
        value
    }

    /// `match` (§7.12): the first arm whose pattern takes the value and whose guard, if it
    /// has one, holds runs, in a scope of its own holding the name the pattern binds. The
    /// checker sees that one does.
    fn match_(
        &self,
        frame: &mut Frame,
        value: &ir::Expr,
        arms: &[ir::MatchArm],
        ctx: &RunContext,
    ) -> Result<Ctl, Fault> {
        let arm = self.enter_arm(frame, value, arms, ctx)?;
        let ctl = self.stmts(frame, &arm.body.stmts, ctx);
        frame.pop();
        ctl
    }

    /// `match` used as a value (§7.12): the value of the arm that runs.
    fn match_value(
        &self,
        frame: &mut Frame,
        value: &ir::Expr,
        arms: &[ir::MatchArm],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let arm = self.enter_arm(frame, value, arms, ctx)?;
        let value = self.value_of(frame, &arm.body.stmts, ctx);
        frame.pop();
        value
    }

    /// Enters the first arm of a match on `value` whose pattern takes it and whose guard, if
    /// it has one, holds: a scope of its own, holding the name the pattern binds, which the
    /// caller pops once the arm ran. A guard that does not hold, or faults, leaves no scope.
    fn enter_arm<'m>(
        &self,
        frame: &mut Frame,
        value: &ir::Expr,
        arms: &'m [ir::MatchArm],
        ctx: &RunContext,
    ) -> Result<&'m ir::MatchArm, Fault> {
        let value = self.eval(frame, value, ctx)?;
        for arm in arms {
            if !Self::takes(&arm.pattern, &value) {
                continue;
            }
            frame.push();
            let Some(guard) = &arm.guard else {
                Self::bind_arm(frame, &arm.pattern, value);
                return Ok(arm);
            };
            // The guard runs only now its pattern took the value, with the names bound; the
            // value is kept for the arms after it.
            Self::bind_arm(frame, &arm.pattern, value.clone());
            let holds = self.condition(frame, guard, ctx);
            if matches!(holds, Ok(true)) {
                return Ok(arm);
            }
            frame.pop();
            holds?;
        }
        Err(frame.fault(format!("no arm of the match takes {}", value.describe())))
    }

    /// Declares in the frame what `pattern`, which takes `value`, binds.
    fn bind_arm(frame: &mut Frame, pattern: &Pattern, value: Val) {
        match (pattern, value) {
            // The whole value, as it is.
            (Pattern::Bind(name), value) => frame.declare(name, value),
            (Pattern::Ok(Place::Bind(name)), Val::Ok(inner))
            | (Pattern::Err(Place::Bind(name)), Val::Err(inner)) => frame.declare(name, *inner),
            // Each place binds the value it stands for, in order.
            (Pattern::Member { places, .. }, Val::Member(member)) => {
                for (place, value) in places.iter().zip(member.values) {
                    if let Place::Bind(name) = place {
                        frame.declare(name, value);
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether `pattern` takes `value`: its case is the value's, and each literal place
    /// equals what the value carries there (§7.12).
    fn takes(pattern: &Pattern, value: &Val) -> bool {
        match (pattern, value) {
            (Pattern::Any | Pattern::Bind(_), _) => true,
            (Pattern::Ok(place), Val::Ok(inner)) | (Pattern::Err(place), Val::Err(inner)) => {
                Self::holds(place, inner)
            }
            (Pattern::Member { name, places }, Val::Str(word)) => places.is_empty() && name == word,
            (Pattern::Member { name, places }, Val::Member(member)) if *name == member.name => {
                places
                    .iter()
                    .zip(&member.values)
                    .all(|(place, carried)| Self::holds(place, carried))
            }
            _ => false,
        }
    }

    /// Whether `place` takes `carried`: a name or `_` takes any value, a literal only a
    /// value equal to it by `==`.
    fn holds(place: &Place, carried: &Val) -> bool {
        match place {
            Place::Bind(_) | Place::Skip => true,
            Place::Literal(literal) => {
                value::binary(BinaryOp::Eq, carried, &Val::from_value(literal))
                    == Ok(Val::Bool(true))
            }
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
                        Ctl::Next | Ctl::Continue => {}
                        Ctl::Break => break,
                        ret @ Ctl::Return(_) => return Ok(ret),
                    }
                }
            }
            Iter::Expr(iter) => {
                for (key, value) in self.pairs(frame, iter, ctx)? {
                    match self.iteration(frame, stmt, key, value, ctx)? {
                        Ctl::Next | Ctl::Continue => {}
                        Ctl::Break => break,
                        ret @ Ctl::Return(_) => return Ok(ret),
                    }
                }
            }
        }
        Ok(Ctl::Next)
    }

    /// The collection a `for` iterates, evaluated once, as `(index or key, value)`
    /// pairs in iteration order: a list's by index, a map's by key.
    fn pairs(
        &self,
        frame: &mut Frame,
        iter: &ir::Expr,
        ctx: &RunContext,
    ) -> Result<Vec<(Val, Val)>, Fault> {
        match self.eval(frame, iter, ctx)? {
            Val::List(items) => Ok(items
                .into_iter()
                .enumerate()
                .map(|(i, item)| (Val::Int(i64::try_from(i).unwrap_or(i64::MAX)), item))
                .collect()),
            Val::Map(entries) => Ok(entries
                .into_iter()
                .map(|(key, value)| (Val::Str(key), value))
                .collect()),
            other => Err(frame.fault(format!("cannot iterate {}", other.describe()))),
        }
    }

    /// One pass of `stmt`'s body with fresh loop variables.
    fn iteration(
        &self,
        frame: &mut Frame,
        stmt: &ir::For,
        key: Val,
        value: Val,
        ctx: &RunContext,
    ) -> Result<Ctl, Fault> {
        frame.push();
        bind_loop(frame, stmt, key, value);
        let ctl = self.stmts(frame, &stmt.body.stmts, ctx);
        frame.pop();
        ctl
    }

    /// A `$` line (§7.11): its [command line](Self::command_line) run through
    /// `/bin/sh -c` as a `Cmd` node, bounded at `sh`'s default timeout; anything but a
    /// zero exit fails the run. Used as a value, it is [`Self::dollar_value`].
    fn dollar(&self, frame: &mut Frame, line: &ShellLine, ctx: &RunContext) -> Result<(), Fault> {
        let line = self.command_line(frame, &line.parts, ctx)?;
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Cmd, line.clone(), String::new());
        let timeout = bound(None, false);
        let outcome = self.seams.commands.run(&line, timeout, &ctx.with_node(id));
        let status = if outcome.status.succeeded() {
            NodeStatus::Ok
        } else if outcome.status.was_signalled() {
            NodeStatus::Killed
        } else {
            NodeStatus::Failed
        };
        // What the adapter knows of why it failed, a signal's name or a host failure's text,
        // is the better account of it than the status alone.
        let error = (!outcome.status.succeeded()).then(|| {
            outcome
                .error
                .clone()
                .unwrap_or_else(|| match outcome.status.exit_code() {
                    Some(code) => format!("exit status {code}"),
                    None if outcome.status.was_timed_out() => {
                        format!("timed out after {}", spelled(SH_TIMEOUT))
                    }
                    None => "killed by a signal".to_owned(),
                })
        });
        if let Some(error) = &error {
            ctx.trace.failed(Some(id), error.clone());
        }
        ctx.trace.closed(
            id,
            status,
            millis(outcome.elapsed),
            Some(outcome.out),
            None,
            None,
            None,
        );
        match error {
            None => Ok(()),
            Some(error) => Err(frame
                .fault(format!("command failed: {line} ({error})"))
                .traced()),
        }
    }

    /// A `$` command as a value (§7.11): its [command line](Self::command_line) run as `sh`
    /// runs one with its defaults, its outcome an `afkd.Process_Result` that the statement
    /// holding it uses (§7.9).
    fn dollar_value(
        &self,
        frame: &mut Frame,
        line: &ShellLine,
        ctx: &RunContext,
    ) -> Result<CallResult, Fault> {
        let command = self.command_line(frame, &line.parts, ctx)?;
        let req = ShellRequest {
            cmd: ShellCommand::Line(command),
            cwd: None,
            timeout: bound(None, false),
            capture: true,
            detached: false,
        };
        Ok(self.shell(&req, &BTreeMap::new(), ctx))
    }

    /// A `$` command's text: the raw text, each `#{…}` quoted for the quote it stands in, so
    /// the shell reads its value back as exactly that text.
    fn command_line(
        &self,
        frame: &mut Frame,
        parts: &[ShellPart],
        ctx: &RunContext,
    ) -> Result<String, Fault> {
        let mut line = String::new();
        for part in parts {
            match part {
                ShellPart::Text(text) => line.push_str(text),
                ShellPart::Interp { value, quote } => {
                    let value = self.eval(frame, value, ctx)?;
                    let text = self.interp(frame, &value)?;
                    line.push_str(&shell_quote_in(&text, *quote));
                }
            }
        }
        Ok(line)
    }

    /// A proc call (§8.2) as a `Workflow` node labelled `name(args)` with the name as written
    /// (§8.5): its arguments evaluated left to right in the caller's frame and copied into a
    /// frame of its own.
    fn call_proc(
        &self,
        frame: &mut Frame,
        identity: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        // A std function held as a value runs as a call of it would, opening no node.
        if let Some((ns, name)) = consts::std_proc(identity) {
            return self.std(frame, Some(ns), name, args, ctx);
        }
        let call = self.call_args(frame, args, ctx)?;
        let (value, changed) = self.run_proc(frame, identity, BTreeMap::new(), call, ctx)?;
        write_back(frame, changed)?;
        Ok(value)
    }

    /// A call's arguments, evaluated left to right in `frame`: the positional ones in
    /// order, and the named ones by name, with the arguments as written ([`written_arg`]),
    /// in the order the call writes them. An argument written with `mut` is resolved to
    /// its place once, here, and its value read from it (§6.6).
    fn call_args(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<ProcCall, Fault> {
        let mut positional = Vec::new();
        let mut places = Vec::new();
        let mut named = BTreeMap::new();
        let mut written = Vec::with_capacity(args.len());
        for arg in args {
            let (value, place) = if arg.mutable {
                let (root, path) = self.target(frame, &arg.value, ctx)?;
                let value = frame.read(root, &path)?;
                (value, Some((root.to_owned(), path)))
            } else {
                (self.eval(frame, &arg.value, ctx)?, None)
            };
            written.push(written_arg(arg, &value, ctx));
            if let Some(name) = &arg.name {
                named.insert(name.clone(), value);
            } else {
                positional.push(value);
                places.push(place);
            }
        }
        Ok(ProcCall {
            positional,
            places,
            named,
            written: written.join(", "),
        })
    }

    /// A call of proc `identity`, as [`call_proc`](Self::call_proc) makes it, with its
    /// arguments evaluated: each parameter takes its value from `bound`, what `fn.partial`
    /// set (§8.6), else a named-only one from `named`, else the next of `positional` or the
    /// one `named` gives it, else its default. A proc a value of a proc type holds where no
    /// call passes a place has no `mut` parameter, so nothing is left to write back.
    fn call_proc_with(
        &self,
        frame: &Frame,
        identity: &str,
        bound: BTreeMap<String, Val>,
        call: ProcCall,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        self.run_proc(frame, identity, bound, call, ctx)
            .map(|(value, _)| value)
    }

    /// [`call_proc_with`](Self::call_proc_with), also giving what the call's `mut`
    /// arguments are to be set to: for each, the place it was read from and the final value
    /// of the parameter it was passed to, in the callee's frame (§6.6). Nothing is given for
    /// a call that faults.
    fn run_proc(
        &self,
        frame: &Frame,
        identity: &str,
        mut bound: BTreeMap<String, Val>,
        call: ProcCall,
        ctx: &RunContext,
    ) -> Result<(Val, Changed), Fault> {
        let ProcCall {
            positional,
            places,
            mut named,
            written,
        } = call;
        let depth = ctx.calls + 1;
        if depth > MAX_CALL_DEPTH {
            return Err(frame.fault(format!(
                "{identity}() nests {depth} calls deep, past the limit of {MAX_CALL_DEPTH}"
            )));
        }
        let declared = ctx.qualified(identity);
        let code = self
            .seams
            .procs
            .iter()
            .find(|workflow| workflow.name == declared)
            .map(|workflow| &workflow.code)
            .ok_or_else(|| frame.fault(format!("unknown proc {identity}")))?;
        let mut positional = positional.into_iter().zip(places);
        let mut callee = Frame::new(code.file.clone(), code.line);
        // Each `mut` parameter whose argument passed a place, with that place.
        let mut passed_by_place: Vec<(&str, MutPlace)> = Vec::new();
        for param in &code.params {
            let passed = if let Some(value) = bound.remove(&param.name) {
                Some(value)
            } else if param.named_only {
                named.remove(&param.name)
            } else {
                match positional.next() {
                    Some((value, place)) => {
                        if let (true, Some(place)) = (param.mutable, place) {
                            passed_by_place.push((&param.name, place));
                        }
                        Some(value)
                    }
                    None => named.remove(&param.name),
                }
            };
            let value = match (passed, &param.default) {
                (Some(value), _) => value,
                (None, Some(default)) => Val::from_value(default),
                (None, None) => {
                    return Err(
                        frame.fault(format!("{identity} is missing its argument {}", param.name))
                    )
                }
            };
            // A proc field's `_` takes its argument and binds nothing (§5.3).
            if param.name != "_" {
                callee.declare(&param.name, value);
            }
        }
        let id = ctx.trace.opened(
            ctx.trace_node,
            NodeKind::Workflow,
            format!("{}({written})", written_name(&code.name)),
            String::new(),
        );
        let sum = UsageSum::default();
        let started = self.seams.clock.now();
        let ended = self.block(&mut callee, &code.body, &ctx.in_call(id).summing(&sum));
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match ended {
            Ok(_) => NodeStatus::Ok,
            Err(_) => NodeStatus::Failed,
        };
        close_with_usage(ctx, id, status, elapsed, &sum.total());
        let value = match ended? {
            Ctl::Return(Some(value)) => value,
            Ctl::Return(None) | Ctl::Next | Ctl::Break | Ctl::Continue => Val::Unit,
        };
        let changed = passed_by_place
            .into_iter()
            .filter_map(|(name, (root, path))| {
                callee.get(name).map(|value| (root, path, value.clone()))
            })
            .collect();
        Ok((value, changed))
    }

    /// `fn.partial(p, name=value, …)` (§8.6): proc `p` with each value evaluated now, left
    /// to right, and copied, so a later change to a local it read does not reach it.
    fn partial_proc(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let set = self.call_args(frame, args, ctx)?;
        match set.positional.as_slice() {
            [Val::Proc(proc)] => Ok(Val::Bound(Box::new(BoundVal {
                proc: proc.clone(),
                values: set.named,
            }))),
            _ => Err(frame.fault("fn.partial takes a proc and the parameters it sets by name")),
        }
    }

    /// A call through bound proc `bound` (§8.6): the proc it holds, with the values it
    /// was bound to and the call's arguments, its node under the proc's own identity.
    fn call_bound(
        &self,
        frame: &mut Frame,
        bound: &BoundVal,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let call = self.call_args(frame, args, ctx)?;
        let values = bound.values.clone();
        let (value, changed) = self.run_proc(frame, &bound.proc, values, call, ctx)?;
        write_back(frame, changed)?;
        Ok(value)
    }

    /// `sh(cmd, ~timeout, ~detached, ~capture, ~cwd, ~env)` (§14.1): a `Cmd` node
    /// whose outcome is an `afkd.Process_Result` (§5.4), never a fault of its own.
    fn sh(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [cmd, timeout, detached, capture, cwd, env] = self.bind(
            frame,
            args,
            ["cmd", "timeout", "detached", "capture", "cwd", "env"],
            ctx,
        )?;
        let cmd = match cmd {
            Some(Val::Str(line)) => ShellCommand::Line(line),
            _ => return Err(frame.fault("sh takes its command as a str")),
        };
        self.command(
            frame,
            "sh",
            cmd,
            [timeout, detached, capture, cwd, env],
            ctx,
        )
    }

    /// `exec(argv, ~timeout, ~detached, ~capture, ~cwd, ~env)` (§14.1): `sh`'s `Cmd` node
    /// and result, for a program and its arguments that no shell reads.
    fn exec(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [cmd, timeout, detached, capture, cwd, env] = self.bind(
            frame,
            args,
            ["argv", "timeout", "detached", "capture", "cwd", "env"],
            ctx,
        )?;
        let cmd = match cmd {
            Some(Val::List(items)) if items.is_empty() => {
                return Err(frame.fault("exec's command list is empty"))
            }
            Some(Val::List(items)) => ShellCommand::Argv(argv_items(frame, items)?),
            _ => return Err(frame.fault("exec takes its command as a list[str]")),
        };
        self.command(
            frame,
            "exec",
            cmd,
            [timeout, detached, capture, cwd, env],
            ctx,
        )
    }

    /// Runs `cmd`, the command of a call of `callee`, `sh` or `exec`, under the call's
    /// `~timeout`, `~detached`, `~capture`, `~cwd` and `~env` values, as the call's result.
    fn command(
        &self,
        frame: &Frame,
        callee: &str,
        cmd: ShellCommand,
        options: [Option<Val>; 5],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (req, vars) = request(frame, callee, cmd, options, ctx)?;
        Ok(value::process(self.shell(&req, &vars, ctx)))
    }

    /// Runs `req` with `vars` overlaid as a `Cmd` node labelled with its command, and
    /// its outcome as an `afkd.Process_Result`.
    fn shell(
        &self,
        req: &ShellRequest,
        vars: &BTreeMap<String, String>,
        ctx: &RunContext,
    ) -> CallResult {
        let ctx = ctx.with_env(vars);
        let detail = match req.cmd {
            ShellCommand::Line(_) => String::new(),
            ShellCommand::Argv(_) => "exec".to_owned(),
        };
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Cmd, req.cmd.label(), detail);
        let outcome = self.seams.commands.run_shell(req, &ctx.with_node(id));
        let (status, code, mut error) = match &outcome.end {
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
            ShellEnd::TimedOut => (
                NodeStatus::Killed,
                -1,
                format!(
                    "timed out after {}",
                    spelled(req.timeout.unwrap_or_default())
                ),
            ),
            ShellEnd::HostFailure(text) => (NodeStatus::Failed, -1, text.clone()),
        };
        // The adapter's own word, a memory ceiling's, tells more than the bare signal.
        if let Some(why) = outcome.error.as_ref().filter(|_| status != NodeStatus::Ok) {
            error.clone_from(why);
        }
        let out = (!req.detached).then_some(outcome.out);
        if status != NodeStatus::Ok {
            ctx.trace.failed(Some(id), error.clone());
        }
        ctx.trace
            .closed(id, status, millis(outcome.elapsed), out, None, None, None);
        CallResult {
            code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            error: (status != NodeStatus::Ok).then_some(error),
            duration_ms: ms(outcome.elapsed),
        }
    }

    /// Folds a send's usage into the run's, and into the sum of every evaluator node open
    /// around the send, so each closes with the usage of the sends under it.
    fn fold_usage(&self, sent: Usage, ctx: &RunContext) {
        {
            let mut usage = lock(&self.usage);
            *usage = usage.plus(sent);
        }
        for sum in &ctx.usage_sums {
            sum.add(sent);
        }
    }

    /// `map.delete(mut m, key)` (§14.25): `m` is a local, or a field or item of one; `key` is
    /// removed from its map, and a missing key is no fault.
    fn map_delete(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [map, key] = args else {
            return Err(frame.fault("map.delete takes a map and a key"));
        };
        let (root, path) = self.target(frame, &map.value, ctx)?;
        let key = self.text(frame, &key.value, ctx)?;
        frame.delete_key(root, &path, &key)?;
        Ok(Val::Unit)
    }

    /// `list.push(mut xs, x)` (§14.24): `xs` is a local, or a field or item of one; `x` is
    /// added at the end of its list.
    fn list_push(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [xs, x] = args else {
            return Err(frame.fault("list.push takes a list and an item"));
        };
        let (root, path) = self.target(frame, &xs.value, ctx)?;
        let x = self.eval(frame, &x.value, ctx)?;
        frame.push_item(root, &path, x)?;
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
        self.bind_each(frame, args, names, ctx, |_, _| {})
    }

    /// [`bind`](Self::bind), and the arguments as written ([`written_arg`]), in the order the
    /// call writes them: what a std call that opens a node labels it with.
    fn bind_written<const N: usize>(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        names: [&str; N],
        ctx: &RunContext,
    ) -> Result<([Option<Val>; N], String), Fault> {
        self.bind_written_by(frame, args, names, ctx, written_arg)
    }

    /// [`bind_written`](Self::bind_written) for an http call, whose URLs show no password.
    fn bind_written_http<const N: usize>(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        names: [&str; N],
        ctx: &RunContext,
    ) -> Result<([Option<Val>; N], String), Fault> {
        self.bind_written_by(frame, args, names, ctx, written_http_arg)
    }

    /// [`bind_written`](Self::bind_written), each argument written by `write`.
    fn bind_written_by<const N: usize>(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        names: [&str; N],
        ctx: &RunContext,
        write: fn(&Arg, &Val, &RunContext) -> String,
    ) -> Result<([Option<Val>; N], String), Fault> {
        let mut written = Vec::with_capacity(args.len());
        let bound = self.bind_each(frame, args, names, ctx, |arg, value| {
            written.push(write(arg, value, ctx));
        })?;
        Ok((bound, written.join(", ")))
    }

    /// [`bind`](Self::bind), calling `each` with every argument and its value as it is bound.
    fn bind_each<const N: usize>(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        names: [&str; N],
        ctx: &RunContext,
        mut each: impl FnMut(&Arg, &Val),
    ) -> Result<[Option<Val>; N], Fault> {
        let mut bound: [Option<Val>; N] = std::array::from_fn(|_| None);
        let mut next = 0;
        for arg in args {
            let at = if let Some(name) = &arg.name {
                names.iter().position(|n| n == name)
            } else {
                next += 1;
                Some(next - 1)
            };
            let value = self.eval(frame, &arg.value, ctx)?;
            each(arg, &value);
            match at.and_then(|at| bound.get_mut(at)) {
                Some(slot) => *slot = Some(value),
                None => return Err(frame.fault("an argument the function does not take")),
            }
        }
        Ok(bound)
    }

    /// The place an assignment, `map.delete` or `list.push` writes: its local, then each field and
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

    /// The fault `fail(reason)` ends the run with (§7.10), on its own line or inside an
    /// expression: the reason's text, `failed` without one, or the reason's own fault. The
    /// failure is emitted on the current node, here, where it arises.
    fn fail(&self, frame: &mut Frame, reason: Option<&ir::Expr>, ctx: &RunContext) -> Fault {
        let reason = match reason.map(|reason| self.text(frame, reason, ctx)) {
            Some(Ok(reason)) => reason,
            Some(Err(fault)) => return fault,
            None => "failed".to_owned(),
        };
        let fault = frame.fault(reason);
        ctx.trace.failed(ctx.trace_node, fault.reason.clone());
        fault.traced()
    }

    /// The text of `value` for `#{…}` and the `to_str` calls (§1.8, §14.8): [`Val::interp_text`],
    /// and a time as RFC 3339 in the daemon's zone with whole seconds, read off the clock's
    /// calendar for a time a plugin sent.
    fn interp(&self, frame: &Frame, value: &Val) -> Result<String, Fault> {
        match value {
            Val::Time(time) => Ok(self.time_text(time)),
            value => value.interp_text().map_err(|m| frame.fault(m)),
        }
    }

    /// The text of `time` (§14.8): the RFC 3339 reading it holds, or the clock's for a time a
    /// plugin sent. What `#{time}` inserts and `time.to_str` gives.
    fn time_text(&self, time: &value::Time) -> String {
        time.text
            .clone()
            .unwrap_or_else(|| self.seams.unix.at(time.unix).rfc3339)
    }

    fn text(&self, frame: &mut Frame, expr: &ir::Expr, ctx: &RunContext) -> Result<String, Fault> {
        match self.eval(frame, expr, ctx)? {
            Val::Str(text) => Ok(text),
            other => Err(frame.fault(format!("expected a str, not {}", other.describe()))),
        }
    }
}

/// `arg`, whose value is `value`, as the config writes it in a step's label: the value as
/// an afk literal ([`Val::written`]), or `name=value` for a named argument.
fn written_arg(arg: &Arg, value: &Val, ctx: &RunContext) -> String {
    labelled(arg, value.written(&ctx.mask))
}

/// [`written_arg`] for an http call's argument: a str's URL has the password of its
/// userinfo written `***` ([`crate::http::without_password`]), as headers are `{…}`.
fn written_http_arg(arg: &Arg, value: &Val, ctx: &RunContext) -> String {
    match value {
        Val::Str(text) => labelled(
            arg,
            Val::Str(crate::http::without_password(text)).written(&ctx.mask),
        ),
        other => written_arg(arg, other, ctx),
    }
}

/// `value`, written, as `arg` passes it: with its name when it is a named argument.
fn labelled(arg: &Arg, value: String) -> String {
    match &arg.name {
        Some(name) => format!("{name}={value}"),
        None => value,
    }
}

/// Declares a `for`'s loop variables in the innermost scope: one name binds the value,
/// a second puts the key or index in front.
fn bind_loop(frame: &mut Frame, stmt: &ir::For, key: Val, value: Val) {
    let bound: Vec<Val> = match stmt.binds.len() {
        1 => vec![value],
        _ => vec![key, value],
    };
    for (name, value) in stmt.binds.iter().zip(bound) {
        if let Some(name) = name {
            frame.declare(name, value);
        }
    }
}

/// An environment map argument, `what`, as the variables it sets: empty when left out.
fn vars(frame: &Frame, value: Option<Val>, what: &str) -> Result<BTreeMap<String, String>, Fault> {
    let mut vars = BTreeMap::new();
    match value {
        None => {}
        Some(Val::Map(entries)) => {
            for (name, value) in entries {
                match value {
                    Val::Str(value) => vars.insert(name, value),
                    other => return Err(frame.fault(expected(what, "a string", &other))),
                };
            }
        }
        Some(other) => return Err(frame.fault(expected(what, "a map", &other))),
    }
    Ok(vars)
}

/// `exec`'s `argv` items, strings each of which the checker has typed.
fn argv_items(frame: &Frame, items: Vec<Val>) -> Result<Vec<String>, Fault> {
    items
        .into_iter()
        .map(|item| match item {
            Val::Str(item) => Ok(item),
            other => Err(frame.fault(expected("argv", "a list[str]", &other))),
        })
        .collect()
}

/// How many proc calls a run may have open at once on one path (§8.2): a call that would be
/// the next one past it fails the run, naming the proc and the depth. It is the depth afkd
/// lets every other nesting reach, `afkd_lang::parser::MAX_DEPTH`, so a proc that calls
/// itself once for each level of a value afkd holds walks the deepest one.
pub const MAX_CALL_DEPTH: usize = 256;

/// The stack a thread that runs afk code gets: [`MAX_CALL_DEPTH`] nested calls of a proc
/// that walks a struct in a `for` and an `if` took about 45 KB of it each in a debug build
/// and 9 KB optimized, so 32 MiB holds them about three times over in a debug build. Only
/// the pages a run reaches are ever touched.
pub const RUN_STACK: usize = 32 << 20;

/// What `cmd`, the command of a call of `callee`, runs under: its `timeout`, `detached`,
/// `capture`, `cwd` and `env` values, capturing when `capture` is not written, and the
/// variables its `env` overlays.
fn request(
    frame: &Frame,
    callee: &str,
    cmd: ShellCommand,
    [timeout, detached, capture, cwd, env]: [Option<Val>; 5],
    ctx: &RunContext,
) -> Result<(ShellRequest, BTreeMap<String, String>), Fault> {
    let timeout = match timeout {
        None => None,
        Some(Val::Duration(ms)) => {
            Some(Duration::from_millis(u64::try_from(ms).map_err(|_| {
                frame.fault(format!("{callee}'s timeout cannot be negative"))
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
    let vars = vars(frame, env, "env")?;
    let req = ShellRequest {
        cmd,
        cwd,
        timeout: bound(timeout, detached),
        capture,
        detached,
    };
    Ok((req, vars))
}

/// `what` given a value of the wrong kind, which the checker rules out.
fn expected(what: &str, kind: &str, got: &Val) -> String {
    format!("{what} must be {kind}, not {}", got.describe())
}

/// A span as a trace node's milliseconds.
fn millis(span: Duration) -> u64 {
    u64::try_from(span.as_millis()).unwrap_or(u64::MAX)
}

/// A span as a `duration` value's milliseconds, rounded half up: 999.6ms is `1000ms`.
fn ms(span: Duration) -> i64 {
    i64::try_from((span.as_nanos() + 500_000) / 1_000_000).unwrap_or(i64::MAX)
}

/// A span as a duration literal (§2.6): `10m`, `1500ms`, as an `afkd.*` call's timeout is
/// spelled in its error.
#[must_use]
pub fn spelled(span: Duration) -> String {
    Value::Duration(ms(span)).to_string()
}

/// The service `self` names (§8.4), which the run's context carries, as its configuration
/// wrote it: a name the run uses resolves within its configuration again.
fn self_ref(ctx: &RunContext) -> Option<Val> {
    ctx.service.as_deref().map(|identity| {
        // The configuration is the context's own, not read out of the name: a package path
        // holds `/` too, so a bare `harbor/webapp.build_service` is not `harbor`'s.
        let written = ctx
            .configuration()
            .and_then(|configuration| {
                identity
                    .strip_prefix(configuration)?
                    .strip_prefix(afkd_lang::CONFIGURATION_SEPARATOR)
            })
            .unwrap_or(identity);
        Val::Def(ir::DefRef {
            kind: DefKind::Service,
            identity: written.to_owned(),
        })
    })
}
