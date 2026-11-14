//! The link a joined daemon keeps to its server: one thread that opens it, hands on each
//! assignment the server pushes, sends the machine's [`Report`] back and then what its [`Feed`]
//! holds, the instances' lines and the runs' trace, and opens it again after a growing pause when
//! it drops. It never polls: each side sends a frame on open and on every change.

use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::sync::StopToken;
use afkd_wire::cloud::{link_url, Assignment, Membership, Report};

use super::feed::Feed;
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

/// The report the machine last made, and how many times it changed, so the link's thread sends
/// each change once.
#[derive(Debug, Default)]
struct Reported {
    version: u64,
    fault: Option<String>,
}

/// A running link: its thread, the token that stops it, and the report its thread sends.
pub(crate) struct Link {
    stop: StopToken,
    report: Arc<Mutex<Reported>>,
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
    /// Starts the link of `membership` on a thread of its own, opening through `connect`, pausing
    /// on `clock` and sending what `feed` holds. `events` is called with `generation` and each
    /// [`LinkEvent`], never after the link was stopped.
    pub(crate) fn start(
        membership: &Membership,
        generation: u64,
        connect: Arc<dyn Connect>,
        clock: Arc<dyn Clock + Send + Sync>,
        feed: Arc<Feed>,
        events: impl Fn(u64, LinkEvent) + Send + 'static,
    ) -> Self {
        let stop = StopToken::new();
        let report = Arc::new(Mutex::new(Reported::default()));
        let (exited_tx, exited) = mpsc::channel::<()>();
        let thread = {
            let stop = stop.clone();
            let report = Arc::clone(&report);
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
                        (&stop, &report, &feed),
                        &send,
                    ),
                    Err(err) => send(LinkEvent::Lost(err.to_string())),
                }
            })
        };
        Self {
            stop,
            report,
            exited,
            thread: Some(thread),
        }
    }

    /// Makes `fault` what the machine reports: sent on every open, and now if a link is open and
    /// it differs from the last.
    pub(crate) fn report(&self, fault: Option<String>) {
        let mut reported = self.report.lock().unwrap_or_else(PoisonError::into_inner);
        if reported.fault != fault {
            reported.version += 1;
            reported.fault = fault;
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

/// The link's loop: open, read until the link ends while sending each `report` and what `feed`
/// holds, pause, and open again, until `stop`.
fn run(
    url: &str,
    credential: &str,
    connect: &dyn Connect,
    clock: &dyn Clock,
    (stop, report, feed): (&StopToken, &Mutex<Reported>, &Feed),
    send: &dyn Fn(LinkEvent),
) {
    let mut pause = None;
    while !stop.is_stopped() {
        pause = match connect.open(url, credential) {
            Ok(session) => {
                send(LinkEvent::Connected);
                let (fault, delivered) = read(session, stop, (report, feed), send);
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

/// Reads `session` until it ends or `stop`, sending `report` first and again on each change, and
/// after it what `feed` holds, the current lines and the open steps first: the fault that ended it
/// (`None` for a stop), and whether it delivered an assignment.
fn read(
    mut session: Box<dyn Session>,
    stop: &StopToken,
    (report, feed): (&Mutex<Reported>, &Feed),
    send: &dyn Fn(LinkEvent),
) -> (Option<LinkFault>, bool) {
    let mut delivered = false;
    let mut heard = Instant::now();
    let mut reported = None;
    let mut opened = false;
    while !stop.is_stopped() {
        if let Err(fault) = send_report(session.as_mut(), report, &mut reported) {
            return (Some(fault), delivered);
        }
        if let Err(fault) = send_feed(session.as_mut(), feed, &mut opened) {
            return (Some(fault), delivered);
        }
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

/// Sends `report` over `session` unless `sent` holds its version, the one sent last, and notes it
/// sent.
fn send_report(
    session: &mut dyn Session,
    report: &Mutex<Reported>,
    sent: &mut Option<u64>,
) -> Result<(), LinkFault> {
    let (version, fault) = {
        let reported = report.lock().unwrap_or_else(PoisonError::into_inner);
        (reported.version, reported.fault.clone())
    };
    if *sent == Some(version) {
        return Ok(());
    }
    let text = serde_json::to_string(&Report { fault })
        .map_err(|err| LinkFault::Broken(format!("the report does not serialize: {err}")))?;
    session.send(&text)?;
    *sent = Some(version);
    Ok(())
}

/// Sends over `session` what `feed` holds: on the first call of an open (`opened` false) what an
/// open sends, the current lines and the steps open in each run, and after it each frame queued
/// since, in order.
fn send_feed(session: &mut dyn Session, feed: &Feed, opened: &mut bool) -> Result<(), LinkFault> {
    let frames = if *opened {
        feed.pending()
    } else {
        *opened = true;
        feed.opened()
    };
    for frame in frames {
        session.send(&frame)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};

    use afkd_engine::report::{NoopReporter, Reporter};
    use afkd_engine::testutil::{FakeClock, Tick};
    use afkd_wire::cloud::{Configuration, Share};

    use super::super::feed::FeedReporter;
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
        /// The open gives a session that answers quiet, and whose every send breaks it.
        Unwritable,
    }

    /// What the sessions sent: the number of the open that gave each, from 1, and its text.
    type Sent = Arc<Mutex<Vec<(usize, String)>>>;

    /// A [`Connect`] that answers each open from its script, and once the script runs dry
    /// fails each open unreachable. Its sessions record what they are sent.
    struct Scripted {
        opens: Mutex<VecDeque<Opened>>,
        credentials: Mutex<Vec<(String, String)>>,
        sent: Sent,
    }

    impl Scripted {
        fn new(opens: impl IntoIterator<Item = Opened>) -> Arc<Self> {
            Arc::new(Self {
                opens: Mutex::new(opens.into_iter().collect()),
                credentials: Mutex::new(Vec::new()),
                sent: Sent::default(),
            })
        }

        fn sent(&self) -> Vec<(usize, String)> {
            self.sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// The open numbered `open` and what its session sent.
    struct Sends {
        open: usize,
        sent: Sent,
    }

    impl Sends {
        fn record(&self, text: &str) {
            self.sent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((self.open, text.to_owned()));
        }
    }

    struct ScriptedSession(VecDeque<Result<Received, LinkFault>>, Sends);

    impl Session for ScriptedSession {
        fn next(&mut self) -> Result<Received, LinkFault> {
            self.0
                .pop_front()
                .unwrap_or_else(|| Err(LinkFault::Closed("the script ran dry".to_owned())))
        }

        fn send(&mut self, text: &str) -> Result<(), LinkFault> {
            self.1.record(text);
            Ok(())
        }
    }

    /// A session that answers quiet until stopped, and whose sends break it when `writable` is
    /// false.
    struct QuietSession {
        sends: Sends,
        writable: bool,
    }

    impl Session for QuietSession {
        fn next(&mut self) -> Result<Received, LinkFault> {
            thread::sleep(Duration::from_millis(10));
            Ok(Received::Quiet)
        }

        fn send(&mut self, text: &str) -> Result<(), LinkFault> {
            if !self.writable {
                return Err(LinkFault::Broken("the socket is gone".to_owned()));
            }
            self.sends.record(text);
            Ok(())
        }
    }

    impl Connect for Scripted {
        fn open(&self, url: &str, credential: &str) -> Result<Box<dyn Session>, OpenFault> {
            let open = {
                let mut credentials = self
                    .credentials
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                credentials.push((url.to_owned(), credential.to_owned()));
                credentials.len()
            };
            let sends = Sends {
                open,
                sent: Arc::clone(&self.sent),
            };
            let next = self
                .opens
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front();
            match next {
                Some(Opened::Fault(fault)) => Err(fault),
                Some(Opened::Session(reads)) => Ok(Box::new(ScriptedSession(reads.into(), sends))),
                Some(Opened::Blocks(dur)) => {
                    thread::sleep(dur);
                    Err(OpenFault::Unreachable("it blocked".to_owned()))
                }
                Some(Opened::Quiet) => Ok(Box::new(QuietSession {
                    sends,
                    writable: true,
                })),
                Some(Opened::Unwritable) => Ok(Box::new(QuietSession {
                    sends,
                    writable: false,
                })),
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
            r#"{{"configurations":{{"{configuration}":{{"files":{{"daemon.afkd":"// 監視\n"}},"share":{{"index":0,"of":1}}}}}}}}"#
        )
    }

    fn assignment(configuration: &str) -> Assignment {
        let files = BTreeMap::from([("daemon.afkd".to_owned(), "// 監視\n".to_owned())]);
        let sent = Configuration {
            files,
            share: Share::WHOLE,
        };
        Assignment {
            configurations: BTreeMap::from([(configuration.to_owned(), sent)]),
            unpaid: false,
        }
    }

    type Recorded = Arc<Mutex<Vec<(u64, LinkEvent)>>>;

    /// Starts a link of generation 7 over `connect` and `clock`, recording its events, with a
    /// feed no machine started, which tells nothing.
    fn started(connect: &Arc<Scripted>, clock: &Arc<FakeClock>) -> (Link, Recorded) {
        started_with(connect, clock, Arc::new(Feed::new()))
    }

    /// [`started`] sending what `feed` holds.
    fn started_with(
        connect: &Arc<Scripted>,
        clock: &Arc<FakeClock>,
        feed: Arc<Feed>,
    ) -> (Link, Recorded) {
        let recorded: Recorded = Arc::default();
        let link = {
            let recorded = Arc::clone(&recorded);
            Link::start(
                &membership(),
                7,
                Arc::clone(connect) as Arc<dyn Connect>,
                Arc::clone(clock) as Arc<dyn Clock + Send + Sync>,
                feed,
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
            Opened::Session(vec![Ok(Received::Frame("{\"configurations\":".to_owned()))]),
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

    /// A fault line as a machine reports it: backticks, quotes and a name past ASCII.
    const FAULT: &str =
        "媒体 builds's last save does not run, so it keeps running the one before: \
                         plugin `@acme/jobs` could not be installed: \"no\"";

    /// The frame that reports `fault`.
    fn reported(fault: Option<&str>) -> String {
        serde_json::to_string(&Report {
            fault: fault.map(str::to_owned),
        })
        .unwrap()
    }

    /// Waits until `connect`'s sessions sent `n` frames, and returns them.
    fn after_sends(connect: &Scripted, n: usize) -> Vec<(usize, String)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let sent = connect.sent();
            if sent.len() >= n {
                return sent;
            }
            assert!(Instant::now() < deadline, "only {sent:?}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until `connect` was asked for its first open, and makes `fault` the report while
    /// that open blocks.
    fn report_during_the_first_open(connect: &Scripted, link: &Link, fault: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while connect.credentials.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the link never opened");
            thread::sleep(Duration::from_millis(5));
        }
        link.report(Some(fault.to_owned()));
    }

    #[test]
    fn the_fault_is_sent_on_open_and_on_each_change() {
        let connect = Scripted::new([Opened::Blocks(Duration::from_millis(300)), Opened::Quiet]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed]));
        let (link, _) = started(&connect, &clock);
        report_during_the_first_open(&connect, &link, FAULT);
        assert_eq!(
            after_sends(&connect, 1),
            [(2, reported(Some(FAULT)))],
            "the report made before the open is the first frame sent"
        );

        // The same line again sends nothing, so the next frame is the next change.
        link.report(Some(FAULT.to_owned()));
        let other = "媒体 builds does not run: plugin `@acme/notes` is not installed";
        link.report(Some(other.to_owned()));
        assert_eq!(
            after_sends(&connect, 2)[1],
            (2, reported(Some(other))),
            "a change is sent on the open link"
        );
        link.report(None);
        assert_eq!(
            after_sends(&connect, 3)[2],
            (2, reported(None)),
            "a fault that clears is sent as null"
        );
        link.stop();
    }

    #[test]
    fn a_reopened_link_sends_the_fault_again() {
        let connect = Scripted::new([
            Opened::Blocks(Duration::from_millis(300)),
            Opened::Session(vec![
                Ok(Received::Quiet),
                Err(LinkFault::Closed("the server closed the link".to_owned())),
            ]),
            Opened::Quiet,
        ]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 2]));
        let (link, _) = started(&connect, &clock);
        report_during_the_first_open(&connect, &link, FAULT);
        let sent = after_sends(&connect, 2);
        link.stop();
        assert_eq!(
            sent,
            [(2, reported(Some(FAULT))), (3, reported(Some(FAULT)))],
            "each open sends the report once"
        );
    }

    /// A feed a machine started, placed in `develop` with its `builder.0`, and a reporter folding
    /// into it.
    fn develop_feed() -> (Arc<Feed>, FeedReporter) {
        let feed = Arc::new(Feed::new());
        feed.start();
        feed.place(&["develop".to_owned()], &["develop/builder.0".to_owned()]);
        let reporter = FeedReporter::new(
            Arc::new(NoopReporter) as Arc<dyn Reporter>,
            Arc::clone(&feed),
        );
        (feed, reporter)
    }

    /// What `builder.0`'s line in the lines frame `text` says it is doing, `None` for another
    /// frame.
    fn builder_state(text: &str) -> Option<String> {
        let frame: serde_json::Value = serde_json::from_str(text).ok()?;
        let state = &frame.get("instances")?["develop"]["builder.0"]["state"];
        state.as_str().map(str::to_owned)
    }

    #[test]
    fn an_open_sends_the_report_then_the_lines_and_then_each_frame_queued_in_order() {
        let connect = Scripted::new([Opened::Quiet]);
        let (feed, reporter) = develop_feed();
        let (link, _) = started_with(&connect, &Arc::new(FakeClock::new([])), feed);
        let sent = after_sends(&connect, 2);
        assert_eq!(sent[0], (1, reported(None)), "the report goes first");
        assert_eq!(
            builder_state(&sent[1].1).as_deref(),
            Some("idle"),
            "{sent:?}"
        );

        reporter.run_started("develop/builder.0");
        reporter.run_ok("develop/builder.0", Duration::ZERO);
        let sent = after_sends(&connect, 4);
        link.stop();
        let states: Vec<Option<String>> = sent[2..]
            .iter()
            .map(|(_, text)| builder_state(text))
            .collect();
        assert_eq!(
            states,
            [Some("running".to_owned()), Some("idle".to_owned())],
            "a run's start and end each go, in order, on the open link"
        );
    }

    #[test]
    fn a_reopened_link_sends_the_current_lines_and_nothing_queued_while_it_was_closed() {
        let connect = Scripted::new([
            Opened::Session(vec![
                Ok(Received::Quiet),
                Err(LinkFault::Closed("the server closed the link".to_owned())),
            ]),
            Opened::Blocks(Duration::from_millis(300)),
            Opened::Quiet,
        ]);
        let (feed, reporter) = develop_feed();
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 2]));
        let (link, _) = started_with(&connect, &clock, feed);
        // While the second open blocks, the run starts and ends: two frames queued unsent.
        let deadline = Instant::now() + Duration::from_secs(5);
        while connect.credentials.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline, "the link never opened again");
            thread::sleep(Duration::from_millis(5));
        }
        reporter.run_started("develop/builder.0");
        reporter.run_item(
            "develop/builder.0",
            &afkd_engine::payload::Item::new("ENG-1718", "linear:ENG-1718"),
        );
        let sent = after_sends(&connect, 4);
        link.stop();
        assert_eq!(
            sent.iter()
                .map(|(open, text)| (*open, builder_state(text)))
                .collect::<Vec<_>>(),
            [
                (1, None),
                (1, Some("idle".to_owned())),
                (3, None),
                (3, Some("running".to_owned())),
            ],
            "each open sends its report and the lines as they are then: {sent:?}"
        );
        assert!(
            sent[3].1.contains(r#""issue":{"id":"ENG-1718"}"#),
            "{}",
            sent[3].1
        );
    }

    #[test]
    fn a_send_that_fails_ends_the_link_as_broken() {
        let connect = Scripted::new([Opened::Unwritable]);
        let clock = Arc::new(FakeClock::new([]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 1, &recorded);
        link.stop();
        assert_eq!(
            events,
            [
                LinkEvent::Connected,
                LinkEvent::Lost("the socket is gone".to_owned())
            ]
        );
        assert_eq!(secs(&clock.waits()), [1], "and it is opened again");
    }
}
