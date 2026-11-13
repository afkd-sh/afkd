//! What a joined daemon tells its server besides its report: the line of every instance it runs,
//! as one whole [`Instances`] frame each time any line changes, and each of its runs' trace
//! events as a [`TraceFrame`]. The [`FeedReporter`] folds the runs' lifecycle into the lines, the
//! trace tap ([`tap_trace`]) hands the [`Feed`] each run's events, the
//! [`Machine`](super::Machine) says which configurations and services it runs, and the link sends
//! what is queued, the current lines first on each open. Frames are queued in order and never
//! merged, so a run shorter than the link's read tick still sends its start and its end.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use afkd_engine::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::payload::Item;
use afkd_engine::report::Reporter;
use afkd_engine::sync::StopToken;
use afkd_engine::trace::{TraceEvent as EngineTraceEvent, TraceSink};
use afkd_lang::Value;
use afkd_wire::cloud::{InstanceTrace, Instances, Issue, Line, LineState, TraceFrame};
use afkd_wire::convert::trace_event_to_wire;
use afkd_wire::status::now_ms;

use super::of_configuration;

/// The most frames a feed holds for the link; past it the oldest goes. A lines frame is whole, so
/// a later one makes up for a dropped one, and the trace is lossy by design.
const PENDING_FRAMES: usize = 4096;

/// The feed the daemon's trace tap hands every run's events to, once the daemon installs one.
static FEED: OnceLock<Arc<Feed>> = OnceLock::new();

/// Makes `feed` the one [`tap_trace`] hands every run's trace events to. The first install
/// holds for the process's life, as a daemon has one feed.
pub(crate) fn install(feed: &Arc<Feed>) {
    let _ = FEED.set(Arc::clone(feed));
}

/// Wraps `inner`, the trace sink of the service `service`, so the installed feed is handed each
/// event after `inner`, or returns `inner` unchanged when no feed is installed.
pub(crate) fn tap_trace(service: &str, inner: Arc<dyn TraceSink>) -> Arc<dyn TraceSink> {
    match FEED.get() {
        Some(feed) => Arc::new(FeedTraceSink {
            service: service.to_owned(),
            inner,
            feed: Arc::clone(feed),
        }),
        None => inner,
    }
}

/// The trace tap: forwards each event to `inner` first, so the run's own record is unchanged,
/// then hands it to the feed.
struct FeedTraceSink {
    service: String,
    inner: Arc<dyn TraceSink>,
    feed: Arc<Feed>,
}

impl TraceSink for FeedTraceSink {
    fn emit(&self, ev: EngineTraceEvent) {
        // Copy the event only for a service the machine runs: a daemon on its own files copies
        // none.
        match self.feed.place_of(&self.service) {
            Some(place) => {
                self.inner.emit(ev.clone());
                self.feed.trace(place, ev);
            }
            None => self.inner.emit(ev),
        }
    }
}

/// One service's place in the feed: its line, the run in flight, and whether it is armed.
#[derive(Debug, Clone)]
struct Entry {
    /// The line as the frame carries it.
    line: Line,
    /// The run in flight, its start and its issue, while there is one: what a wait inside it
    /// comes back to.
    run: Option<(u64, Option<Issue>)>,
    /// Whether the service is armed: one the last reload did not load, an `instances auto` copy,
    /// is listed only while it is.
    armed: bool,
}

/// What a feed holds, under its one lock.
#[derive(Debug, Default)]
struct State {
    /// Whether a machine is joined: a daemon on its own files tells no server anything.
    on: bool,
    /// The configurations the machine runs, by name.
    configurations: BTreeSet<String>,
    /// The services the machine's last reload loaded, and those still finishing a run after it.
    roster: BTreeSet<String>,
    /// Each service heard of since the machine joined, by its name on the machine.
    entries: BTreeMap<String, Entry>,
    /// The frames the link has still to send, oldest first.
    pending: VecDeque<String>,
    /// The last lines frame: what a link sends as it opens, and what an unchanged one is not
    /// queued again after.
    lines: String,
    /// The service whose run start queued the newest pending frame, and that frame, which the
    /// item its run claimed takes the place of while it is still pending.
    starting: Option<(String, String)>,
}

impl State {
    /// The lines frame of the services the machine runs: each one the last reload loaded or
    /// still finishing a run, and each armed one beside them, under its configuration.
    fn frame(&self) -> String {
        let mut instances: BTreeMap<String, BTreeMap<String, Line>> = BTreeMap::new();
        for (service, entry) in &self.entries {
            if !entry.armed && !self.roster.contains(service) {
                continue;
            }
            let Some((configuration, instance)) = self.place_of(service) else {
                continue;
            };
            instances
                .entry(configuration.to_owned())
                .or_default()
                .insert(instance.to_owned(), entry.line.clone());
        }
        serde_json::to_string(&Instances { instances }).unwrap_or_default()
    }

    /// Where `service` is among what the machine runs: the configuration it is of and its name
    /// under it, `None` for a service of no configuration the machine runs.
    fn place_of<'a>(&self, service: &'a str) -> Option<(&str, &'a str)> {
        let configuration = self
            .configurations
            .iter()
            .find(|configuration| of_configuration(service, configuration))?;
        Some((configuration, &service[configuration.len() + 1..]))
    }

    /// Queues `frame` for the link. Past [`PENDING_FRAMES`] the oldest frame goes, unless it is
    /// the newest lines frame, which no later frame makes up for until a line changes again:
    /// then the oldest after it goes.
    fn push(&mut self, frame: String) {
        self.starting = None;
        self.pending.push_back(frame);
        if self.pending.len() > PENDING_FRAMES {
            let oldest = usize::from(self.pending.front() == Some(&self.lines));
            self.pending.remove(oldest);
        }
    }

    /// Queues the lines frame when it differs from the last one, and returns it when it did.
    fn push_lines(&mut self) -> Option<String> {
        let frame = self.frame();
        if frame == self.lines {
            return None;
        }
        self.lines.clone_from(&frame);
        self.push(frame.clone());
        Some(frame)
    }
}

/// What a joined daemon tells its server besides its report, shared by the reporter that folds
/// the runs' lifecycle, the trace tap, the machine and the link. It tells nothing until a machine
/// [`start`](Self::start)s it.
pub(crate) struct Feed {
    state: Mutex<State>,
    /// The time a line's `since_ms` is stamped with (epoch ms).
    now: Box<dyn Fn() -> u64 + Send + Sync>,
}

// The pending frames hold the runs' command lines; their count says enough.
impl std::fmt::Debug for Feed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        f.debug_struct("Feed")
            .field("on", &state.on)
            .field("configurations", &state.configurations)
            .field("entries", &state.entries.len())
            .field("pending", &state.pending.len())
            .finish_non_exhaustive()
    }
}

impl Feed {
    /// A feed stamped by the system clock.
    pub(crate) fn new() -> Self {
        Self::stamped_by(now_ms)
    }

    /// A feed stamped by `now`.
    fn stamped_by(now: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        Self {
            state: Mutex::new(State::default()),
            now: Box::new(now),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A machine joined: it runs nothing yet, and every service is heard of from now on.
    pub(crate) fn start(&self) {
        let mut state = self.state();
        *state = State {
            on: true,
            ..State::default()
        };
        state.lines = state.frame();
    }

    /// The machine left: it tells nothing more, and nothing it queued is sent.
    pub(crate) fn stop(&self) {
        *self.state() = State::default();
    }

    /// Takes the machine's word on what it runs: `configurations`, and `services`, the ones its
    /// last reload loaded and those still finishing a run after it. Each new one is listed idle
    /// from now, one neither listed nor armed is forgotten, and the lines frame is queued when it
    /// changed.
    pub(crate) fn place<'a>(
        &self,
        configurations: &[String],
        services: impl IntoIterator<Item = &'a String>,
    ) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on {
            return;
        }
        state.configurations = configurations.iter().cloned().collect();
        state.roster = services.into_iter().cloned().collect();
        for service in state.roster.clone() {
            state.entries.entry(service).or_insert_with(|| idle(now));
        }
        let State {
            entries, roster, ..
        } = &mut *state;
        entries.retain(|service, entry| entry.armed || roster.contains(service));
        state.push_lines();
    }

    /// The frames a link sends as it opens, after its report: the current lines frame, while a
    /// machine is joined. What was queued before is not sent: the lines frame holds it.
    pub(crate) fn opened(&self) -> Vec<String> {
        let mut state = self.state();
        state.pending.clear();
        state.starting = None;
        if state.on {
            vec![state.lines.clone()]
        } else {
            Vec::new()
        }
    }

    /// The frames queued since the link last took them, oldest first.
    pub(crate) fn pending(&self) -> Vec<String> {
        self.state().pending.drain(..).collect()
    }

    /// Where `service` is among what the machine runs, its configuration and its name under it,
    /// `None` while no machine is joined or for a service of no configuration it runs.
    fn place_of(&self, service: &str) -> Option<(String, String)> {
        let state = self.state();
        if !state.on {
            return None;
        }
        state
            .place_of(service)
            .map(|(configuration, instance)| (configuration.to_owned(), instance.to_owned()))
    }

    /// Queues `event`, a trace event of a run of the instance `instance` of `configuration`.
    fn trace(&self, (configuration, instance): (String, String), event: EngineTraceEvent) {
        let frame = TraceFrame {
            trace: InstanceTrace {
                configuration,
                instance,
                event: trace_event_to_wire(event),
            },
        };
        if let Ok(text) = serde_json::to_string(&frame) {
            self.state().push(text);
        }
    }

    /// Changes `service`'s entry with `change`, handed the time, and queues the lines frame when
    /// it changed. Nothing is heard of while no machine is joined.
    fn change(&self, service: &str, change: impl FnOnce(&mut Entry, u64)) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on {
            return;
        }
        change(
            state
                .entries
                .entry(service.to_owned())
                .or_insert_with(|| idle(now)),
            now,
        );
        state.push_lines();
    }

    fn armed(&self, service: &str, armed: bool) {
        self.change(service, |entry, now| {
            entry.armed = armed;
            if !armed {
                end(entry, now);
            }
        });
        if !armed {
            // Forget a copy no reload loaded: its line left the frame with its stop.
            let mut state = self.state();
            if !state.roster.contains(service) {
                state.entries.remove(service);
            }
        }
    }

    fn run_started(&self, service: &str) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on {
            return;
        }
        let entry = state
            .entries
            .entry(service.to_owned())
            .or_insert_with(|| idle(now));
        entry.run = Some((now, None));
        entry.line = Line {
            state: LineState::Running,
            queue: None,
            issue: None,
            since_ms: now,
        };
        if let Some(frame) = state.push_lines() {
            state.starting = Some((service.to_owned(), frame));
        }
    }

    fn run_item(&self, service: &str, item: &Item) {
        let issue = issue_of(item);
        let mut state = self.state();
        let starting = state.starting.take();
        let Some(entry) = state.entries.get_mut(service) else {
            return;
        };
        if let Some((_, held)) = &mut entry.run {
            *held = Some(issue.clone());
        }
        if entry.line.state == LineState::Running {
            entry.line.issue = Some(issue);
        }
        let frame = state.frame();
        if frame == state.lines {
            return;
        }
        // Send the start and its issue as one frame while the start's is still pending.
        if let Some((starting, start)) = starting {
            if starting == service && state.pending.back() == Some(&start) {
                state.pending.pop_back();
            }
        }
        state.lines.clone_from(&frame);
        state.push(frame);
    }

    fn waiting(&self, service: &str, queue: &str, in_run: bool) {
        let queue = lane_under(service, queue);
        self.change(service, |entry, now| {
            let issue = match &entry.run {
                Some((_, issue)) if in_run => issue.clone(),
                _ => None,
            };
            entry.line = Line {
                state: LineState::Waiting,
                queue: Some(queue),
                issue,
                since_ms: now,
            };
        });
    }

    fn run_queue_entered(&self, service: &str) {
        self.change(service, |entry, _| {
            if let Some((since_ms, issue)) = &entry.run {
                entry.line = Line {
                    state: LineState::Running,
                    queue: None,
                    issue: issue.clone(),
                    since_ms: *since_ms,
                };
            }
        });
    }

    fn check_started(&self, service: &str) {
        self.change(service, |entry, now| {
            if entry.run.is_none() && entry.line.state == LineState::Waiting {
                entry.line = idle(now).line;
            }
        });
    }

    fn run_ended(&self, service: &str) {
        self.change(service, end);
    }
}

/// An entry of a service that idles from `now`, not armed.
fn idle(now: u64) -> Entry {
    Entry {
        line: Line {
            state: LineState::Idle,
            queue: None,
            issue: None,
            since_ms: now,
        },
        run: None,
        armed: false,
    }
}

/// Ends `entry`'s run or wait at `now`: it idles from then. One idle already keeps its time.
fn end(entry: &mut Entry, now: u64) {
    entry.run = None;
    if entry.line.state != LineState::Idle {
        entry.line = idle(now).line;
    }
}

/// The issue a run works on: the item's id, and its `title` field when the plugin sent one.
fn issue_of(item: &Item) -> Issue {
    let title = match item.fields.get("title") {
        Some(Some(Value::Str(title))) => Some(title.clone()),
        _ => None,
    };
    Issue {
        id: item.id.clone(),
        title,
    }
}

/// The lane `lane`, as the machine names it, as the configuration of `service` writes it: without
/// the `<configuration>/` both their names start with.
fn lane_under(service: &str, lane: &str) -> String {
    service
        .split_once('/')
        .and_then(|(configuration, _)| lane.strip_prefix(configuration)?.strip_prefix('/'))
        .unwrap_or(lane)
        .to_owned()
}

/// A [`Reporter`] that forwards every call to `inner`, then folds the run lifecycle into its
/// feed's lines: a run's start, the item it claimed, its waits for a queue and its end, and a
/// service's arming, stop and crash. `afkd status` folds the same calls, and the line differs
/// from its row on purpose in three ways, each pinned by
/// `tests::a_line_tells_what_afkd_status_tells_of_each_instance`: a line has no `checking`,
/// `starting`, `stopping`, `stopped` or `crashed` and reads each as `idle`; a line names a queue
/// as its configuration writes it; and a copy no reload loaded leaves the lines at its crash,
/// where the pool drops its row a moment later.
pub(crate) struct FeedReporter {
    inner: Arc<dyn Reporter>,
    feed: Arc<Feed>,
}

impl std::fmt::Debug for FeedReporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedReporter")
            .field("feed", &self.feed)
            .finish_non_exhaustive()
    }
}

impl FeedReporter {
    /// Decorates `inner`, folding into `feed`.
    pub(crate) fn new(inner: Arc<dyn Reporter>, feed: Arc<Feed>) -> Self {
        Self { inner, feed }
    }
}

impl Reporter for FeedReporter {
    fn service_armed(&self, service: &str) {
        self.inner.service_armed(service);
        self.feed.armed(service, true);
    }

    fn service_paused(&self, service: &str, paused: bool) {
        self.inner.service_paused(service, paused);
        self.feed.armed(service, !paused);
    }

    fn service_stopping(&self, service: &str) {
        self.inner.service_stopping(service);
    }

    fn run_started(&self, service: &str) {
        self.inner.run_started(service);
        self.feed.run_started(service);
    }

    fn run_item(&self, service: &str, item: &Item) {
        self.inner.run_item(service, item);
        self.feed.run_item(service, item);
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.inner.step_entered(service, breadcrumb);
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        self.inner.run_ok(service, elapsed);
        self.feed.run_ended(service);
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.inner.run_failed(service, reason, elapsed);
        self.feed.run_ended(service);
    }

    fn agent_finished(
        &self,
        service: &str,
        turns: Option<u32>,
        tokens: Option<u64>,
        cost: Option<f64>,
    ) {
        self.inner.agent_finished(service, turns, tokens, cost);
    }

    fn service_error(&self, service: &str, reason: &str) {
        self.inner.service_error(service, reason);
    }

    fn service_crashed(&self, service: &str, reason: &str) {
        self.inner.service_crashed(service, reason);
        // A crashed service runs nothing more until it is armed again, which says so.
        self.feed.armed(service, false);
    }

    fn service_abandoned(&self, service: &str, reason: &str) {
        self.inner.service_abandoned(service, reason);
        self.feed.armed(service, false);
    }

    fn quit_requested(&self, service: &str) -> Result<(), String> {
        self.inner.quit_requested(service)
    }

    fn reload_requested(&self, service: &str) -> Result<(), String> {
        self.inner.reload_requested(service)
    }

    fn queue_capacity_requested(&self, service: &str, queue: &str, capacity: usize) {
        self.inner
            .queue_capacity_requested(service, queue, capacity);
    }

    fn read_line(&self, service: &str, prompt: &str, stop: &StopToken) -> Option<String> {
        self.inner.read_line(service, prompt, stop)
    }

    fn daemon_call(
        &self,
        service: &str,
        target: DaemonTarget<'_>,
        request: &DaemonRequest,
        stop: &StopToken,
    ) -> DaemonReply {
        self.inner.daemon_call(service, target, request, stop)
    }

    fn draining(&self) {
        self.inner.draining();
    }

    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        self.inner.service_next_run(service, remaining);
    }

    fn queue_waiting(&self, service: &str, queue: &str) {
        self.inner.queue_waiting(service, queue);
        self.feed.waiting(service, queue, false);
    }

    fn queue_waiting_to_poll(&self, service: &str, queue: &str) {
        self.inner.queue_waiting_to_poll(service, queue);
        self.feed.waiting(service, queue, false);
    }

    fn run_queue_waiting(&self, service: &str, queue: &str) {
        self.inner.run_queue_waiting(service, queue);
        self.feed.waiting(service, queue, true);
    }

    fn run_queue_entered(&self, service: &str) {
        self.inner.run_queue_entered(service);
        self.feed.run_queue_entered(service);
    }

    fn check_started(&self, service: &str) {
        self.inner.check_started(service);
        self.feed.check_started(service);
    }

    fn check_finished(&self, service: &str) {
        self.inner.check_finished(service);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use afkd_engine::logclock::StampTime;
    use afkd_engine::testutil::RecordingReporter;
    use afkd_engine::trace::{NodeKind, NodeStatus, TraceNode};
    use serde_json::{json, Value as Json};

    use super::*;

    /// The title of the issue the tests' runs claim: two lines, quotes and wide glyphs.
    const TITLE: &str = "A machine's runs go over its link\nand ジョブ \"quoted\"";

    /// A feed whose clock reads 1000, 2000, 3000 and on, one step for each stamp it takes,
    /// started and placed in `develop` with `builder.0` and `triage`, the frame that placing
    /// queued taken, and a reporter folding into it over `inner`.
    fn develop(inner: Arc<dyn Reporter>) -> (Arc<Feed>, FeedReporter) {
        let clock = AtomicU64::new(0);
        let feed = Arc::new(Feed::stamped_by(move || {
            clock.fetch_add(1000, Ordering::SeqCst) + 1000
        }));
        feed.start();
        feed.place(
            &names(&["develop"]),
            &names(&["develop/builder.0", "develop/triage"]),
        );
        assert_eq!(
            taken(&feed),
            [json!({"instances": {"develop": {
                "builder.0": {"state": "idle", "since_ms": 1000},
                "triage": {"state": "idle", "since_ms": 1000},
            }}})],
            "placing lists what the machine loaded, idle"
        );
        let reporter = FeedReporter::new(inner, Arc::clone(&feed));
        (feed, reporter)
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// The frames the feed queued since they were last taken, each parsed.
    fn taken(feed: &Feed) -> Vec<Json> {
        feed.pending()
            .iter()
            .map(|text| serde_json::from_str(text).expect("a frame is JSON"))
            .collect()
    }

    /// The item a tracker hands over: an issue with the title given, or with no title field.
    fn item(id: &str, title: Option<&str>) -> Item {
        let mut item = Item::new(id, format!("linear:{id}"));
        if let Some(title) = title {
            item.fields
                .insert("title".to_owned(), Some(Value::Str(title.to_owned())));
        }
        item
    }

    fn noop() -> Arc<dyn Reporter> {
        Arc::new(afkd_engine::report::NoopReporter)
    }

    /// Emits `event` of a run of `service` through the trace tap a service's build installs.
    fn trace(feed: &Arc<Feed>, service: &str, event: EngineTraceEvent) {
        let tap = FeedTraceSink {
            service: service.to_owned(),
            inner: Arc::new(afkd_engine::trace::NoopTraceSink),
            feed: Arc::clone(feed),
        };
        tap.emit(event);
    }

    #[test]
    fn a_runs_start_its_issue_its_wait_and_its_end_each_queue_one_frame_in_order() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        reporter.run_item("develop/builder.0", &item("ENG-1718", Some(TITLE)));
        reporter.run_queue_waiting("develop/builder.0", "develop/heavy");
        reporter.run_queue_entered("develop/builder.0");
        reporter.run_ok("develop/builder.0", Duration::from_secs(3));
        let triage = json!({"state": "idle", "since_ms": 1000});
        let issue = json!({"id": "ENG-1718", "title": TITLE});
        assert_eq!(
            taken(&feed),
            [
                // The start and its issue are one frame.
                json!({"instances": {"develop": {
                    "builder.0": {"state": "running", "issue": issue, "since_ms": 2000},
                    "triage": triage,
                }}}),
                // A wait inside the run keeps its issue, and names the queue as the
                // configuration writes it.
                json!({"instances": {"develop": {
                    "builder.0": {"state": "waiting", "queue": "heavy", "issue": issue, "since_ms": 3000},
                    "triage": triage,
                }}}),
                // Back from the wait, it runs since the run's start.
                json!({"instances": {"develop": {
                    "builder.0": {"state": "running", "issue": issue, "since_ms": 2000},
                    "triage": triage,
                }}}),
                json!({"instances": {"develop": {
                    "builder.0": {"state": "idle", "since_ms": 5000},
                    "triage": triage,
                }}}),
            ]
        );
    }

    #[test]
    fn a_start_the_link_took_already_is_followed_by_its_issue_and_a_handle_without_a_title_names_none(
    ) {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        let started = taken(&feed);
        assert_eq!(
            started[0]["instances"]["develop"]["builder.0"],
            json!({"state": "running", "since_ms": 2000}),
            "the link took the start before its issue came"
        );
        reporter.run_item("develop/builder.0", &item("kanban:7", None));
        assert_eq!(
            taken(&feed)[0]["instances"]["develop"]["builder.0"],
            json!({"state": "running", "issue": {"id": "kanban:7"}, "since_ms": 2000}),
        );
    }

    #[test]
    fn a_wait_at_the_door_has_no_issue_and_a_poll_ends_the_wait_before_it() {
        let (feed, reporter) = develop(noop());
        reporter.queue_waiting("develop/triage", "develop/重い");
        reporter.run_started("develop/triage");
        reporter.run_failed("develop/triage", "boom — 失败", Duration::ZERO);
        reporter.queue_waiting_to_poll("develop/triage", "develop/重い");
        reporter.check_started("develop/triage");
        let lines: Vec<Json> = taken(&feed)
            .into_iter()
            .map(|frame| frame["instances"]["develop"]["triage"].clone())
            .collect();
        assert_eq!(
            lines,
            [
                json!({"state": "waiting", "queue": "重い", "since_ms": 2000}),
                json!({"state": "running", "since_ms": 3000}),
                json!({"state": "idle", "since_ms": 4000}),
                json!({"state": "waiting", "queue": "重い", "since_ms": 5000}),
                json!({"state": "idle", "since_ms": 6000}),
            ]
        );
    }

    #[test]
    fn a_frame_lists_what_the_machine_runs_and_an_armed_copy_until_it_stops() {
        let (feed, reporter) = develop(noop());
        // A service of a configuration the machine does not run is not listed, nor its trace.
        reporter.run_started("ops/builder");
        assert_eq!(taken(&feed), Vec::<Json>::new());
        trace(&feed, "ops/builder", opened("echo ops"));
        assert_eq!(taken(&feed), Vec::<Json>::new());
        // A call that changes no line queues nothing.
        reporter.service_next_run("develop/triage", Some(Duration::from_secs(5)));
        reporter.step_entered("develop/triage", "claim");
        assert_eq!(taken(&feed), Vec::<Json>::new());

        // An `instances auto` copy armed is listed until it stops.
        reporter.service_armed("develop/bosse.1");
        assert_eq!(
            taken(&feed)[0]["instances"]["develop"]["bosse.1"],
            json!({"state": "idle", "since_ms": 3000})
        );
        reporter.service_paused("develop/bosse.1", true);
        let frames = taken(&feed);
        assert_eq!(frames.len(), 1, "{frames:?}");
        assert!(
            frames[0]["instances"]["develop"].get("bosse.1").is_none(),
            "{frames:?}"
        );

        // A reload that drops `triage` and keeps `builder.0` lists the two it names; a stopped
        // one it loaded stays listed, idle.
        reporter.run_started("develop/builder.0");
        reporter.service_paused("develop/builder.0", true);
        taken(&feed);
        feed.place(
            &names(&["develop", "ops"]),
            &names(&["develop/builder.0", "ops/builder"]),
        );
        assert_eq!(
            taken(&feed),
            [json!({"instances": {
                "develop": {"builder.0": {"state": "idle", "since_ms": 6000}},
                "ops": {"builder": {"state": "running", "since_ms": 2000}},
            }})],
            "ops/builder ran since before ops was placed"
        );
        // The same word again queues nothing.
        feed.place(
            &names(&["develop", "ops"]),
            &names(&["develop/builder.0", "ops/builder"]),
        );
        assert_eq!(taken(&feed), Vec::<Json>::new());
    }

    /// An event opening a `$` line's node labelled `label`.
    fn opened(label: &str) -> EngineTraceEvent {
        EngineTraceEvent::Opened {
            node: TraceNode {
                id: 3,
                parent: Some(1),
                kind: NodeKind::Cmd,
                label: label.to_owned(),
                detail: "ジョブ".to_owned(),
            },
            at: StampTime {
                year: 2026,
                month: 11,
                day: 13,
                hour: 14,
                minute: 5,
                second: 9,
                millis: 42,
            },
        }
    }

    #[test]
    fn a_trace_event_is_queued_under_its_instance_in_order_and_the_queue_is_bounded() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        trace(
            &feed,
            "develop/builder.0",
            opened("sh -c \"echo 監視 >> ticks\""),
        );
        trace(
            &feed,
            "develop/builder.0",
            EngineTraceEvent::Closed {
                id: 3,
                status: NodeStatus::Ok,
                elapsed_ms: 120,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            },
        );
        let frames = taken(&feed);
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert_eq!(
            frames[0]["instances"]["develop"]["builder.0"]["state"],
            "running"
        );
        assert_eq!(
            frames[1],
            json!({"trace": {"configuration": "develop", "instance": "builder.0", "event": {
                "op": "opened",
                "node": {"id": 3, "parent": 1, "kind": "cmd", "label": "sh -c \"echo 監視 >> ticks\"", "detail": "ジョブ"},
                "at": {"year": 2026, "month": 11, "day": 13, "hour": 14, "minute": 5, "second": 9, "millis": 42},
            }}})
        );
        assert_eq!(
            frames[2],
            json!({"trace": {"configuration": "develop", "instance": "builder.0", "event": {
                "op": "closed", "id": 3, "status": "ok", "elapsed_ms": 120,
            }}})
        );

        for n in 0..PENDING_FRAMES + 10 {
            trace(&feed, "develop/triage", opened(&format!("step {n}")));
        }
        let held = feed.pending();
        assert_eq!(held.len(), PENDING_FRAMES, "the oldest went");
        assert!(held[0].contains("\"step 10\""), "{}", held[0]);

        // The newest lines frame stays queued however many trace frames follow it.
        reporter.run_ok("develop/builder.0", Duration::ZERO);
        for n in 0..PENDING_FRAMES + 10 {
            trace(&feed, "develop/triage", opened(&format!("step {n}")));
        }
        let held = feed.pending();
        assert_eq!(held.len(), PENDING_FRAMES);
        let first: Json = serde_json::from_str(&held[0]).unwrap();
        assert_eq!(
            first["instances"]["develop"]["builder.0"]["state"], "idle",
            "{first}"
        );
        assert!(held[1].contains("\"step 11\""), "{}", held[1]);
    }

    #[test]
    fn an_open_sends_the_current_lines_alone_and_a_feed_no_machine_started_tells_nothing() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/triage");
        trace(&feed, "develop/triage", opened("echo before the open"));
        let first = feed.opened();
        assert_eq!(first.len(), 1, "{first:?}");
        let lines: Json = serde_json::from_str(&first[0]).unwrap();
        assert_eq!(lines["instances"]["develop"]["triage"]["state"], "running");
        assert_eq!(
            feed.pending(),
            Vec::<String>::new(),
            "the open took the place of the queue"
        );

        feed.stop();
        reporter.run_ok("develop/triage", Duration::ZERO);
        trace(&feed, "develop/triage", opened("echo after the leave"));
        assert_eq!(feed.opened(), Vec::<String>::new());
        assert_eq!(feed.pending(), Vec::<String>::new());
        let fresh = Feed::new();
        fresh.place(&names(&["develop"]), &names(&["develop/triage"]));
        assert_eq!(
            fresh.opened(),
            Vec::<String>::new(),
            "no machine started it"
        );
    }

    #[test]
    fn every_call_reaches_the_reporter_it_decorates() {
        let recorder = RecordingReporter::shared();
        let (_feed, reporter) = develop(Arc::clone(&recorder) as Arc<dyn Reporter>);
        reporter.service_armed("develop/triage");
        reporter.queue_waiting("develop/triage", "develop/heavy");
        reporter.queue_waiting_to_poll("develop/triage", "develop/heavy");
        reporter.check_started("develop/triage");
        reporter.check_finished("develop/triage");
        reporter.run_started("develop/triage");
        reporter.run_queue_waiting("develop/triage", "develop/heavy");
        reporter.run_queue_entered("develop/triage");
        reporter.step_entered("develop/triage", "claim");
        reporter.run_ok("develop/triage", Duration::ZERO);
        reporter.run_failed("develop/triage", "boom", Duration::ZERO);
        reporter.service_error("develop/triage", "board unreachable");
        reporter.service_crashed("develop/triage", "init failed");
        reporter.service_paused("develop/triage", true);
        assert_eq!(
            recorder.snapshot(),
            [
                "armed:develop/triage",
                "queued:develop/triage:develop/heavy",
                "queued_to_poll:develop/triage:develop/heavy",
                "checking:develop/triage",
                "check_done:develop/triage",
                "run_started:develop/triage",
                "run_queued:develop/triage:develop/heavy",
                "run_queue_entered:develop/triage",
                "step:develop/triage:claim",
                "run_ok:develop/triage",
                "run_failed:develop/triage:boom",
                "service_error:develop/triage:board unreachable",
                "crashed:develop/triage:init failed",
                "paused:develop/triage:true",
            ]
        );

        let items = Arc::new(RecordingReporter::new().recording_items());
        let (_feed, reporter) = develop(Arc::clone(&items) as Arc<dyn Reporter>);
        reporter.run_item("develop/triage", &item("ENG-1718", Some(TITLE)));
        assert_eq!(items.snapshot(), ["run_item:develop/triage:ENG-1718"]);
    }

    #[test]
    fn a_crashed_copy_leaves_the_lines_and_a_crashed_service_the_reload_loaded_idles_in_them() {
        let (feed, reporter) = develop(noop());
        reporter.service_armed("develop/bosse.1");
        reporter.run_started("develop/bosse.1");
        reporter.run_started("develop/triage");
        taken(&feed);
        // The drive's fault, then the join's, as the supervisor reports a crash.
        for _ in 0..2 {
            reporter.service_crashed("develop/bosse.1", "trigger loop faulted");
            reporter.service_crashed("develop/triage", "init failed — 失败");
        }
        let lines: Json = serde_json::from_str(&feed.opened()[0]).unwrap();
        assert_eq!(
            lines,
            json!({"instances": {"develop": {
                "builder.0": {"state": "idle", "since_ms": 1000},
                "triage": {"state": "idle", "since_ms": 6000},
            }}}),
            "bosse.1 is gone, and triage idles from its crash"
        );
        // Armed again, it is listed again.
        reporter.service_armed("develop/bosse.1");
        let lines: Json = serde_json::from_str(&feed.opened()[0]).unwrap();
        assert_eq!(
            lines["instances"]["develop"]["bosse.1"]["state"], "idle",
            "{lines}"
        );
    }

    /// `afkd status`'s row of each of `develop`'s services, by its name under `develop`: its
    /// state, its breadcrumb and its run's start.
    fn status_rows(status: &crate::status::StatusHandle) -> BTreeMap<String, (String, Json, Json)> {
        let document: Json = serde_json::from_str(&status.compact_json()).unwrap();
        document["services"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| {
                let name = row["name"].as_str()?.strip_prefix("develop/")?;
                let state = row["state"].as_str()?.to_owned();
                Some((
                    name.to_owned(),
                    (
                        state,
                        row["breadcrumb"].clone(),
                        row["run_started_ms"].clone(),
                    ),
                ))
            })
            .collect()
    }

    #[test]
    fn a_line_tells_what_afkd_status_tells_of_each_instance() {
        let home = tempfile::tempdir().unwrap();
        let services = names(&["develop/builder.0", "develop/triage"]);
        let status = Arc::new(crate::status::StatusHandle::new(
            home.path().join("status.json"),
            std::path::Path::new("/h/.config/afkd/daemon.afkd"),
            &services,
        ));
        let headless = Arc::new(crate::headless::HeadlessReporter::new(
            Arc::new(crate::headless::InterruptInbox::new()),
            Arc::new(afkd_system::SignalListener::install().expect("install")),
            Arc::new(crate::DaemonLog::disabled()),
            Arc::new(crate::headless::NoDialer),
        ));
        headless.set_status(Arc::clone(&status));
        // The feed stamps lines by the system clock, as `afkd status` does.
        let feed = Arc::new(Feed::new());
        feed.start();
        feed.place(&names(&["develop"]), &services);
        let reporter = FeedReporter::new(
            Arc::clone(&headless) as Arc<dyn Reporter>,
            Arc::clone(&feed),
        );

        // After each step every line agrees with its status row: the same instances, `running`
        // where the row is `busy` and since its run's start (the two stamp a moment apart),
        // `waiting` where it is `queued` for the same lane, which the line names as the
        // configuration writes it, and `idle` for every other state, since a line tells only
        // whether a run is in flight or waits.
        let agree = |step: &str| {
            let lines: Json = serde_json::from_str(&feed.opened()[0]).unwrap();
            let lines = lines["instances"]["develop"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            let rows = status_rows(&status);
            assert_eq!(
                lines.keys().collect::<Vec<_>>(),
                rows.keys().collect::<Vec<_>>(),
                "{step}: the same instances"
            );
            for (instance, (state, breadcrumb, started)) in &rows {
                let line = &lines[instance];
                match state.as_str() {
                    "busy" => {
                        assert_eq!(line["state"], "running", "{step}: {instance} {line}");
                        let since = line["since_ms"].as_u64().unwrap();
                        let started = started.as_u64().unwrap();
                        assert!(since.abs_diff(started) < 1000, "{step}: {instance} {line}");
                    }
                    "queued" => {
                        assert_eq!(line["state"], "waiting", "{step}: {instance} {line}");
                        let waited_for =
                            format!("queue develop/{}", line["queue"].as_str().unwrap());
                        assert_eq!(
                            breadcrumb.as_str(),
                            Some(waited_for.as_str()),
                            "{step}: {instance}"
                        );
                    }
                    _ => assert_eq!(
                        line["state"], "idle",
                        "{step}: {instance} is {state}: {line}"
                    ),
                }
            }
        };

        agree("loaded");
        reporter.service_armed("develop/builder.0");
        reporter.service_armed("develop/triage");
        agree("armed");
        reporter.queue_waiting("develop/builder.0", "develop/heavy");
        agree("a wait at the door");
        reporter.run_started("develop/builder.0");
        reporter.run_item("develop/builder.0", &item("ENG-1718", Some(TITLE)));
        agree("a tracker's run");
        reporter.run_queue_waiting("develop/builder.0", "develop/重い");
        agree("a wait inside the run");
        reporter.run_queue_entered("develop/builder.0");
        agree("back from the wait");
        reporter.run_ok("develop/builder.0", Duration::from_secs(4));
        agree("the run's end");
        reporter.queue_waiting_to_poll("develop/triage", "develop/heavy");
        agree("a wait before a poll");
        reporter.check_started("develop/triage");
        agree("the poll");
        reporter.check_finished("develop/triage");
        agree("the poll's end");

        // An `instances auto` copy armed is an instance of both, until it crashes: the line
        // leaves the lines at the crash, the row stays `crashed` until the pool drops it.
        headless.seed_status("develop/bosse.1");
        reporter.service_armed("develop/bosse.1");
        agree("a copy armed");
        reporter.service_crashed("develop/bosse.1", "trigger loop faulted");
        let rows = status_rows(&status);
        assert_eq!(rows["bosse.1"].0, "crashed");
        let lines: Json = serde_json::from_str(&feed.opened()[0]).unwrap();
        assert!(
            lines["instances"]["develop"].get("bosse.1").is_none(),
            "{lines}"
        );
        reporter.service_crashed("develop/bosse.1", "trigger loop faulted");
        headless.drop_status("develop/bosse.1");
        agree("the copy dropped");

        // A stop reads `stopped` on the row and `idle` on the line.
        reporter.service_paused("develop/triage", true);
        agree("a stop");
    }
}
