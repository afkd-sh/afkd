//! The claim marker: the prefix that marks a comment as a claim, so the comment watch can
//! filter a rival's claim out of the follow-ups, and the cadence a held claim is renewed
//! at. The plugin decides races and staleness.

use std::time::Duration;

/// Marker prefix on a claim comment.
pub(crate) const CLAIM_MARKER: &str = "[afkd-claim]";

/// How often the spine asks the plugin to re-assert the claim a run holds, so a rival
/// reads it as still live however long the run takes.
pub(crate) const CLAIM_RENEW: Duration = Duration::from_secs(300);

/// Whether a comment's text is a claim comment.
#[must_use]
pub(crate) fn is_claim(text: &str) -> bool {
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
