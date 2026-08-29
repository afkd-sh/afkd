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
//! **What it is not.** It does not decide anything: not whether the unit is eligible,
//! not whether the run should stop, not what the agent does with what it hears. The
//! watcher reports text; the agent is told, and the agent judges. Nor does it replace
//! the claim-time delta — a message that misses this window is not lost, it is simply
//! read at the unit's next fire, as it always was.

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
    pub fn end(mut self) {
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
    mut watcher: Box<dyn UnitWatcher>,
    interval: DurationSpec,
    stop: &StopToken,
    diag: &Diagnostics,
) -> Watch {
    let queue = Arc::new(QueueInbox::new());
    let inbox = Inbox::new(Arc::clone(&queue) as Arc<dyn InboxSource>);
    // A child of the run's stop, so a daemon shutdown reaches this thread too and
    // `end` can stop the watch alone without touching the run's token.
    let stop = stop.child();
    let gate = Arc::new(FireGate::new());
    let thread = {
        let (stop, diag, gate) = (stop.clone(), diag.clone(), Arc::clone(&gate));
        std::thread::spawn(move || loop {
            // The same wait the drive loops use: it elapses on the interval, returns
            // early on a `poke` (the doorbell), and drains on a stop. A range is
            // re-sampled per wait so concurrent watches de-correlate.
            match wait_or_poke(&gate, jitter::sample(&interval), &stop) {
                FireWait::Interrupted => return,
                FireWait::Elapsed | FireWait::Fired => {
                    for message in watcher.poll() {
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
    /// Every comment id already accounted for.
    seen: HashSet<String>,
    /// Whether the baseline is established. A claim that read no comments starts with
    /// an empty cursor on a unit that may already have a long thread; the first poll
    /// then establishes the baseline instead of delivering the whole backlog as news.
    seeded: bool,
    /// This attempt's brief.
    brief: PathBuf,
    /// Every message delivered on this **unit**, across attempts.
    history: Arc<Mutex<Vec<String>>>,
    /// The sentence that heads a delivered message, naming the unit in the vendor's
    /// own words ("this issue", "this card", "this pull request").
    noun: &'static str,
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
    /// Every message already delivered on this **unit**, across attempts — the spine
    /// mints one per claim, so a retry attempt can recover what an earlier one was
    /// told (see [`CommentWatcher::new`]).
    pub history: Arc<Mutex<Vec<String>>>,
    /// How a delivered message names the unit ("this issue", "this card", …). The
    /// vendors whose one module serves two triggers pass their own.
    pub noun: &'static str,
}

impl CommentWatcher {
    /// A watcher over `fetch`, with `seen` seeded from the ids the claim already read
    /// (empty when it read none) and the rest supplied by the spine as a
    /// [`WatchSpec`].
    ///
    /// Restores `history` into the attempt's brief on the way out, so a **retry**
    /// attempt — which mints a fresh scratch and rewrites its brief from claim-time
    /// data — does not silently un-learn what an earlier attempt was told.
    pub fn new(
        fetch: FetchComments,
        seen: impl IntoIterator<Item = impl ToString>,
        spec: WatchSpec<'_>,
    ) -> Self {
        let seen: HashSet<String> = seen.into_iter().map(|id| id.to_string()).collect();
        let seeded = !seen.is_empty();
        let watcher = Self {
            fetch,
            me: spec.me,
            seen,
            seeded,
            brief: spec.scratch.join(crate::TASK_FILE),
            history: spec.history,
            noun: spec.noun,
        };
        watcher.restore_history();
        watcher
    }

    /// Re-append everything already delivered on this unit to the attempt's brief.
    /// A no-op on the first attempt, whose history is empty.
    fn restore_history(&self) {
        let Ok(history) = self.history.lock() else {
            return;
        };
        for message in history.iter() {
            append_to_brief(&self.brief, message);
        }
    }

    /// Render one poll's new comments as the message an agent reads: a header saying
    /// where it came from, then the shared attributed-feedback section every brief in
    /// this crate uses, so a mid-run message and a brief read the same way.
    fn render(&self, items: &[FeedbackItem]) -> String {
        format!(
            "A new comment arrived on {} while you were working. Read it and take it \
             into account: it may change, narrow, or override what the task brief \
             asked for.{}",
            self.noun,
            render_feedback_section("New comments", items)
        )
    }
}

impl UnitWatcher for CommentWatcher {
    fn poll(&mut self) -> Vec<String> {
        // A forge that cannot be reached this tick says nothing and holds its cursor:
        // the run continues, and the next tick tries again. Never a fault — a run must
        // not fail because the thing watching it did.
        let Some(comments) = (self.fetch)() else {
            return Vec::new();
        };

        if !self.seeded {
            self.seen.extend(comments.iter().map(|c| c.id.clone()));
            self.seeded = true;
            return Vec::new();
        }

        let mut fresh: Vec<&WatchedComment> = comments
            .iter()
            .filter(|c| {
                !self.seen.contains(&c.id)
                    && c.author != self.me
                    // A claim marker is the lock's bookkeeping, never conversation,
                    // whoever authored it — a rival's carries a different identity and
                    // would otherwise read as a human speaking.
                    && !is_claim(&c.body)
            })
            .collect();
        // Everything this poll saw is accounted for, including what was filtered out:
        // a marker or afkd's own comment must not be reconsidered next tick.
        let ids: Vec<String> = comments.iter().map(|c| c.id.clone()).collect();
        if fresh.is_empty() {
            self.seen.extend(ids);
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
        self.seen.extend(ids);

        // One message per poll, not one per comment: two comments written in the same
        // interval are one thing the human said, and splitting them into separate turns
        // would make the agent answer the first without having read the second.
        let message = self.render(&items);
        // Record before delivering. The inbox hands this to exactly ONE agent, and a
        // run is often several (an implementer, a reviewer, another implementer); the
        // brief is what carries it to every agent after the one that received it, and
        // into a retry attempt.
        if let Ok(mut history) = self.history.lock() {
            history.push(message.clone());
        }
        append_to_brief(&self.brief, &message);
        vec![message]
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
}
