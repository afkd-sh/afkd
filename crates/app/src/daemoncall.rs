//! The daemon calls a run cannot serve in its own process (reference §14.6, §14.7, §18.4): a
//! script's, sent to its daemon over the control socket, and any call made with a `daemon`,
//! sent over TCP as `afkd @host` sends it, each with the frames the CLI's verbs send. A
//! lifecycle call goes through the control client's send and read halves, a lane's capacity
//! is read off the attach snapshot and set as `afkd queue NAME N` sets it, and a reload and a
//! quit are `afkd reload`'s and a SIGTERM's round trips. So the waits and the verdict edges
//! are the CLI's; what is this module's is how a verdict becomes the call's value: `nil`, or
//! the `message` of its `afkd.Daemon_Error`. A call has no terminal, so it never prompts: a
//! daemon that asks for a password the call has none for is its error, naming `top.afkd`.

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use afkd_engine::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::eval::spelled;
use afkd_engine::sync::StopToken;
use afkd_lang::{LifecycleAction, MAX_QUEUE_CAPACITY};

use crate::client;
use crate::configload::{self, ClientRead};
use crate::control::{self, ControlVerb, Deadline, Member, Sent, Verdicts};
use crate::proto::{Command, Frame, LaneState, Meta};
use crate::queueclient::{self, ANSWER_WAIT};
use crate::reloadclient;
use crate::top::{attach, write_frame, AttachError, AttachFault, Attached, Target};
use crate::{default_config_path, socket_path};

/// How long a daemon has to announce the drain a quit asked for: the request is raised at
/// once, so this bounds only its liveness.
const QUIT_ANSWER_WAIT: Duration = Duration::from_secs(5);

/// What a lane call asks of the lane it names.
#[derive(Debug, Clone, Copy)]
enum LaneAsk {
    /// Its capacity as it is now.
    Read,
    /// This capacity.
    Set(i64),
    /// The capacity its config declares.
    Reset,
}

/// What a lane call comes to on the daemon's lane table.
#[derive(Debug, PartialEq, Eq)]
enum LaneStep {
    /// The capacity read, the call's value.
    Read(i64),
    /// The lane, as the daemon spells it, and the capacity to set it to.
    Set(String, u32),
}

/// Serves `request` on the daemon `target` names, waiting for its answer until the call's
/// own wait ends or `stop` flips: `Ok` of the call's value, or `Err` of its error's message,
/// `afkd.<call>: …`, which names the endpoint.
pub(crate) fn serve(
    target: DaemonTarget<'_>,
    request: &DaemonRequest,
    stop: &StopToken,
) -> DaemonReply {
    let endpoint = match target {
        DaemonTarget::Local => socket_path()
            .map(Target::Uds)
            .map_err(|err| err.to_string()),
        DaemonTarget::Remote { addr, password } => {
            // Read when the call runs, so an edit to `top.afkd` reaches the next call.
            let client = default_config_path()
                .ok()
                .map(|entry| configload::client(&entry));
            Ok(Target::Tcp {
                addr: addr.to_owned(),
                password: dial_password(password, client.as_ref()),
            })
        }
    };
    endpoint
        .and_then(|endpoint| match request {
            DaemonRequest::Lifecycle {
                action,
                service,
                wait,
                timeout,
            } => lifecycle(&endpoint, *action, service, *wait, *timeout, stop),
            DaemonRequest::Reload => reload(&endpoint),
            DaemonRequest::Quit => request_quit(&endpoint).map(|()| None),
            DaemonRequest::GetCapacity(queue) => lane(&endpoint, queue, LaneAsk::Read),
            DaemonRequest::SetCapacity { queue, capacity } => {
                lane(&endpoint, queue, LaneAsk::Set(*capacity))
            }
            DaemonRequest::ResetCapacity(queue) => lane(&endpoint, queue, LaneAsk::Reset),
        })
        .map_err(|message| format!("{}: {message}", request.call_name()))
}

/// The password a call to another daemon dials with: the one it wrote, else the `password`
/// of `top.afkd`, read as `client`, as `afkd @host` dials with it. A `top.afkd` that does not
/// load holds none.
fn dial_password(written: Option<&str>, client: Option<&ClientRead>) -> Option<String> {
    written.map(str::to_owned).or_else(|| {
        let top = client?.config.as_ref()?.top.as_ref()?;
        top.settings.opt_scalar("password").map(str::to_owned)
    })
}

/// Attaches to `endpoint`, or says why not.
fn dial(endpoint: &Target) -> Result<Attached, String> {
    attach(endpoint).map_err(|err| {
        let top_file = default_config_path()
            .ok()
            .map(|entry| configload::top_file(&entry));
        attach_failure(err, &endpoint.label(), top_file.as_deref())
    })
}

/// Why a call could not attach to the daemon at `endpoint`, `top_file` the client file a
/// password comes from: a challenge names its `password`, which a call never prompts for.
fn attach_failure(err: AttachError, endpoint: &str, top_file: Option<&Path>) -> String {
    match err.fault {
        // The message names the endpoint and how to bring a daemon up.
        AttachFault::Unreachable => err.message,
        AttachFault::Challenged => {
            let file = top_file.map_or_else(|| "top.afkd".to_owned(), |f| f.display().to_string());
            format!("the daemon at {endpoint} requires a password - set `password` in {file}")
        }
        AttachFault::Rejected(why) => {
            format!("the daemon at {endpoint} refused the connection: {why}")
        }
        AttachFault::Other => format!("cannot attach to the daemon at {endpoint}: {}", err.message),
    }
}

/// Sends `action` to `service` and every live copy of it, as `afkd <verb>` does, and, when
/// the call waits, reads each copy's verdict for at most `timeout`. Whatever settled a copy
/// is `nil`, as in a daemon's run; only a spent wait, a daemon that says nothing, a drain's
/// refusal and a closed connection are errors.
fn lifecycle(
    endpoint: &Target,
    action: LifecycleAction,
    service: &str,
    wait: bool,
    timeout: Duration,
    stop: &StopToken,
) -> DaemonReply {
    let verb = match action {
        LifecycleAction::Start => ControlVerb::Start,
        LifecycleAction::Stop => ControlVerb::Stop,
        LifecycleAction::Restart => ControlVerb::Restart,
        LifecycleAction::Trigger => ControlVerb::Run,
    };
    let label = endpoint.label();
    let Sent {
        mut members,
        frames,
    } = control::send_family(verb, service, dial(endpoint)?, &label)?;
    if !wait {
        return Ok(None);
    }
    // The timeout bounds the whole wait, the daemon's first answer included.
    let accept = control::accept_wait().min(timeout);
    let verdicts = control::drive_family(verb, &mut members, &frames, accept, timeout, stop);
    waited(verdicts, &members, timeout, &label)
}

/// The value of a lifecycle call whose wait on `members` at `endpoint` ended in `verdicts`.
/// A copy's report is the CLI's line; the call reads only how its wait ended.
fn waited(
    verdicts: Verdicts,
    members: &[Member],
    timeout: Duration,
    endpoint: &str,
) -> DaemonReply {
    match verdicts {
        Verdicts::Members(_) => {
            let expired: Vec<Deadline> = members.iter().filter_map(|m| m.expired).collect();
            if expired.contains(&Deadline::Accept) {
                Err(format!("the daemon at {endpoint} did not answer"))
            } else if expired.is_empty() {
                Ok(None)
            } else {
                Err(format!(
                    "timed out after {} waiting on the daemon at {endpoint}",
                    spelled(timeout)
                ))
            }
        }
        Verdicts::Refused(message) => {
            Err(format!("the daemon at {endpoint} refused it: {message}"))
        }
        Verdicts::Closed => Err(format!("the daemon at {endpoint} closed the connection")),
    }
}

/// Reads or sets the lane `written` names, matched by its folded name as `afkd queue`
/// matches one: a read off the attach snapshot, a set or a reset sent as `afkd queue NAME N`
/// sends it.
fn lane(endpoint: &Target, written: &str, ask: LaneAsk) -> DaemonReply {
    let label = endpoint.label();
    let attached = dial(endpoint)?;
    match lane_step(attached.lanes.as_deref(), written, ask, &label)? {
        LaneStep::Read(capacity) => Ok(Some(capacity)),
        LaneStep::Set(queue, capacity) => set_capacity(attached, &queue, capacity, &label),
    }
}

/// What `ask` of the lane `written` comes to on the lane table `lanes` the daemon at
/// `endpoint` sent, or why it cannot be asked.
fn lane_step(
    lanes: Option<&[LaneState]>,
    written: &str,
    ask: LaneAsk,
    endpoint: &str,
) -> Result<LaneStep, String> {
    let Some(lanes) = lanes else {
        return Err(format!(
            "the daemon at {endpoint} did not report its queues"
        ));
    };
    let queue = queueclient::canonical_lane(Some(lanes), written.to_owned());
    let Some(found) = lanes.iter().find(|lane| lane.name == queue) else {
        return Err(format!("no queue named {written} at {endpoint}"));
    };
    let capacity = match ask {
        LaneAsk::Read => return Ok(LaneStep::Read(i64::from(found.capacity))),
        LaneAsk::Set(capacity) => u32::try_from(capacity)
            .ok()
            .filter(|&n| n as usize <= MAX_QUEUE_CAPACITY)
            .ok_or_else(|| {
                format!(
                    "the daemon at {endpoint} takes a capacity of 0 to {MAX_QUEUE_CAPACITY}, \
                     not {capacity}"
                )
            })?,
        LaneAsk::Reset => found.declared,
    };
    Ok(LaneStep::Set(queue, capacity))
}

/// Sets `queue` to `capacity` on the daemon `attached` reaches at `endpoint`, reading its
/// broadcast answer.
fn set_capacity(attached: Attached, queue: &str, capacity: u32, endpoint: &str) -> DaemonReply {
    let Attached {
        reader,
        mut write_half,
        ..
    } = attached;
    let command = Command::QueueCapacity {
        queue: queue.to_owned(),
        capacity,
    };
    write_frame(&mut write_half, &Frame::Command(command))
        .map_err(|err| format!("cannot send the command: {err}"))?;
    let frames = client::listen(reader, "afkd-queue-read");
    capacity_answer(&frames, ANSWER_WAIT, queue, endpoint)
}

/// The value of a set of `queue` once the daemon at `endpoint` answers on `frames` within
/// `wait`: `nil` for its broadcast of the lane, or its refusal, or its silence.
fn capacity_answer(
    frames: &mpsc::Receiver<Frame>,
    wait: Duration,
    queue: &str,
    endpoint: &str,
) -> DaemonReply {
    client::await_frame(frames, wait, |frame| {
        if queueclient::answered_capacity(&frame, queue).is_some() {
            return Some(Ok(None));
        }
        match frame {
            Frame::Meta(Meta::Error { message }) => Some(Err(format!(
                "the daemon at {endpoint} refused it: {message}"
            ))),
            _ => None,
        }
    })
    .unwrap_or_else(|| Err(client::silent(endpoint)))
}

/// Asks the daemon at `endpoint` to reload, as `afkd reload` does. The warnings it sends
/// back are about its own config, and the call leaves them to it.
fn reload(endpoint: &Target) -> DaemonReply {
    let (report, _warnings) = reloadclient::reload_over(dial(endpoint)?, &endpoint.label())?;
    if report.ok {
        Ok(None)
    } else {
        // The verdict line speaks for `afkd reload`; the call names itself.
        Err(report
            .line
            .strip_prefix("afkd reload: ")
            .unwrap_or(&report.line)
            .to_owned())
    }
}

/// Dials `endpoint` and asks it to drain and exit as a SIGTERM does, reading back the drain's
/// `Quitting` broadcast; a daemon already quitting changes nothing, so it is not waited on.
/// `Err` is why no daemon took it.
pub(crate) fn request_quit(endpoint: &Target) -> Result<(), String> {
    let Attached {
        reader,
        mut write_half,
        quitting_ms,
        ..
    } = dial(endpoint)?;
    write_frame(&mut write_half, &Frame::Command(Command::Quit))
        .map_err(|err| format!("cannot send the command: {err}"))?;
    if quitting_ms.is_some() {
        return Ok(());
    }
    let frames = client::listen(reader, "afkd-quit-read");
    client::await_frame(&frames, QUIT_ANSWER_WAIT, |frame| match frame {
        Frame::Meta(Meta::Quitting) => Some(Ok(())),
        Frame::Meta(Meta::Error { message }) => Some(Err(message)),
        _ => None,
    })
    .unwrap_or_else(|| Err(client::silent(&endpoint.label())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Event;

    /// The endpoint every case reports against, a real `host:port`.
    const ENDPOINT: &str = "orion:8788";

    /// A qualified service, as the daemon knows one.
    const SVC: &str = "lunchbox.develop";

    /// The wait the deadline cases pay, short enough to cost milliseconds.
    const FAST: Duration = Duration::from_millis(50);

    /// A channel pre-loaded with `frames`, its sender kept alive, so only a deadline ends a
    /// read; `None` drops it, as a daemon closing the connection does.
    fn channel(
        frames: Vec<Frame>,
        open: bool,
    ) -> (Option<mpsc::Sender<Frame>>, mpsc::Receiver<Frame>) {
        let (tx, rx) = mpsc::channel();
        for frame in frames {
            tx.send(frame).expect("the receiver is alive");
        }
        (open.then_some(tx), rx)
    }

    /// The value of a `stop` of [`SVC`], `armed` at attach, that waited on `frames` with
    /// `timeout` written, read with the fast budgets.
    fn stop_reads(frames: Vec<Frame>, open: bool, timeout: Duration) -> DaemonReply {
        let (_tx, rx) = channel(frames, open);
        let verb = ControlVerb::Stop;
        let mut members = [Member::in_state(verb, SVC, "armed")];
        let verdicts =
            control::drive_family(verb, &mut members, &rx, FAST, FAST, &StopToken::new());
        waited(verdicts, &members, timeout, ENDPOINT)
    }

    fn event(event: Event) -> Frame {
        Frame::Event(event)
    }

    #[test]
    fn a_wait_is_nil_whatever_settled_it_and_an_error_only_when_it_ended_badly() {
        let stopping = event(Event::ServiceStopping {
            service: SVC.to_owned(),
        });
        let parked = event(Event::ServicePaused {
            service: SVC.to_owned(),
            paused: true,
        });
        let two_hours = Duration::from_hours(2);
        for (what, frames, open, want) in [
            ("stopped", vec![stopping.clone(), parked], true, Ok(None)),
            // A no-op is the daemon's answer too: a call on a service it declined to stop.
            (
                "declined",
                vec![Frame::Meta(Meta::ControlNoOp {
                    service: SVC.to_owned(),
                })],
                true,
                Ok(None),
            ),
            // Admitted, then the drain outlasted the written timeout, spelled as written.
            (
                "spent settle",
                vec![stopping],
                true,
                Err(format!(
                    "timed out after 2h waiting on the daemon at {ENDPOINT}"
                )),
            ),
            (
                "spent accept",
                Vec::new(),
                true,
                Err(format!("the daemon at {ENDPOINT} did not answer")),
            ),
            (
                "a quitting daemon",
                vec![Frame::Meta(Meta::Error {
                    message: "the daemon is shutting down".to_owned(),
                })],
                true,
                Err(format!(
                    "the daemon at {ENDPOINT} refused it: the daemon is shutting down"
                )),
            ),
            (
                "closed",
                Vec::new(),
                false,
                Err(format!("the daemon at {ENDPOINT} closed the connection")),
            ),
        ] {
            assert_eq!(stop_reads(frames, open, two_hours), want, "{what}");
        }
    }

    #[test]
    fn a_stopped_run_ends_its_wait_at_once_with_nil() {
        // The calling run was stopped: the wait gives up, as a daemon's run's does.
        let (_tx, rx) = channel(Vec::new(), true);
        let verb = ControlVerb::Stop;
        let mut members = [Member::in_state(verb, SVC, "armed")];
        let stop = StopToken::new();
        stop.stop();
        let long = Duration::from_secs(30);
        let started = std::time::Instant::now();
        let verdicts = control::drive_family(verb, &mut members, &rx, long, long, &stop);
        assert!(started.elapsed() < long, "the stop ended the wait");
        assert_eq!(waited(verdicts, &members, long, ENDPOINT), Ok(None));
    }

    /// A lane as the daemon's table carries it, declared at `declared`.
    fn lane_state(name: &str, capacity: u32, declared: u32) -> LaneState {
        LaneState {
            name: name.to_owned(),
            capacity,
            held: 0,
            waiting: 0,
            declared,
        }
    }

    #[test]
    fn a_lane_is_read_and_set_by_its_folded_name_and_reset_to_its_declared_capacity() {
        // A wide packaged lane narrowed from 3 to 1, matched however its name was cased.
        let lanes = [lane_state("build", 2, 2), lane_state("Ops.媒体", 1, 3)];
        let step = |written: &str, ask| lane_step(Some(&lanes), written, ask, ENDPOINT);
        assert_eq!(step("ops.媒体", LaneAsk::Read), Ok(LaneStep::Read(1)));
        assert_eq!(
            step("OPS.媒体", LaneAsk::Set(32)),
            Ok(LaneStep::Set("Ops.媒体".to_owned(), 32))
        );
        assert_eq!(
            step("Ops.媒体", LaneAsk::Reset),
            Ok(LaneStep::Set("Ops.媒体".to_owned(), 3))
        );
        assert_eq!(
            step("重い", LaneAsk::Read),
            Err(format!("no queue named 重い at {ENDPOINT}"))
        );
        for capacity in [33, -1] {
            assert_eq!(
                step("build", LaneAsk::Set(capacity)),
                Err(format!(
                    "the daemon at {ENDPOINT} takes a capacity of 0 to 32, not {capacity}"
                ))
            );
        }
        // A daemon that sends no table is that silence, never a capacity of 0.
        assert_eq!(
            lane_step(None, "build", LaneAsk::Read, ENDPOINT),
            Err(format!(
                "the daemon at {ENDPOINT} did not report its queues"
            ))
        );
    }

    #[test]
    fn a_set_reads_the_daemons_broadcast_of_its_own_lane() {
        let answered = |queue: &str, capacity| {
            Frame::Meta(Meta::QueueCapacity {
                queue: queue.to_owned(),
                capacity,
            })
        };
        for (what, frames, want) in [
            // Another lane's broadcast is not this set's answer.
            (
                "answered",
                vec![answered("build", 4), answered("Ops.媒体", 2)],
                Ok(None),
            ),
            (
                "refused",
                vec![Frame::Meta(Meta::Error {
                    message: "the daemon is shutting down".to_owned(),
                })],
                Err(format!(
                    "the daemon at {ENDPOINT} refused it: the daemon is shutting down"
                )),
            ),
            (
                "silent",
                vec![answered("build", 4)],
                Err(format!("the daemon at {ENDPOINT} did not answer")),
            ),
        ] {
            let (_tx, rx) = channel(frames, true);
            assert_eq!(
                capacity_answer(&rx, FAST, "Ops.媒体", ENDPOINT),
                want,
                "{what}"
            );
        }
    }

    #[test]
    fn a_written_password_wins_and_nil_reads_top_afkds_now() {
        // A home whose `top.afkd` holds a wide password, one that holds none, and one whose
        // `top.afkd` does not load: only the first gives a password to a call that wrote none.
        let stored = "s3cret 秘密";
        let home = |top: Option<&str>| {
            let dir = tempfile::tempdir().unwrap();
            if let Some(top) = top {
                std::fs::write(dir.path().join("top.afkd"), top).unwrap();
            }
            let client = configload::client(&dir.path().join("daemon.afkd"));
            (dir, client)
        };
        let (_set, set) = home(Some(&format!("password \"{stored}\"\n")));
        let (_bare, bare) = home(None);
        let (_broken, broken) = home(Some("password\n"));
        assert_eq!(dial_password(None, Some(&set)).as_deref(), Some(stored));
        assert_eq!(
            dial_password(Some("ワード"), Some(&set)).as_deref(),
            Some("ワード")
        );
        assert_eq!(dial_password(Some(""), Some(&set)).as_deref(), Some(""));
        for client in [Some(&bare), Some(&broken), None] {
            assert_eq!(dial_password(None, client), None);
            assert_eq!(dial_password(Some("w"), client).as_deref(), Some("w"));
        }
    }

    #[test]
    fn a_failed_attach_names_the_endpoint_and_never_prompts() {
        let fault = |fault: AttachFault, message: &str| AttachError {
            message: message.to_owned(),
            retryable: false,
            fault,
        };
        let top = Path::new("/home/ユーザー/.config/afkd/top.afkd");
        let unreachable =
            "no afkd daemon reachable at orion:8788 - does the daemon's config set `daemon { listen }`?";
        for (what, err, top, want) in [
            (
                "unreachable",
                fault(AttachFault::Unreachable, unreachable),
                Some(top),
                unreachable.to_owned(),
            ),
            (
                "challenged",
                fault(AttachFault::Challenged, "the daemon requires a password"),
                Some(top),
                format!(
                    "the daemon at {ENDPOINT} requires a password - set `password` in {}",
                    top.display()
                ),
            ),
            (
                "challenged with no home",
                fault(AttachFault::Challenged, "the daemon requires a password"),
                None,
                format!(
                    "the daemon at {ENDPOINT} requires a password - set `password` in top.afkd"
                ),
            ),
            (
                "rejected",
                fault(
                    AttachFault::Rejected("bad password".to_owned()),
                    "daemon refused connection: bad password",
                ),
                Some(top),
                format!("the daemon at {ENDPOINT} refused the connection: bad password"),
            ),
            (
                "other",
                fault(AttachFault::Other, "daemon did not send an attach snapshot"),
                Some(top),
                format!(
                    "cannot attach to the daemon at {ENDPOINT}: daemon did not send an attach \
                     snapshot"
                ),
            ),
        ] {
            assert_eq!(attach_failure(err, ENDPOINT, top), want, "{what}");
        }
    }

    #[test]
    fn a_daemon_that_is_not_there_is_named_by_its_endpoint() {
        // A socket nobody listens on: the error names where the call looked.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let reply = lane(&Target::Uds(socket.clone()), "build", LaneAsk::Read);
        let message = reply.unwrap_err();
        assert!(
            message.starts_with(&format!("no afkd daemon reachable at {}", socket.display())),
            "{message}"
        );
    }
}
