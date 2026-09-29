//! The inbound-request seam: the engine's only **webhook doorbell** source (ADR-0055).
//!
//! An inbound HTTP listener is effectful and OS-specific (a bound TCP socket), so —
//! exactly like the filesystem [`FsWatch`](crate::fswatch::FsWatch) source and the
//! monotonic [`Clock`](crate::clock::Clock) — it sits behind a port defined here
//! (pure engine) and satisfied in the effectful adapter crate (`afkd-system`, over a
//! blocking HTTP server), faked in tests. The split is the same SoC: the adapter is a
//! **dumb source** that authenticates a request and yields it as "the doorbell rang",
//! while the engine owns the run policy (run once per delivery).
//!
//! **A doorbell that carries its request.** A [`DeliveryOutcome::Delivered`] carries the
//! [`WebhookRequest`] that rang it — method, redacted path, headers and a body bounded by
//! the adapter's cap — which a v2 `on_run(run, request)` is passed (lang-v2 §13.6); a v1
//! service's steps never read it. A valid authenticated request runs the service's
//! `on_trigger` body exactly as the [`IntervalTrigger`](crate::trigger::IntervalTrigger)
//! runs on a timer. The body is untrusted text the config author chooses to use.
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

use std::collections::BTreeMap;

use crate::sync::StopToken;

/// The request that rang a webhook's doorbell: a v2 `on_run`'s `afkd.Webhook_Request`
/// (lang-v2 §13.6). [`Default`] is the empty request an operator forced run is passed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WebhookRequest {
    /// The method as sent: `POST`, `GET`.
    pub method: String,
    /// The request target with the secret id redacted: `/hook/***`, plus `?query` when
    /// one was sent.
    pub path: String,
    /// Exactly the `Content-Length` bytes of body, lossy UTF-8; empty when the request
    /// declared none (a chunked body is not decoded).
    pub body: String,
    /// Every header by lower-cased name, its value trimmed, repeats joined with `", "`.
    pub headers: BTreeMap<String, String>,
}

/// How a [`WebhookSource::next_delivery`] call ended (mirrors
/// [`WatchOutcome`](crate::fswatch::WatchOutcome) for the filesystem source): an
/// authenticated request rang the doorbell, the stop was flipped while blocked, or the
/// source has no endpoint to listen on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// One or more authenticated requests for this source's id arrived, carrying the
    /// latest. A burst that arrived during an in-flight run is coalesced by the adapter
    /// into one `Delivered` of its last request on the next call, so the synchronous
    /// drive loop collapses it to a single follow-up.
    Delivered(WebhookRequest),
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
    /// while the engine is busy running a run are **coalesced by the adapter** and
    /// delivered as one `Delivered` of the latest on the next call, so the synchronous drive loop never
    /// loses a delivery it did not get to read (the single-slot rule, ADR-0016 §4).
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome;
}
