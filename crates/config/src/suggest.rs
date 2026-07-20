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
///
/// When `input` is a qualified `ns::name` token (exactly one `::`, both
/// segments non-empty), the comparison is segment-wise (ADR-0072 §8): a
/// candidate only matches when one segment is exact and the other is a
/// within-bound typo, so a single-segment slip earns a hint the flat distance
/// would refuse and a cross-namespace name typo is refused. Every other input
/// takes the flat path unchanged.
pub fn nearest(input: &str, candidates: &[&str]) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    if let Some((ns, name)) = split_qualified(input) {
        return nearest_qualified(ns, name, candidates);
    }
    let limit = bound(input);
    candidates
        .iter()
        .map(|candidate| (*candidate, levenshtein(input, candidate)))
        .filter(|&(_, distance)| distance <= limit)
        .min_by_key(|&(_, distance)| distance)
        .map(|(candidate, _)| candidate.to_string())
}

/// The per-input edit bound: at most `MAX_DISTANCE`, and strictly less than the
/// segment length so short segments require a tighter match.
fn bound(segment: &str) -> usize {
    MAX_DISTANCE.min(segment.chars().count().saturating_sub(1))
}

/// Split `input` into `(namespace, name)` iff it is exactly one `::` with both
/// segments non-empty; otherwise `None` (a bare token, or a malformed one).
fn split_qualified(input: &str) -> Option<(&str, &str)> {
    let (ns, name) = input.split_once("::")?;
    if ns.is_empty() || name.is_empty() || name.contains("::") {
        return None;
    }
    Some((ns, name))
}

/// The segment-wise match for a qualified `ns_in::name_in` input. A candidate
/// scores only when it too is qualified and exactly one segment is exact while
/// the other is a within-bound typo (or both are exact, score 0); a candidate
/// with both segments differing, or one that is bare, is skipped. Min score
/// wins, earliest candidate on a tie, and the whole candidate string is returned
/// so the hint reads `foo::builder`.
fn nearest_qualified(ns_in: &str, name_in: &str, candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .filter_map(|candidate| {
            let (cns, cname) = split_qualified(candidate)?;
            let score = if cns == ns_in && cname == name_in {
                0
            } else if cns == ns_in {
                let d = levenshtein(name_in, cname);
                (d <= bound(name_in)).then_some(d)?
            } else if cname == name_in {
                let d = levenshtein(ns_in, cns);
                (d <= bound(ns_in)).then_some(d)?
            } else {
                return None;
            };
            Some((*candidate, score))
        })
        .min_by_key(|&(_, score)| score)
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

    #[test]
    fn qualified_name_typo_hints_the_whole_candidate() {
        // Namespace exact, name one edit off — the flat distance (`::` plus
        // the whole namespace) would blow past the bound, but segment-wise the
        // slip is within the name's window, so we hint the whole candidate.
        assert_eq!(
            nearest("foo::buildr", &["foo::builder"]).as_deref(),
            Some("foo::builder"),
        );
    }

    #[test]
    fn qualified_typo_confined_to_the_matching_namespace() {
        // `bar::bax` has an *exact name* but its namespace is three edits
        // away, so it is refused; the same-namespace name typo wins. This is the
        // decisive "within that namespace, not across all namespaces" case.
        assert_eq!(
            nearest("foo::bax", &["foo::box", "bar::bax"]).as_deref(),
            Some("foo::box"),
        );
    }

    #[test]
    fn qualified_namespace_typo_with_exact_name() {
        // The symmetric arm (ADR-0072 §8 example): name exact, namespace one off.
        assert_eq!(
            nearest("fo::bosse", &["foo::bosse"]).as_deref(),
            Some("foo::bosse"),
        );
    }

    #[test]
    fn qualified_both_segments_wrong_earns_no_hint() {
        assert_eq!(nearest("fooo::builderr", &["foo::builder"]), None);
    }

    #[test]
    fn qualified_never_matches_a_bare_candidate() {
        // §8 bullet 1: a qualified input against a bare candidate never fires.
        assert_eq!(nearest("foo::builder", &["builder"]), None);
        // …and a bare input never matches a qualified candidate either.
        assert_eq!(nearest("builder", &["foo::builder"]), None);
    }

    #[test]
    fn bare_namespace_typo_hints_the_namespace() {
        // `fooo` → `foo`.
        assert_eq!(nearest("fooo", &["foo", "bar"]).as_deref(), Some("foo"));
    }
}
