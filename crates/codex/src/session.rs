//! Resolve an agent's `session "<key>"` setting into the key the provider's
//! thread-id map is stored under (ADR-0067).
//!
//! Pure: no I/O, no process. The DSL key is free text; [`resolve_key`] substitutes
//! any `@{run:thread}` in it against the fire's claimed-unit thread, and
//! [`store_key`] folds the resolved key with the service and agent names into the
//! `<service>/<agent>/<key>` triple [`crate::store`] keys its entries by.
//!
//! The triple is what keeps two services grooming the same unit from sharing one
//! conversation: the service name is part of the key, so their entries diverge even
//! when the resolved key is identical.
//!
//! Codex mints its own thread ids and has no `--session-id`, so — unlike claude,
//! which folds this same triple into a deterministic uuid it then *tells* the CLI —
//! the resolved key is only half the story here: the other half is the id codex
//! reported, remembered in the afkd home. That map is the provider's business,
//! exactly as ADR-0067 anticipated for a second worker
//! (`docs/adr/0067-reusable-agent-sessions.md:92-97`). The **resolution** step,
//! though, is one shared semantic across both providers — see the app's
//! `codex_and_claude_resolve_a_session_key_identically` parity test.

/// Resolve a raw `session` key against the fire's claimed-unit `thread`.
///
/// Every `@{run:thread}` in `raw` is substituted with `thread`. A constant key (no
/// `@{run:thread}`) passes through unchanged. Returns `None` — the **cold-start
/// fallback** — when `raw` names `@{run:thread}` but `thread` is `None`: the
/// keyless-gate (ADR-0067) makes this unreachable in a valid config, so it is a
/// defensive guard rather than a live path, but it must never key a stored
/// conversation on an empty thread (which would collide every keyless fire onto one
/// conversation).
pub fn resolve_key(raw: &str, thread: Option<&str>) -> Option<String> {
    const THREAD: &str = "@{run:thread}";
    if !raw.contains(THREAD) {
        return Some(raw.to_string());
    }
    let thread = thread?;
    Some(raw.replace(THREAD, thread))
}

/// Fold the `<service>/<agent>/<resolved key>` triple into the string
/// [`crate::store`] keys a remembered thread id by. `service` is empty when `None`
/// (a bare `run_workflow`/one-off agent with no owning service).
pub(crate) fn store_key(service: Option<&str>, agent: &str, resolved_key: &str) -> String {
    format!("{}/{agent}/{resolved_key}", service.unwrap_or(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_key_substitutes_the_thread() {
        assert_eq!(
            resolve_key("@{run:thread}", Some("card-42")).as_deref(),
            Some("card-42")
        );
        // The reference can be embedded in a larger key.
        assert_eq!(
            resolve_key("groom-@{run:thread}", Some("card-42")).as_deref(),
            Some("groom-card-42")
        );
    }

    #[test]
    fn resolve_key_passes_a_constant_through() {
        assert_eq!(resolve_key("digest", None).as_deref(), Some("digest"));
        assert_eq!(
            resolve_key("digest", Some("card-42")).as_deref(),
            Some("digest")
        );
    }

    #[test]
    fn resolve_key_without_a_thread_is_the_cold_start_fallback() {
        assert_eq!(resolve_key("@{run:thread}", None), None);
        assert_eq!(resolve_key("groom-@{run:thread}", None), None);
    }

    #[test]
    fn store_key_folds_service_agent_and_key() {
        assert_eq!(
            store_key(Some("groomer"), "bot", "digest"),
            "groomer/bot/digest"
        );
        // An absent service folds to the empty first segment, so a bare
        // `run_workflow` agent never collides with a service's entry of the same name.
        assert_eq!(store_key(None, "bot", "digest"), "/bot/digest");
    }

    #[test]
    fn store_key_diverges_on_service_agent_or_key() {
        let base = store_key(Some("groomer"), "bot", "digest");
        assert_ne!(base, store_key(Some("other"), "bot", "digest"));
        assert_ne!(base, store_key(Some("groomer"), "other", "digest"));
        assert_ne!(base, store_key(Some("groomer"), "bot", "other"));
    }
}
