//! The one-shot **queue client** (ADR-0079 §2e): `afkd queue [NAME] [WIDTH]`, the seventh
//! operator verb — and the scripted twin of the dashboard's `+`/`-`.
//!
//! It is [`run_reload`](crate::run_reload)'s shape — the same [`resolve_target`] precedence,
//! the same [`attach`], the same single-prompt redial, the same reader seam — with three forms
//! rather than one, and each decision-shaped step is a pure function below so the whole table
//! is testable without a daemon:
//!
//! - **The two read forms send no frame at all.** [`attach`] already hands back the snapshot,
//!   and every [`ServiceState`] on it carries its lane *and* that lane's live width (the
//!   daemon stamps `queue_parallelism` off the registry on the way out, never off the config).
//!   So `afkd queue` folds that snapshot into one row per lane and `afkd queue heavy` reads one
//!   number out of it — both reporting the daemon's **runtime** width, and both answerable
//!   while the daemon is draining, since neither reaches the inbound-command drain guard.
//! - **Absence is the silence, not `0`.** `queue_parallelism` is an `Option` on the wire
//!   (ADR-0079 §2h): the key is missing when the daemon sent none — wire skew, or a husk entry
//!   that learned its lane from a live `Queued` event. Printing a width for a lane nobody
//!   reported one for would hand a script a number off nothing, so a read that folds to
//!   absence is a reason at exit 1 instead. A reported `0` is a width like any other and is
//!   printed as `0`.
//! - **The set form's answer is broadcast, not addressed.** [`Meta::QueueParallelism`] goes to
//!   every attached client, so [`classify`] matches on the **lane** and reads past a frame
//!   naming a different one. A concurrent change to the *same* lane by another operator is
//!   read as this one's answer — the coalescing `reloadclient` already accepts and documents,
//!   and the reason the wire is absolute rather than a delta.
//!
//! A lane **declared but named by no service** is invisible to the two read forms (the
//! snapshot is per service) while the set form still reaches it (the registry mints a slot for
//! every declared lane at boot). That asymmetry is deliberate: the reads report the lanes work
//! is actually queued on, and the set reports what the daemon did.

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use afkd_config::fold_name;
use unicode_width::UnicodeWidthStr;

use crate::control::Report;
use crate::proto::{Command, Frame, Meta, ServiceState};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};
use crate::{default_config_path, socket_path, DefaultConfigPathError, Outcome};

/// How long the daemon has to broadcast the lane's effective width, from the moment the
/// command is written. [`statusclient`](crate::statusclient)'s 5s rather than
/// [`reloadclient`](crate::reloadclient)'s 30s: this bounds one mutex write and a broadcast,
/// not a config rebuild.
///
/// It is also the **skew** path. A daemon predating the wire command decodes it to
/// `Command::Unknown` and ignores it, which is indistinguishable from a daemon that is simply
/// not answering — so [`silent`] says only what it knows.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// The gutter between the lane column and its width in the bare listing — `runs`' two spaces.
const GUTTER: usize = 2;

/// Read or set a queue lane's parallelism on a running daemon (ADR-0079 §2e) — one line per
/// fact on stdout (exit 0) or one reason on stderr (exit 1), no terminal, no dashboard.
///
/// Three forms, chosen by what was typed: no lane lists every lane the daemon's services name
/// with its current width, a lane alone prints that width as a bare number (a script's whole
/// reason for calling this), and a lane with a width sets it — **absolutely**, matching the
/// wire, so two callers in the same second cannot stack.
///
/// The endpoint is resolved exactly as `afkd top` resolves it: the invocation's `@host[:port]`
/// target wins, else the client `top { endpoint }`, else the local control socket. HOME-unset
/// propagates through `socket_path`'s `?` to `main`'s config banner (exit 1), like every other
/// mode.
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on a
/// gated endpoint, a real terminal for the password prompt). The liftable decision logic is
/// [`lanes`], [`list_report`], [`read_report`], [`classify`] and the [`drive`] loop over a
/// plain channel, all unit-tested below; `resolve_target` and `attach` are `top.rs`'s, already
/// covered; and `crates/cli/tests/e2e_queue.rs` drives the whole thing against a real daemon
/// over both a real socket and a real TCP bind.
pub fn run_queue(
    queue: Option<String>,
    parallelism: Option<u32>,
    target: Option<String>,
) -> Result<Outcome, DefaultConfigPathError> {
    // Read afkd.conf best-effort for the client `top { }` defaults, exactly as `run_top` and
    // `run_reload` do: a load failure just means no configured endpoint/password, not a fatal.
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
        services,
        ..
    } = attached;
    let endpoint = target.label();

    // Canonicalize the operand once, before anything reads or writes it — see
    // [`canonical_lane`].
    let queue = queue.map(|written| canonical_lane(&services, written));

    let report = match (queue, parallelism) {
        // The read forms are answered off the snapshot already in hand: no frame is written,
        // no reader thread is spawned, and nothing waits.
        (None, _) => list_report(&services, &endpoint),
        (Some(queue), None) => read_report(&services, &queue, &endpoint),
        (Some(queue), Some(parallelism)) => {
            let command = Command::QueueParallelism {
                queue: queue.clone(),
                parallelism,
            };
            if let Err(err) = write_frame(&mut write_half, &Frame::Command(command)) {
                return Ok(refuse(&format!("cannot send the command: {err}")));
            }
            // The reader runs on its own thread over the client's one line reader, rather
            // than a read timeout on the socket: a timeout mid-line would leave `read_line`'s
            // partial bytes in an unspecified state, while `read_loop` already caps every line
            // and skips malformed ones. It is detached and dies with this one-shot process.
            let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
            thread::Builder::new()
                .name("afkd-queue-read".into())
                .spawn(move || read_loop(reader, frames_tx))
                .ok();
            drive(&frames_rx, ANSWER_WAIT, &queue, &endpoint)
        }
    };
    if report.ok {
        println!("{}", report.line);
        Ok(Outcome::Success)
    } else {
        eprintln!("{}", report.line);
        Ok(Outcome::Failure)
    }
}

/// The operand as the **daemon** spells it: the snapshot lane whose name folds equal to
/// `written`, or `written` itself when the snapshot names no such lane.
///
/// A lane name is a name, so `afkd queue Develop` addresses lane `develop`. Done once, at the
/// top of [`run_queue`], because one rebind fixes all three things the operand feeds — the
/// read ([`read_report`]), the [`Command::QueueParallelism`] frame, and the answer match
/// ([`classify`]) — and because it keeps the daemon's own lane registry byte-exact: what it is
/// handed is already the spelling it minted, so the daemon still never folds a lane. A lane
/// nothing on the snapshot names is left exactly as typed, so the refusal quotes the operator.
fn canonical_lane(services: &[ServiceState], written: String) -> String {
    lanes(services)
        .into_iter()
        .map(|(lane, _)| lane)
        .find(|lane| fold_name(lane) == fold_name(&written))
        .unwrap_or(written)
}

/// Every lane the snapshot's services name, deduplicated and sorted by name, each folded to
/// the **widest** width its services report (`None` ⇒ no service on it reported one).
///
/// Widest rather than first: a husk entry that learned its lane from a live `Queued` event
/// reports nothing beside a real card reporting `3`, and the lane's truth is `3`. `Option`'s
/// own `Ord` ranks `None < Some(0)`, so the same `max` folds absence away without a special
/// case and a reported `Some(0)` still beats it. The empty name is not a lane — it is how a
/// lane-less service spells "none" — so it never becomes a row.
fn lanes(services: &[ServiceState]) -> Vec<(String, Option<u32>)> {
    let mut widths: BTreeMap<&str, Option<u32>> = BTreeMap::new();
    for service in services.iter().filter(|s| !s.queue.is_empty()) {
        let width = widths.entry(service.queue.as_str()).or_default();
        *width = (*width).max(service.queue_parallelism);
    }
    widths
        .into_iter()
        .map(|(lane, width)| (lane.to_string(), width))
        .collect()
}

/// The bare `afkd queue` listing — one aligned row per lane — or the reason there is none.
///
/// Two reasons, both exit 1 rather than an empty table (`runsclient`'s rule: an empty listing
/// is a reason, not a bare header). A daemon whose services name no lane at all has nothing to
/// list; a listing with **any** unknown width refuses as a whole, because the only thing that
/// produces one today is a whole-daemon skew and a table that silently dropped a lane would
/// contradict the promise that this lists every lane.
fn list_report(services: &[ServiceState], endpoint: &str) -> Report {
    let lanes = lanes(services);
    if lanes.is_empty() {
        return Report::fail(format!(
            "afkd queue: the daemon at {endpoint} has no queues"
        ));
    }
    // Every lane's width, or nothing at all: the `collect` short-circuits on the first lane
    // no service reported one for, so the refusal is decided before a single row is formatted
    // and the print path never has to unwrap.
    let Some(lanes): Option<Vec<(&str, u32)>> = lanes
        .iter()
        .map(|(lane, width)| width.map(|width| (lane.as_str(), width)))
        .collect()
    else {
        return Report::fail(unreported(endpoint));
    };
    // Terminal cells, not bytes: a wide-unicode lane name must not shear the column.
    let column = lanes
        .iter()
        .map(|(lane, _)| lane.width())
        .max()
        .unwrap_or_default();
    let rows: Vec<String> = lanes
        .iter()
        .map(|(lane, width)| {
            let pad = " ".repeat(column.saturating_sub(lane.width()) + GUTTER);
            format!("{lane}{pad}parallelism {width}")
        })
        .collect();
    Report::ok(rows.join("\n"))
}

/// One lane's width as a **bare number** — what `$(afkd queue heavy)` captures — or the reason
/// there is none.
///
/// The lane is matched byte-exact against the spelling the daemon uses (the resolved,
/// canonical name the listing prints). The operand *becomes* that spelling before it gets
/// here: [`run_queue`] folds it onto the snapshot's lane by case first, so the match itself
/// resolves nothing and a lane the daemon does not name arrives — and is reported — exactly
/// as the operator wrote it.
fn read_report(services: &[ServiceState], queue: &str, endpoint: &str) -> Report {
    let Some((_, width)) = lanes(services).into_iter().find(|(lane, _)| lane == queue) else {
        return Report::fail(format!(
            "afkd queue: no service on the daemon at {endpoint} is on queue {queue}"
        ));
    };
    let Some(width) = width else {
        return Report::fail(unreported(endpoint));
    };
    Report::ok(width.to_string())
}

/// The reason a read has no number to print: the daemon stamped no width at all. Absence is
/// not a width, so it is reported as the silence it is rather than printed — a script that
/// read a number off it would be reading one off nothing.
fn unreported(endpoint: &str) -> String {
    format!("afkd queue: the daemon at {endpoint} does not report queue widths")
}

/// The width **this** frame reports for **this** lane, or `None` when it reports none.
///
/// The fact held apart from the wording, so [`crate::parity`]'s criterion 19 can compare the
/// number this verb reads off one frame with the number the dashboard's card fold takes from
/// the same frame — rather than two hand-written expected strings.
pub(crate) fn answered_width(frame: &Frame, queue: &str) -> Option<u32> {
    match frame {
        Frame::Meta(Meta::QueueParallelism {
            queue: lane,
            parallelism,
        }) if lane == queue => Some(*parallelism),
        _ => None,
    }
}

/// What one inbound frame means for the set in flight — `None` for everything that is not an
/// answer, which is most of the connection (the attach snapshot, a TCP attach's whole backfill
/// burst, live events and log lines all flow here), **including** a lane broadcast naming a
/// different lane.
///
/// The answer frame carries a lane and a number and no prose — unlike `Meta::Reloaded`, whose
/// message is the daemon's own sentence — so the success line is composed here, from the
/// answer frame's own two fields — [`answered_width`] for the number, so the wording is
/// composed on top of the very seam the parity criterion compares, and the lane is the
/// daemon's spelling (the two are byte-equal, since that is what makes the frame an answer at
/// all). A refusal is the daemon's own text, prefixed `afkd queue: ` as a statement about the
/// invocation.
///
/// Takes no endpoint, unlike [`reloadclient::classify`](crate::reloadclient): neither verdict
/// here is a statement about the daemon — the answer is the lane's and the refusal is the
/// daemon's own sentence — so only [`drive`]'s timeout has an endpoint to name.
pub(crate) fn classify(frame: &Frame, queue: &str) -> Option<Report> {
    if let Some(parallelism) = answered_width(frame, queue) {
        return Some(Report::ok(format!("{queue}: parallelism {parallelism}")));
    }
    match frame {
        // The daemon considered the command and refused it — an unknown lane, and a drain in
        // progress, are the two that reach here. Its own text is what the operator reads.
        Frame::Meta(Meta::Error { message }) => {
            Some(Report::fail(format!("afkd queue: {message}")))
        }
        _ => None,
    }
}

/// Read frames until the daemon's broadcast for `queue` arrives, or the wait expires.
///
/// Held apart from [`run_queue`]'s socket work so it is drivable from a plain channel, which
/// is how the timeout path is tested without a daemon (and why `wait` is a parameter rather
/// than an `AFKD_*_MS` knob).
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, queue: &str, endpoint: &str) -> Report {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return silent(endpoint);
        };
        match frames.recv_timeout(remaining) {
            Ok(frame) => {
                if let Some(report) = classify(&frame, queue) {
                    return report;
                }
            }
            // A silent daemon and one that closed the connection are the same verdict here:
            // no width came back, so nothing is known about the lane.
            Err(_) => return silent(endpoint),
        }
    }
}

/// The verdict for a daemon that took the command and said nothing within the wait, and for
/// one that hung up. One sentence for both — and for a daemon too old to know the command at
/// all, which is the one thing this verb cannot tell apart, so the line claims nothing about
/// the lane.
fn silent(endpoint: &str) -> Report {
    Report::fail(format!(
        "afkd queue: the daemon at {endpoint} did not answer"
    ))
}

/// Print a diagnostic **about the invocation** — an unreachable daemon, a missing password, a
/// socket that would not take the command — and fail. Prefixed `afkd queue: ` like
/// `afkd reload: `, the shape every one-shot verb's diagnostics take.
fn refuse(message: &str) -> Outcome {
    eprintln!("afkd queue: {message}");
    Outcome::Failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::queue_lane_fixture;
    use crate::proto::{Event, Log, LogStream, Trace, TraceEvent};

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

    /// A snapshot entry on `queue`, at the width the daemon stamped (`None` = it stamped
    /// none at all).
    fn on(name: &str, queue: &str, parallelism: Option<u32>) -> ServiceState {
        ServiceState {
            name: name.to_string(),
            queue: queue.to_string(),
            queue_parallelism: parallelism,
            ..seed()
        }
    }

    #[test]
    fn the_listing_folds_one_row_per_lane_sorted_and_aligned_in_cells() {
        // The adversarial snapshot a real daemon serves: two services sharing a
        // wide-unicode namespaced lane at different stamps (one husk entry reporting
        // nothing), a second lane whose one service is qualified, and a lane-less service
        // whose `""` must not become a row.
        let services = vec![
            on("ops::holder", "ops::媒体", Some(3)),
            on("ops::waiter", "ops::媒体", None),
            on("packer", "build", Some(1)),
            on("lunchbox::develop", "", None),
        ];
        assert_eq!(
            lanes(&services),
            vec![
                ("build".to_string(), Some(1)),
                ("ops::媒体".to_string(), Some(3))
            ],
            "the fold is sorted, deduplicated, widest-wins, and drops the lane-less service"
        );

        let report = list_report(&services, ENDPOINT);
        assert!(report.ok, "a listable daemon is exit 0: {report:?}");
        let rows: Vec<&str> = report.line.lines().collect();
        assert_eq!(
            rows,
            vec!["build      parallelism 1", "ops::媒体  parallelism 3"],
            "the listing prints one plain row per lane, no header"
        );
        // Aligned in **terminal cells**: `ops::媒体` is 9 cells over 7 chars, so a
        // byte/char-counted pad would shear the column by two.
        let column = |row: &str| {
            row.find("parallelism")
                .map(|byte| row[..byte].width())
                .expect("every row names its width")
        };
        assert_eq!(
            column(rows[0]),
            column(rows[1]),
            "the width column is not aligned in cells: {rows:?}"
        );
    }

    #[test]
    fn a_lane_reads_as_a_bare_number_and_an_unnamed_one_as_a_reason() {
        // The form a script captures: `$(afkd queue ops::媒体)` must be the number alone,
        // with nothing to strip. And the lane is matched **byte-exact** against the
        // daemon's own spelling — this client resolves no namespace — so the bare leaf of a
        // qualified lane is a miss that names the lane as typed.
        let services = vec![
            on("ops::holder", "ops::媒体", Some(3)),
            on("packer", "build", Some(1)),
        ];
        assert_eq!(
            read_report(&services, "ops::媒体", ENDPOINT),
            Report::ok("3")
        );
        assert_eq!(
            read_report(&services, "媒体", ENDPOINT),
            Report::fail(format!(
                "afkd queue: no service on the daemon at {ENDPOINT} is on queue 媒体"
            ))
        );
    }

    #[test]
    fn the_operand_is_canonicalized_onto_the_daemons_spelling() {
        // A lane name is a name, so `afkd queue OPS::媒体` addresses the daemon's
        // `ops::媒体`. One canonicalization has to fix all three surfaces the operand feeds
        // — the read, the command frame, and the answer match — so all three are asserted
        // off the same rebind rather than three hand-written cases.
        let services = vec![
            on("ops::holder", "ops::媒体", Some(3)),
            on("packer", "Build", Some(1)),
        ];
        for (typed, canonical) in [
            ("OPS::媒体", "ops::媒体"),
            ("ops::媒体", "ops::媒体"),
            ("build", "Build"),
            ("BUILD", "Build"),
        ] {
            let queue = canonical_lane(&services, typed.to_string());
            assert_eq!(queue, canonical, "`{typed}` must canonicalize");

            // 1. The read answers the lane's width.
            let expected = if canonical == "Build" { "1" } else { "3" };
            assert_eq!(
                read_report(&services, &queue, ENDPOINT),
                Report::ok(expected)
            );

            // 2. The command frame carries the daemon's spelling, so its byte-exact lane
            //    registry finds the slot.
            let command = Command::QueueParallelism {
                queue: queue.clone(),
                parallelism: 4,
            };
            assert!(
                matches!(&command, Command::QueueParallelism { queue, .. } if queue == canonical),
                "the frame must name `{canonical}`"
            );

            // 3. …and the daemon's broadcast, which names that same spelling, is read as
            //    *this* invocation's answer rather than another lane's.
            let answer = Frame::Meta(Meta::QueueParallelism {
                queue: canonical.to_string(),
                parallelism: 4,
            });
            assert_eq!(
                classify(&answer, &queue),
                Some(Report::ok(format!("{canonical}: parallelism 4")))
            );
        }

        // A lane the snapshot does not name is left exactly as typed, so the refusal quotes
        // the operator rather than a spelling nobody wrote.
        let queue = canonical_lane(&services, "媒体".to_string());
        assert_eq!(queue, "媒体");
        assert_eq!(
            read_report(&services, &queue, ENDPOINT),
            Report::fail(format!(
                "afkd queue: no service on the daemon at {ENDPOINT} is on queue 媒体"
            ))
        );
    }

    #[test]
    fn a_daemon_that_reports_no_width_is_a_reason_while_a_reported_zero_is_a_width() {
        // The skew direction the wire's `Option` creates: a daemon predating the field omits
        // the key, which decodes to `None`. That is not a width at all, so a read that
        // printed one would hand a script a number off nothing.
        let stale = vec![
            on("ops::holder", "ops::媒体", None),
            on("packer", "build", None),
        ];
        for report in [
            list_report(&stale, ENDPOINT),
            read_report(&stale, "build", ENDPOINT),
        ] {
            assert_eq!(report, Report::fail(unreported(ENDPOINT)));
            assert!(!report.line.contains('0'), "no `0` reaches the operator");
        }
        // A lane every member reports as **zero** is the opposite case: `0` is a width, so it
        // lists and reads like any other — which is the whole distinction the `Option` buys
        // (ADR-0079 §2h). It is exit 0 on both forms, and the bare `0` is what a script gets.
        let zero = vec![
            on("ops::holder", "ops::媒体", Some(0)),
            on("ops::waiter", "ops::媒体", Some(0)),
        ];
        let listed = list_report(&zero, ENDPOINT);
        assert!(listed.ok, "a zero-wide lane is listable: {listed:?}");
        assert_eq!(listed.line, "ops::媒体  parallelism 0");
        assert_eq!(read_report(&zero, "ops::媒体", ENDPOINT), Report::ok("0"));
        // The mixed case is neither: one service on a lane reporting nothing beside a
        // lane-mate reporting 3 is a husk entry, and the lane's truth is 3.
        let mixed = vec![
            on("ops::holder", "ops::媒体", Some(3)),
            on("ops::waiter", "ops::媒体", None),
        ];
        assert_eq!(read_report(&mixed, "ops::媒体", ENDPOINT), Report::ok("3"));
        assert!(list_report(&mixed, ENDPOINT).ok);
        // …and a husk beside a **zero** still folds to the zero, since absence ranks below
        // every width including it.
        let husked_zero = vec![
            on("ops::holder", "ops::媒体", Some(0)),
            on("ops::waiter", "ops::媒体", None),
        ];
        assert_eq!(
            read_report(&husked_zero, "ops::媒体", ENDPOINT),
            Report::ok("0")
        );
    }

    #[test]
    fn a_daemon_whose_services_name_no_lane_is_a_reason_not_an_empty_table() {
        // `runsclient`'s rule, one layer down: there is nothing to list, and a bare header
        // (or nothing at all at exit 0) would let `afkd queue | wc -l` read a daemon with no
        // lanes as one whose lanes it merely failed to see.
        let services = vec![on("lunchbox::develop", "", None), on("solo", "", None)];
        let report = list_report(&services, ENDPOINT);
        assert_eq!(
            report,
            Report::fail(format!(
                "afkd queue: the daemon at {ENDPOINT} has no queues"
            ))
        );
        // …and so is a daemon serving no services at all.
        assert!(!list_report(&[], ENDPOINT).ok);
    }

    #[test]
    fn the_answer_is_matched_on_the_lane_and_a_refusal_crosses_prefixed() {
        // `Meta::QueueParallelism` is **broadcast**, not addressed, so another operator
        // moving a different lane must not be read as this command's answer — the frame is
        // matched on its lane name, and only then does it resolve. The success line is
        // composed from the frame's own fields, which is what makes it the daemon's spelling
        // rather than the operator's.
        let (_, frame, lane, width) = queue_lane_fixture();
        assert_eq!(
            classify(&frame, &lane),
            Some(Report::ok(format!("{lane}: parallelism {width}")))
        );
        assert_eq!(
            classify(&frame, "build"),
            None,
            "another lane's broadcast is not this command's answer"
        );
        // The two refusals the daemon really sends, each reaching the operator in its own
        // words and resolving at once rather than burning the wait.
        for message in ["There is no queue `hevy`", "The daemon is shutting down"] {
            let (_tx, rx) = channel(vec![Frame::Meta(Meta::Error {
                message: message.to_string(),
            })]);
            assert_eq!(
                drive(&rx, ANSWER_WAIT, &lane, ENDPOINT),
                Report::fail(format!("afkd queue: {message}"))
            );
        }
    }

    #[test]
    fn the_drive_loop_reads_past_everything_that_is_not_this_lanes_answer() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events and log lines, another client's `ControlNoOp` — and a
        // **different lane's** width, the frame most likely to be mistaken for an answer.
        // Only then this lane's. Settling on the first thing seen would report a width the
        // lane never took.
        let (services, frame, lane, width) = queue_lane_fixture();
        let (_tx, rx) = channel(vec![
            Frame::Meta(Meta::Snapshot {
                services,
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
            Frame::Meta(Meta::ControlNoOp {
                service: "noodles::discuss".into(),
            }),
            Frame::Meta(Meta::QueueParallelism {
                queue: "build".into(),
                parallelism: 7,
            }),
            frame,
        ]);
        assert_eq!(
            drive(&rx, FAST_WAIT, &lane, ENDPOINT),
            Report::ok(format!("{lane}: parallelism {width}"))
        );
    }

    #[test]
    fn a_daemon_that_never_answers_times_out_honestly() {
        // A daemon that says plenty and moves no lane — including one too old to know the
        // command at all, which decodes it to `Command::Unknown` and ignores it. The verdict
        // names the endpoint and claims nothing about the lane, because nothing is known.
        let (_tx, rx) = channel(vec![Frame::Event(Event::ServiceArmed {
            service: "lunchbox::develop".into(),
        })]);
        let started = std::time::Instant::now();
        assert_eq!(
            drive(&rx, FAST_WAIT, "ops::媒体", ENDPOINT),
            silent(ENDPOINT)
        );
        assert!(
            started.elapsed() >= FAST_WAIT,
            "the wait was actually waited"
        );
        // A daemon that closes the connection is the same verdict: no width came back.
        let (tx, rx) = channel(Vec::new());
        drop(tx);
        assert_eq!(
            drive(&rx, FAST_WAIT, "ops::媒体", ENDPOINT),
            silent(ENDPOINT)
        );
    }

    /// A blank wire snapshot entry, for the fields a case does not name — the ones the daemon
    /// omits.
    fn seed() -> ServiceState {
        ServiceState {
            name: String::new(),
            state: "armed".into(),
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
