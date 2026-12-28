//! "Did you mean …?" for unknown names: the crate's one suggestion helper, which the
//! root re-exports as `nearest_keyword` for the wiring layer's kinds, keys and names.
//!
//! Names have no `::` segments, so the distance is the flat optimal string alignment
//! one, Levenshtein's with a swap of two adjacent characters as one edit, since `ko` for
//! `ok` is as common a slip as any. One rule goes in front of it: a candidate that differs
//! only in case wins outright, since §2.4 makes `repo` for `REPO` the likeliest slip of all.
//!
//! Beside it sit the habits other languages leave: `null` and `None`, `True` and `yes`,
//! each with the hint naming its afk form, and the short quote of source a hint echoes.

use crate::ast;

/// The largest edit distance still treated as a plausible typo.
const MAX_DISTANCE: usize = 2;

/// The candidate closest to `input`: one equal to it ignoring case, else the nearest
/// by [`osa_distance`], where swapping two adjacent characters is one edit, when that
/// distance is at most two and less than the input's length, so a short input needs a
/// tight match. Ties go to the earliest candidate.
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
        .map(|candidate| (*candidate, osa_distance(input, candidate)))
        .filter(|&(_, distance)| distance <= limit)
        .min_by_key(|&(_, distance)| distance)
        .map(|(candidate, _)| candidate)
}

/// The candidate a looked-up name most likely meant: one equal to it ignoring case, else
/// the longest candidate the input starts with followed by `_` (`map` for `map_all`), else
/// the longest candidate that is a prefix of the input, else [`nearest`]. A name that
/// extends another with a suffix is a slip [`nearest`] alone misses, since `map_all` is
/// four edits from `map` and from `all`.
#[must_use]
pub(crate) fn find_name<'c>(input: &str, candidates: &[&'c str]) -> Option<&'c str> {
    if input.is_empty() {
        return None;
    }
    if let Some(same) = candidates
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(input))
    {
        return Some(same);
    }
    let longest = |wanted: &dyn Fn(&str) -> bool| {
        candidates
            .iter()
            .filter(|candidate| !candidate.is_empty() && wanted(candidate))
            .max_by_key(|candidate| candidate.len())
            .copied()
    };
    longest(&|candidate| {
        input
            .strip_prefix(candidate)
            .is_some_and(|rest| rest.starts_with('_'))
    })
    .or_else(|| longest(&|candidate| input.starts_with(candidate)))
    .or_else(|| nearest(input, candidates))
}

/// The hint for a word another language uses for "no value": afk spells it `nil`.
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
    cut_to(text, 60)
}

/// `text` cut to its first `max` characters, ending in `…` if it was longer.
pub(crate) fn cut_to(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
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

/// The error for a settings body after a struct's name anywhere but a top-level
/// constant's own value.
pub(crate) const BODY_AT_TOP_LEVEL: &str = "a settings body is written at the top level only";

/// The hint for a settings `body` written after the struct `written`, outside the top
/// level: the struct literal `written{ key: value }`, with the first setting as a field
/// when it is a single value, and `, …` when more settings follow. `Name{ … }` when there
/// is no setting or the first is no single value: a jitter, a nested body, a block, a
/// slot or a bare comma list. `src` is the file's whole text.
pub(crate) fn struct_literal_hint(written: &str, body: &ast::Body, src: &str) -> String {
    let single = body.settings.first().and_then(|setting| {
        let ast::SettingValue::Expr(value) = &setting.value else {
            return None;
        };
        let text = &src[value.span.start..value.span.end];
        if matches!(value.kind, ast::ExprKind::List(_)) && !text.starts_with('[') {
            return None;
        }
        Some(format!("{}: {}", setting.key.name, snippet(text)))
    });
    match single {
        Some(field) if body.settings.len() > 1 => format!("write `{written}{{ {field}, … }}`"),
        Some(field) => format!("write `{written}{{ {field} }}`"),
        None => format!("write `{written}{{ … }}`"),
    }
}

/// The optimal string alignment distance between `a` and `b` over `char`s: Levenshtein's
/// insert, delete and substitute, plus swapping two adjacent characters, each one edit, with
/// no substring edited twice. A rolling three-row table.
fn osa_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev2: Vec<usize> = vec![0; b.len() + 1];
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr: Vec<usize> = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
            // Take the swap of this pair and the one before it as a single edit.
            if i > 0 && j > 0 && ca == b[j - 1] && a[i - 1] == cb {
                curr[j + 1] = curr[j + 1].min(prev2[j - 1] + 1);
            }
        }
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: &[&str] = &["builder", "critic", "REPO", "gate"];

    #[test]
    fn distance_counts_chars() {
        assert_eq!(osa_distance("", ""), 0);
        assert_eq!(osa_distance("buidler", "builder"), 1);
        assert_eq!(osa_distance("café", "cafe"), 1);
    }

    #[test]
    fn a_swap_of_two_adjacent_letters_is_one_edit() {
        assert_eq!(osa_distance("ko", "ok"), 1);
        assert_eq!(osa_distance("ture", "true"), 1);
        assert_eq!(osa_distance("éa", "aé"), 1);
        // No substring is edited twice, so this is not the unrestricted distance of two.
        assert_eq!(osa_distance("ca", "abc"), 3);
        assert_eq!(nearest("di", &["id"]), Some("id"));
        assert_eq!(nearest("ture", &["core", "true"]), Some("true"));
        assert_eq!(nearest("mgs", &["msg"]), Some("msg"));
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
    fn habit_words_get_their_afk_spelling() {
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
    fn a_name_extended_by_a_suffix_finds_its_stem() {
        const LIST: &[&str] = &["push", "map", "all", "concat", "map_all_of"];
        assert_eq!(nearest("map_all", LIST), None);
        assert_eq!(find_name("map_all", LIST), Some("map"));
        assert_eq!(find_name("pushh", LIST), Some("push"));
        // The longest stem followed by `_` wins, then the longest prefix.
        assert_eq!(find_name("map_all_of_x", LIST), Some("map_all_of"));
        assert_eq!(find_name("concatenate", LIST), Some("concat"));
    }

    #[test]
    fn find_name_falls_back_to_the_nearest_and_to_none() {
        const PACKAGES: &[&str] = &["afkd", "list", "fs", "manual"];
        assert_eq!(find_name("lsit", PACKAGES), Some("list"));
        assert_eq!(find_name("LIST", PACKAGES), Some("list"));
        assert_eq!(find_name("xyzzy", PACKAGES), None);
        assert_eq!(find_name("", PACKAGES), None);
        assert_eq!(find_name("list", &[""]), None);
    }

    #[test]
    fn ties_go_to_the_earliest_candidate() {
        assert_eq!(nearest("cat", &["bat", "hat"]), Some("bat"));
    }
}
