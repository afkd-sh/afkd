//! `std:str`'s text calls (reference §14.19) whose result is a choice beyond Rust's own
//! `str`: `split` by an empty separator, and `lines`. The other eight calls are Rust's `str`
//! methods as they stand, so a run and a call at load call those directly.

/// `s` cut at every `sep`, left to right and without overlap, so `n` separators give `n + 1`
/// items and `""` gives `[""]`; for an empty `sep`, the characters of `s` alone, with no
/// empty item at either end.
#[must_use]
pub fn split(s: &str, sep: &str) -> Vec<String> {
    if sep.is_empty() {
        s.chars().map(String::from).collect()
    } else {
        s.split(sep).map(str::to_owned).collect()
    }
}

/// The lines of `s`, each without the `\n` or `\r\n` that ends it: a lone `\r` stays in its
/// line, and a line end that ends `s` gives no empty last line.
#[must_use]
pub fn lines(s: &str) -> Vec<String> {
    s.lines().map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_gives_one_more_item_than_separators() {
        for (s, sep, want) in [
            ("a,b,,c", ",", &["a", "b", "", "c"][..]),
            ("", ",", &[""]),
            (",", ",", &["", ""]),
            ("a — b — c", " — ", &["a", "b", "c"]),
            ("aaa", "aa", &["", "a"]),
            ("日本ü", "", &["日", "本", "ü"]),
            ("", "", &[]),
        ] {
            assert_eq!(split(s, sep), want, "{s:?} by {sep:?}");
        }
    }

    #[test]
    fn split_and_join_round_trip() {
        for (s, sep) in [
            ("a,b,,c", ","),
            ("", ","),
            (",", ","),
            ("rapport — 日本", "—"),
        ] {
            assert_eq!(split(s, sep).join(sep), s, "{s:?} by {sep:?}");
        }
    }

    #[test]
    fn lines_drop_their_ends_and_no_final_empty_line() {
        for (s, want) in [
            ("a\r\nb\n\nc\n", &["a", "b", "", "c"][..]),
            ("", &[]),
            ("\n", &[""]),
            ("\n\n", &["", ""]),
            ("a\r", &["a\r"]),
            ("a\rb\n", &["a\rb"]),
            ("ünï — 日本\r\n  b ✓\t", &["ünï — 日本", "  b ✓\t"]),
        ] {
            assert_eq!(lines(s), want, "{s:?}");
        }
    }
}
