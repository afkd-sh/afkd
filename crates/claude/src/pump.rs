//! The stdin pump: the half of a streamed launch that speaks, and the rule for when the
//! conversation is over. A streamed CLI reads messages off stdin until the pipe closes, so
//! the agent falling silent is a turn boundary, not the end: write what is waiting, and
//! close the pipe at the first boundary past the last message where nothing is. A run
//! without an inbox streams only a prompt too long for one argument, and its pipe closes
//! once that is written.
//!
//! The race that leaves is deliberate: a message landing between the final drain and the
//! close stays in the inbox, since holding a finished agent open against someone still
//! typing would cost a live session. The run-end sweep counts it as unheard and earns
//! the unit another round to answer it.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use afkd_engine::inbox::Inbox;
use afkd_engine::sync::lock;

/// How often the pump wakes when no turn has ended. A turn boundary wakes it at once, so
/// this bounds only a mid-turn message, which the CLI cannot act on before its next tool
/// boundary anyway, and keeps a killed run's pump from lingering.
const TICK: Duration = Duration::from_secs(2);

/// The turn counter the stdout drain ticks on every `result` line and the pump waits on.
/// A counter rather than a flag, so the pump can tell a turn that ended while it wrote
/// from one it already handled; `closed` says the drain hit EOF.
pub(crate) struct TurnBeat {
    turns: AtomicU64,
    closed: AtomicBool,
    /// Guards only the condvar's wait predicate; the counts are atomics.
    lock: Mutex<()>,
    wake: Condvar,
    /// How long a wait lasts without a wakeup; a field so a test can shorten it.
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
    /// Announces that a turn ended (the drain saw a `result` envelope).
    pub(crate) fn turn_ended(&self) {
        self.turns.fetch_add(1, Ordering::SeqCst);
        self.notify();
    }

    /// Announces that the child's stdout reached EOF: no further turn will come.
    pub(crate) fn closed(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.notify();
    }

    fn notify(&self) {
        // A dropped wakeup here would cost the pump a whole tick of latency.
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

    /// Blocks until a turn beyond `seen` ends, the stream closes, or the tick elapses.
    fn wait_past(&self, seen: u64) {
        // Bailing out on a poisoned mutex would turn this into a spinning no-op wait.
        let guard = lock(&self.lock);
        let _unused = self
            .wake
            .wait_timeout_while(guard, self.tick, |()| {
                !self.is_closed() && self.turns() <= seen
            })
            .map(|(g, _)| g);
    }
}

/// Drives one streamed launch's stdin: delivers `prompt`, then the `carried` messages, then
/// relays the inbox, and closes the pipe at the first turn boundary after its last write
/// that finds nothing new to say. A detached inbox has no one to speak, so the pipe closes
/// as soon as the prompt is written, and `carried` comes back unwritten; a run without an
/// inbox carries nothing.
///
/// Returns every message it took, oldest first: `carried`, then what it drained from the
/// inbox, whether written or left unwritten when a write failed. A resume miss hands that
/// list to the create-mode spawn as its `carried`, since the inbox cannot take a message
/// back. A failed prompt write took nothing, so it returns `carried` untouched and drains
/// nothing. A write error means the child is gone and ends the pump; the outcome is read
/// from stdout. `stdin` is consumed, so the pipe closes on every path; the child waits on
/// that EOF.
pub(crate) fn pump(
    mut stdin: impl Write,
    beat: &TurnBeat,
    inbox: &Inbox,
    prompt: &str,
    carried: Vec<String>,
) -> Vec<String> {
    if write_message(&mut stdin, prompt).is_err() || !inbox.is_attached() {
        return carried;
    }
    let mut taken = carried;
    // How many of `taken` are written, so a failed write leaves the rest in the list.
    let mut written = 0;
    // The turn count when the pump last wrote, with the prompt at 0.
    let mut asked = 0;
    loop {
        // Snapshot the turn count before draining, so a turn ending while we write is not
        // mistaken for one already answered.
        let seen = beat.turns();
        taken.extend(inbox.drain());
        let spoke = written < taken.len();
        for message in &taken[written..] {
            if write_message(&mut stdin, message).is_err() {
                return taken;
            }
            written += 1;
        }
        if spoke {
            asked = seen;
        }
        if beat.is_closed() {
            return taken;
        }
        // Close only at a boundary past our last write with nothing new to say: a boundary
        // at or before that write has not answered it, and closing then would cut off the
        // reply. A tick that passes with no new turn is not a boundary.
        if !spoke && seen > asked {
            return taken;
        }
        beat.wait_past(seen);
    }
}

/// Writes one message in the CLI's input framing and flushes it, or both sides would wait
/// on each other.
fn write_message(mut stdin: impl Write, text: &str) -> std::io::Result<()> {
    stdin.write_all(crate::stream::user_message(text).as_bytes())?;
    stdin.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    /// A writable sink that records every frame and breaks after `accepts` of them,
    /// standing in for the child's stdin pipe; it is the only way the double fails.
    #[derive(Clone, Default)]
    struct Pipe {
        written: Arc<Mutex<Vec<u8>>>,
        /// How many frames the pipe accepts before it breaks; `None` never breaks.
        accepts: Option<usize>,
        accepted: Arc<AtomicUsize>,
    }

    impl Pipe {
        /// A pipe that takes `frames` frames and then breaks, as a child dying mid-batch does.
        fn breaking_after(frames: usize) -> Self {
            Self {
                accepts: Some(frames),
                ..Self::default()
            }
        }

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
                        .to_owned()
                })
                .collect()
        }
    }

    impl Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let full = self
                .accepts
                .is_some_and(|n| self.accepted.load(Ordering::SeqCst) >= n);
            if full {
                return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "gone"));
            }
            self.written.lock().unwrap().extend_from_slice(buf);
            self.accepted.fetch_add(1, Ordering::SeqCst);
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

    fn queue() -> (Inbox, Inbox) {
        let inbox = Inbox::attached();
        (inbox.clone(), inbox)
    }

    #[test]
    fn pump_delivers_until_the_conversation_closes() {
        // (queued before the first boundary, whether stdout closes instead of a turn
        // ending, whether the pipe is broken, the list the pump returns, every text the
        // pipe received). A case with queued messages gets the boundary that answers
        // them once they are written, as the real CLI gives one.
        type Case<'a> = (Vec<&'a str>, bool, bool, Vec<&'a str>, Vec<&'a str>);
        // Arbitrary human text — an issue comment carries quotes, newlines,
        // backslashes, non-ASCII and emoji — must stay ONE line per message, because
        // the CLI reads line-delimited JSON.
        let nasty = "line one\nline \"two\" \\ backslash\n\n看起来不对 🚨 — §2";
        let cases: Vec<Case<'_>> = vec![
            // Nothing arrives: the prompt is the whole conversation and the first turn
            // boundary closes the pipe.
            (vec![], false, false, vec![], vec!["do the thing"]),
            // Queued messages ride in oldest-first as distinct turns, and only the
            // boundary that answers them with nothing waiting closes the pipe.
            (
                vec!["also handle the edge case", nasty, "third"],
                false,
                false,
                vec!["also handle the edge case", nasty, "third"],
                vec!["do the thing", "also handle the edge case", nasty, "third"],
            ),
            // Stdout EOF means the child is gone: no boundary is coming.
            (vec![], true, false, vec![], vec!["do the thing"]),
            // The deadline killed the group mid-run: the pump ends quietly, takes nothing
            // and leaves its message in the inbox.
            (vec!["never arrives"], false, true, vec![], vec![]),
        ];
        for (queued, closes, broken, returned, texts) in cases {
            let (q, inbox) = queue();
            let beat = fast_beat();
            let answers = !closes && !broken && !queued.is_empty();
            let left = if broken { queued.clone() } else { Vec::new() };
            for message in queued {
                q.push(message);
            }
            if closes {
                beat.closed();
            } else {
                beat.turn_ended();
            }
            let pipe = if broken {
                Pipe::breaking_after(0)
            } else {
                Pipe::default()
            };
            let taken = std::thread::scope(|scope| {
                if answers {
                    // The turn that answers what the pump wrote, as the CLI ends one.
                    scope.spawn(|| {
                        while pipe.texts().len() < texts.len() {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        beat.turn_ended();
                    });
                }
                pump(pipe.clone(), &beat, &inbox, "do the thing", Vec::new())
            });
            assert_eq!(taken, returned);
            assert_eq!(inbox.drain(), left);
            assert_eq!(pipe.texts(), texts);
            let raw = pipe.written.lock().unwrap().clone();
            let physical = String::from_utf8_lossy(&raw)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count();
            assert_eq!(physical, texts.len(), "one physical line per message");
        }
    }

    /// With no inbox there is no one to speak, so the pump does not wait for a turn
    /// boundary: the prompt is the only frame and the pipe closes at once.
    #[test]
    fn a_detached_inbox_closes_the_pipe_once_the_prompt_is_written() {
        // A beat that never ticks, so waiting on it would not return in a test's lifetime.
        let beat = TurnBeat {
            tick: Duration::from_secs(3600),
            ..Default::default()
        };
        let pipe = Pipe::default();
        let (sent, returned) = std::sync::mpsc::channel();
        let pumped = pipe.clone();
        std::thread::spawn(move || {
            let taken = pump(pumped, &beat, &Inbox::default(), "start ✓", Vec::new());
            let _ = sent.send(taken);
        });
        let taken = returned
            .recv_timeout(Duration::from_secs(10))
            .expect("the pump returns");
        assert_eq!(taken, Vec::<String>::new());
        assert_eq!(pipe.texts(), vec!["start ✓"]);
    }

    /// The real shape: the pump is already waiting when a producer pushes mid-turn,
    /// and the turn boundary that follows delivers it rather than closing.
    #[test]
    fn a_message_pushed_while_the_pump_waits_is_delivered_not_missed() {
        let (q, inbox) = queue();
        let beat = Arc::new(fast_beat());
        let pipe = Pipe::default();
        let producer = {
            let (q, beat) = (q.clone(), Arc::clone(&beat));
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
        let taken = pump(pipe.clone(), &beat, &inbox, "start", Vec::new());
        producer.join().unwrap();
        assert_eq!(taken, vec!["wait, one more thing"]);
        assert_eq!(
            pipe.texts(),
            vec!["start".to_owned(), "wait, one more thing".to_owned()]
        );
    }

    /// The probe from the brief: a reply that outlasts ten ticks does not close the pipe,
    /// so a message queued before its boundary still reaches the live session.
    #[test]
    fn a_relayed_message_keeps_the_pipe_open_until_its_answer_ends() {
        let (q, inbox) = queue();
        let beat = Arc::new(fast_beat());
        let pipe = Pipe::default();
        beat.turn_ended();
        q.push("second");
        let producer = {
            let beat = Arc::clone(&beat);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                q.push("third");
                beat.turn_ended();
                std::thread::sleep(Duration::from_millis(50));
                beat.turn_ended();
            })
        };
        let taken = pump(pipe.clone(), &beat, &inbox, "first", Vec::new());
        producer.join().unwrap();
        assert_eq!(taken, vec!["second", "third"]);
        assert_eq!(pipe.texts(), vec!["first", "second", "third"]);
        assert_eq!(inbox.drain(), Vec::<String>::new());
    }

    /// A relayed message whose reply never ends holds the pump until stdout closes, and
    /// no longer than that.
    #[test]
    fn a_reply_that_never_ends_holds_the_pump_until_stdout_closes() {
        let (q, inbox) = queue();
        let beat = Arc::new(fast_beat());
        let pipe = Pipe::default();
        beat.turn_ended();
        q.push("second");
        let handle = {
            let (beat, pipe) = (Arc::clone(&beat), pipe.clone());
            std::thread::spawn(move || pump(pipe, &beat, &inbox, "first", Vec::new()))
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !handle.is_finished(),
            "ten ticks with no new turn do not close the pipe"
        );
        beat.closed();
        assert_eq!(handle.join().unwrap(), vec!["second"]);
        assert_eq!(pipe.texts(), vec!["first", "second"]);
    }

    /// A resume miss hands the missed spawn's list on: its messages go out right after the
    /// prompt, ahead of the inbox's, and come back first in the returned list.
    #[test]
    fn carried_messages_follow_the_prompt_and_lead_the_returned_list() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        let pipe = Pipe::default();
        q.push("from the inbox");
        beat.closed();
        let carried = vec!["carried one".to_owned(), "carried two".to_owned()];
        let taken = pump(pipe.clone(), &beat, &inbox, "start", carried);
        assert_eq!(taken, vec!["carried one", "carried two", "from the inbox"]);
        assert_eq!(
            pipe.texts(),
            vec!["start", "carried one", "carried two", "from the inbox"]
        );
        assert_eq!(inbox.drain(), Vec::<String>::new());
    }

    /// A write that fails mid-batch leaves the rest of the batch in the returned list, in
    /// order, for the next spawn.
    #[test]
    fn a_pipe_that_breaks_mid_batch_returns_the_unwritten_rest() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        // The prompt and the carried message go through; the next write fails.
        let pipe = Pipe::breaking_after(2);
        q.push("first queued");
        q.push("second queued");
        let taken = pump(
            pipe.clone(),
            &beat,
            &inbox,
            "start",
            vec!["carried".to_owned()],
        );
        assert_eq!(taken, vec!["carried", "first queued", "second queued"]);
        assert_eq!(pipe.texts(), vec!["start", "carried"]);
        assert_eq!(inbox.drain(), Vec::<String>::new());
    }

    /// A failed prompt write takes nothing: the carried list comes back as it went in and
    /// the inbox is not drained.
    #[test]
    fn a_failed_prompt_write_returns_the_carried_list_and_drains_nothing() {
        let (q, inbox) = queue();
        let beat = fast_beat();
        q.push("still queued");
        let taken = pump(
            Pipe::breaking_after(0),
            &beat,
            &inbox,
            "start",
            vec!["carried".to_owned()],
        );
        assert_eq!(taken, vec!["carried"]);
        assert_eq!(inbox.drain(), vec!["still queued"]);
    }
}
