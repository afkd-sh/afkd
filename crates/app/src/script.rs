//! A script run (reference §18): a `.afk` file with a `main` proc, run once in the
//! foreground with no daemon. Its `main` runs through the daemon's own runner as one
//! caller-prepared run, its arguments the run's payload, under a fresh scratch dir in the
//! temp dir. Its commands write to the terminal as they would from a shell, so stdout holds
//! only what the script prints. afkd narrates on stderr only what went wrong, a failed or
//! refused call, unless the run is verbose (`-v`): then every step and an agent's live
//! output are narrated there too, as the daemon's console or its JSON records write them.
//! `io.read_line` reads the terminal's stdin, and `io.print`, `io.println` and `io.eprintln`
//! write to it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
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
use afkd_engine::log::{stdio_sink, CapturedOutput, JsonSink, LogSink, LogStream, StampingSink};
use afkd_engine::logclock::LogClock;
use afkd_engine::narrate::NarrationLevel;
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

/// What a script run writes on stderr beside the script's own output: which narration lines,
/// and in which form.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScriptOutput {
    /// Whether every step and an agent's live output are narrated (`-v`), or only what went
    /// wrong.
    pub verbose: bool,
    /// The form of each narration line: the console's, or one JSON record per line.
    pub format: LogFormat,
}

/// Runs the script `config`, loaded from `path`, once with `args`, in the process's current
/// directory, narrating on stderr as `output` says. An interrupt stops it as a service stop
/// does: the running step's groups are signalled and its `with` scopes tear down. Its daemon
/// calls go out through `dialer`.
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
    let (router, _requirements) = build_worker_router(providers, &agents, &groups)?;
    let sandboxes = checked_sandbox_registry(config)?;
    // `.` still names it for every spawn when it cannot be read back.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let clock = Arc::new(SystemLogClock::new());
    let scratch = mint_scratch(&std::env::temp_dir(), &stem, clock.as_ref());
    let token = RunToken::new(
        scratch
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );

    // Every narration line goes to stderr, since stdout is the script's own. A JSON record
    // names the script in its `service` field, so its message carries no `[name]` label, as
    // the daemon's records do; an agent's live text keeps its origin in the `stream` field.
    let (prefix, narration, live): (LinePrefix, Arc<dyn LogSink>, Arc<dyn LogSink>) =
        match output.format {
            LogFormat::Console => {
                let narration: Arc<dyn LogSink> = Arc::new(StampingSink::new(clock, stdio_sink()));
                // The workers stream an agent's text on stdout.
                let live = Arc::new(ToStderr(Arc::clone(&narration)));
                (LinePrefix::plain(&stem), narration, live)
            }
            LogFormat::Json => {
                let narration: Arc<dyn LogSink> = Arc::new(JsonSink::with_sink(
                    &stem,
                    clock,
                    Arc::new(ToStderr(stdio_sink())),
                ));
                (LinePrefix::empty(), Arc::clone(&narration), narration)
            }
        };
    let level = if output.verbose {
        NarrationLevel::Every
    } else {
        NarrationLevel::Failures
    };
    let channel = |sink: Arc<dyn LogSink>| CapturedOutput {
        sink,
        prefix: Arc::from(prefix.as_bytes()),
        // The interpreter stamps each send's own node onto the clone it hands over.
        node: None,
        level,
    };
    let provider_settings = ProviderSettings::new(factories::provider_settings(providers, config));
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
    .with_sink(Arc::clone(&narration))
    .with_output_sink(Arc::new(TerminalSink))
    .with_untagged_output()
    // An agent's live output is narration: streamed with `-v`, and drained unseen without,
    // where an agent that does not finish still says why on stderr.
    .with_worker_capture(output.verbose.then(|| channel(live)))
    .with_narration(Some(channel(narration)))
    .with_worktree_namespace(&stem)
    .with_secrets(config.secrets.clone());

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

    #[test]
    fn to_stderr_rewrites_only_the_stream() {
        // An agent's live text arrives on stdout, wide and tagged with its send's node;
        // it must reach the narration on stderr with its bytes and node unchanged.
        let inner = RecordingSink::shared();
        let sink = ToStderr(Arc::clone(&inner) as Arc<dyn LogSink>);
        sink.write_line(LogStream::Stdout, "[s] ✓ 日本\n".as_bytes());
        sink.write_line_tagged(LogStream::Stdout, b"[s] a\n", Some(7));
        sink.write_line(LogStream::Stderr, b"[s] [RUN] $: true\n");
        assert_eq!(
            inner.lines(),
            [
                (LogStream::Stderr, "[s] ✓ 日本\n".as_bytes().to_vec()),
                (LogStream::Stderr, b"[s] a\n".to_vec()),
                (LogStream::Stderr, b"[s] [RUN] $: true\n".to_vec()),
            ]
        );
        let nodes: Vec<Option<u64>> = inner.tagged().into_iter().map(|(node, _)| node).collect();
        assert_eq!(nodes, [None, Some(7), None]);
    }

    #[test]
    fn read_line_from_strips_one_line_ending_and_reads_no_further() {
        // A lone `\r` inside a line is kept, an empty line is `""`, and a last line with
        // no newline is a line before the end of input.
        let mut input = io::Cursor::new("a\r\nb\n\n日本 ✓\rmid\nlast".as_bytes());
        assert_eq!(read_line_from(&mut input).as_deref(), Some("a"));
        assert_eq!(input.position(), 3, "nothing past the line is taken");
        for want in ["b", "", "日本 ✓\rmid", "last"] {
            assert_eq!(read_line_from(&mut input).as_deref(), Some(want));
        }
        assert_eq!(read_line_from(&mut input), None);
        assert_eq!(read_line_from(&mut input), None);
    }

    #[test]
    fn read_line_from_replaces_bytes_that_are_not_utf8() {
        let mut input = io::Cursor::new(b"ok\xff\n".as_slice());
        assert_eq!(read_line_from(&mut input).as_deref(), Some("ok\u{fffd}"));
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
