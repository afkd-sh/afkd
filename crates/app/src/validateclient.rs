//! `afkd @host validate`: would the config on that host's disk still load, asked of the
//! daemon that would apply it, without applying anything. Remote only on an explicit target:
//! letting a configured `top { endpoint }` redirect it would make `afkd validate ./my.conf`
//! report on another machine's config. A document this build cannot decode is no verdict,
//! since an empty card would render `✓ : valid` about a config nobody read.

use std::sync::mpsc;
use std::time::Duration;

use crate::card::{from_document, ValidateCard};
use crate::client;
use crate::proto::{Command, Frame, Meta};

/// How long the daemon has to answer: re-reading one file is bounded work, so five seconds
/// without an answer is not a daemon still working.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What one `afkd @host validate` resolved to: a card, printed through the same renderer as a
/// local run, or a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidateAnswer {
    /// The card; the exit code follows its `n_errors`, as locally.
    Card(ValidateCard),
    /// No card: the daemon did not answer, or served one this build cannot decode. Exit 1 with
    /// no verdict line, so a script never reads "could not ask" as "invalid".
    Unanswered(String),
}

/// Asks the daemon at `host` whether its own config still loads. The target is required, so a
/// configured endpoint can never redirect it. Needs a live daemon, so
/// `e2e_remote_validate.rs` covers this body.
#[must_use]
pub fn query_validate(host: String) -> ValidateAnswer {
    // `None` is unreachable with an explicit target; kept truthful rather than `expect`-ed.
    let Some(mut target) = client::remote(Some(host)) else {
        return ValidateAnswer::Unanswered("no daemon to ask: name one with @host[:port]".into());
    };
    let frames = match client::ask(&mut target, Command::Validate, "afkd-validate-read") {
        Ok(frames) => frames,
        Err(message) => return ValidateAnswer::Unanswered(message),
    };
    let endpoint = target.label();
    answer(drive(&frames, ANSWER_WAIT, &endpoint), &endpoint)
}

/// Folds [`drive`]'s result into the answer: an undecodable document is unanswered, never an
/// empty card.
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

/// Reads frames until the answer, `Ok(document)` or `Err(text)`; everything else is ignored.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, endpoint: &str) -> Result<String, String> {
    client::await_frame(frames, wait, |frame| match frame {
        Frame::Meta(Meta::Validate { json }) => Some(Ok(json)),
        // A refusal, in the daemon's own text.
        Frame::Meta(Meta::Error { message }) => Some(Err(message)),
        _ => None,
    })
    .unwrap_or_else(|| Err(client::silent(endpoint)))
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
    fn the_drive_loop_settles_only_on_its_answer_or_a_refusal() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events — and then the *other two* served queries' answers,
        // which share this mux and are not this one (a dashboard on the same connection
        // produces them continuously) — and only then the tail. The answer's document
        // crosses verbatim; the daemon's two refusals reach the operator as their own text
        // and resolve at once rather than burning the wait. A daemon that says plenty and
        // answers nothing (what an **older** daemon does) or closes the
        // connection did not answer, naming the endpoint — never a verdict about the config,
        // which is what keeps "could not ask" out of exit 0 *and* out of a printed `invalid`.
        let document = to_document(&validation_fixture());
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
            Frame::Meta(Meta::Doctor {
                json: r#"{"findings":[]}"#.into(),
            }),
        ];
        let refusal = |message: &str| {
            Frame::Meta(Meta::Error {
                message: message.to_owned(),
            })
        };
        let capped = "the findings card is 70000 bytes, over the wire's 65536-byte frame limit";
        let unanswered = Err(format!("the daemon at {ENDPOINT} did not answer"));
        for (label, tail, close, want) in [
            (
                "the answer",
                Some(Frame::Meta(Meta::Validate {
                    json: document.clone(),
                })),
                false,
                Ok(document.clone()),
            ),
            (
                "no config",
                Some(refusal("this daemon has no config to check")),
                false,
                Err("this daemon has no config to check".to_owned()),
            ),
            (
                "an over-cap card",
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

    #[test]
    fn an_undecodable_document_is_unanswered_and_never_an_empty_card() {
        // The sharpest edge, and the one place the whole exit-code contract can be lost
        // silently: folding a garbled document into an empty card the way `runs`/`doctor` fold
        // theirs would print `✓ : valid` and exit **0** about a config nobody read. Driven over
        // every degenerate shape the wire can hand a client, and asserted on the *answer* —
        // `from_document` returning `None` is not enough on its own, since the decision about
        // what a `None` means lives here.
        for garbage in [
            "{not json",
            r#"{"rows":[]}"#,
            "",
            "null",
            r#"{"config_path":"/etc/afkd.conf"}"#,
        ] {
            assert_eq!(
                answer(Ok(garbage.to_owned()), ENDPOINT),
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
