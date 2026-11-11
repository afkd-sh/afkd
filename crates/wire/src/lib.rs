//! The daemon–client contract: what crosses between a running daemon and its clients, on the
//! control socket and through the home files both sides read. The daemon serves it and a
//! client reads it, and neither crate depends on the other, so the contract sits here, below
//! both.
//!
//! On the socket: the [`proto`] codec, the endpoint a client dials ([`endpoint`]), the stream
//! both transports share ([`transport`]), the engine↔wire trace mapping ([`convert`]) and the
//! operator verbs ([`verb`]). As documents: the status report ([`status`]), the run listing
//! ([`runs`]), the validate card ([`card`]) and the readiness report ([`doctor`]). Off disk:
//! the home layout ([`paths`]), the credential file of a machine joined to an organization
//! ([`cloud`]), and the run records ([`backfill`], [`tracefile`], [`logfile`]), which the
//! daemon serves to a TCP client and a local client reads in place.

#![deny(clippy::expect_used)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]

use std::time::Duration;

pub mod backfill;
pub mod card;
pub mod cloud;
pub mod convert;
pub mod doctor;
pub mod endpoint;
pub mod keepalive;
pub mod logfile;
pub mod paths;
pub mod proto;
pub mod runs;
pub mod status;
pub mod tracefile;
pub mod transport;
pub mod verb;

// The run and report fixtures the daemon's and the clients' tests share; the `testutil`
// feature lets a consumer reach them from its `[dev-dependencies]`.
#[cfg(any(test, feature = "testutil"))]
pub mod testutil;

/// The exit intent of a completed invocation, which the binary maps to an exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A mode ran and succeeded. `afkd_quit` exits through here, and the process
    /// manager relaunches the new binary.
    Success,
    /// A mode ran but failed, or config could not load.
    Failure,
    /// No mode was named (usage shown), or unrecognized words were given.
    Usage,
    /// `doctor` ran on a valid config but the host is not ready.
    NotReady,
    /// A second keyboard interrupt forced an immediate quit during run mode.
    Interrupted,
}

impl Outcome {
    /// The numeric process exit code this outcome maps to.
    #[must_use]
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Failure => 1,
            Self::Usage => 2,
            // Distinct from 1 so automation routes config and host faults to their owners.
            Self::NotReady => 3,
            Self::Interrupted => 130,
        }
    }
}

/// Whole milliseconds from one test override variable, or the fallback, a malformed value
/// included. Split out so it is decidable without the shared process environment.
#[must_use]
pub fn millis_or(raw: Option<String>, fallback: Duration) -> Duration {
    raw.and_then(|raw| raw.parse::<u64>().ok())
        .map_or(fallback, Duration::from_millis)
}
