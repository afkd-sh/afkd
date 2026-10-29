//! The stdin pump: the half of a streamed launch that speaks, and the rule for when the
//! conversation is over. A streamed CLI reads messages off stdin until the pipe closes, so
//! the agent falling silent is a turn boundary, not the end: write what is waiting, and
//! close the pipe at the first boundary where nothing is.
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

/// Drives one streamed launch's stdin: delivers `prompt`, then relays the inbox until a turn
/// boundary finds it empty, and closes the pipe. Returns the number of extra messages
/// delivered. A write error means the child is gone and ends the pump; the outcome is
/// read from stdout. `stdin` is consumed, so the pipe closes on every path; the child
/// waits on that EOF.
pub(crate) fn pump(mut stdin: impl Write, beat: &TurnBeat, inbox: &Inbox, prompt: &str) -> u64 {
    if write_message(&mut stdin, prompt).is_err() {
        return 0;
    }
    let mut delivered = 0;
    loop {
        // Snapshot the turn count before draining, so a turn ending while we write is not
        // mistaken for one already answered.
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
        // Close only at a boundary we added nothing to: having just spoken, the agent owes
        // an answer, and closing now would cut it off mid-reply.
        if seen > 0 && !spoke {
            return delivered;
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

    fn queue() -> (Inbox, Inbox) {
        let inbox = Inbox::attached();
        (inbox.clone(), inbox)
    }

    #[test]
    fn pump_delivers_until_the_conversation_closes() {
        // Arbitrary human text — an issue comment carries quotes, newlines,
        // backslashes, non-ASCII and emoji — must stay ONE line per message, because
        // the CLI reads line-delimited JSON.
        let nasty = "line one\nline \"two\" \\ backslash\n\n看起来不对 🚨 — §2";
        // (queued before the first boundary, whether stdout closes instead of a turn
        // ending, whether the pipe is broken, extra messages delivered, every text the
        // pipe received).
        type Case<'a> = (Vec<&'a str>, bool, bool, u64, Vec<&'a str>);
        let cases: Vec<Case<'_>> = vec![
            // Nothing arrives: the prompt is the whole conversation and the first turn
            // boundary closes the pipe.
            (vec![], false, false, 0, vec!["do the thing"]),
            // Queued messages ride in oldest-first as distinct turns, and only the
            // boundary with nothing waiting closes the pipe.
            (
                vec!["also handle the edge case", nasty, "third"],
                false,
                false,
                3,
                vec!["do the thing", "also handle the edge case", nasty, "third"],
            ),
            // Stdout EOF means the child is gone: no boundary is coming.
            (vec![], true, false, 0, vec!["do the thing"]),
            // The deadline killed the group mid-run: the pump ends quietly.
            (vec!["never arrives"], false, true, 0, vec![]),
        ];
        for (queued, closes, broken, extra, texts) in cases {
            let (q, inbox) = queue();
            let beat = fast_beat();
            for message in queued {
                q.push(message);
            }
            match closes {
                true => beat.closed(),
                false => beat.turn_ended(),
            }
            let pipe = Pipe::default();
            pipe.broken.store(broken, Ordering::SeqCst);
            assert_eq!(pump(pipe.clone(), &beat, &inbox, "do the thing"), extra);
            assert_eq!(pipe.texts(), texts);
            let raw = pipe.written.lock().unwrap().clone();
            let physical = String::from_utf8_lossy(&raw)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count();
            assert_eq!(physical, texts.len(), "one physical line per message");
        }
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
        let extra = pump(pipe.clone(), &beat, &inbox, "start");
        producer.join().unwrap();
        assert_eq!(extra, 1);
        assert_eq!(
            pipe.texts(),
            vec!["start".to_string(), "wait, one more thing".to_string()]
        );
    }
}
