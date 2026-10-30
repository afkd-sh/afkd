//! "Did you mean …?" for unknown names: the crate's one suggestion helper, which the
//! root re-exports as `nearest_keyword` for the wiring layer's kinds, keys and names.
//!
//! v2 names have no `::` segments, so the distance is the flat Levenshtein one, with
//! one rule in front of it: a candidate that differs only in case wins outright, since
//! §2.4 makes `repo` for `REPO` the likeliest slip of all.
//!
//! Beside it sit the habits other languages leave: `null` and `None`, `True` and `yes`,
//! each with the hint naming its v2 form, and the short quote of source a hint echoes.

/// The largest edit distance still treated as a plausible typo.
const MAX_DISTANCE: usize = 2;

/// The candidate closest to `input`: one equal to it ignoring case, else the nearest
/// by Levenshtein distance when that distance is at most two and less than the
/// input's length, so a short input needs a tight match. Ties go to the earliest
/// candidate.
#[must_use]
pub fn nearest<'c>(input: &str, candidates: &[&'c str]) -> Option<&'c str> {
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

/// The hint for a word another language uses for "no value": v2 spells it `nil`.
pub(crate) const NO_NULL: &str = "afkd spells \"no value\" nil, and only a T? holds it";

/// Whether `word` is another language's spelling of "no value".
pub(crate) fn null_word(word: &str) -> bool {
    matches!(word, "null" | "None" | "undefined")
}

/// The boolean `word` spells in a config format or another language: `yes`, `on`,
/// `True` for `true`, `no`, `off`, `False` for `false`.
pub(crate) fn boolean_spelling(word: &str) -> Option<&'static str> {
    match word {
        "yes" | "on" | "True" => Some("true"),
        "no" | "off" | "False" => Some("false"),
        _ => None,
    }
}

/// The hint for `word`, an unknown name, when another language's habit explains it: a
/// boolean or a null spelled the way that language spells it.
pub(crate) fn habit_hint(word: &str) -> Option<String> {
    if let Some(b) = boolean_spelling(word) {
        return Some(format!("did you mean \"{b}\"?"));
    }
    null_word(word).then(|| NO_NULL.to_owned())
}

/// `text` cut to its first 60 characters, ending in `…` if it was longer.
pub(crate) fn shortened(text: &str) -> String {
    const MAX: usize = 60;
    match text.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Source `text` a hint quotes back: [`shortened`] when it is one line, else `…`.
pub(crate) fn snippet(text: &str) -> String {
    if text.contains('\n') {
        "…".to_owned()
    } else {
        shortened(text)
    }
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
    fn habit_words_get_their_v2_spelling() {
        assert_eq!(
            habit_hint("True").as_deref(),
            Some("did you mean \"true\"?")
        );
        assert_eq!(
            habit_hint("off").as_deref(),
            Some("did you mean \"false\"?")
        );
        assert_eq!(habit_hint("undefined").as_deref(), Some(NO_NULL));
        assert_eq!(habit_hint("TRUE"), None);
        assert_eq!(habit_hint("nothing"), None);
    }

    #[test]
    fn a_snippet_is_one_short_line() {
        assert_eq!(snippet("\"日本 ✓\""), "\"日本 ✓\"");
        assert_eq!(snippet("[\n  1,\n]"), "…");
        let long = "é".repeat(61);
        assert_eq!(snippet(&long), format!("{}…", "é".repeat(60)));
    }

    #[test]
    fn a_two_edit_typo_in_a_long_key_is_suggested() {
        const KEYS: &[&str] = &["model", "effort", "permission_mode", "timeout"];
        assert_eq!(nearest("permision_mod", KEYS), Some("permission_mode"));
        assert_eq!(nearest("efort", KEYS), Some("effort"));
    }

    #[test]
    fn ties_go_to_the_earliest_candidate() {
        assert_eq!(nearest("cat", &["bat", "hat"]), Some("bat"));
    }
}
