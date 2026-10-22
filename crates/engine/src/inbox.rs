//! The **inbox seam**: a channel for messages that arrive *while an agent is
//! already running*, delivered into the live conversation instead of waiting for
//! the next run.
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

/// The value carried on the [`RunContext`](crate::context::RunContext) and the
/// [`WorkerTask`](crate::worker::WorkerTask): an optional shared queue of messages for
/// an agent that is already running. Cloned freely (one `Option<Arc>`) so the context's
/// `..self.clone()` builders propagate it, and so a producer keeps one clone to
/// [`push`](Self::push) into while the run carries another.
///
/// The provider driving the agent polls it — never blocking, never panicking — at
/// whatever cadence it chooses. [`drain`](Self::drain) **takes** the pending messages: a
/// message is handed out exactly once, so a provider that collects one owns delivering
/// it. Cheap enough that the lock is never contended in practice — a push is one poll's
/// worth of text, a drain happens between agent turns.
#[derive(Clone, Default)]
pub struct Inbox(Option<Arc<Mutex<VecDeque<String>>>>);

impl std::fmt::Debug for Inbox {
    /// Print only whether a queue is attached, so the queued text stays out of
    /// [`RunContext`](crate::context::RunContext)'s hand-written `Debug`.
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
    /// The detached handle: no queue, [`drain`](Self::drain) always empty and
    /// [`push`](Self::push) a no-op. The context default, and what every run outside a
    /// producing trigger carries.
    pub fn detached() -> Self {
        Self(None)
    }

    /// A handle over a fresh, empty queue.
    pub fn attached() -> Self {
        Self(Some(Arc::default()))
    }

    /// Whether a queue is attached. A provider reads this **once, before the
    /// spawn**, to decide whether to launch its CLI in a mode that can accept
    /// mid-run input at all — a decision that cannot be revisited later, so it must
    /// not be confused with "has messages right now" ([`drain`](Self::drain)).
    pub fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    /// Queue one message. Ignores an empty/whitespace-only message: a producer that
    /// polls on a timer will often have nothing to say, and delivering a blank turn
    /// to an agent costs a round-trip for no content.
    pub fn push(&self, message: impl Into<String>) {
        let message = message.into();
        if message.trim().is_empty() {
            return;
        }
        if let Some(queue) = &self.0 {
            lock(queue).push_back(message);
        }
    }

    /// Take every message queued since the last call, oldest-first. Empty when
    /// nothing is waiting, which is the common case on every poll, and on a detached
    /// handle.
    pub fn drain(&self) -> Vec<String> {
        self.0
            .as_ref()
            .map(|queue| lock(queue).drain(..).collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drain takes the queue oldest first and leaves it empty (delivered exactly once); a
    /// whitespace-only push is dropped (a producer with nothing to say must not become an
    /// empty agent turn); a detached handle, the default, drops every push; and equality is
    /// the queue's identity.
    #[test]
    fn an_inbox_drains_oldest_first_and_skips_blanks() {
        let inbox = Inbox::attached();
        assert!(inbox.is_attached());
        for msg in ["first — 最初", "", "   \n\t ", "  second\nline two  "] {
            inbox.push(msg);
        }
        assert_eq!(
            inbox.drain(),
            vec!["first — 最初".to_string(), "  second\nline two  ".into()],
            "only whitespace-only messages are dropped, the rest verbatim and in order"
        );
        assert!(inbox.drain().is_empty(), "a drain takes, it does not copy");

        let detached = Inbox::detached();
        assert!(!detached.is_attached());
        detached.push("nobody is listening");
        assert!(detached.drain().is_empty());
        assert_eq!(detached, Inbox::default(), "the default handle is detached");

        assert_eq!(inbox, inbox.clone(), "a clone shares the queue");
        assert_ne!(inbox, Inbox::attached());
        assert_ne!(inbox, detached);
    }
}
