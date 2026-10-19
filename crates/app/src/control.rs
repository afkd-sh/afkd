//! The one-shot **control client** (ADR-0079 §2a): `afkd stop <service>` and its four
//! siblings, the operator verbs the daemon has always accepted on its control wire with no
//! way to send one but the dashboard's keymap.
//!
//! It is [`run_top`](crate::run_top)'s pre-flight without the TUI — the same
//! [`resolve_target`] precedence, the same [`attach`], the same reader seam — followed by one
//! command frame per addressed copy and a read to a verdict each. Three things make that read
//! non-trivial, and each is a pure function below so the whole table is testable without a
//! daemon:
//!
//! - **The daemon never acks success.** It sends [`Meta::ControlNoOp`] only for a command it
//!   resolved as doing *nothing*; a command that worked is announced on the ordinary event
//!   stream. So each verb settles on its own edge — [`Event::ServiceArmed`] for a `start`
//!   (emitted only *after* `init` succeeds, and never when it faults), `ServicePaused
//!   { paused: true }` for a `stop`, and so on — which is what makes `afkd start x` honest
//!   about an `init` that is failing rather than reporting the arm the daemon merely began.
//! - **A `NoOp` is ambiguous on the wire.** The supervisor answers a control naming an
//!   unknown service with a plain `NoOp` (and, for a stop, `service_paused(true)` too), so a
//!   mistyped name is indistinguishable from "already stopped". Two guards: the name is
//!   checked against the attach snapshot *before* anything is written, and the outcome of a
//!   `NoOp` is read against that snapshot's state ([`pre_report`]) rather than off whichever
//!   frame won the race.
//! - **Not every verb produces a prompt frame.** A stop joining an in-flight drain, or a
//!   restart of a running service, emits nothing at all until the drain settles. The
//!   [`admission`] matrix — derived from the supervisor's own dispatch arms — says which
//!   (verb, state) pairs *must* answer promptly, and only those are held to the accept
//!   deadline.
//!
//! A verb's operand is a **base** name, so it addresses that service and every live copy of
//! it (ADR-0047 decision #8): the family is resolved off the attach snapshot, one command
//! frame goes out per copy, and the three reads above then run per copy over the one shared
//! frame stream. A service with no copies is a family of one and takes exactly today's path.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use afkd_config::instance_family;

use crate::proto::{self, Event, Frame, Meta};
use crate::top::{
    attach, prompt_password, read_loop, resolve_target, write_frame, Attached, Target,
};
use crate::{default_config_path, socket_path, DefaultConfigPathError, Outcome};

/// One of the five operator verbs the CLI exposes (ADR-0079 §2a) — the wire's
/// [`proto::Command`] operator subset minus `reload`, whose outcome carries no
/// machine-readable status. Four are command words; the fifth, `abandon`, is spelled
/// `afkd stop --abandon` (ADR-0083 §1.4). Lives here rather than in the CLI because both
/// crates name it: `afkd-cli`'s parser classifies into it and [`run_control`] takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlVerb {
    /// Re-arm a stopped service (`afkd start <service>`).
    Start,
    /// Park a running service, draining its in-flight run (`afkd stop <service>`).
    Stop,
    /// Drain and re-arm in one command (`afkd restart <service>`).
    Restart,
    /// Run an armed service once, now (`afkd run <service>`).
    Run,
    /// Abandon a service wedged in a stop (`afkd stop --abandon <service>`).
    Abandon,
}

impl ControlVerb {
    /// The verb as one word: how every diagnostic's prose names it ("the daemon did not
    /// abandon it") and the daemon transcript's label. What the operator *types* is
    /// [`invocation`](Self::invocation).
    pub fn word(self) -> &'static str {
        match self {
            ControlVerb::Start => "start",
            ControlVerb::Stop => "stop",
            ControlVerb::Restart => "restart",
            ControlVerb::Run => "run",
            ControlVerb::Abandon => "abandon",
        }
    }

    /// What the operator types after `afkd` to send this verb — [`word`](Self::word) for
    /// all but `abandon`, which is a flag on `stop`. Every line that quotes the command back
    /// (`afkd stop --abandon: …`, the usage line) prints this.
    pub fn invocation(self) -> &'static str {
        match self {
            ControlVerb::Abandon => "stop --abandon",
            verb => verb.word(),
        }
    }

    /// The settled wording — what the service *is* once the verb's terminal edge lands. The
    /// success line is `<service>: <past>`, so the five read `armed` / `stopped` /
    /// `restarted` / `run started` / `abandoned`.
    fn past(self) -> &'static str {
        match self {
            ControlVerb::Start => "armed",
            ControlVerb::Stop => "stopped",
            ControlVerb::Restart => "restarted",
            ControlVerb::Run => "run started",
            ControlVerb::Abandon => "abandoned",
        }
    }

    /// The wire command this verb sends for `service`. `pub(crate)` so the daemon-log
    /// parity test in [`crate::host`] can hold `command_label`'s record against
    /// [`word`](Self::word) over this one mapping.
    pub(crate) fn command(self, service: &str) -> proto::Command {
        let service = service.to_string();
        match self {
            ControlVerb::Start => proto::Command::Start { service },
            ControlVerb::Stop => proto::Command::Stop { service },
            ControlVerb::Restart => proto::Command::Restart { service },
            ControlVerb::Run => proto::Command::Run { service },
            ControlVerb::Abandon => proto::Command::Abandon { service },
        }
    }
}

/// How long the first frame *about this service* may take, for the (verb, state) pairs
/// [`admission`] proves must produce one. Nothing within it means the daemon is not
/// answering — a distinct fault from "the work is taking a while", which is
/// [`SETTLE_WAIT`]'s business.
///
/// Overridable with `AFKD_CONTROL_ACCEPT_MS` (**test-only**, like `AFKD_FAKE_NOW`): the
/// suite drives the two expiry paths, and paying 5s + 30s of wall clock for each would be
/// worse for the suite than a read of the environment here. Not documented in
/// `docs/cli.md` — it is not an operator knob.
const ACCEPT_WAIT: Duration = Duration::from_secs(5);

/// How long the terminal edge may take, matching the daemon's own `CONTROL_ACK_WAIT`
/// (`host.rs`) so the client gives up exactly when the daemon's ack watch does. Work that
/// outlives it is reported **in flight** and exits 0 — the daemon accepted the command and
/// is still on it. Overridable with `AFKD_CONTROL_SETTLE_MS` (test-only, see
/// [`ACCEPT_WAIT`]).
const SETTLE_WAIT: Duration = Duration::from_secs(30);

/// The environment names for the two waits above.
const ACCEPT_WAIT_ENV: &str = "AFKD_CONTROL_ACCEPT_MS";
const SETTLE_WAIT_ENV: &str = "AFKD_CONTROL_SETTLE_MS";

/// The service's state in the **attach snapshot**, taken before the command is sent: the
/// daemon's coarse badge label (`starting`/`armed`/`busy`/`queued`/`checking`/`stopping`/
/// `stopped`/`crashed`) plus the poison bit a force-abandon sets. Both the "already …"
/// decision ([`pre_report`]) and the deadline structure ([`admission`]) read it, so a
/// command's verdict never depends on which of two racing frames arrived first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pre {
    state: String,
    poisoned: bool,
}

impl Pre {
    /// Whether the service was live — armed, working, or still arming. The states a `stop`
    /// acts on and a `start` declines, spelled once.
    fn is_live(&self) -> bool {
        matches!(
            self.state.as_str(),
            "starting" | "armed" | "busy" | "queued" | "checking"
        )
    }

    /// Whether the service was **force-abandoned** — poisoned, its leaked thread not yet
    /// joined, so the daemon refuses to re-arm it. The bit is only meaningful on a
    /// `crashed` entry, which is where the daemon sets it.
    fn is_abandoned(&self) -> bool {
        self.state == "crashed" && self.poisoned
    }
}

/// Whether the daemon **must** say something promptly about this (verb, state) pair, or is
/// joining/starting a drain that emits nothing until it settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// A frame naming the service is due within [`ACCEPT_WAIT`] — the supervisor's arm
    /// either reports synchronously or resolves the ack `NoOp`.
    Prompt,
    /// The supervisor accepted the command into a drain that announces nothing until it
    /// ends. The accept deadline is skipped and the command counts as accepted.
    Drains,
}

/// What one inbound frame means for the command in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// Nothing to do with this command — keep reading.
    Ignore,
    /// The daemon admitted the command but has not finished it (a `start`'s
    /// `paused(false)`, a `stop`'s `ServiceStopping`). Keep reading, and report **in
    /// flight** rather than failed if the settle wait expires.
    Admitted,
    /// The command resolved: print this and exit.
    Done(Report),
}

/// The one line a control verb prints, and whether it is a success (exit 0, stdout) or a
/// failure (exit 1, stderr). `pub(crate)` because [`crate::reloadclient`] reports the same
/// shape — one line, one bit — and a second identical two-field type in the same crate would
/// be vocabulary for its own sake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) line: String,
    pub(crate) ok: bool,
}

impl Report {
    /// A success: the line goes to stdout and the process exits 0.
    pub(crate) fn ok(line: impl Into<String>) -> Self {
        Report {
            line: line.into(),
            ok: true,
        }
    }

    /// A failure: the line goes to stderr and the process exits 1.
    pub(crate) fn fail(line: impl Into<String>) -> Self {
        Report {
            line: line.into(),
            ok: false,
        }
    }
}

/// Which deadline expired, and how long the settle one was (so the diagnostic can name it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deadline {
    Accept,
    Settle(Duration),
}

/// The verdict the **snapshot state alone** settles, or `None` when the daemon's answer is
/// still needed. Consulted before any resolving frame is read, which is what makes the
/// outcome deterministic: the supervisor emits `service_paused(true)` *and* resolves `NoOp`
/// for a stop it declines, and those two travel different seams, so reading whichever
/// arrived first would print a different line on different days.
///
/// The rows are the ordinary service-manager idempotence — a stop of a stopped service is a
/// success, not a failure — plus the two poison rows the snapshot's `poisoned` bit makes
/// distinguishable: the daemon genuinely refuses to re-arm a force-abandoned service until
/// its leaked thread joins (`supervisor.rs`'s `Start` guard), so that is exit 1, while
/// stopping one is exit 0 (there is nothing running to stop).
fn pre_report(verb: ControlVerb, pre: &Pre, service: &str) -> Option<Report> {
    let abandoned = pre.is_abandoned();
    match verb {
        ControlVerb::Start if pre.is_live() => {
            Some(Report::ok(format!("{service}: already running")))
        }
        ControlVerb::Start | ControlVerb::Restart if abandoned => Some(Report::fail(format!(
            "{service}: force-abandoned - the daemon will not re-arm it until its thread joins"
        ))),
        ControlVerb::Stop if abandoned => Some(Report::ok(format!(
            "{service}: already stopped (force-abandoned)"
        ))),
        ControlVerb::Stop if pre.state == "stopped" || pre.state == "crashed" => {
            Some(Report::ok(format!("{service}: already stopped")))
        }
        _ => None,
    }
}

/// The line for a `NoOp` the pre-state does **not** explain: the daemon considered the
/// command and declined it, so the state it declined from is what the operator needs.
fn declined(verb: ControlVerb, pre: &Pre, service: &str) -> Report {
    Report::fail(format!(
        "{service}: the daemon did not {} it (state: {})",
        verb.word(),
        pre.state
    ))
}

/// Whether the daemon owes a prompt frame for this (verb, state) pair, derived arm by arm
/// from the supervisor's `dispatch_control` (`crates/engine/src/supervisor.rs`):
///
/// - a `stop` **or a `restart`** onto a service already `stopping` joins the in-flight
///   waiters and reports nothing until the join,
/// - a `run` at a service that is *not* parked at its gate (starting, busy, queued,
///   checking) is delivered but wakes nothing observable until the run in flight ends.
///
/// Everything else answers at once — synchronously through the reporter (a `start`'s
/// `paused(false)`, a `stop`'s or a live `restart`'s `ServiceStopping`, an `abandon`'s poisoned
/// crash) or through the ack thread's `Meta::ControlNoOp`. `Drains` skips the accept deadline
/// entirely and starts the command out accepted: the daemon *has* taken it, and there is
/// nothing for it to say yet. `crates/engine`'s
/// `the_admission_edges_a_control_client_reads` pins the cells, so a supervisor edit that
/// moves one reddens there rather than silently turning a verb's report into a lie.
fn admission(verb: ControlVerb, pre: &Pre) -> Admission {
    match verb {
        // Both verbs join an in-flight drain silently: a `Stop` onto `Stopping` extends its
        // waiters, and a `Restart` onto `Restarting` — the entry a live restart's own
        // announcement makes read `stopping` — extends its own. The other route into
        // `stopping`, a `restart` onto a `Stopping` entry, is a gated no-op whose
        // `Meta::ControlNoOp` still resolves the command; `Drains` skips the accept deadline,
        // it never suppresses a verdict.
        ControlVerb::Stop | ControlVerb::Restart if pre.state == "stopping" => Admission::Drains,
        ControlVerb::Run if pre.is_live() && pre.state != "armed" => Admission::Drains,
        _ => Admission::Prompt,
    }
}

/// The service a wire [`Event`] is about, or `None` for the skew-rule catch-all.
fn event_service(event: &Event) -> Option<&str> {
    let service = match event {
        Event::ServiceArmed { service }
        | Event::ServicePaused { service, .. }
        | Event::ServiceStopping { service }
        | Event::ServiceQueued { service, .. }
        | Event::ServiceChecking { service }
        | Event::ServiceCheckDone { service }
        | Event::RunStarted { service }
        | Event::StepEntered { service, .. }
        | Event::RunOk { service, .. }
        | Event::RunFailed { service, .. }
        | Event::AgentFinished { service, .. }
        | Event::ServiceError { service, .. }
        | Event::ServiceCrashed { service, .. }
        | Event::ServiceNextRun { service, .. } => service,
        Event::Unknown => return None,
    };
    Some(service.as_str())
}

/// Whether `frame` is the daemon saying *something* about `service` — the weak signal the
/// accept deadline is armed against ("is this daemon answering at all?"), as opposed to the
/// resolving edges [`classify`] reads.
///
/// The two **backfill** frame kinds are deliberately excluded: a TCP attach bursts a
/// service's whole persisted history ahead of the live stream, which would satisfy the
/// accept deadline with pre-command history and defeat the very check it exists for.
fn frame_names(frame: &Frame, service: &str) -> bool {
    match frame {
        Frame::Event(event) => event_service(event) == Some(service),
        Frame::Log(log) => log.service == service,
        Frame::Trace(trace) => trace.service == service,
        Frame::Meta(
            Meta::ControlNoOp { service: named } | Meta::ControlRefused { service: named, .. },
        ) => named == service,
        _ => false,
    }
}

/// Classify one inbound frame against the command in flight. Every frame that is not this
/// command's business is [`Verdict::Ignore`]d — log lines, trace nodes, a TCP attach's
/// backfill burst, and other services' events all flow on this same connection.
fn classify(verb: ControlVerb, pre: &Pre, service: &str, frame: &Frame) -> Verdict {
    match frame {
        // The daemon is draining: an older one refuses every operator verb with its own
        // text, a current one only the verbs its quit will not serve — this service's quit
        // stage has begun (ADR-0026's 2026-10-07 amendment).
        Frame::Meta(Meta::Error { message }) => Verdict::Done(draining_refusal(verb, message)),
        Frame::Meta(Meta::ControlRefused {
            service: named,
            message,
        }) if named == service => Verdict::Done(draining_refusal(verb, message)),
        // The daemon consciously did nothing. What that *means* is read off the snapshot,
        // never off the frame — which carries no verb and no reason, by design.
        Frame::Meta(Meta::ControlNoOp { service: named }) if named == service => Verdict::Done(
            pre_report(verb, pre, service).unwrap_or_else(|| declined(verb, pre, service)),
        ),
        Frame::Event(event) if event_service(event) == Some(service) => {
            classify_event(verb, pre, service, event)
        }
        _ => Verdict::Ignore,
    }
}

/// [`classify`]'s event half: the per-verb settle edge.
///
/// `ServicePaused { paused: false }` is **admission, never the outcome**, for both `start`
/// and `restart`: `rearm` reports it synchronously *before* it spawns the thread, so it says
/// the daemon began the arm — `ServiceArmed` (emitted only after `init` succeeds) or the
/// crash is what says how the arm went. A `poisoned: true` crash is ignored for those two:
/// it is a concurrent abandon landing, not this command's outcome.
fn classify_event(verb: ControlVerb, pre: &Pre, service: &str, event: &Event) -> Verdict {
    // Any resolving edge is read against the snapshot first, for the reason `pre_report`
    // states — the settle and the `NoOp` must not disagree about the same command.
    let settled = |report: Report| Verdict::Done(pre_report(verb, pre, service).unwrap_or(report));
    match (verb, event) {
        (ControlVerb::Start | ControlVerb::Restart, Event::ServicePaused { paused: false, .. }) => {
            Verdict::Admitted
        }
        (ControlVerb::Start | ControlVerb::Restart, Event::ServiceArmed { .. }) => {
            settled(Report::ok(format!("{service}: {}", verb.past())))
        }
        (
            ControlVerb::Start | ControlVerb::Restart,
            Event::ServiceCrashed {
                reason,
                poisoned: false,
                ..
            },
        ) => settled(Report::fail(format!(
            "{service}: on_start faulted - {reason}"
        ))),
        // A live `restart` announces its drain at the token flip exactly as a `stop` does
        // (ADR-0026's 2026-09-06 amendment), and with `Prompt` on that cell this arm is what
        // admits the command — the settle then waits, unbounded, for the re-arm's
        // `ServiceArmed` above.
        (ControlVerb::Stop | ControlVerb::Restart, Event::ServiceStopping { .. }) => {
            Verdict::Admitted
        }
        (ControlVerb::Stop, Event::ServicePaused { paused: true, .. }) => {
            settled(Report::ok(format!("{service}: {}", verb.past())))
        }
        // All three are the same evidence that the beat woke; which one arrives depends on
        // the trigger kind (a poller checks, a queued service waits at its lane door).
        (
            ControlVerb::Run,
            Event::RunStarted { .. } | Event::ServiceQueued { .. } | Event::ServiceChecking { .. },
        ) => settled(Report::ok(format!("{service}: {}", verb.past()))),
        (ControlVerb::Abandon, Event::ServiceCrashed { poisoned: true, .. }) => {
            settled(Report::ok(format!("{service}: {}", verb.past())))
        }
        _ => Verdict::Ignore,
    }
}

/// The honest "the daemon accepted it and is working" line for a verb whose work outlives
/// [`SETTLE_WAIT`] — exit 0, because the daemon *did* take the command. `None` for `abandon`,
/// which has no admitting frame at all (its only frame is terminal) and so can never reach
/// this path.
fn in_flight_line(verb: ControlVerb, service: &str) -> Option<String> {
    Some(match verb {
        ControlVerb::Start => format!("{service}: starting - on_start has not finished"),
        ControlVerb::Restart => format!("{service}: restarting - not armed yet"),
        ControlVerb::Stop => format!("{service}: draining a run in flight"),
        ControlVerb::Run => format!("{service}: run delivered - it has not started yet"),
        ControlVerb::Abandon => return None,
    })
}

/// The report for a deadline that expired: the daemon never answered at all (accept), the
/// work it admitted is still in flight (settle, accepted), or it took the command and said
/// nothing this client could resolve (settle, not accepted).
fn expired(
    verb: ControlVerb,
    pre: &Pre,
    service: &str,
    deadline: Deadline,
    accepted: bool,
) -> Report {
    match deadline {
        Deadline::Accept => Report::fail(format!("{service}: the daemon did not answer")),
        Deadline::Settle(wait) => match accepted.then(|| in_flight_line(verb, service)).flatten() {
            Some(line) => Report::ok(line),
            None => Report::fail(format!(
                "{service}: no {} outcome within {}s (state at attach: {})",
                verb.word(),
                wait.as_secs(),
                pre.state
            )),
        },
    }
}

/// One member of the addressed family, and everything the loop tracks about it: the
/// snapshot state its verdict is read against, whether the daemon has admitted its command,
/// and the report once it settles.
///
/// A family of one — every ordinary service — is a `Vec` of length 1, and the loop below is
/// then today's loop with today's decisions.
#[derive(Debug)]
struct Member {
    name: String,
    pre: Pre,
    accepted: bool,
    report: Option<Report>,
}

impl Member {
    /// One member, seeded accepted when [`admission`] proves the daemon owes it no prompt
    /// frame at all (it took the command into a drain that announces nothing until it ends).
    fn new(verb: ControlVerb, name: String, pre: Pre) -> Self {
        let accepted = admission(verb, &pre) == Admission::Drains;
        Member {
            name,
            pre,
            accepted,
            report: None,
        }
    }
}

/// What one invocation resolved to: a report per family member, or one report about the
/// **invocation** that no member's state could refine.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdicts {
    /// One report per member, in family order.
    Members(Vec<Report>),
    /// A refusal about the whole command — the daemon is draining, or it closed the
    /// connection. One line for the invocation, however many copies were addressed:
    /// neither answer is about any one of them.
    Whole(Report),
}

/// The daemon's own refusal text for a verb it will not take because it is draining. One
/// home, so [`classify`]'s per-member arm and [`drive_family`]'s whole-command branch print
/// the same line for the same frame.
fn draining_refusal(verb: ControlVerb, message: &str) -> Report {
    Report::fail(format!("afkd {}: {message}", verb.invocation()))
}

/// Read frames to a verdict for every addressed member: each command's whole outcome,
/// decided by the pure functions above against the two deadlines.
///
/// Held apart from [`run_control`]'s socket work so it is drivable from a plain channel —
/// which is how the outcome table is tested without a daemon. `heard` is the accept
/// deadline's subject and is **shared**: one frame naming any unsettled member proves the
/// daemon is answering this connection at all. The *budgets* stay per member, because a
/// member `admission` reads as `Drains` holds a settle budget while its sibling still holds
/// an accept one, and collapsing them would settle the draining copy early with the wrong
/// line. `accepted` is the settle deadline's subject, per member.
fn drive_family(
    verb: ControlVerb,
    members: &mut [Member],
    frames: &mpsc::Receiver<Frame>,
    accept: Duration,
    settle: Duration,
) -> Verdicts {
    let started = Instant::now();
    let mut heard = false;
    loop {
        // Settle every member whose own budget is spent, and wait the shortest of what is
        // left — so each member expires on its own deadline, and the pass that wakes on a
        // timeout always has at least one member to settle.
        let elapsed = started.elapsed();
        let mut shortest: Option<Duration> = None;
        for member in members.iter_mut().filter(|m| m.report.is_none()) {
            // The accept deadline governs only until the daemon has said something, and
            // only where a prompt frame is due at all; past that it is the settle deadline
            // all the way down.
            let deadline = if heard || member.accepted {
                Deadline::Settle(settle)
            } else {
                Deadline::Accept
            };
            let budget = match deadline {
                Deadline::Accept => accept,
                Deadline::Settle(wait) => wait,
            };
            match budget.checked_sub(elapsed) {
                Some(remaining) => {
                    shortest = Some(shortest.map_or(remaining, |so_far| so_far.min(remaining)));
                }
                None => {
                    member.report = Some(expired(
                        verb,
                        &member.pre,
                        &member.name,
                        deadline,
                        member.accepted,
                    ));
                }
            }
        }
        // No budget left to wait on means no member left unsettled, so every report is
        // `Some` here and the collect below is the whole family, in family order.
        let Some(remaining) = shortest else {
            return Verdicts::Members(members.iter().filter_map(|m| m.report.clone()).collect());
        };
        match frames.recv_timeout(remaining) {
            // The daemon is draining: it refuses the whole invocation with its own text,
            // once — the refusal is about the daemon, not about any copy.
            Ok(Frame::Meta(Meta::Error { message })) => {
                return Verdicts::Whole(draining_refusal(verb, &message))
            }
            // A quit refuses a family as one — its copies share one quit stage — so a
            // refusal of any copy still waiting is the answer for the whole invocation,
            // printed once (ADR-0026's 2026-10-07 amendment).
            Ok(Frame::Meta(Meta::ControlRefused { service, message }))
                if members
                    .iter()
                    .any(|m| m.report.is_none() && m.name == service) =>
            {
                return Verdicts::Whole(draining_refusal(verb, &message))
            }
            Ok(frame) => {
                for member in members.iter_mut().filter(|m| m.report.is_none()) {
                    heard |= frame_names(&frame, &member.name);
                    match classify(verb, &member.pre, &member.name, &frame) {
                        Verdict::Ignore => {}
                        Verdict::Admitted => member.accepted = true,
                        Verdict::Done(report) => member.report = Some(report),
                    }
                }
            }
            // Nothing arrived within the shortest remaining budget: the next pass settles
            // whichever member that was.
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The reader thread is gone: the daemon closed the connection (or dropped
            // mid-command), so no verdict is coming for anyone. Distinct from a silent
            // daemon.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Verdicts::Whole(Report::fail(format!(
                    "afkd {}: the daemon closed the connection",
                    verb.invocation()
                )))
            }
        }
    }
}

/// [`drive_family`] over exactly one member — the shape every ordinary service takes, and
/// the one the outcome table is read through. Test-only: production always goes through the
/// family loop, whose one-member path this is, so the table's rows are asserted against the
/// same code an `afkd stop <service>` really runs.
#[cfg(test)]
fn drive(
    verb: ControlVerb,
    pre: &Pre,
    service: &str,
    frames: &mpsc::Receiver<Frame>,
    accept: Duration,
    settle: Duration,
) -> Report {
    let mut members = [Member::new(verb, service.to_string(), pre.clone())];
    match drive_family(verb, &mut members, frames, accept, settle) {
        Verdicts::Members(reports) => reports
            .into_iter()
            .next()
            .expect("one member in, one report out"),
        Verdicts::Whole(report) => report,
    }
}

/// One of the two waits, in milliseconds, from its test-only environment override — or
/// `default` when it is unset or unparseable (a typo must not silently disarm a deadline).
fn wait_from_env(key: &str, default: Duration) -> Duration {
    std::env::var(key)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map_or(default, Duration::from_millis)
}

/// Send one operator verb to a daemon and report what it did (ADR-0079 §2a) — no terminal,
/// no dashboard, one line per addressed copy on stdout (exit 0) or stderr (exit 1).
///
/// The endpoint is resolved exactly as `afkd top` resolves it: the invocation's `@host[:port]`
/// target wins, else the client `top { endpoint }`, else the local control socket. HOME-unset
/// propagates through `socket_path`'s `?` to `main`'s config banner (exit 1), like every other
/// mode.
///
/// The service name is checked against the **attach snapshot** before anything is written.
/// That is load-bearing, not a nicety: the supervisor answers a control naming an unknown
/// service with a plain `NoOp`, which is indistinguishable on the wire from "already
/// stopped" — so a client that skipped the check would cheerfully report success for a
/// service that does not exist.
///
/// The same snapshot is what the **family** is read off (ADR-0047 decision #8): a base name
/// addresses that service and every live copy of it, so the fan-out is client-side — one
/// ordinary command frame per copy, no wire change and no daemon change. `afkd top` is
/// untouched by it, because the mux keeps sending its commands one service wide.
///
/// coverage: Category-A effectful exclusion — this body needs a live daemon socket (and, on a
/// gated endpoint, a real terminal for the password prompt). The liftable decision logic is
/// `admission` / `pre_report` / `classify` / `expired` / `in_flight_line` and the
/// `drive_family` loop over a plain channel, all unit-tested below; `resolve_target` and
/// `attach` are `top.rs`'s, already covered; and `crates/cli/tests/e2e_control.rs` drives the
/// whole thing against a real daemon over a real socket.
pub fn run_control(
    verb: ControlVerb,
    service: &str,
    target: Option<String>,
) -> Result<Outcome, DefaultConfigPathError> {
    // Read afkd.conf best-effort for the client `top { }` defaults, exactly as `run_top`
    // does: a load failure just means no configured endpoint/password, not a fatal.
    let config = default_config_path().ok().and_then(crate::load_quiet);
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
        // The endpoint is gated and this dial carried no password (§6 amendment): prompt
        // once and redial, the two-step `run_top` takes. `prompt_password` is best-effort
        // about the terminal, so a piped secret works — but an **empty** answer (an EOF on
        // a scripted invocation, which reads back as `Ok("")`) must not be redialled with:
        // that would send an empty password and report the daemon's generic reject instead
        // of the missing-credential fault the operator actually has.
        Err(err) if err.challenged => {
            let entered = prompt_password().unwrap_or_default();
            if entered.is_empty() {
                eprintln!(
                    "afkd {}: {} requires a password - set it in the client's `top {{ password }}`",
                    verb.invocation(),
                    target.label()
                );
                return Ok(Outcome::Failure);
            }
            if let Target::Tcp { password, .. } = &mut target {
                *password = Some(entered);
            }
            match attach(&target) {
                Ok(attached) => attached,
                Err(err) => return Ok(refuse(verb, &err.message)),
            }
        }
        Err(err) => return Ok(refuse(verb, &err.message)),
    };

    let Attached {
        reader,
        mut write_half,
        services,
        ..
    } = attached;
    // The operand names a service **and** every live copy of it. A family is anchored on its
    // copy 0 — the bare operand or `<operand>.0` — so an empty answer means "neither the
    // operand nor its copy 0 is in this snapshot", the unknown-name check this replaces,
    // and its refusal is unchanged. The operand itself may be absent while its family is
    // not: under `instances N` or `auto` the live names are `develop.0`, `develop.1`, ….
    let family = instance_family(service, services.iter().map(|s| s.name.as_str()));
    if family.is_empty() {
        return Ok(refuse(
            verb,
            &format!("no service named {service} at {}", target.label()),
        ));
    }
    let mut members: Vec<Member> = family
        .iter()
        .filter_map(|name| {
            // Every family name came off this snapshot, so the lookup always answers.
            let entry = services.iter().find(|s| &s.name == name)?;
            let pre = Pre {
                state: entry.state.clone(),
                poisoned: entry.poisoned,
            };
            Some(Member::new(verb, name.clone(), pre))
        })
        .collect();

    // One ordinary command frame per copy, in family order, all written before the reader
    // starts — so the whole family rides one connection and one shared frame stream. A write
    // that fails part-way refuses the **invocation**, exactly as the single-service write
    // does: the socket is gone, so there is no verdict coming for the copies already sent
    // either, and one refusal about the connection is the honest report.
    for member in &members {
        if let Err(err) = write_frame(&mut write_half, &Frame::Command(verb.command(&member.name)))
        {
            return Ok(refuse(verb, &format!("cannot send the command: {err}")));
        }
    }
    // The reader runs on its own thread over the client's one line reader, rather than a
    // read timeout on the socket: a timeout mid-line would leave `read_line`'s partial bytes
    // in an unspecified state, while `read_loop` already caps every line and skips malformed
    // ones. It is detached and dies with this one-shot process.
    let (frames_tx, frames_rx) = mpsc::channel::<Frame>();
    thread::Builder::new()
        .name("afkd-control-read".into())
        .spawn(move || read_loop(reader, frames_tx))
        .ok();

    let verdicts = drive_family(
        verb,
        &mut members,
        &frames_rx,
        wait_from_env(ACCEPT_WAIT_ENV, ACCEPT_WAIT),
        wait_from_env(SETTLE_WAIT_ENV, SETTLE_WAIT),
    );
    // In family order, whatever order the daemon answered in: successes to stdout, failures
    // to stderr, and the invocation fails if any copy's line is a failure.
    let reports = match verdicts {
        Verdicts::Members(reports) => reports,
        Verdicts::Whole(report) => vec![report],
    };
    let mut outcome = Outcome::Success;
    for report in reports {
        if report.ok {
            println!("{}", report.line);
        } else {
            eprintln!("{}", report.line);
            outcome = Outcome::Failure;
        }
    }
    Ok(outcome)
}

/// Print a diagnostic **about the invocation** — an unreachable daemon, an unknown service
/// name, a socket that would not take the command — and fail. Prefixed `afkd <invocation>: ` like
/// `afkd top: `, which is what separates it from the unprefixed `<service>: <outcome>` lines
/// that report on the service itself.
fn refuse(verb: ControlVerb, message: &str) -> Outcome {
    eprintln!("afkd {}: {message}", verb.invocation());
    Outcome::Failure
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Log, LogStream, Trace, TraceEvent};

    /// The service the whole table is driven against: a **qualified** name (the shape the
    /// daemon actually knows, `<namespace>::<service>`), which is also the shape a naive
    /// `split(':')` would mangle.
    const SVC: &str = "lunchbox::develop";

    /// A second, adversarial name: non-ASCII, wide CJK, and long. Every line this module
    /// prints interpolates the name, so the formatting is exercised on something that is not
    /// a 3-letter ASCII placeholder.
    const WIDE: &str = "München::строка::日本語-a-very-long-service-name";

    /// A crash reason as the engine really produces one: multi-line, with the failing
    /// command and its output quoted. The `on_start faulted - <reason>` line embeds it verbatim.
    const MULTILINE_REASON: &str = "on_start faulted: run_cmd `docker start lunchbox-mongodb`\n  \
                                    Error response from daemon: No such container\n  exit 1";

    fn pre(state: &str) -> Pre {
        Pre {
            state: state.to_string(),
            poisoned: false,
        }
    }

    fn poisoned(state: &str) -> Pre {
        Pre {
            state: state.to_string(),
            poisoned: true,
        }
    }

    /// Every coarse badge label the daemon puts on a snapshot entry
    /// (`host::BroadcastReporter::emit`'s vocabulary, `top::badge_from_state`'s inverse).
    const STATES: &[&str] = &[
        "starting", "armed", "busy", "queued", "checking", "stopping", "stopped", "crashed",
    ];

    const VERBS: &[ControlVerb] = &[
        ControlVerb::Start,
        ControlVerb::Stop,
        ControlVerb::Restart,
        ControlVerb::Run,
        ControlVerb::Abandon,
    ];

    fn armed(service: &str) -> Frame {
        Frame::Event(Event::ServiceArmed {
            service: service.to_string(),
        })
    }

    fn paused(service: &str, paused: bool) -> Frame {
        Frame::Event(Event::ServicePaused {
            service: service.to_string(),
            paused,
        })
    }

    fn crashed(service: &str, reason: &str, poisoned: bool) -> Frame {
        Frame::Event(Event::ServiceCrashed {
            service: service.to_string(),
            reason: reason.to_string(),
            poisoned,
        })
    }

    fn stopping(service: &str) -> Frame {
        Frame::Event(Event::ServiceStopping {
            service: service.to_string(),
        })
    }

    fn no_op(service: &str) -> Frame {
        Frame::Meta(Meta::ControlNoOp {
            service: service.to_string(),
        })
    }

    /// The resolved line for a `(verb, pre, frame)` triple, or `None` when the frame does
    /// not resolve the command — the table-driven shape the rows below read.
    fn resolved(verb: ControlVerb, pre: &Pre, service: &str, frame: &Frame) -> Option<Report> {
        match classify(verb, pre, service, frame) {
            Verdict::Done(report) => Some(report),
            _ => None,
        }
    }

    #[test]
    fn the_already_rows_are_read_off_the_snapshot_not_the_frame() {
        // D3: the "already …" set, per verb, read from the attach snapshot. This is what
        // makes a declined stop deterministic — the supervisor emits `service_paused(true)`
        // *and* resolves `NoOp` for one, on two different seams, so a client that read
        // whichever arrived first would print a different line on different days. Both
        // frames are driven here and must produce the identical report.
        for frame in [no_op(SVC), paused(SVC, true)] {
            assert_eq!(
                resolved(ControlVerb::Stop, &pre("stopped"), SVC, &frame),
                Some(Report::ok(format!("{SVC}: already stopped"))),
                "a stop of a stopped service is idempotent, whichever frame lands first"
            );
        }
        // A clean (re-armable) crash is stopped too — nothing is running to stop.
        assert_eq!(
            resolved(ControlVerb::Stop, &pre("crashed"), SVC, &no_op(SVC)),
            Some(Report::ok(format!("{SVC}: already stopped")))
        );
        // …and a **poisoned** one says so, still exit 0: the thread is leaked, but there is
        // nothing left running that a stop could park.
        assert_eq!(
            resolved(ControlVerb::Stop, &poisoned("crashed"), SVC, &no_op(SVC)),
            Some(Report::ok(format!(
                "{SVC}: already stopped (force-abandoned)"
            )))
        );
        // Every live state answers a `start` with `already running`, exit 0.
        for state in ["starting", "armed", "busy", "queued", "checking"] {
            let report = resolved(ControlVerb::Start, &pre(state), SVC, &no_op(SVC))
                .expect("a NoOp always resolves");
            assert_eq!(
                report,
                Report::ok(format!("{SVC}: already running")),
                "{state}"
            );
        }
        // The two poison rows that are **not** idempotent: the daemon genuinely refuses to
        // re-arm a force-abandoned service until its leaked thread joins, so exit 1.
        for verb in [ControlVerb::Start, ControlVerb::Restart] {
            let report = resolved(verb, &poisoned("crashed"), WIDE, &no_op(WIDE))
                .expect("a NoOp always resolves");
            assert_eq!(
                report,
                Report::fail(format!(
                    "{WIDE}: force-abandoned - the daemon will not re-arm it until its thread joins"
                )),
                "{}",
                verb.word()
            );
            assert!(!report.ok);
        }
    }

    #[test]
    fn a_no_op_the_snapshot_does_not_explain_names_the_verb_and_the_state() {
        // The fallback row: the daemon considered the command and declined it, so the line
        // carries both the verb and the state it declined from. `restart`/`run`/`abandon`
        // have an empty "already" set, so this is their whole `NoOp` story.
        assert_eq!(
            resolved(ControlVerb::Restart, &pre("stopping"), SVC, &no_op(SVC)),
            Some(Report::fail(format!(
                "{SVC}: the daemon did not restart it (state: stopping)"
            )))
        );
        assert_eq!(
            resolved(ControlVerb::Run, &pre("stopped"), SVC, &no_op(SVC)),
            Some(Report::fail(format!(
                "{SVC}: the daemon did not run it (state: stopped)"
            )))
        );
        assert_eq!(
            resolved(ControlVerb::Abandon, &pre("armed"), SVC, &no_op(SVC)),
            Some(Report::fail(format!(
                "{SVC}: the daemon did not abandon it (state: armed)"
            )))
        );
    }

    #[test]
    fn each_verb_settles_on_its_own_edge() {
        // The §Approach-4 table.
        assert_eq!(
            resolved(ControlVerb::Start, &pre("stopped"), SVC, &armed(SVC)),
            Some(Report::ok(format!("{SVC}: armed")))
        );
        assert_eq!(
            resolved(ControlVerb::Restart, &pre("stopped"), SVC, &armed(SVC)),
            Some(Report::ok(format!("{SVC}: restarted")))
        );
        // A faulting `init` carries the fault's own text, multi-line and all: the operator
        // reads the reason, not "it did not start".
        let faulted = resolved(
            ControlVerb::Start,
            &pre("stopped"),
            SVC,
            &crashed(SVC, MULTILINE_REASON, false),
        )
        .expect("a crash resolves a start");
        assert_eq!(
            faulted,
            Report::fail(format!("{SVC}: on_start faulted - {MULTILINE_REASON}"))
        );
        assert!(
            faulted.line.contains("No such container") && faulted.line.lines().count() == 3,
            "the fault's own multi-line text survives verbatim: {:?}",
            faulted.line
        );
        // An **empty** reason is the degenerate input, and must still read as a fault
        // rather than a dangling dash with nothing after it.
        assert_eq!(
            resolved(
                ControlVerb::Restart,
                &pre("stopped"),
                SVC,
                &crashed(SVC, "", false)
            ),
            Some(Report::fail(format!("{SVC}: on_start faulted - ")))
        );
        assert_eq!(
            resolved(ControlVerb::Stop, &pre("armed"), SVC, &paused(SVC, true)),
            Some(Report::ok(format!("{SVC}: stopped")))
        );
        // A run settles on any of the three "the beat woke" edges — which one arrives
        // depends on the trigger kind.
        for frame in [
            Frame::Event(Event::RunStarted {
                service: SVC.into(),
            }),
            Frame::Event(Event::ServiceQueued {
                service: SVC.into(),
                queue: "ops::heavy".into(),
            }),
            Frame::Event(Event::ServiceChecking {
                service: SVC.into(),
            }),
        ] {
            assert_eq!(
                resolved(ControlVerb::Run, &pre("armed"), SVC, &frame),
                Some(Report::ok(format!("{SVC}: run started"))),
                "{frame:?}"
            );
        }
        assert_eq!(
            resolved(
                ControlVerb::Abandon,
                &pre("stopping"),
                SVC,
                &crashed(SVC, "force-abandoned by the operator", true)
            ),
            Some(Report::ok(format!("{SVC}: abandoned")))
        );
    }

    #[test]
    fn an_admitting_frame_is_never_the_outcome() {
        // The distinction the whole `start` report turns on: `rearm` reports
        // `paused(false)` synchronously, *before* it spawns the thread, so it says the
        // daemon began the arm — not that `init` finished.
        for verb in [ControlVerb::Start, ControlVerb::Restart] {
            assert_eq!(
                classify(verb, &pre("stopped"), SVC, &paused(SVC, false)),
                Verdict::Admitted,
                "{}",
                verb.word()
            );
        }
        assert_eq!(
            classify(
                ControlVerb::Stop,
                &pre("armed"),
                SVC,
                &Frame::Event(Event::ServiceStopping {
                    service: SVC.into()
                })
            ),
            Verdict::Admitted
        );
        // A poisoned crash is a concurrent abandon landing, not a start's outcome.
        assert_eq!(
            classify(
                ControlVerb::Start,
                &pre("stopped"),
                SVC,
                &crashed(SVC, "force-abandoned by the operator", true)
            ),
            Verdict::Ignore
        );
    }

    #[test]
    fn a_frame_about_another_service_is_ignored_whatever_it_says() {
        // Every frame on this connection flows past: other services' events, log lines,
        // trace nodes. None of them may resolve — including the *same* settle edge for a
        // neighbour, and including a `ControlNoOp` naming a different service.
        let other = "lunchbox::staging";
        for frame in [
            armed(other),
            paused(other, true),
            no_op(other),
            crashed(other, MULTILINE_REASON, false),
            Frame::Log(Log {
                service: SVC.into(),
                stream: LogStream::Stdout,
                line: "[lunchbox::develop] building…".into(),
                node: None,
            }),
            Frame::Event(Event::StepEntered {
                service: SVC.into(),
                breadcrumb: "run_cmd".into(),
            }),
            Frame::Meta(Meta::Quitting),
        ] {
            assert_eq!(
                classify(ControlVerb::Stop, &pre("armed"), SVC, &frame),
                Verdict::Ignore,
                "{frame:?}"
            );
        }
    }

    #[test]
    fn a_host_load_frame_is_ignored_and_cannot_settle_a_command() {
        // The daemon broadcasts its host load once a second (ADR-0080) to **every** attached
        // client, including a scripted one mid-verdict — so `afkd stop` and its siblings now
        // meet load frames on their own connection. The existing catch-alls are what carry
        // that, and this pins them: the frame resolves nothing for any verb, and it does not
        // count as the daemon "answering about this service" either, so it cannot satisfy the
        // accept deadline the way a real frame does. Deliberately no `HostLoad` arm is added
        // to `classify` — that would be the bug, not the fix.
        let load = Frame::Meta(Meta::HostLoad {
            cpu_pct: 100,
            mem_used: 10_415_140_044,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps: 1_258_291,
            tx_bps: 90_112,
        });
        for verb in [
            ControlVerb::Start,
            ControlVerb::Stop,
            ControlVerb::Restart,
            ControlVerb::Run,
            ControlVerb::Abandon,
        ] {
            assert_eq!(
                classify(verb, &pre("armed"), SVC, &load),
                Verdict::Ignore,
                "{} ignores a load frame",
                verb.word()
            );
        }
        assert!(
            !frame_names(&load, SVC),
            "a load frame names no service, so it cannot arm the accept deadline"
        );
    }

    #[test]
    fn the_daemons_own_refusal_text_is_what_the_verb_prints() {
        // A draining daemon answers every operator verb with `Meta::Error`. Its text is the
        // daemon's, not a re-worded client guess — prefixed `afkd <verb>: ` because it is a
        // diagnostic about the invocation, not about the service's state.
        assert_eq!(
            resolved(
                ControlVerb::Run,
                &pre("armed"),
                SVC,
                &Frame::Meta(Meta::Error {
                    message: "The daemon is shutting down".into()
                })
            ),
            Some(Report::fail("afkd run: The daemon is shutting down"))
        );
    }

    #[test]
    fn a_quitting_daemons_refusal_of_this_service_is_what_the_verb_prints() {
        // ADR-0026 (2026-10-07): a quit refuses a verb per service, answering the issuing
        // client `Meta::ControlRefused`. The verb prints the daemon's sentence, as for the
        // old blanket refusal; one naming another service is not this command's answer.
        let refused = |service: &str| {
            Frame::Meta(Meta::ControlRefused {
                service: service.into(),
                message: "The daemon is shutting down".into(),
            })
        };
        assert_eq!(
            resolved(ControlVerb::Run, &pre("stopping"), SVC, &refused(SVC)),
            Some(Report::fail("afkd run: The daemon is shutting down"))
        );
        assert!(frame_names(&refused(SVC), SVC));
        assert_eq!(
            classify(
                ControlVerb::Run,
                &pre("stopping"),
                SVC,
                &refused("afkd::develop.1")
            ),
            Verdict::Ignore,
        );
        assert!(!frame_names(&refused("afkd::develop.1"), SVC));
    }

    #[test]
    fn the_admission_matrix_names_the_three_arms_that_announce_nothing() {
        // D6, cell by cell. The three `Drains` cells are exactly the supervisor arms that
        // report nothing until a drain (or a run in flight) ends: a stop **or a restart**
        // joining an in-flight drain, and a run at a service that is not parked at its gate.
        // Everything else must answer promptly, and is held to the accept deadline — a
        // *live* `restart` included, since its drain arm now announces `ServiceStopping` at
        // the token flip exactly as a `stop` does.
        let drains = |verb: ControlVerb, state: &str| admission(verb, &pre(state));
        assert_eq!(drains(ControlVerb::Stop, "stopping"), Admission::Drains);
        assert_eq!(
            drains(ControlVerb::Restart, "stopping"),
            Admission::Drains,
            "a restart joining an in-flight restart extends its waiters and says nothing"
        );
        for state in ["starting", "armed", "busy", "queued", "checking"] {
            assert_eq!(
                drains(ControlVerb::Restart, state),
                Admission::Prompt,
                "a live restart announces `ServiceStopping` synchronously ({state})"
            );
            assert_eq!(
                drains(ControlVerb::Stop, state),
                Admission::Prompt,
                "a stop announces `ServiceStopping` synchronously ({state})"
            );
        }
        for state in ["starting", "busy", "queued", "checking"] {
            assert_eq!(
                drains(ControlVerb::Run, state),
                Admission::Drains,
                "a run at a service already working wakes nothing observable ({state})"
            );
        }
        assert_eq!(
            drains(ControlVerb::Run, "armed"),
            Admission::Prompt,
            "a run at a parked-armed service starts one at once"
        );
        // Everything not named above is `Prompt` — including every `abandon`, which is why it
        // can never reach the in-flight report.
        for state in STATES {
            assert_eq!(
                drains(ControlVerb::Abandon, state),
                Admission::Prompt,
                "{state}"
            );
            assert_eq!(
                drains(ControlVerb::Start, state),
                Admission::Prompt,
                "{state}"
            );
        }
    }

    #[test]
    fn every_expiry_has_a_line() {
        // The accept deadline: nothing at all about this service.
        assert_eq!(
            expired(
                ControlVerb::Stop,
                &pre("armed"),
                SVC,
                Deadline::Accept,
                false
            ),
            Report::fail(format!("{SVC}: the daemon did not answer"))
        );
        // The settle deadline on an **accepted** command: honest in-flight, exit 0. The
        // daemon took it and is working; a script that needs the stronger guarantee greps
        // for the settled word.
        let settle = Deadline::Settle(SETTLE_WAIT);
        assert_eq!(
            expired(ControlVerb::Start, &pre("stopped"), SVC, settle, true),
            Report::ok(format!("{SVC}: starting - on_start has not finished"))
        );
        assert_eq!(
            expired(ControlVerb::Restart, &pre("armed"), SVC, settle, true),
            Report::ok(format!("{SVC}: restarting - not armed yet"))
        );
        assert_eq!(
            expired(ControlVerb::Stop, &pre("stopping"), SVC, settle, true),
            Report::ok(format!("{SVC}: draining a run in flight"))
        );
        assert_eq!(
            expired(ControlVerb::Run, &pre("busy"), SVC, settle, true),
            Report::ok(format!("{SVC}: run delivered - it has not started yet"))
        );
        // …and the settle deadline on a command nothing ever admitted: the state at attach
        // is named, since that is the only thing the client can still say about it. `abandon`
        // has no in-flight line at all, so it lands here even when marked accepted.
        assert_eq!(
            expired(ControlVerb::Abandon, &pre("stopping"), SVC, settle, true),
            Report::fail(format!(
                "{SVC}: no abandon outcome within 30s (state at attach: stopping)"
            ))
        );
        assert_eq!(
            expired(ControlVerb::Run, &pre("armed"), WIDE, settle, false),
            Report::fail(format!(
                "{WIDE}: no run outcome within 30s (state at attach: armed)"
            ))
        );
        // The named wait is the one actually waited, not a hard-coded 30: an overridden
        // deadline must not print a lie.
        assert!(expired(
            ControlVerb::Run,
            &pre("armed"),
            SVC,
            Deadline::Settle(Duration::from_millis(2500)),
            false
        )
        .line
        .contains("within 2s"));
    }

    /// A channel pre-loaded with `frames`, with its sender **kept alive** (a dropped sender
    /// would disconnect the receiver and short-circuit the deadline paths under test).
    fn channel(frames: Vec<Frame>) -> (mpsc::Sender<Frame>, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel();
        for frame in frames {
            tx.send(frame).expect("the receiver is alive");
        }
        (tx, rx)
    }

    /// The two waits, short enough that the deadline tests cost milliseconds.
    const FAST_ACCEPT: Duration = Duration::from_millis(120);
    const FAST_SETTLE: Duration = Duration::from_millis(240);

    #[test]
    fn the_driver_reads_past_the_noise_to_the_settle_edge() {
        // A realistic stream: the daemon's live chatter for this service and its
        // neighbours, then the edge. Only the edge resolves, and the noise ahead of it does
        // not make the driver report early.
        let (_tx, rx) = channel(vec![
            Frame::Log(Log {
                service: SVC.into(),
                stream: LogStream::Stderr,
                line: "[lunchbox::develop] docker: pulling…".into(),
                node: Some(7),
            }),
            armed("lunchbox::staging"),
            Frame::Event(Event::ServiceStopping {
                service: SVC.into(),
            }),
            Frame::Event(Event::ServiceNextRun {
                service: "lunchbox::staging".into(),
                next_ms: Some(1_800_000),
            }),
            paused(SVC, true),
            armed(SVC),
        ]);
        assert_eq!(
            drive(
                ControlVerb::Stop,
                &pre("busy"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::ok(format!("{SVC}: stopped")),
            "the stop settles on its own edge, not on the neighbour's or the trailing armed"
        );
    }

    #[test]
    fn a_silent_daemon_is_reported_at_the_accept_deadline() {
        // A verb the matrix proves must answer promptly, met with silence: the daemon is
        // not answering, which is a different fault from slow work.
        let (_tx, rx) = channel(Vec::new());
        let started = Instant::now();
        assert_eq!(
            drive(
                ControlVerb::Stop,
                &pre("armed"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::fail(format!("{SVC}: the daemon did not answer"))
        );
        assert!(
            started.elapsed() < FAST_SETTLE,
            "the accept deadline, not the settle one, is what expired"
        );
    }

    #[test]
    fn a_backfill_burst_does_not_pass_for_an_answer() {
        // A TCP attach bursts the service's whole persisted history ahead of the live
        // stream. It names the service, but it is *history* — counting it as an answer
        // would silently disarm the accept deadline for every remote invocation.
        let (_tx, rx) = channel(vec![
            Frame::Backfill(Trace {
                service: SVC.into(),
                event: TraceEvent::Unknown,
            }),
            Frame::Backfill(Trace {
                service: SVC.into(),
                event: TraceEvent::Unknown,
            }),
        ]);
        assert_eq!(
            drive(
                ControlVerb::Abandon,
                &pre("stopping"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::fail(format!("{SVC}: the daemon did not answer"))
        );
    }

    #[test]
    fn a_live_frame_about_the_service_buys_the_settle_wait() {
        // The accept deadline asks "is this daemon answering *about this service*?", so any
        // live frame naming it satisfies it — after which the command has the full settle
        // wait to resolve. Here nothing ever resolves it, so the not-accepted settle row is
        // what reports.
        let (_tx, rx) = channel(vec![Frame::Trace(Trace {
            service: SVC.into(),
            event: TraceEvent::Unknown,
        })]);
        let started = Instant::now();
        assert_eq!(
            drive(
                ControlVerb::Run,
                &pre("armed"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::fail(format!(
                "{SVC}: no run outcome within 0s (state at attach: armed)"
            ))
        );
        assert!(
            started.elapsed() >= FAST_SETTLE,
            "the trace frame bought the full settle wait"
        );
    }

    #[test]
    fn a_draining_verb_skips_the_accept_deadline_and_reports_in_flight() {
        // The B2 case: a second `stop` onto an in-flight drain joins the waiters and the
        // supervisor reports *nothing* until the join. Holding it to the accept deadline
        // would report "the daemon did not answer" for a command the daemon accepted.
        let (_tx, rx) = channel(Vec::new());
        let started = Instant::now();
        assert_eq!(
            drive(
                ControlVerb::Stop,
                &pre("stopping"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::ok(format!("{SVC}: draining a run in flight"))
        );
        assert!(
            started.elapsed() >= FAST_SETTLE,
            "the accept deadline was skipped, so the settle one is what expired"
        );
    }

    #[test]
    fn an_admitted_start_whose_init_outruns_the_settle_wait_reports_in_flight() {
        // The B1 case: `init` is a long-running command, so the arm is admitted
        // (`paused(false)`) and `ServiceArmed` is minutes away. Exit 0 with a line that
        // says plainly that `init` has not finished — never a false "did not answer".
        let (_tx, rx) = channel(vec![paused(SVC, false)]);
        assert_eq!(
            drive(
                ControlVerb::Start,
                &pre("stopped"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::ok(format!("{SVC}: starting - on_start has not finished"))
        );
    }

    #[test]
    fn a_closed_connection_is_reported_as_itself() {
        // The reader thread ends on EOF, dropping its sender. That is the daemon going away
        // mid-command — not a silent daemon, and not an outcome.
        let (tx, rx) = channel(Vec::new());
        drop(tx);
        assert_eq!(
            drive(
                ControlVerb::Stop,
                &pre("armed"),
                SVC,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE
            ),
            Report::fail("afkd stop: the daemon closed the connection")
        );
    }

    #[test]
    fn every_verb_maps_to_its_own_wire_command_and_word() {
        // The five words, the five wire commands, and the five settled spellings — no two
        // verbs share any of them (a copy-paste in `command`/`word`/`past` would collapse
        // one pair and be invisible in every other test here).
        let words: std::collections::BTreeSet<_> = VERBS.iter().map(|v| v.word()).collect();
        let pasts: std::collections::BTreeSet<_> = VERBS.iter().map(|v| v.past()).collect();
        assert_eq!(words.len(), VERBS.len());
        assert_eq!(pasts.len(), VERBS.len());
        assert_eq!(
            ControlVerb::Stop.command(WIDE),
            proto::Command::Stop {
                service: WIDE.into()
            },
            "the wire command carries the name verbatim, qualifiers and all"
        );
        let wire: Vec<proto::Command> = VERBS.iter().map(|v| v.command(SVC)).collect();
        assert_eq!(
            wire,
            vec![
                proto::Command::Start {
                    service: SVC.into()
                },
                proto::Command::Stop {
                    service: SVC.into()
                },
                proto::Command::Restart {
                    service: SVC.into()
                },
                proto::Command::Run {
                    service: SVC.into()
                },
                proto::Command::Abandon {
                    service: SVC.into()
                },
            ],
            "each verb sends its own wire command, in the order the enum declares them"
        );
    }

    #[test]
    fn every_verbs_invocation_is_what_the_operator_types() {
        // `abandon` is the one verb that is not a command word: the operator types it as a
        // flag on `stop`, so every line quoting the command back must print that spelling —
        // while its prose word stays the single verb ("did not abandon it").
        let invocations: Vec<_> = VERBS.iter().map(|v| v.invocation()).collect();
        assert_eq!(
            invocations,
            ["start", "stop", "restart", "run", "stop --abandon"]
        );
        assert_eq!(
            draining_refusal(ControlVerb::Abandon, "The daemon is shutting down"),
            Report::fail("afkd stop --abandon: The daemon is shutting down")
        );
        assert_eq!(
            resolved(ControlVerb::Abandon, &pre("armed"), WIDE, &no_op(WIDE)),
            Some(Report::fail(format!(
                "{WIDE}: the daemon did not abandon it (state: armed)"
            )))
        );
    }

    // ---- ADR-0047 #8: a base name addresses the family, client-side ----------------

    /// The adversarial family the fan-out is driven over: [`WIDE`]'s base plus two copies,
    /// so every line the loop prints interpolates a non-ASCII, wide, long, `::`-qualified
    /// name carrying the machine-made `.<index>` suffix.
    fn wide_family() -> Vec<String> {
        vec![
            format!("{WIDE}.0"),
            format!("{WIDE}.1"),
            format!("{WIDE}.2"),
        ]
    }

    /// The members of a family, each with its snapshot state — `(name, state)` in family
    /// order, exactly as `run_control` builds them off the attach snapshot.
    fn members(verb: ControlVerb, family: &[(&str, &str)]) -> Vec<Member> {
        family
            .iter()
            .map(|(name, state)| Member::new(verb, (*name).to_string(), pre(state)))
            .collect()
    }

    #[test]
    fn a_family_reports_one_line_per_copy_in_family_order() {
        // The copies settle out of order — the daemon answers whichever drains first — and
        // the report is still in family order, because that is the order the operator wrote
        // and the only stable one.
        let family = wide_family();
        let mut m = members(
            ControlVerb::Stop,
            &[
                (&family[0], "armed"),
                (&family[1], "busy"),
                (&family[2], "armed"),
            ],
        );
        let (_tx, rx) = channel(vec![
            paused(&family[2], true),
            // A neighbour's chatter and a log line share this connection; neither resolves
            // anything here.
            armed("lunchbox::staging"),
            Frame::Log(Log {
                service: family[1].clone(),
                stream: LogStream::Stderr,
                line: "[copy] draining…".into(),
                node: Some(3),
            }),
            paused(&family[0], true),
            paused(&family[1], true),
        ]);
        assert_eq!(
            drive_family(ControlVerb::Stop, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE),
            Verdicts::Members(
                family
                    .iter()
                    .map(|name| Report::ok(format!("{name}: stopped")))
                    .collect()
            ),
        );
    }

    #[test]
    fn one_copys_failure_does_not_settle_its_siblings() {
        // A realistic mixed restart: one copy re-armed, one is still draining (admitted,
        // so its in-flight line is a **success**), and one never answered at all. Each row
        // is read against that copy's own snapshot state, and the invocation fails because
        // one of them did.
        let family = wide_family();
        let mut m = members(
            ControlVerb::Restart,
            &[
                (&family[0], "armed"),
                (&family[1], "armed"),
                (&family[2], "armed"),
            ],
        );
        let (_tx, rx) = channel(vec![
            stopping(&family[0]),
            stopping(&family[1]),
            armed(&family[0]),
        ]);
        let verdicts = drive_family(ControlVerb::Restart, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE);
        assert_eq!(
            verdicts,
            Verdicts::Members(vec![
                Report::ok(format!("{}: restarted", family[0])),
                Report::ok(format!("{}: restarting - not armed yet", family[1])),
                // A frame naming a *sibling* is still the daemon answering this connection,
                // so this copy is past the accept deadline and held to the settle one.
                Report::fail(format!(
                    "{}: no restart outcome within 0s (state at attach: armed)",
                    family[2]
                )),
            ]),
        );
        let Verdicts::Members(reports) = verdicts else {
            unreachable!("a per-member verdict")
        };
        assert!(
            reports.iter().any(|r| !r.ok),
            "the invocation fails when any copy's line does",
        );
    }

    #[test]
    fn each_copy_is_held_to_its_own_deadline() {
        // The budgets are per member even though the accept window is shared: a copy the
        // `admission` matrix reads as `Drains` owes no prompt frame and holds the settle
        // budget, while its armed sibling is still on the accept one. A single collapsed
        // deadline would settle the draining copy early — with the wrong line.
        let family = wide_family();
        let mut m = members(
            ControlVerb::Stop,
            &[(&family[0], "stopping"), (&family[1], "armed")],
        );
        let (_tx, rx) = channel(Vec::new());
        let started = Instant::now();
        assert_eq!(
            drive_family(ControlVerb::Stop, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE),
            Verdicts::Members(vec![
                Report::ok(format!("{}: draining a run in flight", family[0])),
                Report::fail(format!("{}: the daemon did not answer", family[1])),
            ]),
        );
        assert!(
            started.elapsed() >= FAST_SETTLE,
            "the draining copy kept its full settle budget",
        );
    }

    #[test]
    fn a_quit_refusing_one_copy_refuses_the_invocation_once() {
        // A quit decides a family by its one stage, so the first copy's refusal answers
        // the whole `afkd start <family>`, printed once — and it is the line a single
        // service prints, over the same frame.
        let family = wide_family();
        let refusal = Frame::Meta(Meta::ControlRefused {
            service: family[1].clone(),
            message: "The daemon is shutting down".into(),
        });
        let mut m = members(
            ControlVerb::Start,
            &[
                (&family[0], "stopped"),
                (&family[1], "stopped"),
                (&family[2], "stopped"),
            ],
        );
        let (_tx, rx) = channel(vec![refusal.clone()]);
        let verdicts = drive_family(ControlVerb::Start, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE);
        assert_eq!(
            verdicts,
            Verdicts::Whole(Report::fail("afkd start: The daemon is shutting down")),
        );
        let Verdicts::Whole(whole) = verdicts else {
            unreachable!("a whole-command verdict")
        };
        assert_eq!(
            Verdict::Done(whole),
            classify(ControlVerb::Start, &pre("stopped"), &family[1], &refusal),
        );
    }

    #[test]
    fn a_whole_command_refusal_is_printed_once_for_the_invocation() {
        // Two answers are about the **daemon**, not about any one copy: it is draining, and
        // it closed the connection. Each is one line for the invocation, however many
        // copies were addressed — and the draining text is the same one a single service
        // reads, taken from the same helper rather than spelled twice.
        let family = wide_family();
        let refusal = Frame::Meta(Meta::Error {
            message: "the daemon is shutting down".into(),
        });
        let mut m = members(
            ControlVerb::Stop,
            &[
                (&family[0], "armed"),
                (&family[1], "armed"),
                (&family[2], "armed"),
            ],
        );
        let (_tx, rx) = channel(vec![refusal.clone()]);
        let verdicts = drive_family(ControlVerb::Stop, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE);
        assert_eq!(
            verdicts,
            Verdicts::Whole(Report::fail("afkd stop: the daemon is shutting down")),
        );
        // Parity with the single-service path: `classify`'s own `Meta::Error` arm resolves
        // to the identical report over the identical frame.
        let Verdicts::Whole(whole) = verdicts else {
            unreachable!("a whole-command verdict")
        };
        assert_eq!(
            Verdict::Done(whole),
            classify(ControlVerb::Stop, &pre("armed"), &family[1], &refusal),
        );

        let mut m = members(
            ControlVerb::Stop,
            &[(&family[0], "armed"), (&family[1], "armed")],
        );
        let (tx, rx) = channel(Vec::new());
        drop(tx);
        assert_eq!(
            drive_family(ControlVerb::Stop, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE),
            Verdicts::Whole(Report::fail("afkd stop: the daemon closed the connection")),
        );
    }

    #[test]
    fn the_waits_read_their_test_only_overrides() {
        // Driven against the **real** key names, so the two knobs `e2e_control.rs` sets are
        // proven to be the ones `run_control` reads. Unset ⇒ the shipped default; a value ⇒
        // that many milliseconds; garbage ⇒ the default again (a typo must never silently
        // disarm a deadline). The two keys are distinct, so one cannot shadow the other.
        assert_ne!(ACCEPT_WAIT_ENV, SETTLE_WAIT_ENV);
        for (key, default) in [
            (ACCEPT_WAIT_ENV, ACCEPT_WAIT),
            (SETTLE_WAIT_ENV, SETTLE_WAIT),
        ] {
            assert_eq!(wait_from_env(key, default), default, "{key} unset");
            // SAFETY: nothing else in this binary reads or writes these two keys — only
            // `run_control`, which no unit test drives.
            unsafe { std::env::set_var(key, "250") };
            assert_eq!(wait_from_env(key, default), Duration::from_millis(250));
            unsafe { std::env::set_var(key, "soon") };
            assert_eq!(wait_from_env(key, default), default, "{key} misspelled");
            unsafe { std::env::remove_var(key) };
        }
    }
}
