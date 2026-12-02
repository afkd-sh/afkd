//! `afkd queue [NAME] [CAPACITY]`: the scripted twin of the dashboard's `+`/`-`. The two read
//! forms send one `Command::Lanes` and read the daemon's own answer, its lane table, every
//! declared lane at its live capacity, a drain in progress included, so the client never reads
//! the attach snapshot, whose size no cap bounds. A lane only `with queue(…)` blocks reach is
//! listed like any other, and a lane no config declares is invisible to the reads. A daemon
//! that reports no table says so, and one too old to know the command is the silence it is,
//! never a `0`. The set form reads the table the same way to canonicalize its operand, then
//! sends the set on that connection. Its answer is broadcast, so [`classify`] matches on the
//! lane, and a concurrent set of the same lane reads as this one's answer, which is why the
//! wire is absolute.

use std::sync::mpsc;
use std::time::Duration;

use afkd_lang::fold_name;
use afkd_wire::paths::{socket_path, DefaultConfigPathError};
use afkd_wire::proto::{Command, Frame, LaneState, Meta};
use afkd_wire::transport::{write_frame, ControlStream};
use afkd_wire::Outcome;
use unicode_width::UnicodeWidthStr;

use crate::control::Report;
use crate::dial;
use crate::stdout;
use crate::top::{Connected, Target};

/// How long the daemon has to broadcast the lane's capacity: one mutex write, not a rebuild.
/// A daemon predating the command ignores it, which reads the same, so [`silent`] claims
/// nothing more.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// The gutter between the lane column and its capacity.
const GUTTER: usize = 2;

/// Reads or sets a queue lane's capacity on a running daemon: every lane, one lane's capacity as
/// a bare number, or a set, absolute so two callers cannot stack. Needs a live daemon, so
/// `e2e_queue.rs` covers this body.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when no `target` is given and the state directory that holds
/// the local socket cannot be named. A request the daemon refuses is a failed outcome, not an
/// `Err`.
pub fn run_queue(
    queue: Option<String>,
    capacity: Option<u32>,
    target: Option<String>,
) -> Result<Outcome, DefaultConfigPathError> {
    let mut target = match dial::remote(target) {
        Some(target) => target,
        None => Target::Uds(socket_path()?),
    };
    let report = match (queue, capacity) {
        (Some(queue), Some(capacity)) => match request_capacity(&mut target, queue, capacity) {
            Ok(report) => report,
            Err(message) => return Ok(refuse(&message)),
        },
        // The read forms answer off the daemon's lane table, asked for on its own.
        (queue, _) => {
            let lanes = match request_lanes(&mut target) {
                Ok(lanes) => lanes.table,
                Err(message) => return Ok(refuse(&message)),
            };
            let endpoint = target.label();
            match queue.map(|written| canonical_lane(&lanes, written)) {
                None => list_report(&lanes, &endpoint),
                Some(queue) => read_report(&lanes, &queue, &endpoint),
            }
        }
    };
    if report.ok {
        stdout::line(&report.line);
        Ok(Outcome::Success)
    } else {
        eprintln!("{}", report.line);
        Ok(Outcome::Failure)
    }
}

/// A one-shot connection the daemon has answered its lane table on: the table, the write half
/// to send a set on, and the frames that follow.
pub(crate) struct Lanes {
    /// The daemon's declared lanes, sorted by name.
    pub(crate) table: Vec<LaneState>,
    pub(crate) write_half: ControlStream,
    pub(crate) frames: mpsc::Receiver<Frame>,
}

/// Dials `target` as a one-shot client and asks its lane table, or says why there is none: the
/// daemon's own refusal, or the silence of one too old to know the question.
pub(crate) fn request_lanes(target: &mut Target) -> Result<Lanes, String> {
    request_lanes_over(dial::dial(target)?, &target.label())
}

/// Sends `Command::Lanes` over `connected`, a connection to the daemon at `endpoint`, and reads
/// the answer within [`ANSWER_WAIT`]. Whatever else the daemon says meanwhile, live frames and
/// other clients' answers, is read past. `Err` is the daemon's refusal text, or its silence.
pub(crate) fn request_lanes_over(connected: Connected, endpoint: &str) -> Result<Lanes, String> {
    let Connected {
        reader,
        mut write_half,
    } = connected;
    write_frame(&mut write_half, &Frame::Command(Command::Lanes))
        .map_err(|err| format!("cannot send the query: {err}"))?;
    let frames = dial::listen(reader, "afkd-queue-read");
    let answer = dial::await_frame(&frames, ANSWER_WAIT, |frame| match frame {
        Frame::Meta(Meta::Lanes { lanes }) => Some(Ok(lanes)),
        Frame::Meta(Meta::Error { message }) => Some(Err(message)),
        _ => None,
    })
    .unwrap_or_else(|| Err(dial::silent(endpoint)))?;
    Ok(Lanes {
        table: answer,
        write_half,
        frames,
    })
}

impl Lanes {
    /// Sends the absolute set of `queue`, as the daemon spells it, to `capacity`.
    pub(crate) fn send_capacity(&mut self, queue: &str, capacity: u32) -> Result<(), String> {
        let command = Command::QueueCapacity {
            queue: queue.to_owned(),
            capacity,
        };
        write_frame(&mut self.write_half, &Frame::Command(command))
            .map_err(|err| format!("cannot send the command: {err}"))
    }
}

/// Dials `target`, reads its lane table, and sets the lane `written` names to `capacity`,
/// reading the daemon's broadcast: the round trip of `afkd queue NAME N`. `Err` is why the
/// command never reached the daemon.
fn request_capacity(target: &mut Target, written: String, capacity: u32) -> Result<Report, String> {
    let mut lanes = request_lanes(target)?;
    // Canonicalized before the frame, so the answer matches on the daemon's spelling.
    let queue = canonical_lane(&lanes.table, written);
    lanes.send_capacity(&queue, capacity)?;
    Ok(drive(&lanes.frames, ANSWER_WAIT, &queue, &target.label()))
}

/// The operand as the daemon spells it: the table's lane whose name folds equal to `written`,
/// else `written` as typed, so a refusal quotes the operator. Done once, for the read, the
/// frame and the answer match alike, so the daemon never folds a lane.
pub(crate) fn canonical_lane(lanes: &[LaneState], written: String) -> String {
    lanes
        .iter()
        .find(|lane| fold_name(&lane.name) == fold_name(&written))
        .map(|lane| lane.name.clone())
        .unwrap_or(written)
}

/// The bare `afkd queue` listing, one row per declared lane in the daemon's order, or the
/// reason there is none. `pub(crate)` for the parity test against the Queues band.
pub(crate) fn list_report(lanes: &[LaneState], endpoint: &str) -> Report {
    if lanes.is_empty() {
        return Report::fail(format!(
            "afkd queue: the daemon at {endpoint} has no queues"
        ));
    }
    // Terminal cells, so a wide lane name cannot shear the column.
    let column = lanes
        .iter()
        .map(|lane| lane.name.width())
        .max()
        .unwrap_or_default();
    let rows: Vec<String> = lanes
        .iter()
        .map(|lane| {
            let pad = " ".repeat(column.saturating_sub(lane.name.width()) + GUTTER);
            format!("{}{pad}capacity {}", lane.name, lane.capacity)
        })
        .collect();
    Report::ok(rows.join("\n"))
}

/// One lane's capacity as a bare number, what `$(afkd queue heavy)` captures, matched
/// byte-exact against the canonicalized operand. `pub(crate)` for the parity test.
pub(crate) fn read_report(lanes: &[LaneState], queue: &str, endpoint: &str) -> Report {
    let Some(lane) = lanes.iter().find(|lane| lane.name == queue) else {
        return Report::fail(format!(
            "afkd queue: the daemon at {endpoint} has no queue {queue}"
        ));
    };
    Report::ok(lane.capacity.to_string())
}

/// The capacity this frame reports for this lane, held apart from the wording for the parity
/// test against the dashboard's fold.
pub(crate) fn answered_capacity(frame: &Frame, queue: &str) -> Option<u32> {
    match frame {
        Frame::Meta(Meta::QueueCapacity {
            queue: lane,
            capacity,
        }) if lane == queue => Some(*capacity),
        _ => None,
    }
}

/// What one inbound frame means for the set in flight, `None` for everything else, a
/// broadcast for another lane included. The success line is composed from the frame's own lane
/// and [`answered_capacity`]; a refusal is the daemon's text, prefixed `afkd queue: `.
pub(crate) fn classify(frame: &Frame, queue: &str) -> Option<Report> {
    if let Some(capacity) = answered_capacity(frame, queue) {
        return Some(Report::ok(format!("{queue}: capacity {capacity}")));
    }
    match frame {
        // A refusal, an unknown lane or a drain, in the daemon's own text.
        Frame::Meta(Meta::Error { message }) => {
            Some(Report::fail(format!("afkd queue: {message}")))
        }
        _ => None,
    }
}

/// Reads frames until the broadcast for `queue` arrives, or the wait expires.
fn drive(frames: &mpsc::Receiver<Frame>, wait: Duration, queue: &str, endpoint: &str) -> Report {
    dial::await_frame(frames, wait, |frame| classify(&frame, queue))
        .unwrap_or_else(|| silent(endpoint))
}

/// The verdict for a daemon that said nothing, hung up, or is too old to know the command;
/// it claims nothing about the lane.
fn silent(endpoint: &str) -> Report {
    Report::fail(format!("afkd queue: {}", dial::silent(endpoint)))
}

/// Prints a diagnostic about the invocation, prefixed `afkd queue: `, and fails.
fn refuse(message: &str) -> Outcome {
    eprintln!("afkd queue: {message}");
    Outcome::Failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parity::queue_lane_fixture;
    use afkd_wire::proto::{Event, Log, LogStream, Trace, TraceEvent};
    use std::os::unix::net::UnixStream;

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

    /// A lane as the daemon's table carries it.
    fn lane(name: &str, capacity: u32, held: u32, waiting: u32) -> LaneState {
        LaneState {
            name: name.to_owned(),
            capacity,
            held,
            waiting,
            declared: capacity,
        }
    }

    #[test]
    fn the_listing_prints_every_declared_lane_aligned_in_cells() {
        // The adversarial table a real daemon serves: a wide-unicode packaged lane held past a
        // narrowing, a lane only a `with queue(…)` block reaches, with a block waiting on it,
        // and a paused one. Every row is a lane the daemon declares, whoever reaches it.
        let lanes = [
            lane("build", 1, 0, 0),
            lane("gpu", 1, 0, 1),
            lane("ops.媒体", 3, 4, 0),
            lane("paused", 0, 0, 2),
        ];
        let report = list_report(&lanes, ENDPOINT);
        assert!(report.ok, "a listable daemon is exit 0: {report:?}");
        let rows: Vec<&str> = report.line.lines().collect();
        assert_eq!(
            rows,
            vec![
                "build     capacity 1",
                "gpu       capacity 1",
                "ops.媒体  capacity 3",
                "paused    capacity 0",
            ],
            "the listing prints one plain row per lane, no header, no counts"
        );
        // Aligned in **terminal cells**: `ops.媒体` is 8 cells over 6 chars, so a
        // byte/char-counted pad would shear the column by two.
        let column = |row: &str| {
            row.find("capacity")
                .map(|byte| row[..byte].width())
                .expect("every row names its capacity")
        };
        assert!(
            rows.iter().all(|row| column(row) == column(rows[0])),
            "the capacity column is not aligned in cells: {rows:?}"
        );
    }

    #[test]
    fn a_lane_reads_as_a_bare_number_and_an_undeclared_one_as_a_reason() {
        // The form a script captures: `$(afkd queue ops.媒体)` must be the number alone,
        // with nothing to strip, whether a service or only a block is on the lane. The lane
        // is matched **byte-exact** against the daemon's own spelling — this client resolves
        // no namespace — so the bare leaf of a qualified lane is a miss that names the lane
        // as typed.
        let lanes = [lane("gpu", 1, 1, 0), lane("ops.媒体", 3, 0, 0)];
        assert_eq!(read_report(&lanes, "ops.媒体", ENDPOINT), Report::ok("3"));
        assert_eq!(read_report(&lanes, "gpu", ENDPOINT), Report::ok("1"));
        assert_eq!(
            read_report(&lanes, "媒体", ENDPOINT),
            Report::fail(format!(
                "afkd queue: the daemon at {ENDPOINT} has no queue 媒体"
            ))
        );
    }

    #[test]
    fn the_operand_is_canonicalized_onto_the_daemons_spelling() {
        // A lane name is a name, so `afkd queue OPS.媒体` addresses the daemon's
        // `ops.媒体`. One canonicalization has to fix all three surfaces the operand feeds
        // — the read, the command frame, and the answer match — so all three are asserted
        // off the same rebind rather than three hand-written cases.
        let lanes = [lane("Build", 1, 0, 0), lane("ops.媒体", 3, 1, 1)];
        for (typed, canonical) in [
            ("OPS.媒体", "ops.媒体"),
            ("ops.媒体", "ops.媒体"),
            ("build", "Build"),
            ("BUILD", "Build"),
        ] {
            let queue = canonical_lane(&lanes, typed.to_owned());
            assert_eq!(queue, canonical, "`{typed}` must canonicalize");

            // 1. The read answers the lane's capacity.
            let expected = if canonical == "Build" { "1" } else { "3" };
            assert_eq!(read_report(&lanes, &queue, ENDPOINT), Report::ok(expected));

            // 2. The command frame carries the daemon's spelling, so its byte-exact lane
            //    registry finds the slot.
            let command = Command::QueueCapacity {
                queue: queue.clone(),
                capacity: 4,
            };
            assert!(
                matches!(&command, Command::QueueCapacity { queue, .. } if queue == canonical),
                "the frame must name `{canonical}`"
            );

            // 3. …and the daemon's broadcast, which names that same spelling, is read as
            //    *this* invocation's answer rather than another lane's.
            let answer = Frame::Meta(Meta::QueueCapacity {
                queue: canonical.to_owned(),
                capacity: 4,
            });
            assert_eq!(
                classify(&answer, &queue),
                Some(Report::ok(format!("{canonical}: capacity 4")))
            );
        }

        // A lane the table does not name is left exactly as typed, so the refusal quotes the
        // operator rather than a spelling nobody wrote; an empty table, likewise.
        for table in [&lanes[..], &[]] {
            assert_eq!(canonical_lane(table, "媒体".to_owned()), "媒体");
        }
        assert_eq!(
            read_report(&lanes, "媒体", ENDPOINT),
            Report::fail(format!(
                "afkd queue: the daemon at {ENDPOINT} has no queue 媒体"
            ))
        );
    }

    /// A connection to a scripted daemon over a socket pair, which reads the one command line
    /// the client sends, and then writes `frames` in order, the last of them the answer,
    /// keeping its end open until the returned handle joins.
    fn scripted(frames: Vec<Frame>) -> (Connected, std::thread::JoinHandle<(Frame, UnixStream)>) {
        let (client, daemon) = UnixStream::pair().unwrap();
        let connected = Connected {
            reader: std::io::BufReader::new(ControlStream::Uds(client.try_clone().unwrap())),
            write_half: ControlStream::Uds(client),
        };
        let handle = std::thread::spawn(move || {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(&daemon), &mut line).unwrap();
            let received = afkd_wire::proto::from_line::<Frame>(line.trim_end()).unwrap();
            for frame in &frames {
                write_frame(&mut &daemon, frame).unwrap();
            }
            (received, daemon)
        });
        (connected, handle)
    }

    #[test]
    fn the_lane_table_is_asked_for_and_a_daemon_with_none_says_so() {
        // One `Lanes` frame goes out and the table is the daemon's answer, read past any live
        // frame ahead of it. A daemon that reports no table answers with its own refusal,
        // which reaches the operator in its words, and one too old to know the command is the
        // silence `dial::await_frame` reads: neither is ever a capacity, `0` least of all.
        let table = vec![lane("gpu", 1, 0, 1), lane("ops.媒体", 0, 0, 2)];
        let live = Frame::Meta(Meta::QueueCapacity {
            queue: "gpu".into(),
            capacity: 2,
        });
        let (connected, daemon) = scripted(vec![
            live,
            Frame::Meta(Meta::Lanes {
                lanes: table.clone(),
            }),
        ]);
        let lanes = request_lanes_over(connected, ENDPOINT).expect("the daemon answered");
        assert_eq!(lanes.table, table);
        let (received, _held) = daemon.join().unwrap();
        assert_eq!(received, Frame::Command(Command::Lanes));

        let (connected, daemon) = scripted(vec![Frame::Meta(Meta::Error {
            message: "this daemon does not report queue capacities".into(),
        })]);
        let refused = request_lanes_over(connected, ENDPOINT).err();
        let (_received, _held) = daemon.join().unwrap();
        assert_eq!(
            refused.as_deref(),
            Some("this daemon does not report queue capacities")
        );
    }

    #[test]
    fn a_reported_zero_is_a_capacity() {
        // A lane the daemon reports at **zero** is a capacity, not an absence: it lists and
        // reads like any other (ADR-0079 §2h). It is exit 0 on both forms, and the bare `0`
        // is what a script gets.
        let zero = [lane("ops.媒体", 0, 0, 1)];
        let listed = list_report(&zero, ENDPOINT);
        assert!(listed.ok, "a zero-wide lane is listable: {listed:?}");
        assert_eq!(listed.line, "ops.媒体  capacity 0");
        assert_eq!(read_report(&zero, "ops.媒体", ENDPOINT), Report::ok("0"));
    }

    #[test]
    fn a_daemon_that_declares_no_lane_is_a_reason_not_an_empty_table() {
        // `runsclient`'s rule, one layer down: there is nothing to list, and a bare header
        // (or nothing at all at exit 0) would let `afkd queue | wc -l` read a daemon with no
        // lanes as one whose lanes it merely failed to see.
        assert_eq!(
            list_report(&[], ENDPOINT),
            Report::fail(format!(
                "afkd queue: the daemon at {ENDPOINT} has no queues"
            ))
        );
        assert_eq!(
            read_report(&[], "gpu", ENDPOINT),
            Report::fail(format!(
                "afkd queue: the daemon at {ENDPOINT} has no queue gpu"
            ))
        );
    }

    #[test]
    fn the_drive_loop_settles_only_on_its_answer_or_a_refusal() {
        // The exact wire order a TCP attach produces: the snapshot, the served backfill burst
        // (tree then log), live events and log lines, another client's `ControlNoOp` — and a
        // **different lane's** capacity, the frame most likely to be mistaken for an answer:
        // `Meta::QueueCapacity` is broadcast, not addressed, so it is matched on its lane.
        // Only then the tail. This lane's answer is composed from the frame's own fields,
        // which makes it the daemon's spelling rather than the operator's; the two refusals
        // the daemon really sends reach the operator in its own words and resolve at once
        // rather than burning the wait. A daemon that says plenty and moves no lane —
        // including one too old to know the command, which ignores it — or closes the
        // connection is silent: the verdict names the endpoint and claims nothing about the
        // lane.
        let (services, frame, lane, capacity) = queue_lane_fixture();
        let noise = vec![
            Frame::Meta(Meta::Snapshot {
                services,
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
            Frame::Meta(Meta::ControlNoOp {
                service: "noodles.discuss".into(),
            }),
            Frame::Meta(Meta::QueueCapacity {
                queue: "build".into(),
                capacity: 7,
            }),
        ];
        let refusal = |message: &str| {
            Frame::Meta(Meta::Error {
                message: message.to_owned(),
            })
        };
        for (label, tail, close, want) in [
            (
                "the answer",
                Some(frame),
                false,
                Report::ok(format!("{lane}: capacity {capacity}")),
            ),
            (
                "an unknown lane",
                Some(refusal("Queue hevy does not exist")),
                false,
                Report::fail("afkd queue: Queue hevy does not exist"),
            ),
            (
                "a draining daemon",
                Some(refusal("The daemon is shutting down")),
                false,
                Report::fail("afkd queue: The daemon is shutting down"),
            ),
            ("silence", None, false, silent(ENDPOINT)),
            ("a closed connection", None, true, silent(ENDPOINT)),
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
            assert_eq!(drive(&rx, wait, &lane, ENDPOINT), want, "{label}");
            assert_eq!(started.elapsed() >= wait, waits, "{label}");
        }
    }
}
