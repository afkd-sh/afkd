//! `core:re`'s calls (lang-v2 §14.14): a match, every match, and a replacement, each over a
//! pattern [`afkd_lang::re::compile`] compiles on every call, so a run reads the same message
//! for a bad pattern that the checker gives a literal one at load. Matching is linear in the
//! text whatever the pattern.

use afkd_lang::re::compile;

/// Whether `pattern` matches anywhere in `s`.
///
/// # Errors
///
/// The message of why `pattern` is invalid.
pub(super) fn is_match(pattern: &str, s: &str) -> Result<bool, String> {
    Ok(compile(pattern).map_err(|err| err.message)?.is_match(s))
}

/// The non-overlapping matches of `pattern` in `s`, left to right: each whole match, or its
/// first group's text when the pattern has a group, `""` where that group took no part.
///
/// # Errors
///
/// The message of why `pattern` is invalid.
pub(super) fn find_all(pattern: &str, s: &str) -> Result<Vec<String>, String> {
    let re = compile(pattern).map_err(|err| err.message)?;
    let group = usize::from(re.captures_len() > 1);
    Ok(re
        .captures_iter(s)
        .map(|caps| caps.get(group).map_or("", |m| m.as_str()).to_owned())
        .collect())
}

/// `s` with every non-overlapping match of `pattern` replaced by `replacement`, in which
/// `$1`, `${1}`, `$name` and `${name}` write a group's text, `""` for a group that does not
/// exist or took no part, and `$$` writes a `$`.
///
/// # Errors
///
/// The message of why `pattern` is invalid.
pub(super) fn replace(pattern: &str, s: &str, replacement: &str) -> Result<String, String> {
    let re = compile(pattern).map_err(|err| err.message)?;
    Ok(re.replace_all(s, replacement).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_is_a_search_anchored_only_by_its_pattern() {
        let text = "deploy: café — メニュー ✓\nstatus: ok";
        assert_eq!(is_match("メニュー", text), Ok(true));
        assert_eq!(is_match(r"^status: \w+$", text), Ok(false));
        assert_eq!(is_match(r"(?m)^status: \w+$", text), Ok(true));
        assert_eq!(
            is_match(r"^\d+$", "٤٢"),
            Ok(true),
            "\\d is any Unicode digit"
        );
        assert_eq!(
            is_match(r"^[0-9]+$", "٤٢"),
            Ok(false),
            "[0-9] is ASCII only"
        );
        assert_eq!(is_match("", ""), Ok(true));
    }

    #[test]
    fn find_all_gives_whole_matches_or_the_first_group() {
        let log = "PROJ-12 fixed\nsee PROJ-7 and proj-9, then PROJ-90 — 日本";
        assert_eq!(
            find_all(r"PROJ-\d+", log),
            Ok(vec!["PROJ-12".into(), "PROJ-7".into(), "PROJ-90".into()])
        );
        assert_eq!(
            find_all(r"(?i)proj-(\d+)", log),
            Ok(vec!["12".into(), "7".into(), "9".into(), "90".into()])
        );
        assert_eq!(
            find_all(r"(?:PROJ)-(\d+)", log),
            Ok(vec!["12".into(), "7".into(), "90".into()]),
            "a non-capturing group is not the first group"
        );
        assert_eq!(
            find_all(r"(x)?(\d)", "x1 2"),
            Ok(vec!["x".into(), String::new()]),
            "a group that took no part is empty"
        );
        assert_eq!(find_all(r"\d+", "none here"), Ok(Vec::new()));
    }

    #[test]
    fn empty_matches_land_between_the_others() {
        // An empty match is reported where no other match covers it, as `regex` reports it.
        assert_eq!(
            find_all("a*", "baaac"),
            Ok(vec![String::new(), "aaa".into(), String::new()])
        );
        assert_eq!(replace("a*", "baaac", "-"), Ok("-b-c-".into()));
    }

    #[test]
    fn replace_expands_groups_by_number_and_name() {
        let text = "café 1.2.3, メニュー 10.0.1";
        assert_eq!(
            replace(r"(\d+)\.(\d+)\.(\d+)", text, "v$1.${2}x"),
            Ok("café v1.2x, メニュー v10.0x".into())
        );
        assert_eq!(
            replace(r"(?P<major>\d+)\.\d+\.\d+", text, "${major}"),
            Ok("café 1, メニュー 10".into())
        );
        assert_eq!(replace(r"\d+", "3 of 4", "$$"), Ok("$ of $".into()));
        assert_eq!(
            replace(r"(\d)", "a1b2", "<$7>"),
            Ok("a<>b<>".into()),
            "a group that does not exist expands to nothing"
        );
        assert_eq!(
            replace(r"(\d)", "a1", "$1a|${1}a"),
            Ok("a|1a".into()),
            "$1a names a group called 1a"
        );
        assert_eq!(replace(r"\s+", "a \n\t b", " "), Ok("a b".into()));
    }

    #[test]
    fn a_bad_pattern_is_its_message() {
        let unclosed = "invalid pattern \"(日本\" at character 1: unclosed group".to_owned();
        assert_eq!(is_match("(日本", "x"), Err(unclosed.clone()));
        assert_eq!(find_all("(日本", "x"), Err(unclosed.clone()));
        assert_eq!(replace("(日本", "x", "y"), Err(unclosed));
    }

    #[test]
    fn matching_is_linear_in_the_text() {
        // A backtracking engine takes exponential time on these and never finishes.
        let a = "a".repeat(100_000) + "!";
        assert_eq!(is_match("(a+)+$", &a), Ok(false));
        let x = "x".repeat(100_000);
        assert_eq!(is_match("(x+x+)+y", &x), Ok(false));
        assert_eq!(find_all("(x+x+)+y", &x), Ok(Vec::new()));
    }
}
