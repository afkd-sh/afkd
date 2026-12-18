//! The real [`Worker`]: launch the `codex` CLI for an agent step through the one spawn
//! chokepoint, stream its `--json` events live into the service log, classify the
//! terminal turn event, and remember the conversation id. The engine owns the deadline
//! and stops this worker's tracked group on expiry. A live `codex` run is checked
//! by hand, never in CI.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use afkd_engine::log::LogSink;
use afkd_engine::logclock::{EpochLogClock, LogClock};
use afkd_engine::readiness::{DeclaresHostNeeds, HostRequirement};
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_lang::ReplyShape;
use afkd_system::agent::{self, emit_rendered};
use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::args::build_args;
use crate::settings::CodexAgentConfig;
use crate::store::SessionStore;

/// The real worker: launches the `codex` CLI for each agent step with its validated
/// per-agent configuration.
#[derive(Debug)]
pub struct CodexWorker {
    program: String,
    process_groups: Arc<ChildProcessGroups>,
    /// Validated per-agent configuration by agent name; an agent absent here runs with no
    /// flags.
    configs: BTreeMap<String, CodexAgentConfig>,
    /// The session key → thread-id map backing `session`.
    store: SessionStore,
}

impl CodexWorker {
    /// A worker that runs `program` with the given per-agent configs, remembering each
    /// conversation's thread id in `store`, so a test can point it at a stub binary.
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

/// Classifies the terminal `codex exec --json` turn event into a [`RunOutcome`].
/// `turn.completed` is the only success: one `codex exec` runs one turn, and codex
/// reports no USD figure, so the cost is `None`. Anything else is `NoReply`, with the
/// message of a `turn.failed` or `error` event as its reason; codex reports no turn cap,
/// so `Unfinished` is unreachable.
pub fn classify(terminal: &str) -> RunOutcome {
    let trimmed = terminal.trim();
    if trimmed.is_empty() {
        return RunOutcome::no_reply();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return RunOutcome::no_reply();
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
        // A failed turn or a run-level error: no usable reply, and codex's word on why.
        Some("turn.failed") => RunOutcome::NoReply {
            reason: reason(value["error"].get("message")),
        },
        Some("error") => RunOutcome::NoReply {
            reason: reason(value.get("message")),
        },
        // An unexpected frame: no usable reply, and no reason.
        _ => RunOutcome::no_reply(),
    }
}

/// An event's error `message` as a reason: the text trimmed at its ends, or `None` when it
/// is missing, not a string or blank.
fn reason(message: Option<&serde_json::Value>) -> Option<String> {
    message
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned)
}

/// Folds a completed turn's `usage` block into one total, or `None` when it is absent.
/// `input_tokens + output_tokens` only: the cached and reasoning counts are subsets of
/// those, so summing all four would double-count. Each field is best-effort.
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

/// Emits a bounded snippet of a worker's stderr when its run did not finish.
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

/// Drains a `--json` stdout `reader` to EOF, returning the raw child bytes the locators
/// read untouched. With `capture`, each line that is not a JSON event streams as it arrives
/// and an event writes nothing; with `trace`, a [`StreamState`](crate::stream::StreamState)
/// pairs each `item.started` with its `item.completed` as trace nodes and emits what the
/// agent said and what an error item says. With neither, it is a plain drain.
fn drain_decoding(
    mut reader: impl BufRead,
    capture: Option<(&dyn LogSink, &[u8])>,
    trace: Option<(&afkd_engine::trace::TraceHandle, Option<u64>)>,
) -> Vec<u8> {
    // Ids come from the handle's shared allocator, so item nodes never collide with the
    // interpreter's.
    let mut state = trace.map(|(handle, parent)| {
        let correlator = crate::stream::StreamState::new(parent, handle.id_source());
        (handle, handle.clock(), correlator)
    });
    // Without a trace, the same classifier over ids of its own, whose events go nowhere, still
    // tells an event from a line that is not one.
    let mut classifier = crate::stream::StreamState::new(None, Arc::new(AtomicU64::new(1)));
    let plain_clock = EpochLogClock;
    let mut acc = Vec::new();
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        match reader.read_until(b'\n', &mut chunk) {
            Ok(0) | Err(_) => return acc,
            Ok(_) => {
                // The correlator must run whenever tracing; the classifier only when a sink
                // wants the lines that are not events.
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
                acc.extend_from_slice(&chunk);
            }
        }
    }
}

impl DeclaresHostNeeds for CodexWorker {
    /// The worker program must resolve on `PATH` and run, probed with a benign `--version`;
    /// named here, since the core never spells `codex`.
    fn host_requirements(&self) -> Vec<HostRequirement> {
        vec![HostRequirement::Executable {
            program: self.program.clone(),
            probe_args: vec!["--version".to_owned()],
        }]
    }
}

impl CodexWorker {
    /// The configuration `task` runs with: its made agent's, validated now, when a local's
    /// call made it as its code ran (reference §7.1), else the one validated for its agent
    /// at construction, or none.
    fn config_for(&self, task: &WorkerTask) -> Result<Cow<'_, CodexAgentConfig>, WorkerError> {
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
            .map_or_else(|| Cow::Owned(CodexAgentConfig::default()), Cow::Borrowed))
    }
}

impl Worker for CodexWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        let cfg = self.config_for(task)?;
        let cfg = cfg.as_ref();

        // The engine staged the skills under `<scratch>/codex-home/skills`, exactly where
        // codex discovers them, so the home is materialized here and named on the spawn.
        // Best-effort: the agent still runs without its skills.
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

        // A typed agent's reply schema, in the strict form `--output-schema` reads from a
        // file. Unlike the home, it is not best-effort.
        let schema_file = match &task.reply {
            Some(shape) => Some(crate::home::write_schema(home.as_deref(), shape)?),
            None => None,
        };

        // The session key folded into the `<service>/<agent>/<key>` triple the store keys
        // on; `None` is a cold conversation, and nothing is recorded.
        let store_key = plan_session(cfg, task);
        // Codex mints its own ids and has no `--session-id`, so a resume needs a remembered
        // one; a miss just cold-starts.
        let mut resume = store_key.as_deref().and_then(|key| self.store.get(key));

        // A keyed conversation keeps its rollouts in a dir of its own that outlives the run,
        // reached through a home of its own, and a confined spawn is granted that dir alone.
        // When it cannot be made, the run starts cold in the run home, as without a store:
        // no resume is tried, which could only miss, and the stored id is left alone, since
        // this run's rollout lands in scratch and would strand the conversation.
        let mut remember = true;
        let (home, grant) =
            match self.conversation_home(task, store_key.as_deref(), home.as_deref()) {
                Conversation::Kept { home, dir } => (Some(home), Some(dir)),
                Conversation::Unkept => (home, None),
                Conversation::Failed => {
                    (resume, remember) = (None, false);
                    (home, None)
                }
            };
        let mk_args = |resume: Option<&str>| {
            build_args(
                cfg,
                &task.prompt,
                resume,
                task.tools.as_ref(),
                schema_file.as_deref(),
            )
        };

        // A resume whose conversation was pruned respawns once, cold.
        let (home, grant) = (home.as_deref(), grant.as_deref());
        let collected = match &resume {
            None => self.spawn_and_collect(task, mk_args(None), home, grant),
            Some(resume) => {
                let first = self.spawn_and_collect(task, mk_args(Some(resume)), home, grant);
                if is_resume_miss(&first) {
                    self.spawn_and_collect(task, mk_args(None), home, grant)
                } else {
                    first
                }
            }
        };

        // Remember the conversation this run ran in, so the next run of the same triple
        // continues it.
        if let (true, Some(key), Some(thread_id)) = (remember, &store_key, &collected.thread_id) {
            self.store.record(key, thread_id);
        }

        // Stderr is the only clue to a non-finish. Log a snippet only headless, and only for
        // the final outcome, never a resume miss on the way.
        if !matches!(collected.outcome, RunOutcome::Finished { .. }) && task.log_capture.is_none() {
            log_stderr(&task.agent_name, &collected.stderr);
        }
        // A cold run reports no session, even though codex started one: nothing continues it.
        let mut outcome = collected.outcome;
        if let (Some(_), RunOutcome::Finished { session, .. }) = (store_key, &mut outcome) {
            *session = collected.thread_id;
        }
        if let Some(shape) = &task.reply {
            outcome = typed_reply(shape, outcome);
        }
        Ok(outcome)
    }
}

/// A typed run's finished `outcome` with its reply read for the engine: maps written as the
/// strict schema's key and value pairs are folded back into objects, and a reply that
/// answers in prose instead of JSON is [`RunOutcome::Unfit`] with that text. Text that
/// opens as JSON but does not parse is left for the engine's decode to report.
fn typed_reply(shape: &ReplyShape, outcome: RunOutcome) -> RunOutcome {
    let RunOutcome::Finished {
        turns,
        cost,
        tokens,
        text,
        session,
        fields,
    } = outcome
    else {
        return outcome;
    };
    let text = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(mut reply) => {
            shape.unpair(&mut reply);
            reply.to_string()
        }
        Err(_) if !text.trim_start().starts_with(['{', '[']) => {
            return RunOutcome::Unfit {
                turns,
                cost,
                tokens,
                session,
                text: Some(text),
            };
        }
        Err(_) => text,
    };
    RunOutcome::Finished {
        turns,
        cost,
        tokens,
        text,
        session,
        fields,
    }
}

/// The error `codex exec resume` prints to stderr when no rollout exists at the id
/// (codex-cli 0.154.0). If codex rewords it, a pruned conversation ends its run instead
/// of starting cold.
const RESUME_MISS: &str = "no rollout found for thread id";

/// The outcome of one spawn, plus the conversation id codex reported and the raw stderr,
/// both of which the caller needs beyond a single spawn. The stderr is what tells a
/// resume miss apart from any other run that ended without a reply.
struct Collected {
    outcome: RunOutcome,
    thread_id: Option<String>,
    stderr: String,
}

/// Whether a resume attempt missed because its conversation was pruned: no reply, and
/// codex's own [`RESUME_MISS`] on stderr. A bare `NoReply` (a stop, a deadline, a launch
/// failure) must not respawn, since a second spawn would run unbounded and overwrite
/// the live id.
fn is_resume_miss(c: &Collected) -> bool {
    matches!(c.outcome, RunOutcome::NoReply { .. }) && c.stderr.contains(RESUME_MISS)
}

/// Builds this run's session plan: the session value's key, else the agent's `session`
/// setting resolved against the claim, folded with the service and agent into the store's
/// key. `None` is a cold start.
fn plan_session(cfg: &CodexAgentConfig, task: &WorkerTask) -> Option<String> {
    let key = task.session_key(cfg.session.as_deref())?;
    // The service keeps two services grooming one unit from sharing a conversation.
    Some(format!(
        "{}/{}/{key}",
        task.service_name.as_deref().unwrap_or(""),
        task.agent_name
    ))
}

/// Where a run's conversation is kept, as [`CodexWorker::conversation_home`] finds it.
enum Conversation {
    /// The run has no key, no run home or no store dir: nothing is kept and nothing is lost.
    Unkept,
    /// The conversation's home, and its dir, the one extra dir a confined spawn is granted.
    Kept { home: PathBuf, dir: PathBuf },
    /// The dir or its home could not be made, so the conversation cannot be reached.
    Failed,
}

impl CodexWorker {
    /// Where the conversation stored under `store_key` is kept, made under `run_home`. A
    /// failure to make the dir or its home is logged and is [`Conversation::Failed`].
    fn conversation_home(
        &self,
        task: &WorkerTask,
        store_key: Option<&str>,
        run_home: Option<&Path>,
    ) -> Conversation {
        let (Some(key), Some(run_home)) = (store_key, run_home) else {
            return Conversation::Unkept;
        };
        let Some(dir) = self.store.conversation_dir(key) else {
            return Conversation::Unkept;
        };
        match crate::home::prepare_conversation(run_home, &dir) {
            Ok(home) => Conversation::Kept { home, dir },
            Err(err) => {
                eprintln!(
                    "afkd: could not keep the codex conversation for agent '{}' at {}: {err} (it starts cold)",
                    task.agent_name,
                    dir.display(),
                );
                Conversation::Failed
            }
        }
    }

    /// Spawns `args` with `home` as `CODEX_HOME` and `grant`, when given, beside the task's
    /// granted dirs, drains, reaps and classifies, self-contained so the session dispatch can
    /// call it twice. It does not log stderr.
    fn spawn_and_collect(
        &self,
        task: &WorkerTask,
        args: Vec<String>,
        home: Option<&Path>,
        grant: Option<&Path>,
    ) -> Collected {
        let granted = task
            .granted_dirs
            .iter()
            .cloned()
            .chain(grant.map(Path::to_path_buf))
            .collect::<Vec<_>>();
        // The chokepoint builds and confines the `Command` from this spec, so a launcher
        // prefix can never strand the piped stdio.
        let spec = SpawnSpec::new(&self.program)
            .args(args)
            .current_dir(&task.working_dir)
            // Structural dirs a confining backend binds read-write, and the conversation's own.
            .granted_dirs(granted)
            // Read-only carve-outs, so a confined agent cannot plant a sandbox-escape hook.
            .read_only_carveouts(task.read_only_carveouts.clone())
            // What the agent's tool server runs, which a confined agent must reach.
            .read_only_paths(task.read_only_paths.clone())
            // The run's throwaway home, before the task's own `env`, which therefore still wins.
            .envs(home.map(|home| {
                (
                    crate::home::CODEX_HOME_ENV,
                    home.to_string_lossy().into_owned(),
                )
            }))
            .envs(task.extra_env.clone())
            // The run context a deferred `@{run:scratch_dir}` path late-binds against.
            .sandbox_context(task.sandbox_context.clone())
            .stdio(SpawnStdio::PipedCapture);

        // With a trace handle, stdout is projected live into item nodes under this agent's
        // node, and only a line that is not an event reaches the log; stderr streams verbatim.
        let (trace, trace_parent) = (task.trace.clone(), task.trace_parent);
        let drained = agent::launch(
            &self.process_groups,
            task,
            &spec,
            None,
            move |out, capture| {
                drain_decoding(
                    out,
                    capture,
                    trace.as_ref().map(|handle| (handle, trace_parent)),
                )
            },
        );
        let Some(drained) = drained else {
            return Collected {
                outcome: RunOutcome::no_reply(),
                thread_id: None,
                stderr: String::new(),
            };
        };
        // Stdout is JSONL: feed only the terminal turn event to `classify`, fill a finished
        // run's text from the stream, and read the conversation id.
        let stdout = String::from_utf8_lossy(&drained.stdout);
        let mut outcome = classify(crate::stream::terminal_event(&stdout).unwrap_or(""));
        if let RunOutcome::Finished { text, .. } = &mut outcome {
            *text = crate::stream::final_message(&stdout).unwrap_or_default();
        }
        Collected {
            outcome,
            thread_id: crate::stream::thread_id(&stdout),
            stderr: drained.stderr,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::log::LogStream;
    use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::{SchemaForm, SettingsEntry, SettingsTree, SettingsValue};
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
    fn a_made_codex_agents_settings_win_over_the_ones_built_for_its_name() {
        let opus = CodexAgentConfig {
            model: Some("gpt-5.1-codex".into()),
            ..CodexAgentConfig::default()
        };
        let configs = BTreeMap::from([("pick::writer".to_owned(), opus.clone())]);
        let worker = CodexWorker::with_program(
            "true",
            ChildProcessGroups::new(),
            configs,
            SessionStore::at(None),
        );
        let task = WorkerTask::new("pick::writer", crate::WORKER_KIND, "go", "/work");
        // A declared agent reads the map; one it has not, no flags.
        assert_eq!(*worker.config_for(&task).expect("a config"), opus);
        let unknown = WorkerTask::new("ghost", crate::WORKER_KIND, "go", "/work");
        assert_eq!(
            *worker.config_for(&unknown).expect("a config"),
            CodexAgentConfig::default()
        );
        // A made agent's model wins over the map's entry for the same name.
        let made_task = WorkerTask {
            made: Some(made(vec![model("gpt-5.1-codex-mini — 日本 ✓")])),
            ..task.clone()
        };
        let cfg = worker.config_for(&made_task).expect("a config");
        assert_eq!(cfg.model.as_deref(), Some("gpt-5.1-codex-mini — 日本 ✓"));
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
    /// The reason codex gives for a turn its API refused: its `unexpected status` error,
    /// with the API's JSON body after the status.
    const UNAUTHORIZED: &str = r#"unexpected status 401 Unauthorized: {"error":{"message":"Incorrect API key provided: sk-proj-****Qx7w. You can find your API key at https://platform.openai.com/account/api-keys.","type":"invalid_request_error","code":"invalid_api_key"}}"#;
    const TURN_FAILED_401: &str = r#"{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized: {\"error\":{\"message\":\"Incorrect API key provided: sk-proj-****Qx7w. You can find your API key at https://platform.openai.com/account/api-keys.\",\"type\":\"invalid_request_error\",\"code\":\"invalid_api_key\"}}"}}"#;

    /// A realistic agent message: several lines, wide/unicode text, and a `{` that a
    /// naive "is this a raw frame?" filter would trip over. It is said as one text, whole.
    const ITEM_COMPLETED_PROSE: &str = r#"{"type":"item.completed","item":{"id":"item_4","type":"agent_message","text":"デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added"}}"#;

    /// The `item.completed` pairing with [`ITEM_STARTED`], carrying the optional
    /// `status`/`exit_code`/`aggregated_output` fields (a defensive-read probe, not
    /// part of the documented sample).
    const ITEM_COMPLETED_TOOL: &str = r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","status":"completed","exit_code":0,"aggregated_output":"Cargo.toml\nsrc"}}"#;

    /// Writes `body` to a temp `#!/bin/sh` stub, marks it `0o755`, and returns it with
    /// its owning `TempDir` (kept alive so the script survives the call).
    fn shell_stub(body: &str) -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let script = dir.path().join("stub.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, script)
    }

    /// A worker over `program` with no registered agent config (the default, no-flag
    /// settings) and a pathless session store (never resumes, never writes).
    fn worker_at(program: &Path) -> CodexWorker {
        CodexWorker::with_program(
            program.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            BTreeMap::new(),
            SessionStore::at(None),
        )
    }

    /// Runs `worker` on `task`, retrying past a transient `ETXTBSY` launch failure
    /// (which the worker reports as `NoReply` after logging "could not launch"). That
    /// race is a TEST artifact only: when one harness thread forks while another is
    /// still holding a write fd to a freshly-written stub script, the exec sees the
    /// file busy. The real `codex` is a stable installed binary, so production never
    /// hits this — but a freshly-`chmod`'d stub under parallel tests can, so we retry.
    fn run_until_launched(worker: &CodexWorker, task: &WorkerTask) -> RunOutcome {
        for _ in 0..50 {
            let outcome = worker.run(task).expect("run does not error");
            if outcome != RunOutcome::no_reply() {
                return outcome;
            }
        }
        worker.run(task).expect("run does not error")
    }

    #[test]
    fn build_worker_declares_the_codex_executable() {
        // `build_worker` (the production entry point) names the `codex` program, with a
        // benign `--version` probe — what makes `afk doctor` report a missing CLI as a
        // host need (ADR-0014 §3/§7).
        let worker = crate::build_worker(&[], ChildProcessGroups::new(), None).unwrap();
        assert_eq!(
            worker.host_requirements(),
            vec![HostRequirement::Executable {
                program: "codex".into(),
                probe_args: vec!["--version".into()],
            }]
        );
    }

    #[test]
    fn classify_reads_the_terminal_event() {
        // The documented terminal line's token figure is `input_tokens + output_tokens`
        // = 24763 + 122 = 24885, NOT the four-way sum (49 333): `cached_input_tokens`
        // is a subset of the input count and `reasoning_output_tokens` of the output
        // count. One `codex exec` is one turn, codex reports no USD figure, and the
        // text and the session are the stream's, not this frame's. Each usage field
        // is best-effort, but no `usage` object at all is "unknown", never a 0.
        let finished = |tokens| RunOutcome::Finished {
            turns: Some(1),
            cost: None,
            tokens,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        };
        let no_reply = |reason: &str| RunOutcome::NoReply {
            reason: Some(reason.into()),
        };
        // A failed turn, a run-level error, no terminal event at all (the locator hands
        // over `""`) and garbage are all `NoReply` — never `Unfinished`, which codex
        // cannot reach: it reports no turn limit. The two error events carry codex's
        // message as the reason, trimmed at its ends only.
        let cases = [
            (TURN_COMPLETED, finished(Some(24_885))),
            (
                r#"{"type":"turn.completed","usage":{"output_tokens":7}}"#,
                finished(Some(7)),
            ),
            (r#"{"type":"turn.completed"}"#, finished(None)),
            (
                r#"{"type":"turn.failed","error":{"message":"boom"}}"#,
                no_reply("boom"),
            ),
            (
                r#"{"type":"error","message":"stream disconnected"}"#,
                no_reply("stream disconnected"),
            ),
            (TURN_FAILED_401, no_reply(UNAUTHORIZED)),
            (
                r#"{"type":"error","message":"  stream error: 速率限制 — retrying 5/5\nlast: 429 Too Many Requests \n"}"#,
                no_reply("stream error: 速率限制 — retrying 5/5\nlast: 429 Too Many Requests"),
            ),
            (r#"{"type":"error"}"#, RunOutcome::no_reply()),
            (r#"{"type":"error","message":7}"#, RunOutcome::no_reply()),
            (
                r#"{"type":"turn.failed","error":{"message":""}}"#,
                RunOutcome::no_reply(),
            ),
            (r#"{"type":"turn.failed"}"#, RunOutcome::no_reply()),
            ("", RunOutcome::no_reply()),
            ("   ", RunOutcome::no_reply()),
            ("not json at all", RunOutcome::no_reply()),
            (
                r#"{"type":"item.started","item":{"id":"i","type":"command_execution"}}"#,
                RunOutcome::no_reply(),
            ),
        ];
        for (terminal, expected) in cases {
            assert_eq!(classify(terminal), expected, "{terminal:?}");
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
        // An absent service folds to the empty first segment, so a bare `run_workflow`
        // agent never collides with a service's entry of the same name.
        let digest = CodexAgentConfig {
            session: Some("digest".into()),
            ..Default::default()
        };
        let bare = WorkerTask {
            service_name: None,
            ..task
        };
        assert_eq!(plan_session(&digest, &bare).as_deref(), Some("/bot/digest"));
    }

    #[test]
    fn is_resume_miss_only_for_no_reply_with_the_marker() {
        // A miss is codex's own marker on stderr of a run with no reply. A bare
        // `NoReply` (a stop, a deadline, a launch failure) is not one, and a finished
        // run never is.
        let collected = |outcome: RunOutcome, stderr: &str| Collected {
            outcome,
            thread_id: None,
            stderr: stderr.to_owned(),
        };
        let miss = collected(
            RunOutcome::no_reply(),
            "Error: thread/resume: no rollout found for thread id 0199a213-81c0-7800-8aa1-bbab2a035a53\n",
        );
        assert!(
            is_resume_miss(&miss),
            "NoReply with the marker on stderr is a miss"
        );
        let stopped = collected(RunOutcome::no_reply(), "");
        assert!(
            !is_resume_miss(&stopped),
            "NoReply with empty stderr (a stop, a deadline, a launch failure) is not a miss"
        );
        let unrelated = collected(
            RunOutcome::NoReply {
                reason: Some("stream closed".into()),
            },
            "WARN failed to refresh token\nError: connection reset by peer\n",
        );
        assert!(
            !is_resume_miss(&unrelated),
            "NoReply with unrelated stderr is not a miss"
        );
        let finished = collected(
            RunOutcome::finished(),
            "no rollout found for thread id 0199a213-81c0-7800-8aa1-bbab2a035a53\n",
        );
        assert!(
            !is_resume_miss(&finished),
            "a finished run is never a miss, marker or not"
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
        launcher: PathBuf,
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
    fn worker_spawn_composes_then_applies_the_launcher_prefix() {
        // The codex launch flows its task's confinement stack through the same
        // chokepoint the shell path uses; the chokepoint composes it (folding the
        // granted dirs into the grant as read-write, §4.3)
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
        // ...and the port saw the COMPOSED policy: `network []`, with the granted dir folded
        // into `fs` as read-write and the working dir no grant reaches noted as hidden
        // (§4.3) — proof `compose` ran before `confine`. A retried launch composes once per
        // attempt, so inspect the LAST recorded policy rather than requiring exactly one.
        let recorded = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let rp = recorded
            .last()
            .expect("the confiner composed at least one policy");
        assert!(rp.network.reaches_nothing(), "{rp:?}");
        assert_eq!(rp.hidden_working_dir.as_deref(), Some(dir.path()));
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
            "CODEX_HOME".to_owned(),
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

    /// What one confined run of agent `bot` saw: the last composed `fs` grant, and the
    /// `CODEX_HOME` its stub was launched with.
    struct ConfinedRun {
        fs: Vec<(PathBuf, FsMode)>,
        codex_home: PathBuf,
    }

    /// The stub, which finishes its turn, logs its `CODEX_HOME` under `dir`.
    fn confined_run(dir: &Path, store: SessionStore, session: Option<&str>) -> ConfinedRun {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("home.log");
        let (_stub_dir, stub) = shell_stub(&format!(
            "echo \"$CODEX_HOME\" >> '{}'\nprintf '%s\\n' '{TURN_COMPLETED}'",
            log.display()
        ));
        let launcher = dir.join("fake-confiner");
        std::fs::write(&launcher, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let process_groups = ChildProcessGroups::with_confiner(Box::new(MarkingRecorder {
            seen: Arc::clone(&seen),
            launcher,
        }));
        let configs = BTreeMap::from([(
            "bot".to_owned(),
            CodexAgentConfig {
                session: session.map(str::to_owned),
                ..CodexAgentConfig::default()
            },
        )]);
        let worker = CodexWorker::with_program(
            stub.to_string_lossy().into_owned(),
            process_groups,
            configs,
            store,
        );
        let task = WorkerTask {
            run_token: "run-keyed".into(),
            service_name: Some("svc".into()),
            claim: Some("card-42".into()),
            scratch_dir: Some(dir.join("scratch")),
            sandbox: sandboxed_stack(),
            ..WorkerTask::new("bot", crate::WORKER_KIND, "go", dir)
        };
        let outcome = run_until_launched(&worker, &task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );
        let recorded = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let fs = recorded.last().expect("a composed policy").fs.clone();
        let codex_home = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .next_back()
            .unwrap_or_default()
            .into();
        ConfinedRun { fs, codex_home }
    }

    /// A store over `store_file`.
    fn store_over(store_file: &Path) -> SessionStore {
        SessionStore::at(Some(store_file.to_path_buf()))
    }

    /// The conversation dir of `svc/bot/card-42` in the store at `store_file`.
    fn card_42_dir(store_file: &Path) -> PathBuf {
        store_over(store_file)
            .conversation_dir("svc/bot/card-42")
            .expect("a store with a path has a conversation dir")
    }

    #[test]
    fn a_run_without_a_session_key_gains_no_grant_and_no_rollouts_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let state = dir.path().join("state");
        // The baseline is the same keyed task over a pathless store, which grants nothing.
        let baseline = confined_run(dir.path(), SessionStore::at(None), Some("@{run:thread}"));
        let keyless = confined_run(
            dir.path(),
            store_over(&state.join("codex-sessions.json")),
            None,
        );
        assert_eq!(keyless.fs, baseline.fs);
        assert!(!state.join(crate::ROLLOUTS_DIR).exists());
    }

    #[test]
    fn a_keyed_run_is_granted_its_own_conversation_dir_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let store_file = dir.path().join("state/codex-sessions.json");
        let run = confined_run(dir.path(), store_over(&store_file), Some("@{run:thread}"));
        let conversation = card_42_dir(&store_file);
        assert!(conversation.is_dir(), "the conversation dir was made");
        let rollouts = dir.path().join("state").join(crate::ROLLOUTS_DIR);
        let under_rollouts: Vec<_> = run
            .fs
            .iter()
            .filter(|(path, _)| path.starts_with(&rollouts))
            .collect();
        assert_eq!(
            under_rollouts,
            [&(conversation, FsMode::ReadWrite)],
            "{:?}",
            run.fs
        );
    }

    #[test]
    fn a_keyed_run_whose_conversation_dir_cannot_be_made_starts_cold_with_no_grant() {
        let dir = tempfile::TempDir::new().unwrap();
        let blocker = dir.path().join("state");
        std::fs::write(&blocker, "not a dir").unwrap();
        let baseline = confined_run(dir.path(), SessionStore::at(None), Some("@{run:thread}"));
        let keyed = confined_run(
            dir.path(),
            store_over(&blocker.join("codex-sessions.json")),
            Some("@{run:thread}"),
        );
        assert_eq!(keyed.fs, baseline.fs, "no extra entry");
        assert_eq!(
            keyed.codex_home,
            dir.path().join("scratch").join(crate::SKILL_STAGING_SUBDIR),
            "the run home, not a keyed one"
        );
    }

    #[test]
    fn a_conversation_that_cannot_be_kept_starts_cold_and_keeps_the_stored_id() {
        // The store file is readable and holds an id for the key, but `codex-rollouts`
        // cannot be made. A resume could only miss in the run home, and recording this
        // run's id, whose rollout lands in scratch, would strand the conversation once the
        // fault clears.
        let dir = tempfile::TempDir::new().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let store_file = state.join("codex-sessions.json");
        store_over(&store_file).record("svc/bot/card-42", "old-thread");
        std::fs::write(state.join(crate::ROLLOUTS_DIR), "not a dir").unwrap();

        let log = dir.path().join("args.log");
        let (_stub_dir, stub) = shell_stub(&format!(
            "echo \"$*\" >> '{}'\nprintf '%s\\n' '{THREAD_STARTED}' '{TURN_COMPLETED}'",
            log.display()
        ));
        let configs = BTreeMap::from([(
            "bot".to_owned(),
            CodexAgentConfig {
                session: Some("@{run:thread}".to_owned()),
                ..CodexAgentConfig::default()
            },
        )]);
        let worker = CodexWorker::with_program(
            stub.to_string_lossy().into_owned(),
            ChildProcessGroups::new(),
            configs,
            store_over(&store_file),
        );
        let task = WorkerTask {
            run_token: "run-unkept".into(),
            service_name: Some("svc".into()),
            claim: Some("card-42".into()),
            scratch_dir: Some(dir.path().join("scratch")),
            ..WorkerTask::new("bot", crate::WORKER_KIND, "go", dir.path())
        };
        let outcome = run_until_launched(&worker, &task);
        assert!(
            matches!(outcome, RunOutcome::Finished { .. }),
            "{outcome:?}"
        );

        let spawns = std::fs::read_to_string(&log).unwrap();
        assert_eq!(spawns.lines().count(), 1, "a single spawn: {spawns}");
        assert!(!spawns.contains(" resume "), "no resume is tried: {spawns}");
        assert_eq!(
            store_over(&store_file).get("svc/bot/card-42").as_deref(),
            Some("old-thread"),
            "the stored id is left alone"
        );
    }

    #[test]
    fn a_keyed_runs_codex_home_is_the_conversations_own() {
        let dir = tempfile::TempDir::new().unwrap();
        let store_file = dir.path().join("state/codex-sessions.json");
        let run = confined_run(dir.path(), store_over(&store_file), Some("@{run:thread}"));
        let digest = afkd_lang::stdcore::hash::sha256_text("svc/bot/card-42");
        assert_eq!(
            run.codex_home,
            dir.path()
                .join("scratch")
                .join(crate::SKILL_STAGING_SUBDIR)
                .join("conversations")
                .join(digest)
        );
        assert_eq!(
            run.codex_home.join("sessions").canonicalize().unwrap(),
            card_42_dir(&store_file).canonicalize().unwrap()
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
    fn agent_events_write_nothing_and_a_non_json_line_passes_through_verbatim() {
        // With a capture installed, a `--json` stdout event (the thread and turn frames, a
        // started command, the agent's message) writes nothing to it: what the agent said
        // and did is the trace's, and the events still reach it. A line the CLI wrote that
        // is not JSON is streamed as it came, source-tagged, in order (per line, not
        // buffered to exit); stderr is streamed raw with the `:err` tag; and the terminal
        // turn still classifies `Finished`. The agent message is the adversarial one —
        // multi-line, wide/unicode, brace-bearing — and none of it reaches the log.
        use afkd_engine::trace::{NodeKind, TraceEvent, TraceHandle};

        let (dir, script) = shell_stub(&format!(
            "printf '%s\\n' '{THREAD_STARTED}' '{ITEM_STARTED}' 'warning: ✗ 日本 retrying' '{ITEM_COMPLETED_PROSE}' '{TURN_COMPLETED}'\necho oops 1>&2"
        ));
        let worker = worker_at(&script);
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
            ..WorkerTask::new("selfdev_critic", crate::WORKER_KIND, "go", dir.path())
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
            vec!["[svc] [selfdev_critic] warning: ✗ 日本 retrying\n".to_owned()],
            "only the line that is not an event is written: {seen:?}"
        );
        // What the events said and did reached the trace instead.
        let events = rec.0.lock().unwrap_or_else(PoisonError::into_inner).clone();
        assert!(
            events.contains(&TraceEvent::Said {
                parent: Some(7),
                text: "デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added".to_owned(),
            }),
            "{events:?}"
        );
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                TraceEvent::Opened { node, .. }
                    if node.kind == NodeKind::Tool && node.detail == "bash -lc ls"
            )),
            "{events:?}"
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

        let (dir, script) = shell_stub(&format!(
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
        let agent_id = handle.opened(None, NodeKind::Agent, "planner".into(), String::new());
        let task = WorkerTask {
            run_token: "run-trace".into(),
            trace: Some(handle.clone()),
            trace_parent: Some(agent_id),
            ..WorkerTask::new("planner", crate::WORKER_KIND, "go", dir.path())
        };

        let outcome = run_until_launched(&worker, &task);
        handle.closed(agent_id, NodeStatus::Ok, 0, None, None, None, None);
        assert!(matches!(outcome, RunOutcome::Finished { .. }));

        let events = rec.0.lock().unwrap_or_else(PoisonError::into_inner);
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

    /// `list[Bad_File]` with `Bad_File :: struct { path: str, lines: map[str, int] }`: a map
    /// inside a list, the position the strict schema writes as pairs.
    fn bad_files() -> ReplyShape {
        use afkd_lang::{ReplyStruct, Shape, ShapeField};
        let field = |name: &str, shape| ShapeField {
            name: name.into(),
            shape,
            description: None,
        };
        ReplyShape {
            shown: "list[Bad_File]".into(),
            root: Shape::List(Box::new(Shape::Struct(0))),
            structs: vec![ReplyStruct {
                name: "Bad_File".into(),
                def: "Bad_File".into(),
                fields: vec![
                    field("path", Shape::String),
                    field(
                        "lines",
                        Shape::Map(Box::new(Shape::String), Box::new(Shape::Int)),
                    ),
                ],
                description: None,
            }],
            enums: Vec::new(),
        }
    }

    #[test]
    fn a_typed_agent_hands_codex_the_strict_schema_file_and_reads_the_pairs_back() {
        // The stub copies the file `--output-schema` names, then answers in the strict
        // form, a map as key and value pairs, with wide text in a key and a path.
        let (dir, script) = shell_stub("");
        let seen = dir.path().join("seen-schema.json");
        let reply = r#"{"value":[{"path":"src/日本.rs","lines":[{"key":"日本","value":7},{"key":"ünï","value":-1}]}]}"#;
        let message = serde_json::json!({
            "type": "item.completed",
            "item": {"id": "item_3", "type": "agent_message", "text": reply},
        });
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprev=\nfor a; do\n  if [ \"$prev\" = --output-schema ]; then cp \"$a\" '{}'; fi\n  prev=\"$a\"\ndone\nprintf '%s\\n' '{THREAD_STARTED}' '{message}' '{TURN_COMPLETED}'\n",
                seen.display()
            ),
        )
        .unwrap();
        let worker = worker_at(&script);
        let scratch = tempfile::TempDir::new().unwrap();
        let task = WorkerTask {
            scratch_dir: Some(scratch.path().to_path_buf()),
            reply: Some(bad_files()),
            ..WorkerTask::new(
                "finder",
                crate::WORKER_KIND,
                "find the invalid files",
                dir.path(),
            )
        };
        let outcome = run_until_launched(&worker, &task);
        let RunOutcome::Finished { text, .. } = outcome else {
            panic!("finished: {outcome:?}");
        };
        let unpaired: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            unpaired,
            serde_json::json!({"value": [{"path": "src/日本.rs", "lines": {"日本": 7, "ünï": -1}}]}),
            "the pairs fold back into an object"
        );
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).unwrap()).unwrap();
        assert_eq!(
            written,
            bad_files().schema(SchemaForm::Strict),
            "the strict schema"
        );
        // The file sits in the run's codex home, named by its content, and the temporary
        // file it was written as is gone.
        let schemas: Vec<PathBuf> =
            std::fs::read_dir(scratch.path().join(crate::SKILL_STAGING_SUBDIR))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.to_string_lossy().contains("reply-schema-"))
                .collect();
        assert_eq!(schemas.len(), 1, "{schemas:?}");
        assert_eq!(
            schemas[0].extension().and_then(|e| e.to_str()),
            Some("json"),
            "{schemas:?}"
        );
    }

    #[test]
    fn typed_reply_reads_prose_and_json() {
        // JSON is unpaired, prose is a reply in text instead of the type, and text that
        // opens as JSON but breaks off is left for the engine's decode to report. The usage
        // and the session ride along either way.
        let finished = |text: &str| RunOutcome::Finished {
            turns: Some(1),
            cost: None,
            tokens: Some(24_885),
            text: text.into(),
            session: Some("019a-thread".into()),
            fields: BTreeMap::new(),
        };
        let unfit = |text: &str| RunOutcome::Unfit {
            turns: Some(1),
            cost: None,
            tokens: Some(24_885),
            session: Some("019a-thread".into()),
            text: Some(text.into()),
        };
        let prose = "Here are the invalid files: src/日本.rs and ünï.rs\n\nBoth \"look\" stale.";
        let cases = [
            (
                finished(
                    r#"{"value":[{"path":"src/日本.rs","lines":[{"key":"日本","value":7}]}]}"#,
                ),
                finished(r#"{"value":[{"lines":{"日本":7},"path":"src/日本.rs"}]}"#),
            ),
            (finished(prose), unfit(prose)),
            (finished(""), unfit("")),
            (finished("  \n"), unfit("  \n")),
            (finished(r#"{"value": ["#), finished(r#"{"value": ["#)),
            (finished(r#"  [{"path":"#), finished(r#"  [{"path":"#)),
            (finished("42"), finished("42")),
            (RunOutcome::no_reply(), RunOutcome::no_reply()),
            (RunOutcome::Unfinished, RunOutcome::Unfinished),
        ];
        for (outcome, expected) in cases {
            let shown = format!("{outcome:?}");
            assert_eq!(typed_reply(&bad_files(), outcome), expected, "{shown}");
        }
    }

    #[test]
    fn a_reply_schema_that_cannot_be_written_fails_the_send() {
        // A scratch dir that is a file: the codex home under it cannot be made, so the
        // schema has nowhere to go and the CLI never runs without it.
        let (dir, script) = shell_stub("touch ran");
        let worker = worker_at(&script);
        let blocked = dir.path().join("scratch-is-a-file");
        std::fs::write(&blocked, "").unwrap();
        let task = WorkerTask {
            scratch_dir: Some(blocked.clone()),
            reply: Some(bad_files()),
            ..WorkerTask::new("finder", crate::WORKER_KIND, "go", dir.path())
        };
        let err = worker.run(&task).expect_err("the send fails");
        let message = err.to_string();
        let path = blocked.join(crate::SKILL_STAGING_SUBDIR);
        assert!(
            message.starts_with(&format!(
                "could not write the reply schema to {}/reply-schema-",
                path.display()
            )),
            "{message}"
        );
        assert!(!dir.path().join("ran").exists(), "codex never ran");
        // No home at all, from a task with no scratch dir.
        let homeless = WorkerTask {
            reply: Some(bad_files()),
            ..WorkerTask::new("finder", crate::WORKER_KIND, "go", dir.path())
        };
        assert_eq!(
            worker
                .run(&homeless)
                .expect_err("the send fails")
                .to_string(),
            "could not write the reply schema: the run has no scratch dir"
        );
    }
}
