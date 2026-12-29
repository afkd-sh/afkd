//! A script run (reference §18): a `.afk` file with a `main` proc, run once in the
//! foreground with no daemon. Its `main` runs through the daemon's own runner as one
//! caller-prepared run, its arguments the run's payload, under a fresh scratch dir in the
//! temp dir. Its commands write to the terminal as they would from a shell, so stdout holds
//! only what the script prints. afkd narrates on stderr as a tree of indented lines only what
//! went wrong, a failed step with the lines above it, unless the run is verbose (`-v`): then
//! every step and an agent's raw lines are narrated there too, unstamped on a terminal, or as
//! the JSON records the daemon writes.
//! `io.read_line` reads the terminal's stdin, and `io.print`, `io.println` and `io.eprintln`
//! write to it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::daemoncall::{DaemonDialer, DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::eval::RUN_STACK;
use afkd_engine::interrupt::SignalSource;
use afkd_engine::log::{stdio_sink, CapturedOutput, JsonSink, LogSink, LogStream};
use afkd_engine::logclock::LogClock;
use afkd_engine::narrate::{Level, Narration};
use afkd_engine::payload::Payload;
use afkd_engine::process::ProcessGroups;
use afkd_engine::report::{ReportHandle, Reporter};
use afkd_engine::run_id::{run_id, RunKind};
use afkd_engine::signal::Signal;
use afkd_engine::step::{Body, StepsRunner};
use afkd_engine::sync::{lock, StopToken};
use afkd_lang::{Config, ConfigError};
use afkd_system::fs::dispose_run_dir;
use afkd_system::service::ScratchPolicy;
use afkd_system::{
    ChildProcessGroups, LinePrefix, ServiceDef, ServiceRunner, SignalListener, SystemLogClock,
};

use crate::factories::{self, build_worker_router, ProviderRegistry};
use crate::{bwrap_available, checked_sandbox_registry, resolved_agents, skill_prep_at, LogFormat};
use afkd_plugin_host::plugincall::{PluginCallAdapter, ProviderSettings};

/// The temp-dir leaf a script's scratch dirs live under, one dir per script by its stem.
const TEMP_SCRIPTS_SUBDIR: &str = "afkd/scripts";

/// How long an interrupted script's children have between SIGTERM and SIGKILL, as a
/// cancelled `parallel` branch's.
const SCRIPT_STOP_GRACE: Duration = Duration::from_secs(10);

/// How a script run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptEnd {
    /// `main` returned; its scratch dir is gone.
    Succeeded,
    /// The run failed with `reason`; its scratch dir is kept at `kept`.
    Failed {
        /// The located reason, as the run's fault reads.
        reason: String,
        /// The scratch dir, kept for a look.
        kept: PathBuf,
    },
    /// An interrupt stopped the run; its scratch dir is kept at `kept`.
    Interrupted {
        /// The scratch dir, kept for a look.
        kept: PathBuf,
    },
}

/// What a script run writes on stderr beside the script's own output: which steps, and in
/// which form.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScriptOutput {
    /// Whether every step and an agent's raw lines are narrated (`-v`), or only the steps
    /// that went wrong.
    pub verbose: bool,
    /// The form of each narration line: the console's, or one JSON record per line.
    pub format: LogFormat,
}

/// Runs the script `config`, loaded from `path`, once with `args`, in the process's current
/// directory, narrating on stderr as `output` says. An interrupt stops it as a service stop
/// does: the running step's groups are signalled and its `with` scopes tear down. Its daemon
/// calls go out through `dialer`.
///
/// A script's groups have no systemd scopes, on purpose: a scope would put every command
/// under the default memory ceiling, cost several `busctl` calls and a holder process per
/// `$` line, and tie a `detached=true` process to the terminal's unit. So a command's end
/// stops its process group only, and a process that left the group lives on.
///
/// # Errors
///
/// `Err` is a wiring fault found before the run began, which leaves nothing behind.
pub fn run_script(
    config: &Config,
    path: &Path,
    args: Vec<String>,
    output: ScriptOutput,
    providers: &ProviderRegistry,
    dialer: Arc<dyn DaemonDialer>,
) -> Result<ScriptEnd, ConfigError> {
    let groups = if bwrap_available() {
        ChildProcessGroups::with_confiner(crate::confinement::bwrap_confiner())
    } else {
        // A sandboxed spawn then fails closed at the chokepoint.
        ChildProcessGroups::new()
    };
    let agents = resolved_agents(config);
    // Before the router, which holds it: the plugins the script imports are the ones its jailed
    // bodies may call.
    let provider_settings = ProviderSettings::with_imports(
        factories::provider_settings(providers, config),
        factories::plugin_imports(config),
    );
    let (router, _requirements) =
        build_worker_router(providers, &agents, &groups, &provider_settings)?;
    let sandboxes = checked_sandbox_registry(config)?;
    // `.` still names it for every spawn when it cannot be read back.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let stem = path
        .file_stem()
        .map_or_default(|stem| stem.to_string_lossy().into_owned());
    let clock = Arc::new(SystemLogClock::new());
    let scratch = mint_scratch(&std::env::temp_dir(), &stem, clock.as_ref());
    let token = RunToken::new(
        scratch
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned()),
    );

    // Everything afkd writes goes to stderr, since stdout is the script's own: the tree of the
    // run's steps and an agent's raw lines. On a terminal they carry no stamp and no tag,
    // as a shell's would not, and the tree is cut at the terminal's width. A JSON record names
    // the script in its `service` field, so its message carries no `[name]` label, as the
    // daemon's records do, and the tree line is its message; an agent's live text keeps its
    // origin in the `stream` field.
    let (prefix, sink, width): (LinePrefix, Arc<dyn LogSink>, usize) = match output.format {
        LogFormat::Console => {
            // The workers stream an agent's text on stdout.
            let sink: Arc<dyn LogSink> = Arc::new(ToStderr(stdio_sink()));
            (
                LinePrefix::plain(&stem),
                sink,
                terminal_columns(&io::stderr()).unwrap_or(JSON_WIDTH),
            )
        }
        LogFormat::Json => {
            let sink: Arc<dyn LogSink> = Arc::new(JsonSink::with_sink(
                &stem,
                clock,
                Arc::new(ToStderr(stdio_sink())),
            ));
            (LinePrefix::empty(), sink, JSON_WIDTH)
        }
    };
    let narration = Narration {
        sink: Arc::clone(&sink),
        prefix: Arc::from(&b""[..]),
        level: if output.verbose {
            Level::Every
        } else {
            Level::Failures
        },
        width,
    };
    let live = CapturedOutput {
        sink: Arc::clone(&sink),
        prefix: Arc::from(prefix.as_bytes()),
        // The interpreter stamps each send's own node onto the clone it hands over.
        node: None,
    };
    let runner = ServiceRunner::new(
        router,
        Arc::clone(&groups),
        &cwd,
        ServiceDef {
            on_trigger: Body::new(config.main.clone()),
            workflows: config.workflows.clone(),
            agents,
            env: Vec::new(),
        },
        ScratchPolicy::CallerPrepared,
        prefix.clone(),
    )
    .with_sandboxes(sandboxes)
    .with_skill_prep(skill_prep_at(&cwd, providers))
    .with_plugin_calls(Arc::new(PluginCallAdapter::new(
        &providers.plugins,
        provider_settings,
        Arc::clone(&groups),
    )))
    .with_sink(sink)
    .with_output_sink(Arc::new(TerminalSink))
    .with_untagged_output()
    // An agent's raw lines are streamed with `-v`, and drained unseen without, where an agent
    // that does not finish still says why in the tree.
    .with_worker_capture(output.verbose.then_some(live))
    .with_narration(Some(narration))
    .with_worktree_namespace(&stem)
    .with_secrets(config.secrets.clone())
    // A jail's body runs in a confined `afkd jail-eval` process, as a daemon's does.
    .with_process_jails(crate::confinement::bwrap_path());

    let stop = StopToken::new();
    let interrupted = Arc::new(AtomicBool::new(false));
    watch_interrupts(&groups, token.as_str(), &stop, &interrupted);
    let base = RunContext::new(&cwd, &scratch, token)
        .with_payload(Payload::Args(args))
        .with_report(ReportHandle::new(
            Arc::new(ScriptReporter { dialer }),
            &stem,
        ))
        .with_stop(stop);
    // The run gets a thread of its own, whose stack holds every call the evaluator allows.
    let outcome = thread::scope(|scope| {
        let run = thread::Builder::new()
            .name("afkd-script-run".into())
            .stack_size(RUN_STACK)
            .spawn_scoped(scope, || runner.run_once_facts(&base).outcome);
        match run.map(thread::ScopedJoinHandle::join) {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(panicked)) => panic::resume_unwind(panicked),
            Err(err) => Signal::Fault(format!("cannot start the run: {err}")),
        }
    });

    let interrupted = interrupted.load(Ordering::SeqCst);
    let end = match outcome {
        _ if interrupted => ScriptEnd::Interrupted { kept: scratch },
        Signal::Proceed | Signal::Break => ScriptEnd::Succeeded,
        Signal::Fault(reason) => ScriptEnd::Failed {
            reason,
            kept: scratch,
        },
    };
    if end == ScriptEnd::Succeeded {
        dispose_run_dir(&base.scratch_dir, None, true);
    }
    Ok(end)
}

/// Creates a fresh scratch dir for a run of the script `stem`,
/// `<temp>/afkd/scripts/<stem>/<run id>`, the id minted as a keyless run's. Claimed with
/// `create_dir`, so two runs in one second never share one. A dir that cannot be made
/// surfaces later as a missing-file fault in a step, as a service's does.
fn mint_scratch(temp: &Path, stem: &str, clock: &dyn LogClock) -> PathBuf {
    let base = temp.join(TEMP_SCRIPTS_SUBDIR).join(stem);
    let _ = std::fs::create_dir_all(&base);
    loop {
        let id = run_id(clock.now_local(), &RunKind::Interval, |candidate| {
            base.join(candidate).exists()
        });
        let dir = base.join(id);
        match std::fs::create_dir(&dir) {
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            _ => return dir,
        }
    }
}

/// Stops the run under `token` on SIGINT or SIGTERM: the first cancels `stop`, so the
/// evaluator ends the run at its next statement and its `with` scopes tear down, and
/// signals the run's groups with a grace; a second kills them at once. SIGHUP keeps its
/// default.
fn watch_interrupts(
    groups: &Arc<ChildProcessGroups>,
    token: &str,
    stop: &StopToken,
    interrupted: &Arc<AtomicBool>,
) {
    let Ok(listener) = SignalListener::install_interrupts() else {
        return;
    };
    let (groups, token, stop, interrupted) = (
        Arc::clone(groups),
        token.to_owned(),
        stop.clone(),
        Arc::clone(interrupted),
    );
    let _ = thread::Builder::new()
        .name("afkd-script-signals".into())
        .spawn(move || {
            listener.next_interrupt();
            interrupted.store(true, Ordering::SeqCst);
            stop.stop();
            let terminating = {
                let (groups, token) = (Arc::clone(&groups), token.clone());
                thread::spawn(move || groups.terminate_group(&token, SCRIPT_STOP_GRACE))
            };
            listener.next_interrupt();
            groups.kill_group_now(&token);
            let _ = terminating.join();
        });
}

/// The terminal a script runs in: each line verbatim to the real stdout or stderr by its
/// stream, as the command wrote it, and flushed, so a prompt without a newline shows. It
/// says whether a line was written, so `io.print` can end the script once stdout is gone.
struct TerminalSink;

impl LogSink for TerminalSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        // A write error is ignored: a closed terminal must never fault a run.
        let _ = self.try_write_line_tagged(stream, line, None);
    }

    fn try_write_line_tagged(
        &self,
        stream: LogStream,
        line: &[u8],
        _: Option<u64>,
    ) -> io::Result<()> {
        match stream {
            LogStream::Stdout => {
                let mut out = io::stdout().lock();
                out.write_all(line).and_then(|()| out.flush())
            }
            LogStream::Stderr => io::stderr().lock().write_all(line),
        }
    }
}

/// The width a line is cut at when stderr is no terminal, or one that will not say how wide it
/// is, and in a JSON record.
const JSON_WIDTH: usize = 120;

/// The width of `stream`'s terminal in columns, or `None` when it is not a terminal or the
/// terminal will not say.
#[must_use]
pub fn terminal_columns(stream: &impl AsFd) -> Option<usize> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `TIOCGWINSZ` only writes a `winsize` into the one handed to it, which lives for
    // the whole call, and takes the fd of the stream passed in by value; on a descriptor that is
    // no terminal it fails without touching memory.
    let asked = unsafe { libc::ioctl(stream.as_fd().as_raw_fd(), libc::TIOCGWINSZ, &raw mut size) };
    (asked == 0 && size.ws_col > 0).then(|| usize::from(size.ws_col))
}

/// A sink that writes every record to its inner sink on stderr, bytes and node unchanged.
struct ToStderr(Arc<dyn LogSink>);

impl LogSink for ToStderr {
    fn write_line(&self, _stream: LogStream, line: &[u8]) {
        self.0.write_line(LogStream::Stderr, line);
    }

    fn write_line_tagged(&self, _stream: LogStream, line: &[u8], node: Option<u64>) {
        self.0.write_line_tagged(LogStream::Stderr, line, node);
    }
}

/// How often a script waiting on its user's line looks at its stop.
const STDIN_STOP_POLL: Duration = Duration::from_millis(50);

/// Held while one `io.read_line` shows its prompt and reads its line, so two `parallel`
/// branches asking at once never interleave their bytes.
static STDIN: Mutex<()> = Mutex::new(());

/// The observer of a script's run: there is no daemon in the process, so its daemon calls
/// ask the local one over its control socket, through the clients the CLI's own verbs use.
struct ScriptReporter {
    /// What sends the script's daemon calls.
    dialer: Arc<dyn DaemonDialer>,
}

impl Reporter for ScriptReporter {
    fn service_armed(&self, _: &str) {}
    fn service_paused(&self, _: &str, _: bool) {}
    fn service_stopping(&self, _: &str) {}
    fn run_started(&self, _: &str) {}
    fn step_entered(&self, _: &str, _: &str) {}
    fn run_ok(&self, _: &str, _: Duration) {}
    fn run_failed(&self, _: &str, _: &str, _: Duration) {}
    fn run_parked(&self, _: &str, _: Duration) {}
    fn agent_finished(&self, _: &str, _: Option<u32>, _: Option<u64>, _: Option<f64>) {}
    fn service_error(&self, _: &str, _: &str) {}
    fn service_crashed(&self, _: &str, _: &str) {}

    fn quit_requested(&self, _: &str) -> Result<(), String> {
        self.dialer.quit_local()
    }

    fn reload_requested(&self, _: &str) -> Result<(), String> {
        self.dialer.reload_local()
    }

    fn daemon_call(
        &self,
        _: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.dialer.call(target, request, stop)
    }

    /// Shows `prompt` on stderr and reads one line of stdin, terminal or pipe, on a thread
    /// of its own, so an interrupt ends the wait: the run then stops at its next statement,
    /// and the thread is left blocked in its read until the process exits.
    fn read_line(&self, _: &str, prompt: &str, stop: &StopToken) -> Option<String> {
        if stop.is_stopped() {
            return None;
        }
        // A dup of fd 0, read unbuffered, so a later `$` line sees the rest of stdin.
        let mut stdin = File::from(io::stdin().as_fd().try_clone_to_owned().ok()?);
        let prompt = prompt.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("afkd-script-stdin".into())
            .spawn(move || {
                let _held = lock(&STDIN);
                // A write error is ignored, as the terminal sink's.
                let mut err = io::stderr().lock();
                let _ = err.write_all(prompt.as_bytes()).and_then(|()| err.flush());
                drop(err);
                let _ = tx.send(read_line_from(&mut stdin));
            })
            .ok()?;
        loop {
            match rx.recv_timeout(STDIN_STOP_POLL) {
                Ok(line) => return line,
                Err(RecvTimeoutError::Timeout) if !stop.is_stopped() => {}
                Err(_) => return None,
            }
        }
    }
}

/// One line of `reader` without its `\n` or `\r\n`, read a byte at a time so nothing past
/// it is taken; bytes that are not UTF-8 read as U+FFFD. `None` at end of input, which a
/// read error is too; a last line with no newline is still a line.
fn read_line_from(mut reader: impl Read) -> Option<String> {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) if byte[0] == b'\n' => {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Some(String::from_utf8_lossy(&line).into_owned());
            }
            Ok(_) => line.push(byte[0]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    (!line.is_empty()).then(|| String::from_utf8_lossy(&line).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::testutil::RecordingSink;
    use std::io::IsTerminal as _;

    #[test]
    fn to_stderr_rewrites_only_the_stream() {
        // An agent's raw live line arrives on stdout, wide and tagged with its send's node, and
        // a tree line on stderr; both must reach stderr with their bytes and node unchanged.
        let inner = RecordingSink::shared();
        let sink = ToStderr(Arc::clone(&inner) as Arc<dyn LogSink>);
        sink.write_line(LogStream::Stdout, "[s] [ag] ✓ 日本\n".as_bytes());
        sink.write_line_tagged(LogStream::Stdout, b"[s] [ag] a\n", Some(7));
        sink.write_line(LogStream::Stderr, b"  $ true\n");
        assert_eq!(
            inner.lines(),
            [
                (LogStream::Stderr, "[s] [ag] ✓ 日本\n".as_bytes().to_vec()),
                (LogStream::Stderr, b"[s] [ag] a\n".to_vec()),
                (LogStream::Stderr, b"  $ true\n".to_vec()),
            ]
        );
        let nodes: Vec<Option<u64>> = inner.tagged().into_iter().map(|(node, _)| node).collect();
        assert_eq!(nodes, [None, Some(7), None]);
    }

    #[test]
    fn a_streams_terminal_columns_are_none_off_a_terminal() {
        // The test's stderr is a pipe under the gate and a terminal in a shell.
        let columns = terminal_columns(&io::stderr());
        if io::stderr().is_terminal() {
            assert!(columns.is_some_and(|w| w > 0), "{columns:?}");
        } else {
            assert_eq!(columns, None);
        }
    }

    #[test]
    fn read_line_from_strips_one_line_ending_and_reads_no_further() {
        // A lone `\r` inside a line is kept, an empty line is `""`, and a last line with
        // no newline is a line before the end of input. A byte that is not UTF-8 reads
        // as U+FFFD.
        let mut input =
            io::Cursor::new(["a\r\nb\n\n日本 ✓\rmid\n".as_bytes(), b"ok\xff\n", b"last"].concat());
        assert_eq!(read_line_from(&mut input).as_deref(), Some("a"));
        assert_eq!(input.position(), 3, "nothing past the line is taken");
        for want in ["b", "", "日本 ✓\rmid", "ok\u{fffd}", "last"] {
            assert_eq!(read_line_from(&mut input).as_deref(), Some(want));
        }
        assert_eq!(read_line_from(&mut input), None);
        assert_eq!(read_line_from(&mut input), None);
    }

    #[test]
    fn a_scratch_dir_is_claimed_fresh_under_the_scripts_stem() {
        // Two runs of one script in the same second get two dirs, both under its stem.
        let temp = tempfile::tempdir().unwrap();
        let clock = SystemLogClock::new();
        let first = mint_scratch(temp.path(), "do_something", &clock);
        let second = mint_scratch(temp.path(), "do_something", &clock);
        assert_ne!(first, second);
        for dir in [&first, &second] {
            assert!(dir.is_dir(), "{dir:?}");
            assert_eq!(
                dir.parent(),
                Some(temp.path().join("afkd/scripts/do_something").as_path())
            );
        }
    }
}
