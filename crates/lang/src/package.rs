//! The package loader (lang-v2 §3, §16.6, §17): from an entry file to the packages it
//! reaches.
//!
//! [`load`] scans the entry file's directory for `.afkd` files (§3.3), binds each
//! directory to the one package its files declare (§3.1, §3.2), then follows every
//! file's imports from `package main` (§3.4): tree packages by name, installed plugins
//! by `@scope/name`, and conf packs, whose files are read from their install directory
//! only when some file imports them (§16.6). The result is a [`Program`]: the syntax
//! trees of the packages it reached, keyed by package, each installed companion's
//! config file (§16.4), and every diagnostic, the parser's for the loaded files
//! included, and a warning for each other `plugins/@scope/name.afkd`, which nothing
//! reads. [`load_settings`] reads one settings-only file, such as `top.afkd` (§17.2).
//!
//! Decisions the spec leaves to the loader:
//! - **Which copy is blamed.** The scan walks depth first, each directory's entries in
//!   name order, so a clash reads the same on every load: the file or directory seen
//!   first keeps the package, and the later one gets the error, naming both.
//! - **`runs_dir`.** The caller passes the resolved default. A plain absolute
//!   `runs_dir "…"` in a `daemon` block of the entry file's directory is skipped too;
//!   one given by a constant or `env.X` waits for the evaluator.
//! - **Cross-file locations** go into a label's text as `(path:line)`, since a
//!   [`Label`](crate::Label)'s own location renders against the diagnostic's file.
//! - **Unloaded files report nothing but their `package` line.** A candidate whose
//!   `package` line is missing or broken reports the diagnostics on that line; an
//!   unreachable package reports only the warning that it is not loaded.
//! - **Nothing is fatal.** An unreadable file or directory is an error at its start,
//!   and the load goes on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::ast::{self, ExprKind, ImportKind, Item, SettingValue};
use crate::diag::{Diagnostic, Severity, SourceFile, Span};
use crate::parser::{parse, parse_settings, Parsed};

/// What an installed plugin is, by its manifest's `shape` (§16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginShape {
    /// Provides kinds, actions, values or withables to the files that import it.
    Provider,
    /// Runs whenever it is installed and is never imported (§16.1).
    Companion,
    /// Config files only; importing it loads its package (§16.6).
    ConfPack,
}

/// One installed plugin, as the caller found it under `<config dir>/plugins/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledPlugin {
    /// The scoped install name, `@scope/name`.
    pub name: String,
    /// The install directory, `plugins/@scope/name/`.
    pub dir: PathBuf,
    /// Its shape.
    pub shape: PluginShape,
}

impl InstalledPlugin {
    /// The last segment of the name (§16.2), which a conf pack's files declare as their
    /// package.
    pub fn leaf(&self) -> &str {
        self.name.rsplit('/').next().unwrap_or(&self.name)
    }

    /// The plugin config file beside the install directory, `plugins/@scope/name.afkd`
    /// (§16.4).
    pub fn config_path(&self) -> Option<PathBuf> {
        let mut name = self.dir.file_name()?.to_os_string();
        name.push(".");
        name.push(EXT);
        Some(self.dir.with_file_name(name))
    }
}

/// What [`load`] needs besides the entry file.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoadOptions<'a> {
    /// The installed plugins that plugin imports are checked against.
    pub installed: &'a [InstalledPlugin],
    /// The resolved default runs directory, which the scan skips when it lies under
    /// the root.
    pub runs_dir: Option<&'a Path>,
}

/// A file [`load`] read, as an index into [`Program::sources`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(usize);

/// A diagnostic and the file it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiagnostic {
    /// The file the diagnostic's span points into.
    pub file: FileId,
    /// The diagnostic.
    pub diagnostic: Diagnostic,
}

/// What [`load`] returns: the loaded packages and every diagnostic of the load.
#[derive(Debug, Clone)]
pub struct Program {
    /// The scan root, the entry file's directory.
    pub root: PathBuf,
    /// Every file read, loaded or not, in the order it was read; the entry file first.
    pub sources: Vec<SourceFile>,
    /// The packages reachable from `main`, conf packs under their leaf, keyed by package
    /// name. `main` is always present.
    pub packages: BTreeMap<String, LoadedPackage>,
    /// Each installed companion's config file, keyed by install name; a companion
    /// without one is absent.
    pub plugin_configs: BTreeMap<String, SettingsFile>,
    /// Every error and warning, ordered by file, then by where it starts.
    pub diagnostics: Vec<FileDiagnostic>,
}

impl Program {
    /// The file `id` names.
    pub fn source(&self, id: FileId) -> &SourceFile {
        &self.sources[id.0]
    }

    /// Every diagnostic in the §18.1 text form, back to back.
    pub fn render_diagnostics(&self) -> String {
        self.diagnostics
            .iter()
            .map(|d| d.diagnostic.render(self.source(d.file)))
            .collect()
    }

    /// Whether any diagnostic is an error, so the config does not load.
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.diagnostic.severity == Severity::Error)
    }
}

/// One loaded package: every file of its directory that declares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPackage {
    /// The package's name.
    pub name: String,
    /// Its directory.
    pub dir: PathBuf,
    /// Where it came from.
    pub origin: PackageOrigin,
    /// Its files, in name order; for `main`, the entry file first.
    pub files: Vec<LoadedFile>,
}

/// Where a package's files live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageOrigin {
    /// A directory of the config tree.
    Tree,
    /// An installed conf pack's directory (§16.6).
    ConfPack {
        /// The pack's install name, `@scope/name`.
        plugin: String,
    },
}

/// One file of a loaded package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFile {
    /// The file's text and display path.
    pub id: FileId,
    /// Where it was read from.
    pub path: PathBuf,
    /// Its syntax tree.
    pub ast: ast::File,
    /// Its imports, split by kind.
    pub imports: FileImports,
}

/// One file's imports (§3.4): each import makes a package or plugin visible in that
/// file only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileImports {
    /// `import "name"`, in source order.
    pub packages: Vec<PackageImport>,
    /// `import "@scope/name" [as alias]`, in source order.
    pub plugins: Vec<PluginImport>,
}

impl FileImports {
    /// Splits `file`'s imports into packages and plugins.
    pub fn of(file: &ast::File) -> Self {
        let mut imports = Self::default();
        for import in &file.imports {
            match import.kind {
                ImportKind::Package => imports.packages.push(PackageImport {
                    name: import.path.clone(),
                    span: import.span,
                }),
                ImportKind::Plugin => imports.plugins.push(PluginImport {
                    name: import.path.clone(),
                    alias: import.alias.clone(),
                    span: import.span,
                }),
            }
        }
        imports
    }
}

/// `import "name"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageImport {
    /// The package's name; empty when the path interpolated, which the parser reported.
    pub name: String,
    /// The `import` line.
    pub span: Span,
}

/// `import "@scope/name" [as alias]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginImport {
    /// The plugin's install name, `@scope/name`.
    pub name: String,
    /// The `as` name.
    pub alias: Option<ast::Ident>,
    /// The `import` line.
    pub span: Span,
}

/// A settings-only file (§16.4, §17.2), read and parsed.
#[derive(Debug, Clone)]
pub struct SettingsFile {
    /// The file as one of a [`Program`]'s sources, when [`load`] read it as a plugin
    /// config file; `None` from [`load_settings`].
    pub file: Option<FileId>,
    /// Its text and display path.
    pub source: SourceFile,
    /// Its settings.
    pub body: ast::Body,
    /// Its errors, ordered by where they start.
    pub diagnostics: Vec<Diagnostic>,
}

/// Reads the settings-only file at `path`, displayed in diagnostics as `display`, or
/// `None` when there is no file there. A file that cannot be read is an error at its
/// start.
pub fn load_settings(path: &Path, display: &str) -> Option<SettingsFile> {
    let (source, body, diagnostics) = match read_source(path) {
        Ok(text) => {
            let source = SourceFile::new(display, text);
            let parsed = parse_settings(source.text());
            (source, parsed.body, parsed.diagnostics)
        }
        Err(unread) if unread.missing => return None,
        Err(unread) => {
            let body = ast::Body {
                settings: Vec::new(),
                span: Span::default(),
                end: ast::Trivia::NONE,
            };
            (
                SourceFile::new(display, ""),
                body,
                vec![unread.diagnostic()],
            )
        }
    };
    Some(SettingsFile {
        file: None,
        source,
        body,
        diagnostics,
    })
}

/// Loads the package tree whose entry file is `entry` (§3).
pub fn load(entry: &Path, opts: &LoadOptions) -> Program {
    let root = match entry.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut loader = Loader::new(root, opts);
    if loader.entry(entry) {
        loader.scan_dir(&loader.root.clone(), entry.file_name());
        loader.visit(Node::Tree(MAIN.into()));
        loader.warn_unreachable();
    }
    loader.finish()
}

const MAIN: &str = "main";

/// The extension of every file in the language (§2.1).
const EXT: &str = "afkd";

/// The client's settings file at the root, which the scan leaves to `afkd top` (§17.2).
const TOP_FILE: &str = "top.afkd";

/// The names settings files had before v2 took `.afkd`: a root `top.conf` and a
/// `plugins/@scope/name.conf` are not read, and warn so neither is silently ignored.
/// The warnings go with v1.
const STALE_TOP_FILE: &str = "top.conf";
/// The extension of a stale `plugins/@scope/name.conf`; see [`STALE_TOP_FILE`].
const STALE_EXT: &str = "conf";

/// A node of the import graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Node {
    /// A package of the config tree, by name.
    Tree(String),
    /// A conf pack, by index into [`LoadOptions::installed`].
    Pack(usize),
}

/// A file read and parsed.
struct Candidate {
    id: FileId,
    path: PathBuf,
    parsed: Parsed,
}

/// The files found for one package.
struct Found {
    dir: PathBuf,
    files: Vec<Candidate>,
}

/// What a directory entry is, symlinks followed except to a directory.
enum EntryKind {
    File,
    Dir,
    /// A directory symlink, or neither a file nor a directory.
    Skipped,
}

struct Entry {
    name: OsString,
    path: PathBuf,
    kind: EntryKind,
}

/// Why [`read_source`] has no text.
struct Unread {
    /// The error's headline.
    message: String,
    /// There is no file at the path.
    missing: bool,
}

impl Unread {
    /// The error, at the start of an empty file under the path diagnostics print.
    fn diagnostic(&self) -> Diagnostic {
        Diagnostic::error(Span::default(), &self.message)
    }
}

struct Loader<'a> {
    root: PathBuf,
    opts: &'a LoadOptions<'a>,
    sources: Vec<SourceFile>,
    diags: Vec<FileDiagnostic>,
    /// The package each scanned directory holds, and the `package` line that bound it.
    dir_pkg: HashMap<PathBuf, (String, FileId, Span)>,
    /// The tree's packages by name, `main` included.
    tree: BTreeMap<String, Found>,
    /// The canonical runs directories the scan skips.
    runs_dirs: Vec<PathBuf>,
    /// Each imported conf pack's package, or `None` when it was refused.
    pack_names: HashMap<usize, Option<String>>,
    /// The loaded conf packs by package name.
    packs: BTreeMap<String, (usize, Found)>,
    /// The import path being followed, for cycles.
    stack: Vec<Node>,
    /// The nodes fully visited.
    done: HashSet<Node>,
}

impl<'a> Loader<'a> {
    fn new(root: PathBuf, opts: &'a LoadOptions<'a>) -> Self {
        let mut loader = Self {
            root,
            opts,
            sources: Vec::new(),
            diags: Vec::new(),
            dir_pkg: HashMap::new(),
            tree: BTreeMap::new(),
            runs_dirs: Vec::new(),
            pack_names: HashMap::new(),
            packs: BTreeMap::new(),
            stack: Vec::new(),
            done: HashSet::new(),
        };
        if let Some(runs_dir) = opts.runs_dir {
            loader.skip_runs_dir(runs_dir);
        }
        loader
    }

    // --- Diagnostics and paths ----------------------------------------------------

    fn push(&mut self, file: FileId, diagnostic: Diagnostic) {
        self.diags.push(FileDiagnostic { file, diagnostic });
    }

    /// `path` as diagnostics print it: relative to the root and `/`-separated, or in
    /// full outside it.
    fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".into(),
            Ok(rel) => rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            Err(_) => path.display().to_string(),
        }
    }

    /// A directory as diagnostics print it, with a trailing `/`.
    fn display_dir(&self, dir: &Path) -> String {
        let shown = self.display(dir);
        format!("{}/", shown.trim_end_matches('/'))
    }

    /// `(path:line)` for `span` of file `id`, to close a label's text.
    fn at(&self, id: FileId, span: Span) -> String {
        let source = &self.sources[id.0];
        format!("({}:{})", source.path(), source.position(span.start).line)
    }

    fn add_source(&mut self, source: SourceFile) -> FileId {
        self.sources.push(source);
        FileId(self.sources.len() - 1)
    }

    // --- Reading ------------------------------------------------------------------

    /// Reads and parses one `package` file, or reports why it cannot be read.
    fn read(&mut self, path: &Path) -> Option<(FileId, Parsed)> {
        let display = self.display(path);
        match read_source(path) {
            Ok(text) => {
                let parsed = parse(&text);
                Some((self.add_source(SourceFile::new(display, text)), parsed))
            }
            Err(unread) => {
                let id = self.add_source(SourceFile::new(display, ""));
                self.push(id, unread.diagnostic());
                None
            }
        }
    }

    /// `dir`'s entries in name order, or `None` after reporting that it cannot be read.
    fn list(&mut self, dir: &Path) -> Option<Vec<Entry>> {
        let listed = fs::read_dir(dir).and_then(|entries| {
            entries
                .map(|entry| {
                    let entry = entry?;
                    let path = entry.path();
                    let kind = entry_kind(&path, entry.file_type()?);
                    Ok(Entry {
                        name: entry.file_name(),
                        path,
                        kind,
                    })
                })
                .collect::<io::Result<Vec<_>>>()
        });
        match listed {
            Ok(mut entries) => {
                entries.sort_by(|a, b| a.name.cmp(&b.name));
                Some(entries)
            }
            Err(err) => {
                let id = self.add_source(SourceFile::new(self.display_dir(dir), ""));
                self.push(
                    id,
                    Diagnostic::error(Span::default(), format!("cannot read the directory: {err}")),
                );
                None
            }
        }
    }

    // --- The scan (§3.1-§3.3) -----------------------------------------------------

    /// Reads the entry file and binds the root to `main`; `false` when it cannot be read.
    fn entry(&mut self, entry: &Path) -> bool {
        let root = self.root.clone();
        let Some((id, parsed)) = self.read(entry) else {
            self.tree.insert(
                MAIN.into(),
                Found {
                    dir: root,
                    files: Vec::new(),
                },
            );
            return false;
        };
        let span = parsed
            .file
            .package
            .as_ref()
            .map_or(Span::default(), |p| p.span);
        if let Some(package) = &parsed.file.package {
            if package.name.name != MAIN {
                self.push(
                    id,
                    Diagnostic::error(span, "the entry file must declare `package main`").hint(
                        "write `package main`, and give other packages a directory of their own",
                    ),
                );
            }
        }
        self.skip_daemon_runs_dir(&parsed.file);
        self.dir_pkg.insert(root.clone(), (MAIN.into(), id, span));
        self.tree.insert(
            MAIN.into(),
            Found {
                dir: root,
                files: vec![Candidate {
                    id,
                    path: entry.to_path_buf(),
                    parsed,
                }],
            },
        );
        true
    }

    /// Scans `dir` (§3.3): its files first, then each subdirectory, depth first, all in
    /// name order. `entry` is the entry file's name, read already, when `dir` is the root.
    fn scan_dir(&mut self, dir: &Path, entry: Option<&OsStr>) {
        let at_root = entry.is_some();
        let Some(entries) = self.list(dir) else {
            return;
        };
        let mut subdirs = Vec::new();
        for Entry { name, path, kind } in entries {
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            match kind {
                EntryKind::Dir if at_root && name == "plugins" => {}
                EntryKind::Dir => subdirs.push(path),
                EntryKind::File if at_root && (name == TOP_FILE || Some(&*name) == entry) => {}
                EntryKind::File if at_root && name == STALE_TOP_FILE => {
                    self.warn_ignored(
                        &path,
                        format!("the client file is {TOP_FILE}"),
                        format!("rename it to {TOP_FILE}"),
                    );
                }
                EntryKind::File if has_ext(&path, EXT) => self.candidate(dir, path),
                EntryKind::File | EntryKind::Skipped => {}
            }
        }
        // Every root file is parsed by now, so each `daemon` block's runs_dir is known.
        for subdir in subdirs {
            if self.is_runs_dir(&subdir) {
                continue;
            }
            self.scan_dir(&subdir, None);
        }
    }

    /// Binds one scanned file to its package (§3.1, §3.2).
    fn candidate(&mut self, dir: &Path, path: PathBuf) {
        let Some((id, parsed)) = self.read(&path) else {
            return;
        };
        if dir == self.root {
            self.skip_daemon_runs_dir(&parsed.file);
        }
        let Some(package) = &parsed.file.package else {
            self.report_package_line(id, &parsed);
            return;
        };
        let (name, span) = (package.name.name.clone(), package.span);
        if name == MAIN && dir != self.root {
            let entry = self.sources[0].path().to_string();
            self.push(
                id,
                Diagnostic::error(
                    span,
                    "`package main` belongs only in the entry file's directory",
                )
                .note(format!("the entry file is {entry}"))
                .hint("give this directory's files a package name of their own"),
            );
            return;
        }
        match self.dir_pkg.get(dir) {
            Some((bound, first, first_span)) if *bound != name => {
                let note = format!(
                    "this directory is package {bound} {}",
                    self.at(*first, *first_span)
                );
                let hint = format!(
                    "one directory holds one package: declare `package {bound}`, or move this file into a directory of its own"
                );
                self.push(
                    id,
                    Diagnostic::error(span, "two packages in one directory")
                        .note(note)
                        .hint(hint),
                );
                return;
            }
            Some(_) => {}
            None => {
                self.dir_pkg
                    .insert(dir.to_path_buf(), (name.clone(), id, span));
            }
        }
        if let Some(found) = self.tree.get(&name) {
            if found.dir != dir {
                let first = &found.files[0];
                let first_span = first
                    .parsed
                    .file
                    .package
                    .as_ref()
                    .map_or(Span::default(), |p| p.span);
                let message = format!(
                    "package \"{name}\" is in two directories: {} and {}",
                    self.display_dir(&found.dir),
                    self.display_dir(dir)
                );
                let note = format!(
                    "{} declares it first {}",
                    self.display_dir(&found.dir),
                    self.at(first.id, first_span)
                );
                self.push(
                    id,
                    Diagnostic::error(span, message).note(note).hint(
                        "a package is one directory: rename this one, or delete the stray copy",
                    ),
                );
                return;
            }
        }
        let candidate = Candidate { id, path, parsed };
        self.tree
            .entry(name)
            .or_insert_with(|| Found {
                dir: dir.to_path_buf(),
                files: Vec::new(),
            })
            .files
            .push(candidate);
    }

    /// Reports why a candidate has no package: its diagnostics on the line its `package`
    /// line should be, the first line the parser complained about.
    fn report_package_line(&mut self, id: FileId, parsed: &Parsed) {
        let source = &self.sources[id.0];
        // A file without a usable `package` line always has a diagnostic saying so.
        let Some(line) = parsed
            .diagnostics
            .first()
            .map(|d| source.position(d.span.start).line)
        else {
            return;
        };
        let on_line: Vec<Diagnostic> = parsed
            .diagnostics
            .iter()
            .filter(|d| source.position(d.span.start).line == line)
            .cloned()
            .collect();
        for diagnostic in on_line {
            self.push(id, diagnostic);
        }
    }

    /// Skips `dir` in the scan, if it exists.
    fn skip_runs_dir(&mut self, dir: &Path) {
        if let Ok(dir) = fs::canonicalize(dir) {
            self.runs_dirs.push(dir);
        }
    }

    /// Skips each plain absolute `runs_dir` a `daemon` block of `file` sets.
    fn skip_daemon_runs_dir(&mut self, file: &ast::File) {
        for item in &file.items {
            let Item::Daemon(daemon) = item else {
                continue;
            };
            for setting in &daemon.body.settings {
                if setting.key.name != "runs_dir" {
                    continue;
                }
                if let SettingValue::Expr(ast::Expr {
                    kind: ExprKind::Str(lit),
                    ..
                }) = &setting.value
                {
                    if let Some(dir) = lit.plain().filter(|dir| Path::new(dir).is_absolute()) {
                        self.skip_runs_dir(Path::new(&dir));
                    }
                }
            }
        }
    }

    fn is_runs_dir(&self, dir: &Path) -> bool {
        !self.runs_dirs.is_empty()
            && fs::canonicalize(dir).is_ok_and(|dir| self.runs_dirs.contains(&dir))
    }

    // --- Imports (§3.4, §16.1, §16.6) ---------------------------------------------

    fn found(&self, node: &Node) -> &Found {
        match node {
            Node::Tree(name) => &self.tree[name],
            Node::Pack(index) => {
                let name = self.pack_names[index]
                    .as_ref()
                    .expect("a visited pack is loaded");
                &self.packs[name].1
            }
        }
    }

    /// How a cycle's chain names `node`: a package by name, a pack by install name.
    fn node_name(&self, node: &Node) -> String {
        match node {
            Node::Tree(name) => name.clone(),
            Node::Pack(index) => self.opts.installed[*index].name.clone(),
        }
    }

    /// Follows the imports of every file of `node`, in file then source order.
    fn visit(&mut self, node: Node) {
        self.stack.push(node.clone());
        for index in 0..self.found(&node).files.len() {
            let file = &self.found(&node).files[index];
            let (id, imports) = (file.id, file.parsed.file.imports.clone());
            for import in &imports {
                match import.kind {
                    ImportKind::Package => self.import_package(id, import),
                    ImportKind::Plugin => self.import_plugin(id, import),
                }
            }
        }
        self.stack.pop();
        self.done.insert(node);
    }

    fn import_package(&mut self, id: FileId, import: &ast::Import) {
        let name = import.path.as_str();
        if name.is_empty() {
            // An interpolated path, which the parser reported.
        } else if name == MAIN {
            self.push(
                id,
                Diagnostic::error(import.span, "`main` cannot be imported").hint(
                    "package main is the entry file's directory; move what others need into a package of its own",
                ),
            );
        } else if !self.tree.contains_key(name) {
            let found: Vec<&str> = self
                .tree
                .keys()
                .map(String::as_str)
                .filter(|name| *name != MAIN)
                .collect();
            let hint = if found.is_empty() {
                "the scan found no packages besides main".to_string()
            } else {
                format!("the scan found: {}", found.join(", "))
            };
            self.push(
                id,
                Diagnostic::error(import.span, format!("unknown package \"{name}\"")).hint(hint),
            );
        } else {
            self.follow(Node::Tree(name.into()), id, import.span);
        }
    }

    fn import_plugin(&mut self, id: FileId, import: &ast::Import) {
        let name = import.path.as_str();
        let installed = self.opts.installed;
        let Some(index) = installed.iter().position(|p| p.name == name) else {
            self.push(
                id,
                Diagnostic::error(import.span, format!("plugin \"{name}\" is not installed")).hint(
                    "`afkd plugins` lists what is installed; `afkd install <source>` adds a plugin",
                ),
            );
            return;
        };
        match installed[index].shape {
            PluginShape::Provider => {}
            PluginShape::Companion => self.push(
                id,
                Diagnostic::error(
                    import.span,
                    format!("companion plugin \"{name}\" cannot be imported"),
                )
                .hint(format!(
                    "a companion runs whenever it is installed; its settings live in plugins/{name}.{EXT}"
                )),
            ),
            PluginShape::ConfPack => match self.pack_names.get(&index) {
                Some(None) => {}
                Some(Some(_)) => self.follow(Node::Pack(index), id, import.span),
                None => {
                    if self.load_pack(index, id, import.span) {
                        self.follow(Node::Pack(index), id, import.span);
                    }
                }
            },
        }
    }

    /// Visits `node`, imported at `span` of file `id`, unless it is already visited or
    /// on the import path, which is a cycle.
    fn follow(&mut self, node: Node, id: FileId, span: Span) {
        if let Some(start) = self.stack.iter().position(|n| *n == node) {
            let chain: Vec<String> = self.stack[start..]
                .iter()
                .chain(std::iter::once(&node))
                .map(|n| self.node_name(n))
                .collect();
            let hint = if chain.len() == 2 {
                "a package sees its own names without importing itself"
            } else {
                "move what the packages share into one that each of them imports"
            };
            self.push(
                id,
                Diagnostic::error(span, format!("import cycle: {}", chain.join(" -> "))).hint(hint),
            );
        } else if !self.done.contains(&node) {
            self.visit(node);
        }
    }

    /// Reads conf pack `index`'s files, first imported at `span` of file `id` (§16.6).
    /// `false` when its package clashes with one already found, so it is not loaded.
    fn load_pack(&mut self, index: usize, id: FileId, span: Span) -> bool {
        let plugin = &self.opts.installed[index];
        let leaf = plugin.leaf().to_string();
        let clash = match (self.tree.get(&leaf), self.packs.get(&leaf)) {
            (Some(found), _) => Some((
                self.display_dir(&found.dir),
                "rename the tree's package; a conf pack's package is its leaf",
            )),
            (None, Some((_, found))) => Some((
                self.display_dir(&found.dir),
                "two conf packs sharing a leaf cannot both be imported",
            )),
            (None, None) => None,
        };
        if let Some((other, hint)) = clash {
            let message = format!(
                "package \"{leaf}\" is in two directories: {other} and {}",
                self.display_dir(&plugin.dir)
            );
            let note = format!(
                "\"{}\" is a conf pack, and its files declare package {leaf}",
                plugin.name
            );
            self.push(id, Diagnostic::error(span, message).note(note).hint(hint));
            self.pack_names.insert(index, None);
            return false;
        }
        let dir = plugin.dir.clone();
        let mut files = Vec::new();
        for Entry { name, path, kind } in self.list(&dir).unwrap_or_default() {
            if name.as_encoded_bytes().starts_with(b".")
                || !has_ext(&path, EXT)
                || !matches!(kind, EntryKind::File)
            {
                continue;
            }
            let Some((file, parsed)) = self.read(&path) else {
                continue;
            };
            match &parsed.file.package {
                None => self.report_package_line(file, &parsed),
                Some(package) if package.name.name != leaf => {
                    let plugin = &self.opts.installed[index].name;
                    self.push(
                        file,
                        Diagnostic::error(
                            package.span,
                            format!(
                                "a file of conf pack \"{plugin}\" declares package \"{}\"",
                                package.name.name
                            ),
                        )
                        .hint(format!(
                            "each file of the pack declares `package {leaf}`, its leaf"
                        )),
                    );
                }
                Some(_) => files.push(Candidate {
                    id: file,
                    path,
                    parsed,
                }),
            }
        }
        self.pack_names.insert(index, Some(leaf.clone()));
        self.packs.insert(leaf, (index, Found { dir, files }));
        true
    }

    /// Warns about each tree package no import reached (§3.4, §18.3).
    fn warn_unreachable(&mut self) {
        let unreached: Vec<(String, FileId, Span)> = self
            .tree
            .iter()
            .filter(|(name, _)| !self.done.contains(&Node::Tree((*name).clone())))
            .map(|(name, found)| {
                let first = &found.files[0];
                let span = first
                    .parsed
                    .file
                    .package
                    .as_ref()
                    .map_or(Span::default(), |p| p.span);
                (name.clone(), first.id, span)
            })
            .collect();
        for (name, id, span) in unreached {
            self.push(
                id,
                Diagnostic::warning(
                    span,
                    format!("package \"{name}\" is not reachable from package main, so it is not loaded"),
                )
                .hint("import it from main or from a package main reaches, or delete it"),
            );
        }
    }

    // --- The result ---------------------------------------------------------------

    fn finish(mut self) -> Program {
        let tree = std::mem::take(&mut self.tree);
        let packs = std::mem::take(&mut self.packs);
        let loaded = tree
            .into_iter()
            .filter(|(name, _)| name == MAIN || self.done.contains(&Node::Tree(name.clone())))
            .map(|(name, found)| (name, PackageOrigin::Tree, found))
            .chain(packs.into_iter().map(|(name, (index, found))| {
                let plugin = self.opts.installed[index].name.clone();
                (name, PackageOrigin::ConfPack { plugin }, found)
            }))
            .collect::<Vec<_>>();
        let mut packages = BTreeMap::new();
        for (name, origin, found) in loaded {
            let mut files = Vec::new();
            for Candidate { id, path, parsed } in found.files {
                for diagnostic in parsed.diagnostics {
                    self.push(id, diagnostic);
                }
                files.push(LoadedFile {
                    id,
                    path,
                    imports: FileImports::of(&parsed.file),
                    ast: parsed.file,
                });
            }
            let package = LoadedPackage {
                name: name.clone(),
                dir: found.dir,
                origin,
                files,
            };
            packages.insert(name, package);
        }
        self.check_daemon_blocks(&packages);
        let plugin_configs = self.plugin_configs();
        self.diags
            .sort_by_key(|d| (d.file, d.diagnostic.span.start));
        Program {
            root: self.root,
            sources: self.sources,
            packages,
            plugin_configs,
            diagnostics: self.diags,
        }
    }

    /// At most one `daemon` block, and only in package main (§17.1).
    fn check_daemon_blocks(&mut self, packages: &BTreeMap<String, LoadedPackage>) {
        let mut first: Option<(FileId, Span)> = None;
        for package in packages.values() {
            for file in &package.files {
                for item in &file.ast.items {
                    let Item::Daemon(daemon) = item else {
                        continue;
                    };
                    let span = Span::new(daemon.span.start, daemon.span.start + "daemon".len());
                    if package.name != MAIN {
                        self.push(
                            file.id,
                            Diagnostic::error(span, "a `daemon` block belongs in package main")
                                .hint("move it into a file of the entry file's directory"),
                        );
                    } else if let Some((first_id, first_span)) = first {
                        let note = format!("the first is here {}", self.at(first_id, first_span));
                        self.push(
                            file.id,
                            Diagnostic::error(span, "only one `daemon` block")
                                .note(note)
                                .hint("merge their settings into one block"),
                        );
                    } else {
                        first = Some((file.id, span));
                    }
                }
            }
        }
    }

    /// Reads each installed companion's config file (§16.4), and warns about every
    /// other `plugins/@scope/name.afkd`: nothing reads one for a plugin that is not
    /// installed, a provider or a conf pack (§16.4, §16.6). A `plugins/@scope/name.conf`
    /// warns too, whatever the plugin: it is not read under that name.
    fn plugin_configs(&mut self) -> BTreeMap<String, SettingsFile> {
        let mut configs = BTreeMap::new();
        let installed = self.opts.installed;
        for plugin in installed
            .iter()
            .filter(|p| p.shape == PluginShape::Companion)
        {
            let Some(path) = plugin.config_path() else {
                continue;
            };
            let Some(mut settings) = load_settings(&path, &self.display(&path)) else {
                continue;
            };
            let id = self.add_source(settings.source.clone());
            for diagnostic in &settings.diagnostics {
                self.push(id, diagnostic.clone());
            }
            settings.file = Some(id);
            configs.insert(plugin.name.clone(), settings);
        }
        for (name, path) in self.plugin_files(EXT) {
            let (why, hint) = match installed.iter().find(|p| p.name == name).map(|p| p.shape) {
                Some(PluginShape::Companion) => continue,
                Some(PluginShape::Provider) => (
                    format!("{name} is a provider plugin, which reads no config file"),
                    "its settings go in the services and agents of its kinds".into(),
                ),
                Some(PluginShape::ConfPack) => (
                    format!("{name} is a conf pack, which reads no config file"),
                    "its settings are its own config files".into(),
                ),
                None => (
                    format!("no plugin {name} is installed"),
                    "install the plugin, or delete the file".into(),
                ),
            };
            self.warn_ignored(&path, why, hint);
        }
        for (name, path) in self.plugin_files(STALE_EXT) {
            let settings = format!("plugins/{name}.{EXT}");
            self.warn_ignored(
                &path,
                format!("a plugin's settings file is {settings}"),
                format!("rename it to {settings}"),
            );
        }
        configs
    }

    /// Warns that nothing reads the file at `path`, because of `why`.
    fn warn_ignored(&mut self, path: &Path, why: String, hint: String) {
        // Not read: the warning is about the file, not its text.
        let id = self.add_source(SourceFile::new(self.display(path), ""));
        self.push(
            id,
            Diagnostic::warning(Span::default(), format!("{why}, so this file is ignored"))
                .hint(hint),
        );
    }

    /// Every `plugins/@scope/name.<ext>` under the root, as `(@scope/name, path)`, in
    /// name order.
    fn plugin_files(&self, ext: &str) -> Vec<(String, PathBuf)> {
        let sorted = |dir: &Path| -> Vec<fs::DirEntry> {
            let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
                .map(|entries| entries.flatten().collect())
                .unwrap_or_default();
            entries.sort_by_key(fs::DirEntry::file_name);
            entries
        };
        let mut out = Vec::new();
        for scope in sorted(&self.root.join("plugins")) {
            let scope_name = scope.file_name().to_string_lossy().into_owned();
            if !scope_name.starts_with('@') {
                continue;
            }
            for file in sorted(&scope.path()) {
                let path = file.path();
                let stem = path.file_stem().and_then(OsStr::to_str);
                if let (Some(stem), true) = (stem, has_ext(&path, ext) && path.is_file()) {
                    out.push((format!("{scope_name}/{stem}"), path.clone()));
                }
            }
        }
        out
    }
}

/// Whether `path`'s extension is `ext`.
fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension() == Some(OsStr::new(ext))
}

/// What `path`, listed with `file_type`, is: a symlink counts as what it points to,
/// except that a directory symlink is skipped (§3.3). A dangling one counts as a file,
/// so a `.afkd` one is reported as unreadable.
fn entry_kind(path: &Path, file_type: fs::FileType) -> EntryKind {
    let (is_dir, is_file) = if file_type.is_symlink() {
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => return EntryKind::Skipped,
            Ok(meta) => (false, meta.is_file()),
            Err(_) => (false, true),
        }
    } else {
        (file_type.is_dir(), file_type.is_file())
    };
    if is_dir {
        EntryKind::Dir
    } else if is_file {
        EntryKind::File
    } else {
        EntryKind::Skipped
    }
}

/// Reads `path` as UTF-8 text.
fn read_source(path: &Path) -> Result<String, Unread> {
    let bytes = fs::read(path).map_err(|err| Unread {
        message: format!("cannot read the file: {err}"),
        missing: err.kind() == io::ErrorKind::NotFound,
    })?;
    String::from_utf8(bytes).map_err(|_| Unread {
        message: "the file is not UTF-8 text".into(),
        missing: false,
    })
}
