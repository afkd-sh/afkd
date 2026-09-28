//! The inbound-request seam: the engine's only **webhook doorbell** source (ADR-0055).
//!
//! An inbound HTTP listener is effectful and OS-specific (a bound TCP socket), so —
//! exactly like the filesystem [`FsWatch`](crate::fswatch::FsWatch) source and the
//! monotonic [`Clock`](crate::clock::Clock) — it sits behind a port defined here
//! (pure engine) and satisfied in the effectful adapter crate (`afkd-system`, over a
//! blocking HTTP server), faked in tests. The split is the same SoC: the adapter is a
//! **dumb source** that authenticates a request and yields a single "the doorbell
//! rang" signal, while the engine owns the run policy (run once, coalesce a burst).
//!
//! **Doorbell only.** A [`DeliveryOutcome::Delivered`] carries no payload — the request
//! body is ignored, so no untrusted external data ever reaches the agent. A valid
//! authenticated request runs the service's `on_trigger` body exactly as the
//! [`IntervalTrigger`](crate::trigger::IntervalTrigger) runs on a timer.
//!
//! **The `id` is the secret.** Authentication is a capability URL: the adapter matches
//! the request path's id against the registered id (constant-time) and only a match
//! reaches this source as a `Delivered`. The engine never sees the id — it only asks "did
//! an authenticated request for my id arrive next?".
//!
//! Stop is honoured **at the source**: [`WebhookSource::next_delivery`] returns
//! [`DeliveryOutcome::Interrupted`] the moment the [`StopToken`] is flipped, so a
//! webhook service drains promptly under shutdown (ADR-0005 / ADR-0009).
//!
//! A source that cannot **start**, or that has **lost** the endpoint it was listening
//! on, says so with [`DeliveryOutcome::Failed`] — the exact counterpart of
//! [`WatchOutcome::Failed`](crate::fswatch::WatchOutcome::Failed), and the reason a dead
//! doorbell can never read as `armed`: the trigger turns it into a
//! [`DriveOutcome::Faulted`](crate::trigger::DriveOutcome::Faulted) and the supervisor
//! parks the service `Crashed` with the reason.

use crate::sync::StopToken;

/// How a [`WebhookSource::next_delivery`] call ended (mirrors
/// [`WatchOutcome`](crate::fswatch::WatchOutcome) for the filesystem source): an
/// authenticated request rang the doorbell, the stop was flipped while blocked, or the
/// source has no endpoint to listen on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// One or more authenticated requests for this source's id arrived. Carries no
    /// payload — the body is ignored (doorbell only). A burst that buffered during an
    /// in-flight run is coalesced by the adapter's channel into one `Delivered` on the
    /// next call, so the synchronous drive loop collapses it to a single follow-up.
    Delivered,
    /// The stop token was flipped before any delivery arrived: the trigger drains.
    Interrupted,
    /// The source has no endpoint: it could not **start** (the address cannot be bound)
    /// or the endpoint it was listening on **died** under it. Carries the operator-facing
    /// reason, which the trigger returns as a
    /// [`DriveOutcome::Faulted`](crate::trigger::DriveOutcome::Faulted) — a doorbell
    /// nobody can ring must not leave its service looking armed.
    Failed(String),
}

/// A fakeable inbound-request source bound to **one** registered webhook id — the
/// engine's only webhook doorbell source (ADR-0055).
///
/// Defined here (pure engine), satisfied in the adapter (`afkd-system`, as a
/// registration handle on a shared HTTP server), faked in tests — the same SoC the
/// filesystem [`FsWatch`](crate::fswatch::FsWatch) and the monotonic
/// [`Clock`](crate::clock::Clock) draw. The id is fixed at construction; the engine
/// only asks "did an authenticated request for my id arrive next?" and the adapter
/// answers, having already authenticated (a non-match never reaches here).
pub trait WebhookSource {
    /// Block for the next authenticated delivery to this source's id, return
    /// [`DeliveryOutcome::Interrupted`] when `stop` is flipped, or
    /// [`DeliveryOutcome::Failed`] when there is no endpoint left to wait on — the
    /// source could not start, or the one it had died. Deliveries that arrive
    /// while the engine is busy running a run are **buffered by the adapter** and
    /// delivered as one `Delivered` on the next call, so the synchronous drive loop never
    /// loses a delivery it did not get to read (the single-slot rule, ADR-0016 §4).
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome;
}
