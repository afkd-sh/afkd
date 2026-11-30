//! The link a joined daemon keeps to its server: one thread that opens it, hands on each assignment
//! the server pushes and each call to start, stop or restart a service, to set a queue's capacity
//! or to update a plugin, sends the machine's [`Report`] of its problems back and then what its
//! [`Feed`] holds, the instances' lines, the runs' trace and the answers to the calls, and opens it
//! again after a growing pause when it drops. It never polls: each side sends a frame on open and
//! on every change, so a problem the machine had while the link was down goes on the next open. A
//! frame of a kind the daemon does not read is passed over and the link kept, so a server that adds
//! a frame does not cut off a daemon that predates it; the upgrade names the frames the daemon
//! reads, so the server sends it no other.

use std::collections::BTreeSet;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use afkd_engine::clock::{Clock, WaitOutcome};
use afkd_engine::sync::StopToken;
use afkd_wire::cloud::{
    link_url, Assignment, Membership, PluginUpdateCall, PluginUpdateFrame, QueueCapacityCall,
    QueueCapacityFrame, Report, ServiceCall, ServiceFrame, PLUGIN_UPDATE_FRAME,
    QUEUE_CAPACITY_FRAME, SERVICE_FRAME, UNPOOLED_KEY,
};
use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};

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
    /// The server asks the machine to start, stop or restart a service, and waits for its answer.
    Service(ServiceCall),
    /// The server asks the machine to set a queue's capacity, and waits for its answer.
    QueueCapacity(QueueCapacityCall),
    /// The server asks the machine to update a plugin a configuration imports, and waits for its
    /// answer.
    PluginUpdate(PluginUpdateCall),
    /// The server sent a frame this daemon does not read, or a call that does not parse, which
    /// the link passes over and stays open: what the frame was.
    Skipped(String),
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

/// A running link: its thread and the token that stops it.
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
                        (&stop, &feed),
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

/// The link's loop: open, read until the link ends while sending the report of the machine's
/// problems and what `feed` holds, pause, and open again, until `stop`.
fn run(
    url: &str,
    credential: &str,
    connect: &dyn Connect,
    clock: &dyn Clock,
    (stop, feed): (&StopToken, &Feed),
    send: &dyn Fn(LinkEvent),
) {
    let mut pause = None;
    while !stop.is_stopped() {
        pause = match connect.open(url, credential) {
            Ok(session) => {
                send(LinkEvent::Connected);
                let (fault, delivered) = read(session, stop, feed, send);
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

/// Reads `session` until it ends or `stop`, sending the report of the machine's problems first
/// and again on each change, and after it what `feed` holds, the current lines and the open steps
/// first: the fault that ended it (`None` for a stop), and whether it delivered a frame.
fn read(
    mut session: Box<dyn Session>,
    stop: &StopToken,
    feed: &Feed,
    send: &dyn Fn(LinkEvent),
) -> (Option<LinkFault>, bool) {
    let mut delivered = false;
    let mut heard = Instant::now();
    let mut reported = None;
    let mut opened = false;
    while !stop.is_stopped() {
        if let Err(fault) = send_report(session.as_mut(), feed, &mut reported) {
            return (Some(fault), delivered);
        }
        if let Err(fault) = send_feed(session.as_mut(), feed, &mut opened) {
            return (Some(fault), delivered);
        }
        match session.next() {
            Ok(Received::Frame(text)) => {
                heard = Instant::now();
                match frame_event(&text) {
                    Ok(event) => {
                        delivered = true;
                        send(event);
                    }
                    Err(why) => return (Some(LinkFault::Broken(why)), delivered),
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

/// What the server's text frame `text` tells the daemon, told apart by the keys it holds: an
/// assignment for any of its keys, `configurations`, `unpaid` or [`UNPOOLED_KEY`], a call for
/// [`SERVICE_FRAME`], [`QUEUE_CAPACITY_FRAME`] or [`PLUGIN_UPDATE_FRAME`], and a frame passed over
/// for any other, or for a call that does not parse, which leaves the server's ask unanswered and
/// the link open. A frame that is not a JSON object, or an assignment that does not parse, is the
/// link's fault, why it ends: the machine cannot know what to run.
fn frame_event(text: &str) -> Result<LinkEvent, String> {
    let unparsed =
        |err: serde_json::Error| format!("the server sent a frame that does not parse: {err}");
    let Keys(keys) = serde_json::from_str(text).map_err(unparsed)?;
    if keys.contains("configurations") || keys.contains("unpaid") || keys.contains(UNPOOLED_KEY) {
        return serde_json::from_str::<Assignment>(text)
            .map(LinkEvent::Assignment)
            .map_err(unparsed);
    }
    if keys.contains(SERVICE_FRAME) {
        return Ok(match serde_json::from_str::<ServiceFrame>(text) {
            Ok(frame) => LinkEvent::Service(frame.service),
            Err(err) => LinkEvent::Skipped(format!("{SERVICE_FRAME}: {err}")),
        });
    }
    if keys.contains(QUEUE_CAPACITY_FRAME) {
        return Ok(match serde_json::from_str::<QueueCapacityFrame>(text) {
            Ok(frame) => LinkEvent::QueueCapacity(frame.queue_capacity),
            Err(err) => LinkEvent::Skipped(format!("{QUEUE_CAPACITY_FRAME}: {err}")),
        });
    }
    if keys.contains(PLUGIN_UPDATE_FRAME) {
        return Ok(match serde_json::from_str::<PluginUpdateFrame>(text) {
            Ok(frame) => LinkEvent::PluginUpdate(frame.plugin_update),
            Err(err) => LinkEvent::Skipped(format!("{PLUGIN_UPDATE_FRAME}: {err}")),
        });
    }
    Ok(LinkEvent::Skipped(if keys.is_empty() {
        "a frame of no key".to_owned()
    } else {
        keys.into_iter().collect::<Vec<_>>().join(", ")
    }))
}

/// The keys of a JSON object, its values skipped unread: what tells one frame from another.
struct Keys(BTreeSet<String>);

impl<'de> Deserialize<'de> for Keys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Reads an object's keys, skipping each value.
        struct KeysVisitor;

        impl<'de> Visitor<'de> for KeysVisitor {
            type Value = Keys;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Keys, A::Error> {
                let mut keys = BTreeSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    map.next_value::<IgnoredAny>()?;
                    keys.insert(key);
                }
                Ok(Keys(keys))
            }
        }

        deserializer.deserialize_map(KeysVisitor)
    }
}

/// Sends the report of `feed`'s problems over `session` unless `sent` holds their version, the one
/// sent last, and notes it sent.
fn send_report(
    session: &mut dyn Session,
    feed: &Feed,
    sent: &mut Option<u64>,
) -> Result<(), LinkFault> {
    let (version, problems) = feed.problems().report();
    if *sent == Some(version) {
        return Ok(());
    }
    let text = serde_json::to_string(&Report { problems })
        .map_err(|err| LinkFault::Broken(format!("the report does not serialize: {err}")))?;
    session.send(&text)?;
    *sent = Some(version);
    Ok(())
}

/// Sends over `session` what `feed` holds: on the first call of an open (`opened` false) what an
/// open sends, the current lines, the steps open in each run, the plugins' versions and the
/// queues' capacities, and after it each frame queued since, in order.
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
    use std::collections::{BTreeMap, BTreeSet, VecDeque};
    use std::sync::{Mutex, PoisonError};

    use afkd_engine::report::{NoopReporter, Reporter};
    use afkd_engine::testutil::{FakeClock, Tick};
    use afkd_wire::cloud::{Configuration, ServiceVerb};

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
            r#"{{"configurations":{{"{configuration}":{{"files":{{"daemon.afk":"// 監視\n"}},"machine":"orbit-日本","machines":["orbit-日本"],"elsewhere":[]}}}}}}"#
        )
    }

    fn assignment(configuration: &str) -> Assignment {
        let files = BTreeMap::from([("daemon.afk".to_owned(), "// 監視\n".to_owned())]);
        let sent = Configuration {
            files,
            machine: "orbit-日本".to_owned(),
            machines: BTreeSet::from(["orbit-日本".to_owned()]),
            elsewhere: BTreeSet::new(),
        };
        Assignment {
            configurations: BTreeMap::from([(configuration.to_owned(), sent)]),
            unpaid: false,
            unpooled: false,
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
    fn an_assignment_that_does_not_parse_ends_the_link_and_it_reopens() {
        // A later server's assignment with a key beside it, a configuration without this
        // machine's id, its live machines or the copies run elsewhere, one carrying a share as an
        // earlier server sent it, and an organization's word on payment with no configurations:
        // each a JSON object.
        let pinned = frame("develop");
        let beside = format!(
            "{},\"queue_capacity\":3}}",
            pinned.strip_suffix('}').unwrap()
        );
        let no_machine = pinned.replace(r#""machine":"orbit-日本","#, "");
        let no_machines = pinned.replace(r#""machines":["orbit-日本"],"#, "");
        let no_elsewhere = pinned.replace(r#","elsewhere":[]"#, "");
        let shared = pinned.replace(
            r#""elsewhere":[]"#,
            r#""elsewhere":[],"share":{"index":0,"of":1}"#,
        );
        let unpaid_alone = r#"{"unpaid":true}"#;
        let unpooled_alone = r#"{"unpooled":true}"#;
        let connect = Scripted::new(
            [
                beside.as_str(),
                no_machine.as_str(),
                no_machines.as_str(),
                no_elsewhere.as_str(),
                shared.as_str(),
                unpaid_alone,
                unpooled_alone,
            ]
            .map(|text| Opened::Session(vec![Ok(Received::Frame(text.to_owned()))])),
        );
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 6]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 7, &recorded);
        link.stop();
        let [LinkEvent::Connected, LinkEvent::Lost(beside), LinkEvent::Connected, LinkEvent::Lost(no_machine), LinkEvent::Connected, LinkEvent::Lost(no_machines), LinkEvent::Connected, LinkEvent::Lost(no_elsewhere), LinkEvent::Connected, LinkEvent::Lost(shared), LinkEvent::Connected, LinkEvent::Lost(unpaid), LinkEvent::Connected, LinkEvent::Lost(unpooled)] =
            events.as_slice()
        else {
            panic!("{events:?}");
        };
        for why in [
            beside,
            no_machine,
            no_machines,
            no_elsewhere,
            shared,
            unpaid,
            unpooled,
        ] {
            assert!(
                why.starts_with("the server sent a frame that does not parse: "),
                "{why}"
            );
        }
        assert!(beside.contains("queue_capacity"), "{beside}");
        assert!(no_machine.contains("`machine`"), "{no_machine}");
        assert!(no_machines.contains("`machines`"), "{no_machines}");
        assert!(no_elsewhere.contains("`elsewhere`"), "{no_elsewhere}");
        assert!(shared.contains("`share`"), "{shared}");
        assert!(unpaid.contains("configurations"), "{unpaid}");
        assert!(unpooled.contains("configurations"), "{unpooled}");
        assert_eq!(
            secs(&clock.waits()),
            [1, 2, 4, 8, 16, 32, 60],
            "a link that ended so delivered nothing, so the pauses grow to their cap"
        );
        assert_eq!(connect.credentials.lock().unwrap().len(), 7);
    }

    /// A frame of a kind this daemon does not read, as a later server might send one: the tail of
    /// an instance's log.
    const TAIL_LOG: &str = r#"{"tail_log":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:2","configuration":"develop","instance":"jobs.writer"}}"#;

    /// A call as the server sends it: a stop of `develop`'s `jobs.writer`.
    const SERVICE: &str = r#"{"service":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1","configuration":"develop","name":"jobs.writer","verb":"stop"}}"#;

    /// A call as the server sends it: `develop`'s `heavy` to admit 3 runs at once.
    const QUEUE_CAPACITY: &str = r#"{"queue_capacity":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3","configuration":"develop","queue":"heavy","capacity":3}}"#;

    #[test]
    fn a_frame_the_daemon_does_not_read_is_passed_over_and_the_link_stays() {
        let unparsed = SERVICE.replace(r#""verb":"stop""#, r#""verb":"abandon""#);
        let negative = QUEUE_CAPACITY.replace(r#""capacity":3"#, r#""capacity":-1"#);
        let connect = Scripted::new([Opened::Session(vec![
            Ok(Received::Frame(TAIL_LOG.to_owned())),
            Ok(Received::Frame(unparsed)),
            Ok(Received::Frame(negative)),
            Ok(Received::Frame("{}".to_owned())),
            Ok(Received::Frame(frame("develop"))),
            Err(LinkFault::Closed("the server closed the link".to_owned())),
        ])]);
        let clock = Arc::new(FakeClock::new([]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 1, &recorded);
        link.stop();
        let [LinkEvent::Connected, LinkEvent::Skipped(unread), LinkEvent::Skipped(unparsed), LinkEvent::Skipped(negative), LinkEvent::Skipped(empty), LinkEvent::Assignment(assigned), LinkEvent::Lost(why)] =
            events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert_eq!(unread, "tail_log", "a frame is named by its key");
        assert!(
            unparsed.starts_with("service: unknown variant `abandon`"),
            "{unparsed}"
        );
        assert!(
            negative.starts_with("queue_capacity: invalid value: integer `-1`"),
            "{negative}"
        );
        assert_eq!(empty, "a frame of no key");
        assert_eq!(*assigned, assignment("develop"), "the link read on");
        assert_eq!(why, "the server closed the link");
        assert_eq!(
            connect.credentials.lock().unwrap().len(),
            1,
            "the frames were read on the one open"
        );
    }

    #[test]
    fn a_service_frame_reaches_the_daemon_as_an_event() {
        let call = SERVICE
            .replace(r#""develop""#, r#""媒体 builds""#)
            .replace("jobs.writer", "ジョブ.writer");
        let connect = Scripted::new([
            Opened::Fault(OpenFault::Unreachable("no one listens".to_owned())),
            Opened::Fault(OpenFault::Unreachable("no one listens".to_owned())),
            Opened::Session(vec![
                Ok(Received::Frame(call)),
                Err(LinkFault::Closed("the server closed the link".to_owned())),
            ]),
        ]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 2]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 3, &recorded);
        link.stop();
        assert_eq!(
            events,
            [
                lost(),
                lost(),
                LinkEvent::Connected,
                LinkEvent::Service(ServiceCall {
                    id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1".to_owned(),
                    configuration: "媒体 builds".to_owned(),
                    name: "ジョブ.writer".to_owned(),
                    verb: ServiceVerb::Stop,
                }),
                LinkEvent::Lost("the server closed the link".to_owned()),
            ]
        );
        assert_eq!(
            secs(&clock.waits()),
            [1, 2, 1],
            "a link that carried a call worked, so the pauses start over"
        );
    }

    #[test]
    fn a_queue_capacity_frame_reaches_the_daemon_as_an_event() {
        let call = QUEUE_CAPACITY
            .replace(r#""develop""#, r#""媒体 builds""#)
            .replace(r#""heavy""#, r#""ジョブ.重い""#);
        let connect = Scripted::new([
            Opened::Fault(OpenFault::Unreachable("no one listens".to_owned())),
            Opened::Fault(OpenFault::Unreachable("no one listens".to_owned())),
            Opened::Session(vec![
                Ok(Received::Frame(call)),
                Err(LinkFault::Closed("the server closed the link".to_owned())),
            ]),
        ]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 2]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 3, &recorded);
        link.stop();
        assert_eq!(
            events,
            [
                lost(),
                lost(),
                LinkEvent::Connected,
                LinkEvent::QueueCapacity(QueueCapacityCall {
                    id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:3".to_owned(),
                    configuration: "媒体 builds".to_owned(),
                    queue: "ジョブ.重い".to_owned(),
                    capacity: 3,
                }),
                LinkEvent::Lost("the server closed the link".to_owned()),
            ]
        );
        assert_eq!(
            secs(&clock.waits()),
            [1, 2, 1],
            "a link that carried a call worked, so the pauses start over"
        );
    }

    /// A call as the server sends it: an update of `develop`'s `@acme/jobs`.
    const PLUGIN_UPDATE: &str = r#"{"plugin_update":{"id":"5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:4","configuration":"develop","plugin":"@acme/jobs"}}"#;

    #[test]
    fn a_plugin_update_frame_reaches_the_daemon_as_an_event_and_one_naming_a_source_is_passed_over()
    {
        let call = PLUGIN_UPDATE
            .replace(r#""develop""#, r#""媒体 builds""#)
            .replace("@acme/jobs", "@acme/ジョブ");
        // A server naming the source to fetch from asks what this machine never does: it
        // fetches only the source the plugin was installed from.
        let sourced = PLUGIN_UPDATE.replace(
            r#""plugin":"@acme/jobs"}"#,
            r#""plugin":"@acme/jobs","source":"https://example.com/jobs.tar.gz"}"#,
        );
        let connect = Scripted::new([Opened::Session(vec![
            Ok(Received::Frame(sourced)),
            Ok(Received::Frame(call)),
            Err(LinkFault::Closed("the server closed the link".to_owned())),
        ])]);
        let clock = Arc::new(FakeClock::new([]));
        let (link, recorded) = started(&connect, &clock);
        let events = after_pauses(&clock, 1, &recorded);
        link.stop();
        let [LinkEvent::Connected, LinkEvent::Skipped(sourced), update, LinkEvent::Lost(why)] =
            events.as_slice()
        else {
            panic!("{events:?}");
        };
        assert!(
            sourced.starts_with("plugin_update: unknown field `source`"),
            "{sourced}"
        );
        assert_eq!(
            *update,
            LinkEvent::PluginUpdate(PluginUpdateCall {
                id: "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:4".to_owned(),
                configuration: "媒体 builds".to_owned(),
                plugin: "@acme/ジョブ".to_owned(),
            }),
            "the link read on past the frame it passed over"
        );
        assert_eq!(why, "the server closed the link");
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

    /// A daemon error as a machine reports it: backticks, quotes and a name past ASCII.
    const ERROR: &str = "companion @acme/jobs: exited (\"媒体\" — status 1: `sync` refused)";

    /// The problems of the report frame `text`, as `(title, lines)`; `None` for another frame.
    fn reported(text: &str) -> Option<Vec<(String, Vec<String>)>> {
        let report: Report = serde_json::from_str(text).ok()?;
        Some(
            report
                .problems
                .into_iter()
                .map(|problem| (problem.what, problem.lines))
                .collect(),
        )
    }

    /// The problems of a report of each error of `errors`, newest first, as [`reported`] reads
    /// them.
    fn errors(errors: &[&str]) -> Vec<(String, Vec<String>)> {
        errors
            .iter()
            .map(|line| {
                (
                    "The daemon logged an error".to_owned(),
                    vec![(*line).to_owned()],
                )
            })
            .collect()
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

    /// Waits until `connect` was asked for its first open, and records `error` among `feed`'s
    /// problems while that open blocks.
    fn error_during_the_first_open(connect: &Scripted, feed: &Feed, error: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while connect.credentials.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the link never opened");
            thread::sleep(Duration::from_millis(5));
        }
        feed.problems().daemon_error(error);
    }

    #[test]
    fn a_problem_had_while_the_link_was_down_is_sent_on_open_and_each_change_once() {
        let connect = Scripted::new([Opened::Blocks(Duration::from_millis(300)), Opened::Quiet]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed]));
        let feed = Arc::new(Feed::new());
        let (link, _) = started_with(&connect, &clock, Arc::clone(&feed));
        error_during_the_first_open(&connect, &feed, ERROR);
        let sent = after_sends(&connect, 1);
        assert_eq!(
            (sent[0].0, reported(&sent[0].1)),
            (2, Some(errors(&[ERROR]))),
            "the problem had before the open is the first frame sent"
        );

        let other = "accept /run/afkd/sock: stopped (Too many open files)";
        feed.problems().daemon_error(other);
        let sent = after_sends(&connect, 2);
        assert_eq!(
            (sent[1].0, reported(&sent[1].1)),
            (2, Some(errors(&[other, ERROR]))),
            "a change is sent on the open link, the whole list"
        );
        // Nothing changes: nothing more is sent.
        thread::sleep(Duration::from_millis(200));
        assert_eq!(connect.sent().len(), 2, "{:?}", connect.sent());
        link.stop();
    }

    #[test]
    fn a_reopened_link_sends_the_problems_again() {
        let connect = Scripted::new([
            Opened::Blocks(Duration::from_millis(300)),
            Opened::Session(vec![
                Ok(Received::Quiet),
                Err(LinkFault::Closed("the server closed the link".to_owned())),
            ]),
            Opened::Quiet,
        ]);
        let clock = Arc::new(FakeClock::new([Tick::Elapsed; 2]));
        let feed = Arc::new(Feed::new());
        let (link, _) = started_with(&connect, &clock, Arc::clone(&feed));
        error_during_the_first_open(&connect, &feed, ERROR);
        let sent = after_sends(&connect, 2);
        link.stop();
        assert_eq!(
            sent.iter()
                .map(|(open, text)| (*open, reported(text)))
                .collect::<Vec<_>>(),
            [(2, Some(errors(&[ERROR]))), (3, Some(errors(&[ERROR])))],
            "each open sends the report once"
        );
    }

    /// A feed a machine started, placed in `develop` with its `builder.0`, and a reporter folding
    /// into it.
    fn develop_feed() -> (Arc<Feed>, FeedReporter) {
        let feed = Arc::new(Feed::new());
        feed.start("orbit");
        feed.place(
            &["develop".to_owned()],
            &["develop/builder.0".to_owned()],
            &BTreeMap::new(),
        );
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
        let sent = after_sends(&connect, 4);
        assert_eq!(
            (sent[0].0, sent[0].1.as_str()),
            (1, r#"{"problems":[]}"#),
            "the report goes first"
        );
        assert_eq!(
            builder_state(&sent[1].1).as_deref(),
            Some("idle"),
            "{sent:?}"
        );
        assert_eq!(
            sent[2].1, r#"{"plugins":{}}"#,
            "the plugins' versions follow the lines"
        );
        assert_eq!(
            sent[3].1, r#"{"capacities":{}}"#,
            "the queues' capacities close what an open sends"
        );

        reporter.run_started("develop/builder.0");
        reporter.run_ok("develop/builder.0", Duration::ZERO);
        let sent = after_sends(&connect, 6);
        link.stop();
        let states: Vec<Option<String>> = sent[4..]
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
        let sent = after_sends(&connect, 8);
        link.stop();
        assert_eq!(
            sent.iter()
                .map(|(open, text)| (*open, builder_state(text)))
                .collect::<Vec<_>>(),
            [
                (1, None),
                (1, Some("idle".to_owned())),
                (1, None),
                (1, None),
                (3, None),
                (3, Some("running".to_owned())),
                (3, None),
                (3, None),
            ],
            "each open sends its report, the lines as they are then, the plugins and the \
             capacities: {sent:?}"
        );
        assert!(
            sent[5].1.contains(r#""issue":{"id":"ENG-1718"}"#),
            "{}",
            sent[5].1
        );
        assert_eq!(
            (sent[2].1.as_str(), sent[6].1.as_str()),
            (r#"{"plugins":{}}"#, r#"{"plugins":{}}"#)
        );
        assert_eq!(
            (sent[3].1.as_str(), sent[7].1.as_str()),
            (r#"{"capacities":{}}"#, r#"{"capacities":{}}"#)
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
