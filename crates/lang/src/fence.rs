//!
//! A doc fence declares its [`Shape`] in-band, by a `<!-- validate: … -->` line above it
//! (the manuals test reads the directives; `docs/configuration.md` documents them). A
//! complete block is a whole `daemon.afkd`, its std imports included; a `decl` block is
//! top-level declarations and a `steps` block the statements of one slot, each checked
//! inside a [`Frame`] that brings the std imports and the definitions it refers to; `file PATH` blocks form one package tree; a `companion`
//! block is the [`COMPANION`]'s config file; a `top` block is the client's `top.afkd`.
//!
//! [`check`] runs the language's own pipeline over a block (load, resolve, check, and
//! build when that is clean) with every file held in memory ([`Tree::Memory`]), so it
//! touches no file system and runs in a browser. It is a subset of `afkd validate`:
//! afkd-config's lowering, the app's wiring checks and the `keys` of a `top.afkd` are
//! not in this crate, so a block they would refuse can check clean here. Every block the
//! docs ship validates, so for those the two agree, and the manuals test holds that.

mod scan;
mod stand_in;

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value as Json};

use crate::check::{check as check_program, CheckOptions};
use crate::diag::{Diagnostic, Severity, SourceFile, Span};
use crate::highlight::highlight;
use crate::ir::{self, build};
use crate::package::{load_from, FileDiagnostic, LoadOptions, Program, SettingsFile, Tree};
use crate::parser::parse_settings;
use crate::printer::{self, FormatError};
use crate::resolve::{resolve, ResolveOptions};
use crate::schema::{check_top, top_settings};

pub use scan::{define_before_use, frame_definitions, frame_imports, DefineBeforeUse};
pub use stand_in::{doc_example, stand_ins, Plugins, StandIn};

/// The entry file of a config tree (lang-v2 §3.2): where a complete, `decl` or `steps`
/// block is checked, and the `file` path that opens a package tree.
pub const ENTRY_FILE: &str = "daemon.afkd";

/// The client file a `top` block is (lang-v2 §17.2).
pub const TOP_FILE: &str = "top.afkd";

/// The companion whose config file a `companion` block is: the repo's example plugin.
pub const COMPANION: &str = "@examples/web_ui";

/// What a `top` block's `env.get(name)` reads, every name: a doc never needs a real secret.
pub const PLACEHOLDER: &str = "REPLACE_ME";

/// What `env.get("HOME")` reads in a check; every other name is unset, as on a reader's machine.
pub const DOC_HOME: &str = "/home/you";

/// The text before a `steps` block in its frame: a service whose `on_run(run)` slot the
/// block's statements are.
const STEPS_OPEN: &str = "doc :: service(manual) {\n  on_run(run: core.Run) {\n";

/// The text after a `steps` block in its frame.
const STEPS_CLOSE: &str = "\n  }\n}\n";

/// The indent the printer gives a `steps` block's statements in the frame's slot.
const STEPS_INDENT: &str = "    ";

/// The directory under the config root that holds installed plugins.
const PLUGINS_DIR: &str = "plugins";

/// Where a `companion` block is checked: the [`COMPANION`]'s config file (lang-v2 §16.4).
pub fn companion_path() -> String {
    format!("{PLUGINS_DIR}/{COMPANION}.afkd")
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
    /// A companion plugin's config file (lang-v2 §16.4).
    Companion,
    /// The client file `top.afkd` (lang-v2 §17.2).
    Top,
}

impl Shape {
    /// Every shape, including the unspellable [`Shape::Complete`].
    pub const ALL: &'static [Shape] = &[
        Shape::Complete,
        Shape::Decl,
        Shape::Steps,
        Shape::File,
        Shape::Companion,
        Shape::Top,
    ];

    /// Every shape a directive can name, in the order the doc table lists them. The
    /// spellings double as the "known:" list in the unknown-directive message.
    pub const NAMED: &'static [(&'static str, Shape)] = &[
        ("decl", Shape::Decl),
        ("steps", Shape::Steps),
        ("file", Shape::File),
        ("companion", Shape::Companion),
        ("top", Shape::Top),
    ];

    /// The shape a directive word names, or `None` for a word that is not one — which
    /// every caller turns into a hard failure, so the vocabulary cannot be extended by
    /// typo.
    pub fn parse(word: &str) -> Option<Shape> {
        Self::NAMED
            .iter()
            .find(|(name, _)| *name == word)
            .map(|(_, shape)| *shape)
    }

    /// The shape's word: its directive's, and `complete` for the one no directive names.
    pub fn name(self) -> &'static str {
        Self::NAMED
            .iter()
            .find(|(_, shape)| *shape == self)
            .map_or("complete", |(name, _)| name)
    }
}

/// Why `path` cannot name a file of a package tree, or `None` when it can: it must be
/// relative to the config directory, stay inside it, and end in `.afkd` (lang-v2 §2.1).
pub fn tree_path_fault(path: &str) -> Option<&'static str> {
    if path.starts_with('/') {
        Some("it is absolute")
    } else if !path.ends_with(".afkd") {
        Some("it does not end in `.afkd`")
    } else if path.split('/').any(|segment| segment == "..") {
        Some("it climbs out with `..`")
    } else if path.split('/').any(str::is_empty) {
        Some("it has an empty segment")
    } else {
        None
    }
}

/// The exact text a block of one shape is checked as, and where the block sits in it.
///
/// A complete block is its own text; a `decl` block follows the [`frame_imports`] and the
/// [`frame_definitions`] it references, and a `steps` block sits in the `on_run(run)` slot
/// of a service after them. Every frame line sits on its own line, so a one-line block never ends up sharing
/// a line with one — which the parser would reject for a missing `;`, a failure about the
/// frame rather than about the block. A `file`, `companion` or `top` block is a whole
/// file, so it is its own text too.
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
    /// The frame for `block` of `shape`.
    pub fn new(shape: Shape, block: &str) -> Self {
        let body = block.trim_end_matches('\n');
        let defs = || match (frame_imports(block), frame_definitions(block)) {
            (imports, defs) if defs.is_empty() => format!("{imports}\n"),
            (imports, defs) => format!("{imports}\n{defs}\n"),
        };
        let (before, after) = match shape {
            Shape::Complete | Shape::File | Shape::Companion | Shape::Top => {
                let mut text = block.to_string();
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
    pub fn to_block(&self, span: Span) -> Span {
        let at = |offset: usize| offset.saturating_sub(self.offset).min(self.len);
        Span::new(at(span.start), at(span.end))
    }

    /// `diagnostic`, about the frame's text, as one about the block's: its span mapped by
    /// [`Frame::to_block`], and a label pointing outside the block, at a definition the
    /// frame brought, without its location rather than naming a line the reader never sees.
    /// The same goes for a `(daemon.afkd:LINE)` the resolver wrote into a label's text
    /// (a did-you-mean names where its candidate is declared): a frame line in the block
    /// becomes the block's, and one outside it is dropped.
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

    /// `message` with each ` (daemon.afkd:LINE)` in it moved to the block's lines.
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
            match (line, tail[digits..].strip_prefix(')')) {
                (Some(line), Some(after)) => {
                    if (before + 1..=before + lines).contains(&line) {
                        out.push_str(&format!("{open}{})", line - before));
                    }
                    rest = after;
                }
                _ => {
                    out.push_str(&open);
                    rest = tail;
                }
            }
        }
        out.push_str(rest);
        out
    }
}

/// `block` of `shape` in `afkd fmt`'s style: what the printer makes of it inside the frame
/// it is formatted in, with only the block's own lines handed back.
///
/// A complete, `decl` or `file` block is formatted as a package file, and a `companion` or
/// `top` block as a settings file, as `afkd fmt` formats the file each one is. A `decl`
/// block is formatted alone, without the [`frame_definitions`] [`Frame`] brings: the printer
/// only parses, so they change nothing, and its import hoisting would interleave them with
/// the block. `afkd fmt` picks the settings printer for a `file` path that is a `top.afkd` or
/// a plugin's config file; this takes no path, so a `file` block is always a package file.
///
/// A `steps` block is formatted in the slot [`Frame`] checks it in, each line indented to
/// the slot's indent first, so a `$` line's continuation, which the printer copies as
/// written, comes back as written; then the frame is cut off and the indent taken back. A
/// blank block is `Ok("")`. A syntax error is [`FormatError::Syntax`], with its spans in
/// the framed text.
pub fn format_block(shape: Shape, block: &str) -> Result<String, FormatError> {
    match shape {
        Shape::Complete | Shape::Decl | Shape::File => printer::format(block),
        Shape::Companion | Shape::Top => printer::format_settings(block),
        Shape::Steps => format_steps(block),
    }
}

/// [`format_block`] for a `steps` block.
fn format_steps(block: &str) -> Result<String, FormatError> {
    if block.trim().is_empty() {
        return Ok(String::new());
    }
    let indented: Vec<String> = block
        .trim_end_matches('\n')
        .lines()
        .map(|line| match line.is_empty() {
            true => String::new(),
            false => format!("{STEPS_INDENT}{line}"),
        })
        .collect();
    let framed = format!("{STEPS_OPEN}{}{STEPS_CLOSE}", indented.join("\n"));
    let printed = printer::format(&framed)?;
    let outside =
        || FormatError::Unsound("does not keep the block inside the steps frame".to_string());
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
    /// The block's path and text, or the tree file's.
    pub file: SourceFile,
    /// The diagnostic, its span in [`Found::file`]'s text.
    pub diagnostic: Diagnostic,
}

impl Found {
    /// The §18.1 JSON object, with the span's `start` and `end` byte offsets beside it.
    pub fn to_json(&self) -> Json {
        let mut object: Json =
            serde_json::from_str(&self.diagnostic.to_json(&self.file)).expect("§18.1 JSON");
        object["start"] = json!(self.diagnostic.span.start);
        object["end"] = json!(self.diagnostic.span.end);
        object
    }
}

/// Checks `input` against `plugins`, as `afkd validate` would with them installed (up to
/// what this crate holds; see the module doc): every error and warning, in order of file
/// and then position. `env.get("HOME")` reads [`DOC_HOME`], and a `top` block's every
/// `env.get(name)` reads [`PLACEHOLDER`].
pub fn check(input: &Input, plugins: &Plugins) -> Vec<Found> {
    let (shape, source) = match input {
        Input::Tree(files) => return check_tree(files, plugins, &doc_env),
        Input::Block { shape, source } => (*shape, source.as_str()),
    };
    let (path, files, frame) = match shape {
        Shape::Complete | Shape::Decl | Shape::Steps | Shape::File => {
            let frame = Frame::new(shape, source);
            let files = BTreeMap::from([(ENTRY_FILE.to_string(), frame.text.clone())]);
            (ENTRY_FILE.to_string(), files, frame)
        }
        Shape::Companion => {
            let path = companion_path();
            let files = BTreeMap::from([
                (ENTRY_FILE.to_string(), String::new()),
                (path.clone(), source.to_string()),
            ]);
            (path, files, Frame::new(shape, source))
        }
        Shape::Top => return check_top_block(source),
    };
    let (program, diagnostics, _) = run(&files, plugins, &doc_env);
    let block = SourceFile::new(path.as_str(), source);
    let mut found: Vec<Found> = diagnostics
        .iter()
        .map(|d| {
            // Only the block is the reader's: a diagnostic in a file the frame alone holds
            // points at the block's start.
            let diagnostic = match program.source(d.file).path() == path {
                true => frame.diagnostic(&d.diagnostic),
                false => outside(&d.diagnostic),
            };
            Found {
                file: block.clone(),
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

/// What a [`check`] reads from the environment: [`DOC_HOME`] for `HOME`, and every other
/// name unset.
fn doc_env(name: &str) -> Option<String> {
    (name == "HOME").then(|| DOC_HOME.to_string())
}

/// Checks a package tree as [`check`] does, reading the environment from `env`: each
/// diagnostic against the file it is about.
pub fn check_tree(
    files: &[(String, String)],
    plugins: &Plugins,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Found> {
    build_tree(files, plugins, env).0
}

/// Checks a package tree as [`check_tree`] does, and hands back its IR beside the
/// diagnostics when it built: when no error was found. Every IR path is relative to the
/// tree's root, as `files` names it.
pub fn build_tree(
    files: &[(String, String)],
    plugins: &Plugins,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Vec<Found>, Option<ir::Program>) {
    let files: BTreeMap<String, String> = files.iter().cloned().collect();
    let (program, diagnostics, built) = run(&files, plugins, env);
    let found = diagnostics
        .into_iter()
        .map(|d| Found {
            file: program.source(d.file).clone(),
            diagnostic: d.diagnostic,
        })
        .collect();
    (found, built)
}

/// Loads, resolves and checks the tree `files` with `plugins` installed and `env` the
/// environment, and builds it when that is clean, as `afkd validate` does: the program,
/// every diagnostic, ordered by file, then by where it starts, and the IR when it built.
fn run(
    files: &BTreeMap<String, String>,
    plugins: &Plugins,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Program, Vec<FileDiagnostic>, Option<ir::Program>) {
    let installed = plugins.installed();
    let program = load_from(
        Tree::Memory(files),
        Path::new(ENTRY_FILE),
        &LoadOptions { installed },
    );
    let resolved = resolve(&program, &ResolveOptions { installed, env });
    let opts = CheckOptions {
        installed,
        schemas: plugins,
        env,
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
    let mut built = None;
    if clean {
        match build(&program, &resolved, &checked, &opts) {
            Ok(ir) => built = Some(ir),
            Err(errors) => diagnostics.extend(errors),
        }
    }
    diagnostics.sort_by_key(|d| (d.file, d.diagnostic.span.start));
    (program, diagnostics, built)
}

/// Checks a `top` block as `afkd top` reads `top.afkd`, every `env.get(name)` reading the
/// [`PLACEHOLDER`]: a `color` that would be set aside is an error too, as a doc's block
/// must not need the fallback.
fn check_top_block(source: &str) -> Vec<Found> {
    let env = |_: &str| Some(PLACEHOLDER.to_string());
    let file = SourceFile::new(TOP_FILE, source);
    let parsed = parse_settings(file.text());
    let settings = SettingsFile {
        file: None,
        source: file.clone(),
        body: parsed.body,
        diagnostics: parsed.diagnostics,
    };
    let diagnostics = match top_settings(&settings, &env) {
        Err(diagnostics) => diagnostics,
        // Clean, or only its `color` faulty: what the check said, warnings included.
        Ok(_) => settings
            .diagnostics
            .iter()
            .cloned()
            .chain(check_top(&settings, &env))
            .collect(),
    };
    let mut found: Vec<Found> = diagnostics
        .into_iter()
        .map(|diagnostic| Found {
            file: file.clone(),
            diagnostic,
        })
        .collect();
    found.sort_by_key(|f| f.diagnostic.span.start);
    found
}

/// The answer is `{"diagnostics": [ … ]}`, each one [`Found::to_json`], or `{"error":
/// "…"}` for a request that is not one.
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
            source: source.to_string(),
        });
    }
    let files = files
        .as_array()
        .ok_or("a `file` tree needs `files`, an array of `{path, source}`")?;
    let mut tree: Vec<(String, String)> = Vec::new();
    for file in files {
        let (Some(path), Some(source)) = (file["path"].as_str(), file["source"].as_str()) else {
            return Err("each of `files` is `{path, source}`, both strings".to_string());
        };
        if let Some(why) = tree_path_fault(path) {
            return Err(format!("`{path}` is not a path in the config tree ({why})"));
        }
        if tree.iter().any(|(seen, _)| seen == path) {
            return Err(format!("`{path}` is in the tree twice"));
        }
        tree.push((path.to_string(), source.to_string()));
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
pub fn answer_tokenize(request: &str) -> String {
    let request: Result<Json, String> =
        serde_json::from_str(request).map_err(|err| format!("the request is not JSON: {err}"));
    let answer = match request.and_then(|request| {
        request["source"]
            .as_str()
            .map(highlight)
            .ok_or_else(|| "the request needs its `source`, a string".to_string())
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
