//! The step interpreter: the sequence runner, every step kind, and prompt
//! reading (ADR-0005 decision 5).
//!
//! Pure control flow: the interpreter only calls seams (the [`Worker`], a
//! [`CommandRunner`], a [`FileSystem`], a [`Worktrees`], a [`ProcessGroups`])
//! and never touches the outside world itself. The [`Signal`] it yields lives in
//! the leaf [`crate::signal`] module so the seams can name it without depending
//! on this module.
//!
//! The deadline is **core-guaranteed** (ADR-0006 OQ1): on a `run_agent` step the
//! interpreter races the [`Worker`] call against the agent's typed `timeout` on a
//! scoped thread and, on expiry, kills the run's process group through the
//! [`ProcessGroups`] seam and reports [`RunOutcome::CutShort`] — so any worker,
//! even a hung one, is bounded without the provider owning the deadline itself.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use afkd_config::{
    instance_base, Agent, AgentOverride, EnvBinding, Guard, LifecycleAction, LifecycleTarget,
    Prompt, Queue, SettingsEntry, SettingsTree, SettingsValue, Step, Workflow,
};

use crate::action::{NoPluginCalls, PluginCalls};
use crate::clock::Clock;
use crate::command::{
    CommandOutcome, CommandRunner, CommandStatus, PluginCommandOutcome, PluginCommandRunner,
};
use crate::context::RunContext;
use crate::control::{LifecycleOutcome, ServiceControl, QUIT_REFUSAL};
use crate::eval;
use crate::filesystem::FileSystem;
use crate::log::LogStream;
use crate::narrate;
use crate::process::ProcessGroups;
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::{prepare_skills, SkillPrep};
use crate::step::RunFacts;
use crate::trace::{NodeKind, NodeStatus, OutSize};
use crate::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use crate::worktree::Worktrees;

/// Resolve a step's [`Prompt`] to the text handed to the worker.
///
/// - Inline text is handed to the worker verbatim.
/// - A file prompt's path is anchored to the working dir (taken literally — no
///   token rewriting), then read through the [`FileSystem`] seam; a file whose
///   read **fails** (missing or unreadable) surfaces an `Err` naming the
///   resolved path, which the `run_agent` step turns into a fault — the step
///   does not run with an empty prompt. A successful read of an empty file is
///   still empty.
/// - An absent prompt ([`Prompt::Empty`]) is empty.
///
/// Reading a file needs the `FileSystem` seam, so prompt resolution lives with
/// the interpreter rather than in the leaf `context` module (which must not
/// depend upward on the seam modules).
pub(crate) fn resolve_prompt(
    prompt: &Prompt,
    ctx: &RunContext,
    fs: &dyn FileSystem,
) -> Result<String, String> {
    match prompt {
        Prompt::Inline(text) => Ok(text.clone()),
        Prompt::File(raw) => {
            let path = ctx.resolve_path(raw);
            // Key on the read's `Err`, not on emptiness: a successful read of an
            // empty file flows through as `Ok("")`. Both missing and unreadable
            // fold through the one `map_err` — no branch on `io::ErrorKind`.
            fs.read(&path)
                .map_err(|err| format!("cannot read prompt_file '{}': {err}", path.display()))
        }
        Prompt::Empty => Ok(String::new()),
    }
}

/// Runs a workflow's steps against a [`RunContext`], threading it front to back.
///
/// Borrows the seams and the workflow/agent registries for one run; holds no
/// state of its own, so the same interpreter can run many sequences.
pub struct Interpreter<'a> {
    worker: &'a (dyn Worker + Sync),
    // Every seam is `Sync`: an `in_parallel` (ADR-0009 §4) runs its branches on
    // scoped threads that each borrow `&self` (and so each seam) concurrently, so
    // the seams must be shareable across threads — the same reason `worker`/`clock`
    // already were. The real adapters are `Sync`; the test doubles use interior
    // mutability behind a `Mutex` (not `RefCell`) for the same reason.
    commands: &'a (dyn CommandRunner + Sync),
    /// The plugin-command seam a `run_plugin` step dispatches through (ADR-0082,
    /// amending §3), beside `commands` as the other "run something outside the
    /// engine" boundary. The default
    /// [`NoopPluginCommands`](crate::command::NoopPluginCommands) faults every call,
    /// so a service built without the app's adapter never *succeeds* a step it could
    /// not have run.
    plugin_commands: &'a (dyn PluginCommandRunner + Sync),
    fs: &'a (dyn FileSystem + Sync),
    worktrees: &'a (dyn Worktrees + Sync),
    process: &'a (dyn ProcessGroups + Sync),
    /// The clock seam, beside the other seams (ADR-0009 §8). A `sleep` step
    /// (ADR-0009 §7) waits on it via [`Clock::wait`] — the same interruptible wait
    /// the interval trigger uses — so `FakeClock` can drive a sleep in tests without
    /// really sleeping, and a `wait true` lifecycle step (ADR-0052 §5a) waits its
    /// completion on it too. `Sync` because an `in_parallel` (ADR-0009 §4) runs
    /// branches on scoped threads that each borrow the interpreter's seams.
    clock: &'a (dyn Clock + Sync),
    workflows: &'a [Workflow],
    agents: &'a [Agent],
    /// The named confinement policies an `in_sandbox NAME` scoping step resolves
    /// against (ADR-0015 §2). Each entry pairs a top-level `sandbox` name with its
    /// **opaque** [`SandboxPolicy`] attachment, assembled key-blind by the wiring
    /// (it only *moves* the policy tree — it reads no intent key). `in_sandbox`
    /// looks a name up here and pushes the attachment onto the run's confinement
    /// stack for the body's dynamic extent; the meet over the resulting stack is
    /// the `afkd-sandbox` algebra's job at the chokepoint (ADR-0011 §6).
    sandboxes: &'a [(String, SandboxPolicy)],
    /// The skill-preparation config (ADR-0017 §4/§8 Revision §2): the search roots a
    /// skill name resolves under and the `kind → staging-subdir` map. Injected by the
    /// wiring the same way the `FileSystem`/workflows/agents are. The `run_agent`
    /// chokepoint reads it to resolve, stage (under scratch), and grant an agent's
    /// skills (read-only carve-outs). Defaults to empty (no roots, no kinds) ⇒ skill
    /// staging is a no-op, so a run with no skills configured behaves exactly as before.
    skill_prep: &'a SkillPrep,
    /// The declared queue lanes, for v2's `daemon.reset_capacity` (lang-v2 §11.3), which
    /// restores a lane's declared capacity. Empty unless the wiring passed them through
    /// [`Self::with_queues`].
    queues: &'a [Queue],
    /// The per-call seam a plugin action outside its service's own trigger child goes
    /// through (lang-v2 §16.3). The default [`NoPluginCalls`] faults every call, as
    /// `plugin_commands`' default does, until the wiring passes the app's adapter
    /// through [`Self::with_plugin_calls`].
    plugin_calls: &'a (dyn PluginCalls + Sync),
}

/// The result of running a step or a sequence: the control-flow [`Signal`] plus the
/// **aggregate agent usage** observed in that step's dynamic extent — the cost that
/// feeds the `run_workflow: finished (<dur>, $<cost>)` line, and the turns/tokens
/// folded the same way so [`Interpreter::run_collecting`] can surface them as
/// [`RunFacts`].
///
/// Every field is summed purely functionally up the tree — each container adds its
/// body's contribution — so no shared mutable accumulator or extra context field is
/// needed. Only `run_agent` contributes a non-zero value (its `Finished` envelope
/// cost/turns/tokens, else the neutral zero/`None`); every other leaf passes them
/// through unchanged. Turns/tokens use the `Option`-aware present-only merge
/// ([`add_opt`]) the dashboard already applies — this is arithmetic on the values
/// the envelope produced, not a new measurement.
struct Flow {
    signal: Signal,
    cost: f64,
    turns: Option<u32>,
    tokens: Option<u64>,
    /// The trace node status the step wants its [`TraceEvent::Closed`](crate::trace::TraceEvent::Closed)
    /// to carry, when it is not derivable from [`signal`](Flow::signal). `None` ⇒ the
    /// open/close bracket derives it (`Proceed`/`Break` ⇒ `Ok`, `Fault` ⇒ `Failed`);
    /// `Some` overrides it — a `run_agent` `CutShort` closes `Killed`, a false `if` guard
    /// closes `Skipped`.
    node_status: Option<NodeStatus>,
    /// The exact span a **self-timing** leaf already measured for its narration line
    /// (ADR-0068: "feed the same value to `Closed`"), so the bracket reuses it rather than
    /// reading the clock a second time. `None` ⇒ the bracket measures the span itself —
    /// the containers and `run_cmd`, which do not time in the interpreter.
    node_elapsed: Option<Duration>,
    /// The output size a leaf measured for its [`TraceEvent::Closed`](crate::trace::TraceEvent::Closed)
    /// `out` field, when it has one. Only the awaited `run_cmd` arm sets it (the
    /// stdout+stderr line count from the [`CommandOutcome`]); every container and other
    /// leaf leaves it `None`, so their node closes `out: None` (no output to report).
    node_out: Option<OutSize>,
}

impl Flow {
    /// A `Proceed` carrying no usage — the common leaf result.
    fn proceed() -> Self {
        Flow {
            signal: Signal::Proceed,
            cost: 0.0,
            turns: None,
            tokens: None,
            node_status: None,
            node_elapsed: None,
            node_out: None,
        }
    }

    /// A bare `signal` carrying no usage (a leaf fault/break).
    fn of(signal: Signal) -> Self {
        Flow {
            signal,
            cost: 0.0,
            turns: None,
            tokens: None,
            node_status: None,
            node_elapsed: None,
            node_out: None,
        }
    }

    /// Carry `dur` as this leaf's already-measured node span, so the open/close bracket
    /// closes the node with the exact value the narration used (no second clock read).
    fn timed(mut self, dur: Duration) -> Self {
        self.node_elapsed = Some(dur);
        self
    }

    /// Override the node status the bracket would otherwise derive from the signal — the
    /// `Killed`/`Skipped` cases the signal alone cannot express.
    fn status(mut self, status: NodeStatus) -> Self {
        self.node_status = Some(status);
        self
    }

    /// Carry `out` as this leaf's measured node output size, so the open/close bracket
    /// closes the node with it (the awaited `run_cmd` line count) rather than `None`.
    fn with_out(mut self, out: OutSize) -> Self {
        self.node_out = Some(out);
        self
    }
}

/// The trace node status a step's terminal [`Signal`] implies, when the step does not
/// override it (ADR-0068): a `Proceed`/`Break` succeeded, a `Fault` failed.
fn status_of(signal: &Signal) -> NodeStatus {
    match signal {
        Signal::Proceed | Signal::Break => NodeStatus::Ok,
        Signal::Fault(_) => NodeStatus::Failed,
    }
}

/// Map a summed subtree cost to the `Closed` event's `Option<f64>`: a zero cost (no agent
/// ran under this node) is `None`, so the tree's `OUT` column is left **blank** rather than
/// fabricating a `$0.00` (a genuine `Some(0.0)` cost would still render `$0.00`).
fn opt_cost(cost: f64) -> Option<f64> {
    if cost > 0.0 {
        Some(cost)
    } else {
        None
    }
}

/// Late-bind a step's own run-time **value** operands against `ctx`'s run context: every
/// `@{run:scratch_dir}` / `@{run:name}` the config const pass left literal is resolved
/// here, at the moment the step is dispatched, against that run's actual context map
/// (`RunContext::run_context_map`).
///
/// Rewriting the operands **in the step** — rather than at each seam call — is what makes
/// this exhaustive rather than a game of whack-a-mole: everything downstream (the
/// `ctx.resolve_path` anchoring, the `[RUN]`/`[OK]`/`[ERR]` narration, the fault messages,
/// the trace node label) reads the bound operand and so shows and uses the resolved value.
///
/// Bound are the value positions: a `run_cmd` command line, the six filesystem verbs'
/// paths, a `run_agent`'s inline prompt text and `prompt_file` path, an `in_env`
/// binding's *value*, and every leaf of an `if` guard ([`bind_guard`], so the predicate
/// is both evaluated and rendered resolved). **Identifier** positions are deliberately
/// not bound — a `run_workflow`/`run_agent`/`in_sandbox` name and an `in_worktree`
/// revision resolve against config registries at load, where a run-time env value would
/// be meaningless and rewriting one would only break the lookup. A container's *body* is
/// not bound either:
/// its nested steps are bound when they are themselves dispatched, so an `in_env` body
/// sees the bindings its parent just installed.
///
/// A step carrying no such reference — the overwhelmingly common case — is returned
/// borrowed, so nothing is cloned and nothing is rewritten.
///
/// # Errors
///
/// A message naming the key when an operand references a run-context key
/// (`@{run:scratch_dir}`/`@{run:name}`) with no value for this run. The caller faults the
/// step: a reference that validated but cannot be resolved never falls through to its own
/// literal text.
fn bind_step<'a>(step: &'a Step, ctx: &RunContext) -> Result<Cow<'a, Step>, String> {
    if !step_has_ref(step) {
        return Ok(Cow::Borrowed(step));
    }
    let bind = |raw: &String| ctx.bind_run_context(raw);
    Ok(Cow::Owned(match step {
        Step::RunCmd {
            cmd,
            timeout,
            detached,
        } => Step::RunCmd {
            cmd: bind(cmd)?,
            timeout: *timeout,
            detached: *detached,
        },
        Step::PathExists { path } => Step::PathExists { path: bind(path)? },
        Step::IsFile { path } => Step::IsFile { path: bind(path)? },
        Step::IsDir { path } => Step::IsDir { path: bind(path)? },
        Step::DeleteFile { path, props } => Step::DeleteFile {
            path: bind(path)?,
            props: props.clone(),
        },
        Step::DeleteDir { path, props } => Step::DeleteDir {
            path: bind(path)?,
            props: props.clone(),
        },
        Step::CreateDir { path, props } => Step::CreateDir {
            path: bind(path)?,
            props: props.clone(),
        },
        Step::RunPlugin {
            name,
            verb,
            props,
            line,
        } => Step::RunPlugin {
            name: name.clone(),
            verb: verb.clone(),
            props: bind_settings(props, ctx)?,
            line: *line,
        },
        Step::RunAgent { name, over } => {
            let mut over = over.clone();
            over.prompt = match &over.prompt {
                Prompt::Inline(text) => Prompt::Inline(bind(text)?),
                Prompt::File(path) => Prompt::File(bind(path)?),
                Prompt::Empty => Prompt::Empty,
            };
            Step::RunAgent {
                name: name.clone(),
                over,
            }
        }
        Step::InEnv { bindings, body } => Step::InEnv {
            bindings: bindings
                .iter()
                .map(|b| {
                    Ok(EnvBinding {
                        name: b.name.clone(),
                        value: bind(&b.value)?,
                        line: b.line,
                    })
                })
                .collect::<Result<Vec<_>, String>>()?,
            body: body.clone(),
        },
        Step::If {
            guard,
            body,
            else_body,
        } => Step::If {
            guard: bind_guard(guard, ctx)?,
            body: body.clone(),
            else_body: else_body.clone(),
        },
        // `step_has_ref` answered `true`, so the arms above are exhaustive over the
        // bound variants; nothing else can reach here.
        other => unreachable!("step with no bindable operand: {other:?}"),
    }))
}

/// Whether `step` carries a run-context reference (`@{run:scratch_dir}`/`@{run:name}`) in
/// one of its own bound operands — the cheap filter [`bind_step`] answers `Cow::Borrowed`
/// on, and the same enumeration of value positions, kept beside it so the two cannot fall
/// out of step.
fn step_has_ref(step: &Step) -> bool {
    let has = afkd_config::has_context_ref;
    match step {
        Step::RunCmd { cmd, .. } => has(cmd),
        Step::PathExists { path }
        | Step::IsFile { path }
        | Step::IsDir { path }
        | Step::DeleteFile { path, .. }
        | Step::DeleteDir { path, .. }
        | Step::CreateDir { path, .. } => has(path),
        // The one command step that binds its **bag**: its values are the plugin's
        // call arguments, where `@{run:name}` is the point (the boolean bags of the
        // filesystem verbs carry nothing bindable).
        Step::RunPlugin { props, .. } => settings_have_ref(props),
        Step::RunAgent { over, .. } => prompt_has_ref(&over.prompt),
        Step::InEnv { bindings, .. } => bindings.iter().any(|b| has(&b.value)),
        Step::If { guard, .. } => guard_has_ref(guard),
        // IR code keeps `run.*` as deferred values its evaluator binds, never a v1
        // `@{run:…}` literal.
        Step::Code { .. } => false,
        _ => false,
    }
}

/// Late-bind every leaf of a guard expression, so `if is_file
/// "@{run:scratch_dir}/design.ok"` both **evaluates** the resolved path and
/// **renders** it (the `[if]` decision line and the `Guard` node's label are built off
/// the guard itself, not off the leaf's dispatch).
///
/// # Errors
///
/// As [`bind_step`] — and the enclosing `if` then faults. That is deliberate: a predicate
/// whose operand cannot be resolved was never *evaluated*, so collapsing it to `false`
/// under the ADR-0033/0039 rule would reinstate exactly the silent wrong answer this late
/// bind exists to remove. A guard leaf that runs and fails still reads `false`, unchanged.
fn bind_guard(guard: &Guard, ctx: &RunContext) -> Result<Guard, String> {
    Ok(match guard {
        Guard::Cmd(step) => Guard::Cmd(Box::new(bind_step(step, ctx)?.into_owned())),
        Guard::Not(inner) => Guard::Not(Box::new(bind_guard(inner, ctx)?)),
        Guard::And(lhs, rhs) => Guard::And(
            Box::new(bind_guard(lhs, ctx)?),
            Box::new(bind_guard(rhs, ctx)?),
        ),
        Guard::Or(lhs, rhs) => Guard::Or(
            Box::new(bind_guard(lhs, ctx)?),
            Box::new(bind_guard(rhs, ctx)?),
        ),
    })
}

/// Whether any leaf of `guard` carries a run-context reference — [`step_has_ref`]'s
/// `if` arm, so an expression with none is never rebuilt.
fn guard_has_ref(guard: &Guard) -> bool {
    match guard {
        Guard::Cmd(step) => step_has_ref(step),
        Guard::Not(inner) => guard_has_ref(inner),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => guard_has_ref(lhs) || guard_has_ref(rhs),
    }
}

/// Whether any value atom in `tree` carries a run-context reference, recursing into
/// nested blocks — [`step_has_ref`]'s `run_plugin` arm, the cheap filter that keeps a
/// reference-free bag from being rebuilt.
fn settings_have_ref(tree: &SettingsTree) -> bool {
    tree.entries().iter().any(|entry| {
        let inline = match &entry.value {
            Some(SettingsValue::Scalar(s)) => afkd_config::has_context_ref(s),
            Some(SettingsValue::List(atoms)) => {
                atoms.iter().any(|a| afkd_config::has_context_ref(a))
            }
            None => false,
        };
        inline || entry.block.as_ref().is_some_and(settings_have_ref)
    })
}

/// Rebuild `tree` with every value atom late-bound against the run context, recursing
/// into nested blocks — [`bind_step`]'s `run_plugin` arm. Keys and lines are structure,
/// not values, so they are carried through untouched.
///
/// # Errors
///
/// As [`bind_step`]: a message naming a run-context key this run has no value for.
fn bind_settings(tree: &SettingsTree, ctx: &RunContext) -> Result<SettingsTree, String> {
    let entries = tree
        .entries()
        .iter()
        .map(|entry| {
            let value = match &entry.value {
                Some(SettingsValue::Scalar(s)) => {
                    Some(SettingsValue::Scalar(ctx.bind_run_context(s)?))
                }
                Some(SettingsValue::List(atoms)) => Some(SettingsValue::List(
                    atoms
                        .iter()
                        .map(|a| ctx.bind_run_context(a))
                        .collect::<Result<Vec<_>, String>>()?,
                )),
                None => None,
            };
            let block = match &entry.block {
                Some(inner) => Some(bind_settings(inner, ctx)?),
                None => None,
            };
            Ok(SettingsEntry {
                key: entry.key.clone(),
                line: entry.line,
                value,
                block,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(SettingsTree::from_entries(entries))
}

/// Whether a [`Prompt`]'s text or path carries a run-context reference — the
/// [`bind_step`] guard for the `run_agent` arm.
fn prompt_has_ref(prompt: &Prompt) -> bool {
    match prompt {
        Prompt::Inline(text) | Prompt::File(text) => afkd_config::has_context_ref(text),
        Prompt::Empty => false,
    }
}

/// The trace-node descriptor (`kind`, `label`, `detail`) for a step, derivable **before**
/// it runs (ADR-0068 decision 2), or `None` for a step that opens no node — `break`,
/// `afkd_quit`, `in_env` (its bindings carry secrets, so it narrates nothing), and the
/// already-expanded `foreach`.
fn trace_descriptor(step: &Step) -> Option<(NodeKind, String, String)> {
    Some(match step {
        Step::RunWorkflow { name } => (NodeKind::Workflow, name.clone(), String::new()),
        Step::RunAgent { name, over } => (
            NodeKind::Agent,
            name.clone(),
            prompt_token(&over.prompt).trim().to_string(),
        ),
        Step::RunCmd { cmd, .. } => (NodeKind::Cmd, cmd.clone(), String::new()),
        // `NodeKind::Cmd` is reused rather than minted anew: a plugin command *is* a
        // command step, and the tree, the trace wire and the TUI all read the kind.
        Step::RunPlugin { name, verb, .. } => (
            NodeKind::Cmd,
            format!("run_plugin {name} {verb}"),
            String::new(),
        ),
        Step::PathExists { .. }
        | Step::IsFile { .. }
        | Step::IsDir { .. }
        | Step::DeleteFile { .. }
        | Step::DeleteDir { .. }
        | Step::CreateDir { .. } => (NodeKind::Fs, guard_display(step), String::new()),
        Step::InSandbox { name, .. } => (NodeKind::Sandbox, name.clone(), String::new()),
        Step::InWorktree { rev, .. } => (NodeKind::Worktree, rev.clone(), String::new()),
        Step::If { guard, .. } => (NodeKind::Guard, guard_label(guard), String::new()),
        Step::Repeat { times, .. } => (NodeKind::Repeat, format!("times {times}"), String::new()),
        Step::Sleep { dur } => (
            NodeKind::Sleep,
            format!("sleep {}", narrate::format_duration(*dur)),
            String::new(),
        ),
        Step::InParallel { .. } => (NodeKind::Parallel, "in_parallel".to_string(), String::new()),
        Step::AfkdLifecycle { action, target, .. } => {
            let tgt = match target {
                LifecycleTarget::Named(name) => name.clone(),
                LifecycleTarget::SelfService => "self".to_string(),
            };
            (
                NodeKind::Lifecycle,
                format!("{} {tgt}", action.keyword()),
                String::new(),
            )
        }
        // `afkd_queue` shares the lifecycle kind for the same reason `fail` does — it is
        // an afkd control verb — and shows the lane it moved plus the width it asked for,
        // which is the whole of what the step did.
        Step::AfkdQueue {
            queue, parallelism, ..
        } => (
            NodeKind::Lifecycle,
            format!("afkd_queue {queue}"),
            format!("parallelism {parallelism}"),
        ),
        // `fail` has no `NodeKind` of its own — it is an afkd control verb like the
        // lifecycle actions, so it shares their kind; its label is the message it faults
        // with (source location included).
        Step::Fail { reason, line, file } => (
            NodeKind::Lifecycle,
            fail_message(reason.as_deref(), *line, file),
            String::new(),
        ),
        // v2 code opens its own nodes, one per proc call, `sh` call and `$` line.
        Step::Break { .. }
        | Step::AfkdQuit { .. }
        | Step::AfkdReload { .. }
        | Step::InEnv { .. }
        | Step::ForEach { .. }
        | Step::Code { .. } => return None,
    })
}

/// A saturating add, so folding turns/tokens can never overflow on a runaway
/// count. Implemented for just the two envelope integer widths — a tiny local
/// trait keeps [`add_opt`] generic without pulling in `num-traits`.
pub(crate) trait SatAdd: Copy {
    fn sat_add(self, other: Self) -> Self;
}

impl SatAdd for u32 {
    fn sat_add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

impl SatAdd for u64 {
    fn sat_add(self, other: Self) -> Self {
        self.saturating_add(other)
    }
}

/// The `Option`-aware present-only sum used to fold agent turns/tokens up the tree:
/// two present values add (saturating); a present and an absent yields the present
/// one; two absent stay absent. This mirrors the dashboard's "add only the
/// confirmed values" rule (the envelope-verification contract) exactly — so a run's
/// aggregate is `Some` only when at least one contributing agent confirmed the field.
pub(crate) fn add_opt<T: SatAdd>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.sat_add(b)),
        (a, b) => a.or(b),
    }
}

/// The narration label for the step a `run_workflow` faulted at (the `failed at
/// <step>` line). Names the **top-level** workflow step that returned the fault
/// signal — the simplest faithful reading of "the step that produced the fault" —
/// not the deepest nested leaf. The label is the bare step **kind** (e.g.
/// `is_file`), matching the card reference (`failed at is_file`).
fn step_label(step: &Step) -> &'static str {
    match step {
        Step::RunAgent { .. } => "run_agent",
        Step::RunWorkflow { .. } => "run_workflow",
        Step::RunCmd { .. } => "run_cmd",
        Step::RunPlugin { .. } => "run_plugin",
        Step::PathExists { .. } => "path_exists",
        Step::IsFile { .. } => "is_file",
        Step::IsDir { .. } => "is_dir",
        Step::DeleteFile { .. } => "delete_file",
        Step::DeleteDir { .. } => "delete_dir",
        Step::CreateDir { .. } => "create_dir",
        Step::Break { .. } => "break",
        Step::AfkdQuit { .. } => "afkd_quit",
        Step::AfkdReload { .. } => "afkd_reload",
        Step::AfkdQueue { .. } => "afkd_queue",
        Step::AfkdLifecycle { action, .. } => action.keyword(),
        Step::InWorktree { .. } => "in_worktree",
        Step::InSandbox { .. } => "in_sandbox",
        Step::If { .. } => "if",
        Step::Repeat { .. } => "times",
        Step::Sleep { .. } => "sleep",
        Step::InParallel { .. } => "in_parallel",
        Step::InEnv { .. } => "in_env",
        Step::Fail { .. } => "fail",
        Step::ForEach { .. } => "foreach",
        Step::Code { .. } => "code",
    }
}

/// How a single guard **leaf** renders on the `[if] <guard> -> …` decision line
/// (ADR-0033 §2). A `run_cmd` guard shows its command verbatim; a typed
/// filesystem-verb guard shows `<verb> <path>`. Any other (non-command) step
/// falls back to its label — the grammar never produces one, but the match stays
/// total.
fn guard_display(step: &Step) -> String {
    match step {
        Step::RunCmd { cmd, .. } => cmd.clone(),
        Step::PathExists { path } => format!("path_exists {path}"),
        Step::IsFile { path } => format!("is_file {path}"),
        Step::IsDir { path } => format!("is_dir {path}"),
        Step::DeleteFile { path, .. } => format!("delete_file {path}"),
        Step::DeleteDir { path, .. } => format!("delete_dir {path}"),
        Step::CreateDir { path, .. } => format!("create_dir {path}"),
        // Name and verb only: a bagless leaf is the one form a compound guard admits
        // (ADR-0053 §5), and a solo guard's bag is its arguments, not its identity.
        Step::RunPlugin { name, verb, .. } => format!("run_plugin {name} {verb}"),
        other => step_label(other).to_string(),
    }
}

/// A guard node's binding power, for [`guard_label`]'s parenthesization.
fn guard_precedence(guard: &Guard) -> u8 {
    match guard {
        Guard::Or(..) => 1,
        Guard::And(..) => 2,
        Guard::Not(_) => 3,
        Guard::Cmd(_) => 4,
    }
}

/// How a whole guard expression renders on the `[if] <guard> -> …` decision line
/// (ADR-0053 §7). Precedence-aware: a child that binds *looser* than its parent is
/// parenthesized, so the label re-parses to the same tree — `a && not b`,
/// `not (a || b)`, `(a || b) && c`, `not not a`.
///
/// The rendering is lossy for one shape, deliberately: a `run_cmd` leaf whose
/// command text contains `&&` shows that `&&` verbatim, indistinguishable from the
/// operator. Quoting every leaf would churn every existing `[if] <cmd> -> …` line.
fn guard_label(guard: &Guard) -> String {
    // Wrap a child in parens when it binds looser than the parent context. `not`'s
    // operand and both `&&`/`||` operands share this rule; left-associativity means
    // an equal-precedence *right* operand also needs parens, but the grammar never
    // builds one (`a && (b && c)` is unreachable), so equal precedence never wraps.
    fn child(guard: &Guard, parent: u8) -> String {
        if guard_precedence(guard) < parent {
            format!("({})", guard_label(guard))
        } else {
            guard_label(guard)
        }
    }
    match guard {
        Guard::Cmd(step) => guard_display(step),
        Guard::Not(inner) => format!("not {}", child(inner, guard_precedence(guard))),
        Guard::And(lhs, rhs) => {
            let p = guard_precedence(guard);
            format!("{} && {}", child(lhs, p), child(rhs, p))
        }
        Guard::Or(lhs, rhs) => {
            let p = guard_precedence(guard);
            format!("{} || {}", child(lhs, p), child(rhs, p))
        }
    }
}

/// The fault message a [`Step::Fail`] surfaces (ADR-0039 §2): the operator's
/// reason (or `"explicit fail"` for a bare `fail`) prefixed with the step's
/// source location. A splice-stamped `file` renders `<file>:<line>: <reason>`;
/// an unstamped `None` — only reachable from a hand-built test step, never a
/// loaded config — drops the file segment to `<line>: <reason>` (no placeholder,
/// no panic).
fn fail_message(reason: Option<&str>, line: usize, file: &Option<PathBuf>) -> String {
    let reason = reason.unwrap_or("explicit fail");
    match file {
        Some(path) => format!("{}:{line}: {reason}", path.display()),
        None => format!("{line}: {reason}"),
    }
}

/// The prompt token shown after the agent name on a `run_agent` narration line, with
/// the card's **two-space** separator: `  prompt_file=<path>` for a file prompt,
/// `  prompt=<leading-snippet>...` for inline text (a bounded leading snippet, with
/// newlines folded to spaces so the line stays one line), and the empty string for
/// no prompt (the line is then just `run_agent: <name>`).
fn prompt_token(prompt: &Prompt) -> String {
    /// The leading-snippet width for an inline prompt — enough to identify the call
    /// without spilling the whole prompt into the log.
    const SNIPPET: usize = 40;
    match prompt {
        Prompt::File(path) => format!("  prompt_file={path}"),
        Prompt::Inline(text) => {
            let snippet: String = text
                .chars()
                .take(SNIPPET)
                .map(|c| if c == '\n' { ' ' } else { c })
                .collect();
            format!("  prompt={snippet}...")
        }
        Prompt::Empty => String::new(),
    }
}

/// How an agent a `run_agent` step named ended, for a v2 reply (lang-v2 §9.3).
pub(crate) enum AgentEnd {
    /// The worker was never handed the task, and why: an unknown agent, or a prompt
    /// file that could not be read.
    NotRun(String),
    /// The worker ran it: its outcome, or its error's text, and the deadline the run
    /// was bounded by.
    Ran {
        outcome: Result<RunOutcome, String>,
        timeout: Duration,
    },
}

/// A v2 send ([`Interpreter::send`]): how its agent ended, the send's span, the usage
/// its envelope reported, and what its kind's extra reply fields read if it did not
/// finish.
pub(crate) struct Sent {
    pub(crate) end: AgentEnd,
    pub(crate) elapsed: Duration,
    pub(crate) cost: f64,
    pub(crate) turns: Option<u32>,
    pub(crate) tokens: Option<u64>,
    /// [`Worker::blank_reply_fields`] of the agent's kind; empty for an unknown agent.
    pub(crate) blank_fields: BTreeMap<String, afkd_lang::Value>,
}

/// Whether the service `name` a lifecycle action addresses — as a family base when
/// `family` — includes the service the run is executing under (ADR-0047 decision #8).
pub(crate) fn targets_self(ctx: &RunContext, name: &str, family: bool) -> bool {
    ctx.service
        .as_deref()
        .is_some_and(|me| me == name || (family && instance_base(me) == Some(name)))
}

/// The [`ServiceControl`] a lifecycle `action` on the service `name` sends.
pub(crate) fn control_of(action: LifecycleAction, name: String) -> ServiceControl {
    match action {
        LifecycleAction::Start => ServiceControl::Start { name, recipe: None },
        LifecycleAction::Stop => ServiceControl::Stop(name),
        LifecycleAction::Restart => ServiceControl::Restart { name },
        LifecycleAction::Trigger => ServiceControl::Run { name },
    }
}

impl<'a> Interpreter<'a> {
    /// Build an interpreter over the given seams and registries.
    ///
    /// `worker` is `Sync` because a `run_agent` step runs it on a scoped thread
    /// to race the agent deadline; `process` is the seam that thread uses to cut
    /// an over-running run's process group short. `clock` is the time seam a
    /// `sleep` step waits on (ADR-0009 §8), `Sync` for the same scoped-thread
    /// reason as `worker`.
    ///
    /// The parameter count is the seam roster itself — one positional per seam
    /// the interpreter borrows (worker, commands, plugin commands, fs, worktrees,
    /// process, clock) plus the two registries — so the lint's "bundle into a struct" advice would
    /// only move the same list behind a parallel type. Each is a distinct concept
    /// seam (ADR-0005 decision 8), so they stay positional.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        worker: &'a (dyn Worker + Sync),
        commands: &'a (dyn CommandRunner + Sync),
        plugin_commands: &'a (dyn PluginCommandRunner + Sync),
        fs: &'a (dyn FileSystem + Sync),
        worktrees: &'a (dyn Worktrees + Sync),
        workflows: &'a [Workflow],
        agents: &'a [Agent],
        process: &'a (dyn ProcessGroups + Sync),
        clock: &'a (dyn Clock + Sync),
        sandboxes: &'a [(String, SandboxPolicy)],
        skill_prep: &'a SkillPrep,
    ) -> Self {
        Self {
            worker,
            commands,
            plugin_commands,
            fs,
            worktrees,
            process,
            clock,
            workflows,
            agents,
            sandboxes,
            skill_prep,
            queues: &[],
            plugin_calls: &NoPluginCalls,
        }
    }

    /// This interpreter over the declared queue lanes `queues`, which v2's
    /// `daemon.reset_capacity` reads a lane's declared capacity from (lang-v2 §11.3).
    pub fn with_queues(mut self, queues: &'a [Queue]) -> Self {
        self.queues = queues;
        self
    }

    /// This interpreter with `plugin_calls` as the seam a plugin action outside its
    /// service's own trigger child is sent through (lang-v2 §16.3).
    pub fn with_plugin_calls(mut self, plugin_calls: &'a (dyn PluginCalls + Sync)) -> Self {
        self.plugin_calls = plugin_calls;
        self
    }

    /// The interpreter's injected clock seam (ADR-0009 §8) — the one a `sleep` step
    /// and a `wait true` lifecycle step wait on. Exposed so a test can drive the held
    /// seam directly (the production steps read the private field).
    pub fn clock(&self) -> &(dyn Clock + Sync) {
        self.clock
    }

    /// Run `steps` in order; the first [`Signal::Break`]/[`Signal::Fault`] ends
    /// the sequence and is what the sequence returns, else [`Signal::Proceed`]. The
    /// public seam — callers (`StepsRunner`, `run_workflow`) keep this `Signal`
    /// shape; the cost aggregation rides the internal [`Self::run_seq`].
    pub fn run(&self, steps: &[Step], ctx: &RunContext) -> Signal {
        self.run_seq(steps, ctx).signal
    }

    /// The fact-collecting sibling of [`Self::run`]: run `steps` in order and
    /// return the [`RunFacts`] the run produced — its terminal [`Signal`] plus the
    /// already-summed agent cost/turns/tokens (the same aggregate the
    /// `run_workflow: finished` line reports). The `duration` is left
    /// [`Duration::ZERO`]: the authoritative run span is stamped later by the
    /// `ReportingRunner` bracket (ADR-0024), not measured a second time here.
    /// The `run_id` is left `None` for the same reason: the interpreter does not
    /// own the run directory, so the `ServiceRunner` stamps it from the dir it used.
    /// [`Self::run`] (the `run_body` path) is unchanged.
    pub fn run_collecting(&self, steps: &[Step], ctx: &RunContext) -> RunFacts {
        let flow = self.run_seq(steps, ctx);
        RunFacts {
            outcome: flow.signal,
            duration: Duration::ZERO,
            cost: flow.cost,
            turns: flow.turns,
            tokens: flow.tokens,
            run_id: None,
        }
    }

    /// The cost-summing sibling of [`Self::run`]: run `steps` in order, returning the
    /// terminating [`Signal`] **and** the summed agent cost of the steps that ran (the
    /// faulting step's own cost included). The first `Break`/`Fault` ends the sequence.
    fn run_seq(&self, steps: &[Step], ctx: &RunContext) -> Flow {
        let mut cost = 0.0;
        let mut turns = None;
        let mut tokens = None;
        for step in steps {
            let flow = self.step_flow(step, ctx);
            cost += flow.cost;
            turns = add_opt(turns, flow.turns);
            tokens = add_opt(tokens, flow.tokens);
            match flow.signal {
                Signal::Proceed => continue,
                ended => {
                    return Flow {
                        signal: ended,
                        cost,
                        turns,
                        tokens,
                        node_status: None,
                        node_elapsed: None,
                        node_out: None,
                    }
                }
            }
        }
        Flow {
            signal: Signal::Proceed,
            cost,
            turns,
            tokens,
            node_status: None,
            node_elapsed: None,
            node_out: None,
        }
    }

    /// Emit one afkd-narrated line into the run's per-service narration channel (the
    /// service-log overhaul): the aligned `tag_label` tag followed by `text`. A no-op
    /// when the context carries no narration channel (the headless-default / unit-test
    /// case). All afkd narration rides `LogStream::Stderr` (the convention shared with
    /// the command runner and the supervisor fault path) and wears **no** indentation
    /// — nesting is conveyed by tags alone.
    pub(crate) fn narrate(&self, ctx: &RunContext, tag_label: &str, text: &str) {
        if let Some(narration) = &ctx.narration {
            narration.emit(
                LogStream::Stderr,
                &format!("{} {text}", narrate::tag(tag_label)),
            );
        }
    }

    /// Evaluate a guard expression to a plain `bool` (ADR-0053 §6).
    ///
    /// A `Cmd` leaf runs and collapses to its truthiness — `Proceed` ⇒ true, a
    /// `Fault`/`Break` ⇒ false — so a faulting leaf *anywhere* in the expression
    /// reads as false and never aborts the run (the ADR-0033/0039 collapse). Its
    /// `Flow::cost` is dropped: guard leaves are commands, which cost nothing.
    ///
    /// `And`/`Or` are Rust's own `&&`/`||`, which **is** the short-circuit: a
    /// side-effecting right operand runs only when the left leaves the outcome
    /// undecided.
    fn eval_guard(&self, guard: &Guard, ctx: &RunContext) -> bool {
        match guard {
            // A guard leaf is the `if` node's own predicate evaluation, not a tree step:
            // ADR-0068 renders the guard as a single `Guard` node with no child, so the
            // predicate command runs through the **un-bracketed** `step_flow_inner` and
            // opens no node of its own (a `Cmd`/`Fs` node per predicate leaf would be
            // spurious, and AC#4's "no child node" would fail).
            // The leaf's operands are already late-bound: `bind_step` binds the whole
            // guard expression when the enclosing `if` is dispatched, so a leaf reaching
            // here stats a resolved path, not a `@{run:…}` literal.
            Guard::Cmd(step) => matches!(self.step_flow_inner(step, ctx).signal, Signal::Proceed),
            Guard::Not(inner) => !self.eval_guard(inner, ctx),
            Guard::And(lhs, rhs) => self.eval_guard(lhs, ctx) && self.eval_guard(rhs, ctx),
            Guard::Or(lhs, rhs) => self.eval_guard(lhs, ctx) || self.eval_guard(rhs, ctx),
        }
    }

    /// Run one step, **bracketing** it with a trace node when ADR-0068 lists its kind:
    /// [`opened`](crate::trace::TraceHandle::opened) before the body, one
    /// [`closed`](crate::trace::TraceHandle::closed) after — the single close site, so
    /// the many early returns inside [`Self::step_flow_inner`] (esp. `run_agent`'s five
    /// arms) each need no `Closed` of their own. A step with no node kind
    /// (`break`/`afkd_quit`/`in_env`/`foreach`) runs straight through, un-bracketed.
    ///
    /// The node's parent is the context's current node; the body runs under a child
    /// context whose current node is the freshly-opened id, so anything it opens parents
    /// onto this node. The span is the leaf's own measurement when it carried one
    /// (`node_elapsed`), else the bracket's `Clock` span; the status is the leaf's
    /// override (`node_status`) when set, else [`status_of`] the terminal signal.
    fn step_flow(&self, step: &Step, ctx: &RunContext) -> Flow {
        // Late-bind the step's own run-context `@{run:…}` operands FIRST — before the
        // trace descriptor and the narration are built off them, so the node label and
        // every log line show the resolved value. An unresolvable reference faults the
        // step and opens no node: there is nothing to render for a step that cannot be.
        let step = match bind_step(step, ctx) {
            Ok(bound) => bound,
            Err(msg) => return Flow::of(Signal::Fault(msg)),
        };
        let step = step.as_ref();
        self.traced(step, ctx, |ctx| self.step_flow_inner(step, ctx))
            .0
    }

    /// The open/close bracket of [`Self::step_flow`] around `body`, which runs `step`
    /// under the child context: the step's trace node when it has one, and its span,
    /// which is `body`'s own measurement when it carried one, else the bracket's.
    fn traced(
        &self,
        step: &Step,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> (Flow, Duration) {
        let started = self.clock.now();
        let span = |flow: &Flow| {
            flow.node_elapsed
                .unwrap_or_else(|| self.clock.now().saturating_duration_since(started))
        };
        let Some((kind, label, detail)) = trace_descriptor(step) else {
            let flow = body(ctx);
            let elapsed = span(&flow);
            return (flow, elapsed);
        };
        let id = ctx.trace.opened(ctx.trace_node, kind, label, detail);
        let flow = body(&ctx.with_node(id));
        let elapsed = span(&flow);
        let status = flow.node_status.unwrap_or_else(|| status_of(&flow.signal));
        // `out` rides `flow.node_out`: the awaited `run_cmd` arm sets it to the
        // stdout+stderr line count (ADR-0068), and every container / other leaf leaves
        // it `None` (no output of its own to report). The cost/turns/tokens come
        // straight off the `Flow` accumulator the container arms already sum.
        ctx.trace.closed(
            id,
            status,
            elapsed.as_millis() as u64,
            flow.node_out,
            opt_cost(flow.cost),
            flow.turns,
            flow.tokens,
        );
        (flow, elapsed)
    }

    /// Runs one step for v2 code, bracketed as [`Self::step_flow`] brackets it but not
    /// late-bound: the evaluator hands over values it already resolved, and text that
    /// holds `@{run:` literally stays literal. How it ended; its node records its time.
    pub(crate) fn call(&self, step: &Step, ctx: &RunContext) -> Signal {
        let (flow, _) = self.traced(step, ctx, |ctx| self.step_flow_inner(step, ctx));
        flow.signal
    }

    /// Sends `prompt` to the agent named `agent` for v2 code (lang-v2 §9.3): a
    /// `run_agent` step with an inline prompt and no override, run as
    /// [`Self::call`] runs a step, so the task carries exactly the facts, skills and
    /// deadline a v1 `run_agent` gives it. `session` is the conversation key of a send
    /// on a session value (§9.5), `None` for a plain send.
    pub(crate) fn send(
        &self,
        agent: &str,
        prompt: String,
        session: Option<String>,
        ctx: &RunContext,
    ) -> Sent {
        let over = AgentOverride {
            prompt: Prompt::Inline(prompt),
            ..AgentOverride::default()
        };
        // The step only names the node; the arm runs off `agent` and `over`.
        let step = Step::RunAgent {
            name: agent.to_string(),
            over: over.clone(),
        };
        let mut end = AgentEnd::NotRun(String::new());
        let (flow, elapsed) = self.traced(&step, ctx, |ctx| {
            let (flow, ended) = self.agent_flow(agent, &over, session, ctx);
            end = ended;
            flow
        });
        let blank_fields = self
            .agents
            .iter()
            .find(|a| a.name == agent)
            .map(|a| self.worker.blank_reply_fields(&a.worker_kind))
            .unwrap_or_default();
        Sent {
            end,
            elapsed,
            cost: flow.cost,
            turns: flow.turns,
            tokens: flow.tokens,
            blank_fields,
        }
    }

    /// The raw step dispatch: run one step and return its [`Flow`], with no trace node of
    /// its own. [`Self::step_flow`] wraps this with the open/close bracket; only
    /// [`Self::eval_guard`] calls it directly (a guard predicate is not a tree step).
    ///
    /// The step's value operands arrive already late-bound ([`bind_step`], run by both
    /// callers), so every arm here reads a resolved path/command, never a surviving
    /// `@{run:…}` literal.
    fn step_flow_inner(&self, step: &Step, ctx: &RunContext) -> Flow {
        match step {
            Step::RunAgent { name, over } => self.agent_flow(name, over, None, ctx).0,
            Step::RunWorkflow { name } => {
                ctx.report.step_entered(&format!("run_workflow {name}"));
                let Some(workflow) = self.workflows.iter().find(|w| &w.name == name) else {
                    return Flow::of(Signal::Fault(format!("unknown workflow '{name}'")));
                };
                // `[wf]` boundary lines around the body: a start line, then a loop
                // tracking the top-level step that faulted (for the `failed at` line)
                // and summing the body's agent cost (for the `finished` line).
                self.narrate(ctx, "wf", &format!("run_workflow {name}: start"));
                let start = self.clock.now();
                let mut cost = 0.0;
                let mut turns = None;
                let mut tokens = None;
                let mut signal = Signal::Proceed;
                let mut faulted_at: Option<&'static str> = None;
                for step in &workflow.steps {
                    let flow = self.step_flow(step, ctx);
                    cost += flow.cost;
                    turns = add_opt(turns, flow.turns);
                    tokens = add_opt(tokens, flow.tokens);
                    match flow.signal {
                        Signal::Proceed => continue,
                        ended => {
                            if matches!(ended, Signal::Fault(_)) {
                                faulted_at = Some(step_label(step));
                            }
                            signal = ended;
                            break;
                        }
                    }
                }
                let dur = self.clock.now().saturating_duration_since(start);
                if let Some(at) = faulted_at {
                    self.narrate(ctx, "wf", &format!("run_workflow {name}: failed at {at}"));
                } else {
                    // `finished (<dur>, $<cost>)`, cost omitted when none was observed.
                    let mut line = format!(
                        "run_workflow {name}: finished ({}",
                        narrate::format_duration(dur)
                    );
                    if cost > 0.0 {
                        line.push_str(&format!(", ${cost:.2}"));
                    }
                    line.push(')');
                    self.narrate(ctx, "wf", &line);
                }
                Flow {
                    signal,
                    cost,
                    turns,
                    tokens,
                    node_status: None,
                    // The workflow node closes with its own bracketed span (`dur`), the
                    // same value the `finished`/`failed at` line reported.
                    node_elapsed: Some(dur),
                    // A workflow's output is its subtree's, not a line count of its own.
                    node_out: None,
                }
            }
            Step::RunCmd {
                cmd,
                timeout,
                detached,
            } => {
                // The command line is run verbatim — no token rewriting, so a
                // literal `.afkd` path the user wrote reaches the shell intact. No
                // interpreter narration here: the command runner owns the spawn and
                // narrates the `[RUN]`/`[BG]`/result lines itself; this only
                // passes cost.
                if *detached {
                    // ADR-0040: launch through the same chokepoint and proceed
                    // without waiting — a spawn failure is the only observable
                    // fault. `detached` and `timeout` are mutually exclusive at
                    // load time, so a detached step always has `timeout == None`;
                    // this path never touches the deadline race. A detached child's
                    // pipes are never drained, so there is no exit code, duration, or
                    // line count to report: the node closes `out: None`, left
                    // so by `proceed()`/`of(..)` not calling `with_out`.
                    if self.commands.spawn_detached(cmd, ctx) {
                        Flow::proceed()
                    } else {
                        Flow::of(Signal::Fault(format!("command failed to launch: {cmd}")))
                    }
                } else {
                    // An opt-in `timeout` bounds the command through the same
                    // deadline → `kill_group` race an agent deadline drives (ADR-0037).
                    // The outcome carries the terminal status, the adapter-measured
                    // span, and the stdout+stderr line count — all fed to the node's
                    // `Closed` (ADR-0068): a clean exit proceeds, a signalled one closes
                    // `Killed` (a timeout or a self-signalling child), any other
                    // non-zero closes `Failed`; every case still reports its count.
                    let outcome = self.run_cmd_within_deadline(cmd, ctx, *timeout);
                    let out = outcome.out;
                    if outcome.status.succeeded() {
                        Flow::proceed().timed(outcome.elapsed).with_out(out)
                    } else if outcome.status.was_signalled() {
                        Flow::of(Signal::Fault(format!("command failed: {cmd}")))
                            .status(NodeStatus::Killed)
                            .timed(outcome.elapsed)
                            .with_out(out)
                    } else {
                        Flow::of(Signal::Fault(format!("command failed: {cmd}")))
                            .timed(outcome.elapsed)
                            .with_out(out)
                    }
                }
            }
            Step::RunPlugin {
                name, verb, props, ..
            } => {
                // The adapter owns the spawn and the wire; the interpreter owns the
                // narration, because a plugin child writes to the run log but never
                // narrates a step of its own (unlike the command runner, which does).
                // `<keyword>: <operand>`, the shape the two other "run something outside
                // afkd" steps take (`run_agent: <name>`, `run_cmd: <cmd>`).
                let label = format!("run_plugin: {name} {verb}");
                self.narrate(ctx, "RUN", &label);
                match self.plugin_commands.run(name, verb, props, ctx) {
                    PluginCommandOutcome::Ok => {
                        self.narrate(ctx, "OK", &label);
                        Flow::proceed()
                    }
                    // The sentence is the adapter's, whole: a plugin's own `reason`
                    // and a transport failure are both already worded there. It rides a
                    // parenthetical, the shape a faulting `delete_file` uses.
                    PluginCommandOutcome::Fault(reason) => {
                        self.narrate(ctx, "ERR", &format!("{label} ({reason})"));
                        Flow::of(Signal::Fault(reason))
                    }
                }
            }
            Step::PathExists { path } => self.predicate_flow(
                ctx,
                "path_exists",
                path,
                "not found",
                format!("path not found: {path}"),
                |fs, p| fs.exists(p),
            ),
            Step::IsFile { path } => self.predicate_flow(
                ctx,
                "is_file",
                path,
                "not a file",
                format!("not a file: {path}"),
                |fs, p| fs.is_file(p),
            ),
            Step::IsDir { path } => self.predicate_flow(
                ctx,
                "is_dir",
                path,
                "not a directory",
                format!("not a directory: {path}"),
                |fs, p| fs.is_dir(p),
            ),
            Step::DeleteFile { path, props } => {
                // A fallible operation (ADR-0033 §6): bare it faults when the target
                // is absent, is not a file, or removal fails. `{ force true }` makes
                // a *missing* target a no-op (the `rm -f` reading) — absence only;
                // a removal error on an existing target still faults.
                let resolved = ctx.resolve_path(path);
                let force = props.bool("force").unwrap_or(false);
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
            }
            Step::DeleteDir { path, props } => {
                // Bare = strict `rmdir` (ADR-0033 §6): faults on absent, non-empty,
                // not-a-dir, or removal error. `recurse true` removes a non-empty
                // tree; `force true` makes a missing target a no-op (absence only).
                let resolved = ctx.resolve_path(path);
                let force = props.bool("force").unwrap_or(false);
                let recurse = props.bool("recurse").unwrap_or(false);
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
            }
            Step::CreateDir { path, props } => {
                // Bare = strict `mkdir` (ADR-0033 §6): faults if a parent is missing
                // or `p` already exists. `create_parents true` = `mkdir -p` (creates
                // parents, idempotent over an existing dir; an existing **file** at
                // the path still faults — `create_dir_all` errors on a non-dir).
                let resolved = ctx.resolve_path(path);
                let create_parents = props.bool("create_parents").unwrap_or(false);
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
            }
            Step::Break { .. } => Flow::of(Signal::Break),
            Step::AfkdQuit { .. } => {
                // Raise daemon-wide quit intent and return immediately
                // (ADR-0049 §4). The step must NOT drain-and-exit inline: its own
                // service is a member of the drain set, so blocking on the drain
                // would wait for itself — a self-deadlock. It only breadcrumbs; the
                // drive loop folds the observer event onto the same interrupt/StopToken
                // path `q` uses. The daemon drains and exits 0; the process manager
                // (`Restart=always`) relaunches it into the freshly-installed binary.
                ctx.report.quit_requested();
                Flow::proceed()
            }
            Step::AfkdReload { .. } => {
                // Raise reload intent onto the existing coalescing channel (the one
                // SIGHUP / the wire `reload` feed) and return immediately. The step
                // must NOT reconcile inline: a body reloading the config that defines
                // its own running workflow would swap the world mid-run — a
                // reentrancy hazard. It only breadcrumbs; the main loop applies the
                // reload between runs (ADR-0028), so the in-flight run finishes
                // against its original config and the new one lands on the next run.
                // A quitting daemon queues nothing and says why (ADR-0026's 2026-10-07
                // amendment): the restart reads the config anyway, and the body that
                // asked is the caller who must see it.
                match ctx.report.reload_requested() {
                    Ok(()) => Flow::proceed(),
                    Err(reason) => {
                        self.narrate(ctx, "ERR", &format!("afkd_reload (refused: {reason})"));
                        Flow::of(Signal::Fault(format!("daemon.reload: {reason}")))
                    }
                }
            }
            Step::AfkdQueue {
                queue, parallelism, ..
            } => {
                // ADR-0052 §11: ask the front-end to retune the lane, which it does
                // **inline** — unlike the two verbs above, this one applies and returns.
                // Neither of their hazards is present: setting a width takes the slot's
                // own state lock for a `usize` write and a `notify_all`, and this body
                // holds a queue *guard*, not that lock, so a service on `build` narrowing
                // `build` cannot deadlock against itself, and the guard it holds is
                // untouched by the narrowing (a narrowed lane runs its in-flight runs to
                // their own end and simply stops granting).
                //
                // One `OK` line, not a `RUN`/`OK` pair: there is no duration to bracket —
                // the step has no `wait` bag and nothing to time out.
                self.narrate(
                    ctx,
                    "OK",
                    &format!("afkd_queue {queue} (parallelism {parallelism})"),
                );
                ctx.report.queue_parallelism_requested(queue, *parallelism);
                Flow::proceed()
            }
            Step::AfkdLifecycle {
                action,
                target,
                wait,
                timeout,
                ..
            } => {
                // A `Named` operand addresses the whole **instance family** it is the base
                // of (ADR-0047 decision #8): `afkd_stop bosse` reaches every live
                // `bosse.<n>`, which is the honest reading of "stop this service" when the
                // service is four copies. `self` never fans out — it is one copy naming
                // itself.
                let family = matches!(target, LifecycleTarget::Named(_));
                let Some(name) = (match target {
                    LifecycleTarget::Named(name) => Some(name.clone()),
                    // No service to be: a detached control handle anyway (a bare
                    // `run_workflow`, `load`, `doctor`), so resolving `self` or not is
                    // behaviourally indistinguishable — the command reaches nothing
                    // either way.
                    LifecycleTarget::SelfService => ctx.service.clone(),
                }) else {
                    return Flow::proceed();
                };
                match self.lifecycle(*action, name.clone(), family, *wait, *timeout, ctx) {
                    // The one outcome that fails the step (§4's bounded-wait rule, on
                    // ADR-0033's fallible-step contract). Only a bounded wait can time
                    // out, so `timeout` is `Some` here.
                    Some(LifecycleOutcome::TimedOut) => {
                        let bound = timeout.map_or_else(String::new, narrate::format_duration);
                        Flow::of(Signal::Fault(format!(
                            "{} {name}: timed out after {bound}",
                            action.keyword()
                        )))
                    }
                    // A quitting daemon would not start this work (ADR-0026's 2026-10-07
                    // amendment): the caller sees the refusal as its step's fault.
                    Some(LifecycleOutcome::Refused) => Flow::of(Signal::Fault(format!(
                        "{} {name}: {QUIT_REFUSAL}",
                        action.keyword()
                    ))),
                    _ => Flow::proceed(),
                }
            }
            Step::InWorktree { rev, body } => {
                self.worktree_scope(rev, ctx, |inner| self.run_seq(body, inner))
            }
            Step::InSandbox { name, body } => {
                self.sandbox_scope(name, ctx, |inner| self.run_seq(body, inner))
            }
            Step::If {
                guard,
                body,
                else_body,
            } => {
                // Evaluate the guard expression for truthiness (ADR-0033 §2,
                // ADR-0039, ADR-0053): each leaf runs, Proceed => it holds, a
                // Fault/Break reads as a *false* condition (the conditional swallows
                // it). `&&`/`||` short-circuit, so a side-effecting leaf runs only
                // when the outcome is still undecided. When the guard holds the
                // `then` body runs; otherwise the `else_body` runs — empty ⇒ skip and
                // proceed, exactly today's no-`else` behaviour. Each leaf's own
                // `[RUN]`/result line comes from whatever ran it; the `[if]` line
                // below adds only the decision arrow on top — a false `run_cmd` guard
                // still logs its `[ERR]` without the run faulting.
                let take_then = self.eval_guard(guard, ctx);
                let label = guard_label(guard);
                // Keep `-> false (skipped)` for the no-`else` case (nothing runs, as
                // today); when an `else` body actually runs, `(skipped)` would be a
                // lie, so narrate the distinct `-> false (else)` instead.
                let arrow = if take_then {
                    "true"
                } else if else_body.is_empty() {
                    "false (skipped)"
                } else {
                    "false (else)"
                };
                self.narrate(ctx, "if", &format!("{label} -> {arrow}"));
                if take_then {
                    // The guard held: the node's status derives from the body's outcome.
                    self.run_seq(body, ctx)
                } else {
                    // The guard evaluated false: the `Guard` node closes `Skipped`
                    // (ADR-0068) regardless of whether an `else` body runs. A running
                    // `else` still opens its own child nodes (under this guard node) whose
                    // status propagates independently; the empty-`else` case (AC#4) opens
                    // no child at all. The returned signal is the body's, so a faulting
                    // `else` still propagates up `run_seq`.
                    self.run_seq(else_body, ctx).status(NodeStatus::Skipped)
                }
            }
            Step::Repeat { times, body } => {
                // No dedicated line — loop repetition is visible as repeated body lines —
                // but the loop's own trace node carries the pass counter (`times 2/3`), so
                // a long-running loop shows how far through it is, and the body's agent
                // usage still sums across passes.
                let mut cost = 0.0;
                let mut turns = None;
                let mut tokens = None;
                for pass in 1..=*times {
                    // Relabel at pass *start*, so the number shown is the pass currently
                    // executing; the last one emitted is also the settled label at close,
                    // so a `break`-shortened loop never claims the full `N`.
                    if let Some(id) = ctx.trace_node {
                        ctx.trace.relabeled(id, format!("times {pass}/{times}"));
                    }
                    let flow = self.run_seq(body, ctx);
                    cost += flow.cost;
                    turns = add_opt(turns, flow.turns);
                    tokens = add_opt(tokens, flow.tokens);
                    match flow.signal {
                        Signal::Proceed => {}
                        Signal::Break => break,
                        fault @ Signal::Fault(_) => {
                            return Flow {
                                signal: fault,
                                cost,
                                turns,
                                tokens,
                                node_status: None,
                                node_elapsed: None,
                                node_out: None,
                            }
                        }
                    }
                }
                Flow {
                    signal: Signal::Proceed,
                    cost,
                    turns,
                    tokens,
                    node_status: None,
                    node_elapsed: None,
                    node_out: None,
                }
            }
            Step::Sleep { dur } => {
                // A bounded, shutdown-interruptible delay (ADR-0009 §7). It rides
                // the `Clock`/`StopToken` interruptible-wait seam — the SAME wait
                // the interval trigger uses — never `std::thread::sleep`: a stop
                // wakes the waiter instantly, so a `sleep` never blocks graceful
                // drain. `FakeClock` drives it in tests, so a sleep test does not
                // actually sleep.
                //
                // Either outcome yields `Proceed`: a completed wait obviously
                // proceeds, and a stop-interrupted wait does too — shutdown is not
                // a run failure, so the sleep simply stops early and lets the
                // sequence wind down (the forced-kill path handles "too slow").
                self.narrate(
                    ctx,
                    "RUN",
                    &format!("sleep {}", narrate::format_duration(*dur)),
                );
                let start = self.clock.now();
                let _ = self.clock.wait(*dur, &ctx.stop);
                let measured = self.clock.now().saturating_duration_since(start);
                self.narrate(
                    ctx,
                    "OK",
                    &format!(
                        "sleep {} ({})",
                        narrate::format_duration(*dur),
                        narrate::format_duration(measured)
                    ),
                );
                Flow::proceed().timed(measured)
            }
            Step::InParallel { body } => self.run_in_parallel(body, ctx),
            Step::InEnv { bindings, body } => {
                // `in_env { <bindings> } { body }` (ADR-0023): build the additions
                // map from each binding's literal value (inserted verbatim, no
                // interpolation), then run the body under a child context with the
                // additions merged on top (child wins). The child is dropped at the
                // body's end, restoring the prior environment (pop-by-shadowing).
                // Logs nothing of its own (its bindings carry secrets); just
                // propagates the body's cost.
                let mut additions = BTreeMap::new();
                for binding in bindings {
                    additions.insert(binding.name.clone(), binding.value.clone());
                }
                let inner = ctx.with_env(&additions);
                self.run_seq(body, &inner)
            }
            Step::Fail { reason, line, file } => {
                // `fail` (ADR-0039 §2): abort the sequence with an explicit fault
                // that propagates like any other through `run_seq`/`on_fail`. No
                // clock, no I/O — the message is built purely from the step's stored
                // reason and its splice-stamped source location.
                let msg = fail_message(reason.as_deref(), *line, file);
                // Surface the failing step's `file:line` on an unpadded `[fail]`
                // narration line (ADR-0042), emitted **before** the fault
                // propagates so it lands in the per-service ring ahead of any
                // downstream failure rendering. Reuses the same message the fault
                // carries, so `[fail]` is the only tagged surfacing of it.
                self.narrate(ctx, "fail", &msg);
                Flow::of(Signal::Fault(msg))
            }
            // The loop pass expands every `foreach` into inline steps before the config
            // is lowered, so a `Step::ForEach` never reaches the executor (ADR-0061 §1).
            Step::ForEach { .. } => {
                unreachable!("foreach is expanded by the loop pass before lowering")
            }
            // v2 code runs in the evaluator, over this interpreter's seams; its procs are
            // the workflows a lowered program carries.
            Step::Code { code } => {
                let ran = eval::run(
                    &eval::Seams {
                        interp: self,
                        commands: self.commands,
                        process: self.process,
                        clock: self.clock,
                        fs: self.fs,
                        procs: self.workflows,
                        queues: self.queues,
                        plugin_calls: self.plugin_calls,
                    },
                    code,
                    ctx,
                );
                // A send's usage folds up the tree as a `run_agent`'s does.
                Flow {
                    cost: ran.cost,
                    turns: ran.turns,
                    tokens: ran.tokens,
                    ..Flow::of(ran.signal)
                }
            }
        }
    }

    /// Runs `body` inside a worktree cut from `rev` for v2's `with git.worktree(rev)`
    /// (lang-v2 §15.2), bracketed as v1's `in_worktree` is: the same `Worktree` node,
    /// narration and teardown. The step only names the node, which closes by `body`'s
    /// signal; the signal returned is `body`'s, or the fault that kept it from running.
    pub(crate) fn in_worktree(
        &self,
        rev: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        let step = Step::InWorktree {
            rev: rev.to_string(),
            body: Vec::new(),
        };
        self.traced(&step, ctx, |ctx| {
            self.worktree_scope(rev, ctx, |inner| Flow::of(body(inner)))
        })
        .0
        .signal
    }

    /// Runs `body` confined by the sandbox named `name` for v2's `with sandbox(s)`
    /// (lang-v2 §15.2), bracketed as v1's `in_sandbox` is: the same `Sandbox` node and
    /// narration. The step only names the node, as [`Self::in_worktree`]'s does.
    pub(crate) fn in_sandbox(
        &self,
        name: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Signal,
    ) -> Signal {
        let step = Step::InSandbox {
            name: name.to_string(),
            body: Vec::new(),
        };
        self.traced(&step, ctx, |ctx| {
            self.sandbox_scope(name, ctx, |inner| Flow::of(body(inner)))
        })
        .0
        .signal
    }

    /// The body of an `in_worktree` scope, v1's and v2's alike.
    fn worktree_scope(
        &self,
        rev: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report.step_entered("in_worktree");
        // `in_worktree <rev> { body }` (ADR-0015 §3): cut a copy from `rev`,
        // run the body with the working dir switched to it, then tear it
        // down. ADR-0015 Slice 2: the copy also carries its **backing store**
        // (the dirs the copy commits into, which live outside the working
        // tree); under confinement those must be reachable or the body's work
        // is discarded at teardown. Stamp the store onto the body's context
        // so every spawn it makes grants the store read-write (with the
        // adapter's read-only carve-outs) — structural, like the working dir.
        // `[wt]` enter before the copy is cut; the real worktree git
        // commands (add/remove/branch -D) narrate from the adapter, landing
        // between enter and leave on the same ring.
        self.narrate(ctx, "wt", &format!("enter in_worktree {rev}"));
        let worktree = match self.worktrees.create(rev, &ctx.run_token) {
            Ok(worktree) => worktree,
            Err(err) => return Flow::of(Signal::Fault(err.to_string())),
        };
        // Body runs with the working dir switched to the copy and the copy's
        // backing store reachable; the scratch dir still points outside it.
        let inner = ctx
            .with_working_dir(worktree.path())
            .with_backing_store(worktree.backing_store().clone());
        let flow = body(&inner);
        // Teardown always runs and never masks the body's outcome.
        self.worktrees.teardown(worktree);
        self.narrate(ctx, "wt", &format!("leave in_worktree {rev}"));
        flow
    }

    /// The body of an `in_sandbox` scope, v1's and v2's alike.
    fn sandbox_scope(
        &self,
        name: &str,
        ctx: &RunContext,
        body: impl FnOnce(&RunContext) -> Flow,
    ) -> Flow {
        ctx.report.step_entered(&format!("in_sandbox {name}"));
        // `in_sandbox NAME { body }` (ADR-0015 §2): resolve NAME to its
        // opaque policy attachment and push it onto the run's confinement
        // stack for the body's dynamic extent. Composition is lexical
        // nesting → meet (ADR-0011 §2): a nested `in_sandbox` pushes another
        // attachment, so a spawn inside sees the meet of every enclosing
        // scope. The push is key-blind — the engine reads no intent key; the
        // meet runs at the chokepoint (`afkd-sandbox`, ADR-0011 §6).
        //
        // The name is resolved by `validate` at load time, so a miss here is
        // a wiring bug; fault loudly rather than silently run unconfined.
        let Some((_, policy)) = self.sandboxes.iter().find(|(n, _)| n == name) else {
            return Flow::of(Signal::Fault(format!("unknown sandbox '{name}'")));
        };
        // `[sbox]` enter/leave around the body's dynamic extent.
        self.narrate(ctx, "sbox", &format!("enter {name}"));
        let inner = ctx.with_pushed_sandbox(policy.clone());
        let flow = body(&inner);
        self.narrate(ctx, "sbox", &format!("leave {name}"));
        flow
    }

    /// A `run_agent` of the agent named `name` with the call-site `over`, continuing the
    /// conversation keyed `session` when a v2 send on a session value names one: the
    /// step's [`Flow`], and how the agent ended, for a v2 send to read its reply from.
    fn agent_flow(
        &self,
        name: &str,
        over: &AgentOverride,
        session: Option<String>,
        ctx: &RunContext,
    ) -> (Flow, AgentEnd) {
        // Breadcrumb for an attached observer (ADR-0024); a no-op handle
        // (the default) makes this zero-cost, so behavior is unchanged.
        ctx.report.step_entered(&format!("▶ {name}"));
        let resolved = match resolve_prompt(&over.prompt, ctx, self.fs) {
            Ok(text) => text,
            Err(msg) => {
                let flow = Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run: {msg}"
                )));
                return (flow, AgentEnd::NotRun(msg));
            }
        };
        let Some(agent) = self.agents.iter().find(|a| a.name == name) else {
            let flow = Flow::of(Signal::Fault(format!(
                "agent '{name}' did not finish its run: unknown agent"
            )));
            return (flow, AgentEnd::NotRun("unknown agent".to_string()));
        };
        // Resolve the call to its effective agent variant: the definition
        // merged with this call's override (ADR-0007 §5). A retuning
        // override yields a variant the provider registered and validated
        // up front, named by `variant_name`; the task selects it by that
        // name — so the seam stays settings-free (ADR-0006 §5/§5.1). A
        // prompt-only call reuses the base agent unchanged.
        let variant = agent.effective_variant(over);
        // Prepare the agent's skills (ADR-0017 §6, Revision §1/§2/§3):
        // resolve each typed `skills` name against the search roots, STAGE
        // the resolved dir flat under the run's **scratch** plugin area
        // (never the working dir, never `.claude/` — ADR-0019 §2/§5), and
        // collect the dirs to grant reachable READ-ONLY plus the staged
        // plugin dir to hand the provider. A kind with no staging subdir, or
        // no skills, yields empty grants and no staging dir (a no-op). The
        // scratch dir is outside any worktree copy, so even inside a worktree
        // body the plugin stages in the run's scratch — not the copy's tree.
        let skill_staging_dir = prepare_skills(
            self.skill_prep,
            &variant.worker_kind,
            &variant.skills,
            ctx,
            self.fs,
        );
        // The structural grant is, inside a worktree body, the copy's backing
        // store (ADR-0015 §5): binding it read-write lets the agent persist its
        // work (commit) past teardown. The store's own read-only carve-outs
        // (ADR-0015 §6) ride alongside so a confined agent cannot plant a hook /
        // inject config to escape the sandbox. Outside a worktree body the store
        // is empty and nothing but `working_dir` is bound structurally.
        //
        // The scratch dir is NOT granted (ADR-0011 §4.3): a sandbox reaches it
        // only by naming it `read_write "@{run:scratch_dir}"`, resolved at
        // spawn. It travels on the task as the agent-reachability fact instead
        // (`with_scratch_dir`), which is what the provider's reachability flag
        // is built from. Skills inherit that (ADR-0062 amendment): they are
        // copied into scratch rather than granted separately, so under a policy
        // that names scratch they are reachable and under one that does not,
        // they are not. The task carries only generic facts — the provider
        // already holds the variant's validated vendor settings (ADR-0006 §5).
        let granted = ctx.backing_store.read_write.to_vec();
        let carveouts = ctx.backing_store.read_only.clone();
        let task = WorkerTask::new(
            &variant.name,
            &variant.worker_kind,
            resolved,
            ctx.working_dir.clone(),
        )
        .with_run_token(ctx.run_token.as_str())
        .with_extra_env(ctx.extra_env.clone())
        .with_granted_dirs(granted)
        .with_scratch_dir(Some(ctx.scratch_dir.clone()))
        .with_read_only_carveouts(carveouts)
        // Hand the provider the staged skill plugin dir under scratch
        // (vendor-blind: the engine names no plugin/--plugin-dir literal,
        // ADR-0017 Revision §2). `None` when no skill resolved.
        .with_skill_staging_dir(skill_staging_dir)
        // Carry the run's confinement stack onto the task, beside the
        // other structural facts, so the worker spawn reaches the same
        // chokepoint the `run_cmd` path does (ADR-0011 §7).
        .with_sandbox(ctx.sandbox.clone())
        // …and the run-context map beside it, so a policy naming
        // `read_write "@{run:scratch_dir}"` late-binds to this run's scratch dir
        // at the agent spawn exactly as it does at the shell spawn (ADR-0011 §4.3).
        .with_sandbox_context(ctx.run_context_map())
        // Carry the per-run captured-output payload (ADR-0027): in
        // interactive mode the wiring stamped a capturing sink + prefix
        // onto the context, so the worker streams its child pipes into the
        // service's scrollback. `None` headless/in unit tests ⇒ unchanged.
        // Tag the capture with this `run_agent`'s own node (ADR-0068), so the
        // streamed agent output scopes under it on an attached observer's tree.
        .with_log_capture(
            ctx.captured_output
                .clone()
                .map(|c| c.with_node(ctx.trace_node)),
        )
        // Hand the provider the run's trace handle and this step's own node
        // as the parent for any tool call it projects (ADR-0068). `step_flow`
        // opened this `run_agent`'s `Agent` node and ran us under
        // `with_node`, so `ctx.trace_node` IS that node — the correct parent
        // for the agent's tool nodes. Drawing ids from this handle keeps them
        // in the same per-service sequence the interpreter uses.
        .with_trace(Some(ctx.trace.clone()), ctx.trace_node)
        // Carry the run's inbox onto the task (`crate::inbox`), beside the
        // other per-run seams: a trigger watching its claimed unit stamped a
        // producing handle on the context, and a provider whose CLI accepts
        // mid-run input delivers what arrives into the live conversation.
        // Detached ⇒ nothing to collect, the pre-inbox behaviour.
        .with_inbox(ctx.inbox.clone())
        // Carry the pre-run claim onto the task (ADR-0067), exactly as
        // `with_log_capture` mirrors its context field: `None` outside a
        // claim-bearing run; the claude `session` derivation resolves an
        // `@{run:thread}` key against it.
        .with_claim(ctx.claim.clone())
        // Carry the service name onto the task (ADR-0067), beside the claim:
        // the claude `session` id folds `<service>/<agent>/<key>`, so two
        // services grooming one unit never share a conversation. `None` outside
        // a supervised service.
        .with_service_name(ctx.service.clone())
        // A send on a session value (lang-v2 §9.5) names its conversation's key, which
        // the provider prefers over the agent's `session` setting; `None` otherwise.
        .with_session(session);
        // The start line and the result lines share one label — `run_agent:
        // <name>` plus the prompt token — so the reader pairs them. Emit the
        // start before the deadline race; measure the span across it through
        // the `Clock` seam so a fake clock drives a deterministic duration.
        let label = format!("run_agent: {name}{}", prompt_token(&over.prompt));
        self.narrate(ctx, "RUN", &label);
        let start = self.clock.now();
        let outcome = self
            .run_within_deadline(&task, variant.timeout, ctx.run_token.as_str())
            .map_err(|err| err.to_string());
        let dur = self.clock.now().saturating_duration_since(start);
        let flow = match &outcome {
            &Ok(RunOutcome::Finished {
                turns,
                cost,
                tokens,
                ..
            }) => {
                // `(<turns>, <dur>, <tokens>, <cost>)`, omitting whichever of
                // turns/tokens/cost the envelope did not confirm; duration always
                // shows.
                let mut parts = Vec::new();
                if let Some(t) = turns {
                    parts.push(format!("{t} turns"));
                }
                parts.push(narrate::format_duration(dur));
                if let Some(tk) = tokens {
                    parts.push(format!("{tk} tok"));
                }
                if let Some(c) = cost {
                    parts.push(format!("${c:.2}"));
                }
                self.narrate(ctx, "OK", &format!("{label} ({})", parts.join(", ")));
                // Report the per-run usage to any attached observer (the dashboard
                // folds it into per-service + session token/cost totals). Emitted
                // here, where the envelope metadata is already in hand; one event
                // per `run_agent` step, so a multi-agent run accumulates naturally.
                ctx.report.agent_finished(turns, tokens, cost);
                Flow {
                    signal: Signal::Proceed,
                    cost: cost.unwrap_or(0.0),
                    // Carry the same envelope-confirmed turns/tokens the
                    // observer just received; they fold up the tree beside
                    // cost — no second read, no new measurement.
                    turns,
                    tokens,
                    node_status: None,
                    // The agent node closes with the same span the narration
                    // reported — the measured `dur`, not a bracket re-read.
                    node_elapsed: Some(dur),
                    // Agent output rides cost/turns/tokens, not a line count.
                    node_out: None,
                }
            }
            Ok(RunOutcome::Unfinished) => {
                self.narrate(
                    ctx,
                    "ERR",
                    &format!("{label} (turn limit, {})", narrate::format_duration(dur)),
                );
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run (Unfinished)"
                )))
                .timed(dur)
            }
            Ok(RunOutcome::Abandoned { pending }) => {
                let noun = if *pending == 1 { "task" } else { "tasks" };
                self.narrate(
                    ctx,
                    "ERR",
                    &format!(
                        "{label} (ended with {pending} background {noun} running, {})",
                        narrate::format_duration(dur)
                    ),
                );
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run (Abandoned)"
                )))
                .timed(dur)
            }
            Ok(RunOutcome::NoReply) => {
                self.narrate(
                    ctx,
                    "ERR",
                    &format!("{label} (no reply, {})", narrate::format_duration(dur)),
                );
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run (NoReply)"
                )))
                .timed(dur)
            }
            Ok(RunOutcome::CutShort) => {
                // The deadline-reason rides a SEPARATE prior `[wf]` line at
                // the point afkd initiated the kill (where it knows the reason);
                // the SIG line itself names only what afkd drove the group toward
                // (no fabricated reason). afkd's deadline path escalates and is
                // **guaranteed** to culminate in SIGKILL (the terminal signal of
                // the adapter's kill sequence), so the line names SIGKILL —
                // matching the card reference. The engine cannot read which
                // escalation signal actually reaped the child (the worker reaps it
                // and reports only `CutShort`), so it names the guaranteed final
                // signal rather than a per-run wait-status it does not have.
                self.narrate(
                    ctx,
                    "wf",
                    &format!(
                        "run_agent: {name} timed out after {} - sending SIGKILL",
                        narrate::format_duration(variant.timeout)
                    ),
                );
                self.narrate(ctx, "SIG", &format!("{label} (killed by SIGKILL)"));
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run (CutShort)"
                )))
                // afkd killed the child on its deadline — a `Killed` node, not a
                // plain `Failed` (AC#5).
                .timed(dur)
                .status(NodeStatus::Killed)
            }
            Err(err) => {
                self.narrate(
                    ctx,
                    "ERR",
                    &format!("{label} (no reply, {})", narrate::format_duration(dur)),
                );
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run: {err}"
                )))
                .timed(dur)
            }
        };
        (
            flow,
            AgentEnd::Ran {
                outcome,
                timeout: variant.timeout,
            },
        )
    }

    /// Sends the lifecycle `action` on the service `name` — every live copy of it when
    /// `family` — and waits for it per `wait`, bounded by `timeout` (ADR-0052 §4/§5a):
    /// `None` when it was queued without waiting, else how the wait ended.
    pub(crate) fn lifecycle(
        &self,
        action: LifecycleAction,
        name: String,
        family: bool,
        wait: Option<bool>,
        timeout: Option<Duration>,
        ctx: &RunContext,
    ) -> Option<LifecycleOutcome> {
        // ADR-0052 §5/§5a: enqueue the verb's `ServiceControl` onto the channel
        // the supervisor's select loop drains. `wait false` returns at once;
        // `wait true` blocks on the completion handle the supervisor resolves from
        // the beats it already runs.
        //
        // §6's "self actions must defer" is free, and for a stronger reason
        // than the ADR states: the supervisor is free to dispatch a queued
        // `Stop(self)`/`Restart(self)` *while* this run is still in flight —
        // the select loop and the service thread are concurrent. It is safe
        // anyway because `dispatch_control` only flips the service's
        // `StopToken` and off-loads the join to a joiner thread, and that token
        // is read at the trigger's drive-loop boundary, so the in-flight run
        // always finishes through `cleanup`. Nothing re-enters this body.
        let keyword = action.keyword();
        // The default turns on the **target**, not the verb (§4): a `Named` other
        // service waits, and a step naming its own service does not. `self` needs
        // no arm of its own — its `name` *is* `ctx.service`, resolved by the caller —
        // which is exactly §8's "`afkd_stop foo` written inside `foo` is `afkd_stop self`".
        //
        // Validate rejects an *explicit* `wait true` on the executing service, so
        // this only ever silences a default that could not be honoured: the
        // terminal edge such a wait would observe is the join of the very thread
        // that is waiting, so it could only ever report `Interrupted`.
        //
        // The test is the **family**, not the name (ADR-0047 decision #8): running
        // as `bosse.2`, an `afkd_stop bosse` fans out over a family that contains
        // `bosse.2`, so a default `wait true` would park this thread on its own
        // join. The vacuity is the same one, reached through the base name.
        let targets_self = targets_self(ctx, &name, family);
        let command = control_of(action, name.clone());
        if !wait.unwrap_or(!targets_self) {
            // One `OK` line, not a `RUN`/`OK` pair: the step has no duration to
            // bracket — it hands the command off and returns.
            self.narrate(ctx, "OK", &format!("{keyword} {name} (queued)"));
            if family {
                ctx.control.send_family(command);
            } else {
                ctx.control.send(command);
            }
            return None;
        }
        // A waiting step narrates once, when it resolves — there is nothing to
        // report until then. A detached handle has no supervisor to answer, so the
        // command is `Undelivered` and the step proceeds (`ControlHandle`'s
        // "inert, never fatal" contract).
        let sent = if family {
            ctx.control.send_family_awaiting(command, &ctx.stop)
        } else {
            ctx.control.send_awaiting(command, &ctx.stop)
        };
        let outcome = match sent {
            Some(waiter) => waiter.wait(self.clock, &ctx.stop, timeout),
            None => LifecycleOutcome::Undelivered,
        };
        let verdict = match outcome {
            LifecycleOutcome::Completed => "completed",
            LifecycleOutcome::NoOp => "no-op",
            LifecycleOutcome::Superseded => "superseded",
            LifecycleOutcome::Interrupted => "stopping",
            LifecycleOutcome::Undelivered => "not delivered",
            // The one outcome that fails the step. Every other outcome proceeds:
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
            // The other outcome that fails the step: a quitting daemon refused it.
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

    /// Run an `in_parallel` block: each direct child step is one concurrent
    /// branch, joined fail-fast (ADR-0009 §4/§8).
    ///
    /// A `std::thread::scope` + `scope.spawn` + join shape, fanning *steps within a
    /// run*. (Triggers themselves are strictly serial — one unit at a time — so this
    /// step is the only fan-out left in the engine.) `scope` lets each branch borrow
    /// the interpreter's seams and the per-branch context without `Arc`; the
    /// `Worker`/`Clock` seams are `Sync` for exactly this.
    ///
    /// **Outcome.** All branches `Proceed` (a branch `Break` — only reachable via
    /// a `run_workflow` body, never a lexical `break`, which is a load-time error
    /// §5 — counts as non-faulting) ⇒ `Proceed`. The **first** branch to `Fault`
    /// becomes the block's signal; the remaining branches are cancelled
    /// cooperatively and the block still joins every one. First fault wins; the
    /// near-simultaneous losers' messages are dropped (ADR-0009 §11, accepted).
    ///
    /// **Cooperative cancellation.** Branches run under a *scoped child* of the
    /// run's stop ([`StopToken::child`]). On the first fault the block flips that
    /// child, so a sibling parked in an interruptible `sleep`/wait wakes and winds
    /// down rather than being abandoned mid-write. The child is *linked* to the
    /// run stop, so a graceful-shutdown flip on `ctx.stop` ALSO propagates into the
    /// branches. The hard-kill path is untouched: a second interrupt still drives
    /// `ProcessGroups::kill_all` over every spawn (§4).
    fn run_in_parallel(&self, body: &[Step], ctx: &RunContext) -> Flow {
        // The scoped child every branch runs under: flipped on the first fault to
        // cancel siblings, and flipped automatically if the run's stop flips.
        let child_stop = ctx.stop.child();
        let branch_ctx = ctx.clone().with_stop(child_stop.clone());

        // Each branch reports its flow as it finishes; the coordinator flips the
        // child on the first fault so the rest wind down while still in flight.
        let (tx, rx) = mpsc::channel::<Flow>();
        std::thread::scope(|scope| {
            for step in body {
                let tx = tx.clone();
                let branch_ctx = &branch_ctx;
                scope.spawn(move || {
                    // The receiver is always alive until every branch is joined, so
                    // the send only fails if the coordinator already hung up — which
                    // it does not until it has received one reply per branch.
                    let _ = tx.send(self.step_flow(step, branch_ctx));
                });
            }
            // Drop our own sender so only the branches' clones remain (tidy; the
            // count below, not disconnection, governs the receive loop).
            drop(tx);

            // Collect exactly one reply per branch. The first fault is kept and
            // cancels the remaining branches; later faults are dropped (§11). Every
            // branch's cost is summed regardless of which signal it carried.
            let mut first_fault: Option<Signal> = None;
            let mut cost = 0.0;
            let mut turns = None;
            let mut tokens = None;
            for _ in 0..body.len() {
                match rx.recv() {
                    Ok(flow) => {
                        cost += flow.cost;
                        turns = add_opt(turns, flow.turns);
                        tokens = add_opt(tokens, flow.tokens);
                        if let Signal::Fault(reason) = flow.signal {
                            if first_fault.is_none() {
                                first_fault = Some(Signal::Fault(reason));
                                // Cooperatively cancel the siblings still running.
                                child_stop.stop();
                            }
                        }
                    }
                    // Unreachable: a branch panic drops its sender, but the scope
                    // re-raises the panic on join, so we never see a short count.
                    Err(_) => break,
                }
            }
            Flow {
                signal: first_fault.unwrap_or(Signal::Proceed),
                cost,
                turns,
                tokens,
                node_status: None,
                node_elapsed: None,
                node_out: None,
            }
        })
    }

    /// Run one filesystem predicate step (`path_exists`/`is_file`/`is_dir`): narrate
    /// `[RUN]`, `probe` the resolved path, then narrate the timed `[OK]` or the
    /// `[ERR] … ({miss})` and fault with `fault`.
    ///
    /// A false probe FAULTS; the `[ERR]` tag reflects the step's own outcome,
    /// independent of the fault. The wording names what the predicate *wanted*, not
    /// what it found, because one [`FileSystem`] call cannot tell an absent path
    /// from a wrong-kind one: `is_file` on a directory *and* on nothing at all both
    /// read `not a file`. `path_exists` is the step that says `not found`.
    fn predicate_flow(
        &self,
        ctx: &RunContext,
        keyword: &str,
        path: &str,
        miss: &str,
        fault: String,
        probe: impl FnOnce(&dyn FileSystem, &Path) -> bool,
    ) -> Flow {
        let resolved = ctx.resolve_path(path);
        self.narrate(ctx, "RUN", &format!("{keyword} {path}"));
        let start = self.clock.now();
        let holds = probe(self.fs, &resolved);
        let dur = self.clock.now().saturating_duration_since(start);
        if holds {
            self.narrate(
                ctx,
                "OK",
                &format!("{keyword} {path} ({})", narrate::format_duration(dur)),
            );
            Flow::proceed().timed(dur)
        } else {
            self.narrate(ctx, "ERR", &format!("{keyword} {path} ({miss})"));
            Flow::of(Signal::Fault(fault)).timed(dur)
        }
    }

    /// Run a `run_cmd` command line, optionally bounded by a per-command deadline
    /// (ADR-0037).
    ///
    /// `None` ⇒ the command runs to completion through the existing direct
    /// [`CommandRunner::run`] call (no thread, no race, no `kill_group`) —
    /// byte-for-byte today's behaviour. `Some(dur)` ⇒ the call is raced on a scoped
    /// thread exactly as [`Self::run_within_deadline`] races a worker: on expiry the
    /// run's process group is torn down through the [`ProcessGroups`] seam (keyed by
    /// `run_token`) and the command is reported as a signalled
    /// [`CommandStatus`](CommandStatus::signalled) (terminated, not a clean exit), so the
    /// step faults. The scope joins the runner thread on the way out, so the killed child
    /// is always reaped before return.
    ///
    /// Returns the runner's full [`CommandOutcome`] on the completed path (untimed or
    /// within-deadline); on a timeout or a runner-thread panic it synthesises a signalled
    /// outcome with no output (`Lines(0)`) and, for a timeout, the deadline as its span.
    fn run_cmd_within_deadline(
        &self,
        cmd: &str,
        ctx: &RunContext,
        timeout: Option<Duration>,
    ) -> CommandOutcome {
        let Some(dur) = timeout else {
            return self.commands.run(cmd, None, ctx);
        };
        let commands = self.commands;
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                // The receiver may already be gone (a deadline cut the run
                // short); the send then simply fails and is dropped.
                let _ = tx.send(commands.run(cmd, None, ctx));
            });
            match rx.recv_timeout(dur) {
                Ok(outcome) => outcome,
                Err(RecvTimeoutError::Timeout) => {
                    self.process.kill_group(ctx.run_token.as_str());
                    // The scope joins the runner thread on the way out, so the
                    // group the kill targets is reaped before we return. The node
                    // closes `Killed` with the deadline as its span and no output.
                    CommandOutcome {
                        status: CommandStatus::signalled(),
                        elapsed: dur,
                        out: OutSize::Lines(0),
                    }
                }
                // The runner thread panicked, dropping its sender: treat as a
                // failed (signalled) command rather than masking the fault.
                Err(RecvTimeoutError::Disconnected) => CommandOutcome {
                    status: CommandStatus::signalled(),
                    elapsed: Duration::ZERO,
                    out: OutSize::Lines(0),
                },
            }
        })
    }

    /// Run a [`Worker`] against `task`, bounded by the agent's `timeout`.
    ///
    /// The worker call runs on a scoped thread so a hung or misbehaving provider
    /// cannot outlive its deadline; on expiry the run's process group is killed
    /// through the [`ProcessGroups`] seam (which reaches the provider's tracked
    /// children, keyed by `run_token`) and the run is reported as
    /// [`RunOutcome::CutShort`]. The scope joins the worker thread before
    /// returning, so the killed child is always reaped (ADR-0006 OQ1).
    fn run_within_deadline(
        &self,
        task: &WorkerTask,
        timeout: Duration,
        run_token: &str,
    ) -> Result<RunOutcome, WorkerError> {
        let worker = self.worker;
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                // The receiver may already be gone (a deadline cut the run
                // short); the send then simply fails and is dropped.
                let _ = tx.send(worker.run(task));
            });
            match rx.recv_timeout(timeout) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => {
                    self.process.kill_group(run_token);
                    // The scope joins the worker thread on the way out, so the
                    // group the kill targets is reaped before we return.
                    Ok(RunOutcome::CutShort)
                }
                Err(RecvTimeoutError::Disconnected) => Ok(RunOutcome::NoReply),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandStatus, NoopPluginCommands};
    use crate::context::{RunToken, ENV_SCRATCH_DIR};
    use crate::control::ControlScope;
    use crate::sync::StopToken;
    use crate::testutil::{
        agent, FakeClock, MockCommands, MockFs, MockPluginCommands, MockProcessGroups,
        MockWorktrees, Tick,
    };
    use crate::trace::{TraceEvent, TraceHandle, TraceSink};
    use crate::worker::MockWorker;
    use afkd_config::{AgentOverride, Prompt, SettingsEntry, SettingsTree, SettingsValue};

    fn ctx() -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
    }

    /// A command-step prop bag carrying one boolean, e.g. `{ force true }`
    /// (ADR-0033) — assembled directly, as the grammar would store it.
    fn bool_props(key: &str, value: bool) -> SettingsTree {
        SettingsTree::from_entries(vec![SettingsEntry {
            key: key.into(),
            line: 0,
            value: Some(SettingsValue::Scalar(
                if value { "true" } else { "false" }.into(),
            )),
            block: None,
        }])
    }

    /// The `{ force true }` bag.
    fn force_props() -> SettingsTree {
        bool_props("force", true)
    }

    /// A single-command guard leaf.
    fn leaf(step: Step) -> Guard {
        Guard::Cmd(Box::new(step))
    }

    /// An `if` whose guard is the `run_cmd` command `cmd` (no timeout) — a
    /// command guard (ADR-0033 §2).
    fn if_cmd(cmd: &str, body: Vec<Step>) -> Step {
        Step::If {
            guard: leaf(Step::RunCmd {
                cmd: cmd.into(),
                timeout: None,
                detached: false,
            }),
            body,
            else_body: vec![],
        }
    }

    /// A `run_agent NAME` step carrying only a call-site prompt (no retuning).
    fn run_agent(name: &str, prompt: Prompt) -> Step {
        Step::RunAgent {
            name: name.into(),
            over: AgentOverride {
                prompt,
                ..Default::default()
            },
        }
    }

    // ---- resolve_prompt -----------------------------------------------------

    #[test]
    fn inline_prompt_reaches_agent_verbatim() {
        // `.afkd` is a literal runtime path, not a scratch shorthand: an inline
        // prompt mentioning it reaches the agent UNCHANGED (no scratch rewrite).
        let fs = MockFs::new();
        let prompt = Prompt::Inline("see .afkd/plan.md".into());
        assert_eq!(
            resolve_prompt(&prompt, &ctx(), &fs),
            Ok("see .afkd/plan.md".into())
        );
    }

    #[test]
    fn file_prompt_reads_resolved_path() {
        let fs = MockFs::new();
        fs.put("/work/prompt.txt", "from file");
        let prompt = Prompt::File("prompt.txt".into());
        assert_eq!(resolve_prompt(&prompt, &ctx(), &fs), Ok("from file".into()));
    }

    #[test]
    fn unreadable_file_prompt_faults() {
        // A file prompt whose read fails surfaces an `Err` naming the RESOLVED
        // path, not a silent empty prompt.
        let fs = MockFs::new();
        let prompt = Prompt::File("missing.txt".into());
        let err = resolve_prompt(&prompt, &ctx(), &fs).expect_err("missing file must fault");
        assert!(err.contains("/work/missing.txt"), "{err}");
    }

    #[test]
    fn empty_file_prompt_resolves_empty() {
        // The fix keys on the read's `Err`, not on emptiness: a successful read
        // of an empty file resolves to an empty prompt without faulting.
        let fs = MockFs::new();
        fs.put("/work/empty.txt", "");
        let prompt = Prompt::File("empty.txt".into());
        assert_eq!(resolve_prompt(&prompt, &ctx(), &fs), Ok(String::new()));
    }

    #[test]
    fn empty_prompt_is_empty() {
        let fs = MockFs::new();
        assert_eq!(
            resolve_prompt(&Prompt::Empty, &ctx(), &fs),
            Ok(String::new())
        );
    }

    /// Assemble an interpreter from borrowed parts in one place.
    struct Parts {
        worker: MockWorker,
        commands: MockCommands,
        plugin_commands: MockPluginCommands,
        fs: MockFs,
        worktrees: MockWorktrees,
        process: MockProcessGroups,
        clock: FakeClock,
        workflows: Vec<Workflow>,
        agents: Vec<Agent>,
        sandboxes: Vec<(String, SandboxPolicy)>,
        skill_prep: SkillPrep,
    }

    impl Parts {
        /// An empty clock script: every `wait` yields `Tick::UntilStop`, which blocks
        /// until the stop flips. Fine for the steps that never wait; the ones that do
        /// (`sleep`, an awaited lifecycle step) script their own ticks via
        /// [`Parts::with_ticks`].
        fn new() -> Self {
            Self::with_ticks([])
        }

        fn with_ticks(ticks: impl IntoIterator<Item = Tick>) -> Self {
            Self {
                worker: MockWorker::new(),
                commands: MockCommands::new(),
                plugin_commands: MockPluginCommands::new(),
                fs: MockFs::new(),
                worktrees: MockWorktrees::new(),
                process: MockProcessGroups::new(),
                clock: FakeClock::new(ticks),
                workflows: Vec::new(),
                agents: Vec::new(),
                sandboxes: Vec::new(),
                // Empty by default: no roots, no kinds ⇒ skill linking is a no-op,
                // so the existing step tests behave exactly as before (ADR-0017).
                skill_prep: SkillPrep::default(),
            }
        }

        fn interp(&self) -> Interpreter<'_> {
            Interpreter::new(
                &self.worker,
                &self.commands,
                &self.plugin_commands,
                &self.fs,
                &self.worktrees,
                &self.workflows,
                &self.agents,
                &self.process,
                &self.clock,
                &self.sandboxes,
                &self.skill_prep,
            )
        }

        fn run(&self, steps: &[Step]) -> Signal {
            self.interp().run(steps, &ctx())
        }

        /// Drive `steps` against a caller-supplied context — for the late-bind tests,
        /// which need one carrying a run's actual `extra_env`.
        fn run_in(&self, steps: &[Step], c: &RunContext) -> Signal {
            self.interp().run(steps, c)
        }

        /// Drive `steps` through the interpreter against a context carrying a
        /// recording narration channel, returning every captured narration line (each
        /// still wearing the `[svc] ` prefix `CapturedOutput::emit` frames it with).
        /// The service-log overhaul's interpreter tests assert over these.
        fn narrated(&self, steps: &[Step]) -> Vec<String> {
            let captured = crate::testutil::RecordingSink::shared();
            let narration = crate::log::CapturedOutput {
                sink: std::sync::Arc::clone(&captured) as std::sync::Arc<dyn crate::log::LogSink>,
                prefix: std::sync::Arc::from(&b"[svc] "[..]),
                node: None,
            };
            let c = ctx().with_narration(Some(narration));
            self.interp().run(steps, &c);
            captured.trimmed()
        }

        /// Drive `steps` through the interpreter against a context carrying a recording
        /// [`TraceSink`], returning every emitted [`TraceEvent`] — so a test can inspect
        /// the `Closed` a step's node carries (its status/duration/output size).
        fn traced(&self, steps: &[Step]) -> Vec<TraceEvent> {
            let rec = std::sync::Arc::new(RecordingTrace(std::sync::Mutex::new(Vec::new())));
            let c = ctx().with_trace(TraceHandle::new(
                std::sync::Arc::clone(&rec) as std::sync::Arc<dyn TraceSink>,
                "svc",
                std::sync::Arc::new(crate::logclock::EpochLogClock),
            ));
            self.interp().run(steps, &c);
            let events = rec.0.lock().unwrap_or_else(|p| p.into_inner());
            events.clone()
        }
    }

    /// A recording [`TraceSink`] for the plumbing tests: every emitted event lands in a
    /// shared `Vec` so a test can assert the `Cmd` node's `Closed` outcome.
    struct RecordingTrace(std::sync::Mutex<Vec<TraceEvent>>);
    impl TraceSink for RecordingTrace {
        fn emit(&self, ev: TraceEvent) {
            self.0.lock().unwrap_or_else(|p| p.into_inner()).push(ev);
        }
    }

    /// The single `Closed` event in `events` (the plumbing tests run one bracketed step),
    /// destructured to its status and output size.
    fn only_close(events: &[TraceEvent]) -> (NodeStatus, Option<OutSize>) {
        let closes: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Closed { status, out, .. } => Some((*status, *out)),
                _ => None,
            })
            .collect();
        assert_eq!(closes.len(), 1, "expected exactly one Closed: {events:?}");
        closes[0]
    }

    // ---- the stop and clock seams (ADR-0009 §8) -----------------------------

    #[test]
    fn interpreter_holds_the_injected_clock_seam() {
        // Prove a FakeClock is injectable and reachable as an interpreter seam,
        // the one a `sleep` step calls `Clock::wait` on. Driving it here (an
        // exhausted FakeClock blocks until stop, returning Interrupted) shows the
        // held seam is the one the interpreter waits on.
        use crate::clock::WaitOutcome;
        let p = Parts::new();
        let interp = p.interp();
        let stop = StopToken::new();
        stop.stop();
        assert_eq!(
            interp.clock().wait(Duration::from_secs(3600), &stop),
            WaitOutcome::Interrupted
        );
    }

    // ---- observer breadcrumbs (ADR-0024) ------------------------------------

    #[test]
    fn step_entered_breadcrumbs_flow_through_the_context_handle() {
        // A body `[in_worktree { run_agent coder }]` run against a context carrying
        // a RecordingReporter emits `in_worktree` then `▶ coder` breadcrumbs, in
        // order — proving the interpreter reads `ctx.report`. NB this hands the
        // reporter via a hand-built context, so it does NOT exercise the system
        // `context_for` carry-forward; the system integration test (§2f) does.
        use crate::report::ReportHandle;
        use crate::testutil::RecordingReporter;
        use std::sync::Arc;
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::finished());
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let c = ctx().with_report(ReportHandle::new(reporter, "svc"));
        let signal = p.interp().run(
            &[Step::InWorktree {
                rev: "main".into(),
                body: vec![run_agent("coder", Prompt::Empty)],
            }],
            &c,
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "step:svc:in_worktree".to_string(),
                "step:svc:▶ coder".to_string()
            ],
        );
    }

    // ---- run_agent ----------------------------------------------------------

    #[test]
    fn run_agent_finished_proceeds() {
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        p.worker.push(RunOutcome::finished());
        let step = run_agent("planner", Prompt::Inline("hi".into()));
        assert_eq!(p.run(&[step]), Signal::Proceed);
    }

    #[test]
    fn run_agent_non_finished_outcomes_fault() {
        for outcome in [
            RunOutcome::Unfinished,
            RunOutcome::NoReply,
            RunOutcome::CutShort,
            RunOutcome::Abandoned { pending: 1 },
        ] {
            let mut p = Parts::new();
            p.agents.push(agent("planner"));
            p.worker.push(outcome.clone());
            let step = run_agent("planner", Prompt::Empty);
            assert!(matches!(p.run(&[step]), Signal::Fault(_)), "{outcome:?}");
        }
    }

    #[test]
    fn run_agent_unknown_agent_faults() {
        // As `run_workflow_unknown_faults`: `validate` resolves the name at load, so
        // this backstop is unreachable from a loaded config but still pinned.
        let p = Parts::new();
        let step = run_agent("ghost", Prompt::Empty);
        let Signal::Fault(msg) = p.run(&[step]) else {
            panic!("expected a fault");
        };
        assert!(msg.contains("unknown agent"), "{msg}");
    }

    #[test]
    fn run_agent_with_unreadable_prompt_file_faults_without_invoking_worker() {
        // The prompt is resolved before the worker is built, so an unreadable
        // prompt_file faults at resolution and never reaches the worker. The
        // un-scripted MockWorker proves it: had the step invoked the worker with
        // an empty prompt, it would fault with the exhausted message instead of
        // the resolved path.
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let step = run_agent("planner", Prompt::File("missing.txt".into()));
        let Signal::Fault(msg) = p.run(&[step]) else {
            panic!("expected a fault");
        };
        assert!(msg.contains("/work/missing.txt"), "{msg}");
    }

    #[test]
    fn run_agent_deadline_cuts_short_and_kills_the_group() {
        // A worker that blocks past the agent's deadline (and would otherwise
        // report success): the engine must cut it short, not wait it out.
        struct SlowWorker;
        // No host dependency ⇒ it does not implement `DeclaresHostNeeds` (the
        // standalone readiness trait is decoupled from `Worker`, ADR-0014 §7).
        impl Worker for SlowWorker {
            fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                // A duration fixture, not a sequencer: it orders no two threads. The
                // assertion is only that the 20ms deadline fired, and host load can only
                // lengthen this block — never shorten it — so it cannot pass for the
                // wrong reason nor red for a cosmetic one.
                std::thread::sleep(Duration::from_millis(200));
                Ok(RunOutcome::finished())
            }
        }

        let worker = SlowWorker;
        let commands = MockCommands::new();
        let fs = MockFs::new();
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![Agent {
            name: "slow".into(),
            namespace: String::new(),
            line: 1,
            worker_kind: "test-worker".into(),
            // Far shorter than the worker's block, so the deadline always fires.
            timeout: Duration::from_millis(20),
            skills: Vec::new(),
            settings: Default::default(),
            plugin_settings: Vec::new(),
        }];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let signal = interp.run(&[run_agent("slow", Prompt::Empty)], &ctx());

        // CutShort is not Finished, so the step faults; the run's group was the
        // one cut short, keyed by the run token.
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(process.killed_groups(), vec!["run1".to_string()]);
    }

    #[test]
    fn run_agent_stages_skills_under_scratch_and_hands_the_staging_dir() {
        // ADR-0017 Revision §1/§2/§3, ADR-0062 amendment: a resolved skill is staged
        // (by copy) FLAT under the run's scratch plugin area (never under the working
        // dir or `.claude/`), and the staged plugin dir reaches the task's
        // (vendor-blind) `skill_staging_dir`. No separate reachable/read-only grant is
        // contributed — the copy lives in already-granted scratch. A capturing worker
        // records the task.
        use std::collections::HashMap;
        use std::sync::Mutex;

        struct CapturingWorker(Mutex<Option<WorkerTask>>);
        impl Worker for CapturingWorker {
            fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                *self.0.lock().unwrap() = Some(task.clone());
                Ok(RunOutcome::finished())
            }
        }

        let worker = CapturingWorker(Mutex::new(None));
        let commands = MockCommands::new();
        let fs = MockFs::new();
        // A resolvable skill under the (only) search root.
        fs.touch("/skills-root/code/review/SKILL.md");
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![Agent {
            name: "reviewer".into(),
            namespace: String::new(),
            line: 1,
            worker_kind: "test-worker".into(),
            timeout: Duration::from_secs(3600),
            skills: vec!["code/review".into()],
            settings: Default::default(),
            plugin_settings: Vec::new(),
        }];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        // The wiring's skill-prep config: one root, the test-worker kind's opaque
        // staging subdir beneath scratch (no `.claude`/`plugin.json` in the engine).
        let mut subdirs = HashMap::new();
        subdirs.insert("test-worker".to_string(), std::path::PathBuf::from("stage"));
        let skill_prep = SkillPrep::new(vec![std::path::PathBuf::from("/skills-root")], subdirs);
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let signal = interp.run(&[run_agent("reviewer", Prompt::Empty)], &ctx());
        assert_eq!(signal, Signal::Proceed);

        // The skill was staged FLAT under <scratch>/<subdir>/skills/<flat>, NOT under
        // the working dir (the ctx scratch is /scratch/run1; `code/review` flattens).
        assert!(fs.exists(std::path::Path::new(
            "/scratch/run1/stage/skills/code-review"
        )));
        // Nothing was written under the working dir.
        assert!(!fs.exists(std::path::Path::new("/work/.claude/skills/code/review")));

        let task = worker.0.lock().unwrap().clone().expect("worker saw a task");
        // The resolved dir is NOT granted separately (ADR-0062 amendment): the copy
        // lives inside scratch, which the agent reaches, so no reachable or read-only
        // carve-out is added for it.
        let resolved = std::path::PathBuf::from("/skills-root/code/review");
        assert!(
            !task.granted_dirs.contains(&resolved),
            "{:?}",
            task.granted_dirs
        );
        assert!(
            task.read_only_carveouts.is_empty(),
            "{:?}",
            task.read_only_carveouts
        );
        // The staged plugin dir under scratch reached the task vendor-blind.
        assert_eq!(
            task.skill_staging_dir,
            Some(std::path::PathBuf::from("/scratch/run1/stage"))
        );
        // The scratch dir is NOT in the bind set — a sandbox reaches it only
        // by naming it (ADR-0011 §4.3) — but it IS in the agent-reachable set, which is
        // what keeps the skills staged under it usable on an unconfined run.
        let scratch = std::path::PathBuf::from("/scratch/run1");
        assert!(
            !task.granted_dirs.contains(&scratch),
            "{:?}",
            task.granted_dirs
        );
        assert_eq!(task.scratch_dir, Some(scratch.clone()));
        assert!(task.add_dir_paths().contains(&scratch));
    }

    #[test]
    fn run_agent_threads_the_trace_handle_and_its_own_node_as_parent() {
        // §3/§6 (ADR-0068): the `RunAgent` arm hands the provider the run's trace handle
        // and its OWN `Agent` node as the parent for any tool node the provider projects
        // (the vendor-side tool-call correlator). Proven with a capturing worker (records
        // the task) under a ctx carrying a recording `TraceSink`: the task's `trace` is
        // present and its `trace_parent` equals the `Agent` `Opened` node's id — so a
        // projected tool node nests under this agent, not at the run root.
        use std::sync::Mutex;

        struct CapturingWorker(Mutex<Option<WorkerTask>>);
        impl Worker for CapturingWorker {
            fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                *self.0.lock().unwrap() = Some(task.clone());
                Ok(RunOutcome::finished())
            }
        }

        let worker = CapturingWorker(Mutex::new(None));
        let commands = MockCommands::new();
        let fs = MockFs::new();
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![agent("planner")];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );

        let rec = std::sync::Arc::new(RecordingTrace(Mutex::new(Vec::new())));
        let c = ctx().with_trace(TraceHandle::new(
            std::sync::Arc::clone(&rec) as std::sync::Arc<dyn TraceSink>,
            "svc",
            std::sync::Arc::new(crate::logclock::EpochLogClock),
        ));
        let signal = interp.run(&[run_agent("planner", Prompt::Empty)], &c);
        assert_eq!(signal, Signal::Proceed);

        // The `Agent` node the `run_agent` bracket opened before it ran the arm.
        let events = rec.0.lock().unwrap_or_else(|p| p.into_inner());
        let agent_node = events
            .iter()
            .find_map(|e| match e {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Agent => Some(node.id),
                _ => None,
            })
            .expect("an Agent node opened");

        let task = worker.0.lock().unwrap().clone().expect("worker saw a task");
        assert!(
            task.trace.is_some(),
            "the task carries the run's trace handle"
        );
        assert_eq!(
            task.trace_parent,
            Some(agent_node),
            "the tool-node parent is the run_agent step's own Agent node"
        );
    }

    // ---- run_workflow -------------------------------------------------------

    #[test]
    fn run_workflow_runs_named_in_same_context() {
        let mut p = Parts::new();
        p.workflows.push(Workflow {
            name: "sub".into(),
            namespace: String::new(),
            line: 1,
            steps: vec![Step::RunCmd {
                cmd: "ok".into(),
                timeout: None,
                detached: false,
            }],
        });
        p.commands.push(CommandStatus::ok());
        assert_eq!(
            p.run(&[Step::RunWorkflow { name: "sub".into() }]),
            Signal::Proceed
        );
    }

    #[test]
    fn run_workflow_unknown_faults() {
        // The name is resolved by `validate` at load time, so a miss is a wiring bug
        // — unreachable from a loaded config, and pinned here because the interpreter
        // is driven directly too.
        let p = Parts::new();
        let Signal::Fault(msg) = p.run(&[Step::RunWorkflow {
            name: "ghost".into(),
        }]) else {
            panic!("expected a fault");
        };
        assert_eq!(msg, "unknown workflow 'ghost'");
    }

    #[test]
    fn run_workflow_propagates_body_fault() {
        let mut p = Parts::new();
        p.workflows.push(Workflow {
            name: "sub".into(),
            namespace: String::new(),
            line: 1,
            steps: vec![Step::RunCmd {
                cmd: "boom".into(),
                timeout: None,
                detached: false,
            }],
        });
        p.commands.push(CommandStatus::code(1));
        assert!(matches!(
            p.run(&[Step::RunWorkflow { name: "sub".into() }]),
            Signal::Fault(_)
        ));
    }

    // ---- run_cmd ------------------------------------------------------------

    #[test]
    fn run_cmd_zero_proceeds_nonzero_and_signal_fault() {
        for (status, proceed) in [
            (CommandStatus::ok(), true),
            (CommandStatus::code(2), false),
            (CommandStatus::signalled(), false),
        ] {
            let p = Parts::new();
            p.commands.push(status);
            let signal = p.run(&[Step::RunCmd {
                cmd: "go".into(),
                timeout: None,
                detached: false,
            }]);
            assert_eq!(signal == Signal::Proceed, proceed, "{status:?}");
        }
    }

    #[test]
    fn run_cmd_reaches_runner_verbatim() {
        // The command line reaches the runner exactly as written: `.afkd` is a
        // literal path, never rewritten to the scratch directory.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.run(&[Step::RunCmd {
            cmd: "cat .afkd/task.md".into(),
            timeout: None,
            detached: false,
        }]);
        assert_eq!(p.commands.seen(), vec!["cat .afkd/task.md"]);
    }

    #[test]
    fn run_cmd_preserves_literal_home_afkd_path() {
        // Regression: a user-written `~/.config/afkd/afkd.conf` must reach the command
        // runner intact — the old scratch sugar mangled it to `~//scratch/run1/…`.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.run(&[Step::RunCmd {
            cmd: "echo ~/.config/afkd/afkd.conf".into(),
            timeout: None,
            detached: false,
        }]);
        assert_eq!(p.commands.seen(), vec!["echo ~/.config/afkd/afkd.conf"]);
    }

    /// A `run_cmd` with **no** timeout is never raced — the command runs
    /// through the direct runner call, its status is observed, and no group is
    /// killed (no deadline applied), exactly as today.
    #[test]
    fn run_cmd_without_timeout_is_never_raced() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let signal = p.run(&[Step::RunCmd {
            cmd: "go".into(),
            timeout: None,
            detached: false,
        }]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(p.commands.seen(), vec!["go"]);
        assert!(p.process.killed_groups().is_empty());
    }

    /// A `run_cmd` that finishes **before** its (generous) timeout completes
    /// normally — the deadline is dropped, the real status is observed, and no
    /// group is killed. A companion with a scripted non-zero status proves the
    /// deadline does not mask a genuine failure.
    #[test]
    fn run_cmd_finishing_before_timeout_completes_normally() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[Step::RunCmd {
            cmd: "fast".into(),
            timeout: Some(Duration::from_secs(3600)),
            detached: false,
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["fast"]);
        assert!(p.process.killed_groups().is_empty());

        // The deadline never fires, so a non-zero exit still faults (not masked).
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let signal = p.run(&[Step::RunCmd {
            cmd: "fails".into(),
            timeout: Some(Duration::from_secs(3600)),
            detached: false,
        }]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert!(p.process.killed_groups().is_empty());
    }

    /// A `run_cmd` whose command outlasts its timeout is cut short — its
    /// process group is killed through the run token and the command ends
    /// signalled, so the step faults (mirrors the agent deadline race).
    #[test]
    fn run_cmd_timeout_cuts_short_and_kills_the_group() {
        // A runner that blocks well past the deadline (and would otherwise report
        // success): the engine must cut it short, not wait it out.
        struct BlockingCommands;
        impl CommandRunner for BlockingCommands {
            fn run(
                &self,
                _cmd: &str,
                _timeout: Option<Duration>,
                _ctx: &RunContext,
            ) -> CommandOutcome {
                // A duration fixture, not a sequencer: it orders no two threads. The
                // assertion is only that the 20ms deadline fired, and host load can only
                // lengthen this block — never shorten it — so it cannot pass for the
                // wrong reason nor red for a cosmetic one.
                std::thread::sleep(Duration::from_millis(200));
                CommandOutcome::ok()
            }
            fn spawn_detached(&self, _cmd: &str, _ctx: &RunContext) -> bool {
                true
            }
            fn run_shell(
                &self,
                _req: &crate::command::ShellRequest,
                _ctx: &RunContext,
            ) -> crate::command::ShellOutcome {
                crate::command::ShellOutcome::ok()
            }
        }

        let worker = MockWorker::new();
        let commands = BlockingCommands;
        let fs = MockFs::new();
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents: Vec<Agent> = Vec::new();
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let signal = interp.run(
            &[Step::RunCmd {
                cmd: "wedged".into(),
                // Far shorter than the runner's block, so the deadline always fires.
                timeout: Some(Duration::from_millis(20)),
                detached: false,
            }],
            &ctx(),
        );

        // Signalled ⇒ not succeeded ⇒ the step faults; the run's group was the one
        // cut short, keyed by the run token.
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(process.killed_groups(), vec!["run1".to_string()]);
    }

    /// ADR-0040: a detached `run_cmd` routes to `spawn_detached` (recorded on
    /// the mock's detached-only log), **not** `run` (the awaited `seen` log stays
    /// empty for it), proceeds, and does not block the sequence — a following step
    /// runs too, and its awaited command is the only one on `seen`.
    #[test]
    fn detached_run_cmd_routes_to_spawn_detached_and_does_not_block() {
        let p = Parts::new();
        let signal = p.run(&[
            Step::RunCmd {
                cmd: "vite dev".into(),
                timeout: None,
                detached: true,
            },
            Step::RunCmd {
                cmd: "after".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert_eq!(signal, Signal::Proceed);
        // The detached step took the spawn path, not the awaited one.
        assert_eq!(p.commands.detached_seen(), vec!["vite dev"]);
        // The sequence did not block on it: the following awaited step ran, and it
        // is the only command on the awaited `seen` log.
        assert_eq!(p.commands.seen(), vec!["after"]);
    }

    /// A scripted spawn failure (`push_spawn(false)`)
    /// makes the detached step fault, and a following step does not run.
    #[test]
    fn detached_run_cmd_faults_when_the_spawn_fails() {
        let p = Parts::new();
        p.commands.push_spawn(false);
        let signal = p.run(&[
            Step::RunCmd {
                cmd: "vite dev".into(),
                timeout: None,
                detached: true,
            },
            Step::RunCmd {
                cmd: "after".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(p.commands.detached_seen(), vec!["vite dev"]);
        // The fault ended the sequence: the following awaited step never ran.
        assert!(p.commands.seen().is_empty());
    }

    // ---- run_cmd trace close (ADR-0068 seam widening) ------------------------

    /// A single awaited `run_cmd` step, no timeout — the shape the close-plumbing tests
    /// bracket.
    fn run_cmd(cmd: &str) -> Step {
        Step::RunCmd {
            cmd: cmd.into(),
            timeout: None,
            detached: false,
        }
    }

    /// A successful `run_cmd` node closes `Ok`, carrying the runner's measured
    /// output size (`Lines(5)`) verbatim — the value a `JsonlTraceSink` serialises as
    /// `"out":{"Lines":5}`.
    #[test]
    fn run_cmd_node_closes_ok_with_the_runners_line_count() {
        let p = Parts::new();
        p.commands.push_outcome(CommandOutcome {
            status: CommandStatus::ok(),
            elapsed: Duration::from_millis(7),
            out: OutSize::Lines(5),
        });
        let events = p.traced(&[run_cmd("build")]);
        assert_eq!(
            only_close(&events),
            (NodeStatus::Ok, Some(OutSize::Lines(5)))
        );
        // The measured span rides through to the node too.
        assert!(events.iter().any(|ev| matches!(
            ev,
            TraceEvent::Closed { elapsed_ms, .. } if *elapsed_ms == 7
        )));
    }

    /// A `run_cmd` that exits non-zero closes `Failed` and still reports its line
    /// count — a failure does not discard the output size.
    #[test]
    fn failing_run_cmd_node_closes_failed_and_still_reports_its_count() {
        let p = Parts::new();
        p.commands.push_outcome(CommandOutcome {
            status: CommandStatus::code(1),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(2),
        });
        let events = p.traced(&[run_cmd("lint")]);
        assert_eq!(
            only_close(&events),
            (NodeStatus::Failed, Some(OutSize::Lines(2)))
        );
    }

    // --- `run_plugin` (ADR-0082, amending §3) ---------------------------------

    /// A `run_plugin` step with `props` and a 0 line — the shape every test below drives.
    fn run_plugin(name: &str, verb: &str, props: SettingsTree) -> Step {
        Step::RunPlugin {
            name: name.to_string(),
            verb: verb.to_string(),
            props,
            line: 0,
        }
    }

    /// A one-entry bag, so a test can assert the tree the seam was handed.
    fn one_setting(key: &str, value: &str) -> SettingsTree {
        SettingsTree::from_entries(vec![SettingsEntry {
            key: key.to_string(),
            line: 0,
            value: Some(SettingsValue::Scalar(value.to_string())),
            block: None,
        }])
    }

    /// The step dispatches name, verb and the whole bag to the seam, and narrates the
    /// `[RUN]`/`[OK]` pair under the `<keyword>: <operand>` shape `run_agent` uses.
    #[test]
    fn run_plugin_dispatches_the_bag_and_narrates_the_pair() {
        let p = Parts::new();
        // A wide-glyph scoped name, a wide verb, and a bag value carrying a run
        // reference — the shapes a `foo`/`bar` fixture would not exercise.
        let step = run_plugin("@媒体/linear", "記録", one_setting("text", "handled 媒体"));
        let lines = p.narrated(std::slice::from_ref(&step));
        assert_eq!(
            p.plugin_commands.seen(),
            vec![(
                "@媒体/linear".to_string(),
                "記録".to_string(),
                one_setting("text", "handled 媒体"),
            )]
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("[RUN] run_plugin: @媒体/linear 記録"))
                && lines
                    .iter()
                    .any(|l| l.contains("[OK] run_plugin: @媒体/linear 記録")),
            "{lines:?}"
        );
    }

    /// A plugin's `ok:false` faults the step with the adapter's
    /// whole sentence, the run stops there, and the node closes `Failed`.
    #[test]
    fn a_refused_run_plugin_faults_the_step_with_the_plugins_reason() {
        let p = Parts::new();
        p.plugin_commands.push(PluginCommandOutcome::Fault(
            "command `記録` on plugin `linear`: the issue is closed".to_string(),
        ));
        let body = vec![
            run_plugin("linear", "記録", SettingsTree::default()),
            Step::RunCmd {
                cmd: "after".into(),
                timeout: None,
                detached: false,
            },
        ];
        assert_eq!(
            p.run(&body),
            Signal::Fault("command `記録` on plugin `linear`: the issue is closed".to_string())
        );
        // The sequence really stopped: the step after it never ran.
        assert!(p.commands.seen().is_empty(), "{:?}", p.commands.seen());

        let p = Parts::new();
        p.plugin_commands
            .push(PluginCommandOutcome::Fault("nope".to_string()));
        assert_eq!(
            only_close(&p.traced(&[run_plugin("linear", "記録", SettingsTree::default())])).0,
            NodeStatus::Failed
        );
    }

    /// As a **leaf** the
    /// refusal is simply false, the `if` takes its else branch, and the run finishes
    /// clean. The pair is what pins "a statement faults, a guard does not".
    #[test]
    fn the_same_refusal_as_a_guard_leaf_is_false_and_faults_nothing() {
        let p = Parts::new();
        p.plugin_commands.push(PluginCommandOutcome::Fault(
            "command `記録` on plugin `linear`: the issue is closed".to_string(),
        ));
        let signal = p.run(&[Step::If {
            guard: Guard::Cmd(Box::new(run_plugin(
                "linear",
                "記録",
                SettingsTree::default(),
            ))),
            body: vec![Step::RunCmd {
                cmd: "then".into(),
                timeout: None,
                detached: false,
            }],
            else_body: vec![Step::RunCmd {
                cmd: "else".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["else".to_string()]);
    }

    /// The bag late-binds: a `@{run:…}` in a value reaches the seam **resolved**, which is
    /// the whole reason this one command step binds its bag at all. Nested blocks and list
    /// atoms bind too, so a `[[command.block]]` value is not a blind spot.
    #[test]
    fn a_run_plugin_bag_reaches_the_seam_late_bound() {
        let p = Parts::new();
        let props = SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "text".into(),
                line: 0,
                value: Some(SettingsValue::Scalar("ran in @{run:name}".into())),
                block: None,
            },
            SettingsEntry {
                key: "paths".into(),
                line: 0,
                value: Some(SettingsValue::List(vec![
                    "@{run:scratch_dir}/a".into(),
                    "plain".into(),
                ])),
                block: None,
            },
            SettingsEntry {
                key: "move_to".into(),
                line: 0,
                value: None,
                block: Some(one_setting("at", "@{run:name}")),
            },
        ]);
        let c = ctx();
        p.run_in(&[run_plugin("linear", "記録", props)], &c);
        let (_, _, seen) = p.plugin_commands.seen().remove(0);
        assert_eq!(seen.opt_scalar("text"), Some("ran in run1"));
        assert_eq!(
            seen.entries()[1].value,
            Some(SettingsValue::List(vec![
                format!("{}/a", c.scratch_dir.display()),
                "plain".to_string(),
            ]))
        );
        assert_eq!(
            seen.entries()[2]
                .block
                .as_ref()
                .and_then(|b| b.opt_scalar("at")),
            Some("run1")
        );
    }

    /// An interpreter built with no plugin
    /// adapter **faults** rather than silently succeeding a step it could not have run.
    #[test]
    fn the_unwired_plugin_seam_faults_naming_the_plugin() {
        let outcome = crate::command::NoopPluginCommands.run(
            "linear",
            "記録",
            &SettingsTree::default(),
            &ctx(),
        );
        let PluginCommandOutcome::Fault(sentence) = outcome else {
            panic!("an unavailable seam must not succeed");
        };
        assert!(
            sentence.contains("linear") && sentence.contains("記録"),
            "{sentence}"
        );
    }

    /// A signalled `run_cmd` closes `Killed` (not a plain `Failed`), still carrying
    /// its count.
    #[test]
    fn signalled_run_cmd_node_closes_killed() {
        let p = Parts::new();
        p.commands.push_outcome(CommandOutcome {
            status: CommandStatus::signalled(),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(1),
        });
        let events = p.traced(&[run_cmd("wedged")]);
        assert_eq!(
            only_close(&events),
            (NodeStatus::Killed, Some(OutSize::Lines(1)))
        );
    }

    /// A detached `run_cmd` node closes `Ok` with `out: None` — its pipes are never
    /// drained, so there is no count to report (a `Cmd`'s `None` renders as a real `0 ln` in
    /// the rail, indistinguishable from a command that ran and was silent).
    #[test]
    fn detached_run_cmd_node_closes_ok_with_no_output() {
        let p = Parts::new();
        let events = p.traced(&[Step::RunCmd {
            cmd: "vite dev".into(),
            timeout: None,
            detached: true,
        }]);
        assert_eq!(only_close(&events), (NodeStatus::Ok, None));
    }

    // ---- path_exists / is_file / is_dir / delete_file ------------------------

    /// The predicate triad's reason to exist: `path_exists` is kind-blind, so it
    /// proceeds on a regular file *and* on a directory, and faults only when
    /// nothing is there. Neither half of the old `file_exists`/`dir_exists` pair
    /// could express this — each welded existence onto one kind.
    #[test]
    fn path_exists_proceeds_for_a_file_or_a_dir_and_faults_when_absent() {
        let p = Parts::new();
        p.fs.touch("/work/here.txt");
        p.fs.mkdir("/work/adir");
        for path in ["here.txt", "adir"] {
            assert_eq!(
                p.run(&[Step::PathExists { path: path.into() }]),
                Signal::Proceed,
                "path_exists {path}"
            );
        }
        assert!(matches!(
            p.run(&[Step::PathExists {
                path: "gone".into()
            }]),
            Signal::Fault(_)
        ));
    }

    #[test]
    fn is_file_present_proceeds_absent_or_dir_faults() {
        let p = Parts::new();
        p.fs.touch("/work/here.txt");
        assert_eq!(
            p.run(&[Step::IsFile {
                path: "here.txt".into()
            }]),
            Signal::Proceed
        );
        assert!(matches!(
            p.run(&[Step::IsFile {
                path: "gone.txt".into()
            }]),
            Signal::Fault(_)
        ));
        // The file-only flip: a directory is not a regular file, so `is_file`
        // now faults on it (regression lock for the `exists` → `is_file` swap).
        p.fs.mkdir("/work/adir");
        assert!(matches!(
            p.run(&[Step::IsFile {
                path: "adir".into()
            }]),
            Signal::Fault(_)
        ));
    }

    /// The run-time guard for "afkd expands nothing in `$`" (ADR-0057 reverted):
    /// a `$VAR` in a path operand is never expanded at any pass. `is_file
    /// "$AFKD_SCRATCH_DIR/plan.ok"` resolves the operand **literally** — anchored
    /// to the work dir as the four-token component `$AFKD_SCRATCH_DIR/plan.ok` —
    /// so it proceeds only against the file at that literal path, never against
    /// one under the expanded scratch dir. A future "expand `$` everywhere" pass
    /// MUST make this fail loudly.
    #[test]
    fn is_file_never_expands_a_dollar_var_in_the_operand() {
        let p = Parts::new();
        // The file lives at the LITERAL path, `$` and all.
        p.fs.touch("/work/$AFKD_SCRATCH_DIR/plan.ok");
        assert_eq!(
            p.run(&[Step::IsFile {
                path: "$AFKD_SCRATCH_DIR/plan.ok".into()
            }]),
            Signal::Proceed
        );
        // And nothing exists under an expanded scratch dir, so had the operand
        // been expanded this predicate would have to fault.
    }

    #[test]
    fn is_dir_present_proceeds_absent_or_file_faults() {
        let p = Parts::new();
        p.fs.mkdir("/work/adir");
        assert_eq!(
            p.run(&[Step::IsDir {
                path: "adir".into()
            }]),
            Signal::Proceed
        );
        // Missing path faults.
        assert!(matches!(
            p.run(&[Step::IsDir {
                path: "gone".into()
            }]),
            Signal::Fault(_)
        ));
        // A regular file is not a directory, so `is_dir` faults on it.
        p.fs.touch("/work/here.txt");
        assert!(matches!(
            p.run(&[Step::IsDir {
                path: "here.txt".into()
            }]),
            Signal::Fault(_)
        ));
    }

    /// The `delete_file` strict flip — bare delete of an absent target now
    /// **faults** (was always-proceed). The attempt is still recorded.
    #[test]
    fn delete_file_bare_absent_faults() {
        let p = Parts::new();
        assert!(matches!(
            p.run(&[Step::DeleteFile {
                path: "gone.txt".into(),
                props: SettingsTree::default(),
            }]),
            Signal::Fault(_)
        ));
        assert_eq!(
            p.fs.deleted(),
            vec![std::path::PathBuf::from("/work/gone.txt")]
        );
    }

    /// `{ force true }` restores the best-effort no-op-on-absent reading —
    /// the delete of an absent target proceeds (and is recorded).
    #[test]
    fn delete_file_force_absent_proceeds() {
        let p = Parts::new();
        assert_eq!(
            p.run(&[Step::DeleteFile {
                path: "gone.txt".into(),
                props: force_props(),
            }]),
            Signal::Proceed
        );
        assert_eq!(
            p.fs.deleted(),
            vec![std::path::PathBuf::from("/work/gone.txt")]
        );
    }

    /// `delete_file` is files-only — a directory at the path faults, even
    /// under `force` (which ignores absence, not a wrong-kind target).
    #[test]
    fn delete_file_on_a_directory_faults() {
        let p = Parts::new();
        p.fs.mkdir("/work/adir");
        assert!(matches!(
            p.run(&[Step::DeleteFile {
                path: "adir".into(),
                props: force_props(),
            }]),
            Signal::Fault(_)
        ));
    }

    /// A present file is removed and the step proceeds.
    #[test]
    fn delete_file_present_is_removed_and_proceeds() {
        let p = Parts::new();
        p.fs.touch("/work/here.txt");
        assert_eq!(
            p.run(&[Step::DeleteFile {
                path: "here.txt".into(),
                props: SettingsTree::default(),
            }]),
            Signal::Proceed
        );
        assert!(!p.fs.exists(std::path::Path::new("/work/here.txt")));
    }

    // ---- delete_dir (ADR-0033 §6) -------------------------------------------

    fn delete_dir(path: &str, props: SettingsTree) -> Step {
        Step::DeleteDir {
            path: path.into(),
            props,
        }
    }

    /// A bare `delete_dir` removes an **empty** directory and proceeds.
    #[test]
    fn delete_dir_empty_is_removed() {
        let p = Parts::new();
        p.fs.mkdir("/work/d");
        assert_eq!(
            p.run(&[delete_dir("d", SettingsTree::default())]),
            Signal::Proceed
        );
        assert!(!p.fs.exists(std::path::Path::new("/work/d")));
    }

    /// A bare `delete_dir` on a **non-empty** directory faults (`rmdir`).
    #[test]
    fn delete_dir_non_empty_bare_faults() {
        let p = Parts::new();
        p.fs.mkdir("/work/d");
        p.fs.touch("/work/d/child");
        assert!(matches!(
            p.run(&[delete_dir("d", SettingsTree::default())]),
            Signal::Fault(_)
        ));
        assert!(p.fs.exists(std::path::Path::new("/work/d")), "not removed");
    }

    /// `recurse true` removes a non-empty tree and proceeds.
    #[test]
    fn delete_dir_non_empty_recurse_proceeds() {
        let p = Parts::new();
        p.fs.mkdir("/work/d");
        p.fs.touch("/work/d/child");
        assert_eq!(
            p.run(&[delete_dir("d", bool_props("recurse", true))]),
            Signal::Proceed
        );
        assert!(!p.fs.exists(std::path::Path::new("/work/d")));
        assert!(!p.fs.exists(std::path::Path::new("/work/d/child")));
    }

    /// A bare `delete_dir` on an absent target faults; `force true` no-ops.
    #[test]
    fn delete_dir_absent_bare_faults_force_proceeds() {
        let p = Parts::new();
        assert!(matches!(
            p.run(&[delete_dir("gone", SettingsTree::default())]),
            Signal::Fault(_)
        ));
        assert_eq!(p.run(&[delete_dir("gone", force_props())]), Signal::Proceed);
    }

    /// A file at the path is not a directory — `delete_dir` faults.
    #[test]
    fn delete_dir_on_a_file_faults() {
        let p = Parts::new();
        p.fs.touch("/work/f");
        assert!(matches!(
            p.run(&[delete_dir("f", force_props())]),
            Signal::Fault(_)
        ));
    }

    // ---- create_dir (ADR-0033 §6) -------------------------------------------

    fn create_dir(path: &str, props: SettingsTree) -> Step {
        Step::CreateDir {
            path: path.into(),
            props,
        }
    }

    /// A bare `create_dir` with its parent present creates the directory.
    #[test]
    fn create_dir_parent_present_is_created() {
        let p = Parts::new();
        p.fs.mkdir("/work");
        assert_eq!(
            p.run(&[create_dir("new", SettingsTree::default())]),
            Signal::Proceed
        );
        assert!(p.fs.is_dir(std::path::Path::new("/work/new")));
    }

    /// A bare `create_dir` faults when a parent is missing (strict `mkdir`).
    #[test]
    fn create_dir_parent_missing_bare_faults() {
        let p = Parts::new();
        // `/work` is not seeded as a dir, so the parent of `new` is missing.
        assert!(matches!(
            p.run(&[create_dir("new", SettingsTree::default())]),
            Signal::Fault(_)
        ));
    }

    /// A bare `create_dir` faults when the target already exists.
    #[test]
    fn create_dir_already_exists_bare_faults() {
        let p = Parts::new();
        p.fs.mkdir("/work");
        p.fs.mkdir("/work/d");
        assert!(matches!(
            p.run(&[create_dir("d", SettingsTree::default())]),
            Signal::Fault(_)
        ));
    }

    /// `create_parents true` is idempotent over an existing directory.
    #[test]
    fn create_dir_create_parents_existing_dir_proceeds() {
        let p = Parts::new();
        p.fs.mkdir("/work/d");
        assert_eq!(
            p.run(&[create_dir("d", bool_props("create_parents", true))]),
            Signal::Proceed
        );
    }

    /// `create_parents true` creates missing parents (`mkdir -p`).
    #[test]
    fn create_dir_create_parents_parent_missing_proceeds() {
        let p = Parts::new();
        assert_eq!(
            p.run(&[create_dir("a/b/c", bool_props("create_parents", true))]),
            Signal::Proceed
        );
        assert!(p.fs.is_dir(std::path::Path::new("/work/a/b/c")));
    }

    /// `create_parents` idempotency applies only to an existing **directory**
    /// — an existing **file** at the path still faults.
    #[test]
    fn create_dir_create_parents_existing_file_faults() {
        let p = Parts::new();
        p.fs.touch("/work/f");
        assert!(matches!(
            p.run(&[create_dir("f", bool_props("create_parents", true))]),
            Signal::Fault(_)
        ));
    }

    // ---- break / sequencing -------------------------------------------------

    #[test]
    fn break_ends_sequence_and_skips_rest() {
        let p = Parts::new();
        let signal = p.run(&[
            Step::RunCmd {
                cmd: "first".into(),
                timeout: None,
                detached: false,
            },
            Step::Break { line: 0 },
            Step::RunCmd {
                cmd: "never".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert_eq!(signal, Signal::Break);
        assert_eq!(p.commands.seen(), vec!["first"]); // third step not reached
    }

    #[test]
    fn afkd_quit_raises_intent_and_proceeds_without_blocking() {
        // ADR-0049 §4: `afkd_quit` breadcrumbs quit intent (via the
        // observer) and returns `Proceed` immediately — it must NOT block on a
        // drain (its own service is in the drain set), so the sequence continues.
        use crate::report::ReportHandle;
        use crate::testutil::RecordingReporter;
        use std::sync::Arc;
        let p = Parts::new();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let c = ctx().with_report(ReportHandle::new(reporter, "svc"));
        let signal = p.interp().run(
            &[
                Step::AfkdQuit { line: 0 },
                Step::RunCmd {
                    cmd: "after".into(),
                    timeout: None,
                    detached: false,
                },
            ],
            &c,
        );
        assert_eq!(signal, Signal::Proceed);
        // Exactly one quit_requested breadcrumb, and the step did not stop the
        // sequence — the following command still ran.
        assert_eq!(
            *events.lock().unwrap(),
            vec!["quit_requested:svc".to_string()],
        );
        assert_eq!(p.commands.seen(), vec!["after"]);
    }

    #[test]
    fn afkd_reload_raises_intent_and_proceeds_without_blocking() {
        // ADR-0028: `afkd_reload` breadcrumbs reload intent (onto the existing
        // coalescing channel) and returns `Proceed` immediately — it must NOT
        // reconcile inline (a body reloading the config that defines it is a
        // reentrancy hazard), so the sequence continues against its original config.
        use crate::report::ReportHandle;
        use crate::testutil::RecordingReporter;
        use std::sync::Arc;
        let p = Parts::new();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let c = ctx().with_report(ReportHandle::new(reporter, "svc"));
        let signal = p.interp().run(
            &[
                Step::AfkdReload { line: 0 },
                Step::RunCmd {
                    cmd: "after".into(),
                    timeout: None,
                    detached: false,
                },
            ],
            &c,
        );
        assert_eq!(signal, Signal::Proceed);
        // Exactly one reload_requested breadcrumb, and the step did not stop the
        // sequence — the following command still ran (no inline reconcile/block).
        assert_eq!(
            *events.lock().unwrap(),
            vec!["reload_requested:svc".to_string()],
        );
        assert_eq!(p.commands.seen(), vec!["after"]);
    }

    #[test]
    fn afkd_reload_refused_while_quitting_faults_the_step() {
        // ADR-0026 (2026-10-07): a quitting daemon queues no reload, and the body that
        // asked is the caller who sees it — the step faults with the reason and narrates
        // `ERR`, while the breadcrumb is still left.
        use crate::report::ReportHandle;
        use crate::testutil::RecordingReporter;
        use std::sync::Arc;
        let p = Parts::new();
        let reporter = Arc::new(RecordingReporter::new().refusing_reload(QUIT_REFUSAL));
        let events = reporter.events();
        let captured = crate::testutil::RecordingSink::shared();
        let narration = crate::log::CapturedOutput {
            sink: Arc::clone(&captured) as Arc<dyn crate::log::LogSink>,
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        };
        let c = ctx()
            .with_report(ReportHandle::new(reporter, "svc"))
            .with_narration(Some(narration));
        let signal = p.interp().run(&[Step::AfkdReload { line: 0 }], &c);
        assert_eq!(
            signal,
            Signal::Fault("daemon.reload: the daemon is shutting down".into()),
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec!["reload_requested:svc".to_string()],
        );
        let lines = captured.trimmed();
        assert!(
            lines.iter().any(|l| l.contains("ERR")
                && l.contains("afkd_reload (refused: the daemon is shutting down)")),
            "{lines:?}",
        );
    }

    #[test]
    fn afkd_queue_applies_and_proceeds_without_blocking() {
        // ADR-0052 §11: `afkd_queue` hands the width to the front-end, which applies it
        // inline, and returns `Proceed` at once — no `wait` bag, nothing to time out. So
        // the following step still runs, exactly as it does after the two nullary verbs.
        use crate::report::ReportHandle;
        use crate::testutil::RecordingReporter;
        use std::sync::Arc;
        let p = Parts::new();
        let reporter = Arc::new(RecordingReporter::new());
        let events = reporter.events();
        let c = ctx().with_report(ReportHandle::new(reporter, "svc"));
        let signal = p.interp().run(
            &[
                // A namespaced lane, as `validate` stamps it: the engine's lookup is a
                // literal one, so the canonical name is what travels.
                Step::AfkdQueue {
                    queue: "ops::build".into(),
                    parallelism: 3,
                    line: 0,
                },
                Step::RunCmd {
                    cmd: "after".into(),
                    timeout: None,
                    detached: false,
                },
            ],
            &c,
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            *events.lock().unwrap(),
            vec!["queue_parallelism_requested:svc:ops::build:3".to_string()],
        );
        assert_eq!(p.commands.seen(), vec!["after"]);
    }

    #[test]
    fn afkd_queue_narrates_once_and_opens_an_afkd_queue_node() {
        // The two surfaces an operator reads the step on: the run's narration and the
        // tree `afkd trace` renders. One `[OK]` line, never a `RUN`/`OK` pair — there is
        // no duration to bracket — and one `Lifecycle` node whose label is the verb plus
        // the lane it moved, with the width as its detail.
        let p = Parts::new();
        let step = Step::AfkdQueue {
            queue: "ops::媒体-lane".into(),
            parallelism: 12,
            line: 7,
        };
        assert_eq!(
            p.narrated(std::slice::from_ref(&step)),
            vec!["[svc] [OK] afkd_queue ops::媒体-lane (parallelism 12)"],
        );
        let opened: Vec<(NodeKind, String, String)> = p
            .traced(std::slice::from_ref(&step))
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
                "afkd_queue ops::媒体-lane".to_string(),
                "parallelism 12".to_string(),
            )],
        );
        // And the bare kind label the `failed at <step>` line and the corpus read.
        assert_eq!(super::step_label(&step), "afkd_queue");
    }

    // --- the per-service lifecycle verbs (ADR-0052 §5/§5a/§6) -----------------

    /// One lifecycle step with the `wait`/`timeout` bag omitted, so the **default**
    /// applies: wait on a `Named` other service, fire-and-forget on the executing one.
    fn lifecycle(action: LifecycleAction, target: LifecycleTarget) -> Step {
        lifecycle_with(action, target, None, None)
    }

    /// One lifecycle step with an explicit `wait`/`timeout` bag.
    fn lifecycle_with(
        action: LifecycleAction,
        target: LifecycleTarget,
        wait: Option<bool>,
        timeout: Option<Duration>,
    ) -> Step {
        Step::AfkdLifecycle {
            action,
            target,
            wait,
            timeout,
            line: 0,
        }
    }

    /// What one lifecycle step did: the signal it returned, the commands the supervisor
    /// would have received, how each was addressed, and the narration it emitted.
    struct Dispatched {
        signal: Signal,
        sent: Vec<ServiceControl>,
        /// One per `sent` entry — [`ControlScope::Family`] for a `Named` operand (the base
        /// addresses every live copy, ADR-0047 decision #8) and `One` for `self`.
        scopes: Vec<ControlScope>,
        /// One per `sent` entry: whether the request carried an ack, i.e. whether the step
        /// waited. The tell for the `wait` default, read off the request rather than off
        /// the wall clock.
        awaited: Vec<bool>,
        lines: Vec<String>,
    }

    /// Run one lifecycle step against an attached handle, **draining** the control channel
    /// on a helper thread that resolves every ack with `outcome`.
    ///
    /// Draining is what lets a `wait true` step — now the `Named` default — finish at all:
    /// its request's `AckSender` would otherwise sit in the mpsc buffer, neither resolved
    /// nor dropped, and the step would park forever. The ctx is dropped before the join so
    /// its `ControlSender` closes the channel and the drainer exits.
    fn dispatched_resolving(
        step: Step,
        service: Option<&str>,
        outcome: LifecycleOutcome,
    ) -> Dispatched {
        let p = Parts::new();
        let (tx, rx) = crate::control::control_channel();
        let drainer = std::thread::spawn(move || {
            let mut sent = Vec::new();
            let mut scopes = Vec::new();
            let mut awaited = Vec::new();
            for req in rx {
                sent.push(req.command);
                scopes.push(req.scope);
                awaited.push(req.ack.is_some());
                if let Some(ack) = req.ack {
                    ack.resolve(outcome);
                }
            }
            (sent, scopes, awaited)
        });

        let captured = crate::testutil::RecordingSink::shared();
        let narration = crate::log::CapturedOutput {
            sink: std::sync::Arc::clone(&captured) as std::sync::Arc<dyn crate::log::LogSink>,
            prefix: std::sync::Arc::from(&b"[svc] "[..]),
            node: None,
        };
        let mut c = ctx()
            .with_control(crate::control::ControlHandle::new(tx))
            .with_narration(Some(narration));
        if let Some(name) = service {
            c = c.with_service(name);
        }
        let signal = p.interp().run(&[step], &c);
        drop(c);
        let (sent, scopes, awaited) = drainer.join().unwrap();
        let lines = captured.trimmed();
        Dispatched {
            signal,
            sent,
            scopes,
            awaited,
            lines,
        }
    }

    /// The service each dispatched command names, whatever verb it is — so a table over the
    /// four verbs asserts the operand once instead of per variant.
    fn named(sent: &[ServiceControl]) -> Vec<&str> {
        sent.iter()
            .map(|command| match command {
                ServiceControl::Start { name, .. }
                | ServiceControl::Restart { name }
                | ServiceControl::Run { name } => name.as_str(),
                ServiceControl::Stop(name) | ServiceControl::Force(name) => name.as_str(),
                other => panic!("not a name-addressed lifecycle command: {other:?}"),
            })
            .collect()
    }

    /// [`dispatched_resolving`] projected onto the signal and the commands, with every
    /// awaited request resolving `Completed` — the supervisor's happy path.
    fn dispatched(step: Step, service: Option<&str>) -> (Signal, Vec<ServiceControl>) {
        let d = dispatched_resolving(step, service, LifecycleOutcome::Completed);
        (d.signal, d.sent)
    }

    /// ADR-0052 §5: each verb maps onto exactly one `ServiceControl`, enqueued onto
    /// the channel `dispatch_control` drains. `ServiceControl` is not `PartialEq`, so
    /// the assertion is on the variant + name, as `control.rs`'s own tests do.
    #[test]
    fn each_lifecycle_verb_enqueues_its_control() {
        let (signal, sent) = dispatched(
            lifecycle(LifecycleAction::Stop, LifecycleTarget::Named("db".into())),
            Some("me"),
        );
        assert_eq!(signal, Signal::Proceed);
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Stop(name)] if name == "db"),
            "got {sent:?}"
        );

        // `afkd_start <name>` re-arms from the retained spec: no replacement recipe.
        let (_, sent) = dispatched(
            lifecycle(LifecycleAction::Start, LifecycleTarget::Named("db".into())),
            Some("me"),
        );
        assert!(
            matches!(
                sent.as_slice(),
                [ServiceControl::Start { name, recipe: None }] if name == "db"
            ),
            "got {sent:?}"
        );

        let (_, sent) = dispatched(
            lifecycle(
                LifecycleAction::Restart,
                LifecycleTarget::Named("db".into()),
            ),
            Some("me"),
        );
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Restart { name }] if name == "db"),
            "got {sent:?}"
        );

        // `afkd_trigger` is exactly the `t`-key path — the same `Run` the dashboard
        // sends, so the `m` manual-run accounting is inherited unchanged.
        let (_, sent) = dispatched(
            lifecycle(
                LifecycleAction::Trigger,
                LifecycleTarget::Named("db".into()),
            ),
            Some("me"),
        );
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Run { name }] if name == "db"),
            "got {sent:?}"
        );
    }

    /// ADR-0052 §6: `self` resolves to the running service's name, read off the
    /// context the supervisor's `ReportingRunner` stamped.
    #[test]
    fn a_self_target_resolves_to_the_running_service() {
        let (signal, sent) = dispatched(
            lifecycle(LifecycleAction::Stop, LifecycleTarget::SelfService),
            Some("me"),
        );
        assert_eq!(signal, Signal::Proceed);
        assert!(
            matches!(sent.as_slice(), [ServiceControl::Stop(name)] if name == "me"),
            "got {sent:?}"
        );
    }

    /// A `self` step outside a supervised service is a silent no-op: those are
    /// exactly the contexts where the control handle is detached too, so resolving
    /// `self` or not is behaviourally indistinguishable — nothing is reachable.
    #[test]
    fn a_self_target_without_a_service_is_a_silent_no_op() {
        let (signal, sent) = dispatched(
            lifecycle(LifecycleAction::Stop, LifecycleTarget::SelfService),
            None,
        );
        assert_eq!(signal, Signal::Proceed);
        assert!(sent.is_empty(), "got {sent:?}");
    }

    /// On a detached handle (`run`/`load`/`doctor`) the step proceeds without a
    /// panic and the sequence continues — the byte-for-byte-unchanged headless
    /// guarantee of §5. Under the `Named` default the step *would* wait, but
    /// `send_awaiting` on a detached handle yields no waiter: the command is
    /// `Undelivered` and the step proceeds rather than parking (ADR-0052 §5a).
    #[test]
    fn a_lifecycle_step_on_a_detached_handle_proceeds() {
        let p = Parts::new();
        let signal = p.interp().run(
            &[
                lifecycle(LifecycleAction::Stop, LifecycleTarget::Named("db".into())),
                Step::RunCmd {
                    cmd: "after".into(),
                    timeout: None,
                    detached: false,
                },
            ],
            // `ctx()` carries `ControlHandle::noop()` and no service.
            &ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["after"]);
    }

    /// A fire-and-forget step narrates one `OK` line naming the verb and the resolved
    /// service — there is no duration to bracket with a `RUN`/`OK` pair.
    #[test]
    fn a_lifecycle_step_narrates_the_queued_command() {
        let d = dispatched_resolving(
            lifecycle_with(
                LifecycleAction::Restart,
                LifecycleTarget::Named("db".into()),
                Some(false),
                None,
            ),
            Some("me"),
            LifecycleOutcome::Completed,
        );
        assert_eq!(d.lines.len(), 1, "{:?}", d.lines);
        assert!(
            d.lines[0].contains("afkd_restart db (queued)"),
            "got {:?}",
            d.lines
        );
    }

    /// A waiting step prints nothing until the supervisor answers, then narrates the
    /// verdict it heard — the §5a vocabulary, one `OK` line, still no `RUN` bracket.
    #[test]
    fn a_lifecycle_step_narrates_its_resolved_outcome() {
        for (outcome, verdict) in [
            (LifecycleOutcome::Completed, "(completed)"),
            (LifecycleOutcome::NoOp, "(no-op)"),
            (LifecycleOutcome::Superseded, "(superseded)"),
        ] {
            let d = dispatched_resolving(
                lifecycle(LifecycleAction::Stop, LifecycleTarget::Named("db".into())),
                Some("me"),
                outcome,
            );
            assert_eq!(d.signal, Signal::Proceed, "{outcome:?}");
            assert_eq!(d.lines.len(), 1, "{:?}", d.lines);
            assert!(
                d.lines[0].contains(&format!("afkd_stop db {verdict}")),
                "{outcome:?}: got {:?}",
                d.lines
            );
        }
    }

    /// A quitting daemon refusing the command (ADR-0026, 2026-10-07) is the other outcome
    /// that fails the step: it narrates `ERR` with the reason and faults, so the caller
    /// sees why nothing started.
    #[test]
    fn a_refused_lifecycle_step_narrates_err_and_faults() {
        let d = dispatched_resolving(
            lifecycle(LifecycleAction::Start, LifecycleTarget::Named("db".into())),
            Some("me"),
            LifecycleOutcome::Refused,
        );
        assert_eq!(
            d.signal,
            Signal::Fault("afkd_start db: the daemon is shutting down".into()),
        );
        assert_eq!(d.lines.len(), 1, "{:?}", d.lines);
        assert!(
            d.lines[0].contains("ERR")
                && d.lines[0].contains("afkd_start db (refused: the daemon is shutting down)"),
            "got {:?}",
            d.lines
        );
    }

    /// A `Named` other service waits by default; the executing service — as `self` or by
    /// its own name — does not (ADR-0052 §4/§8). The tell is whether the request carries
    /// an ack, so the assertion reads it off the request rather than off the wall clock.
    #[test]
    fn the_wait_default_turns_on_whether_the_target_is_the_executing_service() {
        let awaited = |step: Step, service: Option<&str>| {
            let (tx, rx) = crate::control::control_channel();
            let p = Parts::new();
            let mut c = ctx().with_control(crate::control::ControlHandle::new(tx));
            if let Some(name) = service {
                c = c.with_service(name);
            }
            // Resolve from this thread before the step can park: the request is buffered,
            // so `try_iter` sees it, and resolving releases the (possibly already parked)
            // waiter. `Parts`' empty script polls the wake child, so this always lands.
            let handle = std::thread::spawn(move || {
                let req = rx.recv().unwrap();
                let awaited = req.ack.is_some();
                if let Some(ack) = req.ack {
                    ack.resolve(LifecycleOutcome::Completed);
                }
                awaited
            });
            p.interp().run(&[step], &c);
            handle.join().unwrap()
        };

        assert!(
            awaited(
                lifecycle(LifecycleAction::Stop, LifecycleTarget::Named("db".into())),
                Some("me")
            ),
            "another service: the default is to wait"
        );
        assert!(
            !awaited(
                lifecycle(LifecycleAction::Stop, LifecycleTarget::SelfService),
                Some("me")
            ),
            "`self`: the default is fire-and-forget"
        );
        assert!(
            !awaited(
                lifecycle(LifecycleAction::Stop, LifecycleTarget::Named("me".into())),
                Some("me")
            ),
            "the service's own name is `self` spelled differently"
        );
    }

    /// ADR-0047 decision #8: a `Named` operand addresses the whole instance family, so all
    /// four verbs send [`ControlScope::Family`] — and `self` never does, because it is one
    /// copy naming itself.
    #[test]
    fn a_named_operand_addresses_the_family_and_self_never_does() {
        for action in [
            LifecycleAction::Start,
            LifecycleAction::Stop,
            LifecycleAction::Restart,
            LifecycleAction::Trigger,
        ] {
            let d = dispatched_resolving(
                lifecycle(action, LifecycleTarget::Named("bosse".into())),
                Some("deploy"),
                LifecycleOutcome::Completed,
            );
            assert_eq!(
                d.scopes,
                [ControlScope::Family],
                "{} names a base: the family is the operand",
                action.keyword()
            );

            let d = dispatched_resolving(
                lifecycle(action, LifecycleTarget::SelfService),
                Some("bosse.2"),
                LifecycleOutcome::Completed,
            );
            assert_eq!(
                d.scopes,
                [ControlScope::One],
                "{} self: one copy, whatever its siblings are doing",
                action.keyword()
            );
            assert_eq!(
                named(&d.sent),
                ["bosse.2"],
                "{} self names the running copy",
                action.keyword()
            );
        }
    }

    /// The anti-deadlock half of decision #8: running **as a copy**, `afkd_stop <base>` fans
    /// out over a family that contains this very copy — so a defaulted `wait true` would
    /// park the step's own thread on its own join. The default drops to false for every
    /// member, copy 0 included, and the step still addresses the whole family.
    #[test]
    fn a_copy_naming_its_own_base_does_not_wait_on_its_own_join() {
        let stop_bosse = || {
            lifecycle(
                LifecycleAction::Stop,
                LifecycleTarget::Named("bosse".into()),
            )
        };
        for me in ["bosse", "bosse.0", "bosse.2", "bosse.9"] {
            let d = dispatched_resolving(stop_bosse(), Some(me), LifecycleOutcome::Completed);
            assert_eq!(d.scopes, [ControlScope::Family], "as {me}");
            assert_eq!(
                d.awaited,
                [false],
                "as {me}: a wait here could only ever observe this copy's own join"
            );
            assert!(
                d.lines.len() == 1 && d.lines[0].contains("afkd_stop bosse (queued)"),
                "as {me}: the narration names the operand, which is now the family — got {:?}",
                d.lines
            );
        }
        // The widening is *lexical*, not "any suffixed name": a copy of another family, a
        // name that merely starts with the operand, and a suffix no mint produces all
        // still wait.
        for me in ["bossey.1", "bosse_2", "bosse.10", "deploy"] {
            let d = dispatched_resolving(stop_bosse(), Some(me), LifecycleOutcome::Completed);
            assert_eq!(
                d.awaited,
                [true],
                "as {me}: another service's family, so the default is to wait"
            );
        }
    }

    /// `timeout` expiry is the one outcome that fails the step: `Signal::Fault` on
    /// ADR-0033's fallible-step contract, and an `ERR` line naming the bound.
    ///
    /// Driven with **no** drainer: the request (and its ack) sits unresolved in the
    /// channel buffer, `rx` held alive here, so the bounded wait's single `clock.wait`
    /// pops the scripted `Tick::Elapsed` with an empty cell and an unflipped stop.
    #[test]
    fn a_wait_that_times_out_faults_the_step() {
        let p = Parts::with_ticks([Tick::Elapsed]);
        let (tx, rx) = crate::control::control_channel();
        let captured = crate::testutil::RecordingSink::shared();
        let narration = crate::log::CapturedOutput {
            sink: std::sync::Arc::clone(&captured) as std::sync::Arc<dyn crate::log::LogSink>,
            prefix: std::sync::Arc::from(&b"[svc] "[..]),
            node: None,
        };
        let c = ctx()
            .with_control(crate::control::ControlHandle::new(tx))
            .with_narration(Some(narration))
            .with_service("me");
        let signal = p.interp().run(
            &[lifecycle_with(
                LifecycleAction::Stop,
                LifecycleTarget::Named("db".into()),
                None,
                Some(Duration::from_secs(30)),
            )],
            &c,
        );
        assert_eq!(
            signal,
            Signal::Fault("afkd_stop db: timed out after 30.00s".into())
        );
        let lines = captured.trimmed();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("afkd_stop db (timed out after 30.00s)"),
            "got {lines:?}"
        );
        // This is the **family** bounded-wait row too: the operand is a base, so the
        // request that never settled addressed a whole family (ADR-0047 #8), and the
        // step's own `timeout` is what bounds it — not anything the fan-in does.
        let request = rx
            .try_recv()
            .expect("the request is still buffered, unresolved");
        assert_eq!(request.scope, ControlScope::Family);
    }

    /// A shutdown during the wait is **not** a run failure — the rule `Step::Sleep`
    /// already applies to a stop-interrupted wait. The step proceeds, narrating
    /// `(stopping)`.
    ///
    /// The ctx carries an already-flipped stop, so the unbounded loop reads the empty
    /// cell, sees the stop, and returns before it ever touches the clock.
    #[test]
    fn a_wait_interrupted_by_the_runs_stop_proceeds() {
        let p = Parts::new();
        let (tx, _rx) = crate::control::control_channel();
        let captured = crate::testutil::RecordingSink::shared();
        let narration = crate::log::CapturedOutput {
            sink: std::sync::Arc::clone(&captured) as std::sync::Arc<dyn crate::log::LogSink>,
            prefix: std::sync::Arc::from(&b"[svc] "[..]),
            node: None,
        };
        let stop = crate::sync::StopToken::new();
        stop.stop();
        let c = ctx()
            .with_control(crate::control::ControlHandle::new(tx))
            .with_narration(Some(narration))
            .with_service("me")
            .with_stop(stop);
        let signal = p.interp().run(
            &[lifecycle(
                LifecycleAction::Stop,
                LifecycleTarget::Named("db".into()),
            )],
            &c,
        );
        assert_eq!(signal, Signal::Proceed);
        let lines = captured.trimmed();
        assert!(
            lines[0].contains("afkd_stop db (stopping)"),
            "got {lines:?}"
        );
    }

    /// A detached handle answers nothing, so a `wait true` step hears `Undelivered`
    /// and proceeds — narrating the verdict rather than `(queued)`.
    #[test]
    fn a_detached_wait_narrates_not_delivered_and_proceeds() {
        let p = Parts::new();
        let lines = p.narrated(&[lifecycle(
            LifecycleAction::Stop,
            LifecycleTarget::Named("db".into()),
        )]);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("afkd_stop db (not delivered)"),
            "got {lines:?}"
        );
    }

    #[test]
    fn fault_ends_sequence_and_skips_rest() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let signal = p.run(&[
            Step::RunCmd {
                cmd: "boom".into(),
                timeout: None,
                detached: false,
            },
            Step::RunCmd {
                cmd: "never".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(p.commands.seen(), vec!["boom"]);
    }

    // ---- in_worktree (ADR-0015 §3 rename) -----------------------------------

    #[test]
    fn in_worktree_switches_working_dir_and_tears_down() {
        let p = Parts::new();
        // The body anchors a relative path; success proves the working dir was
        // switched to the copy at /wt/run1.
        p.fs.touch("/wt/run1/marker");
        let signal = p.run(&[Step::InWorktree {
            rev: "origin/main".into(),
            body: vec![Step::IsFile {
                path: "marker".into(),
            }],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.worktrees.created(), vec!["origin/main"]);
        assert_eq!(p.worktrees.teardown_count(), 1);
    }

    #[test]
    fn in_worktree_stamps_the_backing_store_onto_body_spawns() {
        // ADR-0015 §5/§6: a `run_cmd` inside the worktree body must carry the copy's
        // backing store on its context (granted dirs read-write, carve-outs
        // read-only), so the chokepoint grants the store; a step OUTSIDE the body
        // carries an empty store (the surrounding context is unchanged).
        // The engine carries the store blindly, so the example paths are generic
        // (no VCS vocabulary here): a read-write store root with two read-only
        // carve-out subpaths inside it.
        use crate::worktree::BackingStore;
        let store = BackingStore::new(
            vec![std::path::PathBuf::from("/store")],
            vec![
                std::path::PathBuf::from("/store/locked"),
                std::path::PathBuf::from("/store/sealed"),
            ],
        );
        let mut p = Parts::new();
        p.worktrees = MockWorktrees::with_backing_store(store.clone());
        let signal = p.run(&[
            Step::InWorktree {
                rev: "main".into(),
                body: vec![Step::RunCmd {
                    cmd: "inside".into(),
                    timeout: None,
                    detached: false,
                }],
            },
            Step::RunCmd {
                cmd: "outside".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert_eq!(signal, Signal::Proceed);
        let stores = p.commands.backing_stores();
        assert_eq!(p.commands.seen(), vec!["inside", "outside"]);
        // The body spawn saw the copy's store; the spawn after the body saw none.
        assert_eq!(stores[0], store, "body spawn carries the backing store");
        assert!(
            stores[1].is_empty(),
            "a spawn outside the worktree body carries no backing store"
        );
    }

    #[test]
    fn in_worktree_tears_down_even_when_body_faults() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let signal = p.run(&[Step::InWorktree {
            rev: "main".into(),
            body: vec![Step::RunCmd {
                cmd: "boom".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(p.worktrees.teardown_count(), 1);
    }

    #[test]
    fn in_worktree_create_failure_faults_without_teardown() {
        let mut p = Parts::new();
        p.worktrees = MockWorktrees::failing();
        let signal = p.run(&[Step::InWorktree {
            rev: "main".into(),
            body: vec![Step::Break { line: 0 }],
        }]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(p.worktrees.teardown_count(), 0);
    }

    // ---- in_sandbox (ADR-0015 §2) -------------------------------------------

    /// A distinct one-entry policy tree (`network none`), assembled directly as a
    /// sandbox's lowered settings are, so the test policy is a real, non-empty tree.
    fn policy_with_network_none() -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(vec![SettingsEntry {
            key: "network".into(),
            line: 0,
            value: Some(SettingsValue::Scalar("none".into())),
            block: None,
        }]))
    }

    #[test]
    fn in_sandbox_pushes_its_policy_onto_the_run_stack_for_the_body() {
        // `in_sandbox NAME` resolves NAME to its opaque policy and pushes it onto
        // the confinement stack for the body's dynamic extent, so a `run_cmd`
        // inside carries the pushed stack to the command runner (the chokepoint).
        let mut p = Parts::new();
        let policy = SandboxPolicy::new(afkd_config::SettingsTree::default());
        p.sandboxes.push(("repo-only".into(), policy.clone()));
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[Step::InSandbox {
            name: "repo-only".into(),
            body: vec![Step::RunCmd {
                cmd: "build".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert_eq!(signal, Signal::Proceed);
        // The body's spawn ran under a one-element stack (the pushed policy); the
        // base context started empty (unsandboxed), so the body is confined.
        assert_eq!(p.commands.sandbox_stacks(), vec![vec![policy]]);
    }

    #[test]
    fn nested_in_sandbox_scopes_stack_outermost_to_innermost() {
        // Lexical nesting → the stack grows outermost → innermost (ADR-0011 §2):
        // a spawn in the inner body carries both attachments, in nesting order.
        let mut p = Parts::new();
        let outer = SandboxPolicy::new(afkd_config::SettingsTree::default());
        let inner = policy_with_network_none();
        p.sandboxes.push(("outer".into(), outer.clone()));
        p.sandboxes.push(("inner".into(), inner.clone()));
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[Step::InSandbox {
            name: "outer".into(),
            body: vec![Step::InSandbox {
                name: "inner".into(),
                body: vec![Step::RunCmd {
                    cmd: "go".into(),
                    timeout: None,
                    detached: false,
                }],
            }],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.sandbox_stacks(), vec![vec![outer, inner]]);
    }

    #[test]
    fn in_sandbox_scope_pops_after_the_body() {
        // The push is scoped to the body: a `run_cmd` AFTER the `in_sandbox` block
        // carries the original (empty) stack — the scope did not leak.
        let mut p = Parts::new();
        let policy = SandboxPolicy::new(afkd_config::SettingsTree::default());
        p.sandboxes.push(("repo-only".into(), policy.clone()));
        p.commands.push(CommandStatus::ok());
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[
            Step::InSandbox {
                name: "repo-only".into(),
                body: vec![Step::RunCmd {
                    cmd: "inside".into(),
                    timeout: None,
                    detached: false,
                }],
            },
            Step::RunCmd {
                cmd: "outside".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert_eq!(signal, Signal::Proceed);
        // First spawn under the pushed stack; second under the empty base stack.
        assert_eq!(p.commands.sandbox_stacks(), vec![vec![policy], vec![]]);
    }

    #[test]
    fn in_sandbox_unknown_name_faults() {
        // The name is resolved by `validate` at load time, so a miss is a wiring
        // bug: the interpreter faults loudly rather than running unconfined.
        let p = Parts::new();
        let signal = p.run(&[Step::InSandbox {
            name: "ghost".into(),
            body: vec![Step::RunCmd {
                cmd: "x".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        let Signal::Fault(msg) = signal else {
            panic!("expected a fault");
        };
        assert_eq!(msg, "unknown sandbox 'ghost'");
    }

    // ---- conditional --------------------------------------------------------

    #[test]
    fn if_true_runs_body() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // guard true
        p.commands.push(CommandStatus::ok()); // body command
        let signal = p.run(&[if_cmd(
            "test -f x",
            vec![Step::RunCmd {
                cmd: "do".into(),
                timeout: None,
                detached: false,
            }],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["test -f x", "do"]);
    }

    #[test]
    fn if_false_guard_skips_body_and_proceeds() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // guard false (a fault, swallowed)
        let signal = p.run(&[if_cmd(
            "test -f x",
            vec![Step::RunCmd {
                cmd: "do".into(),
                timeout: None,
                detached: false,
            }],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["test -f x"]); // body never ran
    }

    /// A typed `if is_file "p"` guard runs the body when `p` is present
    /// and **skips it with no run-fault** when absent — the guard's own fault is
    /// read as a false condition, not propagated.
    #[test]
    fn if_is_file_guard_runs_when_present_skips_when_absent() {
        // Present ⇒ body runs.
        let p = Parts::new();
        p.fs.touch("/work/p");
        let body = vec![Step::RunCmd {
            cmd: "ran".into(),
            timeout: None,
            detached: false,
        }];
        let signal = p.run(&[Step::If {
            guard: leaf(Step::IsFile { path: "p".into() }),
            body: body.clone(),
            else_body: vec![],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["ran"]);

        // Absent ⇒ body skipped, run still proceeds (no fault leaks out).
        let p = Parts::new();
        let signal = p.run(&[Step::If {
            guard: leaf(Step::IsFile {
                path: "gone".into(),
            }),
            body,
            else_body: vec![],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert!(p.commands.seen().is_empty(), "body must not run");
    }

    /// An `if is_dir "p"` guard runs the body when `p` is a directory and
    /// renders the `is_dir <path>` decision label (exercises `guard_display`).
    #[test]
    fn if_is_dir_guard_runs_when_dir_and_narrates_the_label() {
        let p = Parts::new();
        p.fs.mkdir("/work/p");
        let body = vec![Step::RunCmd {
            cmd: "ran".into(),
            timeout: None,
            detached: false,
        }];
        let lines = p.narrated(&[Step::If {
            guard: leaf(Step::IsDir { path: "p".into() }),
            body,
            else_body: vec![],
        }]);
        let joined = lines.join("\n");
        assert!(joined.contains("[if] is_dir p -> true"), "{joined}");
        assert_eq!(p.commands.seen(), vec!["ran"]);
    }

    /// A `path_exists` guard is truthy for either kind and renders its own
    /// `path_exists <path>` decision label (the third `guard_display` arm).
    #[test]
    fn if_path_exists_guard_is_true_for_a_dir_and_narrates_the_label() {
        let p = Parts::new();
        p.fs.mkdir("/work/p");
        let lines = p.narrated(&[Step::If {
            guard: leaf(Step::PathExists { path: "p".into() }),
            body: vec![Step::RunCmd {
                cmd: "ran".into(),
                timeout: None,
                detached: false,
            }],
            else_body: vec![],
        }]);
        let joined = lines.join("\n");
        assert!(joined.contains("[if] path_exists p -> true"), "{joined}");
        assert_eq!(p.commands.seen(), vec!["ran"]);
    }

    // ---- ADR-0039: `if not`, `else`, `fail` ---------------------------------

    /// A `run_cmd "<c>"` leaf, used as a branch marker the mocks record.
    fn cmd(c: &str) -> Step {
        Step::RunCmd {
            cmd: c.into(),
            timeout: None,
            detached: false,
        }
    }

    /// An `if not <guard> { body } [else { else_body }]` step.
    fn if_not(guard: Step, body: Vec<Step>, else_body: Vec<Step>) -> Step {
        Step::If {
            guard: Guard::Not(Box::new(leaf(guard))),
            body,
            else_body,
        }
    }

    /// B1: `if not is_file "p"` runs the body when `p` is **absent** (the guard
    /// faults ⇒ false ⇒ negated ⇒ true) and skips it when present.
    #[test]
    fn if_not_is_file_runs_body_when_absent_skips_when_present() {
        // Absent ⇒ body runs.
        let p = Parts::new();
        let signal = p.run(&[if_not(
            Step::IsFile { path: "p".into() },
            vec![cmd("ran")],
            vec![],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["ran"]);

        // Present ⇒ body skipped, still proceeds.
        let p = Parts::new();
        p.fs.touch("/work/p");
        let signal = p.run(&[if_not(
            Step::IsFile { path: "p".into() },
            vec![cmd("ran")],
            vec![],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert!(p.commands.seen().is_empty(), "body must not run");
    }

    /// B2/B3: `if not run_cmd` skips the body on a clean success and runs it on a
    /// failing (erroring) command — the foot-gun `not` case.
    #[test]
    fn if_not_run_cmd_skips_on_success_runs_on_failure() {
        // Clean success ⇒ held ⇒ negated ⇒ skip.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // guard
        let signal = p.run(&[if_not(cmd("guard"), vec![cmd("ran")], vec![])]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["guard"], "body skipped on success");

        // Erroring command ⇒ not held ⇒ negated ⇒ run.
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // guard errors
        let signal = p.run(&[if_not(cmd("guard"), vec![cmd("ran")], vec![])]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            p.commands.seen(),
            vec!["guard", "ran"],
            "body ran on failure"
        );
    }

    /// B4: `if/else` runs exactly one branch and evaluates the guard **once**; a
    /// false guard runs the `else` branch and narrates the distinct `-> false (else)`
    /// decision line (not `(skipped)`, since the `else` body does run).
    #[test]
    fn if_else_runs_exactly_one_branch_and_evaluates_guard_once() {
        // False guard ⇒ else branch.
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // guard false
        let step = Step::If {
            guard: leaf(cmd("guard")),
            body: vec![cmd("then")],
            else_body: vec![cmd("else")],
        };
        let lines = p.narrated(std::slice::from_ref(&step));
        // Guard ran once; only the else marker ran (the then marker did not).
        assert_eq!(p.commands.seen(), vec!["guard", "else"]);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("[if] guard -> false (else)")),
            "the else-branch decision line: {lines:?}",
        );

        // True guard ⇒ then branch, else untouched.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // guard true
        let step = Step::If {
            guard: leaf(cmd("guard")),
            body: vec![cmd("then")],
            else_body: vec![cmd("else")],
        };
        let signal = p.run(std::slice::from_ref(&step));
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["guard", "then"]);
    }

    /// B5: a **faulting** guard takes the `else` branch and the run still proceeds —
    /// the guard's fault reads as a false condition and does not escape.
    #[test]
    fn guard_fault_takes_else_without_aborting() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // guard faults
        let signal = p.run(&[Step::If {
            guard: leaf(cmd("guard")),
            body: vec![cmd("then")],
            else_body: vec![cmd("else")],
        }]);
        assert_eq!(signal, Signal::Proceed, "no fault escapes");
        assert_eq!(p.commands.seen(), vec!["guard", "else"]);
    }

    /// B6: `if not X { A } else { B }` selects `A` (the then body) only when `X` is
    /// **not** a clean success; a clean success selects `B`.
    #[test]
    fn if_not_x_else_y_double_negative_selects_a_on_not_clean_success() {
        // Not a clean success (errors) ⇒ A.
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // X errors
        let signal = p.run(&[if_not(cmd("x"), vec![cmd("a")], vec![cmd("b")])]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["x", "a"]);

        // Clean success ⇒ B.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // X succeeds
        let signal = p.run(&[if_not(cmd("x"), vec![cmd("a")], vec![cmd("b")])]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["x", "b"]);
    }

    /// B7 (regression): an `if` with no `else` and a false guard skips and proceeds —
    /// the empty `else_body` preserves today's skip-and-proceed behaviour.
    #[test]
    fn if_without_else_and_false_guard_skips_and_proceeds() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // guard false
        let signal = p.run(&[Step::If {
            guard: leaf(cmd("guard")),
            body: vec![cmd("then")],
            else_body: vec![],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["guard"], "body skipped");
    }

    // ---- ADR-0053: boolean expression guards --------------------------------

    fn g_and(lhs: Guard, rhs: Guard) -> Guard {
        Guard::And(Box::new(lhs), Box::new(rhs))
    }

    fn g_or(lhs: Guard, rhs: Guard) -> Guard {
        Guard::Or(Box::new(lhs), Box::new(rhs))
    }

    fn g_not(inner: Guard) -> Guard {
        Guard::Not(Box::new(inner))
    }

    /// An `if <guard> { body }` with no `else`.
    fn if_guard(guard: Guard, body: Vec<Step>) -> Step {
        Step::If {
            guard,
            body,
            else_body: vec![],
        }
    }

    /// `&&` short-circuits: a false left operand decides the expression, so the
    /// right-hand command **never runs** and the body is skipped.
    #[test]
    fn and_short_circuits_on_a_false_left_operand() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // a: false
        let signal = p.run(&[if_guard(
            g_and(leaf(cmd("a")), leaf(cmd("b"))),
            vec![cmd("then")],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["a"], "b never ran, body skipped");
    }

    /// `||` short-circuits: a true left operand decides the expression, so the
    /// side-effecting right-hand command never runs and the body does.
    #[test]
    fn or_short_circuits_on_a_true_left_operand() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // a: true
        let signal = p.run(&[if_guard(
            g_or(leaf(cmd("a")), leaf(cmd("b"))),
            vec![cmd("then")],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["a", "then"], "b never ran");
    }

    /// The card's `run_cmd A || run_cmd B` contract: when `A` faults, `B` runs —
    /// in that order — and a succeeding `B` makes the whole guard hold. Side effects
    /// in a guard are a documented feature (ADR-0053 §6), so both the ordering and
    /// the short-circuit are observable through the command runner.
    #[test]
    fn or_runs_the_side_effecting_right_operand_only_when_the_left_faults() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // a: faults
        p.commands.push(CommandStatus::ok()); // b: succeeds
        let signal = p.run(&[if_guard(
            g_or(leaf(cmd("a")), leaf(cmd("b"))),
            vec![cmd("then")],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["a", "b", "then"]);
    }

    /// Precedence holds at eval time, not just in the parse tree: `a || b && c`
    /// with `a` false, `b` true, `c` false evaluates `b` before `c` and is overall
    /// false (it is `a || (b && c)`, not `(a || b) && c` — which would be true).
    #[test]
    fn eval_respects_and_binding_tighter_than_or() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // a: false
        p.commands.push(CommandStatus::ok()); // b: true
        p.commands.push(CommandStatus::code(1)); // c: false
        let signal = p.run(&[if_guard(
            g_or(leaf(cmd("a")), g_and(leaf(cmd("b")), leaf(cmd("c")))),
            vec![cmd("then")],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            p.commands.seen(),
            vec!["a", "b", "c"],
            "c was reached only after b; the body never ran"
        );
    }

    /// `not` evaluates the tree, not a flag: `not (a || b)` with both false holds,
    /// and a doubled `not` is the identity.
    #[test]
    fn not_evaluates_over_a_compound_operand() {
        // `not (a || b)`, both false ⇒ true ⇒ body runs (after both operands ran).
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // a
        p.commands.push(CommandStatus::code(1)); // b
        let signal = p.run(&[if_guard(
            g_not(g_or(leaf(cmd("a")), leaf(cmd("b")))),
            vec![cmd("then")],
        )]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["a", "b", "then"]);

        // `not not a`, `a` true ⇒ true.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[if_guard(g_not(g_not(leaf(cmd("a")))), vec![cmd("then")])]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["a", "then"]);
    }

    /// A faulting leaf **anywhere** in a compound guard reads as false and never
    /// aborts the run — the ADR-0033/0039 collapse survives the tree eval. Here the
    /// fault is on the right of an `&&` the left already let through.
    #[test]
    fn a_faulting_leaf_inside_a_compound_guard_does_not_abort_the_run() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // a: true
        p.commands.push(CommandStatus::code(1)); // b: faults
        let signal = p.run(&[Step::If {
            guard: g_and(leaf(cmd("a")), leaf(cmd("b"))),
            body: vec![cmd("then")],
            else_body: vec![cmd("else")],
        }]);
        assert_eq!(signal, Signal::Proceed, "no fault escapes");
        assert_eq!(p.commands.seen(), vec!["a", "b", "else"]);
    }

    /// The `[if]` line summarizes the whole expression with a precedence-aware
    /// label (ADR-0053 §7): a looser-binding child is parenthesized, and the three
    /// decision arrows are unchanged.
    #[test]
    fn compound_guards_narrate_a_precedence_aware_label() {
        // `a && not b` -> true (a succeeds, b faults, so `not b` holds).
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // a
        p.commands.push(CommandStatus::code(1)); // b
        let lines = p.narrated(&[if_guard(
            g_and(leaf(cmd("a")), g_not(leaf(cmd("b")))),
            vec![],
        )]);
        assert!(
            lines.iter().any(|l| l.contains("[if] a && not b -> true")),
            "{lines:?}"
        );

        // `not (a || b)` -> false (skipped): `a` holds, so the `||` holds and the
        // `not` does not; there is no `else`.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // a
        let lines = p.narrated(&[if_guard(
            g_not(g_or(leaf(cmd("a")), leaf(cmd("b")))),
            vec![cmd("then")],
        )]);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("[if] not (a || b) -> false (skipped)")),
            "{lines:?}"
        );

        // `(a || b) && c` -> false (else): the `||` holds, `c` faults.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // a
        p.commands.push(CommandStatus::code(1)); // c
        let lines = p.narrated(&[Step::If {
            guard: g_and(g_or(leaf(cmd("a")), leaf(cmd("b"))), leaf(cmd("c"))),
            body: vec![],
            else_body: vec![cmd("else")],
        }]);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("[if] (a || b) && c -> false (else)")),
            "{lines:?}"
        );
    }

    /// C1: a bare `fail` surfaces a `Fault` whose message names the file and ends
    /// `:<line>: explicit fail`.
    #[test]
    fn fail_generic_surfaces_fault_with_file_line_explicit_fail() {
        let p = Parts::new();
        let signal = p.run(&[Step::Fail {
            reason: None,
            line: 12,
            file: Some(PathBuf::from("x.conf")),
        }]);
        assert_eq!(signal, Signal::Fault("x.conf:12: explicit fail".into()));
    }

    /// C2: `fail "reason"` surfaces `<file>:<line>: <reason>`.
    #[test]
    fn fail_with_reason_surfaces_file_line_reason() {
        let p = Parts::new();
        let signal = p.run(&[Step::Fail {
            reason: Some("no plan".into()),
            line: 7,
            file: Some(PathBuf::from("x.conf")),
        }]);
        assert_eq!(signal, Signal::Fault("x.conf:7: no plan".into()));
    }

    /// ADR-0042: a `fail` step narrates an unpadded `[fail]` line carrying the
    /// conf `file:line` (from ADR-0039's `fail_message`) into the per-service ring,
    /// ahead of the fault it then raises.
    #[test]
    fn fail_narrates_an_unpadded_fail_line_with_file_line() {
        let p = Parts::new();
        let lines = p.narrated(&[Step::Fail {
            reason: Some("tests failed".into()),
            line: 42,
            file: Some(PathBuf::from("afkd.conf")),
        }]);
        assert_eq!(lines, vec!["[svc] [fail] afkd.conf:42: tests failed"]);
    }

    /// v2 code runs through the evaluator: a body that ends proceeds to the next step,
    /// and one that fails faults with its located reason and stops the sequence there.
    #[test]
    fn v2_code_runs_through_the_evaluator() {
        use afkd_lang::ir::{Block, Code, Stmt, StmtKind};
        let code = |stmts: Vec<Stmt>| Step::Code {
            code: std::sync::Arc::new(Code {
                file: PathBuf::from("daemon.afkd"),
                line: 3,
                params: Vec::new(),
                slot_params: Vec::new(),
                passed_run: false,
                body: Block { stmts },
            }),
        };
        let p = Parts::new();
        assert_eq!(p.run(&[code(Vec::new()), cmd("after")]), Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["after".to_string()]);

        let p = Parts::new();
        let fail = Stmt {
            kind: StmtKind::Fail(None),
            line: 4,
        };
        assert_eq!(
            p.run(&[code(vec![fail]), cmd("after")]),
            Signal::Fault("daemon.afkd:4: failed".into())
        );
        assert!(
            p.commands.seen().is_empty(),
            "the step after it must not run"
        );
    }

    /// C4: `fail` aborts the enclosing sequence — a step after it does not run.
    #[test]
    fn fail_aborts_the_enclosing_sequence() {
        let p = Parts::new();
        let signal = p.run(&[
            Step::Fail {
                reason: None,
                line: 1,
                file: Some(PathBuf::from("x.conf")),
            },
            cmd("after"),
        ]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert!(
            p.commands.seen().is_empty(),
            "the step after `fail` must not run",
        );
    }

    // ---- times --------------------------------------------------------------

    #[test]
    fn times_runs_body_up_to_count() {
        let p = Parts::new();
        for _ in 0..3 {
            p.commands.push(CommandStatus::ok());
        }
        let signal = p.run(&[Step::Repeat {
            times: 3,
            body: vec![Step::RunCmd {
                cmd: "tick".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen().len(), 3);
    }

    #[test]
    fn times_break_stops_loop_early_and_proceeds() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[Step::Repeat {
            times: 5,
            body: vec![
                Step::RunCmd {
                    cmd: "once".into(),
                    timeout: None,
                    detached: false,
                },
                Step::Break { line: 0 },
            ],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen().len(), 1); // loop stopped after first pass
    }

    #[test]
    fn times_body_fault_propagates_outward() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let signal = p.run(&[Step::Repeat {
            times: 5,
            body: vec![Step::RunCmd {
                cmd: "boom".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert!(matches!(signal, Signal::Fault(_)));
        assert_eq!(p.commands.seen().len(), 1); // stopped at first faulting pass
    }

    #[test]
    fn times_zero_runs_body_never_and_proceeds() {
        // The lower bound of the loop: `times 0` runs its body zero times and
        // proceeds. (The grammar's `times_without_a_count_defaults_to_one`
        // covers the elided-count case; this pins the interpreter at times == 0.)
        let p = Parts::new();
        let signal = p.run(&[Step::Repeat {
            times: 0,
            body: vec![Step::RunCmd {
                cmd: "tick".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen().len(), 0); // body never ran
    }

    /// One trace event as a compact script line — so a `times` test can pin *when* a
    /// relabel lands relative to the body's own opens and closes, not just that it landed.
    fn trace_script(events: &[TraceEvent]) -> Vec<String> {
        events
            .iter()
            .map(|ev| match ev {
                TraceEvent::Opened { node, .. } => {
                    format!("open #{} {:?} {}", node.id, node.kind, node.label)
                }
                TraceEvent::Relabeled { id, label } => format!("relabel #{id} {label}"),
                TraceEvent::Closed { id, status, .. } => format!("close #{id} {status:?}"),
            })
            .collect()
    }

    /// Just the relabel labels, in emit order.
    fn relabels(events: &[TraceEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Relabeled { label, .. } => Some(label.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn times_relabels_the_loop_node_with_the_pass_it_is_on() {
        // The loop node opens `times 3` and is relabelled at the *start* of every pass, so
        // the tree reads the pass currently executing. Pin the whole interleaving: each
        // `times k/3` lands before that pass's body node opens, and the counter advances.
        let p = Parts::new();
        for _ in 0..3 {
            p.commands.push(CommandStatus::ok());
        }
        let events = p.traced(&[Step::Repeat {
            times: 3,
            body: vec![run_cmd("cargo test --workspace --locked")],
        }]);
        assert_eq!(
            trace_script(&events),
            vec![
                "open #1 Repeat times 3",
                "relabel #1 times 1/3",
                "open #2 Cmd cargo test --workspace --locked",
                "close #2 Ok",
                "relabel #1 times 2/3",
                "open #3 Cmd cargo test --workspace --locked",
                "close #3 Ok",
                "relabel #1 times 3/3",
                "open #4 Cmd cargo test --workspace --locked",
                "close #4 Ok",
                "close #1 Ok",
            ],
        );
    }

    #[test]
    fn times_break_settles_on_the_pass_it_stopped_on() {
        // A `break` on the second pass leaves `times 2/5` as the last relabel before the
        // close — the settled label never claims the full count.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // pass 1: tick
        p.commands.push(CommandStatus::code(1)); // pass 1: guard false, keep looping
        p.commands.push(CommandStatus::ok()); // pass 2: tick
        p.commands.push(CommandStatus::ok()); // pass 2: guard true → break
        let events = p.traced(&[Step::Repeat {
            times: 5,
            body: vec![
                run_cmd("tick"),
                if_cmd("test -f done", vec![Step::Break { line: 0 }]),
            ],
        }]);
        assert_eq!(relabels(&events), vec!["times 1/5", "times 2/5"]);
        assert_eq!(
            only_close_of(&events, 1),
            NodeStatus::Ok,
            "the broken-out loop still closes Ok",
        );
    }

    #[test]
    fn times_one_relabels_once_and_times_zero_never_relabels() {
        // No special case for the degenerate counts: `times 1` reads `times 1/1` (the pass
        // did run), and `times 0` runs no pass, so it keeps the `times 0` it opened with.
        let one = Parts::new();
        one.commands.push(CommandStatus::ok());
        let events = one.traced(&[Step::Repeat {
            times: 1,
            body: vec![run_cmd("tick")],
        }]);
        assert_eq!(relabels(&events), vec!["times 1/1"]);
        assert_eq!(only_close_of(&events, 1), NodeStatus::Ok);

        let zero = Parts::new();
        let events = zero.traced(&[Step::Repeat {
            times: 0,
            body: vec![run_cmd("tick")],
        }]);
        assert_eq!(relabels(&events), Vec::<String>::new());
        assert_eq!(only_close_of(&events, 1), NodeStatus::Ok);
    }

    #[test]
    fn times_first_pass_fault_relabels_once_and_closes_failed() {
        // A body that faults on pass 1 emits `times 1/3` and nothing more; the node still
        // closes `Failed` and the fault still propagates.
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1));
        let events = p.traced(&[Step::Repeat {
            times: 3,
            body: vec![run_cmd("boom")],
        }]);
        assert_eq!(relabels(&events), vec!["times 1/3"]);
        assert_eq!(only_close_of(&events, 1), NodeStatus::Failed);
    }

    /// The status of the single `Closed` for node `id` in `events`.
    fn only_close_of(events: &[TraceEvent], id: u64) -> NodeStatus {
        let closes: Vec<NodeStatus> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Closed {
                    id: got, status, ..
                } if *got == id => Some(*status),
                _ => None,
            })
            .collect();
        assert_eq!(closes.len(), 1, "expected one Closed for #{id}: {events:?}");
        closes[0]
    }

    // ---- sleep (ADR-0009 §7) ------------------------------------------------

    #[test]
    fn sleep_advances_fakeclock_and_proceeds() {
        // A `sleep` consumes one `Clock::wait` (driven here by a scripted
        // FakeClock tick that "elapses" without really sleeping) and yields
        // Proceed. The next step still runs, proving the sequence continued.
        use crate::testutil::Tick;
        let mut p = Parts::new();
        // One scripted Elapsed for the sleep's wait; the run_cmd needs no clock.
        p.clock = FakeClock::new([Tick::Elapsed]);
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[
            Step::Sleep {
                dur: Duration::from_secs(30),
            },
            Step::RunCmd {
                cmd: "after".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["after"]);
    }

    #[test]
    fn stop_mid_sleep_wakes_and_proceeds() {
        // With the run's StopToken already flipped, the sleep's wait returns at
        // once (Interrupted) and the step still yields Proceed — a stop is not a
        // fault, so graceful drain is never blocked for the full duration. Driven
        // deterministically off the StopToken (UntilStop blocks until stop, which
        // is pre-flipped), never wall-clock timing.
        use crate::testutil::Tick;
        let p = {
            let mut p = Parts::new();
            // UntilStop blocks until the token flips, then returns Interrupted.
            p.clock = FakeClock::new([Tick::UntilStop]);
            p
        };
        let stop = StopToken::new();
        stop.stop(); // pre-flip: the wait returns immediately
        let c = ctx().with_stop(stop);
        let signal = p.interp().run(
            &[
                Step::Sleep {
                    // A long nominal duration: only the stop, not the clock, ends it.
                    dur: Duration::from_secs(3600),
                },
                Step::RunCmd {
                    cmd: "drain".into(),
                    timeout: None,
                    detached: false,
                },
            ],
            &c,
        );
        // Not a Fault: the interrupted sleep proceeds so the sequence winds down.
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["drain"]);
    }

    #[test]
    fn sleep_inside_times_retry_idiom_works() {
        // The retry-with-backoff shape: `times N { run_cmd …; sleep … }`. Each
        // pass runs the command and then a sleep; both passes complete and the
        // loop proceeds.
        use crate::testutil::Tick;
        let mut p = Parts::new();
        p.clock = FakeClock::new([Tick::Elapsed, Tick::Elapsed]);
        p.commands.push(CommandStatus::ok());
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[Step::Repeat {
            times: 2,
            body: vec![
                Step::RunCmd {
                    cmd: "try".into(),
                    timeout: None,
                    detached: false,
                },
                Step::Sleep {
                    dur: Duration::from_secs(1),
                },
            ],
        }]);
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["try", "try"]);
    }

    // ---- in_parallel (ADR-0009 §4/§8) ---------------------------------------

    #[test]
    fn in_parallel_all_branches_proceed_and_all_run() {
        // Every direct child is one concurrent branch; all proceeding ⇒ the block
        // proceeds, and every branch's effect is observed. MockCommands defaults
        // to success, so each `run_cmd` branch proceeds; the recorded set (order
        // is nondeterministic under concurrency) proves all three ran.
        let p = Parts::new();
        let signal = p.run(&[Step::InParallel {
            body: vec![
                Step::RunCmd {
                    cmd: "a".into(),
                    timeout: None,
                    detached: false,
                },
                Step::RunCmd {
                    cmd: "b".into(),
                    timeout: None,
                    detached: false,
                },
                Step::RunCmd {
                    cmd: "c".into(),
                    timeout: None,
                    detached: false,
                },
            ],
        }]);
        assert_eq!(signal, Signal::Proceed);
        let mut seen = p.commands.seen();
        seen.sort();
        assert_eq!(seen, vec!["a", "b", "c"]);
    }

    #[test]
    fn in_parallel_first_fault_cancels_the_siblings() {
        // One branch faults deterministically (`is_file` on an absent file);
        // a sibling is parked in an interruptible `sleep` whose FakeClock tick
        // blocks UNTIL the (child) stop flips. The block must take the fault AND
        // cooperatively cancel the sibling — flipping the scoped child stop, which
        // wakes the parked sleep. Determinism: no wall-clock; the test only
        // returns once the sibling is woken (the block joins every branch), so a
        // hang would signal a missing cancellation, and the Proceed-after-wake is
        // driven purely off the stop token.
        let p = {
            let mut p = Parts::new();
            // Exhausted-script default is UntilStop, so the sibling's sleep parks
            // until the child stop flips. No Elapsed tick: only the fault's
            // cancellation can wake it.
            p.clock = FakeClock::new([]);
            p
        };
        let signal = p.run(&[Step::InParallel {
            body: vec![
                // Faults at once: file not found.
                Step::IsFile {
                    path: "absent".into(),
                },
                // Parks in an interruptible wait until cancelled.
                Step::Sleep {
                    dur: Duration::from_secs(3600),
                },
            ],
        }]);
        // The block yields the branch fault…
        assert!(matches!(signal, Signal::Fault(_)));
        // …and we got here at all only because the parked sibling (its `sleep`
        // waiting UntilStop) was woken by the cooperative cancellation: the block
        // joins every branch before returning, so a missing cancellation would
        // hang here rather than reach this assertion.
    }

    #[test]
    fn in_parallel_parent_stop_propagates_into_branches() {
        // A graceful-shutdown flip on the RUN's stop must propagate into the
        // branches' scoped child stop (ADR-0009 §8): a branch parked in an
        // interruptible `sleep` wakes and the block winds down to Proceed (a stop
        // is not a fault). Driven off the pre-flipped run stop — never wall-clock.
        let p = {
            let mut p = Parts::new();
            // UntilStop default: the branch sleep parks until its (child) stop is
            // flipped — here by the parent run stop being already flipped.
            p.clock = FakeClock::new([]);
            p
        };
        let stop = StopToken::new();
        stop.stop(); // the run is already shutting down
        let c = ctx().with_stop(stop);
        let signal = p.interp().run(
            &[Step::InParallel {
                body: vec![
                    Step::Sleep {
                        dur: Duration::from_secs(3600),
                    },
                    Step::Sleep {
                        dur: Duration::from_secs(3600),
                    },
                ],
            }],
            &c,
        );
        // Both branches' waits returned Interrupted (the child was born flipped,
        // linked to the already-stopped run); a stop is not a fault, so the block
        // proceeds and graceful drain is never blocked.
        assert_eq!(signal, Signal::Proceed);
    }

    #[test]
    fn in_parallel_empty_body_proceeds() {
        // A degenerate empty parallel block joins nothing and proceeds.
        let p = Parts::new();
        assert_eq!(p.run(&[Step::InParallel { body: vec![] }]), Signal::Proceed);
    }

    // ---- in_env (ADR-0023) --------------------------------------------------

    fn env_literal(name: &str, value: &str) -> afkd_config::EnvBinding {
        afkd_config::EnvBinding {
            name: name.into(),
            value: value.into(),
            line: 0,
        }
    }

    #[test]
    fn in_env_scope_pops_after_the_body() {
        // A `run_cmd` inside the `in_env` body sees the merged env; a sibling AFTER
        // the body sees the pre-scope (empty) env — the scope did not leak.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[
            Step::InEnv {
                bindings: vec![env_literal("FOO", "bar")],
                body: vec![Step::RunCmd {
                    cmd: "inside".into(),
                    timeout: None,
                    detached: false,
                }],
            },
            Step::RunCmd {
                cmd: "outside".into(),
                timeout: None,
                detached: false,
            },
        ]);
        assert_eq!(signal, Signal::Proceed);
        let envs = p.commands.extra_envs();
        assert_eq!(envs[0].get("FOO").map(String::as_str), Some("bar"));
        assert!(!envs[1].contains_key("FOO"));
    }

    #[test]
    fn in_env_literal_is_passed_through_verbatim() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.run(&[Step::InEnv {
            bindings: vec![env_literal("HOMEISH", "$HOME/x")],
            body: vec![Step::RunCmd {
                cmd: "go".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert_eq!(
            p.commands.extra_envs()[0]
                .get("HOMEISH")
                .map(String::as_str),
            Some("$HOME/x")
        );
    }

    #[test]
    fn nested_in_env_innermost_wins() {
        // Outer `FOO=a`, inner `FOO=b` ⇒ the inner spawn sees `b`; after the inner
        // body, a sibling still inside the outer scope sees `a`.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.commands.push(CommandStatus::ok());
        let signal = p.run(&[Step::InEnv {
            bindings: vec![env_literal("FOO", "a")],
            body: vec![
                Step::InEnv {
                    bindings: vec![env_literal("FOO", "b")],
                    body: vec![Step::RunCmd {
                        cmd: "inner".into(),
                        timeout: None,
                        detached: false,
                    }],
                },
                Step::RunCmd {
                    cmd: "sibling".into(),
                    timeout: None,
                    detached: false,
                },
            ],
        }]);
        assert_eq!(signal, Signal::Proceed);
        let envs = p.commands.extra_envs();
        assert_eq!(envs[0].get("FOO").map(String::as_str), Some("b"));
        assert_eq!(envs[1].get("FOO").map(String::as_str), Some("a"));
    }

    #[test]
    fn both_spawn_paths_see_merged_env() {
        // A `run_cmd` (via MockCommands) and a `run_agent` (via a capturing worker
        // recording `WorkerTask.extra_env`) inside the same `in_env` scope both
        // observe the composed env.
        use std::sync::Mutex;
        struct CapturingWorker(Mutex<Option<WorkerTask>>);
        impl Worker for CapturingWorker {
            fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                *self.0.lock().unwrap() = Some(task.clone());
                Ok(RunOutcome::finished())
            }
        }
        let worker = CapturingWorker(Mutex::new(None));
        let commands = MockCommands::new();
        commands.push(CommandStatus::ok());
        let fs = MockFs::new();
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![agent("planner")];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let signal = interp.run(
            &[Step::InEnv {
                bindings: vec![env_literal("FOO", "bar")],
                body: vec![
                    Step::RunCmd {
                        cmd: "cmd".into(),
                        timeout: None,
                        detached: false,
                    },
                    run_agent("planner", Prompt::Empty),
                ],
            }],
            &ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            commands.extra_envs()[0].get("FOO").map(String::as_str),
            Some("bar")
        );
        let task = worker.0.lock().unwrap().clone().expect("worker saw a task");
        assert_eq!(task.extra_env.get("FOO").map(String::as_str), Some("bar"));
    }

    #[test]
    fn captured_output_flows_onto_the_worker_task() {
        // ADR-0027: a `run_agent` step copies the context's `captured_output` onto the
        // `WorkerTask.log_capture`, so the interactive wiring's capturing payload reaches
        // the worker. A capturing worker records the task; with a ctx carrying `Some`
        // capture, the task carries it too. (Headless/unit ctx is `None`, unchanged.)
        use std::sync::Mutex;
        struct CapturingWorker(Mutex<Option<WorkerTask>>);
        impl Worker for CapturingWorker {
            fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                *self.0.lock().unwrap() = Some(task.clone());
                Ok(RunOutcome::finished())
            }
        }
        let worker = CapturingWorker(Mutex::new(None));
        let commands = MockCommands::new();
        let fs = MockFs::new();
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![agent("planner")];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let mut ctx = ctx();
        ctx.captured_output = Some(crate::log::CapturedOutput {
            sink: crate::log::stdio_sink(),
            prefix: std::sync::Arc::from(&b"[svc] "[..]),
            node: None,
        });
        let signal = interp.run(&[run_agent("planner", Prompt::Empty)], &ctx);
        assert_eq!(signal, Signal::Proceed);
        let task = worker.0.lock().unwrap().clone().expect("worker saw a task");
        assert!(
            task.log_capture.is_some(),
            "the ctx capture flowed onto the worker task",
        );
    }

    // ---- narration (the service-log overhaul) -------------------------------
    //
    // The `Parts::narrated` helper drives steps against a recording narration
    // channel and returns the captured lines (each prefixed `[svc] `). A `run_cmd`'s
    // own `[RUN]`/result lines come from the command runner (the system crate's
    // suite), not the interpreter, so these tests assert only the interpreter-owned
    // lines. Durations render `0ms` (the `FakeClock` is a fixed instant).

    /// A happy-path sequence emits its ordered tag lines.
    #[test]
    fn narration_happy_path_sequence() {
        let mut p = Parts::new();
        p.fs.touch("/work/ready");
        p.sandboxes.push((
            "box1".into(),
            SandboxPolicy::new(afkd_config::SettingsTree::default()),
        ));
        // One scripted Elapsed for the sleep's wait; the guard run_cmd defaults to ok.
        p.clock = FakeClock::new([crate::testutil::Tick::Elapsed]);
        let lines = p.narrated(&[
            Step::IsFile {
                path: "ready".into(),
            },
            if_cmd("test -f ready", Vec::new()),
            Step::Sleep {
                dur: Duration::from_secs(1),
            },
            Step::InSandbox {
                name: "box1".into(),
                body: Vec::new(),
            },
        ]);
        assert_eq!(
            lines,
            vec![
                "[svc] [RUN] is_file ready".to_string(),
                "[svc] [OK] is_file ready (0ms)".to_string(),
                "[svc] [if] test -f ready -> true".to_string(),
                "[svc] [RUN] sleep 1.00s".to_string(),
                "[svc] [OK] sleep 1.00s (0ms)".to_string(),
                "[svc] [sbox] enter box1".to_string(),
                "[svc] [sbox] leave box1".to_string(),
            ],
        );
    }

    /// A failure-path sequence — a false `if`-guard then a faulting
    /// `is_file` — emits the decision and the `[ERR]` outcome in order; the
    /// false guard's `[ERR]` tag (its own `run_cmd`, from the runner) does not make
    /// the run fault, while the absent `is_file` does.
    #[test]
    fn narration_failure_path_sequence() {
        let p = Parts::new();
        p.commands.push(CommandStatus::code(1)); // guard exits non-zero ⇒ false
        let lines = p.narrated(&[
            if_cmd(
                "test -f gone",
                vec![Step::RunCmd {
                    cmd: "never".into(),
                    timeout: None,
                    detached: false,
                }],
            ),
            Step::IsFile {
                path: "absent".into(),
            },
        ]);
        assert_eq!(
            lines,
            vec![
                "[svc] [if] test -f gone -> false (skipped)".to_string(),
                "[svc] [RUN] is_file absent".to_string(),
                "[svc] [ERR] is_file absent (not a file)".to_string(),
            ],
        );
    }

    /// A `run_workflow` brackets its body with `[wf]` start/finished
    /// lines, and the `finished` line carries the body's *aggregated* agent cost
    /// (here two agents at $0.05 + $0.10), `:.2`-formatted.
    #[test]
    fn run_workflow_finished_line_carries_aggregated_cost() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Finished {
            turns: Some(1),
            cost: Some(0.05),
            tokens: None,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        p.worker.push(RunOutcome::Finished {
            turns: Some(1),
            cost: Some(0.10),
            tokens: None,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        p.workflows.push(Workflow {
            name: "build".into(),
            namespace: String::new(),
            line: 1,
            steps: vec![
                run_agent("coder", Prompt::Empty),
                run_agent("coder", Prompt::Empty),
            ],
        });
        let lines = p.narrated(&[Step::RunWorkflow {
            name: "build".into(),
        }]);
        assert_eq!(
            lines.first().map(String::as_str),
            Some("[svc] [wf] run_workflow build: start"),
            "{lines:?}"
        );
        assert_eq!(
            lines.last().map(String::as_str),
            Some("[svc] [wf] run_workflow build: finished (0ms, $0.15)"),
            "{lines:?}"
        );
    }

    // ---- run_collecting: the RunFacts aggregate (the vendor-lifecycle seam) ----

    /// A two-`run_agent` body folds cost/turns/tokens up through `run_collecting`:
    /// each is the sum of the confirmed envelope values, and the outcome is the
    /// terminal `Proceed`. The duration is left `ZERO` here — the `ReportingRunner`
    /// stamps the authoritative run span, not the interpreter.
    #[test]
    fn run_collecting_sums_confirmed_cost_turns_and_tokens() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Finished {
            turns: Some(2),
            cost: Some(0.05),
            tokens: Some(100),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        p.worker.push(RunOutcome::Finished {
            turns: Some(3),
            cost: Some(0.10),
            tokens: Some(250),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        let facts = p.interp().run_collecting(
            &[
                run_agent("coder", Prompt::Empty),
                run_agent("coder", Prompt::Empty),
            ],
            &ctx(),
        );
        assert_eq!(facts.outcome, Signal::Proceed);
        assert!((facts.cost - 0.15).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(5));
        assert_eq!(facts.tokens, Some(350));
        assert_eq!(facts.duration, Duration::ZERO);
    }

    /// The `Option`-aware present-only merge: a confirmed agent beside one whose
    /// envelope omitted turns/tokens yields the confirmed value alone (never `None`,
    /// never zero-filled), while cost — always a scalar — still sums.
    #[test]
    fn run_collecting_merges_present_only_turns_and_tokens() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Finished {
            turns: Some(4),
            cost: Some(0.20),
            tokens: Some(500),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        p.worker.push(RunOutcome::Finished {
            turns: None,
            cost: None,
            tokens: None,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        let facts = p.interp().run_collecting(
            &[
                run_agent("coder", Prompt::Empty),
                run_agent("coder", Prompt::Empty),
            ],
            &ctx(),
        );
        assert_eq!(facts.outcome, Signal::Proceed);
        assert!((facts.cost - 0.20).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(4));
        assert_eq!(facts.tokens, Some(500));
    }

    /// A faulting body stops the fold at the fault: the outcome is the `Fault`
    /// signal and the aggregate carries the cost/turns of the agents that ran up to
    /// it (here the first, confirmed agent), not the whole scripted body.
    #[test]
    fn run_collecting_faults_and_keeps_partial_cost() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Finished {
            turns: Some(1),
            cost: Some(0.07),
            tokens: Some(42),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        // The second agent does not finish ⇒ the body faults before a third runs.
        p.worker.push(RunOutcome::Unfinished);
        let facts = p.interp().run_collecting(
            &[
                run_agent("coder", Prompt::Empty),
                run_agent("coder", Prompt::Empty),
                run_agent("coder", Prompt::Empty),
            ],
            &ctx(),
        );
        assert!(
            matches!(facts.outcome, Signal::Fault(_)),
            "{:?}",
            facts.outcome
        );
        assert!(!facts.succeeded());
        assert!((facts.cost - 0.07).abs() < 1e-9, "cost {}", facts.cost);
        assert_eq!(facts.turns, Some(1));
        assert_eq!(facts.tokens, Some(42));
    }

    /// With no agent cost in the body, the `finished` line omits the
    /// `$<cost>` suffix entirely (no `$0.00`).
    #[test]
    fn run_workflow_finished_omits_cost_when_zero() {
        let mut p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.workflows.push(Workflow {
            name: "build".into(),
            namespace: String::new(),
            line: 1,
            steps: vec![Step::RunCmd {
                cmd: "ok".into(),
                timeout: None,
                detached: false,
            }],
        });
        let lines = p.narrated(&[Step::RunWorkflow {
            name: "build".into(),
        }]);
        assert_eq!(
            lines.last().map(String::as_str),
            Some("[svc] [wf] run_workflow build: finished (0ms)"),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains('$')),
            "no cost suffix when zero: {lines:?}"
        );
    }

    /// A faulting body replaces the `finished` line with `failed at <kind>`,
    /// naming the bare top-level step kind that produced the fault.
    #[test]
    fn run_workflow_failed_at_names_the_bare_step_kind() {
        let mut p = Parts::new();
        p.workflows.push(Workflow {
            name: "build".into(),
            namespace: String::new(),
            line: 1,
            steps: vec![Step::IsFile {
                path: "absent".into(),
            }],
        });
        let lines = p.narrated(&[Step::RunWorkflow {
            name: "build".into(),
        }]);
        assert!(
            lines.contains(&"[svc] [wf] run_workflow build: start".to_string()),
            "{lines:?}"
        );
        assert!(
            lines.contains(&"[svc] [wf] run_workflow build: failed at is_file".to_string()),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("finished")),
            "a faulted workflow emits no finished line: {lines:?}"
        );
    }

    /// `in_env` emits no narration of its own (its bindings carry secrets); the
    /// body's `run_cmd` is the runner's to narrate, not the interpreter's.
    #[test]
    fn in_env_emits_no_narration() {
        let p = Parts::new();
        let lines = p.narrated(&[Step::InEnv {
            bindings: Vec::new(),
            body: vec![Step::RunCmd {
                cmd: "secret".into(),
                timeout: None,
                detached: false,
            }],
        }]);
        assert!(lines.is_empty(), "in_env emits no narration: {lines:?}");
    }

    /// `times` (Repeat) and `break` get no dedicated line.
    #[test]
    fn times_and_break_emit_no_dedicated_line() {
        let p = Parts::new();
        let lines = p.narrated(&[Step::Repeat {
            times: 2,
            body: vec![Step::Break { line: 0 }],
        }]);
        assert!(
            lines.is_empty(),
            "times/break emit no dedicated line: {lines:?}"
        );
    }

    /// A `run_agent` shows a `[RUN]` start line and a parsed `[OK]` result,
    /// never the raw JSON envelope.
    #[test]
    fn run_agent_emits_run_and_parsed_result() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Finished {
            turns: Some(3),
            cost: None,
            tokens: None,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        });
        let joined = p.narrated(&[run_agent("coder", Prompt::Empty)]).join("\n");
        assert!(joined.contains("[RUN] run_agent: coder"), "{joined}");
        assert!(joined.contains("[OK] run_agent: coder ("), "{joined}");
        assert!(
            !joined.contains("{\"type\""),
            "no raw envelope in the log: {joined}"
        );
    }

    /// A `Finished` result renders `(<turns>, <dur>, <tokens>, <cost>)`, omitting
    /// whichever of turns/tokens/cost the envelope did not confirm; duration always shows.
    #[test]
    fn run_agent_finished_renders_turns_dur_cost_omitting_absent() {
        for (outcome, expect) in [
            (
                RunOutcome::Finished {
                    turns: Some(3),
                    cost: Some(0.05),
                    tokens: Some(1234),
                    text: String::new(),
                    session: None,
                    fields: BTreeMap::new(),
                },
                "(3 turns, 0ms, 1234 tok, $0.05)",
            ),
            (
                RunOutcome::Finished {
                    turns: Some(3),
                    cost: Some(0.05),
                    tokens: None,
                    text: String::new(),
                    session: None,
                    fields: BTreeMap::new(),
                },
                "(3 turns, 0ms, $0.05)",
            ),
            (
                RunOutcome::Finished {
                    turns: Some(3),
                    cost: None,
                    tokens: None,
                    text: String::new(),
                    session: None,
                    fields: BTreeMap::new(),
                },
                "(3 turns, 0ms)",
            ),
            (
                RunOutcome::Finished {
                    turns: None,
                    cost: None,
                    tokens: None,
                    text: String::new(),
                    session: None,
                    fields: BTreeMap::new(),
                },
                "(0ms)",
            ),
        ] {
            let mut p = Parts::new();
            p.agents.push(agent("coder"));
            p.worker.push(outcome);
            let joined = p.narrated(&[run_agent("coder", Prompt::Empty)]).join("\n");
            assert!(
                joined.contains(&format!("[OK] run_agent: coder {expect}")),
                "{joined}"
            );
        }
    }

    /// `Unfinished` → `[ERR] … (turn limit, <dur>)`.
    #[test]
    fn run_agent_unfinished_is_err_turn_limit() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Unfinished);
        let joined = p.narrated(&[run_agent("coder", Prompt::Empty)]).join("\n");
        assert!(
            joined.contains("[ERR] run_agent: coder (turn limit, 0ms)"),
            "{joined}"
        );
    }

    /// `Abandoned` → `[ERR] … (ended with <n> background task(s) running, <dur>)`,
    /// and the step faults: a success whose background work died with the run
    /// must take `on_fail`, never `on_done`.
    #[test]
    fn run_agent_abandoned_is_err_background_pending() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::Abandoned { pending: 1 });
        p.worker.push(RunOutcome::Abandoned { pending: 1 });
        p.worker.push(RunOutcome::Abandoned { pending: 2 });
        let step = run_agent("coder", Prompt::Empty);
        let joined = p.narrated(std::slice::from_ref(&step)).join("\n");
        assert!(
            joined.contains("[ERR] run_agent: coder (ended with 1 background task running, 0ms)"),
            "{joined}"
        );
        assert_eq!(
            p.run(std::slice::from_ref(&step)),
            Signal::Fault("agent 'coder' did not finish its run (Abandoned)".to_string()),
        );
        let joined = p.narrated(&[step]).join("\n");
        assert!(
            joined.contains("[ERR] run_agent: coder (ended with 2 background tasks running, 0ms)"),
            "{joined}"
        );
    }

    /// `NoReply` → `[ERR] … (no reply, <dur>)`.
    #[test]
    fn run_agent_no_reply_is_err_no_reply() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(RunOutcome::NoReply);
        let joined = p.narrated(&[run_agent("coder", Prompt::Empty)]).join("\n");
        assert!(
            joined.contains("[ERR] run_agent: coder (no reply, 0ms)"),
            "{joined}"
        );
    }

    /// A file prompt's token rides the start and result lines (two-space
    /// separator), so the call is identifiable.
    #[test]
    fn run_agent_renders_the_prompt_token() {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.fs.put("/work/p.md", "hi");
        p.worker.push(RunOutcome::finished());
        let joined = p
            .narrated(&[run_agent("coder", Prompt::File("p.md".into()))])
            .join("\n");
        assert!(
            joined.contains("[RUN] run_agent: coder  prompt_file=p.md"),
            "{joined}"
        );
    }

    /// A deadline cut-short renders the SEPARATE prior `[wf]` reason line
    /// before the `[SIG]` exit line (which names only the signal it sent).
    #[test]
    fn run_agent_cutshort_is_sig_with_prior_wf_line() {
        struct SlowWorker;
        impl Worker for SlowWorker {
            fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                // A duration fixture, not a sequencer: it orders no two threads. The
                // assertion is only that the 20ms deadline fired, and host load can only
                // lengthen this block — never shorten it — so it cannot pass for the
                // wrong reason nor red for a cosmetic one.
                std::thread::sleep(Duration::from_millis(200));
                Ok(RunOutcome::finished())
            }
        }
        let worker = SlowWorker;
        let commands = MockCommands::new();
        let fs = MockFs::new();
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![Agent {
            name: "slow".into(),
            namespace: String::new(),
            line: 1,
            worker_kind: "test-worker".into(),
            timeout: Duration::from_millis(20),
            skills: Vec::new(),
            settings: Default::default(),
            plugin_settings: Vec::new(),
        }];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let captured = crate::testutil::RecordingSink::shared();
        let narration = crate::log::CapturedOutput {
            sink: std::sync::Arc::clone(&captured) as std::sync::Arc<dyn crate::log::LogSink>,
            prefix: std::sync::Arc::from(&b"[svc] "[..]),
            node: None,
        };
        // The `Prompt::File` must resolve (else the run faults before the deadline
        // runs); give the mock fs the prompt file so the label carries its token.
        fs.put("/work/docs/agents/fix.md", "fix it");
        let c = ctx().with_narration(Some(narration));
        let signal = interp.run(
            &[run_agent("slow", Prompt::File("docs/agents/fix.md".into()))],
            &c,
        );
        assert!(matches!(signal, Signal::Fault(_)));
        let lines = captured.trimmed();
        // The prior `[wf]` reason line names the bare agent (no prompt token)…
        let wf = lines
            .iter()
            .position(|l| l.contains("[wf] run_agent: slow timed out after 20ms - sending SIGKILL"))
            .expect("the prior wf reason line");
        // …while the `[SIG]` exit line carries the full label (name + prompt token),
        // matching the card's `[SIG] run_agent: coder  prompt_file=… (killed by SIGKILL)`.
        let sig = lines
            .iter()
            .position(|l| {
                l.contains(
                    "[SIG] run_agent: slow  prompt_file=docs/agents/fix.md (killed by SIGKILL)",
                )
            })
            .expect("the SIG exit line");
        assert!(wf < sig, "the wf reason precedes the SIG line: {lines:?}");
    }

    /// No afkd-narrated line is indented — after the `[svc] ` prefix every line
    /// (even a nested one) starts with its `[ … ]` tag, never whitespace: nesting is
    /// conveyed by tags alone.
    #[test]
    fn no_narrated_line_is_indented() {
        let mut p = Parts::new();
        p.fs.touch("/work/here");
        p.sandboxes.push((
            "b".into(),
            SandboxPolicy::new(afkd_config::SettingsTree::default()),
        ));
        let lines = p.narrated(&[Step::InSandbox {
            name: "b".into(),
            body: vec![Step::IsFile {
                path: "here".into(),
            }],
        }]);
        assert!(!lines.is_empty());
        for line in &lines {
            let body = line.strip_prefix("[svc] ").expect("prefixed line");
            assert!(
                body.starts_with('['),
                "narrated line must not be indented: {line:?}"
            );
        }
    }

    /// `path_exists` renders `(<dur>)` present / `(not found)` absent.
    #[test]
    fn path_exists_present_ok_dur_absent_err_not_found() {
        let p = Parts::new();
        p.fs.touch("/work/here");
        let present = p
            .narrated(&[Step::PathExists {
                path: "here".into(),
            }])
            .join("\n");
        assert!(present.contains("[OK] path_exists here (0ms)"), "{present}");
        let absent = p
            .narrated(&[Step::PathExists {
                path: "gone".into(),
            }])
            .join("\n");
        assert!(
            absent.contains("[ERR] path_exists gone (not found)"),
            "{absent}"
        );
    }

    /// `is_file` renders `(<dur>)` present / `(not a file)` otherwise. The
    /// miss label names the *predicate*, not the cause: one `FileSystem` probe
    /// cannot tell an absent path from a directory, so both read `not a file`.
    #[test]
    fn is_file_present_ok_dur_otherwise_err_not_a_file() {
        let p = Parts::new();
        p.fs.touch("/work/here");
        p.fs.mkdir("/work/adir");
        let present = p
            .narrated(&[Step::IsFile {
                path: "here".into(),
            }])
            .join("\n");
        assert!(present.contains("[OK] is_file here (0ms)"), "{present}");
        for path in ["gone", "adir"] {
            let miss = p.narrated(&[Step::IsFile { path: path.into() }]).join("\n");
            assert!(
                miss.contains(&format!("[ERR] is_file {path} (not a file)")),
                "{miss}"
            );
        }
    }

    /// `is_dir` renders `(<dur>)` for a directory / `(not a directory)` for a
    /// missing path or a regular file (mirrors `is_file`).
    #[test]
    fn is_dir_present_ok_dur_otherwise_err_not_a_directory() {
        let p = Parts::new();
        p.fs.mkdir("/work/adir");
        p.fs.touch("/work/afile");
        let present = p
            .narrated(&[Step::IsDir {
                path: "adir".into(),
            }])
            .join("\n");
        assert!(present.contains("[OK] is_dir adir (0ms)"), "{present}");
        for path in ["gone", "afile"] {
            let miss = p.narrated(&[Step::IsDir { path: path.into() }]).join("\n");
            assert!(
                miss.contains(&format!("[ERR] is_dir {path} (not a directory)")),
                "{miss}"
            );
        }
    }

    /// After the flip, `delete_file` narrates `[OK] (deleted, <dur>)`
    /// when a file was removed, `[ERR] (absent)` for a bare delete of a missing
    /// target, and `[OK] (absent)` when `{ force true }` makes the miss a no-op.
    #[test]
    fn delete_file_deleted_then_absent_err_then_force_absent_ok() {
        let p = Parts::new();
        p.fs.touch("/work/here");
        let deleted = p
            .narrated(&[Step::DeleteFile {
                path: "here".into(),
                props: SettingsTree::default(),
            }])
            .join("\n");
        assert!(
            deleted.contains("[OK] delete_file here (deleted, 0ms)"),
            "{deleted}"
        );
        let absent_bare = p
            .narrated(&[Step::DeleteFile {
                path: "gone".into(),
                props: SettingsTree::default(),
            }])
            .join("\n");
        assert!(
            absent_bare.contains("[ERR] delete_file gone (absent)"),
            "{absent_bare}"
        );
        let absent_force = p
            .narrated(&[Step::DeleteFile {
                path: "gone".into(),
                props: force_props(),
            }])
            .join("\n");
        assert!(
            absent_force.contains("[OK] delete_file gone (absent)"),
            "{absent_force}"
        );
    }

    /// `in_worktree` emits `[wt]` enter/leave around the body.
    #[test]
    fn in_worktree_emits_wt_enter_leave() {
        let p = Parts::new();
        p.fs.touch("/wt/run1/marker");
        let lines = p.narrated(&[Step::InWorktree {
            rev: "main".into(),
            body: vec![Step::IsFile {
                path: "marker".into(),
            }],
        }]);
        let enter = lines
            .iter()
            .position(|l| l.contains("[wt] enter in_worktree main"))
            .expect("enter line");
        let leave = lines
            .iter()
            .position(|l| l.contains("[wt] leave in_worktree main"))
            .expect("leave line");
        assert!(enter < leave, "enter precedes leave: {lines:?}");
    }

    /// `in_sandbox` emits `[sbox]` enter/leave.
    #[test]
    fn in_sandbox_emits_sbox_enter_leave() {
        let mut p = Parts::new();
        p.sandboxes.push((
            "repo-only".into(),
            SandboxPolicy::new(afkd_config::SettingsTree::default()),
        ));
        let lines = p.narrated(&[Step::InSandbox {
            name: "repo-only".into(),
            body: Vec::new(),
        }]);
        assert_eq!(
            lines,
            vec![
                "[svc] [sbox] enter repo-only".to_string(),
                "[svc] [sbox] leave repo-only".to_string(),
            ],
        );
    }

    // ---- late-binding run-context `@{run:…}` (card: everywhere, not just sandbox) ----

    /// A realistic per-run scratch dir: the stamped, namespaced run directory afkd
    /// actually mints (`afkd::selfdev` — note the `::` in the service name).
    const RUN_DIR: &str =
        "/home/u/.local/state/afkd/runs/afkd::selfdev/260721-073711-card-RpIanT60-1";

    /// A context shaped like a real run's: `scratch_dir` set to a stamped run dir, so
    /// `run_context_map` yields `scratch_dir`=`RUN_DIR` and `name`=its leaf. The
    /// `AFKD_SCRATCH_DIR` env var still rides in `extra_env` (the child-env value afkd
    /// injects, exactly as `context_for` leaves it), but the late bind reads
    /// `scratch_dir` — so no `env` value can move it.
    fn run_ctx() -> RunContext {
        let mut c = RunContext::new(
            "/work",
            RUN_DIR,
            RunToken::new("260721-073711-card-RpIanT60-1"),
        );
        c.extra_env.insert(ENV_SCRATCH_DIR.into(), RUN_DIR.into());
        c
    }

    #[test]
    fn a_guard_late_binds_the_scratch_ref_and_sees_the_file() {
        // Before the late bind the guard stat'd the literal
        // `@{run:scratch_dir}/design.ok` and silently read false.
        let p = Parts::new();
        p.fs.put(format!("{RUN_DIR}/design.ok"), "");
        p.commands.push(CommandStatus::ok());
        let signal = p.run_in(
            &[Step::If {
                guard: leaf(Step::IsFile {
                    path: "@{run:scratch_dir}/design.ok".into(),
                }),
                body: vec![Step::RunCmd {
                    cmd: "echo YES".into(),
                    timeout: None,
                    detached: false,
                }],
                else_body: vec![Step::RunCmd {
                    cmd: "echo NO".into(),
                    timeout: None,
                    detached: false,
                }],
            }],
            &run_ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(p.commands.seen(), vec!["echo YES".to_string()]);
    }

    #[test]
    fn every_fs_verb_late_binds_its_path_operand() {
        // The six filesystem verbs share one path-resolution seam, so one table
        // over all of them proves the seam saw the RESOLVED path — each verb is driven
        // to its success outcome against a scratch tree seeded at the real path.
        let dir = format!("{RUN_DIR}/résumé dir");
        let file = format!("{dir}/design.ok");
        for (name, step, expect_signal) in [
            (
                "path_exists",
                Step::PathExists {
                    path: "@{run:scratch_dir}/résumé dir/design.ok".into(),
                },
                Signal::Proceed,
            ),
            (
                "is_file",
                Step::IsFile {
                    path: "@{run:scratch_dir}/résumé dir/design.ok".into(),
                },
                Signal::Proceed,
            ),
            (
                "is_dir",
                Step::IsDir {
                    path: "@{run:scratch_dir}/résumé dir".into(),
                },
                Signal::Proceed,
            ),
            (
                "create_dir",
                Step::CreateDir {
                    path: "@{run:scratch_dir}/résumé dir/new".into(),
                    props: SettingsTree::default(),
                },
                Signal::Proceed,
            ),
            (
                "delete_file",
                Step::DeleteFile {
                    path: "@{run:scratch_dir}/résumé dir/design.ok".into(),
                    props: SettingsTree::default(),
                },
                Signal::Proceed,
            ),
            (
                "delete_dir",
                Step::DeleteDir {
                    path: "@{run:scratch_dir}/résumé dir".into(),
                    props: SettingsTree::default(),
                },
                Signal::Proceed,
            ),
        ] {
            let p = Parts::new();
            p.fs.mkdir(&dir);
            if name != "delete_dir" {
                p.fs.put(&file, "");
            }
            let signal = p.run_in(std::slice::from_ref(&step), &run_ctx());
            assert_eq!(
                signal, expect_signal,
                "{name} must succeed on the real path"
            );
            // …and the seam was reached with the resolved path, never the literal.
            match name {
                "create_dir" => assert!(
                    p.fs.is_dir(Path::new(&format!("{dir}/new"))),
                    "create_dir must create the resolved path"
                ),
                "delete_file" => assert_eq!(p.fs.deleted(), vec![PathBuf::from(&file)]),
                "delete_dir" => assert!(
                    !p.fs.exists(Path::new(&dir)),
                    "delete_dir must remove the resolved path"
                ),
                _ => {}
            }
        }
    }

    #[test]
    fn run_cmd_late_binds_its_command_string_on_both_spawn_paths() {
        // A ref embedded MID-string in a real-shaped command line, awaited and
        // detached — both reach the runner resolved.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        p.commands.push_spawn(true);
        let signal = p.run_in(
            &[
                Step::RunCmd {
                    cmd: "tar -czf @{run:scratch_dir}/out.tgz -C /srv . && echo done".into(),
                    timeout: None,
                    detached: false,
                },
                Step::RunCmd {
                    cmd: "tail -F @{run:scratch_dir}/run.log".into(),
                    timeout: None,
                    detached: true,
                },
            ],
            &run_ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            p.commands.seen(),
            vec![format!("tar -czf {RUN_DIR}/out.tgz -C /srv . && echo done")]
        );
        assert_eq!(
            p.commands.detached_seen(),
            vec![format!("tail -F {RUN_DIR}/run.log")]
        );
    }

    #[test]
    fn run_agent_late_binds_its_inline_prompt_and_its_prompt_file() {
        // Both prompt forms. The inline text carries a ref mid-sentence; the
        // `prompt_file` path is composed off scratch, so the file is READ at the
        // resolved path (a literal one would fault the step as unreadable).
        use std::sync::Mutex;
        struct CapturingWorker(Mutex<Vec<WorkerTask>>);
        impl Worker for CapturingWorker {
            fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                self.0.lock().unwrap().push(task.clone());
                Ok(RunOutcome::finished())
            }
        }
        let worker = CapturingWorker(Mutex::new(Vec::new()));
        let commands = MockCommands::new();
        let fs = MockFs::new();
        fs.put(
            format!("{RUN_DIR}/plan.md"),
            "# Plan\n\nStep 1 — read the card.\n",
        );
        let worktrees = MockWorktrees::new();
        let process = MockProcessGroups::new();
        let clock = FakeClock::new([]);
        let workflows: Vec<Workflow> = Vec::new();
        let agents = vec![agent("planner")];
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            &commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        let signal = interp.run(
            &[
                run_agent(
                    "planner",
                    Prompt::Inline(
                        "Write your plan to @{run:scratch_dir}/plan.md,\nthen stop.".into(),
                    ),
                ),
                run_agent("planner", Prompt::File("@{run:scratch_dir}/plan.md".into())),
            ],
            &run_ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        let tasks = worker.0.lock().unwrap().clone();
        assert_eq!(
            tasks[0].prompt,
            format!("Write your plan to {RUN_DIR}/plan.md,\nthen stop.")
        );
        assert_eq!(tasks[1].prompt, "# Plan\n\nStep 1 — read the card.\n");
    }

    #[test]
    fn in_env_late_binds_a_binding_value_before_it_reaches_the_spawn() {
        // An `in_env` value composed off scratch reaches the child env resolved,
        // so a command reading `$OUT_DIR` writes where afkd actually made a directory.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        let signal = p.run_in(
            &[Step::InEnv {
                bindings: vec![env_literal("OUT_DIR", "@{run:scratch_dir}/out")],
                body: vec![Step::RunCmd {
                    cmd: "mkdir -p $OUT_DIR".into(),
                    timeout: None,
                    detached: false,
                }],
            }],
            &run_ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            p.commands.extra_envs()[0]
                .get("OUT_DIR")
                .map(String::as_str),
            Some(format!("{RUN_DIR}/out").as_str())
        );
    }

    #[test]
    fn run_id_late_binds_during_a_run_from_the_scratch_leaf() {
        // `@{run:name}` resolves throughout `init`/`run`/`cleanup`,
        // not just in a post-run comment — the leaf of `ctx.scratch_dir`, the SAME string
        // `RunFacts::run_id` reads back off the run dir. `write_file "@{run:name}.md"`
        // therefore names a file after the run's own run id.
        let p = Parts::new();
        p.commands.push(CommandStatus::ok());
        let signal = p.run_in(
            &[Step::RunCmd {
                cmd: "printf plan > @{run:name}.md".into(),
                timeout: None,
                detached: false,
            }],
            &run_ctx(),
        );
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            p.commands.seen(),
            vec!["printf plan > 260721-073711-card-RpIanT60-1.md".to_string()],
            "the run id (the scratch leaf) is bound during the run"
        );
    }

    #[test]
    fn an_unresolvable_ref_faults_the_step_and_never_reaches_a_seam() {
        // A context ref with no value in THIS run's context fails the
        // step naming the key — it is never used as its own literal text and no seam is
        // touched with it. A scratch dir with no final component (`/`) has no `name`, so
        // `@{run:name}` fails closed.
        let p = Parts::new();
        let c = RunContext::new("/work", "/", RunToken::new("root"));
        let signal = p.run_in(
            &[
                Step::DeleteFile {
                    path: "/srv/@{run:name}/lock".into(),
                    props: SettingsTree::default(),
                },
                Step::RunCmd {
                    cmd: "echo unreachable".into(),
                    timeout: None,
                    detached: false,
                },
            ],
            &c,
        );
        let Signal::Fault(msg) = signal else {
            panic!("expected a fault, got {signal:?}");
        };
        assert!(msg.contains("name"), "{msg}");
        assert!(
            !msg.contains("@{run:"),
            "the literal must not be echoed: {msg}"
        );
        assert!(p.fs.deleted().is_empty(), "no delete may be attempted");
        assert!(p.commands.seen().is_empty(), "the sequence must stop");
    }

    #[test]
    fn an_unresolvable_guard_ref_faults_rather_than_reading_false() {
        // So the enclosing `if` faults, naming the key, and neither branch runs. An
        // empty `scratch_dir` reads as unset, so `@{run:scratch_dir}` fails closed.
        let p = Parts::new();
        let c = RunContext::new("/work", "", RunToken::new("root"));
        let signal = p.run_in(
            &[Step::If {
                guard: leaf(Step::IsFile {
                    path: "@{run:scratch_dir}/design.ok".into(),
                }),
                body: vec![Step::RunCmd {
                    cmd: "echo YES".into(),
                    timeout: None,
                    detached: false,
                }],
                else_body: vec![Step::RunCmd {
                    cmd: "echo NO".into(),
                    timeout: None,
                    detached: false,
                }],
            }],
            &c,
        );
        let Signal::Fault(msg) = signal else {
            panic!("expected a fault, got {signal:?}");
        };
        assert!(msg.contains("scratch_dir"), "{msg}");
        assert!(p.commands.seen().is_empty(), "neither branch may run");
    }

    #[test]
    fn no_construct_leaves_a_literal_context_ref_at_run_time() {
        // One body exercising EVERY late-bound
        // construct — the six fs verbs (one composing `@{run:scratch_dir}` with the
        // `@{run:name}` leaf), an awaited and a detached `run_cmd`, both `run_agent`
        // prompt forms, an `in_env` value, and a guard — asserts over the union of every
        // observable surface (the command log, the child env, the worker task's prompt,
        // the recorded fs paths, every narration line, every trace node label) that no
        // `@{run:` literal survives and each carries the real run dir.
        //
        // The boundary this deliberately does NOT cover: **identifier** positions (a
        // `run_workflow`/`run_agent`/`in_sandbox` name, an `in_worktree` revision, a
        // binding's name) are resolved against config registries at load, so a run-time
        // context value there is meaningless and is left alone by design.
        use std::sync::Mutex;
        struct CapturingWorker(Mutex<Vec<WorkerTask>>);
        impl Worker for CapturingWorker {
            fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
                self.0.lock().unwrap().push(task.clone());
                Ok(RunOutcome::finished())
            }
        }
        let worker = CapturingWorker(Mutex::new(Vec::new()));
        let mut p = Parts::new();
        p.agents = vec![agent("planner")];
        // A realistic scratch tree: a unicode, spaced directory and a composite file.
        p.fs.mkdir(RUN_DIR);
        p.fs.mkdir(format!("{RUN_DIR}/résumé dir"));
        p.fs.put(format!("{RUN_DIR}/résumé dir/design.ok"), "");
        p.fs.put(format!("{RUN_DIR}/prompt.md"), "read the card");
        p.commands.push(CommandStatus::ok()); // guard leaf
        p.commands.push(CommandStatus::ok()); // awaited body command
        p.commands.push_spawn(true);
        let body = vec![
            Step::PathExists {
                path: "@{run:scratch_dir}/résumé dir/design.ok".into(),
            },
            Step::IsFile {
                path: "@{run:scratch_dir}/résumé dir/design.ok".into(),
            },
            Step::IsDir {
                path: "@{run:scratch_dir}/résumé dir".into(),
            },
            Step::CreateDir {
                path: "@{run:scratch_dir}/out-@{run:name}".into(),
                props: SettingsTree::default(),
            },
            Step::DeleteFile {
                path: "@{run:scratch_dir}/résumé dir/design.ok".into(),
                props: SettingsTree::default(),
            },
            Step::DeleteDir {
                path: "@{run:scratch_dir}/résumé dir".into(),
                props: SettingsTree::default(),
            },
            run_agent(
                "planner",
                Prompt::Inline("write to @{run:scratch_dir}/plan.md".into()),
            ),
            run_agent(
                "planner",
                Prompt::File("@{run:scratch_dir}/prompt.md".into()),
            ),
            Step::RunCmd {
                cmd: "tail -F @{run:scratch_dir}/run.log".into(),
                timeout: None,
                detached: true,
            },
        ];
        let steps = vec![Step::InEnv {
            bindings: vec![env_literal("OUT_DIR", "@{run:scratch_dir}/out")],
            body: vec![Step::If {
                guard: leaf(Step::RunCmd {
                    cmd: "test -d @{run:scratch_dir}".into(),
                    timeout: None,
                    detached: false,
                }),
                body: {
                    let mut b = body;
                    b.push(Step::RunCmd {
                        cmd: "cp @{run:scratch_dir}/plan.md $OUT_DIR/".into(),
                        timeout: None,
                        detached: false,
                    });
                    b
                },
                else_body: vec![],
            }],
        }];

        let interp = Interpreter::new(
            &worker,
            &p.commands,
            &p.plugin_commands,
            &p.fs,
            &p.worktrees,
            &p.workflows,
            &p.agents,
            &p.process,
            &p.clock,
            &p.sandboxes,
            &p.skill_prep,
        );
        let captured = crate::testutil::RecordingSink::shared();
        let rec = std::sync::Arc::new(RecordingTrace(std::sync::Mutex::new(Vec::new())));
        let c = run_ctx()
            .with_narration(Some(crate::log::CapturedOutput {
                sink: std::sync::Arc::clone(&captured) as std::sync::Arc<dyn crate::log::LogSink>,
                prefix: std::sync::Arc::from(&b"[svc] "[..]),
                node: None,
            }))
            .with_trace(TraceHandle::new(
                std::sync::Arc::clone(&rec) as std::sync::Arc<dyn TraceSink>,
                "svc",
                std::sync::Arc::new(crate::logclock::EpochLogClock),
            ));
        assert_eq!(interp.run(&steps, &c), Signal::Proceed);

        // The union of every surface a step's operand can be observed through.
        let mut observed: Vec<String> = Vec::new();
        observed.extend(p.commands.seen());
        observed.extend(p.commands.detached_seen());
        observed.extend(
            p.commands
                .extra_envs()
                .iter()
                .flat_map(|env| env.values().cloned()),
        );
        observed.extend(worker.0.lock().unwrap().iter().map(|t| t.prompt.clone()));
        observed.extend(
            p.fs.deleted()
                .iter()
                .map(|path| path.to_string_lossy().into_owned()),
        );
        observed.extend(captured.trimmed());
        observed.extend(rec.0.lock().unwrap().iter().filter_map(|ev| match ev {
            TraceEvent::Opened { node, .. } => Some(format!("{} {}", node.label, node.detail)),
            TraceEvent::Relabeled { label, .. } => Some(label.clone()),
            TraceEvent::Closed { .. } => None,
        }));

        assert!(
            observed.iter().any(|s| s.contains(RUN_DIR)),
            "the resolved run dir must be observable: {observed:#?}"
        );
        for line in &observed {
            assert!(
                !line.contains("@{run:"),
                "a literal run-context ref survived to run time: {line:?}"
            );
        }
    }

    /// A true `if`-guard emits the `-> true` decision arrow.
    #[test]
    fn if_true_emits_decision_arrow_true() {
        let p = Parts::new();
        p.commands.push(CommandStatus::ok()); // guard true
        let joined = p.narrated(&[if_cmd("test -f x", Vec::new())]).join("\n");
        assert!(joined.contains("[if] test -f x -> true"), "{joined}");
    }
}
