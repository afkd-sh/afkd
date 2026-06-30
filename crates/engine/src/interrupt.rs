//! The OS-interrupt seam: the source of interrupt events the supervisor's
//! shutdown state machine reads.
//!
//! This is the OS-interrupt boundary (one SIGINT per event), distinct from the
//! control-flow [`crate::signal::Signal`] — the two were only ever name-adjacent.
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: real signal handling lives in the effectful adapter crate.

/// A single interrupt event delivered by a [`SignalSource`] (one SIGINT).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupt;

/// The source of interrupt events the supervisor's shutdown state machine reads.
pub trait SignalSource {
    /// Block until the next interrupt arrives.
    fn next_interrupt(&self) -> Interrupt;
}
