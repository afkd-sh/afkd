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
/// When `input` is a qualified token (two or more `::`-separated non-empty
/// segments), the comparison is segment-wise (ADR-0072 §8, generalised to n
/// segments by ADR-0073 §4): a candidate only matches when it has the **same
/// segment count** and at most one segment differs, that one a within-bound
/// typo. So a single-segment slip at any depth earns a hint the flat distance
/// would refuse, while a cross-namespace name typo is refused. Every other input
/// takes the flat path unchanged.
pub fn nearest(input: &str, candidates: &[&str]) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    if let Some(segments) = split_segments(input) {
        return nearest_segmented(&segments, candidates);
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

/// Split `input` into its `::`-separated segments iff there are **two or more**
/// and every one is non-empty; otherwise `None` (a bare token, or a malformed
/// one such as `a::b::` or `::a`).
fn split_segments(input: &str) -> Option<Vec<&str>> {
    let segments: Vec<&str> = input.split("::").collect();
    if segments.len() < 2 || segments.iter().any(|s| s.is_empty()) {
        return None;
    }
    Some(segments)
}

/// The segment-wise match for a qualified input, over its `segments`. A candidate
/// scores only when it too is qualified with the **same segment count** and at
/// most one segment differs, that one within its own [`bound`]; the score is that
/// distance (all segments exact scores 0). A candidate with two segments
/// differing, a different arity, or a bare one is skipped. Min score wins,
/// earliest candidate on a tie, and the whole candidate string is returned so the
/// hint reads `foo::builder`.
///
/// Same arity only is ADR-0073 §4: `a::b` is not a typo of `a::b::c` but a
/// structurally different name, and proposing one for the other would propose a
/// different depth of config as a spelling fix.
fn nearest_segmented(segments: &[&str], candidates: &[&str]) -> Option<String> {
    candidates
        .iter()
        .filter_map(|candidate| {
            let cand = split_segments(candidate)?;
            if cand.len() != segments.len() {
                return None;
            }
            // A non-zero score *is* the "one segment already differed" flag: a
            // differing segment that survives its bound scores at least 1.
            let mut score = 0;
            for (input, cand) in segments.iter().zip(&cand) {
                if input == cand {
                    continue;
                }
                let d = levenshtein(input, cand);
                if score != 0 || d > bound(input) {
                    return None;
                }
                score = d;
            }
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

    #[test]
    fn deep_typo_in_any_single_segment_hints_the_whole_path() {
        // ADR-0073 §4 at n=3: the slip may sit in the last, a middle, or the
        // first segment — each is one within-bound segment edit, and the hint is
        // always the whole corrected path.
        const CANDS: &[&str] = &["a::b::name", "other::b::name"];
        assert_eq!(nearest("a::b::nmae", CANDS).as_deref(), Some("a::b::name"));
        assert_eq!(nearest("a::bb::name", CANDS).as_deref(), Some("a::b::name"));
        assert_eq!(nearest("aa::b::name", CANDS).as_deref(), Some("a::b::name"));
        // Exact wins over a near miss regardless of candidate order (score 0).
        assert_eq!(
            nearest("other::b::name", CANDS).as_deref(),
            Some("other::b::name"),
        );
    }

    #[test]
    fn deep_two_segments_wrong_earns_no_hint() {
        // The n-segment form of `qualified_both_segments_wrong_earns_no_hint`:
        // one slip is a typo, two are a different name.
        assert_eq!(nearest("aa::bb::name", &["a::b::name"]), None);
        assert_eq!(nearest("a::bb::nmae", &["a::b::name"]), None);
    }

    #[test]
    fn deep_suggestions_never_cross_arity() {
        // §4's *same arity only* rule, both directions: a shallower and a deeper
        // candidate are structurally different names, not typos.
        assert_eq!(nearest("a::b::c", &["a::b"]), None);
        assert_eq!(nearest("a::b", &["a::b::c"]), None);
        // …and a bare candidate still never matches a deep input.
        assert_eq!(nearest("a::b::c", &["abc"]), None);
    }

    #[test]
    fn malformed_deep_input_takes_the_flat_path() {
        // An empty segment anywhere means "not a qualified token", so these fall
        // back to the flat distance — exactly as they did at one level, where
        // `split_qualified` refused them too.
        assert_eq!(nearest("a::b::", &["a::b::c"]).as_deref(), Some("a::b::c"));
        assert_eq!(nearest("::a::b", &["a::b::c"]), None);
        // `a:::b` splits into `a` and `:b` — two non-empty segments, so it is
        // scored segment-wise, and `:b` is one edit from `b`.
        assert_eq!(nearest("a:::b", &["a::b"]).as_deref(), Some("a::b"));
    }

    #[test]
    fn deep_segments_are_bounded_per_segment_over_chars() {
        // Non-ASCII segments: the bound counts `char`s, not bytes, so a one-char
        // slip inside a wide segment is still one edit — and a two-char segment
        // tightens to a bound of 1, refusing the two-edit miss.
        assert_eq!(
            nearest(
                "räksmörgås::日本::étage",
                &["räksmörgås::日木::étage", "räksmörgås::日本::etage"],
            )
            .as_deref(),
            Some("räksmörgås::日木::étage"),
        );
        assert_eq!(
            nearest("a::日本", &["a::日本語"]).as_deref(),
            Some("a::日本語")
        );
        assert_eq!(nearest("a::日本", &["a::日本語版"]), None);
    }
}
