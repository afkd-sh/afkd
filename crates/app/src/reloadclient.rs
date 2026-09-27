//! The one-shot **reload client** (ADR-0079 §2a amendment): `afkd reload`, the sixth
//! operator verb the daemon has always accepted on its control wire.
//!
//! It is [`run_control`](crate::run_control) without a service: the same [`resolve_target`]
//! precedence, the same [`attach`], the same reader seam, one [`Command::Reload`] frame, and
//! a read to a verdict. Two things make that read different from its five siblings, and each
//! is a pure function below so the whole table is testable without a daemon:
//!
//! - **The daemon answers on one frame, not on a settle edge.** A reload is global, so there
//!   is no service whose state moves and no admission matrix; the daemon builds, reconciles,
//!   and broadcasts one [`Meta::Reloaded`] when it is done. That frame *is* the verdict.
//! - **The prose cannot be the verdict.** `Meta::Reloaded`'s `message` reads the same shape
//!   whether the config went live or failed to build, which is why this verb waited for the
//!   machine-readable [`ReloadOutcome`] beside it. [`classify`] reads that bit and nothing
//!   else; the message is only what gets printed.
//! - **The frame carries the daemon's config warnings.** They describe the file on the
//!   daemon's disk — a remote daemon's, for `afkd @host reload` — so they are printed on
//!   stderr, one line apiece, ahead of the verdict line, and never read off the client's own
//!   file.
//!
//! The frame is **broadcast** to every attached client rather than addressed to the asking
//! one, so a one-shot client attached at the right moment can in principle read another
//! client's reload verdict. Accepted rather than closed: the reload request channel
//! coalesces (two near-simultaneous asks usually produce one reload, whose verdict is true
//! for both), and both reloads read the same config file anyway — so the losing case is an
//! operator editing the file between two reloads inside one round trip. Closing it needs a
//! per-command id on the wire, which ADR-0079 §2a rejected for `ControlNoOp` on the same
//! grounds.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::control::Report;
use crate::proto::{Command, Frame, Meta, ReloadOutcome};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};
use crate::{default_config_path, socket_path, DefaultConfigPathError, Outcome};

/// How long the daemon has to broadcast its outcome, from the moment the command is written.
/// Far more generous than [`statusclient`](crate::statusclient)'s 5s, and matched to
/// `control.rs`'s `SETTLE_WAIT` instead: a reload re-reads the config, rebuilds every
/// service and reconciles the running set *before* the frame goes out, so this bounds the
/// daemon's own **work**, not its liveness. Reporting "did not answer" for a daemon that is
/// merely working would be the same class of lie this verb exists to remove.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// Ask a daemon to re-read its own config, and report whether it is live (ADR-0079 §2a
/// amendment) — one line on stdout (exit 0) or stderr (exit 1), no terminal, no dashboard.
///
/// The endpoint is resolved exactly as `afkd top` resolves it: the invocation's
/// `@host[:port]` target wins, else the client `top { endpoint }`, else the local control
/// socket. HOME-unset propagates through `socket_path`'s `?` to `main`'s config banner
/// (exit 1), like every other mode.
///
/// Unlike the five service verbs there is no snapshot pre-check and no settle matrix: the
/// command names no service, and the daemon's own [`Meta::Reloaded`] carries the whole
/// outcome.
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on
/// a gated endpoint, a real terminal for the password prompt). The liftable decision logic is
/// [`classify`] and the [`drive`] loop over a plain channel, both unit-tested below;
/// `resolve_target` and `attach` are `top.rs`'s, already covered; and
/// `crates/cli/tests/e2e_control.rs` drives the whole thing against a real daemon over both
/// a real socket and a real TCP bind.
pub fn run_reload(target: Option<String>) -> Result<Outcome, DefaultConfigPathError> {
    // Read afkd.conf best-effort for the client `top { }` defaults, exactly as `run_top` and
    // `run_control` do: a load failure just means no configured endpoint/password, not a
    // fatal.
    let config = default_config_path()
        .ok()
        .and_then(|p| crate::load_quiet(p).ok());
    let spec = resolve_target(target, config.as_ref());
    let mut target = match spec.addr {
        Some(addr) => Target::Tcp {
            addr,
            password: spec.stored_password,
        },
        None => Target::Uds(socket_path()?),
    };

    let attached = match attach(&target) {
        Ok(attached) => attached,
        // The endpoint is gated and this dial carried no password (ADR-0060 §6 amendment):
        // prompt once and redial, the two-step `run_top` takes. `prompt_password` is
        // best-effort about the terminal, so a piped secret works — but an **empty** answer
        // (an EOF on a scripted invocation, which reads back as `Ok("")`) must not be
        // redialled with: that would send an empty password and report the daemon's generic
        // reject instead of the missing-credential fault the operator actually has.
        Err(err) if err.challenged => {
            let entered = prompt_password().unwrap_or_default();
            if entered.is_empty() {
                return Ok(refuse(&format!(
                    "{} requires a password - set it in the client's `top {{ password }}`",
                    target.label()
                )));
            }
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => return Ok(refuse(&err.message)),
            }
        }
        Err(err) => return Ok(refuse(&err.message)),
    };

    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    if let Err(err) = write_frame(&mut write_half, &Frame::Command(Command::Reload)) {
        return Ok(refuse(&format!("cannot send the command: {err}")));
    }
    // The reader runs on its own thread over the client's one line reader, rather than a
    // read timeout on the socket: a timeout mid-line would leave `read_line`'s partial bytes
    // in an unspecified state, while `read_loop` already caps every line and skips malformed
    // ones. It is detached and dies with this one-shot process.
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name("afkd-reload-read".into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();

    let endpoint = target.label();
    let (report, warnings) = drive(&frames_rx, ANSWER_WAIT, &endpoint);
    for warning in &warnings {
        eprintln!("{warning}");
    }
    if report.ok {
        println!("{}", report.line);
        Ok(Outcome::Success)
    } else {
        eprintln!("{}", report.line);
        Ok(Outcome::Failure)
    }
}

/// What one inbound frame means for the reload in flight — `None` for everything that is not
/// an answer, which is most of the connection (the attach snapshot, a TCP attach's whole
/// backfill burst, live events and log lines all flow here).
///
/// The two prose conventions, inherited from `control.rs`: a line **about the invocation**
/// (a refusal, a skew) is prefixed `afkd reload: `, while the daemon's own reload message is
/// printed **verbatim** — it is the same sentence `afkd top`'s footer flashes.
///
/// The answer also hands out the frame's config warnings — the daemon's, about the file on
/// its own disk — passed through as sent: the daemon only fills them on a config that loaded,
/// and an older daemon spells none. A refusal carries none.
///
/// `pub(crate)` so [`crate::parity`]'s criterion 17 can hold this line against the footer's
/// over one shared frame, rather than two hand-written expected strings.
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
                // §3 skew: a daemon predating the outcome field spells no outcome at all, and
                // reading that silence as success is exactly the lie this verb exists to
                // remove. The prose still rides along — it is all such a daemon has to say.
                ReloadOutcome::Unknown => Report::fail(format!(
                    "afkd reload: the daemon at {endpoint} did not report a reload outcome: {message}"
                )),
            };
            Some((report, warnings.clone()))
        }
        // The daemon considered the command and refused it — a drain in progress is the one
        // that reaches here. Its own text is what the operator reads.
        Frame::Meta(Meta::Error { message }) => {
            Some((Report::fail(format!("afkd reload: {message}")), Vec::new()))
        }
        _ => None,
    }
}

/// Read frames until the daemon's reload outcome arrives, or the wait expires.
///
/// Held apart from [`run_reload`]'s socket work so it is drivable from a plain channel,
/// which is how the timeout path is tested without a daemon (and why `wait` is a parameter
/// rather than an `AFKD_*_MS` knob). The warnings are [`classify`]'s; a silent daemon
/// sent none.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, endpoint: &str) -> (Report, Vec<String>) {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return (silent(endpoint), Vec::new());
        };
        match frames.recv_timeout(remaining) {
            Ok(frame) => {
                if let Some(answer) = classify(&frame, endpoint) {
                    return answer;
                }
            }
            // A silent daemon and one that closed the connection are the same verdict here:
            // no outcome came, so nothing is known about the config on disk.
            Err(_) => return (silent(endpoint), Vec::new()),
        }
    }
}

/// The verdict for a daemon that took the command and said nothing within the wait, and for
/// one that hung up mid-reload. One sentence for both: either way no outcome came, so
/// nothing is known about the config the operator asked about.
fn silent(endpoint: &str) -> Report {
    Report::fail(format!(
        "afkd reload: the daemon at {endpoint} did not answer"
    ))
}

/// Print a diagnostic **about the invocation** — an unreachable daemon, a missing password,
/// a socket that would not take the command — and fail. Prefixed `afkd reload: ` like
/// `afkd stop: `, which is what separates it from the daemon's own verbatim reload line.
fn refuse(message: &str) -> Outcome {
    eprintln!("afkd reload: {message}");
    Outcome::Failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::{reload_fixture, reload_warnings};
    use crate::proto::{self, Event, Log, LogStream, ServiceState, Trace, TraceEvent};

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
    fn an_applied_reload_prints_the_daemons_own_line_and_succeeds() {
        // The rich applied frame a real reconcile broadcasts — six verdict classes, a
        // `::`-qualified non-ASCII service name, a full config order. None of it decorates
        // the line: the daemon's sentence crosses verbatim, because it is the same sentence
        // the dashboard footer flashes (pinned in `parity.rs`).
        let (frame, message) = reload_fixture(ReloadOutcome::Applied);
        assert_eq!(
            classify(&frame, ENDPOINT),
            Some((Report::ok(message), reload_warnings())),
            "an applied reload is exit 0 with the daemon's own text"
        );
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
            warnings[0].starts_with("/srv/afkd/サービス/afkd.conf:7  ")
                && warnings[0].contains("→"),
            "the include-glob warning keeps its path and its fix: {:?}",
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
    fn a_reload_frame_without_the_warnings_key_carries_none() {
        // §3 skew: an older daemon's applied frame spells no `warnings` key at all. It decodes
        // to none, and the verdict is read exactly as before.
        let line = r#"{"type":"meta","meta":"reloaded","message":"Config reloaded (no changes)","outcome":"applied"}"#;
        let frame: Frame = proto::from_line(line).expect("an older daemon's frame decodes");
        assert_eq!(
            classify(&frame, ENDPOINT),
            Some((
                Report::ok("Config reloaded (no changes)".to_string()),
                Vec::new()
            ))
        );
    }

    #[test]
    fn a_failed_reload_carries_the_build_fault_and_fails() {
        // The property this verb exists for. The message is the real `Reload failed: …`
        // shape, with the loader's own line-numbered diagnostic embedded, and it must reach
        // the operator **verbatim** while the exit code says the config is not live.
        let (frame, message) = reload_fixture(ReloadOutcome::Failed);
        let (report, warnings) = classify(&frame, ENDPOINT).expect("a reload frame resolves");
        assert!(!report.ok, "a failed reload exits 1: {report:?}");
        assert!(warnings.is_empty(), "a failed build hands out no warnings");
        assert_eq!(report.line, message, "the fault crosses verbatim");
        assert!(
            report.line.starts_with("Reload failed: ")
                && report.line.ends_with(" - previous config still active"),
            "the fixture is the sentence the daemon really broadcasts: {:?}",
            report.line
        );
        // The frame a build fault broadcasts carries **no** verdicts — byte-identical, but
        // for the outcome key, to the no-change reload's. That indistinguishability is the
        // bug this verb closes, so the fixture keeps it.
        let (no_change, _) = reload_fixture(ReloadOutcome::Applied);
        assert_ne!(
            classify(&no_change, ENDPOINT).map(|(r, _)| r.ok),
            Some(report.ok),
            "the two outcomes must part on the bit, not on the prose"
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
    fn the_daemons_own_refusal_text_is_what_the_verb_prints() {
        // The draining daemon (`host.rs` refuses every operator verb while quitting) and the
        // frame-cap refusal reach the operator as their own text, prefixed as a statement
        // about the invocation — and they resolve at once rather than burning the wait.
        for message in [
            "The daemon is shutting down",
            "no config path is known to this daemon",
        ] {
            let (_tx, rx) = channel(vec![Frame::Meta(Meta::Error {
                message: message.to_string(),
            })]);
            assert_eq!(
                drive(&rx, ANSWER_WAIT, ENDPOINT),
                (Report::fail(format!("afkd reload: {message}")), Vec::new())
            );
        }
    }

    #[test]
    fn the_drive_loop_reads_past_everything_that_is_not_the_outcome() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill
        // burst (tree then log), live events and log lines — and only then the reload
        // outcome. Every one of those frames is about the daemon, and none of them is an
        // answer; settling on the first thing seen would report a reload that had not
        // happened yet.
        let (frame, message) = reload_fixture(ReloadOutcome::Applied);
        let (_tx, rx) = channel(vec![
            Frame::Meta(Meta::Snapshot {
                services: vec![ServiceState {
                    name: "lunchbox::develop".into(),
                    state: "busy".into(),
                    ..seed()
                }],
                quitting_ms: None,
                uptime_ms: 8_040_000,
                view: None,
            }),
            Frame::Backfill(Trace {
                service: "lunchbox::develop".into(),
                event: TraceEvent::Unknown,
            }),
            Frame::Log(Log {
                service: "lunchbox::develop".into(),
                stream: LogStream::Stdout,
                line: "[lunchbox::develop] claim card · München".into(),
                node: Some(7),
            }),
            Frame::Event(Event::FireStarted {
                service: "noodles::discuss".into(),
            }),
            // A *different* client's `ControlNoOp` — addressed elsewhere, and not an answer
            // to this command either.
            Frame::Meta(Meta::ControlNoOp {
                service: "noodles::discuss".into(),
            }),
            frame,
        ]);
        assert_eq!(
            drive(&rx, FAST_WAIT, ENDPOINT),
            (Report::ok(message), reload_warnings())
        );
    }

    #[test]
    fn a_daemon_that_never_answers_times_out_honestly() {
        // A daemon that says plenty and reloads nothing. The verdict is that it did not
        // answer, naming the endpoint — never a claim about the config.
        let (_tx, rx) = channel(vec![Frame::Event(Event::ServiceArmed {
            service: "lunchbox::develop".into(),
        })]);
        let started = std::time::Instant::now();
        assert_eq!(
            drive(&rx, FAST_WAIT, ENDPOINT),
            (silent(ENDPOINT), Vec::new())
        );
        assert!(
            started.elapsed() >= FAST_WAIT,
            "the wait was actually waited"
        );
        // A daemon that closes the connection mid-reload is the same verdict: no outcome.
        let (tx, rx) = channel(Vec::new());
        drop(tx);
        assert_eq!(
            drive(&rx, FAST_WAIT, ENDPOINT),
            (silent(ENDPOINT), Vec::new())
        );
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
            queue_parallelism: None,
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
