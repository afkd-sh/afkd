//! The package loader (reference §12, §13.10, §15): from an entry file to the packages it
//! reaches. [`load`] reads the entry file's directory as package `main` and follows every
//! file's imports, depth first in name and source order so a name clash reads the same on
//! every load. Every file goes through a [`Tree`], the disk or memory for a browser, so
//! this module is the crate's only reach into the file system. Nothing is fatal, and a
//! hostile tree stays bounded by [`MAX_FILE_BYTES`] and [`MAX_IMPORT_DEPTH`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use crate::agent::{self, AgentDecl};
use crate::ast::{self, ImportKind, Item};
use crate::collection::{self, PackageRef};
use crate::diag::{Diagnostic, Lint, Severity, SourceFile, Span};
use crate::doctest;
use crate::lexer::is_identifier;
use crate::naming::{is_package_name, Case};
use crate::parser::{parse, parse_settings, Parsed};
use crate::resolve::is_reserved_word;
use crate::suggest::nearest;

/// What an installed plugin is, by its manifest's `shape` (§16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PluginShape {
    /// Provides kinds, actions or withables to the files that import it.
    Provider,
    /// Runs whenever it is installed and is never imported (§16.1).
    Companion,
    /// Config files only; importing it loads its package (§16.6).
    ConfPack,
}

impl PluginShape {
    /// The manifest's word for it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Companion => "companion",
            Self::ConfPack => "conf-pack",
        }
    }
}

impl fmt::Display for PluginShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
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
    /// The last segment of the name (§16.2), which names a conf pack's package.
    #[must_use]
    pub fn leaf(&self) -> &str {
        leaf(&self.name)
    }

    /// The plugin config file beside the install directory, `plugins/@scope/name.afk`
    /// (§16.4).
    #[must_use]
    pub fn config_path(&self) -> Option<PathBuf> {
        let mut name = self.dir.file_name()?.to_os_string();
        name.push(".");
        name.push(EXT);
        Some(self.dir.with_file_name(name))
    }
}

/// What [`load`] needs besides the entry file.
#[derive(Debug, Clone, Copy)]
pub struct LoadOptions<'a> {
    /// The installed plugins that plugin imports are checked against.
    pub installed: &'a [InstalledPlugin],
    /// The entry file is run by hand (`afkd FILE`): a `main` proc makes it a script even
    /// beside services (§3.7). Every daemon-side load leaves it false.
    pub by_hand: bool,
    /// The agent kinds the load knows (§9.2), each with its `ai` package: what the
    /// host's [`Schemas::agents`](crate::schema::Schemas::agents) declares.
    pub agents: &'static [AgentDecl],
    /// Whether `_test.afk` files and test blocks are read, checked or run (§3.8). Every load
    /// but `afk lint`'s and `afk test`'s skips them.
    pub tests: Tests<'a>,
}

/// What a load does with the tests of the configuration (§3.3, §3.8): the `test` blocks of
/// its files and the `_test.afk` files beside its package files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tests<'a> {
    /// Reads no `_test.afk` file and drops the test blocks after parsing, so the program, its
    /// call graph and its bounds are what they are without tests. Every load but two.
    Skip,
    /// Loads, resolves, checks and scans every test file and test block, and runs none:
    /// `afk lint` and the site's checker.
    Check,
    /// Loads them as `Check` does and runs every test whose name contains one of the names,
    /// or every test for an empty list: `afk test`.
    Run(&'a [String]),
    /// Runs the tests `Run` does, and an `inspect` whose `want` is missing or differs records
    /// what it wrote ([`Snapshot`](crate::Snapshot)) in place of failing the test: `afk test
    /// --update`.
    Update(&'a [String]),
}

/// A file [`load`] read, as an index into [`Program::sources`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct FileId(usize);

impl FileId {
    /// The file at `index` of a file list, which need not be a program's sources: a unit
    /// test's, or the index `afk fmt` reads a tree's declarations from.
    pub(crate) fn at(index: usize) -> Self {
        Self(index)
    }

    /// The index [`Self::at`] made it from.
    pub(crate) fn index(self) -> usize {
        self.0
    }
}

/// A diagnostic and the file it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiagnostic {
    /// The file the diagnostic's span points into.
    pub file: FileId,
    /// The diagnostic.
    pub diagnostic: Diagnostic,
}

/// Drops each repeat of a diagnostic, the same message at the same span of the same
/// file, and sorts the rest by file and position.
pub(crate) fn settle(diags: &mut Vec<FileDiagnostic>) {
    let mut seen = HashSet::new();
    diags.retain(|d| {
        let span = d.diagnostic.span;
        seen.insert((d.file, span.start, span.end, d.diagnostic.message.clone()))
    });
    diags.sort_by_key(|d| (d.file, d.diagnostic.span.start));
}

/// What [`load`] returns: the loaded packages and every diagnostic of the load.
#[derive(Debug, Clone)]
pub struct Program {
    /// The config root, the entry file's directory.
    pub root: PathBuf,
    /// The entry file is a script (§3.7), loaded alone: its directory was never read.
    pub script: bool,
    /// Every file read, loaded or not, in the order it was read; the entry file first.
    pub sources: Vec<SourceFile>,
    /// The packages reachable from `main`, keyed by package name: a tree package by its
    /// whole import path from the config root, `harbor/webapp`, and a conf pack by its
    /// leaf. `main` is always present.
    pub packages: BTreeMap<String, LoadedPackage>,
    /// Each installed companion's and provider's config file, keyed by install name; a
    /// plugin without one is absent.
    pub plugin_configs: BTreeMap<String, SettingsFile>,
    /// Where each installed companion's and provider's config file is read from, by install
    /// name, whether or not one is there.
    pub plugin_config_paths: BTreeMap<String, PathBuf>,
    /// Every error and warning, ordered by file, then by where it starts.
    pub diagnostics: Vec<FileDiagnostic>,
    /// The agent kinds the load knows, [`LoadOptions::agents`]: the one set its resolver,
    /// checker and IR builder read.
    pub agents: &'static [AgentDecl],
}

impl Program {
    /// The file `id` names.
    #[must_use]
    pub fn source(&self, id: FileId) -> &SourceFile {
        &self.sources[id.0]
    }

    /// Every diagnostic in the §18.1 text form, back to back.
    #[must_use]
    pub fn render_diagnostics(&self) -> String {
        self.diagnostics
            .iter()
            .map(|d| d.diagnostic.render(self.source(d.file)))
            .collect()
    }

    /// Whether any diagnostic is an error, so the config does not load.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics
            .iter()
            .any(|d| d.diagnostic.severity == Severity::Error)
    }

    /// The loaded packages' files: `main`'s first, the entry file leading, then the other
    /// packages' by package name.
    pub fn loaded_files(&self) -> impl Iterator<Item = &LoadedFile> {
        let main = self.packages.get("main").into_iter();
        let others = self
            .packages
            .iter()
            .filter(|(name, _)| *name != "main")
            .map(|(_, package)| package);
        main.chain(others).flat_map(|package| &package.files)
    }
}

/// One loaded package: the `.afk` files directly in its directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedPackage {
    /// The package's name, the key it has in [`Program::packages`]: its import path for a
    /// tree package, `harbor/webapp`; `main`, or a conf pack's leaf, otherwise.
    pub name: String,
    /// Its directory.
    pub dir: PathBuf,
    /// The `/`-separated path an import names it by, from the config root; `None` for
    /// `main` and conf packs. For a tree package it is [`name`](Self::name).
    pub path: Option<String>,
    /// Where it came from.
    pub origin: PackageOrigin,
    /// Its files, in name order; for `main`, the entry file first. A load that reads test
    /// files ([`Tests`]) lists them after the package files, in name order.
    pub files: Vec<LoadedFile>,
}

impl LoadedPackage {
    /// Each file of the package that has a description (reference §1.2), with its path and
    /// the description, in file-name order; a file without one is left out. `main` lists its
    /// entry file first in [`files`](Self::files), so this sorts again by name.
    #[must_use]
    pub fn file_descriptions(&self) -> Vec<(&Path, &str)> {
        let mut described: Vec<(&Path, &str)> = self
            .files
            .iter()
            .filter_map(|file| Some((file.path.as_path(), file.ast.description.as_deref()?)))
            .collect();
        described.sort_by_key(|(path, _)| path.file_name());
        described
    }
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
    /// It is a `_test.afk` file (§3.8): what it declares only tests of its package see.
    pub test: bool,
}

/// One file's imports (§3.4): each import makes a package, std package or plugin
/// visible in that file only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileImports {
    /// `import "path" [as alias]`, in source order.
    pub packages: Vec<PackageImport>,
    /// `import "@scope/name" [as alias]`, in source order.
    pub plugins: Vec<PluginImport>,
    /// `import "std:fs" [as alias]`, in source order.
    pub std: Vec<StdImport>,
}

impl FileImports {
    /// Splits the imports of file `id` by kind; `refused` holds the
    /// imports the loader reported an error at, by file and `import` line.
    fn of(
        id: FileId,
        file: &ast::File,
        refused: &HashSet<(FileId, Span)>,
        agents: &'static [AgentDecl],
    ) -> Self {
        let mut imports = Self::default();
        for import in &file.imports {
            match import.kind {
                ImportKind::Package => imports.packages.push(PackageImport {
                    name: leaf(&import.path).to_owned(),
                    path: import.path.clone(),
                    alias: import.alias.clone(),
                    path_span: import.path_span,
                    span: import.span,
                    loaded: !import.path.is_empty() && !refused.contains(&(id, import.span)),
                }),
                ImportKind::Plugin => imports.plugins.push(PluginImport {
                    name: import.path.clone(),
                    alias: import.alias.clone(),
                    path_span: import.path_span,
                    span: import.span,
                }),
                ImportKind::Std => imports.std.push(StdImport {
                    path: import.path.clone(),
                    alias: import.alias.clone(),
                    path_span: import.path_span,
                    span: import.span,
                    package: collection::package(&import.path, agents)
                        .or_else(|| collection::moved_runtime(&import.path).map(PackageRef::Std))
                        .or_else(|| collection::moved_kind(&import.path).map(PackageRef::Std))
                        .or_else(|| {
                            collection::moved_agent(&import.path, agents).map(PackageRef::Agent)
                        })
                        .or_else(|| collection::moved_std(&import.path).map(PackageRef::Std))
                        .filter(|_| !refused.contains(&(id, import.span))),
                }),
            }
        }
        imports
    }

    /// Whether an import of this file binds `name` to an agent kind (§9.1): `Some(false)` for
    /// a package, a conf pack or a std package that provides none, `Some(true)` for an agent
    /// package or any other plugin, installed or not, and `None` when no import binds it.
    /// Packages are looked up first, then plugins, then std packages, as the resolver does.
    fn binds_agent_kind(&self, name: &str, installed: &[InstalledPlugin]) -> Option<bool> {
        let binds = |alias: &Option<ast::Ident>, own: &str| {
            alias.as_ref().map_or(own, |alias| alias.name.as_str()) == name
        };
        if self
            .packages
            .iter()
            .any(|import| !import.name.is_empty() && binds(&import.alias, &import.name))
        {
            return Some(false);
        }
        if let Some(import) = self
            .plugins
            .iter()
            .find(|import| binds(&import.alias, leaf(&import.name)))
        {
            let shape = installed
                .iter()
                .find(|plugin| plugin.name == import.name)
                .map(|plugin| plugin.shape);
            return Some(shape != Some(PluginShape::ConfPack));
        }
        self.std.iter().find_map(|import| {
            let package = import.package?;
            binds(&import.alias, package.binds()).then_some(package.agent().is_some())
        })
    }
}

/// `import "path" [as alias]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageImport {
    /// The name the import binds in its file without `as`, the path's last segment; empty
    /// when the path is, which the parser reported. The package's own name is its whole
    /// [`path`](Self::path).
    pub name: String,
    /// The path as written, from the config root.
    pub path: String,
    /// The `as` name.
    pub alias: Option<ast::Ident>,
    /// The path string's span, quotes included.
    pub path_span: Span,
    /// The `import` line.
    pub span: Span,
    /// Whether the import loaded its package. When it did not, the loader reported why,
    /// so a use of the name reports nothing more.
    pub loaded: bool,
}

/// `import "@scope/name" [as alias]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginImport {
    /// The plugin's install name, `@scope/name`.
    pub name: String,
    /// The `as` name.
    pub alias: Option<ast::Ident>,
    /// The path string's span, quotes included.
    pub path_span: Span,
    /// The `import` line.
    pub span: Span,
}

/// `import "afkd"` or `import "<collection>:<name>" [as alias]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdImport {
    /// The path as written: `afkd`, `std:fs`.
    pub path: String,
    /// The `as` name.
    pub alias: Option<ast::Ident>,
    /// The path string's span, quotes included.
    pub path_span: Span,
    /// The `import` line.
    pub span: Span,
    /// The package it names, or, for a path the loader recognises as meaning a package (`core`,
    /// `core:daemon`, `core:<kind>`, `vendor:<kind>`, `core:fs`), the package it means, whose
    /// error the loader reported; `None` when it names none, which the loader reported, or is
    /// `core:schedule`, `std:strconv` or `core:strconv`, which the resolver reports.
    pub package: Option<PackageRef>,
}

/// A settings-only file, a plugin's config file (§16.4), read and parsed.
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
/// `None` when there is no file there, in a load that knows the agent kinds `agents`. A file
/// that cannot be read is an error at its start.
#[must_use]
pub fn load_settings(
    path: &Path,
    display: &str,
    agents: &'static [AgentDecl],
) -> Option<SettingsFile> {
    load_settings_in(Tree::Disk, path, display, agents)
}

/// [`load_settings`] from `files`, in a load that knows the agent kinds `agents`.
fn load_settings_in(
    files: Tree<'_>,
    path: &Path,
    display: &str,
    agents: &'static [AgentDecl],
) -> Option<SettingsFile> {
    let (source, body, diagnostics) = match files.read(path) {
        Ok(text) => {
            let source = SourceFile::new(display, text);
            let parsed = parse_settings(source.text(), agents);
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

/// Loads the packages the entry file `entry` reaches (§3).
#[must_use]
pub fn load(entry: &Path, opts: &LoadOptions<'_>) -> Program {
    load_from(Tree::Disk, entry, opts)
}

/// Loads the packages the entry file `entry` reaches (§3), reading every file and
/// directory from `files`. A script (§3.7) is loaded alone: nothing else in its
/// directory is read.
#[must_use]
pub fn load_from(files: Tree<'_>, entry: &Path, opts: &LoadOptions<'_>) -> Program {
    let root = match entry.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut loader = Loader::new(files, root, opts);
    if loader.entry(entry) {
        loader.script = is_script_file(&loader.tree[MAIN].files[0].parsed.file, opts.by_hand);
        if !loader.script {
            loader.root_files(entry.file_name());
        }
        loader.visit(Node::Tree(MAIN.into()));
        if !loader.script && opts.tests != Tests::Skip {
            loader.test_files();
        }
    }
    loader.finish()
}

/// Whether `file`, read as an entry file, is a script (§3.7): its own top-level
/// declarations hold a `main` proc, and, unless it runs `by_hand`, no service.
pub(crate) fn is_script_file(file: &ast::File, by_hand: bool) -> bool {
    let mut decls = top_decls(file);
    decls.clone().any(is_main) && (by_hand || !decls.any(is_service))
}

/// The top-level declarations of `file`, in source order.
fn top_decls(file: &ast::File) -> impl Iterator<Item = &ast::Decl> + Clone {
    file.items.iter().filter_map(|item| match item {
        Item::Decl(decl) => Some(decl),
        Item::Daemon(_) | Item::Test(_) => None,
    })
}

/// Whether `decl` is a service, `name :: service(kind) { ... }`.
fn is_service(decl: &ast::Decl) -> bool {
    matches!(&decl.value, ast::DeclValue::Def(def) if def.kind == ast::DefKind::Service)
}

/// Whether `decl` is a `main` proc, which makes its file a script (§3.7).
pub(crate) fn is_main(decl: &ast::Decl) -> bool {
    decl.name.name == MAIN && matches!(decl.value, ast::DeclValue::Proc(_))
}

/// Whether a `_test.afk` file may declare `decl` (§3.8): a constant, or a proc other than
/// `main`. Every other declaration belongs in a file of the package.
pub(crate) fn test_file_holds(decl: &ast::Decl) -> bool {
    match &decl.value {
        ast::DeclValue::Const(_) => true,
        ast::DeclValue::Proc(_) => !is_main(decl),
        _ => false,
    }
}

/// Whether `path` is a script however it is loaded (§3.7): a readable `.afk` file that
/// declares a `main` proc and no service. It reads `path` alone.
#[must_use]
pub fn is_script(path: &Path) -> bool {
    read_entry(path).is_some_and(|file| is_script_file(&file, false))
}

/// Whether `path` is a readable `.afk` file that declares a `main` proc at its top level,
/// so it runs as a script by hand, beside services or not (§3.7). It reads `path` alone.
#[must_use]
pub fn declares_main(path: &Path) -> bool {
    read_entry(path).is_some_and(|file| top_decls(&file).any(is_main))
}

/// The names of the services `path` declares at its top level, in source order; empty
/// when it is not a readable `.afk` file. It reads `path` alone.
pub fn service_names(path: &Path) -> Vec<String> {
    read_entry(path).map_or_else(Vec::new, |file| {
        top_decls(&file)
            .filter(|decl| is_service(decl))
            .map(|decl| decl.name.name.clone())
            .collect()
    })
}

/// The syntax tree of the regular `.afk` file at `path`, read within [`MAX_FILE_BYTES`]
/// as UTF-8, or `None`.
fn read_entry(path: &Path) -> Option<ast::File> {
    if !has_ext(path, EXT) || !fs::metadata(path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let text = Tree::Disk.read(path).ok()?;
    // Only the tree is kept, and the agent kinds feed only a syntax error's hint.
    Some(parse(&text, &[]).file)
}

/// The largest config file afkd reads, in bytes: 4 MiB (§2.1).
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// How many imports away from the entry file's package a package may load (§3.4):
/// `main` is at depth 0, a package it imports at 1.
pub const MAX_IMPORT_DEPTH: usize = 64;

pub(crate) const MAIN: &str = "main";

/// The extension of every file in the language (§2.1).
const EXT: &str = "afk";

/// What a test file's name ends in (§3.8).
const TEST_SUFFIX: &str = "_test.afk";

/// The directory under the root that holds installed plugins, never a package (§3.4).
const PLUGINS_DIR: &str = "plugins";

/// A node of the import graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Node {
    /// A package of the config tree, by its import path (`main` for the entry's).
    Tree(String),
    /// A conf pack, by index into [`LoadOptions::installed`].
    Pack(usize),
}

/// A file read and parsed.
struct Candidate {
    id: FileId,
    path: PathBuf,
    parsed: Parsed,
    /// A `_test.afk` file (§3.8).
    test: bool,
}

/// The files found for one package.
struct Found {
    dir: PathBuf,
    /// The import path of a tree package other than `main`.
    path: Option<String>,
    files: Vec<Candidate>,
}

/// What a directory entry is, symlinks followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    /// Neither a file nor a directory.
    Other,
}

struct Entry {
    name: OsString,
    path: PathBuf,
    kind: EntryKind,
}

impl Entry {
    fn hidden(&self) -> bool {
        self.name.as_encoded_bytes().starts_with(b".")
    }

    /// Whether it is a visible `.afk` file, a test file or not.
    fn is_afk_file(&self) -> bool {
        self.kind == EntryKind::File && !self.hidden() && has_ext(&self.path, EXT)
    }

    /// Whether it is a file of a package: a visible `.afk` file that is no test file.
    fn is_package_file(&self) -> bool {
        self.is_afk_file() && !self.is_test_name()
    }

    /// Whether it is a test file of its directory's package (§3.8): a visible `.afk` file
    /// whose name ends in `_test.afk`.
    fn is_test_file(&self) -> bool {
        self.is_afk_file() && self.is_test_name()
    }

    /// Whether its name ends in `_test.afk`.
    fn is_test_name(&self) -> bool {
        self.name
            .as_encoded_bytes()
            .ends_with(TEST_SUFFIX.as_bytes())
    }
}

/// Whether `name`, a file's path with `/` between its components, names a test file: its
/// last component ends in `_test.afk` (§3.8).
pub(crate) fn is_test_name(name: &str) -> bool {
    name.rsplit('/')
        .next()
        .is_some_and(|last| last.ends_with(TEST_SUFFIX))
}

/// Why [`Tree::read`] has no text.
struct Unread {
    /// The error's headline.
    message: String,
    /// What to do about it, when the message alone does not say.
    hint: Option<&'static str>,
    /// There is no file at the path.
    missing: bool,
}

impl Unread {
    /// The error, at the start of an empty file under the path diagnostics print.
    fn diagnostic(&self) -> Diagnostic {
        let diagnostic = Diagnostic::error(Span::default(), &self.message);
        match self.hint {
            Some(hint) => diagnostic.hint(hint),
            None => diagnostic,
        }
    }
}

struct Loader<'a> {
    files: Tree<'a>,
    root: PathBuf,
    opts: &'a LoadOptions<'a>,
    sources: Vec<SourceFile>,
    diags: Vec<FileDiagnostic>,
    /// The tree's packages by import path, `main` included.
    tree: BTreeMap<String, Found>,
    /// Each imported conf pack's package, or `None` when it was refused.
    pack_names: HashMap<usize, Option<String>>,
    /// The loaded conf packs by package name, their leaf.
    packs: BTreeMap<String, (usize, Found)>,
    /// Where each loaded package but `main` was first imported, by package name and then
    /// file and path span.
    first_import: HashMap<String, (FileId, Span)>,
    /// The import paths refused because their name was taken, reported once.
    clashed: HashSet<String>,
    /// Every import the loader reported an error at, by file and `import` line.
    refused: HashSet<(FileId, Span)>,
    /// The import path being followed, for cycles.
    stack: Vec<Node>,
    /// The nodes fully visited.
    done: HashSet<Node>,
    /// The entry file is a script, so no other file of its directory is read.
    script: bool,
}

impl<'a> Loader<'a> {
    fn new(files: Tree<'a>, root: PathBuf, opts: &'a LoadOptions<'a>) -> Self {
        Self {
            files,
            root,
            opts,
            sources: Vec::new(),
            diags: Vec::new(),
            tree: BTreeMap::new(),
            pack_names: HashMap::new(),
            packs: BTreeMap::new(),
            first_import: HashMap::new(),
            clashed: HashSet::new(),
            refused: HashSet::new(),
            stack: Vec::new(),
            done: HashSet::new(),
            script: false,
        }
    }

    fn push(&mut self, file: FileId, diagnostic: Diagnostic) {
        self.diags.push(FileDiagnostic { file, diagnostic });
    }

    /// Reports `diagnostic` at the import `import` of file `id`, which loads nothing.
    fn refuse(&mut self, id: FileId, import: &ast::Import, diagnostic: Diagnostic) {
        self.refused.insert((id, import.span));
        self.push(id, diagnostic);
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

    /// Reads and parses one package file, or reports why it cannot be read.
    fn read(&mut self, path: &Path) -> Option<(FileId, Parsed)> {
        let display = self.display(path);
        match self.files.read(path) {
            Ok(text) => {
                let parsed = parse(&text, self.opts.agents);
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
        match self.files.list(dir) {
            Ok(entries) => Some(entries),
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

    /// Reads the package files at `paths`.
    fn read_package(&mut self, paths: Vec<PathBuf>) -> Vec<Candidate> {
        let mut files = Vec::new();
        for path in paths {
            let Some((id, parsed)) = self.read(&path) else {
                continue;
            };
            files.push(Candidate {
                id,
                path,
                parsed,
                test: false,
            });
        }
        files
    }

    /// Reads the entry file into `main`; `false` when it cannot be read.
    fn entry(&mut self, entry: &Path) -> bool {
        let root = self.root.clone();
        let files = self.read_package(vec![entry.to_path_buf()]);
        let read = !files.is_empty();
        self.tree.insert(
            MAIN.into(),
            Found {
                dir: root,
                path: None,
                files,
            },
        );
        read
    }

    /// Reads every other package file directly in the root into `main`; `entry_name` is the
    /// entry file's name, read already. An `afkd/` package directory beside them is reported,
    /// since its import would be the runtime's package.
    fn root_files(&mut self, entry_name: Option<&OsStr>) {
        let root = self.root.clone();
        let Some(entries) = self.list(&root) else {
            return;
        };
        if let Some(dir) = entries
            .iter()
            .find(|e| e.kind == EntryKind::Dir && e.name == collection::RUNTIME)
        {
            self.runtime_dir(&dir.path);
        }
        let paths = entries
            .into_iter()
            .filter(|f| f.is_package_file() && Some(&*f.name) != entry_name)
            .map(|f| f.path)
            .collect();
        let files = self.read_package(paths);
        let main = self.tree.get_mut(MAIN).expect("the entry file made main");
        main.files.extend(files);
    }

    /// Reports `dir`, an `afkd/` directly under the root, at its first package file, when it
    /// holds one: `import "afkd"` is always the runtime's package, so its services would
    /// vanish without a word. The file is read for its text alone.
    fn runtime_dir(&mut self, dir: &Path) {
        let Ok(entries) = self.files.list(dir) else {
            return;
        };
        let Some(first) = entries.into_iter().find(Entry::is_package_file) else {
            return;
        };
        if let Some((id, _)) = self.read(&first.path) {
            let diagnostic = Diagnostic::error(
                Span::default(),
                format!(
                    "{} is not read, since \"{}\" is the runtime's package",
                    self.display_dir(dir),
                    collection::RUNTIME
                ),
            )
            .hint("rename the directory, and import it by its new name");
            self.push(id, diagnostic);
        }
    }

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

    fn found_mut(&mut self, node: &Node) -> &mut Found {
        match node {
            Node::Tree(name) => self
                .tree
                .get_mut(name)
                .expect("a visited package is loaded"),
            Node::Pack(index) => {
                let name = self.pack_names[index]
                    .as_ref()
                    .expect("a visited pack is loaded");
                &mut self
                    .packs
                    .get_mut(name)
                    .expect("a visited pack is loaded")
                    .1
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
        self.follow_imports(&node, 0);
        self.stack.pop();
        self.done.insert(node);
    }

    /// Follows the imports of the files of `node` from the `first`th on, in file then
    /// source order.
    fn follow_imports(&mut self, node: &Node, first: usize) {
        for index in first..self.found(node).files.len() {
            let file = &self.found(node).files[index];
            let (id, imports) = (file.id, file.parsed.file.imports.clone());
            for import in &imports {
                match import.kind {
                    ImportKind::Package => self.import_package(id, import),
                    ImportKind::Plugin => self.import_plugin(id, import),
                    ImportKind::Std => self.import_std(id, import),
                }
            }
        }
    }

    /// Reads the `_test.afk` files of every loaded package (§3.8): the tree's, `main`'s and
    /// the conf packs', in package-name order and then file-name order, each into its
    /// package's files after the package files. The imports of a test file are followed as
    /// any import is, and a package they load has its own test files read in turn, until no
    /// new package loads. A test file's imports are followed from outside the import path,
    /// so a test of package `a` importing `b`, which imports `a`, is no cycle.
    fn test_files(&mut self) {
        let mut read: HashSet<Node> = HashSet::new();
        loop {
            let mut next: Vec<(String, Node)> = self
                .tree
                .keys()
                .map(|name| (name.clone(), Node::Tree(name.clone())))
                .chain(
                    self.packs
                        .iter()
                        .map(|(name, (index, _))| (name.clone(), Node::Pack(*index))),
                )
                .filter(|(_, node)| !read.contains(node))
                .collect();
            if next.is_empty() {
                return;
            }
            next.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, node) in next {
                read.insert(node.clone());
                let first = self.found(&node).files.len();
                let files = self.read_test_files(&node);
                if files.is_empty() {
                    continue;
                }
                self.found_mut(&node).files.extend(files);
                self.follow_imports(&node, first);
            }
        }
    }

    /// Reads the test files in `node`'s directory, in name order.
    fn read_test_files(&mut self, node: &Node) -> Vec<Candidate> {
        let dir = self.found(node).dir.clone();
        // A pack installed on disk is read from there, as `load_pack` reads its files.
        let config = self.files;
        if matches!(node, Node::Pack(_)) {
            self.files = config.holding(&dir);
        }
        let paths: Vec<PathBuf> = self
            .list(&dir)
            .unwrap_or_default()
            .into_iter()
            .filter(Entry::is_test_file)
            .map(|entry| entry.path)
            .collect();
        let mut files = self.read_package(paths);
        self.files = config;
        for file in &mut files {
            file.test = true;
        }
        files
    }

    /// Loads and follows the package an import names by its path (§3.4), or reports
    /// why it cannot.
    fn import_package(&mut self, id: FileId, import: &ast::Import) {
        let path = import.path.as_str();
        if path.is_empty() {
            // An empty or interpolated path, which the parser reported.
            return;
        }
        // First, so a script's directory is never listed, not even for a suggestion.
        if self.script {
            let what = format!("the package \"{path}\"");
            self.refuse(id, import, single_file(import.path_span, &what));
            return;
        }
        if let Some(diagnostic) = check_path(path, import.path_span) {
            self.refuse(id, import, diagnostic);
            return;
        }
        if self.tree.get(path).is_some_and(|f| f.path.is_some()) {
            self.follow(Node::Tree(path.into()), id, import.path_span);
            return;
        }
        if self.clashed.contains(path) {
            self.refused.insert((id, import.span));
            return;
        }
        if self.too_deep(id, import, path) {
            return;
        }
        let dir = self.root.join(path);
        let paths = match self.package_dir(path, &dir, import.path_span) {
            Ok(paths) => paths,
            Err(diagnostic) => {
                if let Some(diagnostic) = diagnostic {
                    self.push(id, diagnostic);
                }
                self.refused.insert((id, import.span));
                return;
            }
        };
        if let Some(diagnostic) = self.clash(path, &dir, None, import.path_span) {
            self.clashed.insert(path.into());
            self.refuse(id, import, diagnostic);
            return;
        }
        let files = self.read_package(paths);
        self.first_import
            .insert(path.into(), (id, import.path_span));
        self.tree.insert(
            path.into(),
            Found {
                dir,
                path: Some(path.into()),
                files,
            },
        );
        self.follow(Node::Tree(path.into()), id, import.path_span);
    }

    /// The package files of `dir`, the directory import path `path` names, or why it is
    /// not a package: an error at `span`, or `None` when it could not be listed, which
    /// is reported already.
    fn package_dir(
        &mut self,
        path: &str,
        dir: &Path,
        span: Span,
    ) -> Result<Vec<PathBuf>, Option<Diagnostic>> {
        if !self.files.is_dir(dir) {
            let mut diagnostic = Diagnostic::error(
                span,
                format!("no package directory \"{path}\" under the config root"),
            );
            let importable = self.importable();
            let names: Vec<&str> = importable.iter().map(String::as_str).collect();
            diagnostic = diagnostic.hint(match nearest(path, &names) {
                Some(near) => format!("did you mean import \"{near}\"?"),
                None => "create the directory, or import one the note lists".to_owned(),
            });
            return Err(Some(diagnostic.note(importable_note(&importable))));
        }
        // Every segment names a package, so an identity is a valid git ref and holds no `.`
        // in its package part.
        if let Some(segment) = path.split('/').find(|segment| !is_package_name(segment)) {
            return Err(Some(directory_name_error(path, segment, span)));
        }
        let Some(entries) = self.list(dir) else {
            return Err(None);
        };
        let paths: Vec<PathBuf> = entries
            .into_iter()
            .filter(Entry::is_package_file)
            .map(|entry| entry.path)
            .collect();
        if paths.is_empty() {
            let note = importable_note(&self.importable());
            return Err(Some(
                Diagnostic::error(
                    span,
                    format!("\"{path}/\" holds no .afk file, so it is not a package"),
                )
                .hint("add a .afk file to it, or import a directory the note lists")
                .note(note),
            ));
        }
        Ok(paths)
    }

    /// The directories directly under the root that an import could name, in name
    /// order: each a valid package name holding a package file, `plugins/` aside.
    fn importable(&self) -> Vec<String> {
        let Ok(entries) = self.files.list(&self.root) else {
            return Vec::new();
        };
        entries
            .into_iter()
            .filter(|entry| {
                entry.kind == EntryKind::Dir
                    && entry.name != PLUGINS_DIR
                    && entry.name != collection::RUNTIME
            })
            .filter_map(|entry| {
                let name = entry.name.to_str().filter(|name| is_package_name(name))?;
                let files = self.files.list(&entry.path).ok()?;
                files
                    .iter()
                    .any(Entry::is_package_file)
                    .then(|| name.to_owned())
            })
            .collect()
    }

    /// The error for loading package `name` from `dir`, imported at `span`, when a
    /// loaded package already has that name, since identities are `package.name`
    /// (§3.6). `name` is a tree package's import path or a conf pack's leaf, so a clash
    /// is two conf packs sharing a leaf, or a conf pack against a directory at the root of
    /// that name. `pack` is the conf pack being loaded, if it is one.
    fn clash(&self, name: &str, dir: &Path, pack: Option<usize>, span: Span) -> Option<Diagnostic> {
        let (first_dir, first_pack) = match (self.tree.get(name), self.packs.get(name)) {
            (Some(found), _) => (&found.dir, None),
            (None, Some((index, found))) => (&found.dir, Some(*index)),
            (None, None) => return None,
        };
        let (first, second) = (self.display_dir(first_dir), self.display_dir(dir));
        let mut diagnostic = Diagnostic::error(
            span,
            format!("two packages named \"{name}\": {first} and {second}"),
        );
        diagnostic = diagnostic.note(match self.first_import.get(name) {
            Some(&(id, at)) => format!("{first} is loaded first {}", self.at(id, at)),
            None => format!("{first} is package main, the entry file's directory"),
        });
        for index in [first_pack, pack].into_iter().flatten() {
            let plugin = &self.opts.installed[index].name;
            diagnostic = diagnostic.note(format!(
                "\"{plugin}\" is a conf pack, and its package is its leaf"
            ));
        }
        Some(diagnostic.hint(match (first_pack, pack) {
            _ if name == MAIN => "a conf pack whose leaf is main cannot be imported",
            (Some(_), Some(_)) => "two conf packs sharing a leaf cannot both be imported",
            _ => {
                "a conf pack's package is named by its leaf, as a directory at the config root is, and no two loaded packages may share a name: rename the directory"
            }
        }))
    }

    /// Checks that a std import names `afkd` or a package of the collections (§3.4), and
    /// reports the runtime's own package imported as `core` or `core:daemon`, a service kind
    /// imported from `core`, an agent kind from `vendor` and a library package from `core`; it
    /// reads nothing.
    fn import_std(&mut self, id: FileId, import: &ast::Import) {
        // The resolver reports it, once it knows the file's services, or the calls it reads
        // off a gone package.
        if import.path == collection::SCHEDULE || collection::gone(&import.path) {
            return;
        }
        // An import of a path that means the runtime package still binds it, so its uses
        // report nothing more.
        if collection::moved_runtime(&import.path).is_some() {
            let alias = import.alias.as_ref().map(|a| a.name.as_str());
            self.push(
                id,
                collection::runtime_moved(import.span, &import.path, alias),
            );
            return;
        }
        if let Some(package) = collection::moved_kind(&import.path) {
            let alias = import.alias.as_ref().map(|a| a.name.as_str());
            self.push(id, collection::kind_moved(import.span, package, alias));
            return;
        }
        if let Some(decl) = collection::moved_agent(&import.path, self.opts.agents) {
            let alias = import.alias.as_ref().map(|a| a.name.as_str());
            self.push(id, collection::agent_moved(import.span, decl, alias));
            return;
        }
        if let Some(package) = collection::moved_std(&import.path) {
            let alias = import.alias.as_ref().map(|a| a.name.as_str());
            self.push(id, collection::std_moved(import.span, package, alias));
            return;
        }
        if let Err(diagnostic) = collection::find(&import.path, import.path_span, self.opts.agents)
        {
            self.refuse(id, import, diagnostic);
        }
    }

    fn import_plugin(&mut self, id: FileId, import: &ast::Import) {
        let name = import.path.as_str();
        let installed = self.opts.installed;
        let Some(index) = installed.iter().position(|p| p.name == name) else {
            let mut diagnostic = Diagnostic::error(
                import.path_span,
                format!("plugin \"{name}\" is not installed"),
            );
            let importable: Vec<&str> = installed
                .iter()
                .filter(|p| p.shape != PluginShape::Companion)
                .map(|p| p.name.as_str())
                .collect();
            if let Some(near) = nearest(name, &importable) {
                diagnostic = diagnostic.hint(format!("did you mean import \"{near}\"?"));
            }
            self.push(
                id,
                diagnostic.hint(
                    "`afk plugins` lists what is installed; `afk install <source>` adds a plugin",
                ),
            );
            return;
        };
        match installed[index].shape {
            PluginShape::Provider => {}
            PluginShape::Companion => self.push(
                id,
                Diagnostic::error(
                    import.path_span,
                    format!("companion plugin \"{name}\" cannot be imported"),
                )
                .hint(format!(
                    "a companion runs whenever it is installed; its settings live in plugins/{name}.{EXT}"
                )),
            ),
            // A conf pack is a package of config files, which a script does not load.
            PluginShape::ConfPack if self.script => {
                let what = format!("the conf pack \"{name}\"");
                self.refuse(id, import, single_file(import.path_span, &what));
            }
            PluginShape::ConfPack => match self.pack_names.get(&index) {
                Some(None) => {}
                Some(Some(_)) => self.follow(Node::Pack(index), id, import.path_span),
                None => {
                    if !self.too_deep(id, import, name)
                        && self.load_pack(index, id, import.path_span)
                    {
                        self.follow(Node::Pack(index), id, import.path_span);
                    }
                }
            },
        }
    }

    /// Whether the package `name`, its import path or a conf pack's install name, which
    /// `import` of file `id` would load next, sits
    /// past [`MAX_IMPORT_DEPTH`], which is then reported. The stack holds the path from
    /// `main` to the importing package, so its length is the new package's depth.
    fn too_deep(&mut self, id: FileId, import: &ast::Import, name: &str) -> bool {
        if self.stack.len() <= MAX_IMPORT_DEPTH {
            return false;
        }
        let chain: Vec<String> = self
            .stack
            .iter()
            .map(|node| self.node_name(node))
            .chain(std::iter::once(name.to_owned()))
            .collect();
        self.refuse(
            id,
            import,
            Diagnostic::error(
                import.path_span,
                format!(
                    "import chain deeper than {MAX_IMPORT_DEPTH}: {}",
                    chain.join(" -> ")
                ),
            )
            .hint("import the package from one nearer daemon.afk"),
        );
        true
    }

    /// Visits `node`, imported by the path at `span` of file `id`, unless it is already visited or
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
    /// `false` when its package's name is taken, so it is not loaded.
    fn load_pack(&mut self, index: usize, id: FileId, span: Span) -> bool {
        let plugin = &self.opts.installed[index];
        let leaf = plugin.leaf().to_owned();
        let dir = plugin.dir.clone();
        if let Some(diagnostic) = self.clash(&leaf, &dir, Some(index), span) {
            self.push(id, diagnostic);
            self.pack_names.insert(index, None);
            return false;
        }
        // A pack installed on disk is read from there, even under a config held in memory: its
        // directory is the caller's, never a path the config names.
        let config = self.files;
        self.files = config.holding(&dir);
        let paths: Vec<PathBuf> = self
            .list(&dir)
            .unwrap_or_default()
            .into_iter()
            .filter(Entry::is_package_file)
            .map(|entry| entry.path)
            .collect();
        let files = self.read_package(paths);
        self.files = config;
        self.first_import.insert(leaf.clone(), (id, span));
        self.pack_names.insert(index, Some(leaf.clone()));
        self.packs.insert(
            leaf,
            (
                index,
                Found {
                    dir,
                    path: None,
                    files,
                },
            ),
        );
        true
    }

    fn finish(mut self) -> Program {
        let tree = std::mem::take(&mut self.tree);
        let packs = std::mem::take(&mut self.packs);
        let loaded = tree
            .into_iter()
            .map(|(name, found)| (name, PackageOrigin::Tree, found))
            .chain(packs.into_iter().map(|(name, (index, found))| {
                let plugin = self.opts.installed[index].name.clone();
                (name, PackageOrigin::ConfPack { plugin }, found)
            }))
            .collect::<Vec<_>>();
        let mut packages = BTreeMap::new();
        for (name, origin, mut found) in loaded {
            let mut files = Vec::new();
            if self.opts.tests == Tests::Skip {
                found
                    .files
                    .iter_mut()
                    .for_each(|file| drop_tests(&mut file.parsed));
            } else {
                // The examples in the descriptions are tests of their package (§19.1).
                for file in &mut found.files {
                    let relative = file.path.strip_prefix(&found.dir).unwrap_or(&file.path);
                    let shown = relative.to_string_lossy().replace('\\', "/");
                    let source = self.sources[file.id.0].text();
                    add_examples(source, &shown, &mut file.parsed, self.opts.agents);
                }
            }
            // What a package file sees leaves out what its test files declare (§3.8).
            let tops = top_level_names(&found.files, false);
            let test_tops = top_level_names(&found.files, true);
            for Candidate {
                id,
                path,
                parsed,
                test,
            } in found.files
            {
                for diagnostic in parsed.diagnostics {
                    self.push(id, diagnostic);
                }
                let imports = FileImports::of(id, &parsed.file, &self.refused, self.opts.agents);
                let mut ast = parsed.file;
                let seen = if test { &test_tops } else { &tops };
                settle_agent_decls(&mut ast, &imports, seen, self.opts);
                files.push(LoadedFile {
                    id,
                    path,
                    ast,
                    imports,
                    test,
                });
            }
            let package = LoadedPackage {
                name: name.clone(),
                dir: found.dir,
                path: found.path,
                origin,
                files,
            };
            packages.insert(name, package);
        }
        self.check_daemon_blocks(&packages);
        self.check_service_dirs(&packages);
        self.check_test_files(&packages);
        let plugin_config_paths = self
            .opts
            .installed
            .iter()
            .filter(|p| matches!(p.shape, PluginShape::Companion | PluginShape::Provider))
            .filter_map(|p| Some((p.name.clone(), self.plugin_config_path(p)?)))
            .collect();
        let plugin_configs = self.plugin_configs(&plugin_config_paths);
        self.diags
            .sort_by_key(|d| (d.file, d.diagnostic.span.start));
        Program {
            root: self.root,
            script: self.script,
            sources: self.sources,
            packages,
            plugin_configs,
            plugin_config_paths,
            diagnostics: self.diags,
            agents: self.opts.agents,
        }
    }

    /// At most one `daemon` block, and only in package main (§17.1).
    fn check_daemon_blocks(&mut self, packages: &BTreeMap<String, LoadedPackage>) {
        let mut first: Option<(FileId, Span)> = None;
        for package in packages.values() {
            // A test file's `daemon` block is refused by `check_test_files`.
            for file in package.files.iter().filter(|file| !file.test) {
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

    /// A top-level service of `main` is named `name`, and runs under `runs/name/`; a loaded
    /// package whose path starts with `name/` keeps its runs in `runs/name/…` too, where
    /// the listing of runs would never find them. Reported at the package's first import.
    fn check_service_dirs(&mut self, packages: &BTreeMap<String, LoadedPackage>) {
        let Some(main) = packages.get(MAIN) else {
            return;
        };
        let services: HashSet<&str> = main
            .files
            .iter()
            .filter(|file| !file.test)
            .flat_map(|file| top_decls(&file.ast))
            .filter(|decl| is_service(decl))
            .map(|decl| decl.name.name.as_str())
            .collect();
        if services.is_empty() {
            return;
        }
        for (name, package) in packages {
            if package.path.is_none() {
                continue;
            }
            let Some((first, _)) = name.split_once('/') else {
                continue;
            };
            let (true, Some(&(id, at))) = (services.contains(first), self.first_import.get(name))
            else {
                continue;
            };
            self.push(
                id,
                Diagnostic::error(
                    at,
                    format!(
                        "the service \"{first}\" and the package \"{name}\" share runs/{first}/"
                    ),
                )
                .hint("rename the service or the directory"),
            );
        }
    }

    /// A test file declares only tests, procs other than `main`, and constants (§3.8): each
    /// other declaration, and a `daemon` block, is refused at its name.
    fn check_test_files(&mut self, packages: &BTreeMap<String, LoadedPackage>) {
        for package in packages.values() {
            for file in package.files.iter().filter(|file| file.test) {
                for item in &file.ast.items {
                    let (span, hint) = match item {
                        Item::Decl(decl) if test_file_holds(decl) => continue,
                        Item::Decl(decl) if is_main(decl) => (
                            decl.name.span,
                            "a test file's procs help its tests; rename main".to_owned(),
                        ),
                        Item::Decl(decl) => (
                            decl.name.span,
                            format!("move {} into a file of the package", decl.name.name),
                        ),
                        Item::Daemon(daemon) => (
                            Span::new(daemon.span.start, daemon.span.start + "daemon".len()),
                            "move it into a file of the package".to_owned(),
                        ),
                        Item::Test(_) => continue,
                    };
                    self.push(
                        file.id,
                        Diagnostic::error(
                            span,
                            "a test file declares only tests, procs and constants",
                        )
                        .hint(hint),
                    );
                }
            }
        }
    }

    /// Where `plugin`'s config file is read from (§16.4): beside its install directory, or,
    /// for a config held in memory and a plugin installed on the disk, at
    /// `plugins/@scope/name.afk` among the config's own files. So each configuration a joined
    /// machine runs sets its own, and none reads the machine's.
    fn plugin_config_path(&self, plugin: &InstalledPlugin) -> Option<PathBuf> {
        match self.files {
            Tree::Memory(_) if plugin.dir.is_absolute() => Some(
                self.root
                    .join(PLUGINS_DIR)
                    .join(format!("{}.{EXT}", plugin.name)),
            ),
            _ => plugin.config_path(),
        }
    }

    /// Reads each installed companion's and provider's config file (§16.4) at its path in
    /// `paths`, and warns about every other `plugins/@scope/name.afk`: nothing reads one
    /// for a plugin that is not installed or a conf pack (§16.4, §16.6). A script's
    /// directory is not the config root, so it is not searched for them (§3.7).
    fn plugin_configs(
        &mut self,
        paths: &BTreeMap<String, PathBuf>,
    ) -> BTreeMap<String, SettingsFile> {
        let mut configs = BTreeMap::new();
        let installed = self.opts.installed;
        for plugin in installed
            .iter()
            .filter(|p| matches!(p.shape, PluginShape::Companion | PluginShape::Provider))
        {
            let Some(path) = paths.get(&plugin.name) else {
                continue;
            };
            let Some(mut settings) =
                load_settings_in(self.files, path, &self.display(path), self.opts.agents)
            else {
                continue;
            };
            let id = self.add_source(settings.source.clone());
            for diagnostic in &settings.diagnostics {
                self.push(id, diagnostic.clone());
            }
            settings.file = Some(id);
            configs.insert(plugin.name.clone(), settings);
        }
        let strays = if self.script {
            Vec::new()
        } else {
            self.plugin_files()
        };
        for (name, path) in strays {
            let (why, hint) = match installed.iter().find(|p| p.name == name).map(|p| p.shape) {
                Some(PluginShape::Companion | PluginShape::Provider) => continue,
                Some(PluginShape::ConfPack) => (
                    format!("{name} is a conf pack, which reads no config file"),
                    "its settings are its own config files".into(),
                ),
                None => (
                    format!("no plugin {name} is installed"),
                    "install the plugin, or delete the file".into(),
                ),
            };
            self.warn_ignored(&path, &why, hint);
        }
        configs
    }

    /// Warns that nothing reads the file at `path`, because of `why`.
    fn warn_ignored(&mut self, path: &Path, why: &str, hint: String) {
        // Not read: the warning is about the file, not its text.
        let id = self.add_source(SourceFile::new(self.display(path), ""));
        self.push(
            id,
            Diagnostic::warning(
                Lint::UnreadFile,
                Span::default(),
                format!("{why}, so this file is ignored"),
            )
            .hint(hint),
        );
    }

    /// Every `plugins/@scope/name.afk` under the root, as `(@scope/name, path)`, in
    /// name order.
    fn plugin_files(&self) -> Vec<(String, PathBuf)> {
        let sorted = |dir: &Path| self.files.list(dir).unwrap_or_default();
        let mut out = Vec::new();
        for scope in sorted(&self.root.join(PLUGINS_DIR)) {
            let scope_name = scope.name.to_string_lossy().into_owned();
            if !scope_name.starts_with('@') {
                continue;
            }
            for file in sorted(&scope.path) {
                let stem = file.path.file_stem().and_then(OsStr::to_str);
                let is_file = file.kind == EntryKind::File && has_ext(&file.path, EXT);
                if let (Some(stem), true) = (stem, is_file) {
                    out.push((format!("{scope_name}/{stem}"), file.path));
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

/// The last segment of an import path, the name its import binds in its file (§3.1), or of a
/// plugin's install name, which is a conf pack's package name (§16.2). A tree package's name
/// is its whole path.
pub(crate) fn leaf(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The names a package's files declare at top level, which every file of it sees (§3.5): the
/// package files' alone, or, for a test file's view (§3.8), its test files' too.
fn top_level_names(files: &[Candidate], with_tests: bool) -> HashSet<String> {
    files
        .iter()
        .filter(|candidate| with_tests || !candidate.test)
        .flat_map(|candidate| &candidate.parsed.file.items)
        .filter_map(|item| match item {
            Item::Decl(decl) => Some(decl.name.name.clone()),
            Item::Daemon(_) | Item::Test(_) => None,
        })
        .collect()
}

/// Adds a test to `parsed`, a file read from `src` and shown as `file`, for each ```` ```afk
/// test ```` example in the description of a top-level declaration (§19.1), before the
/// declaration, so the tests stay in source order. The test is named for the declaration and
/// the line of the example's opening fence, `is_conventional (commits.afk:62)`, and the
/// diagnostics of its syntax are the file's.
pub(crate) fn add_examples(
    src: &str,
    file: &str,
    parsed: &mut Parsed,
    agents: &'static [AgentDecl],
) {
    let items = std::mem::take(&mut parsed.file.items);
    let mut with = Vec::with_capacity(items.len());
    for item in items {
        if let Item::Decl(decl) = &item {
            for example in doctest::examples(src, decl.trivia.doc_lines()) {
                let mut read = parse(&example.masked, agents);
                parsed.diagnostics.append(&mut read.diagnostics);
                for item in read.file.items {
                    if let Item::Test(mut test) = item {
                        test.name = format!("{} ({file}:{})", decl.name.name, example.line);
                        with.push(Item::Test(test));
                    }
                }
            }
        }
        with.push(item);
    }
    parsed.file.items = with;
}

/// Drops the test blocks of a parsed file, and the diagnostics inside them: a load that
/// skips tests (§3.3) reads none, so a block that does not parse breaks nothing.
fn drop_tests(parsed: &mut Parsed) {
    let spans: Vec<Span> = parsed
        .file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Test(test) => Some(test.span),
            _ => None,
        })
        .collect();
    if spans.is_empty() {
        return;
    }
    parsed
        .file
        .items
        .retain(|item| !matches!(item, Item::Test(_)));
    parsed.diagnostics.retain(|diagnostic| {
        !spans
            .iter()
            .any(|span| span.start <= diagnostic.span.start && diagnostic.span.end <= span.end)
    });
}

/// Settles each declaration of `file` the parser read as an agent by its call's shape
/// (§9.1): one whose call's leaf is a parameter, a local or a top-level declaration of its
/// package (`tops`), or which an import of the file binds to no agent kind, declares a
/// constant, and is checked as one (§4.1).
fn settle_agent_decls(
    file: &mut ast::File,
    imports: &FileImports,
    tops: &HashSet<String>,
    opts: &LoadOptions<'_>,
) {
    let mut walk = AgentDecls {
        imports,
        tops,
        installed: opts.installed,
        agents: opts.agents,
        locals: Vec::new(),
    };
    for item in &mut file.items {
        match item {
            Item::Decl(decl) => walk.decl(decl),
            Item::Daemon(daemon) => walk.body(&mut daemon.body),
            Item::Test(test) => walk.scoped(std::iter::empty(), &mut test.body),
        }
    }
}

/// The walk [`settle_agent_decls`] makes over one file.
struct AgentDecls<'a> {
    /// The file's imports.
    imports: &'a FileImports,
    /// The top-level names of the file's package, every file's.
    tops: &'a HashSet<String>,
    /// The installed plugins, which tell a conf pack from the rest.
    installed: &'a [InstalledPlugin],
    /// The agent kinds the load declares.
    agents: &'static [AgentDecl],
    /// The parameters, locals and loop variables in scope where the walk stands.
    locals: Vec<String>,
}

impl AgentDecls<'_> {
    /// A declaration, top-level or local (§4.4).
    fn decl(&mut self, decl: &mut ast::Decl) {
        if let Some(call) = self.constant_call(&mut decl.value) {
            decl.value = ast::DeclValue::Const(call);
        }
        match &mut decl.value {
            ast::DeclValue::Def(def) => {
                if let Some(body) = &mut def.body {
                    self.body(body);
                }
            }
            ast::DeclValue::Proc(proc) => {
                let params = proc.params.iter().map(|param| param.name.name.clone());
                self.scoped(params, &mut proc.body);
            }
            ast::DeclValue::StructBody(body) => self.body(&mut body.body),
            ast::DeclValue::Const(_)
            | ast::DeclValue::Struct(_)
            | ast::DeclValue::Enum(_)
            | ast::DeclValue::Alias(_) => {}
        }
    }

    /// Takes the call out of `value` when it is an agent's and makes none.
    fn constant_call(&self, value: &mut ast::DeclValue) -> Option<ast::Expr> {
        let ast::DeclValue::Def(def) = value else {
            return None;
        };
        if def.kind != ast::DefKind::Agent || self.makes_agent(def.call.as_deref()?) {
            return None;
        }
        def.call.take().map(|call| *call)
    }

    /// Whether `call`, shaped like a call that makes an agent, makes one (§9.1):
    /// a declared kind's, `claude.agent(…)`, does, and so does a call whose leaf an import
    /// binds to an agent package or a plugin, or which nothing binds, whose kind the resolver
    /// then reports unknown. A leaf that is a parameter, a local or a top-level declaration of
    /// the package makes none.
    fn makes_agent(&self, call: &ast::Expr) -> bool {
        let Some(made) = ast::agent_callee(call) else {
            return true;
        };
        if self.locals.iter().any(|local| local == made.leaf) || self.tops.contains(made.leaf) {
            return false;
        }
        if made.kind.is_none() && agent::find(self.agents, made.leaf).is_some() {
            return true;
        }
        self.imports
            .binds_agent_kind(made.leaf, self.installed)
            .unwrap_or(true)
    }

    fn body(&mut self, body: &mut ast::Body) {
        for setting in &mut body.settings {
            match &mut setting.value {
                ast::SettingValue::Block(block) => self.block(block),
                ast::SettingValue::Slot(slot) => {
                    let params = slot.params.iter().map(|param| param.name.name.clone());
                    self.scoped(params, &mut slot.body);
                }
                ast::SettingValue::Body(body) => self.body(body),
                ast::SettingValue::Expr(_) | ast::SettingValue::Jitter { .. } => {}
            }
        }
    }

    /// Walks `block` with `names` in scope, and only there.
    fn scoped(&mut self, names: impl Iterator<Item = String>, block: &mut ast::Block) {
        let outer = self.locals.len();
        self.locals.extend(names);
        self.block(block);
        self.locals.drain(outer..);
    }

    /// A block, whose locals are in scope from their statement to its end.
    fn block(&mut self, block: &mut ast::Block) {
        let outer = self.locals.len();
        for stmt in &mut block.stmts {
            self.stmt(stmt);
        }
        self.locals.drain(outer..);
    }

    /// A statement, the locals it declares put in scope for the caller to drop.
    fn stmt(&mut self, stmt: &mut ast::Stmt) {
        for value in stmt.exprs_mut() {
            self.expr(value);
        }
        match &mut stmt.kind {
            ast::StmtKind::Let { name, .. } => self.locals.push(name.name.clone()),
            ast::StmtKind::LetMany { names, .. } => {
                self.locals
                    .extend(names.iter().map(|bound| bound.name.name.clone()));
            }
            ast::StmtKind::If(stmt) => self.if_stmt(stmt),
            ast::StmtKind::Match(stmt) => self.match_stmt(stmt),
            ast::StmtKind::For(stmt) => self.for_stmt(stmt),
            ast::StmtKind::Parallel { body, .. } => self.parallel(body),
            ast::StmtKind::With { body, .. }
            | ast::StmtKind::Jailed { body, .. }
            | ast::StmtKind::Block(body) => self.block(body),
            ast::StmtKind::Decl(decl) => self.decl(decl),
            ast::StmtKind::Assign { .. }
            | ast::StmtKind::AssignMany { .. }
            | ast::StmtKind::Return(_)
            | ast::StmtKind::Break
            | ast::StmtKind::Continue
            | ast::StmtKind::Expr(_)
            | ast::StmtKind::Shell(_) => {}
        }
    }

    /// The blocks of each `if`, `match` or `with` value in `expr`.
    fn expr(&mut self, expr: &mut ast::Expr) {
        match &mut expr.kind {
            ast::ExprKind::If(stmt) => self.if_stmt(stmt),
            ast::ExprKind::Match(stmt) => self.match_stmt(stmt),
            ast::ExprKind::With(with) => self.block(&mut with.body),
            ast::ExprKind::Jailed(jailed) => self.block(&mut jailed.body),
            ast::ExprKind::Parallel(parallel) => self.parallel(&mut parallel.body),
            // A proc written inline: its parameters are in scope in its body.
            ast::ExprKind::Proc(proc) => {
                let params = proc.params.iter().map(|param| param.name.name.clone());
                self.scoped(params, &mut proc.body);
            }
            _ => {}
        }
        for inner in expr.subexprs_mut() {
            self.expr(inner);
        }
    }

    /// The branches of a `parallel`, a statement or a value.
    fn parallel(&mut self, body: &mut ast::ParallelBody) {
        match body {
            ast::ParallelBody::Block(block) => self.block(block),
            ast::ParallelBody::For(stmt) => self.for_stmt(stmt),
        }
    }

    fn if_stmt(&mut self, stmt: &mut ast::IfStmt) {
        let mut at = stmt;
        loop {
            // A pattern head's names are in scope in its block alone.
            let outer = self.locals.len();
            let names: Vec<String> = at.bindings().into_iter().map(|b| b.name.clone()).collect();
            self.locals.extend(names);
            self.block(&mut at.then);
            self.locals.drain(outer..);
            match &mut at.else_ {
                Some(ast::Else::If(next)) => at = next,
                Some(ast::Else::Block(block)) => break self.block(block),
                None => break,
            }
        }
    }

    /// A `match`'s arms, each with the names its pattern binds in scope.
    fn match_stmt(&mut self, stmt: &mut ast::MatchStmt) {
        for index in 0..stmt.arms.len() {
            let outer = self.locals.len();
            // The last arm's bare word is taken as bound, which it is unless it names a
            // member, and the walk has no enums to tell.
            let names: Vec<String> = stmt
                .may_bind(index)
                .into_iter()
                .map(|b| b.name.clone())
                .collect();
            self.locals.extend(names);
            if let Some(guard) = &mut stmt.arms[index].guard {
                self.expr(guard);
            }
            self.stmt(&mut stmt.arms[index].body);
            self.locals.drain(outer..);
        }
    }

    /// A loop, whose variables are in scope in its body.
    fn for_stmt(&mut self, stmt: &mut ast::ForStmt) {
        let binds = stmt.head.binds.iter().map(|bind| bind.name.clone());
        self.scoped(binds, &mut stmt.body);
    }
}

/// Why `path`, a non-empty package import path, cannot name a directory under the
/// config root (§3.4): an error at `span`, or `None` when it is well formed.
pub(crate) fn check_path(path: &str, span: Span) -> Option<Diagnostic> {
    let segments: Vec<&str> = path.split('/').collect();
    if segments.contains(&"..") {
        return Some(
            Diagnostic::error(span, "an import path cannot go up with \"..\"")
                .hint("import paths start at the config root, whichever file imports them"),
        );
    }
    let malformed = if path.starts_with('/') {
        Some("an import path is relative to the config root")
    } else if path.ends_with('/') {
        Some("an import path has no trailing \"/\"")
    } else if segments.iter().any(|s| s.is_empty() || *s == ".") {
        Some("an import path has no empty or \".\" segments")
    } else {
        None
    };
    if let Some(message) = malformed {
        let cleaned: Vec<&str> = segments
            .into_iter()
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        let diagnostic = Diagnostic::error(span, message);
        return Some(if cleaned.is_empty() {
            diagnostic.hint("name a directory under the config root, as in import \"shared\"")
        } else {
            diagnostic.hint(format!("write import \"{}\"", cleaned.join("/")))
        });
    }
    if segments[0] == PLUGINS_DIR {
        let plugin = match segments.as_slice() {
            [_, scope, name, ..] if scope.starts_with('@') => format!("{scope}/{name}"),
            _ => "@scope/name".into(),
        };
        return Some(
            Diagnostic::error(span, "plugins/ holds installed plugins, not packages")
                .hint(format!("import a plugin by its name: import \"{plugin}\"")),
        );
    }
    if leaf(path) == MAIN {
        return Some(
            Diagnostic::error(span, "`main` cannot be imported").hint(
                "package main is the entry file's directory; move what others need into a package of its own",
            ),
        );
    }
    None
}

/// The error for directory `path`, one of whose segments, `name`, is not a package name
/// (§3.1), at `span`.
fn directory_name_error(path: &str, name: &str, span: Span) -> Diagnostic {
    let (why, hint) = if is_reserved_word(name) {
        ("is a reserved word", "rename the directory".to_owned())
    } else {
        let words: String = name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let hint = match Case::Lower.fix(&words) {
            Some(fix) if is_identifier(&fix) && !is_reserved_word(&fix) => {
                format!("rename the directory to \"{fix}\"")
            }
            _ => "rename the directory to a lower_snake name".into(),
        };
        ("is not a lower_snake name", hint)
    };
    Diagnostic::error(
        span,
        format!("directory \"{path}/\" cannot be a package: \"{name}\" {why}"),
    )
    .hint(hint)
}

/// The error for an import at `span` of `what`, a package or a conf pack, in a script,
/// which loads no file but itself (§3.7).
fn single_file(span: Span, what: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("a script is a single file: it cannot import {what}"),
    )
    .hint("a script imports std packages and installed plugins; copy what it needs into this file")
}

/// The note listing `importable`, the directories an import could name.
fn importable_note(importable: &[String]) -> String {
    if importable.is_empty() {
        "the config root has no package directories".into()
    } else {
        format!("importable directories: {}", importable.join(", "))
    }
}

/// Where [`load_from`] reads a config tree's files and directories.
#[derive(Debug, Clone, Copy)]
pub enum Tree<'a> {
    /// The file system, symlinks followed.
    Disk,
    /// Files held in memory, keyed by their `/`-separated path from the config root, the
    /// directory of the entry file: `daemon.afk`, `tools/tools.afk`. A directory is
    /// any proper prefix of a key that ends at a `/`, so there is no empty directory.
    /// A path that climbs out of the root or is absolute names nothing.
    Memory(&'a BTreeMap<String, String>),
}

impl Tree<'_> {
    /// The tree an installed plugin's directory `dir` is read from: the disk for an absolute
    /// one, where afkd installs plugins, else this tree, as a browser's stand-ins sit in it.
    fn holding(self, dir: &Path) -> Self {
        if dir.is_absolute() {
            Tree::Disk
        } else {
            self
        }
    }

    /// Reads `path` as UTF-8 text.
    fn read(self, path: &Path) -> Result<String, Unread> {
        let cannot = |err: io::Error| Unread {
            message: format!("cannot read the file: {err}"),
            hint: None,
            missing: err.kind() == io::ErrorKind::NotFound,
        };
        let too_large = || Unread {
            message: "file larger than 4 MiB".into(),
            hint: Some("split it into several files in the same directory"),
            missing: false,
        };
        let bytes = match self {
            Tree::Disk => {
                // Read one byte past the limit at most, whatever the file claims to
                // hold: a FIFO or a device has no length to check first.
                let mut bytes = Vec::new();
                fs::File::open(path)
                    .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
                    .map_err(cannot)?;
                bytes
            }
            Tree::Memory(files) => {
                let text = memory_key(path)
                    .and_then(|key| files.get(&key))
                    .ok_or_else(|| cannot(io::ErrorKind::NotFound.into()))?;
                return if text.len() as u64 > MAX_FILE_BYTES {
                    Err(too_large())
                } else {
                    Ok(text.clone())
                };
            }
        };
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(too_large());
        }
        String::from_utf8(bytes).map_err(|_| Unread {
            message: "the file is not UTF-8 text".into(),
            hint: Some("save it as UTF-8"),
            missing: false,
        })
    }

    /// `dir`'s entries in name order.
    fn list(self, dir: &Path) -> io::Result<Vec<Entry>> {
        let files = match self {
            Tree::Disk => return list_dir(dir),
            Tree::Memory(files) => files,
        };
        let key = memory_key(dir).ok_or(io::ErrorKind::NotFound)?;
        let mut kinds: BTreeMap<&str, EntryKind> = BTreeMap::new();
        for path in files.keys() {
            let rest = match key.as_str() {
                "" => Some(path.as_str()),
                key => path
                    .strip_prefix(key)
                    .and_then(|rest| rest.strip_prefix('/')),
            };
            let Some(rest) = rest else {
                continue;
            };
            let (name, kind) = match rest.split_once('/') {
                Some((name, _)) => (name, EntryKind::Dir),
                None => (rest, EntryKind::File),
            };
            kinds.insert(name, kind);
        }
        if kinds.is_empty() && !key.is_empty() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(kinds
            .into_iter()
            .map(|(name, kind)| Entry {
                name: name.into(),
                path: dir.join(name),
                kind,
            })
            .collect())
    }

    /// Whether `path` is a file: on disk symlinks followed, in memory a key of the map.
    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn is_file(self, path: &Path) -> bool {
        match self {
            Tree::Disk => path.is_file(),
            Tree::Memory(files) => memory_key(path).is_some_and(|key| files.contains_key(&key)),
        }
    }

    /// Whether `path` is a directory.
    fn is_dir(self, path: &Path) -> bool {
        match self {
            Tree::Disk => fs::metadata(path).is_ok_and(|meta| meta.is_dir()),
            Tree::Memory(files) => match memory_key(path) {
                Some(key) if key.is_empty() => true,
                Some(key) => files.keys().any(|path| {
                    path.strip_prefix(&key)
                        .is_some_and(|rest| rest.starts_with('/'))
                }),
                None => false,
            },
        }
    }
}

/// `path` as a [`Tree::Memory`] key: its components `/`-joined, `.` dropped; the root
/// is the empty key. `None` for a path a memory tree cannot hold: one that is absolute,
/// climbs out with `..`, or is not UTF-8.
fn memory_key(path: &Path) -> Option<String> {
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => segments.push(segment.to_str()?),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(segments.join("/"))
}

/// `dir`'s entries on disk, in name order.
fn list_dir(dir: &Path) -> io::Result<Vec<Entry>> {
    let mut entries = fs::read_dir(dir)?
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
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

/// What `path`, listed with `file_type`, is: a symlink counts as what it points to. A
/// dangling one counts as a file, so a `.afk` one is reported as unreadable.
fn entry_kind(path: &Path, file_type: fs::FileType) -> EntryKind {
    let (is_dir, is_file) = if file_type.is_symlink() {
        match fs::metadata(path) {
            Ok(meta) => (meta.is_dir(), meta.is_file()),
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
        EntryKind::Other
    }
}
