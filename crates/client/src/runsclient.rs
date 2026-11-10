//! The `afkd runs` read on both transports: this host's run corpus, or the same question
//! asked of another daemon, chosen as `afkd top` chooses. As in `afkd status`, the remote
//! answer arrives behind the backfill burst and its stamps render on the daemon's own clock.
//! An empty served listing can only be a garbled document, since the daemon refuses an
//! unlistable corpus with its own reason, so it becomes a diagnostic, never a bare header.

use std::sync::mpsc;
use std::time::Duration;

use afkd_wire::backfill::RunBases;
use afkd_wire::proto::{Command, Frame, Meta};
use afkd_wire::runs::{self, render_runs, RunsReport, RUNS_LIMIT};

use crate::dial;

/// How long the daemon has to answer, as for `afkd status`; the listing is bounded work.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What one `afkd runs` resolved to: a listing, or a diagnostic about the corpus or daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunsAnswer {
    /// The listing to print, on stdout; the command exits 0.
    Report(RunsReport),
    /// No listing: an unlistable corpus, or a daemon that did not answer. Exit 1.
    Unanswered(String),
}

/// Lists a daemon's run corpus: this host's, or the named daemon's, served off its disk.
/// Infallible: a home that does not resolve is the
/// [`AnchorUnset`](afkd_wire::runs::RunsError::AnchorUnset) reason. Needs a live daemon, so
/// `e2e_runs.rs` covers this body.
#[must_use]
pub fn query_runs(service: Option<String>, target: Option<String>) -> RunsAnswer {
    let Some(mut target) = dial::remote(target) else {
        return local(service.as_deref());
    };
    let frames = match dial::ask(&mut target, Command::Runs { service }, "afkd-runs-read") {
        Ok(frames) => frames,
        Err(message) => return RunsAnswer::Unanswered(message),
    };
    let endpoint = target.label();
    match drive(&frames, ANSWER_WAIT, &endpoint) {
        Ok((json, now_ms)) => report_from_document(&json, now_ms, &endpoint),
        Err(message) => RunsAnswer::Unanswered(message),
    }
}

/// The local read, with this machine's clock. It uses the default base and loads no config,
/// as `afkd trace` does, so a relocated daemon answers "no run corpus" rather than a
/// half-truth. A run still in flight is read off this process's temp dir, which is the
/// daemon's when they share a `$TMPDIR`.
fn local(service: Option<&str>) -> RunsAnswer {
    match runs::collect(&RunBases::from_env(), service, RUNS_LIMIT) {
        Ok(rows) => RunsAnswer::Report(render_runs(&rows, afkd_wire::status::now_ms(), None)),
        Err(err) => RunsAnswer::Unanswered(err.to_string()),
    }
}

/// Renders a served listing, on the daemon's clock. No rows is a diagnostic, not a table.
fn report_from_document(json: &str, now_ms: u64, endpoint: &str) -> RunsAnswer {
    let rows = runs::from_document(json);
    if rows.is_empty() {
        return RunsAnswer::Unanswered(format!("the daemon at {endpoint} listed no runs"));
    }
    RunsAnswer::Report(render_runs(&rows, now_ms, Some(endpoint)))
}

/// Reads frames until the answer, `Ok((document, daemon clock))` or `Err(text)`; everything
/// else is ignored.
fn drive(
    frames: &mpsc::Receiver<Frame>,
    wait: Duration,
    endpoint: &str,
) -> Result<(String, u64), String> {
    dial::await_frame(frames, wait, |frame| match frame {
        Frame::Meta(Meta::Runs { json, now_ms }) => Some(Ok((json, now_ms))),
        // A refusal, in the daemon's own text.
        Frame::Meta(Meta::Error { message }) => Some(Err(message)),
        _ => None,
    })
    .unwrap_or_else(|| Err(dial::silent(endpoint)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_wire::paths::RUNS_LEAF;
    use afkd_wire::proto::{Event, Log, LogStream, ServiceState, Trace, TraceEvent};
    use afkd_wire::testutil::run_corpus;

    /// The endpoint every case reports against — a real `host:port`, the shape
    /// `resolve_target` normalizes to.
    const ENDPOINT: &str = "orion:8788";

    /// The daemon's clock the fixture document is stamped in.
    const NOW: u64 = 1_757_000_000_000;

    /// The wait the deadline cases pay, short enough to cost milliseconds.
    const FAST_WAIT: Duration = Duration::from_millis(50);

    /// A served document as a real daemon builds one: the shared adversarial corpus, folded by
    /// the very reader the daemon runs and serialized by the very writer it uses.
    fn document() -> String {
        let home = run_corpus();
        let bases = RunBases {
            kept: Some(home.path().join(RUNS_LEAF)),
            live: None,
        };
        let rows = runs::collect(&bases, None, RUNS_LIMIT).expect("the corpus lists");
        runs::to_document(&rows)
    }

    /// A channel pre-loaded with `frames`, its sender **kept alive** (a dropped sender would
    /// disconnect the receiver and short-circuit the deadline path under test).
    fn channel(frames: Vec<Frame>) -> (mpsc::Sender<Frame>, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel();
        for frame in frames {
            tx.send(frame).expect("the receiver is alive");
        }
        (tx, rx)
    }

    fn answer(json: &str, now_ms: u64) -> Frame {
        Frame::Meta(Meta::Runs {
            json: json.to_owned(),
            now_ms,
        })
    }

    #[test]
    fn a_remote_listing_uses_the_daemons_clock_not_the_clients() {
        // The rows are absolute epoch stamps in the *daemon's* domain, so the `WHEN` column is
        // only right when it is computed against the clock that rode with them.
        let RunsAnswer::Report(report) = report_from_document(&document(), NOW, ENDPOINT) else {
            panic!("a served listing is a report");
        };
        assert_eq!(
            report.lines[0], "afkd@orion:8788: 5 runs across 3 services",
            "{:?}",
            report.lines
        );
        // …and the same document read against a client clock **skewed by six hours** reads
        // visibly differently, in both directions — so the assertion cannot pass vacuously on a
        // renderer that ignored `now` entirely.
        let six_hours = 6 * 3600 * 1000;
        for skewed in [NOW + six_hours, NOW - six_hours] {
            let RunsAnswer::Report(wrong) = report_from_document(&document(), skewed, ENDPOINT)
            else {
                panic!("a served listing is a report");
            };
            assert_ne!(
                wrong.lines[2..],
                report.lines[2..],
                "a six-hour skew must move every WHEN; using the client's clock prints this"
            );
        }
    }

    #[test]
    fn a_garbled_document_is_a_reason_rather_than_a_bare_header() {
        // The degenerate inputs the wire can hand a client. None may panic, and — the one shape
        // this command refuses to print — none may become a header with no rows under it.
        for garbage in ["{not json", r#"{"rows":[]}"#, ""] {
            assert_eq!(
                report_from_document(garbage, NOW, ENDPOINT),
                RunsAnswer::Unanswered(format!("the daemon at {ENDPOINT} listed no runs")),
                "{garbage}"
            );
        }
    }

    #[test]
    fn the_drive_loop_settles_only_on_its_answer_or_a_refusal() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events — and a *status* answer, since the queries share a
        // mux and settling on the wrong `Meta` would be a live bug — and only then the tail.
        // The answer's document and the daemon's clock cross verbatim; the daemon's refusals
        // (every `RunsError` it can raise against its own corpus, plus the frame cap) reach
        // the operator as their own text and resolve at once rather than burning the wait. A
        // daemon that says plenty and answers nothing (what an **older** daemon does) or
        // closes the connection did not answer, naming the endpoint — never a listing.
        let document = document();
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
                now_ms: NOW,
            }),
        ];
        let refusal = |message: &str| {
            Frame::Meta(Meta::Error {
                message: message.to_owned(),
            })
        };
        let unanswered = Err(format!("the daemon at {ENDPOINT} did not answer"));
        let mut rows = vec![
            (
                "the answer",
                Some(answer(&document, NOW)),
                false,
                Ok((document.clone(), NOW)),
            ),
            ("silence", None, false, unanswered.clone()),
            ("a closed connection", None, true, unanswered.clone()),
        ];
        for message in [
            "no run corpus at /home/you/.local/state/afkd/runs",
            "lunchbox.develop has run dirs, but none recorded a run",
            "the run listing is 70000 bytes, over the wire's 65536-byte frame limit",
        ] {
            rows.push((
                "a refusal",
                Some(refusal(message)),
                false,
                Err(message.to_owned()),
            ));
        }
        for (label, tail, close, want) in rows {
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
            faulted_since_arm: false,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        }
    }
}
