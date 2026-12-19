//! The one-shot control client: `afk stop <service>` and its siblings, one command frame
//! and a read to a verdict for each addressed copy. The daemon never acks success, so each verb
//! settles on its own event edge: `ServiceArmed` for a `start`, emitted only once `init`
//! succeeds, which keeps `afk start` honest about a failing `init`. A `NoOp` is ambiguous,
//! since a copy already in the asked state gets one too, so the daemon first answers the
//! command with the copies it took and the state each was in (`Meta::ControlTaken`), or with
//! `Meta::UnknownService`, and a `NoOp` is read against that state ([`pre_report`]), never
//! against whichever frame won a race. The client reads no snapshot, so a daemon of any size
//! is served. Some verbs emit nothing until a drain settles; the [`admission`] matrix says
//! which must answer promptly. A base name addresses the service and every live copy, which
//! the daemon resolves. A restart addressed to an orphan is read as the stop the daemon makes
//! of it.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use afkd_engine::sync::StopToken;
use afkd_lang::instance_family;
use afkd_wire::millis_or;
use afkd_wire::paths::{socket_path, DefaultConfigPathError};
use afkd_wire::proto::{ControlCopy, Event, Frame, Meta};
use afkd_wire::transport::write_frame;
use afkd_wire::verb::{reads_live, reads_stopped, ControlVerb};
use afkd_wire::Outcome;

use crate::dial;
use crate::stdout;
use crate::top::{Attached, Connected, Target};

/// How long the first frame about the service may take, for the pairs [`admission`] proves
/// must produce one: nothing within it means the daemon is not answering, a different fault
/// from slow work. `AFKD_CONTROL_ACCEPT_MS` overrides it for the tests only.
const ACCEPT_WAIT: Duration = Duration::from_secs(5);

/// The longest a read waits before it looks at the caller's stop again.
const STOP_POLL: Duration = Duration::from_millis(100);

/// How long the settling edge may take, matching the daemon's own `CONTROL_ACK_WAIT`. Work
/// that outlives it is reported in flight and exits 0: the daemon took the command.
const SETTLE_WAIT: Duration = Duration::from_secs(30);

/// The test-only overrides of the two waits.
const ACCEPT_WAIT_ENV: &str = "AFKD_CONTROL_ACCEPT_MS";
const SETTLE_WAIT_ENV: &str = "AFKD_CONTROL_SETTLE_MS";

/// The service's state when the daemon took the command, which its `ControlTaken` answer
/// names, plus the poison and orphan bits. Both [`pre_report`] and [`admission`] read it, so
/// a verdict never depends on which of two racing frames arrived first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pre {
    state: String,
    poisoned: bool,
    orphan: bool,
}

impl Pre {
    /// Whether the service was live: the states a `stop` acts on and a `start` declines.
    fn is_live(&self) -> bool {
        reads_live(&self.state)
    }
}

impl From<&ControlCopy> for Pre {
    fn from(copy: &ControlCopy) -> Self {
        Self {
            state: copy.state.clone(),
            poisoned: copy.poisoned,
            orphan: copy.orphan,
        }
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
        Self {
            line: line.into(),
            ok: true,
        }
    }

    /// A failure.
    pub(crate) fn fail(line: impl Into<String>) -> Self {
        Self {
            line: line.into(),
            ok: false,
        }
    }
}

/// Which deadline expired, and the settle one's length for the diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Deadline {
    Accept,
    Settle(Duration),
}

/// The verdict the state at the daemon's answer alone settles, or `None`. Consulted before any
/// resolving frame, since a declined stop both pauses and resolves `NoOp` on different seams. A
/// stop of a stopped service is a success; starting a force-abandoned one is refused until its
/// leaked thread joins.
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
        ControlVerb::Stop if reads_stopped(&pre.state) => {
            Some(Report::ok(format!("{service}: already stopped")))
        }
        _ => None,
    }
}

/// The line for a `NoOp` the answered state does not explain: the daemon declined from that
/// state.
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
        // A live restart announces its drain as a stop does; this admits it, and the settle
        // waits for the re-arm's `ServiceArmed`.
        (ControlVerb::Start | ControlVerb::Restart, Event::ServicePaused { paused: false, .. })
        | (ControlVerb::Stop | ControlVerb::Restart, Event::ServiceStopping { .. }) => {
            Verdict::Admitted
        }
        // A run's evidence is the same the beat woke; which arrives depends on the trigger
        // kind.
        (ControlVerb::Start | ControlVerb::Restart, Event::ServiceArmed { .. })
        | (ControlVerb::Stop, Event::ServicePaused { paused: true, .. })
        | (
            ControlVerb::Run,
            Event::RunStarted { .. } | Event::ServiceQueued { .. } | Event::ServiceChecking { .. },
        )
        | (ControlVerb::Abandon, Event::ServiceCrashed { poisoned: true, .. }) => {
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

/// One addressed family member: the verb its frames are read as, its snapshot state, whether
/// its command was admitted, and its report once settled, with the deadline that settled it
/// when one did.
#[derive(Debug)]
pub(crate) struct Member {
    name: String,
    verb: ControlVerb,
    pre: Pre,
    accepted: bool,
    report: Option<Report>,
    pub(crate) expired: Option<Deadline>,
}

impl Member {
    /// One member, accepted at once when [`admission`] says `Drains`. An orphan has no
    /// definition to re-arm onto, so the daemon stops it on a `restart`, and its frames are
    /// read as a `stop`'s.
    fn new(verb: ControlVerb, name: String, pre: Pre) -> Self {
        let verb = match verb {
            ControlVerb::Restart if pre.orphan => ControlVerb::Stop,
            verb => verb,
        };
        let accepted = admission(verb, &pre) == Admission::Drains;
        Self {
            name,
            verb,
            pre,
            accepted,
            report: None,
            expired: None,
        }
    }
}

#[cfg(test)]
impl Member {
    /// A member whose service was in `state` at attach, for a test of a client that drives
    /// one.
    pub(crate) fn in_state(verb: ControlVerb, name: &str, state: &str) -> Self {
        let pre = Pre {
            state: state.to_owned(),
            poisoned: false,
            orphan: false,
        };
        Self::new(verb, name.to_owned(), pre)
    }
}

/// What one invocation resolved to: a report per member, or why the whole command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Verdicts {
    /// One report per member settled, in family order.
    Members(Vec<Report>),
    /// The daemon refused the whole command with this message: a drain.
    Refused(String),
    /// The daemon closed the connection, so no verdict is coming for anyone.
    Closed,
}

impl Verdicts {
    /// The lines `afk <verb>` prints for them: one per member, or one for the invocation.
    fn reports(self, verb: ControlVerb) -> Vec<Report> {
        match self {
            Self::Members(reports) => reports,
            Self::Refused(message) => vec![draining_refusal(verb, &message)],
            Self::Closed => vec![Report::fail(format!(
                "afk {}: the daemon closed the connection",
                verb.invocation()
            ))],
        }
    }
}

/// The daemon's refusal text for a verb a drain will not take.
fn draining_refusal(verb: ControlVerb, message: &str) -> Report {
    Report::fail(format!("afk {}: {message}", verb.invocation()))
}

/// Reads frames to a verdict for every member, each against its own verb. `heard` is shared:
/// one frame naming any unsettled member proves the daemon is answering. The budgets stay per
/// member, since one may hold a settle budget while its sibling still holds an accept one. A
/// flipped `stop` ends the read with the members settled so far.
pub(crate) fn drive_family(
    members: &mut [Member],
    frames: &mpsc::Receiver<Frame>,
    accept: Duration,
    settle: Duration,
    stop: &StopToken,
) -> Verdicts {
    let started = Instant::now();
    let mut heard = false;
    loop {
        if stop.is_stopped() {
            return Verdicts::Members(members.iter().filter_map(|m| m.report.clone()).collect());
        }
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
            if let Some(remaining) = budget.checked_sub(elapsed) {
                shortest = Some(shortest.map_or(remaining, |so_far| so_far.min(remaining)));
            } else {
                member.report = Some(expired(
                    member.verb,
                    &member.pre,
                    &member.name,
                    deadline,
                    member.accepted,
                ));
                member.expired = Some(deadline);
            }
        }
        // No budget left means every member is settled.
        let Some(remaining) = shortest else {
            return Verdicts::Members(members.iter().filter_map(|m| m.report.clone()).collect());
        };
        match frames.recv_timeout(remaining.min(STOP_POLL)) {
            // A drain refuses the whole invocation, once.
            Ok(Frame::Meta(Meta::Error { message })) => return Verdicts::Refused(message),
            // A family shares one quit stage, so one copy's refusal answers for all.
            Ok(Frame::Meta(Meta::ControlRefused { service, message }))
                if members
                    .iter()
                    .any(|m| m.report.is_none() && m.name == service) =>
            {
                return Verdicts::Refused(message)
            }
            Ok(frame) => {
                for member in members.iter_mut().filter(|m| m.report.is_none()) {
                    heard |= frame_names(&frame, &member.name);
                    match classify(member.verb, &member.pre, &member.name, &frame) {
                        Verdict::Ignore => {}
                        Verdict::Admitted => member.accepted = true,
                        Verdict::Done(report) => member.report = Some(report),
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The daemon closed the connection, so no verdict is coming for anyone.
            Err(mpsc::RecvTimeoutError::Disconnected) => return Verdicts::Closed,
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
    let mut members = [Member::new(verb, service.to_owned(), pre.clone())];
    drive_family(&mut members, frames, accept, settle, &StopToken::new())
        .reports(verb)
        .into_iter()
        .next()
        .expect("one member in, one report out")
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
    let mut target = match dial::remote(target) {
        Some(target) => target,
        None => Target::Uds(socket_path()?),
    };
    // In family order; the invocation fails if any copy failed.
    let mut outcome = Outcome::Success;
    for report in family_reports(verb, service, &mut target) {
        if report.ok {
            stdout::line(&report.line);
        } else {
            eprintln!("{}", report.line);
            outcome = Outcome::Failure;
        }
    }
    Ok(outcome)
}

/// Sends one operator verb to the daemon at `target` and reads what it did: one report per
/// addressed copy, in family order, or the one refusal, prefixed `afk <invocation>: `,
/// when nothing was sent.
pub(crate) fn family_reports(verb: ControlVerb, service: &str, target: &mut Target) -> Vec<Report> {
    let sent = dial::dial(target).and_then(|connected| {
        send_family(verb, service, connected, &target.label(), accept_wait())
    });
    let Sent {
        mut members,
        frames,
    } = match sent {
        Ok(sent) => sent,
        Err(message) => {
            return vec![Report::fail(format!(
                "afk {}: {message}",
                verb.invocation()
            ))]
        }
    };
    // The CLI's own run is never stopped from inside: an interrupt ends the process.
    drive_family(
        &mut members,
        &frames,
        accept_wait(),
        settle_wait(),
        &StopToken::new(),
    )
    .reports(verb)
}

/// How long the first frame about an addressed service may take: [`ACCEPT_WAIT`], unless
/// a test overrides it.
pub(crate) fn accept_wait() -> Duration {
    millis_or(std::env::var(ACCEPT_WAIT_ENV).ok(), ACCEPT_WAIT)
}

/// How long a settling edge may take: [`SETTLE_WAIT`], unless a test overrides it.
fn settle_wait() -> Duration {
    millis_or(std::env::var(SETTLE_WAIT_ENV).ok(), SETTLE_WAIT)
}

/// Reads how the reload that just ran armed `service` on the daemon at `target`: one report per
/// copy, in family order, in the lines `afk start` prints. The reload starts each service it
/// adds that `autostart`s, so this sends nothing to one it finds arming or armed and reads its
/// arm off the attach snapshot and the frames after it. A copy it finds stopped is one the
/// reload did not add, as a service a `cloud join` stopped and a leave's reload kept, so that
/// one is started as `afk start` starts it.
pub(crate) fn armed_reports(service: &str, target: &mut Target) -> Vec<Report> {
    // Worded as `family_reports` words a command that never reached the daemon.
    let failed = |message: String| vec![draining_refusal(ControlVerb::Start, &message)];
    let Attached {
        reader,
        write_half,
        services,
        ..
    } = match dial::dial_attached(target) {
        Ok(attached) => attached,
        Err(message) => return failed(message),
    };
    // A family is anchored on its copy 0, as the daemon resolves it for `send_family`.
    let family = instance_family(service, services.iter().map(|s| s.name.as_str()));
    if family.is_empty() {
        return failed(format!("no service named {service} at {}", target.label()));
    }
    let members: Vec<(String, String)> = family
        .iter()
        .filter_map(|name| {
            let entry = services.iter().find(|s| &s.name == name)?;
            Some((name.clone(), entry.state.clone()))
        })
        .collect();
    let frames = dial::listen(reader, "afkd-arm-read");
    let settled = settle_arms(&members, &frames, settle_wait());
    // Held until the frames are read, so the connection stays whole while they are.
    drop(write_half);
    settled
        .into_iter()
        .zip(&members)
        .flat_map(|(armed, (name, _))| match armed {
            Armed::Said(report) => vec![report],
            Armed::Stopped => family_reports(ControlVerb::Start, name, target),
        })
        .collect()
}

/// How one copy the reload was to arm reads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Armed {
    /// Settled, in the line `afk start` prints for it.
    Said(Report),
    /// Stopped at attach: the reload did not add it, so only a `start` arms it.
    Stopped,
}

/// Settles each of `members`, a copy's name and its state at attach, off that state and the
/// `frames` after it, each within `settle`: a live copy is armed, a stopped one is left to the
/// caller to start, and a `starting` one is read to its `ServiceArmed` or its crash, or past
/// `settle` is still starting, exit 0. A drain or a closed connection answers every copy not
/// yet settled.
fn settle_arms(
    members: &[(String, String)],
    frames: &mpsc::Receiver<Frame>,
    settle: Duration,
) -> Vec<Armed> {
    let verb = ControlVerb::Start;
    let armed = |name: &str| Armed::Said(Report::ok(format!("{name}: {}", verb.past())));
    let mut settled: Vec<Option<Armed>> = members
        .iter()
        .map(|(name, state)| match state.as_str() {
            "armed" | "busy" | "queued" | "checking" => Some(armed(name)),
            "stopped" => Some(Armed::Stopped),
            "starting" => None,
            other => Some(Armed::Said(Report::fail(format!(
                "{name}: the daemon did not {} it (state: {other})",
                verb.word()
            )))),
        })
        .collect();
    let deadline = Instant::now() + settle;
    while settled.iter().any(Option::is_none) {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = match frames.recv_timeout(left) {
            Ok(Frame::Event(event)) => event,
            Ok(Frame::Meta(Meta::Error { message })) => {
                let refusal = draining_refusal(verb, &message);
                for pending in settled.iter_mut().filter(|s| s.is_none()) {
                    *pending = Some(Armed::Said(refusal.clone()));
                }
                break;
            }
            Ok(_) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let closed = Report::fail(format!(
                    "afk {}: the daemon closed the connection",
                    verb.invocation()
                ));
                for pending in settled.iter_mut().filter(|s| s.is_none()) {
                    *pending = Some(Armed::Said(closed.clone()));
                }
                break;
            }
        };
        for ((name, _), pending) in members.iter().zip(&mut settled) {
            if pending.is_some() || event_service(&event) != Some(name.as_str()) {
                continue;
            }
            match &event {
                Event::ServiceArmed { .. } => *pending = Some(armed(name)),
                // A poisoned crash is a concurrent abandon, not how the arm went.
                Event::ServiceCrashed {
                    reason,
                    poisoned: false,
                    ..
                } => {
                    *pending = Some(Armed::Said(Report::fail(format!(
                        "{name}: on_start faulted - {reason}"
                    ))));
                }
                _ => {}
            }
        }
    }
    settled
        .into_iter()
        .zip(members)
        .map(|(armed, (name, _))| {
            armed.unwrap_or_else(|| {
                Armed::Said(Report::ok(in_flight_line(verb, name).unwrap_or_default()))
            })
        })
        .collect()
}

/// A verb written to every addressed copy: the copies, and the frames that follow.
pub(crate) struct Sent {
    pub(crate) members: Vec<Member>,
    pub(crate) frames: mpsc::Receiver<Frame>,
}

/// One [`Member`] per copy the daemon took the command to, in the daemon's family order. A
/// copy that was `already` in the asked state settles at once, in its [`pre_report`] line: the
/// daemon still dispatched to it, but nothing it says changes the verdict.
fn members_of(verb: ControlVerb, copies: &[ControlCopy]) -> Vec<Member> {
    copies
        .iter()
        .map(|copy| {
            let mut member = Member::new(verb, copy.name.clone(), Pre::from(copy));
            if copy.already {
                member.report = pre_report(verb, &member.pre, &copy.name);
            }
            member
        })
        .collect()
}

/// What the daemon answered a one-shot command with.
enum Answered {
    /// The copies it took the command to.
    Taken(Vec<ControlCopy>),
    /// It has no such service, and took nothing.
    Unknown,
}

/// Writes one `verb` frame for `service` to the daemon `connected` reaches at `endpoint`, the
/// half of `afk <verb>` that sends, and reads the daemon's answer within `accept`: the copies
/// it took the command to, each with the state it was in. The daemon resolves a base name to
/// its live copies and answers a name it does not have, which a plain `NoOp` would otherwise
/// leave reading as "already stopped". `Err` is why the command never reached a service.
pub(crate) fn send_family(
    verb: ControlVerb,
    service: &str,
    connected: Connected,
    endpoint: &str,
    accept: Duration,
) -> Result<Sent, String> {
    let Connected {
        reader,
        mut write_half,
    } = connected;
    write_frame(&mut write_half, &Frame::Command(verb.command(service)))
        .map_err(|err| format!("cannot send the command: {err}"))?;
    let frames = dial::listen(reader, "afkd-control-read");
    let answered = dial::await_frame(&frames, accept, |frame| match frame {
        Frame::Meta(Meta::ControlTaken {
            service: named,
            copies,
        }) if named == service => Some(Answered::Taken(copies)),
        Frame::Meta(Meta::UnknownService { service: named }) if named == service => {
            Some(Answered::Unknown)
        }
        _ => None,
    });
    match answered {
        Some(Answered::Taken(copies)) => Ok(Sent {
            members: members_of(verb, &copies),
            frames,
        }),
        Some(Answered::Unknown) => Err(format!("no service named {service} at {endpoint}")),
        None => Err(dial::silent(endpoint)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_wire::proto::{self, Log, LogStream, Trace, TraceEvent};
    use afkd_wire::transport::ControlStream;
    use std::os::unix::net::UnixStream;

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
            state: state.to_owned(),
            poisoned: false,
            orphan: false,
        }
    }

    fn poisoned(state: &str) -> Pre {
        Pre {
            state: state.to_owned(),
            poisoned: true,
            orphan: false,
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
            service: service.to_owned(),
        })
    }

    fn paused(service: &str, paused: bool) -> Frame {
        Frame::Event(Event::ServicePaused {
            service: service.to_owned(),
            paused,
        })
    }

    fn crashed(service: &str, reason: &str, poisoned: bool) -> Frame {
        Frame::Event(Event::ServiceCrashed {
            service: service.to_owned(),
            reason: reason.to_owned(),
            poisoned,
        })
    }

    fn stopping(service: &str) -> Frame {
        Frame::Event(Event::ServiceStopping {
            service: service.to_owned(),
        })
    }

    fn no_op(service: &str) -> Frame {
        Frame::Meta(Meta::ControlNoOp {
            service: service.to_owned(),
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
        // Each verb's settling edge. `start`/`restart` settle on `ServiceArmed` — emitted only
        // *after* `init` succeeds and never when it faults — so the CLI never reports a faulted
        // `init` as armed, the case `e2e_top.rs` pins. A faulting `init` carries the fault's
        // own text, multi-line and all, and an **empty** reason still reads as a fault. A run
        // settles on any of the three "the beat woke" edges — which one arrives depends on
        // the trigger kind.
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
        #[derive(Debug)]
        enum Waited {
            Any,
            Accept,
            Settle,
        }
        let unanswered = Report::fail(format!("{SVC}: the daemon did not answer"));
        let shutting = Report::fail("afk run: The daemon is shutting down");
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
                Report::fail("afk stop: the daemon closed the connection"),
                Waited::Accept,
            ),
            // A draining daemon answers every operator verb with `Meta::Error`, and a quit
            // refuses per service with `Meta::ControlRefused` (ADR-0026). The
            // text is the daemon's, prefixed `afk <verb>: ` because it is about the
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
    fn a_restart_of_an_orphan_reads_as_the_stop_it_is() {
        // The daemon stops an orphan it is told to restart: it has no definition to re-arm
        // onto. So the restart's frames are a stop's, `stopping` then `paused(true)` and never
        // `armed`, and read as a restart they would wait out the settle into a false
        // "restarting". The same frames at a service that is no orphan keep the restart's
        // reading.
        let orphan = |state: &str| Pre {
            orphan: true,
            ..pre(state)
        };
        let rows = [
            (
                "a drain that ends",
                orphan("busy"),
                vec![stopping(WIDE), paused(WIDE, true)],
                Report::ok(format!("{WIDE}: stopped")),
            ),
            (
                "a drain that outlives the settle",
                orphan("busy"),
                vec![stopping(WIDE)],
                Report::ok(format!("{WIDE}: draining a run in flight")),
            ),
            (
                "an orphan that already stopped",
                orphan("crashed"),
                vec![no_op(WIDE)],
                Report::ok(format!("{WIDE}: already stopped")),
            ),
            (
                "a drain that ends, at no orphan",
                pre("busy"),
                vec![stopping(WIDE), paused(WIDE, true)],
                Report::ok(format!("{WIDE}: restarting - not armed yet")),
            ),
            (
                "a drain that outlives the settle, at no orphan",
                pre("busy"),
                vec![stopping(WIDE)],
                Report::ok(format!("{WIDE}: restarting - not armed yet")),
            ),
        ];
        for (label, pre, frames, want) in rows {
            let (_tx, rx) = channel(frames);
            assert_eq!(
                drive(
                    ControlVerb::Restart,
                    &pre,
                    WIDE,
                    &rx,
                    FAST_ACCEPT,
                    FAST_SETTLE
                ),
                want,
                "{label}"
            );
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
            Report::fail("afk stop --abandon: The daemon is shutting down")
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

    /// The copies a daemon names in its `ControlTaken`, `(name, state)` in family order,
    /// each flagged `already` as the daemon flags it for `verb`.
    fn taken(verb: ControlVerb, family: &[(&str, &str)]) -> Vec<ControlCopy> {
        family
            .iter()
            .map(|(name, state)| ControlCopy {
                name: (*name).to_owned(),
                state: (*state).to_owned(),
                already: verb.already_in(state),
                ..ControlCopy::default()
            })
            .collect()
    }

    /// The members of a family, built from the daemon's answer as `send_family` builds them.
    fn members(verb: ControlVerb, family: &[(&str, &str)]) -> Vec<Member> {
        members_of(verb, &taken(verb, family))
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
                drive_family(&mut m, &rx, FAST_ACCEPT, FAST_SETTLE, &StopToken::new()),
                Verdicts::Members(want),
                "{}",
                verb.word()
            );
        }
    }

    #[test]
    fn a_copy_the_daemon_names_already_in_the_asked_state_settles_from_the_answer() {
        // The `already` flag is the daemon's reading of the state it took the command at, so
        // the line is final at once: the copy dispatched to it may say anything, or nothing.
        // The poison bit rides the answer too. A family of only such copies ends the read with
        // no frame and no wait; one with a copy still to act on waits for that copy alone.
        let family = wide_family();
        let abandoned = ControlCopy {
            poisoned: true,
            ..taken(ControlVerb::Stop, &[(&family[1], "crashed")])[0].clone()
        };
        let mut copies = taken(ControlVerb::Stop, &[(&family[0], "stopped")]);
        copies.push(abandoned);
        let mut m = members_of(ControlVerb::Stop, &copies);
        let (_tx, rx) = channel(Vec::new());
        let started = Instant::now();
        assert_eq!(
            drive_family(&mut m, &rx, FAST_ACCEPT, FAST_SETTLE, &StopToken::new()),
            Verdicts::Members(vec![
                Report::ok(format!("{}: already stopped", family[0])),
                Report::ok(format!("{}: already stopped (force-abandoned)", family[1])),
            ]),
        );
        assert!(
            started.elapsed() < FAST_ACCEPT,
            "nothing was left to wait for"
        );

        copies.extend(taken(ControlVerb::Stop, &[(&family[2], "busy")]));
        let mut m = members_of(ControlVerb::Stop, &copies);
        // The settled copies' own frames change nothing: the driver reads only the third.
        let (_tx, rx) = channel(vec![no_op(&family[0]), paused(&family[2], true)]);
        assert_eq!(
            drive_family(&mut m, &rx, FAST_ACCEPT, FAST_SETTLE, &StopToken::new()),
            Verdicts::Members(vec![
                Report::ok(format!("{}: already stopped", family[0])),
                Report::ok(format!("{}: already stopped (force-abandoned)", family[1])),
                Report::ok(format!("{}: stopped", family[2])),
            ]),
        );
    }

    /// A connection to a scripted daemon over a socket pair: the daemon's end reads the one
    /// command line the client sends and answers it with `answer`, if any, keeping its end
    /// open until the returned handle joins.
    fn scripted(
        answer: Option<Frame>,
    ) -> (Connected, std::thread::JoinHandle<(Frame, UnixStream)>) {
        let (client, daemon) = UnixStream::pair().unwrap();
        let connected = Connected {
            reader: std::io::BufReader::new(ControlStream::Uds(client.try_clone().unwrap())),
            write_half: ControlStream::Uds(client),
        };
        let handle = std::thread::spawn(move || {
            let mut line = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(&daemon), &mut line).unwrap();
            let received = proto::from_line::<Frame>(line.trim_end()).unwrap();
            if let Some(answer) = answer {
                write_frame(&mut &daemon, &answer).unwrap();
            }
            (received, daemon)
        });
        (connected, handle)
    }

    #[test]
    fn a_command_is_one_frame_for_the_operand_and_its_answer_names_the_members() {
        // One frame goes out whatever the family, and the members are the daemon's copies in
        // its order, each read against the state it names.
        let family = wide_family();
        let answer = Frame::Meta(Meta::ControlTaken {
            service: WIDE.into(),
            copies: taken(
                ControlVerb::Start,
                &[(&family[0], "armed"), (&family[1], "stopped")],
            ),
        });
        let (connected, daemon) = scripted(Some(answer));
        let Sent { members, .. } = send_family(
            ControlVerb::Start,
            WIDE,
            connected,
            "orion:8788",
            Duration::from_secs(2),
        )
        .expect("the daemon took the command");
        let (received, _held) = daemon.join().unwrap();
        assert_eq!(
            received,
            Frame::Command(proto::Command::Start {
                service: WIDE.into()
            })
        );
        let reports: Vec<_> = members.iter().map(|m| m.report.clone()).collect();
        assert_eq!(
            reports,
            [
                Some(Report::ok(format!("{}: already running", family[0]))),
                None
            ],
            "the live copy settles from the answer, the stopped one waits for its edge"
        );
        assert_eq!(
            members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            [family[0].as_str(), family[1].as_str()]
        );
    }

    #[test]
    fn an_unknown_name_and_a_silent_daemon_each_refuse_with_their_own_line() {
        // None of these reaches a service, so each is the one refusal of the invocation: the
        // daemon's `UnknownService` names the operand and the endpoint, and silence within
        // the accept wait is "did not answer". Only the operand's own answer counts: another
        // name's, or a stray error, is no answer to it.
        let wait = Duration::from_millis(150);
        let other = Frame::Meta(Meta::UnknownService {
            service: "lunchbox.other".into(),
        });
        for (label, answer, want) in [
            (
                "an unknown name",
                Some(Frame::Meta(Meta::UnknownService {
                    service: WIDE.into(),
                })),
                format!("no service named {WIDE} at orion:8788"),
            ),
            (
                "a stray error",
                Some(Frame::Meta(Meta::Error {
                    message: "The daemon is shutting down".into(),
                })),
                "the daemon at orion:8788 did not answer".to_owned(),
            ),
            (
                "silence",
                None,
                "the daemon at orion:8788 did not answer".to_owned(),
            ),
            (
                "another name's answer",
                Some(other),
                "the daemon at orion:8788 did not answer".to_owned(),
            ),
        ] {
            let (connected, daemon) = scripted(answer);
            let sent = send_family(ControlVerb::Stop, WIDE, connected, "orion:8788", wait);
            let (_received, _held) = daemon.join().unwrap();
            assert_eq!(sent.err().as_deref(), Some(want.as_str()), "{label}");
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
            drive_family(&mut m, &rx, FAST_ACCEPT, FAST_SETTLE, &StopToken::new()),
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
                Report::fail("afk start: The daemon is shutting down"),
            ),
            (
                ControlVerb::Stop,
                "armed",
                Some(error),
                Report::fail("afk stop: the daemon is shutting down"),
            ),
            (
                ControlVerb::Stop,
                "armed",
                None,
                Report::fail("afk stop: the daemon closed the connection"),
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
            assert_eq!(
                drive_family(&mut m, &rx, FAST_ACCEPT, FAST_SETTLE, &StopToken::new())
                    .reports(verb),
                std::slice::from_ref(&want),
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

    /// The members `settle_arms` reads, each `(name, state at attach)`.
    fn arming(members: &[(&str, &str)]) -> Vec<(String, String)> {
        members
            .iter()
            .map(|(name, state)| ((*name).to_owned(), (*state).to_owned()))
            .collect()
    }

    #[test]
    fn a_reloads_arm_reads_as_afkd_start_reads_it_and_leaves_a_stopped_copy_to_a_start() {
        // `afkd --install` and `afk cloud leave` send no `start` to a service the reload
        // added: it reads the arm the reload made. A copy live at attach is armed; one
        // `starting` is read to its arm, its unpoisoned crash, or past the settle wait to the
        // in-flight line, exit 0 — the lines `afk start` prints; a stopped one is the reload's
        // to leave, so the caller starts it; and a crashed one fails. Each frame names one copy
        // and settles that copy alone, and a poisoned crash, an abandon, settles nothing.
        type Row<'a> = (&'a str, &'a [(&'a str, &'a str)], Vec<Frame>, Vec<Armed>);
        let ok = |line: String| Armed::Said(Report::ok(line));
        let fail = |line: String| Armed::Said(Report::fail(line));
        let rows: [Row<'_>; 5] = [
            (
                "live at attach",
                &[
                    (SVC, "armed"),
                    (WIDE, "busy"),
                    ("q", "queued"),
                    ("c", "checking"),
                ],
                Vec::new(),
                vec![
                    ok(format!("{SVC}: armed")),
                    ok(format!("{WIDE}: armed")),
                    ok("q: armed".to_owned()),
                    ok("c: armed".to_owned()),
                ],
            ),
            (
                "starting, then armed",
                &[(SVC, "starting"), (WIDE, "starting")],
                vec![
                    paused(SVC, false),
                    crashed(WIDE, "abandoned", true),
                    armed(WIDE),
                    armed(SVC),
                ],
                vec![ok(format!("{SVC}: armed")), ok(format!("{WIDE}: armed"))],
            ),
            (
                "starting, then a crash",
                &[(WIDE, "starting")],
                vec![crashed(WIDE, MULTILINE_REASON, false), armed(WIDE)],
                vec![fail(format!(
                    "{WIDE}: on_start faulted - {MULTILINE_REASON}"
                ))],
            ),
            (
                "starting past the settle wait",
                &[(SVC, "starting")],
                vec![armed(WIDE), stopping(SVC)],
                vec![ok(format!("{SVC}: starting - on_start has not finished"))],
            ),
            (
                "stopped, or crashed, at attach",
                &[(SVC, "stopped"), (WIDE, "crashed")],
                vec![armed(SVC)],
                vec![
                    Armed::Stopped,
                    fail(format!(
                        "{WIDE}: the daemon did not start it (state: crashed)"
                    )),
                ],
            ),
        ];
        for (what, members, frames, want) in rows {
            let (_tx, rx) = channel(frames);
            assert_eq!(
                settle_arms(&arming(members), &rx, FAST_SETTLE),
                want,
                "{what}"
            );
        }
    }

    #[test]
    fn a_drain_or_a_closed_connection_answers_every_copy_still_starting() {
        let members = arming(&[(SVC, "armed"), (WIDE, "starting"), ("q", "starting")]);
        let closed = Report::fail("afk start: the daemon closed the connection");
        let drained = Report::fail("afk start: the daemon is shutting down");
        let error = Frame::Meta(Meta::Error {
            message: "the daemon is shutting down".to_owned(),
        });
        for (frames, close, settles) in [
            (vec![armed("q")], true, closed),
            (vec![armed("q"), error], false, drained),
        ] {
            let (tx, rx) = channel(frames);
            if close {
                drop(tx);
            }
            assert_eq!(
                settle_arms(&members, &rx, FAST_SETTLE),
                [
                    Armed::Said(Report::ok(format!("{SVC}: armed"))),
                    Armed::Said(settles),
                    Armed::Said(Report::ok("q: armed")),
                ],
            );
        }
    }
}
