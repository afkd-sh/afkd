//! The **claim marker**: the text a fire writes into a unit's comment log to hold
//! it, the predicate that recognizes one, and the cadence a held claim is renewed
//! at.
//!
//! Which contender *wins* a race is the plugin's decision, made over its own comment
//! ids; what every plugin shares is the marker's spelling, so a claim written by one
//! instance is read as a claim by every other. Nothing here reaches the network or
//! the clock.

use std::time::Duration;

/// Marker prefix on a claim comment (the lightweight lock).
pub const CLAIM_MARKER: &str = "[afkd-claim]";

/// A claim's lifetime, measured from its **last renewal** — after it, the claim is
/// stale and no longer keeps a rival out. Not a DSL knob: one number every tracker
/// claims under, so no board can be half-locked.
///
/// It no longer bounds a *live* run: the fire holding a claim renews it every
/// [`CLAIM_RENEW`] for as long as it runs, so this only says how long a **dead**
/// run's marker keeps others out.
pub const CLAIM_LIFETIME: Duration = Duration::from_secs(3600);

/// How often a fire re-asserts the claim it holds, so a rival reads it as still
/// live however long the run takes. Twelve missed renewals before a claim whose
/// holder has stopped renewing reads as dead ([`CLAIM_LIFETIME`]) — wide enough
/// that a flaky forge or a slow round-trip cannot age out a claim somebody is
/// actively working under.
pub const CLAIM_RENEW: Duration = Duration::from_secs(300);

/// The text of a claim comment carrying `owner`'s identity.
pub fn claim_text(owner: &str) -> String {
    format!("{CLAIM_MARKER} owner={owner}")
}

/// The text of a claim comment's `renewal`th **renewal** — still a claim
/// ([`is_claim`]), and still carrying `owner`.
///
/// The counter is in the body deliberately: a vendor asked to edit a comment to
/// the text it already holds is entitled to leave its last-touched stamp where it
/// was, and that stamp is the whole liveness signal. A body that changes every
/// renewal cannot be optimized away.
pub fn claim_renewal_text(owner: &str, renewal: u64) -> String {
    format!("{CLAIM_MARKER} owner={owner} renewal={renewal}")
}

/// Whether a comment's text is a claim comment.
pub fn is_claim(text: &str) -> bool {
    text.trim_start().starts_with(CLAIM_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_text_carries_the_marker_and_owner() {
        assert_eq!(claim_text("me"), "[afkd-claim] owner=me");
        // The owner is a vendor identity handed through verbatim — a 24-hex object
        // id, a login with punctuation, a display name with non-ASCII in it.
        assert_eq!(
            claim_text("6a7f118d0000000000000045"),
            "[afkd-claim] owner=6a7f118d0000000000000045"
        );
        assert_eq!(
            claim_text("björn-öst[bot]"),
            "[afkd-claim] owner=björn-öst[bot]"
        );
        // Whatever it says, it is recognized as a claim again.
        for owner in ["me", "björn-öst[bot]", ""] {
            assert!(is_claim(&claim_text(owner)), "round-trips for {owner:?}");
        }
    }

    #[test]
    fn is_claim_ignores_leading_space_and_other_markers() {
        // A vendor's renderer may indent or newline-prefix the body; the marker still
        // leads the text.
        assert!(is_claim("[afkd-claim] owner=me"));
        assert!(is_claim("   [afkd-claim] owner=me"));
        assert!(is_claim("\n\n[afkd-claim] owner=me"));
        // afkd's *other* bookkeeping markers are not claims, nor is human prose that
        // merely mentions one, nor an empty body.
        assert!(!is_claim("[afkd-ran] upto=1970-01-01T00:01:40Z"));
        assert!(!is_claim("[afkd-attempt] 2/3: agent exited 1"));
        assert!(!is_claim(
            "seen a stray [afkd-claim] on this card — whose is it?"
        ));
        assert!(!is_claim(""));
        assert!(!is_claim("   \n "));
    }

    #[test]
    fn renewal_text_is_still_a_claim_and_changes_per_renewal() {
        assert_eq!(
            claim_renewal_text("me", 4),
            "[afkd-claim] owner=me renewal=4"
        );
        // The same vendor identities `claim_text` carries verbatim — a forge login
        // with punctuation and non-ASCII, a bare 24-hex object id, and the empty owner a
        // board that names nobody yields.
        for owner in ["me", "björn-öst[bot]", "6a7f118d0000000000000045", ""] {
            assert!(
                is_claim(&claim_renewal_text(owner, 1)),
                "a renewal is still a claim for {owner:?}"
            );
            // The body MUST move each renewal, or a vendor may leave the
            // last-touched stamp — the whole liveness signal — where it was.
            assert_ne!(
                claim_renewal_text(owner, 1),
                claim_renewal_text(owner, 2),
                "renewals differ for {owner:?}"
            );
            // And a renewal never reads as the first post, so the two are
            // distinguishable in a thread.
            assert_ne!(claim_renewal_text(owner, 1), claim_text(owner));
        }
    }
}
