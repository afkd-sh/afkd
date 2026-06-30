//! A tiny string-distance helper for "did you mean …?" suggestions.
//!
//! Pure and dependency-free. An unrecognized keyword is matched against the set
//! of valid keywords for its context — knowledge that lives in the grammar and
//! validation layers, never in the presentation layer — and the closest
//! candidate is offered only when it is a *near* match.

/// The largest edit distance still treated as a plausible typo.
const MAX_DISTANCE: usize = 2;

/// Return the candidate closest to `input` by Levenshtein distance, but only
/// when that distance is small enough to be a plausible typo: at most two edits,
/// and strictly less than the input length so short inputs require a tighter
/// match. Ties resolve to the earliest candidate, keeping the choice
/// deterministic.
pub fn nearest(input: &str, candidates: &[&str]) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    let limit = MAX_DISTANCE.min(input.chars().count().saturating_sub(1));
    candidates
        .iter()
        .map(|candidate| (*candidate, levenshtein(input, candidate)))
        .filter(|&(_, distance)| distance <= limit)
        .min_by_key(|&(_, distance)| distance)
        .map(|(candidate, _)| candidate.to_string())
}

/// The Levenshtein edit distance between `a` and `b` (insert / delete /
/// substitute, unit cost), computed with a rolling two-row table over `char`s
/// so it is correct for non-ASCII input and allocates only two small rows.
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr: Vec<usize> = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: &[&str] = &["model", "effort", "permission_mode", "timeout"];

    #[test]
    fn levenshtein_basics() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("model", "model"), 0);
        assert_eq!(levenshtein("modle", "model"), 2); // transposition = two edits
        assert_eq!(levenshtein("rooot", "root"), 1); // one deletion
        assert_eq!(levenshtein("café", "cafe"), 1); // non-ASCII, one substitution
    }

    #[test]
    fn suggests_the_nearest_within_bound() {
        assert_eq!(nearest("modle", KEYS).as_deref(), Some("model"));
        assert_eq!(nearest("efort", KEYS).as_deref(), Some("effort"));
    }

    #[test]
    fn no_suggestion_for_a_wild_typo() {
        assert_eq!(nearest("xyzzy", KEYS), None);
    }

    #[test]
    fn no_suggestion_for_empty_input() {
        assert_eq!(nearest("", KEYS), None);
    }

    #[test]
    fn short_input_requires_a_tight_match() {
        // "ab" is length 2, so the bound tightens to 1; "abc" is distance 1.
        assert_eq!(nearest("ab", &["abc"]).as_deref(), Some("abc"));
        // "ab" vs "abcd" is distance 2, beyond the tightened bound — no guess.
        assert_eq!(nearest("ab", &["abcd"]), None);
    }
}
