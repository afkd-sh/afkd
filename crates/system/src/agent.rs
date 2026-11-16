//! The vendor-blind half of an agent-CLI launch, shared by every worker provider: spawn
//! the child through the one chokepoint (ADR-0008 §7), feed its stdin, drain both pipes
//! to EOF, reap it, and deregister its group. The provider keeps everything that names
//! its CLI — the argv, the stdout event decoding, the classification — and hands the
//! stdout drain in as a closure.

use std::io::{BufRead, BufReader};
use std::process::ChildStdin;
use std::sync::Arc;
use std::thread;

use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::worker::WorkerTask;

use crate::prefix::{drain_capturing, emit_line, source_prefix};
use crate::subprocess::{ChildProcessGroups, SpawnSpec};

/// What one agent-CLI launch drained: the raw stdout bytes and the stderr, lossily
/// decoded.
#[derive(Debug)]
pub struct Drained {
    /// The child's untouched stdout bytes, as the provider's drain accumulated them.
    pub stdout: Vec<u8>,
    /// The child's whole stderr — purely diagnostic, never classified.
    pub stderr: String,
}

/// Launches `spec` for `task` through `groups` and blocks until the child is reaped.
/// `feed_stdin`, when stdin is piped, runs on its own thread; `drain_stdout` reads stdout
/// on the reaper thread and returns the bytes it kept, while stderr drains concurrently.
/// `None` when the spawn failed or the reaper panicked; the group is deregistered on
/// every path after a successful spawn. A child its cgroup ceiling killed says so in the
/// run's log, under the agent's stderr tag.
pub fn launch<D>(
    groups: &ChildProcessGroups,
    task: &WorkerTask,
    spec: &SpawnSpec,
    feed_stdin: Option<Box<dyn FnOnce(ChildStdin) + Send>>,
    drain_stdout: D,
) -> Option<Drained>
where
    D: FnOnce(&mut dyn BufRead, Option<(&dyn LogSink, &[u8])>) -> Vec<u8> + Send + 'static,
{
    // The engine owns the deadline that may stop this group; registering it at the
    // chokepoint is what lets that stop reach it.
    let (mut child, pgid) = match groups.spawn_in_group(&task.run_token, spec, &task.sandbox) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!(
                "afkd: could not launch worker for agent '{}': {err}",
                task.agent_name
            );
            return None;
        }
    };

    // Drain stderr concurrently with stdout: a child blocked writing to an unread pipe
    // would never reach stdout EOF, wedging both drains and the `wait`.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // The feeder must close stdin for the child to exit.
    let feeder = feed_stdin
        .zip(child.stdin.take())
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
    let reaper = thread::spawn(move || {
        let stderr_drain = thread::spawn(move || match stderr {
            Some(err) => {
                drain_capturing(
                    BufReader::new(err),
                    err_capture
                        .as_ref()
                        .map(|(sink, prefix)| (sink.as_ref(), prefix.as_slice())),
                    LogStream::Stderr,
                    None,
                    true,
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
        let _ = child.wait();
        (stdout, stderr)
    });

    // The engine bounds this against the deadline and stops the group on expiry, which
    // makes the reaper return.
    let drained = reaper.join().ok();
    // The feeder has already finished on every path; join it so its pipe is closed.
    if let Some(feeder) = feeder {
        let _ = feeder.join();
    }
    if let (Some(oom), Some((sink, prefix))) = (groups.deregister(pgid), capture(LogStream::Stderr))
    {
        let line = format!("{}\n", oom.describe());
        emit_line(sink.as_ref(), &prefix, LogStream::Stderr, line.as_bytes());
    }
    drained.map(|(stdout, stderr)| Drained {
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

    /// An agent CLI its ceiling killed leaves one line in the run's log naming the OOM,
    /// after whatever it wrote, under the agent's stderr tag; a calm one leaves none.
    #[test]
    fn an_oom_killed_agent_says_so_in_the_runs_log() {
        let dir = tempfile::TempDir::new().unwrap();
        let (tree, runs, _steer) = fake::capped(
            dir.path(),
            Ceiling {
                memory: 7 << 30,
                swap: 1 << 30,
            },
        )
        .unwrap();
        let groups = ChildProcessGroups::build(None, Arc::new(MemoryCeilings::Capped(tree)));
        let captured = RecordingSink::shared();
        let task = WorkerTask {
            run_token: "groom/261024-0101".into(),
            log_capture: Some(CapturedOutput {
                sink: Arc::clone(&captured) as Arc<dyn LogSink>,
                prefix: Arc::from(&b"[groom] "[..]),
                node: None,
                level: afkd_engine::narrate::NarrationLevel::Every,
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
