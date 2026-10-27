//! The OS-interrupt seam: the source of interrupt events the supervisor's shutdown state
//! machine reads, distinct from the control-flow [`crate::signal::Signal`].

/// A single interrupt event. Either kind begins a graceful quit; they differ only in what
/// a second one does while the quit drains.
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
    /// Blocks until the next interrupt arrives.
    fn next_interrupt(&self) -> Interrupt;
}
