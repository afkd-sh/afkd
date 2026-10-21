//! The real [`Worker`]: launch the `claude` CLI for an agent step, spawning it
//! (without a shell) in its own tracked process group, streaming its `stream-json`
//! events live into the service log, and classifying the terminal result envelope
//! extracted from that stream (ADR-0005 decision 3, ADR-0035).
//!
//! The per-agent settings were validated and mapped at construction time
//! ([`crate::settings`] / [`crate::args`]); this module owns only the thin
//! effectful glue: spawn, drain both pipes, reap, classify. It does not own the
//! deadline — the engine guarantees the timeout (ADR-0006 OQ1), racing every
//! `Worker::run` and killing this worker's process group on expiry. The worker
//! still registers its group — and, per ADR-0008 §7, it does so through the
//! **same single spawn chokepoint** the shell-command path uses
//! ([`ChildProcessGroups::spawn_in_group`]) so that kill reaches it and a future
//! confinement composition (ADR-0011 §7) wraps this launch too. A *live* `claude`
//! run is checked by hand, never CI.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::readiness::{DeclaresHostNeeds, HostRequirement};
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_system::prefix::emit_line;
use afkd_system::{drain_capturing, source_prefix, ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::args::{build_args, PromptDelivery};
use crate::settings::ClaudeAgentConfig;

/// The real worker: launches the `claude` CLI for each agent step, mapping each
/// task to the per-agent configuration validated when the worker was built.
pub struct ClaudeWorker {
    program: String,
    process_groups: Arc<ChildProcessGroups>,
    /// Validated per-agent configuration, keyed by agent name. An agent absent
    /// here (only in narrow tests; production registers every agent) runs with
    /// the default configuration (no flags).
    configs: BTreeMap<String, ClaudeAgentConfig>,
}

impl ClaudeWorker {
    /// A worker that runs the `claude` program with the given per-agent configs.
    pub fn new(
        process_groups: Arc<ChildProcessGroups>,
        configs: BTreeMap<String, ClaudeAgentConfig>,
    ) -> Self {
        Self::with_program("claude", process_groups, configs)
    }

    /// A worker that runs `program` instead of `claude`, sharing `process_groups`.
    ///
    /// The default is `claude`; this seam exists so a test can point the worker
    /// at a stub binary without invoking the real CLI.
    pub fn with_program(
        program: impl Into<String>,
        process_groups: Arc<ChildProcessGroups>,
        configs: BTreeMap<String, ClaudeAgentConfig>,
    ) -> Self {
        Self {
            program: program.into(),
            process_groups,
            configs,
        }
    }
}

/// Classify the terminal `claude` result envelope into a [`RunOutcome`], keyed
/// defensively off `is_error` + `subtype`. Under `stream-json` the envelope is one
/// line of the JSONL stdout; [`crate::stream::result_envelope`] locates it and feeds
/// it here, so this keeps its single-envelope contract (ADR-0035).
///
/// A real success envelope looks like
/// `{"type":"result","subtype":"success","is_error":false,"result":...,
/// "num_turns":...,"terminal_reason":"completed"}`. The exact turn-limit subtype
/// string is pinned by a live run; until then it is matched by a lower-cased
/// containment test over `max_turns`/`max-turns`/`maxturns`.
pub fn classify(stdout: &str) -> RunOutcome {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return RunOutcome::NoReply;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return RunOutcome::NoReply;
    };
    let is_error = value.get("is_error").and_then(serde_json::Value::as_bool);
    let subtype = value.get("subtype").and_then(serde_json::Value::as_str);
    match (is_error, subtype) {
        (Some(false), Some("success")) => {
            // Parse the metadata the `[OK]` narration line and the dashboard's
            // usage counter show, each only when its envelope field is actually
            // present (the envelope-verification rule): `num_turns` is confirmed
            // present in the known envelope, while `total_cost_usd` and the token
            // `usage` block are read only when they appear. No duration field is
            // read — duration is measured at the narration site. The `result` string
            // is the agent's final message, a v2 `claude.Reply`'s text.
            let turns = value
                .get("num_turns")
                .and_then(serde_json::Value::as_u64)
                .map(|n| n as u32);
            let cost = value
                .get("total_cost_usd")
                .and_then(serde_json::Value::as_f64);
            let tokens = total_tokens(value.get("usage"));
            let text = value
                .get("result")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            RunOutcome::Finished {
                turns,
                cost,
                tokens,
                text,
                session: None,
                fields: BTreeMap::new(),
            }
        }
        (Some(true), Some(sub)) if is_turn_limit(sub) => RunOutcome::Unfinished,
        // Any other error subtype, permission denials, or a missing/garbled
        // envelope: the run produced no usable reply.
        _ => RunOutcome::NoReply,
    }
}

/// Downgrade a [`RunOutcome::Finished`] to [`RunOutcome::Abandoned`] when `pending`
/// background tasks were still open at the final result
/// ([`crate::stream::pending_background_tasks`]): the envelope says success, but claude
/// killed that work with the run. Every other outcome passes through untouched — a
/// turn-limit or no-reply run is already a fault, and its own reason is the more useful
/// one.
fn abandon_if_pending(outcome: RunOutcome, pending: usize) -> RunOutcome {
    match outcome {
        RunOutcome::Finished { .. } if pending > 0 => RunOutcome::Abandoned {
            pending: u32::try_from(pending).unwrap_or(u32::MAX),
        },
        other => other,
    }
}

/// Emit a bounded snippet of a worker's stderr when its run did not finish, so
/// an acceptance failure has a diagnostic trail without dumping a chatty child's
/// full (potentially multi-megabyte) stderr.
fn log_stderr(agent: &str, stderr: &str) {
    const MAX: usize = 4096;
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.len() <= MAX {
        eprintln!("afkd: agent '{agent}' did not finish; stderr:\n{trimmed}");
    } else {
        let mut end = MAX;
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        eprintln!(
            "afkd: agent '{agent}' did not finish; stderr ({} bytes, truncated):\n{}…",
            trimmed.len(),
            &trimmed[..end]
        );
    }
}

/// Sum a success envelope's token `usage` block into one total, or `None` when no
/// `usage` object is present (the envelope-verification rule — absence is reported
/// as "unknown", never a fabricated `0`). The total folds the four token counts the
/// CLI reports — `input_tokens` + `output_tokens` + `cache_creation_input_tokens` +
/// `cache_read_input_tokens` — each best-effort (a missing/garbled subfield counts as
/// `0`), so a future field the CLI adds never breaks the sum, it just is not counted.
fn total_tokens(usage: Option<&serde_json::Value>) -> Option<u64> {
    let usage = usage?;
    let field = |name: &str| {
        usage
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    Some(
        field("input_tokens")
            + field("output_tokens")
            + field("cache_creation_input_tokens")
            + field("cache_read_input_tokens"),
    )
}

/// Whether a `claude` error subtype names a turn-limit stop.
fn is_turn_limit(subtype: &str) -> bool {
    let s = subtype.to_ascii_lowercase();
    s.contains("max_turns") || s.contains("max-turns") || s.contains("maxturns")
}

/// Drain a `stream-json` stdout `reader` to EOF, returning the raw child bytes, and
/// — when `capture` is `Some` — decode each event line and stream the rendered,
/// source-tagged result through the sink **as it arrives** (the live-streaming path;
/// ADR-0035). When `trace` is `Some`, additionally pair each `tool_use` with its
/// `tool_result` through a [`StreamState`](crate::stream::StreamState) and emit the
/// resulting trace nodes onto the handle (ADR-0068), stamped from the handle's clock.
///
/// The returned `Vec<u8>` accumulates the untouched child bytes exactly as
/// [`drain_capturing`] does, so `classify` / the diagnostic see the raw stream — the
/// pure/effectful boundary (the bytes are never the decoder's rendered text). The
/// rendered lines are streamed identically whether they come from the stateless
/// [`crate::stream::decode_event`] (no trace) or the stateful `StreamState::feed`
/// (trace): each is split on `\r\n`/`\r`/`\n` and each physical line is emitted through
/// [`emit_line`] framed with `prefix`, so a multi-line decoded body wears the tag on
/// every line. With **both** `capture` and `trace` `None` (headless) nothing is streamed
/// or correlated — a byte-identical plain drain to EOF.
fn drain_decoding(
    mut reader: impl BufRead,
    capture: Option<(&dyn LogSink, &[u8])>,
    trace: Option<(&afkd_engine::trace::TraceHandle, Option<u64>)>,
    beat: Option<&crate::pump::TurnBeat>,
) -> Vec<u8> {
    // When tracing, one `StreamState` correlates the whole stream, drawing ids from the
    // handle's shared allocator (so tool node ids never collide with the interpreter's)
    // and stamping opens/closes from its clock.
    let mut state = trace.map(|(handle, parent)| {
        let correlator = crate::stream::StreamState::new(parent, handle.id_source());
        (handle, handle.clock(), correlator)
    });
    let mut acc = Vec::new();
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        match reader.read_until(b'\n', &mut chunk) {
            Ok(0) | Err(_) => {
                // EOF: the child is exiting, so a pump still waiting for a turn
                // boundary will never get one. Release it (`crate::pump`).
                if let Some(beat) = beat {
                    beat.closed();
                }
                return acc;
            }
            Ok(_) => {
                // Route the line through the stateful correlator when tracing (it must
                // run to emit events, capture or not), else the stateless decoder — but
                // only when a capture sink wants the rendered lines. With neither, the
                // fully-headless path skips decoding entirely and just accumulates bytes.
                // Decoded once for the whole arm: the correlator, the stateless
                // decoder and the result scan below all read the same text.
                let line = String::from_utf8_lossy(&chunk);
                match &mut state {
                    Some((handle, clock, state)) => {
                        let (rendered, events) = state.feed(&line, clock.now_local());
                        for ev in events {
                            handle.emit(ev);
                        }
                        if let Some((sink, prefix)) = capture {
                            stream_rendered(sink, prefix, &rendered);
                        }
                    }
                    None => {
                        if let Some((sink, prefix)) = capture {
                            let rendered = crate::stream::decode_event(&line);
                            stream_rendered(sink, prefix, &rendered);
                        }
                    }
                }
                // Tick the pump's turn beat on each terminal `result` envelope: under a
                // streamed prompt that is the boundary at which fresh input can reach
                // the agent, and the one at which the pipe may be closed. Scanned here,
                // on the live stream, rather than from the accumulated bytes, which are
                // only whole once the run is over.
                if let Some(beat) = beat {
                    if crate::stream::is_result_line(&line) {
                        beat.turn_ended();
                    }
                }
                acc.extend_from_slice(&chunk);
            }
        }
    }
}

/// Frame each of an event's `rendered` lines onto `sink` with the source-tagged
/// `prefix`. One event decodes to zero, one, or many rendered lines (a noise frame emits
/// none — that is the suppression); each rendered line may itself carry several physical
/// lines (a multi-line `tool_result` body), and an embedded `\r` is a line break too.
/// Normalize CRs to LF first — the `\r\n`-before-`\r` order keeps a CRLF pair from
/// synthesizing a spurious empty — then frame each physical line so every one wears the
/// tag and is separately stamped.
fn stream_rendered(sink: &dyn LogSink, prefix: &[u8], rendered: &[String]) {
    for line in rendered {
        let normalized = line.replace("\r\n", "\n").replace('\r', "\n");
        for physical in normalized.split('\n') {
            let mut framed = Vec::with_capacity(physical.len() + 1);
            framed.extend_from_slice(physical.as_bytes());
            framed.push(b'\n');
            emit_line(sink, prefix, LogStream::Stdout, &framed);
        }
    }
}

impl DeclaresHostNeeds for ClaudeWorker {
    /// Declare the host need this provider's run-time launch has (ADR-0014 §3/§7):
    /// the worker program (`claude`, or the test stub it was pointed at) must
    /// **resolve on `PATH` and be runnable**. Named here in the vendor crate — the
    /// core never spells `claude` — and probed with the benign `--version`-class
    /// call (ADR-0014 §12: a present-but-unrunnable binary is the not-ready case
    /// worth catching). OS-free: this only *names* the need; the system side
    /// resolves and runs it.
    fn host_requirements(&self) -> Vec<HostRequirement> {
        vec![HostRequirement::Executable {
            program: self.program.clone(),
            probe_args: vec!["--version".to_string()],
        }]
    }
}

impl Worker for ClaudeWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        let default = ClaudeAgentConfig::default();
        let cfg = self.configs.get(&task.agent_name).unwrap_or(&default);

        // Skill plugin (ADR-0017 Revision §2): the engine staged this agent's skills,
        // flat, under `task.skill_staging_dir` (a vendor-blind value — `None` when no
        // skill resolved). A `--plugin-dir` plugin loads nothing without its manifest,
        // so write `<dir>/.claude-plugin/plugin.json` HOST-SIDE before the spawn (this
        // is afkd's own scratch, written unconfined, ADR-0019 §2). Best-effort: a
        // manifest that cannot be written is logged and skipped — the agent still runs,
        // just without the staged skills — never a fatal run failure (Revision policy).
        // Two-phase staging is intentional (ADR-0017 Revision §2): the engine wrote the
        // skill symlinks during the chokepoint step, the provider writes the manifest
        // here at spawn. It is crash-safe because both phases write the SAME per-run
        // scratch — a crash between them leaves only a torn scratch dir, never a half
        // state in the project tree, and the next run gets a fresh scratch.
        if let Some(plugin_dir) = &task.skill_staging_dir {
            if let Err(err) = crate::plugin::write_manifest(plugin_dir) {
                eprintln!(
                    "afkd: could not write the skills plugin manifest for agent '{}' at {}: {err} (skills skipped)",
                    task.agent_name,
                    plugin_dir.display(),
                );
            }
        }
        // Session plan (ADR-0067): the key of the session value the task was sent on,
        // else the `session "<key>"` setting resolved against this run's claim, folded
        // into a deterministic id. `None` ⇒ a
        // cold session (absent setting, or an `@{run:thread}` key on a claimless run —
        // the defensive cold-start fallback). The resume-vs-create *decision* is made
        // here (try resume first), while `build_args` stays a pure emitter of the
        // decided flags.
        let session = plan_session(cfg, task);
        // How the prompt reaches the CLI, decided once here and applied to both the
        // resume attempt and any create respawn. An attached inbox is the whole
        // condition: it means a producer exists that may have something to say
        // mid-run, which is the only reason to pay for a launch that stays open.
        let delivery = match task.inbox.is_attached() {
            true => PromptDelivery::Streamed,
            false => PromptDelivery::Positional,
        };
        let mk_args = |session: Option<&crate::args::SessionArgs>| {
            build_args(
                cfg,
                &task.prompt,
                // The AGENT-reachable set (`--add-dir`), deliberately not the sandbox
                // bind set (ADR-0011 §4.3): it carries the scratch dir, which a policy
                // must name to be bound, because `--add-dir` also has to hold on the
                // unconfined run where there is no policy to consult.
                &task.add_dir_paths(),
                task.skill_staging_dir.as_deref(),
                session,
                delivery,
            )
        };

        // Dispatch: a cold run is one spawn; a session run tries `--resume` first and,
        // on a miss (the CLI fails at run-time with the not-found marker — a spawn
        // *success* that classifies `NoReply`), respawns once under the SAME id in
        // `--session-id` create mode. The miss costs milliseconds, not tokens: claude
        // fails before any API call.
        let collected = match &session {
            None => self.spawn_and_collect(task, mk_args(None), delivery),
            Some(resume) => {
                let first = self.spawn_and_collect(task, mk_args(Some(resume)), delivery);
                if is_resume_miss(&first) {
                    let create = crate::args::SessionArgs {
                        mode: crate::args::SessionMode::Create,
                        id: resume.id.clone(),
                        name: resume.name.clone(),
                    };
                    self.spawn_and_collect(task, mk_args(Some(&create)), delivery)
                } else {
                    first
                }
            }
        };

        // stderr is purely diagnostic — never fed to classify() — but on a non-finish
        // it is the only clue to *why*. Surface a bounded snippet ONLY when no capture
        // sink is installed (the headless path): with a sink the full stderr is already
        // streamed line-by-line into the ring, so a raw `eprintln!` here would be both
        // redundant and alternate-screen-corrupting (ADR-0027 OQ2). Logging lives HERE,
        // not in `spawn_and_collect`, so an intermediate resume-miss is never logged as
        // a failure — only the finalized outcome is.
        if !matches!(collected.outcome, RunOutcome::Finished { .. }) && task.log_capture.is_none() {
            log_stderr(&task.agent_name, &collected.stderr);
        }
        Ok(match session {
            Some(plan) => with_session(collected.outcome, plan.id),
            None => collected.outcome,
        })
    }
}

/// A [`RunOutcome::Finished`] that ran in the conversation `id`, which the resume and
/// its create respawn share. Every other outcome passes through untouched.
fn with_session(outcome: RunOutcome, id: String) -> RunOutcome {
    match outcome {
        RunOutcome::Finished {
            turns,
            cost,
            tokens,
            text,
            session: _,
            fields,
        } => RunOutcome::Finished {
            turns,
            cost,
            tokens,
            text,
            session: Some(id),
            fields,
        },
        other => other,
    }
}

/// The outcome of one spawn plus the raw stderr the run drained. The stderr rides
/// alongside the [`RunOutcome`] because a resume-miss and a genuine empty reply both
/// classify [`RunOutcome::NoReply`] — only the stderr marker tells them apart (see
/// [`is_resume_miss`]) — and because the caller (not the spawn) owns the headless
/// diagnostic log.
struct Collected {
    outcome: RunOutcome,
    stderr: String,
}

/// The `claude` run-time error a `--resume` prints when no conversation exists at the
/// given id (measured against claude 2.1.168). Version-pinned: if the CLI reword it the
/// fallback silently stops running and every run cold-starts under a fresh resume that
/// keeps missing — but the id is stable, so the run still *works*, it just never
/// resumes. It degrades to today's behaviour, never breaks a run.
const RESUME_MISS: &str = "No conversation found with session ID";

/// The switch that turns claude's background tasks off, set on every spawn. Probed
/// against claude 2.1.280: it drops `run_in_background` from the Bash and Agent tools
/// and turns off auto-backgrounding, so a Bash call that reaches its timeout is killed
/// rather than moved to the background. A headless run cannot be woken after its final
/// result, so anything it backgrounds dies with it — the run would read as finished
/// with its work undone.
const DISABLE_BACKGROUND_TASKS_ENV: (&str, &str) = ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1");

/// claude's ceiling on one foreground Bash call, set on every spawn. It defaults to
/// 600000 (10 min) in 2.1.280; with backgrounding off, a longer gate would be killed at
/// 10 min, so it is raised to the engine's 1 h default per-agent deadline, which stays the run's real bound.
const BASH_MAX_TIMEOUT_ENV: (&str, &str) = ("BASH_MAX_TIMEOUT_MS", "3600000");

/// Whether a collected outcome is a **resume miss** — the run produced no reply
/// *and* its stderr carries the not-found marker. Precise on purpose: a bare
/// `NoReply` (a genuine empty reply) is not a miss and must not trigger a respawn.
fn is_resume_miss(c: &Collected) -> bool {
    matches!(c.outcome, RunOutcome::NoReply) && c.stderr.contains(RESUME_MISS)
}

/// Build this run's session plan (ADR-0067): the key of the session value the task was
/// sent on (lang-v2 §9.5), taken as is, else the agent's `session` setting with its
/// `@{run:thread}` resolved against the task's claim. Fold `<service>/<agent>/<key>` into
/// the deterministic id, and return a `Resume` [`SessionArgs`](crate::args::SessionArgs)
/// — the worker tries resume first. `None` for a plain send when the setting is absent,
/// or when a `@{run:thread}` key has no claim (the cold-start fallback).
fn plan_session(cfg: &ClaudeAgentConfig, task: &WorkerTask) -> Option<crate::args::SessionArgs> {
    let key = match &task.session {
        Some(key) => key.clone(),
        None => crate::session::resolve_key(cfg.session.as_deref()?, task.claim.as_deref())?,
    };
    let id = crate::session::session_id(task.service_name.as_deref(), &task.agent_name, &key);
    Some(crate::args::SessionArgs {
        mode: crate::args::SessionMode::Resume,
        id,
        name: key,
    })
}

impl ClaudeWorker {
    /// Spawn `args`, drain both pipes to EOF, reap, and classify — the whole
    /// spawn → reaper thread → `rx.recv()` → `classify` block, self-contained so the
    /// session dispatch can call it twice (resume, then create on a miss). It owns the
    /// process-group registration **and** deregister; nothing here borrows `&mut self`,
    /// so a second call is cheap. It does **not** log the stderr diagnostic — that is
    /// the caller's, applied to the finalized outcome only, so an intermediate
    /// resume-miss is not logged as a failure.
    fn spawn_and_collect(
        &self,
        task: &WorkerTask,
        args: Vec<String>,
        delivery: PromptDelivery,
    ) -> Collected {
        // The chokepoint builds the `Command` from this spec (ADR-0008 §7,
        // mechanism (b)): we describe the program, args, working dir, env, and
        // the capture stdio (null stdin, piped stdout+stderr) and let the one
        // spawn site construct + confine the `Command`. Building it there means a
        // confinement launcher prefix can never strand this launch's piped
        // stdout/stderr or null stdin — they are reproduced after the prefix.
        let spec = SpawnSpec::new(&self.program)
            .args(args)
            .current_dir(&task.working_dir)
            // Carry the engine-tracked granted dirs as STRUCTURAL spawn dirs
            // (ADR-0008 §4): a confining backend binds them read-write alongside
            // the working dir without their being named in the policy. They are
            // structural context only — the no-policy spawn path ignores them.
            // Note this is `granted_dirs`, NOT `add_dir_paths()`: the scratch dir is
            // reachable to the agent but bound only when the policy names it.
            .granted_dirs(task.granted_dirs.clone())
            // Read-only carve-outs inside the granted dirs (ADR-0015 §6): a worktree
            // backing store grants its dirs read-write but carves hooks/config
            // read-only so a confined agent cannot plant a sandbox-escape vector.
            .read_only_carveouts(task.read_only_carveouts.clone())
            // Background tasks off and the foreground Bash ceiling at one hour, so the
            // agent cannot leave work behind its final result. Set BEFORE the task's own
            // `env { … }`, because `envs` extends: a service naming either still wins.
            .envs([DISABLE_BACKGROUND_TASKS_ENV, BASH_MAX_TIMEOUT_ENV])
            .envs(task.extra_env.clone())
            // The run context the composer late-binds a `@{run:scratch_dir}` policy path
            // against (ADR-0011 §4.3), built from the run's `RunContext`, not this env.
            .sandbox_context(task.sandbox_context.clone())
            // A streamed prompt needs stdin to be a pipe afkd holds open and writes
            // (`crate::pump`); every other launch keeps the null stdin an unattended
            // child should have.
            .stdio(match delivery {
                PromptDelivery::Positional => SpawnStdio::PipedCapture,
                PromptDelivery::Streamed => SpawnStdio::PipedDuplex,
            });

        // Spawn through the one shared chokepoint (ADR-0008 §7): the adapter
        // owns process-group placement + registration there, so this launch and
        // the shell-command launch are created in exactly one place. The engine
        // (not this worker) owns the deadline that may kill this group; the
        // tracked-group registration here is what lets that kill reach it.
        // Carry the task's confinement stack to the chokepoint, where the adapter
        // composes it and applies the launch plan before spawn (ADR-0011 §7).
        let (mut child, pgid) =
            match self
                .process_groups
                .spawn_in_group(&task.run_token, &spec, &task.sandbox)
            {
                Ok(pair) => pair,
                Err(err) => {
                    eprintln!(
                        "afkd: could not launch worker for agent '{}': {err}",
                        task.agent_name
                    );
                    return Collected {
                        outcome: RunOutcome::NoReply,
                        stderr: String::new(),
                    };
                }
            };

        // A reaper thread drains BOTH pipes to EOF and reaps the child, sending
        // the captured output back.
        //
        // stderr is drained on its own thread, concurrently with stdout: claude
        // can emit far more than a pipe buffer (64 KiB) holds, and a child that
        // blocks mid-write to an unread stderr pipe would never reach stdout EOF
        // — wedging both drains and the `wait` behind them. Reading both at once
        // means the child can always make progress to exit.
        //
        // The **stdout** pipe is drained through `drain_decoding` (ADR-0035): it returns
        // the complete raw JSONL bytes (fed to the result-envelope extractor + `classify`,
        // exactly as the prior drain did) and, when a capture sink is present, decodes
        // each `stream-json` event and streams the rendered, source-tagged line live into
        // the service's log. The **stderr** pipe is drained raw through `drain_capturing`
        // — `claude`'s stderr is not stream-json, so it is streamed verbatim — with the
        // `[…:err]` source-tagged prefix. Both source tags name this run's agent;
        // the sink is an `Arc`, cloned per thread. `None` headless ⇒ no streaming.
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // The pump half of a streamed launch (`crate::pump`): it owns the child's
        // stdin, writes the prompt as the opening message, relays whatever the run's
        // inbox produces, and closes the pipe — which is what makes the child exit, so
        // the reaper's `wait` below depends on this thread finishing. `None` on the
        // positional path, where stdin is `/dev/null` and there is nothing to drive.
        let beat = Arc::new(crate::pump::TurnBeat::new());
        let pump = match delivery {
            PromptDelivery::Positional => None,
            PromptDelivery::Streamed => child.stdin.take().map(|stdin| {
                let (beat, inbox, prompt) =
                    (Arc::clone(&beat), task.inbox.clone(), task.prompt.clone());
                thread::spawn(move || crate::pump::pump(stdin, &beat, &inbox, &prompt))
            }),
        };
        // The drain ticks the beat only when a pump is listening; without one the
        // scan is pure cost.
        let drain_beat = pump.is_some().then(|| Arc::clone(&beat));
        let out_capture = task.log_capture.as_ref().map(|c| {
            (
                Arc::clone(&c.sink),
                source_prefix(c.prefix.as_ref(), &task.agent_name, LogStream::Stdout),
            )
        });
        let err_capture = task.log_capture.as_ref().map(|c| {
            (
                Arc::clone(&c.sink),
                source_prefix(c.prefix.as_ref(), &task.agent_name, LogStream::Stderr),
            )
        });
        // The trace seam (ADR-0068): when the run carries a trace handle, the stdout
        // drain projects each tool call into a node parented under this agent's node
        // (`trace_parent`). Cloned before the reaper closure captures it. `None` ⇒ no
        // correlation (the headless/unit path, byte-identical drain).
        let out_trace = task.trace.clone();
        let trace_parent = task.trace_parent;
        let (tx, rx) = mpsc::channel();
        let reaper = thread::spawn(move || {
            let stderr_drain = thread::spawn(move || match stderr {
                Some(err) => {
                    drain_capturing(
                        BufReader::new(err),
                        err_capture
                            .as_ref()
                            .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                        LogStream::Stderr,
                        None,
                        true,
                    )
                    .1
                }
                None => Vec::new(),
            });
            let buf = match stdout {
                Some(out) => drain_decoding(
                    BufReader::new(out),
                    out_capture
                        .as_ref()
                        .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                    out_trace.as_ref().map(|handle| (handle, trace_parent)),
                    drain_beat.as_deref(),
                ),
                None => {
                    // No stdout to read means no EOF will ever be observed, so release
                    // a waiting pump here instead.
                    if let Some(beat) = &drain_beat {
                        beat.closed();
                    }
                    Vec::new()
                }
            };
            let errbuf = stderr_drain.join().unwrap_or_default();
            let _ = child.wait();
            let _ = tx.send((buf, errbuf));
        });

        // Block on the reaper: the engine bounds this call against the agent's
        // deadline on a thread above us and, on expiry, kills our process group
        // (via the adapter), which makes the child exit and the reaper return.
        let collected = match rx.recv() {
            Ok((stdout, stderr)) => {
                // Under `stream-json` the stdout is JSONL, not one envelope: locate the
                // terminal `result` line and feed only that to the unchanged `classify`
                // (a stream with no result line → `classify("")` → `NoReply`). A success
                // with background work still pending at that line is abandoned instead.
                let stdout_str = String::from_utf8_lossy(&stdout);
                let outcome = abandon_if_pending(
                    classify(crate::stream::result_envelope(&stdout_str).unwrap_or("")),
                    crate::stream::pending_background_tasks(&stdout_str),
                );
                // Carry the raw stderr back to the caller: it decides whether this is a
                // resume-miss worth respawning (its marker vs. a genuine empty reply) and
                // whether to log the headless diagnostic — neither belongs to one spawn.
                Collected {
                    outcome,
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                }
            }
            Err(_) => Collected {
                outcome: RunOutcome::NoReply,
                stderr: String::new(),
            },
        };
        let _ = reaper.join();
        // Join the pump so its pipe is closed before we return; it has already finished
        // on every path (it closes the pipe, the child exits, the drain hits EOF, the
        // reaper reaps). Its count is deliberately not logged here: a raw `eprintln!`
        // would corrupt the alternate screen under a capture sink (ADR-0027 OQ2), and
        // the producer already narrates each delivery through the run's own sink.
        if let Some(pump) = pump {
            let _ = pump.join();
        }
        self.process_groups.deregister(pgid);
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, Confiner, FsMode, ResolvedPolicy};
    use std::sync::Mutex;

    /// A confiner recording the **composed** policy it saw **and** returning a
    /// non-empty launch plan whose launcher script `touch`es a marker, then execs
    /// the worker program. It proves both that the worker launch carries
    /// `task.sandbox` to the chokepoint (which composes it) and that the launcher
    /// prefix is applied to the worker spawn (the same application the shell path
    /// gets — ADR-0011 §7).
    struct MarkingRecorder {
        seen: Arc<Mutex<Vec<ResolvedPolicy>>>,
        launcher: std::path::PathBuf,
    }
    impl Confiner for MarkingRecorder {
        fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            self.seen
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(policy.clone());
            Ok(LaunchPlan {
                launcher: vec![self.launcher.to_string_lossy().into_owned()],
                env: Vec::new(),
            })
        }
    }

    /// A single-element stack setting `network none` — composes to a real policy.
    fn sandboxed_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("none".into())),
                block: None,
            },
        ]))])
    }

    /// The worker launch flows its task's confinement stack through the same
    /// chokepoint the shell path uses; the chokepoint composes it (folding the
    /// structural working dir + granted dirs into the grant as read-write, §4.3)
    /// and applies the launch plan's launcher prefix to the worker spawn (ADR-0011
    /// §7): the launcher's marker appears and the port saw the composed policy. The
    /// worker program is a stub (`true`) so no real CLI is invoked.
    #[test]
    fn worker_spawn_composes_then_applies_the_launcher_prefix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let marker = dir.path().join("confined");
        let launcher = dir.path().join("fake-confiner");
        std::fs::write(
            &launcher,
            format!("#!/bin/sh\ntouch '{}'\nexec \"$@\"\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let process_groups = ChildProcessGroups::with_confiner(Box::new(MarkingRecorder {
            seen: Arc::clone(&seen),
            launcher,
        }));
        let worker = ClaudeWorker::with_program("true", process_groups, BTreeMap::new());

        let granted = dir.path().join("store");
        let task = WorkerTask {
            run_token: "run-w".into(),
            granted_dirs: vec![granted.clone()],
            sandbox: sandboxed_stack(),
            ..WorkerTask::new("planner", "claude", "do it", dir.path())
        };
        // Retry past the transient ETXTBSY launch race (see `run_until_launched`):
        // this test execs a freshly-`chmod`'d launcher stub, so a parallel fork can
        // hold its write fd open and make the exec see the file busy.
        let _ = run_until_launched(&worker, &task);

        // The launcher prefix was applied to the worker spawn.
        assert!(
            marker.exists(),
            "the launcher ran ahead of the worker program"
        );
        // ...and the port saw the COMPOSED policy: `network none`, with the
        // structural working dir + granted dir folded into `fs` as read-write
        // (§4.3) — proof `compose` ran before `confine`. A retried launch (above)
        // composes once per attempt, so inspect the LAST recorded policy rather
        // than requiring exactly one.
        let recorded = seen.lock().unwrap_or_else(|p| p.into_inner());
        let rp = recorded
            .last()
            .expect("the confiner composed at least one policy");
        assert_eq!(rp.network, afkd_sandbox::NetworkMode::None);
        assert!(rp
            .fs
            .contains(&(dir.path().to_path_buf(), FsMode::ReadWrite)));
        assert!(rp.fs.contains(&(granted, FsMode::ReadWrite)));
    }

    #[test]
    fn add_dir_covers_scratch_even_though_the_bind_set_does_not() {
        // `--add-dir` is the AGENT-permission surface and is built
        // from `add_dir_paths()`, not from the sandbox bind set — so the run's scratch
        // dir (where `task.md` and the staged skills live) is reachable while
        // `granted_dirs`, which a confining backend binds, stays scratch-free. Realistic
        // paths: a stamped central run dir with a packaged `pkg.name` service, and a
        // worktree backing store.
        let scratch = std::path::PathBuf::from(
            "/home/u/.local/state/afkd/runs/afkd.selfdev/260721-070037-card-1",
        );
        let store = std::path::PathBuf::from("/home/u/git/afkd/.git");
        let task = WorkerTask {
            granted_dirs: vec![store.clone()],
            scratch_dir: Some(scratch.clone()),
            ..WorkerTask::new("planner", "claude", "do it", "/home/u/git/afkd")
        };

        let args = build_args(
            &ClaudeAgentConfig::default(),
            &task.prompt,
            &task.add_dir_paths(),
            None,
            None,
            PromptDelivery::Positional,
        );
        for dir in [&scratch, &store] {
            let d = dir.to_string_lossy().into_owned();
            let at = args.iter().position(|a| *a == d);
            assert!(at.is_some(), "missing --add-dir {d}: {args:?}");
            assert_eq!(args[at.unwrap() - 1], "--add-dir", "{args:?}");
        }
        assert!(
            !task.granted_dirs.contains(&scratch),
            "the bind set carries no scratch dir: {:?}",
            task.granted_dirs
        );
    }

    #[test]
    fn new_defaults_the_program_to_claude() {
        // The `new` constructor defaults the program to `claude` (the production
        // entry point); `host_requirements` then names that default program.
        let worker = ClaudeWorker::new(ChildProcessGroups::new(), BTreeMap::new());
        match &worker.host_requirements()[0] {
            HostRequirement::Executable { program, .. } => assert_eq!(program, "claude"),
            other => panic!("expected an Executable requirement, got {other:?}"),
        }
    }

    #[test]
    fn staged_skills_plugin_manifest_is_written_before_the_spawn() {
        // ADR-0017 Revision §2: when the task carries a staged skill plugin dir, the
        // worker writes the plugin manifest HOST-SIDE (so a `--plugin-dir` plugin
        // loads) before spawning. A `true` stub stands in for the CLI so no real run
        // happens; we assert the manifest landed under the staged dir.
        let dir = tempfile::TempDir::new().unwrap();
        let plugin = dir.path().join("claude-plugin");
        let worker = ClaudeWorker::with_program("true", ChildProcessGroups::new(), BTreeMap::new());
        let task = WorkerTask {
            run_token: "run-skill".into(),
            skill_staging_dir: Some(plugin.clone()),
            ..WorkerTask::new("planner", "claude", "do it", dir.path())
        };
        let _ = worker.run(&task);
        // The manifest was written into the staged plugin dir's meta subdir.
        let manifest = crate::plugin::manifest_path(&plugin);
        assert!(manifest.exists(), "plugin manifest written before spawn");
    }

    #[test]
    fn an_unwritable_staged_plugin_manifest_is_non_fatal() {
        // Best-effort (Revision policy): if the manifest cannot be written (here the
        // plugin dir's parent is a FILE, so creating the meta dir fails), the run is
        // not faulted — the worker logs and proceeds (the `true` stub still runs).
        let dir = tempfile::TempDir::new().unwrap();
        // A regular file where a directory would need to be: create_dir_all under it
        // fails, exercising the non-fatal manifest-write error branch.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let plugin = blocker.join("claude-plugin");
        let worker = ClaudeWorker::with_program("true", ChildProcessGroups::new(), BTreeMap::new());
        let task = WorkerTask {
            run_token: "run-skill-fail".into(),
            skill_staging_dir: Some(plugin.clone()),
            ..WorkerTask::new("planner", "claude", "do it", dir.path())
        };
        // The run completes (the stub `true` exits 0 with no JSON ⇒ NoReply), proving
        // the failed manifest write did not abort the spawn.
        let outcome = worker.run(&task).expect("run does not error");
        assert_eq!(outcome, RunOutcome::NoReply);
        assert!(
            !crate::plugin::manifest_path(&plugin).exists(),
            "no manifest could be written"
        );
    }

    #[test]
    fn declares_its_program_as_an_executable_requirement() {
        // The worker declares an executable readiness requirement naming its own
        // program (the test stub here), with a benign `--version` probe — OS-free
        // (ADR-0014 §3/§7). The default is `claude`; named only in this crate.
        let worker =
            ClaudeWorker::with_program("claude", ChildProcessGroups::new(), BTreeMap::new());
        let reqs = worker.host_requirements();
        assert_eq!(reqs.len(), 1);
        match &reqs[0] {
            HostRequirement::Executable {
                program,
                probe_args,
            } => {
                assert_eq!(program, "claude");
                assert_eq!(probe_args, &["--version".to_string()]);
            }
            other => panic!("expected an Executable requirement, got {other:?}"),
        }
    }

    #[test]
    fn log_stderr_never_panics_slicing_a_multibyte_truncation_boundary() {
        // Renamed to what this can actually prove. `log_stderr` writes with
        // `eprintln!` — there is no sink seam here, so the emitted text is not
        // observable in-process and "emits short / truncates long" cannot be
        // asserted (extracting a pure `snippet()` helper would be a production
        // change, which this audit does not make). What IS a real contract is that
        // it never panics: `&trimmed[..end]` panics outright if `end` is not a char
        // boundary, so the backstep loop is load-bearing and a 2-byte char
        // straddling MAX is exactly the input that would trip it.
        log_stderr("agent", ""); // empty: the early return
        log_stderr("agent", "boom"); // short: the whole-snippet arm
        log_stderr("agent", &"x".repeat(5000)); // > MAX: the truncating arm
        let mut multi = "a".repeat(4095);
        multi.push('é'); // a 2-byte char straddling the 4096 boundary
        multi.push_str(&"b".repeat(500));
        log_stderr("agent", &multi);
    }

    #[test]
    fn classify_success_envelope_is_finished_with_parsed_turns() {
        let envelope = r#"{"type":"result","subtype":"success","is_error":false,
            "result":"done","num_turns":3,"terminal_reason":"completed"}"#;
        // The success arm parses the present `num_turns` for the `[OK]` line; the
        // envelope carries no `total_cost_usd` or `usage`, so both are omitted (`None`).
        match classify(envelope) {
            RunOutcome::Finished {
                turns,
                cost,
                tokens,
                text,
                session,
                ..
            } => {
                assert_eq!(turns, Some(3));
                assert_eq!(cost, None);
                assert_eq!(tokens, None);
                assert_eq!(text, "done");
                // The session is the worker's, which planned it, not the envelope's.
                assert_eq!(session, None);
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn classify_success_envelope_carries_the_final_message_verbatim() {
        // The `result` string is the agent's final message, a v2 `claude.Reply`'s text:
        // multi-line, unicode, quotes and escapes kept as the agent wrote them.
        let envelope = r#"{"type":"result","subtype":"success","is_error":false,
            "result":"yes\n\nThe diff only renames `ünï` — safe to ship ✓\n\"quoted\"","num_turns":7}"#;
        match classify(envelope) {
            RunOutcome::Finished { text, .. } => assert_eq!(
                text,
                "yes\n\nThe diff only renames `ünï` — safe to ship ✓\n\"quoted\""
            ),
            other => panic!("expected Finished, got {other:?}"),
        }
        // An envelope with no `result` string finishes with empty text.
        let bare = r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1}"#;
        match classify(bare) {
            RunOutcome::Finished { text, .. } => assert_eq!(text, ""),
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn classify_success_envelope_parses_cost_when_present() {
        // When the envelope reports `total_cost_usd`, the cost rides the result.
        let envelope = r#"{"type":"result","subtype":"success","is_error":false,
            "result":"done","num_turns":2,"total_cost_usd":0.0123}"#;
        match classify(envelope) {
            RunOutcome::Finished { turns, cost, .. } => {
                assert_eq!(turns, Some(2));
                assert_eq!(cost, Some(0.0123));
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn classify_success_envelope_sums_the_usage_token_block() {
        // The success arm folds the four token counts in the `usage` block into one
        // total (3420 + 17 + 2479 + 14162 = 20078), matching the live CLI envelope
        // shape; a missing subfield would count as 0 (none missing here).
        let envelope = r#"{"type":"result","subtype":"success","is_error":false,
            "result":"done","num_turns":1,"total_cost_usd":0.05,
            "usage":{"input_tokens":3420,"output_tokens":17,
            "cache_creation_input_tokens":2479,"cache_read_input_tokens":14162}}"#;
        match classify(envelope) {
            RunOutcome::Finished { tokens, .. } => assert_eq!(tokens, Some(20_078)),
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn classify_turn_limit_is_unfinished() {
        let envelope = r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#;
        assert_eq!(classify(envelope), RunOutcome::Unfinished);
    }

    /// Write `body` to a temp `#!/bin/sh` stub, mark it `0o755`, and return it with
    /// its owning `TempDir` (kept alive so the script survives the call). Mirrors the
    /// launcher stub minted in `worker_spawn_composes_then_applies_the_launcher_prefix`.
    fn shell_stub(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let script = dir.path().join("stub.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, script)
    }

    /// Run `worker` on `task`, retrying past a transient `ETXTBSY` launch failure
    /// (which the worker reports as `NoReply` after logging "could not launch"). That
    /// race is a TEST artifact only: when one harness thread forks while another is
    /// still holding a write fd to a freshly-written stub script, the exec sees the
    /// file busy. The real `claude` is a stable installed binary, so production never
    /// hits this — but a freshly-`chmod`'d stub under parallel tests can, so we retry.
    fn run_until_launched(worker: &ClaudeWorker, task: &WorkerTask) -> RunOutcome {
        for _ in 0..50 {
            let outcome = worker.run(task).expect("run does not error");
            if outcome != RunOutcome::NoReply {
                return outcome;
            }
        }
        worker.run(task).expect("run does not error")
    }

    /// The terminal `result` envelope a stub prints on stdout — the SAME literal
    /// `classify_success_envelope_is_finished` asserts is `Finished`. Under
    /// `stream-json` it is one line of the JSONL stdout; `result_envelope` locates it
    /// and feeds it to `classify`.
    const SUCCESS_ENVELOPE: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":3,"terminal_reason":"completed"}"#;

    /// The `stream-json` stdout a streaming stub prints: a `system/init`, an assistant
    /// text turn, an assistant `tool_use`, then the terminal `result` envelope — one
    /// JSON object per line, as the live CLI emits them. The `init` and `result` frames
    /// are noise: they decode to zero lines and no longer stream (ADR-0035 amendment).
    const STREAM_INIT: &str = r#"{"type":"system","subtype":"init"}"#;
    const STREAM_TEXT: &str =
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"thinking"}]}}"#;
    const STREAM_TOOL: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo check"}}]}}"#;
    /// A `tool_result` event whose `content` carries embedded `\n` escapes (the
    /// `tool result:` / `167-` grep-dump symptom shape). serde un-escapes them to real
    /// newlines, so the decoded body spans several physical lines — pinning that the
    /// source prefix lands on **every** line, not just the head.
    const STREAM_TOOL_RESULT: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"167-a\n168-b\n169-c"}]}}"#;
    /// A `tool_use`/`tool_result` pair sharing an `id` — the join the trace correlator
    /// pairs into one `Tool` node (ADR-0068). A `Bash` call whose two-line result body
    /// sizes the node's `OUT`.
    const STREAM_TOOL_USE_ID: &str = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"call-1","name":"Bash","input":{"command":"cargo check"}}]}}"#;
    const STREAM_TOOL_RESULT_ID: &str = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"call-1","is_error":false,"content":"line one\nline two"}]}}"#;

    /// A claude worker launching `script` in place of the real CLI.
    fn stub_worker(script: &std::path::Path) -> ClaudeWorker {
        ClaudeWorker::with_program(
            script.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        )
    }

    #[test]
    fn a_success_with_a_background_task_pending_is_abandoned() {
        // The probe's background-Bash stream with the stubs' success envelope in the
        // result slot: the task started before the final result and was notified only
        // after it, so claude killed it with the run — not a finish.
        use crate::stream::task_fixtures::*;
        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{BG_CHANGED_ON}' '{BG_STARTED}' '{SUCCESS_ENVELOPE}' '{BG_CHANGED_OFF}' '{BG_KILLED}' '{BG_STOPPED}'"
        ));
        let task = WorkerTask::new("builder", "claude", "go", _dir.path());
        assert_eq!(
            run_until_launched(&stub_worker(&script), &task),
            RunOutcome::Abandoned { pending: 1 }
        );

        // The same stream without the start: the stray notification is inert and the
        // run finishes.
        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{BG_CHANGED_ON}' '{SUCCESS_ENVELOPE}' '{BG_CHANGED_OFF}' '{BG_KILLED}' '{BG_STOPPED}'"
        ));
        let task = WorkerTask::new("builder", "claude", "go", _dir.path());
        assert!(matches!(
            run_until_launched(&stub_worker(&script), &task),
            RunOutcome::Finished { .. }
        ));
    }

    #[test]
    fn only_a_finished_run_is_abandoned() {
        // A fault already carries the more useful reason; pending work does not
        // overwrite it, and a finish with nothing pending stays a finish.
        assert_eq!(
            abandon_if_pending(RunOutcome::Unfinished, 2),
            RunOutcome::Unfinished
        );
        assert_eq!(
            abandon_if_pending(RunOutcome::NoReply, 1),
            RunOutcome::NoReply
        );
        assert_eq!(
            abandon_if_pending(RunOutcome::finished(), 0),
            RunOutcome::finished()
        );
        assert_eq!(
            abandon_if_pending(RunOutcome::finished(), 3),
            RunOutcome::Abandoned { pending: 3 }
        );
    }

    #[test]
    fn the_spawn_disables_background_tasks_and_a_service_env_overrides_it() {
        // Every claude spawn runs with background tasks off and the Bash ceiling at one
        // hour; because the spec's envs EXTEND, a service's own `env { … }` naming either
        // variable still wins (the last writer), each independently of the other.
        let dir = tempfile::TempDir::new().unwrap();
        let log = dir.path().join("env.log");
        let (_stub_dir, script) = shell_stub(&format!(
            "echo \"$CLAUDE_CODE_DISABLE_BACKGROUND_TASKS $BASH_MAX_TIMEOUT_MS\" >> '{}'\nprintf '%s\\n' '{SUCCESS_ENVELOPE}'",
            log.display()
        ));
        let worker = stub_worker(&script);
        let last_line = || {
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .next_back()
                .unwrap_or_default()
                .to_string()
        };

        let task = WorkerTask::new("builder", "claude", "go", dir.path());
        assert!(matches!(
            run_until_launched(&worker, &task),
            RunOutcome::Finished { .. }
        ));
        assert_eq!(last_line(), "1 3600000", "the provider defaults");

        let mut switch_on = task.clone();
        switch_on.extra_env.insert(
            "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".to_string(),
            "0".to_string(),
        );
        assert!(matches!(
            run_until_launched(&worker, &switch_on),
            RunOutcome::Finished { .. }
        ));
        assert_eq!(
            last_line(),
            "0 3600000",
            "a service `env {{ CLAUDE_CODE_DISABLE_BACKGROUND_TASKS … }}` wins"
        );

        let mut ceiling = task.clone();
        ceiling
            .extra_env
            .insert("BASH_MAX_TIMEOUT_MS".to_string(), "1200000".to_string());
        assert!(matches!(
            run_until_launched(&worker, &ceiling),
            RunOutcome::Finished { .. }
        ));
        assert_eq!(
            last_line(),
            "1 1200000",
            "a service `env {{ BASH_MAX_TIMEOUT_MS … }}` wins"
        );
    }

    #[test]
    fn agent_stdout_events_are_decoded_and_streamed_when_capture_present() {
        // With a capture installed, each `stream-json` stdout event is decoded and
        // streamed, source-tagged, one line per event in order (proving per-line, not
        // buffered-to-exit emission); stderr is streamed raw with the `:err` tag; and the
        // result envelope still classifies `Finished`.
        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{STREAM_INIT}' '{STREAM_TEXT}' '{STREAM_TOOL}' '{STREAM_TOOL_RESULT}' '{SUCCESS_ENVELOPE}'\necho oops 1>&2"
        ));
        let worker = ClaudeWorker::with_program(
            script.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        let captured = RecordingSink::shared();
        let task = WorkerTask {
            run_token: "run-cap".into(),
            log_capture: Some(afkd_engine::log::CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn afkd_engine::log::LogSink>,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            }),
            ..WorkerTask::new("selfdev_critic", "claude", "go", _dir.path())
        };

        let outcome = run_until_launched(&worker, &task);

        let seen = captured.lines();
        // (a) the decoded stdout lines appear in order, each source-tagged with the agent
        // name: the init/result frames are noise and stream nothing, the text/tool lines
        // decode.
        let stdout: Vec<String> = seen
            .iter()
            .filter(|(s, _)| *s == LogStream::Stdout)
            .map(|(_, l)| String::from_utf8_lossy(l).into_owned())
            .collect();
        assert_eq!(
            stdout,
            vec![
                "[svc] [selfdev_critic] thinking\n".to_string(),
                "[svc] [selfdev_critic] tool: Bash(cargo check)\n".to_string(),
                // The multi-line tool_result body: the prefix on EVERY physical line,
                // no bare continuation, each line terminated.
                "[svc] [selfdev_critic] tool result: 167-a\n".to_string(),
                "[svc] [selfdev_critic] 168-b\n".to_string(),
                "[svc] [selfdev_critic] 169-c\n".to_string(),
            ],
            "each event decoded+tagged, one line per event, in order: {seen:?}"
        );
        assert!(
            !stdout
                .iter()
                .any(|l| l.contains(r#"] {"type":"#) || l.trim_start().starts_with(r#"{"type":"#)),
            "no raw JSON frame may stream to the log: {stdout:?}"
        );
        // (b) the stderr line WAS streamed raw with the `:err` source tag.
        assert!(
            seen.iter().any(|(s, l)| *s == LogStream::Stderr
                && String::from_utf8_lossy(l).contains("[svc] [selfdev_critic:err] oops")),
            "stderr line streamed with the :err source tag: {seen:?}",
        );
        // (c) the result envelope still classifies `Finished`.
        assert!(matches!(outcome, RunOutcome::Finished { .. }));
    }

    #[test]
    fn decode_split_breaks_on_embedded_carriage_returns() {
        // An embedded `\r` (and a `\r\n`) in a decoded body is a line break — each
        // sub-line is framed independently with the source prefix, so none reaches the
        // stamping sink carrying a raw `\r`. A non-JSON input line decodes verbatim, so
        // `foo\rbar` and `foo\r\nbar` both render to the two lines `foo` / `bar`, with no
        // spurious empty from the CRLF pair (D6).
        for input in [&b"foo\rbar\n"[..], &b"foo\r\nbar\n"[..]] {
            let sink = RecordingSink::new();
            drain_decoding(input, Some((&sink, b"[svc] ")), None, None);
            let lines = sink.texts();
            assert_eq!(
                lines,
                vec!["[svc] foo\n".to_string(), "[svc] bar\n".to_string()],
                "input {input:?} should split into two prefixed lines, no spurious empty",
            );
        }
    }

    #[test]
    fn headless_drain_is_byte_identical_and_records_nothing() {
        // With `None` capture, `drain_decoding` returns the input
        // bytes unchanged and streams nothing — the headless path is wholly untouched.
        let input = b"a\r\nb\n";
        let acc = drain_decoding(&input[..], None, None, None);
        assert_eq!(acc, input);
    }

    #[test]
    fn classify_from_stream_finds_the_result_envelope() {
        // A JSONL stdout's terminal `result` line is located and classified —
        // `Finished` here — while a stream with no result line classifies `NoReply`.
        let stream = format!("{STREAM_INIT}\n{STREAM_TEXT}\n{SUCCESS_ENVELOPE}\n");
        let envelope = crate::stream::result_envelope(&stream).unwrap_or("");
        assert!(matches!(classify(envelope), RunOutcome::Finished { .. }));

        let no_result = format!("{STREAM_INIT}\n{STREAM_TEXT}\n");
        let envelope = crate::stream::result_envelope(&no_result).unwrap_or("");
        assert_eq!(classify(envelope), RunOutcome::NoReply);
    }

    #[test]
    fn no_capture_keeps_classify_and_skips_streaming() {
        // A `stream-json` stub with `log_capture: None` (the headless path) still
        // classifies `Finished` off the extracted result envelope, with no sink installed
        // and no console stdout dump.
        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{STREAM_INIT}' '{STREAM_TEXT}' '{SUCCESS_ENVELOPE}'"
        ));
        let worker = ClaudeWorker::with_program(
            script.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        let task = WorkerTask {
            run_token: "run-nocap".into(),
            ..WorkerTask::new("svc", "claude", "go", _dir.path())
        };
        assert!(task.log_capture.is_none());
        assert!(matches!(
            run_until_launched(&worker, &task),
            RunOutcome::Finished { .. }
        ));
    }

    #[test]
    fn tool_calls_project_trace_nodes_parented_to_the_agent() {
        // The REAL `ClaudeWorker` drives a
        // PATH-stub `claude` (the hermetic e2e pattern) emitting a scripted
        // `tool_use`/`tool_result` pair, with a recording `TraceSink` on the task's
        // trace handle. The correlator projects the pair into one `Tool` node
        // parented to the AGENT node, labelled by the tool, and closed by id with the
        // result body's size — the structural correlation the name promises.
        use afkd_engine::trace::{
            NodeKind, NodeStatus, TraceEvent, TraceHandle, TraceNode, TraceSink,
        };

        /// A recording sink standing in for the frontend's `JsonlTraceSink`.
        struct Recorder(Mutex<Vec<TraceEvent>>);
        impl TraceSink for Recorder {
            fn emit(&self, ev: TraceEvent) {
                self.0.lock().unwrap_or_else(|p| p.into_inner()).push(ev);
            }
        }

        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{STREAM_INIT}' '{STREAM_TOOL_USE_ID}' '{STREAM_TOOL_RESULT_ID}' '{SUCCESS_ENVELOPE}'"
        ));
        let worker = ClaudeWorker::with_program(
            script.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );

        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(afkd_system::SystemLogClock::default()),
        );
        // Open the `Agent` node the interpreter's `run_agent` bracket would, drawing its
        // id from the SAME handle so the tool node ids continue the one per-service
        // sequence — then hand the node id to the task as the tool nodes' parent.
        let agent_id = handle.opened(
            None,
            NodeKind::Agent,
            "run_agent: planner".into(),
            String::new(),
        );
        let task = WorkerTask {
            run_token: "run-trace".into(),
            trace: Some(handle.clone()),
            trace_parent: Some(agent_id),
            ..WorkerTask::new("planner", "claude", "go", _dir.path())
        };

        let outcome = run_until_launched(&worker, &task);
        handle.closed(agent_id, NodeStatus::Ok, 0, None, None, None, None);
        assert!(matches!(outcome, RunOutcome::Finished { .. }));

        let events = rec.0.lock().unwrap_or_else(|p| p.into_inner());
        // Exactly one `Tool` node opened, parented UNDER the agent node.
        let tool_nodes: Vec<&TraceNode> = events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Tool => Some(node),
                _ => None,
            })
            .collect();
        assert_eq!(tool_nodes.len(), 1, "one tool node opened: {events:?}");
        assert_eq!(
            tool_nodes[0].parent,
            Some(agent_id),
            "the tool node parents onto the agent node"
        );
        assert_eq!(tool_nodes[0].label, "Bash");
        let tool_id = tool_nodes[0].id;

        // Its close is paired BY ID (not by position) and sizes `OUT` from the
        // two-line result body — exactly once. No wall-clock comparison between the
        // tool and agent spans: both are measured in one process off the same clock,
        // so any ordering between them is a timing bet (the old assertion held only
        // because the stub slept), and the correlation this test is named for is
        // proven structurally by the parenting and the id pairing.
        let closes: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Closed { id, out, .. } if *id == tool_id => Some(*out),
                _ => None,
            })
            .collect();
        assert_eq!(
            closes,
            vec![Some(afkd_engine::trace::OutSize::Lines(2))],
            "the tool node closes once, by id, sized from the result body: {events:?}",
        );
    }

    #[test]
    fn is_resume_miss_only_for_no_reply_with_the_marker() {
        // A resume miss is `NoReply` AND the not-found marker in stderr — precise, so a
        // genuine empty reply (bare `NoReply`) or a finished run never triggers a respawn.
        let miss = Collected {
            outcome: RunOutcome::NoReply,
            stderr: format!("{RESUME_MISS}: 1234-abcd\n"),
        };
        assert!(is_resume_miss(&miss), "NoReply + marker is a miss");
        let empty_reply = Collected {
            outcome: RunOutcome::NoReply,
            stderr: "some unrelated diagnostic".into(),
        };
        assert!(!is_resume_miss(&empty_reply), "bare NoReply is not a miss");
        let finished_with_marker = Collected {
            outcome: RunOutcome::finished(),
            stderr: RESUME_MISS.into(),
        };
        assert!(
            !is_resume_miss(&finished_with_marker),
            "a finished run is never a miss, marker or not"
        );
    }

    #[test]
    fn plan_session_resolves_claim_service_and_agent_into_a_resume() {
        // The plan folds `<service>/<agent>/<resolved key>` into a `Resume` `SessionArgs`
        // whose id matches the pure derivation, and whose name is the resolved key.
        let cfg = ClaudeAgentConfig {
            session: Some("groom-@{run:thread}".into()),
            ..Default::default()
        };
        let task = WorkerTask {
            service_name: Some("groomer".into()),
            claim: Some("card-42".into()),
            ..WorkerTask::new("bot", "claude", "go", ".")
        };
        let plan = plan_session(&cfg, &task).expect("a session is planned");
        assert_eq!(plan.mode, crate::args::SessionMode::Resume);
        assert_eq!(
            plan.name, "groom-card-42",
            "the resolved key labels the mint"
        );
        assert_eq!(
            plan.id,
            crate::session::session_id(Some("groomer"), "bot", "groom-card-42"),
            "the id matches the pure derivation"
        );
    }

    #[test]
    fn a_shared_session_keeps_one_conversation_per_service_and_agent() {
        // `session shared` lowers to the constant key `shared`: one conversation for the
        // agent in its service, whatever the run claimed or whether it claimed at all.
        let cfg = ClaudeAgentConfig {
            session: Some("shared".into()),
            ..Default::default()
        };
        let task = |service: &str, agent: &str, claim: Option<&str>| WorkerTask {
            service_name: Some(service.into()),
            claim: claim.map(String::from),
            ..WorkerTask::new(agent, "claude", "go", ".")
        };
        let id = |t: WorkerTask| plan_session(&cfg, &t).map(|plan| plan.id);
        let mine = id(task("site ✓", "builder", Some("card 42")));
        assert_eq!(
            mine,
            Some(crate::session::session_id(
                Some("site ✓"),
                "builder",
                "shared"
            ))
        );
        assert_eq!(id(task("site ✓", "builder", Some("card 43"))), mine);
        assert_eq!(id(task("site ✓", "builder", None)), mine);
        assert_ne!(id(task("other", "builder", Some("card 42"))), mine);
        assert_ne!(id(task("site ✓", "reviewer", Some("card 42"))), mine);
    }

    #[test]
    fn a_session_values_key_wins_over_the_setting_and_carries_across_runs() {
        // A send on a session value (lang-v2 §9.5) names its key: it wins over the
        // agent's setting, is taken verbatim (no `@{run:thread}` substitution), needs
        // no setting at all, and folds with service and agent as a setting key does, so
        // the same key in another run (another token) is the same conversation.
        let per_claim = ClaudeAgentConfig {
            session: Some("@{run:thread}".into()),
            ..Default::default()
        };
        let task = |run: &str, key: &str| WorkerTask {
            run_token: run.into(),
            service_name: Some("site ✓".into()),
            claim: Some("card 42".into()),
            session: Some(key.into()),
            ..WorkerTask::new("bot", "claude", "go", ".")
        };
        let plan = plan_session(&per_claim, &task("run1", "notes ✓")).expect("a plan");
        assert_eq!(plan.mode, crate::args::SessionMode::Resume);
        assert_eq!(plan.name, "notes ✓");
        assert_eq!(
            plan.id,
            crate::session::session_id(Some("site ✓"), "bot", "notes ✓")
        );
        let id = |cfg: &ClaudeAgentConfig, t: WorkerTask| plan_session(cfg, &t).map(|p| p.id);
        assert_eq!(
            id(&ClaudeAgentConfig::default(), task("run2", "notes ✓")),
            Some(plan.id.clone()),
            "no setting needed, and another run resumes it"
        );
        let literal = id(&per_claim, task("run1", "@{run:thread}"));
        assert_eq!(
            literal,
            Some(crate::session::session_id(
                Some("site ✓"),
                "bot",
                "@{run:thread}"
            )),
            "the key is not substituted"
        );
        assert_ne!(id(&per_claim, task("run1", "other")), Some(plan.id));
    }

    #[test]
    fn plan_session_is_none_when_absent_or_claimless() {
        // No `session` setting ⇒ no plan (cold). An `@{run:thread}` key on a claimless
        // run ⇒ no plan (the cold-start fallback), never an id over an empty claim.
        let task = WorkerTask {
            service_name: Some("s".into()),
            ..WorkerTask::new("bot", "claude", "go", ".")
        };
        assert!(plan_session(&ClaudeAgentConfig::default(), &task).is_none());
        let cfg = ClaudeAgentConfig {
            session: Some("@{run:thread}".into()),
            ..Default::default()
        };
        assert!(
            plan_session(&cfg, &task).is_none(),
            "a claimless @{{run:thread}} key cold-starts"
        );
    }

    #[test]
    fn classify_other_error_and_garbage_are_no_reply() {
        assert_eq!(
            classify(r#"{"subtype":"error_during_execution","is_error":true}"#),
            RunOutcome::NoReply
        );
        assert_eq!(
            classify(r#"{"permission_denials":["x"],"is_error":true,"subtype":"error"}"#),
            RunOutcome::NoReply
        );
        assert_eq!(classify("not json"), RunOutcome::NoReply);
        assert_eq!(classify("   "), RunOutcome::NoReply);
    }

    // --- The streamed launch (`crate::pump`) ---

    /// A stub that behaves like `claude --input-format stream-json`: it reads user
    /// message frames off stdin, records each one, answers every frame with a terminal
    /// `result` envelope, and exits when the pipe closes.
    fn streaming_stub(record: &std::path::Path) -> (tempfile::TempDir, std::path::PathBuf) {
        shell_stub(&format!(
            r#"while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  printf '%s\n' '{}'
done"#,
            record.display(),
            SUCCESS_ENVELOPE,
        ))
    }

    /// The text of each user frame the stub recorded, in order.
    fn recorded(path: &std::path::Path) -> Vec<String> {
        let body = std::fs::read_to_string(path).unwrap_or_default();
        body.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let v: serde_json::Value =
                    serde_json::from_str(l).expect("one JSON frame per line");
                v["message"]["content"][0]["text"]
                    .as_str()
                    .expect("a text block")
                    .to_string()
            })
            .collect()
    }

    /// A task carrying an attached inbox, plus the queue to push into.
    fn streamed_task(
        dir: &std::path::Path,
        prompt: &str,
    ) -> (WorkerTask, afkd_engine::inbox::Inbox) {
        let queue = afkd_engine::inbox::Inbox::attached();
        let task = WorkerTask {
            run_token: "run-stream".into(),
            inbox: queue.clone(),
            ..WorkerTask::new("planner", "claude", prompt, dir)
        };
        (task, queue)
    }

    /// The end-to-end shape of a streamed launch with nothing to add: the prompt goes
    /// over stdin as one frame, the child is released at the first turn boundary, and
    /// the outcome is classified from the stream exactly as a positional run's is.
    #[test]
    fn a_streamed_launch_sends_the_prompt_on_stdin_and_closes_the_pipe() {
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = streaming_stub(&record);
        let worker = ClaudeWorker::with_program(
            stub.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        let (task, _queue) = streamed_task(recdir.path(), "do the thing");

        let outcome = run_until_launched(&worker, &task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "the run classified from its stream: {outcome:?}"
        );
        assert_eq!(
            recorded(&record),
            vec!["do the thing".to_string()],
            "the prompt reached the child as one stdin frame"
        );
    }

    /// The whole point: something queued while the agent is working is delivered into
    /// the same launch, as a second frame, before the pipe closes.
    #[test]
    fn a_message_queued_mid_run_reaches_the_same_launch() {
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = streaming_stub(&record);
        let worker = ClaudeWorker::with_program(
            stub.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        let (task, queue) = streamed_task(recdir.path(), "do the thing");
        // Queued before the run starts, so it is waiting at the first turn boundary —
        // the deterministic stand-in for a comment landing mid-run.
        queue.push("also: keep the old flag working");

        let outcome = run_until_launched(&worker, &task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            recorded(&record),
            vec![
                "do the thing".to_string(),
                "also: keep the old flag working".to_string()
            ],
            "both the brief and the mid-run message reached ONE launch"
        );
    }

    /// A run with no inbox takes the positional path unchanged: nothing is written to
    /// stdin at all, and the prompt rides in the argument vector as it always did.
    #[test]
    fn a_run_without_an_inbox_still_launches_positionally() {
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = streaming_stub(&record);
        let worker = ClaudeWorker::with_program(
            stub.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        // No `.with_inbox(…)`: the detached default.
        let task = WorkerTask {
            run_token: "run-plain".into(),
            ..WorkerTask::new("planner", "claude", "do the thing", recdir.path())
        };
        let _ = run_until_launched(&worker, &task);
        assert!(
            recorded(&record).is_empty(),
            "a positional launch writes nothing to its child's stdin"
        );
    }

    /// The production shape: a **confined** streamed launch. The chokepoint rebuilds
    /// the `Command` behind a launcher prefix (bwrap in production, an `exec "$@"`
    /// stub here), and the stdin pipe has to survive that reconstruction — if it did
    /// not, a sandboxed agent would be launched with a stdin it could never read and
    /// would hang until its deadline. Nothing about that failure is visible in the
    /// unconfined tests above, which is why this one exists.
    #[test]
    fn a_streamed_launch_keeps_its_stdin_pipe_behind_a_launcher_prefix() {
        use std::os::unix::fs::PermissionsExt;
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = streaming_stub(&record);

        let launcher = recdir.path().join("fake-confiner");
        std::fs::write(&launcher, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let process_groups = ChildProcessGroups::with_confiner(Box::new(MarkingRecorder {
            seen: Arc::new(Mutex::new(Vec::new())),
            launcher,
        }));
        let worker = ClaudeWorker::with_program(
            stub.to_string_lossy().into_owned(),
            process_groups,
            BTreeMap::new(),
        );
        let (task, queue) = streamed_task(recdir.path(), "do the thing");
        let task = WorkerTask {
            sandbox: sandboxed_stack(),
            ..task
        };
        queue.push("and one more thing");

        let outcome = run_until_launched(&worker, &task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            recorded(&record),
            vec!["do the thing".to_string(), "and one more thing".to_string()],
            "both frames crossed the launcher prefix into the confined child"
        );
    }
}
