//! The service → active-run-token registry `Force` reads to kill a wedged service's
//! in-flight child group. The run's token is minted deep in the system side and never
//! reaches the supervisor, so the run path registers it here for the run's extent. A
//! wedged run never drops its guard, which is exactly the case `Force` must reach.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::sync::lock;

/// The shared service → active-run-token registry, written by the run path and read by
/// `Force`.
#[derive(Debug, Default)]
pub struct ActiveRuns {
    inner: Mutex<HashMap<String, Vec<String>>>,
}

impl ActiveRuns {
    /// A registry with no live runs, shared as an `Arc`.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Records that `service` has a live run tracked under `token`. A `Vec`, so an overlap a
    /// future drive might allow is not silently lost.
    pub fn register(&self, service: &str, token: &str) {
        lock(&self.inner)
            .entry(service.to_owned())
            .or_default()
            .push(token.to_owned());
    }

    /// Drops the first registration matching `(service, token)`, and the service's entry once
    /// empty.
    pub fn deregister(&self, service: &str, token: &str) {
        let mut inner = lock(&self.inner);
        let Some(tokens) = inner.get_mut(service) else {
            return;
        };
        if let Some(pos) = tokens.iter().position(|t| t == token) {
            tokens.remove(pos);
        }
        if tokens.is_empty() {
            inner.remove(service);
        }
    }

    /// The tokens of `service`'s live runs, in registration order.
    pub fn tokens_for(&self, service: &str) -> Vec<String> {
        lock(&self.inner).get(service).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each row registers then deregisters `(service, token)` pairs in order, and reads
    /// `tokens_for` per service after: a deregister removes only the first matching token,
    /// touches no other service, and is a no-op for a service that never registered.
    #[test]
    fn deregister_removes_one_matching_token_of_its_own_service() {
        type Pairs = &'static [(&'static str, &'static str)];
        type Tokens = &'static [(&'static str, &'static [&'static str])];
        let rows: &[(&str, Pairs, Pairs, Tokens)] = &[
            (
                "a twice-registered token leaves one copy",
                &[("svc", "tok"), ("svc", "tok")],
                &[("svc", "tok")],
                &[("svc", &["tok"])],
            ),
            (
                "the second deregister empties it",
                &[("svc", "tok"), ("svc", "tok")],
                &[("svc", "tok"), ("svc", "tok")],
                &[("svc", &[])],
            ),
            (
                "services are isolated",
                &[("a", "tok-a"), ("b", "tok-b")],
                &[("a", "tok-a")],
                &[("a", &[]), ("b", &["tok-b"])],
            ),
            (
                "an unknown service is a no-op",
                &[],
                &[("ghost", "tok")],
                &[("ghost", &[])],
            ),
        ];
        for (label, registered, deregistered, expect) in rows {
            let runs = ActiveRuns::new();
            for (svc, tok) in *registered {
                runs.register(svc, tok);
            }
            for (svc, tok) in *deregistered {
                runs.deregister(svc, tok);
            }
            for (svc, tokens) in *expect {
                assert_eq!(runs.tokens_for(svc), tokens.to_vec(), "{label}: {svc}");
            }
        }
    }
}
