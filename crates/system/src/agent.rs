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
pub struct Drained {
    /// The child's untouched stdout bytes, as the provider's drain accumulated them.
    pub stdout: Vec<u8>,
    /// The child's whole stderr — purely diagnostic, never classified.
    pub stderr: String,
}

/// Launch `spec` for `task` through `groups` and block until the child is reaped.
/// `feed_stdin`, when stdin is piped, runs on its own thread; `drain_stdout` reads stdout
/// on the reaper thread and returns the bytes it kept, while stderr drains concurrently.
/// `None` when the spawn failed or the reaper panicked; the group is deregistered on
/// every path after a successful spawn.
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
    groups.deregister(pgid);
    drained.map(|(stdout, stderr)| Drained {
        stdout,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Frame each of an event's `rendered` lines onto `sink` with the source-tagged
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
