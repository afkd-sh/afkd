//! What a joined daemon tells its server besides its report: the line of every instance it runs, as
//! one whole [`Instances`] frame each time any line changes, each of its runs' trace events as a
//! [`TraceFrame`], the version of each plugin its configurations import as one whole
//! [`PluginsFrame`] each time one changes, the capacity each of their queues admits as one whole
//! [`CapacitiesFrame`] each time one changes, and its [`AnswerFrame`] to each call to start, stop
//! or restart a service, to set a queue's capacity or to update a plugin. The [`FeedReporter`]
//! folds the runs' lifecycle into the lines, the trace tap ([`tap_trace`]) hands the [`Feed`] each
//! run's events, the [`Machine`](super::Machine) says which configurations and services it runs
//! and which plugins they import, and answers each call, and the link sends what is queued, the
//! current lines first on each open. Frames are queued in order and never merged, so a run shorter
//! than the link's read tick still sends its start and its end.
//!
//! The feed also folds each run's events into the steps still open in it, after the rules
//! `afkd top`'s run tree reconciles a lost event by. A link that opens mid-run, after a drop or as
//! the server restarts, is sent each run's open steps right after the lines, so the server knows
//! where every run is without the events it missed.
//!
//! It holds the machine's [`Problems`] too, the list its report sends: the reporter records each
//! failed run and each crash of a service the machine runs there, with the end of the run's output
//! the log tap ([`tap_log`]) kept, and clears it at the instance's next run that ends ok.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use afkd_engine::daemoncall::{DaemonReply, DaemonRequest, DaemonTarget};
use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::logtext::sanitize_console_bytes;
use afkd_engine::payload::Item;
use afkd_engine::report::Reporter;
use afkd_engine::sync::StopToken;
use afkd_engine::trace::{TraceEvent as EngineTraceEvent, TraceSink};
use afkd_lang::Value;
use afkd_wire::cloud::{
    AnswerFrame, CapacitiesFrame, InstanceTrace, Instances, Issue, Line, LineState, PluginsFrame,
    TraceFrame,
};
use afkd_wire::convert::trace_event_to_wire;
use afkd_wire::proto::TraceEvent;
use afkd_wire::status::now_ms;

use super::of_configuration;
use super::problems::{Problems, RunEnd};

/// The most frames a feed holds for the link; past it the oldest goes. A lines, plugins or
/// capacities frame is whole, so a later one makes up for a dropped one, and the trace is lossy by
/// design.
const PENDING_FRAMES: usize = 4096;

/// The most open steps a feed holds of one run for a link's catch-up; past it the oldest goes, so
/// the steps a run is in now stay.
const OPEN_STEPS_HELD: usize = 256;

/// The most lines of a run's output a feed keeps for its problem, should it fail.
const TAIL_LINES: usize = 40;

/// The most bytes of a run's output a feed keeps for its problem; past it the oldest lines go,
/// and a longer line is cut to it.
const TAIL_BYTES: usize = 8 * 1024;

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

/// Wraps `inner`, a log sink of the service `service`, so the installed feed keeps the end of
/// each run's output after `inner` is handed each line, or returns `inner` unchanged when no feed
/// is installed.
pub(crate) fn tap_log(service: &str, inner: Arc<dyn LogSink>) -> Arc<dyn LogSink> {
    match FEED.get() {
        Some(feed) => Arc::new(FeedLogSink {
            service: service.to_owned(),
            inner,
            feed: Arc::clone(feed),
        }),
        None => inner,
    }
}

/// The log tap: forwards each line to `inner` first, so the run's own record is unchanged, then
/// hands it to the feed.
struct FeedLogSink {
    service: String,
    inner: Arc<dyn LogSink>,
    feed: Arc<Feed>,
}

impl LogSink for FeedLogSink {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        self.inner.write_line(stream, line);
        self.feed.output(&self.service, line);
    }

    fn write_line_tagged(&self, stream: LogStream, line: &[u8], node: Option<u64>) {
        self.inner.write_line_tagged(stream, line, node);
        self.feed.output(&self.service, line);
    }

    fn try_write_line_tagged(
        &self,
        stream: LogStream,
        line: &[u8],
        node: Option<u64>,
    ) -> std::io::Result<()> {
        let written = self.inner.try_write_line_tagged(stream, line, node);
        self.feed.output(&self.service, line);
        written
    }
}

/// The end of one run's output: its last lines, printable, the oldest first.
#[derive(Debug, Default)]
struct Tail {
    lines: VecDeque<String>,
    /// The bytes `lines` hold.
    bytes: usize,
}

impl Tail {
    /// Keeps each line of `chunk`, then lets the oldest go past [`TAIL_LINES`] or [`TAIL_BYTES`].
    fn push(&mut self, chunk: &[u8]) {
        let text = String::from_utf8_lossy(&sanitize_console_bytes(chunk)).into_owned();
        for line in text.lines() {
            let mut line = line.to_owned();
            if line.len() > TAIL_BYTES {
                let mut end = TAIL_BYTES;
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                line.truncate(end);
            }
            self.bytes += line.len();
            self.lines.push_back(line);
        }
        while self.lines.len() > TAIL_LINES || self.bytes > TAIL_BYTES {
            let Some(oldest) = self.lines.pop_front() else {
                break;
            };
            self.bytes -= oldest.len();
        }
    }

    /// The lines kept, joined by newlines; `None` for none.
    fn text(&self) -> Option<String> {
        (!self.lines.is_empty()).then(|| Vec::from(self.lines.clone()).join("\n"))
    }
}

/// One service's place in the feed: its line, the run in flight, whether it is armed, and how
/// its runs have failed.
#[derive(Debug, Clone)]
struct Entry {
    /// The line as the frame carries it, before [`line`](Self::line) adds the failures: its
    /// `failures` and `next_ms` stay unset here.
    line: Line,
    /// The run in flight, its start and its issue, while there is one: what a wait inside it
    /// comes back to.
    run: Option<(u64, Option<Issue>)>,
    /// Whether the service is armed: one the last reload did not load, a pool's
    /// copy, is listed only while it is.
    armed: bool,
    /// How many runs in a row ended failed: one more at each failed end, back to 0 when a run
    /// ends ok or the service is armed.
    failures: u32,
    /// When the trigger next checks (epoch ms), as its last beat said: cleared by a run's start
    /// and by a disarm.
    next_ms: Option<u64>,
    /// The run dir the ending run wrote, named right before its end is reported and taken by
    /// that end.
    run_id: Option<String>,
}

impl Entry {
    /// The line as the frame carries it: an idle one after a failed run also tells how many
    /// failed in a row and when the trigger tries next.
    fn line(&self) -> Line {
        let mut line = self.line.clone();
        if line.state == LineState::Idle {
            if let Some(failures) = NonZeroU32::new(self.failures) {
                line.failures = Some(failures);
                line.next_ms = self.next_ms;
            }
        }
        line
    }
}

/// What a feed holds, under its one lock.
#[derive(Debug, Default)]
struct State {
    /// The joined machine's name in its organization, while one is joined: a daemon on its own
    /// files tells no server anything.
    machine: Option<String>,
    /// The configurations the machine runs, by name.
    configurations: BTreeSet<String>,
    /// The services the machine's last reload loaded, and those still finishing a run after it.
    roster: BTreeSet<String>,
    /// The services among them that are copies of an `n(N)` pool, each with the pool's N, which
    /// their lines carry.
    pooled: BTreeMap<String, usize>,
    /// Each service heard of since the machine joined, by its name on the machine.
    entries: BTreeMap<String, Entry>,
    /// The frames the link has still to send, oldest first.
    pending: VecDeque<String>,
    /// The last lines frame: what a link sends as it opens, and what an unchanged one is not
    /// queued again after.
    lines: String,
    /// The last plugins frame, as [`lines`](Self::lines) is the last lines frame.
    plugins: String,
    /// The last capacities frame, as [`lines`](Self::lines) is the last lines frame.
    capacities: String,
    /// The service whose run start queued the newest pending frame, and that frame, which the
    /// item its run claimed takes the place of while it is still pending.
    starting: Option<(String, String)>,
    /// The steps still open in each instance's run, by its configuration and its name there, then
    /// by id: the event that opened each one, its label as last relabelled. What a link opening
    /// mid-run is caught up with.
    open: BTreeMap<(String, String), BTreeMap<u64, TraceEvent>>,
}

impl State {
    /// Whether a machine is joined.
    fn on(&self) -> bool {
        self.machine.is_some()
    }

    /// The lines frame of the services the machine runs: each one the last reload loaded or
    /// still finishing a run, and each armed one beside them, under its configuration. The line
    /// of a pool copy carries the pool's N.
    fn frame(&self) -> String {
        let mut instances: BTreeMap<String, BTreeMap<String, Line>> = BTreeMap::new();
        for (service, entry) in &self.entries {
            if !self.is_listed(service, entry) {
                continue;
            }
            let Some((configuration, instance)) = self.place_of(service) else {
                continue;
            };
            let mut line = entry.line();
            line.pool = self
                .pooled
                .get(service)
                .and_then(|n| NonZeroU32::new(u32::try_from(*n).ok()?));
            instances
                .entry(configuration.to_owned())
                .or_default()
                .insert(instance.to_owned(), line);
        }
        serde_json::to_string(&Instances { instances }).unwrap_or_default()
    }

    /// Whether the lines frame lists `service`, whose entry is `entry`: one the last reload
    /// loaded or still finishing a run, or an armed one.
    fn is_listed(&self, service: &str, entry: &Entry) -> bool {
        entry.armed || self.roster.contains(service)
    }

    /// The trace frames that catch a link up on every run in flight of an instance the lines
    /// frame lists: the opening event of each step still open in it, the oldest first.
    fn open_step_frames(&self) -> Vec<String> {
        let mut frames = Vec::new();
        for (service, entry) in &self.entries {
            if entry.run.is_none() || !self.is_listed(service, entry) {
                continue;
            }
            let Some((configuration, instance)) = self.place_of(service) else {
                continue;
            };
            let key = (configuration.to_owned(), instance.to_owned());
            for event in self.open.get(&key).into_iter().flat_map(BTreeMap::values) {
                let frame = TraceFrame {
                    trace: InstanceTrace {
                        configuration: key.0.clone(),
                        instance: key.1.clone(),
                        event: event.clone(),
                    },
                };
                if let Ok(text) = serde_json::to_string(&frame) {
                    frames.push(text);
                }
            }
        }
        frames
    }

    /// Forgets the steps held open of `service`'s run, as a run starts or ends.
    fn forget_steps(&mut self, service: &str) {
        if let Some((configuration, instance)) = self.place_of(service) {
            let key = (configuration.to_owned(), instance.to_owned());
            self.open.remove(&key);
        }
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
    /// the newest lines, plugins or capacities frame, which no later frame makes up for until a
    /// line, a version or a capacity changes again: then the oldest after them goes.
    fn push(&mut self, frame: String) {
        self.starting = None;
        self.pending.push_back(frame);
        if self.pending.len() > PENDING_FRAMES {
            let oldest = self.pending.iter().position(|frame| {
                *frame != self.lines && *frame != self.plugins && *frame != self.capacities
            });
            if let Some(oldest) = oldest {
                self.pending.remove(oldest);
            }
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
    /// What is wrong on the machine now, which its report sends.
    problems: Arc<Problems>,
    /// The end of each run's output so far, by its service's name on the machine: what a
    /// failed run's problem holds. Apart from `state`, so a run's output never waits on a frame.
    tails: Mutex<BTreeMap<String, Tail>>,
    /// Called when a service body asked to set a queue's capacity, outside the lock.
    lanes_moved: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

// The pending frames hold the runs' command lines; their count says enough.
impl std::fmt::Debug for Feed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        f.debug_struct("Feed")
            .field("machine", &state.machine)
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
            problems: Arc::new(Problems::new()),
            tails: Mutex::new(BTreeMap::new()),
            lanes_moved: OnceLock::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tails(&self) -> MutexGuard<'_, BTreeMap<String, Tail>> {
        self.tails.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What is wrong on the machine now.
    pub(crate) fn problems(&self) -> &Arc<Problems> {
        &self.problems
    }

    /// Calls `moved` whenever a service body asks to set a queue's capacity while a machine is
    /// joined, from now on. The first call holds for the feed's life.
    pub(crate) fn on_lanes_moved(&self, moved: impl Fn() + Send + Sync + 'static) {
        let _ = self.lanes_moved.set(Box::new(moved));
    }

    /// Says a queue's capacity may have moved outside the machine's own loop, while a machine is
    /// joined.
    pub(crate) fn lanes_moved(&self) {
        let on = self.state().on();
        if !on {
            return;
        }
        if let Some(moved) = self.lanes_moved.get() {
            moved();
        }
    }

    /// A machine joined as `machine`: it runs nothing yet, and every service is heard of from
    /// now on.
    pub(crate) fn start(&self, machine: &str) {
        let mut state = self.state();
        *state = State {
            machine: Some(machine.to_owned()),
            ..State::default()
        };
        state.lines = state.frame();
        state.plugins = plugins_frame(BTreeMap::new());
        state.capacities = capacities_frame(BTreeMap::new());
        drop(state);
        self.tails().clear();
        self.problems.forget_machine();
    }

    /// The joined machine's name in its organization; `None` while none is joined.
    pub(crate) fn machine(&self) -> Option<String> {
        self.state().machine.clone()
    }

    /// The machine left: it tells nothing more, and nothing it queued is sent.
    pub(crate) fn stop(&self) {
        *self.state() = State::default();
        self.tails().clear();
        self.problems.forget_machine();
    }

    /// Takes the machine's word on what it runs: `configurations`, and `services`, the ones its
    /// last reload loaded and those still finishing a run after it, `pooled` of them the copies
    /// of an `n(N)` pool, each with the pool's N. Each new one is listed idle from now, one
    /// neither listed nor armed is forgotten, and the lines frame is queued when it changed.
    pub(crate) fn place<'a>(
        &self,
        configurations: &[String],
        services: impl IntoIterator<Item = &'a String>,
        pooled: &BTreeMap<String, usize>,
    ) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on() {
            return;
        }
        state.configurations = configurations.iter().cloned().collect();
        state.roster = services.into_iter().cloned().collect();
        state.pooled.clone_from(pooled);
        for service in state.roster.clone() {
            state.entries.entry(service).or_insert_with(|| idle(now));
        }
        let State {
            entries, roster, ..
        } = &mut *state;
        entries.retain(|service, entry| entry.armed || roster.contains(service));
        state.push_lines();
        let roster = state.roster.clone();
        drop(state);
        self.tails()
            .retain(|service, _| roster.iter().any(|kept| super::of_family(service, kept)));
        self.problems.keep_placed(&roster);
    }

    /// The frames a link sends as it opens, after its report, while a machine is joined: the
    /// current lines frame, then the steps still open in each run in flight, the oldest first, then
    /// the current plugins frame, then the current capacities frame. What was queued before is not
    /// sent: the lines frame and the open steps hold where each run is, the plugins frame what
    /// each configuration imports and the capacities frame what each queue admits.
    pub(crate) fn opened(&self) -> Vec<String> {
        let mut state = self.state();
        state.pending.clear();
        state.starting = None;
        if !state.on() {
            return Vec::new();
        }
        let mut frames = vec![state.lines.clone()];
        frames.extend(state.open_step_frames());
        frames.push(state.plugins.clone());
        frames.push(state.capacities.clone());
        frames
    }

    /// Takes the machine's word on the plugins its configurations import: each configuration's
    /// by its name, each plugin's installed version by the plugin's, `None` for one not installed.
    /// The plugins frame is queued when it changed, while a machine is joined.
    pub(crate) fn plugins(&self, plugins: BTreeMap<String, BTreeMap<String, Option<String>>>) {
        let mut state = self.state();
        if !state.on() {
            return;
        }
        let frame = plugins_frame(plugins);
        if frame == state.plugins {
            return;
        }
        state.plugins.clone_from(&frame);
        state.push(frame);
    }

    /// Takes the machine's word on the queues its configurations run: each configuration's by its
    /// name, each queue's capacity now by the name the configuration gives it. The capacities
    /// frame is queued when it changed, while a machine is joined.
    pub(crate) fn capacities(&self, capacities: BTreeMap<String, BTreeMap<String, u32>>) {
        let mut state = self.state();
        if !state.on() {
            return;
        }
        let frame = capacities_frame(capacities);
        if frame == state.capacities {
            return;
        }
        state.capacities.clone_from(&frame);
        state.push(frame);
    }

    /// The frames queued since the link last took them, oldest first.
    pub(crate) fn pending(&self) -> Vec<String> {
        self.state().pending.drain(..).collect()
    }

    /// Queues `answer`, the machine's answer to a call of its server's, while a machine is
    /// joined. It goes on the link open when it is queued: an open drops what was queued before
    /// it, so the answer to a call of a link that dropped is never sent on the next one, which
    /// asked no such call.
    pub(crate) fn answer(&self, answer: &AnswerFrame) {
        let mut state = self.state();
        if !state.on() {
            return;
        }
        if let Ok(text) = serde_json::to_string(answer) {
            state.push(text);
        }
    }

    /// Where `service` is among what the machine runs, its configuration and its name under it,
    /// `None` while no machine is joined or for a service of no configuration it runs.
    fn place_of(&self, service: &str) -> Option<(String, String)> {
        let state = self.state();
        if !state.on() {
            return None;
        }
        state
            .place_of(service)
            .map(|(configuration, instance)| (configuration.to_owned(), instance.to_owned()))
    }

    /// Queues `event`, a trace event of a run of the instance `instance` of `configuration`, and
    /// folds it into the steps open in that run, under the one lock, so a link's catch-up and the
    /// queue part at the same event.
    fn trace(&self, (configuration, instance): (String, String), event: EngineTraceEvent) {
        // An agent's text and a step's failure are in `trace.jsonl` alone.
        let Some(event) = trace_event_to_wire(event) else {
            return;
        };
        let mut state = self.state();
        fold_open(
            state
                .open
                .entry((configuration.clone(), instance.clone()))
                .or_default(),
            &event,
        );
        let frame = TraceFrame {
            trace: InstanceTrace {
                configuration,
                instance,
                event,
            },
        };
        if let Ok(text) = serde_json::to_string(&frame) {
            state.push(text);
        }
    }

    /// Keeps `chunk`, output of the run in flight of `service`, at the end of its tail, for a
    /// service the machine runs.
    fn output(&self, service: &str, chunk: &[u8]) {
        if self.place_of(service).is_none() {
            return;
        }
        self.tails()
            .entry(service.to_owned())
            .or_default()
            .push(chunk);
    }

    /// The end of the output of the run of `service` in flight or just ended.
    fn tail(&self, service: &str) -> Option<String> {
        self.tails().get(service).and_then(Tail::text)
    }

    /// Changes `service`'s entry with `change`, handed the time, and queues the lines frame when
    /// it changed. Nothing is heard of while no machine is joined.
    fn change(&self, service: &str, change: impl FnOnce(&mut Entry, u64)) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on() {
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
            if armed {
                entry.failures = 0;
            } else {
                entry.next_ms = None;
                end(entry, now);
            }
        });
        if !armed {
            // Forget a copy no reload loaded: its line left the frame with its stop.
            let mut state = self.state();
            state.forget_steps(service);
            if !state.roster.contains(service) {
                state.entries.remove(service);
            }
        }
    }

    fn run_started(&self, service: &str) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on() {
            return;
        }
        state.forget_steps(service);
        let entry = state
            .entries
            .entry(service.to_owned())
            .or_insert_with(|| idle(now));
        entry.run = Some((now, None));
        entry.next_ms = None;
        entry.line = Line {
            state: LineState::Running,
            queue: None,
            issue: None,
            since_ms: now,
            failures: None,
            next_ms: None,
            pool: None,
        };
        if let Some(frame) = state.push_lines() {
            state.starting = Some((service.to_owned(), frame));
        }
        drop(state);
        self.tails().remove(service);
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
                failures: None,
                next_ms: None,
                pool: None,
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
                    failures: None,
                    next_ms: None,
                    pool: None,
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

    /// The run of `service` that is ending wrote its run dir `run`.
    fn run_named(&self, service: &str, run: &str) {
        self.change(service, |entry, _| entry.run_id = Some(run.to_owned()));
    }

    /// A run of `service` ended, failed for the reason `failed` holds or ok: its line idles,
    /// and of a service the machine runs, its instance's problem says how it failed, naming the
    /// run when it wrote a run dir, with the end of its output, or goes.
    fn run_ended(&self, service: &str, failed: Option<&str>) {
        // Take the name, so a run that names none never carries the last one's.
        let mut run = None;
        self.change(service, |entry, now| {
            entry.failures = if failed.is_some() {
                entry.failures.saturating_add(1)
            } else {
                0
            };
            run = entry.run_id.take();
            end(entry, now);
        });
        let failures = {
            let mut state = self.state();
            state.forget_steps(service);
            state.entries.get(service).map_or(1, |entry| entry.failures)
        };
        let Some(place) = self.place_of(service) else {
            return;
        };
        match failed {
            Some(reason) => self.problems.run_failed(
                service,
                place,
                run,
                RunEnd::Failed(failures),
                reason,
                self.tail(service),
            ),
            None => self.problems.run_ok(service),
        }
    }

    /// `service` crashed for `reason`: of a service the machine runs, its instance's problem
    /// says so, with the end of its run's output.
    fn crashed(&self, service: &str, reason: &str) {
        if let Some(place) = self.place_of(service) {
            self.problems.run_failed(
                service,
                place,
                None,
                RunEnd::Crashed,
                reason,
                self.tail(service),
            );
        }
    }

    /// Takes the trigger's word that `service` next checks in `remaining`, `None` while a check
    /// runs. A beat tells of a service the feed already lists; it adds none.
    fn next_run(&self, service: &str, remaining: Option<Duration>) {
        let now = (self.now)();
        let mut state = self.state();
        if !state.on() {
            return;
        }
        let Some(entry) = state.entries.get_mut(service) else {
            return;
        };
        // Keep the next try held through a check, which ends in a run start or a new beat.
        if let Some(remaining) = remaining {
            let due = now.saturating_add(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
            // Hold the due time through each beat's drift, so a beating trigger sends no frame
            // each beat.
            if entry.next_ms.is_none_or(|held| held.abs_diff(due) > 1000) {
                entry.next_ms = Some(due);
            }
        }
        state.push_lines();
    }
}

/// Folds `event` into `open`, the steps still open in one run, after the rules `afkd top`'s run
/// tree reconciles a lost event by: an opening holds its step, and a root's first abandons every
/// step still held, since a run's roots follow one another; a closing drops its step and every
/// step held under it, whose own closings were lost; a relabel rewrites a held step's label. Past
/// [`OPEN_STEPS_HELD`] the oldest step goes. Two differ from the tree's: a closing of a step not
/// held still drops the steps held under it, and a step whose parent is not held keeps that parent
/// as it was sent, where the tree makes it a root.
fn fold_open(open: &mut BTreeMap<u64, TraceEvent>, event: &TraceEvent) {
    match event {
        TraceEvent::Opened { node, .. } => {
            if node.parent.is_none() {
                open.clear();
            }
            open.insert(node.id, event.clone());
            while open.len() > OPEN_STEPS_HELD {
                open.pop_first();
            }
        }
        TraceEvent::Closed { id, .. } => {
            // A step opens after its parent, so its id is higher: one pass from the closed id
            // up reaches every step under it.
            let mut closed = BTreeSet::from([*id]);
            for (step, opened) in open.range(*id..) {
                if let TraceEvent::Opened { node, .. } = opened {
                    if node.parent.is_some_and(|parent| closed.contains(&parent)) {
                        closed.insert(*step);
                    }
                }
            }
            open.retain(|step, _| !closed.contains(step));
        }
        TraceEvent::Relabeled { id, label } => {
            if let Some(TraceEvent::Opened { node, .. }) = open.get_mut(id) {
                node.label.clone_from(label);
            }
        }
        TraceEvent::Unknown => {}
    }
}

/// The plugins frame of `plugins`, each configuration's imported plugins' versions.
fn plugins_frame(plugins: BTreeMap<String, BTreeMap<String, Option<String>>>) -> String {
    serde_json::to_string(&PluginsFrame { plugins }).unwrap_or_default()
}

/// The capacities frame of `capacities`, each configuration's queues' capacities.
fn capacities_frame(capacities: BTreeMap<String, BTreeMap<String, u32>>) -> String {
    serde_json::to_string(&CapacitiesFrame { capacities }).unwrap_or_default()
}

/// An entry of a service that idles from `now`, not armed.
fn idle(now: u64) -> Entry {
    Entry {
        line: Line {
            state: LineState::Idle,
            queue: None,
            issue: None,
            since_ms: now,
            failures: None,
            next_ms: None,
            pool: None,
        },
        run: None,
        armed: false,
        failures: 0,
        next_ms: None,
        run_id: None,
    }
}

/// Ends `entry`'s run or wait at `now`: it idles from then, and any run name it held goes. One
/// idle already keeps its time.
fn end(entry: &mut Entry, now: u64) {
    entry.run = None;
    entry.run_id = None;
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

    fn restart_after_run(&self, service: &str) {
        self.inner.restart_after_run(service);
    }

    fn run_started(&self, service: &str) {
        self.inner.run_started(service);
        self.feed.run_started(service);
    }

    fn run_item(&self, service: &str, item: &Item) {
        self.inner.run_item(service, item);
        self.feed.run_item(service, item);
    }

    fn run_named(&self, service: &str, run: &str) {
        self.inner.run_named(service, run);
        self.feed.run_named(service, run);
    }

    fn step_entered(&self, service: &str, breadcrumb: &str) {
        self.inner.step_entered(service, breadcrumb);
    }

    fn run_ok(&self, service: &str, elapsed: Duration) {
        self.inner.run_ok(service, elapsed);
        self.feed.run_ended(service, None);
    }

    fn run_failed(&self, service: &str, reason: &str, elapsed: Duration) {
        self.inner.run_failed(service, reason, elapsed);
        self.feed.run_ended(service, Some(reason));
    }

    /// A parked run is nothing wrong with the service: it ends the run as an ok one does, so
    /// the failure streak resets and the instance's problem goes.
    fn run_parked(&self, service: &str, elapsed: Duration) {
        self.inner.run_parked(service, elapsed);
        self.feed.run_ended(service, None);
    }

    /// A stopped run is no fault of the service either: it ends the run as an ok one does.
    fn run_stopped(&self, service: &str, elapsed: Duration) {
        self.inner.run_stopped(service, elapsed);
        self.feed.run_ended(service, None);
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
        self.feed.crashed(service, reason);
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
        self.feed.lanes_moved();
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

    fn machine(&self, service: &str) -> Option<String> {
        self.feed.machine().or_else(|| self.inner.machine(service))
    }

    fn draining(&self) {
        self.inner.draining();
    }

    fn service_next_run(&self, service: &str, remaining: Option<Duration>) {
        self.inner.service_next_run(service, remaining);
        self.feed.next_run(service, remaining);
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
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use afkd_engine::logclock::StampTime;
    use afkd_engine::testutil::RecordingReporter;
    use afkd_engine::trace::{NodeKind, NodeStatus, TraceNode};
    use afkd_wire::cloud::{Answer, Said};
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
        feed.start("orbit");
        feed.place(
            &names(&["develop"]),
            &names(&["develop/builder.0", "develop/triage"]),
            &BTreeMap::new(),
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
                json!({"state": "idle", "failures": 1, "since_ms": 4000}),
                // Only an idle line tells the failures.
                json!({"state": "waiting", "queue": "重い", "since_ms": 5000}),
                json!({"state": "idle", "failures": 1, "since_ms": 6000}),
            ]
        );
    }

    /// The line of `develop/triage` in each of the frames the feed queued since they were last
    /// taken.
    fn triage_lines(feed: &Feed) -> Vec<Json> {
        taken(feed)
            .into_iter()
            .map(|frame| frame["instances"]["develop"]["triage"].clone())
            .collect()
    }

    #[test]
    fn a_failed_run_idles_with_its_count_until_a_run_ends_ok_or_the_service_is_armed() {
        let (feed, reporter) = develop(noop());
        let fail = |reason: &str| {
            reporter.run_started("develop/triage");
            reporter.run_failed("develop/triage", reason, Duration::from_secs(2));
        };
        fail("boom — 失败\nexit 1");
        assert_eq!(
            triage_lines(&feed),
            [
                json!({"state": "running", "since_ms": 2000}),
                json!({"state": "idle", "failures": 1, "since_ms": 3000}),
            ]
        );
        fail("boom again");
        assert_eq!(
            triage_lines(&feed),
            [
                json!({"state": "running", "since_ms": 4000}),
                json!({"state": "idle", "failures": 2, "since_ms": 5000}),
            ],
            "a running retry is a plain running line, and the count carries over it"
        );
        reporter.service_paused("develop/triage", true);
        assert_eq!(
            triage_lines(&feed),
            Vec::<Json>::new(),
            "a pause keeps the count"
        );
        reporter.service_paused("develop/triage", false);
        assert_eq!(
            triage_lines(&feed),
            [json!({"state": "idle", "since_ms": 5000})],
            "a resume arms the service, which resets the count"
        );

        fail("boom");
        reporter.service_armed("develop/triage");
        assert_eq!(
            triage_lines(&feed),
            [
                json!({"state": "running", "since_ms": 8000}),
                json!({"state": "idle", "failures": 1, "since_ms": 9000}),
                json!({"state": "idle", "since_ms": 9000}),
            ],
            "arming resets the count"
        );

        fail("boom");
        reporter.run_started("develop/triage");
        reporter.run_ok("develop/triage", Duration::from_secs(1));
        assert_eq!(
            triage_lines(&feed),
            [
                json!({"state": "running", "since_ms": 11000}),
                json!({"state": "idle", "failures": 1, "since_ms": 12000}),
                json!({"state": "running", "since_ms": 13000}),
                json!({"state": "idle", "since_ms": 14000}),
            ],
            "a run that ends ok resets the count"
        );
    }

    #[test]
    fn a_failed_lines_next_try_follows_the_beat_held_through_a_move_under_a_second() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/triage");
        reporter.run_failed("develop/triage", "boom", Duration::ZERO);
        taken(&feed);

        // The beat reads the clock at 4000: due at 154 000.
        reporter.service_next_run("develop/triage", Some(Duration::from_secs(150)));
        assert_eq!(
            triage_lines(&feed),
            [json!({"state": "idle", "failures": 1, "since_ms": 3000, "next_ms": 154_000})]
        );
        // At 5000, due at 154 500: under a second from the one held.
        reporter.service_next_run("develop/triage", Some(Duration::from_millis(149_500)));
        assert_eq!(
            triage_lines(&feed),
            Vec::<Json>::new(),
            "a drift under a second"
        );
        // A check runs: the one held stays.
        reporter.service_next_run("develop/triage", None);
        assert_eq!(triage_lines(&feed), Vec::<Json>::new(), "a check in flight");
        // At 7000, due at 67 000.
        reporter.service_next_run("develop/triage", Some(Duration::from_secs(60)));
        assert_eq!(
            triage_lines(&feed),
            [json!({"state": "idle", "failures": 1, "since_ms": 3000, "next_ms": 67_000})]
        );

        reporter.run_started("develop/triage");
        reporter.run_failed("develop/triage", "boom", Duration::ZERO);
        assert_eq!(
            triage_lines(&feed),
            [
                json!({"state": "running", "since_ms": 8000}),
                json!({"state": "idle", "failures": 2, "since_ms": 9000}),
            ],
            "a run's start cleared the next try, and no beat has said it since"
        );

        reporter.service_next_run("develop/triage", Some(Duration::from_secs(30)));
        reporter.service_paused("develop/triage", true);
        assert_eq!(
            triage_lines(&feed),
            [
                json!({"state": "idle", "failures": 2, "since_ms": 9000, "next_ms": 40_000}),
                json!({"state": "idle", "failures": 2, "since_ms": 9000}),
            ],
            "a pause clears the next try and keeps the count"
        );

        // A beat of a service the feed does not list adds none.
        reporter.service_next_run("develop/ghost", Some(Duration::from_secs(30)));
        assert_eq!(taken(&feed), Vec::<Json>::new());
        let lines: Json = serde_json::from_str(&feed.opened()[0]).unwrap();
        assert!(
            lines["instances"]["develop"].get("ghost").is_none(),
            "{lines}"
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

        // A pool's minted copy armed is listed until it stops.
        reporter.service_armed("develop/bosse.1");
        assert_eq!(
            taken(&feed)[0]["instances"]["develop"]["bosse.1"],
            json!({"state": "idle", "since_ms": 4000})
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
            &BTreeMap::new(),
        );
        assert_eq!(
            taken(&feed),
            [json!({"instances": {
                "develop": {"builder.0": {"state": "idle", "since_ms": 7000}},
                "ops": {"builder": {"state": "running", "since_ms": 2000}},
            }})],
            "ops/builder ran since before ops was placed"
        );
        // The same word again queues nothing.
        feed.place(
            &names(&["develop", "ops"]),
            &names(&["develop/builder.0", "ops/builder"]),
            &BTreeMap::new(),
        );
        assert_eq!(taken(&feed), Vec::<Json>::new());
    }

    #[test]
    fn a_pool_copys_line_carries_the_pool_n_while_it_is_listed_and_no_other_line_does() {
        let (feed, reporter) = develop(noop());
        let services = names(&["develop/builder.0", "develop/pool.0", "develop/pool.2"]);
        let pooled: BTreeMap<String, usize> = names(&["develop/pool.0", "develop/pool.2"])
            .into_iter()
            .map(|service| (service, 3))
            .collect();
        feed.place(&names(&["develop"]), &services, &pooled);
        // The `pool` of each line of `develop` in the newest frame queued, `None` for a line
        // that has none.
        let marks = |feed: &Feed| -> BTreeMap<String, Option<Json>> {
            let frame = taken(feed).pop().expect("a frame was queued");
            frame["instances"]["develop"]
                .as_object()
                .expect("develop is listed")
                .iter()
                .map(|(name, line)| (name.clone(), line.get("pool").cloned()))
                .collect()
        };
        let mark = Some(json!(3));
        assert_eq!(
            marks(&feed),
            BTreeMap::from([
                ("builder.0".to_owned(), None),
                ("pool.0".to_owned(), mark.clone()),
                ("pool.2".to_owned(), mark.clone()),
            ]),
            "idle copies carry the pool's N"
        );

        reporter.queue_waiting("develop/pool.0", "develop/heavy");
        reporter.run_started("develop/pool.2");
        reporter.run_started("develop/builder.0");
        let frames = taken(&feed);
        let lines = &frames.last().expect("frames were queued")["instances"]["develop"];
        assert_eq!(lines["pool.0"]["state"], "waiting");
        assert_eq!(lines["pool.0"]["pool"], 3);
        assert_eq!(lines["pool.2"]["state"], "running");
        assert_eq!(lines["pool.2"]["pool"], 3);
        assert_eq!(lines["builder.0"]["state"], "running");
        assert!(lines["builder.0"].get("pool").is_none(), "{lines}");

        // A copy that leaves the roster leaves the lines, and with it the mark.
        let left = names(&["develop/builder.0", "develop/pool.0"]);
        feed.place(
            &names(&["develop"]),
            &left,
            &BTreeMap::from([("develop/pool.0".to_owned(), 3)]),
        );
        assert_eq!(
            marks(&feed),
            BTreeMap::from([("builder.0".to_owned(), None), ("pool.0".to_owned(), mark),]),
        );
        // A copy no longer pooled has no mark.
        feed.place(&names(&["develop"]), &left, &BTreeMap::new());
        assert_eq!(
            marks(&feed),
            BTreeMap::from([("builder.0".to_owned(), None), ("pool.0".to_owned(), None)]),
        );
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
    fn an_open_sends_the_current_lines_and_open_steps_and_a_feed_no_machine_started_tells_nothing()
    {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/triage");
        trace(&feed, "develop/triage", opened("echo before the open"));
        let first = feed.opened();
        assert_eq!(first.len(), 4, "{first:?}");
        assert_eq!(first[2], r#"{"plugins":{}}"#, "the plugins come third");
        assert_eq!(first[3], r#"{"capacities":{}}"#, "the capacities come last");
        let lines: Json = serde_json::from_str(&first[0]).unwrap();
        assert_eq!(lines["instances"]["develop"]["triage"]["state"], "running");
        let step: Json = serde_json::from_str(&first[1]).unwrap();
        assert_eq!(
            step["trace"]["event"]["node"]["label"], "echo before the open",
            "{step}"
        );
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
        fresh.place(
            &names(&["develop"]),
            &names(&["develop/triage"]),
            &BTreeMap::new(),
        );
        assert_eq!(
            fresh.opened(),
            Vec::<String>::new(),
            "no machine started it"
        );
    }

    /// The plugins' versions of each `(configuration, plugin, version)`.
    fn versions(
        rows: &[(&str, &str, Option<&str>)],
    ) -> BTreeMap<String, BTreeMap<String, Option<String>>> {
        let mut plugins: BTreeMap<String, BTreeMap<String, Option<String>>> = BTreeMap::new();
        for (configuration, plugin, version) in rows {
            plugins
                .entry((*configuration).to_owned())
                .or_default()
                .insert((*plugin).to_owned(), version.map(str::to_owned));
        }
        plugins
    }

    #[test]
    fn the_plugins_frame_is_queued_once_per_change_and_sent_last_on_each_open() {
        let (feed, reporter) = develop(noop());
        let two = versions(&[
            ("develop", "@acme/jobs", Some("1.2.0")),
            ("develop", "@acme/ノート", None),
            ("媒体 builds", "@acme/jobs", Some("1.2.0")),
        ]);
        feed.plugins(two.clone());
        feed.plugins(two.clone());
        assert_eq!(
            taken(&feed),
            [json!({"plugins": {
                "develop": {"@acme/jobs": "1.2.0", "@acme/ノート": null},
                "媒体 builds": {"@acme/jobs": "1.2.0"},
            }})],
            "the same versions again queue nothing"
        );

        // A move of one version is the whole frame again, after what came before it.
        reporter.run_started("develop/triage");
        let moved = versions(&[
            ("develop", "@acme/jobs", Some("1.3.0")),
            ("develop", "@acme/ノート", None),
            ("媒体 builds", "@acme/jobs", Some("1.3.0")),
        ]);
        feed.plugins(moved.clone());
        let queued = taken(&feed);
        assert_eq!(queued.len(), 2, "{queued:?}");
        assert_eq!(
            queued[1]["plugins"]["develop"]["@acme/jobs"], "1.3.0",
            "{queued:?}"
        );

        // An open sends the lines, the open steps, then the plugins as they stand.
        trace(&feed, "develop/triage", opened("echo 監視"));
        let frames: Vec<Json> = feed
            .opened()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect();
        assert_eq!(frames.len(), 4, "{frames:#?}");
        assert!(frames[0].get("instances").is_some(), "{frames:#?}");
        assert!(frames[1].get("trace").is_some(), "{frames:#?}");
        assert_eq!(
            frames[2],
            serde_json::to_value(PluginsFrame { plugins: moved }).unwrap()
        );
        assert_eq!(frames[3], json!({"capacities": {}}), "{frames:#?}");

        // A trace that floods the queue drops its own oldest frames, never the last versions.
        feed.plugins(versions(&[("develop", "@acme/jobs", Some("1.4.0"))]));
        for n in 0..PENDING_FRAMES + 10 {
            trace(&feed, "develop/triage", opened(&format!("step {n}")));
        }
        let held = feed.pending();
        assert_eq!(held.len(), PENDING_FRAMES);
        assert_eq!(held[0], r#"{"plugins":{"develop":{"@acme/jobs":"1.4.0"}}}"#);
        assert!(held[1].contains("\"step 11\""), "{}", held[1]);

        // A machine that left, or a feed no machine started, tells no versions.
        feed.stop();
        feed.plugins(two.clone());
        assert_eq!(feed.pending(), Vec::<String>::new());
        let fresh = Feed::new();
        fresh.plugins(two);
        assert_eq!(fresh.pending(), Vec::<String>::new());
    }

    /// The capacities of each `(configuration, queue, capacity)`.
    fn held_at(rows: &[(&str, &str, u32)]) -> BTreeMap<String, BTreeMap<String, u32>> {
        let mut capacities: BTreeMap<String, BTreeMap<String, u32>> = BTreeMap::new();
        for (configuration, queue, capacity) in rows {
            capacities
                .entry((*configuration).to_owned())
                .or_default()
                .insert((*queue).to_owned(), *capacity);
        }
        capacities
    }

    #[test]
    fn the_capacities_frame_is_queued_once_per_change_and_sent_last_on_each_open() {
        let (feed, reporter) = develop(noop());
        let two = held_at(&[
            ("develop", "jobs.heavy", 2),
            ("develop", "light", 1),
            ("媒体 builds", "heavy", 3),
        ]);
        feed.capacities(two.clone());
        feed.capacities(two.clone());
        assert_eq!(
            taken(&feed),
            [json!({"capacities": {
                "develop": {"jobs.heavy": 2, "light": 1},
                "媒体 builds": {"heavy": 3},
            }})],
            "the same capacities again queue nothing"
        );

        // A move of one capacity is the whole frame again, after what came before it.
        reporter.run_started("develop/triage");
        let moved = held_at(&[
            ("develop", "jobs.heavy", 1),
            ("develop", "light", 1),
            ("媒体 builds", "heavy", 3),
        ]);
        feed.capacities(moved.clone());
        let queued = taken(&feed);
        assert_eq!(queued.len(), 2, "{queued:?}");
        assert_eq!(
            queued[1]["capacities"]["develop"]["jobs.heavy"], 1,
            "{queued:?}"
        );

        // An open sends the lines, the open steps, the plugins, then the capacities as they stand.
        trace(&feed, "develop/triage", opened("echo 監視"));
        let frames: Vec<Json> = feed
            .opened()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect();
        assert_eq!(frames.len(), 4, "{frames:#?}");
        assert!(frames[0].get("instances").is_some(), "{frames:#?}");
        assert!(frames[1].get("trace").is_some(), "{frames:#?}");
        assert!(frames[2].get("plugins").is_some(), "{frames:#?}");
        assert_eq!(
            frames[3],
            serde_json::to_value(CapacitiesFrame { capacities: moved }).unwrap()
        );

        // A trace that floods the queue drops its own oldest frames, never the last capacities.
        feed.capacities(held_at(&[("develop", "light", 4)]));
        for n in 0..PENDING_FRAMES + 10 {
            trace(&feed, "develop/triage", opened(&format!("step {n}")));
        }
        let held = feed.pending();
        assert_eq!(held.len(), PENDING_FRAMES);
        assert_eq!(held[0], r#"{"capacities":{"develop":{"light":4}}}"#);
        assert!(held[1].contains("\"step 11\""), "{}", held[1]);

        // A machine that left, or a feed no machine started, tells no capacity.
        feed.stop();
        feed.capacities(two.clone());
        assert_eq!(feed.pending(), Vec::<String>::new());
        let fresh = Feed::new();
        fresh.capacities(two);
        assert_eq!(fresh.pending(), Vec::<String>::new());
    }

    #[test]
    fn a_bodys_capacity_request_calls_the_hook_only_while_a_machine_is_joined() {
        let told = Arc::new(AtomicUsize::new(0));
        let hooked = |feed: &Feed| {
            let told = Arc::clone(&told);
            feed.on_lanes_moved(move || {
                told.fetch_add(1, Ordering::SeqCst);
            });
        };

        let feed = Arc::new(Feed::new());
        hooked(&feed);
        let reporter = FeedReporter::new(noop(), Arc::clone(&feed));
        reporter.queue_capacity_requested("develop/triage", "develop/heavy", 1);
        assert_eq!(told.load(Ordering::SeqCst), 0, "no machine started it");

        feed.start("orbit");
        reporter.queue_capacity_requested("develop/triage", "develop/heavy", 1);
        reporter.queue_capacity_requested("develop/triage", "develop/heavy", 2);
        assert_eq!(told.load(Ordering::SeqCst), 2, "each request is told");

        feed.stop();
        reporter.queue_capacity_requested("develop/triage", "develop/heavy", 3);
        assert_eq!(told.load(Ordering::SeqCst), 2, "the machine left");
    }

    #[test]
    fn an_answer_goes_on_the_open_link_alone_and_a_feed_no_machine_started_answers_nothing() {
        let answer = |n: u32, said: Said| AnswerFrame {
            answer: Answer {
                id: format!("5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:{n}"),
                said,
                capacity: None,
                from: None,
                version: None,
            },
        };
        let stopped = || Said::Done("stopped (builder.0, builder.2)".to_owned());
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/triage");
        feed.answer(&answer(1, stopped()));
        assert_eq!(
            taken(&feed),
            [
                json!({"instances": {"develop": {
                    "builder.0": {"state": "idle", "since_ms": 1000},
                    "triage": {"state": "running", "since_ms": 2000},
                }}}),
                json!({"answer": {
                    "id": "5f0c8a2e-3b1d-4c6e-9a7f-2d4b6e8c0a1f:1",
                    "done": "stopped (builder.0, builder.2)",
                }}),
            ],
            "the answer is queued after what came before it"
        );

        // An answer queued while the link was down goes with the link it was asked on: the next
        // open does not send it.
        feed.answer(&answer(
            2,
            Said::Refused("the daemon is shutting down".to_owned()),
        ));
        let opened = feed.opened();
        assert!(
            opened.iter().all(|frame| !frame.contains(r#""answer""#)),
            "{opened:?}"
        );
        assert_eq!(feed.pending(), Vec::<String>::new());

        // A daemon on its own files answers no server.
        let fresh = Feed::new();
        fresh.answer(&answer(3, stopped()));
        assert_eq!(fresh.pending(), Vec::<String>::new());
        feed.stop();
        feed.answer(&answer(4, stopped()));
        assert_eq!(feed.pending(), Vec::<String>::new(), "the machine left");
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
        reporter.run_parked("develop/triage", Duration::ZERO);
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
                "run_parked:develop/triage",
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
            std::path::Path::new("/h/.config/afkd/daemon.afk"),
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
        feed.start("orbit");
        feed.place(&names(&["develop"]), &services, &BTreeMap::new());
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

        // A pool's copy armed is an instance of both, until it crashes: the line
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

    /// An event opening the step `id` under `parent`, of `kind`, labelled `label`.
    fn step(id: u64, parent: Option<u64>, kind: NodeKind, label: &str) -> EngineTraceEvent {
        EngineTraceEvent::Opened {
            node: TraceNode {
                id,
                parent,
                kind,
                label: label.to_owned(),
                detail: String::new(),
            },
            at: StampTime {
                year: 2026,
                month: 11,
                day: 14,
                hour: 9,
                minute: 30,
                second: 0,
                millis: 0,
            },
        }
    }

    /// An event closing the step `id`, ok.
    fn closed(id: u64) -> EngineTraceEvent {
        EngineTraceEvent::Closed {
            id,
            status: NodeStatus::Ok,
            elapsed_ms: 5,
            out: None,
            cost: None,
            turns: None,
            tokens: None,
        }
    }

    /// A build's run as a flow runs one, its events in order: a sandbox, a proc, the builder agent
    /// calling the build tool, a build whose `$` line, a whole script, has closed, a `times` loop
    /// relabelled on its second pass, and a `parallel` whose first branch closed with the `$` line
    /// under it still open, its own closing lost.
    fn a_build() -> Vec<EngineTraceEvent> {
        vec![
            step(10, None, NodeKind::Sandbox, "flow.repo_jail"),
            step(11, Some(10), NodeKind::Workflow, "shared.develop_issue"),
            step(12, Some(11), NodeKind::Agent, "flow.builder"),
            step(13, Some(12), NodeKind::Tool, "mcp__afkd__run_build"),
            step(14, Some(13), NodeKind::Workflow, "shared.run_build"),
            step(
                15,
                Some(14),
                NodeKind::Cmd,
                "{\n  cargo test 2>&1 | tail -40 # 仕分け\n}",
            ),
            closed(15),
            step(16, Some(14), NodeKind::Repeat, "times 1/3"),
            EngineTraceEvent::Relabeled {
                id: 16,
                label: "times 2/3".to_owned(),
            },
            step(17, Some(16), NodeKind::Parallel, "parallel"),
            step(18, Some(17), NodeKind::Parallel, "branch 1"),
            step(19, Some(17), NodeKind::Parallel, "branch 2 — ジョブ"),
            step(20, Some(18), NodeKind::Cmd, "echo 監視"),
            closed(18),
        ]
    }

    /// The ids of the steps the catch-up frames among `frames` open, in order.
    fn caught_up(frames: &[String]) -> Vec<u64> {
        frames
            .iter()
            .map(|text| serde_json::from_str::<Json>(text).unwrap())
            .filter_map(|frame| frame["trace"]["event"]["node"]["id"].as_u64())
            .collect()
    }

    #[test]
    fn a_link_opened_mid_run_is_sent_the_lines_then_each_step_still_open_oldest_first() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        for event in a_build() {
            trace(&feed, "develop/builder.0", event);
        }
        let live = taken(&feed);
        let frames: Vec<Json> = feed
            .opened()
            .iter()
            .map(|text| serde_json::from_str(text).unwrap())
            .collect();
        assert_eq!(
            frames[0]["instances"]["develop"]["builder.0"]["state"], "running",
            "the lines come first: {frames:#?}"
        );
        assert_eq!(
            frames[1], live[1],
            "a step is sent again as the event that opened it was"
        );
        assert_eq!(
            frames.last(),
            Some(&json!({"capacities": {}})),
            "the capacities come last"
        );
        assert_eq!(
            frames[frames.len() - 2],
            json!({"plugins": {}}),
            "the plugins come before them"
        );
        let steps: Vec<(u64, Json, String)> = frames[1..frames.len() - 2]
            .iter()
            .map(|frame| {
                let trace = &frame["trace"];
                assert_eq!(
                    (&trace["configuration"], &trace["instance"]),
                    (&json!("develop"), &json!("builder.0")),
                    "{frame}"
                );
                assert_eq!(trace["event"]["op"], "opened", "{frame}");
                let node = &trace["event"]["node"];
                (
                    node["id"].as_u64().unwrap(),
                    node["parent"].clone(),
                    node["label"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let held =
            |id: u64, parent: Option<u64>, label: &str| (id, json!(parent), label.to_owned());
        assert_eq!(
            steps,
            [
                held(10, None, "flow.repo_jail"),
                held(11, Some(10), "shared.develop_issue"),
                held(12, Some(11), "flow.builder"),
                held(13, Some(12), "mcp__afkd__run_build"),
                held(14, Some(13), "shared.run_build"),
                held(16, Some(14), "times 2/3"),
                held(17, Some(16), "parallel"),
                held(19, Some(17), "branch 2 — ジョブ"),
            ],
            "the closed `$` line, the closed branch and the line under it are left out, and the \
             loop reads as relabelled"
        );
        assert_eq!(feed.pending(), Vec::<String>::new());
    }

    #[test]
    fn a_run_that_ended_leaves_no_open_steps_and_one_waiting_inside_a_run_keeps_its_steps() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        trace(
            &feed,
            "develop/builder.0",
            step(1, None, NodeKind::Workflow, "develop"),
        );
        reporter.run_ok("develop/builder.0", Duration::ZERO);
        assert_eq!(caught_up(&feed.opened()), Vec::<u64>::new(), "it ended");

        // A step still held as the next run starts, its closing lost, is not that run's.
        trace(
            &feed,
            "develop/builder.0",
            step(2, Some(1), NodeKind::Cmd, "echo lost"),
        );
        reporter.run_started("develop/builder.0");
        assert_eq!(
            caught_up(&feed.opened()),
            Vec::<u64>::new(),
            "the run starts with none"
        );
        trace(
            &feed,
            "develop/builder.0",
            step(3, None, NodeKind::Workflow, "develop"),
        );
        trace(
            &feed,
            "develop/builder.0",
            step(4, Some(3), NodeKind::QueueWait, "重い"),
        );
        reporter.run_queue_waiting("develop/builder.0", "develop/重い");
        assert_eq!(
            caught_up(&feed.opened()),
            [3, 4],
            "a run waiting for a queue inside it is still in flight"
        );

        // A stop ends the run, and what there was to catch up on with it.
        reporter.service_paused("develop/builder.0", true);
        assert_eq!(caught_up(&feed.opened()), Vec::<u64>::new());
        reporter.service_armed("develop/builder.0");
        reporter.run_started("develop/builder.0");
        trace(
            &feed,
            "develop/builder.0",
            step(5, Some(3), NodeKind::Cmd, "echo after"),
        );
        assert_eq!(
            caught_up(&feed.opened()),
            [5],
            "a new run's steps are its own"
        );
    }

    #[test]
    fn past_the_most_open_steps_held_the_oldest_goes() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        trace(
            &feed,
            "develop/builder.0",
            step(1000, None, NodeKind::Parallel, "parallel"),
        );
        let held = OPEN_STEPS_HELD as u64;
        for n in 0..held {
            trace(
                &feed,
                "develop/builder.0",
                step(1001 + n, Some(1000), NodeKind::Cmd, &format!("sleep {n}")),
            );
        }
        assert_eq!(
            caught_up(&feed.opened()),
            (1001..1001 + held).collect::<Vec<u64>>(),
            "the parallel went, the newest stayed"
        );
    }

    /// The steps `tree` holds open: each one's id, parent and label as `afkd top` shows it.
    fn open_steps(tree: &afkd_tui::TraceTree) -> Vec<(u64, Option<u64>, String)> {
        (0..=tree.newest().unwrap_or(0))
            .filter_map(|id| tree.get(id))
            .filter(|node| node.status == afkd_tui::tracetree::NodeStatus::Running)
            .map(|node| {
                let label = node.relabel.as_ref().unwrap_or(&node.label);
                (node.id, node.parent, label.clone())
            })
            .collect()
    }

    #[test]
    fn the_open_step_frames_fold_to_the_steps_the_whole_run_left_open_in_afkd_tops_tree() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        let mut live = afkd_tui::TraceTree::default();
        for event in a_build() {
            live.apply(event.clone());
            trace(&feed, "develop/builder.0", event);
        }
        let mut caught = afkd_tui::TraceTree::default();
        let opened = feed.opened();
        for text in &opened[1..opened.len() - 2] {
            let frame: TraceFrame = serde_json::from_str(text).unwrap();
            let (_, event) = afkd_wire::convert::trace_to_engine(afkd_wire::proto::Trace {
                service: "develop/builder.0".to_owned(),
                event: frame.trace.event,
            });
            caught.apply(event);
        }
        assert_eq!(open_steps(&live).len(), 8, "{live:#?}");
        assert_eq!(open_steps(&caught), open_steps(&live));
    }

    /// Hands `chunk` to the log tap of `service`, as its run prints it.
    fn print(feed: &Arc<Feed>, service: &str, chunk: &str) {
        let tap = FeedLogSink {
            service: service.to_owned(),
            inner: afkd_engine::testutil::RecordingSink::shared(),
            feed: Arc::clone(feed),
        };
        tap.write_line_tagged(LogStream::Stdout, chunk.as_bytes(), Some(3));
    }

    /// Each problem the feed holds: its title, its configuration, service and instance, its
    /// lines and its log.
    type Shown = (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Vec<String>,
        Option<String>,
    );

    fn problems(feed: &Feed) -> Vec<Shown> {
        feed.problems()
            .list()
            .into_iter()
            .map(|problem| {
                (
                    problem.what,
                    problem.configuration,
                    problem.service,
                    problem.instance,
                    problem.lines,
                    problem.log,
                )
            })
            .collect()
    }

    #[test]
    fn a_failed_run_is_a_problem_with_the_end_of_its_output_until_a_run_ends_ok() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/builder.0");
        print(
            &feed,
            "develop/builder.0",
            "[builder.0] $ cargo test 2>&1 | tail -40\n",
        );
        print(
            &feed,
            "develop/builder.0",
            "\x1b[31merror\x1b[0m: 監視 \"failed\"\r\n\tat src/lib.rs:7\n",
        );
        reporter.run_failed(
            "develop/builder.0",
            "exit 1 in `cargo test`",
            Duration::from_secs(9),
        );
        let failed = |what: &str, log: &str| {
            (
                what.to_owned(),
                Some("develop".to_owned()),
                Some("builder".to_owned()),
                Some("builder.0".to_owned()),
                vec!["exit 1 in `cargo test`".to_owned()],
                Some(log.to_owned()),
            )
        };
        assert_eq!(
            problems(&feed),
            [failed(
                "builder.0 failed",
                "[builder.0] $ cargo test 2>&1 | tail -40\nerror: 監視 \"failed\"\n at src/lib.rs:7"
            )],
            "the output is printable, line by line"
        );

        // A second run in a row fails: its own output only.
        reporter.run_started("develop/builder.0");
        print(&feed, "develop/builder.0", "[builder.0] $ cargo test\n");
        reporter.run_failed(
            "develop/builder.0",
            "exit 1 in `cargo test`",
            Duration::ZERO,
        );
        assert_eq!(
            problems(&feed),
            [failed("builder.0 failed twice", "[builder.0] $ cargo test")]
        );

        reporter.run_started("develop/builder.0");
        reporter.run_ok("develop/builder.0", Duration::ZERO);
        assert_eq!(problems(&feed), Vec::<Shown>::new(), "a run that ends ok");
    }

    #[test]
    fn a_parked_run_is_no_problem_and_ends_the_failure_streak() {
        let (feed, reporter) = develop(noop());
        // A run its plugin parked adds no problem of its own.
        reporter.run_started("develop/builder.0");
        reporter.run_parked("develop/builder.0", Duration::from_secs(3));
        assert_eq!(problems(&feed), Vec::<Shown>::new());

        // Failed, then parked, then failed: the park ended the streak, so the second failure
        // is the first of a new one and the instance's problem reads `failed`, not
        // `failed twice`.
        let what = |feed: &Feed| -> Vec<String> {
            feed.problems()
                .list()
                .into_iter()
                .map(|problem| problem.what)
                .collect()
        };
        reporter.run_started("develop/builder.0");
        reporter.run_failed("develop/builder.0", "exit 1", Duration::ZERO);
        assert_eq!(what(&feed), ["builder.0 failed"]);
        reporter.run_started("develop/builder.0");
        reporter.run_parked("develop/builder.0", Duration::ZERO);
        assert_eq!(
            what(&feed),
            Vec::<String>::new(),
            "the standing problem goes"
        );
        reporter.run_started("develop/builder.0");
        reporter.run_failed("develop/builder.0", "exit 1", Duration::ZERO);
        assert_eq!(what(&feed), ["builder.0 failed"]);
    }

    #[test]
    fn the_tail_keeps_the_last_forty_lines_within_eight_kib() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/triage");
        for n in 0..50 {
            print(&feed, "develop/triage", &format!("[triage] ジョブ {n}\n"));
        }
        let log = feed.tail("develop/triage").expect("a tail");
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), TAIL_LINES);
        assert_eq!(lines[0], "[triage] ジョブ 10");
        assert_eq!(lines[39], "[triage] ジョブ 49");

        // A line past the bound is cut to it at a character's edge, and nothing before stays.
        print(&feed, "develop/triage", &format!("{}\n", "監".repeat(3000)));
        let log = feed.tail("develop/triage").expect("a tail");
        assert!(log.len() <= TAIL_BYTES, "{}", log.len());
        assert_eq!(log, "監".repeat(TAIL_BYTES / 3));
        print(&feed, "develop/triage", "[triage] done\n");
        let log = feed.tail("develop/triage").expect("a tail");
        assert_eq!(
            log, "[triage] done",
            "the cut line no longer fits beside it"
        );
    }

    #[test]
    fn a_crash_is_a_problem_until_its_instances_next_run_ends_ok() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("develop/triage");
        print(&feed, "develop/triage", "[triage] claiming ENG-1718\n");
        // The drive's fault, then the join's, as the supervisor reports a crash.
        for _ in 0..2 {
            reporter.service_crashed("develop/triage", "init failed — 失败\nboard unreachable");
        }
        assert_eq!(
            problems(&feed),
            [(
                "triage crashed".to_owned(),
                Some("develop".to_owned()),
                Some("triage".to_owned()),
                Some("triage".to_owned()),
                vec![
                    "init failed — 失败".to_owned(),
                    "board unreachable".to_owned()
                ],
                Some("[triage] claiming ENG-1718".to_owned()),
            )]
        );
        reporter.service_armed("develop/triage");
        reporter.run_started("develop/triage");
        reporter.run_ok("develop/triage", Duration::ZERO);
        assert_eq!(problems(&feed), Vec::<Shown>::new());
    }

    #[test]
    fn a_run_of_a_service_the_machine_does_not_run_is_no_problem_and_keeps_no_tail() {
        let (feed, reporter) = develop(noop());
        reporter.run_started("ops/builder");
        print(&feed, "ops/builder", "[builder] 運用\n");
        reporter.run_failed("ops/builder", "exit 1", Duration::ZERO);
        reporter.service_crashed("ops/builder", "init failed");
        assert_eq!(problems(&feed), Vec::<Shown>::new());
        assert_eq!(feed.tail("ops/builder"), None);

        // A reload that no longer places a failed service drops its problem.
        reporter.run_started("develop/triage");
        reporter.run_failed("develop/triage", "exit 1", Duration::ZERO);
        assert_eq!(problems(&feed).len(), 1);
        feed.place(
            &names(&["develop"]),
            &names(&["develop/builder.0"]),
            &BTreeMap::new(),
        );
        assert_eq!(problems(&feed), Vec::<Shown>::new());
    }

    #[test]
    fn a_failed_runs_problem_names_its_run_and_one_that_named_none_or_a_crash_names_none() {
        let (feed, reporter) = develop(noop());
        let run_of = |feed: &Feed| -> Vec<Option<String>> {
            feed.problems()
                .list()
                .into_iter()
                .map(|problem| problem.run)
                .collect()
        };
        reporter.run_started("develop/builder.0");
        reporter.run_named("develop/builder.0", "261117-152930-nightly-1");
        reporter.run_failed("develop/builder.0", "exit 1 — 失败", Duration::ZERO);
        assert_eq!(
            run_of(&feed),
            [Some("261117-152930-nightly-1".to_owned())],
            "the run dir named before the end"
        );

        // A run refused before it wrote a run dir names none, not the last run's.
        reporter.run_started("develop/builder.0");
        reporter.run_failed("develop/builder.0", "exit 1 — 失败", Duration::ZERO);
        assert_eq!(run_of(&feed), [None]);

        // A name heard while no machine is joined is not kept for the run after the join.
        feed.stop();
        reporter.run_named("develop/builder.0", "261117-152930-nightly-2");
        feed.start("orbit");
        feed.place(
            &names(&["develop"]),
            &names(&["develop/builder.0"]),
            &BTreeMap::new(),
        );
        reporter.run_started("develop/builder.0");
        reporter.run_failed("develop/builder.0", "exit 1", Duration::ZERO);
        assert_eq!(run_of(&feed), [None]);

        // A crash is of the service, not of a run.
        reporter.run_started("develop/builder.0");
        reporter.run_named("develop/builder.0", "261117-152930-nightly-3");
        reporter.service_crashed("develop/builder.0", "trigger loop faulted");
        assert_eq!(run_of(&feed), [None]);
    }

    #[test]
    fn a_run_reads_the_joined_machines_name_until_it_leaves() {
        let feed = Arc::new(Feed::new());
        let reporter = FeedReporter::new(RecordingReporter::shared(), Arc::clone(&feed));
        assert_eq!(
            reporter.machine("develop/builder.0"),
            None,
            "a daemon on its own files has joined nothing"
        );
        feed.start("orbit ✓ 日本");
        assert_eq!(
            reporter.machine("develop/builder.0").as_deref(),
            Some("orbit ✓ 日本"),
            "a joined machine is named as its organization names it"
        );
        feed.stop();
        assert_eq!(
            reporter.machine("develop/builder.0"),
            None,
            "a machine that left is named by its host again"
        );
    }
}
