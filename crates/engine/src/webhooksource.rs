//! The inbound-request seam: the engine's only webhook doorbell source (ADR-0055). The
//! adapter is a dumb source that authenticates a request by its capability id, in
//! constant time, and yields it; the engine owns the run policy and never sees the id. A
//! source that cannot start, or lost its endpoint, fails rather than reading as armed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::sync::StopToken;

/// The request that rang a webhook's doorbell, a slot's `webhook.Request`; [`Default`] is
/// the empty request a forced run is passed.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WebhookRequest {
    /// The method as sent: `POST`, `GET`.
    pub method: String,
    /// The request target with the secret id redacted: `/hook/***`, plus `?query` when
    /// one was sent.
    pub path: String,
    /// Exactly the `Content-Length` bytes of body, lossy UTF-8; a chunked body is not
    /// decoded.
    pub body: String,
    /// Every header by lower-cased name, its value trimmed, repeats joined with `", "`.
    pub headers: BTreeMap<String, String>,
}

/// How a [`WebhookSource::next_delivery`] call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    /// Authenticated requests arrived; a burst during a run is coalesced by the adapter into
    /// one `Delivered` of its last request.
    Delivered(WebhookRequest),
    /// The stop token was flipped before any delivery arrived: the trigger drains.
    Interrupted,
    /// The source has no endpoint: it could not bind, or its endpoint died. The trigger
    /// faults with the reason, since a doorbell nobody can ring must not look armed.
    Failed(String),
}

/// A fakeable inbound-request source bound to one registered webhook id.
pub trait WebhookSource {
    /// Blocks for the next authenticated delivery, returns `Interrupted` when `stop` flips, or
    /// `Failed` when there is no endpoint left. Deliveries during a run are coalesced, so the
    /// synchronous drive loop never loses one.
    fn next_delivery(&self, stop: &StopToken) -> DeliveryOutcome;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request with unicode in its path, body and headers comes back equal from its JSON.
    #[test]
    fn a_webhook_request_round_trips_through_serde_json() {
        let request = WebhookRequest {
            method: "POST".to_owned(),
            path: "/hook/***?name=Zoë".to_owned(),
            body: "päylöad 🚀 日本語".to_owned(),
            headers: BTreeMap::from([
                (
                    "content-type".to_owned(),
                    "text/plain; charset=utf-8".to_owned(),
                ),
                ("x-sender".to_owned(), "Renée, Åsa".to_owned()),
            ]),
        };
        let text = serde_json::to_string(&request).unwrap();
        assert_eq!(
            serde_json::from_str::<WebhookRequest>(&text).unwrap(),
            request
        );
    }
}
