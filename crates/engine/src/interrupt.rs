//! The OS-interrupt seam: the source of interrupt events the supervisor's
//! shutdown state machine reads.
//!
//! This is the OS-interrupt boundary (one SIGINT per event), distinct from the
//! control-flow [`crate::signal::Signal`] — the two were only ever name-adjacent.
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: real signal handling lives in the effectful adapter crate.

/// A single interrupt event delivered by a [`SignalSource`], and what kind of ask it
/// is. Both kinds begin a graceful quit when none is pending; they differ only in what
/// a **second** one does while the quit is draining (ADR-0026's 2026-10-07 amendment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    /// An OS interrupt: SIGINT or SIGTERM (`q`, Ctrl-C, `systemctl stop`). A second one
    /// during the quit is the force quit.
    Signal,
    /// A graceful quit request: `daemon.quit()`, a self-update, the nightly update. A
    /// second one during the quit changes nothing — the quit it asks for is under way.
    Request,
}

/// The source of interrupt events the supervisor's shutdown state machine reads.
pub trait SignalSource {
    /// Block until the next interrupt arrives.
    fn next_interrupt(&self) -> Interrupt;
}
