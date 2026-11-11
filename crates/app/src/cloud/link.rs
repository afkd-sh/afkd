//! The link a joined daemon keeps to its server: one thread that opens it, hands on each
//! assignment the server pushes, and opens it again after a growing pause when it drops. It
//! never polls: the server sends a frame on open and on every change.

use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::sync::StopToken;
use afkd_wire::cloud::{link_url, Assignment, Membership};

use super::transport::{Connect, LinkFault, OpenFault, Received, Session};

/// The first pause before a link is opened again.
const FIRST_PAUSE: Duration = Duration::from_secs(1);

/// The longest pause between two opens, and the pause after a refused credential.
pub(crate) const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// How long a link may go without hearing from the server before it is taken as lost. The
/// server pings every 30 s.
const SILENT_BOUND: Duration = Duration::from_secs(75);

/// How long [`Link::stop`] waits for the link's thread before it leaves it to finish alone.
const LINK_STOP_WAIT: Duration = Duration::from_secs(1);

/// What the link tells the daemon. Each event is sent with the link's generation, so one from a
/// link already stopped is told apart.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LinkEvent {
    /// The link is open.
    Connected,
    /// The server sent what the machine runs.
    Assignment(Assignment),
    /// The link could not be opened or dropped; it is opened again after a pause.
    Lost(String),
    /// The server refused the credential; the link tries again after the longest pause.
    Refused,
}

/// The pause before the next open, after `previous`: [`FIRST_PAUSE`] first, then twice the
/// last, at most [`LONGEST_PAUSE`].
pub(crate) fn next_pause(previous: Option<Duration>) -> Duration {
    previous.map_or(FIRST_PAUSE, |pause| (pause * 2).min(LONGEST_PAUSE))
}

/// A running link: its thread, and the token that stops it.
pub(crate) struct Link {
    stop: StopToken,
    /// Disconnected once the thread has returned: the thread holds the sender.
    exited: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Link")
            .field("stopped", &self.stop.is_stopped())
            .finish_non_exhaustive()
    }
}

impl Link {
    /// Starts the link of `membership` on a thread of its own, opening through `connect` and
    /// pausing on `clock`. `events` is called with `generation` and each [`LinkEvent`], never
    /// after the link was stopped.
    pub(crate) fn start(
        membership: &Membership,
        generation: u64,
        connect: Arc<dyn Connect>,
        clock: Arc<dyn Clock + Send + Sync>,
        events: impl Fn(u64, LinkEvent) + Send + 'static,
    ) -> Self {
        let stop = StopToken::new();
        let (exited_tx, exited) = mpsc::channel::<()>();
        let thread = {
            let stop = stop.clone();
            let server = membership.server.clone();
            let credential = membership.credential.clone();
            thread::spawn(move || {
                let _exited = exited_tx;
                let send = |event: LinkEvent| {
                    if !stop.is_stopped() {
                        events(generation, event);
                    }
                };
                match link_url(&server) {
                    Ok(url) => run(
                        &url,
                        &credential,
                        connect.as_ref(),
                        clock.as_ref(),
                        &stop,
                        &send,
                    ),
                    Err(err) => send(LinkEvent::Lost(err.to_string())),
                }
            })
        };
        Self {
            stop,
            exited,
            thread: Some(thread),
        }
    }

    /// Stops the link. It waits at most [`LINK_STOP_WAIT`] for the thread, which only an open
    /// can hold longer; such a thread is left to finish alone, and sends nothing once it does.
    pub(crate) fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.stop();
        let Some(thread) = self.thread.take() else {
            return;
        };
        if matches!(
            self.exited.recv_timeout(LINK_STOP_WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ) {
            let _ = thread.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.halt();
    }
}

/// The link's loop: open, read until the link ends, pause, and open again, until `stop`.
fn run(
    url: &str,
    credential: &str,
    connect: &dyn Connect,
    clock: &dyn Clock,
    stop: &StopToken,
    send: &dyn Fn(LinkEvent),
) {
    let mut pause = None;
    while !stop.is_stopped() {
        pause = match connect.open(url, credential) {
            Ok(session) => {
                send(LinkEvent::Connected);
                let (fault, delivered) = read(session, stop, send);
                // A link that delivered a frame worked, so the pauses start over.
                let previous = if delivered { None } else { pause };
                match fault {
                    None => return,
                    Some(LinkFault::Refused) => {
                        send(LinkEvent::Refused);
                        Some(LONGEST_PAUSE)
                    }
                    Some(LinkFault::Closed(why) | LinkFault::Broken(why)) => {
                        send(LinkEvent::Lost(why));
                        Some(next_pause(previous))
                    }
                }
            }
            Err(OpenFault::Refused) => {
                send(LinkEvent::Refused);
                Some(LONGEST_PAUSE)
            }
            Err(OpenFault::Unreachable(why)) => {
                send(LinkEvent::Lost(why));
                Some(next_pause(pause))
            }
        };
        if let Some(pause) = pause {
            if clock.wait(pause, stop) == WaitOutcome::Interrupted {
                return;
            }
        }
    }
}

/// Reads `session` until it ends or `stop`: the fault that ended it (`None` for a stop), and
/// whether it delivered an assignment.
fn read(
    mut session: Box<dyn Session>,
    stop: &StopToken,
    send: &dyn Fn(LinkEvent),
) -> (Option<LinkFault>, bool) {
    let mut delivered = false;
    let mut heard = Instant::now();
    while !stop.is_stopped() {
        match session.next() {
            Ok(Received::Frame(text)) => {
                heard = Instant::now();
                match serde_json::from_str::<Assignment>(&text) {
                    Ok(assignment) => {
                        delivered = true;
                        send(LinkEvent::Assignment(assignment));
                    }
                    Err(err) => {
                        let why = format!("the server sent a frame that does not parse: {err}");
                        return (Some(LinkFault::Broken(why)), delivered);
                    }
                }
            }
            Ok(Received::Alive) => heard = Instant::now(),
            Ok(Received::Quiet) if heard.elapsed() >= SILENT_BOUND => {
                let why = "the server went silent".to_owned();
                return (Some(LinkFault::Closed(why)), delivered);
            }
            Ok(Received::Quiet) => {}
            Err(fault) => return (Some(fault), delivered),
        }
    }
    (None, delivered)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Mutex, PoisonError};

    use afkd_engine::testutil::{FakeClock, Tick};

    use super::*;

    /// What one scripted open gives.
    enum Opened {
        /// The open fails.
        Fault(OpenFault),
        /// The open gives a session that answers these reads, then ends with the fault.
        Session(Vec<Result<Received, LinkFault>>),
        /// The open blocks this long, then fails unreachable.
        Blocks(Duration),
        /// The open gives a session that answers quiet until stopped.
        Quiet,
    }

    /// A [`Connect`] that answers each open from its script, and once the script runs dry
    /// fails each open unreachable.
    struct Scripted {
        opens: Mutex<VecDeque<Opened>>,
        credentials: Mutex<Vec<(String, String)>>,
    }

    impl Scripted {
        fn new(opens: impl IntoIterator<Item = Opened>) -> Arc<Self> {
            Arc::new(Self {
                opens: Mutex::new(opens.into_iter().collect()),
                credentials: Mutex::new(Vec::new()),
            })
        }
    }

    struct ScriptedSession(VecDeque<Result<Received, LinkFault>>);

    impl Session for ScriptedSession {
        fn next(&mut self) -> Result<Received, LinkFault> {
            self.0
                .pop_front()
                .unwrap_or_else(|| Err(LinkFault::Closed("the script ran dry".to_owned())))
        }
    }

    struct QuietSession;

    impl Session for QuietSession {
        fn next(&mut self) -> Result<Received, LinkFault> {
            thread::sleep(Duration::from_millis(10));
            Ok(Received::Quiet)
        }
    }

    impl Connect for Scripted {
        fn open(&self, url: &str, credential: &str) -> Result<Box<dyn Session>, OpenFault> {
            self.credentials
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((url.to_owned(), credential.to_owned()));
            let next = self
                .opens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            match next {
                Some(Opened::Fault(fault)) => Err(fault),
                Some(Opened::Session(reads)) => Ok(Box::new(ScriptedSession(reads.into()))),
                Some(Opened::Blocks(dur)) => {
                    thread::sleep(dur);
                    Err(OpenFault::Unreachable("it blocked".to_owned()))
                }
                Some(Opened::Quiet) => Ok(Box::new(QuietSession)),
                None => Err(OpenFault::Unreachable("no one listens".to_owned())),
            }
        }
    }

    fn membership() -> Membership {
        Membership {
            server: "https://app.afkd.sh/".to_owned(),
            organization: "acme".to_owned(),
            machine: "orbit-日本".to_owned(),
            credential: "afk_machine_test".to_owned(),
        }
    }

    fn frame(configuration: &str) -> String {
        format!(
            r#"{{"configuration":"{configuration}","limit":1,"files":{{"daemon.afkd":"// 監視\n"}}}}"#
        )
    }

    fn assignment(configuration: &str) -> Assignment {
        Assignment {
            configuration: Some(configuration.to_owned()),
            limit: 1,
            files: BTreeMap::from([("daemon.afkd".to_owned(), "// 監視\n".to_owned())]),
        }
    }

    type Recorded = Arc<Mutex<Vec<(u64, LinkEvent)>>>;

    /// Starts a link of generation 7 over `connect` and `clock`, recording its events.
    fn started(connect: &Arc<Scripted>, clock: &Arc<FakeClock>) -> (Link, Recorded) {
        let recorded: Recorded = Arc::default();
        let link = {
            let recorded = Arc::clone(&recorded);
            Link::start(
                &membership(),
                7,
                Arc::clone(connect) as Arc<dyn Connect>,
                Arc::clone(clock) as Arc<dyn Clock + Send + Sync>,
                move |generation, event| {
                    recorded
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((generation, event));
                },
            )
        };
        (link, recorded)
    }

    /// Waits until `clock` was asked for `n` pauses, the link's thread then parked in the
    /// last one, and returns the events so far.
    fn after_pauses(clock: &FakeClock, n: usize, recorded: &Recorded) -> Vec<LinkEvent> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while clock.waits().len() < n {
            assert!(Instant::now() < deadline, "only {:?}", clock.waits());
            thread::sleep(Duration::from_millis(5));
        }
        let mut recorded = recorded.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            recorded.iter().all(|(generation, _)| *generation == 7),
            "every event carries the link's generation"
        );
        recorded.drain(..).map(|(_, event)| event).collect()
    }

    fn secs(waits: &[Duration]) -> Vec<u64> {
        waits.iter().map(Duration::as_secs).collect()
    }

    fn lost() -> LinkEvent {
        LinkEvent::Lost("no one listens".to_owned())
    }

    #[test]
    fn the_pause_doubles_from_one_second_to_a_minute_across_failed_opens() {
        let connect = Scripted::new([]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 8]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 9, &recorded);
        link.stop();
        assert_eq!(secs(&clock.waits()), [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(events, (0..9).map(|_| lost()).collect::<Vec<_>>());
        let opened = connect.credentials.lock().unwrap().clone();
        assert_eq!(opened.len(), 9);
        assert!(
            opened.iter().all(
                |(url, credential)| url == "wss://app.afkd.sh/api/machine/link"
                    && credential == "afk_machine_test"
            ),
            "{opened:?}"
        );
    }

    #[test]
    fn a_link_that_delivered_a_frame_starts_the_pauses_over() {
        let connect = Scripted::new([
            Opened::Fault(OpenFault::Unreachable("no one listens".to_owned())),
            Opened::Fault(OpenFault::Unreachable("no one listens".to_owned())),
            Opened::Session(vec![
                Ok(Received::Quiet),
                Ok(Received::Frame(frame("develop"))),
                Ok(Received::Alive),
                Err(LinkFault::Closed("the server closed the link".to_owned())),
            ]),
        ]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 3]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 4, &recorded);
        link.stop();
        assert_eq!(secs(&clock.waits()), [1, 2, 1, 2]);
        assert_eq!(
            events,
            [
                lost(),
                lost(),
                LinkEvent::Connected,
                LinkEvent::Assignment(assignment("develop")),
                LinkEvent::Lost("the server closed the link".to_owned()),
                lost(),
            ]
        );
    }

    #[test]
    fn a_malformed_frame_reopens_and_a_refusal_waits_the_longest_pause() {
        let connect = Scripted::new([
            Opened::Session(vec![Ok(Received::Frame("{\"configuration\":".to_owned()))]),
            Opened::Fault(OpenFault::Refused),
            Opened::Session(vec![Err(LinkFault::Refused)]),
        ]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 3]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 4, &recorded);
        link.stop();
        assert_eq!(secs(&clock.waits()), [1, 60, 60, 60]);
        let [LinkEvent::Connected, LinkEvent::Lost(why), LinkEvent::Refused, LinkEvent::Connected, LinkEvent::Refused, last] =
            events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert!(
            why.starts_with("the server sent a frame that does not parse: "),
            "{why}"
        );
        assert_eq!(*last, lost());
    }

    #[test]
    fn stop_ends_a_link_parked_in_a_pause_or_in_a_read() {
        // A pause: the script is empty, so the first wait parks until the stop.
        let clock = Arc::new(FakeClock::new([]));
        let (link, _) = started(&Scripted::new([]), &clock);
        after_pauses(&clock, 1, &Arc::default());
        let began = Instant::now();
        link.stop();
        assert!(began.elapsed() < LINK_STOP_WAIT, "{:?}", began.elapsed());

        // A read: the session answers quiet until the stop.
        let connect = Scripted::new([Opened::Quiet]);
        let (link, recorded) = started(&connect, &Arc::new(FakeClock::new([])));
        let deadline = Instant::now() + Duration::from_secs(5);
        while recorded.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the link never opened");
            thread::sleep(Duration::from_millis(5));
        }
        let began = Instant::now();
        link.stop();
        assert!(began.elapsed() < LINK_STOP_WAIT, "{:?}", began.elapsed());
    }

    #[test]
    fn stop_leaves_an_open_to_finish_alone_and_it_sends_nothing() {
        let connect = Scripted::new([Opened::Blocks(Duration::from_secs(3))]);
        let (link, recorded) = started(&connect, &Arc::new(FakeClock::new([])));
        let deadline = Instant::now() + Duration::from_secs(5);
        while connect.credentials.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the link never opened");
            thread::sleep(Duration::from_millis(5));
        }
        let began = Instant::now();
        link.stop();
        assert!(
            began.elapsed() < Duration::from_millis(1500),
            "{:?}",
            began.elapsed()
        );
        // Past the open's end, which fails unreachable: its event is not sent.
        thread::sleep(Duration::from_secs(3));
        assert!(recorded.lock().unwrap().is_empty(), "{:?}", recorded.lock());
        assert_eq!(
            connect.credentials.lock().unwrap().len(),
            1,
            "no second open"
        );
    }
}
