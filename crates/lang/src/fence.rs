//! Checking one code block of the docs, as the manuals test and the site's checker both
//! do: the [`Shape`] a block declares in its `<!-- validate: … -->` line, the [`Frame`] a
//! partial block is checked inside, the stand-in plugins, and the check itself, with every
//! diagnostic mapped back into the block's text. It runs the language pipeline over files
//! held in memory, so it runs in a browser, and is a subset of `afk validate`: lowering
//! and the app's wiring checks are not run. [`check`] and [`build_tree`] evaluate the
//! config as a machine's load does; [`check_types`] only types a tree, and runs and
//! evaluates none of it. [`answer_check`] and [`answer_tokenize`] are the JSON protocol
//! the site's checker module speaks, kept here so it is tested natively.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value as Json};

use crate::agent::AgentDecl;
use crate::check::{check as check_program, CheckOptions};
use crate::consts::Zone;
use crate::diag::{Diagnostic, Lint, Severity, SourceFile, Span};
use crate::highlight::highlight;
use crate::ir::{self, build};
use crate::needless_return::needless_return_findings;
use crate::package::{
    load_from, settle, FileDiagnostic, FileId, LoadOptions, Program, Tests, Tree,
};
#[cfg(any(test, feature = "testutil"))]
use crate::printer::{self, FormatError};
use crate::resolve::{resolve, Evaluation, ResolveOptions};
use crate::schema::Schemas;
use crate::unused::{unused_declaration_findings, unused_import_findings};

#[cfg(any(test, feature = "testutil"))]
pub use scan::{define_before_use, DefineBeforeUse};
pub use scan::{frame_definitions, frame_imports};
pub use stand_in::{doc_example, stand_ins, Plugins, StandIn};

mod scan;
mod stand_in;

/// The entry file of a config tree (reference §12.2): where a complete, `decl` or `steps`
/// block is checked, and the `file` path that opens a package tree.
pub const ENTRY_FILE: &str = "daemon.afk";

/// The companion whose config file a `companion` block is: the repo's example plugin.
pub const COMPANION: &str = "@examples/web_ui";

/// What `env.get("HOME")` reads in a check. Every other name is unset, as on a reader's
/// machine, except the [`DOC_SECRETS`], which a machine that runs the examples sets.
pub const DOC_HOME: &str = "/home/you";

/// The secrets the docs' examples read at load, sorted. An example fails the load when a
/// secret it reads is unset, so a check sets each to [`DOC_SECRET`], as the machine that runs
/// the example does.
pub const DOC_SECRETS: &[&str] = &[
    "AFKD_PASSWORD",
    "DEPLOY_HOOK_SECRET",
    "DESK_TOKEN",
    "GH_TOKEN",
    "KANBAN_API_KEY",
    "KANBAN_TOKEN",
    "PUBLISH_SECRET",
    "PUSH_HOOK_SECRET",
    "REBUILD_HOOK_SECRET",
    "TELEGRAM_BOT_TOKEN",
    "TRELLO_API_KEY",
    "TRELLO_TOKEN",
    "TRIAGE_HOOK_SECRET",
];

/// What each of the [`DOC_SECRETS`] reads in a check: 32 characters, the length a webhook
/// secret needs to load without a warning.
pub const DOC_SECRET: &str = "0123456789abcdef0123456789abcdef";

/// What `os.hostname()` gives a proc a constant calls at load in a check, so a doc, the
/// site's checker and a conformance case load the same values on every machine.
pub const DOC_HOSTNAME: &str = "afkd-docs";

/// The text before a `steps` block in its frame: a service in the built-in jail
/// `unconfined`, whose `on_run` slot the block's statements are. The blank line after the
/// jail is the printer's, so the formatter's strip of this text matches what it prints.
const STEPS_OPEN: &str =
    "doc :: service(manual) {\n  jail unconfined\n\n  on_run proc(run: afkd.Run) {\n";

/// The text after a `steps` block in its frame.
const STEPS_CLOSE: &str = "\n  }\n}\n";

/// The indent the printer gives a `steps` block's statements in the frame's slot.
#[cfg(any(test, feature = "testutil"))]
const STEPS_INDENT: &str = "    ";

/// The directory under the config root that holds installed plugins.
pub(crate) const PLUGINS_DIR: &str = "plugins";

/// Where a `companion` block is checked: the [`COMPANION`]'s config file (reference §13.9).
#[must_use]
pub fn companion_path() -> String {
    format!("{PLUGINS_DIR}/{COMPANION}.afk")
}

/// What a doc block holds. A block with no directive is [`Shape::Complete`]: the default
/// is "this is a file a reader can copy".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    /// A whole entry file, checked exactly as written.
    Complete,
    /// Top-level declarations, as the spec's own examples are.
    Decl,
    /// The statements of one slot, without the service around them.
    Steps,
    /// One file of a package tree, at the path its directive names.
    File,
    /// A companion plugin's config file (reference §13.9).
    Companion,
}

impl Shape {
    /// Every shape, including the unspellable [`Shape::Complete`].
    pub const ALL: &'static [Self] = &[
        Self::Complete,
        Self::Decl,
        Self::Steps,
        Self::File,
        Self::Companion,
    ];

    /// Every shape a directive can name, in the order the doc table lists them. The
    /// spellings double as the "known:" list in the unknown-directive message.
    pub const NAMED: &'static [(&'static str, Self)] = &[
        ("decl", Self::Decl),
        ("steps", Self::Steps),
        ("file", Self::File),
        ("companion", Self::Companion),
    ];

    /// The shape a directive word names, or `None` for a word that is not one — which
    /// every caller turns into a hard failure, so the vocabulary cannot be extended by
    /// typo.
    #[cfg(any(test, feature = "testutil"))]
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Self::NAMED
            .iter()
            .find(|(name, _)| *name == word)
            .map(|(_, shape)| *shape)
    }

    /// The shape's word: its directive's, and `complete` for the one no directive names.
    #[must_use]
    pub fn name(self) -> &'static str {
        Self::NAMED
            .iter()
            .find(|(_, shape)| *shape == self)
            .map_or("complete", |(name, _)| name)
    }
}

/// Why `path` cannot name a file of a package tree, or `None` when it can: it must be
/// relative to the config directory, stay inside it, and end in `.afk` (reference §1.1).
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a package file ends in `.afk` exactly; `.AFK` is not one"
)]
pub fn tree_path_fault(path: &str) -> Option<&'static str> {
    if path.starts_with('/') {
        Some("it is absolute")
    } else if !path.ends_with(".afk") {
        Some("it does not end in `.afk`")
    } else if path.split('/').any(|segment| segment == "..") {
        Some("it climbs out with `..`")
    } else if path.split('/').any(str::is_empty) {
        Some("it has an empty segment")
    } else {
        None
    }
}

/// The exact text a block of one shape is checked as, and where the block sits in it. A
/// `decl` block follows the frame's imports and the definitions it references, and a
/// `steps` block sits in the `on_run` slot of a service in the built-in jail `unconfined`;
/// every frame line is its own line, so a one-line block never fails for a `;` the frame
/// caused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    /// The text checked.
    pub text: String,
    /// Where the block's text starts in [`Frame::text`].
    offset: usize,
    /// How many bytes of the block sit there: all of it but its trailing newlines.
    len: usize,
}

impl Frame {
    /// The frame for `block` of `shape`, whose imports bring the agent packages of `agents`.
    /// A `steps` block's service runs in the built-in jail `unconfined`.
    #[must_use]
    pub fn new(shape: Shape, block: &str, agents: &'static [AgentDecl]) -> Self {
        let body = block.trim_end_matches('\n');
        let defs = || match (
            frame_imports(block, agents),
            frame_definitions(block, agents),
        ) {
            (imports, defs) if defs.is_empty() => format!("{imports}\n"),
            (imports, defs) => format!("{imports}\n{defs}\n"),
        };
        let (before, after) = match shape {
            Shape::Complete | Shape::File | Shape::Companion => {
                let mut text = block.to_owned();
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                return Self {
                    text,
                    offset: 0,
                    len: body.len(),
                };
            }
            Shape::Decl => (defs(), "\n"),
            Shape::Steps => (format!("{}{STEPS_OPEN}", defs()), STEPS_CLOSE),
        };
        Self {
            text: format!("{before}{body}{after}"),
            offset: before.len(),
            len: body.len(),
        }
    }

    /// Whether `span` of the frame's text lies in the block.
    fn holds(&self, span: Span) -> bool {
        self.offset <= span.start && span.end <= self.offset + self.len
    }

    /// `span` of the frame's text as a span of the block's: an end before the block
    /// clamps to its start, one after it to its end.
    #[must_use]
    pub fn to_block(&self, span: Span) -> Span {
        let at = |offset: usize| offset.saturating_sub(self.offset).min(self.len);
        Span::new(at(span.start), at(span.end))
    }

    /// `diagnostic`, about the frame's text, as one about the block's. A label or a
    /// `(daemon.afk:LINE)` pointing at a frame line outside the block loses its location
    /// rather than naming a line the reader never sees.
    #[must_use]
    pub fn diagnostic(&self, diagnostic: &Diagnostic) -> Diagnostic {
        let mut mapped = diagnostic.clone();
        mapped.span = self.to_block(diagnostic.span);
        for label in &mut mapped.labels {
            label.at = label
                .at
                .filter(|at| self.holds(*at))
                .map(|at| self.to_block(at));
            label.message = self.relocate(&label.message);
        }
        mapped
    }

    /// `message` with each ` (daemon.afk:LINE)` in it moved to the block's lines.
    fn relocate(&self, message: &str) -> String {
        let open = format!(" ({ENTRY_FILE}:");
        let before = self.text[..self.offset].matches('\n').count();
        let lines = self.text[self.offset..self.offset + self.len]
            .matches('\n')
            .count()
            + 1;
        let mut out = String::new();
        let mut rest = message;
        while let Some(at) = rest.find(&open) {
            let tail = &rest[at + open.len()..];
            let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
            let line = tail[..digits].parse::<usize>().ok();
            out.push_str(&rest[..at]);
            if let (Some(line), Some(after)) = (line, tail[digits..].strip_prefix(')')) {
                if (before + 1..=before + lines).contains(&line) {
                    let _ = write!(out, "{open}{})", line - before);
                }
                rest = after;
            } else {
                out.push_str(&open);
                rest = tail;
            }
        }
        out.push_str(rest);
        out
    }
}

/// `block` of `shape` in `afk fmt`'s style, only the block's own lines handed back, in a load
/// that knows the agent kinds `agents`. A `decl` block is formatted alone, since the printer
/// only parses and its import hoisting would interleave the frame's definitions. A `steps`
/// block is formatted in its slot, indented first so a `$` line's continuation comes back as
/// written. A blank block is `Ok("")`; a syntax error is [`FormatError::Syntax`], spanned in
/// the framed text.
///
/// # Errors
///
/// Returns [`FormatError::Syntax`], spanned in the framed text, when the block does not parse, and
/// [`FormatError::Unsound`] when the printed text fails the check that guards the printer.
#[cfg(any(test, feature = "testutil"))]
pub fn format_block(
    shape: Shape,
    block: &str,
    agents: &'static [AgentDecl],
) -> Result<String, FormatError> {
    match shape {
        Shape::Complete | Shape::Decl | Shape::File => printer::format(block, agents),
        Shape::Companion => printer::format_settings(block, agents),
        Shape::Steps => format_steps(block, agents),
    }
}

/// [`format_block`] for a `steps` block.
#[cfg(any(test, feature = "testutil"))]
fn format_steps(block: &str, agents: &'static [AgentDecl]) -> Result<String, FormatError> {
    if block.trim().is_empty() {
        return Ok(String::new());
    }
    let indented: Vec<String> = block
        .trim_end_matches('\n')
        .lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{STEPS_INDENT}{line}")
            }
        })
        .collect();
    let framed = format!("{STEPS_OPEN}{}{STEPS_CLOSE}", indented.join("\n"));
    let printed = printer::format(&framed, agents)?;
    let outside =
        || FormatError::Unsound("does not keep the block inside the steps frame".to_owned());
    let slot = printed
        .strip_prefix(STEPS_OPEN)
        .and_then(|rest| rest.strip_suffix(STEPS_CLOSE))
        .ok_or_else(outside)?;
    let mut out = String::new();
    for line in slot.lines() {
        if !line.is_empty() {
            out.push_str(line.strip_prefix(STEPS_INDENT).ok_or_else(outside)?);
        }
        out.push('\n');
    }
    Ok(out)
}

/// What [`check`] checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// One block of any shape but [`Shape::File`]; a lone `file` block is the entry file.
    Block {
        /// Its shape.
        shape: Shape,
        /// Its text.
        source: String,
    },
    /// The `file` blocks of one package tree, as `(path, text)`: each path relative to
    /// the config root, the entry file among them.
    Tree(Vec<(String, String)>),
}

/// One diagnostic of a [`check`], and the file its span points into: the block, or for a
/// tree the file it is about.
#[derive(Debug, Clone)]
pub struct Found {
    /// The block's path and text, or the tree file's: one source shared by every finding
    /// of that file.
    pub file: Arc<SourceFile>,
    /// The diagnostic, its span in [`Found::file`]'s text.
    pub diagnostic: Diagnostic,
}

impl Found {
    /// The §18.1 JSON object, with the span's `start` and `end` byte offsets beside it.
    ///
    /// # Panics
    ///
    /// Panics if the text [`Diagnostic::to_json`] writes is not JSON, a bug in that writer.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let mut object: Json =
            serde_json::from_str(&self.diagnostic.to_json(&self.file)).expect("§18.1 JSON");
        object["start"] = json!(self.diagnostic.span.start);
        object["end"] = json!(self.diagnostic.span.end);
        object
    }
}

/// Checks `input` against `plugins`, as `afk validate` would with them installed (up to
/// what this crate holds; see the module doc): every error and warning, in order of file
/// and then position. `env.get("HOME")` reads [`DOC_HOME`], each of the [`DOC_SECRETS`]
/// reads [`DOC_SECRET`], and every other name is unset. An import of the block that nothing
/// in it names is an `unused-import` warning, as a value never used is an `unused-value`
/// one; the imports a frame adds around a block are not the reader's and are never reported.
#[must_use]
pub fn check(input: &Input, plugins: &Plugins) -> Vec<Found> {
    let (shape, source) = match input {
        Input::Tree(files) => return build_tree(files, plugins, &doc_env, NO_ZONE).0,
        Input::Block { shape, source } => (*shape, source.as_str()),
    };
    let (path, files, frame) = match shape {
        Shape::Complete | Shape::Decl | Shape::Steps | Shape::File => {
            let frame = Frame::new(shape, source, plugins.agents());
            let files = BTreeMap::from([(ENTRY_FILE.to_owned(), frame.text.clone())]);
            (ENTRY_FILE.to_owned(), files, frame)
        }
        Shape::Companion => {
            let path = companion_path();
            let files = BTreeMap::from([
                (ENTRY_FILE.to_owned(), String::new()),
                (path.clone(), source.to_owned()),
            ]);
            (path, files, Frame::new(shape, source, plugins.agents()))
        }
    };
    let (program, diagnostics, _, _) = run(
        &files,
        plugins,
        &doc_env,
        NO_ZONE,
        false,
        Evaluation::Load,
        Tests::Skip,
    );
    let block = Arc::new(SourceFile::new(path.as_str(), source));
    let mut found: Vec<Found> = diagnostics
        .iter()
        // The frame's own `run` is no parameter of the block's, which may never read it,
        // and the frame's own imports are not the reader's.
        .filter(|d| {
            let in_block = program.source(d.file).path() == path;
            match d.diagnostic.lint {
                Some(Lint::UnusedParameter) => !in_block || frame.holds(d.diagnostic.span),
                Some(Lint::UnusedImport) => in_block && frame.holds(d.diagnostic.span),
                _ => true,
            }
        })
        .map(|d| {
            // Only the block is the reader's: a diagnostic in a file the frame alone holds
            // points at the block's start.
            let diagnostic = if program.source(d.file).path() == path {
                frame.diagnostic(&d.diagnostic)
            } else {
                outside(&d.diagnostic)
            };
            Found {
                file: Arc::clone(&block),
                diagnostic,
            }
        })
        .collect();
    found.sort_by_key(|f| f.diagnostic.span.start);
    found
}

/// `diagnostic`, about a file the reader never sees, at the start of the block.
fn outside(diagnostic: &Diagnostic) -> Diagnostic {
    let mut mapped = diagnostic.clone();
    mapped.span = Span::default();
    for label in &mut mapped.labels {
        label.at = None;
    }
    mapped
}

/// What a [`check`] reads from the environment, the docs' check environment: [`DOC_HOME`] for
/// `HOME`, [`DOC_SECRET`] for each of the [`DOC_SECRETS`], and every other name unset. A load
/// of a shipped example reads it too, so the example loads the same on every machine.
#[must_use]
pub fn doc_env(name: &str) -> Option<String> {
    if name == "HOME" {
        Some(DOC_HOME.to_owned())
    } else {
        DOC_SECRETS.contains(&name).then(|| DOC_SECRET.to_owned())
    }
}

/// What a [`check`] gives for the machine's name: [`DOC_HOSTNAME`].
fn doc_hostname() -> String {
    DOC_HOSTNAME.to_owned()
}

/// The zone a [`check`] reads: none. It is the wasm stand-in: the site's checker has no zone
/// database, so a call at load that reads the zone, `time.format`, `weekday` or `parse`,
/// gives no value there, as `re`'s does in the wasm build, and a time made at load has no
/// text. `time.to_unix`, `from_unix` and `add` still compute.
const NO_ZONE: Option<&dyn Zone> = None;

/// Checks a package tree as [`check`] does, reading the environment from `env` and the
/// `time` calculators' zone from `zone`: each diagnostic against the file it is about.
/// Hands back the tree's IR beside the diagnostics when it built: when no error was found.
/// Every IR path is relative to the tree's root, as `files` names it. An import that nothing
/// in its own file names is an `unused-import` warning among the diagnostics, in the file
/// that holds it.
pub fn build_tree(
    files: &[(String, String)],
    plugins: &Plugins,
    env: &dyn Fn(&str) -> Option<String>,
    zone: Option<&dyn Zone>,
) -> (Vec<Found>, Option<ir::Program>) {
    let files: BTreeMap<String, String> = files.iter().cloned().collect();
    let (program, diagnostics, built, _) = run(
        &files,
        plugins,
        env,
        zone,
        false,
        Evaluation::Load,
        Tests::Skip,
    );
    (tree_found(&program, diagnostics), built)
}

/// Checks a package tree's types as [`build_tree`] does, while running and evaluating none
/// of it: no constant, setting value or default is computed, no proc or
/// std function is called, `env.get` and `os.hostname` included, no `fail(…)` fallback
/// runs and nothing is built. Every error that needs no value is reported, each against
/// the file it is about; one only a value can show is left to the machine that loads the
/// config. Every name is unset in the environment the options are handed, which is never
/// read. An import nothing in its file names is an `unused-import` warning, as in
/// [`build_tree`].
///
/// It is for a server that checks other people's configurations, app.afkd.sh, which must
/// never run their code.
#[must_use]
pub fn check_types(files: &[(String, String)], plugins: &Plugins) -> Vec<Found> {
    let files: BTreeMap<String, String> = files.iter().cloned().collect();
    let (program, diagnostics, _, _) = run(
        &files,
        plugins,
        &|_| None,
        NO_ZONE,
        false,
        Evaluation::TypesOnly,
        Tests::Skip,
    );
    tree_found(&program, diagnostics)
}

/// `diagnostics` of `program`, each against the file it is about.
fn tree_found(program: &Program, diagnostics: Vec<FileDiagnostic>) -> Vec<Found> {
    let mut shared: BTreeMap<FileId, Arc<SourceFile>> = BTreeMap::new();
    diagnostics
        .into_iter()
        .map(|d| {
            let file = shared
                .entry(d.file)
                .or_insert_with(|| Arc::new(program.source(d.file).clone()));
            Found {
                file: Arc::clone(file),
                diagnostic: d.diagnostic,
            }
        })
        .collect()
}

/// Loads, resolves and checks the tree `files` with `plugins` installed and `env` the
/// environment and `zone` the zone of the `time` calculators, and builds it when that is
/// clean, as `afk validate` does: the program, every diagnostic, ordered by file, then by
/// where it starts, the `unused-import` findings of a tree with no error among them, the IR
/// when it built, and the `unused-declaration` and `needless-return` findings of such a tree,
/// which only `afk lint` reads. `by_hand` loads the entry
/// file as `afkd FILE` runs it (reference §18). Under [`Evaluation::TypesOnly`] nothing is
/// evaluated and nothing is built. `tests` says what the load does with test files and test
/// blocks (§3.8).
pub(crate) fn run(
    files: &BTreeMap<String, String>,
    plugins: &Plugins,
    env: &dyn Fn(&str) -> Option<String>,
    zone: Option<&dyn Zone>,
    by_hand: bool,
    evaluation: Evaluation,
    tests: Tests<'_>,
) -> (
    Program,
    Vec<FileDiagnostic>,
    Option<ir::Program>,
    Vec<FileDiagnostic>,
) {
    let installed = plugins.installed();
    let program = load_from(
        Tree::Memory(files),
        Path::new(ENTRY_FILE),
        &LoadOptions {
            installed,
            by_hand,
            agents: plugins.agents(),
            tests,
        },
    );
    let resolved = resolve(
        &program,
        &ResolveOptions {
            installed,
            schemas: plugins,
            env,
            hostname: &doc_hostname,
            zone,
            evaluation,
            tests,
        },
    );
    let opts = CheckOptions {
        installed,
        schemas: plugins,
        env,
        evaluation,
    };
    let checked = check_program(&program, &resolved, &opts);
    let mut diagnostics: Vec<FileDiagnostic> = program
        .diagnostics
        .iter()
        .chain(&resolved.diagnostics)
        .chain(&checked.diagnostics)
        .cloned()
        .collect();
    let clean = !diagnostics
        .iter()
        .any(|d| d.diagnostic.severity == Severity::Error);
    let unused = if clean {
        // An unused import is the checker's, as an unused value is; an unused declaration
        // is lint's alone.
        diagnostics.extend(unused_import_findings(&program, &resolved));
        let mut found = unused_declaration_findings(&program, &resolved);
        found.extend(needless_return_findings(&program));
        settle(&mut found);
        found
    } else {
        Vec::new()
    };
    let mut built = None;
    if clean && evaluation.computes() {
        match build(&program, &resolved, &checked, &opts) {
            Ok(ir) => built = Some(ir),
            Err(errors) => diagnostics.extend(errors),
        }
    }
    diagnostics.sort_by_key(|d| (d.file, d.diagnostic.span.start));
    (program, diagnostics, built, unused)
}

/// Answers one check request, the JSON the site's checker module takes:
/// `{"shape": "steps", "source": "…"}` for one block (`shape` a [`Shape::name`]), or
/// `{"shape": "file", "files": [{"path": "daemon.afk", "source": "…"}, …]}` for a package
/// tree, entry file first. The answer is `{"diagnostics": [ … ]}`, each one
/// [`Found::to_json`], or `{"error": "…"}` for a request that is not one.
pub fn answer_check(request: &str, plugins: &Plugins) -> String {
    let answer = match check_request(request) {
        Ok(input) => {
            let found: Vec<Json> = check(&input, plugins).iter().map(Found::to_json).collect();
            json!({ "diagnostics": found })
        }
        Err(error) => json!({ "error": error }),
    };
    answer.to_string()
}

/// The [`Input`] a check request asks for, or why it is not one.
fn check_request(request: &str) -> Result<Input, String> {
    let request: Json =
        serde_json::from_str(request).map_err(|err| format!("the request is not JSON: {err}"))?;
    let word = request["shape"]
        .as_str()
        .ok_or("the request names no `shape`")?;
    let shape = Shape::ALL
        .iter()
        .copied()
        .find(|shape| shape.name() == word)
        .ok_or_else(|| {
            let known: Vec<&str> = Shape::ALL.iter().map(|shape| shape.name()).collect();
            format!("unknown shape `{word}`; known: {}", known.join(", "))
        })?;
    let files = &request["files"];
    if shape != Shape::File {
        if !files.is_null() {
            return Err(format!(
                "a `{word}` block is one `source`; only a `file` tree has `files`"
            ));
        }
        let source = request["source"]
            .as_str()
            .ok_or_else(|| format!("a `{word}` block needs its `source`, a string"))?;
        return Ok(Input::Block {
            shape,
            source: source.to_owned(),
        });
    }
    let files = files
        .as_array()
        .ok_or("a `file` tree needs `files`, an array of `{path, source}`")?;
    let mut tree: Vec<(String, String)> = Vec::new();
    for file in files {
        let (Some(path), Some(source)) = (file["path"].as_str(), file["source"].as_str()) else {
            return Err("each of `files` is `{path, source}`, both strings".to_owned());
        };
        if let Some(why) = tree_path_fault(path) {
            return Err(format!("`{path}` is not a path in the config tree ({why})"));
        }
        if tree.iter().any(|(seen, _)| seen == path) {
            return Err(format!("`{path}` is in the tree twice"));
        }
        tree.push((path.to_owned(), source.to_owned()));
    }
    match tree.first() {
        Some((path, _)) if path == ENTRY_FILE => Ok(Input::Tree(tree)),
        _ => Err(format!(
            "a tree's first file is its entry file, `{ENTRY_FILE}`"
        )),
    }
}

/// Answers one tokenize request, `{"source": "…"}`, with every piece of the source and
/// the role the site paints it in, `{"tokens": [{"start": 0, "end": 3, "role":
/// "identity"}, …]}`: byte offsets, in order, covering the whole source. A request that is
/// not one is answered `{"error": "…"}`.
#[must_use]
pub fn answer_tokenize(request: &str) -> String {
    let request: Result<Json, String> =
        serde_json::from_str(request).map_err(|err| format!("the request is not JSON: {err}"));
    let answer = match request.and_then(|request| {
        request["source"]
            .as_str()
            .map(highlight)
            .ok_or_else(|| "the request needs its `source`, a string".to_owned())
    }) {
        Ok(pieces) => {
            let tokens: Vec<Json> = pieces
                .iter()
                .map(|(span, role)| {
                    json!({ "start": span.start, "end": span.end, "role": role.as_str() })
                })
                .collect();
            json!({ "tokens": tokens })
        }
        Err(error) => json!({ "error": error }),
    };
    answer.to_string()
}
