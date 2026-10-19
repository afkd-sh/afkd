//! The **claim marker**: the prefix that marks a comment on a unit as a claim, the
//! predicate that recognizes one, and the cadence a held claim is renewed at.
//!
//! The plugin writes the claim comment, decides which contender *wins* a race over
//! its own comment ids, and decides when a claim has gone stale. What afkd needs is
//! to *recognise* a claim, so the comment watch can filter a rival's claim out of the
//! follow-ups it folds into a run, and to pace the renewals of the claim a run holds.
//! Nothing here reaches the network or the clock.

use std::time::Duration;

/// Marker prefix on a claim comment (the lightweight lock).
pub const CLAIM_MARKER: &str = "[afkd-claim]";

/// How often the spine asks the plugin to re-assert the claim a run holds
/// ([`ForgeUnits::renew_claim`](crate::drive::ForgeUnits::renew_claim)), so a rival
/// reads it as still live however long the run takes. Not a DSL knob.
pub const CLAIM_RENEW: Duration = Duration::from_secs(300);

/// Whether a comment's text is a claim comment.
pub fn is_claim(text: &str) -> bool {
    text.trim_start().starts_with(CLAIM_MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_claim_ignores_leading_space_and_other_markers() {
        // A plugin's renderer may indent or newline-prefix the body; the marker still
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
}
