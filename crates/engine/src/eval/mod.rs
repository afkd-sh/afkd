//! The v2 evaluator (lang-v2 §5-§9, §14, §19): runs the code a checked program
//! lowers to, a proc body or a service slot, against a run's [`RunContext`].
//!
//! [`Interpreter`] is the entry the runners call: it borrows the seams (the
//! [`Worker`], a [`CommandRunner`], a [`FileSystem`], a [`Worktrees`], a
//! [`ProcessGroups`], a [`Clock`], a [`UnixClock`]) and never touches the outside world itself, and
//! [`Interpreter::run`] runs one [`Body`], inside the service's sandbox when it names
//! one.
//!
//! It holds locals with value semantics ([`frame`], [`value`]), evaluates §6's
//! expressions ([`expr`]), runs §7's statements, calls procs as `Workflow` trace
//! nodes, runs `$` commands and `sh(...)` through the [`CommandRunner`] seam, sends to
//! agents ([`agent`]) and runs the std namespaces ([`stdlib`]) through the
//! interpreter's leaves ([`leaves`]), and applies §7.9's rule: no call or send fails
//! the run by itself, used or not; only a `$` line, `fail`, a failed proc and the
//! always-fatal faults do.
//!
//! Decisions the spec leaves to the evaluator:
//! - **A fault names where it happened**: `<file>:<line>: <message>`, the line of the
//!   statement running in the frame's own file, so a fault inside a proc names the
//!   proc's line and reaches the caller unchanged. `fail()` with no reason reads `failed`,
//!   in a statement or an expression.
//! - **A proc's trace node is labelled with its identity** (§3.6): `lib.tidy`, or bare
//!   `tidy` in `package main`, of kind [`NodeKind::Workflow`].
//! - **A `$` line's failure names its exit status**, `exit status N`, `timed out after
//!   10m`, or `killed by a signal`: the command seam's status carries no signal number,
//!   where `sh`'s result names it (`killed by SIGTERM`).
//! - **A `$` command used as a value runs as `sh` with its defaults** (§7.11):
//!   captured, in the current directory, bounded at 10m, so its `core.Process_Result` and
//!   trace node are `sh`'s. Only the statement form goes through the plain command seam,
//!   under the same 10m bound.
//! - **`sh`'s list form runs through `/bin/sh` too**, as `"$@"` with the items as its
//!   positional arguments, and is shown as its items shell-quoted where they need it.
//! - **`result.error`** is empty when ok, else `exit status N`, `killed by SIGTERM`,
//!   `timed out after 10m` (the language's own duration spelling) or the host's text;
//!   `code` is -1 whenever there is no exit status, and a detached call that launched
//!   is ok with code 0.
//! - **`??` evaluates its right side only when its left is `nil`** (§6.4 says what
//!   the value is, not that the unused side runs).
//! - **A missing map key reads as `nil`** (§5.7), through a field or an index; adding to
//!   one (`m[k] += v`) still fails the run, since a write reads nothing.
//! - **Operators are lang's**: over plain data every arithmetic, comparison and `in`
//!   goes through the function the constant evaluator applies, so load and run agree
//!   by construction.
//! - **A service stop ends the code between statements** with the fault `stopped`, so a
//!   loop of used `sh` results does not keep spawning after its service is stopped. A
//!   daemon drain does not: it only winds the stop down, so the run runs to its end and
//!   its interruptible waits (`time.sleep`, a `daemon.*` wait) return early.
//! - **The current directory is the context's working dir** (§19.3), which the
//!   service runner sets to its `work_dir`; a per-call `cwd` resolves against it.
//! - **A send runs the agent** with the prompt inline: an `Agent` trace node labelled
//!   with the agent and a 40-character prompt snippet, `[RUN] run_agent: …` narration,
//!   the agent's deadline, skills and task facts, so `session per_claim` keys a
//!   conversation by claim, service and agent as `@{run:thread}` does (§9.4). Its usage
//!   folds into the slot's.
//! - **A session value** (§9.5) is its agent and its conversation's key. `session_open`
//!   given a key keeps it as is, so it is the key space of the agent's `session`
//!   setting: the provider folds it with the service and agent names, and it resumes
//!   across runs. Without one the key is `<run token>/session-<n>`, `n` from the run's
//!   counter (`RunContext::session_seq`), unique across the run's slots, procs and
//!   branches, so nothing else can name that conversation. An empty key fails the run.
//!   Two sessions are `==` when they name one conversation.
//! - **A send on a session is a send** whose task carries the key, which wins over
//!   the agent's setting; its reply and timeout are a plain send's.
//!   Within a run, sends on one conversation take turns on its gate, whichever handle
//!   they go through; one that waited its turn checks for a stop before it sends, so a
//!   cancelled `parallel` branch ends `stopped` rather than starting an agent.
//! - **A reply's fields** (`claude.Reply`, `codex.Reply`, a plugin kind's `<leaf>.Reply`):
//!   `session` is the conversation id the provider resumed or created, `""` on a cold
//!   start; `cost` is the US dollars claude reported, a `float`, `0.0` when unreported;
//!   `turns` is 0 when unreported. A failed send has empty `text` and `session`, a `cost`
//!   of `0.0`, and an `error` in the narration's words: `stopped at its turn limit`, `no reply`,
//!   `timed out after 20m`, `ended with 2 background tasks running`, `unknown agent`,
//!   or the worker's own text.
//!   A plugin kind's reply also reads the fields its manifest declares, typed as
//!   declared and shadowing a compiled-in `cost`/`turns`/`session` of the same name; a
//!   failed send reads each at its type's zero, as the worker's
//!   [`blank_reply_fields`](crate::worker::Worker::blank_reply_fields) gives it.
//! - **The std namespaces keep afkd's narration spellings** (`create_dir`, `afkd_queue`,
//!   `sleep`, …) for their nodes and lines, and their values are not late-bound again, so
//!   text holding `@{run:` stays literal.
//!   `daemon.start/stop/restart/run` open a `Lifecycle` node `daemon.<verb> <name>`, and
//!   `git.*` a `Cmd` node of its git line.
//! - **An action on the running service is deferred** (§8.4, §19.6): `self`, its own
//!   identity, or the family base its copy belongs to. It is queued, reads ok, and is
//!   sent when the slot's code ends, ok or failed, to the one copy, or the whole family
//!   for a family base; a proc has no service of its own, so it is never sent at proc
//!   return. `wait=true` on one fails the run.
//! - **`git.is_merged`** is exit 0 `true` and exit 1 `false`, each beside `nil`; any
//!   other end is `false` beside a `git.Error` naming the exit status and git's stderr.
//! - **`env.get(name)`** reads the daemon's environment when evaluated; unset is `nil`,
//!   empty is the empty string, and a value that is not unicode fails the run.
//! - **A `with` scope tears down on every way out** (§15, §19.7): `with sandbox(s)`
//!   pushes the sandbox onto the context's confinement stack, so nested ones stack outer
//!   to inner and the spawn chokepoint takes their meet (§10.2); `with
//!   git.worktree(rev)` cuts a worktree, a `Worktree` node narrated `[wt] enter
//!   in_worktree <rev>` and torn down after; `with env.vars(m)` overlays the context's
//!   environment, the inner scope winning; a plugin's withable asks its plugin to set the scope up and to tear it
//!   down, over the route its actions take ([`crate::action`]), and a teardown the plugin
//!   refuses is narrated `[ERR]` and changes nothing. The body's end, `return`, `break`,
//!   `fail`, a failure and a stop all leave through the teardown, and nested scopes
//!   unwind innermost first.
//! - **`with env.vars` opens no trace node**: its values may be secrets, and there is
//!   no node kind for it. That is a known gap against §19.8's one node per `with` scope.
//! - **A plugin scope opens no trace node either**, as a plugin action opens none: there
//!   is no node kind for it.
//! - **A `parallel` branch runs under a run token of its own**, `<run>+<n>`, `n` drawn
//!   from the run's counter (`RunContext::branch_seq`), so it is unique across every
//!   slot and nested `parallel` of one run. The branch's commands, agents and worktree
//!   branch are keyed by it, and it is the `run_token` its worker is handed; a kill
//!   aimed at the run still reaches it (`RunToken::covers`). A `with git.worktree`
//!   directly inside another in one branch reuses the token, so its worktree cannot be
//!   cut and the inner `with` fails.
//! - **The first failing branch cancels the rest** (§7.7): no further branch starts,
//!   the branches' stop is flipped so each ends `stopped` at its next statement, and
//!   every branch still running has its process groups, its agents' included, sent
//!   SIGTERM, then SIGKILL after 10s. The statement fails with that first branch's own
//!   fault; the others' are dropped.
//! - **`parallel`'s node** is a `Parallel` node labelled `parallel`, or
//!   `parallel(max=N)`; each branch that started is a child `branch <i>`, 1-based in
//!   written or iteration order, closed `Killed` when it ended after being cancelled.
//! - **A plugin action is one request to the plugin** (§16.3, [`crate::action`]): over the
//!   running trigger child the context carries when it serves that plugin, and otherwise
//!   to a child the interpreter's [`PluginCalls`] seam starts for that one call. Its arguments are
//!   evaluated to data, a bare enum word as its text, its answer `nil` when ok and
//!   otherwise a `<leaf>.Error` whose `message` is the plugin's error. An action its
//!   plugin does not declare, and a value read where no trigger of its plugin runs, fail
//!   the run.
//! - **A slot is passed its run's data by position** (§12.6, [`slot`]): `run` when its
//!   kind passes one ([`ir::Code::passed_run`]), then the payload its trigger stamped,
//!   then the outcome after the run, bound to the names the slot's head gives them. A
//!   hook run before the run, such as `on_claim`, is passed the payload alone: no run
//!   exists yet. A base `on_start()`/`on_stop()` names none, so it binds nothing
//!   whatever the context carries.
//! - **`run`** is a `core.Run` built from the slot's context: `scratch_dir` its scratch
//!   dir, and `id` that dir's name, the leaf `@{run:name}` renders and `afkd runs` lists.
//!   A post-run hook runs in the deciding attempt's dir, so its `run` is that attempt's.
//! - **`changes`** is the list of paths that passed the `fswatch` filter in the window that
//!   fired the run, relative to the service's work dir when under it, sorted and
//!   de-duplicated; a forced run's is empty. **`request`** is the `webhook.Request`
//!   that rang the doorbell, the latest of a burst, its path's secret redacted to
//!   `/hook/***`; a forced run's is empty. **`item`** is the claimed unit's handle, its
//!   `id`, its `key` and the fields its manifest declares, as the plugin handed them over
//!   with the claim and fixed for every slot the unit reaches. A declared field the plugin
//!   did not send fails the run when read, `<plugin> sent no <field> for this <noun>`.
//! - **`outcome`** is a `core.Outcome`: `ok` the hook's verdict (true for `on_done` and
//!   `on_park`), `duration` the deciding attempt's, and `error` its fault, `failed` when
//!   it failed with none, `""` when ok.
//! - **Built-in values are maps at run time**, as structs are, and a handle is a value of
//!   its own that knows which declared fields its plugin sent: the checker keeps their
//!   types apart and their fields read-only.
//! - **A parameter the run did not pass** fails the run when read, `slot parameter <name>
//!   is not passed to this run`; a slot that only names it runs. Only a trigger that
//!   stamps no payload its kind names gets there.
//! - **A multi-value return is one `Val::Values`**, unpacked by a destructuring and
//!   dropped by `_ =`.
//! - **A package's error** (§5.4) is a `Val::Error`, and `nil` when the call worked. Its
//!   `path` is the path as the call was given it, not as the work dir resolves it. Its
//!   `message` is the leaf's own fault text for the `fs` writes and `daemon.*` (`file not found:
//!   x`, `timed out after 30s`), and the bare reason for `fs.read_file`, `fs.write_file`,
//!   `git.is_merged`, the strconv parses and the json getters (`no such file`, `no such
//!   directory`, `exit status 128: fatal: …`, `not a number`, `out of range`,
//!   `items[0].id is a number, not a string`).
//! - **A value-and-error std call is a `Val::Values`** (§7.9): `fs.read_file`'s text, `""` on
//!   failure, and `nil` or its `fs.Error` (§14.2); `git.is_merged`'s answer, `false` on
//!   failure, and `nil` or its `git.Error` (§14.5); a strconv parse's number, `0` on failure,
//!   and `nil` or its `strconv.Error` (§14.9); a json single getter's `T?`, `nil` on failure,
//!   or a list getter's list, `[]` on failure, and `nil` or its `json.Error` (§14.10). The
//!   checker lets it stand only where several values do.
//! - **A fault the run's record does not already name is recorded when the slot's code
//!   ends**: every fault but a failed `$` line's, whose `Cmd` node and `[ERR]` line name
//!   it. It is recorded as a `Lifecycle` node labelled with the located reason, closed
//!   failed, and a `[fail] <reason>` line, so `afkd runs` reads the run
//!   failed and a run that faults before its first step still leaves a trace. A slot run
//!   in its service's sandbox records it inside the `Sandbox` node, before `[sbox] leave`.

mod agent;
mod expr;
#[cfg(test)]
mod fixture;
mod frame;
mod json;
mod leaves;
mod node;
mod parallel;
mod scope;
mod slot;
mod stdlib;
mod value;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afkd_lang::ast::{AssignOp, DefKind};
use afkd_lang::ir::{self, Arg, Iter, Part, StmtKind};
use afkd_lang::{Agent, Queue, Value, Workflow};

use crate::action::{NoPluginCalls, PluginCalls};
use crate::clock::Clock;
use crate::command::{shell_quote, CommandRunner, ShellCommand, ShellEnd, ShellRequest};
use crate::context::RunContext;
use crate::control::ServiceControl;
use crate::filesystem::FileSystem;
use crate::narrate::signal_name;
use crate::process::ProcessGroups;
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::SkillPrep;
use crate::step::{Body, RunFacts};
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus};
use crate::wallclock::UnixClock;
use crate::worker::Worker;
use crate::worktree::Worktrees;

use frame::{located, Frame, PathStep};
use node::{add_opt, Flow};
use scope::sandbox_node;
use stdlib::{bound, captured, SH_TIMEOUT};
use value::{CallResult, Val};

/// Runs a service's code slots against a [`RunContext`], over the seams and registries
/// it borrows for one run.
///
/// Holds no state of its own, so the same interpreter can run many bodies. Every seam is
/// `Sync`: a `parallel` (§7.7) runs its branches on scoped threads that each borrow the
/// interpreter (and so each seam) concurrently, and a send races its worker on one. The
/// real adapters are `Sync`; the test doubles use interior mutability behind a `Mutex`
/// (not `RefCell`) for the same reason.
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
    /// The clock seam (ADR-0009 §8): `time.sleep` and a `daemon.*` wait wait on it via
    /// [`Clock::wait`] — the same interruptible wait the interval trigger uses — so
    /// `FakeClock` drives them in tests without really sleeping; proc calls and sends
    /// are timed on it.
    clock: &'a (dyn Clock + Sync),
    /// `time.now`'s wall reading (§14.8), beside the monotonic one `clock` gives.
    unix: &'a (dyn UnixClock + Sync),
    /// Every proc, as the workflow it lowered to: named by identity, holding its code.
    procs: &'a [Workflow],
    /// The agents sends name.
    agents: &'a [Agent],
    /// The named confinement policies a sandbox scope resolves against (ADR-0015 §2).
    /// Each entry pairs a top-level `sandbox` name with its **opaque** [`SandboxPolicy`]
    /// attachment, assembled key-blind by the wiring (it only *moves* the policy tree —
    /// it reads no intent key). A scope looks a name up here and pushes the attachment
    /// onto the run's confinement stack for the body's dynamic extent; the meet over the
    /// resulting stack is the `afkd-sandbox` algebra's job at the chokepoint (ADR-0011 §6).
    sandboxes: &'a [(String, SandboxPolicy)],
    /// The skill-preparation config (ADR-0017 §4/§8 Revision §2): the search roots a
    /// skill name resolves under and the `kind → staging-subdir` map. A send reads it to
    /// resolve, stage (under scratch), and grant an agent's skills (read-only
    /// carve-outs). Empty (no roots, no kinds) ⇒ skill staging is a no-op.
    skill_prep: &'a SkillPrep,
    /// The declared queue lanes, whose capacity `daemon.reset_capacity` restores
    /// (§11.3). Empty unless the wiring passed them through [`Self::with_queues`].
    queues: &'a [Queue],
    /// Runs a plugin action no trigger child in the context serves, in a child of its
    /// own (§16.3). The default [`NoPluginCalls`] faults every call until the wiring
    /// passes the app's adapter through [`Self::with_plugin_calls`].
    plugin_calls: &'a (dyn PluginCalls + Sync),
}

impl<'a> Interpreter<'a> {
    /// Build an interpreter over the given seams and registries.
    ///
    /// The parameter count is the seam roster itself — one positional per seam
    /// the interpreter borrows (worker, commands, fs, worktrees, process, clock, unix) plus
    /// the registries — so the lint's "bundle into a struct" advice would only move the
    /// same list behind a parallel type. Each is a distinct concept seam (ADR-0005
    /// decision 8), so they stay positional.
    #[allow(clippy::too_many_arguments)]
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
            procs,
            agents,
            sandboxes,
            skill_prep,
            queues: &[],
            plugin_calls: &NoPluginCalls,
        }
    }

    /// This interpreter over the declared queue lanes `queues`, which
    /// `daemon.reset_capacity` reads a lane's declared capacity from (§11.3).
    pub fn with_queues(mut self, queues: &'a [Queue]) -> Self {
        self.queues = queues;
        self
    }

    /// This interpreter with `plugin_calls` as the seam a plugin action outside its
    /// service's own trigger child is sent through (§16.3).
    pub fn with_plugin_calls(mut self, plugin_calls: &'a (dyn PluginCalls + Sync)) -> Self {
        self.plugin_calls = plugin_calls;
        self
    }

    /// Runs `body` in `ctx` and returns the [`RunFacts`] it produced: its terminal
    /// [`Signal`] plus the summed usage of its sends. An empty body proceeds and records
    /// nothing. A confined body runs inside its sandbox's `Sandbox` node and `[sbox]`
    /// pair, which closes with the code's usage.
    ///
    /// The `duration` is left [`Duration::ZERO`]: the authoritative run span is stamped
    /// later by the `ReportingRunner` bracket (ADR-0024), not measured a second time here.
    /// The `run_id` is left `None` for the same reason: the interpreter does not own the
    /// run directory, so the `ServiceRunner` stamps it from the dir it used.
    pub fn run(&self, body: &Body, ctx: &RunContext) -> RunFacts {
        let Some(code) = body.code() else {
            return RunFacts::none();
        };
        let flow = match body.sandbox() {
            None => self.code_flow(code, ctx),
            Some(name) => {
                self.traced(Some(sandbox_node(name)), ctx, |ctx| {
                    self.sandbox_scope(name, ctx, |inner| self.code_flow(code, inner))
                })
                .0
            }
        };
        RunFacts {
            outcome: flow.signal,
            duration: Duration::ZERO,
            cost: flow.cost,
            turns: flow.turns,
            tokens: flow.tokens,
            run_id: None,
        }
    }

    /// Runs `code` as a [`Flow`] carrying its sends' usage, so a node around it closes
    /// with that usage.
    fn code_flow(&self, code: &ir::Code, ctx: &RunContext) -> Flow {
        let ran = run_code(self, code, ctx);
        Flow {
            cost: ran.cost,
            turns: ran.turns,
            tokens: ran.tokens,
            ..Flow::of(ran.signal)
        }
    }
}

/// How a code slot ended, and the usage of the sends it made.
struct Ran {
    signal: Signal,
    cost: f64,
    turns: Option<u32>,
    tokens: Option<u64>,
}

/// The summed usage of a run's sends, folded as the interpreter folds `run_agent`'s.
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    cost: f64,
    turns: Option<u32>,
    tokens: Option<u64>,
}

/// A `daemon.*` service action on the running service, sent when its code ends (§19.6).
struct SelfAction {
    command: ServiceControl,
    /// Addressed to the family base the running copy belongs to, so every copy.
    family: bool,
}

/// Why the code failed, already located.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fault {
    pub(crate) reason: String,
    /// The run's record already names this fault: a failed `$` line's `Cmd` node
    /// closed failed and the command seam narrated its `[ERR]`.
    pub(crate) recorded: bool,
}

impl Fault {
    /// This fault, marked as one the run's record already names.
    fn recorded(self) -> Self {
        Self {
            recorded: true,
            ..self
        }
    }
}

/// How a statement ended, a fault aside.
enum Ctl {
    /// Carry on with the next statement.
    Next,
    /// Leave the innermost `for`.
    Break,
    /// Leave the proc or slot, with the proc's value if it returns one.
    Return(Option<Val>),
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
/// [`Signal::Fault`] with a located reason when it fails. The actions it deferred on
/// its own service are sent once it has ended, either way.
fn run_code(interp: &Interpreter<'_>, code: &ir::Code, ctx: &RunContext) -> Ran {
    let evaluator = Evaluator {
        seams: interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
    };
    let ended = if code.params.is_empty() {
        let mut frame = Frame::slot(
            code.file.clone(),
            code.line,
            &code.slot_params,
            slot::slot_args(ctx, code.passed_run),
        );
        evaluator.block(&mut frame, &code.body, ctx).map(drop)
    } else {
        Err(located(
            &code.file,
            code.line,
            "a proc takes parameters: call it from code",
        ))
    };
    let signal = match ended {
        Ok(()) => Signal::Proceed,
        Err(fault) => {
            if !fault.recorded {
                record_fault(interp, ctx, &fault.reason);
            }
            Signal::Fault(fault.reason)
        }
    };
    for action in std::mem::take(&mut *lock(&evaluator.deferred)) {
        if action.family {
            ctx.control.send_family(action.command);
        } else {
            ctx.control.send(action.command);
        }
    }
    let usage = *lock(&evaluator.usage);
    Ran {
        signal,
        cost: usage.cost,
        turns: usage.turns,
        tokens: usage.tokens,
    }
}

/// Records a fault the run's record does not yet name: a `Lifecycle` node labelled with
/// the located `reason`, closed failed, and a `[fail]` line, so the run reads failed and
/// a run that faults before any step leaves a trace.
fn record_fault(interp: &Interpreter<'_>, ctx: &RunContext, reason: &str) {
    let id = ctx.trace.opened(
        ctx.trace_node,
        NodeKind::Lifecycle,
        reason.to_string(),
        String::new(),
    );
    interp.narrate(&ctx.with_node(id), "fail", reason);
    ctx.trace
        .closed(id, NodeStatus::Failed, 0, None, None, None, None);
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

    fn stmt(&self, frame: &mut Frame, stmt: &ir::Stmt, ctx: &RunContext) -> Result<Ctl, Fault> {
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
            StmtKind::Assign { target, op, value } => {
                let (root, path) = self.target(frame, target, ctx)?;
                let value = self.eval(frame, value, ctx)?;
                frame.assign(root, &path, *op, value)?;
            }
            // The targets' indexes first, then the value, as a single assignment.
            StmtKind::AssignMany { targets, value } => {
                let places = targets
                    .iter()
                    .map(|target| match target {
                        Some(target) => self.target(frame, target, ctx).map(Some),
                        None => Ok(None),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let values = self.eval(frame, value, ctx)?;
                for (place, value) in places
                    .into_iter()
                    .zip(unpack(frame, values, targets.len())?)
                {
                    if let Some((root, path)) = place {
                        frame.assign(root, &path, AssignOp::Set, value)?;
                    }
                }
            }
            // §7.9: `_ =` drops the value on purpose.
            StmtKind::Discard(value) => {
                self.eval(frame, value, ctx)?;
            }
            StmtKind::If(stmt) => return self.if_(frame, stmt, ctx),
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
            StmtKind::Fail(reason) => return Err(self.fail(frame, reason.as_ref(), ctx)),
            StmtKind::Block(block) => return self.block(frame, block, ctx),
            // §7.9: a call or send on its own drops its value; nothing about it fails the
            // run.
            StmtKind::Expr(value) => {
                self.eval(frame, value, ctx)?;
            }
            StmtKind::Shell(parts) => self.dollar(frame, parts, ctx)?,
            StmtKind::Parallel { max, body } => {
                return self.parallel(frame, max.as_ref(), body, ctx)
            }
            StmtKind::With { scope, body } => return self.with_(frame, scope, body, ctx),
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
                        Ctl::Next => {}
                        Ctl::Break => break,
                        ret @ Ctl::Return(_) => return Ok(ret),
                    }
                }
            }
            Iter::Expr(iter) => {
                for (key, value) in self.pairs(frame, iter, ctx)? {
                    match self.iteration(frame, stmt, key, value, ctx)? {
                        Ctl::Next => {}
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
    fn dollar(&self, frame: &mut Frame, parts: &[Part], ctx: &RunContext) -> Result<(), Fault> {
        let line = self.command_line(frame, parts, ctx)?;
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
        ctx.trace.closed(
            id,
            status,
            millis(outcome.elapsed),
            Some(outcome.out),
            None,
            None,
            None,
        );
        if outcome.status.succeeded() {
            return Ok(());
        }
        let error = match outcome.status.exit_code() {
            Some(code) => format!("exit status {code}"),
            None if outcome.status.was_timed_out() => {
                format!("timed out after {}", spelled(SH_TIMEOUT))
            }
            None => "killed by a signal".to_string(),
        };
        Err(frame
            .fault(format!("command failed: {line} ({error})"))
            .recorded())
    }

    /// A `$` command as a value (§7.11): its [command line](Self::command_line) run as
    /// `sh` runs one with its defaults, its outcome a `core.Process_Result` that the
    /// statement holding it uses (§7.9).
    fn dollar_value(
        &self,
        frame: &mut Frame,
        parts: &[Part],
        ctx: &RunContext,
    ) -> Result<CallResult, Fault> {
        let line = self.command_line(frame, parts, ctx)?;
        Ok(self.shell(captured(line), &BTreeMap::new(), ctx))
    }

    /// A `$` command's text: the raw text, each `#{…}` shell-quoted as one word.
    fn command_line(
        &self,
        frame: &mut Frame,
        parts: &[Part],
        ctx: &RunContext,
    ) -> Result<String, Fault> {
        let mut line = String::new();
        for part in parts {
            match part {
                Part::Text(text) => line.push_str(text),
                Part::Interp(expr) => {
                    let value = self.eval(frame, expr, ctx)?;
                    let text = value.interp_text().map_err(|m| frame.fault(m))?;
                    line.push_str(&shell_quote(&text));
                }
            }
        }
        Ok(line)
    }

    /// A proc call (§8.2) as a `Workflow` node named by its identity (§8.5): its
    /// arguments evaluated left to right in the caller's frame and copied into a
    /// frame of its own.
    fn call_proc(
        &self,
        frame: &mut Frame,
        identity: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let code = self
            .seams
            .procs
            .iter()
            .find(|workflow| workflow.name == identity)
            .map(|workflow| &workflow.code)
            .ok_or_else(|| frame.fault(format!("unknown proc {identity}")))?;
        let mut positional = Vec::new();
        let mut named = BTreeMap::new();
        for arg in args {
            let value = self.eval(frame, &arg.value, ctx)?;
            match &arg.name {
                Some(name) => {
                    named.insert(name.as_str(), value);
                }
                None => positional.push(value),
            }
        }
        let mut positional = positional.into_iter();
        let mut callee = Frame::new(code.file.clone(), code.line);
        for param in &code.params {
            let passed = if param.named_only {
                named.remove(param.name.as_str())
            } else {
                positional
                    .next()
                    .or_else(|| named.remove(param.name.as_str()))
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
            // A schema slot's `_` takes its argument and binds nothing (§5.11).
            if param.name != "_" {
                callee.declare(&param.name, value);
            }
        }
        let id = ctx.trace.opened(
            ctx.trace_node,
            NodeKind::Workflow,
            identity.to_string(),
            String::new(),
        );
        let started = self.seams.clock.now();
        let ended = self.block(&mut callee, &code.body, &ctx.with_node(id));
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match ended {
            Ok(_) => NodeStatus::Ok,
            Err(_) => NodeStatus::Failed,
        };
        ctx.trace
            .closed(id, status, millis(elapsed), None, None, None, None);
        Ok(match ended? {
            Ctl::Return(Some(value)) => value,
            Ctl::Return(None) | Ctl::Next | Ctl::Break => Val::Unit,
        })
    }

    /// `sh(cmd, ~timeout, ~detached, ~capture, ~cwd, ~env)` (§14.1): a `Cmd` node
    /// whose outcome is a `core.Process_Result` (§5.4), never a fault of its own.
    fn sh(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [cmd, timeout, detached, capture, cwd, env] = self.bind(
            frame,
            args,
            ["cmd", "timeout", "detached", "capture", "cwd", "env"],
            ctx,
        )?;
        let cmd = match cmd {
            Some(Val::Str(line)) => ShellCommand::Line(line),
            Some(Val::List(items)) if items.is_empty() => {
                return Err(frame.fault("sh's command list is empty"))
            }
            Some(Val::List(items)) => ShellCommand::Argv(
                items
                    .into_iter()
                    .map(|item| match item {
                        Val::Str(item) => Ok(item),
                        other => Err(frame.fault(expected("cmd", "a list of strings", &other))),
                    })
                    .collect::<Result<_, _>>()?,
            ),
            _ => return Err(frame.fault("sh takes its command as a string or a list of strings")),
        };
        let timeout = match timeout {
            None => None,
            Some(Val::Duration(ms)) => {
                Some(Duration::from_millis(u64::try_from(ms).map_err(|_| {
                    frame.fault("sh's timeout cannot be negative")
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
        Ok(Val::Result(Box::new(self.shell(req, &vars, ctx))))
    }

    /// Runs `req` with `vars` overlaid as a `Cmd` node labelled with its command, and
    /// its outcome as a `core.Process_Result`.
    fn shell(
        &self,
        req: ShellRequest,
        vars: &BTreeMap<String, String>,
        ctx: &RunContext,
    ) -> CallResult {
        let ctx = ctx.with_env(vars);
        let id = ctx.trace.opened(
            ctx.trace_node,
            NodeKind::Cmd,
            req.cmd.label(),
            String::new(),
        );
        let outcome = self.seams.commands.run_shell(&req, &ctx.with_node(id));
        let (status, code, error) = match &outcome.end {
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
        let out = (!req.detached).then_some(outcome.out);
        ctx.trace
            .closed(id, status, millis(outcome.elapsed), out, None, None, None);
        CallResult {
            ok: status == NodeStatus::Ok,
            code,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            error,
            duration_ms: ms(outcome.elapsed),
        }
    }

    /// Folds a send's usage into the run's.
    fn fold_usage(&self, cost: f64, turns: Option<u32>, tokens: Option<u64>) {
        let mut usage = lock(&self.usage);
        *usage = Usage {
            cost: usage.cost + cost,
            turns: add_opt(usage.turns, turns),
            tokens: add_opt(usage.tokens, tokens),
        };
    }

    /// `delete_key(m, key)` (§6.7): `m` is a local, or a field or item of one.
    fn delete_key(&self, frame: &mut Frame, args: &[Arg], ctx: &RunContext) -> Result<Val, Fault> {
        let [map, key] = args else {
            return Err(frame.fault("delete_key takes a map and a key"));
        };
        let (root, path) = self.target(frame, &map.value, ctx)?;
        let key = self.text(frame, &key.value, ctx)?;
        frame.delete_key(root, &path, &key)?;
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
        let mut bound: [Option<Val>; N] = std::array::from_fn(|_| None);
        let mut next = 0;
        for arg in args {
            let at = match &arg.name {
                Some(name) => names.iter().position(|n| n == name),
                None => {
                    next += 1;
                    Some(next - 1)
                }
            };
            let value = self.eval(frame, &arg.value, ctx)?;
            match at.and_then(|at| bound.get_mut(at)) {
                Some(slot) => *slot = Some(value),
                None => return Err(frame.fault("an argument the function does not take")),
            }
        }
        Ok(bound)
    }

    /// The place an assignment or `delete_key` writes: its local, then each field and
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
    /// expression: the reason's text, `failed` without one, or the reason's own fault.
    fn fail(&self, frame: &mut Frame, reason: Option<&ir::Expr>, ctx: &RunContext) -> Fault {
        match reason.map(|reason| self.text(frame, reason, ctx)) {
            Some(Ok(reason)) => frame.fault(reason),
            Some(Err(fault)) => fault,
            None => frame.fault("failed"),
        }
    }

    fn text(&self, frame: &mut Frame, expr: &ir::Expr, ctx: &RunContext) -> Result<String, Fault> {
        match self.eval(frame, expr, ctx)? {
            Val::Str(text) => Ok(text),
            other => Err(frame.fault(format!("expected a string, not {}", other.describe()))),
        }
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

/// A span as a duration literal (§2.6): `10m`, `1500ms`.
fn spelled(span: Duration) -> String {
    Value::Duration(ms(span)).to_string()
}

/// The service `self` names (§8.4), which the run's context carries.
fn self_ref(ctx: &RunContext) -> Option<Val> {
    ctx.service.as_ref().map(|identity| {
        Val::Def(ir::DefRef {
            kind: DefKind::Service,
            identity: identity.clone(),
        })
    })
}
