//! The inbox seam: messages that arrive while an agent is already running, delivered into
//! the live conversation instead of waiting for the next run. A trigger fills it; a
//! provider whose CLI can take mid-run input delivers it, and one that cannot ignores it.
//! Detached by default.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::sync::lock;

/// An optional shared queue of messages for a running agent, carried on the context and
/// the task; a producer keeps one clone to push into. [`drain`](Self::drain) takes the
/// messages, so each is handed out exactly once.
#[derive(Clone, Default)]
pub struct Inbox(Option<Arc<Mutex<VecDeque<String>>>>);

impl std::fmt::Debug for Inbox {
    /// Prints only whether a queue is attached, keeping the queued text out of logs.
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
    /// Compares by identity, only so [`WorkerTask`](crate::worker::WorkerTask)'s derived `Eq`
    /// compiles.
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
    /// The detached handle: [`drain`](Self::drain) is always empty and
    /// [`push`](Self::push) a no-op.
    #[must_use]
    pub fn detached() -> Self {
        Self(None)
    }

    /// A handle over a fresh, empty queue.
    #[must_use]
    pub fn attached() -> Self {
        Self(Some(Arc::default()))
    }

    /// Whether a queue is attached. A provider reads this once before the spawn to choose a
    /// CLI mode that can take mid-run input, a decision it cannot revisit.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    /// Queues one message, ignoring a blank one: delivering an empty turn costs a round-trip
    /// for nothing.
    pub fn push(&self, message: impl Into<String>) {
        let message = message.into();
        if message.trim().is_empty() {
            return;
        }
        if let Some(queue) = &self.0 {
            lock(queue).push_back(message);
        }
    }

    /// Takes every message queued since the last call, oldest first.
    #[must_use]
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
            vec!["first — 最初".to_owned(), "  second\nline two  ".into()],
            "only whitespace-only messages are dropped, the rest verbatim and in order"
        );
        assert!(inbox.drain().is_empty(), "a drain takes, it does not copy");

        let detached = Inbox::detached();
        assert!(!detached.is_attached());
        detached.push("nobody is listening");
        assert_eq!(detached.drain(), [] as [String; 0]);
        assert_eq!(detached, Inbox::default(), "the default handle is detached");

        assert_eq!(inbox, inbox.clone(), "a clone shares the queue");
        assert_ne!(inbox, Inbox::attached());
        assert_ne!(inbox, detached);
    }
}
