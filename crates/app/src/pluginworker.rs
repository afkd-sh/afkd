//! The **worker protocol** (ADR-0082 §5): run one agent step through an installed
//! plugin's executable, behind the same `dyn Worker` the compiled-in providers sit
//! behind.
//!
//! One child per task, as `crates/claude` and `crates/codex` behave (§7). Per task:
//! spawn the manifest's `exec` through the **one** spawn chokepoint, write the task as a
//! single JSON line to its stdin, read one outcome envelope from its stdout, tee its
//! stderr into the service log, and map the envelope onto [`RunOutcome`].
//!
//! ```text
//! → {"call":"run","proto":2,"task":{…},"settings":{…}}
//! ← {"outcome":"finished","proto":2,"turns":3,"cost":0.125,"tokens":45012,
//!      "text":"LGTM","fields":{"score":4}}
//! ```
//!
//! Its two halves (lang-v2 §9.3):
//!
//! - the request's `settings` are the agent's own keys typed as an action's arguments
//!   are, each manifest default filled in, and afkd's common agent keys (`timeout`,
//!   `skills`, `session`) never cross; `task.worker_kind` is the kind as the manifest
//!   names it, never afkd's `<install>.<kind>` routing key;
//! - a `finished` envelope may carry `text`, the reply's `text`, and `fields`, an object
//!   holding the manifest's `[[kind.reply]]` fields. Each declared field is read as its
//!   declared type: one left out reads as its type's zero, one of the wrong type is a
//!   malformed envelope, and an undeclared member is ignored.
//!
//! A reply's `ok`, `duration` and `error` stay afkd's, as they are for the compiled-in
//! kinds: `ok` is "it finished", `duration` the span afkd measured, and `error` afkd's own
//! words for why it did not.
//!
//! **What stays afkd's, and never moves into the plugin:**
//!
//! - *The timeout.* Core-guaranteed by ADR-0006 OQ1 and enforced by the engine:
//!   `Interpreter::run_within_deadline` races this `run` against the agent's deadline
//!   and, on expiry, ends the `run_token` process group and returns
//!   [`RunOutcome::CutShort`] whatever this worker later says. Accepting `cut_short` on
//!   the wire (below) does not move that: the plugin may *classify* a run it abandoned,
//!   it can never *enforce* the bound.
//! - *The process-group kill*, on the same terms — which is why the spawn goes through
//!   [`ChildProcessGroups::spawn_in_group`] with the task's own token and stack, so
//!   confinement wraps the plugin and everything it forks, and a sandboxed service on a
//!   host with no backend still fails closed (ADR-0011 §5, ADR-0082 §5).
//! - *The prompt and the scratch dir.* The plugin receives them; it does not compose
//!   them.
//!
//! **Six of `WorkerTask`'s eighteen fields do not cross** (§5's table), each with a
//! disposition rather than a gap: `sandbox` and `sandbox_context` are inputs to afkd's
//! own composition at the chokepoint; `log_capture` is a live sink handle afkd itself
//! tees the child's stderr into; and `trace`, `trace_parent` and `inbox` are live
//! in-process handles with no data form, explicitly out of the first cut — a plugin
//! worker projects no tool nodes and receives no mid-run message.
//!
//! **stdout is protocol; stderr is the debug channel** (§6). A plugin that prints a
//! diagnostic to stderr is legible in the service log; one that prints it to stdout has
//! written a malformed envelope, and is told so by name.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use serde::{Deserialize, Serialize};

use afkd_engine::log::LogStream;
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_lang::schema::ValueType;
use afkd_lang::{Entries, Float, Value};
use afkd_system::{drain_capturing, source_prefix, ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::pluginaction;
use crate::plugins::PluginKind;
use crate::proto::MAX_LINE;

/// The one call this protocol makes. A worker child is task-scoped, so there is no
/// `hello` to carry the settings ahead of it — they ride beside the task.
const CALL: &str = "run";

/// A worker backed by an installed plugin's executable.
///
/// Shaped after [`CodexWorker`](afkd_codex::CodexWorker): one shared worker for every
/// service, per-agent configuration keyed by agent name, no per-service state, and one
/// child per task.
pub(crate) struct PluginWorker {
    /// The plugin providing this kind — named in every sentence this worker composes, so
    /// an operator knows which directory to open.
    plugin: String,
    /// The worker kind as the manifest names it — what the request's `worker_kind` says.
    kind: String,
    /// The plugin protocol its manifest declares, which the request and the envelope
    /// speak.
    proto: u32,
    /// The reply fields beyond the core ones the manifest declares for the kind, by name.
    reply: BTreeMap<String, ValueType>,
    /// The program to spawn, already resolved against the plugin's directory.
    exec: PathBuf,
    /// Each agent's validated settings block, lowered to JSON once at construction so a
    /// task costs no conversion. An agent absent here (only reachable in a narrow test;
    /// the wiring registers every agent of the kind) runs with an empty object.
    settings: BTreeMap<String, serde_json::Value>,
    process_groups: Arc<ChildProcessGroups>,
}

impl PluginWorker {
    /// The worker for `decl`'s kind, with `settings` already lowered per agent name.
    pub(crate) fn new(
        decl: &PluginKind,
        settings: BTreeMap<String, serde_json::Value>,
        process_groups: Arc<ChildProcessGroups>,
    ) -> Self {
        let reply = decl
            .schema
            .workers
            .get(&decl.kind)
            .map(|kind| kind.reply.clone())
            .unwrap_or_default();
        Self {
            plugin: decl.plugin.clone(),
            kind: decl.kind.clone(),
            proto: decl.proto,
            reply,
            exec: decl.exec.clone(),
            settings,
            process_groups,
        }
    }

    /// The operator-facing sentence for one failure shape, leading with the kind and the
    /// plugin that provides it.
    ///
    /// Every shape lands here as a [`WorkerError::Unavailable`] — the variant whose own
    /// doc makes its `String` "the whole operator-facing sentence, composed by the wiring
    /// layer". The interpreter renders it as `agent 'bot' did not finish its run: …` and
    /// narrates `[ERR] … (no reply)`: a fault, never a success and never a panic.
    fn fault(&self, problem: impl std::fmt::Display) -> WorkerError {
        WorkerError::Unavailable(format!(
            "worker kind `{}` is provided by plugin `{}`: {problem}",
            self.kind, self.plugin
        ))
    }

    /// The declared reply fields of a `finished` envelope's `fields`, each read as its
    /// declared type: absent is its type's zero, the wrong type a fault naming it, and a
    /// member the manifest does not declare is ignored (§6's tolerance rule).
    fn reply_fields(
        &self,
        reported: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<BTreeMap<String, Value>, WorkerError> {
        let mut fields = BTreeMap::new();
        for (name, ty) in &self.reply {
            let value = match reported.get(name) {
                None => blank(ty),
                Some(json) => pluginaction::from_json(json, ty).ok_or_else(|| {
                    self.fault(format!(
                        "it wrote a malformed outcome envelope: it reported reply field \
                         `{name}` as {}, and its manifest declares it {}",
                        clipped(json),
                        pluginaction::spelled(ty)
                    ))
                })?,
            };
            fields.insert(name.clone(), value);
        }
        Ok(fields)
    }
}

/// What a reply field of type `ty` reads when it was not reported: its type's zero, as a
/// compiled-in reply's unreported `session` is `""` and its `turns` 0.
///
/// A reply field is a scalar, a list or a map (the manifest refuses an `enum`), so the
/// last arm is unreachable and only keeps this total.
fn blank(ty: &ValueType) -> Value {
    match ty {
        ValueType::Int { .. } => Value::Int(0),
        ValueType::Float => Value::Float(Float::from_int(0)),
        ValueType::Bool => Value::Bool(false),
        ValueType::Duration => Value::Duration(0),
        ValueType::List(_) => Value::List(Vec::new()),
        ValueType::Map(..) => Value::Map(Entries::new()),
        ValueType::Or(base, _) => blank(base),
        _ => Value::Str(String::new()),
    }
}

/// `json` as a fault quotes it, cut to a line an operator can read: a plugin may report
/// a whole document where a number belongs.
pub(crate) fn clipped(json: &serde_json::Value) -> String {
    const MAX: usize = 60;
    let text = json.to_string();
    match text.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text,
    }
}

impl Worker for PluginWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        // The chokepoint builds the `Command` from this spec (ADR-0008 §7, mechanism
        // (b)), exactly as the in-tree workers describe theirs: program, working dir,
        // structural dirs, env, and the duplex stdio this wire needs — stdin a pipe we
        // write and MUST close, stdout the reply, stderr the debug channel.
        let spec = SpawnSpec::new(&self.exec)
            .current_dir(&task.working_dir)
            // The engine-tracked granted dirs as STRUCTURAL spawn dirs (ADR-0008 §4): a
            // confining backend binds them read-write beside the working dir without
            // their being named in the policy.
            .granted_dirs(task.granted_dirs.clone())
            // Read-only islands inside that grant (ADR-0015 §6), carried blindly.
            .read_only_carveouts(task.read_only_carveouts.clone())
            .envs(task.extra_env.clone())
            // The run context the composer late-binds a `@{run:scratch_dir}` policy path
            // against (ADR-0011 §4.3) — from the run's `RunContext`, not this env.
            .sandbox_context(task.sandbox_context.clone())
            .stdio(SpawnStdio::PipedDuplex);

        // Spawn through the one shared chokepoint with the task's stack unchanged: the
        // plugin runs *inside* whatever confinement the service declared and cannot opt
        // out, and the tracked group under `run_token` is what lets the engine's deadline
        // reach this child (ADR-0082 §5).
        let (mut child, pgid) = self
            .process_groups
            .spawn_in_group(&task.run_token, &spec, &task.sandbox)
            .map_err(|err| {
                self.fault(format!(
                    "its executable {} could not be run: {err}",
                    self.exec.display()
                ))
            })?;

        // The drains start BEFORE the request is written. A resolved prompt can exceed a
        // pipe buffer, so a plugin that writes before it reads would wedge afkd against
        // its own unread stdout — and stderr needs its own thread for the same reason the
        // in-tree workers give it one: a child blocked mid-write to an unread stderr pipe
        // never reaches stdout EOF.
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();
        // The plugin's stderr is teed into the service log through the existing
        // `LogSink` with the `[<agent>:err]` source tag, exactly as an in-tree worker's
        // is (ADR-0027/0063). `None` headless ⇒ the drain still runs, nothing is written.
        let err_capture = task.log_capture.as_ref().map(|capture| {
            (
                Arc::clone(&capture.sink),
                source_prefix(&capture.prefix, &task.agent_name, LogStream::Stderr),
            )
        });
        let (tx, rx) = mpsc::channel();
        let reaper = thread::spawn(move || {
            let stderr_drain = thread::spawn(move || {
                if let Some(err) = stderr {
                    drain_capturing(
                        BufReader::new(err),
                        err_capture
                            .as_ref()
                            .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                        LogStream::Stderr,
                    );
                }
            });
            let reply = stdout.and_then(|out| read_reply(BufReader::new(out)));
            let _ = stderr_drain.join();
            let status = child.wait().ok();
            let _ = tx.send((reply, status));
        });

        // Now the request, and then the close: `PipedDuplex`'s documented obligation is
        // that the caller closes stdin, and a plugin that reads to EOF depends on it. A
        // write error is deliberately NOT raised — a child that exited early gives us
        // `EPIPE` here, and the envelope (or its absence) is the verdict that names what
        // actually happened.
        if let Some(mut stdin) = stdin {
            // Encoded through the control wire's own `to_line`: the product has one
            // protocol idiom and not two (ADR-0082 §6), and compact JSON with every
            // interior newline escaped is what makes a multi-line prompt one line.
            let empty = serde_json::Value::Object(serde_json::Map::new());
            let request = crate::proto::to_line(&RunRequest {
                call: CALL,
                proto: self.proto,
                task: TaskEnvelope::of(task, &self.kind),
                // An agent with no settings sends `{}`, never `null`: a plugin reading
                // `settings["model"]` gets a miss rather than a type error.
                settings: self.settings.get(&task.agent_name).unwrap_or(&empty),
            });
            let _ = stdin.write_all(request.as_bytes());
            let _ = stdin.write_all(b"\n");
            let _ = stdin.flush();
        }

        // Block on the reaper: the engine bounds this call against the agent's deadline
        // on a thread above us and, on expiry, ends our process group, which makes the
        // child exit and the reaper return.
        let (reply, status) = rx.recv().unwrap_or((None, None));
        let _ = reaper.join();
        self.process_groups.deregister(pgid);

        let Some(reply) = reply else {
            return Err(self.fault(format!(
                "{} without writing an outcome envelope",
                exit_note(status)
            )));
        };
        let envelope: OutcomeEnvelope = serde_json::from_str(&reply)
            .map_err(|err| self.fault(format!("it wrote a malformed outcome envelope: {err}")))?;
        if envelope.proto != self.proto {
            return Err(self.fault(format!(
                "it answered with plugin protocol {}; this afkd speaks {}",
                envelope.proto, self.proto
            )));
        }
        match envelope.outcome.as_str() {
            // The three metadata fields are `Some` only when the envelope confirmed them
            // — the envelope-verification rule `RunOutcome::Finished`'s own doc states, so
            // a plugin that reports no cost shows no cost rather than zero. The
            // protocol carries no conversation id, so a plugin kind's reply reads its
            // `session` empty.
            "finished" => Ok(RunOutcome::Finished {
                turns: envelope.turns,
                cost: envelope.cost,
                tokens: envelope.tokens,
                text: envelope.text,
                session: None,
                fields: self.reply_fields(&envelope.fields)?,
            }),
            "unfinished" => Ok(RunOutcome::Unfinished),
            "no_reply" => Ok(RunOutcome::NoReply),
            "cut_short" => Ok(RunOutcome::CutShort),
            // A tag from a newer plugin decodes rather than erroring (§6), and is then a
            // named fault quoting what it said: coercing an outcome we cannot read into a
            // success would be the one reading nobody can recover from.
            unknown => Err(self.fault(format!("it reported an unknown outcome `{unknown}`"))),
        }
    }

    fn blank_reply_fields(&self, _worker_kind: &str) -> BTreeMap<String, Value> {
        self.reply
            .iter()
            .map(|(name, ty)| (name.clone(), blank(ty)))
            .collect()
    }
}

/// Read the child's **first** stdout line — the reply — then drain the rest to EOF and
/// discard it.
///
/// `None` when the child wrote nothing at all, which is what makes "exited without
/// writing an envelope" a fault an early-exiting plugin actually gets. The first line is
/// read through a [`MAX_LINE`] cap, so a peer that sends an unbounded line with no
/// newline cannot make this buffer unboundedly (the control wire's own posture,
/// `crate::proto`) — an over-cap line is cut at the cap and therefore fails to decode.
///
/// Draining the remainder is deliberate: stdout is protocol, but a chatty plugin that
/// keeps writing *after* a good envelope is not punished for it, and the drain is what
/// lets it reach EOF rather than blocking on a full pipe forever.
fn read_reply(mut reader: impl BufRead) -> Option<String> {
    let mut line = Vec::new();
    let read = std::io::Read::take(reader.by_ref(), MAX_LINE as u64)
        .read_until(b'\n', &mut line)
        .ok()?;
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    (read > 0).then(|| String::from_utf8_lossy(&line).into_owned())
}

/// How the child ended, for the sentence that reports it wrote no envelope — the
/// operator's only clue about a plugin that produced nothing.
fn exit_note(status: Option<ExitStatus>) -> String {
    match status {
        Some(status) => match status.code() {
            Some(code) => format!("it exited with status {code}"),
            // No code means a signal ended it — the engine's own deadline kill reaching
            // a plugin that had not replied yet is exactly this row.
            None => format!("it was killed by signal {}", status.signal().unwrap_or(0)),
        },
        None => "it could not be reaped".to_string(),
    }
}

/// The one request line: the call, the protocol version, the task, and the agent's
/// settings block.
#[derive(Debug, Serialize)]
struct RunRequest<'a> {
    call: &'static str,
    proto: u32,
    task: TaskEnvelope<'a>,
    settings: &'a serde_json::Value,
}

/// The twelve [`WorkerTask`] fields that cross the pipe (ADR-0082 §5's table), borrowed
/// from the task so the prompt is never cloned.
///
/// The three optional fields serialize as `null` rather than being skipped, so a plugin
/// reading `task["thread"]` gets a value whether or not the run carries one.
#[derive(Debug, Serialize)]
struct TaskEnvelope<'a> {
    agent_name: &'a str,
    worker_kind: &'a str,
    prompt: &'a str,
    working_dir: String,
    run_token: &'a str,
    extra_env: &'a BTreeMap<String, String>,
    granted_dirs: Vec<String>,
    scratch_dir: Option<String>,
    read_only_carveouts: Vec<String>,
    skill_staging_dir: Option<String>,
    /// Wire spelling kept for the published plugins; manifest v2 (ADR-0083 steps 16–19)
    /// renames it.
    #[serde(rename = "thread")]
    claim: Option<&'a str>,
    service_name: Option<&'a str>,
}

impl<'a> TaskEnvelope<'a> {
    /// The crossing fields of `task`, run by worker kind `kind` as its manifest names it:
    /// the task's own `worker_kind` is afkd's routing key, `<install>.<kind>`, which is no
    /// name of the plugin's.
    fn of(task: &'a WorkerTask, kind: &'a str) -> Self {
        let path = |p: &std::path::Path| p.to_string_lossy().into_owned();
        Self {
            agent_name: &task.agent_name,
            worker_kind: kind,
            prompt: &task.prompt,
            working_dir: path(&task.working_dir),
            run_token: &task.run_token,
            extra_env: &task.extra_env,
            granted_dirs: task.granted_dirs.iter().map(|p| path(p)).collect(),
            scratch_dir: task.scratch_dir.as_deref().map(path),
            read_only_carveouts: task.read_only_carveouts.iter().map(|p| path(p)).collect(),
            skill_staging_dir: task.skill_staging_dir.as_deref().map(path),
            claim: task.claim.as_deref(),
            service_name: task.service_name.as_deref(),
        }
    }
}

/// The one reply line.
///
/// No `deny_unknown_fields`: §6's tolerance rule keeps a newer plugin's extra field from
/// becoming a fault, and `proto` is the one version gate. `proto` is **required** —
/// absent is a malformed envelope (a serde missing-field fault), present and different is
/// the distinct skew sentence, so the two are two faults rather than one.
#[derive(Debug, Deserialize)]
struct OutcomeEnvelope {
    proto: u32,
    /// [`RunOutcome`]'s four variants as the wire spells them —
    /// `finished`/`unfinished`/`no_reply`/`cut_short`. Kept as the **written string**
    /// rather than an enum with a `#[serde(other)]` catch-all, because a tag from a
    /// newer plugin must decode (§6 tolerates an unknown message) *and* be quotable in
    /// the fault that names it, and a catch-all variant discards what it caught.
    outcome: String,
    /// The number of agent turns, when the plugin reported it.
    #[serde(default)]
    turns: Option<u32>,
    /// The run cost in USD, when the plugin reported it.
    #[serde(default)]
    cost: Option<f64>,
    /// The total tokens consumed, when the plugin reported it.
    #[serde(default)]
    tokens: Option<u64>,
    /// The agent's final message — the reply's `text`; empty when left out.
    #[serde(default)]
    text: String,
    /// The manifest-declared reply fields, read by
    /// [`PluginWorker::reply_fields`].
    #[serde(default)]
    fields: serde_json::Map<String, serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    use afkd_config::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_engine::log::CapturedOutput;
    use afkd_engine::process::ProcessGroups;
    use afkd_engine::testutil::RecordingSink;

    use crate::plugins::Plugins;

    /// Plant a deliberately-broken `linear` plugin under a fresh root and return its
    /// declaration — the per-shape half of the failure-matrix table below.
    type PlantFn = dyn Fn(&std::path::Path) -> PluginKind;

    /// A manifest declaring the `bot` worker kind — a string, a duration and a `list` key,
    /// and no reply fields — whose `exec` is `bot`, the script each test writes into the
    /// same directory.
    const MANIFEST: &str = r#"
name = "linear"
version = "0.3.1"
proto = 2
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "bot"

[[kind]]
name = "bot"
role = "worker"

  [[kind.setting]]
  name = "model"
  type = "string"

  [[kind.setting]]
  name = "think_time"
  type = "duration"

  [[kind.setting]]
  name = "label"
  type = "list[string]"
"#;

    /// The routing key a lowered agent names [`MANIFEST`]'s kind by.
    const ROUTED: &str = "@local/linear.bot";

    /// A **realistic, adversarial** task: a multi-line unicode prompt carrying shell
    /// metacharacters, a working dir whose name has a space, two granted dirs with a
    /// read-only carve-out inside one, a populated environment, and both ADR-0067 ids
    /// present. Every one of the twelve crossing fields is non-default, so a dropped
    /// field cannot hide behind an empty default.
    fn adversarial_task(root: &std::path::Path) -> WorkerTask {
        let work = root.join("a work tree");
        std::fs::create_dir_all(&work).expect("mk the working dir");
        let mut task = WorkerTask::new(
            "bot",
            ROUTED,
            "デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added",
            &work,
        )
        .with_run_token("run-adversarial")
        .with_granted_dirs(vec![root.join("store"), root.join("worktrees")])
        .with_scratch_dir(Some(root.join("scratch")))
        .with_skill_staging_dir(Some(root.join("scratch").join("skills")))
        .with_claim(Some("linear:ENG-421".to_string()))
        .with_service_name(Some("cards".to_string()));
        // `extra_env` and `read_only_carveouts` have engine-internal builders, and this
        // crate must not widen them (the card's no-engine-change rule); the fields are
        // public, so the fixture sets them directly.
        task.extra_env = BTreeMap::from([
            (
                "AFKD_SCRATCH_DIR".to_string(),
                "/tmp/スクラッチ".to_string(),
            ),
            ("LINEAR_TOKEN".to_string(), "lin_api_abc123".to_string()),
        ]);
        task.read_only_carveouts = vec![root.join("store").join("hooks")];
        task
    }

    /// The plugin directory holding `body` as its executable, with the manifest that
    /// declares it — the fixture every case below builds its worker from.
    fn plugin_dir(tmp: &std::path::Path, body: &str) -> PluginKind {
        let dir = tmp.join("linear");
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), MANIFEST).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        kind_from(tmp)
    }

    /// The `bot` declaration discovered under `root` — the real discovery walk, so `exec`
    /// is resolved exactly as production resolves it.
    fn kind_from(root: &std::path::Path) -> PluginKind {
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        plugins
            .worker(ROUTED)
            .expect("the manifest declares it")
            .clone()
    }

    /// The worker over `decl`, with no per-agent settings and a fresh group adapter.
    fn worker(decl: &PluginKind) -> PluginWorker {
        PluginWorker::new(decl, BTreeMap::new(), ChildProcessGroups::new())
    }

    /// A `#!/bin/sh` plugin that answers `line` on stdout, ignoring its request.
    fn answering(line: &str) -> String {
        format!("#!/bin/sh\nprintf '%s\\n' '{line}'\n")
    }

    #[test]
    fn a_finished_envelope_carries_its_turns_cost_and_tokens() {
        // The metadata the `[OK]` narration line and the dashboard's usage counter
        // both read comes off the envelope intact — asserted as the whole value, so a
        // dropped or fabricated field fails.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(
            tmp.path(),
            &answering(r#"{"outcome":"finished","proto":2,"turns":3,"cost":0.125,"tokens":45012}"#),
        );
        let outcome = worker(&decl)
            .run(&adversarial_task(tmp.path()))
            .expect("the plugin answers");
        assert_eq!(
            outcome,
            RunOutcome::Finished {
                turns: Some(3),
                cost: Some(0.125),
                tokens: Some(45012),
                text: String::new(),
                session: None,
                fields: BTreeMap::new(),
            }
        );
    }

    #[test]
    fn an_envelope_without_metadata_is_finished_with_no_figures() {
        // An absent metadata field decodes as "the provider did not report it", not
        // as a zero — and the partial case separates the three fields one by one, so
        // "absent" cannot be an all-or-nothing accident.
        let tmp = tempfile::tempdir().expect("tempdir");
        let bare = plugin_dir(
            tmp.path(),
            &answering(r#"{"outcome":"finished","proto":2}"#),
        );
        assert_eq!(
            worker(&bare)
                .run(&adversarial_task(tmp.path()))
                .expect("the plugin answers"),
            RunOutcome::finished(),
            "no turns, no cost, no tokens — never zeros"
        );

        let partial = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(
            partial.path(),
            &answering(r#"{"outcome":"finished","proto":2,"tokens":45012}"#),
        );
        assert_eq!(
            worker(&decl)
                .run(&adversarial_task(partial.path()))
                .expect("the plugin answers"),
            RunOutcome::Finished {
                turns: None,
                cost: None,
                tokens: Some(45012),
                text: String::new(),
                session: None,
                fields: BTreeMap::new(),
            },
            "the one reported field is kept and the two absent ones stay absent"
        );
    }

    #[test]
    fn the_other_three_outcomes_map_to_their_variants() {
        // The wire carries all four of `RunOutcome`'s variants (ADR-0082 §5). Accepting
        // `cut_short` does not move the timeout into the plugin: the engine's deadline
        // runs independently and wins the race — which the deadline test below proves.
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, want) in [
            ("unfinished", RunOutcome::Unfinished),
            ("no_reply", RunOutcome::NoReply),
            ("cut_short", RunOutcome::CutShort),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per tag");
            let decl = plugin_dir(
                &root,
                &answering(&format!(r#"{{"outcome":"{tag}","proto":2}}"#)),
            );
            assert_eq!(
                worker(&decl)
                    .run(&adversarial_task(&root))
                    .expect("the plugin answers"),
                want,
                "`{tag}` must map to {want:?}"
            );
        }
    }

    #[test]
    fn the_plugin_receives_the_whole_task_on_stdin() {
        // All twelve crossing fields
        // arrive intact — including a multi-line wide-glyph prompt that a naive framing
        // would split — and NONE of the six that do not cross leaks (ADR-0082 §5).
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("request.json");
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 > '{}'\nprintf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                seen.display()
            ),
        );
        let task = adversarial_task(tmp.path());
        assert_eq!(
            worker(&decl).run(&task).expect("the plugin answers"),
            RunOutcome::finished()
        );

        let line = std::fs::read_to_string(&seen).expect("the plugin captured its request");
        assert!(
            !line.trim_end().contains('\n'),
            "the request is ONE line, whatever the prompt holds: {line}"
        );
        let request: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(request["call"], "run");
        assert_eq!(request["proto"], 2);
        let sent = &request["task"];
        assert_eq!(sent["agent_name"], "bot");
        // The kind as the manifest names it, never afkd's routing key.
        assert_eq!(sent["worker_kind"], "bot");
        assert_eq!(
            sent["prompt"], "デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added",
            "the multi-line unicode prompt crosses verbatim"
        );
        assert_eq!(
            sent["working_dir"],
            task.working_dir.to_string_lossy().into_owned()
        );
        assert_eq!(sent["run_token"], "run-adversarial");
        assert_eq!(sent["extra_env"]["AFKD_SCRATCH_DIR"], "/tmp/スクラッチ");
        assert_eq!(sent["extra_env"]["LINEAR_TOKEN"], "lin_api_abc123");
        assert_eq!(
            sent["granted_dirs"],
            serde_json::json!([
                tmp.path().join("store").to_string_lossy(),
                tmp.path().join("worktrees").to_string_lossy(),
            ])
        );
        assert_eq!(
            sent["scratch_dir"],
            tmp.path().join("scratch").to_string_lossy().into_owned()
        );
        assert_eq!(
            sent["read_only_carveouts"],
            serde_json::json!([tmp.path().join("store").join("hooks").to_string_lossy()])
        );
        assert_eq!(
            sent["skill_staging_dir"],
            tmp.path()
                .join("scratch")
                .join("skills")
                .to_string_lossy()
                .into_owned()
        );
        assert_eq!(sent["thread"], "linear:ENG-421");
        assert_eq!(sent["service_name"], "cards");
        assert_eq!(
            sent.as_object().expect("an object").len(),
            12,
            "twelve fields cross and no more: {sent}"
        );
        for absent in [
            "sandbox",
            "sandbox_context",
            "log_capture",
            "trace",
            "trace_parent",
            "inbox",
        ] {
            assert!(
                !line.contains(absent),
                "`{absent}` does not cross the pipe: {line}"
            );
        }
    }

    #[test]
    fn an_absent_optional_field_crosses_as_null() {
        // The floor of the envelope: a bare task still carries all twelve keys, so a
        // plugin reading `task["thread"]` gets a value in both cases rather than a
        // key that is sometimes there.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("request.json");
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 > '{}'\nprintf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                seen.display()
            ),
        );
        let task = WorkerTask::new("bot", ROUTED, "", tmp.path());
        assert_eq!(
            worker(&decl).run(&task).expect("the plugin answers"),
            RunOutcome::finished()
        );

        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).expect("captured"))
                .expect("valid JSON");
        let sent = &request["task"];
        for key in ["scratch_dir", "skill_staging_dir", "thread", "service_name"] {
            assert_eq!(
                sent[key],
                serde_json::Value::Null,
                "{key} is null, not absent"
            );
        }
        assert_eq!(sent["prompt"], "", "an empty prompt is still a prompt");
        assert_eq!(sent["granted_dirs"], serde_json::json!([]));
        assert_eq!(
            request["settings"],
            serde_json::json!({}),
            "an agent with no settings sends an empty object, not null"
        );
    }

    #[test]
    fn each_failure_shape_is_its_own_fault_naming_the_plugin() {
        // Six shapes, six distinct operator-facing sentences, each naming the kind
        // and the plugin — and not one of them an `Ok`, a panic, or a silent `NoReply`.
        let tmp = tempfile::tempdir().expect("tempdir");
        /// One row: the name a failure reports it by, how to plant the broken plugin
        /// under a fresh root, and the phrase its sentence must carry.
        type Shape = (&'static str, Box<PlantFn>, &'static str);
        let shapes: [Shape; 6] = [
            (
                "missing",
                // The manifest alone: nothing is ever written at `exec`.
                Box::new(|root| {
                    let dir = root.join("linear");
                    std::fs::create_dir_all(&dir).expect("mk the plugin dir");
                    std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), MANIFEST)
                        .expect("manifest");
                    kind_from(root)
                }),
                "could not be run",
            ),
            (
                "not-executable",
                Box::new(|root| {
                    let decl = plugin_dir(root, &answering(r#"{"outcome":"finished","proto":2}"#));
                    std::fs::set_permissions(&decl.exec, std::fs::Permissions::from_mode(0o644))
                        .expect("chmod 644");
                    decl
                }),
                "could not be run",
            ),
            (
                "no-envelope",
                Box::new(|root| plugin_dir(root, "#!/bin/sh\nexit 2\n")),
                "exited with status 2 without writing an outcome envelope",
            ),
            (
                "malformed",
                Box::new(|root| plugin_dir(root, &answering("not json at all"))),
                "wrote a malformed outcome envelope",
            ),
            (
                "unknown-tag",
                Box::new(|root| {
                    plugin_dir(root, &answering(r#"{"outcome":"ascended","proto":2}"#))
                }),
                "reported an unknown outcome `ascended`",
            ),
            (
                "skew",
                Box::new(|root| {
                    plugin_dir(root, &answering(r#"{"outcome":"finished","proto":99}"#))
                }),
                "answered with plugin protocol 99; this afkd speaks 2",
            ),
        ];

        let mut sentences: Vec<String> = Vec::new();
        for (name, build, needle) in shapes {
            let root = tmp.path().join(name);
            std::fs::create_dir_all(&root).expect("mk a root per shape");
            let decl = build(&root);
            match worker(&decl).run(&adversarial_task(&root)) {
                Err(WorkerError::Unavailable(sentence)) => {
                    assert!(
                        sentence.contains("plugin `linear`")
                            && sentence.contains("worker kind `bot`"),
                        "{name} does not name the kind and the plugin: {sentence}"
                    );
                    assert!(
                        sentence.contains(needle),
                        "{name} does not say what went wrong: {sentence}"
                    );
                    sentences.push(sentence);
                }
                Err(other) => panic!("{name} raised the wrong error: {other:?}"),
                Ok(outcome) => panic!("{name} must never report success, got {outcome:?}"),
            }
        }
        // Distinct, not merely present: six shapes that collapsed to one sentence would
        // leave the operator with nothing to act on.
        let distinct: std::collections::BTreeSet<&str> =
            sentences.iter().map(String::as_str).collect();
        assert_eq!(distinct.len(), 6, "the six shapes collide: {sentences:#?}");
    }

    #[test]
    fn an_envelope_without_a_proto_is_malformed_not_a_skew() {
        // The two version faults are two faults: an absent `proto` is a missing field on
        // a malformed envelope, a different one is the skew sentence. Collapsing them
        // would tell an author to bump a version they never wrote.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(tmp.path(), &answering(r#"{"outcome":"finished"}"#));
        match worker(&decl).run(&adversarial_task(tmp.path())) {
            Err(WorkerError::Unavailable(sentence)) => {
                assert!(
                    sentence.contains("malformed outcome envelope") && sentence.contains("proto"),
                    "the missing field is named: {sentence}"
                );
                assert!(
                    !sentence.contains("this afkd speaks"),
                    "an absent version is not a skew: {sentence}"
                );
            }
            other => panic!("expected a malformed-envelope fault, got {other:?}"),
        }
    }

    #[test]
    fn a_plugins_stderr_is_teed_to_the_service_log() {
        // Every physical line of a plugin's diagnostic reaches the service sink with
        // the `[<agent>:err]` source tag — and the negative control beside it, that the
        // envelope line on stdout never does, so stdout is proven NOT teed.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(
            tmp.path(),
            "#!/bin/sh\n\
             printf '%s\\n' 'Traceback (most recent call last):' \
             '  File \"bot.py\", line 12, in poll' '  RuntimeError: 認証に失敗しました' 1>&2\n\
             printf '%s\\n' '{\"outcome\":\"finished\",\"proto\":2}'\n",
        );
        let sink = Arc::new(RecordingSink::new());
        let task = adversarial_task(tmp.path()).with_log_capture(Some(CapturedOutput {
            sink: Arc::clone(&sink) as Arc<dyn afkd_engine::log::LogSink>,
            prefix: Arc::from(b"[cards] ".as_slice()),
            node: None,
        }));

        assert_eq!(
            worker(&decl).run(&task).expect("the plugin answers"),
            RunOutcome::finished(),
            "stderr is not protocol: a chatty plugin still finishes"
        );

        let logged = sink.texts().join("");
        for line in [
            "Traceback (most recent call last):",
            "  File \"bot.py\", line 12, in poll",
            "  RuntimeError: 認証に失敗しました",
        ] {
            assert!(
                logged.contains(&format!("[cards] [bot:err] {line}")),
                "the stderr line is teed with its source tag: {logged}"
            );
        }
        assert!(
            !logged.contains("outcome"),
            "the envelope is protocol, not log output: {logged}"
        );
    }

    #[test]
    fn the_spawn_carries_the_tasks_sandbox_stack_to_the_chokepoint() {
        // ADR-0082 §5's "the plugin cannot opt out": the task's confinement stack reaches
        // the one spawn chokepoint, so the backend wraps the plugin and everything it
        // forks. Observed at a recording confiner rather than asserted about the code.
        use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
        use afkd_sandbox::{ConfinementError, Confiner, FsMode, NetworkMode, ResolvedPolicy};
        use std::sync::Mutex;

        struct Recorder(Arc<Mutex<Vec<ResolvedPolicy>>>);
        impl Confiner for Recorder {
            fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                self.0
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(policy.clone());
                // Identity: the child is the plugin itself, so the rest of the protocol
                // runs unchanged and this test observes only the composition.
                Ok(LaunchPlan::identity())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(
            tmp.path(),
            &answering(r#"{"outcome":"finished","proto":2}"#),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let worker = PluginWorker::new(&decl, BTreeMap::new(), groups);

        // A single-element stack setting `network none` — composes to a real policy.
        let stack = SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            entry("network", Some(SettingsValue::Scalar("none".into())), None),
        ]))]);
        let task = adversarial_task(tmp.path()).with_sandbox(stack);
        assert_eq!(
            worker.run(&task).expect("the plugin answers"),
            RunOutcome::finished()
        );

        let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
        let composed = seen.last().expect("the confiner composed a policy");
        assert_eq!(
            composed.network,
            NetworkMode::None,
            "the task's own policy reached the chokepoint"
        );
        // ...composed with the spec's structural dirs (ADR-0011 §4.3): the working dir
        // and the task's granted dirs are read-write in the effective policy, which is
        // proof the whole stack — not just the program — crossed.
        assert!(composed
            .fs
            .contains(&(task.working_dir.clone(), FsMode::ReadWrite)));
        assert!(composed
            .fs
            .contains(&(tmp.path().join("store"), FsMode::ReadWrite)));
    }

    #[test]
    fn a_group_stop_reaches_the_plugins_child() {
        // The plugin is spawned through
        // the chokepoint into the `run_token` group, so the deadline's `kill_group` —
        // played here by the harness — reaches it. A worker that spawned its child
        // directly would map envelopes identically and still never be reachable.
        let tmp = tempfile::tempdir().expect("tempdir");
        // Reads its request, says nothing, and sleeps far past this test's budget: only a
        // group stop ends it.
        let decl = plugin_dir(tmp.path(), "#!/bin/sh\nhead -n 1 > /dev/null\nsleep 600\n");
        let groups = ChildProcessGroups::new();
        let worker = PluginWorker::new(&decl, BTreeMap::new(), Arc::clone(&groups));
        let task = adversarial_task(tmp.path()).with_run_token("run-dl");

        // A plain `thread::spawn` (not a scope) so a panic in the lane surfaces through
        // the channel timeout instead of hanging a scope's join.
        let (tx, rx) = mpsc::channel();
        let lane = thread::spawn(move || {
            let _ = tx.send(worker.run(&task));
        });

        // Play the deadline: the child needs a moment to be forked and registered, so
        // re-issue the stop until the run returns rather than betting on one shot.
        let started = Instant::now();
        let outcome = loop {
            groups.kill_group("run-dl");
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(outcome) => break outcome,
                Err(mpsc::RecvTimeoutError::Timeout) => assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "the group stop never reached the plugin: it is still running"
                ),
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("the worker lane died"),
            }
        };
        lane.join().expect("worker lane panicked");
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the run returned well inside the 600s the plugin would have slept"
        );

        // The child was stopped before it replied, so the run faults with the
        // no-envelope sentence. The engine, not this worker, maps its own expiry to
        // `CutShort` (ADR-0006 OQ1) — the e2e leg observes that half.
        match outcome {
            Err(WorkerError::Unavailable(sentence)) => assert!(
                sentence.contains("without writing an outcome envelope"),
                "{sentence}"
            ),
            other => panic!("expected a no-envelope fault, got {other:?}"),
        }
    }

    #[test]
    fn a_chatty_plugin_is_judged_on_its_first_line() {
        // stdout is protocol (§6), and the reply is the FIRST line: a plugin that keeps
        // writing after a good envelope is not punished for it — and the run does not
        // block on the unread remainder.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(
            tmp.path(),
            "#!/bin/sh\nprintf '%s\\n' '{\"outcome\":\"finished\",\"proto\":2,\"turns\":3}'\n\
             i=0\nwhile [ $i -lt 500 ]; do echo \"trailing chatter line $i\"; i=$((i+1)); done\n",
        );
        assert_eq!(
            worker(&decl)
                .run(&adversarial_task(tmp.path()))
                .expect("the plugin answers"),
            RunOutcome::Finished {
                turns: Some(3),
                cost: None,
                tokens: None,
                text: String::new(),
                session: None,
                fields: BTreeMap::new(),
            }
        );
    }

    #[test]
    fn an_over_cap_line_is_a_malformed_envelope_not_an_unbounded_read() {
        // The memory-exhaustion posture `crate::proto` documents, at this wire: a reply
        // far past `MAX_LINE` is cut at the cap and therefore fails to decode, rather
        // than being buffered whole.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(
            tmp.path(),
            // One JSON object whose `pad` string runs to ~1 MiB, all on one line.
            "#!/bin/sh\nprintf '{\"outcome\":\"finished\",\"proto\":2,\"pad\":\"'\n\
             i=0\nwhile [ $i -lt 16384 ]; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; \
             i=$((i+1)); done\nprintf '\"}\\n'\n",
        );
        match worker(&decl).run(&adversarial_task(tmp.path())) {
            Err(WorkerError::Unavailable(sentence)) => assert!(
                sentence.contains("malformed outcome envelope"),
                "an over-cap line is malformed: {sentence}"
            ),
            other => panic!("expected a malformed-envelope fault, got {other:?}"),
        }
    }

    #[test]
    fn an_agents_settings_reach_the_plugin_beside_the_task() {
        // The agent's settings, as the wiring typed them, ride beside the task verbatim.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("request.json");
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 > '{}'\nprintf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                seen.display()
            ),
        );
        let settings = serde_json::json!({"model": "fast — 速い", "label": ["ünï"]});
        let worker = PluginWorker::new(
            &decl,
            BTreeMap::from([("bot".to_string(), settings.clone())]),
            ChildProcessGroups::new(),
        );
        assert_eq!(
            worker
                .run(&adversarial_task(tmp.path()))
                .expect("the plugin answers"),
            RunOutcome::finished()
        );
        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).expect("captured"))
                .expect("valid JSON");
        assert_eq!(request["settings"], settings);
    }

    /// A proto 2 manifest whose main kind `echoer` is a worker replying six fields beyond
    /// the core ones, one of each type a reply field may take.
    const MANIFEST_V2: &str = r#"
name = "@test/echoer"
version = "0.1.0"
proto = 2
shape = "provider"
source = "https://github.com/example/afkd-echoer"
exec = "bot"

[[kind]]
name = "echoer"
role = "worker"
main = true

  [[kind.setting]]
  name = "model"
  type = "string"

  [[kind.reply]]
  name = "verdict"
  type = "string"

  [[kind.reply]]
  name = "score"
  type = "int"

  [[kind.reply]]
  name = "confidence"
  type = "float"

  [[kind.reply]]
  name = "blocking"
  type = "bool"

  [[kind.reply]]
  name = "spent"
  type = "duration"

  [[kind.reply]]
  name = "tags"
  type = "list[string]"

  [[kind.reply]]
  name = "lines"
  type = "map[int]"
"#;

    /// [`MANIFEST_V2`] installed as `@test/echoer` under `root`, `body` its executable, and
    /// its worker kind as the registry holds it — by `<install>.<kind>`.
    fn v2_plugin_dir(root: &std::path::Path, body: &str) -> PluginKind {
        let dir = root.join("@test").join("echoer");
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), MANIFEST_V2).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        plugins
            .worker("@test/echoer.echoer")
            .expect("the manifest declares it")
            .clone()
    }

    /// The adversarial task, routed as a proto 2 agent's is.
    fn v2_task(root: &std::path::Path) -> WorkerTask {
        let mut task = adversarial_task(root);
        task.worker_kind = "@test/echoer.echoer".to_string();
        task
    }

    /// Every declared reply field of [`MANIFEST_V2`] at `fields`' value, or its zero.
    fn v2_fields(fields: &[(&str, Value)]) -> BTreeMap<String, Value> {
        let mut all = BTreeMap::from([
            ("verdict".to_string(), Value::Str(String::new())),
            ("score".to_string(), Value::Int(0)),
            ("confidence".to_string(), Value::Float(Float::from_int(0))),
            ("blocking".to_string(), Value::Bool(false)),
            ("spent".to_string(), Value::Duration(0)),
            ("tags".to_string(), Value::List(Vec::new())),
            ("lines".to_string(), Value::Map(Entries::new())),
        ]);
        for (name, value) in fields {
            all.insert(name.to_string(), value.clone());
        }
        all
    }

    #[test]
    fn a_proto_2_finished_envelope_carries_its_text_and_typed_reply_fields() {
        // The reply half of the proto 2 wire: `text` verbatim — multi-line, wide glyphs,
        // quotes — and each declared field typed as the manifest declares it, a duration
        // as its milliseconds and a map with a wide-glyph key; the two left out read as
        // their zero, and an undeclared member is ignored rather than refused.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = v2_plugin_dir(
            tmp.path(),
            &answering(
                r#"{"outcome":"finished","proto":2,"turns":2,"text":"LGTM — デプロイ ok\n  \"quoted\" second line","fields":{"verdict":"approve","score":-4,"confidence":0.875,"spent":90000,"tags":["ünï","日本"],"lines":{"src/デプロイ.rs":12},"extra":{"nested":true}}}"#,
            ),
        );
        assert_eq!(
            worker(&decl)
                .run(&v2_task(tmp.path()))
                .expect("the plugin answers"),
            RunOutcome::Finished {
                turns: Some(2),
                cost: None,
                tokens: None,
                text: "LGTM — デプロイ ok\n  \"quoted\" second line".to_string(),
                session: None,
                fields: v2_fields(&[
                    ("verdict", Value::Str("approve".into())),
                    ("score", Value::Int(-4)),
                    (
                        "confidence",
                        Value::Float(Float::new(0.875).expect("finite")),
                    ),
                    ("spent", Value::Duration(90_000)),
                    (
                        "tags",
                        Value::List(vec![Value::Str("ünï".into()), Value::Str("日本".into())]),
                    ),
                    (
                        "lines",
                        Value::Map(Entries::from([(
                            "src/デプロイ.rs".to_string(),
                            Value::Int(12),
                        )])),
                    ),
                ]),
            }
        );

        // The floor: a bare envelope is every declared field at its zero and no text.
        let bare = tempfile::tempdir().expect("tempdir");
        let decl = v2_plugin_dir(
            bare.path(),
            &answering(r#"{"outcome":"finished","proto":2}"#),
        );
        assert_eq!(
            worker(&decl)
                .run(&v2_task(bare.path()))
                .expect("the plugin answers"),
            RunOutcome::Finished {
                turns: None,
                cost: None,
                tokens: None,
                text: String::new(),
                session: None,
                fields: v2_fields(&[]),
            }
        );
    }

    #[test]
    fn a_reply_field_of_the_wrong_type_is_a_malformed_envelope_naming_it() {
        // Never a silent coercion: a string where an int belongs, a fraction, an int out
        // of an int's range, a list holding a non-string, a negative duration, a bool
        // spelled as text — and a whole document where a number belongs, which the fault
        // quotes cut short.
        let long = "x".repeat(500);
        let cases = [
            ("score", r#""4""#.to_string(), "int"),
            ("score", "4.5".to_string(), "int"),
            ("score", "18446744073709551615".to_string(), "int"),
            ("tags", r#"["ok",3]"#.to_string(), "list[string]"),
            ("spent", "-1".to_string(), "duration"),
            ("blocking", r#""true""#.to_string(), "bool"),
            ("score", format!(r#"{{"pad":"{long}"}}"#), "int"),
        ];
        for (at, (field, json, declared)) in cases.into_iter().enumerate() {
            let root = tempfile::tempdir().expect("tempdir");
            let decl = v2_plugin_dir(
                root.path(),
                &answering(&format!(
                    r#"{{"outcome":"finished","proto":2,"text":"fine","fields":{{"{field}":{json}}}}}"#
                )),
            );
            match worker(&decl).run(&v2_task(root.path())) {
                Err(WorkerError::Unavailable(sentence)) => {
                    assert!(
                        sentence.starts_with(
                            "worker kind `echoer` is provided by plugin `@test/echoer`: \
                             it wrote a malformed outcome envelope: "
                        ),
                        "case {at}: {sentence}"
                    );
                    assert!(
                        sentence.contains(&format!("reply field `{field}`"))
                            && sentence.ends_with(&format!("its manifest declares it {declared}")),
                        "case {at} names the field and its type: {sentence}"
                    );
                    assert!(
                        sentence.chars().count() < 260,
                        "case {at} quotes a clipped value: {sentence}"
                    );
                }
                other => panic!("case {at} must be a malformed envelope, got {other:?}"),
            }
        }
    }

    #[test]
    fn text_and_fields_beside_an_outcome_that_did_not_finish_are_not_read() {
        // A reply's text and fields are a finished run's: beside `unfinished` they are not
        // even read, so a field of the wrong type there is no fault.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = v2_plugin_dir(
            tmp.path(),
            &answering(
                r#"{"outcome":"unfinished","proto":2,"text":"partial","fields":{"score":"x"}}"#,
            ),
        );
        assert_eq!(
            worker(&decl)
                .run(&v2_task(tmp.path()))
                .expect("the plugin answers"),
            RunOutcome::Unfinished
        );
    }

    #[test]
    fn a_proto_2_request_names_the_kind_as_its_manifest_does() {
        // afkd routes a proto 2 kind as `<install>.<kind>`, which is no name of the
        // plugin's: the request carries the manifest's own `echoer`, as an action's `call`
        // carries the action's own name.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("request.json");
        let decl = v2_plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 > '{}'\nprintf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                seen.display()
            ),
        );
        worker(&decl)
            .run(&v2_task(tmp.path()))
            .expect("the plugin answers");
        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).expect("captured"))
                .expect("valid JSON");
        assert_eq!(request["proto"], 2);
        assert_eq!(request["task"]["worker_kind"], "echoer");
    }

    #[test]
    fn a_send_that_did_not_finish_reads_every_declared_field_at_its_zero() {
        // What the engine reads for a failed send's extra fields: every one the manifest
        // declares, at its type's zero — and nothing for a kind that declares none.
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = v2_plugin_dir(tmp.path(), &answering("{}"));
        assert_eq!(
            worker(&decl).blank_reply_fields("@test/echoer.echoer"),
            v2_fields(&[])
        );
        let bare = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(bare.path(), &answering("{}"));
        assert!(worker(&decl).blank_reply_fields(ROUTED).is_empty());
    }

    /// One `KEY value? block?` settings statement, at line 0.
    fn entry(
        key: &str,
        value: Option<SettingsValue>,
        block: Option<SettingsTree>,
    ) -> SettingsEntry {
        SettingsEntry {
            key: key.to_string(),
            line: 0,
            value,
            block,
        }
    }
}
