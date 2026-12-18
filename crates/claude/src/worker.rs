//! The real [`Worker`]: launch the `claude` CLI for an agent step through the one spawn
//! chokepoint, stream its `stream-json` events live into the service log, and classify
//! the terminal result envelope. The engine owns the deadline and kills this worker's
//! tracked group on expiry. A live `claude` run is checked by hand, never in CI.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::BufRead;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use afkd_engine::log::LogSink;
use afkd_engine::logclock::{EpochLogClock, LogClock};
use afkd_engine::readiness::{DeclaresHostNeeds, HostRequirement};
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_lang::SchemaForm;
use afkd_system::agent::{self, emit_rendered};
use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::args::{build_args, PromptDelivery};
use crate::settings::ClaudeAgentConfig;

/// The real worker: launches the `claude` CLI for each agent step with its validated
/// per-agent configuration.
#[derive(Debug)]
pub struct ClaudeWorker {
    program: String,
    process_groups: Arc<ChildProcessGroups>,
    /// Validated per-agent configuration by agent name; an agent absent here runs with no
    /// flags.
    configs: BTreeMap<String, ClaudeAgentConfig>,
}

impl ClaudeWorker {
    /// A worker that runs `program` with the given per-agent configs, so a test can point it
    /// at a stub binary.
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

/// The subtype of a run that ran out of retries to fit its `--json-schema`.
const STRUCTURED_RETRIES: &str = "error_max_structured_output_retries";

/// Classifies the terminal `claude` result envelope into a [`RunOutcome`], keyed off
/// `is_error` and `subtype`. The exact turn-limit subtype is matched loosely, over
/// `max_turns`, `max-turns` and `maxturns`, until acceptance pins it. A `typed` agent's
/// reply is the envelope's `structured_output`, as compact JSON; a typed success without one
/// answered in text instead, and is [`RunOutcome::Unfit`] with its `result` as the text. An
/// untyped agent's reply is the `result`. A run that ran out of retries to fit the schema is
/// [`RunOutcome::Unfit`] with no text, whatever `is_error` says. Any other error envelope is
/// [`RunOutcome::NoReply`], with its `result` as the reason, since claude words the error
/// there.
pub fn classify(stdout: &str, typed: bool) -> RunOutcome {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return RunOutcome::no_reply();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return RunOutcome::no_reply();
    };
    let is_error = value.get("is_error").and_then(serde_json::Value::as_bool);
    let subtype = value.get("subtype").and_then(serde_json::Value::as_str);
    // Each field only when the envelope carries it: absence is unknown, never zero.
    // Duration is measured at the narration site, not read here.
    let turns = value
        .get("num_turns")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n as u32);
    let cost = value
        .get("total_cost_usd")
        .and_then(serde_json::Value::as_f64);
    let tokens = total_tokens(value.get("usage"));
    match (is_error, subtype) {
        (_, Some(STRUCTURED_RETRIES)) => RunOutcome::Unfit {
            turns,
            cost,
            tokens,
            session: None,
            text: None,
        },
        (Some(false), Some("success")) => {
            let result = || {
                value
                    .get("result")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let text = match value.get("structured_output") {
                Some(output) if !output.is_null() => output.to_string(),
                _ if typed => {
                    return RunOutcome::Unfit {
                        turns,
                        cost,
                        tokens,
                        session: None,
                        text: Some(result()),
                    }
                }
                _ => result(),
            };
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
        // Any other error subtype, or a missing or garbled envelope: no usable reply.
        _ => RunOutcome::NoReply {
            reason: value
                .get("result")
                .and_then(serde_json::Value::as_str)
                .filter(|_| is_error == Some(true))
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned),
        },
    }
}

/// Downgrades a success, a finish or an answer in text where a typed reply was due, to
/// [`RunOutcome::Abandoned`] when `pending` background tasks were still open at the final
/// result, which claude killed with the run. Any other outcome, a run out of retries to fit
/// its schema included, is already a fault with a more useful reason.
fn abandon_if_pending(outcome: RunOutcome, pending: usize) -> RunOutcome {
    match outcome {
        RunOutcome::Finished { .. } | RunOutcome::Unfit { text: Some(_), .. } if pending > 0 => {
            RunOutcome::Abandoned {
                pending: u32::try_from(pending).unwrap_or(u32::MAX),
            }
        }
        other => other,
    }
}

/// Emits a bounded snippet of a worker's stderr when its run did not finish, a trail
/// without dumping megabytes.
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

/// Sums a success envelope's `usage` block into one total, or `None` when it is absent,
/// never a fabricated `0`. Each of the four counts is best-effort, so a field the CLI adds
/// later never breaks the sum.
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

/// Drains a `stream-json` stdout `reader` to EOF, returning the raw child bytes, which
/// `classify` reads untouched. With `capture`, each line that is not a JSON frame streams
/// through the sink, source-tagged, as it arrives, and a frame writes nothing; with `trace`,
/// a [`StreamState`](crate::stream::StreamState) pairs each `tool_use` with its
/// `tool_result` as trace nodes and emits what the agent said. With neither, it is a plain
/// drain.
fn drain_decoding(
    mut reader: impl BufRead,
    capture: Option<(&dyn LogSink, &[u8])>,
    trace: Option<(&afkd_engine::trace::TraceHandle, Option<u64>)>,
    beat: Option<&crate::pump::TurnBeat>,
) -> Vec<u8> {
    // Ids come from the handle's shared allocator, so tool nodes never collide with the
    // interpreter's.
    let mut state = trace.map(|(handle, parent)| {
        let correlator = crate::stream::StreamState::new(parent, handle.id_source());
        (handle, handle.clock(), correlator)
    });
    // Without a trace, the same classifier over ids of its own, whose events go nowhere, still
    // tells a frame from a line that is not one.
    let mut classifier = crate::stream::StreamState::new(None, Arc::new(AtomicU64::new(1)));
    let plain_clock = EpochLogClock;
    let mut acc = Vec::new();
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        match reader.read_until(b'\n', &mut chunk) {
            Ok(0) | Err(_) => {
                // EOF: a pump still waiting for a turn boundary will never get one; release it.
                if let Some(beat) = beat {
                    beat.closed();
                }
                return acc;
            }
            Ok(_) => {
                // The correlator must run whenever tracing; the classifier only when a sink
                // wants the lines that are not frames. Decoded once for the correlator, the
                // classifier and the result scan alike.
                let line = String::from_utf8_lossy(&chunk);
                let raw = match &mut state {
                    Some((handle, clock, state)) => {
                        let (raw, events) = state.feed(&line, clock.now_local());
                        for ev in events {
                            handle.emit(ev);
                        }
                        raw
                    }
                    None if capture.is_some() => classifier.feed(&line, plain_clock.now_local()).0,
                    None => None,
                };
                if let (Some(raw), Some((sink, prefix))) = (raw, capture) {
                    emit_rendered(sink, prefix, &[raw]);
                }
                // Tick the pump's beat on each `result`: under a streamed prompt that is the
                // boundary at which fresh input can reach the agent, and the pipe may close.
                // Scanned live, since the accumulated bytes are whole only once the run is over.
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

impl DeclaresHostNeeds for ClaudeWorker {
    /// The worker program must resolve on `PATH` and run, probed with a benign `--version`:
    /// a present but unrunnable binary is the case worth catching. Named here, since the core
    /// never spells `claude`.
    fn host_requirements(&self) -> Vec<HostRequirement> {
        vec![HostRequirement::Executable {
            program: self.program.clone(),
            probe_args: vec!["--version".to_owned()],
        }]
    }
}

impl ClaudeWorker {
    /// The configuration `task` runs with: its made agent's, validated now, when a local's
    /// call made it as its code ran (reference §7.1), else the one validated for its agent
    /// at construction, or none.
    fn config_for(&self, task: &WorkerTask) -> Result<Cow<'_, ClaudeAgentConfig>, WorkerError> {
        if let Some(made) = &task.made {
            return crate::settings::validate(made)
                .map(Cow::Owned)
                .map_err(|err| {
                    let name = &made.name;
                    WorkerError::Prepare(format!("agent '{name}': {}: {}", err.key, err.problem))
                });
        }
        Ok(self
            .configs
            .get(&task.agent_name)
            .map_or_else(|| Cow::Owned(ClaudeAgentConfig::default()), Cow::Borrowed))
    }
}

impl ClaudeWorker {
    /// The MCP servers `task`'s agent is launched with: `None` for an agent with no `allow`,
    /// which keeps every server claude finds, else the ones its `allow` names, taken from the
    /// configurations claude would otherwise have read (reference §7.2). Those are read, from
    /// the `.claude.json` the child's claude reads and the work dir's `.mcp.json`, only when
    /// `allow` has an `mcp__` item.
    ///
    /// # Errors
    ///
    /// [`WorkerError::Prepare`] when an `mcp__` item names a server no configuration sets up,
    /// or a configuration file is malformed.
    fn mcp_servers_for(
        &self,
        cfg: &ClaudeAgentConfig,
        task: &WorkerTask,
    ) -> Result<Option<BTreeMap<String, serde_json::Value>>, WorkerError> {
        let Some(allow) = &cfg.allow else {
            return Ok(None);
        };
        let names_mcp = allow
            .iter()
            .any(|item| afkd_lang::schema::item_tool(item).starts_with("mcp__"));
        if !names_mcp {
            return Ok(Some(BTreeMap::new()));
        }
        let name = task
            .made
            .as_ref()
            .map_or(&task.agent_name, |made| &made.name);
        let spec = self.spawn_spec(task, Vec::new(), PromptDelivery::Positional);
        let passed = spec.passed_env(&task.sandbox).map_err(|err| {
            WorkerError::Prepare(format!(
                "agent '{name}': cannot tell where claude reads its MCP configuration: {err}"
            ))
        })?;
        let claude_json = crate::projects::claude_json_from(
            |var| spec.child_var(passed.as_deref(), var, |var: &str| std::env::var_os(var)),
            afkd_system::host::passwd_home().as_deref(),
        );
        // claude keys its local scope by the directory it runs in, symlinks resolved.
        let work_dir =
            std::fs::canonicalize(&task.working_dir).unwrap_or_else(|_| task.working_dir.clone());
        let mut configured =
            crate::mcp_scope::configured_servers(&work_dir, claude_json.as_deref()).map_err(
                |problem| {
                    WorkerError::Prepare(format!("agent '{name}': MCP configuration {problem}"))
                },
            )?;
        // afkd sets up the server of its `tools=` procs itself, under a name of its own, so an
        // item naming it is known; `build_args` writes the server, never a selected one.
        if task.tools.is_some() {
            configured.insert(afkd_engine::mcp::SERVER.to_owned(), serde_json::Value::Null);
        }
        let mut selected = crate::mcp_scope::select(allow, &configured)
            .map_err(|err| WorkerError::Prepare(format!("agent '{name}': {err}")))?;
        selected.remove(afkd_engine::mcp::SERVER);
        Ok(Some(selected))
    }
}

impl Worker for ClaudeWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        let cfg = self.config_for(task)?;
        let cfg = cfg.as_ref();
        let servers = self.mcp_servers_for(cfg, task)?;

        // A `--plugin-dir` plugin loads nothing without its manifest, so write it into the
        // staged skills dir before the spawn, in afkd's own scratch. Best-effort: the agent
        // still runs without the skills. Crash-safe, since both staging phases write the same
        // per-run scratch and a torn one is never reused.
        if let Some(plugin_dir) = &task.skill_staging_dir {
            if let Err(err) = crate::plugin::write_manifest(plugin_dir) {
                eprintln!(
                    "afkd: could not write the skills plugin manifest for agent '{}' at {}: {err} (skills skipped)",
                    task.agent_name,
                    plugin_dir.display(),
                );
            }
        }
        // The session the task was sent on, else the `session` setting resolved against the
        // claim; `None` is a cold start. The resume-or-create decision is made here.
        let session = plan_session(cfg, task);
        // An attached inbox means a producer may speak mid-run, the only reason to pay for a
        // launch that stays open.
        let delivery = if task.inbox.is_attached() {
            PromptDelivery::Streamed
        } else {
            PromptDelivery::Positional
        };
        // A typed agent's reply schema, in the form `--json-schema` takes.
        let schema = task
            .reply
            .as_ref()
            .map(|shape| shape.schema(SchemaForm::Open).to_string());
        let mk_args = |session: Option<&crate::args::SessionArgs>| {
            build_args(
                cfg,
                &task.prompt,
                // The agent-reachable set, not the bind set: it carries the scratch dir, since
                // `--add-dir` must hold on an unconfined run too.
                &task.add_dir_paths(),
                task.skill_staging_dir.as_deref(),
                session,
                schema.as_deref(),
                task.tools.as_ref(),
                servers.as_ref(),
                delivery,
            )
        };

        // A session run first moves its conversation into the folder claude reads for this
        // working directory, should an earlier run have left it under another, then tries
        // `--resume`, and on a miss respawns once under the same id in create mode. The miss
        // fails before any API call, so it costs no tokens.
        let collected = match &session {
            None => self.spawn_and_collect(task, mk_args(None), delivery, Vec::new()),
            Some(resume) => {
                self.relocate_conversation(task, &resume.id);
                let first =
                    self.spawn_and_collect(task, mk_args(Some(resume)), delivery, Vec::new());
                if is_resume_miss(&first) {
                    let create = crate::args::SessionArgs {
                        mode: crate::args::SessionMode::Create,
                        id: resume.id.clone(),
                        name: resume.name.clone(),
                    };
                    // The missed spawn's pump drained messages into a child that never
                    // answered; the inbox cannot take them back, so the retry gets them.
                    self.spawn_and_collect(task, mk_args(Some(&create)), delivery, first.taken)
                } else {
                    first
                }
            }
        };

        // Stderr is the only clue to a non-finish. Log a snippet only headless: a sink
        // already streams it, and an `eprintln!` would corrupt the alternate screen. Logged
        // here, so a resume miss on the way is never reported as a failure.
        if !matches!(collected.outcome, RunOutcome::Finished { .. }) && task.log_capture.is_none() {
            log_stderr(&task.agent_name, &collected.stderr);
        }
        let mut outcome = collected.outcome;
        if let (
            Some(plan),
            RunOutcome::Finished {
                session: ran_in, ..
            }
            | RunOutcome::Unfit {
                session: ran_in, ..
            },
        ) = (session, &mut outcome)
        {
            *ran_in = Some(plan.id);
        }
        Ok(outcome)
    }
}

/// The outcome of one spawn plus its raw stderr: a resume miss and a genuine empty reply
/// both classify `NoReply`, and only the stderr marker tells them apart.
struct Collected {
    outcome: RunOutcome,
    stderr: String,
    /// The inbox messages this spawn's pump took, oldest first, which a resume miss hands
    /// to its create-mode retry. Empty for a positional launch or a spawn that failed.
    taken: Vec<String>,
}

/// The error `--resume` prints when no conversation exists at the id (claude 2.1.168).
/// Should the CLI reword it, every run just cold-starts: it never breaks a run.
const RESUME_MISS: &str = "No conversation found with session ID";

/// Turns claude's background tasks off on every spawn (claude 2.1.280): a headless run
/// cannot be woken after its final result, so anything it backgrounds would die with it
/// and the run would read as finished with its work undone.
const DISABLE_BACKGROUND_TASKS_ENV: (&str, &str) = ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1");

/// claude's ceiling on one foreground Bash call, raised from 10 min to the engine's
/// default one-hour deadline, since with backgrounding off a longer gate would be killed.
const BASH_MAX_TIMEOUT_ENV: (&str, &str) = ("BASH_MAX_TIMEOUT_MS", "3600000");

/// Whether a collected outcome is a resume miss: no reply and the not-found marker. A
/// bare `NoReply` must not trigger a respawn.
fn is_resume_miss(c: &Collected) -> bool {
    matches!(c.outcome, RunOutcome::NoReply { .. }) && c.stderr.contains(RESUME_MISS)
}

/// Builds this run's session plan: the session value's key, else the agent's `session`
/// setting resolved against the claim, folded with the service and agent into a
/// deterministic id to resume first. `None` is a cold start.
fn plan_session(cfg: &ClaudeAgentConfig, task: &WorkerTask) -> Option<crate::args::SessionArgs> {
    let key = task.session_key(cfg.session.as_deref())?;
    let id = crate::session::session_id(task.service_name.as_deref(), &task.agent_name, &key);
    Some(crate::args::SessionArgs {
        mode: crate::args::SessionMode::Resume,
        id,
        name: key,
    })
}

impl ClaudeWorker {
    /// The spec `task` launches `args` from. The chokepoint builds and confines the
    /// `Command` from it, so a launcher prefix can never strand the piped stdio.
    fn spawn_spec(
        &self,
        task: &WorkerTask,
        args: Vec<String>,
        delivery: PromptDelivery,
    ) -> SpawnSpec {
        SpawnSpec::new(&self.program)
            .args(args)
            .current_dir(&task.working_dir)
            // Structural dirs a confining backend binds read-write; not `add_dir_paths()`,
            // since the scratch dir is bound only when the policy names it.
            .granted_dirs(task.granted_dirs.clone())
            // Read-only carve-outs, so a confined agent cannot plant a sandbox-escape hook.
            .read_only_carveouts(task.read_only_carveouts.clone())
            // What the agent's tool server runs, which a confined agent must reach.
            .read_only_paths(task.read_only_paths.clone())
            // Before the task's own `env`, which therefore still wins.
            .envs([DISABLE_BACKGROUND_TASKS_ENV, BASH_MAX_TIMEOUT_ENV])
            .envs(task.extra_env.clone())
            // The run context a deferred `@{run:scratch_dir}` path late-binds against.
            .sandbox_context(task.sandbox_context.clone())
            // A streamed prompt needs a stdin pipe afkd writes; otherwise null stdin.
            .stdio(match delivery {
                PromptDelivery::Positional => SpawnStdio::PipedCapture,
                PromptDelivery::Streamed => SpawnStdio::PipedDuplex,
            })
    }

    /// Moves conversation `id` into the folder claude reads for `task`'s working directory
    /// when an earlier run left it under another, here in the daemon before the spawn, so
    /// outside any jail. The projects root is the one the child's claude reads, from the
    /// environment it gets. Best-effort: a root or a folder afkd cannot work out moves
    /// nothing, and the resume falls back to a cold start as before.
    fn relocate_conversation(&self, task: &WorkerTask, id: &str) {
        let spec = self.spawn_spec(task, Vec::new(), PromptDelivery::Positional);
        // A stack that does not compose fails the spawn closed anyway.
        let Ok(passed) = spec.passed_env(&task.sandbox) else {
            return;
        };
        let Some(projects) = crate::projects::projects_dir_from(
            |name| spec.child_var(passed.as_deref(), name, |name: &str| std::env::var_os(name)),
            afkd_system::host::passwd_home().as_deref(),
        ) else {
            return;
        };
        let Some(target) = std::fs::canonicalize(&task.working_dir)
            .ok()
            .and_then(|dir| crate::projects::project_dir_name(&dir))
        else {
            return;
        };
        if let Err(err) = crate::projects::relocate(&projects, &target, id) {
            eprintln!(
                "afkd: could not move the conversation of agent '{}' into {}: {err} (it starts cold)",
                task.agent_name,
                projects.join(&target).display(),
            );
        }
    }

    /// Spawns `args`, drains, reaps and classifies, self-contained so the session dispatch can
    /// call it twice. It does not log stderr; the caller logs the final outcome only. A
    /// streamed launch writes `carried` right after the prompt, ahead of the inbox's
    /// messages; `Collected::taken` returns them with what the pump drained.
    fn spawn_and_collect(
        &self,
        task: &WorkerTask,
        args: Vec<String>,
        delivery: PromptDelivery,
        carried: Vec<String>,
    ) -> Collected {
        let spec = self.spawn_spec(task, args, delivery);

        // The pump owns the child's stdin: it writes the prompt, relays the inbox, and
        // closes the pipe, which makes the child exit. The messages it took come back over
        // `taken_tx`, for a resume miss to hand on; the producer already narrates each
        // delivery, so they are not logged.
        let (taken_tx, taken_rx) = std::sync::mpsc::channel();
        let (pump, drain_beat) = match delivery {
            PromptDelivery::Positional => (None, None),
            PromptDelivery::Streamed => {
                let beat = Arc::new(crate::pump::TurnBeat::default());
                let (pump_beat, inbox, prompt) =
                    (Arc::clone(&beat), task.inbox.clone(), task.prompt.clone());
                let pump: Box<dyn FnOnce(std::process::ChildStdin) + Send> =
                    Box::new(move |stdin| {
                        let taken = crate::pump::pump(stdin, &pump_beat, &inbox, &prompt, carried);
                        // The receiver outlives the launch; a send fails only if it is gone.
                        let _unused = taken_tx.send(taken);
                    });
                // Without a pump listening, the beat scan is pure cost.
                (Some(pump), Some(beat))
            }
        };
        // Stdout is decoded live into the log and, with a trace handle, projected into tool
        // nodes under this agent's node; stderr is not stream-json, so it streams verbatim.
        let (trace, trace_parent) = (task.trace.clone(), task.trace_parent);
        let drained = agent::launch(
            &self.process_groups,
            task,
            &spec,
            pump,
            move |out, capture| {
                drain_decoding(
                    out,
                    capture,
                    trace.as_ref().map(|handle| (handle, trace_parent)),
                    drain_beat.as_deref(),
                )
            },
        );
        let Some(drained) = drained else {
            return Collected {
                outcome: RunOutcome::no_reply(),
                stderr: String::new(),
                taken: Vec::new(),
            };
        };
        // Under `stream-json` stdout is JSONL: feed only the terminal `result` line to
        // `classify`.
        let stdout = String::from_utf8_lossy(&drained.stdout);
        let outcome = abandon_if_pending(
            classify(
                crate::stream::result_envelope(&stdout).unwrap_or(""),
                task.reply.is_some(),
            ),
            crate::stream::pending_background_tasks(&stdout),
        );
        // The caller decides on a resume miss and on the headless diagnostic.
        Collected {
            outcome,
            stderr: drained.stderr,
            // `launch` joined the feeder, so a pump that ran has already sent; a positional
            // launch has none.
            taken: taken_rx.try_recv().unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::log::LogStream;
    use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, Confiner, FsMode, ResolvedPolicy};
    use std::sync::Mutex;
    use std::sync::PoisonError;

    /// Agent `pick::writer`, as a local's call made it when its code ran with `entries`.
    fn made(entries: Vec<SettingsEntry>) -> Arc<afkd_lang::Agent> {
        Arc::new(afkd_lang::Agent {
            worker_kind: crate::WORKER_KIND.into(),
            settings: SettingsTree::from_entries(entries),
            ..afkd_engine::testutil::agent("pick::writer")
        })
    }

    fn model(value: &str) -> SettingsEntry {
        SettingsEntry {
            key: "model".into(),
            line: 4,
            value: Some(SettingsValue::Scalar(value.into())),
            block: None,
        }
    }

    #[test]
    fn a_made_agents_settings_win_over_the_ones_built_for_its_name() {
        let opus = ClaudeAgentConfig {
            model: Some("opus".into()),
            ..ClaudeAgentConfig::default()
        };
        let configs = BTreeMap::from([("pick::writer".to_owned(), opus.clone())]);
        let worker = ClaudeWorker::with_program("true", ChildProcessGroups::new(), configs);
        let task = WorkerTask::new("pick::writer", crate::WORKER_KIND, "go", "/work");
        // A declared agent reads the map; one it has not, no flags.
        assert_eq!(*worker.config_for(&task).expect("a config"), opus);
        let unknown = WorkerTask::new("ghost", crate::WORKER_KIND, "go", "/work");
        assert_eq!(
            *worker.config_for(&unknown).expect("a config"),
            ClaudeAgentConfig::default()
        );
        // A made agent's model wins over the map's entry for the same name.
        let made_task = WorkerTask {
            made: Some(made(vec![model("claude-sonnet-5 — 日本 ✓")])),
            ..task.clone()
        };
        let cfg = worker.config_for(&made_task).expect("a config");
        assert_eq!(cfg.model.as_deref(), Some("claude-sonnet-5 — 日本 ✓"));
        // A made agent its provider refuses is the task's fault, naming the agent.
        let effort = SettingsEntry {
            key: "effort".into(),
            ..model("loud")
        };
        let bad = WorkerTask {
            made: Some(made(vec![effort])),
            ..task
        };
        let Err(WorkerError::Prepare(message)) = worker.config_for(&bad) else {
            panic!("a made agent with a bad effort is refused");
        };
        assert!(
            message.starts_with("agent 'pick::writer': effort: "),
            "{message}"
        );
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
                .unwrap_or_else(PoisonError::into_inner)
                .push(policy.clone());
            Ok(LaunchPlan {
                launcher: vec![self.launcher.to_string_lossy().into_owned()],
                env: Vec::new(),
            })
        }
    }

    /// A single-element stack setting `network []` — composes to a real policy.
    fn sandboxed_stack() -> SandboxStack {
        SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "network".into(),
                line: 1,
                value: Some(SettingsValue::List(Vec::new())),
                block: None,
            },
        ]))])
    }

    #[test]
    fn build_worker_declares_the_claude_executable() {
        // `build_worker` (the production entry point) names the `claude` program, with
        // a benign `--version` probe — what makes `afk doctor` report a missing CLI as
        // a host need (ADR-0014 §3/§7).
        let worker = crate::build_worker(&[], ChildProcessGroups::new()).unwrap();
        assert_eq!(
            worker.host_requirements(),
            vec![HostRequirement::Executable {
                program: "claude".into(),
                probe_args: vec!["--version".into()],
            }]
        );
    }

    #[test]
    fn the_skills_plugin_manifest_is_written_best_effort() {
        // ADR-0017 Revision §2: a `--plugin-dir` plugin only loads with a manifest, so
        // the worker writes one HOST-SIDE into the staged dir before the spawn; it is
        // valid JSON naming the plugin. Best-effort (Revision policy): where it cannot
        // be written (the plugin dir's parent is a FILE) the run is not faulted. A
        // `true` stub stands in for the CLI: it exits 0 with no JSON, so `NoReply`.
        let dir = tempfile::TempDir::new().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let worker = ClaudeWorker::with_program("true", ChildProcessGroups::new(), BTreeMap::new());
        let run = |plugin: &std::path::Path| {
            let task = WorkerTask {
                run_token: "run-skill".into(),
                skill_staging_dir: Some(plugin.to_path_buf()),
                ..WorkerTask::new("planner", "claude", "do it", dir.path())
            };
            worker.run(&task).expect("run does not error")
        };

        let plugin = dir.path().join("claude-plugin");
        let _ = run(&plugin);
        let body = std::fs::read_to_string(crate::plugin::manifest_path(&plugin))
            .expect("manifest written before the spawn");
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON on disk");
        assert_eq!(value["name"], crate::plugin::PLUGIN_NAME);

        let under_file = blocker.join("claude-plugin");
        assert_eq!(run(&under_file), RunOutcome::no_reply());
        assert!(!crate::plugin::manifest_path(&under_file).exists());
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

    /// The `result` envelope claude 2.1.312 prints when it cannot authenticate: an error
    /// whose subtype still reads `success`.
    const AUTH_FAILURE_ENVELOPE: &str = r#"{"type":"result","subtype":"success","is_error":true,"duration_ms":312,"duration_api_ms":0,"num_turns":0,"result":"Failed to authenticate. API Error: 401 OAuth access token is invalid.","stop_reason":"stop_sequence","session_id":"5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2","total_cost_usd":0,"usage":{"input_tokens":0,"output_tokens":0},"terminal_reason":"api_error","api_error_status":401}"#;

    #[test]
    fn classify_reads_the_result_envelope() {
        let no_reply = |reason: &str| RunOutcome::NoReply {
            reason: Some(reason.into()),
        };
        let finished = |turns, cost, tokens, text: &str| RunOutcome::Finished {
            turns: Some(turns),
            cost,
            tokens,
            text: text.into(),
            // The session is the worker's, which planned it, not the envelope's.
            session: None,
            fields: BTreeMap::new(),
        };
        let cases = [
            // `num_turns` rides the agent's end line; no `total_cost_usd`/`usage`, so both
            // are `None`.
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":3,"terminal_reason":"completed"}"#,
                finished(3, None, None, "done"),
            ),
            // The `result` string is the text a call's `Ok` holds, kept as written.
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"yes\n\nThe diff only renames `ünï` — safe to ship ✓\n\"quoted\"","num_turns":7}"#,
                finished(
                    7,
                    None,
                    None,
                    "yes\n\nThe diff only renames `ünï` — safe to ship ✓\n\"quoted\"",
                ),
            ),
            (
                r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1}"#,
                finished(1, None, None, ""),
            ),
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":2,"total_cost_usd":0.0123}"#,
                finished(2, Some(0.0123), None, "done"),
            ),
            // The four `usage` counts fold into one total: 3420 + 17 + 2479 + 14162.
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1,"total_cost_usd":0.05,"usage":{"input_tokens":3420,"output_tokens":17,"cache_creation_input_tokens":2479,"cache_read_input_tokens":14162}}"#,
                finished(1, Some(0.05), Some(20_078), "done"),
            ),
            (
                r#"{"type":"result","subtype":"error_max_turns","is_error":true}"#,
                RunOutcome::Unfinished,
            ),
            (
                r#"{"subtype":"error_during_execution","is_error":true}"#,
                RunOutcome::no_reply(),
            ),
            (
                r#"{"permission_denials":["x"],"is_error":true,"subtype":"error"}"#,
                RunOutcome::no_reply(),
            ),
            ("not json", RunOutcome::no_reply()),
            ("   ", RunOutcome::no_reply()),
            // An error claude explains carries its `result` as the reason, whatever the
            // subtype: claude 2.1.312 on a bad token.
            (
                AUTH_FAILURE_ENVELOPE,
                no_reply("Failed to authenticate. API Error: 401 OAuth access token is invalid."),
            ),
            // Trimmed at its ends only: inner lines and unicode stay as claude wrote them.
            (
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"\n  API Error: 529 Overloaded — réessayez ✓\nrequest_id: req_01 日本  \n"}"#,
                no_reply("API Error: 529 Overloaded — réessayez ✓\nrequest_id: req_01 日本"),
            ),
            (
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"  "}"#,
                RunOutcome::no_reply(),
            ),
            (
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":401}"#,
                RunOutcome::no_reply(),
            ),
            // A reason is read only off an error: an odd subtype that is not one has none.
            (
                r#"{"type":"result","subtype":"pending","is_error":false,"result":"half done"}"#,
                RunOutcome::no_reply(),
            ),
            // An untyped agent's reply is the `result`, whatever `structured_output` holds.
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"plain","structured_output":null,"num_turns":1}"#,
                finished(1, None, None, "plain"),
            ),
        ];
        for (envelope, expected) in cases {
            assert_eq!(classify(envelope, false), expected, "{envelope}");
        }
    }

    #[test]
    fn classify_reads_a_typed_envelope() {
        let unfit = |turns, cost, tokens, text: Option<&str>| RunOutcome::Unfit {
            turns,
            cost,
            tokens,
            session: None,
            text: text.map(str::to_owned),
        };
        let prose = "I can't call StructuredOutput with the sentence because it only accepts \
                     an integer — « le ciel est bleu » ✓\nAsk me for a count instead.";
        let cases = [
            // A typed reply is the `structured_output`, compact, over the `result` text
            // claude writes beside it; unicode is kept as written.
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Found two.","structured_output":{"value": [ {"path":"src/日本.rs","reason":"bad \"quote\""} ]},"num_turns":4}"#.to_owned(),
                RunOutcome::Finished {
                    turns: Some(4),
                    cost: None,
                    tokens: None,
                    text: r#"{"value":[{"path":"src/日本.rs","reason":"bad \"quote\""}]}"#
                        .into(),
                    session: None,
                    fields: BTreeMap::new(),
                },
            ),
            // A success without `structured_output` answered in text instead: its
            // `result`, verbatim, with the usage the run spent.
            (
                format!(
                    r#"{{"type":"result","subtype":"success","is_error":false,"result":{},"structured_output":null,"num_turns":2,"total_cost_usd":0.0031,"usage":{{"input_tokens":1200,"output_tokens":45}}}}"#,
                    serde_json::Value::from(prose)
                ),
                unfit(Some(2), Some(0.0031), Some(1245), Some(prose)),
            ),
            (
                r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"value\": []}","num_turns":1}"#.to_owned(),
                unfit(Some(1), None, None, Some(r#"{"value": []}"#)),
            ),
            (
                r#"{"type":"result","subtype":"success","is_error":false,"num_turns":1}"#.to_owned(),
                unfit(Some(1), None, None, Some("")),
            ),
            // Out of retries to fit the schema: no reply, and the usage the run spent,
            // however `is_error` reads.
            (
                r#"{"type":"result","subtype":"error_max_structured_output_retries","is_error":true,"num_turns":9,"total_cost_usd":0.21,"usage":{"input_tokens":100,"output_tokens":20}}"#.to_owned(),
                unfit(Some(9), Some(0.21), Some(120), None),
            ),
            (
                r#"{"type":"result","subtype":"error_max_structured_output_retries","is_error":false}"#.to_owned(),
                unfit(None, None, None, None),
            ),
        ];
        for (envelope, expected) in cases {
            assert_eq!(classify(&envelope, true), expected, "{envelope}");
        }
    }

    /// Writes `body` to a temp `#!/bin/sh` stub, marks it `0o755`, and returns it with
    /// its owning `TempDir` (kept alive so the script survives the call).
    fn shell_stub(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let script = dir.path().join("stub.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, script)
    }

    /// Runs `worker` on `task`, retrying past a transient `ETXTBSY` launch failure
    /// (which the worker reports as `NoReply` after logging "could not launch"). That
    /// race is a TEST artifact only: when one harness thread forks while another is
    /// still holding a write fd to a freshly-written stub script, the exec sees the
    /// file busy. The real `claude` is a stable installed binary, so production never
    /// hits this — but a freshly-`chmod`'d stub under parallel tests can, so we retry.
    fn run_until_launched(worker: &ClaudeWorker, task: &WorkerTask) -> RunOutcome {
        for _ in 0..50 {
            let outcome = worker.run(task).expect("run does not error");
            if outcome != RunOutcome::no_reply() {
                return outcome;
            }
        }
        worker.run(task).expect("run does not error")
    }

    /// The terminal `result` envelope a stub prints on stdout — the SAME literal the
    /// first row of `classify_reads_the_result_envelope` reads as `Finished`. Under
    /// `stream-json` it is one line of the JSONL stdout; `result_envelope` locates it
    /// and feeds it to `classify`.
    const SUCCESS_ENVELOPE: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":3,"terminal_reason":"completed"}"#;

    /// The `stream-json` stdout a streaming stub prints: a `system/init`, an assistant
    /// text turn, an assistant `tool_use`, then the terminal `result` envelope — one
    /// JSON object per line, as the live CLI emits them. The `init` and `result` frames
    /// are noise: they decode to zero lines and stream nothing (ADR-0035 amendment).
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
        let (dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{BG_CHANGED_ON}' '{BG_STARTED}' '{SUCCESS_ENVELOPE}' '{BG_CHANGED_OFF}' '{BG_KILLED}' '{BG_STOPPED}'"
        ));
        let task = WorkerTask::new("builder", "claude", "go", dir.path());
        assert_eq!(
            run_until_launched(&stub_worker(&script), &task),
            RunOutcome::Abandoned { pending: 1 }
        );
    }

    #[test]
    fn only_a_success_is_abandoned() {
        // A fault already carries the more useful reason; pending work does not
        // overwrite it, and a success with nothing pending stays as it was. An answer in
        // text where a typed reply was due is a success the kill cut off.
        let unfit = |text: Option<&str>| RunOutcome::Unfit {
            turns: Some(3),
            cost: None,
            tokens: None,
            session: None,
            text: text.map(str::to_owned),
        };
        let cases = [
            (RunOutcome::Unfinished, 2, RunOutcome::Unfinished),
            (RunOutcome::finished(), 0, RunOutcome::finished()),
            (
                RunOutcome::finished(),
                1,
                RunOutcome::Abandoned { pending: 1 },
            ),
            (
                unfit(Some("prose")),
                1,
                RunOutcome::Abandoned { pending: 1 },
            ),
            (unfit(Some("prose")), 0, unfit(Some("prose"))),
            (unfit(None), 1, unfit(None)),
        ];
        for (outcome, pending, expected) in cases {
            assert_eq!(abandon_if_pending(outcome, pending), expected);
        }
    }

    #[test]
    fn the_spawn_disables_background_tasks_and_a_service_env_overrides_it() {
        // Every claude spawn runs with background tasks off and the Bash ceiling at one
        // hour; because the spec's envs EXTEND, a service's own `env { … }` naming
        // either variable still wins (the last writer).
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
                .to_owned()
        };

        let task = WorkerTask::new("builder", "claude", "go", dir.path());
        assert!(matches!(
            run_until_launched(&worker, &task),
            RunOutcome::Finished { .. }
        ));
        assert_eq!(last_line(), "1 3600000", "the provider defaults");

        let mut switch_on = task.clone();
        switch_on.extra_env.insert(
            "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".to_owned(),
            "0".to_owned(),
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
    }

    /// A recording sink standing in for the frontend's `JsonlTraceSink`.
    struct Recorder(Mutex<Vec<afkd_engine::trace::TraceEvent>>);
    impl afkd_engine::trace::TraceSink for Recorder {
        fn emit(&self, ev: afkd_engine::trace::TraceEvent) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(ev);
        }
    }

    #[test]
    fn agent_stdout_frames_write_nothing_and_a_non_json_line_passes_through_verbatim() {
        // With a capture installed, a `stream-json` frame (text, a tool call, its result, the
        // init and result envelopes) writes nothing to it: what the agent said and did is the
        // trace's, and the events still reach it. A line the CLI wrote that is not JSON is
        // streamed as it came, source-tagged, in order (per line, not buffered to exit);
        // stderr is streamed raw with the `:err` tag; and the result envelope still
        // classifies `Finished`.
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceHandle};

        let (dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{STREAM_INIT}' '{STREAM_TEXT}' '{STREAM_TOOL}' '{STREAM_TOOL_RESULT}' 'warning: ✗ 日本 retrying' '{SUCCESS_ENVELOPE}'\necho oops 1>&2"
        ));
        let worker = ClaudeWorker::with_program(
            script.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        let captured = RecordingSink::shared();
        let rec = Arc::new(Recorder(Mutex::new(Vec::new())));
        let handle = TraceHandle::new(
            Arc::clone(&rec) as Arc<dyn afkd_engine::trace::TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let task = WorkerTask {
            run_token: "run-cap".into(),
            log_capture: Some(afkd_engine::log::CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn LogSink>,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            }),
            trace: Some(handle),
            trace_parent: Some(7),
            ..WorkerTask::new("selfdev_critic", "claude", "go", dir.path())
        };

        let outcome = run_until_launched(&worker, &task);

        let seen = captured.lines();
        // (a) the one stdout line is the non-JSON one, source-tagged with the agent name: not
        // a frame writes a line, so no raw `{"type":` envelope and no decoded text, tool call
        // or `tool result:` reaches the log.
        let stdout: Vec<String> = seen
            .iter()
            .filter(|(s, _)| *s == LogStream::Stdout)
            .map(|(_, l)| String::from_utf8_lossy(l).into_owned())
            .collect();
        assert_eq!(
            stdout,
            vec!["[svc] [selfdev_critic] warning: ✗ 日本 retrying\n".to_owned()],
            "only the line that is not a frame is written: {seen:?}"
        );
        // (a′) What the frames said and did reached the trace instead: the text as `Said`
        // under the agent's node, the tool call as a node under it.
        let events = rec.0.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert!(
            events.contains(&TraceEvent::Said {
                parent: Some(7),
                text: "thinking".to_owned(),
            }),
            "{events:?}"
        );
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                TraceEvent::Opened { node, .. }
                    if node.kind == NodeKind::Tool && node.label == "Bash"
                        && node.detail == "cargo check" && node.parent == Some(7)
            )),
            "{events:?}"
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
    fn a_non_json_line_breaks_on_embedded_carriage_returns() {
        // An embedded `\r` (and a `\r\n`) in a line is a line break — each sub-line is
        // framed independently with the source prefix, so none reaches the stamping sink
        // carrying a raw `\r`. A non-JSON input line passes verbatim, so `foo\rbar` and
        // `foo\r\nbar` both come out as the two lines `foo` / `bar`, with no spurious empty
        // from the CRLF pair.
        for input in [&b"foo\rbar\n"[..], &b"foo\r\nbar\n"[..]] {
            let sink = RecordingSink::new();
            drain_decoding(input, Some((&sink, b"[svc] ")), None, None);
            let lines = sink.texts();
            assert_eq!(
                lines,
                vec!["[svc] foo\n".to_owned(), "[svc] bar\n".to_owned()],
                "input {input:?} should split into two prefixed lines, no spurious empty",
            );
        }
    }

    #[test]
    fn tool_calls_project_trace_nodes_parented_to_the_agent() {
        // Observed in-process end-to-end: the REAL `ClaudeWorker` drives a
        // PATH-stub `claude` (the hermetic e2e pattern) emitting a scripted
        // `tool_use`/`tool_result` pair, with a recording `TraceSink` on the task's
        // trace handle. The correlator projects the pair into one `Tool` node
        // parented to the AGENT node, labelled by the tool, and closed by id with the
        // result body's size — the structural correlation the name promises.
        use afkd_engine::trace::{
            NodeKind, NodeStatus, TraceEvent, TraceHandle, TraceNode, TraceSink,
        };

        let (dir, script) = shell_stub(&format!(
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
        let agent_id = handle.opened(None, NodeKind::Agent, "planner".into(), String::new());
        let task = WorkerTask {
            run_token: "run-trace".into(),
            trace: Some(handle.clone()),
            trace_parent: Some(agent_id),
            ..WorkerTask::new("planner", "claude", "go", dir.path())
        };

        let outcome = run_until_launched(&worker, &task);
        handle.closed(agent_id, NodeStatus::Ok, 0, None, None, None, None);
        assert!(matches!(outcome, RunOutcome::Finished { .. }));

        let events = rec.0.lock().unwrap_or_else(PoisonError::into_inner);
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
        // so any ordering between them is a timing bet (one would hold only because the
        // stub sleeps), and the correlation this test is named for is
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
            outcome: RunOutcome::no_reply(),
            stderr: format!("{RESUME_MISS}: 1234-abcd\n"),
            taken: Vec::new(),
        };
        assert!(is_resume_miss(&miss), "NoReply + marker is a miss");
        let empty_reply = Collected {
            outcome: RunOutcome::no_reply(),
            stderr: "some unrelated diagnostic".into(),
            taken: Vec::new(),
        };
        assert!(!is_resume_miss(&empty_reply), "bare NoReply is not a miss");
        let finished_with_marker = Collected {
            outcome: RunOutcome::finished(),
            stderr: RESUME_MISS.into(),
            taken: Vec::new(),
        };
        assert!(
            !is_resume_miss(&finished_with_marker),
            "a finished run is never a miss, marker or not"
        );
    }

    /// A stub that keeps its conversations per directory as claude does, under
    /// `<config>/projects/<the physical working directory, each other byte as ->/`: a
    /// `--session-id` writes `<id>.jsonl` there, and a `--resume` finds it there or misses
    /// with the marker. Each launch's argv goes to `log`. The rule matches claude's on an
    /// ASCII path only.
    fn per_directory_stub(log: &std::path::Path) -> (tempfile::TempDir, std::path::PathBuf) {
        shell_stub(&format!(
            r#"echo "$@" >> '{log}'
dir="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}/projects/$(printf '%s' "$(pwd -P)" | tr -c 'A-Za-z0-9' '-')"
prev=''
for a in "$@"; do
  [ "$a" = -- ] && break
  case "$prev" in
    --resume) [ -f "$dir/$a.jsonl" ] || {{ echo "No conversation found with session ID: $a" >&2; exit 1; }} ;;
    --session-id) mkdir -p "$dir" && printf '{{}}\n' > "$dir/$a.jsonl" ;;
  esac
  prev="$a"
done
printf '%s\n' '{SUCCESS_ENVELOPE}'"#,
            log = log.display(),
        ))
    }

    /// The folder the stub keeps `dir`'s conversations in.
    fn stub_folder(dir: &std::path::Path) -> String {
        dir.to_str()
            .expect("an ASCII path")
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-")
    }

    /// A per-item conversation an earlier run kept under `wt-1` is resumed from `wt-2` by a
    /// confined call whose sandbox passes none of the daemon's variables: the move is made
    /// before the spawn, under the root the child's own `CLAUDE_CONFIG_DIR` or `HOME` names.
    #[test]
    fn a_confined_resume_reaches_a_conversation_kept_under_another_directory() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let id = crate::session::session_id(Some("svc"), "bot", "card-42");
        for (var, under, projects) in [
            ("CLAUDE_CONFIG_DIR", "config", "projects"),
            ("HOME", "home", ".claude/projects"),
        ] {
            let row = root.join(var);
            let (wt1, wt2) = (row.join("wt-1"), row.join("wt-2"));
            std::fs::create_dir_all(&wt1).unwrap();
            std::fs::create_dir_all(&wt2).unwrap();
            let projects = row.join(under).join(projects);
            let (old, new) = (
                projects.join(stub_folder(&wt1)),
                projects.join(stub_folder(&wt2)),
            );
            std::fs::create_dir_all(old.join(&id).join("subagents")).unwrap();
            std::fs::write(old.join(format!("{id}.jsonl")), "{}\n").unwrap();

            let log = row.join("argv.log");
            let (_stub_dir, stub) = per_directory_stub(&log);
            let marker = row.join("confined");
            let launcher = row.join("fake-confiner");
            std::fs::write(
                &launcher,
                format!("#!/bin/sh\ntouch '{}'\nexec \"$@\"\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
            let worker = ClaudeWorker::with_program(
                stub.to_string_lossy().into_owned(),
                ChildProcessGroups::with_confiner(Box::new(MarkingRecorder {
                    seen: Arc::default(),
                    launcher,
                })),
                BTreeMap::from([(
                    "bot".to_owned(),
                    ClaudeAgentConfig {
                        session: Some("@{run:thread}".into()),
                        ..ClaudeAgentConfig::default()
                    },
                )]),
            );
            let task = WorkerTask {
                run_token: "run-moved".into(),
                service_name: Some("svc".into()),
                claim: Some("card-42".into()),
                sandbox: sandboxed_stack(),
                extra_env: BTreeMap::from([(
                    var.to_owned(),
                    row.join(under).to_string_lossy().into_owned(),
                )]),
                ..WorkerTask::new("bot", crate::WORKER_KIND, "go", &wt2)
            };

            let outcome = run_until_launched(&worker, &task);
            assert!(
                matches!(outcome, RunOutcome::Finished { .. }),
                "{var}: {outcome:?}"
            );
            assert!(marker.exists(), "{var}: the call ran confined");
            let lines = std::fs::read_to_string(&log).unwrap();
            let lines: Vec<&str> = lines.lines().collect();
            assert_eq!(lines.len(), 1, "{var}: one launch: {lines:?}");
            assert!(
                lines[0].contains(&format!("--resume {id}")),
                "{var}: {lines:?}"
            );
            assert!(!lines[0].contains("--session-id"), "{var}: {lines:?}");
            assert!(new.join(format!("{id}.jsonl")).is_file(), "{var}");
            assert!(new.join(&id).join("subagents").is_dir(), "{var}");
            assert!(!old.join(format!("{id}.jsonl")).exists(), "{var}");
            assert!(!old.join(&id).exists(), "{var}");
        }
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
                    .to_owned()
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

    /// A `streaming_stub` whose `--resume` misses as claude's does for a conversation it
    /// does not know: it sleeps 0.3 s without reading stdin, so the pump has written
    /// everything it can before the child goes, prints the marker to stderr and exits 1.
    /// Any other launch records and answers frames like `streaming_stub`.
    fn resume_miss_stub(record: &std::path::Path) -> (tempfile::TempDir, std::path::PathBuf) {
        shell_stub(&format!(
            r#"for arg in "$@"; do
  if [ "$arg" = "--resume" ]; then
    sleep 0.3
    echo '{RESUME_MISS}: 616fb065' >&2
    exit 1
  fi
done
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  printf '%s\n' '{}'
done"#,
            record.display(),
            SUCCESS_ENVELOPE,
        ))
    }

    /// Runs a session task with one message queued before launch against `stub`, with the
    /// config dir inside `dir` so the conversation move stays hermetic. Returns the outcome
    /// and what is left in the inbox.
    fn run_session_with_queued_message(
        stub: &std::path::Path,
        dir: &std::path::Path,
    ) -> (RunOutcome, Vec<String>) {
        let worker = ClaudeWorker::with_program(
            stub.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
        );
        let (task, queue) = streamed_task(dir, "do the thing");
        let task = WorkerTask {
            session: Some("k".into()),
            extra_env: BTreeMap::from([(
                "CLAUDE_CONFIG_DIR".to_owned(),
                dir.join("config").to_string_lossy().into_owned(),
            )]),
            ..task
        };
        queue.push("queued before launch");
        let outcome = run_until_launched(&worker, &task);
        (outcome, queue.drain())
    }

    /// The missed `--resume` spawn's pump took the queued message, and the create-mode
    /// retry that answers the run still hears it, after the prompt.
    #[test]
    fn a_resume_miss_hands_its_queued_messages_to_the_create_spawn() {
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = resume_miss_stub(&record);
        let (outcome, left) = run_session_with_queued_message(&stub, recdir.path());
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            recorded(&record),
            vec!["do the thing".to_owned(), "queued before launch".to_owned()],
        );
        assert_eq!(left, Vec::<String>::new());
    }

    /// A resume that hits delivers the queued message once: nothing is carried over.
    #[test]
    fn a_resume_hit_delivers_its_queued_message_once() {
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = streaming_stub(&record);
        let (outcome, left) = run_session_with_queued_message(&stub, recdir.path());
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            recorded(&record),
            vec!["do the thing".to_owned(), "queued before launch".to_owned()],
        );
        assert_eq!(left, Vec::<String>::new());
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

    /// The production shape: a **confined** streamed launch. The task's confinement
    /// stack flows through the same chokepoint the shell path uses, which composes it
    /// (folding the granted dirs into the grant read-write and noting the working dir no
    /// grant reaches, §4.3) and rebuilds the `Command` behind the launch plan's launcher prefix
    /// (bwrap in production, a marker-touching `exec "$@"` stub here, ADR-0011 §7).
    /// The stdin pipe has to survive that reconstruction — if it did not, a sandboxed
    /// agent would be launched with a stdin it could never read and would hang until
    /// its deadline.
    #[test]
    fn a_confined_launch_composes_its_policy_and_keeps_stdin() {
        use std::os::unix::fs::PermissionsExt;
        let recdir = tempfile::TempDir::new().unwrap();
        let record = recdir.path().join("frames.jsonl");
        let (_stub_dir, stub) = streaming_stub(&record);

        let marker = recdir.path().join("confined");
        let launcher = recdir.path().join("fake-confiner");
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
        let worker = ClaudeWorker::with_program(
            stub.to_string_lossy().into_owned(),
            process_groups,
            BTreeMap::new(),
        );
        let granted = recdir.path().join("store");
        let (task, queue) = streamed_task(recdir.path(), "do the thing");
        let task = WorkerTask {
            sandbox: sandboxed_stack(),
            granted_dirs: vec![granted.clone()],
            ..task
        };
        queue.push("and one more thing");

        let outcome = run_until_launched(&worker, &task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
        assert!(
            marker.exists(),
            "the launcher ran ahead of the worker program"
        );
        // The port saw the COMPOSED policy — proof `compose` ran before `confine`. A
        // retried launch composes once per attempt, so read the LAST one.
        let recorded_policy = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let rp = recorded_policy
            .last()
            .expect("the confiner composed at least one policy");
        assert!(rp.network.reaches_nothing(), "{rp:?}");
        // The policy grants no path, so the working dir is the backend's to show empty.
        assert_eq!(rp.hidden_working_dir.as_deref(), Some(recdir.path()));
        assert!(rp.fs.contains(&(granted, FsMode::ReadWrite)));
        assert_eq!(
            recorded(&record),
            vec!["do the thing".to_owned(), "and one more thing".to_owned()],
            "both frames crossed the launcher prefix into the confined child"
        );
    }

    /// A host of MCP servers: a HOME whose `.claude.json` sets up `jira` for the user, and a
    /// work dir whose `.mcp.json` sets up `tracker` and `linear`, under unicode names. The
    /// stub records its argv one argument per line.
    struct McpHost {
        _dir: tempfile::TempDir,
        _stub_dir: tempfile::TempDir,
        work: std::path::PathBuf,
        record: std::path::PathBuf,
        worker: ClaudeWorker,
        home: std::path::PathBuf,
    }

    impl McpHost {
        fn new(configs: BTreeMap<String, ClaudeAgentConfig>) -> Self {
            let dir = tempfile::TempDir::new().unwrap();
            let home = dir.path().join("hôme 日本");
            let work = dir.path().join("répo ✓");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&work).unwrap();
            std::fs::write(
                home.join(".claude.json"),
                r#"{"mcpServers":{"jira":{"type":"http","url":"https://jira.example/mcp"}}}"#,
            )
            .unwrap();
            std::fs::write(
                work.join(".mcp.json"),
                r#"{"mcpServers":{"tracker":{"command":"gh-mcp","args":["--ü"]},"linear":{"command":"lin-mcp"}}}"#,
            )
            .unwrap();
            let record = dir.path().join("argv");
            let (stub_dir, script) = shell_stub(&format!(
                "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\nprintf '%s\\n' '{SUCCESS_ENVELOPE}'",
                record.display()
            ));
            let worker = ClaudeWorker::with_program(
                script.to_string_lossy().into_owned(),
                ChildProcessGroups::new(),
                configs,
            );
            Self {
                _dir: dir,
                _stub_dir: stub_dir,
                work,
                record,
                worker,
                home,
            }
        }

        /// A task of agent `name` in the work dir, with a `tools=` server mounted and the
        /// child's HOME and config dir this host's.
        fn task(&self, name: &str, made: Option<Arc<afkd_lang::Agent>>) -> WorkerTask {
            let mut task = WorkerTask::new(name, crate::WORKER_KIND, "go", &self.work);
            task.made = made;
            task.tools = Some(afkd_engine::tools::ToolMount {
                command: "/bin/afkd".into(),
                args: vec!["tool-proxy".into(), "/tmp/s".into()],
                dir: "/tmp".into(),
                read_only: Vec::new(),
            });
            for var in ["HOME", "CLAUDE_CONFIG_DIR"] {
                task.extra_env
                    .insert(var.to_owned(), self.home.to_string_lossy().into_owned());
            }
            task
        }

        /// The argv the stub saw for `task`.
        fn argv(&self, task: &WorkerTask) -> Vec<String> {
            let _ = std::fs::remove_file(&self.record);
            let outcome = run_until_launched(&self.worker, task);
            assert!(
                matches!(outcome, RunOutcome::Finished { .. }),
                "{outcome:?}"
            );
            std::fs::read_to_string(&self.record)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    fn list_entry(key: &str, values: &[&str]) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 5,
            value: Some(SettingsValue::List(
                values.iter().map(|v| (*v).into()).collect(),
            )),
            block: None,
        }
    }

    /// The servers of the one `--mcp-config` in `argv`, by name.
    fn config_servers(argv: &[String]) -> Vec<String> {
        let at = argv.iter().position(|arg| arg == "--mcp-config").unwrap();
        let config: serde_json::Value = serde_json::from_str(&argv[at + 1]).unwrap();
        config["mcpServers"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    /// An agent with an `allow` is launched strictly, with the servers it names from the
    /// user's and the work dir's configuration and the one of its `tools=`; with no `allow`,
    /// as before; for a declared agent and a made one alike.
    #[test]
    fn an_allow_hands_claude_only_the_servers_it_names() {
        let allowing = |allow: &[&str]| ClaudeAgentConfig {
            allow: Some(allow.iter().map(|item| (*item).to_owned()).collect()),
            ..ClaudeAgentConfig::default()
        };
        let names = |agent: &str| {
            BTreeMap::from([
                (
                    format!("{agent}-names"),
                    allowing(&["Read", "mcp__tracker__*", "mcp__jira__create_issue"]),
                ),
                (format!("{agent}-plain"), allowing(&["Read", "Edit"])),
                (format!("{agent}-open"), ClaudeAgentConfig::default()),
            ])
        };
        let host = McpHost::new(names("declared"));

        for (agent, allow) in [
            (
                "declared-names",
                &["Read", "mcp__tracker__*", "mcp__jira__create_issue"][..],
            ),
            ("declared-plain", &["Read", "Edit"][..]),
        ] {
            let argv = host.argv(&host.task(agent, None));
            let made = host.task("pick::writer", Some(made(vec![list_entry("allow", allow)])));
            assert_eq!(
                host.argv(&made),
                argv,
                "{agent}: a made agent launches alike"
            );
            assert!(
                argv.iter().any(|arg| arg == "--strict-mcp-config"),
                "{argv:?}"
            );
            let servers = config_servers(&argv);
            if agent == "declared-names" {
                assert_eq!(servers, ["afkd", "jira", "tracker"], "{argv:?}");
            } else {
                assert_eq!(servers, ["afkd"], "{argv:?}");
            }
            let at = argv
                .iter()
                .position(|arg| arg == "--allowed-tools")
                .unwrap();
            assert!(
                argv[at..].iter().any(|arg| arg == "mcp__afkd"),
                "the procs are allowed: {argv:?}"
            );
        }

        let argv = host.argv(&host.task("declared-open", None));
        assert!(
            !argv.iter().any(|arg| arg == "--strict-mcp-config"),
            "no allow: every server loads: {argv:?}"
        );
        assert_eq!(config_servers(&argv), ["afkd"]);
        let made_open = host.task("pick::writer", Some(made(Vec::new())));
        assert!(!host
            .argv(&made_open)
            .iter()
            .any(|arg| arg == "--strict-mcp-config"));
    }

    /// The server of an agent's `tools=` procs is set up by afkd, so an `allow` item naming
    /// it is no unknown server; without `tools=` it is one.
    #[test]
    fn an_item_naming_the_tools_server_is_not_an_unknown_server() {
        let allowing = |allow: &[&str]| ClaudeAgentConfig {
            allow: Some(allow.iter().map(|item| (*item).to_owned()).collect()),
            ..ClaudeAgentConfig::default()
        };
        let host = McpHost::new(BTreeMap::from([
            (
                "one".to_owned(),
                allowing(&["Read", "mcp__afkd__whoami", "mcp__tracker__*"]),
            ),
            ("all".to_owned(), allowing(&["mcp__afkd__*"])),
        ]));
        for agent in ["one", "all"] {
            let argv = host.argv(&host.task(agent, None));
            let expected: &[&str] = if agent == "one" {
                &["afkd", "tracker"]
            } else {
                &["afkd"]
            };
            assert_eq!(config_servers(&argv), expected, "{agent}: {argv:?}");
        }

        let mut bare = host.task("all", None);
        bare.tools = None;
        match host.worker.run(&bare) {
            Err(WorkerError::Prepare(message)) => assert_eq!(
                message,
                "agent 'all': allow names MCP server \"afkd\", which no MCP configuration sets up"
            ),
            other => panic!("expected a refused start: {other:?}"),
        }
    }

    /// An `allow` naming a server no configuration sets up fails the start, naming it, and
    /// a malformed file names itself; neither launches claude. A file is read only when an
    /// `mcp__` item is there.
    #[test]
    fn an_unknown_server_or_a_malformed_file_fails_the_start() {
        let allowing = |allow: &[&str]| ClaudeAgentConfig {
            allow: Some(allow.iter().map(|item| (*item).to_owned()).collect()),
            ..ClaudeAgentConfig::default()
        };
        let host = McpHost::new(BTreeMap::from([
            ("unknown".to_owned(), allowing(&["Read", "mcp__jïra__*"])),
            ("reading".to_owned(), allowing(&["Read"])),
            ("naming".to_owned(), allowing(&["mcp__tracker__*"])),
        ]));
        let refused = |task: &WorkerTask| match host.worker.run(task) {
            Err(WorkerError::Prepare(message)) => message,
            other => panic!("expected a refused start: {other:?}"),
        };

        let message = refused(&host.task("unknown", None));
        assert_eq!(
            message,
            "agent 'unknown': allow names MCP server \"jïra\", which no MCP configuration sets up"
        );
        let made_task = host.task(
            "pick::writer",
            Some(made(vec![list_entry("allow", &["mcp__nope__x"])])),
        );
        assert_eq!(
            refused(&made_task),
            "agent 'pick::writer': allow names MCP server \"nope\", which no MCP configuration sets up"
        );
        assert!(!host.record.exists(), "claude was never started");

        let project = host.work.join(".mcp.json");
        std::fs::write(&project, "{ not json").unwrap();
        let message = refused(&host.task("naming", None));
        assert!(
            message.starts_with("agent 'naming': ")
                && message.contains(&*project.to_string_lossy()),
            "{message}"
        );
        let argv = host.argv(&host.task("reading", None));
        assert!(
            argv.iter().any(|arg| arg == "--strict-mcp-config"),
            "{argv:?}"
        );
    }
}
