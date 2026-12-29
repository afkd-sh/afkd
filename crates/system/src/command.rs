//! The real [`CommandRunner`] adapter: run a shell command line in the run's
//! working directory, in its own tracked process group.

use std::ffi::OsString;
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use afkd_engine::command::{
    CommandOutcome, CommandRunner, CommandStatus, ShellEnd, ShellOutcome, ShellRequest,
};
use afkd_engine::context::RunContext;
use afkd_engine::log::{stdio_sink, LogSink, LogStream, MaskedSink};
use afkd_engine::narrate::signal_name;
use afkd_engine::trace::OutSize;

use crate::cgroup::OomKill;
use crate::prefix::{drain_capturing, emit_text, source_prefix, Capture, LinePrefix};
use crate::subprocess::{ChildProcessGroups, SpawnSpec, SpawnStdio};

/// How long a timed-out `sh(...)` call's group has between SIGTERM and SIGKILL.
const SH_KILL_GRACE: Duration = Duration::from_secs(10);

/// Runs shell commands through `/bin/sh`, each in its own process group registered with
/// the shared [`ChildProcessGroups`].
pub struct ShellCommandRunner {
    process_groups: Arc<ChildProcessGroups>,
    /// The `[service-name]` label the streaming drain stamps on every output line.
    prefix: LinePrefix,
    /// Where each prefixed output line goes: the console by default, a capturing sink for an
    /// interactive front-end. Shared across the stdout and stderr drains.
    sink: Arc<dyn LogSink>,
    /// Where the child's verbatim output goes when it should diverge from `sink`; `None`
    /// follows `sink`. The daemon sends the child firehose to `run.log` only.
    output_sink: Option<Arc<dyn LogSink>>,
    /// The grace a timed-out `sh(...)` call's group gets between SIGTERM and SIGKILL:
    /// [`SH_KILL_GRACE`], shortened only by tests.
    kill_grace: Duration,
    /// Whether the child's lines go out bare, with no service or source tag: a script's
    /// commands write to its terminal as they would from a shell.
    untagged: bool,
}

impl std::fmt::Debug for ShellCommandRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellCommandRunner")
            .field("process_groups", &self.process_groups)
            .field("prefix", &self.prefix)
            .field("kill_grace", &self.kill_grace)
            .field("untagged", &self.untagged)
            .finish_non_exhaustive()
    }
}

impl ShellCommandRunner {
    /// A command runner sharing `process_groups`, its output prefixed with `prefix` and
    /// written to the console until [`with_sink`](ShellCommandRunner::with_sink).
    pub fn new(process_groups: Arc<ChildProcessGroups>, prefix: LinePrefix) -> Self {
        Self {
            process_groups,
            prefix,
            sink: stdio_sink(),
            output_sink: None,
            kill_grace: SH_KILL_GRACE,
            untagged: false,
        }
    }

    /// Routes this runner's prefixed output through `sink`, so an interactive front-end keeps
    /// it off its alternate screen.
    #[must_use]
    pub fn with_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.sink = sink;
        self
    }

    /// Diverts the child's verbatim output to `sink`, leaving the runner's own sink to
    /// whatever else the service writes there.
    #[must_use]
    pub fn with_output_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.output_sink = Some(sink);
        self
    }

    /// Writes the child's output lines bare, as a script's terminal shows them.
    #[must_use]
    pub fn with_untagged_output(mut self) -> Self {
        self.untagged = true;
        self
    }

    /// The `[service-name]` label stamped on each output line.
    #[must_use]
    pub fn prefix(&self) -> &LinePrefix {
        &self.prefix
    }

    /// Whether the child's lines go out bare, with no service or source tag.
    #[must_use]
    pub fn untagged(&self) -> bool {
        self.untagged
    }

    /// Where a child's output lines are written: the diverted sink if the daemon set one, else
    /// the runner's own.
    #[must_use]
    pub fn output_sink(&self) -> &Arc<dyn LogSink> {
        self.output_sink.as_ref().unwrap_or(&self.sink)
    }
}

/// How a command ended, carried from the single exit site to the outcome.
enum Exit {
    /// The process exited with this status code.
    Coded(i32),
    /// The process was terminated by this signal number.
    Signalled(i32),
    /// The call's timeout passed, and its group was stopped.
    TimedOut,
    /// The kernel killed it at its scope's memory ceiling. Told by the scope's
    /// `memory.events`, since a confiner turns the inner kill into an exit code.
    OutOfMemory(OomKill),
    /// The host, not the command, failed: the shell could not be launched or reaped. Carries
    /// the OS error's text, so the failure names the real fault rather than an exit code.
    HostFailure { stage: HostStage, err: String },
}

/// Which half of the spawn/reap round-trip the host failed at.
enum HostStage {
    Spawn,
    Reap,
}

impl HostStage {
    /// The phrase naming what the host could not do.
    fn describe(&self) -> &'static str {
        match self {
            Self::Spawn => "could not launch /bin/sh",
            Self::Reap => "could not reap the child",
        }
    }
}

/// The longest host-error text an outcome carries, in chars.
const HOST_ERROR_MAX: usize = 200;

/// An `io::Error`'s message made one bounded line: newlines collapse to spaces and it is cut
/// at `HOST_ERROR_MAX` chars, since a confinement error can be long.
fn host_error_text(err: &io::Error) -> String {
    let flat: String = err
        .to_string()
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    match flat.char_indices().nth(HOST_ERROR_MAX) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

/// Why an awaited `$` line failed, when the exit code and the call's own timeout do not say:
/// the signal that ended it, the memory ceiling that killed it, or the OS error that kept it
/// from starting, so `exit status 127` never stands where nothing exited.
fn failure_text(exit: &Exit) -> Option<String> {
    match exit {
        Exit::Coded(_) | Exit::TimedOut => None,
        Exit::Signalled(sig) => Some(format!("killed by {}", signal_name(*sig))),
        Exit::OutOfMemory(oom) => Some(oom.describe()),
        Exit::HostFailure { stage, err } => Some(format!("{}: {err}", stage.describe())),
    }
}

/// The source tag of a command's output lines: its first word, or `""` for a blank one.
fn first_word(cmd: &str) -> &str {
    cmd.split_whitespace().next().unwrap_or("")
}

/// What one awaited shell spawn produced: how it ended, how long it took, the stdout +
/// stderr line count the drains saw, and the bytes they captured (empty unless asked).
struct Awaited {
    exit: Exit,
    elapsed: Duration,
    lines: u64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// `/bin/sh`'s arguments for `script` over the positional `items`, run in `cwd` when one
/// is given. The items are separate arguments, never joined, so nothing in one is shell
/// syntax. The shell changes into `cwd` itself rather than making it the spawn's working
/// dir, which a confiner would bind read-write: a per-call `cwd` must never widen a
/// sandbox. A dir the shell cannot enter fails the call loudly.
fn shell_args(script: &str, items: &[String], cwd: Option<&Path>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["-c".into()];
    match cwd {
        None => args.push(script.into()),
        Some(_) => args.push(format!("cd -- \"$1\" || exit\nshift\n{script}").into()),
    }
    if cwd.is_some() || !items.is_empty() {
        args.push("/bin/sh".into());
    }
    args.extend(cwd.map(OsString::from));
    args.extend(items.iter().map(OsString::from));
    args
}

impl ShellCommandRunner {
    /// The `/bin/sh` spawn every path shares: the run's working dir, and inside a worktree
    /// body the copy's backing store and carve-outs, as the worker's grant has. The scratch
    /// dir is deliberately not granted; a sandbox that wants it names
    /// `@{run:scratch_dir}`.
    fn shell_spec(args: Vec<OsString>, ctx: &RunContext, stdio: SpawnStdio) -> SpawnSpec {
        SpawnSpec::new("/bin/sh")
            .args(args)
            .current_dir(&ctx.working_dir)
            .granted_dirs(ctx.backing_store.read_write.clone())
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .envs(ctx.extra_env.clone())
            // Built from the `RunContext`, so no `env` binding can move the sandbox boundary.
            .sandbox_context(ctx.run_context_map())
            .stdio(stdio)
    }

    /// Runs `/bin/sh` over `args` in its own tracked group and drains it: the foreground path a
    /// `$` line and `sh(...)` share. Output streams line by line into the sink under the
    /// service label and the command's first word, and nothing else is written: the step is
    /// the trace's to tell. With `capture` the drains also keep the bytes; with a `timeout` a
    /// watchdog stops the group. Whatever the command leaves behind is stopped once it has
    /// ended, its output read for at most [`DRAIN_GRACE`](crate::piped::DRAIN_GRACE) more.
    fn spawn_and_drain(
        &self,
        cmd: &str,
        args: Vec<OsString>,
        ctx: &RunContext,
        capture: bool,
        timeout: Option<Duration>,
    ) -> Awaited {
        let spec = Self::shell_spec(args, ctx, SpawnStdio::PipedStreaming);
        let started = std::time::Instant::now();
        // Every ending is built here.
        let finish = |exit: Exit, lines: u64, stdout: Vec<u8>, stderr: Vec<u8>| Awaited {
            exit,
            elapsed: started.elapsed(),
            lines,
            stdout,
            stderr,
        };
        // The chokepoint composes the run's confinement stack and applies its plan.
        let mut child =
            match self
                .process_groups
                .spawn_piped(ctx.run_token.as_str(), &spec, &ctx.sandbox)
            {
                Ok(child) => child,
                // Carry the OS error, so a host failure is told from a real `exit 127` of a
                // missing inner command.
                Err(e) => {
                    let exit = Exit::HostFailure {
                        stage: HostStage::Spawn,
                        err: host_error_text(&e),
                    };
                    return finish(exit, 0, Vec::new(), Vec::new());
                }
            };
        let pgid = child.pgid();
        // Drain both pipes concurrently: a child that blocks writing to an unread pipe would
        // never let the other reach EOF.
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();
        // Each streamed line names the command that produced it: `[svc] [rm] …`.
        let source = first_word(cmd);
        let tag = |stream| {
            if self.untagged {
                Vec::new()
            } else {
                source_prefix(self.prefix.as_bytes(), source, stream)
            }
        };
        let (out_prefix, err_prefix) = (tag(LogStream::Stdout), tag(LogStream::Stderr));
        // The daemon may have diverted child output away from the main sink. A secret the run
        // holds shows as `***` in what the child writes.
        let child_sink =
            MaskedSink::over(self.output_sink.as_ref().unwrap_or(&self.sink), &ctx.mask);
        let out_sink = Arc::clone(&child_sink);
        let err_sink = child_sink;
        // `ctx.trace_node` is this step's `Cmd` node, so every line is tagged with it.
        let node = ctx.trace_node;
        let capture = if capture {
            Capture::All
        } else {
            Capture::Nothing
        };
        // A read error ends a drain best-effort, keeping what was already read.
        let out_drain = std::thread::spawn(move || match stdout {
            Some(out) => drain_capturing(
                BufReader::new(out),
                Some((out_sink.as_ref(), &out_prefix)),
                LogStream::Stdout,
                node,
                capture,
            ),
            None => (0, Vec::new()),
        });
        let err_drain = std::thread::spawn(move || match stderr {
            Some(err) => drain_capturing(
                BufReader::new(err),
                Some((err_sink.as_ref(), &err_prefix)),
                LogStream::Stderr,
                node,
                capture,
            ),
            None => (0, Vec::new()),
        });

        // The watchdog bounds the command's own process, and stops only this call's group.
        let (done, ended) = mpsc::channel::<()>();
        let timed_out = Arc::new(AtomicBool::new(false));
        let watchdog = timeout.map(|limit| {
            let timed_out = Arc::clone(&timed_out);
            let process_groups = Arc::clone(&self.process_groups);
            let grace = self.kill_grace;
            std::thread::spawn(move || {
                if let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(limit) {
                    timed_out.store(true, Ordering::SeqCst);
                    process_groups.terminate_registered(pgid, grace);
                }
            })
        });

        // A limit that passes during the drain is no timeout: the command has ended. A wait
        // that fails leaves the ending to `end`, whose reap says why.
        let _ = child.wait_exit();
        drop(done);
        // Join the drains first, so every line is flushed before the run is done; a
        // panicked drain contributes nothing.
        let (out_lines, stdout) = out_drain.join().unwrap_or_default();
        let (err_lines, stderr) = err_drain.join().unwrap_or_default();
        if let Some(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        let (status, oom) = self.process_groups.end(child);

        let exit = match (timeout, status, oom) {
            (Some(_), _, _) if timed_out.load(Ordering::SeqCst) => Exit::TimedOut,
            // The ceiling's kill wins over the status, which a confiner may have made an
            // exit code.
            (_, Ok(_), Some(oom)) => Exit::OutOfMemory(oom),
            // The real signal number, so a name is never invented.
            (_, Ok(status), None) => {
                if let Some(code) = status.code() {
                    Exit::Coded(code)
                } else {
                    use std::os::unix::process::ExitStatusExt;
                    Exit::Signalled(status.signal().unwrap_or(0))
                }
            }
            // coverage: the OS could not reap the child, which cannot be forced portably, so
            // its wording is covered against `failure_text` directly.
            (_, Err(e), _) => Exit::HostFailure {
                stage: HostStage::Reap,
                err: host_error_text(&e),
            },
        };
        finish(exit, out_lines + err_lines, stdout, stderr)
    }

    /// Launches a detached background child through the same tracked chokepoint and returns
    /// without waiting, the `sh(…, detached=true)` path; `Err` carries the host's text.
    fn launch(&self, args: Vec<OsString>, ctx: &RunContext) -> Result<(), String> {
        // Inherited stdio: nobody drains a detached child's pipes, so a pipe would deadlock
        // it or kill a well-behaved server with EPIPE.
        let spec = Self::shell_spec(args, ctx, SpawnStdio::Inherit);
        // Registered so `kill_all` can reap it on a forced shutdown, but never waited on,
        // drained or deregistered.
        match self
            .process_groups
            .spawn_in_group(ctx.run_token.as_str(), &spec, &ctx.sandbox)
        {
            Ok((_child, pgid)) => {
                // Attributed to the service, since the run token names only the run, so a
                // graceful quit can stop it last.
                self.process_groups
                    .mark_detached(ctx.service.as_deref(), pgid);
                Ok(())
            }
            Err(e) => Err(host_error_text(&e)),
        }
    }
}

impl CommandRunner for ShellCommandRunner {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        // Run verbatim through a shell, so pipes, `&&` and globs work as written.
        let awaited = self.spawn_and_drain(cmd, shell_args(cmd, &[], None), ctx, false, timeout);
        // On a host failure the code is inert; the `Exit` holds the truth.
        let status = match awaited.exit {
            Exit::Coded(code) => CommandStatus::code(code),
            Exit::Signalled(_) | Exit::OutOfMemory(_) => CommandStatus::signalled(),
            Exit::TimedOut => CommandStatus::timed_out(),
            Exit::HostFailure { .. } => CommandStatus::code(127),
        };
        CommandOutcome {
            status,
            elapsed: awaited.elapsed,
            out: OutSize::Lines(awaited.lines),
            error: failure_text(&awaited.exit),
        }
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        let args = shell_args(req.cmd.script(), req.cmd.items(), req.cwd.as_deref());
        // An `exec` list shell-quoted, so the log and the tree read the same line.
        let label = req.cmd.label();
        if req.detached {
            let started = std::time::Instant::now();
            let end = match self.launch(args, ctx) {
                Ok(()) => ShellEnd::Launched,
                Err(err) => {
                    ShellEnd::HostFailure(format!("{}: {err}", HostStage::Spawn.describe()))
                }
            };
            return ShellOutcome {
                end,
                elapsed: started.elapsed(),
                ..ShellOutcome::ok()
            };
        }
        let awaited = self.spawn_and_drain(&label, args, ctx, req.capture, req.timeout);
        // Only the memory kill is told apart: `end` reads it as the SIGKILL it is.
        let error = match &awaited.exit {
            Exit::OutOfMemory(oom) => Some(oom.describe()),
            _ => None,
        };
        let end = match awaited.exit {
            Exit::Coded(code) => ShellEnd::Exited(code),
            Exit::Signalled(sig) => ShellEnd::Signalled(sig),
            // The kernel's OOM kill is a SIGKILL.
            Exit::OutOfMemory(_) => ShellEnd::Signalled(nix::sys::signal::Signal::SIGKILL as i32),
            Exit::TimedOut => ShellEnd::TimedOut,
            Exit::HostFailure { stage, err } => {
                ShellEnd::HostFailure(format!("{}: {err}", stage.describe()))
            }
        };
        ShellOutcome {
            end,
            elapsed: awaited.elapsed,
            out: OutSize::Lines(awaited.lines),
            stdout: String::from_utf8_lossy(&awaited.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&awaited.stderr).into_owned(),
            error,
        }
    }

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        // Where a `$` line's output goes, tagged `[io]` as a command's by its first word;
        // a script's terminal takes the bytes as they are.
        let sink = self.output_sink.as_ref().unwrap_or(&self.sink);
        let prefix = if self.untagged {
            Vec::new()
        } else {
            source_prefix(self.prefix.as_bytes(), "io", stream)
        };
        emit_text(
            sink.as_ref(),
            &prefix,
            stream,
            ctx.mask.mask(text).as_bytes(),
            ctx.trace_node,
            !self.untagged,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroup::{fake, Ceiling, JailLeaves, MemoryCeilings};
    use afkd_engine::command::{shell_quote_in, ShellCommand};
    use afkd_engine::context::RunToken;
    use afkd_engine::process::ProcessGroups;
    use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::dollar::{self, Piece};
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, Confiner, ResolvedPolicy};
    use nix::sys::signal::{killpg, Signal};
    use nix::sys::wait::waitpid;
    use nix::unistd::Pid;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::PoisonError;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    impl ShellCommandRunner {
        /// This runner with `grace` between a timed-out `sh`'s SIGTERM and SIGKILL, so a
        /// test need not wait out the real ten seconds.
        fn with_kill_grace(mut self, grace: Duration) -> Self {
            self.kill_grace = grace;
            self
        }
    }

    fn ctx_in(dir: &TempDir) -> RunContext {
        RunContext::new(
            dir.path(),
            dir.path().join("scratch"),
            RunToken::new("run-c"),
        )
    }

    #[test]
    fn run_tells_the_real_end_of_each_command_and_writes_only_its_output() {
        // (the command, whether the status succeeds, what the outcome says of why). Each end
        // is told as it really happened: a non-zero exit by its status alone, a signal by its
        // real name and no fabricated code, and the shell's own 127 for a missing inner
        // command as a real exit, never smeared with the host-failure wording a launch
        // failure gets.
        let cases = [
            ("true", true, None),
            ("exit 3", false, None),
            ("kill -TERM $$", false, Some("killed by SIGTERM")),
            ("this-command-does-not-exist-xyz", false, None),
        ];
        for (cmd, succeeds, error) in cases {
            let (lines, outcome) = capture_run_with(cmd, |_| {});
            assert_eq!(outcome.status.succeeded(), succeeds, "{cmd}");
            assert_eq!(outcome.error.as_deref(), error, "{cmd}");
            // The step is the trace's to tell: only what the child wrote reaches the sink,
            // and the shell's own complaint about a missing command is that.
            assert!(
                lines
                    .iter()
                    .all(|(_, l)| l.starts_with("[svc] [") && !l.contains("run_cmd")),
                "{cmd}: {lines:?}"
            );
        }
        assert_eq!(capture_run_with("true", |_| {}).0, []);
        assert_eq!(
            capture_run_with("echo 日本", |_| {}).0,
            [(LogStream::Stdout, "[svc] [echo] 日本\n".to_owned())]
        );
    }

    /// A confiner recording the composed policy it saw **and** returning a
    /// non-empty launch plan whose launcher script `touch`es a marker, then execs
    /// the shell. It proves both that the `run_cmd` path carries `ctx.sandbox` to
    /// the chokepoint (which composes it) and that the launcher was prepended.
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
    fn child_drains_go_to_the_output_sink_and_not_the_main_one() {
        // ADR-0059: `with_output_sink` diverts the child's verbatim stdout/stderr to a
        // separate sink, so the firehose lands in `run.log` only while the main sink keeps
        // what else the service writes. Every line of a multi-line command lands there,
        // tagged by the command's first word, or bare as a script's without `-v`.
        for (untagged, out_tag, err_tag) in [
            (false, "[svc] [echo] ", "[svc] [echo:err] "),
            (true, "", ""),
        ] {
            let dir = TempDir::new().unwrap();
            let main = RecordingSink::shared();
            let output = RecordingSink::shared();
            let mut runner =
                ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
                    .with_sink(Arc::clone(&main) as Arc<dyn LogSink>)
                    .with_output_sink(Arc::clone(&output) as Arc<dyn LogSink>);
            if untagged {
                runner = runner.with_untagged_output();
            }
            assert!(runner
                .run(
                    "echo hello\necho 日本 ✓\necho boom 1>&2",
                    None,
                    &ctx_in(&dir)
                )
                .status
                .succeeded());

            // Each stream on its own: the two drain at the same time.
            let lines_of = |stream| {
                output
                    .stream_texts()
                    .into_iter()
                    .filter(|(s, _)| *s == stream)
                    .map(|(_, line)| line)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                lines_of(LogStream::Stdout),
                [format!("{out_tag}hello\n"), format!("{out_tag}日本 ✓\n")]
            );
            assert_eq!(lines_of(LogStream::Stderr), [format!("{err_tag}boom\n")]);
            assert_eq!(
                main.stream_texts(),
                [],
                "child output must not reach the main sink"
            );
        }
    }

    #[test]
    fn print_writes_where_a_command_s_output_goes() {
        // §14.11: on the child-output sink, never the main one, each line tagged
        // `[io]` and with the step's node as a `$` line's; the multi-line text splits into
        // records, the unterminated last one ended so it never merges into the next.
        let dir = TempDir::new().unwrap();
        let main = RecordingSink::shared();
        let output = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&main) as Arc<dyn LogSink>)
            .with_output_sink(Arc::clone(&output) as Arc<dyn LogSink>);
        let ctx = ctx_in(&dir).with_node(7);
        assert!(runner
            .print(LogStream::Stdout, "日本 ✓ $HOME\n\nlast", &ctx)
            .is_ok());
        assert!(runner.print(LogStream::Stderr, "warned\n", &ctx).is_ok());
        assert!(runner.print(LogStream::Stdout, "", &ctx).is_ok());
        let lines: Vec<_> = output
            .records()
            .into_iter()
            .map(|r| (r.stream, String::from_utf8(r.line).unwrap(), r.node))
            .collect();
        assert_eq!(
            lines,
            [
                (
                    LogStream::Stdout,
                    "[svc] [io] 日本 ✓ $HOME\n".into(),
                    Some(7)
                ),
                (LogStream::Stdout, "[svc] [io] \n".into(), Some(7)),
                (LogStream::Stdout, "[svc] [io] last\n".into(), Some(7)),
                (LogStream::Stderr, "[svc] [io:err] warned\n".into(), Some(7)),
            ]
        );
        assert!(main.records().is_empty(), "{:?}", main.texts());

        // A script's terminal takes the bytes as they are: a prompt stays unended.
        let (runner, captured) = recording_runner();
        let runner = runner.with_untagged_output();
        assert!(runner.print(LogStream::Stdout, "名前: ", &ctx).is_ok());
        assert!(runner.print(LogStream::Stdout, "a\nb\n", &ctx).is_ok());
        assert_eq!(captured.texts(), ["名前: ", "a\n", "b\n"]);
    }

    /// Drives the real `run` through `mutate`d context and returns the captured ring
    /// plus the outcome — the spawn-failure tests' shared driver.
    fn capture_run_with(
        cmd: &str,
        mutate: impl FnOnce(&mut RunContext),
    ) -> (Vec<(LogStream, String)>, CommandOutcome) {
        let dir = TempDir::new().unwrap();
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        let mut ctx = ctx_in(&dir);
        mutate(&mut ctx);
        let outcome = runner.run(cmd, None, &ctx);
        (captured.stream_texts(), outcome)
    }

    /// A step its scope's ceiling killed fails as a killed command does, and its outcome
    /// names the OOM and the ceiling, though the shell's own status, as a confiner reports
    /// it, is a plain exit code. The fake scope's `memory.events` is the kernel's word.
    #[test]
    fn an_oom_killed_step_names_its_ceiling() {
        let dir = TempDir::new().unwrap();
        let (scopes, runs, _steer) = fake::capped(
            dir.path(),
            Ceiling {
                memory: 3 << 30,
                swap: 512 << 20,
            },
        )
        .unwrap();
        let groups = ChildProcessGroups::build(None, Arc::new(MemoryCeilings::Capped(scopes)));
        let work = TempDir::new().unwrap();
        let ctx = ctx_in(&work);
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(Arc::clone(&groups), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        let hog = format!(
            "for d in '{}'/*/; do printf 'oom_kill 1\\noom_group_kill 1\\n' > \"$d/memory.events\"; \
             done; echo \"大きな入力 ✗\"; exit 137",
            runs.display()
        );
        let outcome = runner.run(&hog, None, &ctx);
        assert!(!outcome.status.succeeded());
        assert_eq!(outcome.status, CommandStatus::signalled());
        assert_eq!(
            outcome.error.as_deref(),
            Some("out of memory: killed at its 3G memory ceiling")
        );
        let lines = captured.stream_texts();
        assert_eq!(
            lines,
            [(LogStream::Stdout, "[svc] [for] 大きな入力 ✗\n".to_owned())],
            "only the child's own line is written"
        );

        // `sh(...)` reads it as the kernel's SIGKILL, and a calm step beside it is untouched.
        let shell = runner.run_shell(&sh(&hog), &ctx);
        assert_eq!(shell.end, ShellEnd::Signalled(Signal::SIGKILL as i32));
        assert_eq!(
            shell.error.as_deref(),
            Some("out of memory: killed at its 3G memory ceiling"),
            "the ceiling is carried beside the SIGKILL"
        );
        assert!(runner.run("echo 穏やか", None, &ctx).status.succeeded());
        assert_eq!(
            std::fs::read_dir(&runs).unwrap().count(),
            0,
            "every scope is gone"
        );
        assert_eq!(groups.tracked_groups(), 0);
    }

    /// The shell could not be launched at all — driven end-to-end through the real
    /// `run` two ways, since the OS can refuse a spawn for unrelated reasons: a
    /// working dir that does not exist (`ENOENT` from `execve`) and
    /// a non-empty sandbox stack with no confiner installed (the chokepoint failing
    /// closed). Each outcome's error must name the launch stage AND its own OS error, and
    /// must never fabricate an exit code.
    #[test]
    fn spawn_failure_tells_the_host_error_not_exit_127() {
        // Run a real-looking command, so the assertion reads like a daemon's log line.
        let cmd = "docker start lunchbox-mongodb";
        for (label, fragment, mutate) in [
            (
                "missing working dir",
                "No such file or directory (os error 2)",
                &(|ctx: &mut RunContext| ctx.working_dir = ctx.working_dir.join("gone"))
                    as &dyn Fn(&mut RunContext),
            ),
            (
                "fail-closed sandbox",
                "refusing to spawn unconfined",
                &|ctx: &mut RunContext| ctx.sandbox = sandboxed_stack(),
            ),
        ] {
            let (lines, outcome) = capture_run_with(cmd, mutate);
            assert!(
                !outcome.status.succeeded(),
                "{label}: a host failure is still a failure",
            );
            assert_eq!(lines, [], "{label}: nothing but child output is written");
            let error = outcome.error.as_deref().unwrap_or_default();
            assert!(
                error.starts_with("could not launch /bin/sh: ") && error.contains(fragment),
                "{label}: the error names the stage and the OS error: {error}",
            );
            assert!(
                !error.contains("exit "),
                "{label}: a host failure never reports an exit code: {error}",
            );
        }
    }

    #[test]
    fn host_error_text_flattens_and_bounds_the_message() {
        // The budget is one bounded line per failure, but an `io::Error` from a confiner
        // carries arbitrary text: multi-line, unicode, or very long.
        let multi = io::Error::other("seccomp: rule 3 rejected\nnote: `öppna` blocked\r\ndone");
        assert_eq!(
            host_error_text(&multi),
            "seccomp: rule 3 rejected note: `öppna` blocked  done",
        );

        // Wide chars are counted as chars, and the cut lands on a char boundary.
        let long = io::Error::other("äpple ".repeat(300));
        let bounded = host_error_text(&long);
        assert_eq!(bounded.chars().count(), HOST_ERROR_MAX + 1);
        assert!(bounded.ends_with('…'));

        // A real OS error is well under the bound and passes through verbatim.
        let plain = io::Error::from_raw_os_error(2);
        assert_eq!(
            host_error_text(&plain),
            "No such file or directory (os error 2)"
        );
    }

    /// ADR-0015 §5/§6 and ADR-0011 §4.3/§7: a confined `run_cmd` folds its context into
    /// the spawn's dirs — the working dir, bound only as the policy grants it, and a
    /// worktree's backing store read-write with its carve-outs read-only — and the
    /// chokepoint composes them and applies the launch plan's launcher prefix to `/bin/sh`.
    /// The per-run scratch dir is no structural grant: a sandbox reaches it only by naming
    /// it, so it is absent here even though it lives outside the working dir.
    #[test]
    fn a_confined_run_cmd_composes_its_context_into_the_policy() {
        use afkd_engine::worktree::BackingStore;
        use afkd_sandbox::FsMode::{ReadOnly, ReadWrite};
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("confined");
        let launcher = dir.path().join("fake-confiner");
        // fsync + drop the write handle before `chmod` to shrink the `ETXTBSY` window:
        // a concurrent fork can momentarily hold a write fd to a fresh script. The spawn
        // chokepoint absorbs the rest (`subprocess::SPAWN_ETXTBSY_RETRIES`).
        let mut file = std::fs::File::create(&launcher).unwrap();
        write!(
            file,
            "#!/bin/sh\ntouch '{}'\nexec \"$@\"\n",
            marker.display()
        )
        .unwrap();
        file.sync_all().unwrap();
        drop(file);
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let process_groups = ChildProcessGroups::with_confiner(Box::new(MarkingRecorder {
            seen: Arc::clone(&seen),
            launcher,
        }));
        let runner = ShellCommandRunner::new(process_groups, LinePrefix::plain("test"));

        let mut ctx = RunContext::new(
            dir.path(),
            "/central/runs/svc/run-1",
            RunToken::new("run-c"),
        );
        ctx.sandbox = sandboxed_stack();
        ctx.backing_store = BackingStore::new(
            vec![PathBuf::from("/repo/.git")],
            vec![
                PathBuf::from("/repo/.git/hooks"),
                PathBuf::from("/repo/.git/config"),
            ],
        );
        assert!(runner.run("exit 0", None, &ctx).status.succeeded());

        assert!(marker.exists(), "the launcher ran ahead of /bin/sh");
        let recorded = seen.lock().unwrap_or_else(PoisonError::into_inner);
        let policy = recorded.last().expect("the port saw the composed policy");
        assert!(policy.network.reaches_nothing(), "{policy:?}");
        assert_eq!(
            policy.fs,
            vec![
                (PathBuf::from("/repo/.git"), ReadWrite),
                (PathBuf::from("/repo/.git/config"), ReadOnly),
                (PathBuf::from("/repo/.git/hooks"), ReadOnly),
            ]
        );
        // No grant reaches the working dir, so it is the backend's to show empty.
        assert_eq!(
            policy.hidden_working_dir.as_deref(),
            Some(dir.path()),
            "{policy:?}"
        );
    }

    // ---- detached run_cmd (ADR-0040) ---------------------------------------

    /// Whether `pgid`'s process group is gone (the signal-0 probe: `ESRCH` ⇒ no
    /// process remains in the group). The local counterpart of `subprocess.rs`'s
    /// private `group_present`, so these adapter tests can observe a detached
    /// child's group without reaching into the chokepoint's internals.
    fn group_gone(pgid: i32) -> bool {
        matches!(
            killpg(Pid::from_raw(pgid), None::<Signal>),
            Err(nix::errno::Errno::ESRCH)
        )
    }

    /// Polls `pidfile` until the detached child has written its `$$` (the group
    /// leader's pid = the pgid, since afkd `setpgid`s every child into its own
    /// group), then returns that pgid. Bounded so a never-appearing file fails the
    /// test rather than hanging it.
    fn wait_for_pgid(pidfile: &Path) -> i32 {
        for _ in 0..300 {
            if let Ok(text) = std::fs::read_to_string(pidfile) {
                if let Ok(pid) = text.trim().parse::<i32>() {
                    return pid;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "detached child never wrote its pidfile: {}",
            pidfile.display()
        );
    }

    /// A detached `sh` of `cmd`, its other settings `sh`'s defaults.
    fn detached(cmd: &str) -> ShellRequest {
        ShellRequest {
            detached: true,
            ..sh(cmd)
        }
    }

    /// A detached `sh` writes nothing, whether it launches, which is the trace's to tell, or
    /// its spawn fails closed (a confinement-requiring context on a runner with no backend
    /// installed), which ends it as a host failure.
    #[test]
    fn a_detached_sh_writes_nothing_whether_it_launches_or_fails_to_spawn() {
        for (sandbox, launches) in [(SandboxStack(Vec::new()), true), (sandboxed_stack(), false)] {
            let dir = TempDir::new().unwrap();
            let (runner, captured) = recording_runner();
            let mut ctx = ctx_in(&dir);
            ctx.sandbox = sandbox;
            let end = runner.run_shell(&detached("true"), &ctx).end;
            let as_expected = match &end {
                ShellEnd::Launched => launches,
                ShellEnd::HostFailure(e) => {
                    !launches && e.starts_with("could not launch /bin/sh: ")
                }
                _ => false,
            };
            assert!(as_expected, "launches: {launches}, ended: {end:?}");
            assert_eq!(captured.stream_texts(), []);
        }
    }

    /// A detached `sh` of a long-lived child **returns promptly** (well
    /// under the child's 30 s lifetime) and leaves the child running — proof the call
    /// did not wait. A program's teardown then works end to end: the child wrote its
    /// pgid to a **relative** pidfile, and an awaited `kill -- -<pgid>` reaps the group.
    #[test]
    fn a_detached_sh_returns_at_once_and_its_pidfile_tears_it_down() {
        let dir = TempDir::new().unwrap();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"));

        let started = Instant::now();
        let outcome = runner.run_shell(&detached("echo $$ > pid; exec sleep 30"), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Launched);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "a detached sh blocked on the 30s child: {elapsed:?}",
        );
        let pgid = wait_for_pgid(&dir.path().join("pid"));
        assert!(
            !group_gone(pgid),
            "the detached child must still be running"
        );

        // The exact `cleanup{}` pattern the docs show, on the awaited path.
        assert!(runner
            .run("kill -- -$(cat pid)", None, &ctx_in(&dir))
            .status
            .succeeded());
        let _ = waitpid(Pid::from_raw(pgid), None);
        assert!(group_gone(pgid), "the pidfile teardown reaped the group");
    }

    /// ADR-0026: a detached child is registered under the run
    /// token, so the forced `kill_all` backstop SIGKILLs its group, and is attributed to
    /// the service whose body made it, so a graceful quit can stop that service last. A
    /// run with no service to name marks nothing. No waiter runs for a detached child,
    /// so the test reaps the `SIGKILL`ed leaders itself.
    #[test]
    fn kill_all_backstops_detached_groups_marked_under_their_service() {
        let dir = TempDir::new().unwrap();
        let process_groups = ChildProcessGroups::new();
        let runner = ShellCommandRunner::new(Arc::clone(&process_groups), LinePrefix::plain("svc"));

        let outcome = runner.run_shell(&detached("echo $$ > pid; exec sleep 30"), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Launched);
        let anonymous = wait_for_pgid(&dir.path().join("pid"));
        assert!(!process_groups.keeps_detached_alive("bot"));

        let ctx = ctx_in(&dir).with_service("bot");
        let outcome = runner.run_shell(&detached("echo $$ > pid2; exec sleep 30"), &ctx);
        assert_eq!(outcome.end, ShellEnd::Launched);
        let marked = wait_for_pgid(&dir.path().join("pid2"));
        assert!(process_groups.keeps_detached_alive("bot"));
        assert!(!process_groups.keeps_detached_alive("other"));

        process_groups.kill_all();
        for pgid in [anonymous, marked] {
            let _ = waitpid(Pid::from_raw(pgid), None);
            assert!(group_gone(pgid), "kill_all left group {pgid} alive");
        }
        assert!(!process_groups.keeps_detached_alive("bot"));
    }

    // ---- `run_shell`: the `sh(...)` call (reference §14.2) ----

    fn sh(cmd: &str) -> ShellRequest {
        ShellRequest {
            cmd: cmd.into(),
            cwd: None,
            timeout: None,
            capture: true,
            detached: false,
        }
    }

    /// A runner whose child output lands in the returned sink.
    fn recording_runner() -> (ShellCommandRunner, Arc<RecordingSink>) {
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        (runner, captured)
    }

    #[test]
    fn sh_captures_stdout_and_stderr_apart() {
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
        let outcome = runner.run_shell(
            &sh("printf 'a\\n日本 ✓\\n\\377raw'; printf 'err\\n' >&2; exit 3"),
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Exited(3));
        assert_eq!(outcome.stdout, "a\n日本 ✓\n\u{FFFD}raw");
        assert_eq!(outcome.stderr, "err\n");
        assert_eq!(outcome.out, OutSize::Lines(4));
        // Captured and streamed: the run log still has every line, and nothing else.
        let lines = captured.stream_texts();
        for (stream, text) in [
            (LogStream::Stdout, "[printf] 日本 ✓"),
            (LogStream::Stderr, "[printf:err] err"),
        ] {
            assert!(
                lines.iter().any(|(s, l)| *s == stream && l.contains(text)),
                "{text} streamed: {lines:?}"
            );
        }
        assert!(
            lines.iter().all(|(_, l)| !l.contains("sh: printf")),
            "{lines:?}"
        );
    }

    #[test]
    fn sh_capture_false_streams_only() {
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
        let outcome = runner.run_shell(
            &ShellRequest {
                capture: false,
                ..sh("echo out; echo err >&2")
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!((outcome.stdout.as_str(), outcome.stderr.as_str()), ("", ""));
        assert_eq!(outcome.out, OutSize::Lines(2));
        let lines = captured.stream_texts();
        assert!(
            lines
                .iter()
                .any(|(s, l)| *s == LogStream::Stdout && l.contains("out")),
            "{lines:?}"
        );
    }

    #[test]
    fn sh_passes_each_form_to_the_shell_as_written() {
        // (request, extra env, the end — `None` for any non-zero exit, whose code the
        // host's `/bin/sh` picks — the stdout, what the stderr names). An `exec` list's
        // first item is looked up by the same `/bin/sh`, its builtins included, and each
        // later item is one argument, whatever it holds.
        type Case<'a> = (
            ShellRequest,
            &'a [(&'a str, &'a str)],
            Option<ShellEnd>,
            String,
            &'a [&'a str],
        );
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub dir ✓");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(dir.path().join("plain.txt"), "echo hi\n").unwrap();
        let in_dir = |cwd: &Path, request: ShellRequest| ShellRequest {
            cwd: Some(cwd.to_path_buf()),
            ..request
        };
        let adversarial = [
            "printf",
            "[%s]\n",
            "a b",
            "$HOME",
            ";ls",
            "FOO=bar",
            "*",
            "日本 ✓",
            "line\ntwo",
            "",
        ];
        let cases: Vec<Case<'_>> = vec![
            (
                in_dir(&sub, sh("pwd; echo $#")),
                &[],
                Some(ShellEnd::Exited(0)),
                format!("{}\n0\n", sub.display()),
                &[],
            ),
            // A dir the shell cannot enter fails the call before the command runs. The
            // stderr names it, though bash outside a UTF-8 locale escapes its `✗`.
            (
                in_dir(&dir.path().join("gone ✗"), sh("echo ran")),
                &[],
                None,
                String::new(),
                &["gone "],
            ),
            (
                argv(&adversarial),
                &[],
                Some(ShellEnd::Exited(0)),
                "[a b]\n[$HOME]\n[;ls]\n[FOO=bar]\n[*]\n[日本 ✓]\n[line\ntwo]\n[]\n".into(),
                &[],
            ),
            (
                argv(&["echo", "built in"]),
                &[],
                Some(ShellEnd::Exited(0)),
                "built in\n".into(),
                &[],
            ),
            (
                argv(&["exit", "4"]),
                &[],
                Some(ShellEnd::Exited(4)),
                String::new(),
                &[],
            ),
            (
                argv(&["afkd-no-such-program", "x"]),
                &[],
                Some(ShellEnd::Exited(127)),
                String::new(),
                &["not found", "afkd-no-such-program"],
            ),
            (
                argv(&["./plain.txt"]),
                &[],
                Some(ShellEnd::Exited(126)),
                String::new(),
                &[],
            ),
            (
                in_dir(
                    &sub,
                    argv(&["sh", "-c", "pwd; printf '%s|' \"$@\"", "inner", "$1", "x y"]),
                ),
                &[],
                Some(ShellEnd::Exited(0)),
                format!("{}\n$1|x y|", sub.display()),
                &[],
            ),
            (
                argv(&["printenv", "AFKD_ARGV_TEST"]),
                &[("AFKD_ARGV_TEST", "v ü; $x")],
                Some(ShellEnd::Exited(0)),
                "v ü; $x\n".into(),
                &[],
            ),
        ];
        let (runner, _) = recording_runner();
        for (request, env, end, stdout, stderr) in cases {
            let mut ctx = ctx_in(&dir);
            ctx.extra_env
                .extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            let outcome = runner.run_shell(&request, &ctx);
            match end {
                Some(end) => assert_eq!(outcome.end, end, "{request:?}"),
                None => assert!(
                    matches!(outcome.end, ShellEnd::Exited(code) if code != 0),
                    "{outcome:?}"
                ),
            }
            assert_eq!(outcome.stdout, stdout, "{request:?}");
            for needle in stderr {
                assert!(outcome.stderr.contains(needle), "{outcome:?}");
            }
        }
    }

    /// The daemon's own shape: the run's lines ride a `RunFileTee` and child output its
    /// `file_sink`, both into one `run.log`. A child whose output ends without `\n`, in
    /// the value form (`sh(…)`) and the `$`-line form (`run`), still leaves its last line
    /// on a line of its own, so whatever the run writes after it cannot join it. The
    /// capture keeps the child's bytes exactly, and the line count is unchanged.
    #[test]
    fn an_unterminated_last_line_ends_its_run_log_record() {
        use afkd_engine::log::RunFileTee;
        use afkd_engine::logclock::EpochLogClock;

        let dir = TempDir::new().unwrap();
        let log = dir.path().join("run.log");
        let tee = Arc::new(RunFileTee::new(
            Arc::new(EpochLogClock),
            RecordingSink::shared(),
        ));
        tee.install(Box::new(std::fs::File::create(&log).unwrap()));
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&tee) as Arc<dyn LogSink>)
            .with_output_sink(tee.file_sink());

        let json = r#"{"items":[{"id":"a"},{"id":"日本 ✓"}]}"#;
        let outcome = runner.run_shell(&sh(&format!("printf '%s' '{json}'")), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, json, "no newline is added to the capture");
        assert_eq!(outcome.stderr, "");
        assert_eq!(outcome.out, OutSize::Lines(1));
        assert!(runner
            .run("printf '%s' tail", None, &ctx_in(&dir))
            .status
            .succeeded());
        tee.clear();

        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.ends_with('\n'), "{text}");
        let lines: Vec<&str> = text.lines().collect();
        for line in &lines {
            let body = line
                .strip_prefix("700101 00:00:00.000 ")
                .unwrap_or_else(|| panic!("every line opens with one stamp: {text}"));
            assert!(!body.contains("700101 "), "one record per line: {text}");
        }
        // Each child's last line is a record of its own, and the runner adds none.
        assert_eq!(lines.len(), 2, "{text}");
        assert!(
            lines[0].ends_with(&format!("[svc] [printf] {json}")),
            "{text}"
        );
        assert!(lines[1].ends_with("[svc] [printf] tail"), "{text}");
    }

    /// The pid a command wrote to `file` in `dir`, which leads its own group.
    fn group_of(dir: &TempDir, file: &str) -> Pid {
        let pid = std::fs::read_to_string(dir.path().join(file)).unwrap();
        Pid::from_raw(pid.trim().parse().unwrap())
    }

    /// Whether `pgid`'s group empties within two seconds. A killed leader is reaped by
    /// the runner, but a shell that forked its last command (dash does; bash execs it)
    /// leaves a second member, a zombie until pid 1 reaps it a few milliseconds on, so a
    /// single probe at the leader's reap races it. A member that outlives the kill keeps
    /// the group, and this returns false.
    fn group_empties(pgid: Pid) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if group_gone(pgid.as_raw()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn sh_timeout_terms_then_kills_the_group() {
        let dir = TempDir::new().unwrap();
        // A group that ignores SIGTERM is killed once the grace has passed.
        let grace = Duration::from_millis(300);
        let limit = Duration::from_millis(100);
        let (runner, _) = recording_runner();
        let runner = runner.with_kill_grace(grace);
        let started = Instant::now();
        let outcome = runner.run_shell(
            &ShellRequest {
                timeout: Some(limit),
                ..sh("trap '' TERM; echo $$ > stubborn; sleep 30")
            },
            &ctx_in(&dir),
        );
        let took = started.elapsed();
        assert_eq!(outcome.end, ShellEnd::TimedOut);
        assert!(
            took >= limit + grace,
            "SIGKILL waited out the grace: {took:?}"
        );
        assert!(took < Duration::from_secs(10), "{took:?}");
        assert!(
            group_empties(group_of(&dir, "stubborn")),
            "the whole group is gone"
        );

        // A group that honours SIGTERM ends on it, long before the ten-second grace.
        let (runner, _) = recording_runner();
        let started = Instant::now();
        let outcome = runner.run_shell(
            &ShellRequest {
                timeout: Some(limit),
                ..sh("echo $$ > polite; sleep 30")
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            group_empties(group_of(&dir, "polite")),
            "the whole group is gone"
        );
    }

    // ---- what a command leaves behind ----

    /// A runner whose children get fake scopes under `runs`, its own or, for a `jailed`
    /// command, ones its jail's chokepoint asks the daemon for.
    struct Scoped {
        runner: ShellCommandRunner,
        groups: Arc<ChildProcessGroups>,
        runs: TempDir,
    }

    fn scoped(jailed: bool) -> Scoped {
        let runs = TempDir::new().unwrap();
        let default = Ceiling {
            memory: 1 << 30,
            swap: 0,
        };
        let (scopes, ..) = fake::capped(runs.path(), default).unwrap();
        let daemon = Arc::new(MemoryCeilings::Capped(scopes));
        let ceilings = if jailed {
            let leaves = JailLeaves::new(daemon, (None, None));
            Arc::new(MemoryCeilings::Remote(Arc::new(leaves)))
        } else {
            daemon
        };
        let groups = ChildProcessGroups::build(None, ceilings);
        let runner = ShellCommandRunner::new(Arc::clone(&groups), LinePrefix::plain("svc"))
            .with_sink(RecordingSink::shared() as Arc<dyn LogSink>)
            .with_kill_grace(Duration::from_millis(300));
        Scoped {
            runner,
            groups,
            runs,
        }
    }

    impl Scoped {
        /// Asserts nothing of the command is left: no scope, no tracked group, and neither the
        /// process that left its group nor, where it wrote one, the command's own group.
        fn assert_nothing_left(&self, work: &TempDir, label: &str) {
            assert_eq!(
                std::fs::read_dir(self.runs.path()).unwrap().count(),
                0,
                "{label}"
            );
            assert_eq!(self.groups.tracked_groups(), 0, "{label}");
            assert!(group_empties(group_of(work, "escaped")), "{label}");
            if work.path().join("own").exists() {
                assert!(group_empties(group_of(work, "own")), "{label}");
            }
        }
    }

    /// Shell that leaves a process in a session of its own, holding both outputs open, its pid
    /// in `escaped`, and, given the fake scopes' directory, listed in its scope as the kernel
    /// would list it.
    fn leaving(runs: Option<&Path>) -> String {
        let join = runs.map_or_else(String::new, |runs| {
            format!(
                "for p in \"{}\"/*/cgroup.procs; do printf \"\\n%s\\n\" $$ >> \"$p\"; done; ",
                runs.display()
            )
        });
        format!(
            "setsid sh -c '{join}echo $$ > escaped; exec sleep 30' &\n\
             while [ ! -s escaped ]; do sleep 0.01; done\n"
        )
    }

    /// Whether the process `pid` is gone within two seconds, its zombie reaped.
    fn process_empties(pid: Pid) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while nix::sys::signal::kill(pid, None).is_ok() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// A command that ends and leaves a process in a session of its own returns shortly after,
    /// in a jail and outside one, and the process is gone. A limit that passes while the
    /// output drains is no timeout.
    #[test]
    fn a_command_returns_soon_after_it_ends_and_nothing_it_left_lives_on() {
        for jailed in [false, true] {
            let scoped = scoped(jailed);
            let work = TempDir::new().unwrap();
            let cmd = format!("{}echo done", leaving(Some(scoped.runs.path())));
            let started = Instant::now();
            let outcome = scoped.runner.run_shell(
                &ShellRequest {
                    timeout: Some(Duration::from_secs(1)),
                    ..sh(&cmd)
                },
                &ctx_in(&work),
            );
            let took = started.elapsed();
            assert_eq!(outcome.end, ShellEnd::Exited(0), "jailed: {jailed}");
            assert_eq!(outcome.stdout, "done\n", "jailed: {jailed}");
            assert!(took < Duration::from_secs(15), "{took:?}");
            scoped.assert_nothing_left(&work, &format!("jailed: {jailed}"));
        }
    }

    #[test]
    fn a_command_past_its_limit_returns_and_nothing_it_started_is_left() {
        for jailed in [false, true] {
            let scoped = scoped(jailed);
            let work = TempDir::new().unwrap();
            let cmd = format!(
                "echo $$ > own\n{}sleep 30",
                leaving(Some(scoped.runs.path()))
            );
            let limit = Duration::from_millis(500);
            let started = Instant::now();
            let outcome = scoped.runner.run_shell(
                &ShellRequest {
                    timeout: Some(limit),
                    ..sh(&cmd)
                },
                &ctx_in(&work),
            );
            let took = started.elapsed();
            assert_eq!(outcome.end, ShellEnd::TimedOut, "jailed: {jailed}");
            assert!(took >= limit, "{took:?}");
            assert!(took < Duration::from_secs(15), "{took:?}");
            scoped.assert_nothing_left(&work, &format!("jailed: {jailed}"));
        }
    }

    /// A cancelled `parallel` branch's command ([`ProcessGroups::terminate_group`]).
    #[test]
    fn a_cancelled_branchs_command_returns_and_nothing_it_started_is_left() {
        for jailed in [false, true] {
            let scoped = scoped(jailed);
            let work = TempDir::new().unwrap();
            let cmd = format!(
                "echo $$ > own\n{}: > up; sleep 30",
                leaving(Some(scoped.runs.path()))
            );
            let ctx = RunContext::new(
                work.path(),
                work.path().join("scratch"),
                RunToken::new("run-c+1"),
            );
            let started = Instant::now();
            let end = std::thread::scope(|threads| {
                let call = threads.spawn(|| scoped.runner.run_shell(&sh(&cmd), &ctx).end);
                while !work.path().join("up").exists() {
                    assert!(started.elapsed() < Duration::from_secs(10), "never up");
                    std::thread::sleep(Duration::from_millis(10));
                }
                scoped
                    .groups
                    .terminate_group("run-c", Duration::from_secs(5));
                call.join().unwrap()
            });
            assert_eq!(
                end,
                ShellEnd::Signalled(Signal::SIGTERM as i32),
                "jailed: {jailed}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{:?}",
                started.elapsed()
            );
            scoped.assert_nothing_left(&work, &format!("jailed: {jailed}"));
        }
    }

    /// Without scopes the group is stopped and the call returns on time, while a process that
    /// left the group lives on.
    #[test]
    fn without_scopes_the_group_is_stopped_and_the_call_still_returns() {
        let work = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let cmd = format!("sleep 30 & echo $! > same\n{}echo done", leaving(None));
        let started = Instant::now();
        let outcome = runner.run_shell(&sh(&cmd), &ctx_in(&work));
        let took = started.elapsed();
        let escaped = group_of(&work, "escaped");
        let survived = !group_gone(escaped.as_raw());
        let _ = killpg(escaped, Signal::SIGKILL);
        assert!(survived, "it left the group, which is all that is stopped");
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, "done\n");
        assert!(took < Duration::from_secs(15), "{took:?}");
        assert!(process_empties(group_of(&work, "same")));
    }

    #[test]
    fn all_the_output_of_a_command_is_kept_though_a_process_holds_it_open() {
        let scoped = scoped(false);
        let work = TempDir::new().unwrap();
        let cmd = format!(
            "{}i=0; while [ $i -lt 5000 ]; do echo \"línea $i ✓\"; echo \"erreur $i\" >&2; \
             i=$((i+1)); done; printf 'último ✓'; printf 'fin ✗' >&2",
            leaving(Some(scoped.runs.path()))
        );
        let outcome = scoped.runner.run_shell(&sh(&cmd), &ctx_in(&work));
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        let lines = |line: &dyn Fn(u32) -> String| (0..5000).map(line).collect::<String>();
        assert_eq!(
            outcome.stdout,
            lines(&|i| format!("línea {i} ✓\n")) + "último ✓"
        );
        assert_eq!(
            outcome.stderr,
            lines(&|i| format!("erreur {i}\n")) + "fin ✗"
        );
        assert_eq!(outcome.out, OutSize::Lines(10_002));
    }

    #[test]
    fn a_detached_process_lives_on_past_the_commands_that_follow() {
        let scoped = scoped(false);
        let work = TempDir::new().unwrap();
        let outcome = scoped
            .runner
            .run_shell(&detached("echo $$ > server; exec sleep 30"), &ctx_in(&work));
        assert_eq!(outcome.end, ShellEnd::Launched);
        let server = Pid::from_raw(wait_for_pgid(&work.path().join("server")));
        let after = scoped.runner.run("exit 0", None, &ctx_in(&work));
        let alive = !group_gone(server.as_raw());
        let _ = killpg(server, Signal::SIGKILL);
        let _ = waitpid(server, None);
        assert!(after.status.succeeded());
        assert!(alive, "the detached process lives on");
    }

    /// A process of the command's group that takes longer than
    /// [`DRAIN_GRACE`](crate::piped::DRAIN_GRACE) to clean up on SIGTERM still has the whole
    /// of the kill grace.
    #[test]
    fn a_grandchild_cleaning_up_on_sigterm_gets_its_grace() {
        let work = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let cmd = "sh -c 'trap \"sleep 3; echo clean > cleaned; exit\" TERM; : > ready; \
                   sleep 30 & wait' &\n\
                   while [ ! -f ready ]; do sleep 0.01; done; sleep 30";
        let outcome = runner.run_shell(
            &ShellRequest {
                timeout: Some(Duration::from_millis(500)),
                ..sh(cmd)
            },
            &ctx_in(&work),
        );
        assert_eq!(outcome.end, ShellEnd::TimedOut);
        assert_eq!(
            std::fs::read_to_string(work.path().join("cleaned")).unwrap(),
            "clean\n"
        );
    }

    /// An `exec` list: `items` as one argument each.
    fn argv(items: &[&str]) -> ShellRequest {
        ShellRequest {
            cmd: ShellCommand::Argv(items.iter().map(ToString::to_string).collect()),
            ..sh("")
        }
    }

    /// The quoted command line of the first list in
    /// `a_list_forms_label_runs_as_the_same_command`.
    const FIRST_LABEL: &str = "printf '[%s]\n' 'a b' '$HOME' ';ls' 'it'\\''s' '日本 ✓' ''";

    #[test]
    fn a_list_forms_label_runs_as_the_same_command() {
        // The run tree and the run log show a list as its quoted command line: given back
        // to `sh` as a string, that line does exactly what the list did.
        let dir = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        for items in [
            &[
                "printf",
                "[%s]\n",
                "a b",
                "$HOME",
                ";ls",
                "it's",
                "日本 ✓",
                "",
            ][..],
            &[
                "printf",
                "%s|",
                "FOO=bar",
                "*",
                "line\ntwo",
                "`id`",
                "\\ tail",
                "--x=1",
            ],
            &["env", "-u", "AFKD_UNSET", "printf", "%s", "a=b c"],
        ] {
            let list = argv(items);
            let line = sh(&list.cmd.label());
            let (by_list, by_line) = (
                runner.run_shell(&list, &ctx_in(&dir)),
                runner.run_shell(&line, &ctx_in(&dir)),
            );
            assert_eq!(by_list.end, ShellEnd::Exited(0), "{items:?}");
            assert_eq!(by_line.end, by_list.end, "{items:?}");
            assert_eq!(by_line.stdout, by_list.stdout, "{items:?}");
        }
        // The first list's label is that quoted line.
        let first = argv(&[
            "printf",
            "[%s]\n",
            "a b",
            "$HOME",
            ";ls",
            "it's",
            "日本 ✓",
            "",
        ]);
        assert_eq!(first.cmd.label(), FIRST_LABEL);
    }

    #[test]
    fn run_with_a_timeout_stops_the_group_and_reports_timed_out() {
        // A `$` statement's bound: the same watchdog `sh` has, its status saying so.
        let dir = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let runner = runner.with_kill_grace(Duration::from_millis(300));
        let started = Instant::now();
        let outcome = runner.run(
            "echo $$ > slow; sleep 30",
            Some(Duration::from_millis(200)),
            &ctx_in(&dir),
        );
        assert!(outcome.status.was_timed_out(), "{outcome:?}");
        assert!(!outcome.status.succeeded());
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            group_empties(group_of(&dir, "slow")),
            "the whole group is gone"
        );
        assert_eq!(
            outcome.error, None,
            "the call's own bound is the status's to say"
        );
        // Within its bound, a run ends as it would with none.
        let outcome = runner.run("exit 3", Some(Duration::from_secs(30)), &ctx_in(&dir));
        assert!(!outcome.status.was_timed_out());
        assert!(!outcome.status.succeeded());
    }

    /// What `/bin/sh` prints for `line`, spawned with the arguments a `$` line's run gets, in
    /// `dir` and with no `u` in its environment.
    fn sh_prints(line: &str, dir: &Path) -> String {
        let out = std::process::Command::new("/bin/sh")
            .args(shell_args(line, &[], None))
            .current_dir(dir)
            .env_remove("u")
            .output()
            .unwrap();
        assert!(out.status.success(), "{line}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// Texts a value of a `$` line may hold: each of the shell's quotes, escapes and
    /// expansions, a line break, wide text and nothing at all.
    const HOSTILE: [&str; 8] = [
        "it's $(touch pwned) `touch pwned` \"q\" \\ $HOME; touch pwned * ?",
        "a b; touch pwned 'c' 日本 ✓",
        "\\'",
        "end\\",
        "x\ntouch pwned",
        "'\"'\"",
        "-n",
        "",
    ];

    /// Each `$` line reads its `#{x}` places with the scanner the parser runs, writes each
    /// value for its place, and runs through the real `/bin/sh`: whatever the value holds, it
    /// reaches the program as text where `{v}` stands in the output, and none of it runs.
    #[test]
    fn a_value_reaches_the_shell_as_data_wherever_a_dollar_line_places_it() {
        // (the command after `$ `, with `#{x}` where the value goes; what it prints)
        let lines = [
            (
                r#"printf '[%s]\n' "tests failed: #{x}""#,
                "[tests failed: {v}]\n",
            ),
            (r"printf '[%s]\n' '日本 #{x}'", "[日本 {v}]\n"),
            (r#"printf '[%s]\n' "it's #{x}""#, "[it's {v}]\n"),
            (r##"printf '[%s]\n' 'say "#{x}"'"##, "[say \"{v}\"]\n"),
            (r##"printf '[%s]\n' '#{x}'"#{x}"#{x}"##, "[{v}{v}{v}]\n"),
            (r##"printf '[%s]\n' --name="#{x}"!"##, "[--name={v}!]\n"),
            (r##"printf '[%s]\n' \"#{x}"##, "[\"{v}]\n"),
            (r"printf '[%s]\n' \\#{x}", "[\\{v}]\n"),
            (r"printf '[%s]\n' \$#{x}", "[${v}]\n"),
            (r"printf '[%s]\n' '$#{x}' '$(#{x})'", "[${v}]\n[$({v})]\n"),
            (r#"printf '[%s]\n' "$(echo in) #{x}""#, "[in {v}]\n"),
            (r##"printf '[%s]\n' "$(echo in)" "#{x}""##, "[in]\n[{v}]\n"),
            (r"printf '[%s]\n' $((1 + 2)) #{x}", "[3]\n[{v}]\n"),
            (r#"printf '[%s]\n' $(echo ")") #{x}"#, "[)]\n[{v}]\n"),
            (r#"printf '[%s]\n' ${u:-"}"} #{x}"#, "[}]\n[{v}]\n"),
            (
                "printf '[%s]\\n' `echo \\`echo in\\`` #{x}",
                "[in]\n[{v}]\n",
            ),
            (r"printf '[%s]\n' a#b #{x}", "[a#b]\n[{v}]\n"),
            (r"printf '[%s]\n' #{x}#{x}", "[{v}{v}]\n"),
            (r#"printf '[%s]\n' "a$'b" '#{x}'"#, "[a$'b]\n[{v}]\n"),
            (r#"printf '[%s]\n' "cost $" #{x}"#, "[cost $]\n[{v}]\n"),
            (r##"printf '[%s]\n' "a$" "#{x}""##, "[a$]\n[{v}]\n"),
            (r"printf '[%s]\n' ${u:-a #b} #{x}", "[a]\n[#b]\n[{v}]\n"),
            (
                r#"printf '[%s]\n' "${u}#{x}" "$1#{x}" "$?#{x}""#,
                "[{v}]\n[{v}]\n[0{v}]\n",
            ),
            // A continued line, as the lexer hands it on: the `\`, a line break, then the
            // next line with its indentation.
            ("printf '[%s]\\n' a \\\n    #{x}", "[a]\n[{v}]\n"),
            ("printf '[%s]\\n' \"a \\\n    #{x}\"", "[a     {v}]\n"),
            ("printf '[%s]\\n' 'a \\\n    #{x}'", "[a \\\n    {v}]\n"),
        ];
        let dir = TempDir::new().unwrap();
        for (template, expected) in lines {
            let mut pieces = Vec::new();
            for (i, text) in template.split("#{x}").enumerate() {
                if i > 0 {
                    pieces.push(Piece::Interp);
                }
                pieces.push(Piece::Text(text));
            }
            let places = dollar::places(pieces.iter().copied())
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap_or_else(|refusal| panic!("{template}: {refusal:?}"));
            for value in HOSTILE {
                let mut quotes = places.iter();
                let mut line = String::new();
                for piece in &pieces {
                    match piece {
                        Piece::Text(text) => line.push_str(text),
                        Piece::Interp => {
                            line.push_str(&shell_quote_in(value, *quotes.next().unwrap()));
                        }
                    }
                }
                assert_eq!(
                    sh_prints(&line, dir.path()),
                    expected.replace("{v}", value),
                    "{template} with {value:?}: {line}"
                );
                assert!(!dir.path().join("pwned").exists(), "{line} ran its value");
            }
        }
    }
}
