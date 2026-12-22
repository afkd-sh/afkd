//! The comment contract: **no comment in `crates/` or `tools/` names a tracker card or issue.**
//!
//! A comment says what the code does and why, as it stands. A card or issue id, or a pointer
//! to the card or issue a change came from, explains the code by its history in a tracker the
//! reader may never see, so the comment names the behaviour instead. The rest of that rule (no
//! "used to", no acceptance-criterion tags, no "before this change") needs a reader's
//! judgement and lives in `docs/agents/10-code.md` § *Comments*; only the three card shapes
//! and the three issue shapes are mechanical enough for a gate:
//!
//! - the words `this` and `card` side by side, as whole words, in any case;
//! - the word `card` followed by an 8-character short link ([`is_short_link`]);
//! - a tracker's card URL, `<tracker>.com/c/` ([`tracker_url`]);
//! - an issue id, a key from [`TEAM_KEYS`], `-` and a number, as whole words and in capitals
//!   ([`is_issue_id_at`]);
//! - the words `this` and `issue` side by side, as whole words, in any case;
//! - an issue URL, the Linear host's `/<workspace>/issue/` path ([`linear_host`]).
//!
//! The walk covers every file `git ls-files` lists under `crates/` and `tools/`, this one
//! included. The comment part of a line is everything from its first `//` that does not
//! follow a `:`, which covers `//`, `///` and `//!` alike while a URL in a string literal
//! (`"https://…"`) opens no comment. It is a line-level reading, not a lexer: a `//` inside
//! some other string (an afkd fixture embedded in a test) is read as a comment, which is what
//! it is in the afk source it holds. So every input below that must be a hit is built at
//! runtime, and no line of this file spells one whole.
//!
//! One id is read past: a conformance case's skip header, `// skip: <issue id>: <reason>`
//! ([`skip_reason`]). The conformance suite requires that id and drops the skip line when the
//! issue closes, so the id points at open work, not at history; the reason after it is read.
//!
//! A short link mixes case or carries a digit (`MuLCI5WK`), while the domain word reads as
//! prose (`card metadata`). An all-lowercase token is therefore taken for prose, and an
//! all-lowercase short link is missed, about one in a thousand
//! ([`prose_strings_and_near_misses_are_not_hits`] pins that limit).

use std::path::Path;
use std::process::Command;

/// The repository root, reached from this crate the way the `llms.txt` contract
/// reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Path prefixes the walk covers.
const SCOPE_PREFIXES: &[&str] = &["crates/", "tools/"];

/// The keys an issue id starts with, each followed by `-` and a number. It is a list rather
/// than any run of capitals, since `ADR-0069`, `UTF-8` and `SHA-256` have the same shape and
/// name no issue.
const TEAM_KEYS: &[&str] = &["AFK"];

/// The domain word, joined from two halves so this file never spells a shape it forbids.
fn card() -> String {
    ["ca", "rd"].concat()
}

/// The tracker's card URL stem, joined the same way; its name is also one
/// `no_moved_plugin_names` refuses outside the docs.
fn tracker_url() -> String {
    format!("{}.com/c/", ["tre", "llo"].concat())
}

/// The issue word, joined the same way.
fn issue() -> String {
    ["iss", "ue"].concat()
}

/// The Linear host and the `/` after it, joined the same way.
fn linear_host() -> String {
    ["line", "ar.app/"].concat()
}

/// Whether `path` (repo-relative, `/`-separated) is under the contract.
fn in_scope(path: &str) -> bool {
    SCOPE_PREFIXES.iter().any(|prefix| path.starts_with(prefix))
}

/// Whether `path` is a conformance case file, whose skip header [`skip_reason`] reads.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a case file ends in `.afk` exactly; `.AFK` is not one"
)]
fn is_case_file(path: &str) -> bool {
    path.starts_with("crates/lang/tests/conformance/") && path.ends_with(".afk")
}

/// Whether `byte` would continue a word as `\b` reads one.
fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether the `len` bytes at `at` in `bytes` are a whole word: no word byte touches them on
/// either side.
fn whole_word_at(bytes: &[u8], at: usize, len: usize) -> bool {
    let before = at.checked_sub(1).map(|i| bytes[i]);
    let after = bytes.get(at + len).copied();
    !before.is_some_and(is_word_byte) && !after.is_some_and(is_word_byte)
}

/// Whether the word at `at` in the lowered text `lowered` follows a whole-word `this` across
/// whitespace.
fn after_this(lowered: &str, at: usize) -> bool {
    let head = lowered[..at].trim_end_matches(|c: char| c.is_ascii_whitespace());
    head.len() < at
        && head.ends_with("this")
        && whole_word_at(lowered.as_bytes(), head.len() - 4, 4)
}

/// Whether `token` has a tracker short link's shape: 8 ASCII letters or digits, not all
/// of them lowercase letters.
fn is_short_link(token: &[u8]) -> bool {
    token.len() == 8
        && token.iter().all(u8::is_ascii_alphanumeric)
        && !token.iter().all(u8::is_ascii_lowercase)
}

/// Whether the team key `key`, found at `at` in `bytes`, opens an issue id: no word byte
/// before it, then `-` and a run of ASCII digits that ends the word.
fn is_issue_id_at(bytes: &[u8], at: usize, key: &str) -> bool {
    let rest = &bytes[at + key.len()..];
    let digits = rest
        .iter()
        .skip(1)
        .take_while(|b| b.is_ascii_digit())
        .count();
    !at.checked_sub(1).is_some_and(|i| is_word_byte(bytes[i]))
        && rest.first() == Some(&b'-')
        && digits > 0
        && !rest.get(1 + digits).copied().is_some_and(is_word_byte)
}

/// The comment part of `line`: everything from its first `//` that does not follow a `:`,
/// or `None` when it has none.
pub(crate) fn comment_part(line: &str) -> Option<&str> {
    line.match_indices("//")
        .find(|&(at, _)| !line[..at].ends_with(':'))
        .map(|(at, _)| &line[at..])
}

/// The reason of a conformance case's skip header, `// skip: <issue id>: <reason>` at the
/// line's start with an id in the shape the suite reads, or `None` when `line` is no such
/// header.
fn skip_reason(line: &str) -> Option<&str> {
    let (id, reason) = line.strip_prefix("// skip: ")?.split_once(": ")?;
    let (team, number) = id.split_once('-')?;
    let is_id = !team.is_empty()
        && team.bytes().all(|b| b.is_ascii_uppercase())
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit());
    is_id.then_some(reason)
}

/// Whether `comment` names a card in one of the three card shapes. ASCII lower-casing keeps
/// every byte offset, so a match found in the lowered text reads its token's case, and its
/// word boundaries, off the original bytes.
fn names_a_card(comment: &str) -> bool {
    let lowered = comment.to_ascii_lowercase();
    let bytes = comment.as_bytes();
    let card = card();
    let short_link_after = |at: usize| {
        let rest = &bytes[at + card.len()..];
        let gap = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let token = &rest[gap..];
        let len = token.iter().take_while(|&&b| is_word_byte(b)).count();
        gap > 0 && is_short_link(&token[..len])
    };
    lowered.contains(&tracker_url())
        || lowered
            .match_indices(card.as_str())
            .filter(|&(at, _)| whole_word_at(bytes, at, card.len()))
            .any(|(at, _)| after_this(&lowered, at) || short_link_after(at))
}

/// Whether `comment` names an issue in one of the three issue shapes. An id is matched in
/// the original text, since a team key is in capitals; the words and the URL in the lowered.
fn names_an_issue(comment: &str) -> bool {
    let lowered = comment.to_ascii_lowercase();
    let bytes = comment.as_bytes();
    let issue = issue();
    let host = linear_host();
    let issue_url_at = |at: usize| {
        lowered[at + host.len()..]
            .split_once('/')
            .is_some_and(|(workspace, path)| {
                !workspace.is_empty()
                    && !workspace.contains(|c: char| c.is_ascii_whitespace())
                    && path.starts_with("issue/")
            })
    };
    TEAM_KEYS.iter().any(|key| {
        comment
            .match_indices(key)
            .any(|(at, _)| is_issue_id_at(bytes, at, key))
    }) || lowered
        .match_indices(issue.as_str())
        .any(|(at, _)| whole_word_at(bytes, at, issue.len()) && after_this(&lowered, at))
        || lowered
            .match_indices(host.as_str())
            .any(|(at, _)| issue_url_at(at))
}

/// Every line of `text`, the file at `path`, whose comment part names a card or an issue,
/// with its 1-based number and its trimmed text. In a conformance case file a skip header is
/// read from its reason.
fn tracker_names(path: &str, text: &str) -> Vec<(usize, String)> {
    let case_file = is_case_file(path);
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            case_file
                .then(|| skip_reason(line))
                .flatten()
                .or_else(|| comment_part(line))
                .is_some_and(|comment| names_a_card(comment) || names_an_issue(comment))
        })
        .map(|(i, line)| (i + 1, line.trim().to_owned()))
        .collect()
}

#[test]
fn no_comment_in_crates_or_tools_names_a_card_or_an_issue() {
    let root = Path::new(REPO_ROOT);
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {} — the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let files: Vec<&str> = listing.split('\0').filter(|p| !p.is_empty()).collect();
    assert!(
        files.contains(&"crates/engine/src/lib.rs"),
        "`git ls-files` listed {} paths but not crates/engine/src/lib.rs — the walk is not \
         reaching the tree",
        files.len()
    );

    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for path in files.iter().filter(|path| in_scope(path)) {
        let text = match std::fs::read_to_string(root.join(path)) {
            Ok(text) => text,
            // Deleted in the working tree but not yet from the index: not in the tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // A binary (an image, a font): no comment to name anything in.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
            Err(e) => panic!("cannot read {path}: {e}"),
        };
        scanned += 1;
        for (line, found) in tracker_names(path, &text) {
            hits.push(format!("{path}:{line}: {found}"));
        }
    }
    assert!(
        scanned > 100,
        "only {scanned} files scanned — the gate is not reaching the tree"
    );
    assert!(
        hits.is_empty(),
        "comments that name a tracker card or issue, in crates/ or tools/:\n{}\n\nName the \
         behaviour the code has, not the card or issue it came from: a reader may never see \
         the tracker (docs/agents/10-code.md § Comments).",
        hits.join("\n")
    );
}

#[test]
fn every_shape_of_a_card_or_issue_name_is_found_at_its_line() {
    let card = card();
    let card_title = card[..1].to_ascii_uppercase() + &card[1..];
    let card_upper = card.to_ascii_uppercase();
    let url = format!("https://{}AbCd1234/some-title", tracker_url());
    let key = TEAM_KEYS[0];
    let issue = issue();
    let issue_title = issue[..1].to_ascii_uppercase() + &issue[1..];
    let issue_upper = issue.to_ascii_uppercase();
    let host = linear_host().to_ascii_uppercase().replace("AR.", "ar.");
    for (text, wanted) in [
        // The card shapes, in any case.
        (
            format!(
                "fn clean() {{}}\n/// This {card_title} keeps the lane\n\n//! the {card_upper} \
                 MuLCI5WK rule\n    // a reset ({card} yZlEvcym).\nlet n = 1; // {card} \
                 6M9aGUpK's total\n\n// 日本語 — this\t{card}\n/// see {url}\n"
            ),
            vec![
                (2, format!("/// This {card_title} keeps the lane")),
                (4, format!("//! the {card_upper} MuLCI5WK rule")),
                (5, format!("// a reset ({card} yZlEvcym).")),
                (6, format!("let n = 1; // {card} 6M9aGUpK's total")),
                (8, format!("// 日本語 — this\t{card}")),
                (9, format!("/// see {url}")),
            ],
        ),
        // An issue id of an afkd team.
        (
            format!(
                "fn total() {{}}\n// {key}-412: the total resets on reconnect\n    /// see \
                 ({key}-7).\nlet id = \"{key}-9\";\nlet n = 1; // {key}-1500's total\n\n//! \
                 日本語 — {key}-3\n"
            ),
            vec![
                (2, format!("// {key}-412: the total resets on reconnect")),
                (3, format!("/// see ({key}-7).")),
                (5, format!("let n = 1; // {key}-1500's total")),
                (7, format!("//! 日本語 — {key}-3")),
            ],
        ),
        // The issue words side by side, in any case.
        (
            format!(
                "/// This {issue_title} keeps the lane\nlet this = 1;\n// \
                 this\t{issue_upper}\n\n    // across this  {issue}.\n"
            ),
            vec![
                (1, format!("/// This {issue_title} keeps the lane")),
                (3, format!("// this\t{issue_upper}")),
                (5, format!("// across this  {issue}.")),
            ],
        ),
        // A Linear issue URL.
        (
            format!("fn f() {{}}\n/// see https://{host}acme/issue/ENG-7/the-title\n"),
            vec![(
                2,
                format!("/// see https://{host}acme/issue/ENG-7/the-title"),
            )],
        ),
    ] {
        assert_eq!(tracker_names("crates/x.rs", &text), wanted, "{text:?}");
    }
}

#[test]
fn prose_strings_and_near_misses_are_not_hits() {
    let key = TEAM_KEYS[0];
    let lower = key.to_ascii_lowercase();
    let issue = issue();
    let host = linear_host();
    for miss in [
        // The domain word, a URL in a string and an all-lowercase token.
        "// the config-derived card metadata".to_owned(),
        "// a card carries its lane".to_owned(),
        format!("let u = \"https://{}AbCd1234\";", tracker_url()),
        "// this cards table".to_owned(),
        "// card abcdefgh".to_owned(),
        "// scorecard AbCd1234".to_owned(),
        "// card AbCd12345".to_owned(),
        "let card = this; card AbCd1234".to_owned(),
        String::new(),
        // Numbers that name no issue, and near misses of the issue shapes.
        "// ADR-0069 says so".to_owned(),
        "// UTF-8 text".to_owned(),
        "// a SHA-256 digest".to_owned(),
        format!("// the {key}- prefix"),
        format!("// {key}-12a"),
        format!("// X{key}-1"),
        format!("// {key}-1_000"),
        format!("// the {lower}-412 branch"),
        format!("// this {issue}s table"),
        format!("// the {issue} is open"),
        format!("// see {host}docs"),
        format!("// {host}acme/projects/x"),
        format!("// {host} and /{issue}/"),
        format!("let u = \"https://{host}acme/{issue}/{key}-7\";"),
        format!("let id = \"{key}-412\";"),
    ] {
        assert!(tracker_names("crates/x.rs", &miss).is_empty(), "{miss}");
    }
}

#[test]
fn a_case_files_skip_header_is_read_from_its_reason() {
    let key = TEAM_KEYS[0];
    let issue = issue();
    let case = "crates/lang/tests/conformance/t/x.afk";
    let header = format!("// skip: {key}-1600: the shell's line is the spec's");
    assert_eq!(tracker_names(case, &header), vec![]);
    for path in ["crates/x.rs", "crates/lang/tests/conformance_cases.rs"] {
        assert_eq!(
            tracker_names(path, &header),
            vec![(1, header.clone())],
            "{path}"
        );
    }
    for hit in [
        format!("// skip: {key}-1600: this {issue} is the spec's"),
        format!(" // skip: {key}-1: x"),
        format!("// skip: the {key}-1 shape: x"),
    ] {
        assert_eq!(
            tracker_names(case, &hit),
            vec![(1, hit.trim().to_owned())],
            "{hit}"
        );
    }
}
