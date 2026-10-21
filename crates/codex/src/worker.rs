//! The real [`Worker`]: launch the `codex` CLI for an agent step, spawning it
//! (without a shell) in its own tracked process group, streaming its `--json`
//! events live into the service log, and classifying the terminal turn event
//! extracted from that stream (ADR-0005 decision 3, ADR-0035).
//!
//! The per-agent settings were validated and mapped at construction time
//! ([`crate::settings`] / [`crate::args`]); this module owns only the thin
//! effectful glue: prepare the run's codex home, plan the session, spawn, drain
//! both pipes, reap, classify, remember the conversation id. It does not own the
//! deadline — the engine guarantees the timeout (ADR-0006 OQ1), racing every
//! `Worker::run` and stopping this worker's process group on expiry. The worker
//! still registers its group — and, per ADR-0008 §7, it does so through the
//! **same single spawn chokepoint** the shell-command path uses
//! ([`ChildProcessGroups::spawn_in_group`]) so that stop reaches it and the
//! confinement composition (ADR-0011 §7) wraps this launch too. A *live* `codex`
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

use crate::args::{build_args, SessionArgs};
use crate::settings::CodexAgentConfig;
use crate::store::SessionStore;

/// The real worker: launches the `codex` CLI for each agent step, mapping each
/// task to the per-agent configuration validated when the worker was built.
pub struct CodexWorker {
    program: String,
    process_groups: Arc<ChildProcessGroups>,
    /// Validated per-agent configuration, keyed by agent name. An agent absent
    /// here (only in narrow tests; production registers every agent) runs with
    /// the default configuration (no flags).
    configs: BTreeMap<String, CodexAgentConfig>,
    /// The per-home session key → thread-id map backing `session` (ADR-0067).
    store: SessionStore,
}

impl CodexWorker {
    /// A worker that runs the `codex` program with the given per-agent configs,
    /// remembering each conversation's thread id in `store`.
    pub fn new(
        process_groups: Arc<ChildProcessGroups>,
        configs: BTreeMap<String, CodexAgentConfig>,
        store: SessionStore,
    ) -> Self {
        Self::with_program("codex", process_groups, configs, store)
    }

    /// A worker that runs `program` instead of `codex`, sharing `process_groups`.
    ///
    /// The default is `codex`; this seam exists so a test can point the worker
    /// at a stub binary without invoking the real CLI.
    pub fn with_program(
        program: impl Into<String>,
        process_groups: Arc<ChildProcessGroups>,
        configs: BTreeMap<String, CodexAgentConfig>,
        store: SessionStore,
    ) -> Self {
        Self {
            program: program.into(),
            process_groups,
            configs,
            store,
        }
    }
}

/// Classify the terminal `codex exec --json` turn event into a [`RunOutcome`].
///
/// [`crate::stream::terminal_event`] locates the one line this reads — the last
/// `turn.completed` / `turn.failed` / `error` frame — so this keeps a single-envelope
/// contract (ADR-0035). A completed turn is the only success:
///
/// - `turn.completed` ⇒ [`RunOutcome::Finished`], with the token total off its
///   `usage` block (see [`total_tokens`]). One `codex exec` runs exactly one turn, so
///   `turns` is `1`; codex reports **no** USD figure, so the cost rides as `None` and
///   the `[OK]` narration reads `(1 turns, <dur>, <n> tok)`. The final text and the
///   conversation id are not in this frame: the spawn fills them from the stream.
/// - `turn.failed`, `error`, a stream with no terminal frame at all (an empty input
///   here), or garbage ⇒ [`RunOutcome::NoReply`].
///
/// [`RunOutcome::Unfinished`] is unreachable: it means "stopped at a turn limit", and
/// codex has no analogue of claude's `error_max_turns` — no turn cap it reports, so
/// nothing to map onto it.
pub fn classify(terminal: &str) -> RunOutcome {
    let trimmed = terminal.trim();
    if trimmed.is_empty() {
        return RunOutcome::NoReply;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return RunOutcome::NoReply;
    };
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("turn.completed") => RunOutcome::Finished {
            turns: Some(1),
            cost: None,
            tokens: total_tokens(value.get("usage")),
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        },
        // A failed turn, a run-level error, or a frame the locator should never have
        // handed over: the run produced no usable reply.
        _ => RunOutcome::NoReply,
    }
}

/// Fold a completed turn's token `usage` block into one total, or `None` when no
/// `usage` object is present (the envelope-verification rule — absence is reported as
/// "unknown", never a fabricated `0`).
///
/// The total is `input_tokens + output_tokens` and deliberately **not** the sum of all
/// four reported counts: `cached_input_tokens` is a *subset* of `input_tokens` and
/// `reasoning_output_tokens` a subset of `output_tokens` in OpenAI's usage accounting,
/// so adding them double-counts (the documented sample would read 49 333 rather than
/// its true 24 885). Each field is best-effort — a missing or garbled one counts as
/// `0`, so a field the CLI renames degrades the figure rather than breaking the run.
fn total_tokens(usage: Option<&serde_json::Value>) -> Option<u64> {
    let usage = usage?;
    let field = |name: &str| {
        usage
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    Some(field("input_tokens") + field("output_tokens"))
}

/// Emit a bounded snippet of a worker's stderr when its run did not finish, so
/// an acceptance failure has a diagnostic trail without dumping a chatty child's
/// full (potentially multi-megabyte) stderr.
fn log_stderr(agent: &str, stderr: &str) {
    const MAX: usize = 4096;
    let snippet = stderr.trim();
    if snippet.is_empty() {
        return;
    }
    if snippet.len() <= MAX {
        eprintln!("afkd: agent '{agent}' did not finish; stderr:\n{snippet}");
    } else {
        let mut end = MAX;
        while !snippet.is_char_boundary(end) {
            end -= 1;
        }
        eprintln!(
            "afkd: agent '{agent}' did not finish; stderr ({} bytes, first {end} shown):\n{}…",
            snippet.len(),
            &snippet[..end]
        );
    }
}

/// Drain a `--json` stdout `reader` to EOF, returning the raw child bytes, and
/// — when `capture` is `Some` — decode each event line and stream the rendered,
/// source-tagged result through the sink **as it arrives** (the live-streaming path;
/// ADR-0035). When `trace` is `Some`, additionally pair each `item.started` with its
/// `item.completed` through a [`StreamState`](crate::stream::StreamState) and emit the
/// resulting trace nodes onto the handle (ADR-0068), stamped from the handle's clock.
///
/// The returned `Vec<u8>` accumulates the untouched child bytes exactly as
/// [`drain_capturing`] does, so the stream locators and the diagnostic see the raw
/// stream — the pure/effectful boundary (the bytes are never the decoder's rendered
/// text). The rendered lines are streamed identically whether they come from the
/// stateless [`crate::stream::decode_event`] (no trace) or the stateful
/// `StreamState::feed` (trace): each is split on `\r\n`/`\r`/`\n` and each physical
/// line is emitted through [`emit_line`] framed with `prefix`, so a multi-line decoded
/// body wears the tag on every line. With **both** `capture` and `trace` `None`
/// (headless) nothing is streamed or correlated — a byte-identical plain drain to EOF.
fn drain_decoding(
    mut reader: impl BufRead,
    capture: Option<(&dyn LogSink, &[u8])>,
    trace: Option<(&afkd_engine::trace::TraceHandle, Option<u64>)>,
) -> Vec<u8> {
    // When tracing, one `StreamState` correlates the whole stream, drawing ids from the
    // handle's shared allocator (so item node ids never collide with the interpreter's)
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
            Ok(0) | Err(_) => return acc,
            Ok(_) => {
                // Route the line through the stateful correlator when tracing (it must
                // run to emit events, capture or not), else the stateless decoder — but
                // only when a capture sink wants the rendered lines. With neither, the
                // fully-headless path skips decoding entirely and just accumulates bytes.
                match &mut state {
                    Some((handle, clock, state)) => {
                        let line = String::from_utf8_lossy(&chunk);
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
                            let rendered =
                                crate::stream::decode_event(&String::from_utf8_lossy(&chunk));
                            stream_rendered(sink, prefix, &rendered);
                        }
                    }
                }
                acc.extend_from_slice(&chunk);
            }
        }
    }
}

/// Frame each of an event's `rendered` lines onto `sink` with the source-tagged
/// `prefix`. One event decodes to zero, one, or many rendered lines (a housekeeping
/// frame emits none — that is the suppression); each rendered line may itself carry
/// several physical lines (a multi-line agent message), and an embedded `\r` is a line
/// break too. Normalize CRs to LF first — the `\r\n`-before-`\r` order keeps a CRLF
/// pair from synthesizing a spurious empty — then frame each physical line so every one
/// wears the tag and is separately stamped.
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

impl DeclaresHostNeeds for CodexWorker {
    /// Declare the host need this provider's run-time launch has (ADR-0014 §3/§7):
    /// the worker program (`codex`, or the test stub it was pointed at) must
    /// **resolve on `PATH` and be runnable**. Named here in the vendor crate — the
    /// core never spells `codex` — and probed with the benign `--version`-class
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

impl Worker for CodexWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        let default = CodexAgentConfig::default();
        let cfg = self.configs.get(&task.agent_name).unwrap_or(&default);

        // The run's own codex home (ADR-0017 Revision §2, ADR-0019 §2): the engine
        // staged this agent's skills flat under `<scratch>/codex-home/skills/<flat>`,
        // which is exactly the `$CODEX_HOME/skills` root codex discovers skills from,
        // so the home is materialized HOST-SIDE here (afkd's own scratch, written
        // unconfined) and named on the spawn below. Best-effort, like the claude
        // plugin manifest: a home that cannot be prepared is logged and skipped — the
        // agent still runs, just without its staged skills — never a fatal run failure
        // (Revision policy).
        let home = crate::home::codex_home(task);
        if let Some(home) = &home {
            if let Err(err) = crate::home::prepare(home) {
                eprintln!(
                    "afkd: could not prepare the codex home for agent '{}' at {}: {err} (skills skipped)",
                    task.agent_name,
                    home.display(),
                );
            }
        }

        // Session plan (ADR-0067): resolve the `session "<key>"` setting against this
        // run's claim and fold it into the `<service>/<agent>/<key>`
        // triple the store remembers a thread id under. `None` ⇒ a cold conversation
        // (absent setting, or an `@{run:thread}` key on a claimless run — the
        // defensive cold-start fallback), and nothing is ever recorded.
        let store_key = plan_session(cfg, task);
        // Codex mints its own ids and has no `--session-id`, so a resume is possible
        // only when this key already has one remembered. A lookup miss is not an
        // error: cold-start, and record whatever id this run's conversation gets.
        let resume = store_key
            .as_deref()
            .and_then(|key| self.store.get(key))
            .map(|thread_id| SessionArgs { thread_id });
        let mk_args = |session: Option<&SessionArgs>| build_args(cfg, &task.prompt, session);

        // Dispatch: a cold run is one spawn; a resume whose conversation was pruned
        // respawns once, cold. The miss is detected structurally rather than off a
        // marker string — see `is_resume_miss`.
        let collected = match &resume {
            None => self.spawn_and_collect(task, mk_args(None), home.as_deref()),
            Some(resume) => {
                let first = self.spawn_and_collect(task, mk_args(Some(resume)), home.as_deref());
                if is_resume_miss(&first) {
                    self.spawn_and_collect(task, mk_args(None), home.as_deref())
                } else {
                    first
                }
            }
        };

        // Remember the conversation this run ran in, so the next run of the same
        // service+agent+key continues it. A resume re-records the id it already used
        // (idempotent); a cold start — the first ever, or the one after a miss —
        // records the new one. A run that started no conversation records nothing.
        if let (Some(key), Some(thread_id)) = (&store_key, &collected.thread_id) {
            self.store.record(key, thread_id);
        }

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
        // A session run reports the conversation it ran in; a cold one reports none,
        // even though codex started one, since nothing will continue it.
        Ok(match (collected.outcome, store_key) {
            (
                RunOutcome::Finished {
                    session: _,
                    turns,
                    cost,
                    tokens,
                    text,
                    fields,
                },
                Some(_),
            ) => RunOutcome::Finished {
                turns,
                cost,
                tokens,
                text,
                session: collected.thread_id,
                fields,
            },
            (outcome, _) => outcome,
        })
    }
}

/// The outcome of one spawn, plus the two facts about its stream the caller needs: the
/// conversation id codex reported (`None` when it started none) and the raw stderr.
/// Neither belongs to a single spawn — the id is what the session store remembers
/// across runs, and the stderr feeds the headless diagnostic the caller applies to the
/// *finalized* outcome only, so an intermediate resume-miss is not logged as a failure.
struct Collected {
    outcome: RunOutcome,
    thread_id: Option<String>,
    stderr: String,
}

/// Whether a collected resume attempt **missed** — its conversation was pruned, so
/// codex never continued it.
///
/// Structural, not a marker string: afkd passes `--json` on every launch, so a run that
/// started a conversation *always* emits `thread.started`. A resume that produced no
/// reply **and** reported no conversation id therefore never got off the ground, while
/// a genuine empty reply still carries its id and is not a miss. Claude's equivalent
/// keys off a version-pinned English sentence; codex's is unpinnable without the
/// binary, and a guessed one would silently never run.
fn is_resume_miss(c: &Collected) -> bool {
    matches!(c.outcome, RunOutcome::NoReply) && c.thread_id.is_none()
}

/// Build this run's session plan (ADR-0067): the key of the session value the task was
/// sent on (lang-v2 §9.5), taken as is, else the agent's `session` setting with its
/// `@{run:thread}` resolved against the task's claim. Fold `<service>/<agent>/<key>` into
/// the key [`crate::store`] remembers a thread id under. `None` for a plain send when the
/// setting is absent, or when a `@{run:thread}` key has no claim (the cold-start
/// fallback).
fn plan_session(cfg: &CodexAgentConfig, task: &WorkerTask) -> Option<String> {
    let key = match &task.session {
        Some(key) => key.clone(),
        None => crate::session::resolve_key(cfg.session.as_deref()?, task.claim.as_deref())?,
    };
    Some(crate::session::store_key(
        task.service_name.as_deref(),
        &task.agent_name,
        &key,
    ))
}

impl CodexWorker {
    /// Spawn `args` with `home` as the run's `CODEX_HOME`, drain both pipes to EOF,
    /// reap, and classify — the whole spawn → reaper thread → `rx.recv()` → `classify`
    /// block, self-contained so the session dispatch can call it twice (resume, then
    /// cold on a miss). It owns the process-group registration **and** deregister;
    /// nothing here borrows `&mut self`, so a second call is cheap. It does **not** log
    /// the stderr diagnostic — that is the caller's, applied to the finalized outcome.
    fn spawn_and_collect(
        &self,
        task: &WorkerTask,
        args: Vec<String>,
        home: Option<&std::path::Path>,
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
            .granted_dirs(task.granted_dirs.clone())
            // Read-only carve-outs inside the granted dirs (ADR-0015 §6): a worktree
            // backing store grants its dirs read-write but carves hooks/config
            // read-only so a confined agent cannot plant a sandbox-escape vector.
            .read_only_carveouts(task.read_only_carveouts.clone())
            // `CODEX_HOME` points codex at this run's throwaway home — where its
            // skills were staged and where its `config.toml` was just written. Set
            // BEFORE the task's own `env { … }`, because `envs` extends: a service
            // naming `CODEX_HOME` therefore still wins.
            .envs(
                home.map(|home| {
                    (
                        crate::home::CODEX_HOME_ENV.to_string(),
                        home.to_string_lossy().into_owned(),
                    )
                })
                .into_iter()
                .collect::<Vec<_>>(),
            )
            .envs(task.extra_env.clone())
            // The run context the composer late-binds a `@{run:scratch_dir}` policy path
            // against (ADR-0011 §4.3), built from the run's `RunContext`, not this env.
            .sandbox_context(task.sandbox_context.clone())
            .stdio(SpawnStdio::PipedCapture);

        // Spawn through the one shared chokepoint (ADR-0008 §7): the adapter
        // owns process-group placement + registration there, so this launch and
        // the shell-command launch are created in exactly one place. The engine
        // (not this worker) owns the deadline that may stop this group; the
        // tracked-group registration here is what lets that stop reach it.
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
                        thread_id: None,
                        stderr: String::new(),
                    };
                }
            };

        // A reaper thread drains BOTH pipes to EOF and reaps the child, sending
        // the captured output back.
        //
        // stderr is drained on its own thread, concurrently with stdout: codex
        // can emit far more than a pipe buffer (64 KiB) holds, and a child that
        // blocks mid-write to an unread stderr pipe would never reach stdout EOF
        // — wedging both drains and the `wait` behind them. Reading both at once
        // means the child can always make progress to exit.
        //
        // The **stdout** pipe is drained through `drain_decoding` (ADR-0035): it returns
        // the complete raw JSONL bytes (fed to the terminal-event and thread-id
        // locators, exactly as a plain drain would) and, when a capture sink is present,
        // decodes each `--json` event and streams the rendered, source-tagged line live
        // into the service's log. The **stderr** pipe is drained raw through
        // `drain_capturing` — under `--json` the event stream is stdout, so whatever
        // reaches stderr is streamed verbatim — with the `[…:err]` source-tagged prefix.
        // Both source tags name this run's agent; the sink is an `Arc`, cloned per
        // thread. `None` headless ⇒ no streaming.
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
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
        // drain projects each item into a node parented under this agent's node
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
                ),
                None => Vec::new(),
            };
            let errbuf = stderr_drain.join().unwrap_or_default();
            let _ = child.wait();
            let _ = tx.send((buf, errbuf));
        });

        // Block on the reaper: the engine bounds this call against the agent's
        // deadline on a thread above us and, on expiry, stops our process group
        // (via the adapter), which makes the child exit and the reaper return.
        let collected = match rx.recv() {
            Ok((stdout, stderr)) => {
                // The stdout is JSONL, not one envelope: locate the terminal turn event
                // and feed only that to `classify` (a stream with no terminal line →
                // `classify("")` → `NoReply`), and read the conversation id this run
                // reported — the session store's half, and the resume-miss signal.
                let stdout_str = String::from_utf8_lossy(&stdout);
                let outcome =
                    match classify(crate::stream::terminal_event(&stdout_str).unwrap_or("")) {
                        RunOutcome::Finished {
                            turns,
                            cost,
                            tokens,
                            session,
                            text: _,
                            fields,
                        } => RunOutcome::Finished {
                            turns,
                            cost,
                            tokens,
                            text: crate::stream::final_message(&stdout_str).unwrap_or_default(),
                            session,
                            fields,
                        },
                        other => other,
                    };
                Collected {
                    outcome,
                    thread_id: crate::stream::thread_id(&stdout_str),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                }
            }
            Err(_) => Collected {
                outcome: RunOutcome::NoReply,
                thread_id: None,
                stderr: String::new(),
            },
        };
        let _ = reaper.join();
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

    /// The four documented `codex exec --json` event lines, copied
    /// character-for-character from the vendor's sample (the same literals
    /// [`crate::stream`]'s tests use). Every other fixture below probes an
    /// *optional* field and says so, so this claim stays undiluted.
    const THREAD_STARTED: &str =
        r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
    const ITEM_STARTED: &str = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"bash -lc ls","status":"in_progress"}}"#;
    const ITEM_COMPLETED: &str =
        r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"…"}}"#;
    const TURN_COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":24763,"cached_input_tokens":24448,"output_tokens":122,"reasoning_output_tokens":0}}"#;

    /// A realistic agent message: several lines, wide/unicode text, and a `{` that a
    /// naive "is this a raw frame?" filter would trip over. The prefix must land on
    /// **every** physical line the decoded body spans.
    const ITEM_COMPLETED_PROSE: &str = r#"{"type":"item.completed","item":{"id":"item_4","type":"agent_message","text":"デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added"}}"#;

    /// The `item.completed` pairing with [`ITEM_STARTED`], carrying the optional
    /// `status`/`exit_code`/`aggregated_output` fields (a defensive-read probe, not
    /// part of the documented sample).
    const ITEM_COMPLETED_TOOL: &str = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","status":"completed","exit_code":0,"aggregated_output":"Cargo.toml\nsrc"}}"#;

    /// Write `body` to a temp `#!/bin/sh` stub, mark it `0o755`, and return it with
    /// its owning `TempDir` (kept alive so the script survives the call).
    fn shell_stub(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let script = dir.path().join("stub.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, script)
    }

    /// A worker over `program` with no registered agent config (the default, no-flag
    /// settings) and a pathless session store (never resumes, never writes).
    fn worker_at(program: &std::path::Path) -> CodexWorker {
        CodexWorker::with_program(
            program.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
            SessionStore::at(None),
        )
    }

    /// Run `worker` on `task`, retrying past a transient `ETXTBSY` launch failure
    /// (which the worker reports as `NoReply` after logging "could not launch"). That
    /// race is a TEST artifact only: when one harness thread forks while another is
    /// still holding a write fd to a freshly-written stub script, the exec sees the
    /// file busy. The real `codex` is a stable installed binary, so production never
    /// hits this — but a freshly-`chmod`'d stub under parallel tests can, so we retry.
    fn run_until_launched(worker: &CodexWorker, task: &WorkerTask) -> RunOutcome {
        for _ in 0..50 {
            let outcome = worker.run(task).expect("run does not error");
            if outcome != RunOutcome::NoReply {
                return outcome;
            }
        }
        worker.run(task).expect("run does not error")
    }

    #[test]
    fn new_defaults_the_program_to_codex() {
        // The `new` constructor defaults the program to `codex` (the production entry
        // point); `host_requirements` then names that default program.
        let worker = CodexWorker::new(
            ChildProcessGroups::new(),
            BTreeMap::new(),
            SessionStore::at(None),
        );
        match &worker.host_requirements()[0] {
            HostRequirement::Executable { program, .. } => assert_eq!(program, "codex"),
            other => panic!("expected an Executable requirement, got {other:?}"),
        }
    }

    #[test]
    fn declares_its_program_as_an_executable_requirement() {
        // The worker declares an executable readiness requirement naming its own
        // program, with a benign `--version` probe — OS-free (ADR-0014 §3/§7). This is
        // what makes `afkd doctor` report a missing `codex` CLI as a host need.
        let worker = CodexWorker::with_program(
            "codex",
            ChildProcessGroups::new(),
            BTreeMap::new(),
            SessionStore::at(None),
        );
        let reqs = worker.host_requirements();
        assert_eq!(reqs.len(), 1);
        match &reqs[0] {
            HostRequirement::Executable {
                program,
                probe_args,
            } => {
                assert_eq!(program, "codex");
                assert_eq!(probe_args, &["--version".to_string()]);
            }
            other => panic!("expected an Executable requirement, got {other:?}"),
        }
    }

    #[test]
    fn classify_turn_completed_is_finished_with_the_token_total() {
        // The documented terminal line: a completed turn is `Finished`, and its token
        // figure is `input_tokens + output_tokens` = 24763 + 122 = 24885. It is NOT
        // the four-way sum (49 333): `cached_input_tokens` is a subset of the input
        // count and `reasoning_output_tokens` of the output count, so adding all four
        // double-counts. One `codex exec` is one turn, and codex reports no USD
        // figure, so the `[OK]` line renders `(1 turns, <dur>, 24885 tok)`. The text
        // and the session are the stream's, not this frame's.
        match classify(TURN_COMPLETED) {
            RunOutcome::Finished {
                turns,
                cost,
                tokens,
                text,
                session,
                ..
            } => {
                assert_eq!(turns, Some(1), "one exec is one turn");
                assert_eq!(cost, None, "codex reports no USD figure");
                assert_eq!(tokens, Some(24_885));
                assert_eq!((text.as_str(), session), ("", None));
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn classify_reads_a_partial_usage_block_and_reports_absence_as_unknown() {
        // Each usage field is best-effort (a missing one counts as 0), but a turn with
        // no `usage` object at all reports `None` — "unknown", never a fabricated 0.
        match classify(r#"{"type":"turn.completed","usage":{"output_tokens":7}}"#) {
            RunOutcome::Finished { tokens, .. } => assert_eq!(tokens, Some(7)),
            other => panic!("expected Finished, got {other:?}"),
        }
        match classify(r#"{"type":"turn.completed"}"#) {
            RunOutcome::Finished { tokens, .. } => assert_eq!(tokens, None),
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    fn classify_failure_absence_and_garbage_are_no_reply() {
        // A failed turn, a run-level error, no terminal event at all (the locator hands
        // over `""`), and garbage all classify `NoReply` — and none of them is
        // `Unfinished`, which codex can never reach: it reports no turn limit.
        for terminal in [
            r#"{"type":"turn.failed","error":{"message":"boom"}}"#,
            r#"{"type":"error","message":"stream disconnected"}"#,
            "",
            "   ",
            "not json at all",
            r#"{"type":"item.started","item":{"id":"i","type":"command_execution"}}"#,
        ] {
            assert_eq!(classify(terminal), RunOutcome::NoReply, "{terminal:?}");
        }
    }

    #[test]
    fn plan_session_folds_service_agent_and_the_resolved_key() {
        // The plan resolves `@{run:thread}` against this run's claimed unit and folds
        // the `<service>/<agent>/<key>` triple into the store key.
        let cfg = CodexAgentConfig {
            session: Some("groom-@{run:thread}".into()),
            ..Default::default()
        };
        let task = WorkerTask {
            service_name: Some("groomer".into()),
            claim: Some("card-42".into()),
            ..WorkerTask::new("bot", crate::WORKER_KIND, "go", ".")
        };
        assert_eq!(
            plan_session(&cfg, &task).as_deref(),
            Some("groomer/bot/groom-card-42")
        );
    }

    #[test]
    fn a_shared_session_keeps_one_thread_per_service_and_agent() {
        // `session shared` lowers to the constant key `shared`: one conversation for the
        // agent in its service, whatever the run claimed or whether it claimed at all.
        let cfg = CodexAgentConfig {
            session: Some("shared".into()),
            ..Default::default()
        };
        let task = |service: &str, agent: &str, claim: Option<&str>| WorkerTask {
            service_name: Some(service.into()),
            claim: claim.map(String::from),
            ..WorkerTask::new(agent, crate::WORKER_KIND, "go", ".")
        };
        let key = |t: WorkerTask| plan_session(&cfg, &t);
        let mine = key(task("site ✓", "reviewer", Some("card 42")));
        assert_eq!(mine.as_deref(), Some("site ✓/reviewer/shared"));
        assert_eq!(key(task("site ✓", "reviewer", Some("card 43"))), mine);
        assert_eq!(key(task("site ✓", "reviewer", None)), mine);
        assert_ne!(key(task("other", "reviewer", Some("card 42"))), mine);
        assert_ne!(key(task("site ✓", "builder", Some("card 42"))), mine);
    }

    #[test]
    fn a_session_values_key_wins_over_the_setting_and_carries_across_runs() {
        // A send on a session value (lang-v2 §9.5) names its key: it wins over the
        // agent's setting, is taken verbatim, needs no setting, and folds into the same
        // store key in another run, so that run resumes the recorded thread.
        let per_claim = CodexAgentConfig {
            session: Some("@{run:thread}".into()),
            ..Default::default()
        };
        let task = |run: &str, key: &str| WorkerTask {
            run_token: run.into(),
            service_name: Some("site ✓".into()),
            claim: Some("card 42".into()),
            session: Some(key.into()),
            ..WorkerTask::new("reviewer", crate::WORKER_KIND, "go", ".")
        };
        let mine = plan_session(&per_claim, &task("run1", "notes ✓"));
        assert_eq!(mine.as_deref(), Some("site ✓/reviewer/notes ✓"));
        assert_eq!(
            plan_session(&CodexAgentConfig::default(), &task("run2", "notes ✓")),
            mine
        );
        assert_eq!(
            plan_session(&per_claim, &task("run1", "@{run:thread}")).as_deref(),
            Some("site ✓/reviewer/@{run:thread}"),
            "the key is not substituted"
        );
        assert_ne!(plan_session(&per_claim, &task("run1", "other")), mine);
    }

    #[test]
    fn plan_session_is_none_when_absent_or_claimless() {
        // No `session` setting ⇒ no plan (cold, and nothing is ever recorded). An
        // `@{run:thread}` key on a claimless run ⇒ no plan either (the cold-start
        // fallback), never a conversation keyed on an empty claim.
        let task = WorkerTask {
            service_name: Some("s".into()),
            ..WorkerTask::new("bot", crate::WORKER_KIND, "go", ".")
        };
        assert!(plan_session(&CodexAgentConfig::default(), &task).is_none());
        let cfg = CodexAgentConfig {
            session: Some("@{run:thread}".into()),
            ..Default::default()
        };
        assert!(
            plan_session(&cfg, &task).is_none(),
            "a claimless @{{run:thread}} key cold-starts"
        );
    }

    #[test]
    fn is_resume_miss_only_for_no_reply_with_no_conversation() {
        // The structural miss detector: no reply AND no `thread.started` id. A genuine
        // empty reply still reported its conversation, so it is not a miss and must not
        // trigger a respawn; a finished run never is, id or not.
        let miss = Collected {
            outcome: RunOutcome::NoReply,
            thread_id: None,
            stderr: String::new(),
        };
        assert!(is_resume_miss(&miss), "NoReply with no conversation");
        let empty_reply = Collected {
            outcome: RunOutcome::NoReply,
            thread_id: Some("0199a213-81c0-7800-8aa1-bbab2a035a53".into()),
            stderr: String::new(),
        };
        assert!(
            !is_resume_miss(&empty_reply),
            "a genuine empty reply carries its conversation id"
        );
        let finished = Collected {
            outcome: RunOutcome::finished(),
            thread_id: None,
            stderr: String::new(),
        };
        assert!(!is_resume_miss(&finished), "a finished run is never a miss");
    }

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

    #[test]
    fn worker_spawn_composes_then_applies_the_launcher_prefix() {
        // The codex launch flows its task's confinement stack through the same
        // chokepoint the shell path uses; the chokepoint composes it (folding the
        // structural working dir + granted dirs into the grant as read-write, §4.3)
        // and applies the launch plan's launcher prefix to the worker spawn (ADR-0011
        // §7): the launcher's marker appears and the port saw the composed policy. This
        // is also what registers the child's process group, so the engine's deadline
        // can reach it. The worker program is a stub (`true`) so no real CLI is invoked.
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
        let worker = CodexWorker::with_program(
            "true",
            process_groups,
            BTreeMap::new(),
            SessionStore::at(None),
        );

        let granted = dir.path().join("store");
        let task = WorkerTask {
            run_token: "run-w".into(),
            granted_dirs: vec![granted.clone()],
            sandbox: sandboxed_stack(),
            ..WorkerTask::new("planner", crate::WORKER_KIND, "do it", dir.path())
        };
        // Retry past the transient ETXTBSY launch race (see `run_until_launched`):
        // this test execs a freshly-`chmod`'d launcher stub, so a parallel fork can
        // hold its write fd open and make the exec see the file busy.
        let _ = run_until_launched(&worker, &task);

        // The launcher prefix was applied to the codex spawn.
        assert!(
            marker.exists(),
            "the launcher ran ahead of the worker program"
        );
        // ...and the port saw the COMPOSED policy: `network none`, with the structural
        // working dir + granted dir folded into `fs` as read-write (§4.3) — proof
        // `compose` ran before `confine`. A retried launch composes once per attempt,
        // so inspect the LAST recorded policy rather than requiring exactly one.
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
    fn the_spawn_names_the_runs_codex_home_and_a_service_env_overrides_it() {
        // `CODEX_HOME` is what points codex at this run's throwaway home — where the
        // engine staged the agent's skills. The stub records the value it was launched
        // with: it is `<scratch>/codex-home`, materialized before the spawn; and
        // because the spec's envs EXTEND, a service's own `env { CODEX_HOME … }` still
        // wins (the last writer).
        let dir = tempfile::TempDir::new().unwrap();
        let log = dir.path().join("home.log");
        let (_stub_dir, script) = shell_stub(&format!(
            "echo \"$CODEX_HOME\" >> '{}'\nprintf '%s\\n' '{TURN_COMPLETED}'",
            log.display()
        ));
        let worker = worker_at(&script);

        let scratch = dir.path().join("scratch");
        let task = WorkerTask {
            run_token: "run-home".into(),
            scratch_dir: Some(scratch.clone()),
            ..WorkerTask::new("planner", crate::WORKER_KIND, "go", dir.path())
        };
        assert!(matches!(
            run_until_launched(&worker, &task),
            RunOutcome::Finished { .. }
        ));
        let home = scratch.join(crate::SKILL_STAGING_SUBDIR);
        assert_eq!(
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .next_back()
                .unwrap_or_default(),
            home.to_string_lossy(),
            "the child ran under this run's own codex home"
        );
        // The home really was materialized host-side before the spawn (this is what
        // makes `$CODEX_HOME/skills` a live discovery root for the staged skills).
        assert!(home.join("config.toml").is_file(), "home prepared");

        // A service naming CODEX_HOME itself overrides the provider's value.
        let chosen = dir.path().join("service-chosen-home");
        let mut overridden = task.clone();
        overridden.extra_env.insert(
            "CODEX_HOME".to_string(),
            chosen.to_string_lossy().into_owned(),
        );
        assert!(matches!(
            run_until_launched(&worker, &overridden),
            RunOutcome::Finished { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(&log)
                .unwrap()
                .lines()
                .next_back()
                .unwrap_or_default(),
            chosen.to_string_lossy(),
            "a service `env {{ CODEX_HOME … }}` wins over the provider's default"
        );
    }

    #[test]
    fn a_home_that_cannot_be_prepared_is_non_fatal() {
        // Best-effort (ADR-0017 Revision policy): a home whose parent is a FILE cannot
        // be created, and the run proceeds anyway — the agent runs without its staged
        // skills rather than failing the run.
        let dir = tempfile::TempDir::new().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let (_stub_dir, script) = shell_stub(&format!("printf '%s\\n' '{TURN_COMPLETED}'"));
        let worker = worker_at(&script);
        let task = WorkerTask {
            run_token: "run-home-fail".into(),
            scratch_dir: Some(blocker.join("scratch")),
            ..WorkerTask::new("planner", crate::WORKER_KIND, "go", dir.path())
        };
        assert!(matches!(
            run_until_launched(&worker, &task),
            RunOutcome::Finished { .. }
        ));
    }

    #[test]
    fn agent_events_are_decoded_and_streamed_when_capture_present() {
        // With a capture installed, each `--json` stdout event is decoded and streamed,
        // source-tagged, one line per event in order (proving per-line, not
        // buffered-to-exit emission); stderr is streamed raw with the `:err` tag; and
        // the terminal turn still classifies `Finished`. The agent message is the
        // adversarial one — multi-line, wide/unicode, brace-bearing — so the prefix
        // must land on EVERY physical line, and no raw `{"type":` frame may reach the
        // log.
        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{THREAD_STARTED}' '{ITEM_STARTED}' '{ITEM_COMPLETED_PROSE}' '{TURN_COMPLETED}'\necho oops 1>&2"
        ));
        let worker = worker_at(&script);
        let captured = RecordingSink::shared();
        let task = WorkerTask {
            run_token: "run-cap".into(),
            log_capture: Some(afkd_engine::log::CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn afkd_engine::log::LogSink>,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            }),
            ..WorkerTask::new("selfdev_critic", crate::WORKER_KIND, "go", _dir.path())
        };

        let outcome = run_until_launched(&worker, &task);

        let seen = captured.lines();
        let stdout: Vec<String> = seen
            .iter()
            .filter(|(s, _)| *s == LogStream::Stdout)
            .map(|(_, l)| String::from_utf8_lossy(l).into_owned())
            .collect();
        assert_eq!(
            stdout,
            vec![
                // The thread/turn frames are housekeeping and stream nothing.
                "[svc] [selfdev_critic] tool: command_execution(bash -lc ls)\n".to_string(),
                "[svc] [selfdev_critic] デプロイ done\n".to_string(),
                "[svc] [selfdev_critic]   - touched `src/{a,b}.rs`\n".to_string(),
                "[svc] [selfdev_critic]   - 2 tests added\n".to_string(),
            ],
            "each event decoded+tagged, one line per event, in order: {seen:?}"
        );
        // Not one streamed stdout line is a raw frame — the housekeeping envelopes
        // decoded to zero lines and never reached the sink.
        assert!(
            !stdout
                .iter()
                .any(|l| l.contains(r#"] {"type":"#) || l.trim_start().starts_with(r#"{"type":"#)),
            "no raw JSON frame may stream to the log: {stdout:?}"
        );
        // The stderr line WAS streamed raw with the `:err` source tag.
        assert!(
            seen.iter().any(|(s, l)| *s == LogStream::Stderr
                && String::from_utf8_lossy(l).contains("[svc] [selfdev_critic:err] oops")),
            "stderr line streamed with the :err source tag: {seen:?}",
        );
        assert!(matches!(outcome, RunOutcome::Finished { .. }));
    }

    #[test]
    fn decode_split_breaks_on_embedded_carriage_returns() {
        // An embedded `\r` (and a `\r\n`) in a decoded body is a line break — each
        // sub-line is framed independently with the source prefix, so none reaches the
        // stamping sink carrying a raw `\r`. A non-JSON input line decodes verbatim, so
        // `foo\rbar` and `foo\r\nbar` both render to the two lines `foo` / `bar`, with
        // no spurious empty from the CRLF pair.
        for input in [&b"foo\rbar\n"[..], &b"foo\r\nbar\n"[..]] {
            let sink = RecordingSink::new();
            drain_decoding(input, Some((&sink, b"[svc] ")), None);
            assert_eq!(
                sink.texts(),
                vec!["[svc] foo\n".to_string(), "[svc] bar\n".to_string()],
                "input {input:?} should split into two prefixed lines, no spurious empty",
            );
        }
    }

    #[test]
    fn headless_drain_is_byte_identical_and_records_nothing() {
        // With `None` capture and `None` trace, `drain_decoding` returns the input bytes
        // unchanged and streams nothing — the headless path is wholly untouched.
        let input = b"a\r\nb\n";
        let acc = drain_decoding(&input[..], None, None);
        assert_eq!(acc, input);
    }

    #[test]
    fn tool_items_project_trace_nodes_parented_to_the_agent() {
        // Observed in-process end-to-end: the REAL `CodexWorker` drives a stub `codex`
        // emitting a scripted `item.started`/`item.completed` pair, with a recording
        // `TraceSink` on the task's trace handle. The correlator projects the pair into
        // one `Tool` node parented to the AGENT node, labelled by the item type, and
        // closed by id with the reported output's size — the structural correlation the
        // run tree folds (ADR-0068). The agent's own message opens no node.
        use afkd_engine::trace::{
            NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceNode, TraceSink,
        };

        /// A recording sink standing in for the frontend's `JsonlTraceSink`.
        struct Recorder(Mutex<Vec<TraceEvent>>);
        impl TraceSink for Recorder {
            fn emit(&self, ev: TraceEvent) {
                self.0.lock().unwrap_or_else(|p| p.into_inner()).push(ev);
            }
        }

        let (_dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{THREAD_STARTED}' '{ITEM_STARTED}' '{ITEM_COMPLETED_TOOL}' '{ITEM_COMPLETED}' '{TURN_COMPLETED}'"
        ));
        let worker = worker_at(&script);

        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(afkd_system::SystemLogClock::default()),
        );
        // Open the `Agent` node the interpreter's `run_agent` bracket would, drawing its
        // id from the SAME handle so the item node ids continue the one per-service
        // sequence — then hand the node id to the task as the item nodes' parent.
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
            ..WorkerTask::new("planner", crate::WORKER_KIND, "go", _dir.path())
        };

        let outcome = run_until_launched(&worker, &task);
        handle.closed(agent_id, NodeStatus::Ok, 0, None, None, None, None);
        assert!(matches!(outcome, RunOutcome::Finished { .. }));

        let events = rec.0.lock().unwrap_or_else(|p| p.into_inner());
        let tool_nodes: Vec<&TraceNode> = events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Tool => Some(node),
                _ => None,
            })
            .collect();
        assert_eq!(
            tool_nodes.len(),
            1,
            "one tool node opened — the agent message is prose, not work: {events:?}"
        );
        assert_eq!(
            tool_nodes[0].parent,
            Some(agent_id),
            "the tool node parents onto the agent node"
        );
        assert_eq!(tool_nodes[0].label, "command_execution");
        assert_eq!(tool_nodes[0].detail, "bash -lc ls");
        let tool_id = tool_nodes[0].id;

        // Its close is paired BY ID (not by position) and sizes `OUT` from the two-line
        // reported output — exactly once.
        let closes: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                TraceEvent::Closed { id, out, .. } if *id == tool_id => Some(*out),
                _ => None,
            })
            .collect();
        assert_eq!(
            closes,
            vec![Some(OutSize::Lines(2))],
            "the tool node closes once, by id, sized from the reported output: {events:?}",
        );
    }

    #[test]
    fn log_stderr_never_panics_slicing_a_multibyte_boundary() {
        // `log_stderr` writes with `eprintln!` — there is no sink seam, so the emitted
        // text is not observable in-process. What IS a contract is that it never
        // panics: `&snippet[..end]` panics outright if `end` is not a char boundary, so
        // the backstep loop is load-bearing and a 2-byte char straddling MAX is exactly
        // the input that would trip it.
        log_stderr("agent", "");
        log_stderr("agent", "boom");
        log_stderr("agent", &"x".repeat(5000));
        let mut multi = "a".repeat(4095);
        multi.push('é');
        multi.push_str(&"b".repeat(500));
        log_stderr("agent", &multi);
    }
}
