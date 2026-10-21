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
///
/// `feed_stdin`, when the spec piped a stdin, runs on its own thread with the child's
/// stdin; it is joined after the reap. `drain_stdout` reads the stdout pipe to EOF on
/// the reaper thread — with the task's `[<agent>]` capture sink and prefix when it has
/// one — and returns the bytes it kept. The stderr pipe is drained raw, concurrently,
/// under the `[<agent>:err]` tag.
///
/// `None` when the spawn failed (narrated as `could not launch worker`) or the reaper
/// panicked. The group is deregistered on every path after a successful spawn.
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
    // Spawn through the one shared chokepoint (ADR-0008 §7): the adapter owns
    // process-group placement + registration there, so this launch and the shell-command
    // launch are created in exactly one place. The engine (not the worker) owns the
    // deadline that may stop this group; the tracked-group registration here is what lets
    // that stop reach it. The task's confinement stack rides along, and the adapter
    // composes it and applies the launch plan before spawn (ADR-0011 §7).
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

    // A reaper thread drains BOTH pipes to EOF and reaps the child, returning the
    // captured output.
    //
    // stderr is drained on its own thread, concurrently with stdout: an agent CLI can
    // emit far more than a pipe buffer (64 KiB) holds, and a child that blocks mid-write
    // to an unread stderr pipe would never reach stdout EOF — wedging both drains and the
    // `wait` behind them. Reading both at once means the child can always make progress
    // to exit. Both source tags name this run's agent; the sink is an `Arc`, cloned per
    // thread. `None` headless ⇒ no streaming.
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    // The feeder owns the child's stdin and must close it for the child to exit, so the
    // reaper's `wait` below depends on it finishing.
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

    // Block on the reaper: the engine bounds this call against the agent's deadline on a
    // thread above us and, on expiry, stops our process group (via the adapter), which
    // makes the child exit and the reaper return.
    let drained = reaper.join().ok();
    // Join the feeder so its pipe is closed before we return; it has already finished on
    // every path (it closes the pipe, the child exits, the drain hits EOF, the reaper
    // reaps).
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
/// `prefix` (ADR-0035). One event decodes to zero, one, or many rendered lines (a noise
/// frame emits none — that is the suppression); each rendered line may itself carry
/// several physical lines (a multi-line tool result or agent message), and an embedded
/// `\r` is a line break too. Normalize CRs to LF first — the `\r\n`-before-`\r` order
/// keeps a CRLF pair from synthesizing a spurious empty — then frame each physical line
/// so every one wears the tag and is separately stamped.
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
