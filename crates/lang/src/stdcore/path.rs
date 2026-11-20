//! `std:path`'s text calls (reference §14.18): paths joined and taken apart as text alone, so
//! no file is read and no `.` or `..` is resolved. A separator is what
//! [`std::path::is_separator`] takes, `/`, and `\` too on Windows, and `join` writes
//! [`MAIN_SEPARATOR`]. Every cut falls beside a separator or a `.`, each one byte, so a name
//! keeps every character.

use std::path::{is_separator, Path, MAIN_SEPARATOR};

/// `parts` without the empty ones, joined so that where two meet, the separators that end
/// the first and start the second become one; the first part's leading separators, the last
/// part's trailing ones and those inside a part stay as written. `""` for no parts.
#[must_use]
pub fn join(parts: &[String]) -> String {
    let mut joined = String::new();
    for part in parts.iter().filter(|part| !part.is_empty()) {
        if joined.is_empty() {
            joined.push_str(part);
            continue;
        }
        joined.truncate(joined.trim_end_matches(is_separator).len());
        joined.push(MAIN_SEPARATOR);
        joined.push_str(part.trim_start_matches(is_separator));
    }
    joined
}

/// The last name in `p`, trailing separators ignored: a root's is its first separator, and
/// `""`'s is `""`.
#[must_use]
pub fn base(p: &str) -> String {
    let trimmed = p.trim_end_matches(is_separator);
    if trimmed.is_empty() {
        return p.get(..1).unwrap_or_default().to_owned();
    }
    match trimmed.rfind(is_separator) {
        Some(at) => trimmed[at + 1..].to_owned(),
        None => trimmed.to_owned(),
    }
}

/// `p` without its last name and the separators before it, trailing separators ignored: `"."`
/// when it has no separator, and a root's is its first separator.
#[must_use]
pub fn dir(p: &str) -> String {
    let trimmed = p.trim_end_matches(is_separator);
    if trimmed.is_empty() {
        return p.get(..1).unwrap_or(".").to_owned();
    }
    let Some(at) = trimmed.rfind(is_separator) else {
        return ".".to_owned();
    };
    match trimmed[..at].trim_end_matches(is_separator) {
        "" => trimmed[..1].to_owned(),
        parent => parent.to_owned(),
    }
}

/// The last name's text from its last `.`, or `""` when it has none, when the name starts
/// with its only `.`, and for `.` and `..`.
#[must_use]
pub fn ext(p: &str) -> String {
    let name = base(p);
    if name == ".." {
        return String::new();
    }
    match name.rfind('.') {
        Some(at) if at > 0 => name[at..].to_owned(),
        _ => String::new(),
    }
}

/// `p` joined onto `current_dir` as [`join`] joins two parts, or `p` as written when it is
/// absolute. A `current_dir` that is not UTF-8 reads its odd bytes as U+FFFD.
#[must_use]
pub fn abs(p: &str, current_dir: &Path) -> String {
    if Path::new(p).is_absolute() {
        return p.to_owned();
    }
    join(&[current_dir.to_string_lossy().into_owned(), p.to_owned()])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(parts: &[&str]) -> String {
        join(
            &parts
                .iter()
                .map(|&part| part.to_owned())
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn join_puts_one_separator_where_parts_meet() {
        for (parts, want) in [
            (&["/srv/", "/site"][..], "/srv/site"),
            (&["/srv", "site"], "/srv/site"),
            (&["/srv//", "//site"], "/srv/site"),
            (&["/", "srv"], "/srv"),
            (&["a", "/", "b"], "a/b"),
            (&["/", "/"], "/"),
            (&["a", "b/"], "a/b/"),
            (&["//a", "b"], "//a/b"),
            (&["a//b", "c"], "a//b/c"),
            (&["", "x", ""], "x"),
            (&["", ""], ""),
            (&[], ""),
            (&["a", "..", "./b"], "a/.././b"),
            (
                &["/srv/logs — 日本", "rapport — ü.md"],
                "/srv/logs — 日本/rapport — ü.md",
            ),
        ] {
            assert_eq!(joined(parts), want, "{parts:?}");
        }
    }

    #[test]
    fn base_dir_and_ext_read_the_text() {
        // (path, base, dir, ext)
        for (p, b, d, e) in [
            ("/a/b/", "b", "/a", ""),
            ("/a/b", "b", "/a", ""),
            ("b", "b", ".", ""),
            ("/", "/", "/", ""),
            ("//", "/", "/", ""),
            ("", "", ".", ""),
            ("/a", "a", "/", ""),
            ("a//b", "b", "a", ""),
            ("a/b//", "b", "a", ""),
            ("a.tar.gz", "a.tar.gz", ".", ".gz"),
            ("a", "a", ".", ""),
            (".bashrc", ".bashrc", ".", ""),
            ("..", "..", ".", ""),
            (".", ".", ".", ""),
            ("a.", "a.", ".", "."),
            ("x.d/file", "file", "x.d", ""),
            ("../up.txt", "up.txt", "..", ".txt"),
            (
                "/srv/logs — 日本/rapport — ü.md",
                "rapport — ü.md",
                "/srv/logs — 日本",
                ".md",
            ),
            (
                "日本/ノート.テキスト",
                "ノート.テキスト",
                "日本",
                ".テキスト",
            ),
        ] {
            assert_eq!(base(p), b, "base {p:?}");
            assert_eq!(dir(p), d, "dir {p:?}");
            assert_eq!(ext(p), e, "ext {p:?}");
        }
    }

    #[test]
    fn abs_joins_a_relative_path_onto_the_directory() {
        let work = Path::new("/srv/work — 日本");
        for (p, want) in [
            ("notes/今日.md", "/srv/work — 日本/notes/今日.md"),
            ("./x", "/srv/work — 日本/./x"),
            ("../x", "/srv/work — 日本/../x"),
            ("", "/srv/work — 日本"),
            ("/etc/hosts", "/etc/hosts"),
            ("/etc//hosts/", "/etc//hosts/"),
        ] {
            assert_eq!(abs(p, work), want, "{p:?}");
        }
        assert_eq!(abs("x", Path::new("/")), "/x");
        assert_eq!(abs("x", Path::new("/work/")), "/work/x");
    }
}
