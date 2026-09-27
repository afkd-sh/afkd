//! The `afkd @host doctor` read (ADR-0079 §2f): the readiness pass a daemon runs on **its
//! own** host against **its own** config, asked over the control wire and rendered by the
//! same renderer a local `doctor` uses.
//!
//! The [`statusclient`](crate::statusclient) / [`runsclient`](crate::runsclient) twin, with
//! one grammar difference that shapes this whole module: `doctor` goes remote **only** on an
//! explicit `@host[:port]` target. It is one of the two target-consuming commands that keep a
//! local `[PATH]` ([`validateclient`](crate::validateclient) is the other, on the same terms),
//! so letting a configured `top { endpoint }` redirect a bare invocation would make
//! `afkd doctor ./my.conf` silently probe another machine against a file it never read. So
//! there is no local arm here at all — `main` keeps the local pass where it always was — and
//! [`query_doctor`] takes the host by value. The stored `top { password }` is still read, for
//! a gated endpoint.
//!
//! Two things make the remote arm more than a socket read, and each is a pure function below
//! so the whole table is testable without a daemon:
//!
//! - **The answer arrives behind a burst.** A TCP attach replays the snapshot and the whole
//!   served run-tree/log backfill before it ever reads the command, so [`drive`] must read
//!   past every frame that is not the answer rather than settle on the first thing it sees.
//! - **The report crosses as a mirror, not as the type.** [`ReadinessReport`] lives in
//!   `afkd-system`, which carries no serde and should not grow one for a wire concern (the
//!   tree's own direction: `proto::NodeStatus` is a mirror of the engine's, precisely so the
//!   lower crate stays serde-free). So [`to_document`]/[`from_document`] map it through the
//!   [`WireFinding`] mirror here, exactly as `runs::to_document` does for a row.
//!
//! No clock rides with the answer. A readiness report is entirely present-tense — a verdict
//! about the host as it is right now — so, unlike a status document or a run listing, it
//! carries no absolute stamp for a client to render an age from (see [`Meta::Doctor`]).

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::proto::{Command, Frame, Meta};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};
use crate::{default_config_path, ProbeFinding, ProbeOutcome, ReadinessReport};

/// How long the daemon has to answer the query, from the moment it is written. Longer than
/// the 5s its two read-only siblings pay, and deliberately **longer than the daemon's own
/// `DOCTOR_DEADLINE`**: this query makes the daemon do real work (a `--version`-class spawn
/// per declared requirement, each bounded by the probe timeout), and a client that gave up
/// first would report "did not answer" about a daemon that was about to answer — turning a
/// slow host into an unreachable one. Nothing within it means the daemon is not answering,
/// which is also what an **older** daemon produces (it decodes the query to
/// `Command::Unknown` and ignores it, §3 skew).
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// What one `afkd @host doctor` invocation resolved to: a readiness report to print, or a
/// diagnostic about the daemon it could not get one from. The CLI prints either and exits —
/// the report through the same `render::report` a local pass prints, so the two transports
/// cannot describe one host differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorAnswer {
    /// The report to print, on stdout; the exit code follows its `is_ready()` verdict — 0
    /// ready, 3 not, exactly as a local `doctor`'s does.
    Report(ReadinessReport),
    /// No report: the daemon was unreachable, refused the query, or never answered it. The
    /// text goes to stderr and the command exits **1** — "could not ask" and "not ready" are
    /// different answers, and only the second is a 3.
    Unanswered(String),
}

/// Ask the daemon at `host` whether **its** host can still run **its** config (ADR-0079 §2f).
///
/// The endpoint is resolved through `resolve_target` like every other daemon-facing verb, so
/// a portless target gains `:8788` and a stored `top { password }` is sent — but the target
/// itself is required rather than optional, so a configured `top { endpoint }` can never
/// redirect this command (see the module docs).
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on a
/// gated endpoint, a real terminal for the password prompt). The liftable logic is
/// [`from_document`] and the [`drive`] loop over a plain channel, both unit-tested below;
/// `resolve_target` and `attach` are `top.rs`'s, already covered; and
/// `crates/cli/tests/e2e_doctor.rs` drives the whole thing against a real daemon over a real
/// TCP bind.
pub fn query_doctor(host: String) -> DoctorAnswer {
    // Read afkd.conf best-effort for the client `top { }` password, exactly as `run_top` and
    // `query_status` do: a load failure just means no stored credential, not a fatal. The
    // configured `endpoint` cannot win here — `resolve_target` prefers the explicit target,
    // and this command always has one.
    let config = default_config_path()
        .ok()
        .and_then(|p| crate::load_quiet(p).ok());
    let spec = resolve_target(Some(host), config.as_ref());
    let Some(addr) = spec.addr else {
        // Unreachable in practice: `resolve_target` yields `None` only with no target and no
        // configured endpoint, and this command always carries one. Kept truthful rather than
        // `expect`-ed, since a parser that let an empty target through would panic here.
        return DoctorAnswer::Unanswered("no daemon to ask: name one with @host[:port]".into());
    };
    let mut target = Target::Tcp {
        addr,
        password: spec.stored_password,
    };

    let attached = match attach(&target) {
        Ok(attached) => attached,
        // The endpoint is gated and this dial carried no password (ADR-0060 §6 amendment):
        // prompt once and redial, the two-step `run_top` takes. An **empty** answer (an EOF on
        // a scripted invocation, which reads back as `Ok("")`) must not be redialled with:
        // that would send an empty password and report the daemon's generic reject instead of
        // the missing-credential fault the operator actually has.
        Err(err) if err.challenged => {
            let entered = prompt_password().unwrap_or_default();
            if entered.is_empty() {
                return DoctorAnswer::Unanswered(format!(
                    "{} requires a password - set it in the client's `top {{ password }}`",
                    target.label()
                ));
            }
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => return DoctorAnswer::Unanswered(err.message),
            }
        }
        Err(err) => return DoctorAnswer::Unanswered(err.message),
    };

    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    if let Err(err) = write_frame(&mut write_half, &Frame::Command(Command::Doctor)) {
        return DoctorAnswer::Unanswered(format!("cannot send the query: {err}"));
    }
    // The reader runs on its own thread over the client's one line reader, rather than a read
    // timeout on the socket: a timeout mid-line would leave `read_line`'s partial bytes in an
    // unspecified state, while `read_loop` already caps every line and skips malformed ones. It
    // is detached and dies with this one-shot process.
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name("afkd-doctor-read".into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();

    let endpoint = target.label();
    match drive(&frames_rx, ANSWER_WAIT, &endpoint) {
        Ok(json) => DoctorAnswer::Report(from_document(&json)),
        Err(message) => DoctorAnswer::Unanswered(message),
    }
}

/// Read frames until the daemon's answer arrives: `Ok(document)` for a [`Meta::Doctor`],
/// `Err(text)` for a refusal it sent or a deadline that expired.
///
/// **Everything else is ignored** — the attach snapshot, the served backfill burst, live
/// events and log lines all flow on this same connection, and none of them is an answer. Held
/// apart from [`query_doctor`]'s socket work so it is drivable from a plain channel, which is
/// how the timeout path is tested without a daemon.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, endpoint: &str) -> Result<String, String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err(silent(endpoint));
        };
        match frames.recv_timeout(remaining) {
            Ok(Frame::Meta(Meta::Doctor { json })) => return Ok(json),
            // The daemon considered the query and refused it — an unauthenticated endpoint, a
            // pass already in flight, a config that no longer builds, its own deadline, or a
            // report too large to frame. Its own text is what the operator reads.
            Ok(Frame::Meta(Meta::Error { message })) => return Err(message),
            Ok(_) => {}
            // A silent daemon and one that closed the connection are the same verdict here: no
            // answer came, and there is nothing to report about the host.
            Err(_) => return Err(silent(endpoint)),
        }
    }
}

/// The diagnostic for a daemon that took the query and said nothing — which is also what an
/// **older** daemon produces, having decoded the query to `Command::Unknown` and ignored it.
fn silent(endpoint: &str) -> String {
    format!("the daemon at {endpoint} did not answer")
}

/// The report as the compact JSON document [`Meta::Doctor`] carries. An object rather than a
/// bare array so a later field has somewhere to land without a version bump, and — like
/// `runs::to_document` — a serialization that cannot fail in practice degrades to the empty
/// document rather than propagating an error nobody could act on.
pub(crate) fn to_document(report: &ReadinessReport) -> String {
    let document = Document {
        findings: report.findings.iter().map(WireFinding::from).collect(),
    };
    serde_json::to_string(&document).unwrap_or_else(|_| String::from(r#"{"findings":[]}"#))
}

/// Read a served document back into a report, degrading a garbled one to an **empty** report
/// rather than panicking — `runs::from_document`'s posture. An empty report renders as the
/// honest `✓ ready — 0 of 0 checks passed` the local pass prints for a config that declares
/// no host need; the client only ever reaches this past a successful frame decode, so the
/// degenerate case is a daemon serving a document this build cannot read at all.
pub(crate) fn from_document(json: &str) -> ReadinessReport {
    let findings = serde_json::from_str::<Document>(json)
        .map(|document| document.findings.iter().map(ProbeFinding::from).collect())
        .unwrap_or_default();
    ReadinessReport { findings }
}

/// The wire document's envelope.
#[derive(Serialize, Deserialize)]
struct Document {
    findings: Vec<WireFinding>,
}

/// The wire mirror of one [`ProbeFinding`] — the serde spelling `afkd-system` deliberately
/// does not carry (see the module docs). Field-for-field, so a row the wire drops is a row
/// the two transports would render differently.
#[derive(Serialize, Deserialize)]
struct WireFinding {
    label: String,
    /// Omitted when absent, so an executable row's document is the shape it always was; a
    /// sandbox/skill row carries the policy or skill name it certifies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    outcome: WireOutcome,
    reason: String,
}

/// The wire mirror of [`ProbeOutcome`]. An unrecognised tag decodes to
/// [`Unknown`](WireOutcome::Unknown) (§3 skew) and folds to
/// [`Indeterminate`](ProbeOutcome::Indeterminate): semantically exact — this client could not
/// determine the outcome — and fail-closed, since indeterminate fails the readiness gate
/// (ADR-0014 §6). A newer daemon's new verdict can therefore never read as "ready".
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireOutcome {
    Ready,
    NotReady,
    Indeterminate,
    #[serde(other)]
    Unknown,
}

impl From<&ProbeFinding> for WireFinding {
    fn from(finding: &ProbeFinding) -> Self {
        WireFinding {
            label: finding.label.clone(),
            target: finding.target.clone(),
            outcome: match finding.outcome {
                ProbeOutcome::Ready => WireOutcome::Ready,
                ProbeOutcome::NotReady => WireOutcome::NotReady,
                ProbeOutcome::Indeterminate => WireOutcome::Indeterminate,
            },
            reason: finding.reason.clone(),
        }
    }
}

impl From<&WireFinding> for ProbeFinding {
    fn from(finding: &WireFinding) -> Self {
        ProbeFinding {
            label: finding.label.clone(),
            target: finding.target.clone(),
            outcome: match finding.outcome {
                WireOutcome::Ready => ProbeOutcome::Ready,
                WireOutcome::NotReady => ProbeOutcome::NotReady,
                WireOutcome::Indeterminate | WireOutcome::Unknown => ProbeOutcome::Indeterminate,
            },
            reason: finding.reason.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::readiness_fixture;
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
    fn every_field_of_a_report_survives_the_round_trip() {
        // Field-level fidelity over the shared adversarial fixture: all three outcomes, a
        // targeted row beside an untargeted one, a unicode/multi-line reason, a long label,
        // and an empty-report case. The e2e's single live config cannot cover this — it
        // probes whatever the host declares — so the wire's own losses are pinned here.
        let report = readiness_fixture();
        assert_eq!(
            from_document(&to_document(&report)),
            report,
            "the document is lossless"
        );
        let document = to_document(&report);
        assert!(
            !document.contains('\n'),
            "the wire spelling is compact: {document}"
        );
        assert_eq!(
            to_document(&ReadinessReport {
                findings: Vec::new()
            }),
            r#"{"findings":[]}"#,
            "an empty report is the empty document, not a null"
        );
        assert_eq!(
            from_document(r#"{"findings":[]}"#),
            ReadinessReport {
                findings: Vec::new()
            },
            "…and reads back as the vacuously-ready report"
        );
    }

    #[test]
    fn an_untargeted_row_omits_its_target_on_the_wire() {
        // `skip_serializing_if` is what keeps an executable row's document the shape it
        // always was; asserted rather than assumed, since a `"target":null` would be a
        // silently wider frame on every row the common case produces.
        let report = ReadinessReport {
            findings: vec![ProbeFinding {
                label: "claude".into(),
                target: None,
                outcome: ProbeOutcome::Ready,
                reason: "found at /usr/local/bin/claude".into(),
            }],
        };
        assert_eq!(
            to_document(&report),
            r#"{"findings":[{"label":"claude","outcome":"ready","reason":"found at /usr/local/bin/claude"}]}"#
        );
        assert_eq!(from_document(&to_document(&report)), report);
    }

    #[test]
    fn an_unknown_outcome_reads_as_indeterminate_and_fails_the_gate() {
        // §3 skew, fail-closed: a newer daemon's verdict this build has no name for must never
        // read as "ready". It decodes to indeterminate, which is what the gate counts as a
        // failure — so `afkd @host doctor` exits 3 rather than certifying what it could not
        // understand.
        let report = from_document(
            r#"{"findings":[{"label":"quantum","outcome":"entangled","reason":"a later verdict"}]}"#,
        );
        assert_eq!(
            report.findings,
            vec![ProbeFinding {
                label: "quantum".into(),
                target: None,
                outcome: ProbeOutcome::Indeterminate,
                reason: "a later verdict".into(),
            }]
        );
        assert!(!report.is_ready(), "an unreadable verdict is not a pass");
    }

    #[test]
    fn a_garbled_document_still_reports_rather_than_panicking() {
        // The degenerate inputs the wire can hand a client: not JSON at all, the wrong shape,
        // and empty. None may panic; each degrades to the empty report, which renders as the
        // honest `0 of 0` line rather than a claim about the host.
        for garbage in ["{not json", r#"{"rows":[]}"#, "", "null"] {
            assert_eq!(
                from_document(garbage),
                ReadinessReport {
                    findings: Vec::new()
                },
                "{garbage}"
            );
        }
    }

    #[test]
    fn the_drive_loop_ignores_everything_but_the_doctor_answer() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events — and only then the answer. Every one of those names
        // the daemon, and none of them is a readiness report.
        let document = to_document(&readiness_fixture());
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
            Frame::Meta(Meta::Status {
                json: r#"{"pid":1}"#.into(),
                now_ms: 1_757_000_000_000,
            }),
            Frame::Meta(Meta::Doctor {
                json: document.clone(),
            }),
        ]);
        assert_eq!(
            drive(&rx, FAST_WAIT, ENDPOINT),
            Ok(document),
            "the document crosses verbatim"
        );
    }

    #[test]
    fn a_daemon_that_never_answers_times_out_honestly() {
        // A daemon that says plenty and answers nothing — which is exactly what an **older**
        // daemon does, decoding the query to `Command::Unknown` and ignoring it. The report is
        // that it did not answer, naming the endpoint; it is never a verdict about the host,
        // which is what keeps "could not ask" out of exit 3.
        let (_tx, rx) = channel(vec![Frame::Event(Event::ServiceArmed {
            service: "lunchbox::develop".into(),
        })]);
        let started = std::time::Instant::now();
        assert_eq!(
            drive(&rx, FAST_WAIT, ENDPOINT),
            Err(format!("the daemon at {ENDPOINT} did not answer"))
        );
        assert!(
            started.elapsed() >= FAST_WAIT,
            "the wait was actually waited"
        );
        // A daemon that closes the connection mid-query is the same verdict: no answer.
        let (tx, rx) = channel(Vec::new());
        drop(tx);
        assert_eq!(
            drive(&rx, FAST_WAIT, ENDPOINT),
            Err(format!("the daemon at {ENDPOINT} did not answer"))
        );
    }

    #[test]
    fn a_meta_error_is_reported_verbatim() {
        // The daemon's five refusals reach the operator as their own text rather than as a
        // generic timeout, and they resolve at once rather than burning the wait.
        for message in [
            "this endpoint is unauthenticated (`password none`), so it does not run doctor \
             passes - gate it with a `bind { password }`",
            "a readiness pass is already running on this daemon",
            "this daemon has no config path",
            "the readiness pass did not finish within 20s",
            "the readiness report is 70000 bytes, over the wire's 65536-byte frame limit",
        ] {
            let (_tx, rx) = channel(vec![Frame::Meta(Meta::Error {
                message: message.to_string(),
            })]);
            assert_eq!(drive(&rx, ANSWER_WAIT, ENDPOINT), Err(message.to_string()));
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
