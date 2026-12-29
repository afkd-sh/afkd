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
pub struct Inbox(Source);

/// Where an [`Inbox`]'s messages are held.
#[derive(Clone, Default)]
enum Source {
    /// Nowhere: the detached handle.
    #[default]
    Detached,
    /// A queue of this process, which a producer pushes into.
    Local(Arc<Mutex<VecDeque<String>>>),
    /// A port to the process the messages are pushed in, which a drain asks.
    Port(Arc<dyn InboxPort>),
}

/// Where a ported [`Inbox`] takes its messages from: the process they are pushed in.
pub trait InboxPort: Send + Sync {
    /// Takes every message queued since the last call, oldest first.
    fn drain(&self) -> Vec<String>;
}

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

#[cfg(any(test, feature = "testutil"))]
impl PartialEq for Inbox {
    /// Compares by identity, so a test can compare two
    /// [`WorkerTask`](crate::worker::WorkerTask)s.
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Source::Detached, Source::Detached) => true,
            (Source::Local(a), Source::Local(b)) => Arc::ptr_eq(a, b),
            (Source::Port(a), Source::Port(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

#[cfg(any(test, feature = "testutil"))]
impl Eq for Inbox {}

impl Inbox {
    /// The detached handle: [`drain`](Self::drain) is always empty and
    /// [`push`](Self::push) a no-op.
    #[must_use]
    pub fn detached() -> Self {
        Self(Source::Detached)
    }

    /// A handle over a fresh, empty queue.
    #[must_use]
    pub fn attached() -> Self {
        Self(Source::Local(Arc::default()))
    }

    /// A handle whose [`drain`](Self::drain) asks `port`, the process the messages are pushed
    /// in. It is attached, and [`push`](Self::push) on it is a no-op.
    #[must_use]
    pub fn ported(port: Arc<dyn InboxPort>) -> Self {
        Self(Source::Port(port))
    }

    /// Whether a queue is attached, which never changes for a handle. A provider reads this
    /// before the spawn to choose a CLI mode that can take mid-run input, a decision it cannot
    /// revisit.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        !matches!(self.0, Source::Detached)
    }

    /// Queues one message, ignoring a blank one: delivering an empty turn costs a round-trip
    /// for nothing. A ported handle ignores it too: its messages are pushed on the port's far
    /// side.
    pub fn push(&self, message: impl Into<String>) {
        let message = message.into();
        if message.trim().is_empty() {
            return;
        }
        if let Source::Local(queue) = &self.0 {
            lock(queue).push_back(message);
        }
    }

    /// Takes every message queued since the last call, oldest first.
    #[must_use]
    pub fn drain(&self) -> Vec<String> {
        match &self.0 {
            Source::Detached => Vec::new(),
            Source::Local(queue) => lock(queue).drain(..).collect(),
            Source::Port(port) => port.drain(),
        }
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

    /// A port that hands out what it was given, once, and counts the drains it was asked.
    struct GivenPort {
        messages: Mutex<Vec<String>>,
        asked: Mutex<usize>,
    }

    impl InboxPort for GivenPort {
        fn drain(&self) -> Vec<String> {
            *lock(&self.asked) += 1;
            std::mem::take(&mut *lock(&self.messages))
        }
    }

    fn port_of(messages: &[&str]) -> Arc<GivenPort> {
        Arc::new(GivenPort {
            messages: Mutex::new(messages.iter().map(|&m| m.to_owned()).collect()),
            asked: Mutex::new(0),
        })
    }

    /// A ported inbox drains what its port gives, oldest first and as it came; a push to it
    /// reaches neither the port nor the drain; it is attached; and it equals its clone and
    /// no other port's inbox.
    #[test]
    fn a_ported_inbox_drains_what_its_port_gives_and_ignores_a_push() {
        let port = port_of(&["erste — 最初", "second\nzwei ✓"]);
        let inbox = Inbox::ported(Arc::clone(&port) as Arc<dyn InboxPort>);
        assert!(inbox.is_attached());
        assert_eq!(*lock(&port.asked), 0, "the port is asked only by a drain");

        inbox.push("pushed here — ここ");
        assert_eq!(
            inbox.drain(),
            vec!["erste — 最初".to_owned(), "second\nzwei ✓".to_owned()],
        );
        assert_eq!(*lock(&port.asked), 1);
        assert!(
            inbox.drain().is_empty(),
            "the port's own answer, not a copy"
        );
        assert!(
            lock(&port.messages).is_empty(),
            "a push to a ported inbox reached the port"
        );

        assert_eq!(inbox, inbox.clone(), "a clone has the same port");
        let other = Inbox::ported(port_of(&[]) as Arc<dyn InboxPort>);
        assert_ne!(inbox, other);
        assert_ne!(inbox, Inbox::attached());
        assert_ne!(inbox, Inbox::detached());
        assert!(!format!("{inbox:?}").contains("erste"), "{inbox:?}");
    }
}
