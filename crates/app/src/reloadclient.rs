//! `afkd reload`: [`run_control`](crate::run_control) without a service. A reload is global,
//! so the daemon's one [`Meta::Reloaded`] frame is the verdict, read off its machine-readable
//! [`ReloadOutcome`], since the prose reads the same either way. The frame carries the
//! daemon's own config warnings, printed on stderr ahead of the verdict. It is broadcast, so
//! a one-shot client can in principle read another's verdict; accepted, since reloads
//! coalesce and read the same file, and closing it needs a per-command id on the wire.

use std::sync::mpsc;
use std::time::Duration;

use crate::client;
use crate::control::Report;
use crate::proto::{Command, Frame, Meta, ReloadOutcome};
use crate::top::{write_frame, Attached, Target};
use crate::{socket_path, DefaultConfigPathError, Outcome, WarningPrinter};

/// How long the daemon has to broadcast its outcome. A reload rebuilds and reconciles before
/// the frame goes out, so this bounds the daemon's work, not its liveness.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// Asks a daemon to re-read its own config and reports whether it is live, one line on stdout
/// (exit 0) or stderr (exit 1), the daemon's warnings ahead of it through `print_warning`.
/// Needs a live daemon, so `e2e_control.rs` covers this body.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when no `target` is given and the state directory that holds
/// the local socket cannot be named. A refused reload is a failed outcome, not an `Err`.
pub fn run_reload(
    target: Option<String>,
    print_warning: WarningPrinter,
) -> Result<Outcome, DefaultConfigPathError> {
    let mut target = match client::remote(target) {
        Some(target) => target,
        None => Target::Uds(socket_path()?),
    };
    let (report, warnings) = match request_reload(&mut target) {
        Ok(answer) => answer,
        Err(message) => return Ok(refuse(&message)),
    };
    for warning in &warnings {
        print_warning(warning);
    }
    if report.ok {
        println!("{}", report.line);
        Ok(Outcome::Success)
    } else {
        eprintln!("{}", report.line);
        Ok(Outcome::Failure)
    }
}

/// Dials `target`, sends it one reload, and reads back its verdict and the daemon's warnings:
/// the round trip `afkd reload` and a script's `afkd.reload()` share. `Err` is why the
/// command never reached the daemon.
pub(crate) fn request_reload(target: &mut Target) -> Result<(Report, Vec<String>), String> {
    let attached = client::dial(target)?;
    reload_over(attached, &target.label())
}

/// Sends one reload to the daemon `attached` reaches at `endpoint`, and reads back its
/// verdict and the daemon's warnings. `Err` is why the command never reached the daemon.
pub(crate) fn reload_over(
    attached: Attached,
    endpoint: &str,
) -> Result<(Report, Vec<String>), String> {
    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    write_frame(&mut write_half, &Frame::Command(Command::Reload))
        .map_err(|err| format!("cannot send the command: {err}"))?;
    let frames = client::listen(reader, "afkd-reload-read");
    Ok(drive(&frames, ANSWER_WAIT, endpoint))
}

/// What one inbound frame means for the reload in flight, `None` for everything else. A line
/// about the invocation is prefixed `afkd reload: `; the daemon's message prints verbatim, as
/// the footer flashes it. The frame's warnings pass through as sent.
pub(crate) fn classify(frame: &Frame, endpoint: &str) -> Option<(Report, Vec<String>)> {
    match frame {
        Frame::Meta(Meta::Reloaded {
            outcome,
            message,
            warnings,
            ..
        }) => {
            let report = match outcome {
                ReloadOutcome::Applied => Report::ok(message.clone()),
                ReloadOutcome::Failed => Report::fail(message.clone()),
                // A daemon predating the outcome field: reading its silence as success is
                // the lie this verb exists to remove.
                ReloadOutcome::Unknown => Report::fail(format!(
                    "afkd reload: the daemon at {endpoint} did not report a reload outcome: {message}"
                )),
            };
            Some((report, warnings.clone()))
        }
        // A refusal, a drain in progress, in the daemon's own text.
        Frame::Meta(Meta::Error { message }) => {
            Some((Report::fail(format!("afkd reload: {message}")), Vec::new()))
        }
        _ => None,
    }
}

/// Reads frames until the reload outcome arrives, or the wait expires.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, endpoint: &str) -> (Report, Vec<String>) {
    client::await_frame(frames, wait, |frame| classify(&frame, endpoint))
        .unwrap_or_else(|| (silent(endpoint), Vec::new()))
}

/// The verdict for a daemon that said nothing within the wait, or hung up mid-reload.
fn silent(endpoint: &str) -> Report {
    Report::fail(format!("afkd reload: {}", client::silent(endpoint)))
}

/// Prints a diagnostic about the invocation, prefixed `afkd reload: `, and fails.
fn refuse(message: &str) -> Outcome {
    eprintln!("afkd reload: {message}");
    Outcome::Failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::{reload_fixture, reload_warnings};
    use crate::proto::{Event, Log, LogStream, ServiceState, Trace, TraceEvent};

    /// The endpoint every case reports against — a real `host:port`, the shape
    /// `resolve_target` normalizes to.
    const ENDPOINT: &str = "orion:8788";

    /// The wait the deadline cases pay, short enough to cost milliseconds.
    const FAST_WAIT: Duration = Duration::from_millis(50);

    /// A channel pre-loaded with `frames`, its sender **kept alive** (a dropped sender would
    /// disconnect the receiver and short-circuit the deadline path under test).
    fn channel(frames: Vec<Frame>) -> (mpsc::Sender<Frame>, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel();
        for frame in frames {
            tx.send(frame).expect("the receiver is alive");
        }
        (tx, rx)
    }

    #[test]
    fn an_applied_reload_hands_out_the_daemons_warnings() {
        // The warnings are the daemon's, about the file on its own disk — a CJK path and a
        // fix-less line among them — and they come out exactly as sent, in order, apart from
        // the verdict line they are printed ahead of.
        let (frame, message) = reload_fixture(ReloadOutcome::Applied);
        let (report, warnings) = classify(&frame, ENDPOINT).expect("a reload frame resolves");
        assert_eq!(report, Report::ok(message));
        assert_eq!(warnings, reload_warnings());
        assert_eq!(
            warnings.len(),
            2,
            "the fixture is not vacuous: {warnings:?}"
        );
        assert!(
            warnings[0].starts_with("/srv/afkd/サービス/daemon.afkd:7  ")
                && warnings[0].contains("→"),
            "the unknown-model warning keeps its path and its fix: {:?}",
            warnings[0]
        );
        assert!(
            !warnings[1].contains("→"),
            "the suggestion-less line has no fix column: {:?}",
            warnings[1]
        );
        assert!(
            warnings.iter().all(|w| !report.line.contains(w.as_str())),
            "no warning leaks into the verdict line: {:?}",
            report.line
        );
    }

    #[test]
    fn a_daemon_that_reports_no_outcome_is_never_read_as_success() {
        // §3 skew, the direction `#[serde(default)]` creates: a daemon predating the outcome
        // field spells no key, which decodes to `Unknown`. That is not a clean reload, and
        // saying so is the whole honesty of this verb — the line names the endpoint and
        // still carries whatever prose the old daemon did send.
        let (frame, message) = reload_fixture(ReloadOutcome::Unknown);
        assert_eq!(
            classify(&frame, ENDPOINT),
            Some((
                Report::fail(format!(
                    "afkd reload: the daemon at {ENDPOINT} did not report a reload outcome: {message}"
                )),
                Vec::new()
            ))
        );
    }

    #[test]
    fn the_drive_loop_settles_only_on_its_answer_or_a_refusal() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill
        // burst (tree then log), live events and log lines, a *different* client's
        // `ControlNoOp` — and only then the tail. Every one of those frames is about the
        // daemon and none is an answer; settling on the first thing seen would report a
        // reload that had not happened yet. The draining daemon (`host.rs` refuses every
        // operator verb while quitting) and the frame-cap refusal reach the operator as
        // their own text, prefixed as a statement about the invocation, and resolve at once
        // rather than burning the wait. A daemon that says plenty and reloads nothing, or
        // closes the connection mid-reload, did not answer — never a claim about the config.
        let (frame, message) = reload_fixture(ReloadOutcome::Applied);
        let noise = vec![
            Frame::Meta(Meta::Snapshot {
                services: vec![ServiceState {
                    name: "lunchbox.develop".into(),
                    state: "busy".into(),
                    ..seed()
                }],
                quitting_ms: None,
                uptime_ms: 8_040_000,
                view: None,
                lanes: None,
            }),
            Frame::Backfill(Trace {
                service: "lunchbox.develop".into(),
                event: TraceEvent::Unknown,
            }),
            Frame::Log(Log {
                service: "lunchbox.develop".into(),
                stream: LogStream::Stdout,
                line: "[lunchbox.develop] claim card · München".into(),
                node: Some(7),
            }),
            Frame::Event(Event::RunStarted {
                service: "noodles.discuss".into(),
            }),
            Frame::Meta(Meta::ControlNoOp {
                service: "noodles.discuss".into(),
            }),
        ];
        let refusal = |message: &str| {
            Frame::Meta(Meta::Error {
                message: message.to_owned(),
            })
        };
        for (label, tail, close, want) in [
            (
                "the outcome",
                Some(frame),
                false,
                (Report::ok(message), reload_warnings()),
            ),
            (
                "a draining daemon",
                Some(refusal("The daemon is shutting down")),
                false,
                (
                    Report::fail("afkd reload: The daemon is shutting down"),
                    Vec::new(),
                ),
            ),
            (
                "the frame-cap refusal",
                Some(refusal("no config path is known to this daemon")),
                false,
                (
                    Report::fail("afkd reload: no config path is known to this daemon"),
                    Vec::new(),
                ),
            ),
            ("silence", None, false, (silent(ENDPOINT), Vec::new())),
            (
                "a closed connection",
                None,
                true,
                (silent(ENDPOINT), Vec::new()),
            ),
        ] {
            let waits = tail.is_none() && !close;
            let mut frames = noise.clone();
            frames.extend(tail);
            let (tx, rx) = channel(frames);
            if close {
                drop(tx);
            }
            let wait = if waits { FAST_WAIT } else { ANSWER_WAIT };
            let started = std::time::Instant::now();
            assert_eq!(drive(&rx, wait, ENDPOINT), want, "{label}");
            assert_eq!(started.elapsed() >= wait, waits, "{label}");
        }
    }

    /// A blank wire snapshot entry, for the one frame above that needs a whole
    /// [`ServiceState`] — the fields it does not name are what the daemon omits.
    fn seed() -> ServiceState {
        ServiceState {
            name: String::new(),
            state: String::new(),
            trigger_label: "Every 1h".into(),
            trigger_detail: "interval · every 1h".into(),
            trigger_fields: Vec::new(),
            confined: false,
            busy_ms: 0,
            group: String::new(),
            icon: String::new(),
            description: String::new(),
            queue: String::new(),
            queue_priority: String::new(),
            queue_capacity: None,
            waiting_on: None,
            orphan: false,
            stale: false,
            next_ms: None,
            last_activity_ms: None,
            state_ms: None,
            is_poller: false,
            tokens: 0,
            cost: 0.0,
            turns: 0,
            poisoned: false,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        }
    }
}
