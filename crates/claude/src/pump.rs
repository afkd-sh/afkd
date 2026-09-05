//! The **stdin pump**: the half of a streamed launch that speaks, and the rule that
//! decides when the conversation is over.
//!
//! Under [`PromptDelivery::Streamed`](crate::args::PromptDelivery) the CLI reads user
//! messages off stdin for as long as the pipe is open and exits when it closes. That
//! inverts who ends the run: the agent falling silent is no longer the end, it is a
//! turn boundary, and afkd must decide at each one whether anything new has arrived
//! to say. This module owns that decision and nothing else — it is handed an already
//! spawned child's stdin, a [`TurnBeat`] the stdout drain ticks, and the fire's
//! [`Inbox`]; it never spawns, parses events, or classifies an outcome.
//!
//! The rule, in one sentence: **write what is waiting, and close the pipe at the
//! first turn boundary where nothing is.**
//!
//! The race that rule leaves is deliberate. A message arriving in the window between
//! the final drain and the close is not delivered to this agent: it stays in the
//! fire's inbox, un-drained. Closing that window would mean holding a finished agent
//! open against the chance someone is still typing, which costs a live session (and
//! its tokens) for an event that may never come. Nothing is lost by it — the unit's
//! run-end sweep counts an un-drained message as **unheard**
//! (`afkd_forge::watch::Unheard`) and the fire runs another round to answer it.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use afkd_engine::inbox::Inbox;
use afkd_engine::sync::lock;

/// How often the pump wakes to look for new messages when no turn has ended. A turn
/// boundary wakes it immediately (that is what the [`Condvar`] is for), so this bound
/// matters in one case only: a message that arrives *mid-turn*, which the CLI cannot
/// act on until its next tool boundary anyway. Seconds-scale is well below the
/// latency of the agent noticing, and keeps a killed run's pump from lingering.
const TICK: Duration = Duration::from_secs(2);

/// The turn counter shared between the stdout drain (which ticks it on every
/// `{"type":"result"}` line) and the pump (which waits on it).
///
/// A counter rather than a flag: the pump must be able to tell "a turn ended while I
/// was writing" from "the turn I already handled", and a bool would collapse the two
/// into a lost wakeup. `closed` is the other edge — the drain hit EOF, so the child
/// is going away and no further turn will ever be announced.
pub(crate) struct TurnBeat {
    turns: AtomicU64,
    closed: AtomicBool,
    /// Guards nothing but the condvar's wait predicate; the counts themselves are
    /// atomics, read without it.
    lock: Mutex<()>,
    wake: Condvar,
    /// How long a wait lasts without a wakeup. A field rather than the [`TICK`]
    /// constant inline so a test can drive the pump's timeout path in milliseconds.
    tick: Duration,
}

impl Default for TurnBeat {
    fn default() -> Self {
        Self {
            turns: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            lock: Mutex::new(()),
            wake: Condvar::new(),
            tick: TICK,
        }
    }
}

impl TurnBeat {
    /// A beat with no turns seen.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Announce that a turn ended (the drain saw a `result` envelope).
    pub(crate) fn turn_ended(&self) {
        self.turns.fetch_add(1, Ordering::SeqCst);
        self.notify();
    }

    /// Announce that the child's stdout reached EOF: it is exiting, whatever the pump
    /// was waiting for will not arrive.
    pub(crate) fn closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.notify();
    }

    fn notify(&self) {
        // Taken only to pair with the waiter's guard, through the workspace's
        // poison-recovering helper — a dropped wakeup here would cost the pump a whole
        // tick of latency.
        let _guard = lock(&self.lock);
        self.wake.notify_all();
    }

    /// How many turns have ended so far.
    fn turns(&self) -> u64 {
        self.turns.load(Ordering::SeqCst)
    }

    /// Whether the child's stdout has reached EOF.
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Block until a turn beyond `seen` ends, the stream closes, or the tick elapses.
    fn wait_past(&self, seen: u64) {
        // `sync::lock`, not a bare `lock()` with an early return: bailing out on a
        // poisoned mutex would turn this into a no-op wait and spin the pump's loop.
        let guard = lock(&self.lock);
        let _unused = self
            .wake
            .wait_timeout_while(guard, self.tick, |()| {
                !self.is_closed() && self.turns() <= seen
            })
            .map(|(g, _)| g);
    }
}

/// Drive one streamed launch's stdin to completion: deliver `prompt` as the opening
/// message, then relay whatever the inbox produces until a turn boundary finds it
/// empty, and close the pipe.
///
/// Returns the number of **extra** messages delivered beyond the prompt, which the
/// caller logs. Every write error is terminal but not an error *here*: a broken pipe
/// means the child is gone (it exited on its own, or the engine's deadline killed its
/// process group), and the run's outcome is decided from its stdout, never from this
/// side of the conversation.
///
/// `stdin` is consumed, so the pipe is closed by this function's return under every
/// path — the child waits on that EOF, and leaking the handle would hang it past the
/// end of the run.
pub(crate) fn pump(mut stdin: impl Write, beat: &TurnBeat, inbox: &Inbox, prompt: &str) -> u64 {
    if write_message(&mut stdin, prompt).is_err() {
        return 0;
    }
    let mut delivered = 0;
    loop {
        // Snapshot the turn count *before* draining: a turn that ends while we are
        // writing must not be mistaken for one we have already answered, or the
        // wait below would sleep through the boundary that message earned.
        let seen = beat.turns();
        let mut spoke = false;
        for message in inbox.drain() {
            if write_message(&mut stdin, &message).is_err() {
                return delivered;
            }
            delivered += 1;
            spoke = true;
        }
        if beat.is_closed() {
            return delivered;
        }
        // Close only at a boundary we had nothing to add to. Having just spoken is
        // what disqualifies this one: the agent owes an answer, and closing the pipe
        // here would cut it off mid-reply — so we wait for the boundary *after* the
        // reply instead. Anything that arrives once we do close stays in the inbox,
        // where the unit's run-end sweep counts it as unheard and earns another round.
        if seen > 0 && !spoke {
            return delivered;
        }
        beat.wait_past(seen);
    }
}

/// Write one message in the CLI's input framing and flush it. The flush is not
/// optional: a buffered frame the child never sees would leave both sides waiting on
/// the other.
fn write_message(stdin: &mut impl Write, text: &str) -> std::io::Result<()> {
    stdin.write_all(crate::stream::user_message(text).as_bytes())?;
    stdin.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::inbox::{InboxSource, QueueInbox};
    use std::sync::Arc;

    /// A writable sink that records every frame and can be made to fail, standing in
    /// for the child's stdin pipe.
    #[derive(Clone, Default)]
    struct Pipe {
        written: Arc<Mutex<Vec<u8>>>,
        broken: Arc<AtomicBool>,
    }

    impl Pipe {
        fn frames(&self) -> Vec<serde_json::Value> {
            let bytes = self.written.lock().unwrap().clone();
            String::from_utf8_lossy(&bytes)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).expect("each frame is one JSON line"))
                .collect()
        }

        /// The text of each delivered message, in order.
        fn texts(&self) -> Vec<String> {
            self.frames()
                .iter()
                .map(|f| {
                    f["message"]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.broken.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "gone"));
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A beat whose idle wait is milliseconds, so a test exercising the timeout path
    /// (rather than a wakeup) does not sit for the production `TICK`.
    fn fast_beat() -> TurnBeat {
        TurnBeat {
            tick: Duration::from_millis(20),
            ..Default::default()
        }
    }

    fn queue() -> (Arc<QueueInbox>, Inbox) {
        let q = Arc::new(QueueInbox::new());
        let inbox = Inbox::new(Arc::clone(&q) as Arc<dyn InboxSource>);
        (q, inbox)
    }

    /// The plain path: nothing ever arrives, so the prompt is the whole conversation
    /// and the first turn boundary closes the pipe.
    #[test]
    fn an_empty_inbox_sends_the_prompt_and_closes_at_the_first_turn() {
        let (_q, inbox) = queue();
        let beat = fast_beat();
        beat.turn_ended();
        let pipe = Pipe::default();
        let extra = pump(pipe.clone(), &beat, &inbox, "do the thing");
        assert_eq!(extra, 0);
        assert_eq!(pipe.texts(), vec!["do the thing".to_string()]);
    }

    /// A message queued before the turn boundary rides into the same conversation,
    /// and only the *next* boundary (with nothing waiting) closes it.
    #[test]
    fn a_queued_message_is_delivered_before_the_pipe_closes() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        q.push("also handle the edge case");
        beat.turn_ended();
        let pipe = Pipe::default();
        let extra = pump(pipe.clone(), &beat, &inbox, "do the thing");
        assert_eq!(extra, 1);
        assert_eq!(
            pipe.texts(),
            vec![
                "do the thing".to_string(),
                "also handle the edge case".to_string()
            ]
        );
    }

    /// The real shape: the pump is already waiting when a producer pushes mid-turn,
    /// and the turn boundary that follows delivers it rather than closing.
    #[test]
    fn a_message_pushed_while_the_pump_waits_is_delivered_not_missed() {
        let (q, inbox) = queue();
        let beat = Arc::new(fast_beat());
        let pipe = Pipe::default();
        let producer = {
            let (q, beat) = (Arc::clone(&q), Arc::clone(&beat));
            std::thread::spawn(move || {
                // The pump is blocked in `wait_past` with no turn yet seen.
                std::thread::sleep(Duration::from_millis(50));
                q.push("wait, one more thing");
                beat.turn_ended();
                // Give it a boundary with nothing waiting, so the pump can close.
                std::thread::sleep(Duration::from_millis(50));
                beat.turn_ended();
            })
        };
        let extra = pump(pipe.clone(), &beat, &inbox, "start");
        producer.join().unwrap();
        assert_eq!(extra, 1);
        assert_eq!(
            pipe.texts(),
            vec!["start".to_string(), "wait, one more thing".to_string()]
        );
    }

    /// Several messages queued at once all ride in, oldest-first, as distinct turns.
    #[test]
    fn every_queued_message_is_written_as_its_own_frame() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        q.push("first");
        q.push("second");
        q.push("third");
        beat.turn_ended();
        let pipe = Pipe::default();
        assert_eq!(pump(pipe.clone(), &beat, &inbox, "prompt"), 3);
        assert_eq!(
            pipe.texts(),
            vec!["prompt", "first", "second", "third"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        );
    }

    /// Stdout EOF means the child is gone: the pump returns rather than waiting for a
    /// turn boundary that can never arrive.
    #[test]
    fn a_closed_stream_ends_the_pump_without_a_turn_boundary() {
        let (_q, inbox) = queue();
        let beat = TurnBeat::new();
        beat.closed();
        let pipe = Pipe::default();
        assert_eq!(pump(pipe.clone(), &beat, &inbox, "prompt"), 0);
        assert_eq!(pipe.texts(), vec!["prompt".to_string()]);
    }

    /// A broken pipe (the deadline killed the group mid-run) ends the pump quietly
    /// and reports what it had managed to deliver.
    #[test]
    fn a_broken_pipe_ends_the_pump_without_panicking() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        let pipe = Pipe::default();
        pipe.broken.store(true, Ordering::SeqCst);
        q.push("never arrives");
        beat.turn_ended();
        assert_eq!(pump(pipe.clone(), &beat, &inbox, "prompt"), 0);
        assert!(pipe.texts().is_empty(), "nothing reached a dead child");
    }

    /// The framing must survive arbitrary human text — an issue comment carries
    /// quotes, newlines, backslashes, non-ASCII and emoji — as ONE line per message,
    /// because the CLI reads line-delimited JSON.
    #[test]
    fn adversarial_message_text_stays_one_escaped_frame() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        let nasty = "line one\nline \"two\" \\ backslash\n\n看起来不对 🚨 — §2";
        q.push(nasty);
        beat.turn_ended();
        let pipe = Pipe::default();
        assert_eq!(pump(pipe.clone(), &beat, &inbox, "prompt"), 1);
        let raw = pipe.written.lock().unwrap().clone();
        let text = String::from_utf8_lossy(&raw);
        assert_eq!(
            text.lines().filter(|l| !l.trim().is_empty()).count(),
            2,
            "one physical line per message however many the body has: {text}"
        );
        assert_eq!(pipe.texts()[1], nasty, "and it round-trips verbatim");
    }
}
