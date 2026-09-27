//!
//! Which one runs is [`resolve_target`]'s decision, the very precedence `afkd top`, `afkd
//! status` and the one-shot control verbs take — an explicit `@host[:port]` wins over a
//! configured `top { endpoint }`, and neither means the local disk. The [`statusclient`] twin,
//! and deliberately written out rather than generified over it: two ~60-line drive loops that
//! read for different frames are easier to follow than one that is parameterised over both,
//! which is how [`reloadclient`](crate::reloadclient) was landed beside them.
//!
//! Three things make the remote arm more than a socket read, and each is a pure function below
//! so the whole table is testable without a daemon:
//!
//! - **The answer arrives behind a burst.** A TCP attach replays the snapshot and the whole
//!   served run-tree/log backfill before it ever reads the command, so [`drive`] must read past
//!   every frame that is not the answer rather than settle on the first thing it sees.
//! - **The clock must not cross the machine.** The rows are absolute epoch stamps, so the
//!   daemon's own `now_ms` rides with them and [`report_from_document`] passes that straight
//!   through as [`render_runs`]'s `now`. Nothing here ever subtracts a local `SystemTime` from
//!   a remote stamp.
//! - **An empty listing is a reason, not a bare header.** The daemon refuses a corpus it cannot
//!   list with its own [`RunsError`] text, so the only way an empty document reaches this client
//!   is a garbled one — which becomes the same class of diagnostic rather than a table with
//!   nothing in it.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::paths::{state_dir, RUNS_LEAF};
use crate::proto::{Command, Frame, Meta};
use crate::runs::{self, render_runs, RunsReport, RUNS_LIMIT};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};
use crate::{default_config_path, status};

/// How long the daemon has to answer the query, from the moment it is written — [`statusclient`
/// ](crate::statusclient)'s wait, for the same reasons: a TCP attach's backfill burst is served
/// ahead of it, and nothing within it means the daemon is not answering, which is also what an
/// **older** daemon produces (it decodes the query to `Command::Unknown` and ignores it, §3
/// skew). The listing itself is a bounded readdir plus at most `RUNS_LIMIT` small trace reads
/// per service, not work worth a longer budget.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What one `afkd runs` invocation resolved to: a listing to print, or a diagnostic about the
/// corpus (or the daemon) it could not get one from. The CLI prints either and exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunsAnswer {
    /// The listing to print, on stdout; the command exits 0.
    Report(RunsReport),
    /// No listing: an unlistable corpus, or a daemon that was unreachable, refused, or never
    /// answered. The text goes to stderr and the command exits 1.
    Unanswered(String),
}

///
/// The endpoint is resolved exactly as `afkd top` resolves it: the invocation's `@host[:port]`
/// target wins, else the client `top { endpoint }`, else the local disk. So a config carrying
/// `top { endpoint }` sends a bare `afkd runs` to *that* daemon — one rule for every
/// daemon-facing verb.
///
/// Infallible, like `query_status`: the local arm needs no socket path, so there is no
/// `DefaultConfigPathError` to propagate — a home that does not resolve is the
/// [`AnchorUnset`](crate::RunsError::AnchorUnset) reason, printed at exit 1.
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on a
/// gated endpoint, a real terminal for the password prompt). The liftable logic is [`local`],
/// [`report_from_document`] and the [`drive`] loop over a plain channel, all unit-tested below;
/// `resolve_target` and `attach` are `top.rs`'s, already covered; `runs::collect` and
/// `render_runs` are covered in `runs.rs` and `parity.rs`; and `crates/cli/tests/e2e_runs.rs`
/// drives the whole thing against a real daemon over a real TCP bind.
pub fn query_runs(service: Option<String>, target: Option<String>) -> RunsAnswer {
    // Read afkd.conf best-effort for the client `top { }` defaults, exactly as `run_top` and
    // `query_status` do: a load failure just means no configured endpoint/password, not a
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
        None => return local(service.as_deref()),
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
                return RunsAnswer::Unanswered(format!(
                    "{} requires a password - set it in the client's `top {{ password }}`",
                    target.label()
                ));
            }
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => return RunsAnswer::Unanswered(err.message),
            }
        }
        Err(err) => return RunsAnswer::Unanswered(err.message),
    };

    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    if let Err(err) = write_frame(&mut write_half, &Frame::Command(Command::Runs { service })) {
        return RunsAnswer::Unanswered(format!("cannot send the query: {err}"));
    }
    // The reader runs on its own thread over the client's one line reader, rather than a read
    // timeout on the socket: a timeout mid-line would leave `read_line`'s partial bytes in an
    // unspecified state, while `read_loop` already caps every line and skips malformed ones. It
    // is detached and dies with this one-shot process.
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name("afkd-runs-read".into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();

    let endpoint = target.label();
    match drive(&frames_rx, ANSWER_WAIT, &endpoint) {
        Ok((json, now_ms)) => report_from_document(&json, now_ms, &endpoint),
        Err(message) => RunsAnswer::Unanswered(message),
    }
}

///
/// The base is the **default** one, ignoring a `runs_dir` relocation: this command loads no
/// config for its corpus, exactly as `afkd trace` does not, so the two stay consistent and a
/// relocated daemon answers the "no run corpus at …" reason rather than a half-truth.
fn local(service: Option<&str>) -> RunsAnswer {
    let base = state_dir().map(|state| state.join(RUNS_LEAF));
    match runs::collect(base.as_deref(), service, RUNS_LIMIT) {
        Ok(rows) => RunsAnswer::Report(render_runs(&rows, status::now_ms(), None)),
        Err(err) => RunsAnswer::Unanswered(err.to_string()),
    }
}

/// Render a served listing into the report `afkd runs` prints. `now_ms` is the **daemon's**
/// clock, carried on the answering frame, so every `WHEN` lands in its domain rather than this
/// client's.
///
/// A document that yields no rows is a diagnostic, not a table: the daemon refuses every corpus
/// it cannot list with its own reason, so an empty listing here can only be a garbled document
/// — and printing a bare header for it would be the one shape this command refuses to print.
fn report_from_document(json: &str, now_ms: u64, endpoint: &str) -> RunsAnswer {
    let rows = runs::from_document(json);
    if rows.is_empty() {
        return RunsAnswer::Unanswered(format!("the daemon at {endpoint} listed no runs"));
    }
    RunsAnswer::Report(render_runs(&rows, now_ms, Some(endpoint)))
}

/// Read frames until the daemon's answer arrives: `Ok((document, daemon clock))` for a
/// [`Meta::Runs`], `Err(text)` for a refusal it sent or a deadline that expired.
///
/// **Everything else is ignored** — the attach snapshot, the served backfill burst, live events
/// and log lines all flow on this same connection, and none of them is an answer. Held apart
/// from [`query_runs`]'s socket work so it is drivable from a plain channel, which is how the
/// timeout path is tested without a daemon.
fn drive(
    frames: &mpsc::Receiver<Frame>,
    wait: Duration,
    endpoint: &str,
) -> Result<(String, u64), String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err(silent(endpoint));
        };
        match frames.recv_timeout(remaining) {
            Ok(Frame::Meta(Meta::Runs { json, now_ms })) => return Ok((json, now_ms)),
            // The daemon considered the query and refused it — an unlistable corpus, or a
            // listing too large to frame. Its own text is what the operator reads.
            Ok(Frame::Meta(Meta::Error { message })) => return Err(message),
            Ok(_) => {}
            // A silent daemon and one that closed the connection are the same verdict here: no
            // answer came, and there is nothing to report about the runs.
            Err(_) => return Err(silent(endpoint)),
        }
    }
}

/// The diagnostic for a daemon that took the query and said nothing — which is also what an
/// **older** daemon produces, having decoded the query to `Command::Unknown` and ignored it.
fn silent(endpoint: &str) -> String {
    format!("the daemon at {endpoint} did not answer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::run_corpus;
    use crate::paths::RUNS_LEAF;
    use crate::proto::{Event, Log, LogStream, ServiceState, Trace, TraceEvent};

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
        let rows = runs::collect(Some(&home.path().join(RUNS_LEAF)), None, crate::RUNS_LIMIT)
            .expect("the corpus lists");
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
            json: json.to_string(),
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
    fn a_remote_listing_carries_every_column_the_local_one_does() {
        // The document is rendered by the *shared* renderer, so the columns cannot be a
        // remote-only subset. Asserted over the adversarial corpus, which carries a pool copy,
        // a long run id, all three outcomes and an unstamped duration.
        let RunsAnswer::Report(report) = report_from_document(&document(), NOW, ENDPOINT) else {
            panic!("a served listing is a report");
        };
        assert_eq!(report.lines.len(), 7, "{:?}", report.lines);
        assert!(
            report.lines[1].starts_with("SERVICE")
                && report.lines[1].contains("RUN")
                && report.lines[1].contains("WHEN")
                && report.lines[1].contains("TOOK")
                && report.lines[1].ends_with("OUTCOME"),
            "{:?}",
            report.lines[1]
        );
        let body = report.lines[2..].join("\n");
        assert!(body.contains("afkd__discuss+1"), "the pool copy: {body}");
        assert!(
            body.contains("260905-101831-card-DW0mkCWQ-1"),
            "the run id crosses whole: {body}"
        );
        for outcome in ["ok", "failed", "unfinished"] {
            assert!(body.contains(outcome), "the {outcome} row: {body}");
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
    fn the_drive_loop_ignores_everything_but_the_runs_answer() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events — and only then the answer. Every one of those names the
        // daemon, and none of them is a listing.
        let document = document();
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
                now_ms: NOW,
            }),
            answer(&document, NOW),
        ]);
        let (json, now_ms) = drive(&rx, FAST_WAIT, ENDPOINT).expect("the answer arrives last");
        assert_eq!(json, document, "the document crosses verbatim");
        assert_eq!(now_ms, NOW, "the daemon's clock crosses with it");
    }

    #[test]
    fn a_daemon_that_never_answers_times_out_honestly() {
        // A daemon that says plenty and answers nothing — which is exactly what an **older**
        // daemon does, decoding the query to `Command::Unknown` and ignoring it. The report is
        // that it did not answer, naming the endpoint; it is never a listing.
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
        // The daemon's refusals — every `RunsError` it can raise against its own corpus, plus
        // the frame cap — reach the operator as their own text rather than as a generic
        // timeout, and they resolve at once rather than burning the wait.
        for message in [
            "no run corpus at /home/you/.local/state/afkd/runs",
            "lunchbox::develop has run dirs, but none recorded a fire",
            "the run listing is 70000 bytes, over the wire's 65536-byte frame limit",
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
