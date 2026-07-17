//! The service → active-run-token registry the supervisor reads to force-kill a
//! wedged service's in-flight child group.
//!
//! A run's child process group is tracked (in the effectful adapter's
//! [`ChildProcessGroups`](crate::process::ProcessGroups)) under the run's
//! per-fire token — but that token is minted deep on the system side and never
//! reaches the supervisor, so a `ServiceControl::Force` has no way to name the
//! group it must cut. This registry is that missing link: the run path registers
//! `(service, token)` for the exact extent of a fire (via an RAII guard whose
//! lifetime is the fire body), and the supervisor's Force arm looks the service
//! up here to resolve the live token(s) and SIGKILL them through the same
//! `ProcessGroups` registry `kill_all` reaps (ADR-0026).
//!
//! It is deliberately *not* a second child-tracking mechanism: it records only
//! the token string, so the supervisor can address the one registry that already
//! holds every group. A wedged fire never drops its guard, so its token stays
//! registered — precisely the case Force must reach.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The shared service → active-run-token registry. Written by the run path (one
/// entry per live fire) and read by the supervisor's Force arm. `Send + Sync`,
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
    /// `on_trigger` fire never overlap on today's single-threaded drive, but the
    /// registry is a `Vec` so a future overlap is not silently lost).
    pub fn register(&self, service: &str, token: &str) {
        self.lock()
            .entry(service.to_string())
            .or_default()
            .push(token.to_string());
    }

    /// Drop the first registration matching `(service, token)` — the run ended
    /// (normally, faulting, or panicking; a *wedge* never reaches here, which is
    /// why Force still finds the token). Removing the whole service entry when it
    /// empties keeps the map from accreting dead keys.
    pub fn deregister(&self, service: &str, token: &str) {
        let mut inner = self.lock();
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
        self.lock().get(service).cloned().unwrap_or_default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<String>>> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_for_reads_a_registered_run() {
        let runs = ActiveRuns::new();
        assert!(runs.tokens_for("svc").is_empty());
        runs.register("svc", "tok-1");
        assert_eq!(runs.tokens_for("svc"), vec!["tok-1".to_string()]);
    }

    #[test]
    fn deregister_removes_only_the_first_matching_token() {
        let runs = ActiveRuns::new();
        runs.register("svc", "tok");
        runs.register("svc", "tok");
        runs.deregister("svc", "tok");
        assert_eq!(runs.tokens_for("svc"), vec!["tok".to_string()]);
        runs.deregister("svc", "tok");
        assert!(runs.tokens_for("svc").is_empty());
    }

    #[test]
    fn services_are_isolated() {
        let runs = ActiveRuns::new();
        runs.register("a", "tok-a");
        runs.register("b", "tok-b");
        runs.deregister("a", "tok-a");
        assert!(runs.tokens_for("a").is_empty());
        assert_eq!(runs.tokens_for("b"), vec!["tok-b".to_string()]);
    }

    #[test]
    fn deregister_of_an_unknown_service_is_a_noop() {
        let runs = ActiveRuns::new();
        runs.deregister("ghost", "tok"); // must not panic
        assert!(runs.tokens_for("ghost").is_empty());
    }
}
