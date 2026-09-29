//! What a trigger passes its run slots after the run (lang-v2 §12.6): the changed paths
//! of an `fswatch` run, the request of a `webhook` run, or the claimed item of a tracker
//! run.
//!
//! The trigger that starts a run stamps its payload onto the base
//! [`RunContext`](crate::context::RunContext) it hands the runner, exactly as it stamps
//! the stop; the evaluator is the only reader, turning it into the slot's second
//! argument. A v1 service's steps never read it.

pub use crate::webhooksource::WebhookRequest;

/// A run's payload, by the kind of trigger that started it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    /// `fswatch`'s `changes`: the paths that passed the filter in the debounce window
    /// that fired the run, relative to the service's work dir when under it, else
    /// absolute; de-duplicated and sorted. A forced run's is empty.
    Changes(Vec<String>),
    /// `webhook`'s `request`, the one that rang the doorbell (the latest of a burst).
    Request(WebhookRequest),
    /// A tracker's `item`: the handle of the unit the run claimed.
    Item(Item),
}

/// The handle of a claimed unit (lang-v2 §13.8), as the plugin named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// The plugin's own id for the unit.
    pub id: String,
    /// The key the plugin names it by, afkd's claim-journal key for it.
    pub key: String,
}
