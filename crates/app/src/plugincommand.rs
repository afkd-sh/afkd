//! The **command protocol** (ADR-0082, amending §3): dispatch one `run_plugin NAME VERB`
//! step to an installed plugin's executable, behind the engine's
//! [`PluginCommandRunner`] seam.
//!
//! One child per invocation — the worker's lifetime, not the trigger's (§7) — spoken to in
//! newline-delimited JSON on its stdin/stdout:
//!
//! ```text
//! → {"call":"hello","proto":1,"verb":"comment"}
//! ← {"ok":true,"proto":1}
//!
//! → {"call":"command","verb":"comment","args":{"text":"handled by afkd in run-7"}}
//! ← {"ok":true}
//! ← {"ok":false,"reason":"the issue is closed"}
//! ```
//!
//! **The grammar stays closed.** `run_plugin` is afkd's own keyword, so a config naming a
//! plugin this host has not installed parses identically here and faults at *load* —
//! [`validate_plugin_commands`](crate::factories) refuses it against the carried registry,
//! spawning nothing. Nothing in this module runs unless a resolved step actually fires,
//! which is what keeps `validate` and `doctor` hermetic (§8/§12).
//!
//! **The step's own confinement reaches the child.** The spawn goes through
//! [`ChildProcessGroups::spawn_in_group`] with the [`RunContext`]'s stack unchanged, so a
//! `run_plugin` inside an `in_sandbox` body is confined exactly as the `run_cmd` beside it
//! is — and fails closed on a host with no backend (ADR-0011 §5). That is the one place
//! this differs from the trigger child, which ADR-0082 §7 leaves unconfined: a step has a
//! stack, an arming does not.
//!
//! **The child is always ended, on every path.** `ok`, `!ok`, malformed, crashed and
//! timed-out alike go through the one [`PluginCommandAdapter::end`], which SIGKILLs the
//! group **by pgid**. Not by token: an `in_parallel` fans its branches under the one
//! `ctx.run_token`, so a token-scoped teardown from one step would kill a sibling
//! branch's agent. The group is still *registered* under the run token, so the run's own
//! deadline and an operator's force-stop still reach a wedged child.
//!
//! **stdout is protocol; stderr is the debug channel** (§6). The child's stderr is teed
//! into the run's captured output under the `[<plugin>:err]` source tag, exactly as an
//! in-tree worker's is.

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use afkd_config::SettingsTree;
use afkd_engine::command::{PluginCommandOutcome, PluginCommandRunner};
use afkd_engine::context::RunContext;
use afkd_engine::log::LogStream;
use afkd_system::{drain_capturing, source_prefix, ChildProcessGroups, Pid, SpawnSpec, SpawnStdio};

use crate::factories::ProviderRegistry;
use crate::plugins::{PluginKind, PLUGIN_PROTO};
use crate::plugintrigger::{frame_replies, Precall, ReplyLine, OUT_OF_TURN};
use crate::pluginworker;
use crate::proto::MAX_LINE;

/// The two calls this protocol makes.
const HELLO: &str = "hello";
const COMMAND: &str = "command";

/// How long one call may take before the step gives up on its child — ADR-0082 §7's
/// per-call deadline, the same minute a trigger's calls get. A field rather than a bare
/// constant read at the call site, so the hang test injects a short one instead of
/// sleeping a minute.
const CALL_DEADLINE: Duration = Duration::from_secs(60);

/// How long [`Live::gone_note`] waits for a child whose stdout just closed to be reaped,
/// so a crash reports its exit status rather than "it closed its stdout". Short enough
/// that a child which closed stdout and stayed alive is not waited on meaningfully.
const REAP_GRACE: Duration = Duration::from_millis(250);

/// Dispatches a `run_plugin NAME VERB { … }` step to the plugin that declares the verb.
///
/// Holds the resolved `(plugin, verb) → declaration` table rather than borrowing the
/// registry: the adapter outlives the build, and the declaration is all a dispatch needs
/// (the executable to spawn, and the vocabulary that lowers the bag).
pub(crate) struct PluginCommandAdapter {
    commands: BTreeMap<(String, String), PluginKind>,
    process_groups: Arc<ChildProcessGroups>,
    call_deadline: Duration,
}

impl PluginCommandAdapter {
    /// The adapter over everything `providers` found installed.
    pub(crate) fn new(
        providers: &ProviderRegistry,
        process_groups: Arc<ChildProcessGroups>,
    ) -> Self {
        Self {
            commands: providers.plugin_commands().clone(),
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

    /// The operator-facing sentence for one failure shape, leading with the verb and the
    /// plugin that supplies it — the [`pluginworker`](crate::pluginworker) sentence with
    /// `command` in place of `worker kind`.
    fn fault(name: &str, verb: &str, problem: impl std::fmt::Display) -> PluginCommandOutcome {
        PluginCommandOutcome::Fault(format!("command `{verb}` on plugin `{name}`: {problem}"))
    }

    /// Spawn the child through the one chokepoint with the step's own stack, and arm its
    /// two reader threads.
    fn spawn(&self, decl: &PluginKind, ctx: &RunContext) -> Result<Live, String> {
        // Field for field the `run_cmd` spec (`system::command`), which is what makes a
        // `run_plugin` confined exactly as the command step beside it: the working dir,
        // the worktree backing store as structural grants with its read-only islands, the
        // run's env, and the run-context map the composer late-binds a
        // `@{run:scratch_dir}` policy path against. Stdio is duplex — stdin a pipe we
        // write and MUST close, stdout the reply, stderr the debug channel.
        let spec = SpawnSpec::new(&decl.exec)
            .current_dir(&ctx.working_dir)
            .granted_dirs(ctx.backing_store.read_write.to_vec())
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .envs(ctx.extra_env.clone())
            .sandbox_context(ctx.run_context_map())
            .stdio(SpawnStdio::PipedDuplex);

        // The run's own token, so the run deadline and the supervisor's force-abandon
        // still reach a wedged child; the teardown below is pgid-precise for exactly the
        // reason this registration is token-wide.
        let (mut child, pgid) = self
            .process_groups
            .spawn_in_group(ctx.run_token.as_str(), &spec, &ctx.sandbox)
            .map_err(|err| {
                format!(
                    "its executable {} could not be run: {err}",
                    decl.exec.display()
                )
            })?;
        let Some(stdin) = child.stdin.take() else {
            // Unreachable with `PipedDuplex`, but a child with no write half is a child
            // nothing can ever talk to — ended here rather than left to outlive the run.
            self.process_groups.kill_pgid_now(pgid);
            let _ = child.wait();
            self.process_groups.deregister(pgid);
            return Err("its stdin could not be opened".to_string());
        };
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        // Bounded at one, the trigger's rule: a child that writes with no call
        // outstanding parks its reader instead of growing a buffer.
        let (tx, replies) = mpsc::sync_channel::<ReplyLine>(1);
        let framer = thread::spawn(move || {
            if let Some(out) = stdout {
                frame_replies(BufReader::new(out), &tx);
            }
        });
        // Teed into the run's captured output under `[<plugin>:err]`, exactly as a plugin
        // worker's stderr is. `None` headless ⇒ the drain still runs and writes nothing,
        // which is what keeps the child from wedging on a full stderr pipe.
        let capture = ctx.captured_output.as_ref().map(|capture| {
            (
                Arc::clone(&capture.sink),
                source_prefix(&capture.prefix, &decl.plugin, LogStream::Stderr),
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
                );
            }
        });
        Ok(Live {
            stdin,
            replies,
            pgid,
            child,
            readers: vec![framer, diagnostics],
        })
    }

    /// Take the child down — **one** exit path, taken on every outcome.
    ///
    /// Close its stdin so a cooperative plugin reads EOF and leaves, SIGKILL the group for
    /// one that does not, and join both readers. The reap runs on its own thread *beside*
    /// the kill for the reason [`plugintrigger`](crate::plugintrigger)'s does: an unreaped
    /// zombie still answers an existence probe.
    ///
    /// [`ChildProcessGroups::kill_pgid_now`] rather than the escalation ladder: this child
    /// has already given its answer, or forfeited it, so there is nothing left to flush —
    /// and a plugin that ignores SIGINT would otherwise hold the step for seconds.
    fn end(&self, live: Live) {
        let Live {
            stdin,
            replies,
            pgid,
            mut child,
            readers,
        } = live;
        drop(stdin);
        let reaper = thread::spawn(move || {
            let _ = child.wait();
        });
        self.process_groups.kill_pgid_now(pgid);
        let _ = reaper.join();
        // Before the joins: the framer parks on a bounded `send`, and a dropped receiver
        // is what unblocks it.
        drop(replies);
        for reader in readers {
            let _ = reader.join();
        }
        self.process_groups.deregister(pgid);
    }

    /// The `hello` handshake then the `command` call, over a live child.
    ///
    /// Split out of [`PluginCommandRunner::run`] so the teardown below it is
    /// unconditional: every failure here is a `String`, and the caller ends the child
    /// whichever way this returns.
    fn exchange(
        &self,
        live: &mut Live,
        decl: &PluginKind,
        verb: &str,
        props: &SettingsTree,
    ) -> Result<PluginCommandOutcome, String> {
        // `hello` first, matching both other plugin protocols: it is where the `proto`
        // equality gate lives, which is why the `command` reply carries no version field.
        let request = crate::proto::to_line(&HelloRequest {
            call: HELLO,
            proto: PLUGIN_PROTO,
            verb,
        });
        let reply = live.call(HELLO, &request, self.call_deadline)?;
        let hello: HelloReply = serde_json::from_str(&reply)
            .map_err(|err| format!("it wrote a malformed `hello` reply: {err}"))?;
        if hello.proto != PLUGIN_PROTO {
            return Err(format!(
                "it answered `hello` with plugin protocol {}; this afkd speaks {PLUGIN_PROTO}",
                hello.proto
            ));
        }
        if !hello.ok {
            return Err("it refused the `hello` handshake".to_string());
        }

        // The bag, lowered by the **verb's** declared vocabulary through the worker's own
        // lowering — one `KEY value? block?` → JSON mapping for the whole product, so a
        // `repeatable` key is an array at every depth here exactly as it is there.
        let request = crate::proto::to_line(&CommandRequest {
            call: COMMAND,
            verb,
            args: pluginworker::settings_json(decl, props),
        });
        let reply = live.call(COMMAND, &request, self.call_deadline)?;
        let answer: CommandReply = serde_json::from_str(&reply)
            .map_err(|err| format!("it wrote a malformed `command` reply: {err}"))?;
        Ok(if answer.ok {
            PluginCommandOutcome::Ok
        } else {
            // The plugin's own refusal. It is a fault of the step — a command that did not
            // happen is not a step that succeeded — worded with the plugin's `reason`
            // verbatim, or a plain refusal when it gave none.
            Self::fault(
                &decl.plugin,
                verb,
                answer
                    .reason
                    .filter(|reason| !reason.trim().is_empty())
                    .unwrap_or_else(|| "it refused the command".to_string()),
            )
        })
    }
}

impl PluginCommandRunner for PluginCommandAdapter {
    fn run(
        &self,
        name: &str,
        verb: &str,
        props: &SettingsTree,
        ctx: &RunContext,
    ) -> PluginCommandOutcome {
        let Some(decl) = self.commands.get(&(name.to_string(), verb.to_string())) else {
            // Unreachable after `validate_plugin_commands`, which refuses an unresolved
            // step at load on both the `validate` and the run path. Answered in the same
            // shape rather than panicking a live daemon.
            return Self::fault(name, verb, "no installed plugin declares it");
        };
        let mut live = match self.spawn(decl, ctx) {
            Ok(live) => live,
            Err(problem) => return Self::fault(name, verb, problem),
        };
        let outcome = self.exchange(&mut live, decl, verb, props);
        // Unconditional: `ok`, `!ok`, malformed, crashed and timed-out alike. A
        // per-invocation child that outlived its step would accumulate for the life of
        // the daemon.
        self.end(live);
        match outcome {
            Ok(outcome) => outcome,
            Err(problem) => Self::fault(name, verb, problem),
        }
    }
}

/// A spawned plugin child: the write half of its wire, the framed lines its reader thread
/// hands over, and everything teardown needs.
struct Live {
    stdin: std::process::ChildStdin,
    replies: mpsc::Receiver<ReplyLine>,
    pgid: Pid,
    child: std::process::Child,
    /// The stdout framer and the stderr drain, joined at teardown.
    readers: Vec<JoinHandle<()>>,
}

impl Live {
    /// Write one call line and read its reply, strictly one-in-one-out — the trigger's
    /// rule, unchanged.
    ///
    /// A line already waiting is **not** consumed: this child speaks twice and only when
    /// spoken to, so an unsolicited line means the next reply read would be the previous
    /// one, and that desync is what ends the call instead.
    fn call(&mut self, call: &str, line: &str, deadline: Duration) -> Result<String, String> {
        match Precall::of(self.replies.try_recv()) {
            Precall::Spoke => return Err(OUT_OF_TURN.to_string()),
            Precall::Gone => return Err(self.gone_note()),
            Precall::Clear => {}
        }
        // A write error is deliberately NOT raised: a child that exited early gives us
        // `EPIPE` here, and the reply (or its absence) is the verdict that names what
        // actually happened.
        let _ = self.stdin.write_all(line.as_bytes());
        let _ = self.stdin.write_all(b"\n");
        let _ = self.stdin.flush();
        match self.replies.recv_timeout(deadline) {
            Ok(ReplyLine::Line(reply)) => Ok(reply),
            Ok(ReplyLine::OverCap) => Err(format!(
                "it answered `{call}` with a line over {MAX_LINE} bytes"
            )),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "it did not answer `{call}` within {}s",
                deadline.as_secs_f64()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(self.gone_note()),
        }
    }

    /// How a child whose stdout has closed ended — the operator's only clue about a plugin
    /// that stopped talking.
    ///
    /// Polled `try_wait` rather than `wait`: a child that closed its stdout and stayed
    /// alive must not block the step, but a child that *crashed* has usually not been
    /// reaped yet at the instant its stdout reaches EOF — so answering on the first
    /// `Ok(None)` would report "it closed its stdout" for an exit the operator needs the
    /// status of. [`REAP_GRACE`] bounds the wait; the path is already failing, so it costs
    /// nothing anyone waits on.
    fn gone_note(&mut self) -> String {
        let deadline = Instant::now() + REAP_GRACE;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        match self.child.try_wait() {
            Ok(Some(status)) => match status.code() {
                Some(code) => format!("it exited with status {code}"),
                None => format!(
                    "it was killed by signal {}",
                    std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0)
                ),
            },
            Ok(None) => "it closed its stdout without answering".to_string(),
            Err(err) => format!("it could not be reaped: {err}"),
        }
    }
}

/// The `hello` line. `verb` rides along so a plugin that supplies several commands knows
/// which one it is about to be asked for before it decides whether to greet at all.
#[derive(Debug, Serialize)]
struct HelloRequest<'a> {
    call: &'static str,
    proto: u32,
    verb: &'a str,
}

/// The `hello` reply — the one version gate on this wire.
///
/// No `deny_unknown_fields`: §6's tolerance rule keeps a newer plugin's extra field from
/// becoming a fault. Both fields are **required** — an absent one is a malformed reply,
/// which is a different sentence from a version skew.
#[derive(Debug, Deserialize)]
struct HelloReply {
    ok: bool,
    proto: u32,
}

/// The `command` line: the verb, and the step's prop bag lowered to its arguments.
#[derive(Debug, Serialize)]
struct CommandRequest<'a> {
    call: &'static str,
    verb: &'a str,
    args: serde_json::Value,
}

/// The `command` reply. `proto` is not repeated — `hello` already gated it.
#[derive(Debug, Deserialize)]
struct CommandReply {
    ok: bool,
    /// Why the plugin refused, when it says. Carried verbatim into the step's fault, so
    /// the sentence an operator reads is the plugin's own.
    #[serde(default)]
    reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::time::Instant;

    use afkd_config::{SettingsEntry, SettingsValue};
    use afkd_engine::context::RunToken;
    use afkd_engine::log::CapturedOutput;
    use afkd_engine::testutil::RecordingSink;

    use crate::factories::ProviderRegistry;
    use crate::plugins::Plugins;

    use super::*;

    /// A manifest declaring the two verbs every case below invokes: one taking a bag with
    /// a nested block and a `repeatable` key, one bare. `exec` is `bot` — the script each
    /// test writes into the same directory.
    const MANIFEST: &str = r#"
name = "linear"
version = "0.3.1"
proto = 1
shape = "provider"
source = "https://github.com/example/afkd-linear"
exec = "bot"

[[command]]
verb = "comment"
settings = ["text", "label", "move_to"]
required = ["text"]
repeatable = ["label"]

[[command.block]]
path = "move_to"
settings = ["at"]

[[command]]
verb = "is_stale"
"#;

    /// The registry over a plugin directory holding `body` as its executable — built
    /// through the **real** discovery walk, so `exec` resolves exactly as production
    /// resolves it and the `[[command]]` tables are the ones a manifest really yields.
    fn registry(tmp: &std::path::Path, body: &str) -> ProviderRegistry {
        let dir = tmp.join("linear");
        std::fs::create_dir_all(&dir).expect("mk the plugin dir");
        std::fs::write(dir.join(crate::plugins::MANIFEST_FILENAME), MANIFEST).expect("manifest");
        let exec = dir.join("bot");
        std::fs::write(&exec, body).expect("write the plugin executable");
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let builtin = ProviderRegistry::builtin();
        let (plugins, faults) = Plugins::load_from(
            tmp,
            crate::plugins::Builtins {
                triggers: &builtin.trigger_kinds(),
                workers: &builtin.worker_kinds(),
            },
        );
        assert!(faults.is_empty(), "fixture manifest is broken: {faults:?}");
        ProviderRegistry::with_plugins(plugins)
    }

    /// A **realistic, adversarial** bag for `comment`: a multi-line wide-glyph value
    /// carrying shell metacharacters, the `repeatable` key written twice with a wide
    /// atom, and a nested block beside a scalar. Every shape `settings_json`'s table maps,
    /// so a lowering regression shows up here rather than only in the e2e.
    fn adversarial_bag() -> SettingsTree {
        let entry =
            |key: &str, value: Option<SettingsValue>, block: Option<SettingsTree>| SettingsEntry {
                key: key.to_string(),
                line: 0,
                value,
                block,
            };
        SettingsTree::from_entries(vec![
            entry(
                "text",
                Some(SettingsValue::Scalar(
                    "デプロイ done\n  - touched `src/{a,b}.rs`".into(),
                )),
                None,
            ),
            entry("label", Some(SettingsValue::Scalar("triaged".into())), None),
            entry("label", Some(SettingsValue::Scalar("媒体".into())), None),
            entry(
                "move_to",
                Some(SettingsValue::Scalar("Done".into())),
                Some(SettingsTree::from_entries(vec![entry(
                    "at",
                    Some(SettingsValue::Scalar("top".into())),
                    None,
                )])),
            ),
        ])
    }

    /// A working dir the child can be spawned into — its name carries a space, which a
    /// spec built by string concatenation would not survive.
    fn work_dir(root: &std::path::Path) -> std::path::PathBuf {
        let work = root.join("a work tree");
        std::fs::create_dir_all(&work).expect("mk the working dir");
        work
    }

    /// A context in `root`, with a working dir the child can write into.
    fn ctx(root: &std::path::Path) -> RunContext {
        RunContext::new(
            work_dir(root),
            root.join("scratch"),
            RunToken::new("run-cmd"),
        )
    }

    /// A `#!/bin/sh` plugin that greets, then answers `line` to the `command` call.
    ///
    /// Written as a read-then-answer loop rather than two blind `printf`s, so the fixture
    /// really honours the one-in-one-out rule the adapter is being tested against.
    fn greeting_then(line: &str) -> String {
        format!(
            "#!/bin/sh\n\
             read -r hello\n\
             printf '%s\\n' '{{\"ok\":true,\"proto\":1}}'\n\
             read -r command\n\
             printf '%s\\n' '{line}'\n"
        )
    }

    /// Dispatch `verb` with `props` through an adapter over `body`, returning the outcome
    /// **and** the group census afterwards — which every case asserts, because the one
    /// unconditional teardown is what keeps a per-invocation child from accumulating.
    fn dispatch(
        tmp: &std::path::Path,
        body: &str,
        verb: &str,
        props: &SettingsTree,
    ) -> (PluginCommandOutcome, usize) {
        let providers = registry(tmp, body);
        let groups = ChildProcessGroups::new();
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups))
            .with_call_deadline(Duration::from_secs(5));
        let outcome = adapter.run("linear", verb, props, &ctx(tmp));
        (outcome, groups.tracked_groups())
    }

    #[test]
    fn a_plugin_answering_ok_proceeds_and_leaves_no_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (outcome, tracked) = dispatch(
            tmp.path(),
            &greeting_then(r#"{"ok":true}"#),
            "comment",
            &adversarial_bag(),
        );
        assert_eq!(outcome, PluginCommandOutcome::Ok);
        assert_eq!(tracked, 0, "the invocation's group is deregistered");
    }

    #[test]
    fn the_plugin_receives_the_handshake_then_the_lowered_bag() {
        // The wire's input half, over the adversarial bag: two calls, each ONE line
        // whatever the bag holds, with `repeatable` lowered to an array and the nested
        // block to an object beside its `@value`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("calls.jsonl");
        let body = format!(
            "#!/bin/sh\n\
             read -r hello\n\
             printf '%s\\n' \"$hello\" >> '{seen}'\n\
             printf '%s\\n' '{{\"ok\":true,\"proto\":1}}'\n\
             read -r command\n\
             printf '%s\\n' \"$command\" >> '{seen}'\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            seen = seen.display()
        );
        let (outcome, _) = dispatch(tmp.path(), &body, "comment", &adversarial_bag());
        assert_eq!(outcome, PluginCommandOutcome::Ok);

        let text = std::fs::read_to_string(&seen).expect("the plugin captured its calls");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "two calls, two lines: {text}");
        let hello: serde_json::Value = serde_json::from_str(lines[0]).expect("valid JSON");
        assert_eq!(
            hello,
            serde_json::json!({"call": "hello", "proto": 1, "verb": "comment"})
        );
        let call: serde_json::Value = serde_json::from_str(lines[1]).expect("valid JSON");
        assert_eq!(call["call"], "command");
        assert_eq!(call["verb"], "comment");
        assert_eq!(
            call["args"],
            serde_json::json!({
                // The multi-line value crosses on one line, with its newline escaped.
                "text": "デプロイ done\n  - touched `src/{a,b}.rs`",
                // Declared `repeatable`, so both occurrences are elements of one array.
                "label": ["triaged", "媒体"],
                // A value beside a block: the `@value` key plus the nested level.
                "move_to": {"@value": "Done", "at": "top"},
            })
        );
    }

    #[test]
    fn a_bagless_verb_sends_an_empty_args_object() {
        // `{}` rather than `null`, so a plugin reading `args.get("x")` gets a miss and
        // not a type error.
        let tmp = tempfile::tempdir().expect("tempdir");
        let seen = tmp.path().join("calls.jsonl");
        let body = format!(
            "#!/bin/sh\n\
             read -r hello\n\
             printf '%s\\n' '{{\"ok\":true,\"proto\":1}}'\n\
             read -r command\n\
             printf '%s\\n' \"$command\" >> '{seen}'\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            seen = seen.display()
        );
        let (outcome, _) = dispatch(tmp.path(), &body, "is_stale", &SettingsTree::default());
        assert_eq!(outcome, PluginCommandOutcome::Ok);
        let call: serde_json::Value =
            serde_json::from_str(std::fs::read_to_string(&seen).expect("captured").trim())
                .expect("valid JSON");
        assert_eq!(call["args"], serde_json::json!({}));
    }

    #[test]
    fn a_refusal_carries_the_plugins_reason_verbatim() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (outcome, tracked) = dispatch(
            tmp.path(),
            &greeting_then(r#"{"ok":false,"reason":"the 課題 is closed"}"#),
            "comment",
            &adversarial_bag(),
        );
        let PluginCommandOutcome::Fault(sentence) = outcome else {
            panic!("`ok:false` is a fault, not a success");
        };
        assert_eq!(
            sentence,
            "command `comment` on plugin `linear`: the 課題 is closed"
        );
        assert_eq!(tracked, 0);
    }

    #[test]
    fn a_refusal_with_no_reason_still_says_what_happened() {
        // A plugin that answers `ok:false` and says nothing must not produce an empty
        // clause — the operator would read "on plugin `linear`: " and learn nothing.
        let tmp = tempfile::tempdir().expect("tempdir");
        for reply in [r#"{"ok":false}"#, r#"{"ok":false,"reason":"  "}"#] {
            let root = tmp.path().join(reply.len().to_string());
            std::fs::create_dir_all(&root).expect("mk a root per reply");
            let (outcome, tracked) = dispatch(
                &root,
                &greeting_then(reply),
                "is_stale",
                &SettingsTree::default(),
            );
            assert_eq!(
                outcome,
                PluginCommandOutcome::Fault(
                    "command `is_stale` on plugin `linear`: it refused the command".to_string()
                ),
                "for {reply}"
            );
            assert_eq!(tracked, 0);
        }
    }

    /// The three ways the wire breaks, each a fault naming the verb and the plugin — and
    /// each leaving **no** tracked group, because the teardown is one unconditional path
    /// and not a per-outcome branch.
    ///
    /// The fourth — a child speaking **out of turn** — is not here: whether a stray line
    /// has reached the framer by the instant a call starts is a genuine race, so a live
    /// fixture would pin it only probabilistically. The rule itself is decidable without a
    /// child, and [`the_pre_call_drain_refuses_a_line_written_out_of_turn`] pins it there.
    #[test]
    fn every_broken_wire_faults_and_leaves_no_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (tag, body, needle) in [
            // Crashed: exits before answering the `command` call.
            (
                "crashed",
                "#!/bin/sh\nread -r hello\nprintf '%s\\n' '{\"ok\":true,\"proto\":1}'\nexit 3\n"
                    .to_string(),
                "exited with status 3",
            ),
            // Malformed: a line that is not JSON at all.
            (
                "malformed",
                greeting_then("not json at all"),
                "it wrote a malformed `command` reply",
            ),
            // Version skew on the one gate that carries it.
            (
                "skew",
                "#!/bin/sh\nread -r hello\nprintf '%s\\n' '{\"ok\":true,\"proto\":99}'\nsleep 5\n"
                    .to_string(),
                "plugin protocol 99",
            ),
        ] {
            let root = tmp.path().join(tag);
            std::fs::create_dir_all(&root).expect("mk a root per tag");
            let (outcome, tracked) = dispatch(&root, &body, "is_stale", &SettingsTree::default());
            let PluginCommandOutcome::Fault(sentence) = outcome else {
                panic!("`{tag}` must fault");
            };
            assert!(
                sentence.starts_with("command `is_stale` on plugin `linear`: ")
                    && sentence.contains(needle),
                "`{tag}` got {sentence}"
            );
            assert_eq!(tracked, 0, "`{tag}` left a group behind");
        }
    }

    /// The one-in-one-out rule, as the value it is decided through: a line already
    /// waiting is **refused**, never consumed.
    ///
    /// That is the whole point — this child speaks twice and only when spoken to, so a
    /// stray line consumed as `hello`'s reply would make the `command` call read the real
    /// `hello` reply and answer a question nobody asked. The rule is shared with the
    /// trigger's long-lived child rather than re-implemented, so the two cannot drift.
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
    fn a_plugin_that_never_answers_hits_the_injected_deadline() {
        // The 60s production deadline, injected short. The child sleeps far past the
        // budget, so only the deadline can end this call.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry(tmp.path(), "#!/bin/sh\nread -r hello\nsleep 600\n");
        let groups = ChildProcessGroups::new();
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups))
            .with_call_deadline(Duration::from_millis(200));
        let started = Instant::now();
        let outcome = adapter.run(
            "linear",
            "is_stale",
            &SettingsTree::default(),
            &ctx(tmp.path()),
        );
        let PluginCommandOutcome::Fault(sentence) = outcome else {
            panic!("a silent plugin must fault");
        };
        assert!(
            sentence.contains("did not answer `hello` within"),
            "{sentence}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the call returned well inside the 600s the plugin would have slept"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_background_grandchild_does_not_outlive_the_step() {
        // The leak the unconditional teardown exists to prevent, and the case a
        // reply-shaped-only test would miss: the plugin answers cleanly and *then* leaves
        // a background process behind. The pgid kill reaches it, so the marker its
        // grandchild would write never appears.
        let tmp = tempfile::tempdir().expect("tempdir");
        let marker = tmp.path().join("grandchild.marker");
        let body = format!(
            "#!/bin/sh\n\
             read -r hello\n\
             printf '%s\\n' '{{\"ok\":true,\"proto\":1}}'\n\
             read -r command\n\
             ( sleep 3; : > '{marker}' ) &\n\
             printf '%s\\n' '{{\"ok\":true}}'\n",
            marker = marker.display()
        );
        let (outcome, tracked) = dispatch(tmp.path(), &body, "is_stale", &SettingsTree::default());
        assert_eq!(outcome, PluginCommandOutcome::Ok);
        assert_eq!(tracked, 0);
        std::thread::sleep(Duration::from_secs(5));
        assert!(
            !marker.exists(),
            "the background grandchild survived the step's teardown"
        );
    }

    #[test]
    fn the_childs_stderr_is_teed_into_the_runs_captured_output() {
        // stdout is protocol; stderr is the debug channel (ADR-0082 §6). Each line is
        // tagged with the **plugin's** name, as a trigger child's is. The multi-line
        // unicode traceback is the realistic shape, and the reply is proven NOT teed.
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = "#!/bin/sh\n\
             read -r hello\n\
             printf '%s\\n' '{\"ok\":true,\"proto\":1}'\n\
             read -r command\n\
             printf '%s\\n' 'Traceback (most recent call last):' \
             '  RuntimeError: 認証に失敗しました' 1>&2\n\
             printf '%s\\n' '{\"ok\":true}'\n";
        let providers = registry(tmp.path(), body);
        let groups = ChildProcessGroups::new();
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups));
        let sink = Arc::new(RecordingSink::new());
        let mut ctx = ctx(tmp.path());
        ctx.captured_output = Some(CapturedOutput {
            sink: Arc::clone(&sink) as Arc<dyn afkd_engine::log::LogSink>,
            prefix: Arc::from(b"[cards] ".as_slice()),
            node: None,
        });
        assert_eq!(
            adapter.run("linear", "is_stale", &SettingsTree::default(), &ctx),
            PluginCommandOutcome::Ok,
            "stderr is not protocol: a chatty plugin still succeeds"
        );

        let logged = sink.texts().join("");
        for line in [
            "Traceback (most recent call last):",
            "  RuntimeError: 認証に失敗しました",
        ] {
            assert!(
                logged.contains(&format!("[cards] [linear:err] {line}")),
                "the stderr line is teed with its source tag: {logged}"
            );
        }
        assert!(
            !logged.contains("\"ok\""),
            "the reply is protocol, not log output: {logged}"
        );
    }

    #[test]
    fn the_spawn_carries_the_steps_sandbox_stack_to_the_chokepoint() {
        // A `run_plugin` inside an `in_sandbox` body is confined exactly as the
        // `run_cmd` beside it is — the step's own stack reaches the one spawn chokepoint,
        // not an empty one. Observed at a recording confiner rather than asserted about
        // the code.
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
        let providers = registry(tmp.path(), &greeting_then(r#"{"ok":true}"#));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let groups = ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups));

        // Two attachments, the shape a nested `in_sandbox` builds — so an adapter that
        // passed only the innermost, or an empty stack, is caught.
        let policy = |body: SettingsTree| SandboxPolicy::new(body);
        let stack = SandboxStack(vec![
            policy(SettingsTree::from_entries(vec![SettingsEntry {
                key: "network".into(),
                line: 0,
                value: Some(SettingsValue::Scalar("none".into())),
                block: None,
            }])),
            policy(SettingsTree::from_entries(vec![SettingsEntry {
                key: "read_only".into(),
                line: 0,
                value: Some(SettingsValue::Scalar(
                    tmp.path().join("ro").to_string_lossy().into_owned(),
                )),
                block: None,
            }])),
        ]);
        let ctx = ctx(tmp.path()).with_sandbox(stack);
        assert_eq!(
            adapter.run("linear", "comment", &adversarial_bag(), &ctx),
            PluginCommandOutcome::Ok
        );

        let seen = seen.lock().unwrap_or_else(|p| p.into_inner());
        let composed = seen.last().expect("the confiner composed a policy");
        assert_eq!(
            composed.network,
            NetworkMode::None,
            "the outer attachment reached the chokepoint"
        );
        assert!(
            composed
                .fs
                .contains(&(tmp.path().join("ro"), FsMode::ReadOnly)),
            "…and so did the inner one: {:?}",
            composed.fs
        );
        // …composed with the spec's structural dirs: the step's working dir is
        // read-write in the effective policy, which is proof the whole spec crossed.
        assert!(composed
            .fs
            .contains(&(ctx.working_dir.clone(), FsMode::ReadWrite)));
    }

    #[test]
    fn a_confined_step_fails_closed_with_no_backend() {
        // ADR-0011 §5, at this seam: a non-empty stack on a host with **no** confiner
        // must fault, never spawn unconfined. The plugin would answer `ok` if it ran, so
        // a pass here cannot be the fixture refusing.
        let tmp = tempfile::tempdir().expect("tempdir");
        use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
        let providers = registry(tmp.path(), &greeting_then(r#"{"ok":true}"#));
        let groups = ChildProcessGroups::new();
        assert!(!groups.has_confiner(), "the fixture installs no backend");
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups));
        let ctx = ctx(tmp.path()).with_sandbox(SandboxStack(vec![SandboxPolicy::new(
            SettingsTree::from_entries(vec![SettingsEntry {
                key: "network".into(),
                line: 0,
                value: Some(SettingsValue::Scalar("none".into())),
                block: None,
            }]),
        )]));
        let PluginCommandOutcome::Fault(sentence) =
            adapter.run("linear", "is_stale", &SettingsTree::default(), &ctx)
        else {
            panic!("a confined step with no backend must fail closed");
        };
        assert!(
            sentence.starts_with("command `is_stale` on plugin `linear`: "),
            "{sentence}"
        );
        assert_eq!(groups.tracked_groups(), 0, "nothing was spawned");
    }

    #[test]
    fn an_unresolvable_verb_faults_rather_than_spawning() {
        // The total arm: unreachable after `validate_plugin_commands`, but it answers in
        // the same shape rather than panicking a live daemon — and spawns nothing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry(tmp.path(), &greeting_then(r#"{"ok":true}"#));
        let groups = ChildProcessGroups::new();
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups));
        let PluginCommandOutcome::Fault(sentence) = adapter.run(
            "linear",
            "nosuch",
            &SettingsTree::default(),
            &ctx(tmp.path()),
        ) else {
            panic!("an unresolvable verb must fault");
        };
        assert_eq!(
            sentence,
            "command `nosuch` on plugin `linear`: no installed plugin declares it"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn a_missing_executable_faults_naming_the_program() {
        // The plugin resolved, its program did not: the operator needs the path, because
        // a manifest's `exec` is deliberately not canonicalized at discovery.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry(tmp.path(), &greeting_then(r#"{"ok":true}"#));
        std::fs::remove_file(tmp.path().join("linear").join("bot")).expect("unbuild the plugin");
        let groups = ChildProcessGroups::new();
        let adapter = PluginCommandAdapter::new(&providers, Arc::clone(&groups));
        let PluginCommandOutcome::Fault(sentence) = adapter.run(
            "linear",
            "is_stale",
            &SettingsTree::default(),
            &ctx(tmp.path()),
        ) else {
            panic!("an unrunnable program must fault");
        };
        assert!(
            sentence.contains("could not be run") && sentence.contains("bot"),
            "{sentence}"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    #[test]
    fn concurrent_dispatches_do_not_tear_down_each_others_children() {
        // The reason the teardown is pgid-precise (ADR-0082's amendment): `in_parallel`
        // fans its branches under ONE `ctx.run_token`, so a token-scoped kill from one
        // branch would SIGKILL a sibling's child. Both branches run the same slow-ish
        // plugin under the same token; both must still get their own answer.
        let tmp = tempfile::tempdir().expect("tempdir");
        let providers = registry(
            tmp.path(),
            "#!/bin/sh\n\
             read -r hello\n\
             printf '%s\\n' '{\"ok\":true,\"proto\":1}'\n\
             read -r command\n\
             sleep 1\n\
             printf '%s\\n' '{\"ok\":true}'\n",
        );
        let groups = ChildProcessGroups::new();
        let adapter = Arc::new(PluginCommandAdapter::new(&providers, Arc::clone(&groups)));
        let (tx, rx) = mpsc::channel();
        let lanes: Vec<_> = (0..2)
            .map(|i| {
                let adapter = Arc::clone(&adapter);
                let tx = tx.clone();
                let root = tmp.path().to_path_buf();
                thread::spawn(move || {
                    // The same token for both, which is exactly what `in_parallel` does.
                    let ctx = RunContext::new(
                        work_dir(&root),
                        root.join("scratch"),
                        RunToken::new("run-shared"),
                    );
                    let _ = tx.send((
                        i,
                        adapter.run("linear", "is_stale", &SettingsTree::default(), &ctx),
                    ));
                })
            })
            .collect();
        drop(tx);
        let mut outcomes: Vec<(usize, PluginCommandOutcome)> = rx.iter().collect();
        for lane in lanes {
            lane.join().expect("a dispatch lane panicked");
        }
        outcomes.sort_by_key(|(i, _)| *i);
        assert_eq!(
            outcomes,
            vec![(0, PluginCommandOutcome::Ok), (1, PluginCommandOutcome::Ok)],
            "a sibling branch's teardown must not reach this one's child"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }
}
