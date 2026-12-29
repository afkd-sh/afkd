//! The vendor-blind half of an agent-CLI launch, shared by every worker provider: spawn
//! the child through the one chokepoint (ADR-0008 §7), feed its stdin, drain both pipes,
//! and end it with all it started. The provider keeps everything that names
//! its CLI — the argv, the stdout event decoding, the classification — and hands the
//! stdout drain in as a closure.

use std::io::{BufRead, BufReader};
use std::sync::Arc;
use std::thread;

use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::worker::{WorkerError, WorkerTask};

use crate::piped::ChildInput;
use crate::prefix::{drain_capturing, emit_line, source_prefix, Capture};
use crate::subprocess::{ChildProcessGroups, SpawnSpec};

/// What one agent-CLI launch drained: the raw stdout bytes and the stderr, lossily
/// decoded.
#[derive(Debug)]
pub struct Drained {
    /// The child's untouched stdout bytes, as the provider's drain accumulated them.
    pub stdout: Vec<u8>,
    /// The child's whole stderr: diagnostics, and any error marker a worker reads it for.
    pub stderr: String,
}

/// The bytes Linux takes in one command line argument, its terminating NUL included: the
/// kernel's `MAX_ARG_STRLEN` with 4 KiB pages, the smallest it has.
const MAX_ARGUMENT_BYTES: usize = 128 * 1024;

/// Whether `text` can be passed to a child as one command line argument on every Linux
/// system. A longer text has to reach the child another way, such as over stdin.
#[must_use]
pub fn fits_one_argument(text: &str) -> bool {
    // Strictly below, since the kernel counts the NUL.
    text.len() < MAX_ARGUMENT_BYTES
}

/// Launches `spec` for `task` through `groups` and blocks until the child is reaped.
/// `feed_stdin`, when stdin is piped, runs on its own thread; `drain_stdout` reads stdout
/// on a drain thread and returns the bytes it kept, while stderr drains concurrently.
/// What the child leaves behind is stopped once it has ended, its output read for at most
/// [`DRAIN_GRACE`](crate::piped::DRAIN_GRACE) more. A panicked `drain_stdout` gives empty
/// output; the group is deregistered on every path after a successful spawn. A child its
/// cgroup ceiling killed says so in the run's log, under the agent's stderr tag.
///
/// # Errors
///
/// [`WorkerError::Prepare`] when the child could not be spawned, with the system's reason,
/// which the daemon's log gets too.
pub fn launch<D>(
    groups: &ChildProcessGroups,
    task: &WorkerTask,
    spec: &SpawnSpec,
    feed_stdin: Option<Box<dyn FnOnce(ChildInput) + Send>>,
    drain_stdout: D,
) -> Result<Drained, WorkerError>
where
    D: FnOnce(&mut dyn BufRead, Option<(&dyn LogSink, &[u8])>) -> Vec<u8> + Send + 'static,
{
    // The engine owns the deadline that may stop this group; registering it at the
    // chokepoint is what lets that stop reach it.
    let mut child = match groups.spawn_piped(&task.run_token, spec, &task.sandbox) {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "afkd: could not launch worker for agent '{}': {err}",
                task.agent_name
            );
            return Err(WorkerError::Prepare(format!(
                "could not launch {}: {err}",
                task.worker_kind
            )));
        }
    };

    // Drain stderr concurrently with stdout: a child blocked writing to an unread pipe
    // would never reach stdout EOF, wedging both drains.
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    // The feeder must close stdin for the child to exit.
    let feeder = feed_stdin
        .zip(child.take_stdin())
        .map(|(feed, stdin)| thread::spawn(move || feed(stdin)));
    let capture = |stream| {
        task.log_capture.as_ref().map(|c| {
            (
                Arc::clone(&c.sink),
                source_prefix(c.prefix.as_ref(), &task.agent_name, stream),
            )
        })
    };
    let (out_capture, err_capture) = (capture(LogStream::Stdout), capture(LogStream::Stderr));
    let drains = thread::spawn(move || {
        let stderr_drain = thread::spawn(move || match stderr {
            Some(err) => {
                drain_capturing(
                    BufReader::new(err),
                    err_capture
                        .as_ref()
                        .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                    LogStream::Stderr,
                    None,
                    Capture::All,
                )
                .1
            }
            None => Vec::new(),
        });
        let out_sink = out_capture
            .as_ref()
            .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice()));
        // A missing stdout reads as an empty one, so the drain still sees its EOF.
        let stdout = match stdout {
            Some(out) => drain_stdout(&mut BufReader::new(out), out_sink),
            None => drain_stdout(&mut std::io::empty(), out_sink),
        };
        let stderr = stderr_drain.join().unwrap_or_default();
        (stdout, stderr)
    });

    // The engine bounds this against the deadline and stops the group on expiry, which
    // ends the child, and the drains soon after it.
    let _ = child.wait_exit();
    let (stdout, stderr) = drains.join().unwrap_or_default();
    let (_, oom) = groups.end(child);
    // The feeder's writes fail once the child has ended, even while a process that `end` could
    // not stop holds the pipe, so this does not wait on one.
    if let Some(feeder) = feeder {
        let _ = feeder.join();
    }
    if let (Some(oom), Some((sink, prefix))) = (oom, capture(LogStream::Stderr)) {
        let line = format!("{}\n", oom.describe());
        emit_line(sink.as_ref(), &prefix, LogStream::Stderr, line.as_bytes());
    }
    Ok(Drained {
        stdout,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Frames each of an event's `rendered` lines onto `sink` with the source-tagged
/// `prefix`, one record per physical line, a `\r` counting as a break. CRLF is normalized
/// before a lone CR, so a pair does not synthesize an empty line.
pub fn emit_rendered(sink: &dyn LogSink, prefix: &[u8], rendered: &[String]) {
    for line in rendered {
        let normalized = line.replace("\r\n", "\n").replace('\r', "\n");
        for physical in normalized.split('\n') {
            let mut framed = Vec::with_capacity(physical.len() + 1);
            framed.extend_from_slice(physical.as_bytes());
            framed.push(b'\n');
            emit_line(sink, prefix, LogStream::Stdout, &framed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroup::{fake, Ceiling, MemoryCeilings};
    use afkd_engine::log::CapturedOutput;
    use afkd_engine::testutil::RecordingSink;
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use std::io::{ErrorKind, Write as _};
    use std::time::{Duration, Instant};

    /// Launches `spec` for a `claude` task, keeping its stdout.
    fn launch_claude(spec: &SpawnSpec) -> Result<Drained, WorkerError> {
        let task = WorkerTask::new("レビュアー", "claude", "review the diff", "/");
        launch(&ChildProcessGroups::new(), &task, spec, None, |out, _| {
            let mut kept = Vec::new();
            let _ = out.read_to_end(&mut kept);
            kept
        })
    }

    /// The longest text that fits one argument launches as one, and one byte more does not
    /// fit. The measure is bytes, not characters.
    #[test]
    fn the_longest_fitting_argument_launches_and_one_byte_more_does_not_fit() {
        let longest = "a".repeat(128 * 1024 - 1);
        assert!(fits_one_argument(&longest));
        assert!(!fits_one_argument(&format!("{longest}a")));
        // 65536 characters of two bytes each.
        assert!(!fits_one_argument(&"é".repeat(64 * 1024)));
        let spec = SpawnSpec::new("true")
            .arg(longest)
            .stdio(crate::subprocess::SpawnStdio::PipedCapture);
        launch_claude(&spec).expect("launched");
    }

    /// A launch the system refuses is an error naming the CLI, with the system's words.
    #[test]
    fn a_refused_launch_says_why() {
        let cases = [
            // Over the cap at any page size.
            (
                SpawnSpec::new("true").arg("a".repeat(3 * 1024 * 1024)),
                std::io::Error::from_raw_os_error(libc::E2BIG),
            ),
            (
                SpawnSpec::new("/nonexistent/claude"),
                std::io::Error::from_raw_os_error(libc::ENOENT),
            ),
        ];
        for (spec, system) in cases {
            let spec = spec.stdio(crate::subprocess::SpawnStdio::PipedCapture);
            let Err(err) = launch_claude(&spec) else {
                panic!("the launch is refused: {system}");
            };
            let err = err.to_string();
            assert!(err.contains("could not launch claude: "), "{err}");
            assert!(err.contains(&system.to_string()), "{err}");
        }
    }

    /// An agent that leaves a process in a session of its own, holding its output open, does
    /// not hold the launch, and its scope's end takes the process.
    #[test]
    fn a_process_an_agent_leaves_does_not_hold_the_launch() {
        let dir = tempfile::TempDir::new().unwrap();
        let (scopes, runs, _steer) = fake::capped(
            &dir.path().join("runs"),
            Ceiling {
                memory: 1 << 30,
                swap: 0,
            },
        )
        .unwrap();
        let groups = ChildProcessGroups::build(None, Arc::new(MemoryCeilings::Capped(scopes)));
        let task = WorkerTask::new("レビュアー", "claude", "review the diff", dir.path());
        let spec = SpawnSpec::new("sh")
            .arg("-c")
            .arg(format!(
                "setsid sh -c 'for p in \"{}\"/*/cgroup.procs; do printf \"\\n%s\\n\" $$ >> \
                 \"$p\"; done; echo $$ > escaped; exec sleep 30' &\n\
                 while [ ! -s escaped ]; do sleep 0.01; done; echo '完了 ✓'",
                runs.display()
            ))
            .current_dir(dir.path())
            .stdio(crate::subprocess::SpawnStdio::PipedCapture);
        let drain = |out: &mut dyn BufRead, _: Option<(&dyn LogSink, &[u8])>| {
            let mut kept = Vec::new();
            let _ = out.read_to_end(&mut kept);
            kept
        };
        let started = Instant::now();
        let drained = launch(&groups, &task, &spec, None, drain).expect("launched");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(String::from_utf8(drained.stdout).unwrap(), "完了 ✓\n");
        let escaped = std::fs::read_to_string(dir.path().join("escaped")).unwrap();
        let escaped = Pid::from_raw(escaped.trim().parse().unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        while kill(escaped, None).is_ok() {
            assert!(Instant::now() < deadline, "the process lived on");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0);
    }

    /// Without scopes, a process an agent leaves holding its stdin lives on, and a prompt
    /// larger than the pipe, never read, does not hold the launch.
    #[test]
    fn a_prompt_nothing_reads_does_not_hold_the_launch_without_scopes() {
        let dir = tempfile::TempDir::new().unwrap();
        let groups = ChildProcessGroups::new();
        let task = WorkerTask::new("レビュアー", "claude", "review the diff", dir.path());
        // Through fd 3, since `sh` gives a `&` job `/dev/null` for stdin.
        let spec = SpawnSpec::new("sh")
            .arg("-c")
            .arg(
                "exec 3<&0\n\
                 setsid sh -c 'echo $$ > escaped; exec sleep 30 >/dev/null 2>&1' <&3 3<&- &\n\
                 while [ ! -s escaped ]; do sleep 0.01; done",
            )
            .current_dir(dir.path())
            .stdio(crate::subprocess::SpawnStdio::PipedDuplex);
        let (sent, outcomes) = std::sync::mpsc::channel();
        let feed = Box::new(move |mut stdin: ChildInput| {
            let prompt = "プロンプト ✓\n".repeat(20_000);
            let _ = sent.send(stdin.write_all(prompt.as_bytes()).map_err(|err| err.kind()));
        });
        let drain = |out: &mut dyn BufRead, _: Option<(&dyn LogSink, &[u8])>| {
            let mut kept = Vec::new();
            let _ = out.read_to_end(&mut kept);
            kept
        };
        let started = Instant::now();
        launch(&groups, &task, &spec, Some(feed), drain).expect("launched");
        let took = started.elapsed();
        let escaped = std::fs::read_to_string(dir.path().join("escaped")).unwrap();
        let escaped = Pid::from_raw(escaped.trim().parse().unwrap());
        let held = std::fs::read_link(format!("/proc/{escaped}/fd/0"));
        let _ = kill(escaped, Signal::SIGKILL);
        assert!(took < Duration::from_secs(15), "{took:?}");
        assert_eq!(outcomes.try_recv(), Ok(Err(ErrorKind::BrokenPipe)));
        let held = held.expect("the process lived on").display().to_string();
        assert!(held.starts_with("pipe:"), "it held no pipe: {held}");
    }

    /// An agent CLI its ceiling killed leaves one line in the run's log naming the OOM,
    /// after whatever it wrote, under the agent's stderr tag; a calm one leaves none.
    #[test]
    fn an_oom_killed_agent_says_so_in_the_runs_log() {
        let dir = tempfile::TempDir::new().unwrap();
        let (scopes, runs, _steer) = fake::capped(
            dir.path(),
            Ceiling {
                memory: 7 << 30,
                swap: 1 << 30,
            },
        )
        .unwrap();
        let groups = ChildProcessGroups::build(None, Arc::new(MemoryCeilings::Capped(scopes)));
        let captured = RecordingSink::shared();
        let task = WorkerTask {
            run_token: "groom/261024-0101".into(),
            log_capture: Some(CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn LogSink>,
                prefix: Arc::from(&b"[groom] "[..]),
                node: None,
            }),
            ..WorkerTask::new("レビュアー", "claude", "review the diff", dir.path())
        };
        let drain = |out: &mut dyn BufRead, _: Option<(&dyn LogSink, &[u8])>| {
            let mut kept = Vec::new();
            let _ = out.read_to_end(&mut kept);
            kept
        };
        let oom = SpawnSpec::new("sh")
            .arg("-c")
            .arg(format!(
                "echo '思考中…' >&2; for d in '{}'/*/; do echo 'oom_kill 1' > \"$d/memory.events\"; done; exit 137",
                runs.display()
            ))
            .stdio(crate::subprocess::SpawnStdio::PipedCapture);
        let drained = launch(&groups, &task, &oom, None, drain).expect("launched");
        assert_eq!(drained.stderr, "思考中…\n");
        let lines: Vec<String> = captured
            .stream_texts()
            .into_iter()
            .map(|(_, l)| l)
            .collect();
        let tag =
            String::from_utf8(source_prefix(b"[groom] ", "レビュアー", LogStream::Stderr)).unwrap();
        assert_eq!(
            lines,
            vec![
                format!("{tag}思考中…\n"),
                format!("{tag}out of memory: killed at its 7G memory ceiling\n"),
            ]
        );

        let calm = SpawnSpec::new("true").stdio(crate::subprocess::SpawnStdio::PipedCapture);
        launch(&groups, &task, &calm, None, drain).expect("launched");
        assert_eq!(
            captured.stream_texts().len(),
            2,
            "a calm agent adds nothing"
        );
        assert_eq!(std::fs::read_dir(&runs).unwrap().count(), 0);
    }
}
