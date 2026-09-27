//! The `afkd status` read, both transports (ADR-0079 §2b): the local per-home snapshot
//! file plus the run-lock, and the same question asked of another daemon over the control
//! wire.
//!
//! Which one runs is [`resolve_target`]'s decision, the very precedence `afkd top` and the
//! one-shot control verbs take — an explicit `@host[:port]` wins over a configured `top {
//! endpoint }`, and neither means the local UDS. The local arm is byte-for-byte the read
//! it always was; the remote arm attaches, asks [`Command::Status`], and renders the
//! daemon's answer.
//!
//! Two things make the remote arm more than a socket read, and each is a pure function
//! below so the whole table is testable without a daemon:
//!
//! - **The answer arrives behind a burst.** A TCP attach replays the snapshot and the whole
//!   served run-tree/log backfill before it ever reads the command, so [`drive`] must read
//!   past every frame that is not the answer rather than settle on the first thing it sees.
//! - **The clock must not cross the machine.** The document is absolute epoch stamps, so the
//!   daemon's own `now_ms` rides with it and [`report_from_document`] passes that straight
//!   through as [`render_status`]'s `now`. Nothing here ever subtracts a local
//!   `SystemTime` from a remote stamp.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::proto::{Command, Frame, Meta};
use crate::status::render_status;
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};
use crate::{default_config_path, StatusReport};

/// How long the daemon has to answer the query, from the moment it is written. Generous
/// because a TCP attach's backfill burst is served ahead of it, and matched to the
/// dashboard's own `HANDSHAKE_TIMEOUT`: nothing within it means the daemon is not
/// answering — which is also what an **older** daemon produces, since it decodes the query
/// to `Command::Unknown` and ignores it (§3 skew).
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What one `afkd status` invocation resolved to: a report to print, or a diagnostic about
/// the daemon it could not get one from. The CLI prints either and exits — keeping the
/// printing there is what leaves the local arm's output byte-identical to what it has
/// always been.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusAnswer {
    /// The report to print, on stdout; the exit code follows its `running` bit.
    Report(StatusReport),
    /// No report: the daemon was unreachable, refused, or never answered. The text goes to
    /// stderr and the command exits 1.
    Unanswered(String),
}

/// Read one daemon's status (ADR-0059, ADR-0079 §2b) — the local snapshot when the resolved
/// target is the local socket, else the document the named daemon serves over its control
/// wire.
///
/// The endpoint is resolved exactly as `afkd top` resolves it: the invocation's
/// `@host[:port]` target wins, else the client `top { endpoint }`, else the local socket. So
/// a config carrying `top { endpoint }` sends a bare `afkd status` to *that* daemon — one
/// rule for every daemon-facing verb, documented in `docs/cli.md` rather than special-cased
/// here.
///
/// Infallible, unlike `run_top`/`run_control`: neither arm needs the socket **path**, so
/// there is no `DefaultConfigPathError` to propagate. A home that does not resolve degrades
/// the local read to its truthful "not running" report (exit 1), exactly as it always
/// has — this command's answer to a missing home is the report, not the config banner.
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on
/// a gated endpoint, a real terminal for the password prompt). The liftable logic is
/// [`local`], [`report_from_document`] and the [`drive`] loop over a plain channel, all
/// unit-tested below; `resolve_target` and `attach` are `top.rs`'s, already covered; and
/// `crates/cli/tests/e2e_status.rs` drives the whole thing against a real daemon over a real
/// TCP bind.
pub fn query_status(target: Option<String>) -> StatusAnswer {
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
        None => return local(),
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
                return StatusAnswer::Unanswered(format!(
                    "{} requires a password - set it in the client's `top {{ password }}`",
                    target.label()
                ));
            }
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => return StatusAnswer::Unanswered(err.message),
            }
        }
        Err(err) => return StatusAnswer::Unanswered(err.message),
    };

    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    if let Err(err) = write_frame(&mut write_half, &Frame::Command(Command::Status)) {
        return StatusAnswer::Unanswered(format!("cannot send the query: {err}"));
    }
    // The reader runs on its own thread over the client's one line reader, rather than a
    // read timeout on the socket: a timeout mid-line would leave `read_line`'s partial bytes
    // in an unspecified state, while `read_loop` already caps every line and skips malformed
    // ones. It is detached and dies with this one-shot process.
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name("afkd-status-read".into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();

    let endpoint = target.label();
    match drive(&frames_rx, ANSWER_WAIT, &endpoint) {
        Ok((json, now_ms)) => StatusAnswer::Report(report_from_document(&json, now_ms, &endpoint)),
        Err(message) => StatusAnswer::Unanswered(message),
    }
}

/// The **local** read (ADR-0059), unchanged: the per-home status snapshot file plus the
/// run-lock for liveness, rendered with this machine's own clock — which is the right clock,
/// because the daemon that wrote the file shares it.
fn local() -> StatusAnswer {
    let snapshot = crate::status_file_path()
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok());
    let pid = crate::running_instance_pid();
    StatusAnswer::Report(render_status(
        snapshot.as_deref(),
        pid,
        crate::status::now_ms(),
        None,
    ))
}

/// Render a served status document into the report `afkd status` prints. `now_ms` is the
/// **daemon's** clock, carried on the answering frame, so every relative age lands in its
/// domain rather than this client's.
///
/// A daemon that answered is running, so liveness is read off the document's own `pid`
/// rather than off a run-lock on a filesystem this client cannot see. The defensive
/// `unwrap_or` on a field `StatusModel::new` always stamps is `render_service_line`'s idiom
/// throughout: a garbled document degrades to a truthful-shaped report, never a panic.
fn report_from_document(json: &str, now_ms: u64, endpoint: &str) -> StatusReport {
    let pid = serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v["pid"].as_u64())
        .unwrap_or(0) as u32;
    render_status(Some(json), Some(pid), now_ms, Some(endpoint))
}

/// Read frames until the daemon's answer arrives: `Ok((document, daemon clock))` for a
/// [`Meta::Status`], `Err(text)` for a refusal it sent or a deadline that expired.
///
/// **Everything else is ignored** — the attach snapshot, the served backfill burst, live
/// events and log lines all flow on this same connection, and none of them is an answer.
/// Held apart from [`query_status`]'s socket work so it is drivable from a plain channel,
/// which is how the timeout path is tested without a daemon (and why `wait` is a parameter
/// rather than an `AFKD_*_MS` knob).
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
            Ok(Frame::Meta(Meta::Status { json, now_ms })) => return Ok((json, now_ms)),
            // The daemon considered the query and refused it — no status handle, or a
            // document too large to frame. Its own text is what the operator reads.
            Ok(Frame::Meta(Meta::Error { message })) => return Err(message),
            Ok(_) => {}
            // A silent daemon and one that closed the connection are the same verdict here:
            // no answer came, and there is nothing to report about the services.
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
    use crate::proto::{Event, Log, LogStream, ServiceState, Trace, TraceEvent};

    /// The endpoint every case reports against — a real `host:port`, the shape
    /// `resolve_target` normalizes to.
    const ENDPOINT: &str = "orion:8788";

    /// A status document as a *live* daemon really serves one: two `::`-qualified services,
    /// one mid-fire with a unicode breadcrumb and a live `fire_started_ms`, one settled with
    /// a completed fire, non-zero usage on both. `started_ms` sits 2h14m before `NOW` and
    /// the last fire 8s before it, in the **daemon's** clock domain.
    const NOW: u64 = 1_756_908_000_000;

    fn document() -> String {
        let started = NOW - (2 * 3600 + 14 * 60) * 1000;
        let last_ok = NOW - 8_000;
        let fire_started = NOW - 41 * 60 * 1000 - 3_000;
        format!(
            r#"{{"pid":8123,"config_path":"/h/.config/afkd/afkd.conf","started_ms":{started},
              "updated_ms":{NOW},"exited_ms":null,"exit_reason":null,"services":[
              {{"name":"lunchbox::develop","state":"busy","fires":12,"failures":0,"errors":0,
                "breadcrumb":"claim card · München","last_error":null,"last_fire":null,
                "tokens":184320,"turns":9,"cost":3.10,"busy_ms":0,
                "fire_started_ms":{fire_started}}},
              {{"name":"noodles::discuss","state":"idle","fires":3,"failures":1,"errors":0,
                "breadcrumb":null,"last_error":"boom","last_fire":
                  {{"at_ms":{last_ok},"outcome":"ok","duration_ms":372000}},
                "tokens":4096,"turns":2,"cost":0.92,"busy_ms":372000,"fire_started_ms":null}}]}}"#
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
            json: json.to_string(),
            now_ms,
        })
    }

    #[test]
    fn a_remote_report_uses_the_daemons_clock_not_the_clients() {
        // The document is absolute epoch stamps in the *daemon's* domain, so the
        // relative ages are only right when they are computed against the clock that rode
        // with it. Driven at the daemon's `NOW`: 2h14m of uptime and an 8s-old last fire.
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
                "a six-hour skew must move the last-fire age: {:?}",
                wrong.lines[2]
            );
        }
    }

    #[test]
    fn a_remote_report_carries_every_column_the_local_one_does() {
        // The document is rendered by the *shared* renderer, so the columns cannot be a
        // remote-only subset. Asserted over the rich fixture, whose busy service carries a
        // live run tail and a non-ASCII breadcrumb and whose idle one carries counters, a
        // cost and a last-fire age.
        let report = report_from_document(&document(), NOW, ENDPOINT);
        assert_eq!(report.lines.len(), 3, "{:?}", report.lines);
        let busy = &report.lines[1];
        assert!(busy.contains("lunchbox::develop"), "{busy:?}");
        assert!(busy.contains("busy"), "{busy:?}");
        assert!(busy.contains("fires 12"), "{busy:?}");
        assert!(busy.contains("fail 0"), "{busy:?}");
        assert!(busy.contains("run 41m03s"), "the live tail: {busy:?}");
        assert!(busy.contains("$3.10"), "{busy:?}");
        assert!(
            busy.contains("[claim card · München]"),
            "the breadcrumb survives the wire: {busy:?}"
        );
        let idle = &report.lines[2];
        assert!(idle.contains("noodles::discuss"), "{idle:?}");
        assert!(
            idle.contains("fires 3") && idle.contains("fail 1"),
            "{idle:?}"
        );
        assert!(
            idle.contains("run 6m12s") && idle.contains("$0.92"),
            "{idle:?}"
        );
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
    fn the_drive_loop_ignores_everything_but_the_status_answer() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill
        // burst (tree then log), live events and log lines — and only then the answer. Every
        // one of those names the daemon, and none of them is a report.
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
            Frame::Meta(Meta::Quitting),
            answer(&document(), NOW),
        ]);
        let (json, now_ms) = drive(&rx, FAST_WAIT, ENDPOINT).expect("the answer arrives last");
        assert_eq!(json, document(), "the document crosses verbatim");
        assert_eq!(now_ms, NOW, "the daemon's clock crosses with it");
    }

    #[test]
    fn a_daemon_that_never_answers_times_out_honestly() {
        // A daemon that says plenty and answers nothing — which is exactly what an
        // **older** daemon does, decoding the query to `Command::Unknown` and ignoring it.
        // The report is that it did not answer, naming the endpoint; it is never a report
        // about the services.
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
        // The daemon's two refusals — no status handle, and a document over the frame cap —
        // reach the operator as their own text rather than as a generic timeout, and they
        // resolve at once rather than burning the wait.
        for message in [
            "this daemon has no status snapshot",
            "the status document is 70000 bytes, over the wire's 65536-byte frame limit",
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
