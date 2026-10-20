//! The real [`CommandRunner`] adapter: run a shell command line in the run's
//! working directory, in its own tracked process group.

use std::ffi::OsString;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;

use afkd_engine::command::{
    CommandOutcome, CommandRunner, CommandStatus, ShellEnd, ShellOutcome, ShellRequest,
};
use afkd_engine::context::RunContext;
use afkd_engine::log::{stdio_sink, LogSink, LogStream};
use afkd_engine::trace::OutSize;

use crate::prefix::{emit_line, pump_capturing, source_prefix, LinePrefix};
use crate::subprocess::{self, ChildProcessGroups, SpawnSpec, SpawnStdio};

/// How long a timed-out `sh(...)` call's group has between SIGTERM and SIGKILL
/// (lang-v2 §14.1).
const SH_KILL_GRACE: Duration = Duration::from_secs(10);

/// Runs workflow shell commands through `/bin/sh`, each in its own process
/// group registered with the shared [`ChildProcessGroups`].
pub struct ShellCommandRunner {
    process_groups: Arc<ChildProcessGroups>,
    /// The `[service-name]` label stamped on every line this service's commands
    /// emit, so console output identifies itself. Built once by the wiring from
    /// the service name and held here as plain data; the streaming drain prepends
    /// it to each stdout/stderr line.
    prefix: LinePrefix,
    /// Where each prefixed output line goes (ADR-0027 log-capture seam). The default
    /// [`StdioSink`](afkd_engine::log::StdioSink) writes to the real
    /// `stdout`/`stderr`, as printable cells (headless `afkd`); the interactive
    /// wiring installs a capturing sink so no line reaches the alternate-screen
    /// terminal. Shared (`Arc`) across this service's concurrent stdout/stderr drains.
    sink: Arc<dyn LogSink>,
    /// Where the child's **verbatim** stdout/stderr goes, when it should diverge from
    /// the narration `sink` (ADR-0059 firehose split). `None` — the default — means the
    /// child drains follow `sink`, so a runner given `with_sink(X)` alone still routes
    /// child output to `X`, byte-for-byte as before. Set only by the daemon wiring (via
    /// [`with_output_sink`](Self::with_output_sink)) to a file-only sink, diverting the
    /// child firehose to `run.log` while afkd's own narration keeps reaching stdout/the
    /// journal on `sink`.
    output_sink: Option<Arc<dyn LogSink>>,
    /// The grace a timed-out `sh(...)` call's group gets between SIGTERM and SIGKILL:
    /// [`SH_KILL_GRACE`], shortened only by tests.
    kill_grace: Duration,
}

impl ShellCommandRunner {
    /// A command runner sharing `process_groups` with the rest of the system, whose
    /// output is line-prefixed with `prefix` (the owning service's `[name]` label) and
    /// written to the default [`StdioSink`](afkd_engine::log::StdioSink) — the console
    /// path. The interactive wiring swaps the destination via
    /// [`with_sink`](ShellCommandRunner::with_sink).
    pub fn new(process_groups: Arc<ChildProcessGroups>, prefix: LinePrefix) -> Self {
        Self {
            process_groups,
            prefix,
            sink: stdio_sink(),
            output_sink: None,
            kill_grace: SH_KILL_GRACE,
        }
    }

    /// This runner with `grace` between a timed-out `sh`'s SIGTERM and SIGKILL, so a
    /// test need not wait out the real ten seconds.
    #[cfg(test)]
    fn with_kill_grace(mut self, grace: Duration) -> Self {
        self.kill_grace = grace;
        self
    }

    /// Route this runner's prefixed output through `sink` instead of the default
    /// console [`StdioSink`](afkd_engine::log::StdioSink) (ADR-0027): the
    /// interactive front-end installs a capturing sink so a child's stdout/stderr is
    /// retained for the log view and **never** corrupts the alternate screen.
    pub fn with_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.sink = sink;
        self
    }

    /// Set the runner's output sink in place (ADR-0027) — the `&mut self` form used by
    /// [`ServiceRunner::with_sink`](crate::service::ServiceRunner::with_sink), which
    /// holds the runner behind a field and so cannot consume + rebuild it.
    pub(crate) fn set_sink(&mut self, sink: Arc<dyn LogSink>) {
        self.sink = sink;
    }

    /// Divert the child's **verbatim** stdout/stderr drains to `sink`, leaving the
    /// runner's own `[RUN]`/`[OK]` narration on `sink` (the record path). Used by the
    /// daemon wiring to send the agent firehose to a file-only sink (`run.log`) while
    /// narration keeps reaching the journal (ADR-0059). The consuming form, mirroring
    /// [`with_sink`](Self::with_sink); until it is called `output_sink` stays `None` and
    /// the child drains follow `self.sink` unchanged.
    pub fn with_output_sink(mut self, sink: Arc<dyn LogSink>) -> Self {
        self.output_sink = Some(sink);
        self
    }

    /// Set the child-output sink in place (ADR-0059) — the `&mut self` form used by
    /// [`ServiceRunner::with_output_sink`](crate::service::ServiceRunner::with_output_sink),
    /// mirroring [`set_sink`](Self::set_sink).
    pub(crate) fn set_output_sink(&mut self, sink: Arc<dyn LogSink>) {
        self.output_sink = Some(sink);
    }

    /// Narrate one bounded, **tagged** line into this service's per-service log (the
    /// service-log overhaul): `tag_label` rendered as the aligned tag (via
    /// [`afkd_engine::narrate::tag`]) followed by `text`, framed with the **same**
    /// `[name]` prefix and routed through the **same** `LogSink` the child's
    /// stdout/stderr stream through, so the narration lands in the same scrollback
    /// ring as the command's output. Emitted on `Stderr` — the convention shared with
    /// the supervisor's fault path and `log_diagnostic` — so narration stays distinct
    /// from the command's own stdout. Always-on (no flag): a step narrates exactly two
    /// bounded lines (not per output line), so it cannot flood the ring the way chatty
    /// child output could; and `write_line` is the same best-effort, drop-on-full seam
    /// the child stream uses, so narration never back-pressures. The tag rendering
    /// comes from the shared `engine::narrate` module so the `run_cmd` lines are
    /// byte-identical in format to the interpreter's and the worktree adapter's.
    fn narrate(&self, tag_label: &str, text: &str) {
        let line = format!("{} {text}\n", afkd_engine::narrate::tag(tag_label));
        emit_line(
            self.sink.as_ref(),
            self.prefix.as_bytes(),
            LogStream::Stderr,
            line.as_bytes(),
        );
    }
}

/// How a `run_cmd` or `sh` ended, carried from the single exit site to the result
/// narration: a coded exit (success or not), termination by a real signal, a timeout,
/// or a host failure where no process ever ran to completion.
enum Exit {
    /// Process exited with this status code (`0` = clean).
    Coded(i32),
    /// Process was terminated by this signal number (no exit code).
    Signalled(i32),
    /// The call's timeout passed, and its group was stopped.
    TimedOut(Duration),
    /// The OS, not the command, failed: the shell could not be launched or the
    /// child could not be reaped. Carries the underlying `io::Error`'s text so
    /// the narration names the real fault instead of fabricating an exit code.
    HostFailure { stage: HostStage, err: String },
}

/// Which half of the spawn/reap round-trip the host failed at.
enum HostStage {
    Spawn,
    Reap,
}

impl HostStage {
    /// The narration phrase naming what the host could not do.
    fn describe(&self) -> &'static str {
        match self {
            HostStage::Spawn => "could not launch /bin/sh",
            HostStage::Reap => "could not reap the child",
        }
    }
}

/// The longest host-error text a result line carries, in chars.
const HOST_ERROR_MAX: usize = 200;

/// An `io::Error`'s message, made safe to interpolate into a narration line: its
/// text is untrusted for shape (a `ConfinementError` can be long or multi-line)
/// while `narrate` promises exactly one bounded line per event, so newlines
/// collapse to spaces and the result is truncated to `HOST_ERROR_MAX` chars.
fn host_error_text(err: &std::io::Error) -> String {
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

/// The `(tag, text)` a finished `run_cmd` or `sh` (its `verb`) narrates, given how
/// it ended: a coded exit reads `[OK]`/`[ERR]` (OK only for `0`) with `(exit N,
/// <dur>)`; a signalled one reads `[SIG]` with `(killed by <signal>)` and no code, and
/// a timed-out one `[SIG]` with `(timed out after <limit>)`; a host failure reads
/// `[ERR]` with the OS error in place of any code, so `exit 127` can never appear on a
/// line where nothing exited.
fn result_narration(verb: &str, cmd: &str, exit: &Exit, dur: Duration) -> (&'static str, String) {
    match exit {
        Exit::Coded(code) => (
            if *code == 0 { "OK" } else { "ERR" },
            format!(
                "{verb}: {cmd} (exit {code}, {})",
                afkd_engine::narrate::format_duration(dur)
            ),
        ),
        Exit::Signalled(sig) => (
            "SIG",
            format!(
                "{verb}: {cmd} (killed by {})",
                afkd_engine::narrate::signal_name(*sig)
            ),
        ),
        Exit::TimedOut(limit) => (
            "SIG",
            format!(
                "{verb}: {cmd} (timed out after {})",
                afkd_engine::narrate::format_duration(*limit)
            ),
        ),
        Exit::HostFailure { stage, err } => (
            "ERR",
            format!(
                "{verb}: {cmd} (host failure: {}: {err}, {})",
                stage.describe(),
                afkd_engine::narrate::format_duration(dur)
            ),
        ),
    }
}

/// The source token a `run_cmd` line is tagged with: the command's first
/// whitespace-delimited word (`"rm -rf … && mkdir …"` → `"rm"`). `split_whitespace`
/// skips any leading whitespace, so a leading-space command never yields an empty
/// token; a wholly blank command yields `""`. Pure and tested — the `run_cmd` half
/// of the source-tag derivation.
fn first_word(cmd: &str) -> &str {
    cmd.split_whitespace().next().unwrap_or("")
}

/// The structural dirs a `run_cmd`/detached spawn is granted read-write: any worktree
/// backing-store dirs (ADR-0015 §5/§6). Mirrors the worker path's grant (`eval/agent.rs`).
/// Outside a worktree body the store is empty, so nothing but `working_dir` is bound.
/// The run's own scratch dir is **not** granted (ADR-0011 §4.3): it lives under the
/// central `runs_dir`, outside the bound `working_dir`, and a confined `run_cmd`
/// reaches it only if its sandbox names it `read_write "@{run:scratch_dir}"` —
/// otherwise the write fails like any other unnamed path. The chokepoint forces every
/// granted dir read-write (`afkd_sandbox::force_structural_dirs`), and unconfined runs
/// ignore the set.
fn granted_dirs(ctx: &RunContext) -> Vec<std::path::PathBuf> {
    ctx.backing_store.read_write.to_vec()
}

/// What one awaited shell spawn produced: how it ended, the stdout + stderr line
/// count the drains saw, and the bytes they captured (empty unless asked).
struct Awaited {
    exit: Exit,
    lines: u64,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// `/bin/sh`'s arguments for `script` given the positional arguments `items`, run in
/// `cwd` when one is given (lang-v2 §14.1).
///
/// The items follow the script as separate arguments, never joined into it: `sh`'s
/// list form runs the script `"$@"` over them, so each is one argument, byte for byte,
/// and nothing in it is shell syntax. `$0` is `/bin/sh`, as a plain `sh -c` names it.
///
/// The directory is changed into **inside** the shell rather than made the spawn's
/// working dir, which a confiner binds read-write: a per-call `cwd` must never widen
/// a sandbox. It travels as `$1`, so it needs no quoting and need not be UTF-8, and a
/// `shift` leaves the items as the positional arguments. A dir the shell cannot enter
/// (it is missing, or not bound in the sandbox) fails the call loudly.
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
    /// The `/bin/sh` spawn every path shares, over `args`: the run's working dir, and
    /// inside a worktree body the copy's backing store granted read-write with the
    /// adapter's read-only carve-outs (ADR-0015 §5/§6). Outside a worktree body the
    /// store is empty and only `working_dir` is bound. The run's scratch dir is
    /// deliberately absent (ADR-0011 §4.3) — a sandbox that wants its `run.log`/scratch
    /// writable must name it. The chokepoint builds the `Command` from this spec
    /// (mechanism (b)) so a confinement launcher can prefix it without losing the
    /// working dir / extra env configured here.
    fn shell_spec(args: Vec<OsString>, ctx: &RunContext, stdio: SpawnStdio) -> SpawnSpec {
        SpawnSpec::new("/bin/sh")
            .args(args)
            .current_dir(&ctx.working_dir)
            .granted_dirs(granted_dirs(ctx))
            .read_only_carveouts(ctx.backing_store.read_only.clone())
            .envs(ctx.extra_env.clone())
            // The sandbox composer late-binds a `@{run:scratch_dir}` policy path against
            // the run context (ADR-0011 §4.3), built from the `RunContext` itself — so no
            // `env { AFKD_SCRATCH_DIR "…" }` binding can move the boundary.
            .sandbox_context(ctx.run_context_map())
            .stdio(stdio)
    }

    /// Spawn `spec` in its own tracked group and drain it to the end: the one
    /// spawn-and-drain site `run_cmd` and `sh(...)` share. `cmd` is what the user
    /// wrote, whose first word tags each streamed line. With `capture` the drains keep
    /// the child's bytes too; with a `timeout` a watchdog stops the group once it
    /// passes (SIGTERM, then SIGKILL after [`Self::kill_grace`]).
    fn spawn_and_drain(
        &self,
        spec: &SpawnSpec,
        cmd: &str,
        ctx: &RunContext,
        capture: bool,
        timeout: Option<Duration>,
    ) -> Awaited {
        // Carry the run's confinement stack to the chokepoint, where the adapter
        // composes it and applies the launch plan before spawn (ADR-0011 §7).
        let (mut child, pgid) =
            match self
                .process_groups
                .spawn_in_group(ctx.run_token.as_str(), spec, &ctx.sandbox)
            {
                Ok(spawned) => spawned,
                // The shell itself could not be launched: treat as a failed command
                // rather than success, carrying the underlying `io::Error` so the
                // operator can tell a host failure from a real `exit 127` (a missing
                // *inner* command exits sh with 127, a different path).
                Err(e) => {
                    return Awaited {
                        exit: Exit::HostFailure {
                            stage: HostStage::Spawn,
                            err: host_error_text(&e),
                        },
                        lines: 0,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    }
                }
            };
        // Drain stdout and stderr on their own threads — concurrently, the worker's
        // proven dual-pipe pattern: a child can emit more than a pipe buffer holds, and
        // one that blocks writing to an unread pipe would never let the other reach
        // EOF, wedging `wait` behind it. Each thread streams its pipe through
        // `pump_capturing` (per-line, so output appears incrementally) into the
        // runner's `LogSink` (ADR-0027): the default `StdioSink` writes each line to
        // the real stdout/stderr with a single `write_all`, rendered as printable
        // cells; the interactive sink captures it off the terminal instead.
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // Tag each streamed line with the command's first word as its source, in the
        // narration column (`[svc] [rm] …` / `[svc] [rm:err] …`), so a child's output
        // names which command produced it.
        let source = first_word(cmd);
        let out_prefix = source_prefix(self.prefix.as_bytes(), source, LogStream::Stdout);
        let err_prefix = source_prefix(self.prefix.as_bytes(), source, LogStream::Stderr);
        // Child output follows `output_sink` when the daemon wiring has diverted it
        // (ADR-0059 firehose split), else the narration `sink` — so a runner given
        // `with_sink(X)` alone still drains the child to `X`, unchanged.
        let child_sink = self.output_sink.as_ref().unwrap_or(&self.sink);
        let out_sink = Arc::clone(child_sink);
        let err_sink = Arc::clone(child_sink);
        // This step's own trace node (ADR-0068): the interpreter opened the `Cmd` node
        // and ran us under `with_node`, so `ctx.trace_node` IS that node. A `Copy`
        // `Option<u64>` moved into each drain, so every streamed line is tagged with
        // the leaf that produced it (`None` outside a run).
        let node = ctx.trace_node;
        // Each drain returns its line count and captured bytes; a read error on the
        // child pipe yields nothing (`unwrap_or_default`), matching the prior `let _ =`
        // best-effort read.
        let out_drain = std::thread::spawn(move || match stdout {
            Some(out) => pump_capturing(
                BufReader::new(out),
                &out_prefix,
                out_sink.as_ref(),
                LogStream::Stdout,
                node,
                capture,
            )
            .unwrap_or_default(),
            None => (0, Vec::new()),
        });
        let err_drain = std::thread::spawn(move || match stderr {
            Some(err) => pump_capturing(
                BufReader::new(err),
                &err_prefix,
                err_sink.as_ref(),
                LogStream::Stderr,
                node,
                capture,
            )
            .unwrap_or_default(),
            None => (0, Vec::new()),
        });

        // The watchdog waits out `timeout` unless the call ends first — the drains'
        // end included, so a grandchild holding a pipe open is bounded too — and on
        // expiry stops this call's own group, never a sibling of the same run.
        let (done, ended) = mpsc::channel::<()>();
        let timed_out = Arc::new(AtomicBool::new(false));
        let watchdog = timeout.map(|limit| {
            let timed_out = Arc::clone(&timed_out);
            let grace = self.kill_grace;
            std::thread::spawn(move || {
                if let Err(RecvTimeoutError::Timeout) = ended.recv_timeout(limit) {
                    timed_out.store(true, Ordering::SeqCst);
                    subprocess::terminate(pgid, grace);
                }
            })
        });

        let status = child.wait();
        // Join the drains before deregistering so every prefixed line is flushed
        // before this run is considered done. Their two counts sum into the node's
        // output size; a joined-thread panic contributes nothing (matching the prior
        // silent `let _ = join()`).
        let (out_lines, stdout) = out_drain.join().unwrap_or_default();
        let (err_lines, stderr) = err_drain.join().unwrap_or_default();
        drop(done);
        if let Some(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        self.process_groups.deregister(pgid);

        let exit = match (timeout, status) {
            (Some(limit), _) if timed_out.load(Ordering::SeqCst) => Exit::TimedOut(limit),
            // A signalled exit carries the **real** signal number from the wait status
            // (`ExitStatusExt::signal`), so the narration names the actual signal
            // rather than fabricating one.
            (_, Ok(status)) => match status.code() {
                Some(code) => Exit::Coded(code),
                None => {
                    use std::os::unix::process::ExitStatusExt;
                    Exit::Signalled(status.signal().unwrap_or(0))
                }
            },
            // Waiting on the child failed: treat as a failed command rather than
            // success, and carry the OS error into the narration.
            // coverage: host-failure arm — the OS could not reap the child; not
            // forceable portably, so its wording is covered against
            // `result_narration` directly.
            (_, Err(e)) => Exit::HostFailure {
                stage: HostStage::Reap,
                err: host_error_text(&e),
            },
        };
        Awaited {
            exit,
            lines: out_lines + err_lines,
            stdout,
            stderr,
        }
    }

    /// Launch a detached background child through the same tracked spawn chokepoint
    /// and return without waiting (ADR-0040): the `sh(…, detached=true)` path. Narrates
    /// the one `[BG]`/`[ERR]` line with `verb`; `Err` carries the host's text.
    fn launch(
        &self,
        verb: &str,
        cmd: &str,
        args: Vec<OsString>,
        ctx: &RunContext,
    ) -> Result<(), String> {
        // Built exactly like the awaited spec — same shell, cwd, granted dirs,
        // read-only carve-outs, and env — but with inherited stdio: nobody drains a
        // detached child's pipes, so `Inherit` avoids both a pipe-buffer deadlock
        // and EPIPE-killing a well-behaved server, and matches the "background job
        // shares the terminal" model (no forever-lived drain threads).
        let spec = Self::shell_spec(args, ctx, SpawnStdio::Inherit);
        // The identical chokepoint an awaited spawn uses (`setpgid` + `(run token,
        // pgid)` registration): the child is tracked so `kill_all` can reap it on a
        // forced shutdown. Unlike it we do **not** wait, drain, or deregister — the
        // `Child` handle is dropped while still registered and un-reaped (OQ5), and
        // there is no `[RUN]`/completion/reap line on either path.
        match self
            .process_groups
            .spawn_in_group(ctx.run_token.as_str(), &spec, &ctx.sandbox)
        {
            Ok((_child, pgid)) => {
                // Attributed to the service whose body launched it — the run token
                // names the run, not the service — so a graceful quit can stop a
                // service that keeps a process alive outside afkd last (ADR-0026's
                // 2026-10-07 amendment).
                if let Some(service) = &ctx.service {
                    self.process_groups.mark_detached(service, pgid);
                }
                self.narrate("BG", &format!("{verb}: {cmd}"));
                Ok(())
            }
            Err(e) => {
                self.narrate("ERR", &format!("{verb}: {cmd}"));
                Err(host_error_text(&e))
            }
        }
    }
}

impl CommandRunner for ShellCommandRunner {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        // The interpreter passes the command line through unchanged; we run the
        // line verbatim through a shell so command syntax (pipes, &&, globs)
        // works as written. Stdout/stderr are piped and streamed line-by-line into
        // this runner's `LogSink`, stamping this service's `[name]` label on every
        // line so concurrent services' output is attributable; stdin stays inherited,
        // so the only change from the old inherited-stdio path is how output is
        // presented.
        let spec = Self::shell_spec(shell_args(cmd, &[], None), ctx, SpawnStdio::PipedStreaming);

        // Narrate the step's `[RUN]` start once, before the spawn — so it lands even
        // when the spawn itself fails. Routed through `narrate` into the same prefixed,
        // per-service ring the child output streams into. Measure the span across the
        // spawn with `Instant` (the adapter has no `Clock`), matching the interpreter's
        // duration form via the shared `engine::narrate` helpers.
        self.narrate("RUN", &format!("run_cmd: {cmd}"));
        let started = std::time::Instant::now();
        let awaited = self.spawn_and_drain(&spec, cmd, ctx, false, timeout);
        // A single terminal status across every path (spawn failure, signal, timeout,
        // coded exit). On a host failure the code is inert (private, unread): the truth
        // lives in the `Exit`, which the narration names.
        let status = match awaited.exit {
            Exit::Coded(code) => CommandStatus::code(code),
            Exit::Signalled(_) => CommandStatus::signalled(),
            Exit::TimedOut(_) => CommandStatus::timed_out(),
            Exit::HostFailure { .. } => CommandStatus::code(127),
        };

        // Narrate the truthful result once, at the single exit site; the rendering
        // itself lives in `result_narration` so every ending's wording is assertable
        // without forcing the ending.
        let dur = started.elapsed();
        let (tag, text) = result_narration("run_cmd", cmd, &awaited.exit, dur);
        self.narrate(tag, &text);
        // The same `dur` the narration line reported, plus the drained line count, ride
        // out to the trace node (ADR-0068); the narration format above is unchanged.
        CommandOutcome {
            status,
            elapsed: dur,
            out: OutSize::Lines(awaited.lines),
        }
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        let args = shell_args(req.cmd.script(), req.cmd.items(), req.cwd.as_deref());
        // The command as the run tree shows it, a list form shell-quoted, so the log
        // and the tree read the same line.
        let label = req.cmd.label();
        let started = std::time::Instant::now();
        if req.detached {
            let end = match self.launch("sh", &label, args, ctx) {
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
        let spec = Self::shell_spec(args, ctx, SpawnStdio::PipedStreaming);
        self.narrate("RUN", &format!("sh: {label}"));
        let awaited = self.spawn_and_drain(&spec, &label, ctx, req.capture, req.timeout);
        let dur = started.elapsed();
        let (tag, text) = result_narration("sh", &label, &awaited.exit, dur);
        self.narrate(tag, &text);
        let end = match awaited.exit {
            Exit::Coded(code) => ShellEnd::Exited(code),
            Exit::Signalled(sig) => ShellEnd::Signalled(sig),
            Exit::TimedOut(_) => ShellEnd::TimedOut,
            Exit::HostFailure { stage, err } => {
                ShellEnd::HostFailure(format!("{}: {err}", stage.describe()))
            }
        };
        ShellOutcome {
            end,
            elapsed: dur,
            out: OutSize::Lines(awaited.lines),
            stdout: String::from_utf8_lossy(&awaited.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&awaited.stderr).into_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::command::ShellCommand;
    use afkd_engine::context::RunToken;
    use afkd_engine::process::ProcessGroups;
    use afkd_engine::sandbox::{LaunchPlan, SandboxPolicy, SandboxStack};
    use afkd_engine::testutil::RecordingSink;
    use afkd_lang::{SettingsEntry, SettingsTree, SettingsValue};
    use afkd_sandbox::{ConfinementError, Confiner, ResolvedPolicy};
    use nix::sys::signal::{killpg, Signal};
    use nix::sys::wait::waitpid;
    use nix::unistd::Pid;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    fn ctx_in(dir: &TempDir) -> RunContext {
        RunContext::new(
            dir.path(),
            dir.path().join("scratch"),
            RunToken::new("run-c"),
        )
    }

    #[test]
    fn zero_exit_succeeds_nonzero_fails() {
        let dir = TempDir::new().unwrap();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("test"));
        assert!(runner.run("exit 0", None, &ctx_in(&dir)).status.succeeded());
        assert!(!runner.run("exit 3", None, &ctx_in(&dir)).status.succeeded());
    }

    #[test]
    fn runs_in_working_dir_with_extra_env() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("marker"), "x").unwrap();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("test"));

        // Anchored to the working dir: the marker is found there.
        assert!(runner
            .run("test -f marker", None, &ctx_in(&dir))
            .status
            .succeeded());

        // Extra env reaches the child.
        let mut ctx = ctx_in(&dir);
        ctx.extra_env = BTreeMap::from([("AFK_TEST".to_string(), "yes".to_string())]);
        assert!(runner
            .run(r#"test "$AFK_TEST" = yes"#, None, &ctx)
            .status
            .succeeded());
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
    fn with_sink_routes_prefixed_output_off_the_console() {
        let dir = TempDir::new().unwrap();
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        assert!(runner
            .run("echo hello", None, &ctx_in(&dir))
            .status
            .succeeded());
        let lines = captured.stream_texts();
        assert!(
            lines
                .iter()
                .any(|(stream, l)| *stream == LogStream::Stdout && l.contains("hello")),
            "the sink captured the prefixed stdout line: {lines:?}",
        );
    }

    #[test]
    fn set_sink_swaps_the_destination_in_place() {
        let dir = TempDir::new().unwrap();
        let captured = RecordingSink::shared();
        let mut runner =
            ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"));
        runner.set_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        // stderr is captured too (both drains share the one sink).
        assert!(runner
            .run("echo oops 1>&2", None, &ctx_in(&dir))
            .status
            .succeeded());
        let lines = captured.stream_texts();
        assert!(
            lines
                .iter()
                .any(|(stream, l)| *stream == LogStream::Stderr && l.contains("oops")),
            "the in-place sink captured the prefixed stderr line: {lines:?}",
        );
    }

    #[test]
    fn child_drains_and_narration_split_across_two_sinks() {
        // ADR-0059: `with_output_sink` diverts the child's verbatim stdout/stderr to a
        // separate sink while the `[RUN]`/`[OK]` narration stays on the narrate sink —
        // the firehose lands in `run.log` only while narration keeps reaching the journal.
        let dir = TempDir::new().unwrap();
        let narrate = RecordingSink::shared();
        let output = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&narrate) as Arc<dyn LogSink>)
            .with_output_sink(Arc::clone(&output) as Arc<dyn LogSink>);
        assert!(runner
            .run("echo hello; echo boom 1>&2", None, &ctx_in(&dir))
            .status
            .succeeded());

        let narrate = narrate.stream_texts();
        let output = output.stream_texts();
        // Child stdout AND stderr landed on the output sink...
        assert!(
            output
                .iter()
                .any(|(s, l)| *s == LogStream::Stdout && l.contains("hello")),
            "child stdout on the output sink: {output:?}",
        );
        assert!(
            output
                .iter()
                .any(|(s, l)| *s == LogStream::Stderr && l.contains("boom")),
            "child stderr on the output sink: {output:?}",
        );
        // ...and NOT on the narrate sink, which carried the narration instead. Child
        // lines are source-tagged (`[echo] …`); narration is not — so the `[echo]` tag
        // distinguishes them from the narration's echo of the `run_cmd: echo …` command.
        assert!(
            !output.iter().any(|(_, l)| l.contains("[RUN]")),
            "narration must not reach the output sink: {output:?}",
        );
        assert!(
            !narrate.iter().any(|(_, l)| l.contains("[echo]")),
            "child output must not reach the narrate sink: {narrate:?}",
        );
        assert!(
            narrate
                .iter()
                .any(|(_, l)| l.contains("[RUN]") && l.contains("run_cmd:")),
            "the `[RUN]` narration stayed on the narrate sink: {narrate:?}",
        );
    }

    #[test]
    fn run_outcome_counts_stdout_and_stderr_lines_and_times_the_span() {
        // An awaited `run_cmd` returns the stdout + stderr line count (one line on
        // each stream ⇒ `Lines(2)`) and a measured span — the numbers a `Cmd` trace node
        // closes with. The span must be a real measurement: the paths that measure
        // nothing (the neutral `CommandOutcome::ok`, the timeout/disconnect arms)
        // return `Duration::ZERO`, so a non-zero span discriminates an awaited run
        // from one of those.
        let dir = TempDir::new().unwrap();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"));
        let outcome = runner.run("echo out; echo err 1>&2", None, &ctx_in(&dir));
        assert!(outcome.status.succeeded());
        assert_eq!(outcome.out, OutSize::Lines(2));
        assert!(
            outcome.elapsed > Duration::ZERO,
            "the awaited run timed its own span: {:?}",
            outcome.elapsed,
        );
    }

    /// Drive `cmd` through a fresh runner with `prefix`, returning every captured
    /// `(stream, line)` so a narration test can assert over the per-service ring.
    fn capture_run(prefix: LinePrefix, cmd: &str) -> Vec<(LogStream, String)> {
        let dir = TempDir::new().unwrap();
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), prefix)
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        runner.run(cmd, None, &ctx_in(&dir));
        captured.stream_texts()
    }

    #[test]
    fn narrates_the_truthful_nonzero_exit() {
        // A non-zero exit narrates `[ERR]` with its real code and never `exit 0`.
        let lines = capture_run(LinePrefix::plain("svc"), "exit 3");
        assert!(
            lines
                .iter()
                .any(|(_, l)| l.contains("[ERR]") && l.contains("(exit 3,")),
            "expected an `[ERR] … (exit 3, …)` narration line: {lines:?}",
        );
        assert!(
            !lines.iter().any(|(_, l)| l.contains("exit 0")),
            "must not fabricate an `exit 0`: {lines:?}",
        );
    }

    #[test]
    fn signalled_exit_names_the_real_signal_and_no_code() {
        // A signal-terminated command narrates `[SIG]` with the REAL signal
        // name (`SIGTERM`) and never fabricates an exit code.
        let lines = capture_run(LinePrefix::plain("svc"), "kill -TERM $$");
        assert!(
            lines
                .iter()
                .any(|(_, l)| l.contains("[SIG]") && l.contains("killed by SIGTERM")),
            "expected a `[SIG] … (killed by SIGTERM)` narration line: {lines:?}",
        );
        assert!(
            !lines.iter().any(|(_, l)| l.contains("exit ")),
            "a signal must not be reported as an `exit` code: {lines:?}",
        );
    }

    #[test]
    fn a_silent_command_narrates_exactly_a_prefixed_start_and_ok_line() {
        // With no child output the ring holds
        // exactly two lines — the `[RUN]` start naming the verbatim command and the
        // `[OK]` result carrying the real exit code — and **both** wear the service
        // prefix child output carries. Pinning them by index is what bounds
        // narration to two lines per command regardless of verbosity; a `contains`
        // over the whole ring could not.
        let lines = capture_run(LinePrefix::plain("svc"), "true");
        assert_eq!(lines.len(), 2, "start + result only: {lines:?}");
        assert!(
            lines.iter().all(|(_, l)| l.starts_with("[svc] ")),
            "every narration line wears the service prefix: {lines:?}",
        );
        assert!(lines[0].1.contains("[RUN] run_cmd: true"));
        assert!(lines[1].1.contains("[OK]") && lines[1].1.contains("(exit 0,"));
    }

    #[test]
    fn first_word_of_a_compound_command() {
        // The source token is the command's first whitespace-delimited word, after
        // trimming; a blank command yields the empty token.
        assert_eq!(first_word("rm -rf x && mkdir y"), "rm");
        assert_eq!(first_word("  cargo   test "), "cargo");
        assert_eq!(first_word("echo"), "echo");
        assert_eq!(first_word("   "), "");
        assert_eq!(first_word(""), "");
    }

    #[test]
    fn child_output_carries_the_source_tag() {
        // A child's own stdout line wears the `[svc] [<first-word>] ` source tag —
        // naming which command produced it — in the narration column.
        let lines = capture_run(LinePrefix::plain("svc"), "echo hello");
        let child = lines
            .iter()
            .find(|(s, _)| *s == LogStream::Stdout)
            .map(|(_, l)| l.clone())
            .expect("a child stdout line");
        assert_eq!(
            child, "[svc] [echo] hello\n",
            "child stdout carries the tag"
        );
    }

    #[test]
    fn stderr_child_line_carries_the_err_source_tag() {
        // A child's stderr line wears the `:err`-suffixed source tag (the narration
        // also rides stderr, so match the child line specifically).
        let lines = capture_run(LinePrefix::plain("svc"), "echo oops 1>&2");
        assert!(
            lines
                .iter()
                .any(|(s, l)| *s == LogStream::Stderr && l == "[svc] [echo:err] oops\n"),
            "child stderr carries the :err source tag: {lines:?}",
        );
    }

    #[test]
    fn a_missing_inner_command_narrates_a_real_exit_127() {
        // The covered Some(127) arm — /bin/sh launches fine but the inner program
        // is missing, so the shell exits 127. That honest code must still read
        // `(exit 127,` and must NOT be smeared with the host-failure wording.
        let lines = capture_run(LinePrefix::plain("svc"), "this-command-does-not-exist-xyz");
        assert!(
            lines
                .iter()
                .any(|(_, l)| l.contains("[ERR]") && l.contains("(exit 127,")),
            "a missing inner command still narrates a real exit 127: {lines:?}",
        );
        assert!(
            !lines.iter().any(|(_, l)| l.contains("host failure")),
            "the shell's own 127 is not a host failure: {lines:?}",
        );

        let dir = TempDir::new().unwrap();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"));
        assert!(!runner
            .run("this-command-does-not-exist-xyz", None, &ctx_in(&dir))
            .status
            .succeeded());
    }

    /// Drive the real `run` through `mutate`d context and return the captured ring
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

    /// Each result line must name the launch stage AND its own OS error, and must
    /// never fabricate an exit code.
    #[test]
    fn spawn_failure_narrates_the_host_error_not_exit_127() {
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
            assert_eq!(
                lines.len(),
                2,
                "{label}: the RUN line plus one result line: {lines:?}"
            );
            let stage = format!("[ERR] run_cmd: {cmd} (host failure: could not launch /bin/sh: ");
            assert!(
                lines[1].1.contains(&stage) && lines[1].1.contains(fragment),
                "{label}: the result line names the stage and the OS error: {lines:?}",
            );
            assert!(
                !lines.iter().any(|(_, l)| l.contains("exit ")),
                "{label}: a host failure never reports an exit code: {lines:?}",
            );
        }
    }

    #[test]
    fn host_failure_narration_is_distinguishable_from_a_real_exit_127() {
        // The reap arm is not portably
        // forceable, so its wording is asserted through the `result_narration` seam —
        // alongside the spawn stage and a genuine `Exit::Coded(127)`, so the three
        // renderings are compared over one call site.
        let dur = Duration::from_millis(2);
        let cmd = "docker start lunchbox-mongodb";
        let os_err = std::io::Error::from_raw_os_error(10); // ECHILD: No child processes
        let reap = result_narration(
            "run_cmd",
            cmd,
            &Exit::HostFailure {
                stage: HostStage::Reap,
                err: host_error_text(&os_err),
            },
            dur,
        );
        let spawn = result_narration(
            "run_cmd",
            cmd,
            &Exit::HostFailure {
                stage: HostStage::Spawn,
                err: host_error_text(&os_err),
            },
            dur,
        );
        let coded = result_narration("run_cmd", cmd, &Exit::Coded(127), dur);

        assert_eq!(reap.0, "ERR");
        assert_eq!(spawn.0, "ERR");
        assert_eq!(coded.0, "ERR");
        assert!(
            reap.1.starts_with(&format!(
                "run_cmd: {cmd} (host failure: could not reap the child: No child processes"
            )),
            "the reap line names the reap stage and the OS error: {}",
            reap.1,
        );
        assert!(
            !reap.1.contains("exit") && !spawn.1.contains("exit"),
            "neither host line fabricates an exit code: {} / {}",
            reap.1,
            spawn.1,
        );
        assert_ne!(reap.1, spawn.1, "the two host stages read differently");
        assert!(
            coded.1.contains("(exit 127,") && !coded.1.contains("host failure"),
            "a real shell 127 is unchanged: {}",
            coded.1,
        );
    }

    #[test]
    fn host_error_text_flattens_and_bounds_the_message() {
        // The narration budget is one bounded line per event, but an `io::Error` from a
        // confiner carries arbitrary text: multi-line, unicode, or very long.
        let multi =
            std::io::Error::other("seccomp: rule 3 rejected\nnote: `öppna` blocked\r\ndone");
        assert_eq!(
            host_error_text(&multi),
            "seccomp: rule 3 rejected note: `öppna` blocked  done",
        );

        // Wide chars are counted as chars, and the cut lands on a char boundary.
        let long = std::io::Error::other("äpple ".repeat(300));
        let bounded = host_error_text(&long);
        assert_eq!(bounded.chars().count(), HOST_ERROR_MAX + 1);
        assert!(bounded.ends_with('…'));

        // A real OS error is well under the bound and passes through verbatim.
        let plain = std::io::Error::from_raw_os_error(2);
        assert_eq!(
            host_error_text(&plain),
            "No such file or directory (os error 2)"
        );
    }

    /// ADR-0015 §5/§6: a `run_cmd` inside a worktree body carries the copy's
    /// backing store on its context; the command runner must fold it into the
    /// spawn's structural dirs so the chokepoint grants the store read-write and the
    /// carve-outs read-only. We record the composed `ResolvedPolicy.fs` and assert
    /// `.git` is read-write while `.git/hooks` + `.git/config` are read-only.
    #[test]
    fn run_cmd_grants_the_backing_store_with_read_only_carveouts() {
        use afkd_engine::worktree::BackingStore;
        use std::path::PathBuf;

        let dir = TempDir::new().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        // A confiner that records the composed policy and returns identity (no real
        // launcher needed — we only assert what `compose` produced).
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
        let process_groups =
            ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let runner = ShellCommandRunner::new(process_groups, LinePrefix::plain("test"));

        let mut ctx = ctx_in(&dir);
        ctx.sandbox = sandboxed_stack();
        ctx.backing_store = BackingStore::new(
            vec![PathBuf::from("/repo/.git")],
            vec![
                PathBuf::from("/repo/.git/hooks"),
                PathBuf::from("/repo/.git/config"),
            ],
        );
        assert!(runner.run("true", None, &ctx).status.succeeded());

        let recorded = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(recorded.len(), 1);
        let fs = &recorded[0].fs;
        let mode = |path: &str| {
            fs.iter()
                .find(|(p, _)| p == &PathBuf::from(path))
                .map(|(_, m)| *m)
        };
        assert_eq!(
            mode("/repo/.git"),
            Some(afkd_sandbox::FsMode::ReadWrite),
            "backing store granted read-write: {fs:?}"
        );
        assert_eq!(
            mode("/repo/.git/hooks"),
            Some(afkd_sandbox::FsMode::ReadOnly),
            "hooks carve-out forced read-only: {fs:?}"
        );
        assert_eq!(
            mode("/repo/.git/config"),
            Some(afkd_sandbox::FsMode::ReadOnly),
            "config carve-out forced read-only: {fs:?}"
        );
    }

    #[test]
    fn run_cmd_does_not_auto_bind_the_scratch_dir() {
        use std::path::PathBuf;

        // ADR-0011 §4.3: the per-run scratch dir is no longer a structural
        // grant — a sandbox reaches it only by naming it — so the composed policy of a
        // confined `run_cmd` carries NO entry for it, while `working_dir` stays forced
        // read-write.
        let dir = TempDir::new().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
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
        let process_groups =
            ChildProcessGroups::with_confiner(Box::new(Recorder(Arc::clone(&seen))));
        let runner = ShellCommandRunner::new(process_groups, LinePrefix::plain("test"));

        // A scratch dir that lives *outside* the working dir — the relocated-runs case.
        let scratch = PathBuf::from("/central/runs/svc/run-1");
        let mut ctx = RunContext::new(dir.path(), &scratch, RunToken::new("run-c"));
        ctx.sandbox = sandboxed_stack();
        assert!(runner.run("true", None, &ctx).status.succeeded());

        let recorded = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!(recorded.len(), 1);
        let fs = &recorded[0].fs;
        let mode = |p: &std::path::Path| fs.iter().find(|(q, _)| q == p).map(|(_, m)| *m);
        assert_eq!(
            mode(&scratch),
            None,
            "the unnamed scratch dir is not bound at all: {fs:?}"
        );
        assert_eq!(
            mode(dir.path()),
            Some(afkd_sandbox::FsMode::ReadWrite),
            "the working dir is still forced read-write: {fs:?}"
        );
    }

    #[test]
    fn run_cmd_path_composes_and_applies_the_launcher_prefix() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("confined");
        let launcher = dir.path().join("fake-confiner");
        // fsync + drop the write handle before `chmod` to shrink the `ETXTBSY`
        // window (see `subprocess::tests::write_launcher`): this test execs a
        // freshly-written launcher *script*, and under heavy parallel test load a
        // concurrent fork can momentarily hold a write fd to it, so the exec races.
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

        let mut ctx = ctx_in(&dir);
        ctx.sandbox = sandboxed_stack();
        // This test execs a freshly-written launcher *script*, so under heavy
        // parallel load a concurrent fork can momentarily hold a write fd to it and
        // `execve` races with `ETXTBSY`. The spawn chokepoint now absorbs that
        // internally (see `subprocess::SPAWN_ETXTBSY_RETRIES`), so a single `exit 0`
        // run launches deterministically — no test-level retry.
        assert!(
            runner.run("exit 0", None, &ctx).status.succeeded(),
            "run_cmd never launched (ETXTBSY race?)"
        );

        // The launcher prefix was applied to the shell spawn on the run_cmd path.
        assert!(marker.exists(), "the launcher ran ahead of /bin/sh");
        // ...and the port saw the composed policy (`network none`). `compose`/
        // `confine` run once per call, so the port is consulted exactly once;
        // assert on every recorded policy regardless of count.
        let recorded = seen.lock().unwrap_or_else(|p| p.into_inner());
        assert!(!recorded.is_empty(), "the port saw the composed policy");
        assert!(
            recorded
                .iter()
                .all(|p| p.network == afkd_sandbox::NetworkMode::None),
            "every composed policy reaching the port is `network none`"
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

    /// Poll `pidfile` until the detached child has written its `$$` (the group
    /// leader's pid = the pgid, since afkd `setpgid`s every child into its own
    /// group), then return that pgid. Bounded so a never-appearing file fails the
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

    /// A successful detached `sh` narrates **exactly one** line — the
    /// `[BG]` spawn boundary with the verbatim command — and **none** of the
    /// awaited-path tags (`[RUN]`/`[OK]`/`[ERR]`/`[SIG]`) ever appears.
    #[test]
    fn detached_narrates_one_bg_line_and_no_awaited_tags() {
        let dir = TempDir::new().unwrap();
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        let outcome = runner.run_shell(&detached("true"), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Launched);
        let lines = captured.stream_texts();
        assert_eq!(lines.len(), 1, "one BG line only: {lines:?}");
        assert!(
            lines[0].1.contains("[BG]") && lines[0].1.contains("sh: true"),
            "the one line is the tagged BG boundary: {lines:?}",
        );
        for tag in ["[RUN]", "[OK]", "[ERR]", "[SIG]"] {
            assert!(
                !lines.iter().any(|(_, l)| l.contains(tag)),
                "no awaited-path {tag} on the detached path: {lines:?}",
            );
        }
    }

    /// A spawn that fails closed (a confinement-requiring
    /// context on a runner with no backend installed) ends a detached `sh` as a host
    /// failure, narrating **exactly one** `[ERR]` line and **no** `[BG]`.
    #[test]
    fn detached_spawn_failure_narrates_one_err_and_is_a_host_failure() {
        let dir = TempDir::new().unwrap();
        let captured = RecordingSink::shared();
        let runner = ShellCommandRunner::new(ChildProcessGroups::new(), LinePrefix::plain("svc"))
            .with_sink(Arc::clone(&captured) as Arc<dyn LogSink>);
        // A non-empty stack with no confiner installed ⇒ the chokepoint fails closed.
        let mut ctx = ctx_in(&dir);
        ctx.sandbox = sandboxed_stack();
        let outcome = runner.run_shell(&detached("true"), &ctx);
        assert!(
            matches!(&outcome.end, ShellEnd::HostFailure(e) if e.starts_with("could not launch /bin/sh: ")),
            "{:?}",
            outcome.end
        );
        let lines = captured.stream_texts();
        assert_eq!(lines.len(), 1, "one ERR line only: {lines:?}");
        assert!(
            lines[0].1.contains("[ERR]") && lines[0].1.contains("sh: true"),
            "the one line is the tagged ERR boundary: {lines:?}",
        );
        assert!(
            !lines.iter().any(|(_, l)| l.contains("[BG]")),
            "a failed spawn narrates no BG line: {lines:?}",
        );
    }

    /// A detached `sh` of a long-lived child **returns promptly** (well under
    /// the child's 30 s lifetime) and leaves the child running — proof the call did
    /// not wait. The child's group answers a signal-0 probe until we tear it down.
    #[test]
    fn detached_returns_promptly_and_leaves_the_child_running() {
        let dir = TempDir::new().unwrap();
        let process_groups = ChildProcessGroups::new();
        let runner = ShellCommandRunner::new(Arc::clone(&process_groups), LinePrefix::plain("svc"));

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

        // Tear down: SIGKILL the group and reap the leftover leader.
        process_groups.kill_all();
        let _ = waitpid(Pid::from_raw(pgid), None);
    }

    /// No waiter runs for a detached child, so the test reaps the SIGKILLed leader
    /// directly (mirroring the existing
    /// `kill_all_kills_the_spawned_child_process_tree` reaper), after which the
    /// group is seen to be gone.
    #[test]
    fn kill_all_backstops_a_registered_detached_group() {
        let dir = TempDir::new().unwrap();
        let process_groups = ChildProcessGroups::new();
        let runner = ShellCommandRunner::new(Arc::clone(&process_groups), LinePrefix::plain("svc"));

        let outcome = runner.run_shell(&detached("echo $$ > pid; exec sleep 30"), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Launched);
        let pgid = wait_for_pgid(&dir.path().join("pid"));
        assert!(
            !group_gone(pgid),
            "the detached group is alive before kill_all"
        );

        process_groups.kill_all();
        let _ = waitpid(Pid::from_raw(pgid), None);
        assert!(
            group_gone(pgid),
            "the registered detached group must be gone after kill_all",
        );
    }

    /// A detached `sh` is attributed to the service whose body made it, so a graceful
    /// quit can stop that service last (ADR-0026, 2026-10-07); a run with no service to
    /// name marks nothing.
    #[test]
    fn a_detached_launch_marks_its_group_under_the_service() {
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
        let pgid = wait_for_pgid(&dir.path().join("pid2"));
        assert!(process_groups.keeps_detached_alive("bot"));
        assert!(!process_groups.keeps_detached_alive("other"));

        process_groups.kill_all();
        let _ = waitpid(Pid::from_raw(pgid), None);
        let _ = waitpid(Pid::from_raw(anonymous), None);
        assert!(!process_groups.keeps_detached_alive("bot"));
    }

    /// After reaping the terminated leader, the group is gone.
    #[test]
    fn explicit_pidfile_teardown_kills_the_detached_group() {
        let dir = TempDir::new().unwrap();
        let process_groups = ChildProcessGroups::new();
        let runner = ShellCommandRunner::new(Arc::clone(&process_groups), LinePrefix::plain("svc"));

        let outcome = runner.run_shell(&detached("echo $$ > pid; exec sleep 30"), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Launched);
        let pgid = wait_for_pgid(&dir.path().join("pid"));
        assert!(
            !group_gone(pgid),
            "the detached group is alive before teardown"
        );

        // The negative-pgid kill via the pidfile, on the awaited path — the exact
        // `cleanup{}` pattern the docs show.
        assert!(runner
            .run("kill -- -$(cat pid)", None, &ctx_in(&dir))
            .status
            .succeeded());
        let _ = waitpid(Pid::from_raw(pgid), None);
        assert!(
            group_gone(pgid),
            "explicit pidfile teardown must reap the detached group",
        );
    }

    // ---- `run_shell`: v2's `sh(...)` (lang-v2 §14.1) ----

    fn sh(cmd: &str) -> ShellRequest {
        ShellRequest {
            cmd: cmd.into(),
            cwd: None,
            timeout: None,
            capture: true,
            detached: false,
        }
    }

    /// A runner whose narration and child output both land in the returned sink.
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
        // Captured and streamed: the run log still has every line, and the result line.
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
            lines.iter().any(|(_, l)| l.contains("[ERR] sh: printf")),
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
    fn sh_cwd_changes_directory_inside_the_shell() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub dir ✓");
        std::fs::create_dir(&sub).unwrap();
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(
            &ShellRequest {
                cwd: Some(sub.clone()),
                ..sh("pwd; echo $#")
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, format!("{}\n0\n", sub.display()));

        // A dir the shell cannot enter fails the call before the command runs.
        let missing = dir.path().join("gone ✗");
        let outcome = runner.run_shell(
            &ShellRequest {
                cwd: Some(missing),
                ..sh("echo ran")
            },
            &ctx_in(&dir),
        );
        assert!(
            matches!(outcome.end, ShellEnd::Exited(code) if code != 0),
            "{outcome:?}"
        );
        assert_eq!(outcome.stdout, "");
        assert!(outcome.stderr.contains("gone ✗"), "{outcome:?}");
    }

    /// The daemon's own shape: narration rides a `RunFileTee` and child output its
    /// `file_sink`, both into one `run.log`. A child whose output ends without `\n`, in
    /// the value form (`sh(…)`) and the `$`-line form (`run`), still leaves its last line
    /// and the `[OK]` record after it on lines of their own. The capture keeps the
    /// child's bytes exactly, and the line count is unchanged.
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
        let after = |tail: &str| {
            let at = lines
                .iter()
                .position(|l| l.ends_with(tail))
                .unwrap_or_else(|| panic!("a line ends `{tail}`: {text}"));
            lines[at + 1]
        };
        assert!(
            after(&format!("[svc] [printf] {json}")).contains("[OK] sh: printf"),
            "{text}"
        );
        assert!(
            after("[svc] [printf] tail").contains("[OK] run_cmd: printf"),
            "{text}"
        );
    }

    /// The pid a command wrote to `file` in `dir`, which leads its own group.
    fn group_of(dir: &TempDir, file: &str) -> Pid {
        let pid = std::fs::read_to_string(dir.path().join(file)).unwrap();
        Pid::from_raw(pid.trim().parse().unwrap())
    }

    #[test]
    fn sh_timeout_terms_then_kills_the_group() {
        let dir = TempDir::new().unwrap();
        // A group that ignores SIGTERM is killed once the grace has passed.
        let grace = Duration::from_millis(300);
        let limit = Duration::from_millis(100);
        let (runner, captured) = recording_runner();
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
        let gone = killpg(group_of(&dir, "stubborn"), None::<Signal>);
        assert_eq!(
            gone,
            Err(nix::errno::Errno::ESRCH),
            "the whole group is gone"
        );
        assert!(captured
            .stream_texts()
            .iter()
            .any(|(_, l)| l.contains("[SIG] sh: trap") && l.contains("(timed out after 100ms)")),);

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
        let gone = killpg(group_of(&dir, "polite"), None::<Signal>);
        assert_eq!(gone, Err(nix::errno::Errno::ESRCH));
    }

    #[test]
    fn sh_detached_launches_without_waiting() {
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
        let outcome = runner.run_shell(
            &ShellRequest {
                detached: true,
                capture: true,
                ..sh("true")
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Launched);
        assert_eq!(outcome.stdout, "");
        assert!(captured
            .stream_texts()
            .iter()
            .any(|(_, l)| l.contains("[BG] sh: true")),);
    }

    /// `sh`'s list form: `items` as one argument each.
    fn argv(items: &[&str]) -> ShellRequest {
        ShellRequest {
            cmd: ShellCommand::Argv(items.iter().map(|item| item.to_string()).collect()),
            ..sh("")
        }
    }

    #[test]
    fn run_shell_argv_passes_each_item_as_one_argument() {
        let dir = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(
            &argv(&[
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
            ]),
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(
            outcome.stdout,
            "[a b]\n[$HOME]\n[;ls]\n[FOO=bar]\n[*]\n[日本 ✓]\n[line\ntwo]\n[]\n"
        );
    }

    #[test]
    fn run_shell_argv_looks_the_program_up_as_the_string_form_does() {
        // The first item is looked up by the same `/bin/sh`, its builtins included.
        let dir = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(&argv(&["echo", "built in"]), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, "built in\n");
        let outcome = runner.run_shell(&argv(&["exit", "4"]), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Exited(4));
    }

    #[test]
    fn run_shell_argv_missing_program_exits_127_not_found() {
        let dir = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(&argv(&["afkd-no-such-program", "x"]), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Exited(127));
        assert!(outcome.stderr.contains("not found"), "{outcome:?}");
        assert!(
            outcome.stderr.contains("afkd-no-such-program"),
            "{outcome:?}"
        );
    }

    #[test]
    fn run_shell_argv_not_executable_exits_126() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("plain.txt"), "echo hi\n").unwrap();
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(&argv(&["./plain.txt"]), &ctx_in(&dir));
        assert_eq!(outcome.end, ShellEnd::Exited(126));
    }

    #[test]
    fn run_shell_argv_with_cwd_shifts_the_dir_away() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub dir ✓");
        std::fs::create_dir(&sub).unwrap();
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(
            &ShellRequest {
                cwd: Some(sub.clone()),
                ..argv(&["sh", "-c", "pwd; printf '%s|' \"$@\"", "inner", "$1", "x y"])
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, format!("{}\n$1|x y|", sub.display()));
    }

    #[test]
    fn run_shell_argv_sees_the_context_env() {
        let dir = TempDir::new().unwrap();
        let mut ctx = ctx_in(&dir);
        ctx.extra_env
            .insert("AFKD_ARGV_TEST".into(), "v ü; $x".into());
        let (runner, _) = recording_runner();
        let outcome = runner.run_shell(&argv(&["printenv", "AFKD_ARGV_TEST"]), &ctx);
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, "v ü; $x\n");
    }

    #[test]
    fn run_shell_argv_without_capture_keeps_nothing() {
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
        let outcome = runner.run_shell(
            &ShellRequest {
                capture: false,
                ..argv(&["printf", "%s\n", "kept in the log 日本"])
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Exited(0));
        assert_eq!(outcome.stdout, "");
        assert_eq!(outcome.out, OutSize::Lines(1));
        assert!(captured
            .stream_texts()
            .iter()
            .any(|(s, l)| *s == LogStream::Stdout && l.contains("kept in the log 日本")));
    }

    #[test]
    fn run_shell_argv_times_out_like_the_string_form() {
        let dir = TempDir::new().unwrap();
        let (runner, _) = recording_runner();
        let runner = runner.with_kill_grace(Duration::from_millis(300));
        let started = Instant::now();
        let outcome = runner.run_shell(
            &ShellRequest {
                timeout: Some(Duration::from_millis(200)),
                ..argv(&["sleep", "30"])
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn run_shell_argv_detached_launches() {
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
        let outcome = runner.run_shell(
            &ShellRequest {
                detached: true,
                ..argv(&["touch", "marker ✓; echo $x"])
            },
            &ctx_in(&dir),
        );
        assert_eq!(outcome.end, ShellEnd::Launched);
        let marker = dir.path().join("marker ✓; echo $x");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !marker.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.exists(), "the detached child made the one file");
        assert!(captured
            .stream_texts()
            .iter()
            .any(|(_, l)| l.contains("[BG] sh: touch 'marker ✓; echo $x'")));
    }

    #[test]
    fn run_shell_argv_narrates_its_quoted_label() {
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
        runner.run_shell(
            &argv(&["printf", "[%s]\n", "a b", "$HOME", ";ls"]),
            &ctx_in(&dir),
        );
        let lines = captured.stream_texts();
        for text in [
            "[RUN] sh: printf '[%s]\n' 'a b' '$HOME' ';ls'",
            "[OK] sh: printf '[%s]\n' 'a b' '$HOME' ';ls'",
        ] {
            assert!(
                lines.iter().any(|(_, l)| l.contains(text)),
                "{text}: {lines:?}"
            );
        }
    }

    #[test]
    fn a_list_forms_label_runs_as_the_same_command() {
        // The run tree and the run log show a list as its quoted command line: given back
        // to the string form, that line does exactly what the list did.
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
    }

    #[test]
    fn run_with_a_timeout_stops_the_group_and_reports_timed_out() {
        // A `$` statement's bound: the same watchdog `sh` has, its status saying so.
        let dir = TempDir::new().unwrap();
        let (runner, captured) = recording_runner();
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
        let gone = killpg(group_of(&dir, "slow"), None::<Signal>);
        assert_eq!(gone, Err(nix::errno::Errno::ESRCH));
        assert!(captured
            .stream_texts()
            .iter()
            .any(|(_, l)| l.contains("[SIG] run_cmd: echo") && l.contains("timed out after")));
        // Within its bound, a run ends as it would with none.
        let outcome = runner.run("exit 3", Some(Duration::from_secs(30)), &ctx_in(&dir));
        assert!(!outcome.status.was_timed_out());
        assert!(!outcome.status.succeeded());
    }

    #[test]
    fn a_timeout_narrates_the_limit() {
        let (tag, text) = result_narration(
            "sh",
            "cargo test",
            &Exit::TimedOut(Duration::from_secs(600)),
            Duration::from_secs(600),
        );
        assert_eq!(tag, "SIG");
        assert_eq!(text, "sh: cargo test (timed out after 10m0s)");
    }
}
