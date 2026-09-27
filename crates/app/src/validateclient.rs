//! The `afkd @host validate` read (ADR-0079 §2g): the dry run a reload is not — "would the
//! config sitting on that host's disk right now still load?", asked of the daemon that would
//! have to apply it, and answered without applying anything.
//!
//! The [`statusclient`](crate::statusclient) / [`doctorclient`](crate::doctorclient) twin, with
//! `doctor`'s grammar for `doctor`'s reason: `validate` goes remote **only** on an explicit
//! `@host[:port]` target. It is the other command that names a local file, so letting a
//! configured `top { endpoint }` redirect a bare invocation would make `afkd validate ./my.conf`
//! silently report on another machine's config. There is therefore no local arm here at all —
//! `main` keeps the local pass where it always was — and [`query_validate`] takes the host by
//! value. The stored `top { password }` is still read, for a gated endpoint.
//!
//! Two things shape the module, and each is a pure function below so the whole table is
//! testable without a daemon:
//!
//! - **The answer arrives behind a burst.** A TCP attach replays the snapshot and the whole
//!   served run-tree/log backfill before it ever reads the command, so [`drive`] must read past
//!   every frame that is not the answer rather than settle on the first thing it sees.
//! - **A document this build cannot decode is not a verdict.** Unlike its siblings — which
//!   degrade a garbled document to an empty listing or report, each of which renders as an
//!   honest "nothing here" — an empty *card* would render as `✓ : valid`, a green verdict about
//!   a config nobody read. So [`card::from_document`](crate::card::from_document) returns an
//!   `Option` and a `None` becomes [`Unanswered`](ValidateAnswer::Unanswered): stderr, exit 1,
//!   never a verdict line.
//!
//! No clock rides with the answer. A findings card is a statement about a file's contents, not
//! about a moment, so — like a readiness report and unlike a status document — it carries no
//! absolute stamp for a client to render an age from (see [`Meta::Validate`]).

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::card::{from_document, ValidateCard};
use crate::default_config_path;
use crate::proto::{Command, Frame, Meta};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};

/// How long the daemon has to answer the query, from the moment it is written. The 5s its
/// read-only siblings pay, and deliberately **not** `doctor`'s 30s: this query makes the daemon
/// re-read one small file and compose a card — a bounded read with no spawn and no network — so
/// a daemon that has not answered in five seconds is not a daemon that is still working.
/// Nothing within it means the daemon is not answering, which is also what an **older** daemon
/// produces (it decodes the query to `Command::Unknown` and ignores it, §3 skew).
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What one `afkd @host validate` invocation resolved to: a findings card to print, or a
/// diagnostic about the daemon it could not get one from. The CLI prints either and exits — the
/// card through the same `render::validate_card` a local run prints, so the two transports
/// cannot word one config's faults differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidateAnswer {
    /// The card to print: findings to stderr, verdict to stdout, with the exit code following
    /// its own `n_errors` — 0 clean, 1 not, exactly as a local `validate`'s does.
    Card(ValidateCard),
    /// No card: the daemon was unreachable, refused the query, never answered it, or served a
    /// document this build cannot decode. The text goes to stderr and the command exits **1**
    /// with no verdict line at all — so a script can never read "could not ask" as "invalid".
    Unanswered(String),
}

/// Ask the daemon at `host` whether **its own** config still loads (ADR-0079 §2g).
///
/// The endpoint is resolved through `resolve_target` like every other daemon-facing verb, so a
/// portless target gains `:8788` and a stored `top { password }` is sent — but the target itself
/// is required rather than optional, so a configured `top { endpoint }` can never redirect this
/// command (see the module docs).
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on a
/// gated endpoint, a real terminal for the password prompt). The liftable logic is the [`drive`]
/// loop over a plain channel, unit-tested below, and `card::from_document`, tested beside its
/// composer; `resolve_target` and `attach` are `top.rs`'s, already covered; and
/// `crates/cli/tests/e2e_remote_validate.rs` drives the whole thing against a real daemon over a
/// real TCP bind.
pub fn query_validate(host: String) -> ValidateAnswer {
    // Read afkd.conf best-effort for the client `top { }` password, exactly as `run_top` and
    // `query_doctor` do: a load failure just means no stored credential, not a fatal. The
    // configured `endpoint` cannot win here — `resolve_target` prefers the explicit target, and
    // this command always has one.
    let config = default_config_path()
        .ok()
        .and_then(|p| crate::load_quiet(p).ok());
    let spec = resolve_target(Some(host), config.as_ref());
    let Some(addr) = spec.addr else {
        // Unreachable in practice: `resolve_target` yields `None` only with no target and no
        // configured endpoint, and this command always carries one. Kept truthful rather than
        // `expect`-ed, since a parser that let an empty target through would panic here.
        return ValidateAnswer::Unanswered("no daemon to ask: name one with @host[:port]".into());
    };
    let mut target = Target::Tcp {
        addr,
        password: spec.stored_password,
    };

    let attached = match attach(&target) {
        Ok(attached) => attached,
        // The endpoint is gated and this dial carried no password (ADR-0060 §6 amendment):
        // prompt once and redial, the two-step `run_top` takes. An **empty** answer (an EOF on
        // a scripted invocation, which reads back as `Ok("")`) must not be redialled with: that
        // would send an empty password and report the daemon's generic reject instead of the
        // missing-credential fault the operator actually has.
        Err(err) if err.challenged => {
            let entered = prompt_password().unwrap_or_default();
            if entered.is_empty() {
                return ValidateAnswer::Unanswered(format!(
                    "{} requires a password - set it in the client's `top {{ password }}`",
                    target.label()
                ));
            }
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => return ValidateAnswer::Unanswered(err.message),
            }
        }
        Err(err) => return ValidateAnswer::Unanswered(err.message),
    };

    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    if let Err(err) = write_frame(&mut write_half, &Frame::Command(Command::Validate)) {
        return ValidateAnswer::Unanswered(format!("cannot send the query: {err}"));
    }
    // The reader runs on its own thread over the client's one line reader, rather than a read
    // timeout on the socket: a timeout mid-line would leave `read_line`'s partial bytes in an
    // unspecified state, while `read_loop` already caps every line and skips malformed ones. It
    // is detached and dies with this one-shot process.
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name("afkd-validate-read".into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();

    let endpoint = target.label();
    answer(drive(&frames_rx, ANSWER_WAIT, &endpoint), &endpoint)
}

/// Fold what [`drive`] resolved to into the answer the CLI prints — the decision the module docs
/// call the second thing shaping this client, held apart from the socket work so it is asserted
/// rather than inspected.
///
/// A document this build cannot decode is an **unanswered** query, never an empty card. That is
/// the whole divergence from `runs`/`doctor`, whose empty degradations render as an honest
/// "nothing here": an empty card renders `✓ : valid`, a green verdict about a config nobody
/// read, which is exactly what the exit-code contract exists to prevent.
fn answer(document: Result<String, String>, endpoint: &str) -> ValidateAnswer {
    match document {
        Ok(json) => match from_document(&json) {
            Some(card) => ValidateAnswer::Card(card),
            None => ValidateAnswer::Unanswered(format!(
                "the daemon at {endpoint} served a findings card this build cannot read"
            )),
        },
        Err(message) => ValidateAnswer::Unanswered(message),
    }
}

/// Read frames until the daemon's answer arrives: `Ok(document)` for a [`Meta::Validate`],
/// `Err(text)` for a refusal it sent or a deadline that expired.
///
/// **Everything else is ignored** — the attach snapshot, the served backfill burst, live events
/// and log lines all flow on this same connection, and none of them is an answer. Held apart
/// from [`query_validate`]'s socket work so it is drivable from a plain channel, which is how
/// the timeout path is tested without a daemon.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, endpoint: &str) -> Result<String, String> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return Err(silent(endpoint));
        };
        match frames.recv_timeout(remaining) {
            Ok(Frame::Meta(Meta::Validate { json })) => return Ok(json),
            // The daemon considered the query and refused it — a host with no config to check,
            // or a card too large to frame. Its own text is what the operator reads.
            Ok(Frame::Meta(Meta::Error { message })) => return Err(message),
            Ok(_) => {}
            // A silent daemon and one that closed the connection are the same verdict here: no
            // answer came, and there is nothing to report about the config.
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
    use crate::card::to_document;
    use crate::parity::validation_fixture;
    use crate::proto::{Event, Log, LogStream, ServiceState, Trace, TraceEvent};

    /// The endpoint every case reports against — a real `host:port`, the shape `resolve_target`
    /// normalizes to.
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
    fn the_drive_loop_ignores_everything_but_the_validate_answer() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events — and then the *other two* served queries' answers,
        // which share this mux and are not this one.
        let document = to_document(&validation_fixture());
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
                json: r#"{"findings":[]}"#.into(),
            }),
            Frame::Meta(Meta::Validate {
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
        // that it did not answer, naming the endpoint; it is never a verdict about the config,
        // which is what keeps "could not ask" out of exit 0 *and* out of a printed `invalid`.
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
    fn an_undecodable_document_is_unanswered_and_never_an_empty_card() {
        // Driven over every degenerate shape the wire can hand a client, and asserted on the
        // *answer* — `from_document` returning `None` is not enough on its own, since the
        // decision about what a `None` means lives here.
        for garbage in [
            "{not json",
            r#"{"rows":[]}"#,
            "",
            "null",
            r#"{"config_path":"/etc/afkd.conf"}"#,
        ] {
            assert_eq!(
                answer(Ok(garbage.to_string()), ENDPOINT),
                ValidateAnswer::Unanswered(format!(
                    "the daemon at {ENDPOINT} served a findings card this build cannot read"
                )),
                "{garbage}"
            );
        }
        // The other two arms, so the guard above is not a blanket refusal: a real document is a
        // card, and a refusal the daemon worded keeps its own text.
        let card = validation_fixture();
        assert_eq!(
            answer(Ok(to_document(&card)), ENDPOINT),
            ValidateAnswer::Card(card),
            "a readable document is the card the daemon composed"
        );
        assert_eq!(
            answer(Err("this daemon has no config to check".into()), ENDPOINT),
            ValidateAnswer::Unanswered("this daemon has no config to check".into()),
        );
    }

    #[test]
    fn a_meta_error_is_reported_verbatim() {
        // The daemon's two refusals reach the operator as their own text rather than as a
        // generic timeout, and they resolve at once rather than burning the wait.
        for message in [
            "this daemon has no config to check",
            "the findings card is 70000 bytes, over the wire's 65536-byte frame limit",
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
