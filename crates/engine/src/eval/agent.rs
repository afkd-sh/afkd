//! Agent sends (lang-v2 §9.3): `agent <- prompt`, run as an `Agent` node over the
//! worker seam, bounded by the agent's deadline (ADR-0006 OQ1), its outcome its kind's
//! reply (`claude.Reply`, `codex.Reply`, `<leaf>.Reply`); and sends on a session value (§9.5), `chat <- prompt`, the same send continuing the
//! session's conversation.
//!
//! The deadline is **core-guaranteed** (ADR-0006 OQ1): a send races the
//! [`Worker`](crate::worker::Worker) call against the agent's typed `timeout` on a
//! scoped thread and, on expiry, kills the run's process group through the
//! [`ProcessGroups`](crate::process::ProcessGroups) seam and reports
//! [`RunOutcome::CutShort`] — so any worker, even a hung one, is bounded without the
//! provider owning the deadline itself.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{DefRef, Expr};
use afkd_lang::Value;

use super::frame::Frame;
use super::node::Flow;
use super::value::{dollars, Reply, Session, Val};
use super::{expected, ms, spelled, Evaluator, Fault, Interpreter};
use crate::context::RunContext;
use crate::narrate;
use crate::signal::Signal;
use crate::skills::prepare_skills;
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus};
use crate::worker::{RunOutcome, WorkerError, WorkerTask};

impl Evaluator<'_, '_> {
    /// `agent <- prompt` or `session <- prompt`: the target, then the prompt, evaluated,
    /// and the send as an `Agent` node, a session's once its conversation's turn comes.
    /// Its outcome is a reply, never a fault of its own, but for a stop that came while
    /// it waited its turn.
    pub(super) fn send(
        &self,
        frame: &mut Frame,
        agent: &Expr,
        prompt: &Expr,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (identity, session) = match self.eval(frame, agent, ctx)? {
            Val::Def(DefRef {
                kind: DefKind::Agent,
                identity,
            }) => (identity, None),
            Val::Session(session) => (session.agent.clone(), Some(*session)),
            other => {
                let wanted = "an agent or a session";
                return Err(frame.fault(expected("a send's target", wanted, &other)));
            }
        };
        let prompt = self.text(frame, prompt, ctx)?;
        let sent = match session {
            None => self.seams.send(&identity, prompt, None, ctx),
            Some(Session { key, .. }) => {
                let gate = self.gate(&identity, &key);
                let _turn = lock(&gate);
                if ctx.stop.is_cancelled() {
                    return Err(frame.fault("stopped"));
                }
                self.seams.send(&identity, prompt, Some(key), ctx)
            }
        };
        self.fold_usage(sent.cost, sent.turns, sent.tokens);
        let duration_ms = ms(sent.elapsed);
        let error = match sent.end {
            AgentEnd::Ran {
                outcome:
                    Ok(RunOutcome::Finished {
                        turns,
                        cost,
                        text,
                        session,
                        fields,
                        ..
                    }),
                ..
            } => {
                return Ok(Val::Reply(Box::new(Reply {
                    ok: true,
                    text,
                    duration_ms,
                    error: String::new(),
                    cost: dollars(cost),
                    turns: i64::from(turns.unwrap_or(0)),
                    session: session.unwrap_or_default(),
                    fields: vals(&fields),
                })))
            }
            AgentEnd::Ran {
                outcome: Ok(outcome),
                timeout,
            } => unfinished(&outcome, timeout),
            AgentEnd::Ran {
                outcome: Err(error),
                ..
            }
            | AgentEnd::NotRun(error) => error,
        };
        Ok(Val::Reply(Box::new(Reply {
            ok: false,
            text: String::new(),
            duration_ms,
            error,
            cost: dollars(None),
            turns: 0,
            session: String::new(),
            fields: vals(&sent.blank_fields),
        })))
    }

    /// The gate of the conversation `key` with agent `agent`, made on its first send.
    fn gate(&self, agent: &str, key: &str) -> Arc<Mutex<()>> {
        let mut gates = lock(&self.sessions);
        let gate = gates
            .entry((agent.to_string(), key.to_string()))
            .or_default();
        Arc::clone(gate)
    }
}

/// A kind's extra reply fields as run-time values.
fn vals(fields: &BTreeMap<String, Value>) -> BTreeMap<String, Val> {
    fields
        .iter()
        .map(|(name, value)| (name.clone(), Val::from_value(value)))
        .collect()
}

/// Why a run that did not finish did not, in the narration's words.
fn unfinished(outcome: &RunOutcome, timeout: Duration) -> String {
    match outcome {
        RunOutcome::Unfinished => "stopped at its turn limit".to_string(),
        RunOutcome::CutShort => format!("timed out after {}", spelled(timeout)),
        RunOutcome::Abandoned { pending } => {
            let noun = if *pending == 1 { "task" } else { "tasks" };
            format!("ended with {pending} background {noun} running")
        }
        RunOutcome::NoReply | RunOutcome::Finished { .. } => "no reply".to_string(),
    }
}

/// The prompt token shown after the agent name on a send's narration line, with the
/// **two-space** separator: `  prompt=<leading-snippet>...`, a bounded leading snippet
/// with newlines folded to spaces so the line stays one line.
fn prompt_token(prompt: &str) -> String {
    /// The leading-snippet width — enough to identify the call without spilling the
    /// whole prompt into the log.
    const SNIPPET: usize = 40;
    let snippet: String = prompt
        .chars()
        .take(SNIPPET)
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    format!("  prompt={snippet}...")
}

/// How the agent a send named ended, for its reply (lang-v2 §9.3).
pub(crate) enum AgentEnd {
    /// The worker was never handed the task, and why: an unknown agent.
    NotRun(String),
    /// The worker ran it: its outcome, or its error's text, and the deadline the run
    /// was bounded by.
    Ran {
        outcome: Result<RunOutcome, String>,
        timeout: Duration,
    },
}

/// A send ([`Interpreter::send`]): how its agent ended, the send's span, the usage its
/// envelope reported, and what its kind's extra reply fields read if it did not finish.
pub(crate) struct Sent {
    pub(crate) end: AgentEnd,
    pub(crate) elapsed: Duration,
    pub(crate) cost: f64,
    pub(crate) turns: Option<u32>,
    pub(crate) tokens: Option<u64>,
    /// [`Worker::blank_reply_fields`](crate::worker::Worker::blank_reply_fields) of the
    /// agent's kind; empty for an unknown agent.
    pub(crate) blank_fields: BTreeMap<String, Value>,
}

impl Interpreter<'_> {
    /// Sends `prompt` to the agent named `agent` (lang-v2 §9.3) as an `Agent` node, so
    /// the task carries the agent's facts, skills and deadline. `session` is the
    /// conversation key of a send on a session value (§9.5), `None` for a plain send.
    pub(crate) fn send(
        &self,
        agent: &str,
        prompt: String,
        session: Option<String>,
        ctx: &RunContext,
    ) -> Sent {
        let node = (
            NodeKind::Agent,
            agent.to_string(),
            prompt_token(&prompt).trim().to_string(),
        );
        let mut end = AgentEnd::NotRun(String::new());
        let (flow, elapsed) = self.traced(Some(node), ctx, |ctx| {
            let (flow, ended) = self.run_agent(agent, prompt, session, ctx);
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

    /// Runs the agent named `name` on `prompt`, continuing the conversation keyed
    /// `session` when a send on a session value names one: the send's [`Flow`], and how
    /// the agent ended, for the send to read its reply from.
    fn run_agent(
        &self,
        name: &str,
        prompt: String,
        session: Option<String>,
        ctx: &RunContext,
    ) -> (Flow, AgentEnd) {
        // Breadcrumb for an attached observer (ADR-0024); a no-op handle
        // (the default) makes this zero-cost, so behavior is unchanged.
        ctx.report.step_entered(&format!("▶ {name}"));
        let Some(agent) = self.agents.iter().find(|a| a.name == name) else {
            let flow = Flow::of(Signal::Fault(format!(
                "agent '{name}' did not finish its run: unknown agent"
            )));
            return (flow, AgentEnd::NotRun("unknown agent".to_string()));
        };
        // The start line and the result lines share one label — `run_agent:
        // <name>` plus the prompt token — so the reader pairs them.
        let label = format!("run_agent: {name}{}", prompt_token(&prompt));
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
            &agent.worker_kind,
            &agent.skills,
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
        // already holds the agent's validated vendor settings (ADR-0006 §5).
        let granted = ctx.backing_store.read_write.to_vec();
        let carveouts = ctx.backing_store.read_only.clone();
        let task = WorkerTask::new(
            &agent.name,
            &agent.worker_kind,
            prompt,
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
        // chokepoint a command does (ADR-0011 §7).
        .with_sandbox(ctx.sandbox.clone())
        // …and the run-context map beside it, so a policy naming
        // `read_write "@{run:scratch_dir}"` late-binds to this run's scratch dir
        // at the agent spawn exactly as it does at the shell spawn (ADR-0011 §4.3).
        .with_sandbox_context(ctx.run_context_map())
        // Carry the per-run captured-output payload (ADR-0027): in
        // interactive mode the wiring stamped a capturing sink + prefix
        // onto the context, so the worker streams its child pipes into the
        // service's scrollback. `None` headless/in unit tests ⇒ unchanged.
        // Tag the capture with this send's own node (ADR-0068), so the
        // streamed agent output scopes under it on an attached observer's tree.
        .with_log_capture(
            ctx.captured_output
                .clone()
                .map(|c| c.with_node(ctx.trace_node)),
        )
        // Hand the provider the run's trace handle and this send's own node
        // as the parent for any tool call it projects (ADR-0068). `send`
        // opened this send's `Agent` node and ran us under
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
        // Emit the start before the deadline race; measure the span across it through
        // the `Clock` seam so a fake clock drives a deterministic duration.
        self.narrate(ctx, "RUN", &label);
        let start = self.clock.now();
        let outcome = self
            .run_within_deadline(&task, agent.timeout, ctx.run_token.as_str())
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
                // per send, so a multi-agent run accumulates naturally.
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
                // the adapter's kill sequence), so the line names SIGKILL. The
                // engine cannot read which escalation signal actually reaped the
                // child (the worker reaps it and reports only `CutShort`), so it
                // names the guaranteed final signal rather than a per-run
                // wait-status it does not have.
                self.narrate(
                    ctx,
                    "wf",
                    &format!(
                        "run_agent: {name} timed out after {} - sending SIGKILL",
                        narrate::format_duration(agent.timeout)
                    ),
                );
                self.narrate(ctx, "SIG", &format!("{label} (killed by SIGKILL)"));
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run (CutShort)"
                )))
                // afkd killed the child on its deadline — a `Killed` node, not a
                // plain `Failed`.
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
                timeout: agent.timeout,
            },
        )
    }

    /// Run a [`Worker`](crate::worker::Worker) against `task`, bounded by the agent's
    /// `timeout`.
    ///
    /// The worker call runs on a scoped thread so a hung or misbehaving provider
    /// cannot outlive its deadline; on expiry the run's process group is killed
    /// through the [`ProcessGroups`](crate::process::ProcessGroups) seam (which reaches
    /// the provider's tracked children, keyed by `run_token`) and the run is reported as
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
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use afkd_config::Agent;

    use super::*;
    use crate::eval::fixture::{ctx, traced_ctx, Parts};
    use crate::filesystem::FileSystem;
    use crate::log::{CapturedOutput, LogSink};
    use crate::skills::SkillPrep;
    use crate::testutil::{agent, RecordingSink};
    use crate::trace::TraceEvent;
    use crate::worker::Worker;

    /// A worker that records the task it was handed and finishes.
    struct CapturingWorker(Mutex<Option<WorkerTask>>);

    impl CapturingWorker {
        fn new() -> Self {
            Self(Mutex::new(None))
        }

        #[track_caller]
        fn task(&self) -> WorkerTask {
            lock(&self.0).clone().expect("worker saw a task")
        }
    }

    impl Worker for CapturingWorker {
        fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
            *lock(&self.0) = Some(task.clone());
            Ok(RunOutcome::finished())
        }
    }

    /// A worker that blocks past any 20ms deadline and would otherwise succeed.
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

    /// An agent named `slow` whose deadline is far shorter than [`SlowWorker`]'s block.
    fn slow_agent() -> Agent {
        Agent {
            timeout: Duration::from_millis(20),
            ..agent("slow")
        }
    }

    /// A finished envelope carrying `turns`, `cost` and `tokens`.
    fn finished(turns: Option<u32>, cost: Option<f64>, tokens: Option<u64>) -> RunOutcome {
        RunOutcome::Finished {
            turns,
            cost,
            tokens,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        }
    }

    /// The narration a send of `prompt` to `coder` emits, its worker replying `outcome`.
    fn narrated(outcome: RunOutcome, prompt: &str) -> String {
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(outcome);
        p.narrated(|interp, c| {
            interp.send("coder", prompt.into(), None, c);
        })
        .join("\n")
    }

    #[test]
    fn run_agent_deadline_cuts_short_and_kills_the_group() {
        // A worker that blocks past the agent's deadline: the engine must cut it short,
        // not wait it out, and kill the run's group, keyed by the run token.
        let mut p = Parts::new();
        p.agents.push(slow_agent());
        let sent = p
            .interp_with(&SlowWorker)
            .send("slow", "go".into(), None, &ctx());
        assert!(
            matches!(
                sent.end,
                AgentEnd::Ran {
                    outcome: Ok(RunOutcome::CutShort),
                    timeout,
                } if timeout == Duration::from_millis(20)
            ),
            "cut short on its own deadline"
        );
        assert_eq!(p.process.killed_groups(), vec!["run1".to_string()]);
    }

    #[test]
    fn run_agent_unknown_agent_faults() {
        // The checker resolves the name at load, so this backstop is unreachable from a
        // loaded config but still pinned: the worker is never handed a task.
        let p = Parts::new();
        let sent = p.interp().send("ghost", "hi".into(), None, &ctx());
        assert!(matches!(&sent.end, AgentEnd::NotRun(why) if why == "unknown agent"));
        assert!(sent.blank_fields.is_empty());
    }

    #[test]
    fn run_agent_stages_skills_under_scratch_and_hands_the_staging_dir() {
        // ADR-0017 Revision §1/§2/§3, ADR-0062 amendment: a resolved skill is staged
        // (by copy) FLAT under the run's scratch plugin area (never under the working
        // dir or `.claude/`), and the staged plugin dir reaches the task's
        // (vendor-blind) `skill_staging_dir`. No separate reachable/read-only grant is
        // contributed — the copy lives in already-granted scratch.
        let mut p = Parts::new();
        // A resolvable skill under the (only) search root.
        p.fs.touch("/skills-root/code/review/SKILL.md");
        p.agents.push(Agent {
            skills: vec!["code/review".into()],
            ..agent("reviewer")
        });
        // The wiring's skill-prep config: one root, the test-worker kind's opaque
        // staging subdir beneath scratch (no `.claude`/`plugin.json` in the engine).
        let subdirs = HashMap::from([("test-worker".to_string(), PathBuf::from("stage"))]);
        p.skill_prep = SkillPrep::new(vec![PathBuf::from("/skills-root")], subdirs);
        let worker = CapturingWorker::new();
        let sent = p
            .interp_with(&worker)
            .send("reviewer", "review".into(), None, &ctx());
        assert!(matches!(sent.end, AgentEnd::Ran { outcome: Ok(_), .. }));

        // Staged FLAT under <scratch>/<subdir>/skills/<flat>, NOT under the working dir.
        assert!(p
            .fs
            .exists(Path::new("/scratch/run1/stage/skills/code-review")));
        assert!(!p.fs.exists(Path::new("/work/.claude/skills/code/review")));

        let task = worker.task();
        // The resolved dir is NOT granted separately (ADR-0062 amendment): the copy
        // lives inside scratch, which the agent reaches.
        let resolved = PathBuf::from("/skills-root/code/review");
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
        assert_eq!(
            task.skill_staging_dir,
            Some(PathBuf::from("/scratch/run1/stage"))
        );
        // The scratch dir is NOT in the bind set — a sandbox reaches it only by naming
        // it (ADR-0011 §4.3) — but it IS in the agent-reachable set, which is what keeps
        // the skills staged under it usable on an unconfined run.
        let scratch = PathBuf::from("/scratch/run1");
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
        // ADR-0068: a send hands the provider the run's trace handle and its OWN `Agent`
        // node as the parent for any tool node the provider projects, so a projected tool
        // node nests under this agent, not at the run root.
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let worker = CapturingWorker::new();
        let (c, rec) = traced_ctx();
        p.interp_with(&worker)
            .send("planner", "plan".into(), None, &c);
        let events = lock(&rec.0).clone();
        let agent_node = events
            .iter()
            .find_map(|e| match e {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Agent => Some(node.id),
                _ => None,
            })
            .expect("an Agent node opened");
        let task = worker.task();
        assert!(
            task.trace.is_some(),
            "the task carries the run's trace handle"
        );
        assert_eq!(
            task.trace_parent,
            Some(agent_node),
            "the tool-node parent is the send's own Agent node"
        );
    }

    #[test]
    fn captured_output_flows_onto_the_worker_task() {
        // ADR-0027: a send copies the context's `captured_output` onto the
        // `WorkerTask.log_capture`, so the interactive wiring's capturing payload reaches
        // the worker. (Headless/unit ctx is `None`, unchanged.)
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let worker = CapturingWorker::new();
        let mut c = ctx();
        c.captured_output = Some(CapturedOutput {
            sink: crate::log::stdio_sink(),
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        });
        p.interp_with(&worker)
            .send("planner", "plan".into(), None, &c);
        assert!(
            worker.task().log_capture.is_some(),
            "the ctx capture flowed onto the worker task",
        );
    }

    #[test]
    fn a_send_carries_its_prompt_verbatim_and_its_sessions_key() {
        // The prompt reaches the worker whole — no snippet, no fold, no `.afkd` rewrite —
        // and a session send's key rides the task, where a plain send's is absent.
        let prompt = "see .afkd/plan.md — レビュー ✓\nsecond line\n\n";
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let worker = CapturingWorker::new();
        let interp = p.interp_with(&worker);
        interp.send("planner", prompt.into(), None, &ctx());
        let plain = worker.task();
        assert_eq!(plain.prompt, prompt);
        assert_eq!(plain.session, None);
        interp.send(
            "planner",
            prompt.into(),
            Some("run1/session-0".into()),
            &ctx(),
        );
        assert_eq!(worker.task().session.as_deref(), Some("run1/session-0"));
    }

    #[test]
    fn the_agent_node_closes_with_the_envelopes_usage_or_killed_when_cut_short() {
        let close = |events: &[TraceEvent]| {
            events
                .iter()
                .find_map(|ev| match ev {
                    TraceEvent::Closed {
                        status,
                        cost,
                        turns,
                        tokens,
                        ..
                    } => Some((*status, *cost, *turns, *tokens)),
                    _ => None,
                })
                .expect("the Agent node closed")
        };
        let mut p = Parts::new();
        p.agents.push(agent("coder"));
        p.worker.push(finished(Some(3), Some(0.05), Some(1234)));
        let events = p.traced(|interp, c| {
            let sent = interp.send("coder", "fix — 修正".into(), None, c);
            assert_eq!(
                (sent.cost, sent.turns, sent.tokens),
                (0.05, Some(3), Some(1234))
            );
        });
        let opened: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => {
                    Some((node.kind, node.label.clone(), node.detail.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            opened,
            [(
                NodeKind::Agent,
                "coder".to_string(),
                "prompt=fix — 修正...".to_string()
            )]
        );
        assert_eq!(
            close(&events),
            (NodeStatus::Ok, Some(0.05), Some(3), Some(1234))
        );

        let mut p = Parts::new();
        p.agents.push(slow_agent());
        let (c, rec) = traced_ctx();
        p.interp_with(&SlowWorker)
            .send("slow", "go".into(), None, &c);
        let events = lock(&rec.0).clone();
        assert_eq!(close(&events), (NodeStatus::Killed, None, None, None));
    }

    // ---- narration (the service-log overhaul) -------------------------------
    //
    // Durations render `0ms` (the `FakeClock` is a fixed instant).

    #[test]
    fn run_agent_emits_run_and_parsed_result() {
        let joined = narrated(finished(Some(3), None, None), "go");
        assert!(
            joined.contains("[RUN] run_agent: coder  prompt=go..."),
            "{joined}"
        );
        assert!(
            joined.contains("[OK] run_agent: coder  prompt=go... ("),
            "{joined}"
        );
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
                finished(Some(3), Some(0.05), Some(1234)),
                "(3 turns, 0ms, 1234 tok, $0.05)",
            ),
            (finished(Some(3), Some(0.05), None), "(3 turns, 0ms, $0.05)"),
            (finished(Some(3), None, None), "(3 turns, 0ms)"),
            (finished(None, None, None), "(0ms)"),
        ] {
            let joined = narrated(outcome, "go");
            assert!(
                joined.contains(&format!("[OK] run_agent: coder  prompt=go... {expect}")),
                "{joined}"
            );
        }
    }

    /// `Unfinished` → `[ERR] … (turn limit, <dur>)`.
    #[test]
    fn run_agent_unfinished_is_err_turn_limit() {
        let joined = narrated(RunOutcome::Unfinished, "go");
        assert!(
            joined.contains("[ERR] run_agent: coder  prompt=go... (turn limit, 0ms)"),
            "{joined}"
        );
    }

    /// `Abandoned` → `[ERR] … (ended with <n> background task(s) running, <dur>)`.
    #[test]
    fn run_agent_abandoned_is_err_background_pending() {
        let joined = narrated(RunOutcome::Abandoned { pending: 1 }, "go");
        assert!(
            joined.contains(
                "[ERR] run_agent: coder  prompt=go... (ended with 1 background task running, 0ms)"
            ),
            "{joined}"
        );
        let joined = narrated(RunOutcome::Abandoned { pending: 2 }, "go");
        assert!(
            joined.contains(
                "[ERR] run_agent: coder  prompt=go... (ended with 2 background tasks running, 0ms)"
            ),
            "{joined}"
        );
    }

    /// `NoReply` → `[ERR] … (no reply, <dur>)`.
    #[test]
    fn run_agent_no_reply_is_err_no_reply() {
        let joined = narrated(RunOutcome::NoReply, "go");
        assert!(
            joined.contains("[ERR] run_agent: coder  prompt=go... (no reply, 0ms)"),
            "{joined}"
        );
    }

    /// The prompt token rides the start and result lines (two-space separator): a
    /// 40-character leading snippet, newlines folded to spaces, so a long multi-line
    /// unicode prompt stays one identifiable line.
    #[test]
    fn run_agent_renders_the_prompt_token() {
        let prompt =
            "レビュー the diff in crates/engine —\nthen file a follow-up change ✓ with the rest";
        assert!(prompt.chars().count() > 60);
        let joined = narrated(RunOutcome::finished(), prompt);
        let snippet = "レビュー the diff in crates/engine — then fi";
        assert_eq!(snippet.chars().count(), 40);
        assert!(
            joined.contains(&format!("[RUN] run_agent: coder  prompt={snippet}...\n")),
            "{joined}"
        );
        assert!(
            joined.contains(&format!("[OK] run_agent: coder  prompt={snippet}... (0ms)")),
            "{joined}"
        );
        assert_eq!(joined.lines().count(), 2, "one line each: {joined}");
    }

    /// A deadline cut-short renders the SEPARATE prior `[wf]` reason line before the
    /// `[SIG]` exit line (which names only the signal it sent).
    #[test]
    fn run_agent_cutshort_is_sig_with_prior_wf_line() {
        let mut p = Parts::new();
        p.agents.push(slow_agent());
        let captured = RecordingSink::shared();
        let c = ctx().with_narration(Some(CapturedOutput {
            sink: Arc::clone(&captured) as Arc<dyn LogSink>,
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        }));
        p.interp_with(&SlowWorker)
            .send("slow", "fix it".into(), None, &c);
        assert_eq!(
            captured.trimmed(),
            [
                "[svc] [RUN] run_agent: slow  prompt=fix it...",
                // The prior `[wf]` reason line names the bare agent (no prompt token)…
                "[svc] [wf] run_agent: slow timed out after 20ms - sending SIGKILL",
                // …while the `[SIG]` exit line carries the full label.
                "[svc] [SIG] run_agent: slow  prompt=fix it... (killed by SIGKILL)",
            ]
        );
    }
}
