//! The `afkd status` read on both transports: the local snapshot file plus the run-lock, or
//! the same question asked of another daemon over the control wire, chosen as `afkd top`
//! chooses. The remote answer arrives behind the attach's backfill burst, so [`drive`] reads
//! past every other frame; and the document's stamps are the daemon's, so its own `now_ms`
//! renders them and no local clock is ever subtracted from a remote stamp.

use std::sync::mpsc;
use std::time::Duration;

use afkd_wire::proto::{Command, Frame, Meta};
use afkd_wire::status::{render_status, StatusReport};

use crate::dial;

/// How long the daemon has to answer, matched to the dashboard's handshake timeout, since a
/// TCP attach serves its backfill first. An older daemon ignores the query, so this is also
/// how skew reads.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What one `afkd status` resolved to: a report, or a diagnostic about the daemon. The CLI
/// prints either, which keeps the local output byte-identical.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusAnswer {
    /// The report to print, on stdout; the exit code follows its `running` bit.
    Report(StatusReport),
    /// No report: the daemon was unreachable, refused, or never answered. Exit 1.
    Unanswered(String),
}

/// Reads one daemon's status: the local snapshot for the local socket, else the document the
/// named daemon serves. Infallible: neither arm needs the socket path, and a home that does
/// not resolve reads as "not running".
#[must_use]
pub fn query_status(target: Option<String>) -> StatusAnswer {
    let Some(mut target) = dial::remote(target) else {
        return local();
    };
    let frames = match dial::ask(&mut target, Command::Status, "afkd-status-read") {
        Ok(frames) => frames,
        Err(message) => return StatusAnswer::Unanswered(message),
    };
    let endpoint = target.label();
    match drive(&frames, ANSWER_WAIT, &endpoint) {
        Ok((json, now_ms)) => StatusAnswer::Report(report_from_document(&json, now_ms, &endpoint)),
        Err(message) => StatusAnswer::Unanswered(message),
    }
}

/// The local read, with this machine's clock, which the daemon that wrote the file shares.
fn local() -> StatusAnswer {
    let snapshot = afkd_wire::paths::status_file_path()
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok());
    let pid = afkd_wire::paths::running_instance_pid();
    StatusAnswer::Report(render_status(
        snapshot.as_deref(),
        pid,
        afkd_wire::status::now_ms(),
        None,
    ))
}

/// Renders a served status document. `now_ms` is the daemon's clock, so every age lands in its
/// domain; liveness comes from the document's own `pid`, since a daemon that answered is
/// running. A garbled document degrades to a truthful-shaped report, never a panic.
fn report_from_document(json: &str, now_ms: u64, endpoint: &str) -> StatusReport {
    let pid = serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v["pid"].as_u64())
        .unwrap_or(0) as u32;
    render_status(Some(json), Some(pid), now_ms, Some(endpoint))
}

/// Reads frames until the answer: `Ok((document, daemon clock))`, or `Err(text)` for a refusal
/// or an expired deadline. Everything else is ignored.
fn drive(
    frames: &mpsc::Receiver<Frame>,
    wait: Duration,
    endpoint: &str,
) -> Result<(String, u64), String> {
    dial::await_frame(frames, wait, |frame| match frame {
        Frame::Meta(Meta::Status { json, now_ms }) => Some(Ok((json, now_ms))),
        // A refusal, in the daemon's own text.
        Frame::Meta(Meta::Error { message }) => Some(Err(message)),
        _ => None,
    })
    .unwrap_or_else(|| Err(dial::silent(endpoint)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_wire::proto::{Event, Log, LogStream, ServiceState, Trace, TraceEvent};

    /// The endpoint every case reports against — a real `host:port`, the shape
    /// `resolve_target` normalizes to.
    const ENDPOINT: &str = "orion:8788";

    /// A status document as a *live* daemon really serves one: two packaged services,
    /// one mid-run with a unicode breadcrumb and a live `run_started_ms`, one settled with
    /// a completed run, non-zero usage on both. `started_ms` sits 2h14m before `NOW` and
    /// the last run 8s before it, in the **daemon's** clock domain.
    const NOW: u64 = 1_756_908_000_000;

    fn document() -> String {
        let started = NOW - (2 * 3600 + 14 * 60) * 1000;
        let last_ok = NOW - 8_000;
        let run_started = NOW - 41 * 60 * 1000 - 3_000;
        format!(
            r#"{{"pid":8123,"config_path":"/h/.config/afkd/afkd.conf","started_ms":{started},
              "updated_ms":{NOW},"exited_ms":null,"exit_reason":null,"services":[
              {{"name":"lunchbox.develop","state":"busy","runs":12,"failures":0,"errors":0,
                "breadcrumb":"claim card · München","last_error":null,"last_run":null,
                "tokens":184320,"turns":9,"cost":3.10,"busy_ms":0,
                "run_started_ms":{run_started}}},
              {{"name":"noodles.discuss","state":"idle","runs":3,"failures":1,"errors":0,
                "breadcrumb":null,"last_error":"boom","last_run":
                  {{"at_ms":{last_ok},"outcome":"ok","duration_ms":372000}},
                "tokens":4096,"turns":2,"cost":0.92,"busy_ms":372000,"run_started_ms":null}}]}}"#
        )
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

    /// The wait the deadline cases pay, short enough to cost milliseconds.
    const FAST_WAIT: Duration = Duration::from_millis(50);

    fn answer(json: &str, now_ms: u64) -> Frame {
        Frame::Meta(Meta::Status {
            json: json.to_owned(),
            now_ms,
        })
    }

    #[test]
    fn a_remote_report_uses_the_daemons_clock_not_the_clients() {
        // The document is absolute epoch stamps in the *daemon's* domain, so the
        // relative ages are only right when they are computed against the clock that rode
        // with it. Driven at the daemon's `NOW`: 2h14m of uptime and an 8s-old last run.
        let report = report_from_document(&document(), NOW, ENDPOINT);
        assert!(report.running, "a daemon that answered is running");
        assert_eq!(
            report.lines[0],
            format!("afkd@{ENDPOINT}: running (pid 8123, up 2h14m) · 188416 tok · $4.02"),
            "{:?}",
            report.lines
        );
        let idle = &report.lines[2];
        assert!(idle.contains("last ok 8s ago"), "{idle:?}");
        // …and the same document read against a client clock **skewed by six hours** reads
        // visibly wrong, in both directions — so the assertion above cannot pass vacuously
        // on a renderer that ignored `now` entirely.
        let six_hours = 6 * 3600 * 1000;
        for skewed in [NOW + six_hours, NOW - six_hours] {
            let wrong = report_from_document(&document(), skewed, ENDPOINT);
            assert_ne!(
                wrong.lines[0], report.lines[0],
                "a six-hour skew must move `up`; using the client's clock would print this"
            );
            assert!(
                !wrong.lines[2].contains("last ok 8s ago"),
                "a six-hour skew must move the last-run age: {:?}",
                wrong.lines[2]
            );
        }
    }

    #[test]
    fn a_garbled_document_still_reports_rather_than_panicking() {
        // The degenerate inputs the wire can hand a client: a document that is not JSON at
        // all, and one whose `pid` is missing. Neither may panic — a truthful-shaped report
        // is the contract, exactly as for a garbled `status.json` on disk.
        let broken = report_from_document("{not json", NOW, ENDPOINT);
        assert_eq!(
            broken.lines,
            vec![format!(
                "afkd@{ENDPOINT}: running (pid 0); no status snapshot yet"
            )]
        );
        let pidless = report_from_document(r#"{"services":[]}"#, NOW, ENDPOINT);
        assert!(
            pidless.lines[0].starts_with(&format!("afkd@{ENDPOINT}: running (pid 0,")),
            "{:?}",
            pidless.lines
        );
    }

    #[test]
    fn the_drive_loop_settles_only_on_its_answer_or_a_refusal() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill
        // burst (tree then log), live events and log lines, the drain announcement — and
        // only then the tail. Every one of those names the daemon, and none of them is a
        // report. The answer's document and the daemon's clock cross verbatim; the daemon's
        // two refusals — no status handle, and a document over the frame cap — reach the
        // operator as their own text and resolve at once rather than burning the wait. A
        // daemon that says plenty and answers nothing (what an **older** daemon does) or
        // closes the connection did not answer, naming the endpoint — never
        // a report about the services.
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
            Frame::Meta(Meta::Quitting),
        ];
        let refusal = |message: &str| {
            Frame::Meta(Meta::Error {
                message: message.to_owned(),
            })
        };
        let unanswered = Err(format!("the daemon at {ENDPOINT} did not answer"));
        let capped = "the status document is 70000 bytes, over the wire's 65536-byte frame limit";
        for (label, tail, close, want) in [
            (
                "the answer",
                Some(answer(&document(), NOW)),
                false,
                Ok((document(), NOW)),
            ),
            (
                "no status handle",
                Some(refusal("this daemon has no status snapshot")),
                false,
                Err("this daemon has no status snapshot".to_owned()),
            ),
            (
                "an over-cap document",
                Some(refusal(capped)),
                false,
                Err(capped.to_owned()),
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
            faulted_since_arm: false,
            runs_total: 0,
            run_failures_total: 0,
            run_time_total_ms: 0,
            ok_run_time_total_ms: 0,
        }
    }
}
