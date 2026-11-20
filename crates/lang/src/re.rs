//! `std:re`'s patterns (reference §14.14): the one place a pattern is judged and its error
//! worded, so a literal the checker refuses at load reads the same message a computed pattern
//! hands back as its `re.Error` when the call runs.
//!
//! A pattern is Rust's `regex` syntax, matched in time linear in the text: there are no
//! backreferences and no look-around. It is parsed, translated and compiled with the
//! defaults `regex::Regex::new` uses (Unicode on, a nest limit of 250), and compiled under
//! [`SIZE_LIMIT`]. The wasm build only parses a pattern at load ([`load_check`]): the Unicode
//! tables translation needs would outgrow the site's checker.
//!
//! The calls themselves, a match, every match and a replacement, are here too, shared by a run
//! and a call at load. Each compiles its pattern on every call, so a run reads the same message
//! for a bad pattern that the checker gives a literal one at load. Matching is linear in the
//! text whatever the pattern.

use regex::{Regex, RegexBuilder};
use regex_syntax::ast::parse::Parser;
use regex_syntax::ast::{self, Ast};
use regex_syntax::hir::translate::Translator;

/// The most a pattern may compile to, 10 MiB, past which it is refused.
pub const SIZE_LIMIT: usize = 10 << 20;

/// A pattern `std:re` refuses: its message, as the load error and the `re.Error` word it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct PatternError {
    /// `invalid pattern "<pattern>" at character <n>: <what>`, or the size limit's.
    pub message: String,
    /// What is wrong with the pattern.
    pub kind: PatternErrorKind,
}

/// What a refused pattern got wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternErrorKind {
    /// Its syntax does not parse; the fault names the mistake as far as its fix differs.
    Syntax(SyntaxFault),
    /// It asks for a backreference or look-around, which a linear-time engine cannot run.
    Unsupported,
    /// It parses, but names what does not exist, such as an unknown Unicode class.
    Meaning,
    /// It compiles past [`SIZE_LIMIT`].
    TooBig,
}

/// The mistake a pattern that does not parse made, as far as its fix differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyntaxFault {
    /// A character is read as syntax: an unclosed or unopened group or class, a `{` left open,
    /// or a repetition with nothing to repeat.
    Unescaped,
    /// A flag the syntax does not know, such as the `z` of `(?z)`.
    Flag,
    /// A group name that is empty or holds a character a name cannot.
    GroupName,
    /// A group name two groups share.
    GroupNameDuplicate,
    /// A counted repetition whose range runs high to low, such as `{2,1}`.
    CountRange,
    /// An escape the syntax does not know, such as `\q`.
    Escape,
    /// Any other mistake, whose message names it.
    Other,
}

impl PatternError {
    /// The error at byte `at` of `pattern`, counted in characters of the pattern as the message
    /// shows it, from 1.
    fn at(pattern: &str, at: usize, what: &dyn std::fmt::Display, kind: PatternErrorKind) -> Self {
        let (before, after) = (shown(&pattern[..at]), shown(&pattern[at..]));
        let n = before.chars().count() + 1;
        Self {
            message: format!("invalid pattern \"{before}{after}\" at character {n}: {what}"),
            kind,
        }
    }
}

/// `text` with its line breaks and tabs written as a `"…"` string escapes them, so the message
/// holding it stays on one line.
fn shown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

/// Compiles `pattern` as every `re` call matches with it.
///
/// # Errors
///
/// A [`PatternError`] naming the character a syntax or translation error starts at, or
/// saying the pattern compiles past [`SIZE_LIMIT`].
pub fn compile(pattern: &str) -> Result<Regex, PatternError> {
    let ast = parse(pattern)?;
    if let Err(err) = Translator::new().translate(pattern, &ast) {
        return Err(PatternError::at(
            pattern,
            err.span().start.offset,
            err.kind(),
            PatternErrorKind::Meaning,
        ));
    }
    RegexBuilder::new(pattern)
        .size_limit(SIZE_LIMIT)
        .build()
        .map_err(|err| match err {
            regex::Error::CompiledTooBig(_) => PatternError {
                message: format!(
                    "the pattern compiles past the {} MiB size limit",
                    SIZE_LIMIT >> 20
                ),
                kind: PatternErrorKind::TooBig,
            },
            // The parse and the translation above have passed, so this is not reached.
            other => PatternError {
                message: other.to_string(),
                kind: PatternErrorKind::Syntax(SyntaxFault::Other),
            },
        })
}

/// Whether `pattern` matches anywhere in `s`.
///
/// # Errors
///
/// The message of why `pattern` is invalid.
pub fn is_match(pattern: &str, s: &str) -> Result<bool, String> {
    Ok(compile(pattern).map_err(|err| err.message)?.is_match(s))
}

/// The non-overlapping matches of `pattern` in `s`, left to right: each whole match, or its
/// first group's text when the pattern has a group, `""` where that group took no part.
///
/// # Errors
///
/// The message of why `pattern` is invalid.
pub fn find_all(pattern: &str, s: &str) -> Result<Vec<String>, String> {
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
pub fn replace(pattern: &str, s: &str, replacement: &str) -> Result<String, String> {
    let re = compile(pattern).map_err(|err| err.message)?;
    Ok(re.replace_all(s, replacement).into_owned())
}

/// The check a pattern written as a literal gets at load: the whole compile.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn load_check(pattern: &str) -> Result<(), PatternError> {
    compile(pattern).map(drop)
}

/// The check a pattern written as a literal gets at load in the wasm build: the parse alone.
#[cfg(target_family = "wasm")]
pub(crate) fn load_check(pattern: &str) -> Result<(), PatternError> {
    parse(pattern).map(drop)
}

/// Parses `pattern` into its syntax tree.
fn parse(pattern: &str) -> Result<Ast, PatternError> {
    Parser::new().parse(pattern).map_err(|err| {
        let kind = match err.kind() {
            ast::ErrorKind::UnsupportedBackreference | ast::ErrorKind::UnsupportedLookAround => {
                PatternErrorKind::Unsupported
            }
            other => PatternErrorKind::Syntax(syntax_fault(other)),
        };
        PatternError::at(pattern, err.span().start.offset, err.kind(), kind)
    })
}

/// The mistake a syntax error of `kind` is, as far as its fix differs.
fn syntax_fault(kind: &ast::ErrorKind) -> SyntaxFault {
    match kind {
        ast::ErrorKind::GroupUnclosed
        | ast::ErrorKind::GroupUnopened
        | ast::ErrorKind::ClassUnclosed
        | ast::ErrorKind::RepetitionMissing
        | ast::ErrorKind::RepetitionCountUnclosed => SyntaxFault::Unescaped,
        ast::ErrorKind::FlagUnrecognized => SyntaxFault::Flag,
        ast::ErrorKind::GroupNameInvalid | ast::ErrorKind::GroupNameEmpty => SyntaxFault::GroupName,
        ast::ErrorKind::GroupNameDuplicate { .. } => SyntaxFault::GroupNameDuplicate,
        ast::ErrorKind::RepetitionCountInvalid => SyntaxFault::CountRange,
        ast::ErrorKind::EscapeUnrecognized => SyntaxFault::Escape,
        _ => SyntaxFault::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_syntax_error_names_its_character_not_its_byte() {
        // `日本` is six bytes and two characters, so the `(` that never closes after it is the
        // third character.
        let err = compile("日本(語").unwrap_err();
        assert_eq!(
            err.message,
            "invalid pattern \"日本(語\" at character 3: unclosed group"
        );
        assert_eq!(err.kind, PatternErrorKind::Syntax(SyntaxFault::Unescaped));
        assert_eq!(err.to_string(), err.message);
    }

    #[test]
    fn a_syntax_error_names_the_fault_its_fix_depends_on() {
        let cases = [
            ("(ab", SyntaxFault::Unescaped),
            ("a)", SyntaxFault::Unescaped),
            ("[a", SyntaxFault::Unescaped),
            ("*a", SyntaxFault::Unescaped),
            ("x{2", SyntaxFault::Unescaped),
            ("(?z)x", SyntaxFault::Flag),
            ("(?P<1x>a)", SyntaxFault::GroupName),
            ("(?P<>a)", SyntaxFault::GroupName),
            ("(?P<n>a)(?P<n>b)", SyntaxFault::GroupNameDuplicate),
            ("x{2,1}", SyntaxFault::CountRange),
            (r"\q", SyntaxFault::Escape),
            ("(?ii)x", SyntaxFault::Other),
            ("x{,3}", SyntaxFault::Other),
            (r"\p{", SyntaxFault::Other),
            ("[z-a]", SyntaxFault::Other),
        ];
        for (pattern, fault) in cases {
            assert_eq!(
                compile(pattern).unwrap_err().kind,
                PatternErrorKind::Syntax(fault),
                "{pattern}"
            );
        }
    }

    #[test]
    fn a_multi_line_pattern_is_shown_on_one_line() {
        // `(?x)` lets a pattern span lines; the message writes the break as `\n` and counts it
        // as the two characters it shows.
        let err = compile("(?x) a  # one\n\t(b").unwrap_err();
        assert_eq!(
            err.message,
            "invalid pattern \"(?x) a  # one\\n\\t(b\" at character 18: unclosed group"
        );
    }

    #[test]
    fn backreferences_and_look_around_are_unsupported() {
        let back = compile(r"(\w+) \1").unwrap_err();
        assert_eq!(
            back.message,
            "invalid pattern \"(\\w+) \\1\" at character 7: backreferences are not supported"
        );
        assert_eq!(back.kind, PatternErrorKind::Unsupported);
        let ahead = compile("foo(?=bar)").unwrap_err();
        assert_eq!(
            ahead.message,
            "invalid pattern \"foo(?=bar)\" at character 4: look-around, including look-ahead \
             and look-behind, is not supported"
        );
        assert_eq!(ahead.kind, PatternErrorKind::Unsupported);
    }

    #[test]
    fn an_unknown_unicode_class_fails_translation() {
        // It parses, so only the translation the wasm build skips refuses it.
        assert!(parse(r"\p{Klingon}+").is_ok(), "the class parses");
        let err = compile(r"x\p{Klingon}+").unwrap_err();
        assert_eq!(
            err.message,
            "invalid pattern \"x\\p{Klingon}+\" at character 2: Unicode property not found"
        );
        assert_eq!(err.kind, PatternErrorKind::Meaning);
    }

    #[test]
    fn a_pattern_past_the_size_limit_is_refused() {
        let err = compile(r"\w{1000}{1000}").unwrap_err();
        assert_eq!(
            err.message,
            "the pattern compiles past the 10 MiB size limit"
        );
        assert_eq!(err.kind, PatternErrorKind::TooBig);
    }

    #[test]
    fn a_valid_pattern_compiles_and_matches() {
        let re = compile(r"(?i)^café — (\d+)$").unwrap();
        assert!(
            re.is_match("CAFÉ — 42"),
            "case-insensitive and Unicode-aware"
        );
        assert!(
            load_check(r"[a-z]+").is_ok(),
            "a valid pattern passes the load check"
        );
        assert_eq!(
            load_check("(").unwrap_err().message,
            compile("(").unwrap_err().message
        );
    }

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
