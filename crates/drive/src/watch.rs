//! The mid-run watch: re-reading a claimed unit while its run is in flight, so a human
//! who speaks after the brief was written is heard by the agent already working. A units
//! half opens a [`UnitWatcher`]; [`run_watch`] polls it on a timer and pushes what it
//! reports into the run's [`Inbox`] for the worker to deliver.
//!
//! When the agents stop the spine sweeps once more, and what that turns up, plus whatever
//! is still undrained, is [`Unheard`]: it earns the unit another round of the same run,
//! since on a unit whose lifecycle closes it there is no next run. The watch decides
//! nothing; it reports text and the agent judges.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use afkd_engine::inbox::Inbox;
use afkd_engine::jitter;
use afkd_engine::run::RunGate;
use afkd_engine::sync::{lock, StopToken};
use afkd_engine::trigger::{wait_or_poke, RunWait};
use afkd_lang::DurationSpec;

use crate::claim::is_claim;
use crate::spine::Diagnostics;

/// A units half's live view of one claimed unit. It owns a cursor and must never report
/// the same thing twice, since everything goes straight to an agent on every tick.
pub trait UnitWatcher: Send {
    /// Everything said on the unit since the last call, oldest first, rendered for an agent.
    /// A network failure reports nothing and is retried next tick: a run must never fail
    /// because the thing watching it did.
    fn poll(&mut self) -> Vec<String>;

    /// Everything said since the last poll, read once after the last agent stopped, so
    /// nothing it returns was heard. A watcher may override it to say when they arrived.
    fn sweep(&mut self) -> Vec<String> {
        self.poll()
    }
}

/// What reached afkd but no agent: the run is not finished, and the unit earns another
/// round.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unheard {
    /// Messages the run-end sweep turned up: at most one per [`CommentWatcher`] read, since
    /// a read bundles its new comments into one message.
    pub swept: usize,
    /// Messages queued that no agent drained: an agent's stdin closes at a quiet turn
    /// boundary, and what arrives after sits in the inbox.
    pub undrained: usize,
}

impl Unheard {
    /// Whether anything went unheard, and the run therefore is not finished.
    #[must_use]
    pub fn any(self) -> bool {
        self.swept + self.undrained > 0
    }
}

/// One attempt's watch, from the run's side: the [`Inbox`] to hand the run and the handle
/// that stops the polling thread. [`Watch::end`] runs on every path out of the attempt,
/// since a poller left running would talk to the network for the daemon's life.
pub struct Watch {
    inbox: Inbox,
    stop: StopToken,
    /// The poke handle, the [`RunGate`] a doorbell rings to wake this watch's wait.
    gate: Arc<RunGate>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The watcher, shared with the polling thread rather than moved into it, so the sweep
    /// can still ask it after the join.
    watcher: Arc<Mutex<Box<dyn UnitWatcher>>>,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("inbox", &self.inbox)
            .field("stop", &self.stop)
            .field("gate", &self.gate)
            .field("thread", &self.thread)
            .finish_non_exhaustive()
    }
}

impl Watch {
    /// The inbox to stamp onto the attempt's [`RunContext`](afkd_engine::context::RunContext).
    #[must_use]
    pub fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    /// Polls now rather than at the next tick: the doorbell path. A `webhook`, an
    /// `afkd_trigger` step and the `[t]` key reach a busy trigger's `run_now`, which also
    /// rings this, so a comment reaches the agent in the time the request takes. No payload
    /// is read: it means only "look again". Handed out as the gate alone, so a ringer can wake
    /// the watch and nothing else.
    #[must_use]
    pub fn poke_handle(&self) -> Arc<RunGate> {
        Arc::clone(&self.gate)
    }

    /// Stops the polling thread and waits for it; idempotent. The plain teardown, for a run
    /// that panicked; every ordinary path takes [`end_with_sweep`](Self::end_with_sweep).
    pub fn end(mut self) {
        self.stop_thread();
    }

    /// Stops the polling thread, looks once more whatever the interval, and reports what nobody
    /// heard. The read follows the join, so it cannot race the thread. A sweep that cannot
    /// reach the upstream reports nothing, so a flaky network ends the run as before; a
    /// stopped run sweeps nothing, since the daemon is going down.
    #[must_use]
    pub fn end_with_sweep(mut self, stop: &StopToken) -> Unheard {
        self.stop_thread();
        if stop.is_stopped() {
            return Unheard::default();
        }
        // Drain first, so `undrained` is strictly what no agent took.
        let undrained = self.inbox.drain().len();
        let swept = lock(&self.watcher).sweep().len();
        Unheard { swept, undrained }
    }

    /// Trips the watch's own token and waits for the polling thread to leave.
    fn stop_thread(&mut self) {
        self.stop.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Starts watching one claimed unit: polls `watcher` every `interval` until the
/// [`Watch`] ends or `stop` trips, pushing what it reports into an inbox. The wait is the
/// stop token's, so a finished run need not wait out a tick, and a range is re-sampled
/// before every wait so concurrent watches stay de-correlated. The first poll is after
/// one interval: at t=0 the brief was just written from the same data.
#[must_use]
pub fn run_watch(
    watcher: Box<dyn UnitWatcher>,
    interval: DurationSpec,
    stop: &StopToken,
    diag: &Diagnostics,
) -> Watch {
    let inbox = Inbox::attached();
    // Shared, so the run-end sweep asks the same cursor after the join.
    let watcher = Arc::new(Mutex::new(watcher));
    // A child of the run's stop, so a shutdown reaches the thread and `end` can stop it
    // alone.
    let stop = stop.child();
    let gate = Arc::new(RunGate::new());
    let thread = {
        let (stop, diag, gate) = (stop.clone(), diag.clone(), Arc::clone(&gate));
        let (watcher, queue) = (Arc::clone(&watcher), inbox.clone());
        std::thread::spawn(move || loop {
            // The wait elapses on the interval, returns early on a poke, drains on a stop.
            match wait_or_poke(&gate, jitter::sample(&interval), &stop) {
                RunWait::Interrupted => return,
                RunWait::Elapsed | RunWait::RunNow => {
                    // The lock is released before the push, so the sweep never waits on a delivery.
                    let messages = lock(&watcher).poll();
                    for message in messages {
                        diag.narrate(&format!(
                            "afkd: delivering a mid-run message to the running agent ({} bytes)",
                            message.len()
                        ));
                        queue.push(message);
                    }
                }
            }
        })
    };
    Watch {
        inbox,
        stop,
        gate,
        thread: Some(thread),
        watcher,
    }
}

/// One comment as the watch sees it, the neutral shape every upstream's comment maps to:
/// a `String` id, and an identity key apart from the display handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedComment {
    /// The comment's stable identity; the cursor is a set of these.
    pub id: String,
    /// Who wrote it, as the identity key that equals the claim identity when afkd wrote it.
    pub author: String,
    /// Who wrote it, as the display handle the brief attributes it to.
    pub author_name: String,
    /// The body, verbatim.
    pub body: String,
    /// When it was written, for ordering within one poll.
    pub at: SystemTime,
}

/// Fetches the unit's current comments. `None` is a failure to reach the upstream, never an
/// empty thread, so the watch holds its cursor rather than lose a message.
pub type FetchComments = Box<dyn FnMut() -> Option<Vec<WatchedComment>> + Send>;

/// The shared [`UnitWatcher`]: re-read a unit's comments, deliver what is new, and record
/// it in the attempt's brief. The cursor is the set of ids seen, not a timestamp: afkd's
/// own mid-run comments would move a watermark past the human reply that follows, and ids
/// also keep an edited comment from being delivered again.
pub struct CommentWatcher {
    fetch: FetchComments,
    /// The claim identity, whose comments are never delivered back, so an agent never reads
    /// its own question as an instruction.
    me: String,
    /// This attempt's brief.
    brief: PathBuf,
    /// What the claim remembers: the cursor and everything already delivered.
    memory: ClaimMemory,
    /// How a delivered message names the unit ("this work item").
    noun: &'static str,
}

impl std::fmt::Debug for CommentWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommentWatcher")
            .field("me", &self.me)
            .field("brief", &self.brief)
            .field("memory", &self.memory)
            .field("noun", &self.noun)
            .finish_non_exhaustive()
    }
}

/// The watch's cursor. A claim that did not read the thread starts unseeded on a unit that
/// may already have a long one, so the first read establishes a baseline instead of
/// delivering the backlog. A claim that read it and found no comments seeds the cursor
/// with nothing: "empty" and "unseeded" are two things.
#[derive(Debug, Default)]
pub struct WatchCursor {
    /// Every comment id already accounted for.
    seen: HashSet<String>,
    /// Whether the baseline is established.
    seeded: bool,
}

/// What one claim remembers across its attempts: every message delivered, restored into
/// each fresh brief, and the cursor, shared so a round never re-reports what the previous
/// round's sweep found, which would loop until the cap.
#[derive(Debug, Clone, Default)]
pub struct ClaimMemory {
    /// Every message delivered on this **unit**, across attempts.
    pub history: Arc<Mutex<Vec<String>>>,
    /// The cursor every attempt's watcher shares.
    pub cursor: Arc<Mutex<WatchCursor>>,
}

/// What a [`CommentWatcher`] needs that is not the upstream's own: the spine supplies
/// this, the units half the fetch.
#[derive(Debug)]
pub struct WatchSpec<'a> {
    /// The claim identity, whose comments are never delivered back.
    pub me: String,
    /// This attempt's scratch directory, whose brief each delivery is recorded in.
    pub scratch: &'a Path,
    /// What the claim remembers, minted once per claim.
    pub memory: ClaimMemory,
    /// How a delivered message names the unit.
    pub noun: &'static str,
}

/// When a polled message says its comments arrived: the run is still in flight.
const WHILE_WORKING: &str = "while you were working";

/// When a swept message says its comments arrived: after the previous round stopped, so
/// nobody has answered them.
const AFTER_ROUND: &str = "after the previous round finished";

impl CommentWatcher {
    /// A watcher over `fetch`. `seen` is the ids of the comments the claim already read:
    /// `None` when it did not read the thread, so the first read sets the baseline, and
    /// `Some`, even an empty list, when it did, so a comment made since is news. It seeds
    /// only a cursor not yet seeded and never unseeds one, so later attempts inherit where
    /// earlier ones got to. Restores the claim's history into the attempt's fresh brief, so
    /// a retry or a follow-up round does not un-learn what an earlier attempt was told.
    #[must_use]
    pub fn new(fetch: FetchComments, seen: Option<Vec<String>>, spec: WatchSpec<'_>) -> Self {
        {
            // Seed the cursor even past a poisoned lock: a skipped seed would re-deliver the
            // thread the claim already read.
            let mut cursor = lock(&spec.memory.cursor);
            if !cursor.seeded {
                if let Some(seen) = seen {
                    cursor.seen.extend(seen);
                    cursor.seeded = true;
                }
            }
        }
        let watcher = Self {
            fetch,
            me: spec.me,
            brief: spec.scratch.join(crate::TASK_FILE),
            memory: spec.memory,
            noun: spec.noun,
        };
        watcher.restore_history();
        watcher
    }

    /// Re-appends everything already delivered on this unit to the attempt's brief.
    fn restore_history(&self) {
        let history = lock(&self.memory.history);
        for message in history.iter() {
            append_to_brief(&self.brief, message);
        }
    }

    /// One read of the unit, the body of both `poll` and `sweep`, which differ only in `when`.
    fn read(&mut self, when: &str) -> Vec<String> {
        // An unreachable upstream says nothing and holds its cursor.
        let Some(comments) = (self.fetch)() else {
            return Vec::new();
        };

        let fresh = {
            let mut cursor = lock(&self.memory.cursor);
            // The first read of an unseeded watch establishes the baseline: what is already
            // there belongs to the brief's world.
            if !cursor.seeded {
                cursor.seen.extend(comments.iter().map(|c| c.id.clone()));
                cursor.seeded = true;
                return Vec::new();
            }

            let mut fresh: Vec<&WatchedComment> = comments
                .iter()
                .filter(|c| {
                    !cursor.seen.contains(&c.id)
                        && c.author != self.me
                        // A claim marker is the lock's bookkeeping, whoever wrote it; a rival's
                        // would otherwise read as a human speaking.
                        && !is_claim(&c.body)
                })
                .collect();
            // Everything this read saw is accounted for, filtered or not.
            let ids: Vec<String> = comments.iter().map(|c| c.id.clone()).collect();
            if fresh.is_empty() {
                cursor.seen.extend(ids);
                return Vec::new();
            }
            fresh.sort_by_key(|c| c.at);
            cursor.seen.extend(ids);
            fresh
        };

        // One message per read: two comments in one interval are one thing the human said,
        // and splitting them would have the agent answer the first unread of the second.
        let message = format!(
            "A new comment arrived on {} {when}. Read it and take it \
             into account: it may change, narrow, or override what the task brief \
             asked for.{}",
            self.noun,
            comments_section(&fresh)
        );
        // Record before delivering: the inbox hands this to one agent, and the brief carries
        // it to every later agent and attempt. On a sweep it is the only carrier.
        lock(&self.memory.history).push(message.clone());
        append_to_brief(&self.brief, &message);
        vec![message]
    }
}

impl UnitWatcher for CommentWatcher {
    fn poll(&mut self) -> Vec<String> {
        self.read(WHILE_WORKING)
    }

    fn sweep(&mut self) -> Vec<String> {
        self.read(AFTER_ROUND)
    }
}

/// Renders one read's new comments as an attributed section: a `## New comments` rule,
/// then `**{author_name}:** {body}` per comment.
fn comments_section(comments: &[&WatchedComment]) -> String {
    let mut s = String::from("\n\n## New comments\n");
    for comment in comments {
        let _ = writeln!(
            s,
            "\n**{}:** {}",
            comment.author_name,
            comment.body.trim_end()
        );
    }
    s
}

/// Appends one delivered message to the brief under a rule marking it mid-run.
/// Best-effort: the message still reached the agent the inbox handed it to.
fn append_to_brief(brief: &Path, message: &str) {
    let Ok(mut file) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(brief)
    else {
        return;
    };
    let _ = write!(file, "\n\n---\n\n{message}\n");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    /// A watcher that hands out a scripted sequence of polls, one per tick, and counts
    /// how many times it was asked.
    struct Scripted {
        polls: Arc<Mutex<Vec<Vec<String>>>>,
        calls: Arc<AtomicU64>,
    }

    impl UnitWatcher for Scripted {
        fn poll(&mut self) -> Vec<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut polls = lock(&self.polls);
            if polls.is_empty() {
                Vec::new()
            } else {
                polls.remove(0)
            }
        }
    }

    fn scripted(polls: Vec<Vec<&str>>) -> (Scripted, Arc<AtomicU64>) {
        let calls = Arc::new(AtomicU64::new(0));
        let watcher = Scripted {
            polls: Arc::new(Mutex::new(
                polls
                    .into_iter()
                    .map(|p| p.into_iter().map(String::from).collect())
                    .collect(),
            )),
            calls: Arc::clone(&calls),
        };
        (watcher, calls)
    }

    /// A fixed-millisecond cadence, as a spec.
    fn fixed(ms: u64) -> DurationSpec {
        DurationSpec::Fixed(Duration::from_millis(ms))
    }

    /// An hour, as a spec: nothing a sweep test does can produce a tick inside it, so
    /// anything the test observes is provably the sweep's and not a lucky poll.
    fn hourly() -> DurationSpec {
        DurationSpec::Fixed(Duration::from_secs(3600))
    }

    /// Waits for a predicate rather than sleeping a fixed span: the thread is real, so
    /// a fixed sleep is either flaky or slow.
    fn eventually(mut cond: impl FnMut() -> bool) -> bool {
        for _ in 0..400 {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn what_the_watcher_reports_reaches_the_inbox_in_order() {
        let (watcher, _calls) = scripted(vec![vec!["first thing", "second thing"]]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::default());
        let inbox = watch.inbox();
        let mut seen = Vec::new();
        assert!(
            eventually(|| {
                seen.extend(inbox.drain());
                seen.len() >= 2
            }),
            "the watcher's report reached the inbox"
        );
        watch.end();
        assert_eq!(seen, vec!["first thing".to_owned(), "second thing".into()]);
    }

    /// `end` stops the polling: the thread joins, and the poll count stops moving.
    #[test]
    fn ending_the_watch_stops_the_polling() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::default());
        assert!(eventually(|| calls.load(Ordering::SeqCst) >= 2));
        watch.end();
        let settled = calls.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            settled,
            "no poll after the watch ended"
        );
    }

    /// The run's stop reaches the watch too: a daemon shutting down mid-run does not
    /// leave a poller talking to the upstream.
    #[test]
    fn stopping_the_run_stops_the_watch() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::default());
        assert!(eventually(|| calls.load(Ordering::SeqCst) >= 2));
        stop.stop();
        let thread = watch.thread;
        assert!(
            eventually(|| thread
                .as_ref()
                .is_some_and(std::thread::JoinHandle::is_finished)),
            "the watch thread left on the run's stop"
        );
    }

    /// The first poll waits out an interval: at t=0 the brief was just written from
    /// the same data, so an immediate poll could only repeat it.
    #[test]
    fn the_first_poll_waits_one_interval() {
        let (watcher, calls) = scripted(vec![vec!["too early"]]);
        let stop = StopToken::new();
        let watch = run_watch(
            Box::new(watcher),
            fixed(300),
            &stop,
            &Diagnostics::default(),
        );
        let inbox = watch.inbox();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing polled at t≈0");
        assert_eq!(inbox.drain(), [] as [String; 0]);
        watch.end();
    }

    /// The doorbell path: a [`poke`](Watch::poke_handle) — where an inbound `webhook`, an
    /// `afkd_trigger` step and the operator `[t]` key all arrive — makes the watch
    /// poll **now** instead of at the next tick. Asserted against a deliberately long
    /// interval, so a poll inside the test's patience can only be the poke.
    #[test]
    fn a_poke_polls_now_rather_than_at_the_next_tick() {
        let (watcher, calls) = scripted(vec![vec!["said through the doorbell"]]);
        let stop = StopToken::new();
        // An hour: nothing but the poke can produce a poll here.
        let watch = run_watch(
            Box::new(watcher),
            DurationSpec::Fixed(Duration::from_secs(3600)),
            &stop,
            &Diagnostics::default(),
        );
        let inbox = watch.inbox();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing polled yet");

        watch.poke_handle().request();
        let mut seen = Vec::new();
        assert!(
            eventually(|| {
                seen.extend(inbox.drain());
                !seen.is_empty()
            }),
            "the poke produced a poll well inside the hour-long interval"
        );
        assert_eq!(seen, vec!["said through the doorbell".to_owned()]);
        watch.end();
    }

    // --- The run-end sweep ---

    /// A live comment thread standing in for the upstream: what a fetch would return,
    /// plus the two things a sweep test has to read off it — how many times it was
    /// fetched, and whether the upstream is reachable at all.
    #[derive(Default)]
    struct Thread {
        comments: Mutex<Vec<WatchedComment>>,
        fetches: Arc<AtomicU64>,
        unreachable: std::sync::atomic::AtomicBool,
    }

    impl Thread {
        /// A thread already carrying the one comment the claim read, so every watcher
        /// built over it starts **seeded** — the shape a won claim leaves behind, and the one
        /// where a sweep reports rather than baselines.
        fn claimed() -> Arc<Self> {
            let thread = Arc::new(Self::default());
            thread.say("c1", "robin", "the original ask", 100);
            thread
        }

        /// Someone speaks on the unit. `at` orders the comments within one read.
        fn say(self: &Arc<Self>, id: &str, author: &str, body: &str, at: u64) -> &Arc<Self> {
            lock(&self.comments).push(WatchedComment {
                id: id.into(),
                author: author.into(),
                author_name: author.into(),
                body: body.into(),
                at: std::time::UNIX_EPOCH + Duration::from_secs(at),
            });
            self
        }

        fn fetches(&self) -> u64 {
            self.fetches.load(Ordering::SeqCst)
        }

        fn fetch(self: &Arc<Self>) -> FetchComments {
            let thread = Arc::clone(self);
            Box::new(move || {
                thread.fetches.fetch_add(1, Ordering::SeqCst);
                if thread.unreachable.load(Ordering::SeqCst) {
                    return None;
                }
                Some(lock(&thread.comments).clone())
            })
        }
    }

    /// The comment a human writes into the tail window, in the shape that actually
    /// breaks a renderer: multi-line, a fenced block, wide CJK, an emoji and trailing
    /// whitespace. Every sweep assertion below reads this back verbatim.
    const LATE: &str = "别用 30 秒的固定退避 🚨\n\nUse the header the server sends:\n\n\
                        ```toml\n[retry]\nmax_backoff = \"30s\"\n```\n\nand cap it there.   ";

    /// A scratch dir holding a claim-time brief, the way an attempt leaves one.
    fn scratch_with_brief() -> tempfile::TempDir {
        let scratch = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(scratch.path().join(crate::TASK_DIR)).unwrap();
        std::fs::write(
            scratch.path().join(crate::TASK_FILE),
            "修复 #7: the retry storm\n\nThe client retries forever once the token expires.\n",
        )
        .unwrap();
        scratch
    }

    /// A [`CommentWatcher`] over `thread`, sharing `memory`, writing into `scratch`. `seen`
    /// is what the claim read: `None` for a claim that did not read the thread.
    fn comment_watcher(
        thread: &Arc<Thread>,
        seen: Option<&[&str]>,
        memory: &ClaimMemory,
        scratch: &Path,
    ) -> CommentWatcher {
        CommentWatcher::new(
            thread.fetch(),
            seen.map(|ids| ids.iter().map(ToString::to_string).collect()),
            WatchSpec {
                me: "afkd-bot".into(),
                scratch,
                memory: memory.clone(),
                noun: "this card",
            },
        )
    }

    /// A comment written after the last tick reaches nobody by polling — the
    /// interval never elapses here — and is found by the run-end sweep regardless,
    /// rendered under the header that says the previous round had already finished, and
    /// recorded in the claim's memory and the attempt's brief.
    #[test]
    fn a_comment_after_the_last_tick_is_swept_and_never_polled() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, Some(&["c1"]), &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::default());
        let inbox = watch.inbox();

        // The human speaks with the run in flight but past the last tick it will get.
        thread.say("c2", "robin", LATE, 200);
        assert!(inbox.drain().is_empty(), "no poll could have seen it");

        let unheard = watch.end_with_sweep(&stop);
        assert_eq!(
            unheard,
            Unheard {
                swept: 1,
                undrained: 0
            }
        );
        assert!(unheard.any(), "the run is not finished after all");

        let delivered = lock(&memory.history).clone();
        assert_eq!(delivered.len(), 1, "{delivered:?}");
        assert!(
            delivered[0].contains(AFTER_ROUND),
            "the swept message says when it arrived:\n{}",
            delivered[0]
        );
        assert!(
            delivered[0].contains(LATE.trim_end()),
            "…and carries the comment verbatim:\n{}",
            delivered[0]
        );
        let brief = std::fs::read_to_string(scratch.path().join(crate::TASK_FILE)).unwrap();
        assert!(
            brief.starts_with("修复 #7") && brief.contains("max_backoff"),
            "the sweep is recorded under the claim-time brief:\n{brief}"
        );
    }

    /// A sweep that cannot reach the upstream ends the run as if there were no sweep —
    /// no fault, no round. And it holds its cursor: the
    /// comment it could not read is still news to the claim's next watcher, which is
    /// what keeps this assertion from passing vacuously.
    #[test]
    fn a_sweep_that_cannot_reach_the_upstream_reports_nothing() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, Some(&["c1"]), &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::default());
        thread.say("c2", "robin", LATE, 200);
        thread.unreachable.store(true, Ordering::SeqCst);

        assert_eq!(watch.end_with_sweep(&stop), Unheard::default());
        assert_eq!(thread.fetches(), 1, "it did try");

        thread.unreachable.store(false, Ordering::SeqCst);
        let next = scratch_with_brief();
        let mut later = comment_watcher(&thread, Some(&["c1"]), &memory, next.path());
        assert_eq!(later.poll().len(), 1, "the cursor never moved past it");
    }

    /// The second leak in the same window: the pump closes the agent's stdin at
    /// a quiet turn boundary, so a message the watch queued after that sits in the inbox
    /// un-drained and goes down with the run. It counts as unheard on the same footing
    /// as a swept comment.
    #[test]
    fn messages_the_run_never_drained_count_as_unheard() {
        let (watcher, calls) = scripted(vec![vec!["the reviewer never heard this"]]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::default());
        // Two polls: the second wait cannot start until the first poll's push is done.
        assert!(
            eventually(|| calls.load(Ordering::SeqCst) >= 2),
            "it polled"
        );

        let unheard = watch.end_with_sweep(&stop);
        assert_eq!(
            unheard,
            Unheard {
                swept: 0,
                undrained: 1
            }
        );
        assert!(unheard.any());

        // The control leg: the same watch with the inbox actually drained is finished.
        let (watcher, calls) = scripted(vec![vec!["the implementer read this one"]]);
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::default());
        let inbox = watch.inbox();
        assert!(eventually(|| calls.load(Ordering::SeqCst) >= 2));
        assert_eq!(inbox.drain().len(), 1, "an agent took it");
        let unheard = watch.end_with_sweep(&stop);
        assert_eq!(unheard, Unheard::default());
        assert!(!unheard.any());
    }

    /// The cursor belongs to the **claim**, not the attempt. What one attempt's
    /// watch already accounted for is not reported again by the next attempt's poll or
    /// sweep — which is what stops a comment answered in round 1 from earning round 2 —
    /// and the next attempt still gets the text, restored from the claim's history into
    /// its freshly written brief.
    #[test]
    fn one_claims_cursor_survives_its_attempts() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();

        let first = scratch_with_brief();
        let mut round_one = comment_watcher(&thread, Some(&["c1"]), &memory, first.path());
        thread.say("c2", "robin", LATE, 200);
        assert_eq!(round_one.sweep().len(), 1, "round 1's sweep found it");

        // Round 2: a fresh scratch, its brief rewritten from claim-time data.
        let second = scratch_with_brief();
        let mut round_two = comment_watcher(&thread, Some(&["c1"]), &memory, second.path());
        assert!(round_two.poll().is_empty(), "not polled a second time");
        assert!(round_two.sweep().is_empty(), "nor swept a second time");

        let brief = std::fs::read_to_string(second.path().join(crate::TASK_FILE)).unwrap();
        assert!(
            brief.contains("max_backoff") && brief.contains(AFTER_ROUND),
            "round 2's brief carries what round 1's sweep found:\n{brief}"
        );
    }

    /// A cursor that took its baseline on an empty thread is seeded, and stays so: the next
    /// attempt's watcher does not take what was said since as a new baseline.
    #[test]
    fn a_baselined_empty_cursor_stays_seeded_across_attempts() {
        let thread = Arc::new(Thread::default());
        let memory = ClaimMemory::default();

        let first = scratch_with_brief();
        let mut round_one = comment_watcher(&thread, None, &memory, first.path());
        assert!(
            round_one.poll().is_empty(),
            "the first read sets the baseline"
        );

        thread.say("c1", "robin", LATE, 200);
        let second = scratch_with_brief();
        let mut round_two = comment_watcher(&thread, None, &memory, second.path());
        assert_eq!(
            round_two.poll().len(),
            1,
            "c1 arrived after the baseline and is news"
        );
    }

    /// A claim that read an empty thread says so, and the first comment after that is
    /// news rather than the baseline.
    #[test]
    fn a_claim_that_read_an_empty_thread_delivers_the_first_comment() {
        let thread = Arc::new(Thread::default());
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let mut watcher = comment_watcher(&thread, Some(&[]), &memory, scratch.path());

        thread.say("c1", "robin", LATE, 200);
        let swept = watcher.sweep();
        assert_eq!(swept.len(), 1, "{swept:?}");
        assert!(
            swept[0].contains(LATE.trim_end()),
            "the comment arrives verbatim:\n{}",
            swept[0]
        );
    }

    /// A panic while the claim's history is held poisons it, and the history still records
    /// what round 1 delivers and restores it into round 2's brief.
    #[test]
    fn a_poisoned_history_still_records_and_restores_a_delivered_comment() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let history = Arc::clone(&memory.history);
        std::thread::spawn(move || {
            let _held = lock(&history);
            panic!("a panic while the history is held");
        })
        .join()
        .expect_err("the poisoning thread panicked");
        assert!(memory.history.is_poisoned(), "the history is poisoned");

        let first = scratch_with_brief();
        let mut round_one = comment_watcher(&thread, Some(&["c1"]), &memory, first.path());
        thread.say("c2", "robin", LATE, 200);
        assert_eq!(round_one.sweep().len(), 1, "round 1's sweep found it");

        let delivered = lock(&memory.history).clone();
        assert_eq!(delivered.len(), 1, "{delivered:?}");
        assert!(
            delivered[0].contains(LATE.trim_end()),
            "the history carries the comment verbatim:\n{}",
            delivered[0]
        );

        let second = scratch_with_brief();
        let _round_two = comment_watcher(&thread, Some(&["c1"]), &memory, second.path());
        let brief = std::fs::read_to_string(second.path().join(crate::TASK_FILE)).unwrap();
        assert!(
            brief.contains("max_backoff") && brief.contains(AFTER_ROUND),
            "round 2's brief carries what round 1's sweep found:\n{brief}"
        );
    }

    /// The grooming path's own seal must not become its own trigger: the last thing a
    /// discuss run does is post afkd's closing word, and a rival worker's claim marker
    /// can land in the same window. Neither is conversation, so neither earns a round.
    #[test]
    fn afkds_own_closing_word_earns_no_round() {
        let thread = Thread::claimed();
        thread.say("c2", "afkd-bot", "Here is what I found. …", 200);
        thread.say(
            "c3",
            "rival-bot",
            &format!("{} owner=rival-bot", crate::claim::CLAIM_MARKER),
            250,
        );
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, Some(&["c1"]), &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::default());

        assert_eq!(watch.end_with_sweep(&stop), Unheard::default());
        assert!(lock(&memory.history).is_empty());
    }

    /// **Parity.** A polled message and a swept one are the same render of the same
    /// comments, differing only in the clause that says when they arrived — asserted
    /// over one adversarial read (two comments at once, one multi-line with a fenced
    /// block, wide CJK and an emoji, one long single line, one with an empty body) by
    /// transforming the polled text into the swept one, not by two hand-written
    /// expectations.
    #[test]
    fn a_swept_message_and_a_polled_one_differ_only_in_their_header() {
        let fixture = || {
            let thread = Thread::claimed();
            thread.say("c2", "robin", LATE, 200);
            thread.say("c3", "Åsa Öberg", &"a ".repeat(400), 210);
            thread.say("c4", "robin", "", 220);
            thread
        };
        let polled = {
            let scratch = scratch_with_brief();
            let mut w = comment_watcher(
                &fixture(),
                Some(&["c1"]),
                &ClaimMemory::default(),
                scratch.path(),
            );
            w.poll()
        };
        let swept = {
            let scratch = scratch_with_brief();
            let mut w = comment_watcher(
                &fixture(),
                Some(&["c1"]),
                &ClaimMemory::default(),
                scratch.path(),
            );
            w.sweep()
        };
        assert_eq!(
            polled.len(),
            1,
            "one message per read, three comments in it"
        );
        assert_eq!(
            polled[0].replace(WHILE_WORKING, AFTER_ROUND),
            swept[0],
            "the two reads render the same comments the same way"
        );
        assert!(
            polled[0].contains("Åsa Öberg") && polled[0].contains("max_backoff"),
            "…over a fixture with something in it:\n{}",
            polled[0]
        );
    }

    // --- The comments section ---

    /// A comment as the section renders it: only the display handle and the body are
    /// read.
    fn said(author_name: &str, body: &str) -> WatchedComment {
        WatchedComment {
            id: String::new(),
            author: String::new(),
            author_name: author_name.into(),
            body: body.into(),
            at: std::time::UNIX_EPOCH,
        }
    }

    /// The inputs that actually break a formatter: a multi-line body (whose interior
    /// newlines must survive), trailing whitespace (normalized to exactly one blank
    /// line between paragraphs), wide CJK + emoji, a body that itself contains `**`
    /// so the prefix is not confusable with the body's own markup, and an author
    /// whose handle is not ASCII.
    #[test]
    fn adversarial_bodies_keep_their_shape_and_gain_only_the_prefix() {
        let alice = said(
            "alice",
            "first line\nsecond line\n\nthird after a gap   \n\n\n",
        );
        let chan = said(
            "陳大文",
            "看起来不对 🚨 — the **bold** claim in §2 is wrong",
        );
        let bob = said("bob", "");
        let s = comments_section(&[&alice, &chan, &bob]);
        assert_eq!(
            s,
            "\n\n## New comments\n\
             \n**alice:** first line\nsecond line\n\nthird after a gap\n\
             \n**陳大文:** 看起来不对 🚨 — the **bold** claim in §2 is wrong\n\
             \n**bob:** \n"
        );
        // The interior blank line is the body's own; it is not swallowed.
        assert!(s.contains("second line\n\nthird after a gap"), "{s}");
    }
}
