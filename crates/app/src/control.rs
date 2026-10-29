//! The one-shot control client: `afkd stop <service>` and its siblings, one command frame per
//! addressed copy and a read to a verdict each. The daemon never acks success, so each verb
//! settles on its own event edge: `ServiceArmed` for a `start`, emitted only once `init`
//! succeeds, which keeps `afkd start` honest about a failing `init`. A `NoOp` is ambiguous,
//! since an unknown name gets one too, so the name is checked against the attach snapshot
//! first and a `NoOp` is read against that snapshot's state ([`pre_report`]), never against
//! whichever frame won a race. Some verbs emit nothing until a drain settles; the
//! [`admission`] matrix says which must answer promptly. A base name addresses the service
//! and every live copy, resolved off the snapshot.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use afkd_engine::control::LifecycleOutcome;
use afkd_engine::sync::{StopToken, STOP_POLL};
use afkd_lang::{instance_family, LifecycleAction};

use crate::client;
use crate::companion::millis_or;
use crate::proto::{self, Event, Frame, Meta};
use crate::top::{write_frame, Attached, Target};
use crate::{socket_path, DefaultConfigPathError, Outcome};

/// One of the five operator verbs the CLI exposes; `abandon` is spelled
/// `afkd stop --abandon`. Here rather than in the CLI, since both crates name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlVerb {
    /// Re-arms a stopped service (`afkd start <service>`).
    Start,
    /// Parks a running service, draining its in-flight run (`afkd stop <service>`).
    Stop,
    /// Drains and re-arms in one command (`afkd restart <service>`).
    Restart,
    /// Runs an armed service once, now (`afkd run <service>`).
    Run,
    /// Abandons a service wedged in a stop (`afkd stop --abandon <service>`).
    Abandon,
}

impl ControlVerb {
    /// The verb as one word, as diagnostics and the daemon transcript name it.
    pub fn word(self) -> &'static str {
        match self {
            ControlVerb::Start => "start",
            ControlVerb::Stop => "stop",
            ControlVerb::Restart => "restart",
            ControlVerb::Run => "run",
            ControlVerb::Abandon => "abandon",
        }
    }

    /// What the operator types after `afkd` for this verb, which every quoting line prints.
    pub fn invocation(self) -> &'static str {
        match self {
            ControlVerb::Abandon => "stop --abandon",
            verb => verb.word(),
        }
    }

    /// What the service is once the verb settles: `<service>: <past>`.
    fn past(self) -> &'static str {
        match self {
            ControlVerb::Start => "armed",
            ControlVerb::Stop => "stopped",
            ControlVerb::Restart => "restarted",
            ControlVerb::Run => "run started",
            ControlVerb::Abandon => "abandoned",
        }
    }

    /// The verb a script's lifecycle call sends: `daemon.run` is `run`.
    pub(crate) fn of(action: LifecycleAction) -> Self {
        match action {
            LifecycleAction::Start => ControlVerb::Start,
            LifecycleAction::Stop => ControlVerb::Stop,
            LifecycleAction::Restart => ControlVerb::Restart,
            LifecycleAction::Trigger => ControlVerb::Run,
        }
    }

    /// The wire command this verb sends for `service`.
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

/// How long the first frame about the service may take, for the pairs [`admission`] proves
/// must produce one: nothing within it means the daemon is not answering, a different fault
/// from slow work. `AFKD_CONTROL_ACCEPT_MS` overrides it for the tests only.
const ACCEPT_WAIT: Duration = Duration::from_secs(5);

/// How long the settling edge may take, matching the daemon's own `CONTROL_ACK_WAIT`. Work
/// that outlives it is reported in flight and exits 0: the daemon took the command.
const SETTLE_WAIT: Duration = Duration::from_secs(30);

/// The test-only overrides of the two waits.
const ACCEPT_WAIT_ENV: &str = "AFKD_CONTROL_ACCEPT_MS";
const SETTLE_WAIT_ENV: &str = "AFKD_CONTROL_SETTLE_MS";

/// The service's state in the attach snapshot, taken before the command is sent, plus the
/// poison bit. Both [`pre_report`] and [`admission`] read it, so a verdict never depends on
/// which of two racing frames arrived first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pre {
    state: String,
    poisoned: bool,
}

impl Pre {
    /// Whether the service was live: the states a `stop` acts on and a `start` declines.
    fn is_live(&self) -> bool {
        matches!(
            self.state.as_str(),
            "starting" | "armed" | "busy" | "queued" | "checking"
        )
    }
}

/// Whether the daemon must answer this pair promptly, or is joining a drain that says
/// nothing until it settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// A frame naming the service is due within [`ACCEPT_WAIT`].
    Prompt,
    /// Taken into a silent drain: the accept deadline is skipped, the command accepted.
    Drains,
}

/// What one inbound frame means for the command in flight.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    /// Nothing to do with this command — keep reading.
    Ignore,
    /// Admitted but not finished; if the settle wait expires, report in flight.
    Admitted,
    /// The command resolved: print this and exit.
    Done(Report),
}

/// The one line a control verb prints, and whether it is a success (stdout, exit 0) or a
/// failure (stderr, exit 1). Shared with [`crate::reloadclient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub(crate) line: String,
    pub(crate) ok: bool,
}

impl Report {
    /// A success.
    pub(crate) fn ok(line: impl Into<String>) -> Self {
        Report {
            line: line.into(),
            ok: true,
        }
    }

    /// A failure.
    pub(crate) fn fail(line: impl Into<String>) -> Self {
        Report {
            line: line.into(),
            ok: false,
        }
    }
}

/// Which deadline expired, and the settle one's length for the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deadline {
    Accept,
    Settle(Duration),
}

/// The verdict the snapshot state alone settles, or `None`. Consulted before any resolving
/// frame, since a declined stop both pauses and resolves `NoOp` on different seams. A stop of
/// a stopped service is a success; starting a force-abandoned one is refused until its leaked
/// thread joins.
fn pre_report(verb: ControlVerb, pre: &Pre, service: &str) -> Option<Report> {
    // The poison bit is only meaningful on a `crashed` entry.
    let abandoned = pre.state == "crashed" && pre.poisoned;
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

/// The line for a `NoOp` the snapshot does not explain: the daemon declined from that state.
fn declined(verb: ControlVerb, pre: &Pre, service: &str) -> Report {
    Report::fail(format!(
        "{service}: the daemon did not {} it (state: {})",
        verb.word(),
        pre.state
    ))
}

/// Whether the daemon owes a prompt frame for this pair, derived from the supervisor's
/// dispatch arms: a `stop` or `restart` onto a `stopping` service joins its waiters silently,
/// and a `run` at a service not parked at its gate wakes nothing until the run in flight ends.
/// Everything else answers at once. The engine's `the_admission_edges_a_control_client_reads`
/// pins the cells.
fn admission(verb: ControlVerb, pre: &Pre) -> Admission {
    match verb {
        // These join an in-flight drain silently; a gated no-op still resolves through `NoOp`.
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
        | Event::RunQueueWaiting { service, .. }
        | Event::RunQueueEntered { service }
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

/// Whether `frame` says anything about `service`, the weak signal the accept deadline waits
/// for. Backfill frames are excluded: a TCP attach's history burst would otherwise satisfy it.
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

/// Classifies one inbound frame against the command in flight; everything else is ignored.
fn classify(verb: ControlVerb, pre: &Pre, service: &str, frame: &Frame) -> Verdict {
    match frame {
        // A draining daemon: this service's quit stage has begun.
        Frame::Meta(Meta::Error { message }) => Verdict::Done(draining_refusal(verb, message)),
        Frame::Meta(Meta::ControlRefused {
            service: named,
            message,
        }) if named == service => Verdict::Done(draining_refusal(verb, message)),
        // The meaning of a `NoOp` is read off the snapshot, never off the frame.
        Frame::Meta(Meta::ControlNoOp { service: named }) if named == service => Verdict::Done(
            pre_report(verb, pre, service).unwrap_or_else(|| declined(verb, pre, service)),
        ),
        Frame::Event(event) if event_service(event) == Some(service) => {
            classify_event(verb, pre, service, event)
        }
        _ => Verdict::Ignore,
    }
}

/// The per-verb settle edge. For `start` and `restart`, `paused(false)` is admission, never
/// the outcome: `rearm` reports it before spawning, and `ServiceArmed` or the crash says how
/// it went. A poisoned crash is a concurrent abandon, not this command's outcome.
fn classify_event(verb: ControlVerb, pre: &Pre, service: &str, event: &Event) -> Verdict {
    // Read against the snapshot first, so the settle and a `NoOp` cannot disagree.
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
        // A live restart announces its drain as a stop does; this admits it, and the settle
        // waits for the re-arm's `ServiceArmed`.
        (ControlVerb::Stop | ControlVerb::Restart, Event::ServiceStopping { .. }) => {
            Verdict::Admitted
        }
        (ControlVerb::Stop, Event::ServicePaused { paused: true, .. }) => {
            settled(Report::ok(format!("{service}: {}", verb.past())))
        }
        // The same evidence the beat woke; which arrives depends on the trigger kind.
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

/// The in-flight line for work outliving [`SETTLE_WAIT`], exit 0. `None` for `abandon`,
/// whose only frame is terminal.
fn in_flight_line(verb: ControlVerb, service: &str) -> Option<String> {
    Some(match verb {
        ControlVerb::Start => format!("{service}: starting - on_start has not finished"),
        ControlVerb::Restart => format!("{service}: restarting - not armed yet"),
        ControlVerb::Stop => format!("{service}: draining a run in flight"),
        ControlVerb::Run => format!("{service}: run delivered - it has not started yet"),
        ControlVerb::Abandon => return None,
    })
}

/// The report for an expired deadline: no answer at all, work still in flight, or a command
/// taken with nothing resolvable said.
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

/// One addressed family member: its snapshot state, whether its command was admitted, and
/// its report once settled, with the deadline that settled it when one ran out.
#[derive(Debug)]
struct Member {
    name: String,
    pre: Pre,
    accepted: bool,
    report: Option<Report>,
    expired: Option<Deadline>,
}

impl Member {
    /// One member, accepted at once when [`admission`] says `Drains`.
    fn new(verb: ControlVerb, name: String, pre: Pre) -> Self {
        let accepted = admission(verb, &pre) == Admission::Drains;
        Member {
            name,
            pre,
            accepted,
            report: None,
            expired: None,
        }
    }
}

/// What one invocation resolved to: a report per member, or one about the whole invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdicts {
    /// One report per member, in family order.
    Members(Vec<Report>),
    /// A draining daemon refused the whole command.
    Refused(Report),
    /// Nothing more can be read for the whole command: a closed connection, or a stop.
    Whole(Report),
}

/// The daemon's refusal text for a verb a drain will not take.
fn draining_refusal(verb: ControlVerb, message: &str) -> Report {
    Report::fail(format!("afkd {}: {message}", verb.invocation()))
}

/// Reads frames to a verdict for every member. `heard` is shared: one frame naming any
/// unsettled member proves the daemon is answering. The budgets stay per member, since one
/// may hold a settle budget while its sibling still holds an accept one. A `stop` that
/// flips ends the read within a poll.
fn drive_family(
    verb: ControlVerb,
    members: &mut [Member],
    frames: &mpsc::Receiver<Frame>,
    accept: Duration,
    settle: Duration,
    stop: Option<&StopToken>,
) -> Verdicts {
    let started = Instant::now();
    let mut heard = false;
    loop {
        // Settle every member whose budget is spent, and wait the shortest of the rest.
        let elapsed = started.elapsed();
        let mut shortest: Option<Duration> = None;
        for member in members.iter_mut().filter(|m| m.report.is_none()) {
            // The accept deadline holds only until the daemon has said something.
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
                    member.expired = Some(deadline);
                }
            }
        }
        // No budget left means every member is settled.
        let Some(remaining) = shortest else {
            return Verdicts::Members(members.iter().filter_map(|m| m.report.clone()).collect());
        };
        let remaining = match stop {
            Some(stop) if stop.is_stopped() => {
                return Verdicts::Whole(Report::fail(format!(
                    "afkd {}: stopped",
                    verb.invocation()
                )))
            }
            Some(_) => remaining.min(STOP_POLL),
            None => remaining,
        };
        match frames.recv_timeout(remaining) {
            // A drain refuses the whole invocation, once.
            Ok(Frame::Meta(Meta::Error { message })) => {
                return Verdicts::Refused(draining_refusal(verb, &message))
            }
            // A family shares one quit stage, so one copy's refusal answers for all.
            Ok(Frame::Meta(Meta::ControlRefused { service, message }))
                if members
                    .iter()
                    .any(|m| m.report.is_none() && m.name == service) =>
            {
                return Verdicts::Refused(draining_refusal(verb, &message))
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
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The daemon closed the connection, so no verdict is coming for anyone.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Verdicts::Whole(Report::fail(format!(
                    "afkd {}: the daemon closed the connection",
                    verb.invocation()
                )))
            }
        }
    }
}

/// [`drive_family`] over one member, for the outcome table's tests.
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
    match drive_family(verb, &mut members, frames, accept, settle, None) {
        Verdicts::Members(reports) => reports
            .into_iter()
            .next()
            .expect("one member in, one report out"),
        Verdicts::Refused(report) | Verdicts::Whole(report) => report,
    }
}

/// Sends one operator verb to a daemon and reports what it did, one line per addressed copy.
/// Needs a live daemon, so `e2e_control.rs` covers this body.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when no `target` is given and the state directory that holds
/// the local socket cannot be named. A copy the daemon refuses is a failed outcome, not an `Err`.
pub fn run_control(
    verb: ControlVerb,
    service: &str,
    target: Option<String>,
) -> Result<Outcome, DefaultConfigPathError> {
    let mut target = match client::remote(target) {
        Some(target) => target,
        None => Target::Uds(socket_path()?),
    };
    // In family order; the invocation fails if any copy failed.
    let mut outcome = Outcome::Success;
    for report in family_reports(verb, service, &mut target) {
        if report.ok {
            println!("{}", report.line);
        } else {
            eprintln!("{}", report.line);
            outcome = Outcome::Failure;
        }
    }
    Ok(outcome)
}

/// Sends one operator verb to the daemon at `target` and reads what it did: one report per
/// addressed copy, in family order, or the one refusal, prefixed `afkd <invocation>: `,
/// when nothing was sent.
pub(crate) fn family_reports(verb: ControlVerb, service: &str, target: &mut Target) -> Vec<Report> {
    let Sent {
        mut members,
        frames,
        ..
    } = match send_family(verb, service, target) {
        Ok(sent) => sent,
        Err(message) => {
            return vec![Report::fail(format!(
                "afkd {}: {message}",
                verb.invocation()
            ))]
        }
    };
    let verdicts = drive_family(
        verb,
        &mut members,
        &frames,
        millis_or(std::env::var(ACCEPT_WAIT_ENV).ok(), ACCEPT_WAIT),
        millis_or(std::env::var(SETTLE_WAIT_ENV).ok(), SETTLE_WAIT),
        None,
    );
    match verdicts {
        Verdicts::Members(reports) => reports,
        Verdicts::Refused(report) | Verdicts::Whole(report) => vec![report],
    }
}

/// Sends `verb` to the daemon at `target` for a script's `daemon.<verb>("name")` (lang-v2
/// §3.7), waiting at most `wait` for it to settle, and reads it as the same call in a daemon
/// config returns: `Ok(None)` sent without a wait, `Ok(Some(outcome))` how the wait ended.
/// Whatever the daemon did with a command it took is `Completed`, as an in-process ack
/// that only says it was dispatched; a `run` the daemon took into a drain is delivered, so
/// settled at once. `Err` is a failure only a script meets: no daemon, no such service,
/// no answer, or a lost connection, in the CLI's words without its prefix.
pub(crate) fn request_control(
    verb: ControlVerb,
    service: &str,
    target: &mut Target,
    wait: Option<Duration>,
    stop: &StopToken,
) -> Result<Option<LifecycleOutcome>, String> {
    let Sent {
        mut members,
        frames,
        quitting,
    } = send_family(verb, service, target)?;
    let Some(wait) = wait else {
        return Ok(None);
    };
    let accept = millis_or(std::env::var(ACCEPT_WAIT_ENV).ok(), ACCEPT_WAIT).min(wait);
    script_wait(verb, &mut members, &frames, quitting, accept, wait, stop).map(Some)
}

/// Reads a script's sent family to its outcome within `accept` and `settle`, `quitting`
/// whether the daemon was at attach. A stop ends the wait as it ends an in-process one.
fn script_wait(
    verb: ControlVerb,
    members: &mut [Member],
    frames: &mpsc::Receiver<Frame>,
    quitting: bool,
    accept: Duration,
    settle: Duration,
    stop: &StopToken,
) -> Result<LifecycleOutcome, String> {
    // A quitting daemon refuses a `run` later, on a frame this must stay to read.
    if verb == ControlVerb::Run && !quitting {
        for member in members.iter_mut().filter(|m| m.accepted) {
            member.report = in_flight_line(verb, &member.name).map(Report::ok);
        }
    }
    let verdicts = drive_family(verb, members, frames, accept, settle, Some(stop));
    if stop.is_stopped() {
        return Ok(LifecycleOutcome::Interrupted);
    }
    script_outcome(verb, verdicts, members)
}

/// The outcome a script's call reads off a driven family, or the failure only a script
/// meets: a drain refuses, an unanswered copy or a lost connection fails, a spent settle
/// budget times out, and every report the daemon settled, ok or not, completed.
fn script_outcome(
    verb: ControlVerb,
    verdicts: Verdicts,
    members: &[Member],
) -> Result<LifecycleOutcome, String> {
    let unprefixed = |report: &Report| {
        let prefix = format!("afkd {}: ", verb.invocation());
        report
            .line
            .strip_prefix(&prefix)
            .unwrap_or(&report.line)
            .to_string()
    };
    match verdicts {
        Verdicts::Refused(_) => return Ok(LifecycleOutcome::Refused),
        Verdicts::Whole(report) => return Err(unprefixed(&report)),
        Verdicts::Members(_) => {}
    }
    let unanswered = members
        .iter()
        .find(|m| m.expired == Some(Deadline::Accept))
        .and_then(|m| m.report.as_ref());
    if let Some(report) = unanswered {
        return Err(report.line.clone());
    }
    if members
        .iter()
        .any(|m| matches!(m.expired, Some(Deadline::Settle(_))))
    {
        return Ok(LifecycleOutcome::TimedOut);
    }
    Ok(LifecycleOutcome::Completed)
}

/// A verb written to every addressed copy: the copies, the frames that follow, and whether
/// the daemon was already quitting at attach.
struct Sent {
    members: Vec<Member>,
    frames: mpsc::Receiver<Frame>,
    quitting: bool,
}

/// Dials `target` and writes one `verb` frame per addressed copy of `service`, the half
/// `afkd <verb>` and a script's call share. The name is checked against the attach snapshot
/// first: an unknown service gets a plain `NoOp`, which would otherwise read as "already
/// stopped". A base name fans out client-side, one ordinary frame per live copy. `Err` is
/// why the command never reached the daemon.
fn send_family(verb: ControlVerb, service: &str, target: &mut Target) -> Result<Sent, String> {
    let Attached {
        reader,
        mut write_half,
        services,
        quitting_ms,
        ..
    } = client::dial(target)?;
    // A family is anchored on its copy 0, so an empty one means neither the operand nor its
    // copy 0 is live. Under `instances` the operand itself may be absent.
    let family = instance_family(service, services.iter().map(|s| s.name.as_str()));
    if family.is_empty() {
        return Err(format!("no service named {service} at {}", target.label()));
    }
    let members: Vec<Member> = family
        .iter()
        .filter_map(|name| {
            let entry = services.iter().find(|s| &s.name == name)?;
            let pre = Pre {
                state: entry.state.clone(),
                poisoned: entry.poisoned,
            };
            Some(Member::new(verb, name.clone(), pre))
        })
        .collect();

    // One frame per copy, all written before the reader starts. A write failing part-way
    // refuses the whole invocation: the socket is gone for the copies already sent too.
    for member in &members {
        write_frame(&mut write_half, &Frame::Command(verb.command(&member.name)))
            .map_err(|err| format!("cannot send the command: {err}"))?;
    }
    Ok(Sent {
        members,
        frames: client::listen(reader, "afkd-control-read"),
        quitting: quitting_ms.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Log, LogStream, Trace, TraceEvent};

    /// The service the whole table is driven against: a **qualified** name (the shape the
    /// daemon actually knows, `<namespace>::<service>`), which is also the shape a naive
    /// `split(':')` would mangle.
    const SVC: &str = "lunchbox.develop";

    /// A second, adversarial name: non-ASCII, wide CJK, and long. Every line this module
    /// prints interpolates the name, so the formatting is exercised on something that is not
    /// a 3-letter ASCII placeholder.
    const WIDE: &str = "München.строка_日本語-a-very-long-service-name";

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
        // frames are driven and produce the identical report. A `NoOp` the snapshot does not
        // explain names the verb and the state it declined from — `restart`/`run`/`abandon`
        // have an empty "already" set, so this is their whole `NoOp` story.
        let already_stopped = Report::ok(format!("{SVC}: already stopped"));
        let mut rows = vec![
            (
                ControlVerb::Stop,
                pre("stopped"),
                SVC,
                paused(SVC, true),
                already_stopped.clone(),
            ),
            (
                ControlVerb::Stop,
                pre("stopped"),
                SVC,
                no_op(SVC),
                already_stopped.clone(),
            ),
            // A clean (re-armable) crash is stopped too — nothing is running to stop.
            (
                ControlVerb::Stop,
                pre("crashed"),
                SVC,
                no_op(SVC),
                already_stopped,
            ),
            // A **poisoned** one says so, still exit 0: the thread is leaked, but nothing is
            // left running that a stop could park.
            (
                ControlVerb::Stop,
                poisoned("crashed"),
                SVC,
                no_op(SVC),
                Report::ok(format!("{SVC}: already stopped (force-abandoned)")),
            ),
            (
                ControlVerb::Restart,
                pre("stopping"),
                SVC,
                no_op(SVC),
                Report::fail(format!(
                    "{SVC}: the daemon did not restart it (state: stopping)"
                )),
            ),
            (
                ControlVerb::Run,
                pre("stopped"),
                SVC,
                no_op(SVC),
                Report::fail(format!("{SVC}: the daemon did not run it (state: stopped)")),
            ),
            // `abandon`'s prose word stays the single verb, whatever the operator typed.
            (
                ControlVerb::Abandon,
                pre("armed"),
                WIDE,
                no_op(WIDE),
                Report::fail(format!(
                    "{WIDE}: the daemon did not abandon it (state: armed)"
                )),
            ),
        ];
        // Every live state answers a `start` with `already running`, exit 0.
        for state in ["starting", "armed", "busy", "queued", "checking"] {
            rows.push((
                ControlVerb::Start,
                pre(state),
                SVC,
                no_op(SVC),
                Report::ok(format!("{SVC}: already running")),
            ));
        }
        // The two poison rows that are **not** idempotent: the daemon genuinely refuses to
        // re-arm a force-abandoned service until its leaked thread joins, so exit 1.
        for verb in [ControlVerb::Start, ControlVerb::Restart] {
            rows.push((
                verb,
                poisoned("crashed"),
                WIDE,
                no_op(WIDE),
                Report::fail(format!(
                    "{WIDE}: force-abandoned - the daemon will not re-arm it until its thread joins"
                )),
            ));
        }
        for (verb, pre, service, frame, want) in rows {
            assert_eq!(
                resolved(verb, &pre, service, &frame),
                Some(want),
                "{} from {} on {frame:?}",
                verb.word(),
                pre.state
            );
        }
    }

    #[test]
    fn each_verb_settles_on_its_own_edge() {
        // The §Approach-4 table. A faulting `init` carries the fault's own text, multi-line
        // and all, and an **empty** reason still reads as a fault. A run settles on any of
        // the three "the beat woke" edges — which one arrives depends on the trigger kind.
        //
        // An admitting frame is never the outcome: `rearm` reports `paused(false)`
        // synchronously, *before* it spawns the thread, so it says the daemon began the
        // arm — not that `init` finished. And a poisoned crash is a concurrent abandon
        // landing, not a start's outcome.
        let done = |report| Verdict::Done(report);
        let mut rows = vec![
            (
                ControlVerb::Start,
                "stopped",
                armed(SVC),
                done(Report::ok(format!("{SVC}: armed"))),
            ),
            (
                ControlVerb::Restart,
                "stopped",
                armed(SVC),
                done(Report::ok(format!("{SVC}: restarted"))),
            ),
            (
                ControlVerb::Start,
                "stopped",
                crashed(SVC, MULTILINE_REASON, false),
                done(Report::fail(format!(
                    "{SVC}: on_start faulted - {MULTILINE_REASON}"
                ))),
            ),
            (
                ControlVerb::Restart,
                "stopped",
                crashed(SVC, "", false),
                done(Report::fail(format!("{SVC}: on_start faulted - "))),
            ),
            (
                ControlVerb::Stop,
                "armed",
                paused(SVC, true),
                done(Report::ok(format!("{SVC}: stopped"))),
            ),
            (
                ControlVerb::Abandon,
                "stopping",
                crashed(SVC, "force-abandoned by the operator", true),
                done(Report::ok(format!("{SVC}: abandoned"))),
            ),
            (
                ControlVerb::Start,
                "stopped",
                paused(SVC, false),
                Verdict::Admitted,
            ),
            (
                ControlVerb::Restart,
                "stopped",
                paused(SVC, false),
                Verdict::Admitted,
            ),
            (ControlVerb::Stop, "armed", stopping(SVC), Verdict::Admitted),
            (
                ControlVerb::Start,
                "stopped",
                crashed(SVC, "force-abandoned by the operator", true),
                Verdict::Ignore,
            ),
        ];
        for frame in [
            Frame::Event(Event::RunStarted {
                service: SVC.into(),
            }),
            Frame::Event(Event::ServiceQueued {
                service: SVC.into(),
                queue: "ops.heavy".into(),
            }),
            Frame::Event(Event::ServiceChecking {
                service: SVC.into(),
            }),
        ] {
            rows.push((
                ControlVerb::Run,
                "armed",
                frame,
                done(Report::ok(format!("{SVC}: run started"))),
            ));
        }
        for (verb, state, frame, want) in rows {
            assert_eq!(
                classify(verb, &pre(state), SVC, &frame),
                want,
                "{} from {state} on {frame:?}",
                verb.word()
            );
        }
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
    fn drive_reports_each_stream_shape() {
        // What the driver reports for each stream a verb can meet on its connection, and
        // which of the two deadlines decided it. A verb the admission matrix holds to the
        // accept deadline, met with nothing about its service, is a daemon not answering —
        // a different fault from slow work. Any *live* frame naming the service satisfies
        // it, after which the command has the whole settle wait.
        #[derive(Debug)]
        enum Waited {
            Any,
            Accept,
            Settle,
        }
        let unanswered = Report::fail(format!("{SVC}: the daemon did not answer"));
        let shutting = Report::fail("afkd run: The daemon is shutting down");
        let refused = |service: &str| {
            Frame::Meta(Meta::ControlRefused {
                service: service.into(),
                message: "The daemon is shutting down".into(),
            })
        };
        let other = "lunchbox.staging";
        // The daemon broadcasts its host load once a second (ADR-0080) to every attached
        // client, a scripted one mid-verdict included: it resolves nothing and names no
        // service, so it cannot pass for an answer. Deliberately no `HostLoad` arm in
        // `classify` — one would take a load frame for an answer.
        let load = Frame::Meta(Meta::HostLoad {
            cpu_pct: 100,
            mem_used: 10_415_140_044,
            mem_total: 16 * 1024 * 1024 * 1024,
            rx_bps: 1_258_291,
            tx_bps: 90_112,
        });
        /// A row: its label, the verb, the state at attach, the stream, whether the
        /// connection then closes, what the driver reports, and which deadline decided it.
        type Row<'a> = (
            &'a str,
            ControlVerb,
            &'a str,
            Vec<Frame>,
            bool,
            Report,
            Waited,
        );
        let mut rows: Vec<Row<'_>> = vec![
            // The daemon's live chatter for this service and its neighbours, then the edge:
            // only the edge resolves, not the neighbour's or the trailing armed.
            (
                "noise, then the settle edge",
                ControlVerb::Stop,
                "busy",
                vec![
                    Frame::Log(Log {
                        service: SVC.into(),
                        stream: LogStream::Stderr,
                        line: "[lunchbox.develop] docker: pulling…".into(),
                        node: Some(7),
                    }),
                    armed(other),
                    stopping(SVC),
                    Frame::Event(Event::ServiceNextRun {
                        service: other.into(),
                        next_ms: Some(1_800_000),
                    }),
                    paused(SVC, true),
                    armed(SVC),
                ],
                false,
                Report::ok(format!("{SVC}: stopped")),
                Waited::Any,
            ),
            (
                "silence",
                ControlVerb::Stop,
                "armed",
                vec![],
                false,
                unanswered.clone(),
                Waited::Accept,
            ),
            // Another service's frames resolve nothing and are no answer — the *same* settle
            // edge for a neighbour and a `ControlNoOp` naming it included.
            (
                "another service's frames",
                ControlVerb::Stop,
                "armed",
                vec![
                    armed(other),
                    paused(other, true),
                    no_op(other),
                    crashed(other, MULTILINE_REASON, false),
                    refused("afkd.develop.1"),
                ],
                false,
                unanswered.clone(),
                Waited::Accept,
            ),
            // This service's own chatter answers, but resolves nothing.
            (
                "this service's chatter",
                ControlVerb::Stop,
                "armed",
                vec![
                    Frame::Log(Log {
                        service: SVC.into(),
                        stream: LogStream::Stdout,
                        line: "[lunchbox.develop] building…".into(),
                        node: None,
                    }),
                    Frame::Event(Event::StepEntered {
                        service: SVC.into(),
                        breadcrumb: "run_cmd".into(),
                    }),
                    Frame::Meta(Meta::Quitting),
                ],
                false,
                Report::fail(format!(
                    "{SVC}: no stop outcome within 0s (state at attach: armed)"
                )),
                Waited::Settle,
            ),
            (
                "a trace node",
                ControlVerb::Run,
                "armed",
                vec![Frame::Trace(Trace {
                    service: SVC.into(),
                    event: TraceEvent::Unknown,
                })],
                false,
                Report::fail(format!(
                    "{SVC}: no run outcome within 0s (state at attach: armed)"
                )),
                Waited::Settle,
            ),
            // A TCP attach bursts the service's whole persisted history ahead of the live
            // stream. It names the service, but it is *history*: counting it as an answer
            // would disarm the accept deadline for every remote invocation.
            (
                "a backfill burst",
                ControlVerb::Abandon,
                "stopping",
                vec![
                    Frame::Backfill(Trace {
                        service: SVC.into(),
                        event: TraceEvent::Unknown,
                    });
                    2
                ],
                false,
                unanswered.clone(),
                Waited::Accept,
            ),
            // The B2 case: a second `stop` onto an in-flight drain joins the waiters, and the
            // supervisor reports *nothing* until the join — so the accept deadline is
            // skipped for a command the daemon accepted.
            (
                "a draining stop",
                ControlVerb::Stop,
                "stopping",
                vec![],
                false,
                Report::ok(format!("{SVC}: draining a run in flight")),
                Waited::Settle,
            ),
            // The B1 case: a long-running `init` is admitted (`paused(false)`) and
            // `ServiceArmed` is minutes away. Exit 0, saying plainly `init` has not finished.
            (
                "an admitted start",
                ControlVerb::Start,
                "stopped",
                vec![paused(SVC, false)],
                false,
                Report::ok(format!("{SVC}: starting - on_start has not finished")),
                Waited::Settle,
            ),
            // The reader thread ends on EOF, dropping its sender: the daemon went away
            // mid-command — not a silent daemon, and not an outcome.
            (
                "a closed connection",
                ControlVerb::Stop,
                "armed",
                vec![],
                true,
                Report::fail("afkd stop: the daemon closed the connection"),
                Waited::Accept,
            ),
            // A draining daemon answers every operator verb with `Meta::Error`, and a quit
            // refuses per service with `Meta::ControlRefused` (ADR-0026, 2026-10-07). The
            // text is the daemon's, prefixed `afkd <verb>: ` because it is about the
            // invocation, not the service's state.
            (
                "the daemon's refusal",
                ControlVerb::Run,
                "armed",
                vec![Frame::Meta(Meta::Error {
                    message: "The daemon is shutting down".into(),
                })],
                false,
                shutting.clone(),
                Waited::Accept,
            ),
            (
                "a quit's refusal of this service",
                ControlVerb::Run,
                "stopping",
                vec![refused(SVC)],
                false,
                shutting,
                Waited::Accept,
            ),
        ];
        for verb in VERBS {
            rows.push((
                "a host-load frame",
                *verb,
                "armed",
                vec![load.clone()],
                false,
                unanswered.clone(),
                Waited::Accept,
            ));
        }
        for (label, verb, state, frames, close, want, waited) in rows {
            let (tx, rx) = channel(frames);
            if close {
                drop(tx);
            }
            let started = Instant::now();
            assert_eq!(
                drive(verb, &pre(state), SVC, &rx, FAST_ACCEPT, FAST_SETTLE),
                want,
                "{label} ({})",
                verb.word()
            );
            let elapsed = started.elapsed();
            match waited {
                Waited::Any => {}
                Waited::Accept => assert!(elapsed < FAST_SETTLE, "{label}: {elapsed:?}"),
                Waited::Settle => assert!(elapsed >= FAST_SETTLE, "{label}: {elapsed:?}"),
            }
        }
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
        // `abandon` is the one verb that is not a command word: the operator types it as a
        // flag on `stop`, so every line quoting the command back prints that spelling.
        let invocations: Vec<_> = VERBS.iter().map(|v| v.invocation()).collect();
        assert_eq!(
            invocations,
            ["start", "stop", "restart", "run", "stop --abandon"]
        );
        assert_eq!(
            draining_refusal(ControlVerb::Abandon, "The daemon is shutting down"),
            Report::fail("afkd stop --abandon: The daemon is shutting down")
        );
    }

    // ---- ADR-0047 #8: a base name addresses the family, client-side ----------------

    /// The adversarial family the fan-out is driven over: [`WIDE`]'s base plus two copies,
    /// so every line the loop prints interpolates a non-ASCII, wide, long, packaged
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
    fn a_family_reports_each_copy_in_family_order_on_its_own_state() {
        // The copies settle out of order — the daemon answers whichever drains first — and
        // the report is still in family order, because that is the order the operator wrote
        // and the only stable one. Each row is read against that copy's own snapshot state,
        // so one copy's failure settles none of its siblings.
        let family = wide_family();
        let f = |i: usize| family[i].as_str();
        for (verb, states, frames, want) in [
            (
                ControlVerb::Stop,
                ["armed", "busy", "armed"],
                vec![
                    paused(f(2), true),
                    // A neighbour's chatter and a log line share this connection; neither
                    // resolves anything here.
                    armed("lunchbox.staging"),
                    Frame::Log(Log {
                        service: f(1).into(),
                        stream: LogStream::Stderr,
                        line: "[copy] draining…".into(),
                        node: Some(3),
                    }),
                    paused(f(0), true),
                    paused(f(1), true),
                ],
                (0..3)
                    .map(|i| Report::ok(format!("{}: stopped", f(i))))
                    .collect::<Vec<_>>(),
            ),
            // A realistic mixed restart: one copy re-armed, one still draining (admitted, so
            // its in-flight line is a **success**), and one never answered at all.
            (
                ControlVerb::Restart,
                ["armed"; 3],
                vec![stopping(f(0)), stopping(f(1)), armed(f(0))],
                vec![
                    Report::ok(format!("{}: restarted", f(0))),
                    Report::ok(format!("{}: restarting - not armed yet", f(1))),
                    // A frame naming a *sibling* is still the daemon answering this
                    // connection, so this copy is past the accept deadline and held to the
                    // settle one.
                    Report::fail(format!(
                        "{}: no restart outcome within 0s (state at attach: armed)",
                        f(2)
                    )),
                ],
            ),
        ] {
            let family: Vec<(&str, &str)> = (0..3).map(|i| (f(i), states[i])).collect();
            let mut m = members(verb, &family);
            let (_tx, rx) = channel(frames);
            assert_eq!(
                drive_family(verb, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE, None),
                Verdicts::Members(want),
                "{}",
                verb.word()
            );
        }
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
            drive_family(
                ControlVerb::Stop,
                &mut m,
                &rx,
                FAST_ACCEPT,
                FAST_SETTLE,
                None
            ),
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
    fn a_daemon_level_refusal_is_printed_once_per_invocation() {
        // Three answers are about the **daemon**, not about any one copy: a quit refusing a
        // copy (a quit decides a family by its one stage, so the first refusal answers the
        // whole family), a draining daemon's error, and a closed connection. Each is one
        // line for the invocation, however many copies were addressed — and over the same
        // frame it is the line a single service prints, from the same helper.
        let family = wide_family();
        let quit = Frame::Meta(Meta::ControlRefused {
            service: family[1].clone(),
            message: "The daemon is shutting down".into(),
        });
        let error = Frame::Meta(Meta::Error {
            message: "the daemon is shutting down".into(),
        });
        for (verb, state, frame, want) in [
            (
                ControlVerb::Start,
                "stopped",
                Some(quit),
                Report::fail("afkd start: The daemon is shutting down"),
            ),
            (
                ControlVerb::Stop,
                "armed",
                Some(error),
                Report::fail("afkd stop: the daemon is shutting down"),
            ),
            (
                ControlVerb::Stop,
                "armed",
                None,
                Report::fail("afkd stop: the daemon closed the connection"),
            ),
        ] {
            let mut m = members(
                verb,
                &[
                    (&family[0], state),
                    (&family[1], state),
                    (&family[2], state),
                ],
            );
            let (tx, rx) = channel(frame.iter().cloned().collect());
            if frame.is_none() {
                drop(tx);
            }
            // A drain refuses; a closed connection ends the read. The CLI prints both alike.
            let whole = match frame {
                Some(_) => Verdicts::Refused(want.clone()),
                None => Verdicts::Whole(want.clone()),
            };
            assert_eq!(
                drive_family(verb, &mut m, &rx, FAST_ACCEPT, FAST_SETTLE, None),
                whole,
                "{}",
                verb.word()
            );
            if let Some(frame) = frame {
                assert_eq!(
                    classify(verb, &pre(state), &family[1], &frame),
                    Verdict::Done(want),
                    "{}: the single-service line",
                    verb.word()
                );
            }
        }
    }

    #[test]
    fn a_scripts_wait_reads_as_an_outcome() {
        // A script's `daemon.<verb>("name")` reads the daemon's frames to the outcome the
        // same call has in a daemon config: everything the daemon settled, ok or not, is
        // `Completed` (an in-process ack says only that it was dispatched), a drain refuses,
        // and a spent settle budget times out. Only what a script alone meets, no answer
        // or a lost connection, is a failure of its own. The name is the wide one, and a
        // crash reason the multi-line one, so nothing here leans on a short ASCII name.
        use LifecycleOutcome::{Completed, Refused, TimedOut};
        let refused = Frame::Meta(Meta::ControlRefused {
            service: WIDE.into(),
            message: "The daemon is shutting down".into(),
        });
        let chatter = Frame::Log(Log {
            service: WIDE.into(),
            stream: LogStream::Stdout,
            line: "[svc] building…".into(),
            node: None,
        });
        let long = Duration::from_secs(10);
        /// A row: its label, the verb, the state at attach, the stream, whether the
        /// connection then closes, whether the daemon was quitting at attach, the settle
        /// budget, and the outcome.
        type Row<'a> = (
            &'a str,
            ControlVerb,
            Pre,
            Vec<Frame>,
            bool,
            bool,
            Duration,
            Result<LifecycleOutcome, String>,
        );
        let mut rows: Vec<Row<'_>> = vec![
            (
                "the settle edge",
                ControlVerb::Stop,
                pre("busy"),
                vec![chatter.clone(), stopping(WIDE), paused(WIDE, true)],
                false,
                false,
                long,
                Ok(Completed),
            ),
            (
                "an admitted start that outlives its budget",
                ControlVerb::Start,
                pre("stopped"),
                vec![paused(WIDE, false)],
                false,
                false,
                FAST_SETTLE,
                Ok(TimedOut),
            ),
            (
                "a run heard from but never started",
                ControlVerb::Run,
                pre("armed"),
                vec![chatter.clone()],
                false,
                false,
                FAST_SETTLE,
                Ok(TimedOut),
            ),
            (
                "silence",
                ControlVerb::Stop,
                pre("armed"),
                vec![],
                false,
                false,
                long,
                Err(format!("{WIDE}: the daemon did not answer")),
            ),
            (
                "a run declined from its state",
                ControlVerb::Run,
                pre("stopped"),
                vec![no_op(WIDE)],
                false,
                false,
                long,
                Ok(Completed),
            ),
            (
                "already stopped",
                ControlVerb::Stop,
                pre("stopped"),
                vec![no_op(WIDE)],
                false,
                false,
                long,
                Ok(Completed),
            ),
            (
                "a force-abandoned start",
                ControlVerb::Start,
                poisoned("crashed"),
                vec![no_op(WIDE)],
                false,
                false,
                long,
                Ok(Completed),
            ),
            (
                "a start whose on_start faulted",
                ControlVerb::Restart,
                pre("armed"),
                vec![
                    stopping(WIDE),
                    paused(WIDE, false),
                    crashed(WIDE, MULTILINE_REASON, false),
                ],
                false,
                false,
                long,
                Ok(Completed),
            ),
            (
                "a draining daemon's error",
                ControlVerb::Start,
                pre("stopped"),
                vec![Frame::Meta(Meta::Error {
                    message: "The daemon is shutting down".into(),
                })],
                false,
                true,
                long,
                Ok(Refused),
            ),
            (
                "a quit's refusal of this service",
                ControlVerb::Stop,
                pre("stopping"),
                vec![refused.clone()],
                false,
                true,
                long,
                Ok(Refused),
            ),
            // A quitting daemon refuses a `run` it took into a drain on a later frame, so
            // the run is not delivered until that frame could have come.
            (
                "a busy run on a quitting daemon",
                ControlVerb::Run,
                pre("busy"),
                vec![refused],
                false,
                true,
                long,
                Ok(Refused),
            ),
            (
                "a closed connection",
                ControlVerb::Stop,
                pre("armed"),
                vec![],
                true,
                false,
                long,
                Err("the daemon closed the connection".into()),
            ),
        ];
        // A `run` the daemon took into a drain wakes nothing until the run in flight ends,
        // and the supervisor has already delivered it: settled at once, not timed out.
        for state in ["busy", "queued", "checking", "starting"] {
            rows.push((
                "a run the daemon took silently",
                ControlVerb::Run,
                pre(state),
                vec![],
                false,
                false,
                long,
                Ok(Completed),
            ));
        }
        for (label, verb, pre, frames, close, quitting, settle, want) in rows {
            let (tx, rx) = channel(frames);
            if close {
                drop(tx);
            }
            let mut members = [Member::new(verb, WIDE.to_string(), pre.clone())];
            let started = Instant::now();
            let got = script_wait(
                verb,
                &mut members,
                &rx,
                quitting,
                FAST_ACCEPT,
                settle,
                &StopToken::new(),
            );
            assert_eq!(got, want, "{label} ({}, {})", verb.word(), pre.state);
            let waited = started.elapsed();
            match &got {
                Ok(TimedOut) => assert!(waited >= settle, "{label}: {waited:?}"),
                _ => assert!(waited < long / 4, "{label} took {waited:?}"),
            }
        }
    }

    #[test]
    fn a_stop_ends_a_scripts_wait_within_a_poll() {
        // A script's Ctrl-C must not leave it parked on a 10-minute wait: the stop ends
        // the read within a poll, as an in-process wait's `Interrupted`.
        let (_tx, rx) = channel(vec![paused(WIDE, false)]);
        let mut members = [Member::new(ControlVerb::Start, WIDE.into(), pre("stopped"))];
        let stop = StopToken::new();
        let flipper = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                stop.stop();
            })
        };
        let started = Instant::now();
        let got = script_wait(
            ControlVerb::Start,
            &mut members,
            &rx,
            false,
            FAST_ACCEPT,
            Duration::from_secs(600),
            &stop,
        );
        flipper.join().unwrap();
        assert_eq!(got, Ok(LifecycleOutcome::Interrupted));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_script_names_each_lifecycle_action_by_its_verb() {
        let verbs: Vec<ControlVerb> = [
            LifecycleAction::Start,
            LifecycleAction::Stop,
            LifecycleAction::Restart,
            LifecycleAction::Trigger,
        ]
        .into_iter()
        .map(ControlVerb::of)
        .collect();
        assert_eq!(
            verbs,
            [
                ControlVerb::Start,
                ControlVerb::Stop,
                ControlVerb::Restart,
                ControlVerb::Run
            ]
        );
    }
}
