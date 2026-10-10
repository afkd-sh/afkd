//! The language's conformance suite: one folder of small `.afkd` cases, each checked by
//! the whole `afkd validate` pipeline ([`fence::check`] over an in-memory tree), and
//! this one runner.
//!
//! A case lives in `tests/conformance/<topic>/`. It is one `.afkd` file, the tree's
//! `daemon.afkd`, or a directory holding a package tree whose entry is `daemon.afkd`.
//! Every case sits in a topic folder: `lexical/`, `syntax/`, `shell/`, `names/`,
//! `packages/`, `constants/`, `types/`, `calls/`, `procs/`, and the topics the next changes
//! bring (`services/`, `run/`).
//!
//! Every case sees the same installed plugins: the docs' stand-ins and
//! [`TEST_PLUGINS`]. Its environment holds only `HOME`, [`fence::DOC_HOME`].
//!
//! The entry's first line says what the case expects:
//!
//! - `// case: check` validates with no diagnostic, warnings included;
//! - `// case: fail` gives exactly the diagnostics its markers name.
//!
//! (`// case: run`, a run's golden `<name>.out` and `AFKD_BLESS=1` are the next change's.)
//! An optional second line, `// spec: 7.11, 2.3`, names the sections of
//! `docs/lang-v2.md` the case covers; each must be a heading there.
//!
//! A marker claims one diagnostic on its line, as Rust's UI tests and Go's `test/` do:
//!
//! ```text
//! X :: [ 1 2 ] // error: missing `,` between list items // hint: separate list items
//! ```
//!
//! `error:` or `warning:` opens a marker, its text a substring of the message; `hint:`
//! and `note:` after it each claim a substring of one of that diagnostic's labels of the
//! kind, its location included. Two diagnostics on one line are two markers in one
//! comment: `// error: a // error: b`. Where a trailing comment cannot go (a `$` line,
//! whose rest is the shell's; inside a backtick string; an unterminated string) the
//! marker is `// error-next:` (or `// warning-next:`) on a line of its own above, and
//! claims a diagnostic on the next line that is not itself such a line, one past the
//! last line included. Markers are found in the raw text, so they work where lexing
//! does not. The line is compared, never the column; `catalogue.txt` pins each kind's
//! full rendering once.
//!
//! Markers claim diagnostics greedily in source order, so where two markers on a line
//! could claim the same diagnostic the more specific goes first. Every diagnostic must
//! be claimed and every marker hit; the runner reports every miss of every case at once,
//! each at its path and line.
//!
//! The porting rule: a test whose substance is "this source is valid" or "this source
//! gives this error" is a case here, not Rust. A test of an API rather than the language
//! (a token stream, the syntax tree, spans, how a diagnostic renders) stays Rust.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use afkd_lang::fence::{check, stand_ins, Found, Input, Plugins, StandIn, ENTRY_FILE};
use afkd_lang::{PluginShape, Severity};

/// Where the cases live, and how a failure shows that path.
const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/conformance");
const SHOWN_ROOT: &str = "tests/conformance";

const LANG_V2: &str = include_str!("../../../docs/lang-v2.md");
const PLUGINS_MD: &str = include_str!("../../../docs/plugins.md");
const WEB_UI_MANIFEST: &str =
    include_str!("../../../examples/plugins/@examples/web_ui/afkd-plugin.toml");

/// The plugins installed beside the docs' stand-ins, as `(install name, shape, manifest,
/// skills)`:
///
/// - `@test/kanban`, a second `kanban` leaf beside `@acme/kanban`, which also brings a
///   claiming `pr` kind, a `fast` worker kind and the `Pull_Request` handle;
/// - `@test/scribe`, a provider of workers only: its main kind `scribe` and `deep`, each
///   with its own agent and reply types;
/// - `@acme/ghost`, a provider whose manifest declares nothing;
/// - `@local/notes`, `@acme/notes` and `@acme/main`, conf packs for the rules on a
///   package's name: one leaf in two scopes, and the entry package's own name.
const TEST_PLUGINS: &[(&str, PluginShape, &str, &[&str])] = &[
    (
        "@test/kanban",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/kanban/afkd-plugin.toml"),
        &["kanban"],
    ),
    (
        "@test/scribe",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/scribe/afkd-plugin.toml"),
        &[],
    ),
    ("@acme/ghost", PluginShape::Provider, EMPTY_PROVIDER, &[]),
    ("@local/notes", PluginShape::ConfPack, CONF_PACK, &[]),
    ("@acme/notes", PluginShape::ConfPack, CONF_PACK, &[]),
    ("@acme/main", PluginShape::ConfPack, CONF_PACK, &[]),
];

/// A conf pack's manifest: the header alone, as the plugin guide's are.
const CONF_PACK: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"conf-pack\"\n";

/// A provider's manifest that declares nothing: the header alone.
const EMPTY_PROVIDER: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"provider\"\n";

/// What a case expects, from its `// case:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Check,
    Fail,
}

/// One case: where it is shown, its tree as `(path, text)`, and what it expects.
struct Case {
    /// The `.afkd` file, or the directory, relative to the crate.
    shown: String,
    files: Vec<(String, String)>,
    kind: Kind,
}

impl Case {
    /// Where the tree's `path` is shown: the case file itself, or the file in its
    /// directory.
    fn shown_path(&self, path: &str) -> String {
        match self.shown.ends_with(".afkd") {
            true => self.shown.clone(),
            false => format!("{}/{path}", self.shown),
        }
    }
}

/// What a marker part claims: the diagnostic's message, or one of its labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Error,
    Warning,
    Hint,
    Note,
}

impl Part {
    fn as_str(self) -> &'static str {
        match self {
            Part::Error => "error",
            Part::Warning => "warning",
            Part::Hint => "hint",
            Part::Note => "note",
        }
    }
}

/// One expected diagnostic: its line, severity, a substring of its message, and
/// substrings of its labels.
#[derive(Debug)]
struct Marker {
    line: usize,
    severity: Severity,
    message: String,
    labels: Vec<(Part, String)>,
}

impl Marker {
    /// The marker as written, for a miss.
    fn written(&self) -> String {
        let mut out = format!("{}: {}", self.severity.as_str(), self.message);
        for (part, text) in &self.labels {
            out.push_str(&format!(" // {}: {text}", part.as_str()));
        }
        out
    }
}

/// The markers of one file's `text`, in source order, or every malformed one as
/// `(line, problem)`.
fn markers(text: &str) -> Result<Vec<Marker>, Vec<(usize, String)>> {
    let mut found = Vec::new();
    let mut problems = Vec::new();
    // `-next` markers waiting for their line.
    let mut pending: Vec<Marker> = Vec::new();
    let mut last = 0;
    for (index, source) in text.lines().enumerate() {
        let line = index + 1;
        last = line;
        let Some((comment, parts)) = marker_comment(source) else {
            for mut marker in pending.drain(..) {
                marker.line = line;
                found.push(marker);
            }
            continue;
        };
        let mut next = None;
        let mut opened: Vec<Marker> = Vec::new();
        for part in parts {
            let Some((word, body)) = part.split_once(':') else {
                problems.push((line, format!("`{part}` is no marker part")));
                continue;
            };
            let body = body.trim();
            if body.is_empty() {
                problems.push((line, format!("`{word}:` has no text")));
                continue;
            }
            let (part, is_next) = match word {
                "error" => (Part::Error, false),
                "warning" => (Part::Warning, false),
                "error-next" => (Part::Error, true),
                "warning-next" => (Part::Warning, true),
                "hint" => (Part::Hint, false),
                "note" => (Part::Note, false),
                _ => {
                    problems.push((line, format!("`{word}:` is no marker part")));
                    continue;
                }
            };
            match part {
                Part::Error | Part::Warning => {
                    if next.is_some_and(|next| next != is_next) {
                        problems.push((line, "a `-next` marker and a marker share a line".into()));
                    }
                    next = Some(is_next);
                    opened.push(Marker {
                        line,
                        severity: match part {
                            Part::Error => Severity::Error,
                            _ => Severity::Warning,
                        },
                        message: body.to_string(),
                        labels: Vec::new(),
                    });
                }
                Part::Hint | Part::Note => match opened.last_mut() {
                    Some(marker) => marker.labels.push((part, body.to_string())),
                    None => problems.push((
                        line,
                        format!("`{}:` follows no `error:` or `warning:`", part.as_str()),
                    )),
                },
            }
        }
        if next == Some(true) {
            if !source[..comment].trim().is_empty() {
                problems.push((
                    line,
                    "a `-next` marker is the only thing on its line".into(),
                ));
            }
            pending.extend(opened);
        } else {
            for mut marker in pending.drain(..) {
                marker.line = line;
                found.push(marker);
            }
            found.extend(opened);
        }
    }
    // Past the last line: where an end-of-file diagnostic sits when the file ends in a
    // line break.
    for mut marker in pending {
        marker.line = last + 1;
        found.push(marker);
    }
    match problems.is_empty() {
        true => Ok(found),
        false => Err(problems),
    }
}

/// Where a line's marker comment starts, and its ` // `-separated parts, if it has one:
/// the first `// ` followed by a marker word.
fn marker_comment(source: &str) -> Option<(usize, Vec<&str>)> {
    const WORDS: [&str; 6] = [
        "error:",
        "warning:",
        "error-next:",
        "warning-next:",
        "hint:",
        "note:",
    ];
    let start = source
        .match_indices("// ")
        .map(|(at, _)| at)
        .find(|&at| WORDS.iter().any(|word| source[at + 3..].starts_with(word)))?;
    Some((start, source[start + 3..].split(" // ").collect()))
}

/// Whether `marker` names `found`, which sits on `line`.
fn claims(marker: &Marker, found: &Found, line: usize) -> bool {
    let diagnostic = &found.diagnostic;
    marker.line == line
        && marker.severity == diagnostic.severity
        && diagnostic.message.contains(&marker.message)
        && marker.labels.iter().all(|(part, text)| {
            labels(found)
                .iter()
                .any(|(kind, label)| kind == part && label.contains(text.as_str()))
        })
}

/// `found`'s `hint:` and `note:` lines as its §18.1 text form prints them, each
/// location included.
fn labels(found: &Found) -> Vec<(Part, String)> {
    let rendered = found.diagnostic.render(&found.file);
    // The headline, the source line and the carets come first.
    let mut labels: Vec<(Part, String)> = Vec::new();
    for line in rendered.lines().skip(3) {
        if let Some(text) = line.strip_prefix("  hint: ") {
            labels.push((Part::Hint, text.to_string()));
        } else if let Some(text) = line.strip_prefix("  note: ") {
            labels.push((Part::Note, text.to_string()));
        } else if let Some((_, text)) = labels.last_mut() {
            text.push('\n');
            text.push_str(line);
        }
    }
    labels
}

/// Every way `case` misses, each as `path:line: problem`, given what the check `found`.
fn verdict(case: &Case, found: &[Found]) -> Vec<String> {
    let mut failures = Vec::new();
    let mut claimed = vec![false; found.len()];
    let (mut marked, mut malformed) = (0, false);
    for (path, text) in &case.files {
        let shown = case.shown_path(path);
        let markers = match markers(text) {
            Ok(markers) => markers,
            Err(problems) => {
                malformed = true;
                for (line, problem) in problems {
                    failures.push(format!("{shown}:{line}: {problem}"));
                }
                continue;
            }
        };
        marked += markers.len();
        if case.kind == Kind::Check {
            for marker in &markers {
                failures.push(format!(
                    "{shown}:{}: a check case carries a marker: {}",
                    marker.line,
                    marker.written()
                ));
            }
            continue;
        }
        for marker in &markers {
            let hit = found.iter().enumerate().position(|(i, f)| {
                !claimed[i]
                    && f.file.path() == path
                    && claims(marker, f, f.file.position(f.diagnostic.span.start).line)
            });
            match hit {
                Some(i) => claimed[i] = true,
                None => failures.push(format!(
                    "{shown}:{}: marker not hit: {}",
                    marker.line,
                    marker.written()
                )),
            }
        }
    }
    if case.kind == Kind::Fail && marked == 0 && !malformed {
        failures.push(format!("{}:1: a fail case carries no marker", case.shown));
    }
    for (f, _) in found.iter().zip(&claimed).filter(|(_, claimed)| !**claimed) {
        let diagnostic = &f.diagnostic;
        let mut unclaimed = format!(
            "{}:{}: unclaimed: {}: {}",
            case.shown_path(f.file.path()),
            f.file.position(diagnostic.span.start).line,
            diagnostic.severity.as_str(),
            diagnostic.message
        );
        for (part, text) in labels(f) {
            unclaimed.push_str(&format!(" // {}: {text}", part.as_str()));
        }
        failures.push(unclaimed);
    }
    failures
}

/// The sections `docs/lang-v2.md` has headings for: `2.3`, and `2` for `## 2. …`.
fn sections() -> BTreeSet<String> {
    LANG_V2
        .lines()
        .filter(|line| line.starts_with("##"))
        .filter_map(|line| line.trim_start_matches('#').strip_prefix(' '))
        .filter_map(|title| title.split(' ').next())
        .map(|number| number.trim_end_matches('.').to_string())
        .filter(|number| number.starts_with(|c: char| c.is_ascii_digit()))
        .collect()
}

/// The case `kind` its entry `text` declares, after checking the header, shown as
/// `shown`.
fn header(shown: &str, text: &str) -> Result<Kind, String> {
    let mut lines = text.lines();
    let kind = match lines.next().and_then(|line| line.strip_prefix("// case: ")) {
        Some("check") => Kind::Check,
        Some("fail") => Kind::Fail,
        Some(other) => return Err(format!("{shown}:1: unknown case kind `{other}`")),
        None => return Err(format!("{shown}:1: no `// case: check|fail` line")),
    };
    if let Some(spec) = lines.next().and_then(|line| line.strip_prefix("// spec: ")) {
        let known = sections();
        for section in spec.split(',').map(str::trim) {
            if !known.contains(section) {
                return Err(format!(
                    "{shown}:2: docs/lang-v2.md has no section `{section}`"
                ));
            }
        }
    }
    Ok(kind)
}

/// The `.afkd` files under `dir`, as `(path, text)` with `/`-relative paths, sorted.
fn tree(dir: &Path, prefix: &str, files: &mut Vec<(String, String)>) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|err| format!("{}: {err}", dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|err| format!("{}: {err}", dir.display()))?;
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let relative = format!("{prefix}{name}");
        if path.is_dir() {
            tree(&path, &format!("{relative}/"), files)?;
        } else {
            let text =
                fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            files.push((relative, text));
        }
    }
    Ok(())
}

/// One case from `path`, a file or directory in a topic folder.
fn case(path: &Path) -> Result<Case, String> {
    let relative = path.strip_prefix(ROOT).unwrap().to_string_lossy();
    let shown = format!("{SHOWN_ROOT}/{relative}");
    let files = match path.is_dir() {
        true => {
            let mut files = Vec::new();
            tree(path, "", &mut files)?;
            if !files.iter().any(|(path, _)| path == ENTRY_FILE) {
                return Err(format!("{shown}: a directory case has no {ENTRY_FILE}"));
            }
            files
        }
        false if relative.ends_with(".afkd") => {
            let text =
                fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
            vec![(ENTRY_FILE.to_string(), text)]
        }
        false => return Err(format!("{shown}: a case is a `.afkd` file or a directory")),
    };
    let entry = &files.iter().find(|(path, _)| path == ENTRY_FILE).unwrap().1;
    let kind = match path.is_dir() {
        true => header(&format!("{shown}/{ENTRY_FILE}"), entry)?,
        false => header(&shown, entry)?,
    };
    Ok(Case { shown, files, kind })
}

/// Every case under [`ROOT`], in path order, or why one could not be read.
fn cases() -> Vec<Result<Case, String>> {
    let sorted = |dir: &Path| -> Vec<_> {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        paths.sort();
        paths
    };
    let mut cases = Vec::new();
    for topic in sorted(Path::new(ROOT)) {
        if !topic.is_dir() {
            let name = topic.file_name().unwrap().to_string_lossy();
            cases.push(Err(format!(
                "{SHOWN_ROOT}/{name}: every case sits in a topic folder"
            )));
            continue;
        }
        cases.extend(sorted(&topic).iter().map(|path| case(path)));
    }
    cases
}

/// The docs' stand-ins and [`TEST_PLUGINS`], installed.
fn plugins() -> Plugins {
    let mut stand_ins =
        stand_ins(PLUGINS_MD, WEB_UI_MANIFEST).unwrap_or_else(|err| panic!("{err}"));
    stand_ins.extend(
        TEST_PLUGINS
            .iter()
            .map(|&(install, shape, manifest, skills)| StandIn {
                install: install.to_string(),
                shape,
                manifest: manifest.to_string(),
                skills: skills.iter().map(|skill| skill.to_string()).collect(),
            }),
    );
    Plugins::new(&stand_ins, &["telegram"]).unwrap_or_else(|err| panic!("{err}"))
}

/// Checks every case of `kind`, and reports every case that could not be read, panicking
/// with every failure at once.
fn run(kind: Kind) {
    let plugins = plugins();
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases() {
        match case {
            Ok(case) if case.kind == kind => {
                ran += 1;
                let found = check(&Input::Tree(case.files.clone()), &plugins);
                failures.extend(verdict(&case, &found));
            }
            Ok(_) => {}
            Err(problem) => failures.push(problem),
        }
    }
    assert!(ran > 0, "no {kind:?} case under {SHOWN_ROOT}");
    assert!(
        failures.is_empty(),
        "{} failure(s) in {ran} {kind:?} case(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn check_cases() {
    run(Kind::Check);
}

#[test]
fn fail_cases() {
    run(Kind::Fail);
}

/// The failures of the in-memory case `text`, shown as `tests/conformance/t/x.afkd`.
fn failures_of(text: &str) -> Vec<String> {
    let shown = "tests/conformance/t/x.afkd";
    let kind = match header(shown, text) {
        Ok(kind) => kind,
        Err(problem) => return vec![problem],
    };
    let case = Case {
        shown: shown.to_string(),
        files: vec![(ENTRY_FILE.to_string(), text.to_string())],
        kind,
    };
    let found = check(&Input::Tree(case.files.clone()), &plugins());
    verdict(&case, &found)
}

#[test]
fn a_wrong_marker_and_an_unclaimed_diagnostic_are_both_reported() {
    let failures = failures_of("// case: fail\n\nX :: 1_ // error: invalid duration\n");
    assert_eq!(
        failures,
        [
            "tests/conformance/t/x.afkd:3: marker not hit: error: invalid duration",
            "tests/conformance/t/x.afkd:3: unclaimed: error: invalid number `1_` \
             // hint: `_` goes between two digits, as in `1_000`",
        ]
    );
    // Right text, wrong line: a line is compared, not just the message.
    let failures = failures_of("// case: fail\n// error-next: invalid number\n\nX :: 1_\n");
    assert_eq!(failures.len(), 2, "{failures:#?}");
    assert!(failures[0].starts_with("tests/conformance/t/x.afkd:3: marker not hit"));
    assert!(failures[1].starts_with("tests/conformance/t/x.afkd:4: unclaimed"));
}

#[test]
fn next_markers_hints_and_two_markers_on_a_line_claim_their_diagnostics() {
    // An `error-next` above a `$` line, whose rest is the shell's; two errors on one
    // line, each with its hint; and an `error-next` on the last line, claiming the line
    // past it, where an expression cut off by the end of the file is reported.
    let clean = "// case: fail
import \"core\"; import \"core:manual\"

s :: service(manual) {
  on_run(run: core.Run) {
    // error-next: invalid identifier `名前` // hint: ASCII letters
    $ echo \"日本 🦀 #{名前}\"
    x := run & run @ run // error: unexpected `&` // hint: `&&` // error: unexpected character `@`
  }
}

X :: (1 +
// error-next: expected an expression, found the end of the file
";
    assert_eq!(
        failures_of(clean),
        Vec::<String>::new(),
        "{:#?}",
        check(
            &Input::Tree(vec![(ENTRY_FILE.into(), clean.into())]),
            &plugins()
        )
        .iter()
        .map(|f| f.diagnostic.render(&f.file))
        .collect::<Vec<_>>()
    );
    // A wrong hint fragment misses, and leaves its diagnostic unclaimed.
    let failures = failures_of(&clean.replace("// hint: `&&`", "// hint: `||`"));
    assert_eq!(failures.len(), 2, "{failures:#?}");
    assert!(failures[0].starts_with(
        "tests/conformance/t/x.afkd:8: marker not hit: error: unexpected `&` // hint: `||`"
    ));
    assert!(
        failures[1].starts_with("tests/conformance/t/x.afkd:8: unclaimed: error: unexpected `&`")
    );
    // A file ending in no line break: the `-next` marker's line is the last one.
    let failures = failures_of("// case: fail\n// error-next: unterminated string\nX :: \"open");
    assert_eq!(failures, Vec::<String>::new());
}

#[test]
fn a_check_case_with_a_diagnostic_or_a_marker_and_a_bad_header_fail() {
    assert_eq!(
        failures_of("// case: check\nX :: 1\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        failures_of("// case: check\nX :: 1_\n"),
        [
            "tests/conformance/t/x.afkd:2: unclaimed: error: invalid number `1_` \
          // hint: `_` goes between two digits, as in `1_000`"
        ]
    );
    assert_eq!(
        failures_of("// case: check\nX :: 1 // error: nothing\n"),
        ["tests/conformance/t/x.afkd:2: a check case carries a marker: error: nothing"]
    );
    assert_eq!(
        failures_of("// case: fail\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:1: a fail case carries no marker"]
    );
    assert_eq!(
        failures_of("// case: run\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:1: unknown case kind `run`"]
    );
    assert_eq!(
        failures_of("X :: 1\n"),
        ["tests/conformance/t/x.afkd:1: no `// case: check|fail` line"]
    );
    assert_eq!(
        failures_of("// case: check\n// spec: 7.11, 99.9\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:2: docs/lang-v2.md has no section `99.9`"]
    );
    assert_eq!(
        failures_of("// case: fail\nX :: 1_ // hint: digits // error:\n"),
        [
            "tests/conformance/t/x.afkd:2: `hint:` follows no `error:` or `warning:`",
            "tests/conformance/t/x.afkd:2: `error:` has no text",
            "tests/conformance/t/x.afkd:2: unclaimed: error: invalid number `1_` \
             // hint: `_` goes between two digits, as in `1_000`",
        ]
    );
}
