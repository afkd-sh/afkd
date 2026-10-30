//! Derives a stable `claude` session id from an agent's resolved session key (ADR-0067):
//! a deterministic v5 uuid over `<service>/<agent>/<key>`, so the same triple always
//! resumes the same conversation and afkd persists no key→id map.

use uuid::Uuid;

/// The afkd namespace uuid every session key is folded under. Never change it: every
/// existing session id derives from it, so a new value would orphan every conversation.
pub(crate) const NAMESPACE: Uuid = Uuid::from_u128(0x9f2b_6d41_7c58_4e0a_b3d6_1a8f_25c4_e90b);

/// Folds `<service>/<agent>/<resolved key>` into the session's uuid, as `--session-id` and
/// `--resume` expect. The service keeps two services grooming one unit from sharing a
/// conversation; it is empty for `None`.
#[must_use]
pub fn session_id(service: Option<&str>, agent: &str, resolved_key: &str) -> String {
    let name = format!("{}/{agent}/{resolved_key}", service.unwrap_or(""));
    Uuid::new_v5(&NAMESPACE, name.as_bytes()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_is_pinned_and_keyed_by_the_whole_triple() {
        // A literal, not a recomputation: the id is a v5 uuid under `NAMESPACE`, and a
        // changed namespace or name format would orphan every live conversation. The
        // hyphenated lower-case form is what claude's flags expect.
        let base = session_id(Some("groomer"), "bot", "digest");
        assert_eq!(base, "f55e8485-eae3-5e12-b858-e9e2b34dc52a");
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
        // An absent service folds to the empty string.
        assert_eq!(
            session_id(None, "bot", "digest"),
            session_id(Some(""), "bot", "digest")
        );
    }
}
