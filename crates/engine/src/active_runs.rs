//! The service → active-run-token registry the supervisor reads to force-kill a
//! wedged service's in-flight child group.
//!
//! A run's child process group is tracked (in the effectful adapter's
//! [`ChildProcessGroups`](crate::process::ProcessGroups)) under the run's
//! per-run token — but that token is minted deep on the system side and never
//! reaches the supervisor, so a `ServiceControl::Force` has no way to name the
//! group it must cut. This registry is that missing link: the run path registers
//! `(service, token)` for the exact extent of a run (via an RAII guard whose
//! lifetime is the run body), and the supervisor's Force arm looks the service
//! up here to resolve the live token(s) and SIGKILL them through the same
//! `ProcessGroups` registry `kill_all` reaps (ADR-0026).
//!
//! It is deliberately *not* a second child-tracking mechanism: it records only
//! the token string, so the supervisor can address the one registry that already
//! holds every group. A wedged run never drops its guard, so its token stays
//! registered — precisely the case Force must reach.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::sync::lock;

/// The shared service → active-run-token registry. Written by the run path (one
/// entry per live run) and read by the supervisor's Force arm. `Send + Sync`,
/// shared as an `Arc` from the single production mint point (`build_first`).
#[derive(Debug, Default)]
pub struct ActiveRuns {
    inner: Mutex<HashMap<String, Vec<String>>>,
}

impl ActiveRuns {
    /// A registry with no live runs, shared as an `Arc`.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record that `service` has a live run tracked under `token`. A service can
    /// hold more than one live token at once (an `init`/`cleanup` body and an
    /// `on_trigger` run never overlap on today's single-threaded drive, but the
    /// registry is a `Vec` so a future overlap is not silently lost).
    pub fn register(&self, service: &str, token: &str) {
        lock(&self.inner)
            .entry(service.to_string())
            .or_default()
            .push(token.to_string());
    }

    /// Drop the first registration matching `(service, token)` — the run ended
    /// (normally, faulting, or panicking; a *wedge* never reaches here, which is
    /// why Force still finds the token). Removing the whole service entry when it
    /// empties keeps the map from accreting dead keys.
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

    /// The tokens of `service`'s live runs, in registration order. Empty when the
    /// service has nothing in flight (so Force cuts no group).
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
