//! The **inbox seam**: a channel for messages that arrive *while an agent is
//! already running*, delivered into the live conversation instead of waiting for
//! the next fire.
//!
//! The problem it solves is one-directional briefs. A trigger writes its brief
//! before the run and the agent reads it once; anything a human says afterwards is
//! invisible until the unit is claimed again — and for a unit whose terminal
//! lifecycle closes it, never. The inbox turns that dead interval into a live one:
//! a producer (a forge trigger polling its unit's comments) pushes text in, and the
//! provider running the agent delivers it mid-run.
//!
//! **Vendor-blind and OS-free**, like [`report`](crate::report) and
//! [`trace`](crate::trace) beside it: a message is a `String`, the seam names no
//! forge, no CLI and no wire format, and nothing here spawns or polls. Who fills it
//! is the trigger's business; how a message reaches the agent is the provider's. A
//! provider whose CLI has no notion of mid-run input ignores the handle and the
//! producer's messages are simply never collected — the pre-inbox behaviour.
//!
//! The handle is **detached by default** ([`Inbox::detached`]), so a step always has
//! something to call and no path has to branch on an absent producer.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::sync::lock;

/// A source of messages for an agent that is already running.
///
/// Implementors are polled — never blocking, never panicking — by the provider
/// driving the agent, at whatever cadence it chooses. [`drain`](Self::drain)
/// **takes** the pending messages: a message is handed out exactly once, so a
/// provider that collects one owns delivering it.
pub trait InboxSource: Send + Sync {
    /// Take every message queued since the last call, oldest-first. Empty when
    /// nothing is waiting, which is the common case on every poll.
    fn drain(&self) -> Vec<String>;
}

/// The value carried on the [`RunContext`](crate::context::RunContext) and the
/// [`WorkerTask`](crate::worker::WorkerTask): an optional shared [`InboxSource`].
/// Cloned freely (one `Option<Arc>`) so the context's `..self.clone()` builders
/// propagate it.
#[derive(Clone, Default)]
pub struct Inbox(Option<Arc<dyn InboxSource>>);

impl std::fmt::Debug for Inbox {
    /// Print only whether a source is attached — `Arc<dyn InboxSource>` is not
    /// `Debug`, and [`RunContext`](crate::context::RunContext)'s hand-written
    /// `Debug` needs this.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Inbox")
            .field(&if self.is_attached() {
                "<inbox-source>"
            } else {
                "detached"
            })
            .finish()
    }
}

impl PartialEq for Inbox {
    /// Compare by **identity** (`Arc::ptr_eq`), for the same reason
    /// [`TraceHandle`](crate::trace::TraceHandle)'s hand impl gives: it exists only
    /// to keep the derived `Eq` on [`WorkerTask`](crate::worker::WorkerTask)
    /// compilable. No production path equates two inboxes.
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for Inbox {}

impl Inbox {
    /// The detached handle: no source, [`drain`](Self::drain) always empty. The
    /// context default, and what every fire outside a producing trigger carries.
    pub fn detached() -> Self {
        Self(None)
    }

    /// A handle over `source`.
    pub fn new(source: Arc<dyn InboxSource>) -> Self {
        Self(Some(source))
    }

    /// Whether a source is attached. A provider reads this **once, before the
    /// spawn**, to decide whether to launch its CLI in a mode that can accept
    /// mid-run input at all — a decision that cannot be revisited later, so it must
    /// not be confused with "has messages right now" ([`drain`](Self::drain)).
    pub fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    /// Take every message queued since the last call, oldest-first. Empty on a
    /// detached handle.
    pub fn drain(&self) -> Vec<String> {
        self.0.as_ref().map(|s| s.drain()).unwrap_or_default()
    }
}

/// The ordinary [`InboxSource`]: a mutex-guarded queue a producer pushes into and
/// the provider drains. Cheap enough that the lock is never contended in practice —
/// a push is one poll's worth of text, a drain happens between agent turns.
///
/// Held by both halves through an `Arc`: the producer keeps one clone to
/// [`push`](Self::push) into, the [`Inbox`] holds the other.
#[derive(Default)]
pub struct QueueInbox {
    queue: Mutex<VecDeque<String>>,
}

impl QueueInbox {
    /// An empty queue.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue one message. Ignores an empty/whitespace-only message: a producer that
    /// polls on a timer will often have nothing to say, and delivering a blank turn
    /// to an agent costs a round-trip for no content.
    pub fn push(&self, message: impl Into<String>) {
        let message = message.into();
        if message.trim().is_empty() {
            return;
        }
        lock(&self.queue).push_back(message);
    }

    /// How many messages are waiting. For tests and diagnostics.
    pub fn len(&self) -> usize {
        lock(&self.queue).len()
    }

    /// Whether nothing is waiting.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl InboxSource for QueueInbox {
    fn drain(&self) -> Vec<String> {
        lock(&self.queue).drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_detached_inbox_never_yields_a_message() {
        let inbox = Inbox::detached();
        assert!(!inbox.is_attached());
        assert!(inbox.drain().is_empty());
        // And it stays empty on a second read — nothing accumulates behind it.
        assert!(inbox.drain().is_empty());
        assert_eq!(inbox, Inbox::default(), "the default handle is detached");
    }

    #[test]
    fn a_drain_takes_the_queue_oldest_first_and_leaves_it_empty() {
        let q = Arc::new(QueueInbox::new());
        let inbox = Inbox::new(Arc::clone(&q) as Arc<dyn InboxSource>);
        q.push("first");
        q.push("second");
        assert_eq!(q.len(), 2);
        assert_eq!(inbox.drain(), vec!["first".to_string(), "second".into()]);
        assert!(
            q.is_empty(),
            "a drain takes the messages, it does not copy them"
        );
        assert!(inbox.drain().is_empty(), "delivered exactly once");
    }

    /// A producer with nothing to say is the common case on a timer poll; a blank
    /// push must not become an empty agent turn.
    #[test]
    fn a_blank_message_is_not_queued() {
        let q = QueueInbox::new();
        q.push("");
        q.push("   \n\t ");
        assert!(q.is_empty());
        q.push("  real content  ");
        assert_eq!(q.len(), 1, "only whitespace-only messages are dropped");
        assert_eq!(q.drain(), vec!["  real content  ".to_string()], "verbatim");
    }

    /// The seam is `Send + Sync` and the two halves are genuinely concurrent: a
    /// producer thread pushing while the consumer drains loses nothing and
    /// duplicates nothing.
    #[test]
    fn a_producer_thread_and_a_draining_consumer_lose_no_message() {
        let q = Arc::new(QueueInbox::new());
        let inbox = Inbox::new(Arc::clone(&q) as Arc<dyn InboxSource>);
        let producer = {
            let q = Arc::clone(&q);
            std::thread::spawn(move || {
                for i in 0..500 {
                    q.push(format!("msg {i}"));
                }
            })
        };
        let mut seen = Vec::new();
        while seen.len() < 500 {
            seen.extend(inbox.drain());
        }
        producer.join().unwrap();
        seen.extend(inbox.drain());
        assert_eq!(seen.len(), 500, "every message arrived exactly once");
        let expected: Vec<String> = (0..500).map(|i| format!("msg {i}")).collect();
        assert_eq!(seen, expected, "and in push order");
    }

    #[test]
    fn identity_equality_distinguishes_two_sources() {
        let a = Inbox::new(Arc::new(QueueInbox::new()) as Arc<dyn InboxSource>);
        let b = Inbox::new(Arc::new(QueueInbox::new()) as Arc<dyn InboxSource>);
        assert_eq!(a, a.clone(), "a clone shares the source");
        assert_ne!(a, b);
        assert_ne!(a, Inbox::detached());
    }

    #[test]
    fn debug_names_only_whether_a_source_is_attached() {
        assert!(format!("{:?}", Inbox::detached()).contains("detached"));
        let attached = Inbox::new(Arc::new(QueueInbox::new()) as Arc<dyn InboxSource>);
        assert!(format!("{attached:?}").contains("inbox-source"));
    }
}
