//! Derive a stable `claude` session id from an agent's `session "<key>"` setting
//! (ADR-0067 §3).
//!
//! Pure: no I/O, no process. The DSL key is free text; the worker resolves any
//! `@{run:thread}` in it against the run's claim ([`WorkerTask::session_key`]), then
//! this module folds the resolved key with the service and agent names into a
//! **deterministic** name-based (v5) uuid. Deterministic is the whole point — the same
//! `<service>/<agent>/<key>` triple always yields the same id, so afkd never has to
//! persist a key→id map (the alternative, mirroring `FileClaimJournal`, is what the
//! ADR forbids). Same id ⇒ `--resume` continues one conversation; a fresh key ⇒ a
//! fresh conversation.
//!
//! [`WorkerTask::session_key`]: afkd_engine::worker::WorkerTask::session_key

use uuid::Uuid;

/// The fixed afkd namespace uuid the `session` derivation folds every key under
/// (ADR-0067 §3). Arbitrary but pinned: it
/// only has to be stable and afkd-private, so two different afkd features never
/// collide in the v5 name space. Never change it — every existing session id is
/// derived under it, so a new value would silently orphan every live conversation.
pub(crate) const NAMESPACE: Uuid = Uuid::from_u128(0x9f2b_6d41_7c58_4e0a_b3d6_1a8f_25c4_e90b);

/// Fold the `<service>/<agent>/<resolved key>` triple into the session's stable
/// uuid (ADR-0067 §3), rendered as the hyphenated lower-case string
/// `--session-id`/`--resume` expect. `service` is empty when `None` (a bare
/// `run_workflow`/one-off agent with no owning service).
///
/// The triple is what keeps two services grooming the same unit from sharing one
/// conversation: the service name is part of the name, so their ids diverge even
/// when the resolved key is identical.
pub fn session_id(service: Option<&str>, agent: &str, resolved_key: &str) -> String {
    let name = format!("{}/{agent}/{resolved_key}", service.unwrap_or(""));
    Uuid::new_v5(&NAMESPACE, name.as_bytes()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_is_deterministic_and_a_valid_uuid() {
        let a = session_id(Some("groomer"), "bot", "digest");
        let b = session_id(Some("groomer"), "bot", "digest");
        assert_eq!(a, b, "the same triple derives the same id");
        // A hyphenated lower-case uuid string is what claude's flags expect.
        assert!(Uuid::parse_str(&a).is_ok(), "renders a valid uuid: {a}");
        assert_eq!(a, a.to_lowercase());
    }

    #[test]
    fn session_id_diverges_on_service_agent_or_key() {
        let base = session_id(Some("groomer"), "bot", "digest");
        assert_ne!(
            base,
            session_id(Some("other"), "bot", "digest"),
            "service matters"
        );
        assert_ne!(
            base,
            session_id(Some("groomer"), "other", "digest"),
            "agent matters"
        );
        assert_ne!(
            base,
            session_id(Some("groomer"), "bot", "other"),
            "key matters"
        );
        // An absent service is distinct from a service literally named the empty
        // string only in that both fold to "" — documented: `None` == `Some("")`.
        assert_eq!(
            session_id(None, "bot", "digest"),
            session_id(Some(""), "bot", "digest")
        );
    }
}
