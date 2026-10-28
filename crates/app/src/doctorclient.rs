//! `afkd @host doctor`: the readiness pass a daemon runs on its own host against its own
//! config, rendered by the same renderer as a local `doctor`. Remote only on an explicit
//! target, as for `validate`: a configured endpoint must not make `afkd doctor ./my.conf`
//! probe another machine. [`ReadinessReport`] lives in serde-free `afkd-system`, so it
//! crosses through the [`WireFinding`] mirror here.

use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::client;
use crate::proto::{Command, Frame, Meta};
use crate::{ProbeFinding, ProbeOutcome, ReadinessReport};

/// How long the daemon has to answer: longer than its own `DOCTOR_DEADLINE`, since the pass
/// spawns a probe per requirement, and a client that gave up first would turn a slow host
/// into an unreachable one.
const ANSWER_WAIT: Duration = Duration::from_secs(30);

/// What one `afkd @host doctor` resolved to: a report, printed through the same renderer as a
/// local pass, or a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoctorAnswer {
    /// The report; the exit code follows `is_ready()`, 0 or 3, as locally.
    Report(ReadinessReport),
    /// No report: the daemon did not answer. Exit 1: "could not ask" and "not ready" are
    /// different answers, and only the second is a 3.
    Unanswered(String),
}

/// Asks the daemon at `host` whether its host can still run its config. The target is
/// required, so a configured endpoint can never redirect it. Needs a live daemon, so
/// `e2e_doctor.rs` covers this body.
pub fn query_doctor(host: String) -> DoctorAnswer {
    // `None` is unreachable with an explicit target; kept truthful rather than `expect`-ed.
    let Some(mut target) = client::remote(Some(host)) else {
        return DoctorAnswer::Unanswered("no daemon to ask: name one with @host[:port]".into());
    };
    let frames = match client::ask(&mut target, Command::Doctor, "afkd-doctor-read") {
        Ok(frames) => frames,
        Err(message) => return DoctorAnswer::Unanswered(message),
    };
    let endpoint = target.label();
    match drive(&frames, ANSWER_WAIT, &endpoint) {
        Ok(json) => DoctorAnswer::Report(from_document(&json)),
        Err(message) => DoctorAnswer::Unanswered(message),
    }
}

/// Reads frames until the answer, `Ok(document)` or `Err(text)`; everything else is ignored.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, endpoint: &str) -> Result<String, String> {
    client::await_frame(frames, wait, |frame| match frame {
        Frame::Meta(Meta::Doctor { json }) => Some(Ok(json)),
        // A refusal, in the daemon's own text.
        Frame::Meta(Meta::Error { message }) => Some(Err(message)),
        _ => None,
    })
    .unwrap_or_else(|| Err(client::silent(endpoint)))
}

/// The report as the JSON document [`Meta::Doctor`] carries: an object, so a later field has
/// somewhere to land. A failed serialization degrades to the empty document.
pub(crate) fn to_document(report: &ReadinessReport) -> String {
    let document = Document {
        findings: report.findings.iter().map(WireFinding::from).collect(),
    };
    serde_json::to_string(&document).unwrap_or_else(|_| String::from(r#"{"findings":[]}"#))
}

/// Reads a served document back into a report, a garbled one degrading to the empty report.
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

/// The wire mirror of one [`ProbeFinding`], field for field.
#[derive(Serialize, Deserialize)]
struct WireFinding {
    label: String,
    /// Omitted when absent, so an executable row's document keeps its shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    outcome: WireOutcome,
    reason: String,
}

/// The wire mirror of [`ProbeOutcome`]. An unrecognised tag folds to
/// [`Indeterminate`](ProbeOutcome::Indeterminate), which fails the gate, so a newer daemon's
/// new verdict can never read as "ready".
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
        // `skip_serializing_if` keeps an executable row's document the shape it always was:
        // a `"target":null` would be a silently wider frame on every row the common case
        // produces.
        assert!(
            !document.contains(r#""target":null"#),
            "an untargeted row omits its target: {document}"
        );
        assert!(
            document.contains(r#""target":"#),
            "the fixture has a targeted row"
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
    fn the_drive_loop_settles_only_on_its_answer_or_a_refusal() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events — and a *status* answer, since the queries share a
        // mux and settling on the wrong `Meta` would be a live bug — and only then the tail.
        // The answer's document crosses verbatim; the daemon's refusals reach the operator as
        // their own text and resolve at once rather than burning the wait. A daemon that
        // says plenty and answers nothing (what an **older** daemon does)
        // or closes the connection did not answer, naming the endpoint — never a verdict
        // about the host, which is what keeps "could not ask" out of exit 3.
        let document = to_document(&readiness_fixture());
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
            Frame::Meta(Meta::Status {
                json: r#"{"pid":1}"#.into(),
                now_ms: 1_757_000_000_000,
            }),
        ];
        let refusal = |message: &str| {
            Frame::Meta(Meta::Error {
                message: message.to_string(),
            })
        };
        let unauthenticated = "this endpoint is unauthenticated (`password nil`), so it does not \
                               run doctor passes - gate it with a `bind { password }`";
        let capped = "the readiness report is 70000 bytes, over the wire's 65536-byte frame limit";
        let unanswered = Err(format!("the daemon at {ENDPOINT} did not answer"));
        for (label, tail, close, want) in [
            (
                "the answer",
                Some(Frame::Meta(Meta::Doctor {
                    json: document.clone(),
                })),
                false,
                Ok(document.clone()),
            ),
            (
                "an ungated endpoint",
                Some(refusal(unauthenticated)),
                false,
                Err(unauthenticated.to_string()),
            ),
            (
                "an over-cap report",
                Some(refusal(capped)),
                false,
                Err(capped.to_string()),
            ),
            ("silence", None, false, unanswered.clone()),
            ("a closed connection", None, true, unanswered.clone()),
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
