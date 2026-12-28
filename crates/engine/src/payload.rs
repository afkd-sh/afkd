//! What a trigger passes its run slots after the run (reference §10.3): an `fswatch` run's
//! changed paths, a `webhook` run's request, or a tracker run's claimed item; and what a
//! script's `main` is passed after the run, its arguments (§18.2). The trigger, or the
//! script's runner, stamps it on the base context. The evaluator reads it, and the run's report
//! names a tracker's item as the run starts.

use std::collections::BTreeMap;

use afkd_lang::Value;
use serde::{Deserialize, Serialize};

pub use crate::webhooksource::WebhookRequest;

/// A run's payload, by the kind of trigger that started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Payload {
    /// `fswatch`'s `changes`: the paths that passed the filter in the debounce window
    /// that fired the run, relative to the service's work dir when under it, else
    /// absolute; de-duplicated and sorted. A forced run's is empty.
    Changes(Vec<String>),
    /// `webhook`'s `request`, the one that rang the doorbell (the latest of a burst).
    Request(WebhookRequest),
    /// A tracker's `item`: the handle of the unit the run claimed.
    Item(Item),
    /// A script's `args` (reference §18.2): every argument after its path, verbatim.
    Args(Vec<String>),
}

/// The handle of a claimed unit (reference §11.9), as the plugin named it and with the
/// fields it sent when it handed the unit over, fixed for every slot the unit reaches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    /// The plugin's own id for the unit.
    pub id: String,
    /// The key the plugin names it by, afkd's claim-journal key for it.
    pub key: String,
    /// Every field the handle type declares beyond `id` and `key`, by name: `Some` the
    /// value the plugin sent, already typed against the manifest, `None` one it left out.
    pub fields: BTreeMap<String, Option<Value>>,
    /// The plugin's install name, `@acme/kanban`: who a field left out was owed by.
    pub plugin: String,
    /// The handle type's name, `Card`.
    pub handle: String,
}

#[cfg(any(test, feature = "testutil"))]
impl Item {
    /// The handle `id` and `key` name, of a type that declares no fields. Its `plugin` and
    /// `handle` are empty: with no field declared, no read ever asks who left one out.
    pub fn new(id: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            key: key.into(),
            fields: BTreeMap::new(),
            plugin: String::new(),
            handle: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind of payload, with unicode text in each, comes back equal from its JSON.
    #[test]
    fn a_payload_round_trips_through_serde_json() {
        let mut item = Item::new("カード-7", "kanban:カード-7");
        item.plugin = "@acme/kanban".to_owned();
        item.handle = "Card".to_owned();
        item.fields.insert(
            "title".to_owned(),
            Some(Value::Str("Größe ändern 🚀".to_owned())),
        );
        item.fields.insert("owner".to_owned(), None);
        let request = WebhookRequest {
            method: "POST".to_owned(),
            path: "/hook/***?q=é".to_owned(),
            body: "{\"msg\":\"héllo wörld ✓\"}".to_owned(),
            headers: BTreeMap::from([("x-note".to_owned(), "naïve, café".to_owned())]),
        };
        let payloads = [
            Payload::Changes(vec!["src/日本語.rs".to_owned(), "docs/ü.md".to_owned()]),
            Payload::Request(request),
            Payload::Item(item),
            Payload::Args(vec!["--name=Zoë".to_owned(), "naïve".to_owned()]),
        ];
        for payload in payloads {
            let text = serde_json::to_string(&payload).unwrap();
            assert_eq!(serde_json::from_str::<Payload>(&text).unwrap(), payload);
        }
    }
}
