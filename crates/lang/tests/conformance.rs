//! The language's conformance suite: one folder of small `.afkd` cases, each checked by
//! the whole `afkd validate` pipeline ([`fence::check`] over an in-memory tree), and
//! this one runner.
//!
//! A case lives in `tests/conformance/<topic>/`. It is one `.afkd` file, the tree's
//! `daemon.afkd`, or a directory holding a package tree whose entry is `daemon.afkd`.
//! Every case sits in a topic folder: `lexical/`, `syntax/`, `shell/`, `names/`,
//! `packages/`, `constants/`, `types/`, `schemas/` (a user schema and its instances,
//! §5.11), `calls/`, `procs/`, `agents/` (a session, §9.5), `scopes/`, `slots/`,
//! `services/`, `daemon/`, `config_files/` (a plugin's config file, §16.4),
//! `diagnostics/` (one mistake, one error, and other languages' habits, §18), and the
//! topic the next change brings (`run/`).
//!
//! Every case sees the same installed plugins: the docs' stand-ins and
//! [`TEST_PLUGINS`]. A directory case may install its own beside them, each as
//! `plugins/@scope/name/afkd-plugin.toml`, where afkd reads a manifest: that plugin is
//! installed for this case alone, in place of a shared one of the same name, with the
//! shape its `shape = "…"` line names. The manifest is not part of the tree checked. Its
//! environment holds only `HOME`, [`fence::DOC_HOME`], and what its `// env:` lines set.
//!
//! The entry's first line says what the case expects:
//!
//! - `// case: check` validates with no diagnostic, warnings included;
//! - `// case: fail` gives exactly the diagnostics its markers name.
//!
//! (`// case: run`, a run's golden `<name>.out` and `AFKD_BLESS=1` are the next change's.)
//! An optional second line, `// spec: 7.11, 2.3`, names the sections of
//! `docs/lang-v2.md` the case covers; each must be a heading there. Any number of
//! `// env: NAME=value` lines follow, one after another, each setting a variable for the
//! case, its value the rest of the line, verbatim and possibly empty; one that sets
//! `HOME` replaces the default. These are compiletest's `//@ rustc-env:` and
//! `//@ aux-build:`.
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
//! last line included. A diagnostic at the entry's line 1, which no line above can
//! reach, is claimed by a marker after the kind: `// case: fail // error: …`. Markers
//! are found in the raw text, so they work where lexing does not. The line is compared,
//! never the column; `catalogue.txt` pins each kind's full rendering once.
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

use afkd_lang::fence::{check_tree, stand_ins, Found, Plugins, StandIn, DOC_HOME, ENTRY_FILE};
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
/// - `@test/plain`, a provider that marks no main kind: its one trigger kind `check`;
/// - `@acme/ghost`, a provider whose manifest declares nothing;
/// - `@local/notes`, `@acme/notes` and `@acme/main`, conf packs for the rules on a
///   package's name: one leaf in two scopes, and the entry package's own name;
/// - `@local/quiet`, a companion without a config schema, whose config file is read
///   for its syntax alone.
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
    (
        "@test/plain",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/plain/afkd-plugin.toml"),
        &[],
    ),
    ("@acme/ghost", PluginShape::Provider, EMPTY_PROVIDER, &[]),
    ("@local/notes", PluginShape::ConfPack, CONF_PACK, &[]),
    ("@acme/notes", PluginShape::ConfPack, CONF_PACK, &[]),
    ("@acme/main", PluginShape::ConfPack, CONF_PACK, &[]),
    (
        "@local/quiet",
        PluginShape::Companion,
        COMPANION_WITHOUT_SCHEMA,
        &[],
    ),
];

/// A conf pack's manifest: the header alone, as the plugin guide's are.
const CONF_PACK: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"conf-pack\"\n";

/// A provider's manifest that declares nothing: the header alone.
const EMPTY_PROVIDER: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"provider\"\n";

/// A companion's manifest with no config schema: the header alone.
const COMPANION_WITHOUT_SCHEMA: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"companion\"\n";

/// The file a case's own plugin's manifest is, under `plugins/@scope/name/`.
const MANIFEST_FILE: &str = "afkd-plugin.toml";

/// What a case expects, from its `// case:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Check,
    Fail,
}

/// One case: where it is shown, its tree as `(path, text)`, what it expects, the
/// variables its `// env:` lines set, and the plugins it installs for itself.
struct Case {
    /// The `.afkd` file, or the directory, relative to the crate.
    shown: String,
    files: Vec<(String, String)>,
    kind: Kind,
    env: Vec<(String, String)>,
    plugins: Vec<StandIn>,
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

/// The case `kind` its entry `text` declares and the variables its `// env:` lines set,
/// after checking the header, shown as `shown`.
fn header(shown: &str, text: &str) -> Result<(Kind, Vec<(String, String)>), String> {
    let mut lines = text.lines().enumerate().peekable();
    let first = lines.next().map(|(_, line)| line);
    // A marker may follow the kind, claiming a diagnostic at line 1.
    let word = first
        .and_then(|line| line.strip_prefix("// case: "))
        .map(|rest| rest.split_once(" // ").map_or(rest, |(word, _)| word));
    let kind = match word {
        Some("check") => Kind::Check,
        Some("fail") => Kind::Fail,
        Some(other) => return Err(format!("{shown}:1: unknown case kind `{other}`")),
        None => return Err(format!("{shown}:1: no `// case: check|fail` line")),
    };
    if let Some(spec) = lines
        .next_if(|(_, line)| line.starts_with("// spec: "))
        .map(|(_, line)| &line["// spec: ".len()..])
    {
        let known = sections();
        for section in spec.split(',').map(str::trim) {
            if !known.contains(section) {
                return Err(format!(
                    "{shown}:2: docs/lang-v2.md has no section `{section}`"
                ));
            }
        }
    }
    let mut env = Vec::new();
    while let Some((index, line)) = lines.next_if(|(_, line)| line.starts_with("// env: ")) {
        match line["// env: ".len()..].split_once('=') {
            Some((name, value)) if !name.is_empty() => {
                env.push((name.to_string(), value.to_string()));
            }
            _ => return Err(format!("{shown}:{}: an env line is NAME=value", index + 1)),
        }
    }
    Ok((kind, env))
}

/// The shape a case's own manifest `text` declares on its `shape = "…"` line.
fn manifest_shape(text: &str) -> Option<PluginShape> {
    let word = text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "shape").then(|| value.trim().trim_matches('"'))
    })?;
    [
        PluginShape::Provider,
        PluginShape::Companion,
        PluginShape::ConfPack,
    ]
    .into_iter()
    .find(|shape| shape.as_str() == word)
}

/// The plugin a directory case installs for itself from the file at `path`, `text`, if
/// that file is a manifest under `plugins/`; shown as `shown`.
fn own_plugin(shown: &str, path: &str, text: &str) -> Option<Result<StandIn, String>> {
    let install = path
        .strip_prefix("plugins/")?
        .strip_suffix(&format!("/{MANIFEST_FILE}"))?;
    let named = install
        .strip_prefix('@')
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(scope, name)| !scope.is_empty() && !name.is_empty() && !name.contains('/'));
    if !named {
        return Some(Err(format!(
            "{shown}/{path}: a case's own plugin is plugins/@scope/name/{MANIFEST_FILE}"
        )));
    }
    let Some(shape) = manifest_shape(text) else {
        return Some(Err(format!(
            "{shown}/{path}: a case's own manifest names a provider, companion or conf-pack shape"
        )));
    };
    Some(Ok(StandIn {
        install: install.to_string(),
        shape,
        manifest: text.to_string(),
        skills: Vec::new(),
    }))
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
    let mut plugins = Vec::new();
    let files = match path.is_dir() {
        true => {
            let mut read = Vec::new();
            tree(path, "", &mut read)?;
            let mut files = Vec::new();
            for (path, text) in read {
                match own_plugin(&shown, &path, &text) {
                    Some(plugin) => plugins.push(plugin?),
                    None => files.push((path, text)),
                }
            }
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
    let (kind, env) = match path.is_dir() {
        true => header(&format!("{shown}/{ENTRY_FILE}"), entry)?,
        false => header(&shown, entry)?,
    };
    Ok(Case {
        shown,
        files,
        kind,
        env,
        plugins,
    })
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

/// The plugins every case sees: the docs' stand-ins and [`TEST_PLUGINS`].
fn shared() -> Vec<StandIn> {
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
    stand_ins
}

/// The `shared` plugins installed with a case's `own`, each of which replaces a shared
/// one of its name, or why one of them does not read.
fn installed(shared: &[StandIn], own: &[StandIn]) -> Result<Plugins, String> {
    let merged: Vec<StandIn> = shared
        .iter()
        .filter(|plugin| !own.iter().any(|mine| mine.install == plugin.install))
        .chain(own)
        .cloned()
        .collect();
    Plugins::new(&merged, &["telegram"])
}

/// Checks `case` with `plugins` installed, under its environment: `HOME` is
/// [`DOC_HOME`] unless an `// env:` line sets it.
fn check_case(case: &Case, plugins: &Plugins) -> Vec<Found> {
    let env = |name: &str| {
        case.env
            .iter()
            .find(|(set, _)| set == name)
            .map(|(_, value)| value.clone())
            .or_else(|| (name == "HOME").then(|| DOC_HOME.to_string()))
    };
    check_tree(&case.files, plugins, &env)
}

/// Checks every case of `kind`, and reports every case that could not be read, panicking
/// with every failure at once.
fn run(kind: Kind) {
    let shared = shared();
    let plugins = installed(&shared, &[]).unwrap_or_else(|err| panic!("{err}"));
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases() {
        match case {
            Ok(case) if case.kind == kind => {
                ran += 1;
                let found = match case.plugins.is_empty() {
                    true => check_case(&case, &plugins),
                    false => match installed(&shared, &case.plugins) {
                        Ok(own) => check_case(&case, &own),
                        Err(problem) => {
                            failures.push(format!("{}: {problem}", case.shown));
                            continue;
                        }
                    },
                };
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
    let (kind, env) = match header(shown, text) {
        Ok(header) => header,
        Err(problem) => return vec![problem],
    };
    let case = Case {
        shown: shown.to_string(),
        files: vec![(ENTRY_FILE.to_string(), text.to_string())],
        kind,
        env,
        plugins: Vec::new(),
    };
    verdict(&case, &check_case(&case, &plugins()))
}

/// Every case's plugins, installed.
fn plugins() -> Plugins {
    installed(&shared(), &[]).unwrap_or_else(|err| panic!("{err}"))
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
        check_tree(&[(ENTRY_FILE.into(), clean.into())], &plugins(), &|name| {
            (name == "HOME").then(|| DOC_HOME.to_string())
        })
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

#[test]
fn an_env_line_sets_a_variable_for_its_case() {
    let daemon = |password_line: &str| {
        format!(
            "import \"core:env\"\n\ndaemon {{\n  listen   \"0.0.0.0:8788\"\n  {password_line}\n}}\n"
        )
    };
    let read = "password env.get(\"P\")";
    // Unset, as every variable but HOME is.
    let unset = format!(
        "// case: fail\n{}",
        daemon(&format!("{read} // error: password is nil: P is unset"))
    );
    assert_eq!(failures_of(&unset), Vec::<String>::new());
    // Set, the value the rest of the line, spaces and all.
    let set = format!("// case: check\n// env: P=s3cret ✓ 日本\n{}", daemon(read));
    assert_eq!(failures_of(&set), Vec::<String>::new());
    assert_eq!(
        failures_of(&set.replace("// env: P=s3cret ✓ 日本\n", "")),
        [
            "tests/conformance/t/x.afkd:6: unclaimed: error: password is nil: P is unset \
          // note: only password nil, written as the value, binds unauthenticated, so no \
          environment variable can open the endpoint \
          // hint: set P, or write password nil to bind unauthenticated"
        ]
    );
    // Set but empty, after a spec line.
    let empty = format!(
        "// case: fail\n// spec: 17.1\n// env: P=\n{}",
        daemon(&format!(
            "{read} // error: password is empty: P is set but empty"
        ))
    );
    assert_eq!(failures_of(&empty), Vec::<String>::new());
}

#[test]
fn a_marker_on_the_case_line_claims_line_one() {
    // A one-file case's line 1 is its header, so no check can report there; a directory
    // case's `config_files/a_required_key_with_no_config_file/` claims a real one.
    let text = "// case: fail // error: x // hint: y\nX :: 1\n";
    let (kind, env) = header("t.afkd", text).expect("the header reads");
    assert_eq!((kind, env), (Kind::Fail, Vec::new()));
    let markers = markers(text).expect("the markers read");
    assert_eq!(markers.len(), 1, "{markers:#?}");
    assert_eq!(markers[0].line, 1);
    assert_eq!(markers[0].written(), "error: x // hint: y");
    assert_eq!(
        failures_of("// case: check // error: x\nX :: 1\n"),
        ["tests/conformance/t/x.afkd:1: a check case carries a marker: error: x"]
    );
}

#[test]
fn a_malformed_env_line_is_reported() {
    for line in ["// env: =x", "// env: NOEQUALS"] {
        assert_eq!(
            failures_of(&format!("// case: check\n// spec: 17.1\n{line}\nX :: 1\n")),
            ["tests/conformance/t/x.afkd:3: an env line is NAME=value"],
            "{line}"
        );
    }
}

#[test]
fn a_cases_own_plugin_is_named_by_its_path_and_shaped_by_its_manifest() {
    let shown = "tests/conformance/t/x";
    let companion = "version = \"1.0.0\"\nproto = 2\nshape = \"companion\"\n";
    let plugin = own_plugin(shown, "plugins/@local/日本/afkd-plugin.toml", companion)
        .expect("a manifest under plugins/")
        .expect("it reads");
    assert_eq!(
        (plugin.install.as_str(), plugin.shape),
        ("@local/日本", PluginShape::Companion)
    );
    // Any other file is the tree's.
    assert!(own_plugin(shown, "plugins/@local/quiet.afkd", "port 1\n").is_none());
    assert!(own_plugin(shown, "afkd-plugin.toml", companion).is_none());
    for path in [
        "plugins/local/quiet/afkd-plugin.toml",
        "plugins/@local/afkd-plugin.toml",
        "plugins/@local/a/b/afkd-plugin.toml",
    ] {
        assert_eq!(
            own_plugin(shown, path, companion).map(|plugin| plugin.err()),
            Some(Some(format!(
                "{shown}/{path}: a case's own plugin is plugins/@scope/name/afkd-plugin.toml"
            ))),
            "{path}"
        );
    }
    for manifest in ["version = \"1.0.0\"\n", "shape = \"engine\"\n"] {
        assert!(
            own_plugin(shown, "plugins/@local/quiet/afkd-plugin.toml", manifest)
                .is_some_and(|plugin| plugin.is_err()),
            "{manifest}"
        );
    }
}
