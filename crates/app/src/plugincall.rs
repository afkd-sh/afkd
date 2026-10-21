//! **A child for one call** (lang-v2 §16.3): a plugin action that no running trigger child
//! serves — called from an interval service, a proc, or another plugin's trigger service —
//! goes to a child of its plugin started for that one call, behind the engine's
//! [`PluginCalls`] seam.
//!
//! One child per call, no pooling, and no `hello`: the request carries the `proto` a
//! `hello` would have, and the reply is a trigger child's `call` reply, so a plugin answers
//! both with one code path:
//!
//! ```text
//! → {"call":"call","proto":2,"action":"note",
//!      "args":{"text":"digest ran in /home/me/inbox/queue","labels":["digest"]},
//!      "settings":{"token":"…","refresh":60000}}
//! ← {"ok":true}                           or {"ok":false,"error":"the board is archived"}
//! ```
//!
//! **`settings` is the provider's own settings file** (lang-v2 §16.4): its
//! `plugins/@scope/name.afkd`, typed by its manifest's `[config]` as a companion's `hello`
//! settings are, defaults filled; `{}` for a provider that declares no `[config]`. Nothing
//! else of the config reaches this child. The table is read at each call from
//! [`ProviderSettings`], which an applied reload swaps, so a changed file reaches the
//! next call of every service without restarting one: the child holds no state to lose.
//!
//! **The calling context's confinement reaches the child.** [`Live::spawn`] goes through
//! [`ChildProcessGroups::spawn_in_group`] with the [`RunContext`]'s working dir, env,
//! backing-store grants and sandbox stack, field for field as a `$` line's spawn — so the
//! service's `work_dir`, `env` and `sandbox`, and a `with sandbox(...)` around the call,
//! apply to it, and a confined call fails closed on a host with no backend (ADR-0011 §5).
//!
//! **The child is always ended, on every path.** After the reply, or on any failure, its
//! stdin is closed and its group SIGKILLed **by pgid**, never by token: a `parallel` runs
//! its branches under one run token, so a token-wide kill would reach a sibling's child.
//! The group is still registered under the run token, so the run's deadline and an
//! operator's force-stop reach a wedged child. Nothing is latched: the next call starts a
//! fresh child.
//!
//! **stdout is protocol; stderr is the debug channel** (ADR-0082 §6). The child's stderr is
//! teed into the run's captured output under the `[<install name>:err]` tag.
//!
//! **A withable's scope is one child for its block** (lang-v2 §15.2). Its `enter` is the
//! first request, carrying the `proto` and `settings` as a call's does, and its `exit` the
//! second and last, with the same `withable` and `args`; the block runs between them, and
//! its own actions get children of their own:
//!
//! ```text
//! → {"call":"enter","proto":2,"withable":"lock","args":{"card":{"id":"42","key":"kanban:42"},"ttl":300000},"settings":{}}
//! ← {"ok":true}                           or {"ok":false,"error":"card 42 is locked"}
//! → {"call":"exit","withable":"lock","args":{"card":{"id":"42","key":"kanban:42"},"ttl":300000}}
//! ← {"ok":true}
//! ```
//!
//! That child is registered under `scope~<run token>`, which no kill aimed at the run
//! [covers](afkd_engine::context::RunToken::covers): an agent deadline, a cancelled
//! `parallel` branch or a force-abandon would otherwise end it mid-block, and its `exit`,
//! the teardown the plugin is owed however the block ended, would never arrive. It is
//! still bounded: each request by the per-call deadline, its group ended by pgid after
//! `exit` or when its scope is dropped, and every group by `kill_all` at shutdown.

use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use afkd_engine::action::{ActionEnd, PluginCalls, PluginScope};
use afkd_engine::context::RunContext;
use afkd_engine::log::LogStream;
use afkd_engine::sync::{read_lock, write_lock};
use afkd_lang::Value;
use afkd_system::{drain_capturing, source_prefix, ChildProcessGroups, SpawnSpec, SpawnStdio};

use crate::factories::ProviderRegistry;
use crate::pluginaction::{call_args, scope_args, CallReply, ScopeRequest, ENTER, EXIT};
use crate::plugins::ActionProvider;
use crate::plugintrigger::{spawn_framer, Pipe};

/// The one call this wire makes: the trigger child's `call`, by the same name.
const CALL: &str = "call";

/// How long one call may take before afkd gives up on its child — ADR-0082 §7's per-call
/// deadline, the same minute a trigger's calls get. Read into a field rather than at the
/// call site, so the hang tests inject a short one instead of sleeping a minute.
pub(crate) const CALL_DEADLINE: Duration = Duration::from_secs(60);

/// How long a call's [`Pipe`] waits for a child whose stdout just closed to be reaped, so a
/// crash reports its exit status rather than "it closed its stdout". Short enough that a
/// child which closed stdout and stayed alive is not waited on meaningfully; the path is
/// already failing, so it costs nothing anyone waits on.
const REAP_GRACE: Duration = Duration::from_millis(250);

/// Each provider's settings file as the JSON a child for one of its calls is sent, by
/// install name (lang-v2 §16.4): the one live table every [`PluginCallAdapter`] reads at
/// call time.
///
/// Minted once by `build_first` and handed to every build, as the queue registry is, so
/// every service of every generation reads the same table. It is written only where a
/// reload is **applied**, never by a build: a refused reload changes nothing.
#[derive(Debug, Default)]
pub(crate) struct ProviderSettings(RwLock<BTreeMap<String, serde_json::Value>>);

impl ProviderSettings {
    /// The live table, holding `table`.
    pub(crate) fn new(table: BTreeMap<String, serde_json::Value>) -> Arc<Self> {
        Arc::new(Self(RwLock::new(table)))
    }

    /// What a child for one of `install`'s calls is sent: `{}` for a provider whose
    /// manifest declares no `[config]`.
    pub(crate) fn of(&self, install: &str) -> serde_json::Value {
        read_lock(&self.0)
            .get(install)
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()))
    }

    /// Hold `table` from now on, and return, in install-name order, the providers whose
    /// settings it changes. A provider arriving or leaving is no change of settings: no
    /// adapter built before can call one its build did not know.
    pub(crate) fn apply(&self, table: BTreeMap<String, serde_json::Value>) -> Vec<String> {
        let old = std::mem::replace(&mut *write_lock(&self.0), table.clone());
        table
            .into_iter()
            .filter(|(install, new)| old.get(install).is_some_and(|old| old != new))
            .map(|(install, _)| install)
            .collect()
    }
}

/// Runs a plugin action in a child of its own, for the plugin that declares it.
///
/// Holds the providers' table rather than borrowing the registry: the adapter outlives the
/// build, and the provider's record is all a call needs (the program to spawn, and the
/// schema its arguments bind against). Its settings are read from the shared
/// [`ProviderSettings`] at each call instead, so a reload reaches the next one.
pub(crate) struct PluginCallAdapter {
    providers: BTreeMap<String, ActionProvider>,
    settings: Arc<ProviderSettings>,
    process_groups: Arc<ChildProcessGroups>,
    call_deadline: Duration,
}

impl PluginCallAdapter {
    /// The adapter over every provider `providers` found installed that declares actions
    /// or withables, each child sent its provider's entry in `settings`.
    pub(crate) fn new(
        providers: &ProviderRegistry,
        settings: Arc<ProviderSettings>,
        process_groups: Arc<ChildProcessGroups>,
    ) -> Self {
        Self {
            providers: providers.plugins.action_providers().clone(),
            settings,
            process_groups,
            call_deadline: CALL_DEADLINE,
        }
    }

    /// The same adapter with a shortened per-call deadline, so the hang case is a test
    /// rather than a minute of waiting.
    #[cfg(test)]
    pub(crate) fn with_call_deadline(mut self, deadline: Duration) -> Self {
        self.call_deadline = deadline;
        self
    }

    /// Start `provider`'s child in `ctx`, send it `line`, read its reply, and end it —
    /// whichever way the exchange went.
    fn exchange(
        &self,
        provider: &ActionProvider,
        line: &str,
        ctx: &RunContext,
    ) -> Result<CallReply, String> {
        let mut live = Live::spawn(
            &provider.exec,
            &provider.install,
            ctx.run_token.as_str(),
            ctx,
            &self.process_groups,
        )?;
        let reply = live.call(CALL, line, self.call_deadline);
        // Unconditional: ok, refused, malformed, crashed and timed-out alike. A per-call
        // child that outlived its call would accumulate for the life of the daemon.
        live.end();
        decoded(reply, CALL)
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
        // Unreachable after the checker, which refuses an action of a plugin the file
        // does not import or this host has not installed. Answered as a fault of the call
        // rather than a panic of a live daemon, and before anything spawns.
        let provider = self.providers.get(install).ok_or_else(|| {
            format!("{install}.{action}: no installed plugin {install} declares actions")
        })?;
        let request = crate::proto::to_line(&CallRequest {
            call: CALL,
            proto: provider.proto,
            action,
            args: call_args(
                install,
                &provider.plugin,
                Some(&provider.schema),
                action,
                args,
            )?,
            settings: self.settings.of(install),
        });
        let started = Instant::now();
        let (ok, error) = match self.exchange(provider, &request, ctx) {
            Ok(reply) => reply.verdict(),
            Err(problem) => (false, problem),
        };
        Ok(ActionEnd {
            ok,
            error,
            duration: started.elapsed(),
        })
    }

    /// Start a child for the scope, under a token no run kill covers, and send it `enter`;
    /// the child is ended on any failure, and otherwise held by the scope until `exit`.
    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        // Unreachable after the checker, answered as `call` answers it.
        let provider = self.providers.get(install).ok_or_else(|| {
            format!("{install}.{withable}: no installed plugin {install} declares withables")
        })?;
        let args = scope_args(
            install,
            &provider.plugin,
            Some(&provider.schema),
            withable,
            args,
        )?;
        let settings = self.settings.of(install);
        let request = |call, proto, settings| {
            crate::proto::to_line(&ScopeRequest {
                call,
                proto,
                withable,
                args: &args,
                settings,
            })
        };
        let fault = |problem: String| format!("{install}.{withable}: {problem}");
        let token = format!("scope~{}", ctx.run_token);
        let mut live = Live::spawn(
            &provider.exec,
            &provider.install,
            &token,
            ctx,
            &self.process_groups,
        )
        .map_err(fault)?;
        let entered = decoded(
            live.call(
                ENTER,
                &request(ENTER, Some(provider.proto), Some(&settings)),
                self.call_deadline,
            ),
            ENTER,
        )
        .and_then(|reply| reply.agreed("the plugin refused to set the scope up"));
        if let Err(problem) = entered {
            live.end();
            return Err(fault(problem));
        }
        Ok(Box::new(CallScope {
            live: Some(live),
            exit: request(EXIT, None, None),
            name: format!("{install}.{withable}"),
            deadline: self.call_deadline,
        }))
    }
}

/// A reply line decoded as the `call` reply, or why it is not one.
fn decoded(line: Result<String, String>, call: &str) -> Result<CallReply, String> {
    serde_json::from_str(&line?)
        .map_err(|err| format!("it wrote a malformed `{call}` reply: {err}"))
}

/// A withable's scope set up in a child of its own: the child, held for the block, and
/// the `exit` line that tears the scope down, built at `enter` from the same arguments.
struct CallScope {
    /// Taken by `exit`; still held on drop only when the scope was never exited.
    live: Option<Live>,
    exit: String,
    /// `<install>.<withable>`, as a teardown failure names it.
    name: String,
    deadline: Duration,
}

impl PluginScope for CallScope {
    /// Send `exit`, then end the child whichever way it answered.
    fn exit(mut self: Box<Self>) -> Result<(), String> {
        let Some(mut live) = self.live.take() else {
            return Ok(());
        };
        let answered = decoded(live.call(EXIT, &self.exit, self.deadline), EXIT)
            .and_then(|reply| reply.agreed("the plugin refused to tear the scope down"));
        live.end();
        answered.map_err(|problem| format!("{} teardown: {problem}", self.name))
    }
}

impl Drop for CallScope {
    /// A scope dropped unexited still ends its child, with no `exit` sent: the child is
    /// ended on every path.
    fn drop(&mut self) {
        if let Some(live) = self.live.take() {
            live.end();
        }
    }
}

/// The request for one call: the trigger child's `call` request, plus the `proto` no
/// `hello` carried and the provider's own settings.
#[derive(Debug, Serialize)]
struct CallRequest<'a> {
    call: &'static str,
    proto: u32,
    action: &'a str,
    args: serde_json::Map<String, serde_json::Value>,
    settings: serde_json::Value,
}

/// A plugin child spawned for one exchange: its wire, and the groups teardown ends it in.
struct Live {
    pipe: Pipe,
    process_groups: Arc<ChildProcessGroups>,
}

impl Live {
    /// Spawn `exec` through the one chokepoint with `ctx`'s own stack, its group registered
    /// under `token`, and arm its two reader threads; its stderr is teed under `[<tag>:err]`.
    fn spawn(
        exec: &Path,
        tag: &str,
        token: &str,
        ctx: &RunContext,
        process_groups: &Arc<ChildProcessGroups>,
    ) -> Result<Self, String> {
        // Field for field the `run_cmd` spec (`system::command`), which is what confines
        // this child exactly as the command beside it: the working dir, the worktree
        // backing store as structural grants with its read-only islands, the run's env,
        // and the run-context map the composer late-binds a `@{run:scratch_dir}` policy
        // path against. Stdio is duplex — stdin a pipe we write and MUST close, stdout
        // the reply, stderr the debug channel.
        let spec = SpawnSpec::new(exec)
            .current_dir(&ctx.working_dir)
            .granted_dirs(ctx.backing_store.read_write.to_vec())
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .envs(ctx.extra_env.clone())
            .sandbox_context(ctx.run_context_map())
            .stdio(SpawnStdio::PipedDuplex);

        // The run's own token for a call, so the run deadline and the supervisor's
        // force-abandon still reach a wedged child; the teardown below is pgid-precise for
        // exactly the reason this registration is token-wide. A scope's child passes a
        // token of its own (see the module doc).
        let (mut child, pgid) = process_groups
            .spawn_in_group(token, &spec, &ctx.sandbox)
            .map_err(|err| format!("its executable {} could not be run: {err}", exec.display()))?;
        let Some(stdin) = child.stdin.take() else {
            // Unreachable with `PipedDuplex`, but a child with no write half is a child
            // nothing can ever talk to — ended here rather than left to outlive the run.
            process_groups.kill_pgid_now(pgid);
            let _ = child.wait();
            process_groups.deregister(pgid);
            return Err("its stdin could not be opened".to_string());
        };
        let (replies, framer) = spawn_framer(child.stdout.take());
        let stderr = child.stderr.take();
        // Teed into the run's captured output under `[<tag>:err]`, exactly as a plugin
        // worker's stderr is. `None` headless ⇒ the drain still runs and writes nothing,
        // which is what keeps the child from wedging on a full stderr pipe.
        let capture = ctx.captured_output.as_ref().map(|capture| {
            (
                Arc::clone(&capture.sink),
                source_prefix(&capture.prefix, tag, LogStream::Stderr),
            )
        });
        let diagnostics = thread::spawn(move || {
            if let Some(err) = stderr {
                drain_capturing(
                    BufReader::new(err),
                    capture
                        .as_ref()
                        .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                    LogStream::Stderr,
                    None,
                    false,
                );
            }
        });
        Ok(Self {
            pipe: Pipe {
                stdin,
                replies,
                pgid,
                child,
                readers: vec![framer, diagnostics],
                reap_grace: REAP_GRACE,
            },
            process_groups: Arc::clone(process_groups),
        })
    }

    /// Write one call line and read its reply, strictly one-in-one-out — the trigger's
    /// rule, unchanged. Nothing is latched here, so a miss and a broken wire are the same
    /// failed call.
    fn call(&mut self, call: &str, line: &str, deadline: Duration) -> Result<String, String> {
        self.pipe
            .call(call, line, deadline)
            .map_err(|failure| failure.reason().to_string())
    }

    /// Take the child down — **one** exit path, taken on every outcome.
    ///
    /// [`ChildProcessGroups::kill_pgid_now`] rather than the escalation ladder: this child
    /// has already given its answer, or forfeited it, so there is nothing left to flush —
    /// and a plugin that ignores SIGINT would otherwise hold the call for seconds.
    fn end(self) {
        let Self {
            pipe,
            process_groups,
        } = self;
        pipe.end(&process_groups, |pgid| process_groups.kill_pgid_now(pgid));
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;

    use afkd_engine::context::RunToken;
    use afkd_engine::log::CapturedOutput;
    use afkd_engine::process::ProcessGroups;
    use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::{Entries, SettingsEntry, SettingsTree, SettingsValue};

    use crate::factories::ProviderRegistry;
    use crate::plugins::Plugins;
    use crate::plugintrigger::{Precall, ReplyLine};
    use crate::proto::MAX_LINE;

    use super::*;

    /// The manifest fixture's `@acme/kanban`, its `exec` the script each test writes, with
    /// one more action beside `move_to`: `note`, a string then a named-only `list[string]`
    /// defaulted to empty.
    fn manifest() -> String {
        format!(
            "{}\n[[action]]\nname = \"note\"\n\n  [[action.param]]\n  name = \"text\"\n  \
             type = \"string\"\n  required = true\n\n  [[action.param]]\n  name = \"labels\"\n  \
             type = \"list[string]\"\n  named_only = true\n  default = []\n",
            crate::manifest_v2::kanban_fixture("@acme/kanban")
                .replace("exec = \"afkd-kanban\"", "exec = \"bot\"")
        )
    }

    /// The registry over `@acme/kanban` holding `body` as its executable — built through
    /// the **real** discovery walk, so `exec` and the schema are what production reads.
    fn registry(tmp: &Path, body: &str) -> ProviderRegistry {
        registry_of(tmp, "@acme/kanban", &manifest(), body)
    }

    /// [`registry`] over plugin `install`, whose manifest is `manifest`.
    fn registry_of(tmp: &Path, install: &str, manifest: &str, body: &str) -> ProviderRegistry {
        let dir = tmp.join(install);
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), manifest).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let (plugins, faults) = Plugins::load_from(tmp);
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        ProviderRegistry::with_plugins(plugins)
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
            ("id".to_string(), text("42")),
            ("key".to_string(), text("kanban:42")),
            ("title".to_string(), text("Fix the \"login\" page — 看板")),
        ]))
    }

    /// Call `action` with `args` through an adapter over `body`, in `ctx`, returning the
    /// result **and** the group census afterwards — which every case asserts, because the
    /// one unconditional teardown is what keeps a per-call child from accumulating.
    fn call_in(
        tmp: &Path,
        body: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> (Result<ActionEnd, String>, usize) {
        let providers = registry(tmp, body);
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
                    "at": "top",
                    "note": "two\nlines `$(id)` \"q\" — 注記 ✓",
                },
                // The fixture's manifest declares no `[config]`.
                "settings": {},
            })
        );

        // A `list[string]` named-only param, given and defaulted.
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

    /// A provider's settings file as `factories::provider_settings` types it: a string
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
        let providers = registry(tmp.path(), &answering(&seen, r#"{"ok":true}"#));
        let first = kanban_settings("tok-1 — トークン \"q\"\nsecond line");
        let settings = ProviderSettings::new(BTreeMap::from([(
            "@acme/kanban".to_string(),
            first.clone(),
        )]));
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
            "@acme/kanban".to_string(),
            second.clone(),
        )]));
        assert_eq!(changed, ["@acme/kanban"]);
        let end = adapter.call("@acme/kanban", "note", note(), &ctx(tmp.path()));
        assert!(end.expect("a result").ok);
        assert_eq!(sent(1)["settings"], second);
    }

    #[test]
    fn a_scope_sends_the_settings_on_enter_and_not_on_exit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let providers = registry(tmp.path(), &scoped(&seen, OK, OK));
        let held = kanban_settings("tok — 錠 ✓");
        let settings =
            ProviderSettings::new(BTreeMap::from([("@acme/kanban".to_string(), held.clone())]));
        let adapter = PluginCallAdapter::new(&providers, settings, ChildProcessGroups::new())
            .with_call_deadline(Duration::from_secs(5));
        let scope = adapter
            .enter("@acme/kanban", "lock", lock_card(), &ctx(tmp.path()))
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        scope.exit().expect("the scope is torn down");
        let requests = logged(&seen);
        assert_eq!(
            requests[0].1,
            serde_json::json!({"call": "enter", "proto": 2, "withable": "lock", "args": lock_args(), "settings": held})
        );
        assert_eq!(
            requests[1].1,
            serde_json::json!({"call": "exit", "withable": "lock", "args": lock_args()}),
            "`exit` goes to the child `enter` already told"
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

    #[test]
    fn a_refusal_carries_the_plugins_error_or_says_it_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, reply, want) in [
            (
                "said",
                r#"{"ok":false,"error":"the board is archived — 保管済み"}"#,
                "the board is archived — 保管済み",
            ),
            (
                "empty",
                r#"{"ok":false,"error":""}"#,
                "the plugin refused the action",
            ),
            ("absent", r#"{"ok":false}"#, "the plugin refused the action"),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per reply");
            let (end, tracked) = call(
                &root,
                &answering(&root.join("calls.jsonl"), reply),
                "note",
                vec![(None, text("x"))],
            );
            let end = end.expect("a refusal is a result, not a fault");
            assert_eq!((end.ok, end.error.as_str()), (false, want), "{tag}");
            assert_eq!(tracked, 0, "{tag}");
        }
    }

    /// The ways the wire breaks, each a false result naming the problem — the call's
    /// `<leaf>.Error`, which the code may read — and each leaving **no** tracked group.
    ///
    /// A child speaking **out of turn** before the call is a race a live fixture pins only
    /// probabilistically; the rule is [`Precall`]'s, pinned below.
    #[test]
    fn every_broken_wire_is_a_false_result_and_leaves_no_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let over_cap = "x".repeat(MAX_LINE + 16);
        for (tag, body, needle) in [
            (
                "crashed",
                "#!/bin/sh\nIFS= read -r request\nexit 3\n".to_string(),
                "it exited with status 3",
            ),
            (
                "malformed",
                "#!/bin/sh\nIFS= read -r request\nprintf '%s\\n' 'not json — 壊れた'\n".to_string(),
                "it wrote a malformed `call` reply",
            ),
            (
                "over cap",
                format!("#!/bin/sh\nIFS= read -r request\nprintf '%s\\n' '{over_cap}'\n"),
                "with a line over",
            ),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per tag");
            let (end, tracked) = call(&root, &body, "note", vec![(None, text("x"))]);
            let end = end.expect("a broken wire is a result, not a fault");
            assert!(!end.ok, "{tag}");
            assert!(end.error.contains(needle), "`{tag}` got {}", end.error);
            assert_eq!(tracked, 0, "`{tag}` left a group behind");
        }

        // The program is gone: the result names it.
        let root = tmp.path().join("missing");
        std::fs::create_dir_all(&root).expect("mk a root");
        let providers = registry(&root, "#!/bin/sh\n");
        std::fs::remove_file(root.join("@acme/kanban/bot")).expect("unbuild the plugin");
        let groups = ChildProcessGroups::new();
        let end = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
            .call("@acme/kanban", "note", vec![(None, text("x"))], &ctx(&root))
            .expect("a result");
        assert!(!end.ok);
        assert!(
            end.error.contains("could not be run") && end.error.contains("bot"),
            "{}",
            end.error
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_plugin_that_never_answers_hits_the_injected_deadline() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry(tmp.path(), "#!/bin/sh\nIFS= read -r request\nsleep 600\n");
        let groups = ChildProcessGroups::new();
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups))
            .with_call_deadline(Duration::from_millis(200));
        let started = Instant::now();
        let end = adapter
            .call(
                "@acme/kanban",
                "note",
                vec![(None, text("x"))],
                &ctx(tmp.path()),
            )
            .expect("a missed reply is a result");
        assert!(!end.ok);
        assert!(
            end.error.contains("did not answer `call` within 0.2s"),
            "{}",
            end.error
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the call returned well inside the 600s the plugin would have slept"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_call_that_does_not_bind_faults_and_spawns_nothing() {
        // The plugin would leave a marker if it ran, so a pass cannot be a spawn that
        // happened to fail.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("ran.marker");
        let body = format!("#!/bin/sh\n: > '{}'\n", marker.display());
        for (action, args, want) in [
            (
                "frobnicate",
                vec![],
                "@acme/kanban.frobnicate: plugin `@acme/kanban` declares no action frobnicate",
            ),
            (
                "note",
                vec![(Some("colour".into()), text("red"))],
                "@acme/kanban.note: has no parameter colour",
            ),
            (
                "move_to",
                vec![(None, text("kanban:42")), (None, text("Done"))],
                "@acme/kanban.move_to: parameter card takes kanban.Card, and was given \"kanban:42\"",
            ),
        ] {
            let (end, tracked) = call(tmp.path(), &body, action, args);
            assert_eq!(end, Err(want.to_string()));
            assert_eq!(tracked, 0);
        }
        let providers = registry(tmp.path(), &body);
        let groups = ChildProcessGroups::new();
        assert_eq!(
            PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups)).call(
                "@other/board",
                "note",
                vec![],
                &ctx(tmp.path())
            ),
            Err("@other/board.note: no installed plugin @other/board declares actions".into())
        );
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

    #[test]
    fn the_spawn_carries_the_contexts_sandbox_stack_to_the_chokepoint() {
        // A call inside `with sandbox(...)` is confined as the `$` line beside it is: the
        // context's whole stack reaches the one spawn chokepoint. Observed at a recording
        // confiner.
        use afkd_engine::sandbox::LaunchPlan;
        use afkd_sandbox::{ConfinementError, Confiner, FsMode, NetworkMode, ResolvedPolicy};
        use std::sync::Mutex;

        struct Recorder(Arc<Mutex<Vec<ResolvedPolicy>>>);
        impl Confiner for Recorder {
            fn confine(&self, policy: &ResolvedPolicy) -> Result<LaunchPlan, ConfinementError> {
                self.0
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(policy.clone());
                Ok(LaunchPlan::identity())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry(
            tmp.path(),
            &answering(&tmp.path().join("calls.jsonl"), r#"{"ok":true}"#),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let adapter = PluginCallAdapter::new(&providers, no_settings(), Arc::clone(&groups));
        let ro = tmp.path().join("ro");
        let ctx = ctx(tmp.path()).with_sandbox(SandboxStack(vec![
            policy("network", "none"),
            policy("read_only", &ro.to_string_lossy()),
        ]));
        let end = adapter
            .call("@acme/kanban", "note", vec![(None, text("x"))], &ctx)
            .expect("a result");
        assert!(end.ok, "{end:?}");

        let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
        let composed = seen.last().expect("the confiner composed a policy");
        assert_eq!(composed.network, NetworkMode::None);
        assert!(
            composed.fs.contains(&(ro, FsMode::ReadOnly)),
            "{:?}",
            composed.fs
        );
        assert!(composed
            .fs
            .contains(&(ctx.working_dir.clone(), FsMode::ReadWrite)));
    }

    #[test]
    fn a_confined_call_fails_closed_with_no_backend() {
        // ADR-0011 §5: a non-empty stack on a host with no confiner never spawns
        // unconfined. The plugin would answer `ok` if it ran.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("calls.jsonl");
        let providers = registry(tmp.path(), &answering(&marker, r#"{"ok":true}"#));
        let groups = ChildProcessGroups::new();
        assert!(!groups.has_confiner(), "the fixture installs no backend");
        let ctx = ctx(tmp.path()).with_sandbox(SandboxStack(vec![policy("network", "none")]));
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
                (pid.to_string(), request)
            })
            .collect()
    }

    /// An adapter over `providers` whose per-request deadline is `deadline`, and its groups.
    fn adapter(
        providers: &ProviderRegistry,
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
    fn a_scope_is_one_child_for_its_block_entered_then_exited() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let providers = registry(tmp.path(), &scoped(&seen, OK, OK));
        let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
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
        assert_eq!(
            requests[0].1,
            serde_json::json!({"call": "enter", "proto": 2, "withable": "lock", "args": lock_args(), "settings": {}})
        );
        assert_eq!(
            requests[1].1,
            serde_json::json!({"call": "exit", "withable": "lock", "args": lock_args()}),
            "`exit` repeats `enter`'s withable and args, and no `proto` or `settings`"
        );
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
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per reply");
            let seen = root.join("scope.log");
            let providers = registry(&root, &scoped(&seen, reply, OK));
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
            let providers = registry(&root, &scoped(&root.join("scope.log"), OK, reply));
            let (adapter, groups) = adapter(&providers, Duration::from_millis(200));
            let scope = adapter
                .enter("@acme/kanban", "lock", lock_card(), &ctx(&root))
                .unwrap_or_else(|err| panic!("`{tag}`: the scope is set up: {err}"));
            assert_eq!(scope.exit(), Err(want.to_string()), "{tag}");
            assert_eq!(groups.tracked_groups(), 0, "`{tag}` left a group behind");
        }
    }

    #[test]
    fn a_scope_that_does_not_bind_faults_and_spawns_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("ran.marker");
        let body = format!("#!/bin/sh\n: > '{}'\n", marker.display());
        let providers = registry(tmp.path(), &body);
        let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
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
                vec![
                    (None, card()),
                    (Some("colour".into()), Value::Str("red".into())),
                ],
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
        assert!(!marker.exists(), "nothing was spawned");
    }

    #[test]
    fn no_run_kill_reaches_a_scopes_child() {
        // An agent deadline, a cancelled `parallel` branch and a force-abandon all aim at
        // the run's token; the scope's child must outlive them to receive its `exit`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let providers = registry(tmp.path(), &scoped(&seen, OK, OK));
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
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let providers = registry(tmp.path(), &scoped(&seen, OK, OK));
        let (adapter, groups) = adapter(&providers, Duration::from_secs(5));
        let scope = adapter
            .enter("@acme/kanban", "lock", lock_card(), &ctx(tmp.path()))
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        assert_eq!(groups.tracked_groups(), 1);
        drop(scope);
        assert_eq!(groups.tracked_groups(), 0);
        assert_eq!(logged(&seen).len(), 1, "no `exit` is sent on drop");
    }

    #[test]
    fn a_provider_declaring_only_withables_gets_a_per_call_child() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("scope.log");
        let manifest = "name = \"@acme/locks\"\nversion = \"0.1.0\"\nproto = 2\n\
                        shape = \"provider\"\nsource = \"https://example.com/afkd-locks\"\n\
                        exec = \"bot\"\n\n[[withable]]\nname = \"hold\"\n\n  \
                        [[withable.param]]\n  name = \"name\"\n  type = \"string\"\n  \
                        required = true\n";
        let providers = registry_of(tmp.path(), "@acme/locks", manifest, &scoped(&seen, OK, OK));
        assert!(
            providers
                .plugins
                .action_providers()
                .contains_key("@acme/locks"),
            "{:?}",
            providers.plugins.action_providers().keys()
        );
        let (adapter, _) = adapter(&providers, Duration::from_secs(5));
        let name = vec![(None, Value::Str("digest — 夜間 ✓".into()))];
        let scope = adapter
            .enter("@acme/locks", "hold", name, &ctx(tmp.path()))
            .unwrap_or_else(|err| panic!("the scope is set up: {err}"));
        scope.exit().expect("the scope is torn down");
        let requests = logged(&seen);
        assert_eq!(
            requests[0].1,
            serde_json::json!({"call": "enter", "proto": 2, "withable": "hold", "args": {"name": "digest — 夜間 ✓"}, "settings": {}})
        );
        assert_eq!(requests[1].1["call"], "exit");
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
            Precall::of(Ok(ReplyLine::Line(r#"{"ok":true}"#.to_string()))),
            Precall::Spoke
        );
        assert_eq!(Precall::of(Ok(ReplyLine::OverCap)), Precall::Spoke);
        assert_eq!(
            Precall::of(Err(mpsc::TryRecvError::Disconnected)),
            Precall::Gone
        );
        assert_eq!(Precall::of(Err(mpsc::TryRecvError::Empty)), Precall::Clear);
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
        std::thread::sleep(Duration::from_secs(5));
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
        let providers = registry(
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
}
