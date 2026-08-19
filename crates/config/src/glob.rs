//! A small, dependency-free glob matcher: the **one** pattern dialect the DSL has.
//!
//! Two callers share it, so a pattern means the same thing wherever it is written:
//! the `watch` trigger's `glob`/`ignore` path filter (ADR-0016 §3), which matches a
//! `/`-separated relative path, and `include` expansion ([`crate::resolve`]), which
//! matches a single directory entry name. The grammar is the familiar shell-glob
//! subset:
//!
//! - `?` — any single character except the path separator `/`.
//! - `*` — any run of characters except `/` (a single path segment).
//! - `**` — any run of characters *including* `/` (spans path segments); a `**/`
//!   prefix or `/**/` also matches **zero** segments, so `**/*.md` matches both
//!   `a.md` and `x/y/a.md`.
//!
//! Watch globs use that depth axis (`*.md` = top level, `**/*.md` = any depth), which
//! is the one reason `watch` has no `recursive` key (§3). An include pattern is
//! matched against an entry *name*, which never holds a `/`, so `**` there simply
//! degenerates to `*` — no special case, one matcher.
//!
//! It is pure and OS-free — it never touches the filesystem, only strings — so both
//! callers stay unit-testable with no real tree.

/// Whether `path` (a `/`-separated relative path) matches the shell-style `pattern`.
///
/// `*` and `?` stay within one path segment; `**` spans segments (and matches zero
/// segments across a `/`). Matching is over Unicode scalar values; the pattern and
/// path are compared as character slices.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = path.chars().collect();
    matches_from(&pat, &txt)
}

/// Recursive glob match of the whole pattern against the whole text. Walks both
/// slices left to right, branching on the wildcards; `**` is the only operator that
/// may consume a `/`.
fn matches_from(pat: &[char], txt: &[char]) -> bool {
    // Both exhausted ⇒ match. A trailing `**` (or `**/`) matches the empty tail.
    if pat.is_empty() {
        return txt.is_empty();
    }
    match pat[0] {
        '*' if pat.get(1) == Some(&'*') => {
            // `**`: optionally followed by a `/`. Try consuming zero or more chars
            // (including `/`) of the text, plus the "zero segments" case where a
            // `**/` prefix matches the start of `txt` directly.
            let after = if pat.get(2) == Some(&'/') {
                &pat[3..] // `**/` — the slash is part of the operator
            } else {
                &pat[2..]
            };
            // Zero-segment case: `**/` matches nothing, the rest matches txt as-is.
            if matches_from(after, txt) {
                return true;
            }
            // Otherwise consume one char of txt (any char, incl. `/`) and retry the
            // same `**` — this is the segment-spanning branch.
            for i in 0..txt.len() {
                if matches_from(after, &txt[i + 1..]) {
                    return true;
                }
            }
            false
        }
        '*' => {
            // Single `*`: match zero or more non-`/` chars in this segment.
            // Try the empty match first, then grow until a `/` is hit.
            if matches_from(&pat[1..], txt) {
                return true;
            }
            for i in 0..txt.len() {
                if txt[i] == '/' {
                    break; // `*` cannot cross a segment boundary.
                }
                if matches_from(&pat[1..], &txt[i + 1..]) {
                    return true;
                }
            }
            false
        }
        '?' => {
            // Any single non-`/` char.
            !txt.is_empty() && txt[0] != '/' && matches_from(&pat[1..], &txt[1..])
        }
        c => {
            // A literal char must match exactly.
            !txt.is_empty() && txt[0] == c && matches_from(&pat[1..], &txt[1..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_matches_exactly() {
        assert!(glob_matches("readme.md", "readme.md"));
        assert!(!glob_matches("readme.md", "README.md"));
        assert!(!glob_matches("readme.md", "readme.markdown"));
    }

    #[test]
    fn question_matches_one_non_separator_char() {
        assert!(glob_matches("a?c", "abc"));
        assert!(!glob_matches("a?c", "ac")); // must consume exactly one
        assert!(!glob_matches("a?c", "a/c")); // `?` does not cross `/`
    }

    #[test]
    fn star_stays_within_a_segment() {
        assert!(glob_matches("*.md", "readme.md"));
        assert!(glob_matches("*.md", ".md")); // `*` matches empty
        assert!(!glob_matches("*.md", "docs/readme.md")); // `*` does not cross `/`
        assert!(glob_matches("src/*.rs", "src/main.rs"));
        assert!(!glob_matches("src/*.rs", "src/bin/main.rs"));
    }

    #[test]
    fn double_star_spans_segments_and_matches_zero() {
        // `**/*.md` matches both top-level and nested (the zero-segment case).
        assert!(glob_matches("**/*.md", "readme.md"));
        assert!(glob_matches("**/*.md", "docs/readme.md"));
        assert!(glob_matches("**/*.md", "a/b/c/readme.md"));
        assert!(!glob_matches("**/*.md", "readme.rs"));
    }

    #[test]
    fn double_star_in_the_middle() {
        assert!(glob_matches("a/**/z", "a/z")); // zero segments between
        assert!(glob_matches("a/**/z", "a/b/z"));
        assert!(glob_matches("a/**/z", "a/b/c/z"));
        assert!(!glob_matches("a/**/z", "a/b/c")); // must end in z
    }

    #[test]
    fn double_star_suffix_matches_everything_under() {
        assert!(glob_matches(
            "**/node_modules/**",
            "x/node_modules/dep/index.js"
        ));
        assert!(glob_matches("node_modules/**", "node_modules/a"));
        // A trailing `**` matches the empty tail too.
        assert!(glob_matches("logs/**", "logs/"));
    }

    #[test]
    fn trailing_double_star_matches_empty_tail() {
        assert!(glob_matches("**", ""));
        assert!(glob_matches("**", "anything/at/all"));
    }

    #[test]
    fn star_empty_pattern_and_text_edge_cases() {
        assert!(glob_matches("", ""));
        assert!(!glob_matches("", "x"));
        assert!(!glob_matches("x", ""));
    }
}
