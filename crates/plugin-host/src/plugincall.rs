//! A child for one call: a plugin action no running trigger child serves goes to a child of
//! its plugin started for that one call, behind the engine's [`PluginCalls`] seam. No pooling
//! and no `hello`: the request carries the `proto` and the `state_dir`, and the reply is a
//! trigger child's `call` reply, so a plugin answers both with one code path. A withable's scope
//! is one child for its block, `enter` first and `exit` last:
//!
//! ```text
//! → {"call":"call","proto":2,"action":"note","args":{…},"settings":{…},"state_dir":"…"}
//! ← {"ok":true}                           or {"ok":false,"error":"the board is archived"}
//! ← {"ok":true,"handle":{"id":…,"key":…,"fields":{…}}}  (an action that returns a handle)
//! → {"call":"enter","proto":2,"withable":"lock","args":{…},"settings":{},"state_dir":"…"}
//! → {"call":"exit","withable":"lock","args":{…}}
//! ```
//!
//! `settings` is the provider's own settings file, the one of the configuration the calling run's
//! service is declared under, read at each call from [`ProviderSettings`], so a reload reaches the
//! next call. `state_dir` is the plugin's own directory, made before the child starts. The calling
//! context's working dir, env, grants and sandbox reach the child, so a confined call fails closed
//! with no backend, and its grants gain the state directory read-write and the executable
//! read-only, which the child may write and run whatever its sandbox allows. The child is always
//! ended, its group killed by pgid, never by token, since a `parallel`'s branches share one
//! token. A scope's child is registered under a token no run kill covers, so its owed `exit`
//! still arrives however the block ended. stderr is teed into the run's output under
//! `[<install>:err]`, and its last lines, masked, are part of the error of a child that ends
//! before it answers.

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufReader;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use afkd_engine::action::{ActionEnd, PluginCalls, PluginScope};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::log::LogStream;
use afkd_engine::secret::Mask;
use afkd_engine::sync::{read_lock, write_lock, StopToken, STOP_POLL};
use afkd_engine::worktree::BackingStore;
use afkd_lang::Value;
use afkd_system::cgroup::OomKill;
use afkd_system::{
    drain_capturing, source_prefix, Capture, ChildProcessGroups, Pid, SpawnSpec, SpawnStdio,
};

use crate::jailed::{checked, Sent};
use crate::pluginaction::{
    call_args, scope_args, unmade, CallReply, Returns, ScopeRequest, ENTER, EXIT,
};
use crate::plugins::{ensure_state_dir, ActionProvider, Plugins};
// The one call this wire makes is the trigger child's `call`, by the same name, so the
// pipe gives it the same longer reply.
use crate::plugintrigger::{spawn_framer, CallFailure, Pipe, CALL, MAX_CALL_LINE};

/// How long one call may take before afkd gives up on its child: ten minutes, so a plugin can
/// wait out the rate limit of the service it calls inside the call. A field rather than read at
/// the call site, so the hang tests inject a short one.
const CALL_DEADLINE: Duration = Duration::from_secs(600);

/// How long a call waits to reap a child whose stdout just closed, so a crash reports its exit
/// status. The path is already failing, so it costs nothing anyone waits on.
const REAP_GRACE: Duration = Duration::from_millis(250);

/// How many of the last lines of a child's stderr are kept for its error.
const TAIL_LINES: usize = 5;

/// The most characters of those lines an error quotes: the last ones.
const TAIL_CHARS: usize = 2000;

/// Each provider's settings file as the JSON its call children are sent, by install name, under
/// its configuration on a daemon running several (`develop/@acme/kanban`), and the plugins each
/// configuration imports, named the same way, which a jailed body's request is held to. Minted
/// once and shared by every build; written only where a reload is applied.
#[derive(Debug, Default)]
pub struct ProviderSettings {
    table: RwLock<BTreeMap<String, serde_json::Value>>,
    imports: RwLock<BTreeSet<String>>,
}

impl ProviderSettings {
    /// The live table, holding `table` and no import: a jailed call through a table built so is
    /// refused, since no configuration imports anything.
    #[must_use]
    pub fn new(table: BTreeMap<String, serde_json::Value>) -> Arc<Self> {
        Self::with_imports(table, BTreeSet::new())
    }

    /// The live table, holding `table` and the plugins `imports` names, each under its
    /// configuration (`develop/@acme/kanban`).
    #[must_use]
    pub fn with_imports(
        table: BTreeMap<String, serde_json::Value>,
        imports: BTreeSet<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            table: RwLock::new(table),
            imports: RwLock::new(imports),
        })
    }

    /// What a child for one of `install`'s calls is sent, `install` named under the calling
    /// run's configuration: `{}` for a provider whose manifest declares no `[config]`.
    fn of(&self, install: &str) -> serde_json::Value {
        read_lock(&self.table)
            .get(install)
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()))
    }

    /// Holds `table` from now on, and returns the providers whose settings it changes. A provider
    /// arriving or leaving is no change: no older adapter can call one it did not know.
    pub fn apply(&self, table: BTreeMap<String, serde_json::Value>) -> Vec<String> {
        let old = std::mem::replace(&mut *write_lock(&self.table), table.clone());
        table
            .into_iter()
            .filter(|(install, new)| old.get(install).is_some_and(|old| old != new))
            .map(|(install, _)| install)
            .collect()
    }

    /// Holds `imports` from now on, so a reload that adds or drops an import reaches the next
    /// jailed call.
    pub fn apply_imports(&self, imports: BTreeSet<String>) {
        *write_lock(&self.imports) = imports;
    }

    /// Whether some configuration imports the plugin named `qualified`, `install` under the
    /// configuration of the run that calls it.
    pub(crate) fn imports(&self, qualified: &str) -> bool {
        read_lock(&self.imports).contains(qualified)
    }
}

/// Runs a plugin action in a child of its own. It holds the providers' table, since it outlives
/// the build, and reads settings at each call.
pub struct PluginCallAdapter {
    providers: BTreeMap<String, ActionProvider>,
    settings: Arc<ProviderSettings>,
    process_groups: Arc<ChildProcessGroups>,
    call_deadline: Duration,
}

// The settings table holds each provider's settings file, which may carry a token: the adapter
// is named by the providers it serves.
impl std::fmt::Debug for PluginCallAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginCallAdapter")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .field("call_deadline", &self.call_deadline)
            .finish_non_exhaustive()
    }
}

impl PluginCallAdapter {
    /// The adapter over every installed provider that declares actions or withables.
    pub fn new(
        plugins: &Plugins,
        settings: Arc<ProviderSettings>,
        process_groups: Arc<ChildProcessGroups>,
    ) -> Self {
        Self {
            providers: plugins.action_providers().clone(),
            settings,
            process_groups,
            call_deadline: CALL_DEADLINE,
        }
    }

    /// The same adapter with a shortened per-call deadline, for the hang tests.
    #[cfg(test)]
    fn with_call_deadline(mut self, deadline: Duration) -> Self {
        self.call_deadline = deadline;
        self
    }

    /// Starts `provider`'s child in `ctx`, its state directory `state_dir` granted, exchanges
    /// `line`, and ends it whichever way it went. A `jailed` call's child is also killed once
    /// `ctx`'s stop is cancelled, which is the scope that owns it ending.
    fn exchange(
        &self,
        provider: &ActionProvider,
        state_dir: &Path,
        line: &str,
        ctx: &RunContext,
        jailed: bool,
    ) -> Result<CallReply, String> {
        let mut child = Live::spawn(
            &provider.exec,
            &provider.install,
            state_dir,
            ctx.run_token.as_str(),
            ctx,
            &self.process_groups,
        )?;
        let reply = if jailed {
            let pgid = child.pipe.child.pgid();
            killing_on_cancel(&ctx.stop, &self.process_groups, pgid, || {
                child.call(CALL, line, self.call_deadline)
            })
        } else {
            child.call(CALL, line, self.call_deadline)
        };
        // Unconditional: a per-call child that outlived its call would accumulate for the
        // daemon's life.
        let ended = child.end();
        let line = reply.map_err(|failure| worded(&failure, &ended))?;
        decoded(&line, CALL)
    }

    /// The context a jailed body's request runs under, or why it is refused: the record's own,
    /// but for the working dir, backing store, environment, stack and token the request passes
    /// [`checked`] with. Refused first when the record's configuration imports no plugin
    /// `install`, so a body reaches only the plugins its configuration names.
    fn jailed_context(
        &self,
        install: &str,
        name: &str,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<RunContext, String> {
        if !self.settings.imports(&record.qualified(install)) {
            return Err(format!(
                "{install}.{name}: this scope's configuration imports no plugin {install}"
            ));
        }
        let passed = checked(
            record,
            Sent {
                work_dir: &sent.working_dir,
                read_write: &sent.backing_store.read_write,
                carveouts: &sent.backing_store.read_only,
                tools_dir: None,
                extra_env: &sent.extra_env,
                stack: &sent.sandbox,
                token: sent.run_token.as_str(),
            },
        )
        .map_err(|why| format!("{install}.{name}: {why}"))?;
        // Field by field: the context keeps the record's settings, mask, capture, scratch dir
        // and stop, and so its run context map.
        let mut ctx = record.clone();
        ctx.working_dir = passed.work_dir;
        ctx.backing_store = BackingStore::new(passed.read_write, passed.carveouts);
        ctx.extra_env = passed.extra_env;
        ctx.sandbox = passed.stack;
        ctx.run_token = RunToken::new(passed.token);
        Ok(ctx)
    }

    /// `call` in `ctx`; a `jailed` one is a jailed body's, whose child its scope's stop ends.
    fn call_in(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
        jailed: bool,
    ) -> Result<ActionEnd, String> {
        // Unreachable after the checker; a fault of the call, not a panic, before any spawn.
        let provider = self.providers.get(install).ok_or_else(|| {
            format!("{install}.{action}: no installed plugin {install} declares actions")
        })?;
        let (args, mut secrets) = call_args(install, &provider.schema, action, args)?;
        // Masked before the child starts, so its stderr cannot show what it was sent.
        ctx.mask.extend(&secrets);
        let settings = self.settings.of(&ctx.qualified(install));
        let returns = Returns::of(install, &provider.schema, action);
        let started = Instant::now();
        // A state directory that cannot be made fails the call as a spawn would, and nothing
        // is started.
        let (ok, error, made) = ensure_state_dir(provider.state_dir.as_deref())
            .and_then(|state_dir| {
                let request = afkd_wire::proto::to_line(&CallRequest {
                    call: CALL,
                    proto: provider.proto,
                    action,
                    args,
                    settings,
                    state_dir: &state_dir.to_string_lossy(),
                });
                self.exchange(provider, &state_dir, &request, ctx, jailed)
            })
            .and_then(|reply| reply.ended(action, returns))
            .unwrap_or_else(|problem| (false, problem, unmade(returns)));
        if let Some(returns) = returns {
            returns.secrets(&made, &mut secrets);
        }
        Ok(ActionEnd {
            ok,
            error,
            made,
            duration: started.elapsed(),
            secrets,
        })
    }
}

impl PluginCalls for PluginCallAdapter {
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        self.call_in(install, action, args, ctx, false)
    }

    /// Runs the call under `record`'s policy, narrowed by `sent`'s, after the checks of
    /// [`jailed_context`](Self::jailed_context): the install is one the record's configuration
    /// imports, the action one the provider declares, its arguments data and its child's
    /// directories, environment and token ones the record allows. The child is killed once
    /// `record`'s stop is cancelled.
    fn call_jailed(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<ActionEnd, String> {
        let ctx = self.jailed_context(install, action, sent, record)?;
        self.call_in(install, action, args, &ctx, true)
    }

    /// Runs the scope's setup as [`call_jailed`](Self::call_jailed) does a call, under the same
    /// checks. The scope's child is the caller's to end, and a scope dropped ends it.
    fn enter_jailed(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        let ctx = self.jailed_context(install, withable, sent, record)?;
        self.enter(install, withable, args, &ctx)
    }

    /// Starts a child for the scope, under a token no run kill covers, and sends it `enter`.
    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        // Unreachable after the checker.
        let provider = self.providers.get(install).ok_or_else(|| {
            format!("{install}.{withable}: no installed plugin {install} declares withables")
        })?;
        let (args, secrets) = scope_args(install, &provider.schema, withable, args)?;
        ctx.mask.extend(&secrets);
        let settings = self.settings.of(&ctx.qualified(install));
        let fault = |problem: String| format!("{install}.{withable}: {problem}");
        // A state directory that cannot be made faults the scope as a spawn would.
        let state_dir = ensure_state_dir(provider.state_dir.as_deref()).map_err(fault)?;
        let state_path = state_dir.to_string_lossy();
        let request = |call, proto, settings, state_dir| {
            afkd_wire::proto::to_line(&ScopeRequest {
                call,
                proto,
                withable,
                args: &args,
                settings,
                state_dir,
            })
        };
        let token = format!("scope~{}", ctx.run_token);
        let mut live = Live::spawn(
            &provider.exec,
            &provider.install,
            &state_dir,
            &token,
            ctx,
            &self.process_groups,
        )
        .map_err(fault)?;
        let reply = live.call(
            ENTER,
            &request(
                ENTER,
                Some(provider.proto),
                Some(&settings),
                Some(state_path.as_ref()),
            ),
            self.call_deadline,
        );
        let problem = match reply {
            // A refusal stands as written, whatever became of the child after it.
            Ok(answer) => match decoded(&answer, ENTER)
                .and_then(|reply| reply.agreed("the plugin refused to set the scope up"))
            {
                Ok(()) => {
                    return Ok(Box::new(CallScope {
                        live: Some(live),
                        exit: request(EXIT, None, None, None),
                        name: format!("{install}.{withable}"),
                        deadline: self.call_deadline,
                    }))
                }
                Err(problem) => {
                    live.end();
                    problem
                }
            },
            Err(failure) => worded(&failure, &live.end()),
        };
        Err(fault(problem))
    }
}

/// Runs `work`, and kills the process group `pgid` once `stop` is cancelled while it runs: a
/// jailed call's child belongs to the scope that asked for it, which ends with its stop. The
/// watcher is told when `work` returns and joined before this does, so it never outlives the
/// call, which ends the child itself.
fn killing_on_cancel<T>(
    stop: &StopToken,
    groups: &ChildProcessGroups,
    pgid: Pid,
    work: impl FnOnce() -> T,
) -> T {
    let (done, finished) = mpsc::channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || loop {
            if stop.is_cancelled() {
                groups.kill_registered_now(pgid);
                return;
            }
            if let Err(RecvTimeoutError::Disconnected) = finished.recv_timeout(STOP_POLL) {
                return;
            }
        });
        let out = work();
        drop(done);
        out
    })
}

/// Why an exchange that got no reply failed, worded by how its child ended: the OOM kill when
/// its cgroup ceiling killed it, since the pipe only saw it go; else, for a child gone before
/// it answered, the failure and the last lines of its stderr; else the failure alone.
fn worded(failure: &CallFailure, ended: &Ended) -> String {
    match (&ended.oom, failure) {
        (Some(oom), _) => oom.sentence(),
        (None, CallFailure::Gone(reason)) if !ended.stderr_tail.is_empty() => {
            format!("{reason}: {}", ended.stderr_tail)
        }
        (None, failure) => failure.reason().to_owned(),
    }
}

/// A child's last stderr lines as part of a one-line error: read as UTF-8 lossily and masked
/// whole, before anything is cut; then its blank lines dropped, the rest trimmed and joined by
/// ` | `, and no more than the last [`TAIL_CHARS`] characters of that, behind a `…`.
fn one_line(tail: &[u8], mask: &Mask) -> String {
    let line = mask
        .mask(&String::from_utf8_lossy(tail))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    match line.char_indices().nth_back(TAIL_CHARS) {
        Some((at, dropped)) => format!("…{}", &line[at + dropped.len_utf8()..]),
        None => line,
    }
}

/// A reply line decoded as the `call` reply, or why it is not one.
fn decoded(line: &str, call: &str) -> Result<CallReply, String> {
    serde_json::from_str(line).map_err(|err| format!("it wrote a malformed `{call}` reply: {err}"))
}

/// A withable's scope in a child of its own, held for the block, with its `exit` line built
/// at `enter`.
struct CallScope {
    /// Taken by `exit`; held on drop only when the scope was never exited.
    live: Option<Live>,
    exit: String,
    /// `<install>.<withable>`, as a teardown failure names it.
    name: String,
    deadline: Duration,
}

impl PluginScope for CallScope {
    /// Sends `exit`, then ends the child whichever way it answered.
    fn exit(mut self: Box<Self>) -> Result<(), String> {
        let Some(mut live) = self.live.take() else {
            return Ok(());
        };
        let reply = live.call(EXIT, &self.exit, self.deadline);
        let ended = live.end();
        reply
            .map_err(|failure| worded(&failure, &ended))
            .and_then(|line| decoded(&line, EXIT))
            .and_then(|reply| reply.agreed("the plugin refused to tear the scope down"))
            .map_err(|problem| format!("{} teardown: {problem}", self.name))
    }
}

impl Drop for CallScope {
    /// A scope dropped unexited still ends its child, with no `exit` sent.
    fn drop(&mut self) {
        if let Some(live) = self.live.take() {
            // No reply is reported here, so neither is how the child ended.
            live.end();
        }
    }
}

/// The request for one call: a `call` plus what a `hello` would have carried, the `proto`,
/// the provider's settings and the plugin's state directory.
#[derive(Debug, Serialize)]
struct CallRequest<'a> {
    call: &'static str,
    proto: u32,
    action: &'a str,
    args: serde_json::Map<String, serde_json::Value>,
    settings: serde_json::Value,
    state_dir: &'a str,
}

/// A plugin child spawned for one exchange.
struct Live {
    pipe: Pipe,
    process_groups: Arc<ChildProcessGroups>,
    /// Where the stderr reader sends the child's last lines once it has read them all.
    stderr_tail: mpsc::Receiver<Vec<u8>>,
    /// The run's mask, which those lines are quoted through.
    mask: Mask,
}

/// What an ended child leaves to word a failed exchange with.
struct Ended {
    /// Its OOM kill, when its cgroup ceiling killed it.
    oom: Option<OomKill>,
    /// The last lines it wrote to stderr, masked and on one line; empty when it wrote none.
    stderr_tail: String,
}

impl Live {
    /// Spawns `exec` through the chokepoint with `ctx`'s stack, its group under `token`. Beside
    /// the context's own grants, its plugin's `state_dir` is granted read-write and `exec`
    /// itself is bound read-only, so a jail need not name the plugin's folder.
    fn spawn(
        exec: &Path,
        tag: &str,
        state_dir: &Path,
        token: &str,
        ctx: &RunContext,
        process_groups: &Arc<ChildProcessGroups>,
    ) -> Result<Self, String> {
        // Field for field the `run_cmd` spec, which confines this child exactly as a command
        // beside it, plus the one directory of afkd's state the plugin keeps its own in and the
        // program itself, which a jail's lists need not name. Stdin is a pipe we must close.
        let mut granted = ctx.backing_store.read_write.clone();
        granted.push(state_dir.to_path_buf());
        let spec = SpawnSpec::new(exec)
            .current_dir(&ctx.working_dir)
            .granted_dirs(granted)
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .read_only_paths(vec![exec.to_path_buf()])
            .envs(ctx.extra_env.clone())
            .sandbox_context(ctx.run_context_map())
            .stdio(SpawnStdio::PipedDuplex);

        // The run's token, so its deadline and a force-abandon reach a wedged child.
        let mut child = process_groups
            .spawn_piped(token, &spec, &ctx.sandbox)
            .map_err(|err| format!("its executable {} could not be run: {err}", exec.display()))?;
        let Some(stdin) = child.take_stdin() else {
            // Unreachable with `PipedDuplex`; a child nothing can talk to is ended here.
            let _ = process_groups.end(child);
            return Err("its stdin could not be opened".to_owned());
        };
        let (replies, framer) = spawn_framer(child.take_stdout(), MAX_CALL_LINE);
        let stderr = child.take_stderr();
        // `None` headless still drains, so the child never wedges on a full stderr pipe.
        let capture = ctx.captured_output.as_ref().map(|capture| {
            (
                Arc::clone(&capture.sink),
                source_prefix(&capture.prefix, tag, LogStream::Stderr),
            )
        });
        let (kept, stderr_tail) = mpsc::channel();
        let diagnostics = thread::spawn(move || {
            if let Some(err) = stderr {
                let (_, tail) = drain_capturing(
                    BufReader::new(err),
                    capture
                        .as_ref()
                        .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                    LogStream::Stderr,
                    None,
                    Capture::LastLines(TAIL_LINES),
                );
                // The receiver outlives this thread, which is joined before the tail is read.
                let _ = kept.send(tail);
            }
        });
        Ok(Self {
            pipe: Pipe {
                stdin,
                replies,
                child,
                readers: vec![framer, diagnostics],
                reap_grace: REAP_GRACE,
            },
            process_groups: Arc::clone(process_groups),
            stderr_tail,
            mask: ctx.mask.clone(),
        })
    }

    /// Writes one call line and reads its reply, strictly one in, one out.
    fn call(&mut self, call: &str, line: &str, deadline: Duration) -> Result<String, CallFailure> {
        self.pipe.call(call, line, deadline)
    }

    /// Takes the child down, on every outcome: killed outright, since it has already answered
    /// or forfeited and a plugin ignoring SIGINT would hold the call for seconds.
    fn end(self) -> Ended {
        let Self {
            pipe,
            process_groups,
            stderr_tail,
            mask,
        } = self;
        // Killed before `end`, which would first wait out a cancelled branch's ladder.
        let oom = pipe.end(&process_groups, |pgid| {
            process_groups.kill_registered_now(pgid);
        });
        // `end` joined the stderr reader, so what it kept is here.
        let tail = stderr_tail.try_recv().unwrap_or_default();
        Ended {
            oom,
            stderr_tail: one_line(&tail, &mask),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::sync::{Mutex, PoisonError};

    use afkd_engine::action::Made;
    use afkd_engine::context::RunToken;
    use afkd_engine::log::CapturedOutput;
    use afkd_engine::payload::Item;
    use afkd_engine::process::ProcessGroups;
    use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::{Entries, SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, Confiner, FsMode, LaunchPlan, ResolvedPolicy};

    use crate::pluginaction::MAX_KEY;
    use crate::plugins::Plugins;
    use crate::plugintrigger::{Precall, ReplyLine};
    use afkd_wire::proto::MAX_LINE;

    use super::*;

    /// The manifest fixture's `@acme/kanban`, its `exec` the script each test writes, with
    /// one more action beside `move_to`: `note`, a string then a named-only `list[str]`
    /// defaulted to empty.
    fn manifest() -> String {
        format!(
            "{}\n[[action]]\nname = \"note\"\n\n  [[action.param]]\n  name = \"text\"\n  \
             type = \"str\"\n  required = true\n\n  [[action.param]]\n  name = \"labels\"\n  \
             type = \"list[str]\"\n  named_only = true\n  default = []\n",
            crate::testutil::manifest_v2::kanban_fixture("@acme/kanban")
                .replace("exec = \"afkd-kanban\"", "exec = \"bot\"")
        )
    }

    /// The plugins `@acme/kanban` is installed in, holding `body` as its executable — loaded
    /// through the **real** discovery walk, so `exec` and the schema are what production reads,
    /// each plugin's state directory under [`state_root`].
    fn installed(tmp: &Path, body: &str) -> Plugins {
        installed_of(tmp, "@acme/kanban", &manifest(), body)
    }

    /// The root of the state directories under the plugins root `tmp`: a directory with no
    /// manifest, which discovery skips.
    fn state_root(tmp: &Path) -> std::path::PathBuf {
        tmp.join("state")
    }

    /// [`installed`] over plugin `install`, whose manifest is `manifest`.
    fn installed_of(tmp: &Path, install: &str, manifest: &str, body: &str) -> Plugins {
        let dir = tmp.join(install);
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), manifest).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let (plugins, faults) = Plugins::load_from(tmp);
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        plugins.with_state_root(&state_root(tmp))
    }

    /// A settings table holding no provider's file: every child is sent `{}`.
    fn no_settings() -> Arc<ProviderSettings> {
        ProviderSettings::new(BTreeMap::new())
    }

    /// A context in `root`, whose working dir carries a space, which a spec built by
    /// string concatenation would not survive.
    fn ctx(root: &Path) -> RunContext {
        let work = root.join("a work tree");
        std::fs::create_dir_all(&work).expect("mk the working dir");
        RunContext::new(work, root.join("scratch"), RunToken::new("run-call"))
    }

    /// A `#!/bin/sh` plugin that logs the one line it reads into `seen`, then answers
    /// `reply` — a read-then-answer, so the fixture honours one-in-one-out.
    fn answering(seen: &Path, reply: &str) -> String {
        format!(
            "#!/bin/sh\n\
             IFS= read -r request\n\
             printf '%s\\n' \"$request\" >> '{seen}'\n\
             printf '%s\\n' '{reply}'\n",
            seen = seen.display()
        )
    }

    fn text(t: &str) -> Value {
        Value::Str(t.into())
    }

    /// `kanban:42` as code passes it to an action: a map of its fields.
    fn card() -> Value {
        Value::Map(Entries::from([
            ("id".to_owned(), text("42")),
            ("key".to_owned(), text("kanban:42")),
            ("title".to_owned(), text("Fix the \"login\" page — 看板")),
        ]))
    }

    /// Calls `action` with `args` through an adapter over `body`, in `ctx`, returning the
    /// result **and** the group census afterwards — which every case asserts, because the
    /// one unconditional teardown is what keeps a per-call child from accumulating.
    fn call_in(
        tmp: &Path,
        body: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> (Result<ActionEnd, String>, usize) {
        let providers = installed(tmp, body);
        let groups = ChildProcessGroups::new();
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(5));
        let end = adapter.call("@acme/kanban", action, args, ctx);
        (end, groups.tracked_groups())
    }

    fn call(
        tmp: &Path,
        body: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> (Result<ActionEnd, String>, usize) {
        call_in(tmp, body, action, args, &ctx(tmp))
    }

    /// A call's child that leaves a process in a session of its own, holding its pipes, does
    /// not hold the call.
    #[test]
    fn a_process_a_call_leaves_does_not_hold_it() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let left = tmp.path().join("left");
        let body = format!(
            "#!/bin/sh\nIFS= read -r request\n\
             setsid sh -c 'echo $$ > \"{left}\"; exec sleep 60' &\n\
             while [ ! -s \"{left}\" ]; do sleep 0.01; done\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            left = left.display()
        );
        let started = Instant::now();
        let (end, tracked) = call(
            tmp.path(),
            &body,
            "move_to",
            vec![(None, card()), (None, text("Done ✓"))],
        );
        let took = started.elapsed();
        let pid = std::fs::read_to_string(&left).expect("the plugin left a process");
        // SAFETY: `kill` takes a pid and a signal, no pointer.
        unsafe { libc::kill(pid.trim().parse().expect("a pid"), libc::SIGKILL) };
        assert!(end.expect("a bound call").ok);
        assert_eq!(tracked, 0);
        assert!(took < Duration::from_secs(30), "{took:?}");
    }

    #[test]
    fn one_request_with_its_arguments_bound_and_no_group_left_behind() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("calls.jsonl");
        let (end, tracked) = call(
            tmp.path(),
            &answering(&seen, r#"{"ok":true}"#),
            "move_to",
            vec![
                (None, card()),
                (
                    Some("note".into()),
                    text("two\nlines `$(id)` \"q\" — 注記 ✓"),
                ),
                (None, text("In Progress — 進行中")),
            ],
        );
        let end = end.expect("a bound call");
        assert!(end.ok && end.error.is_empty(), "{end:?}");
        assert_eq!(tracked, 0, "the call's group is deregistered");

        let logged = std::fs::read_to_string(&seen).expect("the plugin captured its call");
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 1, "one call, one line, no hello: {logged}");
        let request: serde_json::Value = serde_json::from_str(lines[0]).expect("valid JSON");
        assert_eq!(
            request,
            serde_json::json!({
                "call": "call",
                "proto": 2,
                "action": "move_to",
                "args": {
                    // A handle crosses as the item it names, nothing else of it.
                    "card": {"id": "42", "key": "kanban:42"},
                    "list": "In Progress — 進行中",
                    "at": "Top",
                    "note": "two\nlines `$(id)` \"q\" — 注記 ✓",
                },
                // The fixture's manifest declares no `[config]`.
                "settings": {},
                "state_dir": state_root(tmp.path()).join("@acme/kanban"),
            })
        );

        // A `list[str]` named-only param, given and defaulted.
        for (args, labels) in [
            (
                vec![
                    (None, text("")),
                    (
                        Some("labels".into()),
                        Value::List(vec![text("digest"), text("毎日")]),
                    ),
                ],
                serde_json::json!(["digest", "毎日"]),
            ),
            (vec![(None, text(""))], serde_json::json!([])),
        ] {
            std::fs::remove_file(&seen).expect("reset the log");
            let (end, _) = call(
                tmp.path(),
                &answering(&seen, r#"{"ok":true}"#),
                "note",
                args,
            );
            assert!(end.expect("binds").ok);
            let request: serde_json::Value =
                serde_json::from_str(std::fs::read_to_string(&seen).expect("logged").trim())
                    .expect("valid JSON");
            assert_eq!(
                request["args"],
                serde_json::json!({"text": "", "labels": labels})
            );
        }
    }

    /// A provider's settings file as `afkd_app::factories::provider_settings` types it: a string
    /// with quotes and wide glyphs, a list, and a duration in milliseconds.
    fn kanban_settings(token: &str) -> serde_json::Value {
        serde_json::json!({
            "token": token,
            "boards": ["看板 one", "two words"],
            "refresh": 60_000,
        })
    }

    #[test]
    fn each_call_sends_the_providers_settings_as_the_table_holds_them_then() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("calls.jsonl");
        let providers = installed(tmp.path(), &answering(&seen, r#"{"ok":true}"#));
        let first = kanban_settings("tok-1 — トークン \"q\"\nsecond line");
        let settings =
            ProviderSettings::new(BTreeMap::from([("@acme/kanban".to_owned(), first.clone())]));
        let adapter =
            PluginCallAdapter::new(&providers, Arc::clone(&settings), ChildProcessGroups::new())
                .with_call_deadline(Duration::from_secs(5));
        let note = || vec![(None, text("digest — 毎日"))];
        let sent = |n: usize| -> serde_json::Value {
            let logged = std::fs::read_to_string(&seen).expect("the plugin logged its calls");
            let line = logged.lines().nth(n).expect("the call was logged");
            serde_json::from_str(line).expect("valid JSON")
        };

        let end = adapter.call("@acme/kanban", "note", note(), &ctx(tmp.path()));
        assert!(end.expect("a result").ok);
        assert_eq!(sent(0)["settings"], first);

        // A reload swaps the table between two calls of the same adapter: the next call
        // reads the new file, with no rebuild.
        let second = kanban_settings("tok-2");
        let changed = settings.apply(BTreeMap::from([(
            "@acme/kanban".to_owned(),
            second.clone(),
        )]));
        assert_eq!(changed, ["@acme/kanban"]);
        let end = adapter.call("@acme/kanban", "note", note(), &ctx(tmp.path()));
        assert!(end.expect("a result").ok);
        assert_eq!(sent(1)["settings"], second);
    }

    #[test]
    fn a_scope_is_one_child_sent_the_settings_on_enter_only() {
        // A scope is one child for its block: `enter` carries the protocol and the
        // provider's settings, and `exit` goes to the child `enter` already told, repeating
        // its withable and args with no `proto` or `settings`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let providers = installed(tmp.path(), &scoped(&seen, OK, OK));
        let held = kanban_settings("tok — 錠 ✓");
        let settings =
            ProviderSettings::new(BTreeMap::from([("@acme/kanban".to_owned(), held.clone())]));
        let groups = ChildProcessGroups::new();
        let adapter = PluginCallAdapter::new(&providers, settings, Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(5));
        let scope = adapter
            .enter("@acme/kanban", "lock", lock_card(), &ctx(tmp.path()))
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        assert_eq!(groups.tracked_groups(), 1, "the child lives for the block");
        assert_eq!(logged(&seen).len(), 1, "only `enter` so far");
        scope.exit().expect("the scope is torn down");
        assert_eq!(groups.tracked_groups(), 0, "ended after `exit`");

        let requests = logged(&seen);
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert_eq!(requests[0].0, requests[1].0, "one child for the scope");
        let state_dir = state_root(tmp.path()).join("@acme/kanban");
        assert_eq!(
            requests[0].1,
            serde_json::json!({
                "call": "enter",
                "proto": 2,
                "withable": "lock",
                "args": lock_args(),
                "settings": held,
                "state_dir": state_dir,
            })
        );
        assert_eq!(
            requests[1].1,
            serde_json::json!({"call": "exit", "withable": "lock", "args": lock_args()})
        );
    }

    /// On a daemon running several configurations, a call is sent the settings of the
    /// configuration its run's service is declared under, in `call` and in `enter`, a
    /// namespaced instance's too. A run of no configuration, a daemon's on its own files or a
    /// script's, is sent the bare entry's. No run is sent another configuration's.
    #[test]
    fn a_services_call_sends_its_configurations_settings_and_a_bare_one_the_bare_entrys() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let settings = ProviderSettings::new(BTreeMap::from([
            ("@acme/kanban".to_owned(), kanban_settings("bare — 素")),
            (
                "develop/@acme/kanban".to_owned(),
                kanban_settings("develop — 開発 \"q\"\nline 2"),
            ),
            ("ops/@acme/kanban".to_owned(), kanban_settings("ops — 運用")),
        ]));

        let calls = tmp.path().join("calls");
        let seen = tmp.path().join("calls.jsonl");
        let providers = installed(&calls, &answering(&seen, r#"{"ok":true}"#));
        let adapter =
            PluginCallAdapter::new(&providers, Arc::clone(&settings), ChildProcessGroups::new())
                .with_call_deadline(Duration::from_secs(5));
        let runs = [
            (
                Some(("develop/builder", Some("develop"))),
                "develop — 開発 \"q\"\nline 2",
            ),
            (Some(("builder", None)), "bare — 素"),
            (None, "bare — 素"),
        ];
        for (service, _) in runs {
            let run = ctx(tmp.path());
            let run = match service {
                Some((service, Some(configuration))) => {
                    run.with_service(service).with_configuration(configuration)
                }
                Some((service, None)) => run.with_service(service),
                None => run,
            };
            let end = adapter.call("@acme/kanban", "note", vec![(None, text("x"))], &run);
            assert!(end.expect("a result").ok, "{service:?}");
        }
        let sent: Vec<serde_json::Value> = std::fs::read_to_string(&seen)
            .expect("the plugin logged its calls")
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid JSON"))
            .map(|request| request["settings"].clone())
            .collect();
        let expected: Vec<_> = runs
            .iter()
            .map(|(_, token)| kanban_settings(token))
            .collect();
        assert_eq!(sent, expected);

        let scopes = tmp.path().join("scopes");
        let scope_seen = tmp.path().join("scope.log");
        let providers = installed(&scopes, &scoped(&scope_seen, OK, OK));
        let adapter = PluginCallAdapter::new(&providers, settings, ChildProcessGroups::new())
            .with_call_deadline(Duration::from_secs(5));
        let run = ctx(tmp.path())
            .with_service("develop/ops::worker.3")
            .with_configuration("develop");
        adapter
            .enter("@acme/kanban", "lock", lock_card(), &run)
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"))
            .exit()
            .expect("the scope is torn down");
        let requests = logged(&scope_seen);
        assert_eq!(
            requests[0].1["settings"],
            kanban_settings("develop — 開発 \"q\"\nline 2")
        );
    }

    #[test]
    fn applying_a_table_names_only_the_providers_whose_settings_changed() {
        let table = |entries: &[(&str, serde_json::Value)]| {
            entries
                .iter()
                .map(|(install, value)| (install.to_string(), value.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        let settings = ProviderSettings::new(table(&[
            ("@acme/kanban", kanban_settings("tok-1")),
            ("@acme/same", serde_json::json!({"refresh": 60_000})),
            ("@acme/leaves", serde_json::json!({"token": "x"})),
        ]));
        let changed = settings.apply(table(&[
            ("@acme/arrives", serde_json::json!({"token": "y"})),
            ("@acme/kanban", kanban_settings("tok-2")),
            ("@acme/same", serde_json::json!({"refresh": 60_000})),
        ]));
        assert_eq!(
            changed,
            ["@acme/kanban"],
            "an arrival, a departure and an equal value are no change"
        );
        assert_eq!(settings.of("@acme/kanban"), kanban_settings("tok-2"));
        assert_eq!(settings.of("@acme/leaves"), serde_json::json!({}));
        assert_eq!(
            settings.of("@acme/arrives"),
            serde_json::json!({"token": "y"})
        );
    }

    /// Every way a call can fail to succeed, each a false result naming why — the call's
    /// `<leaf>.Error`, which the code may read — and each leaving **no** tracked group: a
    /// refusal carries the plugin's own error, or says it refused; a broken wire, a missing
    /// program and a hung plugin name the problem. A hung plugin is cut off at the injected
    /// deadline, well inside the 600 s it would sleep.
    ///
    /// A child speaking **out of turn** before the call is a race a live fixture pins only
    /// probabilistically; the rule is [`Precall`]'s, pinned below. An over-cap reply is pinned
    /// below too, beside the longest reply that is read.
    #[test]
    fn every_unsuccessful_call_is_a_false_result_naming_why() {
        enum Says {
            Exactly(&'static str),
            Naming(&'static [&'static str]),
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let read_then = |rest: &str| Some(format!("#!/bin/sh\nIFS= read -r request\n{rest}"));
        let refusing = |reply: &str| Some(answering(&tmp.path().join("calls.jsonl"), reply));
        let answers = Duration::from_secs(5);
        let rows = [
            (
                "a refusal saying why",
                refusing(r#"{"ok":false,"error":"the board is archived — 保管済み"}"#),
                answers,
                Says::Exactly("the board is archived — 保管済み"),
            ),
            (
                "a refusal with an empty error",
                refusing(r#"{"ok":false,"error":""}"#),
                answers,
                Says::Exactly("the plugin refused the action"),
            ),
            (
                "a refusal with no error",
                refusing(r#"{"ok":false}"#),
                answers,
                Says::Exactly("the plugin refused the action"),
            ),
            (
                "a crash",
                read_then("exit 3\n"),
                answers,
                Says::Naming(&["it exited with status 3"]),
            ),
            (
                "a malformed reply",
                read_then("printf '%s\\n' 'not json — 壊れた'\n"),
                answers,
                Says::Naming(&["it wrote a malformed `call` reply"]),
            ),
            (
                "a hung plugin",
                read_then("sleep 600\n"),
                Duration::from_millis(200),
                Says::Naming(&["did not answer `call` within 0.2s"]),
            ),
            (
                "a missing program",
                None,
                answers,
                Says::Naming(&["could not be run", "bot"]),
            ),
        ];
        for (tag, script, deadline, says) in rows {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per row");
            let providers = installed(&root, script.as_deref().unwrap_or("#!/bin/sh\n"));
            if script.is_none() {
                std::fs::remove_file(root.join("@acme/kanban/bot")).expect("unbuild the plugin");
            }
            let groups = ChildProcessGroups::new();
            let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
                .with_call_deadline(deadline);
            let started = Instant::now();
            let end = adapter
                .call("@acme/kanban", "note", vec![(None, text("x"))], &ctx(&root))
                .unwrap_or_else(|fault| panic!("{tag}: a result, not a fault: {fault}"));
            assert!(!end.ok, "{tag}");
            match says {
                Says::Exactly(error) => assert_eq!(end.error, error, "{tag}"),
                Says::Naming(needles) => {
                    for needle in needles {
                        assert!(end.error.contains(needle), "{tag}: {}", end.error);
                    }
                }
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{tag}");
            assert_eq!(groups.tracked_groups(), 0, "{tag} left a group behind");
        }
    }

    #[test]
    fn an_oom_killed_call_names_its_ceiling() {
        use afkd_system::cgroup::{fake, Ceiling, MemoryCeilings};
        let ended = |oom, stderr_tail: &str| Ended {
            oom,
            stderr_tail: stderr_tail.to_owned(),
        };
        let oom = Some(OomKill { ceiling: 64 << 20 });
        let gone = CallFailure::Gone("it exited with status 137".to_owned());
        let missed = CallFailure::Missed("it did not answer `call` within 1s".to_owned());
        let broken = CallFailure::Broken("it wrote a line with no call outstanding".to_owned());
        // The OOM kill says why, whatever the child wrote.
        assert_eq!(
            worded(&gone, &ended(oom, "確保中…")),
            "it ran out of memory (killed at its 64M memory ceiling)"
        );
        // A child gone on its own is quoted, and only such a child.
        assert_eq!(
            worded(&gone, &ended(None, "確保中…")),
            "it exited with status 137: 確保中…"
        );
        assert_eq!(worded(&gone, &ended(None, "")), gone.reason());
        for failure in [missed, broken] {
            assert_eq!(worded(&failure, &ended(None, "確保中…")), failure.reason());
        }

        // Through a capped chokepoint: the action's child marks its own scope killed, as the
        // kernel would, and goes without answering, so the action's error names the OOM.
        let tmp = tempfile::tempdir().expect("tempdir");
        let (scopes, runs, _) = fake::capped(
            &tmp.path().join("cgroup"),
            Ceiling {
                memory: 256 << 20,
                swap: 0,
            },
        )
        .expect("the fake scopes");
        let body = format!(
            "#!/bin/sh\nIFS= read -r request\nfor d in '{}'/*/; do echo 'oom_kill 1' > \"$d/memory.events\"; done\nexit 137\n",
            runs.display()
        );
        let providers = installed(&tmp.path().join("plugins"), &body);
        let groups = ChildProcessGroups::build(None, Arc::new(MemoryCeilings::Capped(scopes)));
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(5));
        let end = adapter
            .call(
                "@acme/kanban",
                "note",
                vec![(None, text("ふくらむ — swells"))],
                &ctx(tmp.path()),
            )
            .expect("the call binds");
        assert!(!end.ok);
        assert_eq!(
            end.error,
            "it ran out of memory (killed at its 256M memory ceiling)"
        );
        assert_eq!(groups.tracked_groups(), 0);
        assert_eq!(std::fs::read_dir(&runs).expect("runs").count(), 0);
    }

    /// A secret a run holds, which its plugin may write back.
    const SECRET: &str = "tok-秘密-123";

    #[test]
    fn a_child_gone_before_it_answered_is_quoted_by_its_last_stderr_lines_masked() {
        // Seven lines, one blank: the last five are kept, the blank one dropped, each trimmed,
        // and the secret the run holds shows as `***`, whether or not the run keeps output.
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = format!(
            "#!/bin/sh\nIFS= read -r request\n\
             printf '%s\\n' 'first — dropped' 'second — dropped' '  Traceback: 認証 ✓  ' '' \
             'token {SECRET} rejected' '  File \"bot.py\"' 'RuntimeError: 失敗' 1>&2\n\
             exit 3\n"
        );
        for captured in [false, true] {
            let sink = Arc::new(RecordingSink::new());
            let mut ctx = ctx(tmp.path());
            ctx.mask.add(SECRET);
            ctx.captured_output = captured.then(|| CapturedOutput {
                sink: Arc::clone(&sink) as Arc<dyn afkd_engine::log::LogSink>,
                prefix: Arc::from(b"[digest] ".as_slice()),
                node: None,
            });
            let (end, tracked) = call_in(tmp.path(), &body, "note", vec![(None, text("x"))], &ctx);
            assert_eq!(
                end.expect("a result").error,
                "it exited with status 3: Traceback: 認証 ✓ | token *** rejected | \
                 File \"bot.py\" | RuntimeError: 失敗",
                "captured {captured}"
            );
            assert_eq!(tracked, 0);
        }
    }

    #[test]
    fn a_child_that_wrote_nothing_or_missed_its_deadline_is_not_quoted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, rest, deadline, error) in [
            (
                "silent",
                "exit 3\n",
                Duration::from_secs(5),
                "it exited with status 3",
            ),
            (
                "hung",
                "echo 'waiting — 待機' >&2\nsleep 600\n",
                Duration::from_millis(200),
                "it did not answer `call` within 0.2s",
            ),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per row");
            let providers = installed(&root, &format!("#!/bin/sh\nIFS= read -r request\n{rest}"));
            let (adapter, _) = adapter(&providers, deadline);
            let end = adapter
                .call("@acme/kanban", "note", vec![(None, text("x"))], &ctx(&root))
                .expect("a result");
            assert_eq!(end.error, error, "{tag}");
        }
    }

    #[test]
    fn a_scopes_child_that_dies_is_quoted_at_enter_and_at_exit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let at_enter = installed(
            &tmp.path().join("enter"),
            "#!/bin/sh\nIFS= read -r request\necho 'no lock — 錠' >&2\nexit 4\n",
        );
        let (entering, _) = adapter(&at_enter, Duration::from_secs(5));
        let Err(err) = entering.enter("@acme/kanban", "lock", lock_card(), &ctx(tmp.path())) else {
            panic!("the scope was set up");
        };
        assert_eq!(
            err,
            "@acme/kanban.lock: it exited with status 4: no lock — 錠"
        );

        let at_exit = installed(
            &tmp.path().join("exit"),
            "#!/bin/sh\nIFS= read -r request\nprintf '%s\\n' '{\"ok\":true}'\n\
             IFS= read -r request\necho 'lock lost — 失効' >&2\nexit 5\n",
        );
        let (leaving, groups) = adapter(&at_exit, Duration::from_secs(5));
        let scope = leaving
            .enter("@acme/kanban", "lock", lock_card(), &ctx(tmp.path()))
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        assert_eq!(
            scope.exit(),
            Err("@acme/kanban.lock teardown: it exited with status 5: lock lost — 失効".to_owned())
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_jail_that_cannot_start_the_plugin_says_so_in_the_error() {
        // The launcher stands in for bubblewrap: it is given the program it was to run, writes
        // bubblewrap's words for one that is not there, and exits as it does.
        struct NoProgram;
        impl Confiner for NoProgram {
            fn confine(&self, _: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                let script = "echo \"bwrap: execvp $0: No such file or directory\" >&2; exit 1";
                Ok(LaunchPlan {
                    launcher: ["/bin/sh", "-c", script].map(str::to_owned).to_vec(),
                    env: Vec::new(),
                })
            }
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = installed(tmp.path(), "#!/bin/sh\n");
        let groups = ChildProcessGroups::with_confiner(Box::new(NoProgram));
        let adapter = PluginCallAdapter::new(&providers, importing(&[KANBAN]), groups)
            .with_call_deadline(Duration::from_secs(5));
        let record = record(tmp.path());
        let end = adapter
            .call_jailed(
                "@acme/kanban",
                "note",
                vec![(None, text("x"))],
                &record,
                &record,
            )
            .expect("a result");
        assert_eq!(
            end.error,
            format!(
                "it exited with status 1: bwrap: execvp {}: No such file or directory",
                tmp.path().join("@acme/kanban/bot").display()
            )
        );
    }

    #[test]
    fn a_long_tail_is_masked_whole_and_cut_to_its_last_characters() {
        let mask = Mask::default();
        mask.add(SECRET);
        assert_eq!(one_line(b"", &mask), "");
        assert_eq!(one_line(b"  \n\n", &mask), "");
        assert_eq!(one_line(b"raw \xFF\n", &mask), "raw \u{FFFD}");
        let at_most = "界".repeat(TAIL_CHARS);
        assert_eq!(one_line(at_most.as_bytes(), &mask), at_most);
        // The cut falls inside the secret, which was masked before it.
        let kept = "界".repeat(TAIL_CHARS - 2);
        let long = format!("head {SECRET}{kept}\n");
        assert_eq!(one_line(long.as_bytes(), &mask), format!("…**{kept}"));
    }

    #[test]
    fn a_call_or_scope_that_does_not_bind_faults_and_spawns_nothing() {
        // What does not bind — an undeclared action or withable, a parameter it does not
        // have, a value of the wrong type, an install that declares none — is a fault, and
        // no child is spawned. The plugin would leave a marker if it ran, so a pass cannot
        // be a spawn that happened to fail.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("ran.marker");
        let body = format!("#!/bin/sh\n: > '{}'\n", marker.display());
        let providers = installed(tmp.path(), &body);
        let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
        let colour = || (Some("colour".to_owned()), text("red"));
        for (install, action, args, want) in [
            (
                "@acme/kanban",
                "frobnicate",
                vec![],
                "@acme/kanban.frobnicate: plugin `@acme/kanban` declares no action frobnicate",
            ),
            (
                "@acme/kanban",
                "note",
                vec![colour()],
                "@acme/kanban.note: has no parameter colour",
            ),
            (
                "@acme/kanban",
                "move_to",
                vec![(None, text("kanban:42")), (None, text("Done"))],
                "@acme/kanban.move_to: parameter card takes kanban.Card, and was given \"kanban:42\"",
            ),
            (
                "@other/board",
                "note",
                vec![],
                "@other/board.note: no installed plugin @other/board declares actions",
            ),
        ] {
            assert_eq!(
                adapter.call(install, action, args, &ctx(tmp.path())),
                Err(want.to_owned())
            );
        }
        for (install, withable, args, want) in [
            (
                "@acme/kanban",
                "frobnicate",
                lock_card(),
                "@acme/kanban.frobnicate: plugin `@acme/kanban` declares no withable frobnicate",
            ),
            (
                "@acme/kanban",
                "lock",
                vec![(None, card()), colour()],
                "@acme/kanban.lock: has no parameter colour",
            ),
            (
                "@other/board",
                "lock",
                lock_card(),
                "@other/board.lock: no installed plugin @other/board declares withables",
            ),
        ] {
            let Err(err) = adapter.enter(install, withable, args, &ctx(tmp.path())) else {
                panic!("{want}: the scope was set up");
            };
            assert_eq!(err, want);
        }
        assert_eq!(groups.tracked_groups(), 0);

        // A jailed body's calls and scopes are refused in the same words, and nothing is
        // confined.
        let (adapter, groups, confined) = recording(&providers, &[KANBAN]);
        let record = record(tmp.path());
        assert_eq!(
            adapter.call_jailed("@acme/kanban", "frobnicate", vec![], &record, &record),
            Err(
                "@acme/kanban.frobnicate: plugin `@acme/kanban` declares no action frobnicate"
                    .to_owned()
            )
        );
        let Err(err) =
            adapter.enter_jailed("@acme/kanban", "frobnicate", lock_card(), &record, &record)
        else {
            panic!("the scope was set up");
        };
        assert_eq!(
            err,
            "@acme/kanban.frobnicate: plugin `@acme/kanban` declares no withable frobnicate"
        );
        // A value that is no data of the parameter's type is refused there too.
        assert!(adapter
            .call_jailed(
                "@acme/kanban",
                "move_to",
                vec![(None, text("kanban:42")), (None, text("Done"))],
                &record,
                &record
            )
            .is_err());
        assert!(confined
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());
        assert_eq!(groups.tracked_groups(), 0);
        assert!(!marker.exists(), "nothing was spawned");
    }

    #[test]
    fn the_child_runs_in_the_contexts_working_dir_with_its_env() {
        // The service's `work_dir` and `env` reach the child exactly as they reach a `$`
        // line: the realistic value carries wide glyphs and spaces.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("seen");
        let body = format!(
            "#!/bin/sh\nIFS= read -r request\n\
             printf '%s\\n' \"$PWD\" \"$KANBAN_PROBE\" > '{seen}'\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            seen = seen.display()
        );
        let mut ctx = ctx(tmp.path());
        ctx.extra_env
            .insert("KANBAN_PROBE".into(), "probe — 試験 ✓ two words".into());
        let (end, _) = call_in(tmp.path(), &body, "note", vec![(None, text("x"))], &ctx);
        assert!(end.expect("a result").ok);
        let seen = std::fs::read_to_string(&seen).expect("the child wrote what it saw");
        assert_eq!(
            seen.lines().collect::<Vec<_>>(),
            [
                ctx.working_dir.to_string_lossy().as_ref(),
                "probe — 試験 ✓ two words"
            ]
        );
    }

    #[test]
    fn the_childs_stderr_is_teed_under_its_install_name() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = "#!/bin/sh\nIFS= read -r request\n\
             printf '%s\\n' 'Traceback (most recent call last):' \
             '  RuntimeError: 認証に失敗しました' 1>&2\n\
             printf '%s\\n' '{\"ok\":true}'\n";
        let sink = Arc::new(RecordingSink::new());
        let mut ctx = ctx(tmp.path());
        ctx.captured_output = Some(CapturedOutput {
            sink: Arc::clone(&sink) as Arc<dyn afkd_engine::log::LogSink>,
            prefix: Arc::from(b"[digest] ".as_slice()),
            node: None,
        });
        let (end, _) = call_in(tmp.path(), body, "note", vec![(None, text("x"))], &ctx);
        assert!(end.expect("a result").ok, "stderr is not protocol");
        let logged = sink.texts().join("");
        for line in [
            "Traceback (most recent call last):",
            "  RuntimeError: 認証に失敗しました",
        ] {
            assert!(
                logged.contains(&format!("[digest] [@acme/kanban:err] {line}")),
                "{logged}"
            );
        }
        assert!(
            !logged.contains("\"ok\""),
            "the reply is protocol: {logged}"
        );
    }

    /// A one-key sandbox policy attachment.
    fn policy(key: &str, value: &str) -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(vec![SettingsEntry {
            key: key.into(),
            line: 0,
            value: Some(SettingsValue::Scalar(value.into())),
            block: None,
        }]))
    }

    /// A sandbox whose network reaches nothing, `network []`.
    fn no_network() -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(vec![SettingsEntry {
            key: "network".into(),
            line: 0,
            value: Some(SettingsValue::List(Vec::new())),
            block: None,
        }]))
    }

    #[test]
    fn the_spawn_carries_the_contexts_sandbox_stack_to_the_chokepoint() {
        // A call inside `jailed NAME` is confined as the `$` line beside it is: the
        // context's whole stack reaches the one spawn chokepoint. Observed at a recording
        // confiner.
        use afkd_engine::sandbox::LaunchPlan;
        use afkd_sandbox::{ConfinementError, Confiner, FsMode, ResolvedPolicy};
        use std::sync::Mutex;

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

        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = installed(tmp.path(), &scoped(&tmp.path().join("calls.log"), OK, OK));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups));
        let ro = tmp.path().join("ro");
        let ctx = ctx(tmp.path()).with_sandbox(SandboxStack(vec![
            no_network(),
            policy("read_only", &ro.to_string_lossy()),
        ]));
        let end = adapter
            .call("@acme/kanban", "note", vec![(None, text("x"))], &ctx)
            .expect("a result");
        assert!(end.ok, "{end:?}");
        // A scope's child is confined the same way.
        adapter
            .enter("@acme/kanban", "lock", lock_card(), &ctx)
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"))
            .exit()
            .expect("the scope is torn down");

        let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(seen.len(), 2, "a call's child and a scope's");
        let root = state_root(tmp.path());
        let state_dir = root.join("@acme/kanban");
        for composed in seen.iter() {
            assert!(composed.network.reaches_nothing(), "{composed:?}");
            assert!(
                composed.fs.contains(&(ro.clone(), FsMode::ReadOnly)),
                "{:?}",
                composed.fs
            );
            // No path of the stack reaches the working dir, so it is the backend's to show
            // empty: the child still starts there.
            assert_eq!(
                composed.hidden_working_dir.as_ref(),
                Some(&ctx.working_dir),
                "{composed:?}"
            );
            // The plugin's program is bound whatever the stack says, and nothing else of its
            // folder.
            let plugin_dir = tmp.path().join("@acme/kanban");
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
            // The plugin's state directory is writable whatever the stack says, and it is the
            // only thing of the state root the child is given.
            assert!(
                composed
                    .fs
                    .contains(&(state_dir.clone(), FsMode::ReadWrite)),
                "{:?}",
                composed.fs
            );
            let under_root: Vec<_> = composed
                .fs
                .iter()
                .filter(|(path, _)| path.starts_with(&root))
                .collect();
            assert_eq!(
                under_root,
                [&(state_dir.clone(), FsMode::ReadWrite)],
                "{:?}",
                composed.fs
            );
        }
    }

    #[test]
    fn a_call_whose_state_dir_cannot_be_made_spawns_nothing() {
        // A file where the plugin's state directory goes: the call is a false result naming
        // it, the scope a fault naming it, and no child is started for either.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("ran.marker");
        let body = format!(
            "#!/bin/sh\n: > '{}'\nprintf '%s\\n' '{{\"ok\":true}}'\n",
            marker.display()
        );
        let providers = installed(tmp.path(), &body);
        let blocked = state_root(tmp.path()).join("@acme/kanban");
        std::fs::create_dir_all(blocked.parent().expect("a scope")).expect("mk the scope");
        std::fs::write(&blocked, "a file — ファイル").expect("plant a file");
        let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
        let refusal = format!(
            "its state directory {} is not a directory",
            blocked.display()
        );

        let end = adapter
            .call(
                "@acme/kanban",
                "note",
                vec![(None, text("x"))],
                &ctx(tmp.path()),
            )
            .expect("the call binds");
        assert_eq!(
            (end.ok, end.error.as_str()),
            (false, refusal.as_str()),
            "{end:?}"
        );
        let Err(fault) = adapter.enter("@acme/kanban", "lock", lock_card(), &ctx(tmp.path()))
        else {
            panic!("the scope was set up");
        };
        assert_eq!(fault, format!("@acme/kanban.lock: {refusal}"));
        assert!(!marker.exists(), "no child was started");
        assert_eq!(groups.tracked_groups(), 0);
        assert!(blocked.is_file(), "the file is left as it was");
    }

    #[test]
    fn a_confined_call_fails_closed_with_no_backend() {
        // ADR-0011 §5: a non-empty stack on a host with no confiner never spawns
        // unconfined. The plugin would answer `ok` if it ran.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("calls.jsonl");
        let providers = installed(tmp.path(), &answering(&marker, r#"{"ok":true}"#));
        let groups = ChildProcessGroups::new();
        assert!(!groups.has_confiner(), "the fixture installs no backend");
        let ctx = ctx(tmp.path()).with_sandbox(SandboxStack(vec![no_network()]));
        let end = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
            .call("@acme/kanban", "note", vec![(None, text("x"))], &ctx)
            .expect("a result");
        assert!(!end.ok);
        assert!(end.error.contains("could not be run"), "{}", end.error);
        assert!(!marker.exists(), "nothing ran");
        assert_eq!(groups.tracked_groups(), 0);
    }

    // --- a withable's scope in a child of its own: `enter`, the block, `exit` ---

    /// The reply a hung plugin never gives: it sleeps instead.
    const HANG: &str = "hang";
    const OK: &str = r#"{"ok":true}"#;

    /// A `#!/bin/sh` plugin that serves every line it reads: it logs its pid and the line
    /// into `seen`, then answers `enter` with `enter` and anything else with `exit`, or
    /// sleeps for a [`HANG`].
    fn scoped(seen: &Path, enter: &str, exit: &str) -> String {
        format!(
            "#!/bin/sh\nwhile IFS= read -r request; do\n\
             \x20 printf '%s %s\\n' \"$$\" \"$request\" >> '{seen}'\n\
             \x20 case $request in\n\
             \x20   *'\"call\":\"enter\"'*) reply='{enter}' ;;\n\
             \x20   *) reply='{exit}' ;;\n\
             \x20 esac\n\
             \x20 if [ \"$reply\" = {HANG} ]; then sleep 600; fi\n\
             \x20 printf '%s\\n' \"$reply\"\n\
             done\n",
            seen = seen.display()
        )
    }

    /// Each request the plugin logged into `seen`: the pid that read it, and the request.
    fn logged(seen: &Path) -> Vec<(String, serde_json::Value)> {
        std::fs::read_to_string(seen)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (pid, request) = line.split_once(' ').expect("a pid, then the request");
                let request = serde_json::from_str(request).expect("the request is JSON");
                (pid.to_owned(), request)
            })
            .collect()
    }

    /// An adapter over `providers` whose per-request deadline is `deadline`, and its groups.
    fn adapter(
        providers: &Plugins,
        deadline: Duration,
    ) -> (PluginCallAdapter, Arc<ChildProcessGroups>) {
        let groups = ChildProcessGroups::new();
        let adapter = PluginCallAdapter::new(providers, no_settings(), Arc::clone(&groups))
            .with_call_deadline(deadline);
        (adapter, groups)
    }

    /// `lock(card)`, the fixture's withable, as code enters it.
    fn lock_card() -> Vec<(Option<String>, Value)> {
        vec![(None, card())]
    }

    /// The `args` both scope requests carry for [`lock_card`]: the item, and the `ttl`
    /// the manifest defaults.
    fn lock_args() -> serde_json::Value {
        serde_json::json!({"card": {"id": "42", "key": "kanban:42"}, "ttl": 300_000})
    }

    #[test]
    fn a_refused_or_broken_setup_fails_naming_the_withable_and_leaves_no_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, reply, want) in [
            (
                "said",
                r#"{"ok":false,"error":"card 42 is locked — ロック中\nby run 7"}"#,
                "@acme/kanban.lock: card 42 is locked — ロック中\nby run 7",
            ),
            (
                "bare",
                r#"{"ok":false}"#,
                "@acme/kanban.lock: the plugin refused to set the scope up",
            ),
            (
                "malformed",
                "locked, I think",
                "@acme/kanban.lock: it wrote a malformed `enter` reply",
            ),
            (
                "hung",
                HANG,
                "@acme/kanban.lock: it did not answer `enter` within 0.2s",
            ),
            (
                // Only a `call` reply runs past `MAX_LINE`.
                "over the cap",
                format!(r#"{{"ok":false,"error":"{}"}}"#, "x".repeat(MAX_LINE)).as_str(),
                "@acme/kanban.lock: it answered `enter` with a line over 65536 bytes",
            ),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per reply");
            let seen = root.join("scope.log");
            let providers = installed(&root, &scoped(&seen, reply, OK));
            let (adapter, groups) = adapter(&providers, Duration::from_millis(200));
            let Err(err) = adapter.enter("@acme/kanban", "lock", lock_card(), &ctx(&root)) else {
                panic!("`{tag}`: the scope was set up");
            };
            assert!(err.starts_with(want), "`{tag}` got {err}");
            assert_eq!(groups.tracked_groups(), 0, "`{tag}` left a group behind");
            let calls: Vec<serde_json::Value> = logged(&seen)
                .into_iter()
                .map(|(_, r)| r["call"].clone())
                .collect();
            assert_eq!(
                calls,
                ["enter"],
                "`{tag}`: no `exit` for a scope never set up"
            );
        }
    }

    #[test]
    fn a_refused_teardown_is_its_own_failure_and_the_child_still_ends() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, reply, want) in [
            (
                "said",
                r#"{"ok":false,"error":"the lock had already expired — 期限切れ"}"#,
                "@acme/kanban.lock teardown: the lock had already expired — 期限切れ",
            ),
            (
                "bare",
                r#"{"ok":false,"error":""}"#,
                "@acme/kanban.lock teardown: the plugin refused to tear the scope down",
            ),
            (
                "hung",
                HANG,
                "@acme/kanban.lock teardown: it did not answer `exit` within 0.2s",
            ),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per reply");
            let providers = installed(&root, &scoped(&root.join("scope.log"), OK, reply));
            let (adapter, groups) = adapter(&providers, Duration::from_millis(200));
            let scope = adapter
                .enter("@acme/kanban", "lock", lock_card(), &ctx(&root))
                .unwrap_or_else(|err| panic!("`{tag}`: the scope is set up: {err}"));
            assert_eq!(scope.exit(), Err(want.to_owned()), "{tag}");
            assert_eq!(groups.tracked_groups(), 0, "`{tag}` left a group behind");
        }
    }

    #[test]
    fn no_run_kill_reaches_a_scopes_child() {
        // An agent deadline, a cancelled `parallel` branch and a force-abandon all aim at
        // the run's token; the scope's child must outlive them to receive its `exit`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let providers = installed(tmp.path(), &scoped(&seen, OK, OK));
        let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
        let ctx = ctx(tmp.path());
        let scope = adapter
            .enter("@acme/kanban", "lock", lock_card(), &ctx)
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        let run = ctx.run_token.as_str();
        groups.kill_group_now(run);
        groups.terminate_group(run, Duration::from_millis(100));
        groups.kill_group(run);
        assert_eq!(scope.exit(), Ok(()), "the child answered its `exit`");
        let calls: Vec<serde_json::Value> = logged(&seen)
            .into_iter()
            .map(|(_, r)| r["call"].clone())
            .collect();
        assert_eq!(calls, ["enter", "exit"]);
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_scope_dropped_unexited_still_ends_its_child() {
        // Dropping a plain scope and dropping a jailed one both end the child.
        let tmp = tempfile::tempdir().expect("tempdir");
        for jailed in [false, true] {
            let root = tmp.path().join(if jailed { "jailed" } else { "plain" });
            std::fs::create_dir_all(&root).expect("mk a root per entry");
            let seen = root.join("scope.log");
            let providers = installed(&root, &scoped(&seen, OK, OK));
            let (adapter, groups, _) = recording(&providers, &[KANBAN]);
            let record = record(&root);
            let scope = if jailed {
                adapter.enter_jailed("@acme/kanban", "lock", lock_card(), &record, &record)
            } else {
                adapter.enter("@acme/kanban", "lock", lock_card(), &record)
            }
            .unwrap_or_else(|err| panic!("jailed {jailed}: the scope is set up: {err}"));
            assert_eq!(groups.tracked_groups(), 1, "jailed {jailed}");
            let (pid, _) = logged(&seen).remove(0);
            assert!(Path::new("/proc").join(&pid).exists(), "jailed {jailed}");
            drop(scope);
            assert_eq!(groups.tracked_groups(), 0, "jailed {jailed}");
            assert!(!Path::new("/proc").join(&pid).exists(), "jailed {jailed}");
            let calls: Vec<_> = logged(&seen)
                .into_iter()
                .map(|(_, r)| r["call"].clone())
                .collect();
            assert_eq!(calls, ["enter"], "jailed {jailed}: a drop sends no `exit`");
        }
    }

    #[test]
    fn a_provider_declaring_only_withables_gets_a_per_call_child() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let manifest = "name = \"@acme/locks\"\nversion = \"0.1.0\"\nproto = 2\n\
                        shape = \"provider\"\nsource = \"https://example.com/afkd-locks\"\n\
                        exec = \"bot\"\n\n[[withable]]\nname = \"hold\"\n\n  \
                        [[withable.param]]\n  name = \"name\"\n  type = \"str\"\n  \
                        required = true\n";
        let providers = installed_of(tmp.path(), "@acme/locks", manifest, &scoped(&seen, OK, OK));
        assert!(
            providers.action_providers().contains_key("@acme/locks"),
            "{:?}",
            providers.action_providers().keys()
        );
        let (adapter, _) = adapter(&providers, Duration::from_secs(5));
        let name = vec![(None, Value::Str("digest — 夜間 ✓".into()))];
        let scope = adapter
            .enter("@acme/locks", "hold", name, &ctx(tmp.path()))
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        scope.exit().expect("the scope is torn down");
        let requests = logged(&seen);
        let state_dir = state_root(tmp.path()).join("@acme/locks");
        assert_eq!(
            requests[0].1,
            serde_json::json!({
                "call": "enter",
                "proto": 2,
                "withable": "hold",
                "args": {"name": "digest — 夜間 ✓"},
                "settings": {},
                "state_dir": state_dir,
            })
        );
        assert_eq!(requests[1].1["call"], "exit");
    }

    /// `@acme/chat`, a provider whose `send(chat, body)` returns the `Message` it made,
    /// with fields `chat` and `body`.
    const CHAT: &str = "name = \"@acme/chat\"\nversion = \"0.1.0\"\nproto = 2\n\
                        shape = \"provider\"\nsource = \"https://example.com/afkd-chat\"\n\
                        exec = \"bot\"\n\n[[handle]]\nname = \"Message\"\n\n  \
                        [[handle.field]]\n  name = \"chat\"\n  type = \"str\"\n\n  \
                        [[handle.field]]\n  name = \"body\"\n  type = \"str\"\n\n\
                        [[action]]\nname = \"send\"\nreturns = \"Message\"\n\n  \
                        [[action.param]]\n  name = \"chat\"\n  type = \"str\"\n  \
                        required = true\n\n  [[action.param]]\n  name = \"body\"\n  \
                        type = \"str\"\n  required = true\n";

    /// `@acme/tracker`: `issues(team)` returns a list of its `Issue` handles.
    const TRACKER: &str = "name = \"@acme/tracker\"\nversion = \"0.1.0\"\nproto = 2\n\
                           shape = \"provider\"\nsource = \"https://example.com/afkd-tracker\"\n\
                           exec = \"bot\"\n\n[[handle]]\nname = \"Issue\"\n\n  \
                           [[handle.field]]\n  name = \"title\"\n  type = \"str\"\n\n\
                           [[action]]\nname = \"issues\"\nreturns = \"list[Issue]\"\n\n  \
                           [[action.param]]\n  name = \"team\"\n  type = \"str\"\n  \
                           required = true\n";

    #[test]
    fn an_action_gives_the_handles_its_child_answered() {
        // Each handle crosses typed against the manifest: one that breaks it, a `handles`
        // that is no list of handles, or a refusal is a false result naming it, and makes
        // none.
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = "klart — 完了 ✓\nrad två";
        let title = "デプロイ the staging box\nline two — 二行目";
        let issue = |id: &str, key: &str, title: &str| Item {
            id: id.into(),
            key: key.into(),
            fields: BTreeMap::from([("title".to_owned(), Some(text(title)))]),
            plugin: "@acme/tracker".into(),
            handle: "Issue".into(),
        };
        let send = || ("@acme/chat", CHAT, "send", vec!["-100", body]);
        let issues = || ("@acme/tracker", TRACKER, "issues", vec!["ENG"]);
        let rows = [
            (
                "a handle",
                send(),
                r#"{"ok":true,"handle":{"id":"4711","key":"chat:-100/4711","fields":{"chat":"-100","body":"klart — 完了 ✓\nrad två"}}}"#,
                (
                    true,
                    String::new(),
                    Made::Handle(Some(Item {
                        id: "4711".into(),
                        key: "chat:-100/4711".into(),
                        fields: BTreeMap::from([
                            ("body".to_owned(), Some(text(body))),
                            ("chat".to_owned(), Some(text("-100"))),
                        ]),
                        plugin: "@acme/chat".into(),
                        handle: "Message".into(),
                    })),
                ),
            ),
            (
                "a mistyped field",
                send(),
                r#"{"ok":true,"handle":{"id":"4711","fields":{"body":42}}}"#,
                (
                    false,
                    "it answered `send` with a handle whose field `body` is 42, and its \
                     manifest declares it str"
                        .to_owned(),
                    Made::Handle(None),
                ),
            ),
            (
                "a refused send",
                send(),
                r#"{"ok":false,"error":"chat not found — 見つからない"}"#,
                (
                    false,
                    "chat not found — 見つからない".to_owned(),
                    Made::Handle(None),
                ),
            ),
            (
                "two handles",
                issues(),
                r#"{"ok":true,"handles":[{"id":"a1","key":"ENG-421","fields":{"title":"デプロイ the staging box\nline two — 二行目"}},{"id":"a2","fields":{"title":""}}]}"#,
                (
                    true,
                    String::new(),
                    Made::Handles(Some(vec![
                        issue("a1", "ENG-421", title),
                        issue("a2", "a2", ""),
                    ])),
                ),
            ),
            (
                "no handles",
                issues(),
                r#"{"ok":true,"handles":[]}"#,
                (true, String::new(), Made::Handles(Some(Vec::new()))),
            ),
            (
                "an empty id",
                issues(),
                r#"{"ok":true,"handles":[{"id":"a1"},{"id":""}]}"#,
                (
                    false,
                    format!(
                        "it answered `issues` with `handles[1]` whose `id` is empty or longer \
                         than {MAX_KEY} characters"
                    ),
                    Made::Handles(None),
                ),
            ),
            (
                "a refused listing",
                issues(),
                r#"{"ok":false,"error":"team not found — 見つからない"}"#,
                (
                    false,
                    "team not found — 見つからない".to_owned(),
                    Made::Handles(None),
                ),
            ),
            (
                "a handle for a list",
                issues(),
                r#"{"ok":true,"handles":{"id":"a1"}}"#,
                (
                    false,
                    "it wrote a malformed `call` reply: invalid type: map, expected a sequence \
                     at line 1 column 21"
                        .to_owned(),
                    Made::Handles(None),
                ),
            ),
        ];
        for (tag, (install, manifest, action, args), reply, (ok, error, made)) in rows {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per row");
            let seen = root.join("calls.jsonl");
            let providers = installed_of(&root, install, manifest, &answering(&seen, reply));
            let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
            let args = args.into_iter().map(|arg| (None, text(arg))).collect();
            let end = adapter
                .call(install, action, args, &ctx(&root))
                .unwrap_or_else(|fault| panic!("{tag}: a result, not a fault: {fault}"));
            assert_eq!((end.ok, end.error, end.made), (ok, error, made), "{tag}");
            assert_eq!(groups.tracked_groups(), 0, "{tag} left a group behind");
        }
    }

    #[test]
    fn a_call_reply_is_read_to_its_cap_and_no_further() {
        // A page of 250 issues with their titles runs past 2 MiB and is read whole. The cap
        // counts the newline, so a valid reply one byte short of `MAX_CALL_LINE` is read
        // and one at it is a false result naming the cap.
        let tmp = tempfile::tempdir().expect("tempdir");
        let title = |i: usize| format!("課題 {i} — {}", "デプロイ ✓ \"q\"\n".repeat(500));
        let page = serde_json::json!({
            "ok": true,
            "handles": (0..250)
                .map(|i| serde_json::json!({"id": format!("a{i}"), "fields": {"title": title(i)}}))
                .collect::<Vec<_>>(),
        })
        .to_string();
        assert!(page.len() > 2 * 1024 * 1024, "{} bytes", page.len());
        // One issue whose title pads the reply to `len` bytes.
        let frame = r#"{"ok":true,"handles":[{"id":"a1","fields":{"title":""}}]}"#;
        let padded = |len: usize| {
            let pad = "x".repeat(len - frame.len());
            frame.replace(r#""title":"""#, &format!(r#""title":"{pad}""#))
        };
        // `issues("ENG")` against a child that answers with `reply` from a file.
        let issues = |tag: &str, reply: &str| {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per reply");
            let answer = root.join("reply.json");
            std::fs::write(&answer, format!("{reply}\n")).expect("write the reply");
            let body = format!(
                "#!/bin/sh\nIFS= read -r request\ncat '{}'\n",
                answer.display()
            );
            let providers = installed_of(&root, "@acme/tracker", TRACKER, &body);
            let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
            let end = adapter
                .call(
                    "@acme/tracker",
                    "issues",
                    vec![(None, text("ENG"))],
                    &ctx(&root),
                )
                .unwrap_or_else(|fault| panic!("{tag}: a result, not a fault: {fault}"));
            assert_eq!(groups.tracked_groups(), 0, "{tag} left a group behind");
            end
        };
        let titles = |end: ActionEnd| match end.made {
            Made::Handles(Some(items)) => items
                .into_iter()
                .map(|item| match item.fields.get("title") {
                    Some(Some(Value::Str(title))) => title.clone(),
                    other => panic!("an issue with no title: {other:?}"),
                })
                .collect::<Vec<_>>(),
            made => panic!("an ok listing makes its handles: {made:?}"),
        };

        let read = issues("a page", &page);
        assert_eq!((read.ok, read.error.as_str()), (true, ""));
        let read = titles(read);
        assert_eq!(read.len(), 250);
        assert_eq!(read[249], title(249));

        let under = issues("one byte short", &padded(MAX_CALL_LINE - 1));
        assert_eq!((under.ok, under.error.as_str()), (true, ""));
        assert_eq!(titles(under)[0].len(), MAX_CALL_LINE - 1 - frame.len());

        let at = issues("at the cap", &padded(MAX_CALL_LINE));
        assert_eq!(
            (at.ok, at.error.as_str(), at.made),
            (
                false,
                "it answered `call` with a line over 8388608 bytes",
                Made::Handles(None)
            )
        );
    }

    /// The one-in-one-out rule, as the value it is decided through: a line already
    /// waiting is **refused**, never consumed.
    ///
    /// That is the whole point — this child speaks only when spoken to, so a stray line
    /// consumed as the call's reply would make the next call read this call's real reply
    /// and answer a question nobody asked. The rule is shared with the trigger's
    /// long-lived child rather than re-implemented, so the two cannot drift.
    #[test]
    fn the_pre_call_drain_refuses_a_line_written_out_of_turn() {
        assert_eq!(
            Precall::of(&Ok(ReplyLine::Line(r#"{"ok":true}"#.to_owned()))),
            Precall::Spoke
        );
        assert_eq!(Precall::of(&Ok(ReplyLine::OverCap)), Precall::Spoke);
        assert_eq!(
            Precall::of(&Err(mpsc::TryRecvError::Disconnected)),
            Precall::Gone
        );
        assert_eq!(Precall::of(&Err(mpsc::TryRecvError::Empty)), Precall::Clear);
    }

    #[test]
    fn a_request_past_the_line_cap_of_the_rest_of_the_wire_reaches_its_child_whole() {
        // A nested value, a keyboard of lists of lists, makes a `call` request over 64 KiB:
        // it is written whole, and the child reads the line it was sent.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("calls.jsonl");
        let big = "デプロイ ✓ ".repeat(20);
        let button = |at: usize| {
            Value::Map(Entries::from([(
                "text".to_owned(),
                text(&format!("{at}: {big}")),
            )]))
        };
        let keyboard = Value::List(
            (0..60)
                .map(|row| Value::List((0..60).map(|at| button(row * 60 + at)).collect()))
                .collect(),
        );
        let manifest = crate::testutil::manifest_v2::NESTED.replace(
            "exec = \"afkd-test-bot\"",
            "source = \"https://example.com/afkd-bot\"\nexec = \"bot\"",
        );
        let providers = installed_of(
            tmp.path(),
            "@test/bot",
            &manifest,
            &answering(&seen, r#"{"ok":true,"value":[]}"#),
        );
        let groups = ChildProcessGroups::new();
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(5));
        let end = adapter
            .call(
                "@test/bot",
                "keys",
                vec![(None, keyboard)],
                &ctx(tmp.path()),
            )
            .expect("a clean answer");
        assert!(end.ok, "{end:?}");
        assert_eq!(groups.tracked_groups(), 0);
        let logged = std::fs::read_to_string(&seen).expect("the child logged its request");
        let line = logged.lines().next().expect("one request");
        assert!(line.len() > 256 * 1024, "{} bytes", line.len());
        let request: serde_json::Value = serde_json::from_str(line).expect("JSON");
        let rows = request["args"]["value"]
            .as_array()
            .expect("a list of lists");
        assert_eq!(rows.len(), 60);
        assert_eq!(rows[59][59]["text"], format!("3599: {big}"));
    }

    #[test]
    fn a_background_grandchild_does_not_outlive_the_call() {
        // The leak the unconditional teardown exists to prevent, and the case a
        // reply-shaped-only test would miss: the plugin answers cleanly and *then* leaves
        // a background process behind. The pgid kill reaches it, so the marker its
        // grandchild would write never appears.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("grandchild — 孫.marker");
        let body = format!(
            "#!/bin/sh\n\
             IFS= read -r request\n\
             ( sleep 3; : > '{marker}' ) &\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            marker = marker.display()
        );
        let (end, tracked) = call(tmp.path(), &body, "note", vec![(None, text("x"))]);
        assert!(end.expect("a clean answer").ok);
        assert_eq!(tracked, 0);
        thread::sleep(Duration::from_secs(5));
        assert!(
            !marker.exists(),
            "the background grandchild survived the call's teardown"
        );
    }

    #[test]
    fn concurrent_calls_do_not_tear_down_each_others_children() {
        // The reason the teardown is pgid-precise: a `parallel` fans its branches under
        // one run's token, so a token-scoped kill from one branch would SIGKILL a
        // sibling's child. Both lanes call the same slow-ish plugin under the same token;
        // both must still get their own answer.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = installed(
            tmp.path(),
            "#!/bin/sh\nIFS= read -r request\nsleep 1\nprintf '%s\\n' '{\"ok\":true}'\n",
        );
        let groups = ChildProcessGroups::new();
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups));
        let root = tmp.path();
        let mut ends: Vec<(usize, bool)> = thread::scope(|scope| {
            let lanes: Vec<_> = (0..2)
                .map(|i| {
                    let adapter = &adapter;
                    scope.spawn(move || {
                        // The same token for both, which is exactly what a `parallel` gives.
                        let ctx = RunContext::new(
                            ctx(root).working_dir,
                            root.join("scratch"),
                            RunToken::new("run-shared"),
                        );
                        let end =
                            adapter.call("@acme/kanban", "note", vec![(None, text("x"))], &ctx);
                        (i, end.expect("an answer, not a fault").ok)
                    })
                })
                .collect();
            lanes
                .into_iter()
                .map(|lane| lane.join().expect("a call lane panicked"))
                .collect()
        });
        ends.sort_by_key(|(i, _)| *i);
        assert_eq!(
            ends,
            vec![(0, true), (1, true)],
            "a sibling lane's teardown must not reach this one's child"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    // --- a jailed body's calls and scopes: held to the daemon's own record of the scope ---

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

    /// A sandbox level setting each of `lists`, `(key, values)`.
    fn level(lists: &[(&str, &[&str])]) -> SandboxPolicy {
        SandboxPolicy::new(SettingsTree::from_entries(
            lists
                .iter()
                .map(|(key, values)| SettingsEntry {
                    key: (*key).to_owned(),
                    line: 0,
                    value: Some(SettingsValue::List(
                        values.iter().map(ToString::to_string).collect(),
                    )),
                    block: None,
                })
                .collect(),
        ))
    }

    /// The record of a scope of the configuration `develop`: confined to its working dir and
    /// its scratch dir, which is how a lowered `sandbox` binds a run.
    fn record(root: &Path) -> RunContext {
        let record = ctx(root)
            .with_service("develop/builder")
            .with_configuration("develop");
        let work = record.working_dir.to_string_lossy().into_owned();
        let stack = SandboxStack(vec![level(&[(
            "read_write",
            &[work.as_str(), "@{run:scratch_dir}"],
        )])]);
        record.with_sandbox(stack)
    }

    /// The table of a daemon whose configurations import `imports`, each under its own.
    fn importing(imports: &[&str]) -> Arc<ProviderSettings> {
        ProviderSettings::with_imports(
            BTreeMap::new(),
            imports.iter().map(ToString::to_string).collect(),
        )
    }

    /// An adapter over `providers` that imports `imports`, its chokepoint recording each
    /// policy it confines.
    fn recording(
        providers: &Plugins,
        imports: &[&str],
    ) -> (
        PluginCallAdapter,
        Arc<ChildProcessGroups>,
        Arc<Mutex<Vec<ResolvedPolicy>>>,
    ) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let adapter = PluginCallAdapter::new(providers, importing(imports), Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(5));
        (adapter, groups, seen)
    }

    const KANBAN: &str = "develop/@acme/kanban";

    #[test]
    fn an_install_the_records_configuration_does_not_import_is_refused_and_spawns_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("ran.marker");
        let body = format!("#!/bin/sh\n: > '{}'\n", marker.display());
        let providers = installed(tmp.path(), &body);
        // The plugin is imported, by another configuration: `develop` does not see it.
        let (adapter, groups, seen) = recording(&providers, &["ops/@acme/kanban"]);
        let record = record(tmp.path());

        let refusal = |name: &str| {
            format!(
                "@acme/kanban.{name}: this scope's configuration imports no plugin @acme/kanban"
            )
        };
        assert_eq!(
            adapter.call_jailed(
                "@acme/kanban",
                "note",
                vec![(None, text("x"))],
                &record,
                &record
            ),
            Err(refusal("note"))
        );
        let Err(err) = adapter.enter_jailed("@acme/kanban", "lock", lock_card(), &record, &record)
        else {
            panic!("the scope was set up");
        };
        assert_eq!(err, refusal("lock"));
        // A table built with no imports refuses every call.
        let bare = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups));
        assert!(bare
            .call_jailed("@acme/kanban", "note", vec![], &record, &record)
            .is_err());

        assert!(!marker.exists(), "nothing was spawned");
        assert!(seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// What `composed` grants of the one axis each of `fs`, the network and the env.
    fn assert_no_wider_than_the_record(composed: &ResolvedPolicy, record: &RunContext) {
        let root = Path::new("/");
        assert!(
            !composed.fs.iter().any(|(path, _)| path == root),
            "{:?}",
            composed.fs
        );
        assert!(composed.network.reaches_nothing(), "{composed:?}");
        assert!(composed.env.is_empty(), "{composed:?}");
        assert!(composed
            .fs
            .contains(&(record.working_dir.clone(), FsMode::ReadWrite)));
    }

    #[test]
    fn a_sent_level_wider_than_the_record_gets_no_wider_grant_for_a_call_and_a_scope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = installed(tmp.path(), &scoped(&tmp.path().join("calls.log"), OK, OK));
        let (adapter, groups, seen) = recording(&providers, &[KANBAN]);
        let record = record(tmp.path());
        // The body pushed a level of its own: all of the disk, any host on 443, and `HOME`.
        let mut sent = record.clone();
        sent.sandbox.0.push(level(&[
            ("read_write", &["/"]),
            ("network", &["*:443"]),
            ("env", &["HOME"]),
        ]));

        let end = adapter
            .call_jailed(
                "@acme/kanban",
                "note",
                vec![(None, text("x"))],
                &sent,
                &record,
            )
            .expect("a result");
        assert!(end.ok, "{end:?}");
        adapter
            .enter_jailed("@acme/kanban", "lock", lock_card(), &sent, &record)
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"))
            .exit()
            .expect("the scope is torn down");
        {
            let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(seen.len(), 2, "a call's child and a scope's");
            for composed in seen.iter() {
                assert_no_wider_than_the_record(composed, &record);
            }
        }

        // The same sent stack through the plain entry is what the body asked for.
        let before = seen.lock().unwrap_or_else(PoisonError::into_inner).len();
        let end = adapter
            .call("@acme/kanban", "note", vec![(None, text("x"))], &sent)
            .expect("a result");
        assert!(end.ok, "{end:?}");
        let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let widened = &seen[before];
        assert!(!widened.network.reaches_nothing());
        assert_eq!(widened.env, ["HOME"]);
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_name_set_inside_the_jail_and_not_listed_is_refused_and_the_records_own_reaches_the_child()
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("seen");
        let body = format!(
            "#!/bin/sh\nIFS= read -r request\nprintf '%s\\n' \"$KANBAN_PROBE\" >> '{}'\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            seen.display()
        );
        let providers = installed(tmp.path(), &body);
        let (adapter, groups, confined) = recording(&providers, &[KANBAN]);
        let mut record = record(tmp.path());
        // What `env.vars` inside the block sets is in the sent context only.
        let mut sent = record.clone();
        sent.extra_env
            .insert("KANBAN_PROBE".into(), "probe — 試験".into());

        let refusal = |name: &str| {
            format!(
                "@acme/kanban.{name}: the environment variable KANBAN_PROBE is set inside the \
                 jail and not listed in the jail's env, so no plugin gets it: list it there, or \
                 set it around the jailed block"
            )
        };
        let note = || vec![(None, text("x"))];
        assert_eq!(
            adapter.call_jailed("@acme/kanban", "note", note(), &sent, &record),
            Err(refusal("note"))
        );
        let Err(err) = adapter.enter_jailed("@acme/kanban", "lock", lock_card(), &sent, &record)
        else {
            panic!("the scope was set up");
        };
        assert_eq!(err, refusal("lock"));
        assert!(!seen.exists(), "nothing was spawned");
        assert!(confined
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());
        assert_eq!(groups.tracked_groups(), 0);

        // Set around the jailed block, the record holds it.
        record.extra_env = sent.extra_env.clone();
        let end = adapter
            .call_jailed("@acme/kanban", "note", note(), &sent, &record)
            .expect("a result");
        assert!(end.ok, "{end:?}");
        assert_eq!(
            std::fs::read_to_string(&seen).expect("the child wrote what it saw"),
            "probe — 試験\n"
        );
    }

    #[test]
    fn a_symlinked_work_dir_is_refused_and_spawns_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("ran.marker");
        let body = format!("#!/bin/sh\n: > '{}'\n", marker.display());
        let providers = installed(tmp.path(), &body);
        let (adapter, groups, seen) = recording(&providers, &[KANBAN]);
        let record = record(tmp.path());
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("mk a dir outside the work tree");
        let link = record.working_dir.join("out");
        std::os::unix::fs::symlink(&outside, &link).expect("a link out of the tree");
        let mut sent = record.clone();
        sent.working_dir = link;

        let Err(err) = adapter.call_jailed("@acme/kanban", "note", vec![], &sent, &record) else {
            panic!("the call ran");
        };
        assert!(
            err.starts_with("@acme/kanban.note: the working dir")
                && err.contains("under no path of this scope's sandbox"),
            "{err}"
        );
        assert!(adapter
            .enter_jailed("@acme/kanban", "lock", lock_card(), &sent, &record)
            .is_err());
        assert!(!marker.exists(), "nothing was spawned");
        assert!(seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty());
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_scope_ending_kills_a_hanging_jailed_calls_child_inside_the_deadline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pid = tmp.path().join("child.pid");
        let body = format!(
            "#!/bin/sh\nIFS= read -r request\necho $$ > '{}'\nsleep 600\n",
            pid.display()
        );
        let providers = installed(tmp.path(), &body);
        let groups = ChildProcessGroups::new();
        // A deadline far beyond what the test waits: only the scope ending can end the call.
        let adapter = PluginCallAdapter::new(&providers, importing(&[KANBAN]), Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(60));
        let stop = StopToken::new();
        let record = ctx(tmp.path())
            .with_service("develop/builder")
            .with_configuration("develop")
            .with_stop(stop.clone());

        let started = Instant::now();
        let end = thread::scope(|scope| {
            scope.spawn(|| {
                // The scope ends once the child is up and holding the call.
                while !pid.exists() && started.elapsed() < Duration::from_secs(20) {
                    thread::sleep(Duration::from_millis(10));
                }
                stop.stop();
            });
            adapter
                .call_jailed(
                    "@acme/kanban",
                    "note",
                    vec![(None, text("x"))],
                    &record,
                    &record,
                )
                .expect("a result, not a fault")
        });
        assert!(!end.ok, "{end:?}");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the call outlasted its scope: {:?}",
            started.elapsed()
        );
        assert_eq!(groups.tracked_groups(), 0, "the call left a group");
        let child = std::fs::read_to_string(&pid).expect("the child wrote its pid");
        assert!(
            !Path::new("/proc").join(child.trim()).exists(),
            "the child {} is still there",
            child.trim()
        );

        // The same call under a scope that is not ending is the deadline's, not the watcher's.
        let live = ctx(tmp.path())
            .with_service("develop/builder")
            .with_configuration("develop");
        let patient = PluginCallAdapter::new(&providers, importing(&[KANBAN]), groups)
            .with_call_deadline(Duration::from_millis(300));
        let end = patient
            .call_jailed(
                "@acme/kanban",
                "note",
                vec![(None, text("x"))],
                &live,
                &live,
            )
            .expect("a result");
        assert!(end.error.contains("did not answer `call`"), "{end:?}");
    }

    #[test]
    fn an_imported_declared_call_from_inside_the_work_tree_runs_as_the_plain_call_does() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("calls.jsonl");
        let providers = installed(tmp.path(), &answering(&seen, r#"{"ok":true}"#));
        let (adapter, groups, confined) = recording(&providers, &[KANBAN]);
        let mut record = record(tmp.path());
        record.extra_env.insert("KANBAN_PROBE".into(), "1".into());
        let args = || vec![(None, text("digest — 毎日"))];
        // From its own work tree, with the stack, environment and token it was given.
        let sent = record.clone();
        let plain = adapter
            .call("@acme/kanban", "note", args(), &sent)
            .expect("a result");
        let jailed = adapter
            .call_jailed("@acme/kanban", "note", args(), &sent, &record)
            .expect("a result");
        assert_eq!((jailed.ok, &jailed.error), (plain.ok, &plain.error));
        assert!(jailed.ok, "{jailed:?}");
        assert_eq!(jailed.made, plain.made);

        let logged = std::fs::read_to_string(&seen).expect("the plugin logged its calls");
        let requests: Vec<serde_json::Value> = logged
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid JSON"))
            .collect();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1], "one request, either way");
        // The same grant at the confiner, too.
        let confined = confined.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(confined[0], confined[1]);
        assert_eq!(groups.tracked_groups(), 0);
    }
}
