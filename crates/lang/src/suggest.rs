//! "Did you mean …?" for unknown names: the flat path of `afkd-config`'s `suggest`,
//! ported here because v2 does not depend on the v1 crate (lang-v2 §21.3).
//!
//! v2 names have no `::` segments, so only the flat Levenshtein distance is kept, and
//! one rule is added in front of it: a candidate that differs only in case wins
//! outright, since §2.4 makes `repo` for `REPO` the likeliest slip of all.

/// The largest edit distance still treated as a plausible typo.
const MAX_DISTANCE: usize = 2;

/// The candidate closest to `input`: one equal to it ignoring case, else the nearest
/// by Levenshtein distance when that distance is at most two and less than the
/// input's length, so a short input needs a tight match. Ties go to the earliest
/// candidate.
pub(crate) fn nearest<'c>(input: &str, candidates: &[&'c str]) -> Option<&'c str> {
    if input.is_empty() {
        return None;
    }
    if let Some(same) = candidates
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(input))
    {
        return Some(same);
    }
    let limit = MAX_DISTANCE.min(input.chars().count().saturating_sub(1));
    candidates
        .iter()
        .map(|candidate| (*candidate, levenshtein(input, candidate)))
        .filter(|&(_, distance)| distance <= limit)
        .min_by_key(|&(_, distance)| distance)
        .map(|(candidate, _)| candidate)
}

/// The Levenshtein edit distance between `a` and `b` over `char`s, with a rolling
/// two-row table.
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

    const NAMES: &[&str] = &["builder", "critic", "REPO", "gate"];

    #[test]
    fn levenshtein_counts_chars() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("buidler", "builder"), 2);
        assert_eq!(levenshtein("café", "cafe"), 1);
    }

    #[test]
    fn a_case_only_slip_wins_over_a_nearer_spelling() {
        assert_eq!(nearest("repo", NAMES), Some("REPO"));
        assert_eq!(nearest("Gate", &["gates", "gate"]), Some("gate"));
    }

    #[test]
    fn a_typo_within_the_bound_is_suggested() {
        assert_eq!(nearest("buidler", NAMES), Some("builder"));
        assert_eq!(nearest("critc", NAMES), Some("critic"));
    }

    #[test]
    fn a_wild_or_short_miss_is_not() {
        assert_eq!(nearest("xyzzy", NAMES), None);
        assert_eq!(nearest("", NAMES), None);
        // Two characters allow one edit only.
        assert_eq!(nearest("ga", NAMES), None);
        assert_eq!(nearest("ab", &["abc"]), Some("abc"));
    }

    #[test]
    fn ties_go_to_the_earliest_candidate() {
        assert_eq!(nearest("cat", &["bat", "hat"]), Some("bat"));
    }
}
