//! The conformance suite's cases: how one is read from `tests/conformance/`, and the
//! verdict over what checking it found. Shared by the lang crate's runner of the
//! `check` and `fail` cases (`tests/conformance.rs`, whose doc is the format's) and the
//! system crate's runner of the `run` cases (`crates/system/tests/conformance_run.rs`),
//! which reaches the evaluator and the real shell.

// lang's, cli's and system's test programs each compile this module and use only part of it.
#![allow(
    dead_code,
    reason = "each test program that compiles this module uses only part of it"
)]

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use afkd_lang::fence::{build_tree, stand_ins, Found, Plugins, StandIn, DOC_HOME, ENTRY_FILE};
use afkd_lang::{manifest, AgentDecl, PluginShape, Severity};

/// Where the cases live, from either crate that runs them, and how a failure shows that
/// path.
pub(crate) const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../lang/tests/conformance");
pub(crate) const SHOWN_ROOT: &str = "tests/conformance";

/// claude's and codex's declarations, read from their crates' manifests: the agent kinds every
/// case is checked with.
pub(crate) fn agents() -> &'static [AgentDecl] {
    static AGENTS: LazyLock<Vec<AgentDecl>> = LazyLock::new(|| {
        [
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../claude/afkd-plugin.toml"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../codex/afkd-plugin.toml"
            )),
        ]
        .into_iter()
        .map(|text| manifest::read_agent(text).expect("a crate's agent manifest reads"))
        .collect()
    });
    &AGENTS
}

/// The topic folder of hostile inputs, which [`cases`] leaves out: the cli crate's
/// `tests/adversarial.rs` runs each as a child `afk validate` under a time and memory
/// bound, so a hang or a blow-up fails its case and not the runner.
pub(crate) const ADVERSARIAL: &str = "adversarial";

/// The language reference, whose numbered headings a case's `// spec:` line names and the
/// spec gate holds.
pub(crate) const REFERENCE: &str = include_str!("../../../docs/language/reference.md");

/// The design record, whose §22 ledger of decisions the ledger check numbers.
pub(crate) const RECORD: &str = include_str!("../../../docs/lang-design.md");
pub(crate) const PLUGINS_MD: &str = include_str!("../../../docs/plugins.md");
pub(crate) const WEB_UI_MANIFEST: &str =
    include_str!("../../../examples/plugins/@examples/web_ui/afkd-plugin.toml");

/// The plugins installed beside the docs' stand-ins, as `(install name, shape, manifest,
/// skills)`:
///
/// - `@test/kanban`, a second `kanban` leaf beside `@acme/kanban`, which also brings a
///   claiming `pr` kind, a `fast` worker kind and the `Pull_Request` handle;
/// - `@test/scribe`, a provider of workers only: its main kind `scribe` and `deep`, each
///   with its own agent and reply types, and `scribe`'s reply with the fields its
///   manifest declares;
/// - `@test/plain`, a provider that marks no main kind: its one trigger kind `check`;
/// - `@test/locker`, a provider of a withable `lock(name, ~wait, ~mode)` and an action
///   `release(name)`;
/// - `@test/chat`, a provider whose action `send` returns the `Message` handle its claiming
///   `message` kind hands a run, beside `edit` and `delete`, which take one;
/// - `@test/items`, a provider whose actions `card` and `issue` return a `Card` and an
///   `Issue` made of their `id`, `key` and `title=`, the handles a run case can hold;
/// - `@test/tracker`, a provider that declares types of its own: the enums `Priority` and
///   `State_Type` and the struct `Workspace`, with a secret field and defaulted ones, which
///   its `Issue` handle, its claiming main kind `issue`, its slots, its actions and its config
///   setting take; and optional and time types where a manifest writes a type, an `Issue?`
///   parameter and an `Issue?` result among them;
/// - `@test/linear`, a provider whose `issues` and `comments` return a list of its `Issue`
///   and `Comment` handles, and whose other actions take a handle in any parameter;
/// - `@acme/ghost`, a provider whose manifest declares nothing;
/// - `@local/notes`, `@acme/notes` and `@acme/main`, conf packs for the rules on a
///   package's name: one leaf in two scopes, and the entry package's own name;
/// - `@local/quiet`, a companion without a config schema, whose config file is read
///   for its syntax alone.
pub(crate) const TEST_PLUGINS: &[(&str, PluginShape, &str, &[&str])] = &[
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
    (
        "@test/locker",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/locker/afkd-plugin.toml"),
        &[],
    ),
    (
        "@test/chat",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/chat/afkd-plugin.toml"),
        &[],
    ),
    (
        "@test/items",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/items/afkd-plugin.toml"),
        &[],
    ),
    (
        "@test/tracker",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/tracker/afkd-plugin.toml"),
        &[],
    ),
    (
        "@test/linear",
        PluginShape::Provider,
        include_str!("conformance_plugins/@test/linear/afkd-plugin.toml"),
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

/// The zone names every case's `timezone` is judged against: a fixture standing in for
/// the host's zone database, not one. It holds the zones the cases name, and the docs'
/// common ones.
pub(crate) const TEST_ZONES: &[&str] = &[
    "America/New_York",
    "Asia/Kolkata",
    "Asia/Tokyo",
    "Europe/Lisbon",
    "Europe/Oslo",
    "UTC",
];

/// A conf pack's manifest: the header alone, as the plugin guide's are.
pub(crate) const CONF_PACK: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"conf-pack\"\n";

/// A provider's manifest that declares nothing: the header alone.
pub(crate) const EMPTY_PROVIDER: &str = "version = \"1.0.0\"\nproto = 2\nshape = \"provider\"\n";

/// A companion's manifest with no config schema: the header alone.
pub(crate) const COMPANION_WITHOUT_SCHEMA: &str =
    "version = \"1.0.0\"\nproto = 2\nshape = \"companion\"\n";

/// The file a case's own plugin's manifest is, under `plugins/@scope/name/`.
pub(crate) const MANIFEST_FILE: &str = "afkd-plugin.toml";

/// What a case expects, from its `// case:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Check,
    Fail,
    Run,
}

/// One case: where it is and is shown, its tree as `(path, text)`, what its header says,
/// and the plugins it installs for itself.
pub(crate) struct Case {
    /// The `.afk` file, or the directory.
    pub(crate) path: PathBuf,
    /// [`Case::path`] relative to the lang crate.
    pub(crate) shown: String,
    pub(crate) files: Vec<(String, String)>,
    pub(crate) kind: Kind,
    /// The sections its `// spec:` line names.
    pub(crate) spec: Vec<String>,
    /// Its `// skip:` line, as [`Header::skip`].
    pub(crate) skip: Option<(usize, String)>,
    /// Its `// zone:` line, as [`Header::zone`].
    pub(crate) zone: Option<String>,
    /// Its `// stop:` line, as [`Header::stop`].
    pub(crate) stop: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    /// Its `// refused:` line, as [`Header::refused`].
    pub(crate) refused: Option<String>,
    pub(crate) plugins: Vec<StandIn>,
}

impl Case {
    /// The case at `path`, shown as `shown`, of `files` and its entry's `header`.
    pub(crate) fn new(
        path: PathBuf,
        shown: String,
        files: Vec<(String, String)>,
        header: Header,
        plugins: Vec<StandIn>,
    ) -> Self {
        Self {
            path,
            shown,
            files,
            kind: header.kind,
            spec: header.spec,
            skip: header.skip,
            zone: header.zone,
            stop: header.stop,
            env: header.env,
            refused: header.refused,
            plugins,
        }
    }

    /// Where the tree's `path` is shown: the case file itself, or the file in its
    /// directory.
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "a case file ends in `.afk` exactly; `.AFK` is not one"
    )]
    pub(crate) fn shown_path(&self, path: &str) -> String {
        if self.shown.ends_with(".afk") {
            self.shown.clone()
        } else {
            format!("{}/{path}", self.shown)
        }
    }

    /// Where a run case's golden output is: `<name>.out` beside the case file or
    /// directory `<name>`.
    pub(crate) fn golden(&self) -> PathBuf {
        golden_of(&self.path)
    }
}

/// The golden beside the case at `path`: `x.afk` and `x/` both have `x.out`.
fn golden_of(path: &Path) -> PathBuf {
    path.with_extension("out")
}

/// What a marker part claims: the diagnostic's message, or one of its labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Error,
    Warning,
    Hint,
    Note,
}

impl Part {
    fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Hint => "hint",
            Self::Note => "note",
        }
    }
}

/// One expected diagnostic: its line, severity, a substring of its message, and
/// substrings of its labels.
#[derive(Debug)]
pub(crate) struct Marker {
    pub(crate) line: usize,
    pub(crate) severity: Severity,
    pub(crate) message: String,
    pub(crate) labels: Vec<(Part, String)>,
}

impl Marker {
    /// The marker as written, for a miss.
    pub(crate) fn written(&self) -> String {
        let mut out = format!("{}: {}", self.severity.as_str(), self.message);
        for (part, text) in &self.labels {
            let _ = write!(out, " // {}: {text}", part.as_str());
        }
        out
    }
}

/// The markers of one file's `text`, in source order, or every malformed one as
/// `(line, problem)`.
pub(crate) fn markers(text: &str) -> Result<Vec<Marker>, Vec<(usize, String)>> {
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
                        message: body.to_owned(),
                        labels: Vec::new(),
                    });
                }
                Part::Hint | Part::Note => match opened.last_mut() {
                    Some(marker) => marker.labels.push((part, body.to_owned())),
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
    if problems.is_empty() {
        Ok(found)
    } else {
        Err(problems)
    }
}

/// Where a line's marker comment starts, and its ` // `-separated parts, if it has one:
/// the first `// ` followed by a marker word.
pub(crate) fn marker_comment(source: &str) -> Option<(usize, Vec<&str>)> {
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
pub(crate) fn claims(marker: &Marker, found: &Found, line: usize) -> bool {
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

/// `found`'s `hint:` and `note:` lines as its reference §16.2 text form prints them, each
/// location included.
pub(crate) fn labels(found: &Found) -> Vec<(Part, String)> {
    let rendered = found.diagnostic.render(&found.file);
    // The headline, the source line and the carets come first.
    let mut labels: Vec<(Part, String)> = Vec::new();
    for line in rendered.lines().skip(3) {
        if let Some(text) = line.strip_prefix("  hint: ") {
            labels.push((Part::Hint, text.to_owned()));
        } else if let Some(text) = line.strip_prefix("  note: ") {
            labels.push((Part::Note, text.to_owned()));
        } else if let Some((_, text)) = labels.last_mut() {
            text.push('\n');
            text.push_str(line);
        }
    }
    labels
}

/// Every way `case` misses, each as `path:line: problem`, given what the check `found`.
/// A run case is held to its markers as a fail case is, but it may carry none, and only
/// `warning:` ones: it must build to run.
pub(crate) fn verdict(case: &Case, found: &[Found]) -> Vec<String> {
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
        if case.kind == Kind::Run {
            for marker in markers.iter().filter(|m| m.severity == Severity::Error) {
                failures.push(format!(
                    "{shown}:{}: a run case expects no error, so make it a fail case: {}",
                    marker.line,
                    marker.written()
                ));
            }
        }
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
            let _ = write!(unclaimed, " // {}: {text}", part.as_str());
        }
        failures.push(unclaimed);
    }
    failures
}

/// What a case's `misses` come to under its `// skip:` line: none, for a skipped case
/// that misses, as the spec it follows and the code differ, and one for a skipped case
/// that misses nothing, whose skip line is then stale. A case with no skip line keeps
/// its misses.
pub(crate) fn skipped(case: &Case, misses: Vec<String>) -> Vec<String> {
    match (&case.skip, misses.is_empty()) {
        (None, _) => misses,
        (Some(_), false) => Vec::new(),
        (Some((line, _)), true) => vec![format!(
            "{}:{line}: a skipped case passes: drop its skip line",
            case.shown
        )],
    }
}

/// One numbered heading of a language document: `2.3` for `### 2.3 Strings`, `2` for
/// `## 2. Lexical`, its title, and whether any non-blank line sits under it before the
/// next numbered heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Section {
    pub(crate) number: String,
    pub(crate) title: String,
    pub(crate) has_body: bool,
}

/// The numbered headings of the document `text`, in order.
pub(crate) fn spec_sections(text: &str) -> Vec<Section> {
    let heading = |line: &str| -> Option<(String, String)> {
        let rest = line
            .strip_prefix("##")?
            .trim_start_matches('#')
            .strip_prefix(' ')?;
        let (number, title) = rest.split_once(' ').unwrap_or((rest, ""));
        number
            .starts_with(|c: char| c.is_ascii_digit())
            .then(|| (number.trim_end_matches('.').to_owned(), title.to_owned()))
    };
    let mut sections: Vec<Section> = Vec::new();
    for line in text.lines() {
        match heading(line) {
            Some((number, title)) => sections.push(Section {
                number,
                title,
                has_body: false,
            }),
            None => {
                if let Some(section) = sections.last_mut() {
                    section.has_body |= !line.trim().is_empty();
                }
            }
        }
    }
    sections
}

/// The sections the reference has headings for: `2.3`, and `2` for `## 2. …`.
pub(crate) fn sections() -> BTreeSet<String> {
    spec_sections(REFERENCE)
        .into_iter()
        .map(|section| section.number)
        .collect()
}

/// What a case's header says: its kind, the sections its `// spec:` line names in
/// written order, its `// skip:` line as `(line, text after "// skip: ")`, the POSIX `TZ`
/// rule its `// zone:` line sets the daemon's zone to, the stdout line its `// stop:` line
/// winds the run's stop down at, the variables its `// env:` lines set, and its `// refused:`
/// line's text: a substring of the refusal its own plugins are expected to get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Header {
    pub(crate) kind: Kind,
    pub(crate) spec: Vec<String>,
    pub(crate) skip: Option<(usize, String)>,
    pub(crate) zone: Option<String>,
    pub(crate) stop: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) refused: Option<String>,
}

/// Whether `text`, after `// skip: `, is `<issue id>: <reason>`: a team key of ASCII
/// capital letters, `-` and a number, as in `ABC-1234`, then `: ` and a reason.
fn is_skip(text: &str) -> bool {
    text.split_once(": ").is_some_and(|(id, reason)| {
        id.split_once('-').is_some_and(|(team, number)| {
            !team.is_empty()
                && team.chars().all(|c| c.is_ascii_uppercase())
                && !number.is_empty()
                && number.chars().all(|c| c.is_ascii_digit())
        }) && !reason.trim().is_empty()
    })
}

/// The header of a case's entry `text`, after checking it, shown as `shown`.
pub(crate) fn header(shown: &str, text: &str) -> Result<Header, String> {
    let mut lines = text.lines().enumerate().peekable();
    let first = lines.next().map(|(_, line)| line);
    // A marker may follow the kind, claiming a diagnostic at line 1.
    let word = first
        .and_then(|line| line.strip_prefix("// case: "))
        .map(|rest| rest.split_once(" // ").map_or(rest, |(word, _)| word));
    let kind = match word {
        Some("check") => Kind::Check,
        Some("fail") => Kind::Fail,
        Some("run") => Kind::Run,
        Some(other) => return Err(format!("{shown}:1: unknown case kind `{other}`")),
        None => return Err(format!("{shown}:1: no `// case: check|fail|run` line")),
    };
    let mut spec = Vec::new();
    if let Some(line) = lines
        .next_if(|(_, line)| line.starts_with("// spec: "))
        .map(|(_, line)| &line["// spec: ".len()..])
    {
        let known = sections();
        for section in line.split(',').map(str::trim) {
            if !known.contains(section) {
                return Err(format!(
                    "{shown}:2: docs/language/reference.md has no section `{section}`"
                ));
            }
            spec.push(section.to_owned());
        }
    }
    let mut skip = None;
    if let Some((index, line)) = lines.next_if(|(_, line)| line.starts_with("// skip:")) {
        let text = line["// skip:".len()..].trim_start();
        if !is_skip(text) {
            return Err(format!(
                "{shown}:{}: a skip line is // skip: <issue id>: <reason>",
                index + 1
            ));
        }
        skip = Some((index + 1, text.to_owned()));
    }
    let mut zone = None;
    if let Some((index, line)) = lines.next_if(|(_, line)| line.starts_with("// zone:")) {
        let rule = line["// zone:".len()..].trim();
        if kind != Kind::Run {
            return Err(format!(
                "{shown}:{}: only a run case takes a zone line: a check reads no zone",
                index + 1
            ));
        }
        if rule.is_empty() {
            return Err(format!(
                "{shown}:{}: a zone line is // zone: <POSIX TZ rule>",
                index + 1
            ));
        }
        zone = Some(rule.to_owned());
    }
    let mut stop = None;
    if let Some((index, line)) = lines.next_if(|(_, line)| line.starts_with("// stop:")) {
        let text = line["// stop:".len()..].trim();
        if kind != Kind::Run {
            return Err(format!(
                "{shown}:{}: only a run case takes a stop line: a check runs nothing",
                index + 1
            ));
        }
        if text.is_empty() {
            return Err(format!(
                "{shown}:{}: a stop line is // stop: <a line the run writes>",
                index + 1
            ));
        }
        stop = Some(text.to_owned());
    }
    let mut env = Vec::new();
    while let Some((index, line)) = lines.next_if(|(_, line)| line.starts_with("// env: ")) {
        // The variables are the check's alone; the run reads the real environment.
        if kind == Kind::Run {
            return Err(format!(
                "{shown}:{}: a run case takes no env line: its run reads the real environment",
                index + 1
            ));
        }
        match line["// env: ".len()..].split_once('=') {
            Some((name, value)) if !name.is_empty() => {
                env.push((name.to_owned(), value.to_owned()));
            }
            _ => return Err(format!("{shown}:{}: an env line is NAME=value", index + 1)),
        }
    }
    let mut refused = None;
    if let Some((index, line)) = lines.next_if(|(_, line)| line.starts_with("// refused:")) {
        let text = line["// refused:".len()..].trim();
        if kind != Kind::Fail {
            return Err(format!(
                "{shown}:{}: only a fail case expects its own plugin refused",
                index + 1
            ));
        }
        if text.is_empty() {
            return Err(format!(
                "{shown}:{}: a refused line is // refused: <refusal text>",
                index + 1
            ));
        }
        refused = Some(text.to_owned());
    }
    Ok(Header {
        kind,
        spec,
        skip,
        zone,
        stop,
        env,
        refused,
    })
}

/// The shape a case's own manifest `text` declares on its `shape = "…"` line.
pub(crate) fn manifest_shape(text: &str) -> Option<PluginShape> {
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
pub(crate) fn own_plugin(shown: &str, path: &str, text: &str) -> Option<Result<StandIn, String>> {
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
        install: install.to_owned(),
        shape,
        manifest: text.to_owned(),
        skills: Vec::new(),
    }))
}

/// The `.afk` files under `dir`, as `(path, text)` with `/`-relative paths, sorted.
pub(crate) fn tree(
    dir: &Path,
    prefix: &str,
    files: &mut Vec<(String, String)>,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|err| format!("{}: {err}", dir.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(|err| format!("{}: {err}", dir.display()))?;
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .expect("a case has a name")
            .to_string_lossy()
            .into_owned();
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

/// One case from `path`, a file or directory in a topic folder under `root`.
pub(crate) fn case(root: &Path, path: &Path) -> Result<Case, String> {
    let relative = path
        .strip_prefix(root)
        .expect("a file under the case")
        .to_string_lossy();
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
        false if relative.ends_with(".afk") => {
            let text =
                fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
            vec![(ENTRY_FILE.to_owned(), text)]
        }
        false => return Err(format!("{shown}: a case is a `.afk` file or a directory")),
    };
    let entry = &files
        .iter()
        .find(|(path, _)| path == ENTRY_FILE)
        .expect("the case's entry file")
        .1;
    let header = if path.is_dir() {
        header(&format!("{shown}/{ENTRY_FILE}"), entry)?
    } else {
        header(&shown, entry)?
    };
    Ok(Case::new(path.to_path_buf(), shown, files, header, plugins))
}

/// Every case under `root` ([`ROOT`] but in the runners' own tests), in path order, or
/// why one could not be read, but those of the [`ADVERSARIAL`] folder. A run case's
/// golden is not a case: one with no run case beside it is reported.
pub(crate) fn cases(root: &Path) -> Vec<Result<Case, String>> {
    let sorted = |dir: &Path| -> Vec<_> {
        let mut paths: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        paths.sort();
        paths
    };
    let mut cases = Vec::new();
    for topic in sorted(root) {
        if topic.file_name().is_some_and(|name| name == ADVERSARIAL) {
            continue;
        }
        if !topic.is_dir() {
            let name = topic
                .file_name()
                .expect("a topic has a name")
                .to_string_lossy();
            cases.push(Err(format!(
                "{SHOWN_ROOT}/{name}: every case sits in a topic folder"
            )));
            continue;
        }
        let (goldens, entries): (Vec<_>, Vec<_>) = sorted(&topic)
            .into_iter()
            .partition(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "out"));
        let read: Vec<_> = entries.iter().map(|path| case(root, path)).collect();
        for golden in goldens {
            let beside = entries
                .iter()
                .zip(&read)
                .find(|(path, _)| golden_of(path) == golden);
            let problem = match beside {
                None => "a golden with no case beside it",
                Some((_, Ok(case))) if case.kind != Kind::Run => {
                    "a golden beside a case that does not run: only a run case has one"
                }
                Some(_) => continue,
            };
            let relative = golden
                .strip_prefix(root)
                .expect("a golden under the root")
                .to_string_lossy();
            cases.push(Err(format!("{SHOWN_ROOT}/{relative}: {problem}")));
        }
        cases.extend(read);
    }
    cases
}

/// The plugins every case sees: the docs' stand-ins and [`TEST_PLUGINS`].
pub(crate) fn shared() -> Vec<StandIn> {
    let mut stand_ins =
        stand_ins(PLUGINS_MD, WEB_UI_MANIFEST).unwrap_or_else(|err| panic!("{err}"));
    stand_ins.extend(
        TEST_PLUGINS
            .iter()
            .map(|&(install, shape, manifest, skills)| StandIn {
                install: install.to_owned(),
                shape,
                manifest: manifest.to_owned(),
                skills: skills.iter().map(ToString::to_string).collect(),
            }),
    );
    stand_ins
}

/// The plugins a case sees: the `shared` ones and its `own`, each of which replaces a
/// shared one of its name.
pub(crate) fn merged(shared: &[StandIn], own: &[StandIn]) -> Vec<StandIn> {
    shared
        .iter()
        .filter(|plugin| !own.iter().any(|mine| mine.install == plugin.install))
        .chain(own)
        .cloned()
        .collect()
}

/// The [`merged`] plugins installed, or why one of them does not read, under a host whose
/// zone database holds [`TEST_ZONES`].
pub(crate) fn installed(shared: &[StandIn], own: &[StandIn]) -> Result<Plugins, String> {
    Plugins::new(&merged(shared, own), agents()).map(|plugins| plugins.with_time_zones(TEST_ZONES))
}

/// Checks `case` with `plugins` installed, under its environment: `HOME` is
/// [`DOC_HOME`] unless an `// env:` line sets it.
pub(crate) fn check_case(case: &Case, plugins: &Plugins) -> Vec<Found> {
    let env = |name: &str| {
        case.env
            .iter()
            .find(|(set, _)| set == name)
            .map(|(_, value)| value.clone())
            .or_else(|| (name == "HOME").then(|| DOC_HOME.to_owned()))
    };
    // A check reads no zone: only a run case has one, and `build_tree` is handed none.
    build_tree(&case.files, plugins, &env, None).0
}
