//! The rules contract: **a page that sends a reader to the language's rules sends them to the
//! reference, and only history names the design record.**
//!
//! The language reference, [`REFERENCE`], states each rule of the afk language once. The design
//! record, [`RECORD`], is the design the language was built from and each decision as it was
//! made: history, so a rule it states may not hold, and it opens on a banner that says so
//! ([`RECORD_TITLE`], [`BANNER`]). A page that names the record for a rule teaches what may not
//! be true, and a link into the reference whose anchor names no heading lands the reader on the
//! page's top, so this gate reads every tracked Markdown page and `llms.txt`:
//!
//! - each `Full rules:` line of the overview links a section of the reference;
//! - each link into the reference, from any page that is not history, names one of its
//!   headings, by the id the site gives it ([`heading_id`]);
//! - no line of a page that is not history names the record ([`names_record`]): by a link, a
//!   code-span path, its published address or a citation of its sections.
//!
//! History may name the record ([`is_history`]): the record itself, the ADRs, the
//! dated reviews and a changelog. So may two lines that name it as history, not for a rule
//! ([`RECORD_LINES`]).
//!
//! The front door is read as well ([`FRONT_DOOR`]): every link of `README.md` and
//! `CONTRIBUTING.md` that is not a URL names a file of the checkout, and one into a `.md` page
//! at a `#fragment` names one of that page's headings; neither file carries a `#L<digit>` link
//! or a `.rs:`/`.toml:` line citation into the source.
//!
//! The same holds of the messages afkd prints: a diagnostic or a fault that cites a rule cites
//! the reference, as `reference §N.M`, and no string literal under `crates/*/src` outside test
//! code names the record ([`RECORD_CITATION`]).
//!
//! Out of scope: a bare `§N` that means a section of the record. Once its page links the
//! reference it reads as the reference's section, and only a reader can tell which is meant.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

/// The repository root.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The root files a stranger lands on, whose links are read as a whole.
const FRONT_DOOR: [&str; 2] = ["README.md", "CONTRIBUTING.md"];

/// The language overview, whose sections each end on a `Full rules:` line.
const OVERVIEW: &str = "docs/language/overview.md";

/// The language guide, whose chapters link the reference for their rules.
const GUIDE: &str = "docs/language/guide.md";

/// The plugin authoring guide, which cites the reference for the language's rules.
const PLUGINS: &str = "docs/plugins.md";

/// The language reference, which states the rules.
const REFERENCE: &str = "docs/language/reference.md";

/// The design record, which is history.
const RECORD: &str = "docs/lang-design.md";

/// The record's first line.
const RECORD_TITLE: &str = "# The afk language: design record";

/// The start of the banner the record opens on below its title.
const BANNER: &str = "> **History.**";

/// The marker that opens the line naming the sections that hold a section's full rules.
const FULL_RULES: &str = "Full rules:";

/// The overview's sections that end on a `Full rules:` line; a floor, so a section added is
/// read without a change here.
const FULL_RULES_FLOOR: usize = 70;

/// What names the record on a line: its file as a link target or a path, its published address,
/// or a citation of one of its sections.
const RECORD_NAMES: &[&str] = &[
    "lang-design.md",
    "afkd.sh/docs/lang-design",
    "lang-design §",
];

/// The lines of pages that are not history that name the record as history, not for a rule, as
/// `(path, fragment of the line)`: each is allowed in its own file only, and must still be
/// there.
const RECORD_LINES: &[(&str, &str)] = &[
    // The docs index, which lists every page.
    (
        "docs/README.md",
        "- **[`lang-design.md`](lang-design.md)** — the design record the afk language was built from,",
    ),
    // The reference's opening, which names the record as what it was built from.
    (
        "docs/language/reference.md",
        "The [design record](../lang-design.md) is the specification the language was built from",
    ),
];

/// How a message cites the record: its short name, which the reference's own citations
/// (`reference §N.M`) replace.
const RECORD_CITATION: &str = "lang-design";

/// Whether the page at `path` is history, which may name the record: the record itself, an
/// ADR, a dated review or a changelog.
fn is_history(path: &str) -> bool {
    path == RECORD
        || path.starts_with("docs/adr/")
        || path.ends_with("-review.md")
        || path.ends_with("CHANGELOG.md")
}

/// Whether `line` names the record: it holds one of [`RECORD_NAMES`], or it ends on the
/// record's name, where a citation wrapped before its `§` goes on with the section on the next
/// line.
fn names_record(line: &str) -> bool {
    RECORD_NAMES.iter().any(|name| line.contains(name)) || line.trim_end().ends_with("lang-design")
}

/// The id the site gives a heading whose text is `heading`, by the rule Markdown hosts share:
/// lower-cased, each space a `-`, and every other character but a letter, a digit, `-` and `_`
/// dropped.
fn heading_id(heading: &str) -> String {
    heading
        .to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            c if c.is_alphanumeric() || c == '-' || c == '_' => Some(c),
            _ => None,
        })
        .collect()
}

/// The lines of `text` outside its code fences, each with its 1-based number. A fence opens and
/// closes on a line whose trimmed start is three backticks, since a page indents some fences.
fn outside_fences(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut fenced = false;
    text.lines().enumerate().filter_map(move |(index, line)| {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            return None;
        }
        (!fenced).then_some((index + 1, line))
    })
}

/// The id of every heading of `page` outside its fences, a repeated one suffixed `-1`, `-2`, …
/// as the site suffixes it.
fn heading_ids(page: &str) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (_, line) in outside_fences(page) {
        let level = line.len() - line.trim_start_matches('#').len();
        if !(1..=6).contains(&level) {
            continue;
        }
        let Some(text) = line[level..].strip_prefix(' ') else {
            continue;
        };
        let id = heading_id(text.trim());
        let repeats = seen.entry(id.clone()).or_default();
        ids.insert(if *repeats == 0 {
            id
        } else {
            format!("{id}-{repeats}")
        });
        *repeats += 1;
    }
    ids
}

/// The target of each inline link on `line`: the text from a `](` to the next `)`. A link's
/// text is never read, so brackets nested in it do not matter.
fn link_targets(line: &str) -> Vec<&str> {
    let mut targets = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find("](") {
        let after = &rest[open + "](".len()..];
        let Some(close) = after.find(')') else {
            break;
        };
        targets.push(&after[..close]);
        rest = &after[close..];
    }
    targets
}

/// The repo-relative path that `path`, a link target without its fragment, names from the page
/// at `page`, with `.` and `..` folded: the page itself for an empty path, and none for a URL.
fn resolve(page: &str, path: &str) -> Option<String> {
    if path.contains("://") {
        return None;
    }
    if path.is_empty() {
        return Some(page.to_owned());
    }
    let mut parts: Vec<&str> = page.split('/').collect();
    parts.pop();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// The tracked Markdown pages and `llms.txt`, as repo-relative paths.
fn tracked_pages(root: &Path) -> Vec<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "-z", "--", "*.md", "llms.txt"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let pages: Vec<String> = listing
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    for page in ["README.md", OVERVIEW, REFERENCE, RECORD, "llms.txt"] {
        assert!(
            pages.iter().any(|p| p == page),
            "`git ls-files` gave {} pages but not {page}",
            pages.len()
        );
    }
    pages
}

/// The text of the file at `path` under `root`.
fn read(root: &Path, path: &str) -> String {
    std::fs::read_to_string(root.join(path)).unwrap_or_else(|e| panic!("cannot read {path}: {e}"))
}

#[test]
fn every_full_rules_line_of_the_overview_links_the_reference() {
    let overview = read(Path::new(REPO_ROOT), OVERVIEW);
    let mut lines = 0;
    let mut offending = Vec::new();
    for (number, line) in outside_fences(&overview) {
        let Some(at) = line.find(FULL_RULES) else {
            continue;
        };
        lines += 1;
        let targets = link_targets(&line[at..]);
        if targets.is_empty() {
            offending.push(format!("{OVERVIEW}:{number}: no link"));
        }
        offending.extend(
            targets
                .into_iter()
                .filter(|target| !target.starts_with("reference.md#"))
                .map(|target| format!("{OVERVIEW}:{number}: {target}")),
        );
    }
    assert!(
        offending.is_empty(),
        "{} `Full rules:` links of the overview land on no section of the reference; link \
         reference.md#<section> for each rule:\n{}",
        offending.len(),
        offending.join("\n")
    );
    assert!(
        lines >= FULL_RULES_FLOOR,
        "the overview has {lines} `Full rules:` lines, fewer than the {FULL_RULES_FLOOR} its \
         sections end on"
    );
}

#[test]
fn every_link_into_the_reference_lands_on_a_heading() {
    let root = Path::new(REPO_ROOT);
    let ids = heading_ids(&read(root, REFERENCE));
    let mut checked: BTreeMap<String, usize> = BTreeMap::new();
    let mut dead = Vec::new();
    for page in tracked_pages(root).iter().filter(|p| !is_history(p)) {
        let text = read(root, page);
        for (number, line) in outside_fences(&text) {
            for target in link_targets(line) {
                let Some((path, fragment)) = target.split_once('#') else {
                    continue;
                };
                if resolve(page, path).as_deref() != Some(REFERENCE) {
                    continue;
                }
                *checked.entry(page.clone()).or_default() += 1;
                if !ids.contains(fragment) {
                    dead.push(format!("{page}:{number}: {target}"));
                }
            }
        }
    }
    assert!(
        dead.is_empty(),
        "{} links into the reference name no heading of it; link a heading's id, as \
         reference.md#410-shell-lines:\n{}",
        dead.len(),
        dead.join("\n")
    );
    for page in [OVERVIEW, GUIDE, PLUGINS, REFERENCE] {
        assert!(
            checked.contains_key(page),
            "no link from {page} into the reference was read; read {checked:?}"
        );
    }
}

#[test]
fn the_front_door_links_resolve() {
    let root = Path::new(REPO_ROOT);
    let mut bad = Vec::new();
    let mut checked = 0;
    for page in FRONT_DOOR {
        let text = read(root, page);
        for (number, line) in text.lines().enumerate().map(|(i, line)| (i + 1, line)) {
            let line_link = line
                .split("#L")
                .skip(1)
                .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
            if line_link || line.contains(".rs:") || line.contains(".toml:") {
                bad.push(format!("{page}:{number}: a line number into the source"));
            }
        }
        for (number, line) in outside_fences(&text) {
            for target in link_targets(line) {
                let (path, fragment) = target.split_once('#').unwrap_or((target, ""));
                let Some(file) = resolve(page, path) else {
                    continue;
                };
                checked += 1;
                if !root.join(&file).exists() {
                    bad.push(format!("{page}:{number}: {target} names no file"));
                    continue;
                }
                if !fragment.is_empty()
                    && Path::new(&file)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                    && !heading_ids(&read(root, &file)).contains(fragment)
                {
                    bad.push(format!(
                        "{page}:{number}: {target} names no heading of {file}"
                    ));
                }
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} links of the front door do not hold; link a file of the checkout, a heading's id \
         and no line of the source:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(
        checked >= 10,
        "only {checked} links of the front door were read; the check must not pass on none"
    );
}

#[test]
fn only_history_names_the_design_record() {
    let root = Path::new(REPO_ROOT);
    let mut offending = Vec::new();
    let mut allowed_seen = vec![false; RECORD_LINES.len()];
    for page in tracked_pages(root).iter().filter(|p| !is_history(p)) {
        let text = read(root, page);
        for (index, line) in text.lines().enumerate() {
            if !names_record(line) {
                continue;
            }
            let allowed = RECORD_LINES
                .iter()
                .position(|&(path, fragment)| path == page && line.contains(fragment));
            match allowed {
                Some(i) => allowed_seen[i] = true,
                None => offending.push(format!("{page}:{}", index + 1)),
            }
        }
    }
    assert!(
        offending.is_empty(),
        "{} lines name the design record, {RECORD}, which is history; link the rule's section \
         of the reference, {REFERENCE}:\n{}",
        offending.len(),
        offending.join("\n")
    );
    let gone: Vec<String> = RECORD_LINES
        .iter()
        .zip(&allowed_seen)
        .filter(|(_, seen)| !**seen)
        .map(|((path, fragment), _)| format!("{path}: {fragment}"))
        .collect();
    assert!(
        gone.is_empty(),
        "lines allowed to name the design record are no longer there; drop them from \
         RECORD_LINES:\n{}",
        gone.join("\n")
    );
}

#[test]
fn the_design_record_opens_on_its_banner() {
    let record = read(Path::new(REPO_ROOT), RECORD);
    let mut lines = record.lines();
    assert_eq!(
        lines.next(),
        Some(RECORD_TITLE),
        "{RECORD} is titled a design record"
    );
    let banner = lines
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    assert!(
        banner.starts_with(BANNER) && banner.contains("](language/reference.md)"),
        "{RECORD} opens on its banner, `{BANNER} …`, which links the reference; it opens on:\n\
         {banner}"
    );
}

#[test]
fn a_heading_id_is_the_one_the_site_gives() {
    for (heading, id) in [
        ("7.11 `$` commands", "711--commands"),
        ("6.4 `??`", "64-"),
        (
            "14.7 `afkd`: reload, quit and capacity",
            "147-afkd-reload-quit-and-capacity",
        ),
        ("1. Lexical structure", "1-lexical-structure"),
        ("6.6 `fn.partial`", "66-fnpartial"),
        ("東京 Ünïcode", "東京-ünïcode"),
    ] {
        assert_eq!(heading_id(heading), id, "the id of {heading:?}");
    }
    let page = "# Language reference\n\
                \n\
                ### 7.11 `$` commands\n\
                \n\
                ```sh\n\
                #!/usr/bin/env afk\n\
                # a comment in a fence\n\
                ```\n\
                \x20 ```afk\n\
                ## Errors\n\
                \x20 ```\n\
                #not-a-heading\n\
                ## Errors\n\
                ### Errors\n";
    let ids: Vec<String> = heading_ids(page).into_iter().collect();
    assert_eq!(
        ids,
        ["711--commands", "errors", "errors-1", "language-reference"],
        "a heading in a fence, an indented one included, or with no space after its marks is \
         none, and a repeated one is suffixed"
    );
}

#[test]
fn a_link_target_resolves_against_its_page() {
    for (page, path) in [
        (OVERVIEW, "reference.md"),
        (PLUGINS, "language/reference.md"),
        ("README.md", "docs/language/reference.md"),
        (GUIDE, "./reference.md"),
        (REFERENCE, ""),
    ] {
        assert_eq!(
            resolve(page, path).as_deref(),
            Some(REFERENCE),
            "{path:?} from {page}"
        );
    }
    assert_eq!(
        resolve(OVERVIEW, "../lang-design.md").as_deref(),
        Some(RECORD),
        "`..` leaves the page's directory"
    );
    assert_eq!(
        resolve(OVERVIEW, "https://afkd.sh/docs/reference/"),
        None,
        "a URL names no file of the repository"
    );
    let line = "日本 a [`[[kind.reply]]`](#the-tables) field, `json.decode[T](…)` and \
                [§4.10](reference.md#410-shell-lines) ✓";
    let targets = link_targets(line);
    assert_eq!(
        targets,
        ["#the-tables", "…", "reference.md#410-shell-lines"],
        "a target is read past brackets nested in its link's text, and a code span's `](` reads \
         as one"
    );
    assert_ne!(
        resolve(REFERENCE, targets[1]).as_deref(),
        Some(REFERENCE),
        "a code span's `(…)` names no page that is read"
    );
    assert_eq!(
        link_targets("an unclosed [link](reference.md#410"),
        Vec::<&str>::new(),
        "a target with no `)` is none"
    );
}

#[test]
fn a_line_names_the_record_by_link_path_or_section() {
    for line in [
        "| [`lang`](crates/lang) | the afk language ([spec](docs/lang-design.md)): lexer to …",
        "(`docs/lang-design.md`). No language server or compiler",
        "its calls took this run (lang-design §9.3).",
        "see https://afkd.sh/docs/lang-design/ for the rules",
        "as every call that gives a value or an error does (lang-design",
    ] {
        assert!(names_record(line), "{line:?} names the record");
    }
    for line in [
        "accepted in [ADR-0083](adr/0083-config-language-v2.md)",
        "the text type is str (lang-design 22.68)",
        "the [language reference](reference.md) holds every rule",
        "",
    ] {
        assert!(!names_record(line), "{line:?} names no rule of the record");
    }
}

#[test]
fn no_message_cites_the_design_record() {
    let cites: Vec<String> = crate::no_retired_words::sources()
        .literals
        .iter()
        .filter(|(_, _, text)| text.contains(RECORD_CITATION))
        .map(|(path, line, text)| format!("{path}:{line}: {}", text.trim()))
        .collect();
    assert!(
        cites.is_empty(),
        "a message cites the design record, which is history:\n{}\n\nCite the language \
         reference instead, as `reference §N.M`, at the section that states the rule \
         (docs/language/reference.md)",
        cites.join("\n")
    );
}
