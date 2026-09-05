//! The **mid-run watch**: re-reading a claimed unit while its own run is still in
//! flight, so a human who speaks after the brief was written is heard by the agent
//! already working on it.
//!
//! Every brief this crate writes is a snapshot. [`feedback::delta`](crate::feedback)
//! decides what a unit carries *at claim time*, the spine writes it into `task.md`,
//! and the run then reads it once and works from it — for as long as the work takes,
//! which for a real coding task is many minutes. Anything said inside that window is
//! invisible to the run it is about. On a unit whose terminal lifecycle closes it,
//! it is invisible for good.
//!
//! This module closes that window. A vendor opens a [`UnitWatcher`] over its claimed
//! unit; [`run_watch`] drives it on a timer for the extent of one attempt and pushes
//! what it reports into the fire's [`Inbox`], where the worker provider delivers it
//! into the live conversation.
//!
//! **The tail is swept, not deferred.** The interval leaves a blind tail at the end of
//! every run, and the last agent's stdin closes before the run does, so a message can
//! be polled and still be heard by nobody. So the spine looks once more when the agents
//! have stopped — [`Watch::end_with_sweep`], whatever the interval was — and counts
//! what that read turns up together with whatever is still undrained in the inbox as
//! [`Unheard`]. Unheard text earns the unit another round of the same fire, with the
//! text already restored into the fresh brief. Only what lands after the sweep waits
//! for the unit's next fire — and on a unit whose terminal lifecycle closes it there is
//! no next fire, which is the whole reason the sweep exists.
//!
//! **What it is not.** It does not decide anything: not whether the unit is eligible,
//! not whether the run should stop, not what the agent does with what it hears. The
//! watcher reports text; the agent is told, and the agent judges. Nor does it replace
//! the claim-time delta.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use afkd_config::DurationSpec;
use afkd_engine::fire::FireGate;
use afkd_engine::inbox::{Inbox, InboxSource, QueueInbox};
use afkd_engine::jitter;
use afkd_engine::sync::StopToken;
use afkd_engine::trigger::{wait_or_poke, FireWait};

use crate::claim::is_claim;
use crate::feedback::{render_feedback_section, FeedbackItem};
use crate::Diagnostics;

/// A vendor's live view of one claimed unit, polled while its run is in flight.
///
/// Implementations own a **cursor** (the newest thing they have already reported) and
/// are responsible for never reporting the same thing twice: the spine polls on a
/// timer and hands everything straight to an agent, so a watcher that re-reports its
/// backlog would repeat itself into the conversation on every tick.
///
/// `&mut self` because advancing that cursor is the point. `Send` because the poll
/// runs on its own thread beside the run.
pub trait UnitWatcher: Send {
    /// Everything said on the unit since the last call, oldest-first, already
    /// rendered for an agent to read. Empty is the ordinary answer, and the one every
    /// tick of a quiet unit gives.
    ///
    /// Network failures are the implementation's to swallow: a watch that cannot
    /// reach the forge reports nothing and is tried again next tick. A run must never
    /// fail because the thing watching it did.
    fn poll(&mut self) -> Vec<String>;

    /// Everything said on the unit since the last poll, read once at the end of the
    /// run — after the last agent has stopped, so nothing this returns was heard by
    /// anyone. Defaults to [`poll`](Self::poll); a watcher that renders its findings
    /// for an agent overrides it to say when they arrived.
    fn sweep(&mut self) -> Vec<String> {
        self.poll()
    }
}

/// What reached afkd but no agent: the run is not finished after all, and the unit has
/// earned another round of the same fire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unheard {
    /// Comments the run-end sweep turned up — said after the last tick, or between it
    /// and the moment the last agent stopped.
    pub swept: usize,
    /// Messages the polling thread queued that no agent ever drained: the pump closes
    /// an agent's stdin at a quiet turn boundary, and what arrives after that sits in
    /// the inbox until the run tears down.
    pub undrained: usize,
}

impl Unheard {
    /// Nobody was left unheard — the ordinary answer, and the one a quiet unit gives.
    pub fn none() -> Self {
        Self::default()
    }

    /// Whether anything went unheard, and the run therefore is not finished.
    pub fn any(self) -> bool {
        self.swept + self.undrained > 0
    }
}

/// One attempt's watch, from the fire's side: the [`Inbox`] to hand the run, and the
/// handle that stops the polling thread.
///
/// The stop is **not optional and not deferred to `Drop`**: the thread holds a client
/// and talks to the network, and a service that starts one per attempt and never ends
/// them would accumulate pollers for the life of the daemon. [`Watch::end`] is called
/// on every path out of the attempt.
pub struct Watch {
    inbox: Inbox,
    stop: StopToken,
    /// The **poke** handle: the same [`FireGate`] an operator `[t]` and an
    /// `afkd_trigger` already ride, here waking the watch's own wait instead of a
    /// drive loop's. It is what makes a webhook useful *during* a run — see
    /// [`Watch::poke`].
    gate: Arc<FireGate>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The watcher itself, **shared** with the polling thread rather than moved into
    /// it, so [`end_with_sweep`](Self::end_with_sweep) still has something to ask once
    /// the thread has joined. Uncontended by construction: the sweep runs after the
    /// join, and nothing else holds this.
    watcher: Arc<Mutex<Box<dyn UnitWatcher>>>,
    /// The queue behind [`inbox`](Self::inbox), kept so the sweep can count what the
    /// run left in it.
    queue: Arc<QueueInbox>,
}

impl Watch {
    /// The inbox to stamp onto the attempt's [`RunContext`](afkd_engine::context::RunContext).
    pub fn inbox(&self) -> Inbox {
        self.inbox.clone()
    }

    /// Poll **now** rather than at the next tick — the doorbell path.
    ///
    /// The mechanism: A forge trigger's [`fire`](afkd_engine::trigger::Trigger::fire)
    /// — what an inbound `webhook`, an `afkd_trigger` step, and the operator's `[t]`
    /// key all resolve to — already wakes an *idle* trigger to poll at once. On a
    /// **busy** one that call could previously do nothing but queue one follow-up fire
    /// behind the run in flight. Routing it here as well means the same doorbell also
    /// re-reads the unit the run is working on, so a comment posted through a
    /// webhook-backed forge reaches the agent in the time the HTTP request takes
    /// rather than at the end of the `follow_comments` interval.
    ///
    /// No payload is read and no new trust surface opens: the delivery says only
    /// "something changed, look again", which is exactly what the doorbell already
    /// meant.
    ///
    /// The capability is handed out as a [`WatchPoke`] rather than as the whole
    /// [`Watch`], so whoever rings the doorbell can wake the watch and nothing else —
    /// not end it, not read its inbox.
    pub fn poke_handle(&self) -> Arc<WatchPoke> {
        Arc::new(WatchPoke {
            gate: Arc::clone(&self.gate),
        })
    }

    /// Stop the polling thread and wait for it to leave. Idempotent, and safe to call
    /// on a watch whose thread has already ended.
    ///
    /// The plain teardown, kept for the path that cannot ask anything of the forge: a
    /// run that panicked. Every ordinary path takes
    /// [`end_with_sweep`](Self::end_with_sweep) instead.
    pub fn end(mut self) {
        self.stop_thread();
    }

    /// Stop the polling thread, then look once more regardless of the interval, and
    /// report what nobody heard: what that last read turned up, plus whatever is still
    /// sitting undelivered in the inbox.
    ///
    /// The read happens **after** the join, so it cannot race the polling thread and
    /// cannot be raced by it: what it finds is by construction what arrived too late
    /// for any agent. A sweep that cannot reach the forge reports nothing —
    /// [`CommentWatcher::poll`] swallows a failed fetch by contract — so a flaky
    /// network ends the fire exactly as it did before the sweep existed, rather than
    /// holding a claim open.
    ///
    /// A stopped run sweeps nothing — the daemon is going down, and a network read
    /// here would only delay it.
    pub fn end_with_sweep(mut self, stop: &StopToken) -> Unheard {
        self.stop_thread();
        if stop.is_stopped() {
            return Unheard::none();
        }
        // Drain first: `undrained` is then strictly what the polling thread queued and
        // no agent took. Both reads are after the join, so neither can move under us.
        let undrained = self.queue.drain().len();
        let swept = crate::lock(&self.watcher).sweep().len();
        Unheard { swept, undrained }
    }

    /// Trip the watch's own token and wait for the polling thread to leave.
    fn stop_thread(&mut self) {
        self.stop.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The poke-only half of a [`Watch`], handed to whoever routes doorbells. Holds the
/// gate and nothing else, so ringing cannot end a watch or read what it collected.
pub struct WatchPoke {
    gate: Arc<FireGate>,
}

impl WatchPoke {
    /// Wake the watch: poll now rather than at the next tick. See [`Watch::poke`].
    pub fn poke(&self) {
        self.gate.request();
    }
}

/// Start watching one claimed unit: poll `watcher` on the `interval` cadence until
/// the returned [`Watch`] is [ended](Watch::end) or `stop` trips, pushing everything
/// it reports into an inbox for the run to read.
///
/// The interval is served by the stop token's own timed wait, not a bare sleep, so a
/// run that finishes (or a daemon that shuts down) does not wait out a whole tick
/// before the thread leaves. A [`DurationSpec::Range`] is **re-sampled before every
/// wait**, not once for the watch: several units running at the same time would
/// otherwise keep whatever offset their first draw gave them and stay in lockstep for
/// the rest of their runs.
///
/// The **first poll happens after one interval, never immediately**: at t=0 the
/// attempt has just written its brief from the same data this would read, so an
/// immediate poll could only re-deliver what the agent is already looking at.
pub fn run_watch(
    watcher: Box<dyn UnitWatcher>,
    interval: DurationSpec,
    stop: &StopToken,
    diag: &Diagnostics,
) -> Watch {
    let queue = Arc::new(QueueInbox::new());
    let inbox = Inbox::new(Arc::clone(&queue) as Arc<dyn InboxSource>);
    // Shared with the thread rather than moved into it: the run-end sweep asks the same
    // watcher, with the same cursor, once the thread has joined.
    let watcher = Arc::new(Mutex::new(watcher));
    // A child of the run's stop, so a daemon shutdown reaches this thread too and
    // `end` can stop the watch alone without touching the run's token.
    let stop = stop.child();
    let gate = Arc::new(FireGate::new());
    let thread = {
        let (stop, diag, gate) = (stop.clone(), diag.clone(), Arc::clone(&gate));
        let (watcher, queue) = (Arc::clone(&watcher), Arc::clone(&queue));
        std::thread::spawn(move || loop {
            // The same wait the drive loops use: it elapses on the interval, returns
            // early on a `poke` (the doorbell), and drains on a stop. A range is
            // re-sampled per wait so concurrent watches de-correlate.
            match wait_or_poke(&gate, jitter::sample(&interval), &stop) {
                FireWait::Interrupted => return,
                FireWait::Elapsed | FireWait::Fired => {
                    // The lock is released before the push, so the sweep after a join
                    // never waits on a tick's delivery.
                    let messages = crate::lock(&watcher).poll();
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
        queue,
    }
}

/// One comment as the watch sees it: the vendor-neutral shape every forge's own
/// comment type maps onto at the fetch site.
///
/// Deliberately not [`units::IssueComment`](crate::units::IssueComment): trello's id
/// is a string and its author is a member id distinct from the display name, so the
/// one shape that fits all four vendors carries a `String` id and separates the
/// **identity** key from the **display** handle. Two forges whose comments are the
/// same shape still map through one definition here rather than two watchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchedComment {
    /// The comment's stable identity, however the vendor spells it. The watch's
    /// cursor is a set of these.
    pub id: String,
    /// Who wrote it, as an **identity key** — the value that equals the claim
    /// identity when afkd wrote it. Never shown.
    pub author: String,
    /// Who wrote it, as a **display handle** — what the brief attributes the comment
    /// to. Equal to `author` on the forges whose login is both.
    pub author_name: String,
    /// The body, verbatim.
    pub body: String,
    /// When it was written, for ordering within one poll.
    pub at: SystemTime,
}

impl From<crate::units::IssueComment> for WatchedComment {
    /// The three forges whose comment *is* [`units::IssueComment`](crate::units)
    /// (gitea and github share the type outright) map onto the watch's shape
    /// identically: the login is both the identity key and the display handle, and
    /// ordering within a poll is by creation. Defined once here so the two vendors
    /// cannot drift a field at a time — which is exactly what this crate's `units`
    /// module exists to prevent.
    fn from(c: crate::units::IssueComment) -> Self {
        Self {
            id: c.id.to_string(),
            author: c.user.login.clone(),
            author_name: c.user.login,
            body: c.body,
            at: c.created_at,
        }
    }
}

/// Fetch the unit's current comments. `None` is a failure to reach the forge — never
/// an empty thread — so the watch can tell "nothing new" from "could not look" and
/// hold its cursor rather than lose a message.
pub type FetchComments = Box<dyn FnMut() -> Option<Vec<WatchedComment>> + Send>;

/// The shared [`UnitWatcher`]: re-read a unit's comments, deliver what is new, and
/// record it in the attempt's brief. Every forge vendor's watch is this, plus a
/// closure that fetches and maps its own comment type.
///
/// **The cursor is the set of comment ids seen, not a timestamp watermark.** The two
/// differ exactly where it matters: afkd's own comments move a watermark forward, so
/// a bot that speaks mid-run (an ask, a claim marker, a progress note) would swallow
/// the human reply that follows it. Ids cannot be swallowed, and they also make the
/// watch idempotent under an edit — a comment already delivered is not delivered
/// again because someone fixed a typo in it.
pub struct CommentWatcher {
    fetch: FetchComments,
    /// The claim identity. afkd's own comments are never delivered back to it: an
    /// agent that posts an ask mid-run must not read its own question as an
    /// instruction.
    me: String,
    /// This attempt's brief.
    brief: PathBuf,
    /// What the **claim** remembers: the cursor this watcher advances, and everything
    /// already delivered on the unit.
    memory: ClaimMemory,
    /// The sentence that heads a delivered message, naming the unit in the vendor's
    /// own words ("this issue", "this card", "this pull request").
    noun: &'static str,
}

/// The watch's cursor: which comments have been accounted for, and whether the
/// baseline is established at all.
///
/// A claim that read no comments starts with an empty cursor on a unit that may
/// already have a long thread; the first read then establishes the baseline instead of
/// delivering the whole backlog as news — which is why "empty" and "unseeded" are two
/// fields and not one.
#[derive(Default)]
pub struct WatchCursor {
    /// Every comment id already accounted for.
    seen: HashSet<String>,
    /// Whether the baseline is established.
    seeded: bool,
}

/// What one claim remembers across its attempts: every message already delivered on
/// the unit (restored into each fresh brief) and the watch's cursor, so a comment
/// accounted for by one attempt is never re-reported by the next.
///
/// The cursor used to be per **watcher**, i.e. per attempt, which was harmless while a
/// second attempt only happened after a fault. With the run-end sweep earning the unit
/// another *round*, a per-attempt cursor would let round 2 re-report what round 1's
/// sweep already found — and the rounds would then stop only at the cap.
#[derive(Clone, Default)]
pub struct ClaimMemory {
    /// Every message delivered on this **unit**, across attempts.
    pub history: Arc<Mutex<Vec<String>>>,
    /// The cursor every attempt's watcher shares.
    pub cursor: Arc<Mutex<WatchCursor>>,
}

/// Everything a [`CommentWatcher`] needs that is *not* vendor-specific, bundled
/// because these five travel together through every vendor's `watch_unit` and
/// pushed four of them past clippy's argument-count line individually.
///
/// The split is the same one the module draws everywhere else: the vendor supplies
/// the fetch (its client, its locator, its comment type), the spine supplies this.
pub struct WatchSpec<'a> {
    /// The claim identity. afkd's own comments are never delivered back to it: an
    /// agent that posts an ask mid-run must not read its own question as an
    /// instruction.
    pub me: String,
    /// This attempt's scratch directory, whose brief each delivery is recorded in.
    pub scratch: &'a Path,
    /// What the claim remembers — the delivery history and the cursor. The spine mints
    /// one per **claim**, so a retry attempt can recover what an earlier one was told
    /// and cannot be told it a second time (see [`CommentWatcher::new`]).
    pub memory: ClaimMemory,
    /// How a delivered message names the unit ("this issue", "this card", …). The
    /// vendors whose one module serves two triggers pass their own.
    pub noun: &'static str,
}

/// When a **polled** message says its comments arrived: the run is still in flight and
/// an agent is reading this as it works.
const WHILE_WORKING: &str = "while you were working";

/// When a **swept** message says its comments arrived: after the last agent of the
/// previous round stopped, so nobody has answered them — they are the next round's
/// first news, restored into its brief.
const AFTER_ROUND: &str = "after the previous round finished";

impl CommentWatcher {
    /// A watcher over `fetch`, with the claim's cursor seeded from the ids the claim
    /// already read (empty when it read none) and the rest supplied by the spine as a
    /// [`WatchSpec`].
    ///
    /// The seeding is **only while the cursor is still empty**: the first watcher of a
    /// claim establishes the baseline, and every later attempt of the same claim
    /// inherits where its predecessors got to rather than resetting to claim time.
    ///
    /// Restores the memory's history into the attempt's brief on the way out, so a
    /// **retry or a follow-up round** — which mints a fresh scratch and rewrites its
    /// brief from claim-time data — does not silently un-learn what an earlier attempt
    /// was told, or what the previous round's sweep turned up.
    pub fn new(
        fetch: FetchComments,
        seen: impl IntoIterator<Item = impl ToString>,
        spec: WatchSpec<'_>,
    ) -> Self {
        {
            // `crate::lock` rather than the best-effort `let Ok(..) else` the brief
            // writes use: a silently skipped cursor here would re-deliver comments,
            // which is worse than a missing line in a scratch file.
            let mut cursor = crate::lock(&spec.memory.cursor);
            if cursor.seen.is_empty() {
                cursor
                    .seen
                    .extend(seen.into_iter().map(|id| id.to_string()));
                cursor.seeded = !cursor.seen.is_empty();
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

    /// Re-append everything already delivered on this unit to the attempt's brief.
    /// A no-op on the first attempt, whose history is empty.
    fn restore_history(&self) {
        let Ok(history) = self.memory.history.lock() else {
            return;
        };
        for message in history.iter() {
            append_to_brief(&self.brief, message);
        }
    }

    /// One read of the unit — the whole body of both [`poll`](UnitWatcher::poll) and
    /// [`sweep`](UnitWatcher::sweep), which differ only in the `when` their header
    /// says the comments arrived.
    fn read(&mut self, when: &str) -> Vec<String> {
        // A forge that cannot be reached this tick says nothing and holds its cursor:
        // the run continues, and the next tick tries again. Never a fault — a run must
        // not fail because the thing watching it did. The same swallow is what makes a
        // sweep that cannot reach the forge end the fire as it did before.
        let Some(comments) = (self.fetch)() else {
            return Vec::new();
        };

        let items = {
            let mut cursor = crate::lock(&self.memory.cursor);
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
                        // A claim marker is the lock's bookkeeping, never conversation,
                        // whoever authored it — a rival's carries a different identity
                        // and would otherwise read as a human speaking.
                        && !is_claim(&c.body)
                })
                .collect();
            // Everything this read saw is accounted for, including what was filtered
            // out: a marker or afkd's own comment must not be reconsidered next tick,
            // nor by the sweep.
            let ids: Vec<String> = comments.iter().map(|c| c.id.clone()).collect();
            if fresh.is_empty() {
                cursor.seen.extend(ids);
                return Vec::new();
            }
            fresh.sort_by_key(|c| c.at);
            let items: Vec<FeedbackItem> = fresh
                .into_iter()
                .map(|c| FeedbackItem {
                    author: c.author_name.clone(),
                    body: c.body.clone(),
                })
                .collect();
            cursor.seen.extend(ids);
            items
        };

        // One message per read, not one per comment: two comments written in the same
        // interval are one thing the human said, and splitting them into separate turns
        // would make the agent answer the first without having read the second.
        let message = self.render(when, &items);
        // Record before delivering. The inbox hands this to exactly ONE agent, and a
        // run is often several (an implementer, a reviewer, another implementer); the
        // brief is what carries it to every agent after the one that received it, and
        // into a retry attempt. On a sweep it is the *only* carrier — nobody is
        // listening on the inbox any more — and the next round's brief is written from
        // it.
        if let Ok(mut history) = self.memory.history.lock() {
            history.push(message.clone());
        }
        append_to_brief(&self.brief, &message);
        vec![message]
    }

    /// Render one read's new comments as the message an agent reads: a header saying
    /// where it came from and `when` it arrived, then the shared attributed-feedback
    /// section every brief in this crate uses, so a mid-run message and a brief read
    /// the same way.
    ///
    /// One renderer for both reads by construction: a polled message and a swept one
    /// can differ in the `when` clause and in nothing else.
    fn render(&self, when: &str, items: &[FeedbackItem]) -> String {
        format!(
            "A new comment arrived on {} {when}. Read it and take it \
             into account: it may change, narrow, or override what the task brief \
             asked for.{}",
            self.noun,
            render_feedback_section("New comments", items)
        )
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

/// Append one delivered message to the attempt's brief, under a rule that marks it as
/// having arrived mid-run so a reader can tell it from the claim-time task.
///
/// Best-effort, like every other scratch write on this path: a brief that cannot be
/// appended to is not worth failing a run over, and the message still reached the
/// agent the inbox handed it to.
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
            let mut polls = self.polls.lock().unwrap();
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

    /// Wait for a predicate rather than sleeping a fixed span: the thread is real, so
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
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::new());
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
        assert_eq!(seen, vec!["first thing".to_string(), "second thing".into()]);
    }

    /// A quiet unit is the common case: the watch runs, reports nothing, and costs the
    /// run nothing.
    #[test]
    fn a_quiet_unit_delivers_nothing() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::new());
        let inbox = watch.inbox();
        assert!(
            eventually(|| calls.load(Ordering::SeqCst) >= 3),
            "it polled"
        );
        assert!(inbox.drain().is_empty(), "and had nothing to say");
        watch.end();
    }

    /// `end` stops the polling: the thread joins, and the poll count stops moving.
    #[test]
    fn ending_the_watch_stops_the_polling() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::new());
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
    /// leave a poller talking to the forge.
    #[test]
    fn stopping_the_run_stops_the_watch() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::new());
        assert!(eventually(|| calls.load(Ordering::SeqCst) >= 2));
        stop.stop();
        let thread = watch.thread;
        assert!(
            eventually(|| thread.as_ref().is_some_and(|t| t.is_finished())),
            "the watch thread left on the run's stop"
        );
    }

    /// The first poll waits out an interval: at t=0 the brief was just written from
    /// the same data, so an immediate poll could only repeat it.
    #[test]
    fn the_first_poll_waits_one_interval() {
        let (watcher, calls) = scripted(vec![vec!["too early"]]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(300), &stop, &Diagnostics::new());
        let inbox = watch.inbox();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing polled at t≈0");
        assert!(inbox.drain().is_empty());
        watch.end();
    }

    /// The doorbell path: a [`poke`](Watch::poke) — where an inbound `webhook`, an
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
            &Diagnostics::new(),
        );
        let inbox = watch.inbox();
        assert_eq!(calls.load(Ordering::SeqCst), 0, "nothing polled yet");

        watch.poke_handle().poke();
        let mut seen = Vec::new();
        assert!(
            eventually(|| {
                seen.extend(inbox.drain());
                !seen.is_empty()
            }),
            "the poke produced a poll well inside the hour-long interval"
        );
        assert_eq!(seen, vec!["said through the doorbell".to_string()]);
        watch.end();
    }

    /// The poke-only handle rings the same bell — this is what the trigger publishes
    /// while a run is in flight, and it must work from a clone held elsewhere.
    #[test]
    fn the_poke_handle_wakes_the_watch_it_came_from() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(
            Box::new(watcher),
            DurationSpec::Fixed(Duration::from_secs(3600)),
            &stop,
            &Diagnostics::new(),
        );
        let handle = watch.poke_handle();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        handle.poke();
        assert!(
            eventually(|| calls.load(Ordering::SeqCst) >= 1),
            "the detached handle woke the watch"
        );
        watch.end();
    }

    /// A poke that lands while no watch is running must not be remembered into the
    /// next one: `end` drains the gate, so a fresh watch starts quiet.
    #[test]
    fn ending_a_watch_drains_a_pending_poke() {
        let (watcher, calls) = scripted(vec![]);
        let stop = StopToken::new();
        let watch = run_watch(
            Box::new(watcher),
            DurationSpec::Fixed(Duration::from_secs(3600)),
            &stop,
            &Diagnostics::new(),
        );
        watch.end();
        let settled = calls.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            settled,
            "no poll after the watch ended"
        );
    }

    // --- The run-end sweep ---

    /// A live comment thread standing in for the forge: what a fetch would return, plus
    /// the two things a sweep test has to read off it — how many times it was fetched,
    /// and whether the forge is reachable at all.
    #[derive(Default)]
    struct Thread {
        comments: Mutex<Vec<WatchedComment>>,
        fetches: Arc<AtomicU64>,
        unreachable: std::sync::atomic::AtomicBool,
    }

    impl Thread {
        /// A thread already carrying the one comment the claim read, so every watcher
        /// built over it starts **seeded** — the shape trello leaves behind, and the one
        /// where a sweep reports rather than baselines.
        fn claimed() -> Arc<Self> {
            let thread = Arc::new(Self::default());
            thread.say("c1", "robin", "the original ask", 100);
            thread
        }

        /// Someone speaks on the unit. `at` orders the comments within one read.
        fn say(self: &Arc<Self>, id: &str, author: &str, body: &str, at: u64) -> &Arc<Self> {
            crate::lock(&self.comments).push(WatchedComment {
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
                Some(crate::lock(&thread.comments).clone())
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
        std::fs::write(
            scratch.path().join(crate::TASK_FILE),
            "修复 #7: the retry storm\n\nThe client retries forever once the token expires.\n",
        )
        .unwrap();
        scratch
    }

    /// A [`CommentWatcher`] over `thread`, sharing `memory`, writing into `scratch`.
    fn comment_watcher(
        thread: &Arc<Thread>,
        seen: &[&str],
        memory: &ClaimMemory,
        scratch: &Path,
    ) -> CommentWatcher {
        CommentWatcher::new(
            thread.fetch(),
            seen.to_vec(),
            WatchSpec {
                me: "afkd-bot".into(),
                scratch,
                memory: memory.clone(),
                noun: "this card",
            },
        )
    }

    /// A comment written after the last tick reaches nobody by polling — the interval
    /// never elapses here — and is found by the run-end sweep regardless, rendered
    /// under the header that says the previous round had already finished, and recorded
    /// in the claim's memory and the attempt's brief.
    #[test]
    fn a_comment_after_the_last_tick_is_swept_and_never_polled() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, &["c1"], &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::new());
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

        let delivered = crate::lock(&memory.history).clone();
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

    /// The overwhelming majority: nothing was said, so the sweep costs one comment
    /// read and reports nothing.
    #[test]
    fn a_quiet_unit_sweeps_nothing_for_one_extra_read() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, &["c1"], &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::new());

        let unheard = watch.end_with_sweep(&stop);
        assert_eq!(unheard, Unheard::none());
        assert!(!unheard.any());
        assert_eq!(thread.fetches(), 1, "exactly one extra comment read");
        assert!(crate::lock(&memory.history).is_empty());
    }

    /// A daemon going down does not spend a network read on the way out, and reports
    /// nothing — the round loop is breaking on the stop regardless.
    #[test]
    fn a_stopped_run_neither_sweeps_nor_reports() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, &["c1"], &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::new());
        thread.say("c2", "robin", LATE, 200);

        stop.stop();
        assert_eq!(watch.end_with_sweep(&stop), Unheard::none());
        assert_eq!(thread.fetches(), 0, "no board call on the way down");
    }

    /// A sweep that cannot reach the forge ends the fire exactly as it did before
    /// the sweep existed — no fault, no round. And it holds its cursor: the comment
    /// it could not read is still news to the claim's next watcher, which is what
    /// keeps this assertion from passing vacuously.
    #[test]
    fn a_sweep_that_cannot_reach_the_forge_reports_nothing() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, &["c1"], &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::new());
        thread.say("c2", "robin", LATE, 200);
        thread.unreachable.store(true, Ordering::SeqCst);

        assert_eq!(watch.end_with_sweep(&stop), Unheard::none());
        assert_eq!(thread.fetches(), 1, "it did try");

        thread.unreachable.store(false, Ordering::SeqCst);
        let next = scratch_with_brief();
        let mut later = comment_watcher(&thread, &["c1"], &memory, next.path());
        assert_eq!(later.poll().len(), 1, "the cursor never moved past it");
    }

    /// The second leak in the same window: the pump closes the agent's stdin at a quiet
    /// turn boundary, so a message the watch queued after that sits in the inbox
    /// un-drained and goes down with the run. It counts as unheard on the same footing
    /// as a swept comment.
    #[test]
    fn messages_the_run_never_drained_count_as_unheard() {
        let (watcher, calls) = scripted(vec![vec!["the reviewer never heard this"]]);
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::new());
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
        let watch = run_watch(Box::new(watcher), fixed(5), &stop, &Diagnostics::new());
        let inbox = watch.inbox();
        assert!(eventually(|| calls.load(Ordering::SeqCst) >= 2));
        assert_eq!(inbox.drain().len(), 1, "an agent took it");
        let unheard = watch.end_with_sweep(&stop);
        assert_eq!(unheard, Unheard::none());
        assert!(!unheard.any());
    }

    /// The cursor belongs to the **claim**, not the attempt. What one attempt's watch
    /// already accounted for is not reported again by the next attempt's poll or sweep —
    /// which is what stops a comment answered in round 1 from earning round 2 — and the
    /// next attempt still gets the text, restored from the claim's history into its
    /// freshly written brief.
    #[test]
    fn one_claims_cursor_survives_its_attempts() {
        let thread = Thread::claimed();
        let memory = ClaimMemory::default();

        let first = scratch_with_brief();
        let mut round_one = comment_watcher(&thread, &["c1"], &memory, first.path());
        thread.say("c2", "robin", LATE, 200);
        assert_eq!(round_one.sweep().len(), 1, "round 1's sweep found it");

        // Round 2: a fresh scratch, its brief rewritten from claim-time data.
        let second = scratch_with_brief();
        let mut round_two = comment_watcher(&thread, &["c1"], &memory, second.path());
        assert!(round_two.poll().is_empty(), "not polled a second time");
        assert!(round_two.sweep().is_empty(), "nor swept a second time");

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
            &crate::claim::claim_text("rival-bot"),
            250,
        );
        let memory = ClaimMemory::default();
        let scratch = scratch_with_brief();
        let watcher = comment_watcher(&thread, &["c1"], &memory, scratch.path());
        let stop = StopToken::new();
        let watch = run_watch(Box::new(watcher), hourly(), &stop, &Diagnostics::new());

        assert_eq!(watch.end_with_sweep(&stop), Unheard::none());
        assert!(crate::lock(&memory.history).is_empty());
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
            let mut w =
                comment_watcher(&fixture(), &["c1"], &ClaimMemory::default(), scratch.path());
            w.poll()
        };
        let swept = {
            let scratch = scratch_with_brief();
            let mut w =
                comment_watcher(&fixture(), &["c1"], &ClaimMemory::default(), scratch.path());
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
}
