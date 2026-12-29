//! The worker protocol: runs one agent step through an installed plugin's executable, behind
//! the same `dyn Worker` as the compiled-in providers. One child per task, spawned through the
//! one chokepoint with the task's token and sandbox stack, so confinement wraps the plugin and
//! everything it forks; the task goes in as one JSON line and one outcome envelope comes out:
//!
//! ```text
//! → {"call":"run","proto":2,"task":{…},"settings":{…},"state_dir":"…"}
//! ← {"outcome":"finished","proto":2,"turns":3,"cost":0.125,"tokens":45012,
//!      "text":"LGTM","fields":{"score":4}}
//! ```
//!
//! `settings` are the agent's own keys, defaults filled; afkd's common agent keys never cross.
//! `state_dir` is the plugin's own directory, made before the child starts and granted
//! read-write beside the task's own grants, whatever the task's sandbox allows.
//! Each declared reply field reads as its type, absent as its zero. The timeout and the
//! process-group kill stay afkd's: the engine races `run` against the deadline, so a plugin may
//! classify a run as `cut_short` but never enforce the bound. stdout is protocol and stderr the
//! debug channel, teed into the service log.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use serde::{Deserialize, Serialize};

use afkd_engine::context::RunContext;
use afkd_engine::log::LogStream;
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_lang::schema::wire::read_json;
use afkd_lang::schema::ValueType;
use afkd_lang::{Entries, Float, Value};
use afkd_system::{
    drain_capturing, source_prefix, Capture, ChildProcessGroups, SpawnSpec, SpawnStdio,
};
use afkd_wire::proto::MAX_LINE;

use crate::jailed::{checked, Sent};
use crate::pluginaction;
use crate::plugincall::ProviderSettings;
use crate::plugins::{ensure_state_dir, PluginKind};
use crate::plugintrigger::exit_sentence;

/// The keys a plugin worker kind's agent sends: the manifest's own, less afkd's common
/// `timeout`, `skills` and `session`, which never cross.
pub fn v2_agent_schema(decl: &PluginKind) -> afkd_lang::schema::Schema {
    let afkd = afkd_lang::schema::worker_common();
    afkd_lang::schema::Schema::new(decl.schema.workers.get(&decl.kind).map_or_else(
        Vec::new,
        |kind| {
            kind.settings
                .keys
                .iter()
                .filter(|key| afkd.key(&key.name).is_none())
                .cloned()
                .collect()
        },
    ))
}

/// The one call this protocol makes. A task-scoped child has no `hello`, so the settings ride
/// beside the task.
const CALL: &str = "run";

/// One agent's settings block, lowered to JSON once, with the configuration its name is
/// declared under: data from `afkd_lang::Agent::configuration`, not read out of the name, since a
/// package path holds `/` too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSettings {
    /// The configuration the agent's name is declared under, `None` for a daemon running its
    /// own files.
    configuration: Option<String>,
    /// The settings the plugin is sent.
    settings: serde_json::Value,
}

impl AgentSettings {
    /// `settings` of an agent declared under `configuration`.
    #[must_use]
    pub fn new(configuration: Option<String>, settings: serde_json::Value) -> Self {
        Self {
            configuration,
            settings,
        }
    }
}

/// A worker backed by an installed plugin's executable: one shared worker for every service,
/// configured per agent, one child per task.
pub struct PluginWorker {
    /// The install name of the plugin providing this kind, named in every sentence this worker
    /// composes.
    plugin: String,
    /// The worker kind as the manifest names it.
    kind: String,
    /// The plugin protocol the request and the envelope speak.
    proto: u32,
    /// The kind's declared reply fields beyond the core ones.
    reply: BTreeMap<String, ValueType>,
    /// The program to spawn, resolved against the plugin's directory.
    exec: PathBuf,
    /// The plugin's state directory, which every task's child is handed.
    state_dir: Option<PathBuf>,
    /// Each agent's settings block, lowered to JSON once, with its configuration; an absent
    /// agent sends `{}`.
    settings: BTreeMap<String, AgentSettings>,
    /// The keys the kind's agent sends, which a made agent's settings are lowered by.
    own: afkd_lang::schema::Schema,
    process_groups: Arc<ChildProcessGroups>,
    /// The plugins each configuration imports, which a jailed body's task is held to; `None`
    /// until [`with_imports`](Self::with_imports), which refuses every jailed task.
    imports: Option<Arc<ProviderSettings>>,
}

// The settings are an agent's, and may carry a token: the worker is named by its kind alone.
impl std::fmt::Debug for PluginWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginWorker")
            .field("plugin", &self.plugin)
            .field("kind", &self.kind)
            .field("proto", &self.proto)
            .field("exec", &self.exec)
            .finish_non_exhaustive()
    }
}

impl PluginWorker {
    /// The worker for `decl`'s kind.
    pub fn new(
        decl: &PluginKind,
        settings: BTreeMap<String, AgentSettings>,
        process_groups: Arc<ChildProcessGroups>,
    ) -> Self {
        let reply = decl
            .schema
            .workers
            .get(&decl.kind)
            .map_or_default(|kind| kind.reply.clone());
        Self {
            plugin: decl.plugin.clone(),
            kind: decl.kind.clone(),
            proto: decl.proto,
            reply,
            exec: decl.exec.clone(),
            state_dir: decl.state_dir.clone(),
            settings,
            own: v2_agent_schema(decl),
            process_groups,
            imports: None,
        }
    }

    /// This worker holding the live table of imports `table` carries, which a task a jailed
    /// body sends is checked against ([`run_jailed`](Worker::run_jailed)).
    #[must_use]
    pub fn with_imports(mut self, table: Arc<ProviderSettings>) -> Self {
        self.imports = Some(table);
        self
    }

    /// The refusal of a task a jailed body sent, as a whole sentence led by the kind and the
    /// plugin.
    fn refused(&self, problem: impl std::fmt::Display) -> WorkerError {
        WorkerError::Prepare(format!(
            "worker kind `{}` is provided by plugin `{}`: {problem}",
            self.kind, self.plugin
        ))
    }

    /// The operator-facing sentence for one failure, leading with the kind and the plugin:
    /// always a [`WorkerError::Unavailable`], a fault and never a panic.
    fn fault(&self, problem: impl std::fmt::Display) -> WorkerError {
        WorkerError::Unavailable(format!(
            "worker kind `{}` is provided by plugin `{}`: {problem}",
            self.kind, self.plugin
        ))
    }

    /// The declared reply fields of a `finished` envelope: absent is the type's zero, the
    /// wrong type a fault, an undeclared member ignored. A fault never quotes a value whose
    /// type holds a struct.
    fn reply_fields(
        &self,
        reported: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<BTreeMap<String, Value>, WorkerError> {
        let mut fields = BTreeMap::new();
        for (name, ty) in &self.reply {
            let value = match reported.get(name) {
                None => blank(ty),
                Some(json) => read_json(json, ty).map_err(|fault| {
                    let problem = if ty.names_struct() {
                        format!(
                            "it reported reply field `{name}` whose {}",
                            pluginaction::fault_clause(name, &fault)
                        )
                    } else {
                        format!(
                            "it reported reply field `{name}` as {}, and its manifest declares \
                             it {}",
                            clipped(json),
                            pluginaction::spelled(ty)
                        )
                    };
                    self.fault(format!("it wrote a malformed outcome envelope: {problem}"))
                })?,
            };
            fields.insert(name.clone(), value);
        }
        Ok(fields)
    }
}

/// What an unreported reply field of type `ty` reads as: its type's zero, `nil` for an
/// optional type, the epoch for a time, a plugin enum's first member, and a plugin struct
/// with each field its default or its type's zero.
fn blank(ty: &ValueType) -> Value {
    match ty {
        ValueType::Int { .. } => Value::Int(0),
        ValueType::Float => Value::Float(Float::from_int(0)),
        ValueType::Bool => Value::Bool(false),
        ValueType::Duration => Value::Duration(0),
        ValueType::Time => Value::Time {
            unix: 0,
            text: None,
        },
        ValueType::Optional(..) => Value::Nil,
        ValueType::List(_) => Value::List(Vec::new()),
        ValueType::Map(..) => Value::Map(Entries::new()),
        ValueType::Or(base, _) => blank(base),
        ValueType::DeclaredEnum(members) => {
            Value::Str(members.members.first().cloned().unwrap_or_default())
        }
        ValueType::PluginStruct(of) => Value::Map(
            of.fields()
                .map(|(field, ty)| {
                    let value = field.default.clone().unwrap_or_else(|| blank(&ty));
                    (field.name.clone(), value)
                })
                .collect(),
        ),
        _ => Value::Str(String::new()),
    }
}

/// `json` as a fault quotes it, cut to a readable line.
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
        let state_dir =
            ensure_state_dir(self.state_dir.as_deref()).map_err(|err| self.fault(err))?;
        // Structural grants a confining backend binds read-write without the policy naming
        // them: the task's own, and the plugin's state directory, which the request names and
        // the task's list does not. The program itself is bound read-only, so a jail's lists
        // need not name the plugin's folder.
        let mut granted = task.granted_dirs.clone();
        granted.push(state_dir.clone());
        // Stdin is a pipe we must close; stdout the reply, stderr the debug channel.
        let spec = SpawnSpec::new(&self.exec)
            .current_dir(&task.working_dir)
            .granted_dirs(granted)
            .read_only_carveouts(task.read_only_carveouts.clone())
            .read_only_paths(vec![self.exec.clone()])
            .envs(task.extra_env.clone())
            // What the composer late-binds a `@{run:scratch_dir}` policy path against.
            .sandbox_context(task.sandbox_context.clone())
            .stdio(SpawnStdio::PipedDuplex);

        // The task's stack unchanged, so the plugin cannot opt out of its confinement, and
        // the group under `run_token` is what the engine's deadline reaches.
        let mut child = self
            .process_groups
            .spawn_piped(&task.run_token, &spec, &task.sandbox)
            .map_err(|err| {
                self.fault(format!(
                    "its executable {} could not be run: {err}",
                    self.exec.display()
                ))
            })?;

        // The drains start before the request is written: a prompt can exceed a pipe buffer,
        // and a child blocked writing an unread pipe never reaches EOF.
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        let stdin = child.take_stdin();
        // Teed under `[<agent>:err]`; `None` headless still drains.
        let err_capture = task.log_capture.as_ref().map(|capture| {
            (
                Arc::clone(&capture.sink),
                source_prefix(&capture.prefix, &task.agent_name, LogStream::Stderr),
            )
        });
        let drains = thread::spawn(move || {
            let stderr_drain = thread::spawn(move || {
                if let Some(err) = stderr {
                    drain_capturing(
                        BufReader::new(err),
                        err_capture
                            .as_ref()
                            .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                        LogStream::Stderr,
                        None,
                        Capture::Nothing,
                    );
                }
            });
            let reply = stdout.and_then(|out| read_reply(BufReader::new(out)));
            let _ = stderr_drain.join();
            reply
        });

        // The request, then the close a reading-to-EOF plugin depends on, on a thread of its
        // own, so that a child that ends without reading it does not hold the call. A write
        // error is not raised: an early exit gives `EPIPE`, and the envelope, or its absence,
        // is the verdict.
        let feeder = stdin.map(|mut stdin| {
            // The control wire's own `to_line`: compact JSON, so a multi-line prompt is one
            // line.
            let empty = serde_json::Value::Object(serde_json::Map::new());
            // An agent a local's call made as its code ran sends the settings it was made
            // with (reference §7.1).
            let made = task
                .made
                .as_ref()
                .map(|made| pluginaction::typed_settings(Some(&self.own), &made.plugin_settings));
            let request = afkd_wire::proto::to_line(&RunRequest {
                call: CALL,
                proto: self.proto,
                task: TaskEnvelope::of(task, &self.kind),
                // A made agent's own, else `{}`, never `null`, so a plugin's lookup misses
                // rather than type-errors.
                settings: made
                    .as_ref()
                    .or_else(|| {
                        self.settings
                            .get(&task.agent_name)
                            .map(|agent| &agent.settings)
                    })
                    .unwrap_or(&empty),
                state_dir: state_dir.to_string_lossy().into_owned(),
            });
            thread::spawn(move || {
                let _ = stdin.write_all(request.as_bytes());
                let _ = stdin.write_all(b"\n");
                let _ = stdin.flush();
            })
        });

        // The engine bounds this against the deadline and, on expiry, ends our group, which
        // ends the child, and the drains soon after it.
        let _ = child.wait_exit();
        let reply = drains.join().unwrap_or_default();
        let (status, oom) = self.process_groups.end(child);
        // The feeder's writes fail once the child has ended, even while a process that `end`
        // could not stop holds the pipe, so this does not wait on one.
        if let Some(feeder) = feeder {
            let _ = feeder.join();
        }

        let Some(reply) = reply else {
            // No code means a signal: the engine's deadline kill, among others. Its cgroup's
            // word wins, since a confiner turns the kernel's kill into an exit code.
            let ended = match oom {
                Some(oom) => oom.sentence(),
                None => status.map_or_else(|_| "it could not be reaped".to_owned(), exit_sentence),
            };
            return Err(self.fault(format!("{ended} without writing an outcome envelope")));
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
            // The metadata fields are `Some` only when confirmed, so an unreported cost shows
            // none rather than zero.
            "finished" => Ok(RunOutcome::Finished {
                turns: envelope.turns,
                cost: envelope.cost,
                tokens: envelope.tokens,
                text: envelope.text,
                session: None,
                fields: self.reply_fields(&envelope.fields)?,
            }),
            "unfinished" => Ok(RunOutcome::Unfinished),
            "no_reply" => Ok(RunOutcome::no_reply()),
            "cut_short" => Ok(RunOutcome::CutShort),
            // A newer plugin's tag decodes, then faults by name: coercing an unreadable
            // outcome into a success is the reading nobody can recover from.
            unknown => Err(self.fault(format!("it reported an unknown outcome `{unknown}`"))),
        }
    }

    /// Runs a task a jailed body sent under the daemon's `record` of its scope: the plugin is
    /// one the record's configuration imports; a declared agent is one this worker holds
    /// settings for, of the record's configuration; and the task's directories, environment,
    /// stack and token pass [`checked`], with `tools_dir` bound read-write when it is the
    /// directory of the tool server the task names. The task then runs as one of the
    /// daemon's own would, its scratch dir and run context the record's, so the body cannot
    /// rebind `@{run:scratch_dir}`.
    fn run_jailed(
        &self,
        task: &WorkerTask,
        record: &RunContext,
        tools_dir: Option<&std::path::Path>,
    ) -> Result<RunOutcome, WorkerError> {
        let imported = self
            .imports
            .as_ref()
            .is_some_and(|table| table.imports(&record.qualified(&self.plugin)));
        if !imported {
            return Err(self.refused(format!(
                "this scope's configuration imports no plugin {}",
                self.plugin
            )));
        }
        // An agent a call made carries the settings it was made with, which the body wrote as
        // data; a declared one is the configuration's own.
        if task.made.is_none() {
            let Some(agent) = self.settings.get(&task.agent_name) else {
                return Err(self.refused(format!(
                    "it holds no settings for the agent `{}`",
                    task.agent_name
                )));
            };
            if agent.configuration.as_deref() != record.configuration() {
                return Err(self.refused(format!(
                    "the agent `{}` is not one of this scope's configuration",
                    task.agent_name
                )));
            }
        }
        // The mount dir is the one directory outside the binds a task may be granted, and only
        // the daemon's own open server's, for the task's own mount.
        let admitted = tools_dir.filter(|dir| {
            task.tools
                .as_ref()
                .is_some_and(|mount| mount.dir.as_path() == *dir)
        });
        let (mounted, granted): (Vec<_>, Vec<_>) = task
            .granted_dirs
            .iter()
            .cloned()
            .partition(|dir| admitted == Some(dir.as_path()));
        let admitted = admitted.filter(|_| !mounted.is_empty());
        let passed = checked(
            record,
            Sent {
                work_dir: &task.working_dir,
                read_write: &granted,
                carveouts: &task.read_only_carveouts,
                tools_dir: admitted,
                extra_env: &task.extra_env,
                stack: &task.sandbox,
                token: &task.run_token,
            },
        )
        .map_err(|why| self.refused(why))?;
        let mut task = task.clone();
        task.working_dir = passed.work_dir;
        task.granted_dirs = passed
            .read_write
            .into_iter()
            .chain(passed.tools_dir)
            .collect();
        task.read_only_carveouts = passed.carveouts;
        task.extra_env = passed.extra_env;
        task.sandbox = passed.stack;
        task.run_token = passed.token;
        // The record's, whatever the body wrote.
        task.sandbox_context = record.run_context_map();
        task.scratch_dir = Some(record.scratch_dir.clone());
        // The task's own `read_only_paths` pass as sent and still reach no bind: `run` binds
        // only the plugin's executable, and puts none of them in the envelope.
        self.run(&task)
    }

    fn blank_reply_fields(&self, _worker_kind: &str) -> BTreeMap<String, Value> {
        self.reply
            .iter()
            .map(|(name, ty)| (name.clone(), blank(ty)))
            .collect()
    }

    /// A plugin's child is the daemon's to start, so every run of one is in the daemon.
    fn runs_in_daemon(&self, _worker_kind: &str) -> bool {
        true
    }
}

/// The child's first stdout line, through a [`MAX_LINE`] cap so a peer cannot make it buffer
/// without bound; the rest is drained to EOF, so a chatty plugin cannot block on a full pipe.
/// `None` when it wrote nothing.
fn read_reply(mut reader: impl BufRead) -> Option<String> {
    let mut line = Vec::new();
    let read = std::io::Read::take(reader.by_ref(), MAX_LINE as u64)
        .read_until(b'\n', &mut line)
        .ok()?;
    let _ = std::io::copy(&mut reader, &mut std::io::sink());
    (read > 0).then(|| String::from_utf8_lossy(&line).into_owned())
}

/// The one request line.
#[derive(Debug, Serialize)]
struct RunRequest<'a> {
    call: &'static str,
    proto: u32,
    task: TaskEnvelope<'a>,
    settings: &'a serde_json::Value,
    state_dir: String,
}

/// The [`WorkerTask`] fields that cross the pipe, borrowed so the prompt is never cloned. The
/// optional ones serialize as `null`, so a plugin's lookup always finds a value.
#[derive(Serialize)]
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
    /// The wire spelling the published plugins read.
    #[serde(rename = "thread")]
    claim: Option<&'a str>,
    service_name: Option<&'a str>,
}

// Prints `extra_env`'s names without their values, which may carry a credential.
impl std::fmt::Debug for TaskEnvelope<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskEnvelope")
            .field("agent_name", &self.agent_name)
            .field("worker_kind", &self.worker_kind)
            .field("prompt", &self.prompt)
            .field("working_dir", &self.working_dir)
            .field("run_token", &self.run_token)
            .field("extra_env", &self.extra_env.keys())
            .field("granted_dirs", &self.granted_dirs)
            .field("scratch_dir", &self.scratch_dir)
            .field("read_only_carveouts", &self.read_only_carveouts)
            .field("skill_staging_dir", &self.skill_staging_dir)
            .field("claim", &self.claim)
            .field("service_name", &self.service_name)
            .finish()
    }
}

impl<'a> TaskEnvelope<'a> {
    /// The crossing fields of `task`, `kind` as the manifest names it rather than afkd's
    /// `<install>.<kind>` routing key.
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

/// The one reply line. Unknown members are tolerated, so a newer plugin's extra field is no
/// fault; `proto` is required, so absent and different are two distinct faults.
#[derive(Debug, Deserialize)]
struct OutcomeEnvelope {
    proto: u32,
    /// The outcome tag, kept as written rather than a `#[serde(other)]` enum, so an unknown
    /// one decodes and can be quoted in its fault.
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
    /// The agent's final message; empty when left out.
    #[serde(default)]
    text: String,
    /// The manifest-declared reply fields.
    #[serde(default)]
    fields: serde_json::Map<String, serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{mpsc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use afkd_engine::context::RunToken;
    use afkd_engine::log::CapturedOutput;
    use afkd_engine::process::ProcessGroups;
    use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_engine::tools::ToolMount;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, Confiner, FsMode, ResolvedPolicy};

    use crate::plugins::Plugins;

    /// Plants a deliberately-broken `linear` plugin under a fresh root and returns its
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
  type = "str"

  [[kind.setting]]
  name = "think_time"
  type = "duration"

  [[kind.setting]]
  name = "label"
  type = "list[str]"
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
        WorkerTask {
            run_token: "run-adversarial".into(),
            extra_env: BTreeMap::from([
                ("AFKD_SCRATCH_DIR".to_owned(), "/tmp/スクラッチ".to_owned()),
                ("LINEAR_TOKEN".to_owned(), "lin_api_abc123".to_owned()),
            ]),
            granted_dirs: vec![root.join("store"), root.join("worktrees")],
            scratch_dir: Some(root.join("scratch")),
            read_only_carveouts: vec![root.join("store").join("hooks")],
            skill_staging_dir: Some(root.join("scratch").join("skills")),
            claim: Some("linear:ENG-421".to_owned()),
            service_name: Some("cards".to_owned()),
            ..WorkerTask::new(
                "bot",
                ROUTED,
                "デプロイ done\n  - touched `src/{a,b}.rs`\n  - 2 tests added",
                &work,
            )
        }
    }

    /// The plugin directory holding `body` as its executable, with the manifest that
    /// declares it — the fixture every case below builds its worker from.
    fn plugin_dir(tmp: &std::path::Path, body: &str) -> PluginKind {
        let dir = tmp.join("@local/linear");
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), MANIFEST).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        kind_from(tmp)
    }

    /// The `bot` declaration discovered under `root` — the real discovery walk, so `exec`
    /// is resolved exactly as production resolves it — its state directory under
    /// [`state_root`].
    fn kind_from(root: &std::path::Path) -> PluginKind {
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        plugins
            .with_state_root(&state_root(root))
            .worker(ROUTED)
            .expect("the manifest declares it")
            .clone()
    }

    /// The root of the state directories under the plugins root `root`: a directory with no
    /// manifest, which discovery skips.
    fn state_root(root: &std::path::Path) -> PathBuf {
        root.join("state")
    }

    /// The worker over `decl`, with no per-agent settings and a fresh group adapter.
    fn worker(decl: &PluginKind) -> PluginWorker {
        PluginWorker::new(decl, BTreeMap::new(), ChildProcessGroups::new())
    }

    /// A `#!/bin/sh` plugin that answers `line` on stdout, ignoring its request.
    fn answering(line: &str) -> String {
        format!("#!/bin/sh\nprintf '%s\\n' '{line}'\n")
    }

    /// A plugin that leaves a process in a session of its own, holding its output open, does
    /// not hold the run.
    #[test]
    fn a_process_a_plugin_leaves_does_not_hold_the_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let left = tmp.path().join("left");
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 >/dev/null\n\
                 setsid sh -c 'echo $$ > \"{left}\"; exec sleep 60' &\n\
                 while [ ! -s \"{left}\" ]; do sleep 0.01; done\n\
                 printf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                left = left.display()
            ),
        );
        let started = Instant::now();
        let outcome = worker(&decl).run(&adversarial_task(tmp.path()));
        let took = started.elapsed();
        let pid = std::fs::read_to_string(&left).expect("the plugin left a process");
        // SAFETY: `kill` takes a pid and a signal, no pointer.
        unsafe { libc::kill(pid.trim().parse().expect("a pid"), libc::SIGKILL) };
        assert_eq!(outcome.expect("the plugin answers"), RunOutcome::finished());
        assert!(took < Duration::from_secs(30), "{took:?}");
    }

    /// Without scopes, a process a plugin leaves holding its stdin lives on, and a request
    /// larger than the pipe, never read, does not hold the run.
    #[test]
    fn a_request_nothing_reads_does_not_hold_the_run_without_scopes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let left = tmp.path().join("left");
        // Through fd 3, since `sh` gives a `&` job `/dev/null` for stdin.
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nexec 3<&0\n\
                 setsid sh -c 'echo $$ > \"{left}\"; exec sleep 60 >/dev/null 2>&1' <&3 3<&- &\n\
                 while [ ! -s \"{left}\" ]; do sleep 0.01; done\n\
                 printf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                left = left.display()
            ),
        );
        let task = WorkerTask {
            prompt: "プロンプト ✓\n".repeat(20_000),
            ..adversarial_task(tmp.path())
        };
        let started = Instant::now();
        let outcome = worker(&decl).run(&task);
        let took = started.elapsed();
        let pid = std::fs::read_to_string(&left).expect("the plugin left a process");
        let pid: libc::pid_t = pid.trim().parse().expect("a pid");
        let held = std::fs::read_link(format!("/proc/{pid}/fd/0"));
        // SAFETY: `kill` takes a pid and a signal, no pointer.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert_eq!(outcome.expect("the plugin answers"), RunOutcome::finished());
        assert!(took < Duration::from_secs(30), "{took:?}");
        let held = held.expect("the process lived on").display().to_string();
        assert!(held.starts_with("pipe:"), "it held no pipe: {held}");
    }

    #[test]
    fn each_envelope_maps_to_its_outcome() {
        // The metadata the agent's end line in the run's tree and the dashboard's usage
        // counter both read comes off the envelope intact. An absent field decodes as "the provider
        // did not report it", not as a zero — the partial row separates the three one by
        // one, so "absent" cannot be an all-or-nothing accident. The wire carries all four
        // of `RunOutcome`'s variants (ADR-0082 §5); accepting `cut_short` does not move the
        // timeout into the plugin, since the engine's deadline runs independently.
        let finished = |turns, cost, tokens| RunOutcome::Finished {
            turns,
            cost,
            tokens,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, envelope, want) in [
            (
                "figures",
                r#"{"outcome":"finished","proto":2,"turns":3,"cost":0.125,"tokens":45012}"#,
                finished(Some(3), Some(0.125), Some(45012)),
            ),
            (
                "bare",
                r#"{"outcome":"finished","proto":2}"#,
                finished(None, None, None),
            ),
            (
                "partial",
                r#"{"outcome":"finished","proto":2,"tokens":45012}"#,
                finished(None, None, Some(45012)),
            ),
            (
                "unfinished",
                r#"{"outcome":"unfinished","proto":2}"#,
                RunOutcome::Unfinished,
            ),
            (
                "no_reply",
                r#"{"outcome":"no_reply","proto":2}"#,
                RunOutcome::no_reply(),
            ),
            (
                "cut_short",
                r#"{"outcome":"cut_short","proto":2}"#,
                RunOutcome::CutShort,
            ),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per tag");
            let decl = plugin_dir(&root, &answering(envelope));
            assert_eq!(
                worker(&decl)
                    .run(&adversarial_task(&root))
                    .expect("the plugin answers"),
                want,
                "{tag}"
            );
        }
    }

    #[test]
    fn a_made_agent_sends_the_settings_it_was_made_with() {
        // An agent a local's call made as its code ran (reference §7.1) rides on its task:
        // its settings, typed as the wiring types a declared agent's, are the request's in
        // place of the ones built for its name.
        use afkd_lang::ir::SettingValue;
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("request.json");
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 > '{}'\nprintf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                seen.display()
            ),
        );
        let built = serde_json::json!({"model": "fast"});
        let worker = PluginWorker::new(
            &decl,
            BTreeMap::from([("bot".to_owned(), AgentSettings::new(None, built))]),
            ChildProcessGroups::new(),
        );
        let text = |t: &str| Value::Str(t.into());
        let made = afkd_lang::Agent {
            worker_kind: ROUTED.into(),
            plugin_settings: vec![
                ("model".into(), SettingValue::Value(text("deep — 深い"))),
                (
                    "label".into(),
                    SettingValue::Value(Value::List(vec![text("ünï")])),
                ),
            ],
            ..afkd_engine::testutil::agent("bot")
        };
        let task = WorkerTask {
            made: Some(Arc::new(made)),
            ..adversarial_task(tmp.path())
        };
        assert_eq!(
            worker.run(&task).expect("the plugin answers"),
            RunOutcome::finished()
        );
        let line = std::fs::read_to_string(&seen).expect("the plugin captured its request");
        let request: serde_json::Value = serde_json::from_str(&line).expect("valid JSON");
        assert_eq!(
            request["settings"],
            serde_json::json!({"model": "deep — 深い", "label": ["ünï"]})
        );
    }

    #[test]
    fn the_plugin_receives_the_whole_task_on_stdin() {
        // The input half, over the adversarial fixture: all twelve crossing fields
        // arrive intact — including a multi-line wide-glyph prompt that a naive framing
        // would split — and NONE of the six that do not cross leaks (ADR-0082 §5). The
        // agent's settings, as the wiring typed them, ride beside the task verbatim.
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
        let settings = serde_json::json!({"model": "fast — 速い", "label": ["ünï"]});
        let with_settings = PluginWorker::new(
            &decl,
            BTreeMap::from([("bot".to_owned(), AgentSettings::new(None, settings.clone()))]),
            ChildProcessGroups::new(),
        );
        assert_eq!(
            with_settings.run(&task).expect("the plugin answers"),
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
        assert_eq!(request["settings"], settings);
        // The plugin's own directory rides beside the task, made `0700` before the child
        // started, and is no part of the task's own grants.
        let state_dir = decl.state_dir.clone().expect("discovery stamped it");
        assert_eq!(request["state_dir"], serde_json::json!(state_dir));
        let meta = std::fs::symlink_metadata(&state_dir).expect("made before the child ran");
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        assert!(
            !request["task"]["granted_dirs"]
                .as_array()
                .expect("a list")
                .contains(&serde_json::json!(state_dir)),
            "{request}"
        );
        let sent = &request["task"];
        assert_eq!(sent["agent_name"], "bot");
        // The kind as the manifest names it, never afkd's `@local/linear.bot` routing key.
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

        // The floor of the envelope: a bare task still carries all twelve keys, so a plugin
        // reading `task["thread"]` gets a value in both cases rather than a key that is
        // sometimes there.
        let bare = WorkerTask::new("bot", ROUTED, "", tmp.path());
        assert_eq!(
            worker(&decl).run(&bare).expect("the plugin answers"),
            RunOutcome::finished()
        );
        let request: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&seen).expect("captured"))
                .expect("valid JSON");
        let sent = &request["task"];
        assert_eq!(sent.as_object().expect("an object").len(), 12, "{sent}");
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
        // Eight shapes, eight distinct operator-facing sentences, each naming the kind
        // and the plugin — and not one of them an `Ok`, a panic, or a silent `NoReply`. The
        // two version faults are two faults: an absent `proto` is a missing field on a
        // malformed envelope, a different one is the skew sentence — collapsing them would
        // tell an author to bump a version they never wrote. And a reply far past
        // `MAX_LINE` is cut at the cap and so fails to decode, rather than being buffered
        // whole (the memory-exhaustion posture `afkd_wire::proto` documents, at this wire).
        /// One row: the name a failure reports it by, how to plant the broken plugin
        /// under a fresh root, and the phrase its sentence must carry.
        type Shape = (&'static str, Box<PlantFn>, &'static str);
        let tmp = tempfile::tempdir().expect("tempdir");
        let shapes: [Shape; 8] = [
            (
                "missing",
                // The manifest alone: nothing is ever written at `exec`.
                Box::new(|root| {
                    let dir = root.join("@local/linear");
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
            (
                "no-proto",
                Box::new(|root| plugin_dir(root, &answering(r#"{"outcome":"finished"}"#))),
                "wrote a malformed outcome envelope: missing field `proto`",
            ),
            (
                "over-cap",
                // One JSON object whose `pad` string runs to ~1 MiB, all on one line.
                Box::new(|root| {
                    plugin_dir(
                        root,
                        "#!/bin/sh\nprintf '{\"outcome\":\"finished\",\"proto\":2,\"pad\":\"'\n\
                         i=0\nwhile [ $i -lt 16384 ]; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; \
                         i=$((i+1)); done\nprintf '\"}\\n'\n",
                    )
                }),
                "wrote a malformed outcome envelope",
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
                        sentence.contains("plugin `@local/linear`")
                            && sentence.contains("worker kind `bot`"),
                        "{name} does not name the kind and the plugin: {sentence}"
                    );
                    assert!(
                        sentence.contains(needle),
                        "{name} does not say what went wrong: {sentence}"
                    );
                    assert_eq!(
                        sentence.contains("this afkd speaks"),
                        name == "skew",
                        "only a different version is a skew: {sentence}"
                    );
                    sentences.push(sentence);
                }
                Err(other) => panic!("{name} raised the wrong error: {other:?}"),
                Ok(outcome) => panic!("{name} must never report success, got {outcome:?}"),
            }
        }
        // Distinct, not merely present: shapes that collapsed to one sentence would leave
        // the operator with nothing to act on.
        let distinct: std::collections::BTreeSet<&str> =
            sentences.iter().map(String::as_str).collect();
        assert_eq!(distinct.len(), 8, "the shapes collide: {sentences:#?}");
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
        let task = WorkerTask {
            log_capture: Some(CapturedOutput {
                sink: Arc::clone(&sink) as Arc<dyn afkd_engine::log::LogSink>,
                prefix: Arc::from(b"[cards] ".as_slice()),
                node: None,
            }),
            ..adversarial_task(tmp.path())
        };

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
        use afkd_sandbox::{ConfinementError, Confiner, FsMode, ResolvedPolicy};
        use std::sync::Mutex;

        struct Recorder(Arc<Mutex<Vec<ResolvedPolicy>>>);
        impl Confiner for Recorder {
            fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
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

        // A single-element stack setting `network []` — composes to a real policy.
        let stack = SandboxStack(vec![SandboxPolicy::new(SettingsTree::from_entries(vec![
            entry("network", Some(SettingsValue::List(Vec::new())), None),
        ]))]);
        let task = WorkerTask {
            sandbox: stack,
            ..adversarial_task(tmp.path())
        };
        assert_eq!(
            worker.run(&task).expect("the plugin answers"),
            RunOutcome::finished()
        );

        let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let composed = seen.last().expect("the confiner composed a policy");
        assert!(
            composed.network.reaches_nothing(),
            "the task's own policy reached the chokepoint"
        );
        // ...composed with the spec's dirs (ADR-0011 §4.3): the task's granted dirs are
        // read-write in the effective policy and the working dir, which no grant reaches,
        // is the backend's to show empty, which is proof the whole stack — not just the
        // program — crossed.
        assert_eq!(
            composed.hidden_working_dir.as_ref(),
            Some(&task.working_dir),
            "{composed:?}"
        );
        assert!(composed
            .fs
            .contains(&(tmp.path().join("store"), FsMode::ReadWrite)));
        // The plugin's program is bound whatever the task's stack says, and nothing else of
        // its folder.
        let plugin_dir = tmp.path().join("@local/linear");
        let of_plugin: Vec<_> = composed
            .fs
            .iter()
            .filter(|(path, _)| path.starts_with(&plugin_dir))
            .collect();
        assert_eq!(
            of_plugin,
            [&(plugin_dir.join("bot"), FsMode::ReadOnly)],
            "{:?}",
            composed.fs
        );
        // The plugin's state directory is writable whatever the task's stack says.
        assert!(
            composed.fs.contains(&(
                state_root(tmp.path()).join("@local/linear"),
                FsMode::ReadWrite
            )),
            "{:?}",
            composed.fs
        );
    }

    #[test]
    fn a_group_stop_reaches_the_plugins_child() {
        // The mechanism, with no engine in the picture: the plugin is spawned through
        // the chokepoint into the `run_token` group, so the deadline's `kill_group` —
        // played here by the harness — reaches it. A worker that spawned its child
        // directly would map envelopes identically and still never be reachable.
        let tmp = tempfile::tempdir().expect("tempdir");
        // The plugin reads its request, says nothing, and sleeps far past this test's budget: only
        // a group stop ends it.
        let decl = plugin_dir(tmp.path(), "#!/bin/sh\nhead -n 1 > /dev/null\nsleep 600\n");
        let groups = ChildProcessGroups::new();
        let worker = PluginWorker::new(&decl, BTreeMap::new(), Arc::clone(&groups));
        let task = WorkerTask {
            run_token: "run-dl".into(),
            ..adversarial_task(tmp.path())
        };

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
        // `CutShort` (ADR-0006 §12) — the e2e leg observes that half.
        match outcome {
            Err(WorkerError::Unavailable(sentence)) => assert!(
                sentence.contains("without writing an outcome envelope"),
                "{sentence}"
            ),
            other => panic!("expected a no-envelope fault, got {other:?}"),
        }
    }

    #[test]
    fn an_oom_killed_plugin_names_its_ceiling() {
        // A worker plugin its cgroup ceiling killed faults with the OOM, not with the exit
        // code a confiner would have made of the kill; the fake scope's `memory.events`,
        // which the plugin itself marks, stands in for the kernel's.
        use afkd_system::cgroup::{fake, Ceiling, MemoryCeilings};
        let tmp = tempfile::tempdir().expect("tempdir");
        let (scopes, runs, _) = fake::capped(
            &tmp.path().join("cgroup"),
            Ceiling {
                memory: 512 << 20,
                swap: 0,
            },
        )
        .expect("the fake scopes");
        let decl = plugin_dir(
            tmp.path(),
            &format!(
                "#!/bin/sh\nhead -n 1 > /dev/null\necho '確保中…' >&2\nfor d in '{}'/*/; do echo 'oom_kill 1' > \"$d/memory.events\"; done\nexit 137\n",
                runs.display()
            ),
        );
        let groups = ChildProcessGroups::build(None, Arc::new(MemoryCeilings::Capped(scopes)));
        let worker = PluginWorker::new(&decl, BTreeMap::new(), Arc::clone(&groups));
        match worker.run(&adversarial_task(tmp.path())) {
            Err(WorkerError::Unavailable(sentence)) => assert!(
                sentence.ends_with(
                    "it ran out of memory (killed at its 512M memory ceiling) without writing \
                     an outcome envelope"
                ),
                "{sentence}"
            ),
            other => panic!("expected an out-of-memory fault, got {other:?}"),
        }
        assert_eq!(std::fs::read_dir(&runs).expect("runs").count(), 0);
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
  type = "str"

  [[kind.reply]]
  name = "verdict"
  type = "str"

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
  type = "list[str]"

  [[kind.reply]]
  name = "lines"
  type = "map[str, int]"
"#;

    /// [`MANIFEST_V2`] installed as `@test/echoer` under `root`, `body` its executable, and
    /// its worker kind as the registry holds it — by `<install>.<kind>`.
    fn v2_plugin_dir(root: &std::path::Path, body: &str) -> PluginKind {
        v2_plugin_dir_of(root, body, MANIFEST_V2)
    }

    /// [`v2_plugin_dir`] with `manifest` in place of [`MANIFEST_V2`].
    fn v2_plugin_dir_of(root: &std::path::Path, body: &str, manifest: &str) -> PluginKind {
        let dir = root.join("@test").join("echoer");
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), manifest).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let (plugins, faults) = Plugins::load_from(root);
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        plugins
            .with_state_root(&state_root(root))
            .worker("@test/echoer.echoer")
            .expect("the manifest declares it")
            .clone()
    }

    /// The adversarial task, routed as a proto 2 agent's is.
    fn v2_task(root: &std::path::Path) -> WorkerTask {
        let mut task = adversarial_task(root);
        task.worker_kind = "@test/echoer.echoer".to_owned();
        task
    }

    /// Every declared reply field of [`MANIFEST_V2`] at `fields`' value, or its zero.
    fn v2_fields(fields: &[(&str, Value)]) -> BTreeMap<String, Value> {
        let mut all = BTreeMap::from([
            ("verdict".to_owned(), Value::Str(String::new())),
            ("score".to_owned(), Value::Int(0)),
            ("confidence".to_owned(), Value::Float(Float::from_int(0))),
            ("blocking".to_owned(), Value::Bool(false)),
            ("spent".to_owned(), Value::Duration(0)),
            ("tags".to_owned(), Value::List(Vec::new())),
            ("lines".to_owned(), Value::Map(Entries::new())),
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
                text: "LGTM — デプロイ ok\n  \"quoted\" second line".to_owned(),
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
                            "src/デプロイ.rs".to_owned(),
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
            ("score", r#""4""#.to_owned(), "int"),
            ("score", "4.5".to_owned(), "int"),
            ("score", "18446744073709551615".to_owned(), "int"),
            ("tags", r#"["ok",3]"#.to_owned(), "list[str]"),
            ("spent", "-1".to_owned(), "duration"),
            ("blocking", r#""true""#.to_owned(), "bool"),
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
    fn a_reply_field_of_the_plugins_own_type_is_typed_and_left_out_reads_as_its_zero() {
        // A reply field may be one of the plugin's enums or structs (reference §13.3): typed as
        // the manifest declares it, a member it lacks is a malformed envelope, and one left
        // out reads as the enum's first member, or each field's default or zero.
        let manifest = MANIFEST_V2.replace(
            "[[kind]]\nname = \"echoer\"",
            "[[enum]]\nname = \"Level\"\nvalues = [\"Low\", \"High\"]\n\n\
             [[struct]]\nname = \"Meta\"\nfield = [ { name = \"by\", type = \"str\" }, \
             { name = \"level\", type = \"Level\", default = \"High\" } ]\n\n\
             [[kind]]\nname = \"echoer\"",
        )
            + "\n  [[kind.reply]]\n  name = \"level\"\n  type = \"Level\"\n\n  [[kind.reply]]\n  \
             name = \"meta\"\n  type = \"Meta\"\n";
        let run = |envelope: &str| {
            let root = tempfile::tempdir().expect("tempdir");
            let decl = v2_plugin_dir_of(root.path(), &answering(envelope), &manifest);
            worker(&decl).run(&v2_task(root.path()))
        };
        let meta = |by: &str, level: &str| {
            Value::Map(Entries::from([
                ("by".to_owned(), Value::Str(by.into())),
                ("level".to_owned(), Value::Str(level.into())),
            ]))
        };
        let Ok(RunOutcome::Finished { fields, .. }) = run(
            r#"{"outcome":"finished","proto":2,"text":"ok","fields":{"level":"High","meta":{"by":"レビュー","level":"Low"}}}"#,
        ) else {
            panic!("a typed reply reads");
        };
        assert_eq!(
            (&fields["level"], &fields["meta"]),
            (&Value::Str("High".into()), &meta("レビュー", "Low"))
        );
        let Ok(RunOutcome::Finished { fields, .. }) =
            run(r#"{"outcome":"finished","proto":2,"text":"ok"}"#)
        else {
            panic!("a bare reply reads");
        };
        assert_eq!(
            (&fields["level"], &fields["meta"]),
            (&Value::Str("Low".into()), &meta("", "High"))
        );
        for (fields, problem) in [
            (
                r#"{"level":"Medium"}"#,
                "it reported reply field `level` as \"Medium\", and its manifest declares it \
                 echoer.Level",
            ),
            (
                r#"{"meta":{"by":"x"}}"#,
                "it reported reply field `meta` whose `meta.level` is missing",
            ),
        ] {
            match run(&format!(
                r#"{{"outcome":"finished","proto":2,"text":"ok","fields":{fields}}}"#
            )) {
                Err(WorkerError::Unavailable(sentence)) => {
                    assert!(sentence.ends_with(problem), "{sentence}");
                }
                other => panic!("{fields} must be a malformed envelope, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_nested_or_recursive_reply_field_is_typed_by_path_and_left_out_it_ends() {
        // A reply field's struct may hold a struct, and itself through a `?` (reference §13.3):
        // left out it reads as each field's zero, a recursive link `nil`, which ends; a value of
        // the wrong type deep inside it names its path, and never quotes the value.
        let manifest = MANIFEST_V2.replace(
            "[[kind]]\nname = \"echoer\"",
            "[[struct]]\nname = \"Thread\"\nfield = [ { name = \"title\", type = \"str\" }, \
             { name = \"parent\", type = \"Thread?\" }, { name = \"author\", type = \"Person\" }, \
             { name = \"replies\", type = \"list[list[Thread]]\" } ]\n\n\
             [[struct]]\nname = \"Person\"\nfield = [ { name = \"name\", type = \"str\" }, \
             { name = \"age\", type = \"int\" } ]\n\n\
             [[kind]]\nname = \"echoer\"",
        ) + "\n  [[kind.reply]]\n  name = \"thread\"\n  type = \"Thread\"\n";
        let run = |envelope: &str| {
            let root = tempfile::tempdir().expect("tempdir");
            let decl = v2_plugin_dir_of(root.path(), &answering(envelope), &manifest);
            worker(&decl).run(&v2_task(root.path()))
        };
        let Ok(RunOutcome::Finished { fields, .. }) =
            run(r#"{"outcome":"finished","proto":2,"text":"ok"}"#)
        else {
            panic!("a bare reply reads");
        };
        assert_eq!(
            fields["thread"],
            Value::Map(Entries::from([
                ("title".to_owned(), Value::Str(String::new())),
                ("parent".to_owned(), Value::Nil),
                (
                    "author".to_owned(),
                    Value::Map(Entries::from([
                        ("name".to_owned(), Value::Str(String::new())),
                        ("age".to_owned(), Value::Int(0)),
                    ]))
                ),
                ("replies".to_owned(), Value::List(Vec::new())),
            ]))
        );
        let person = |age: &str| format!(r#"{{"name":"秘密","age":{age}}}"#);
        let thread = |parent: &str, replies: &str, age: &str| {
            format!(
                r#"{{"title":"t","parent":{parent},"author":{},"replies":{replies}}}"#,
                person(age)
            )
        };
        let envelope = |thread: String| {
            format!(
                r#"{{"outcome":"finished","proto":2,"text":"ok","fields":{{"thread":{thread}}}}}"#
            )
        };
        let deep = thread("null", "[]", "2");
        let Ok(RunOutcome::Finished { fields, .. }) =
            run(&envelope(thread(&deep, &format!("[[{deep}]]"), "1")))
        else {
            panic!("a nested reply reads");
        };
        let Value::Map(read) = &fields["thread"] else {
            panic!("a thread is a map: {:?}", fields["thread"]);
        };
        assert!(matches!(
            read.get("parent"),
            Some(Value::Map(parent)) if parent.get("parent") == Some(&Value::Nil)
        ));
        assert!(matches!(read.get("replies"), Some(Value::List(rows)) if rows.len() == 1));
        for (reply, path) in [
            (
                thread(&thread("null", "[]", "\"old\""), "[]", "1"),
                "`thread.parent.author.age` is not an int",
            ),
            (
                thread(
                    "null",
                    &format!("[[{deep}, {}]]", thread("null", "[]", "true")),
                    "1",
                ),
                "`thread.replies[0][1].author.age` is not an int",
            ),
        ] {
            match run(&envelope(reply)) {
                Err(WorkerError::Unavailable(sentence)) => {
                    assert!(
                        sentence
                            .ends_with(&format!("it reported reply field `thread` whose {path}")),
                        "{sentence}"
                    );
                    assert!(!sentence.contains("秘密"), "no value is quoted: {sentence}");
                }
                other => panic!("{path} must be a malformed envelope, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_optional_or_time_reply_field_reads_null_as_nil_and_left_out_as_its_zero() {
        // A `T?` reply field reads `null` as `nil`, and left out it is `nil` too; a `time` is
        // unix milliseconds, read to the second, and left out it is the epoch. `null` for a
        // field that is not optional is a malformed envelope.
        let manifest = MANIFEST_V2.to_owned()
            + "\n  [[kind.reply]]\n  name = \"due\"\n  type = \"time?\"\n\n  \
               [[kind.reply]]\n  name = \"seen\"\n  type = \"time\"\n\n  \
               [[kind.reply]]\n  name = \"estimate\"\n  type = \"int?\"\n";
        let run = |fields: &str| {
            let root = tempfile::tempdir().expect("tempdir");
            let decl = v2_plugin_dir_of(
                root.path(),
                &answering(&format!(
                    r#"{{"outcome":"finished","proto":2,"text":"ok","fields":{fields}}}"#
                )),
                &manifest,
            );
            worker(&decl).run(&v2_task(root.path()))
        };
        let read = |fields: &str| {
            let Ok(RunOutcome::Finished { fields: read, .. }) = run(fields) else {
                panic!("{fields} reads");
            };
            [&read["due"], &read["seen"], &read["estimate"]].map(Clone::clone)
        };
        let time = |unix| Value::Time { unix, text: None };
        assert_eq!(
            read(r#"{"due":1767268800123,"seen":-1500,"estimate":0}"#),
            [time(1_767_268_800), time(-2), Value::Int(0)]
        );
        assert_eq!(
            read(r#"{"due":null,"estimate":null}"#),
            [Value::Nil, time(0), Value::Nil]
        );
        assert_eq!(read("{}"), [Value::Nil, time(0), Value::Nil]);
        for (fields, problem) in [
            (
                r#"{"seen":null}"#,
                "it reported reply field `seen` as null, and its manifest declares it time.Time",
            ),
            (
                r#"{"due":"2026-01-01T12:00:00Z"}"#,
                "it reported reply field `due` as \"2026-01-01T12:00:00Z\", and its manifest \
                 declares it time.Time?",
            ),
        ] {
            match run(fields) {
                Err(WorkerError::Unavailable(sentence)) => {
                    assert!(sentence.ends_with(problem), "{sentence}");
                }
                other => panic!("{fields} must be a malformed envelope, got {other:?}"),
            }
        }
    }

    #[test]
    fn an_unfinished_send_reads_no_text_and_every_field_at_its_zero() {
        // A reply's text and fields are a finished run's: beside `unfinished` they are not
        // even read, so a field of the wrong type there is no fault. What the engine reads
        // for a send that did not finish is every field the manifest declares, at its
        // type's zero — and nothing for a kind that declares none.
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
        assert_eq!(
            worker(&decl).blank_reply_fields("@test/echoer.echoer"),
            v2_fields(&[])
        );
        let bare = tempfile::tempdir().expect("tempdir");
        let decl = plugin_dir(bare.path(), &answering("{}"));
        assert!(worker(&decl).blank_reply_fields(ROUTED).is_empty());
    }

    #[test]
    fn a_plugin_worker_runs_in_the_daemon() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let decl = v2_plugin_dir(tmp.path(), &answering("{}"));
        let worker = worker(&decl);
        assert!(worker.runs_in_daemon("@test/echoer.echoer"));
        assert!(worker.runs_in_daemon(ROUTED));
    }

    /// One `KEY value? block?` settings statement, at line 0.
    fn entry(
        key: &str,
        value: Option<SettingsValue>,
        block: Option<SettingsTree>,
    ) -> SettingsEntry {
        SettingsEntry {
            key: key.to_owned(),
            line: 0,
            value,
            block,
        }
    }

    #[test]
    fn a_task_envelope_debug_names_the_extra_env_without_its_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut task = WorkerTask::new("bot", ROUTED, "Fix the 🐛\nin «main»", tmp.path());
        task.extra_env
            .insert("LINEAR_TOKEN".into(), "lin_api_9fQ2vX7tR4kLmN8pZ3wY".into());
        let printed = format!("{:?}", TaskEnvelope::of(&task, "bot"));
        assert!(printed.contains("\"LINEAR_TOKEN\""), "{printed}");
        assert!(
            !printed.contains("lin_api_9fQ2vX7tR4kLmN8pZ3wY"),
            "{printed}"
        );
    }

    // --- a task a jailed body sent: held to the daemon's own record of the scope ---

    /// A confiner that records each policy it is asked to confine and wraps nothing.
    struct Recorder(Arc<Mutex<Vec<ResolvedPolicy>>>);

    impl Confiner for Recorder {
        fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(policy.clone());
            Ok(LaunchPlan::identity())
        }
    }

    /// A sandbox level setting `key` to the list `values`.
    fn level(key: &str, values: &[&str]) -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(vec![entry(
            key,
            Some(SettingsValue::List(
                values.iter().map(ToString::to_string).collect(),
            )),
            None,
        )]))
    }

    /// The plugin `@local/linear` as the configuration `develop` imports it.
    const IMPORTED: &str = "develop/@local/linear";

    /// Everything a jailed task test needs: the plugin that records each request it gets in
    /// `marker`, a worker over it that imports `imports` and holds settings for the agent
    /// `develop/cards`, the policies its chokepoint confined, and the scope's record.
    struct Jail {
        tmp: tempfile::TempDir,
        marker: PathBuf,
        worker: PluginWorker,
        seen: Arc<Mutex<Vec<ResolvedPolicy>>>,
        record: RunContext,
    }

    impl Jail {
        fn new(imports: &[&str]) -> Self {
            let tmp = tempfile::tempdir().expect("tempdir");
            let marker = tmp.path().join("ran.marker");
            let body = format!(
                "#!/bin/sh\n: > '{}'\nprintf '%s\\n' '{{\"outcome\":\"finished\",\"proto\":2}}'\n",
                marker.display()
            );
            let decl = plugin_dir(tmp.path(), &body);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
            let table = ProviderSettings::with_imports(
                BTreeMap::new(),
                imports.iter().map(ToString::to_string).collect(),
            );
            let settings = BTreeMap::from([(
                "develop/cards".to_owned(),
                AgentSettings::new(
                    Some("develop".to_owned()),
                    serde_json::Value::Object(serde_json::Map::new()),
                ),
            )]);
            let worker = PluginWorker::new(&decl, settings, groups).with_imports(table);

            let work = tmp.path().join("a work tree");
            std::fs::create_dir_all(&work).expect("mk the working dir");
            let scratch = tmp.path().join("scratch");
            std::fs::create_dir_all(&scratch).expect("mk the scratch dir");
            let record = RunContext::new(work.clone(), scratch, RunToken::new("run-jailed"))
                .with_service("develop/cards")
                .with_configuration("develop")
                .with_sandbox(SandboxStack(vec![level(
                    "read_write",
                    &[&work.to_string_lossy(), "@{run:scratch_dir}"],
                )]));
            Self {
                tmp,
                marker,
                worker,
                seen,
                record,
            }
        }

        /// A task of the scope's agent, as its own body would send it.
        fn task(&self) -> WorkerTask {
            WorkerTask {
                run_token: self.record.run_token.as_str().to_owned(),
                sandbox: self.record.sandbox.clone(),
                scratch_dir: Some(self.record.scratch_dir.clone()),
                sandbox_context: self.record.run_context_map(),
                ..WorkerTask::new(
                    "develop/cards",
                    ROUTED,
                    "デプロイ done",
                    &self.record.working_dir,
                )
            }
        }

        fn run(
            &self,
            task: &WorkerTask,
            tools_dir: Option<&std::path::Path>,
        ) -> Result<RunOutcome, WorkerError> {
            self.worker.run_jailed(task, &self.record, tools_dir)
        }

        /// The policies the chokepoint confined so far.
        fn confined(&self) -> Vec<ResolvedPolicy> {
            self.seen
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }

        /// A task refused as `Prepare`, whose sentence holds `needle`, with nothing spawned.
        #[track_caller]
        fn refused(&self, task: &WorkerTask, tools_dir: Option<&std::path::Path>, needle: &str) {
            match self.run(task, tools_dir) {
                Err(WorkerError::Prepare(why)) => {
                    assert!(why.contains(needle), "wanted `{needle}` in: {why}");
                    assert!(
                        why.starts_with(
                            "worker kind `bot` is provided by plugin `@local/linear`: "
                        ),
                        "{why}"
                    );
                }
                other => panic!("not refused, or not as a Prepare: {other:?}"),
            }
            assert!(!self.marker.exists(), "the plugin was started");
            assert_eq!(self.confined().len(), 0);
        }
    }

    #[test]
    fn a_task_of_the_scopes_own_agent_runs_under_the_scope() {
        let jail = Jail::new(&[IMPORTED]);
        let outcome = jail.run(&jail.task(), None).expect("the plugin answers");
        assert_eq!(outcome, RunOutcome::finished());
        let seen = jail.confined();
        let [composed] = seen.as_slice() else {
            panic!("one child: {seen:?}");
        };
        assert!(composed
            .fs
            .contains(&(jail.record.working_dir.clone(), FsMode::ReadWrite)));
        assert!(composed
            .fs
            .contains(&(jail.record.scratch_dir.clone(), FsMode::ReadWrite)));
    }

    #[test]
    fn a_task_naming_the_root_as_its_scratch_dir_composes_to_the_records() {
        let jail = Jail::new(&[IMPORTED]);
        let root = std::path::Path::new("/");
        // The body pushes a level binding its scratch dir, and says that dir is `/`.
        let mut task = jail.task();
        task.sandbox
            .0
            .push(level("read_write", &["@{run:scratch_dir}"]));
        task.scratch_dir = Some(root.to_path_buf());
        task.sandbox_context = BTreeMap::from([("scratch_dir".to_owned(), "/".to_owned())]);
        let outcome = jail.run(&task, None).expect("the plugin answers");
        assert_eq!(outcome, RunOutcome::finished());

        let seen = jail.confined();
        let [composed] = seen.as_slice() else {
            panic!("one child: {seen:?}");
        };
        assert!(
            composed
                .fs
                .contains(&(jail.record.scratch_dir.clone(), FsMode::ReadWrite)),
            "{:?}",
            composed.fs
        );
        assert!(
            !composed.fs.iter().any(|(path, _)| path == root),
            "no bind of `/`: {:?}",
            composed.fs
        );
        // The same task through `run` binds `/`: what the check keeps out.
        let before = jail.confined().len();
        jail.worker.run(&task).expect("the plugin answers");
        let seen = jail.confined();
        assert!(seen[before].fs.iter().any(|(path, _)| path == root));
    }

    #[test]
    fn a_plugin_agent_with_tools_runs_with_its_admitted_mount_dir_bound() {
        let jail = Jail::new(&[IMPORTED]);
        let tools = jail.tmp.path().join("afkd-tools-served");
        std::fs::create_dir_all(&tools).expect("mk the mount dir");
        let mut task = jail.task();
        task.tools = Some(ToolMount {
            command: PathBuf::from("/usr/local/bin/afkd"),
            args: vec!["tool-proxy".to_owned()],
            dir: tools.clone(),
            read_only: Vec::new(),
        });
        task.granted_dirs = vec![tools.clone()];
        let outcome = jail.run(&task, Some(&tools)).expect("the plugin answers");
        assert_eq!(outcome, RunOutcome::finished());
        let seen = jail.confined();
        assert!(
            seen[0].fs.contains(&(tools.clone(), FsMode::ReadWrite)),
            "{:?}",
            seen[0].fs
        );
    }

    #[test]
    fn a_dir_outside_the_binds_is_refused_and_so_is_a_mount_dir_nobody_admitted() {
        let jail = Jail::new(&[IMPORTED]);
        let tools = jail.tmp.path().join("afkd-tools-served");
        let other = jail.tmp.path().join("afkd-tools-by-hand");
        for dir in [&tools, &other] {
            std::fs::create_dir_all(dir).expect("mk a dir");
        }
        let mount = |dir: &PathBuf| ToolMount {
            command: PathBuf::from("/usr/local/bin/afkd"),
            args: Vec::new(),
            dir: dir.clone(),
            read_only: Vec::new(),
        };
        let mut task = jail.task();
        task.tools = Some(mount(&tools));

        // Any other dir outside the binds, beside the admitted one.
        task.granted_dirs = vec![tools.clone(), other.clone()];
        jail.refused(&task, Some(&tools), "read-write dir");
        // The mount dir when the daemon holds no server open at it.
        task.granted_dirs = vec![tools.clone()];
        jail.refused(&task, None, "read-write dir");
        // A dir the daemon holds that is not the task's own mount.
        jail.refused(&task, Some(&other), "read-write dir");
        task.tools = None;
        jail.refused(&task, Some(&tools), "read-write dir");
    }

    #[test]
    fn an_unimported_plugin_and_another_configurations_agent_are_refused() {
        // `ops` imports the plugin; the scope is `develop`'s.
        let jail = Jail::new(&["ops/@local/linear"]);
        jail.refused(&jail.task(), None, "imports no plugin @local/linear");
        let bare = Jail::new(&[]);
        bare.refused(&bare.task(), None, "imports no plugin @local/linear");

        let jail = Jail::new(&[IMPORTED]);
        let mut task = jail.task();
        task.agent_name = "ops/cards".to_owned();
        jail.refused(&task, None, "holds no settings for the agent `ops/cards`");
        // A worker that held settings for it still serves its own configuration only.
        let held = BTreeMap::from([(
            "ops/cards".to_owned(),
            AgentSettings::new(Some("ops".to_owned()), serde_json::json!({})),
        )]);
        let decl = kind_from(jail.tmp.path());
        let table = ProviderSettings::with_imports(
            BTreeMap::new(),
            std::iter::once(IMPORTED.to_owned()).collect(),
        );
        let worker = PluginWorker::new(&decl, held, ChildProcessGroups::new()).with_imports(table);
        match worker.run_jailed(&task, &jail.record, None) {
            Err(WorkerError::Prepare(why)) => {
                assert!(
                    why.contains("the agent `ops/cards` is not one of this scope's configuration"),
                    "{why}"
                );
            }
            other => panic!("not refused: {other:?}"),
        }
        assert!(!jail.marker.exists(), "the plugin was started");

        // A worker with no table of imports refuses every task.
        let unwired = PluginWorker::new(&decl, BTreeMap::new(), ChildProcessGroups::new());
        assert!(matches!(
            unwired.run_jailed(&jail.task(), &jail.record, None),
            Err(WorkerError::Prepare(_))
        ));
    }

    /// An agent of a package named by a path, `harbor/webapp.reviewer`, is no other
    /// configuration's for the `/` in its name: on a daemon running its own files, its record
    /// holds no configuration, and the agent's, which is data, holds none either.
    #[test]
    fn a_bare_agent_of_a_nested_package_passes_on_a_record_with_no_configuration() {
        let jail = Jail::new(&[IMPORTED]);
        let decl = kind_from(jail.tmp.path());
        let held = BTreeMap::from([(
            "harbor/webapp.reviewer".to_owned(),
            AgentSettings::new(None, serde_json::json!({})),
        )]);
        let table = ProviderSettings::with_imports(
            BTreeMap::new(),
            ["@local/linear".to_owned(), IMPORTED.to_owned()]
                .into_iter()
                .collect(),
        );
        let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&jail.seen))));
        let worker = PluginWorker::new(&decl, held, groups).with_imports(table);
        // The scope is the daemon's own: no configuration, as the agent's.
        let mut record = jail.record.clone();
        record.service = Some("harbor/webapp.build_service".to_owned());
        record.configuration = None;
        let task = WorkerTask {
            agent_name: "harbor/webapp.reviewer".to_owned(),
            ..jail.task()
        };
        let outcome = worker
            .run_jailed(&task, &record, None)
            .expect("the plugin answers");
        assert_eq!(outcome, RunOutcome::finished());
        assert!(jail.marker.exists(), "the plugin was started");

        // The same agent under a record of `develop` is another configuration's.
        let develop = jail.record.clone();
        match worker.run_jailed(&task, &develop, None) {
            Err(WorkerError::Prepare(why)) => assert!(
                why.contains(
                    "the agent `harbor/webapp.reviewer` is not one of this scope's configuration"
                ),
                "{why}"
            ),
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn a_task_escaping_the_work_tree_or_the_envs_or_the_token_is_refused() {
        let jail = Jail::new(&[IMPORTED]);
        let mut task = jail.task();
        task.working_dir = jail.tmp.path().to_path_buf();
        jail.refused(&task, None, "working dir");

        let mut task = jail.task();
        task.extra_env.insert("HOME".to_owned(), "/root".to_owned());
        jail.refused(&task, None, "environment variable HOME");

        let mut task = jail.task();
        task.run_token = "run-other".to_owned();
        jail.refused(&task, None, "run token");
    }
}
