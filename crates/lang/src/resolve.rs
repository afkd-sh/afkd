//! Name resolution (reference §1.4, §1.6, §12.6, §4.3, §4.4, §13.1, §13.2): the §16.3
//! "Names" checks, and the driver of the load-time evaluation in [`consts`](crate::consts).
//! [`resolve`] binds each file's imports, builds every package's top-level table,
//! evaluates the constants lazily so one may read another declared after it, then walks
//! the code with a scope stack. A failed import still binds its name, to nothing, so
//! nothing cascades; the decisions the spec leaves to the resolver are pinned by its
//! tests.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::path::Path;
use std::sync::Arc;

use crate::agent::AgentDecl;
use crate::ast::{
    self, kind_spelled, kind_written, AgentCallee, AssignOp, Block, Body, DeclValue, DefKind,
    Definition, Else, Expr, ExprKind, ForIter, ForStmt, Ident, IfStmt, Item, KindForm, MatchStmt,
    Member, ParallelBody, QName, SettingValue, ShellLine, Stmt, StmtKind, StrLit, StrPart,
    TypeKind,
};
use crate::check::{check, CheckOptions};
use crate::collection::{self, PackageRef, StdBindings, StdFix, StdFixKey, StdType};
use crate::consts::{Fakes, LoadSite, Memo, ReadBudget, Size, Value, Zone};
use crate::diag::{Diagnostic, Lint, Severity, Span};
use crate::frames::{Folded, Frames, Named};
use crate::inspected::Inspected;
use crate::naming::{self, Case};
use crate::package::{
    is_main, leaf, settle, test_file_holds, FileDiagnostic, FileId, InstalledPlugin, LoadedFile,
    PackageOrigin, PluginShape, Program, Tests, MAIN,
};
use crate::parser::{self, LIST_TYPE, MAP_TYPE, PRIMITIVE_TYPES};
use crate::positionals;
use crate::printer;
use crate::proc_lines;
use crate::returns;
use crate::schema::{listed_scratch, or_list, PluginSchema, Schemas, StructSchema, TRIGGER_KINDS};
use crate::stdlib;
use crate::suggest::{
    habit_hint, nearest, shortened, snippet, struct_literal_hint, BODY_AT_TOP_LEVEL,
};
use crate::types::{type_vars, EnumType, Type, TypeVar};

pub(crate) use alias::{header_read, named_in, AliasEnds};

mod alias;
mod named;

/// The name of the built-in jail (§8.3): a jail no program declares, which runs its
/// code in place.
pub const UNCONFINED: &str = "unconfined";

/// The prelude words (§14.1), its functions.
pub(crate) const PRELUDE: [&str; 10] = [
    "sh", "exec", "queue", "unqueue", "len", "int", "float", "fail", "inspect", "ok",
];

/// The boolean literals, which a did-you-mean for an unknown name offers (§2.6).
pub(crate) const LITERALS: [&str; 2] = ["true", "false"];

/// §2.5's reserved words: the keywords, the definition kinds and the prelude. A std
/// package's name is not one: it is bound only where it is imported (§3.4).
const RESERVED: [&str; 36] = [
    "package", "import", "proc", "if", "else", "match", "for", "in", "return", "break", "continue",
    "with", "jailed", "parallel", "struct", "enum", "true", "false", "nil", "self", "mut", "ask",
    "test", "agent", "jail", "queue", "unqueue", "service", "sh", "exec", "len", "int", "float",
    "fail", "inspect", "ok",
];

/// Whether a bare word in a type position names a primitive type (§5.1).
fn is_primitive(word: &str) -> bool {
    PRIMITIVE_TYPES
        .iter()
        .any(|(primitive, _)| *primitive == word)
}

/// What a settings body's header names, for a hint where it names something else (§5.3).
const STRUCT_HINT: &str =
    "a settings body fills in a struct, declared with Name :: struct { field: type, … }";

/// What a name taken in scope is, and where it was declared (§12.6): what
/// [`Resolver::already`] reports a second declaration of the name against.
struct Taken {
    /// What the name is, as the message says it: `a local`, `the package std:str`.
    what: String,
    /// The note that points at it; none for a prelude function.
    note: Option<String>,
}

/// What [`resolve`] needs besides the program.
pub struct ResolveOptions<'a> {
    /// The installed plugins, the list [`LoadOptions`](crate::LoadOptions) had.
    pub installed: &'a [InstalledPlugin],
    /// The installed plugins' schemas, from their manifests: a constant's literal of a
    /// plugin's struct takes the default of each field it leaves out from there, and a
    /// plugin's enum names its members there (§16.3).
    pub schemas: &'a dyn Schemas,
    /// The daemon's environment, which `env.get(name)` reads in a constant or a setting
    /// (§14.6).
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The name of the machine that loads the config, which `os.hostname()` gives a proc a
    /// constant calls at load (§5.2). It is asked only when such a proc reads it.
    pub hostname: &'a dyn Fn() -> String,
    /// The daemon's zone, which the `time` calculators a constant calls at load read
    /// (§14.8). `None` where there is none, as in the site's checker: `time.format`,
    /// `weekday` and `parse` then give no value at load.
    pub zone: Option<&'a dyn Zone>,
    /// Whether the constants are computed as a machine's load computes them, or only typed.
    pub evaluation: Evaluation,
    /// What the load does with its tests (§3.8): `Run` runs the selected ones once the
    /// constants are computed and nothing is reported, and every value but `Skip` checks
    /// that each reaches nothing a constant's call may not.
    pub tests: Tests<'a>,
}

/// How far a check goes into a config's values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evaluation {
    /// Every constant, setting value, default and instance is computed as a machine's load
    /// computes it: top-level procs and the std functions that run at load are called,
    /// `env.get` is read and a `fail(…)` fallback that is reached fails the load.
    Load,
    /// Nothing is computed and nothing is called: every name, type and literal written in
    /// place is checked, and an error only a value can show is left to the load.
    TypesOnly,
}

impl Evaluation {
    /// Whether values are computed.
    pub(crate) fn computes(self) -> bool {
        self == Self::Load
    }
}

impl<'a> ResolveOptions<'a> {
    /// Options that read the process environment, a value that is not UTF-8 lossily, and
    /// the machine's name from `hostname`. They have no zone.
    #[must_use]
    pub fn new(
        installed: &'a [InstalledPlugin],
        schemas: &'a dyn Schemas,
        hostname: &'a dyn Fn() -> String,
    ) -> Self {
        Self {
            installed,
            schemas,
            env: &process_env,
            hostname,
            zone: None,
            evaluation: Evaluation::Load,
            tests: Tests::Skip,
        }
    }
}

impl fmt::Debug for ResolveOptions<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolveOptions")
            .field("installed", &self.installed)
            .field("evaluation", &self.evaluation)
            .field("tests", &self.tests)
            .finish_non_exhaustive()
    }
}

pub(crate) fn process_env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|value| value.to_string_lossy().into_owned())
}

/// What [`resolve`] returns: every package's names, each file's imported names, and
/// the diagnostics of resolution and evaluation.
#[derive(Debug)]
pub struct Resolved<'p> {
    /// Every loaded package's top-level names, keyed by package. Package main's `main`
    /// procs are not among them but in [`Self::mains`].
    pub packages: BTreeMap<String, PackageNames<'p>>,
    /// Package main's top-level `main` proc of each file that declares one, local to its
    /// file (§3.7).
    pub(crate) mains: BTreeMap<FileId, Declared<'p>>,
    /// The names each loaded file imports.
    pub files: BTreeMap<FileId, FileScope>,
    /// Every error, ordered by file, then by where it starts.
    pub diagnostics: Vec<FileDiagnostic>,
    /// The local definitions (§4.4), and the uses that bind to them.
    pub(crate) locals: LocalDefs<'p>,
    /// The value each struct field's default evaluated to (§2.5), top-level and local, by
    /// the file the struct is declared in and the field name's start: what a literal that
    /// leaves the field out holds.
    pub(crate) struct_defaults: HashMap<(FileId, usize), Value>,
    /// What the constants read in all (§4.1), which code's and settings' reads count on
    /// from.
    pub(crate) reads: ReadBudget,
    /// The type each type argument spells (§3.7), `json.decode[T]`'s `T` or an agent's reply
    /// type, by file and the brackets' contents' span.
    pub(crate) type_args: HashMap<(FileId, Span), ast::Type>,
    /// The type parameter each written type's name names (§8.7), by file and the name's
    /// span: `T` in `xs: list[T]`, inside the proc that takes it.
    pub(crate) type_vars: HashMap<(FileId, Span), Arc<TypeVar>>,
    /// Each match arm's pattern that is a bare word binding the whole value (§4.14), by file
    /// and the pattern's span: the last arm's word that names no member any enum the file
    /// sees has. A `mut e` is not in it, as it binds by being written.
    pub(crate) bound_words: HashSet<(FileId, Span)>,
    /// The locals and parameters of the code around each proc written inline that it reads,
    /// in the order it first reads them (§6.4), by file and the proc's span: the values it
    /// copies in when it is made.
    pub(crate) copies: HashMap<(FileId, Span), Vec<String>>,
    /// The value each call a setting or a parameter's default makes at load gave (§5.3,
    /// §6.2), by file and the call's span.
    pub(crate) load_calls: HashMap<(FileId, Span), Value>,
    /// What each name the prelude shares, `int` or `float`, names where a `.` follows it
    /// (§3.4), by file and the name's start: its std namespace, or nothing.
    namespace_roots: HashMap<(FileId, usize), Option<&'static str>>,
    /// Each top-level type alias's end (§5.12), by file and its name's start.
    pub(crate) alias_ends: AliasEnds<'p>,
    /// The tests [`Tests::Run`] ran, in load order: empty unless the options ran them, and the
    /// load computed and reported no error.
    pub tests: Vec<TestRan>,
    /// What each `inspect` of the tests [`Tests::Update`] ran wrote that its `want` does not
    /// say, in the order they ran; none of a test that did not pass.
    pub snapshots: Vec<Snapshot>,
    /// The top-level declarations some other place names, as `(package, name)`: what
    /// `unused-declaration` passes. A name inside the declaration that holds it is not among
    /// them, so a proc that only calls itself is not.
    pub(crate) named: HashSet<(&'p str, &'p str)>,
    /// The imports whose binding the file names, as `(file, binding)`: what `unused-import`
    /// passes.
    pub(crate) imports_named: HashSet<(FileId, String)>,
}

/// What an `inspect` wrote that its call's `want` does not say (§3.8), for `afk test
/// --update` to put in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The file the call is written in.
    pub file: FileId,
    /// The call.
    pub call: Span,
    /// The value of its `want` argument, when the call writes one.
    pub want: Option<Span>,
    /// The value as `inspect` writes it, on one line.
    pub text: String,
}

/// One test [`resolve`] ran (§3.8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRan {
    /// The package it is of, `main` for the entry file's.
    pub package: String,
    /// Its name.
    pub name: String,
    /// Why it failed and where it stopped; `None` when it passed.
    pub failure: Option<TestStop>,
}

/// Where and why a test stopped before its body ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestStop {
    /// The `fail(…)`'s reason, or the fault's, in the load's words.
    pub reason: String,
    /// The file of the innermost statement running when it stopped.
    pub file: FileId,
    /// That statement.
    pub span: Span,
}

/// Every local definition (§4.4), and where each is used: what the checker and the IR
/// builder read in place of block scopes of their own.
#[derive(Debug, Default)]
pub(crate) struct LocalDefs<'p> {
    /// By file and the start of the definition's name.
    pub(crate) defs: HashMap<(FileId, usize), LocalDef<'p>>,
    /// Each name written in code that binds to one, by file and the name's start, to
    /// the definition's key in [`Self::defs`].
    uses: HashMap<(FileId, usize), (FileId, usize)>,
    /// Each local, parameter or loop variable a local definition reads, which is
    /// reported, by file and the name's start: it names nothing that is checked again.
    captured: HashSet<(FileId, usize)>,
}

/// One local definition.
#[derive(Debug)]
pub(crate) struct LocalDef<'p> {
    pub(crate) decl: &'p ast::Decl,
    /// Its comments: its statement's, as a local declaration keeps none of its own.
    pub(crate) trivia: &'p ast::Trivia,
    pub(crate) file: FileId,
    pub(crate) pkg: &'p str,
    /// A constant's value, when it evaluated.
    pub(crate) value: Option<Value>,
    /// Its value's size (§4.1), what a read of it in code counts.
    pub(crate) size: Size,
}

/// One package's top-level names.
#[derive(Debug, Default)]
pub struct PackageNames<'p> {
    /// By name.
    pub names: BTreeMap<String, Declared<'p>>,
    /// The names of its enums, in name order, which a search for an enum's member walks
    /// instead of every name.
    pub enums: Vec<String>,
}

/// One top-level declaration: a constant, definition or proc.
#[derive(Debug, Clone)]
pub struct Declared<'p> {
    /// The qualified identity (§3.6): `REPO`, `afkd.builder`, `shared.develop`.
    pub identity: String,
    /// The file it is declared in.
    pub file: FileId,
    /// Its declaration.
    pub decl: &'p ast::Decl,
    /// A constant's value, when it evaluated.
    pub value: Option<Value>,
    /// Its value's size (§4.1), what a read of it in code or a setting counts.
    pub(crate) size: Size,
}

/// The names one file imports (§3.4, §16.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileScope {
    /// The packages, by the name the file uses: the path's last segment, or the `as`
    /// name, each to the name of the package it names, its whole import path.
    pub packages: BTreeMap<String, String>,
    /// The package names among them whose import loaded nothing, which the loader
    /// reported.
    pub unloaded: BTreeSet<String>,
    /// The plugins, by the name the file uses: the leaf, or the `as` name.
    pub plugins: BTreeMap<String, ImportedPlugin>,
    /// The std packages, each under the name the file uses.
    pub std: StdBindings,
}

impl FileScope {
    /// What `name` names among the file's imports (§3.5), after its package's own
    /// names: an imported package, a plugin, a std package or a std namespace whose
    /// package it does not import ([`StdFix`]), else a prelude function.
    pub(crate) fn target<'p>(&self, program: &'p Program, name: &str) -> Option<Target<'p>> {
        if let Some(package) = self.packages.get(name) {
            return Some(match program.packages.get_key_value(package) {
                _ if self.unloaded.contains(name) => Target::Unknown,
                Some((pkg, _)) if pkg != MAIN => Target::Package(pkg),
                _ => Target::Unknown,
            });
        }
        if let Some(plugin) = self.plugins.get(name) {
            return Some(match plugin.shape {
                Some(PluginShape::Provider) => Target::Plugin,
                None | Some(PluginShape::Companion) => Target::Unknown,
                // A pack whose package clashed was not loaded, which the loader reported.
                Some(PluginShape::ConfPack) => program
                    .packages
                    .iter()
                    .find(|(_, p)| {
                        matches!(&p.origin, PackageOrigin::ConfPack { plugin: install } if *install == plugin.install)
                    })
                    .map_or(Target::Unknown, |(pkg, _)| Target::Package(pkg)),
            });
        }
        if let Some((ns, _)) = self.std.value_target(name) {
            return Some(Target::Std(ns));
        }
        if name == UNCONFINED {
            return Some(Target::BuiltinJail);
        }
        PRELUDE
            .iter()
            .find(|p| **p == name)
            .map(|p| Target::Prelude(p))
    }
}

/// A plugin as one file imports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedPlugin {
    /// The install name, `@scope/name`.
    pub install: String,
    /// Its shape, or `None` when it is not installed.
    pub shape: Option<PluginShape>,
}

/// Resolves every name of `program`, and evaluates its constants.
#[must_use]
pub fn resolve<'p>(program: &'p Program, opts: &ResolveOptions<'_>) -> Resolved<'p> {
    let running = matches!(opts.tests, Tests::Run(_) | Tests::Update(_));
    if !(running && opts.evaluation.computes() && !program.has_errors()) {
        return resolve_with(program, opts, Inspected::default());
    }
    // What an `inspect` writes of a member depends on its value's type (§3.8), which only the
    // checker knows, so the load is checked once without running its tests, and then run.
    let typing = ResolveOptions {
        installed: opts.installed,
        schemas: opts.schemas,
        env: opts.env,
        hostname: opts.hostname,
        zone: opts.zone,
        evaluation: opts.evaluation,
        tests: Tests::Check,
    };
    let typed = resolve_with(program, &typing, Inspected::default());
    let check_opts = CheckOptions {
        installed: opts.installed,
        schemas: opts.schemas,
        env: opts.env,
        evaluation: opts.evaluation,
    };
    let checked = check(program, &typed, &check_opts);
    resolve_with(program, opts, checked.inspected)
}

/// [`resolve`], with the shape of what each `inspect` is passed.
fn resolve_with<'p>(
    program: &'p Program,
    opts: &ResolveOptions<'_>,
    inspected: Inspected,
) -> Resolved<'p> {
    let mut resolver = Resolver::new(program, opts);
    resolver.inspected = inspected;
    for package in program.packages.values() {
        for file in &package.files {
            resolver.bind_imports(file);
        }
    }
    resolver.build_tables();
    resolver.index_aliases();
    resolver.evaluate_all();
    resolver.walk_all();
    resolver.name_by_syntax();
    resolver.check_tests();
    // Tests run on a load that computes its constants and found no error, the loader's included.
    if let Tests::Run(names) | Tests::Update(names) = opts.tests {
        if opts.evaluation.computes() && !program.has_errors() && resolver.errors() == 0 {
            resolver.run_tests(names);
        }
    }
    resolver.finish()
}

/// [`resolve_with`]'s steps through the evaluation of the constants, and what each
/// `json.decode` call that ran at load read its text as, by file and the span of its whole
/// callee: the shape the checker keeps for the same call, which a test holds it equal to.
#[cfg(test)]
pub(crate) fn decode_shapes_at_load(
    program: &Program,
    opts: &ResolveOptions<'_>,
) -> HashMap<(FileId, Span), crate::reply::ReplyShape> {
    evaluated(program, opts).memo.decode_shapes()
}

/// [`decode_shapes_at_load`] for the qualified identity (§3.6) of each struct of each shape,
/// by index.
#[cfg(test)]
pub(crate) fn decode_identities_at_load(
    program: &Program,
    opts: &ResolveOptions<'_>,
) -> HashMap<(FileId, Span), Vec<String>> {
    evaluated(program, opts).memo.decode_identities()
}

/// A resolver of `program` that has evaluated its constants.
#[cfg(test)]
fn evaluated<'p, 'o>(program: &'p Program, opts: &'o ResolveOptions<'o>) -> Resolver<'p, 'o> {
    let mut resolver = Resolver::new(program, opts);
    for package in program.packages.values() {
        for file in &package.files {
            resolver.bind_imports(file);
        }
    }
    resolver.build_tables();
    resolver.index_aliases();
    resolver.evaluate_all();
    resolver
}

/// One top-level name of a package.
pub(crate) struct Top<'p> {
    /// The file of its first declaration.
    pub(crate) file: FileId,
    /// That declaration's name.
    pub(crate) span: Span,
    /// The constant, definition or proc.
    pub(crate) decl: &'p ast::Decl,
}

/// A package as a file imports it.
struct PackageName<'p> {
    /// The loaded package's name, its whole import path.
    pkg: &'p str,
    /// The path as written, which is the package's name.
    path: &'p str,
    /// The name as bound: the `as` name, or the path.
    span: Span,
}

/// A plugin as a file imports it.
struct PluginName<'p> {
    /// The install name.
    install: &'p str,
    /// The index into [`ResolveOptions::installed`], or `None` when not installed.
    index: Option<usize>,
    /// The name as bound: the `as` name, or the path.
    span: Span,
}

/// The names one file imports.
struct FileNames<'p> {
    /// Each package, by the name the file uses.
    packages: HashMap<&'p str, PackageName<'p>>,
    /// The package names among them whose import loaded nothing, which the loader
    /// reported.
    unloaded: HashSet<&'p str>,
    /// Each plugin, by the name the file uses.
    plugins: HashMap<&'p str, PluginName<'p>>,
    /// The std packages.
    std: StdBindings,
}

impl FileNames<'_> {
    /// A file's names, none yet, of a load that declares agent kinds `agents`.
    fn new(agents: &'static [AgentDecl]) -> Self {
        Self {
            packages: HashMap::new(),
            unloaded: HashSet::new(),
            plugins: HashMap::new(),
            std: StdBindings::new(agents),
        }
    }

    /// The path and bound name of the import that binds `name` by default, when the file
    /// imports it under another name: `acme` beside `import "clients/acme" as
    /// acme_client`, `kanban` beside `import "@test/kanban" as board`, `fs` beside
    /// `import "std:fs" as std_fs`. Of two such imports, the earlier in the file.
    fn renamed(&self, name: &str) -> Option<(&str, &str)> {
        let package = self
            .packages
            .iter()
            .filter(|(bound, p)| leaf(p.pkg) == name && **bound != name)
            .min_by_key(|(_, p)| p.span.start);
        if let Some((bound, p)) = package {
            return Some((p.path, bound));
        }
        self.renamed_plugin(name)
            .or_else(|| self.std.imported_as(name))
    }

    /// The install and bound name of the plugin whose leaf is `name`, when the file
    /// imports it under another name. Of two such plugins, the earlier in the file.
    fn renamed_plugin(&self, name: &str) -> Option<(&str, &str)> {
        self.plugins
            .iter()
            .filter(|(bound, p)| leaf(p.install) == name && **bound != name)
            .min_by_key(|(_, p)| p.span.start)
            .map(|(bound, p)| (p.install, *bound))
    }
}

/// What a name resolves to, beyond locals (§3.5).
#[derive(Clone, Copy)]
pub(crate) enum Target<'p> {
    /// A constant, definition or proc of package `pkg`.
    Decl { pkg: &'p str, decl: &'p ast::Decl },
    /// A loaded package, a conf pack's included.
    Package(&'p str),
    /// A provider plugin.
    Plugin,
    /// A std package, by its default name: `fs` for `std_fs`.
    Std(&'static str),
    /// A prelude function.
    Prelude(&'static str),
    /// The built-in jail `unconfined` (§8.3).
    BuiltinJail,
    /// An import that failed to load, which was reported already.
    Unknown,
}

/// Where a type is named, which decides what it may be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TypeUse {
    /// A parameter, return or local type.
    Signature,
    /// A struct field's type.
    Field,
    /// The name of a struct literal, `Name{ … }`: what is not a struct the checker
    /// reports as not built from a literal.
    Literal,
    /// The header of a settings body that names no struct, `NAME :: Target { … }` (§5.3):
    /// the name is judged and reported as not a struct.
    Header,
    /// The struct a top-level constant's settings body fills in, `NAME :: Team { … }`
    /// (§5.3): a struct, itself or through an alias.
    Constant,
    /// A type argument (§3.7): what is not JSON data the checker reports.
    Argument,
    /// The type an alias names (§5.12), judged as the type written out where it is used.
    Alias,
    /// A declared proc's one return type, which `afkd.Scope` may be written whole (§5.1); a
    /// type nested in it is judged as a `Signature`'s.
    ScopeReturn,
}

/// What the header of a top-level `NAME :: Header { … }` names (§5.3).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyHeader {
    /// A struct with no type parameters to give, itself or through an alias: the body
    /// fills in a constant of it.
    Constant,
    /// A struct or alias that takes type parameters, which a body cannot give.
    Refused,
    /// Anything else, which names no struct: an enum, an alias of no struct, another type
    /// or no type.
    NotStruct,
}

/// [`BodyHeader`] of `decl`, a header's declaration after its bare-name aliases, where
/// `ends_at_struct` is whether [`literal_end`](Resolver::literal_end) finds the struct it
/// builds.
fn body_header(decl: &ast::Decl, ends_at_struct: bool) -> BodyHeader {
    match (ends_at_struct, decl.type_params().is_empty()) {
        (false, _) => BodyHeader::NotStruct,
        (true, true) => BodyHeader::Constant,
        (true, false) => BodyHeader::Refused,
    }
}

/// A local, parameter or loop variable in the code walk.
#[derive(Clone, Copy)]
struct Local<'p> {
    name: &'p str,
    span: Span,
    role: Role,
    /// Whether it was declared `mut` (§2.5), so a change to it is no error.
    mutable: bool,
    /// What a hint writes to declare it `mut`: a parameter's whole written span, else the
    /// name's.
    site: Span,
}

impl<'p> Named<'p> for Local<'p> {
    fn name(&self) -> &'p str {
        self.name
    }
}

/// A proc written inline (§6.4) whose body the code walk is in.
struct OpenInline<'p> {
    /// How many bindings were in scope where it starts: a local or parameter bound before
    /// then is of the code around it, so reading one is a copy.
    boundary: usize,
    /// Its span.
    span: Span,
    /// What it copies, in the order it first reads each.
    copies: Vec<&'p str>,
    /// Whether it reads anything of the code around it: a copy, `self` or a type parameter
    /// of the proc around it, none of which a proc declared with `::` could.
    reads_around: bool,
}

/// A `jailed` block (§8.2) whose body the code walk is in.
struct OpenJailed {
    /// How many bindings were in scope where it starts: a local or parameter bound before
    /// then is of the code around it, which the block reads as a copy taken when it starts.
    boundary: usize,
    /// The jail as written, for the hint that gives the new value back.
    jail: String,
}

/// What a name of the code around a copy-taking boundary was changed across.
enum CopiedBy {
    /// A proc written inline.
    Proc,
    /// A `jailed` block, with its jail as written.
    Jailed(String),
}

/// A name declared `mut`, which the `unused-mut` warning reads once the walk is done.
struct MutName {
    /// The `mut` and the name it marks.
    span: Span,
    name: String,
    /// Whether anything changed it.
    changed: bool,
}

/// How the message of a name that is never read ends, which `is_unread_local` reads.
const UNREAD_TAIL: &str = "is never read";

/// Whether `diagnostic` is the error for a local, loop variable or arm binding that is
/// never read (§4.3). The repo's own files and examples must give none.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn is_unread_local(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Error
        && diagnostic.message.ends_with(UNREAD_TAIL)
        && [Role::Local, Role::Loop].iter().any(|role| {
            diagnostic
                .message
                .starts_with(&format!("{} `", role.noun()))
        })
}

/// A name bound to a value that the walk reached, which the unread-name error and the
/// `unused-parameter` warning read once the walk is done.
struct BoundName {
    /// The name where it is bound.
    span: Span,
    name: String,
    role: Role,
    /// What the warning's hint says to do with it.
    hint: Unread,
    /// Whether anything read it.
    read: bool,
}

/// What an unread name's hint says (§16.4). A name that starts with `_` is unread on purpose,
/// so it is never recorded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// Rename it with a leading `_`.
    Rename,
    /// Drop it: the parameter of `main`, which `main :: proc()` leaves out (§18.2).
    DropMain,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Param,
    Local,
    /// A name a match arm's pattern binds, which the error calls a local.
    Arm,
    Loop,
    /// A parameter of a slot written in place, which is passed a copy: none is `mut`.
    SlotParam,
}

/// What changes a name: the hint of a name that is not `mut` depends on it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeBy {
    /// `=`, `+=` or `-=`.
    Assignment,
    /// A call's argument written with `mut`.
    MutArg,
}

impl Role {
    fn noun(self) -> &'static str {
        match self {
            Self::Param | Self::SlotParam => "parameter",
            Self::Local | Self::Arm => "local",
            Self::Loop => "loop variable",
        }
    }
}

/// A local definition (§4.4), as the code walk registered it.
pub(crate) struct LocalSite<'p> {
    pub(crate) decl: &'p ast::Decl,
    /// Its statement's comments.
    pub(crate) trivia: &'p ast::Trivia,
    pub(crate) file: FileId,
    pub(crate) pkg: &'p str,
    /// Its block's scope, an index into [`Resolver::scopes`].
    pub(crate) scope: usize,
    /// The top-level declaration, as `(package, name)`, whose body holds it.
    pub(crate) owner: Option<(&'p str, &'p str)>,
}

/// A block that declares local definitions.
struct LocalScope<'p> {
    /// The scope of the nearest enclosing block that declares any.
    parent: Option<usize>,
    /// Its definitions, indexes into [`Resolver::locals`], by name.
    names: HashMap<&'p str, usize>,
    /// Its first definition of each name up to ASCII case: the one a later one differing
    /// only in case is reported against.
    folded: HashMap<Folded<'p>, usize>,
}

/// The code's locals, parameters and loop variables set aside while local definition
/// `def` is walked: it cannot read them (§4.4, §8).
struct Hidden<'p> {
    def: &'p str,
    proc: bool,
    frames: Frames<'p, Local<'p>>,
}

/// What the code walk is in, for `self` and an unbound `run`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum In {
    /// A setting's value or a constant: read at load.
    Load,
    /// A proc's body or a parameter's default.
    Proc,
    /// A code slot, written with its parentheses.
    Slot,
    /// Code written as a slot without its parentheses, which the checker reports.
    Bare,
}

/// Whose settings body the code walk is in, for the calls its values make at load (§5.3).
#[derive(Clone, Copy)]
enum BodyOf<'p> {
    /// A queue's, a sandbox's or a service's: a call runs at load, and one whose proc reads
    /// the definition back is a cycle.
    Def(&'p ast::Decl),
    /// An agent's block: each value is known at load, as a call's argument is (§9.1), in a
    /// block when `local`.
    Agent { local: bool },
    /// An agent's block written as a local's value, which the checker refuses: its values
    /// are read as the code around it reads them.
    LocalAgent,
    /// The `daemon` block's: a call runs at load.
    Daemon,
    /// A struct constant's settings body, whose values the constant evaluator reads (§5.3).
    StructBody,
}

/// Where the code walk is: the file, its package, the scope stack and what it is in.
struct Walk<'p> {
    file: FileId,
    pkg: &'p str,
    frames: Frames<'p, Local<'p>>,
    at: In,
}

impl<'p> Walk<'p> {
    fn local(&self, name: &str) -> Option<&Local<'p>> {
        self.frames.get(name)
    }

    /// The visible locals' names and spans, innermost first.
    fn visible(&self) -> Vec<(&'p str, Span)> {
        self.frames
            .iter()
            .map(|local| (local.name, local.span))
            .collect()
    }
}

/// How an expression is used, for the few checks that depend on it.
#[derive(Clone, Copy, Default)]
struct Pos {
    /// A schema could take a bare enum word here, so an unresolved bare name is not
    /// an error.
    enum_word: bool,
    /// A setting's bare word, which its schema reads before a std package of that name:
    /// `permission_mode Manual` beside `import "svc:manual"`.
    setting: bool,
}

const VALUE: Pos = Pos {
    enum_word: false,
    setting: false,
};

const ENUM: Pos = Pos {
    enum_word: true,
    setting: false,
};

const SETTING: Pos = Pos {
    enum_word: true,
    setting: true,
};

pub(crate) struct Resolver<'p, 'o> {
    pub(crate) program: &'p Program,
    pub(crate) opts: &'o ResolveOptions<'o>,
    /// Each loaded file's package.
    pub(crate) file_pkg: HashMap<FileId, &'p str>,
    names: HashMap<FileId, FileNames<'p>>,
    /// Each file's imports as [`Resolved::files`] keeps them, which every lookup reads.
    files: BTreeMap<FileId, FileScope>,
    /// Each package's top-level names, but for package main's `main` procs.
    pub(crate) tables: HashMap<&'p str, BTreeMap<&'p str, Top<'p>>>,
    /// The names of each package's enums, in the order of its table, once the tables are
    /// built: what a search for the enums that have a member walks instead of the table.
    enum_names: HashMap<&'p str, Vec<&'p str>>,
    /// Package main's top-level `main` proc of each file that declares one: local to its
    /// file, so each file may declare its own and no other file can name it (§3.7).
    mains: BTreeMap<FileId, Top<'p>>,
    /// Each package's top-level names by their ASCII lowercase, to the least of them:
    /// the name a later one differing only in case is reported against.
    folded: HashMap<&'p str, HashMap<String, &'p str>>,
    /// The evaluator's memo.
    pub(crate) memo: Memo<'p>,
    diags: Vec<FileDiagnostic>,
    /// Each std name a file uses without its import, by what one error covers: where
    /// it is first used, and how.
    std_fixes: BTreeMap<(FileId, StdFixKey), (Span, StdFix)>,
    /// Every local definition registered, in walk order.
    pub(crate) locals: Vec<LocalSite<'p>>,
    /// Each by file and the start of its name.
    pub(crate) local_ids: HashMap<(FileId, usize), usize>,
    scopes: Vec<LocalScope<'p>>,
    /// The innermost scope of local definitions where names are looked up now.
    pub(crate) scope: Option<usize>,
    /// Each name that binds to a local definition, by file and the name's start.
    uses: HashMap<(FileId, usize), usize>,
    /// Each name a local definition reads that it cannot, reported, by file and start.
    captured: HashSet<(FileId, usize)>,
    /// The locals set aside by the local definitions being walked, innermost last.
    hidden: Vec<Hidden<'p>>,
    /// The procs written inline whose bodies the walk is in, innermost last; none in a local
    /// definition, which reads nothing of the code around it.
    inline: Vec<OpenInline<'p>>,
    /// The `jailed` blocks whose bodies the walk is in, innermost last; none in a local
    /// definition or in the body of a proc written inline, which reads the code around it as
    /// copies of its own and so is the nearer boundary.
    jailed: Vec<OpenJailed>,
    /// The proc written inline that was walked last, once it is closed.
    last_inline: Option<OpenInline<'p>>,
    /// What each proc written inline copies, by file and its span.
    copies: HashMap<(FileId, Span), Vec<String>>,
    /// Each name declared `mut` that the walk reached, by file and the start of its name.
    muts: BTreeMap<(FileId, usize), MutName>,
    /// Each name bound to a value that the walk reached and that may warn if nothing reads
    /// it, by file and the start of its name.
    bound: BTreeMap<(FileId, usize), BoundName>,
    /// The type each type argument spells, by file and the brackets' contents' span.
    type_args: HashMap<(FileId, Span), ast::Type>,
    /// The type parameters of the proc being walked (§8.7), which a type's name may name;
    /// none in a local definition, which reads none of them.
    type_params: Vec<Arc<TypeVar>>,
    /// The type parameters the local definitions being walked set aside, which a type's
    /// name there is reported as reading.
    hidden_type_params: Vec<Arc<TypeVar>>,
    /// The type parameter each written type's name names, by file and the name's span.
    type_vars: HashMap<(FileId, Span), Arc<TypeVar>>,
    /// Each match arm's pattern that binds the whole value as a bare word, by file and span.
    bound_words: HashSet<(FileId, Span)>,
    /// The value each call a setting or a parameter's default makes at load gave, by file
    /// and the call's span.
    pub(crate) load_calls: HashMap<(FileId, Span), Value>,
    /// What each name the prelude shares names before a `.`, by file and the name's start.
    namespace_roots: HashMap<(FileId, usize), Option<&'static str>>,
    /// Each top-level type alias's end (§5.12), indexed once the tables are built.
    alias_ends: AliasEnds<'p>,
    /// The top-level type aliases a cycle report can start at, by file and their name's start:
    /// each on a cycle and named by itself or by an alias of its cycle declared after it.
    alias_cycle_starts: HashSet<(FileId, usize)>,
    /// Each import of a gone path, by file: its span and path.
    gone_imports: Vec<(FileId, Span, &'p str)>,
    /// The std namespaces whose `from_str` the calls each file reads off a `std:strconv`
    /// import mean.
    gone_uses: HashMap<FileId, BTreeSet<&'static str>>,
    /// The test files (§3.8), whose declarations only their package's test files and its tests
    /// see.
    test_files: HashSet<FileId>,
    /// What `afk fmt` reads of each file whose struct constants the walk judged, by file.
    body_rewrites: HashMap<FileId, printer::BodyRewrites>,
    /// The package of the test the walk or the run is in, which sees the names of that
    /// package's test files and no other package's.
    pub(crate) in_test: Option<&'p str>,
    /// The tests run so far.
    pub(crate) tests: Vec<TestRan>,
    /// The snapshots the passing tests run so far wrote, and the running test's so far.
    pub(crate) snapshots: Vec<Snapshot>,
    /// What each `inspect` the running test reached wrote, by file and the call's span, which
    /// a call reached again must write too.
    pub(crate) reached: HashMap<(FileId, Span), String>,
    /// The fakes the running test has set so far (§19.6): each `test.fake_sh`'s command
    /// pattern and its answer, and each `test.fake_http`'s URL pattern and its answer, in the
    /// order they were set; `None` outside a running test.
    pub(crate) fakes: Option<Fakes>,
    /// The shape of what each `inspect` is passed, from the checker, so a `str` that is an
    /// enum's member is written as one (§3.8). Empty where the load was not checked first.
    pub(crate) inspected: Inspected,
    /// The top-level declaration the walk is in, as `(package, name)`: a name it reads of
    /// its own name does not count as a use. None in the `daemon` block and the tests.
    pub(crate) owner: Option<(&'p str, &'p str)>,
    /// The top-level declarations some name reached, as `(package, name)`.
    named: HashSet<(&'p str, &'p str)>,
    /// The import bindings some name reached, as `(file, binding)`.
    imports_named: HashSet<(FileId, String)>,
    /// What the single-word type and literal names written outside any local definition
    /// resolved to, once for each file, name and owner.
    written: WrittenMemo<'p>,
}

/// What a name written outside every local definition's scope and every test names, which
/// depends only on the file it is written in, the name and the owner being walked: a
/// constant of 500,000 struct literals looks `W` up once, not 500,000 times.
#[derive(Default)]
struct WrittenMemo<'p> {
    /// The owner the entries below were found under; an entry is dropped when it changes.
    owner: Option<(&'p str, &'p str)>,
    /// The struct each literal's name ends at, by file and name.
    structs: HashMap<FileId, HashMap<String, (&'p str, &'p ast::Decl)>>,
    /// The names recorded as named, by file.
    named: HashMap<FileId, HashSet<String>>,
    /// The names [`Resolver::check_type_name`] found to be a struct, enum or alias, by file.
    types: HashMap<FileId, HashSet<String>>,
}

impl Resolver<'_, '_> {
    /// Whether what a name resolves to may be read from [`WrittenMemo`]: no local definition
    /// is in scope and no test is being walked, the two states that change an answer besides
    /// the file and the name, and the owner, which clears the memo when it changes.
    fn written_memo_holds(&mut self) -> bool {
        if self.scope.is_some() || self.in_test.is_some() {
            return false;
        }
        if self.written.owner != self.owner {
            self.written = WrittenMemo {
                owner: self.owner,
                ..WrittenMemo::default()
            };
        }
        true
    }
}

impl<'p, 'o> Resolver<'p, 'o> {
    fn new(program: &'p Program, opts: &'o ResolveOptions<'o>) -> Self {
        let file_pkg = program
            .packages
            .values()
            .flat_map(|package| package.files.iter().map(|f| (f.id, package.name.as_str())))
            .collect();
        Self {
            program,
            opts,
            file_pkg,
            names: HashMap::new(),
            files: BTreeMap::new(),
            tables: HashMap::new(),
            enum_names: HashMap::new(),
            mains: BTreeMap::new(),
            folded: HashMap::new(),
            memo: Memo::default(),
            diags: Vec::new(),
            std_fixes: BTreeMap::new(),
            locals: Vec::new(),
            local_ids: HashMap::new(),
            scopes: Vec::new(),
            scope: None,
            uses: HashMap::new(),
            captured: HashSet::new(),
            hidden: Vec::new(),
            inline: Vec::new(),
            jailed: Vec::new(),
            last_inline: None,
            copies: HashMap::new(),
            muts: BTreeMap::new(),
            bound: BTreeMap::new(),
            type_args: HashMap::new(),
            type_params: Vec::new(),
            hidden_type_params: Vec::new(),
            type_vars: HashMap::new(),
            bound_words: HashSet::new(),
            load_calls: HashMap::new(),
            namespace_roots: HashMap::new(),
            alias_ends: AliasEnds::new(),
            alias_cycle_starts: HashSet::new(),
            gone_imports: Vec::new(),
            gone_uses: HashMap::new(),
            test_files: program
                .loaded_files()
                .filter(|file| file.test)
                .map(|file| file.id)
                .collect(),
            body_rewrites: HashMap::new(),
            in_test: None,
            tests: Vec::new(),
            snapshots: Vec::new(),
            reached: HashMap::new(),
            fakes: None,
            inspected: Inspected::default(),
            owner: None,
            named: HashSet::new(),
            imports_named: HashSet::new(),
            written: WrittenMemo::default(),
        }
    }

    pub(crate) fn push(&mut self, file: FileId, diagnostic: Diagnostic) {
        self.diags.push(FileDiagnostic { file, diagnostic });
    }

    /// How many errors it has reported so far.
    pub(crate) fn errors(&self) -> usize {
        self.diags
            .iter()
            .filter(|d| d.diagnostic.severity == Severity::Error)
            .count()
    }

    /// The manifest of the provider plugin `file` imports as `name`, if it has one.
    pub(crate) fn plugin_schema(&self, file: FileId, name: &str) -> Option<&'o PluginSchema> {
        provider_schema(&self.files, self.opts.schemas, file, name)
    }

    /// The plugin struct a literal's `name`, written in `file`, builds (§16.3): `<leaf>.<Name>`
    /// of a struct the provider plugin `file` imports as `<leaf>` declares, or an alias of
    /// one, through any aliases (§5.12).
    pub(crate) fn plugin_struct(&self, file: FileId, name: &QName) -> Option<&'o StructSchema> {
        if let Some(of) = provider_type(&self.files, self.opts.schemas, file, name, structs) {
            return Some(of);
        }
        let (pkg, decl) = self.decl_written(file, name)?;
        let (at, written) = self.plugin_alias(file, pkg, decl)?;
        provider_type(&self.files, self.opts.schemas, at, written, structs)
    }

    /// The plugin enum `decl` of `pkg`, found from `file`, is an alias of, through any
    /// aliases, whose members it names (§5.12, §16.3).
    pub(crate) fn plugin_enum_alias(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> Option<&'o EnumType> {
        let (at, written) = self.plugin_alias(file, pkg, decl)?;
        provider_type(&self.files, self.opts.schemas, at, written, enums)
    }

    /// Member `member` read off `decl` of `pkg`, found from `file`, when it is an alias of a
    /// plugin's enum (§5.12, §16.3): the member's name, a string, when the enum has it; `None`
    /// for a member it has not, which the checker reports, and for any other declaration.
    pub(crate) fn plugin_alias_member(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
        member: &Member,
    ) -> Option<Value> {
        let of = self.plugin_enum_alias(file, pkg, decl)?;
        let value = member_key(member);
        of.has(&value).then_some(Value::Str(value))
    }

    /// `(path:line)` for `span` of `file`, to close a label's text.
    pub(crate) fn at(&self, file: FileId, span: Span) -> String {
        let source = self.program.source(file);
        format!("({}:{})", source.path(), source.position(span.start).line)
    }

    /// The source text `span` of `file` covers.
    pub(crate) fn text(&self, file: FileId, span: Span) -> &'p str {
        &self.program.source(file).text()[span.start..span.end]
    }

    fn reserved(&mut self, file: FileId, span: Span, name: &str) {
        self.push(
            file,
            Diagnostic::error(
                span,
                format!("\"{name}\" is a reserved word and cannot be a name"),
            )
            .hint("pick another name"),
        );
    }

    /// Reports `decl` when it declares a struct, enum or type alias under a global
    /// type's name, `list :: struct { … }` (§5.1), or under a capitalised word the parser
    /// recognises as one, `List :: struct { … }`, which every written type reads as the
    /// global one. Returns
    /// whether it did.
    fn global_type_declared(&mut self, file: FileId, decl: &ast::Decl) -> bool {
        let ident = &decl.name;
        let name = ident.name.as_str();
        let declares_type = matches!(
            decl.value,
            DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_)
        );
        if !declares_type {
            return false;
        }
        let message = match parser::retired_type(name) {
            Some(global) => format!("\"{name}\" is read as the global type {global}"),
            None if parser::is_global_type(name) => format!("\"{name}\" is a global type"),
            None => return false,
        };
        self.global_type_refused(file, ident.span, &message);
        true
    }

    /// Reports the declaration at `span` of a name that every written type reads as a global
    /// type, `message` saying which.
    fn global_type_refused(&mut self, file: FileId, span: Span, message: &str) {
        self.push(
            file,
            Diagnostic::error(span, format!("{message} and cannot be declared"))
                .hint("pick another name"),
        );
    }

    /// Records `fix`, a std name used at `span` of `file` without its import or in a
    /// spelling the checker recognises as meaning another, for [`finish`](Self::finish) to
    /// report once, at its first use.
    pub(crate) fn std_fix(&mut self, file: FileId, span: Span, fix: StdFix) {
        let at = self
            .std_fixes
            .entry((file, fix.key()))
            .or_insert((span, fix.clone()));
        if span.start < at.0.start {
            *at = (span, fix);
        }
    }

    fn discard_declared(&mut self, file: FileId, span: Span, hint: &str) {
        self.push(
            file,
            Diagnostic::error(span, "\"_\" discards a value and declares nothing").hint(hint),
        );
    }

    pub(crate) fn discard_read(&mut self, file: FileId, span: Span) {
        self.push(
            file,
            Diagnostic::error(span, "\"_\" cannot be read")
                .hint("give the value a name to read it"),
        );
    }

    fn bind_imports(&mut self, file: &'p LoadedFile) {
        let id = file.id;
        let mut names = FileNames::new(self.program.agents);
        let mut paths: HashMap<&str, Span> = HashMap::new();
        for import in &file.imports.packages {
            let (name, path) = (import.name.as_str(), import.path.as_str());
            if name.is_empty() {
                // An empty or interpolated path, which the parser reported.
                continue;
            }
            let what = || format!("package \"{path}\"");
            if self.imported_twice(id, &mut paths, path, import.path_span, what) {
                continue;
            }
            let (bound, span) = match &import.alias {
                Some(alias) => {
                    if is_reserved_word(&alias.name) {
                        self.reserved(id, alias.span, &alias.name);
                        continue;
                    }
                    if alias.name == name {
                        self.push(id, renames_nothing(alias.span, name));
                    }
                    (alias.name.as_str(), alias.span)
                }
                // A reserved name is the loader's to report.
                None if is_reserved_word(name) => continue,
                None => (name, import.path_span),
            };
            if let Some(first) = names.packages.get(bound) {
                // The loader reported an import that loaded nothing; one that loaded
                // replaces a first that did not.
                if !import.loaded {
                    continue;
                }
                if !names.unloaded.contains(bound) {
                    let note = format!("the first is here {}", self.at(id, first.span));
                    let hint = format!(
                        "import one of them under another name: {} or {}",
                        package_rename(path),
                        package_rename(first.path)
                    );
                    self.push(
                        id,
                        Diagnostic::error(
                            span,
                            format!("two packages imported in this file are both named {bound}"),
                        )
                        .note(note)
                        .hint(hint),
                    );
                    continue;
                }
            }
            if import.loaded {
                names.unloaded.remove(bound);
            } else {
                names.unloaded.insert(bound);
            }
            let package = PackageName {
                pkg: path,
                path,
                span,
            };
            names.packages.insert(bound, package);
        }

        let installed = self.opts.installed;
        let mut seen: HashMap<&str, Span> = HashMap::new();
        for import in &file.imports.plugins {
            let install = import.name.as_str();
            let what = || format!("\"{install}\"");
            if self.imported_twice(id, &mut seen, install, import.path_span, what) {
                continue;
            }
            let leaf = leaf(install);
            let (used, used_span) = if let Some(alias) = &import.alias {
                if is_reserved_word(&alias.name) {
                    self.reserved(id, alias.span, &alias.name);
                    continue;
                }
                if alias.name == leaf {
                    self.push(id, renames_nothing(alias.span, leaf));
                }
                (alias.name.as_str(), alias.span)
            } else {
                if is_reserved_word(leaf) {
                    self.reserved(id, import.path_span, leaf);
                    continue;
                }
                (leaf, import.path_span)
            };
            let index = installed.iter().position(|p| p.name == install);
            if let Some(package) = names.packages.get(used) {
                // A conf pack whose package is the imported one's name was not loaded,
                // which the loader reported (§3.3): no `as` makes room for it.
                if index.is_some_and(|i| installed[i].shape == PluginShape::ConfPack)
                    && !self.program.packages.values().any(|p| {
                        matches!(&p.origin, PackageOrigin::ConfPack { plugin } if plugin == install)
                    })
                {
                    continue;
                }
                let note = format!("the package import is here {}", self.at(id, package.span));
                self.push(
                    id,
                    Diagnostic::error(
                        used_span,
                        format!("plugin name \"{used}\" is also a package imported in this file"),
                    )
                    .note(note)
                    .hint(format!(
                        "import one of them under another name: {} or {}",
                        plugin_rename(install),
                        package_rename(package.path)
                    )),
                );
                continue;
            }
            if let Some(first) = names.plugins.get(used) {
                let note = format!("the first is here {}", self.at(id, first.span));
                self.push(
                    id,
                    Diagnostic::error(
                        used_span,
                        format!("two plugins imported in this file are both named {used}"),
                    )
                    .note(note)
                    .hint(format!(
                        "rename all but one with as, as in import \"{install}\" as {}",
                        alias_for(install)
                    )),
                );
                continue;
            }
            names.plugins.insert(
                used,
                PluginName {
                    install,
                    index,
                    span: used_span,
                },
            );
        }
        self.bind_std(id, file, &mut names);
        let scope = FileScope {
            packages: names
                .packages
                .iter()
                .map(|(name, p)| (name.to_string(), p.pkg.to_owned()))
                .collect(),
            unloaded: names.unloaded.iter().map(ToString::to_string).collect(),
            std: names.std.clone(),
            plugins: names
                .plugins
                .iter()
                .map(|(name, p)| {
                    let plugin = ImportedPlugin {
                        install: p.install.to_owned(),
                        shape: p.index.map(|i| installed[i].shape),
                    };
                    (name.to_string(), plugin)
                })
                .collect(),
        };
        self.files.insert(id, scope);
        self.names.insert(id, names);
    }

    /// Records the import of `key`, its path or install name, at `span` of file `id`;
    /// a second import of it is the error naming it as `what` says, and is skipped.
    fn imported_twice(
        &mut self,
        id: FileId,
        seen: &mut HashMap<&'p str, Span>,
        key: &'p str,
        span: Span,
        what: impl FnOnce() -> String,
    ) -> bool {
        let Some(&first) = seen.get(key) else {
            seen.insert(key, span);
            return false;
        };
        let note = format!("the first is here {}", self.at(id, first));
        self.push(
            id,
            Diagnostic::error(span, format!("{} is imported twice in this file", what()))
                .note(note)
                .hint("delete this import"),
        );
        true
    }

    /// Binds the std imports of `file` in `names`, after its packages and plugins: each
    /// under its default or `as` name, which no other import of the file may bind. An
    /// import of `core:schedule` is the error whose hint writes the imports of the schedule
    /// kinds the file's services write bare. An import of `std:strconv` or `core:strconv` binds
    /// its name to nothing, and is the error, reported once the code is walked, whose hint
    /// writes the imports of what replaces the calls the file reads off it. A std package may
    /// bind the prelude word it shares, `int` or `float`, by its default name, and `std:test`
    /// binds the reserved word `test`.
    fn bind_std(&mut self, id: FileId, file: &'p LoadedFile, names: &mut FileNames<'p>) {
        let mut paths: HashMap<&str, Span> = HashMap::new();
        let mut retired = None;
        for import in &file.imports.std {
            let path = match import.package {
                Some(package) => package.path(),
                None if import.path == collection::SCHEDULE || collection::gone(&import.path) => {
                    import.path.as_str()
                }
                // A path the collection lacks, which the loader reported.
                None => continue,
            };
            let what = || format!("\"{path}\"");
            if self.imported_twice(id, &mut paths, path, import.path_span, what) {
                continue;
            }
            let Some(package) = import.package else {
                if collection::gone(path) {
                    let alias = import.alias.as_ref();
                    names
                        .std
                        .bind_gone(alias.map_or(collection::GONE_NAME, |a| a.name.as_str()));
                    self.gone_imports.push((id, import.span, path));
                } else {
                    names.std.import_retired();
                    retired = Some(import.span);
                }
                continue;
            };
            names.std.import(package.path());
            let (name, span) = match &import.alias {
                Some(alias) => (alias.name.as_str(), alias.span),
                None => (package.binds(), import.path_span),
            };
            if is_reserved_word(name)
                && !(name == package.binds() && collection::binds_reserved_word(name))
            {
                self.reserved(id, span, name);
                continue;
            }
            if import.alias.is_some() && package.binds() == name {
                self.push(id, renames_nothing(span, name));
            }
            // The other import, with its own rename.
            let other = if let Some(other) = names.packages.get(name) {
                Some(("package", other.span, package_rename(other.path)))
            } else if let Some(plugin) = names.plugins.get(name) {
                Some(("plugin", plugin.span, plugin_rename(plugin.install)))
            } else {
                let at = names.std.span_of(name);
                at.zip(names.std.bound(name))
                    .map(|(at, other)| ("std package", at, std_rename(other)))
            };
            if let Some((what, at, rename)) = other {
                let note = format!("the {what} import is here {}", self.at(id, at));
                self.push(
                    id,
                    Diagnostic::error(
                        span,
                        format!("\"{name}\" is also a {what} imported in this file"),
                    )
                    .note(note)
                    .hint(format!(
                        "import one of them under another name: {} or {rename}",
                        std_rename(package)
                    )),
                );
                continue;
            }
            names.std.bind(name, package.path(), span);
        }
        if let Some(span) = retired {
            // The one-segment kinds of the file's services, which are top-level (§13).
            let kinds = file.ast.items.iter().filter_map(|item| match item {
                Item::Decl(decl) => match &decl.value {
                    DeclValue::Def(def) if def.kind == DefKind::Service => {
                        match def.arg.as_ref()?.segments.as_slice() {
                            [kind] => Some(kind.name.as_str()),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                Item::Daemon(_) | Item::Test(_) => None,
            });
            let imports = names.std.retired_imports(kinds);
            self.push(id, collection::schedule_split(span, &imports));
        }
    }

    fn build_tables(&mut self) {
        let program = self.program;
        for (pkg, package) in &program.packages {
            let pkg = pkg.as_str();
            self.tables.insert(pkg, BTreeMap::new());
            // The package's tests by name, with where each is named (§3.8).
            let mut tests: HashMap<&str, (FileId, Span)> = HashMap::new();
            for file in &package.files {
                for diagnostic in naming::check(&file.ast, program.source(file.id).text()) {
                    self.push(file.id, diagnostic);
                }
                for diagnostic in positionals::check(&file.ast) {
                    self.push(file.id, diagnostic);
                }
                for diagnostic in returns::check(&file.ast) {
                    self.push(file.id, diagnostic);
                }
                for diagnostic in proc_lines::check(&file.ast, program.source(file.id)) {
                    self.push(file.id, diagnostic);
                }
                let test_file = self.test_files.contains(&file.id);
                for item in &file.ast.items {
                    match item {
                        // What a test file may not declare is the loader's error, and
                        // enters no table, a `main` among it (§3.8).
                        Item::Decl(decl) if test_file && !test_file_holds(decl) => {}
                        Item::Decl(decl) => self.declare_top(pkg, file.id, decl),
                        Item::Test(test) => self.declare_test(&mut tests, pkg, file.id, test),
                        Item::Daemon(_) => {}
                    }
                }
            }
        }
        self.enum_names = self
            .tables
            .iter()
            .map(|(&pkg, table)| {
                let enums = table
                    .iter()
                    .filter(|(_, top)| matches!(top.decl.value, DeclValue::Enum(_)))
                    .map(|(&name, _)| name)
                    .collect();
                (pkg, enums)
            })
            .collect();
        // Package main's `main` procs are not among its folded names. A name differing
        // from `main` only in case is one mistake however many files declare a `main`, so
        // it is reported once, at the first.
        if let Some(main) = self.mains.values().next() {
            let other = self.folded.get(MAIN).and_then(|folded| folded.get(MAIN));
            if let Some(&other) = other.filter(|other| **other != MAIN) {
                let (file, span) = (main.file, main.span);
                let top = &self.tables[MAIN][other];
                let note = format!(
                    "\"{other}\" is declared here {}",
                    self.at(top.file, top.span)
                );
                self.push(file, case_only(span, MAIN, other, note));
            }
        }
        // A top-level name must not also be a name imported in one of the package's
        // files, so a first segment never has two meanings (§12.6). A declaration in the
        // import's own file is the later name there: it is reported at the declaration. One
        // in another file is reported at the import, which can take another name.
        for package in program.packages.values() {
            for file in &package.files {
                let names = &self.names[&file.id];
                // Each with what it imports and the rename that frees its name.
                let mut clashes: Vec<(String, Span, String)> = names
                    .packages
                    .iter()
                    .map(|(name, p)| (name.to_string(), p.span, package_rename(p.path)))
                    .chain(
                        (names.plugins.iter())
                            .map(|(name, p)| (name.to_string(), p.span, plugin_rename(p.install))),
                    )
                    .chain(names.std.names().filter_map(|name| {
                        let package = names.std.bound(name)?;
                        let span = names.std.span_of(name)?;
                        Some((name.to_owned(), span, std_rename(package)))
                    }))
                    .filter(|(name, ..)| self.top(file.id, name).is_some())
                    .collect();
                clashes.sort_by_key(|(_, span, ..)| span.start);
                for (name, span, rename) in clashes {
                    let top = self
                        .top(file.id, &name)
                        .expect("the clash is a top-level name");
                    let (top_file, top_span) = (top.file, top.span);
                    if top_file == file.id {
                        let taken = self
                            .taken_import(file.id, &name)
                            .expect("the clash is an import");
                        self.already(file.id, top_span, &name, taken);
                        continue;
                    }
                    let pkg = self.file_pkg[&file.id];
                    let note = format!("declared here {}", self.at(top_file, top_span));
                    self.push(
                        file.id,
                        Diagnostic::error(
                            span,
                            format!("`{name}` is already a top-level name of package {pkg}"),
                        )
                        .note(note)
                        .hint(format!("import it under another name: {rename}")),
                    );
                }
            }
        }
    }

    /// Adds `test`, of `file` in package `pkg`, to the package's `tests`, or reports it when
    /// an earlier test of the package has its name (§3.8).
    fn declare_test(
        &mut self,
        tests: &mut HashMap<&'p str, (FileId, Span)>,
        pkg: &str,
        file: FileId,
        test: &'p ast::Test,
    ) {
        let Some(&(first_file, first_span)) = tests.get(test.name.as_str()) else {
            tests.insert(&test.name, (file, test.name_span));
            return;
        };
        let note = format!("the first is here {}", self.at(first_file, first_span));
        self.push(
            file,
            Diagnostic::error(
                test.name_span,
                format!("two tests of package {pkg} are named \"{}\"", test.name),
            )
            .note(note)
            .hint("rename one of them"),
        );
    }

    /// Adds `decl`'s name to `pkg`'s table.
    fn declare_top(&mut self, pkg: &'p str, file: FileId, decl: &'p ast::Decl) {
        let ident = &decl.name;
        let name = ident.name.as_str();
        if name == "_" {
            self.discard_declared(file, ident.span, "give it a name");
            return;
        }
        if is_prelude_function(name) || name == UNCONFINED {
            let taken = self.taken_outside(file, name);
            if let Some(taken) = taken {
                self.already(file, ident.span, name, taken);
            }
            return;
        }
        if is_reserved_word(name) {
            self.reserved(file, ident.span, name);
            return;
        }
        if self.global_type_declared(file, decl) {
            return;
        }
        // Package main's `main` proc is its file's own, but meets any other `main` the
        // file sees: its own file's other one, or a package-wide `main` that is no proc.
        let local_main = pkg == MAIN && is_main(decl);
        let table = &self.tables[pkg];
        let first = if local_main {
            self.mains.get(&file).or_else(|| table.get(MAIN))
        } else if pkg == MAIN && name == MAIN {
            table.get(MAIN).or_else(|| self.mains.values().next())
        } else {
            table.get(name)
        };
        if let Some(top) = first {
            let (first_file, first_span) = (top.file, top.span);
            let note = format!("first declared here {}", self.at(first_file, first_span));
            self.push(
                file,
                Diagnostic::error(
                    ident.span,
                    format!("\"{name}\" is declared twice in package {pkg}"),
                )
                .note(note)
                .hint("rename one of them, or delete one"),
            );
            return;
        }
        let top = Top {
            file,
            span: ident.span,
            decl,
        };
        if local_main {
            self.mains.insert(file, top);
            return;
        }
        let table = self.tables.get_mut(pkg).expect("every package has a table");
        let least = self
            .folded
            .entry(pkg)
            .or_default()
            .entry(name.to_ascii_lowercase())
            .or_insert(name);
        let other = (*least != name).then(|| {
            let t = &table[*least];
            (*least, t.file, t.span)
        });
        *least = (*least).min(name);
        table.insert(name, top);
        if let Some((other, at_file, at_span)) = other {
            let note = format!("\"{other}\" is declared here {}", self.at(at_file, at_span));
            self.push(file, case_only(ident.span, name, other, note));
        }
    }

    /// What `name` names in `file`, locals aside: a local definition in scope, innermost
    /// first, then the package's top level, the file's imported packages, its plugins,
    /// its std packages, a std namespace whose package it does not import ([`StdFix`]),
    /// the prelude. Package main's `main` is the file's own (§3.7).
    pub(crate) fn lookup(&self, file: FileId, name: &str) -> Option<Target<'p>> {
        if let Some(id) = self.local_def(name) {
            let site = &self.locals[id];
            return Some(Target::Decl {
                pkg: site.pkg,
                decl: site.decl,
            });
        }
        let pkg = self.file_pkg[&file];
        if let Some(top) = self.top(file, name) {
            return Some(Target::Decl {
                pkg,
                decl: top.decl,
            });
        }
        self.files[&file].target(self.program, name)
    }

    /// The top-level name `name` of `file`'s package, as `file` sees it: package main's
    /// `main` is the file's own, when it declares one (§3.7).
    fn top(&self, file: FileId, name: &str) -> Option<&Top<'p>> {
        let pkg = self.file_pkg[&file];
        let main = (pkg == MAIN && name == MAIN).then(|| self.mains.get(&file));
        main.flatten().or_else(|| {
            self.tables[pkg]
                .get(name)
                .filter(|top| self.visible(file, top))
        })
    }

    /// The name `name` of package `pkg`, which `file` reads through an import of it, when
    /// `file` may see it.
    pub(crate) fn member_top(&self, file: FileId, pkg: &str, name: &str) -> Option<&Top<'p>> {
        self.tables[pkg]
            .get(name)
            .filter(|top| self.visible(file, top))
    }

    /// Whether `file` may see `top`, a top-level name of a package (§3.8): what a test file
    /// declares is seen only by the test files of its package, and by the tests, which set
    /// [`Self::in_test`] as they are walked and run.
    fn visible(&self, file: FileId, top: &Top<'p>) -> bool {
        if !self.test_files.contains(&top.file) {
            return true;
        }
        let pkg = self.file_pkg.get(&top.file).copied();
        self.file_pkg.get(&file).copied() == pkg
            && (self.test_files.contains(&file) || self.in_test == pkg)
    }

    /// The identity of `decl` when it is one of package main's `main` procs: `main~<escaped
    /// stem>`, from the file that declares it, so no other file's loading renames it (§4.4).
    pub(crate) fn main_identity(&self, decl: &ast::Decl) -> Option<String> {
        let (&file, _) = self
            .mains
            .iter()
            .find(|(_, top)| std::ptr::eq(top.decl, decl))?;
        Some(self.main_identity_of(file))
    }

    /// The identity of the `main` proc of package main's `file`, by its file's stem.
    fn main_identity_of(&self, file: FileId) -> String {
        let path = self.program.source(file).path();
        let stem = Path::new(path).file_stem().and_then(|stem| stem.to_str());
        main_identity(stem.unwrap_or(path))
    }

    /// The file top-level declaration `decl` of `pkg` is declared in, package main's
    /// `main` procs among them.
    pub(crate) fn top_file(&self, pkg: &str, decl: &ast::Decl) -> Option<FileId> {
        let top = self.tables.get(pkg)?.get(decl.name.name.as_str());
        top.filter(|top| std::ptr::eq(top.decl, decl))
            .or_else(|| self.mains.values().find(|top| std::ptr::eq(top.decl, decl)))
            .map(|top| top.file)
    }

    /// The local definition `name` names in the current scope, innermost first.
    fn local_def(&self, name: &str) -> Option<usize> {
        let mut at = self.scope;
        while let Some(scope) = at {
            let scope = &self.scopes[scope];
            if let Some(&id) = scope.names.get(name) {
                return Some(id);
            }
            at = scope.parent;
        }
        None
    }

    /// The names of the fields of the struct whose qualified identity (§3.6) is `identity`,
    /// in declaration order: the local definition in scope, innermost first, when it is that
    /// package's struct, and otherwise the package's top-level one. `None` for an identity
    /// that names no struct.
    pub(crate) fn struct_field_names(&self, identity: &str) -> Option<Vec<String>> {
        let (pkg, name) = identity.rsplit_once('.').unwrap_or((MAIN, identity));
        let local = self
            .local_def(name)
            .map(|id| &self.locals[id])
            .filter(|site| site.pkg == pkg)
            .map(|site| site.decl);
        let decl = local.or_else(|| Some(self.tables.get(pkg)?.get(name)?.decl))?;
        let DeclValue::Struct(declared) = &decl.value else {
            return None;
        };
        Some(
            declared
                .fields
                .iter()
                .map(|field| field.name.name.clone())
                .collect(),
        )
    }

    /// Records `name`, written at `span` of `file`, as a use of the local definition it
    /// names, if it names one.
    fn record_use(&mut self, file: FileId, name: &str, span: Span) {
        if let Some(id) = self.local_def(name) {
            self.uses.insert((file, span.start), id);
        }
    }

    /// [`lookup`](Self::lookup) of `name` read at `span` of `file`, which records a use
    /// of a local definition, and a std namespace the file does not import as a [`StdFix`].
    pub(crate) fn lookup_at(&mut self, file: FileId, name: &str, span: Span) -> Option<Target<'p>> {
        self.record_use(file, name, span);
        let target = self.lookup(file, name);
        if let Some(Target::Std(_)) = target {
            if let Some((_, Some(fix))) = self.names[&file].std.value_target(name) {
                self.std_fix(file, span, fix);
            }
        }
        target
    }

    /// What `name`, the root of a field chain read in `file`, names: as
    /// [`lookup`](Self::lookup), but a name the prelude shares, `int` or `float`, is its std
    /// namespace before a `.`, bound or not imported ([`StdFix`]), never the prelude's
    /// conversion (§3.4).
    pub(crate) fn lookup_root(&self, file: FileId, name: &str) -> Option<Target<'p>> {
        if !collection::shares_prelude_name(name) {
            return self.lookup(file, name);
        }
        let target = self.files[&file].std.namespace_target(name);
        target.map(|(ns, _)| Target::Std(ns))
    }

    /// [`lookup_root`](Self::lookup_root) of `name` read at `span` of `file`, which records
    /// what [`lookup_at`](Self::lookup_at) records, and what a name the prelude shares names
    /// there, for [`Resolved::lookup`].
    pub(crate) fn lookup_root_at(
        &mut self,
        file: FileId,
        name: &str,
        span: Span,
    ) -> Option<Target<'p>> {
        if !collection::shares_prelude_name(name) {
            return self.lookup_at(file, name, span);
        }
        let (ns, fix) = self.files[&file].std.namespace_target(name).unzip();
        if let Some(fix) = fix.flatten() {
            self.std_fix(file, span, fix);
        }
        self.namespace_roots.insert((file, span.start), ns);
        ns.map(Target::Std)
    }

    /// Reports `name.member`, read at `span` of `file` where `name` names nothing, when it is
    /// a call of a gone package, and records what replaces it for the import's error. Returns
    /// whether the read is reported, or is covered by that error: any read off a name a gone
    /// import binds.
    pub(crate) fn gone_read(
        &mut self,
        file: FileId,
        name: &str,
        member: &Member,
        span: Span,
    ) -> bool {
        let bound = self.files[&file].std.is_gone(name);
        if !bound && name != collection::GONE_NAME {
            return false;
        }
        let Member::Name(member) = member else {
            return bound;
        };
        let Some(ns) = collection::gone_call(&member.name) else {
            return bound;
        };
        let diagnostic = collection::gone_call_error(span, name, ns);
        self.push(file, diagnostic);
        self.gone_uses.entry(file).or_default().insert(ns);
        true
    }
}

impl<'p> Resolved<'p> {
    /// What `name`, written at `span` of `file` of `program`, names, locals aside:
    /// [`Resolver::lookup`]'s §3.5 order read off the finished tables, for the checker
    /// and the IR builder, a local definition by the use the resolver recorded, and a name
    /// the prelude shares before a `.` by [`Resolver::lookup_root_at`]'s record.
    pub(crate) fn lookup<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        name: &str,
        span: Span,
    ) -> Option<Target<'r>> {
        if collection::shares_prelude_name(name) {
            if let Some(&ns) = self.namespace_roots.get(&(file, span.start)) {
                return ns.map(Target::Std);
            }
        }
        if self.locals.captured.contains(&(file, span.start)) {
            return Some(Target::Unknown);
        }
        let local = self.locals.uses.get(&(file, span.start));
        if let Some(def) = local.and_then(|at| self.locals.defs.get(at)) {
            return Some(Target::Decl {
                pkg: def.pkg,
                decl: def.decl,
            });
        }
        let (pkg, _) = program
            .packages
            .iter()
            .find(|(_, p)| p.files.iter().any(|f| f.id == file))?;
        if let Some(declared) = self.declared(file, pkg, name) {
            return Some(Target::Decl {
                pkg,
                decl: declared.decl,
            });
        }
        self.files.get(&file)?.target(program, name)
    }

    /// The top-level declaration `name` of package `pkg`, read in `file`: package main's
    /// `main` is the file's own, when it declares one (§3.7).
    pub(crate) fn declared(&self, file: FileId, pkg: &str, name: &str) -> Option<&Declared<'p>> {
        let main = (pkg == MAIN && name == MAIN).then(|| self.mains.get(&file));
        main.flatten()
            .or_else(|| self.packages.get(pkg)?.names.get(name))
    }

    /// The local definition `decl`, of `file`, when it is one (§4.4).
    pub(crate) fn local(&self, file: FileId, decl: &ast::Decl) -> Option<&LocalDef<'p>> {
        self.locals
            .defs
            .get(&(file, decl.name.span.start))
            .filter(|def| std::ptr::eq(def.decl, decl))
    }

    /// The value field `index` of struct `decl` of package `pkg` holds where a literal read
    /// in `file` leaves it out: its default, when that evaluated (§2.5).
    pub(crate) fn struct_default(
        &self,
        file: FileId,
        pkg: &str,
        decl: &ast::Decl,
        index: usize,
    ) -> Option<&Value> {
        let DeclValue::Struct(of) = &decl.value else {
            return None;
        };
        let field = of.fields.get(index)?;
        let declared_in = match self.local(file, decl) {
            Some(local) => local.file,
            None => self.packages.get(pkg)?.names.get(&decl.name.name)?.file,
        };
        self.struct_defaults
            .get(&(declared_in, field.name.span.start))
    }

    /// The declaration `Name` or `pkg.Name` names in `file` of `program`, with its
    /// package: [`Resolver::decl_named`] read off the finished tables, for the checker
    /// and the IR builder. An alias of one by its name is that one (§5.12).
    pub(crate) fn decl_named<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        name: &QName,
    ) -> Option<(&'r str, &'r ast::Decl)> {
        let (pkg, decl) = self.decl_written(program, file, name)?;
        Some(self.alias_end(program, file, pkg, decl))
    }

    /// The declaration `Name` or `pkg.Name` names in `file` of `program`, an alias as it
    /// is.
    pub(crate) fn decl_written<'r>(
        &'r self,
        program: &'r Program,
        file: FileId,
        name: &QName,
    ) -> Option<(&'r str, &'r ast::Decl)> {
        match name.segments.as_slice() {
            [ty] => match self.lookup(program, file, &ty.name, ty.span)? {
                Target::Decl { pkg, decl } => Some((pkg, decl)),
                _ => None,
            },
            [pkg, ty] => match self.lookup(program, file, &pkg.name, pkg.span)? {
                Target::Package(pkg) => {
                    let declared = self.packages.get(pkg)?.names.get(&ty.name)?;
                    Some((pkg, declared.decl))
                }
                _ => None,
            },
            _ => None,
        }
    }
}

impl<'p> Resolver<'p, '_> {
    /// Reports `name`, read at `span` of `file`, as undefined, with the best hint:
    /// the plugin or package import it lacks, else the one std function named like
    /// `member`, the member read off it, or like a bare `name` that is no primitive type,
    /// else the afk spelling of another language's boolean or null, else the nearest
    /// visible name. A bare `sleep` is not unknown: its error writes `time.sleep` in its
    /// place (§14.8). `locals` are the visible locals, innermost first, all in `file`.
    pub(crate) fn undefined(
        &mut self,
        file: FileId,
        span: Span,
        name: &str,
        member: Option<&str>,
        locals: &[(&str, Span)],
    ) {
        let names = &self.names[&file];
        if name == "sleep" && member.is_none() {
            let diag = sleep_moved(span, "(d)", &names.std);
            return self.push(file, diag);
        }
        let pkg = self.file_pkg[&file];
        // The file declares no `main` of its own, or `name` would have named it.
        let main = (pkg == MAIN && name == MAIN).then(|| self.mains.values().next());
        if let Some(main) = main.flatten() {
            let note = format!("a main is declared here {}", self.at(main.file, main.span));
            let diag = Diagnostic::error(span, "this file cannot name \"main\"")
                .note(note)
                .hint("main is local to its file: move what it runs into a proc of its own, and call that");
            return self.push(file, diag);
        }
        let mut diag = Diagnostic::error(span, format!("unknown name \"{name}\""));
        if let Some((path, bound)) = names.renamed(name) {
            let read = member.map_or(bound.to_owned(), |m| format!("{bound}.{m}"));
            diag = diag.hint(format!(
                "this file imports \"{path}\" as {bound}: write {read}"
            ));
            return self.push(file, diag);
        }
        let installed_imports: HashSet<&str> = names.plugins.values().map(|p| p.install).collect();
        let installs: Vec<&str> = self
            .opts
            .installed
            .iter()
            .filter(|p| {
                p.shape != PluginShape::Companion
                    && p.leaf() == name
                    && !installed_imports.contains(p.name.as_str())
            })
            .map(|p| p.name.as_str())
            .collect();
        if !installs.is_empty() {
            diag = diag.hint(import_hint(name, &installs));
        } else if let Some(hint) = self.package_hint(name, pkg) {
            diag = diag.hint(hint);
        } else if let Some(hint) = member.and_then(|m| std_member_hint(m, &names.std)) {
            diag = diag.hint(hint);
        } else if let Some(hint) = (member.is_none() && !is_primitive(name))
            .then(|| self.homes_hint(file, name))
            .flatten()
        {
            diag = diag.hint(hint);
        } else if let Some(hint) = habit_hint(name) {
            diag = diag.hint(hint);
        } else {
            let mut candidates: Vec<(&str, Origin<'_>)> = LITERALS
                .into_iter()
                .map(|literal| (literal, Origin::Visible))
                .collect();
            candidates.extend(
                locals
                    .iter()
                    .map(|(local, at)| (*local, Origin::At(self.at(file, *at)))),
            );
            candidates.extend(
                self.tables[pkg]
                    .iter()
                    .filter(|(_, t)| self.visible(file, t))
                    .map(|(top, t)| (*top, t))
                    .chain(self.mains.get(&file).map(|t| (MAIN, t)))
                    .map(|(top, t)| (top, Origin::At(self.at(t.file, t.span)))),
            );
            let mut imported: Vec<&str> = names
                .packages
                .keys()
                .chain(names.plugins.keys())
                .copied()
                .collect();
            imported.sort_unstable();
            candidates.extend(imported.into_iter().map(|n| (n, Origin::Visible)));
            let std = names.std.value_names().into_iter();
            candidates.extend(std.map(|(n, import)| (n, Origin::of_std(import))));
            candidates.extend(PRELUDE.map(|n| (n, Origin::Visible)));
            for plugin in self.opts.installed {
                let unimported = plugin.shape != PluginShape::Companion
                    && !installed_imports.contains(plugin.name.as_str());
                if unimported && candidates.iter().all(|(n, _)| *n != plugin.leaf()) {
                    candidates.push((plugin.leaf(), Origin::Unimported(&plugin.name)));
                }
            }
            let spellings: Vec<&str> = candidates.iter().map(|(n, _)| *n).collect();
            if let Some(near) = nearest(name, &spellings) {
                let (_, origin) = candidates
                    .iter()
                    .find(|(n, _)| *n == near)
                    .expect("the nearest is a candidate");
                diag = diag.hint(origin.did_you_mean(near));
            } else if let Some(member) = member
                .is_none()
                .then(|| self.member_near(file, name))
                .flatten()
            {
                // A word near a member's, which only the enum its place expects makes one.
                diag = diag.hint(format!("did you mean {member}?"));
            }
        }
        self.push(file, diag);
    }

    /// The hint for the bare unknown name `name`, read in `file`, that names each package it
    /// declares a name in: first the user packages the file imports, by the name it binds
    /// them as, then the plugins it imports that declare an action or a withable of the
    /// name, then std (§14), where the file imports it or not.
    fn homes_hint(&self, file: FileId, name: &str) -> Option<String> {
        let names = &self.names[&file];
        let mut homes: Vec<(&str, String)> = Vec::new();
        let mut packages: Vec<(&str, &PackageName<'_>)> = names
            .packages
            .iter()
            .map(|(bound, p)| (*bound, p))
            .collect();
        packages.sort_unstable_by_key(|(bound, _)| *bound);
        for (bound, package) in packages {
            let declared = self
                .tables
                .get(package.pkg)
                .and_then(|table| table.get(name));
            if declared.is_some_and(|top| self.visible(file, top)) {
                homes.push((package.path, format!("{bound}.{name}")));
            }
        }
        let mut plugins: Vec<(&str, &PluginName<'_>)> =
            names.plugins.iter().map(|(bound, p)| (*bound, p)).collect();
        plugins.sort_unstable_by_key(|(bound, _)| *bound);
        for (bound, plugin) in plugins {
            let declares = self
                .opts
                .schemas
                .plugin(plugin.install)
                .is_some_and(|schema| {
                    schema.actions.contains_key(name) || schema.withables.contains_key(name)
                });
            if declares {
                homes.push((plugin.install, format!("{bound}.{name}")));
            }
        }
        homes.extend(std_homes(name, &names.std));
        homes_hint(name, &homes)
    }

    /// The hint for the unknown name `name` when it is the last segment of a loaded package's
    /// path, read in a file of package `pkg`: the file's own package needs no import, and
    /// any other is imported by its path, each loaded one that ends in `name` written out.
    fn package_hint(&self, name: &str, pkg: &str) -> Option<String> {
        if name == MAIN {
            return None;
        }
        if leaf(pkg) == name && pkg != MAIN {
            return Some(format!(
                "{name} is this file's own package: use its names without the package"
            ));
        }
        let paths: Vec<&str> = self
            .program
            .packages
            .iter()
            .filter(|(key, _)| leaf(key) == name)
            .filter_map(|(_, package)| package.path.as_deref())
            .collect();
        match paths.as_slice() {
            [] => None,
            [path] => Some(format!(
                "package {name} is not imported in this file: add import \"{path}\""
            )),
            _ => {
                let adds: Vec<String> = paths
                    .iter()
                    .map(|path| format!("import \"{path}\""))
                    .collect();
                Some(format!(
                    "{name} is not imported in this file, and {} packages end in it: add {}",
                    paths.len(),
                    adds.join(" or ")
                ))
            }
        }
    }

    /// Reports `member` of package `pkg`, read at `span` of `file`, as unknown.
    pub(crate) fn unknown_member(&mut self, file: FileId, span: Span, pkg: &str, member: &str) {
        let table = &self.tables[pkg];
        let spellings: Vec<&str> = table
            .iter()
            .filter(|(_, top)| self.visible(file, top))
            .map(|(&name, _)| name)
            .collect();
        let mut diag = Diagnostic::error(span, format!("package {pkg} has no name \"{member}\""));
        if let Some(near) = nearest(member, &spellings) {
            let top = &table[near];
            diag = diag.hint(format!(
                "did you mean \"{near}\" {}?",
                self.at(top.file, top.span)
            ));
        }
        self.push(file, diag);
    }

    /// Reports a package, plugin or std namespace, named `name` at `span`, used as a
    /// value.
    pub(crate) fn not_a_value(&mut self, file: FileId, span: Span, target: Target<'p>, name: &str) {
        let what = match target {
            Target::Package(pkg) => format!("package {pkg}"),
            Target::Plugin => format!("plugin {name}"),
            Target::Std(ns) => {
                let agents = self.program.agents;
                let mut diag = collection::not_a_value(span, ns, name, agents);
                // The namespace read bare where a function of its name is meant.
                if collection::is_namespace(ns, agents) {
                    if let Some(hint) = self.homes_hint(file, name) {
                        diag = diag.hint(hint);
                    }
                }
                return self.push(file, diag);
            }
            _ => return,
        };
        self.push(
            file,
            Diagnostic::error(span, format!("{what} is not a value"))
                .hint(format!("name one of its members, as in {name}.<name>")),
        );
    }

    fn walk_all(&mut self) {
        let program = self.program;
        for (pkg, package) in &program.packages {
            for file in &package.files {
                let mut walk = Walk {
                    file: file.id,
                    pkg,
                    frames: Frames::default(),
                    at: In::Load,
                };
                for item in &file.ast.items {
                    match item {
                        Item::Decl(decl) => {
                            self.owner = Some((pkg.as_str(), decl.name.name.as_str()));
                            self.walk_decl(&mut walk, decl);
                            self.owner = None;
                        }
                        Item::Daemon(daemon) => {
                            let of = BodyOf::Daemon;
                            self.walk_body(&mut walk, &daemon.body, None, In::Slot, of);
                        }
                        Item::Test(test) => self.walk_test(&mut walk, test),
                    }
                }
            }
        }
    }

    /// A test's body (§3.8): walked as a proc's body with no parameters, seeing the names of
    /// its package's test files.
    fn walk_test(&mut self, w: &mut Walk<'p>, test: &'p ast::Test) {
        let outer = self.in_test.replace(self.file_pkg[&w.file]);
        let at = std::mem::replace(&mut w.at, In::Proc);
        w.frames.push(Vec::new());
        self.walk_block(w, &test.body);
        w.frames.pop();
        w.at = at;
        self.in_test = outer;
    }

    /// A declaration, top-level or local (§4.4).
    fn walk_decl(&mut self, w: &mut Walk<'p>, decl: &'p ast::Decl) {
        match &decl.value {
            // A constant is resolved as it is evaluated; only a top-level one reaches here,
            // a local one going through `walk_local`.
            DeclValue::Const(value) => self.struct_constant_body(w.file, decl, value),
            DeclValue::Def(def) => {
                if let Some(kind) = &def.arg {
                    self.check_kind(w.file, def.kind, KindForm::of(def), kind);
                }
                if let Some(ty) = &def.ret {
                    self.walk_type(w.file, ty, TypeUse::Signature);
                }
                // An agent's settings are its call's arguments, read at load, whose bare
                // words the checker judges against their settings; its callee names the
                // kind, checked above.
                let at = std::mem::replace(&mut w.at, In::Load);
                let local = !self.hidden.is_empty();
                for arg in def.args() {
                    self.walk_expr(w, &arg.value, ENUM);
                    self.agent_arg(w.file, local, &arg.value);
                }
                w.at = at;
                let of = match (def.kind, def.colon_eq) {
                    (DefKind::Agent, false) => BodyOf::Agent { local },
                    (DefKind::Agent, true) => BodyOf::LocalAgent,
                    _ => BodyOf::Def(decl),
                };
                if let Some(body) = &def.body {
                    self.walk_body(w, body, Some(def.kind), In::Slot, of);
                }
            }
            DeclValue::Proc(proc) => {
                // Its type parameters are read wherever its signature and body write a
                // type (§8.7).
                let vars = self.type_params_of(w.file, decl);
                let outer = std::mem::replace(&mut self.type_params, vars);
                let at = std::mem::replace(&mut w.at, In::Proc);
                for param in &proc.params {
                    if let Some(ty) = &param.ty {
                        self.walk_type(w.file, ty, TypeUse::Signature);
                    }
                    if let Some(default) = &param.default {
                        self.walk_expr(w, default, VALUE);
                        // Every name in the default is resolved, so its calls run now.
                        self.load_calls_in(w.file, LoadSite::Default, default);
                    }
                }
                let ret_use = if proc.rets.len() == 1 {
                    TypeUse::ScopeReturn
                } else {
                    TypeUse::Signature
                };
                for ty in &proc.rets {
                    self.walk_type(w.file, ty, ret_use);
                }
                w.frames.push(Vec::new());
                // Package main's top-level `main` can drop its parameter (§18.2); any other
                // proc renames it. A `~` parameter's name is part of the proc's type (§2.7),
                // which neither can change, so it is never warned of.
                // A top-level proc is the one no local definition is walked around.
                let main = self.hidden.is_empty() && w.pkg == MAIN && is_main(decl);
                for param in &proc.params {
                    let unread = match (param.named_only, main) {
                        (Some(_), _) => None,
                        (None, true) => Some(Unread::DropMain),
                        (None, false) => Some(Unread::Rename),
                    };
                    let (mutable, site) = (param.mutable, param.span);
                    self.declare_at(w, &param.name, Role::Param, mutable, site, unread);
                }
                self.walk_block(w, &proc.body);
                w.frames.pop();
                w.at = at;
                self.type_params = outer;
            }
            // Its type parameters are read wherever its fields write a type (§5.8).
            DeclValue::Struct(fields) => {
                let vars = self.type_params_of(w.file, decl);
                let outer = std::mem::replace(&mut self.type_params, vars);
                self.walk_struct(w.file, fields);
                self.type_params = outer;
            }
            DeclValue::Enum(decl) => self.walk_enum(w.file, decl),
            // A struct field that is a proc is called from code, as a proc is (§2.5).
            DeclValue::StructBody(body) => {
                match self.struct_body(w.file, body) {
                    BodyHeader::Constant => {
                        self.check_type_name(w.file, &body.header, TypeUse::Constant);
                        self.misnamed_constant(w.file, decl);
                    }
                    BodyHeader::Refused => {
                        self.generic_header(w.file, &body.header);
                        self.misnamed_constant(w.file, decl);
                    }
                    // Its one error is the header's, so the name is not judged.
                    BodyHeader::NotStruct => {
                        self.check_type_name(w.file, &body.header, TypeUse::Header);
                    }
                }
                self.walk_body(w, &body.body, None, In::Proc, BodyOf::StructBody);
            }
            // Its type parameters are read wherever its type writes one (§5.12).
            DeclValue::Alias(alias) => {
                let vars = self.type_params_of(w.file, decl);
                let outer = std::mem::replace(&mut self.type_params, vars);
                self.walk_type(w.file, &alias.ty, TypeUse::Alias);
                self.type_params = outer;
                self.alias_cycle(w.file, w.pkg, decl);
            }
        }
    }

    /// The type parameters proc, struct or type alias `decl`, declared in `file`, takes (§8.7,
    /// §5.8, §5.12). A second one of a name is reported; a type's name reads the first. One
    /// that is a capitalised word read as a global type (`List`, `Map`, `Result`), a local
    /// definition in scope, or a name the package, an import or the prelude holds is refused
    /// (§12.6): it would hide it in the type.
    fn type_params_of(&mut self, file: FileId, decl: &ast::Decl) -> Vec<Arc<TypeVar>> {
        for param in decl.type_params() {
            let name = param.name.as_str();
            if let Some(global) = parser::retired_type(name) {
                let message = format!("\"{name}\" is read as the global type {global}");
                self.global_type_refused(file, param.span, &message);
                continue;
            }
            let taken = self
                .taken_local_def(name)
                .or_else(|| self.taken_outside(file, name));
            if let Some(taken) = taken {
                self.already(file, param.span, name, taken);
            }
        }
        for (i, param) in decl.type_params().iter().enumerate() {
            if decl.type_params()[..i].iter().any(|p| p.name == param.name) {
                self.push(
                    file,
                    Diagnostic::error(
                        param.span,
                        format!(
                            "type parameter \"{}\" of {} is declared twice",
                            param.name, decl.name.name
                        ),
                    )
                    .hint("give each its own name"),
                );
            }
        }
        type_vars(file, decl)
    }

    /// Reports the name of `decl`, a struct constant written as a settings body, when it is
    /// not spelled as a constant's (§5.3).
    fn misnamed_constant(&mut self, file: FileId, decl: &ast::Decl) {
        if let Some(diag) = naming::misnaming(&decl.name, "constant", Case::Upper) {
            self.push(file, diag);
        }
    }

    /// A struct declaration's fields: each type, and each name declared once.
    fn walk_struct(&mut self, file: FileId, decl: &'p ast::StructDecl) {
        for field in &decl.fields {
            if let Some(ty) = &field.ty {
                self.walk_type(file, ty, TypeUse::Field);
            }
        }
        self.fields_once(file, decl.fields.iter().map(|f| &f.name));
    }

    /// Reports each of one declaration's field `names` that an earlier one already
    /// declared.
    fn fields_once(&mut self, file: FileId, names: impl Iterator<Item = &'p Ident>) {
        let mut seen: HashMap<&str, Span> = HashMap::new();
        for ident in names {
            let name = ident.name.as_str();
            let Some(&first) = seen.get(name) else {
                seen.insert(name, ident.span);
                continue;
            };
            let note = format!("the first is here {}", self.at(file, first));
            self.push(
                file,
                Diagnostic::error(ident.span, format!("field \"{name}\" is declared twice"))
                    .note(note)
                    .hint("delete one"),
            );
        }
    }

    /// An enum declaration's members: the types of the values each carries, each member
    /// declared once, and no two differing only in case (§2.4).
    fn walk_enum(&mut self, file: FileId, decl: &'p ast::EnumDecl) {
        let mut seen: Vec<&Ident> = Vec::new();
        for member in &decl.members {
            for value in &member.values {
                self.walk_type(file, &value.ty, TypeUse::Field);
            }
            let ident = &member.name;
            let name = ident.name.as_str();
            if let Some(first) = seen.iter().find(|m| m.name == name) {
                let note = format!("the first is here {}", self.at(file, first.span));
                self.push(
                    file,
                    Diagnostic::error(ident.span, format!("member \"{name}\" is declared twice"))
                        .note(note)
                        .hint("delete one"),
                );
                continue;
            }
            if let Some(other) = seen.iter().find(|m| m.name.eq_ignore_ascii_case(name)) {
                let note = format!(
                    "\"{}\" is declared here {}",
                    other.name,
                    self.at(file, other.span)
                );
                self.push(file, case_only(ident.span, name, &other.name, note));
            }
            seen.push(ident);
        }
    }

    fn walk_type(&mut self, file: FileId, ty: &ast::Type, used: TypeUse) {
        // What a proc returns whole, `afkd.Scope` may be; what is nested in it may not.
        let inner = if used == TypeUse::ScopeReturn {
            TypeUse::Signature
        } else {
            used
        };
        match &ty.kind {
            TypeKind::List(item) | TypeKind::Optional(item) => {
                self.walk_type(file, item, inner);
            }
            TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
                self.walk_type(file, one, inner);
                self.walk_type(file, other, inner);
            }
            TypeKind::Named(name) => {
                self.type_read(file, name);
                self.check_type_name(file, name, used);
            }
            TypeKind::Applied { name, args } => {
                self.type_read(file, name);
                self.check_type_name(file, name, used);
                for arg in args {
                    self.walk_type(file, arg, inner);
                }
            }
            // A proc type's parts are a signature's, wherever it is written (§8.1).
            TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.walk_type(file, ty, TypeUse::Signature);
                }
            }
            _ => {}
        }
    }

    /// The declaration `Name` or `pkg.Name` names in `file`: `Repo` of the file's
    /// package, or `shared.Repo` of a package it imports, with that package. An alias of
    /// one by its name is that one (§5.12). [`Resolved::decl_named`] reads the same off the
    /// finished tables.
    pub(crate) fn decl_named(
        &self,
        file: FileId,
        name: &QName,
    ) -> Option<(&'p str, &'p ast::Decl)> {
        let (pkg, decl) = self.decl_written(file, name)?;
        Some(self.alias_end(file, pkg, decl))
    }

    /// The declaration `Name` or `pkg.Name` names in `file`, an alias as it is.
    pub(crate) fn decl_written(
        &self,
        file: FileId,
        name: &QName,
    ) -> Option<(&'p str, &'p ast::Decl)> {
        match name.segments.as_slice() {
            [ty] => match self.lookup(file, &ty.name)? {
                Target::Decl { pkg, decl } => Some((pkg, decl)),
                _ => None,
            },
            [pkg, ty] => match self.lookup(file, &pkg.name)? {
                Target::Package(pkg) => Some((pkg, self.tables[pkg].get(ty.name.as_str())?.decl)),
                _ => None,
            },
            _ => None,
        }
    }

    /// The names of the structs, enums and type aliases of package `pkg`.
    fn type_names(&self, pkg: &str) -> Vec<&'p str> {
        self.tables[pkg]
            .iter()
            .filter(|(_, top)| {
                matches!(
                    top.decl.value,
                    DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_)
                )
            })
            .map(|(name, _)| *name)
            .collect()
    }

    /// [`check_type_name`](Self::check_type_name) of a struct literal's name, with the
    /// struct it names, when it names one, itself or through aliases (§5.12): looked up
    /// once, as every literal asks. `types` are the types in its brackets, which the aliases
    /// it goes through read their type parameters as.
    pub(crate) fn literal_struct(
        &mut self,
        file: FileId,
        name: &QName,
        types: &'p [ast::Type],
    ) -> Option<(&'p str, &'p ast::Decl)> {
        // A name of one word, written where no local definition is in scope and with no types
        // in brackets, ends at the same struct each time, and has been recorded as named the
        // first: `Id[Job]` and `Id[Other]` end at different structs.
        let word = match name.segments.as_slice() {
            [ty] if types.is_empty() && self.written_memo_holds() => Some(ty.name.as_str()),
            _ => None,
        };
        if let Some(known) = word.and_then(|word| self.written.structs.get(&file)?.get(word)) {
            return Some(*known);
        }
        let found = self
            .decl_named(file, name)
            .and_then(|(pkg, decl)| self.literal_end(file, pkg, decl, types));
        match (found, name.segments.as_slice()) {
            (Some(_), [ty, ..]) => {
                self.record_use(file, &ty.name, ty.span);
                self.name_written(file, name);
            }
            _ => self.check_type_name(file, name, TypeUse::Literal),
        }
        if let (Some(word), Some(found)) = (word, found) {
            self.written
                .structs
                .entry(file)
                .or_default()
                .insert(word.to_owned(), found);
        }
        found
    }

    /// Checks a named type (§5.1, §5.2, §5.4, §5.8), written for `used`: a struct, enum
    /// or type alias of the file's package or of a package it imports; a handle
    /// type of a plugin the file imports, whose names the plugin's manifest gives, its
    /// `<leaf>.Error`, or a worker kind's agent or reply type, which the checker judges;
    /// or a std package's type, `afkd.Run`, `fs.Error` or `claude.Session`, refused as a
    /// signature or field type only when it is `afkd.Scope`. A std type the file does not
    /// import is an error; `core.Run` and `Process_Result` are errors, and `afkd.Result` is
    /// an error whose hint writes `result[T, E]`.
    pub(crate) fn check_type_name(&mut self, file: FileId, name: &QName, used: TypeUse) {
        // A one-word name already found to be a struct, enum or alias, where no type parameter
        // is in play and no local definition is in scope, is found again and checks nothing more.
        let word = match name.segments.as_slice() {
            [word]
                if used != TypeUse::Header
                    && self.type_params.is_empty()
                    && self.hidden_type_params.is_empty()
                    && self.written_memo_holds() =>
            {
                Some(word.name.as_str())
            }
            _ => None,
        };
        if word.is_some_and(|word| {
            self.written
                .types
                .get(&file)
                .is_some_and(|types| types.contains(word))
        }) {
            return;
        }
        // A type parameter of the proc being walked, before any type of its name (§8.7).
        if let [word] = name.segments.as_slice() {
            if let Some(var) = self.type_params.iter().find(|var| var.name == word.name) {
                if used == TypeUse::Literal {
                    self.push(
                        file,
                        Diagnostic::error(
                            name.span,
                            format!("{} is a type parameter, not a struct", word.name),
                        )
                        .hint("a literal Name{ field: value } builds a struct, declared with Name :: struct { … }"),
                    );
                    return;
                }
                let var = Arc::clone(var);
                self.type_vars.insert((file, name.span), var);
                self.read_around();
                return;
            }
            let mut hidden = self.hidden_type_params.iter().rev();
            if let Some(var) = hidden.find(|var| var.name == word.name) {
                let message = format!(
                    "type parameter \"{}\" of {} cannot be read in a local definition",
                    var.name, var.proc
                );
                self.push(
                    file,
                    Diagnostic::error(name.span, message).hint(
                        "a local definition captures nothing: write the type out in its place",
                    ),
                );
                return;
            }
        }
        if let [ty, ..] = name.segments.as_slice() {
            self.record_use(file, &ty.name, ty.span);
        }
        self.name_written(file, name);
        if let Some(value @ (DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_))) =
            self.decl_named(file, name).map(|(_, decl)| &decl.value)
        {
            if used == TypeUse::Header {
                self.not_a_struct(file, name, Some(value));
            } else if let Some(word) = word {
                self.written
                    .types
                    .entry(file)
                    .or_default()
                    .insert(word.to_owned());
            }
            return;
        }
        let segments: Vec<&str> = name.segments.iter().map(|s| s.name.as_str()).collect();
        let package = match segments.as_slice() {
            [pkg, _] => match self.lookup(file, pkg) {
                Some(Target::Package(pkg)) => Some(pkg),
                _ => None,
            },
            _ => None,
        };
        let names = &self.names[&file];
        // A gone import's error covers each type read off it.
        if let [first, _] = segments.as_slice() {
            if names.std.is_gone(first) {
                return;
            }
        }
        let std = match segments.as_slice() {
            [first, _]
                if names.packages.contains_key(first) || names.plugins.contains_key(first) =>
            {
                StdType::NotStd
            }
            _ => names.std.std_type(&segments),
        };
        let hint = match (std, segments.as_slice(), package) {
            (StdType::Found(ty, fix), ..) => {
                // Point a missing import's fix at the package's name, and any other fix at the
                // whole name.
                match fix {
                    Some(fix @ StdFix::Import { .. }) => {
                        self.std_fix(file, name.segments[0].span, fix);
                    }
                    Some(fix) => self.std_fix(file, name.span, fix),
                    None => {}
                }
                if used == TypeUse::Header {
                    return self.not_a_struct(file, name, None);
                }
                if ty != Type::Scope {
                    return;
                }
                let written = segments.join(".");
                let message = match used {
                    TypeUse::Signature => format!("{written} cannot be a parameter or return type"),
                    TypeUse::Field => format!("{written} cannot be a struct field's type"),
                    TypeUse::Alias => format!("{written} cannot be named by a type alias"),
                    // Building one, or decoding one, is the checker's to report; a proc's
                    // one return type may be one.
                    TypeUse::Literal
                    | TypeUse::Header
                    | TypeUse::Constant
                    | TypeUse::Argument
                    | TypeUse::ScopeReturn => return,
                };
                self.push(
                    file,
                    Diagnostic::error(name.span, message).hint(
                        "an afkd.Scope is valid only directly after with: call the withable \
                         there, as in with git.worktree(rev) { … }",
                    ),
                );
                return;
            }
            (StdType::Unknown(hint), ..) => hint,
            (StdType::NotStd, [_, ty], Some(pkg)) => match nearest(ty, &self.type_names(pkg)) {
                Some(near) => format!("did you mean \"{pkg}.{near}\"?"),
                None => format!("package {pkg} declares no enum, struct or type alias named {ty}"),
            },
            (_, [plugin, _], _) if self.names[&file].plugins.contains_key(plugin) => {
                if used == TypeUse::Header {
                    self.not_a_struct(file, name, None);
                }
                return;
            }
            // A primitive, `list` or `map`: a type that is not a struct.
            (_, [word], _)
                if used == TypeUse::Literal
                    && (is_primitive(word) || [LIST_TYPE, MAP_TYPE].contains(word)) =>
            {
                self.push(
                    file,
                    Diagnostic::error(name.span, format!("{word} is not a struct"))
                        .hint("a literal Name{ field: value } builds a struct, declared with Name :: struct { … }"),
                );
                return;
            }
            (_, [word], _) => {
                let pkg = self.file_pkg[&file];
                let mut candidates: Vec<&str> =
                    PRIMITIVE_TYPES.iter().map(|(word, _)| *word).collect();
                candidates.extend(self.type_names(pkg));
                match nearest(word, &candidates) {
                    Some(near) => format!("did you mean \"{near}\"?"),
                    None if used == TypeUse::Header => STRUCT_HINT.to_owned(),
                    None => {
                        let agent = self
                            .program
                            .agents
                            .first()
                            .map_or_else(String::new, |d| format!("{}.Agent and ", d.kind));
                        format!(
                            "the types are int, float, bool, str, duration, list[T], map[K, V], \
                             result[T, E], an enum, struct or type alias of this \
                             package or an imported one, and qualified types: a std \
                             package's types such as {agent}fs.Error, and a plugin's \
                             handle types such as kanban.Card"
                        )
                    }
                }
            }
            (_, [first, ..], _) => {
                let names = &self.names[&file];
                let imported: HashSet<&str> = names.plugins.values().map(|p| p.install).collect();
                let installs: Vec<&str> = self
                    .opts
                    .installed
                    .iter()
                    .filter(|p| p.leaf() == *first && !imported.contains(p.name.as_str()))
                    .map(|p| p.name.as_str())
                    .collect();
                if installs.is_empty() {
                    "a qualified type is a std package's type such as afkd.Run or fs.Error, a \
                     handle type of a plugin this file imports, such as kanban.Card, or an \
                     enum, struct or type alias of a package it imports, such as \
                     shared.Repo"
                        .to_owned()
                } else {
                    import_hint(first, &installs)
                }
            }
            (_, [], _) => return,
        };
        let written = segments.join(".");
        self.push(file, unknown_type(name.span, &written, hint));
    }

    /// What the header of a top-level `NAME :: Header { … }` in `file` names (§5.3): a
    /// struct without type parameters, itself or through an alias that has none and ends at
    /// a struct, which the body fills in as a constant; a struct or alias with type
    /// parameters, whose types a body cannot give; or anything else, which names no struct.
    pub(crate) fn struct_body(&self, file: FileId, body: &ast::StructBody) -> BodyHeader {
        self.header_of(file, &body.header)
    }

    /// [`BodyHeader`] of the declaration `name` names in `file`: [`BodyHeader::NotStruct`]
    /// when it names none.
    fn header_of(&self, file: FileId, name: &QName) -> BodyHeader {
        match self.decl_named(file, name) {
            Some((pkg, decl)) => {
                body_header(decl, self.literal_end(file, pkg, decl, &[]).is_some())
            }
            None => BodyHeader::NotStruct,
        }
    }

    /// Warns that top-level constant `decl`, whose whole `value` is a struct literal with no
    /// types in brackets of a struct a settings body may name, is not written as one. Only a
    /// constant `afk fmt` rewrites is reported (§16.4): never one of a test file, which may
    /// hold no settings body (§3.8), one with a code field value, one holding or inside a
    /// `// fmt: off`, or one whose struct a conf pack declares, which `afk fmt` cannot see.
    fn struct_constant_body(&mut self, file: FileId, decl: &ast::Decl, value: &Expr) {
        if self.test_files.contains(&file) {
            return;
        }
        let ExprKind::StructLit { name, types, .. } = &value.kind else {
            return;
        };
        if !types.is_empty() || self.header_of(file, name) != BodyHeader::Constant {
            return;
        }
        if self.of_a_conf_pack(file, name) || !self.fmt_rewrites(file, decl) {
            return;
        }
        self.push(
            file,
            Diagnostic::warning(
                Lint::StructConstantBody,
                decl.name.span,
                format!("write {} as a settings body", decl.name.name),
            )
            .hint("afk fmt writes it so"),
        );
    }

    /// Whether the declaration `name` names in `file`, or the struct a literal of it builds,
    /// is a conf pack's (§16.6), which `afk fmt` does not read.
    fn of_a_conf_pack(&self, file: FileId, name: &QName) -> bool {
        let conf_pack = |pkg: &str| {
            let package = self.program.packages.get(pkg);
            package.is_some_and(|p| matches!(p.origin, PackageOrigin::ConfPack { .. }))
        };
        let Some((pkg, decl)) = self.decl_written(file, name) else {
            return false;
        };
        let end = self.alias_end(file, pkg, decl);
        conf_pack(pkg)
            || conf_pack(end.0)
            || self
                .literal_end(file, end.0, end.1, &[])
                .is_some_and(|(pkg, _)| conf_pack(pkg))
    }

    /// Whether `afk fmt` rewrites top-level constant `decl` of `file` as a settings body, were
    /// the struct its literal names one a body may name: [`printer::BodyRewrites::rewrites`].
    fn fmt_rewrites(&mut self, file: FileId, decl: &ast::Decl) -> bool {
        let program = self.program;
        let Some(loaded) = self
            .file_pkg
            .get(&file)
            .and_then(|pkg| program.packages.get(*pkg))
            .and_then(|package| package.files.iter().find(|f| f.id == file))
        else {
            return false;
        };
        let reads = self.body_rewrites.entry(file).or_insert_with(|| {
            printer::BodyRewrites::new(&loaded.ast, program.source(file).text())
        });
        reads.rewrites(&loaded.ast, decl)
    }

    /// Reports `name`, the header of a settings body, as a struct or alias that takes type
    /// parameters (§5.3).
    fn generic_header(&mut self, file: FileId, name: &QName) {
        if let [ty, ..] = name.segments.as_slice() {
            self.record_use(file, &ty.name, ty.span);
        }
        self.name_written(file, name);
        let Some((_, decl)) = self.decl_named(file, name) else {
            return;
        };
        let noun = match &decl.value {
            DeclValue::Struct(_) => "struct",
            _ => "type alias",
        };
        let written = self.text(file, name.span);
        self.push(
            file,
            Diagnostic::error(
                name.span,
                format!(
                    "{noun} \"{}\" takes type parameters, which a settings body cannot give",
                    decl.name.name
                ),
            )
            .hint(format!(
                "write it as a literal with its types: NAME :: {written}[…]{{ … }}"
            )),
        );
    }

    /// Reports `name`, the header of a settings body (§5.3), as naming no struct: an enum
    /// declared as `decl`, an alias of no struct, or another type.
    fn not_a_struct(&mut self, file: FileId, name: &QName, decl: Option<&DeclValue>) {
        let written = self.text(file, name.span);
        let (message, hint) = match decl {
            Some(DeclValue::Enum(e)) => {
                let first = e
                    .members
                    .first()
                    .map_or_else(|| "member".to_owned(), ast::EnumMember::built);
                (
                    format!("\"{written}\" is an enum, not a struct"),
                    format!("an enum's value is a member: NAME :: {written}.{first}"),
                )
            }
            Some(DeclValue::Alias(_)) => (
                format!("\"{written}\" is a type alias, not a struct"),
                STRUCT_HINT.to_owned(),
            ),
            _ => (
                format!("\"{written}\" is not a struct"),
                STRUCT_HINT.to_owned(),
            ),
        };
        self.push(file, Diagnostic::error(name.span, message).hint(hint));
    }

    /// Warns that sandbox path `item`, the run's scratch dir, is bound already.
    fn scratch_bound(&mut self, w: &Walk<'p>, item: &Expr) {
        self.push(
            w.file,
            Diagnostic::warning(
                Lint::ScratchDirBound,
                item.span,
                "the run's scratch dir is bound automatically",
            )
            .hint("remove it: every jail binds the run's scratch dir read-write"),
        );
    }

    /// A definition's, a struct constant's or the `daemon` block's settings, `def` being
    /// the definition's kind, its code slots walked in `slot_at`. The calls a definition's
    /// or the `daemon` block's values make run at load (§5.3).
    fn walk_body(
        &mut self,
        w: &mut Walk<'p>,
        body: &'p Body,
        def: Option<DefKind>,
        slot_at: In,
        of: BodyOf<'p>,
    ) {
        let site = LoadSite::Setting(match of {
            BodyOf::Def(decl) => Some(decl),
            BodyOf::Agent { .. } | BodyOf::LocalAgent | BodyOf::Daemon | BodyOf::StructBody => None,
        });
        let at_load = matches!(of, BodyOf::Def(_) | BodyOf::Daemon);
        for setting in &body.settings {
            // A sandbox path list, whose items, a lone one included, may name the run's
            // scratch dir.
            let paths = def == Some(DefKind::Sandbox)
                && matches!(setting.key.name.as_str(), "read_write" | "read_only");
            // A service's `instances` form, `n(3)` or `on({"delta-*": n(1)})`, whose words
            // are the schema's as a bare word is (§12.5): only its counts are values.
            let form = def == Some(DefKind::Service)
                && setting.key.name == "instances"
                && matches!(
                    &setting.value,
                    SettingValue::Expr(Expr {
                        kind: ExprKind::Call { callee, .. },
                        ..
                    }) if matches!(callee.kind, ExprKind::Name(_))
                );
            match &setting.value {
                SettingValue::Expr(value) => match &value.kind {
                    ExprKind::Name(_) => self.walk_expr(w, value, SETTING),
                    ExprKind::Call { callee, args } if form => {
                        self.walk_expr(w, callee, SETTING);
                        for arg in args {
                            // `on`'s map: each entry is a form of its own, `n(count)`.
                            let ExprKind::Map(entries) = &arg.value.kind else {
                                self.walk_expr(w, &arg.value, VALUE);
                                continue;
                            };
                            for entry in entries {
                                match &entry.value.kind {
                                    ExprKind::Call { callee, args }
                                        if matches!(callee.kind, ExprKind::Name(_)) =>
                                    {
                                        self.walk_expr(w, callee, SETTING);
                                        for arg in args {
                                            self.walk_expr(w, &arg.value, VALUE);
                                        }
                                    }
                                    _ => self.walk_expr(w, &entry.value, VALUE),
                                }
                            }
                        }
                    }
                    // A service's queue place, `heavy(priority=High)`: its level is the
                    // schema's word as a setting's is, `afkd.Priority`'s member whether or
                    // not the file imports `afkd`, and the checker types it (§9.2).
                    ExprKind::Call { callee, args }
                        if def == Some(DefKind::Service) && setting.key.name == "queue" =>
                    {
                        self.walk_expr(w, callee, VALUE);
                        for arg in args {
                            let level = arg.name.as_ref().is_some_and(|n| n.name == "priority")
                                && matches!(&arg.value.kind, ExprKind::Name(word)
                                    if crate::model::QueuePriority::from_word(word).is_some());
                            let pos = if level { ENUM } else { VALUE };
                            self.walk_expr(w, &arg.value, pos);
                        }
                    }
                    ExprKind::List(items) => {
                        for item in items {
                            if paths && listed_scratch(item) && w.local("run").is_none() {
                                self.scratch_bound(w, item);
                                continue;
                            }
                            let pos = match item.kind {
                                ExprKind::Name(_) => SETTING,
                                _ => VALUE,
                            };
                            self.walk_expr(w, item, pos);
                        }
                    }
                    ExprKind::Map(entries) => {
                        for entry in entries {
                            let pos = match entry.value.kind {
                                ExprKind::Name(_) => SETTING,
                                _ => VALUE,
                            };
                            self.walk_expr(w, &entry.value, pos);
                        }
                    }
                    _ if paths && listed_scratch(value) && w.local("run").is_none() => {
                        self.scratch_bound(w, value);
                    }
                    _ => self.walk_expr(w, value, VALUE),
                },
                SettingValue::Jitter { lo, hi, .. } => {
                    self.walk_expr(w, lo, VALUE);
                    self.walk_expr(w, hi, VALUE);
                }
                SettingValue::Block(block) => {
                    let at = std::mem::replace(&mut w.at, In::Bare);
                    self.walk_block(w, block);
                    w.at = at;
                }
                SettingValue::Slot(slot) => {
                    for ty in slot.params.iter().filter_map(|p| p.ty.as_ref()) {
                        self.walk_type(w.file, ty, TypeUse::Signature);
                    }
                    let at = std::mem::replace(&mut w.at, slot_at);
                    w.frames.push(Vec::new());
                    for param in slot.params.iter().filter(|p| p.name.name != "_") {
                        let unread = Some(Unread::Rename);
                        self.declare_at(w, &param.name, Role::SlotParam, None, param.span, unread);
                    }
                    self.walk_block(w, &slot.body);
                    w.frames.pop();
                    w.at = at;
                }
                SettingValue::Body(body) => self.walk_body(w, body, None, slot_at, of),
            }
            // An agent's value is a constant's, which makes no call (§4.1).
            if let BodyOf::Agent { local } = of {
                match &setting.value {
                    SettingValue::Expr(value) => self.agent_arg(w.file, local, value),
                    SettingValue::Jitter { lo, hi, .. } => {
                        self.agent_arg(w.file, local, lo);
                        self.agent_arg(w.file, local, hi);
                    }
                    SettingValue::Block(_) | SettingValue::Slot(_) | SettingValue::Body(_) => {}
                }
            }
            // Every name in the value is resolved, so its calls run now.
            if at_load {
                match &setting.value {
                    // A form's word names no proc, so a proc of its name never runs here.
                    SettingValue::Expr(Expr {
                        kind: ExprKind::Call { args, .. },
                        ..
                    }) if form => {
                        for arg in args {
                            self.load_calls_in(w.file, site, &arg.value);
                        }
                    }
                    SettingValue::Expr(value) => self.load_calls_in(w.file, site, value),
                    SettingValue::Jitter { lo, hi, .. } => {
                        self.load_calls_in(w.file, site, lo);
                        self.load_calls_in(w.file, site, hi);
                    }
                    SettingValue::Block(_) | SettingValue::Slot(_) | SettingValue::Body(_) => {}
                }
            }
        }
    }

    /// A block's statements, in a scope of its own. Its local definitions (§4.4) are
    /// registered first, so every statement of the block sees them.
    fn walk_block(&mut self, w: &mut Walk<'p>, block: &'p Block) {
        let outer = self.scope;
        let decls: Vec<(&'p ast::Decl, &'p ast::Trivia)> = block
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Decl(decl) => Some((&**decl, &stmt.trivia)),
                _ => None,
            })
            .collect();
        if !decls.is_empty() {
            self.scopes.push(LocalScope {
                parent: outer,
                names: HashMap::new(),
                folded: HashMap::new(),
            });
            let scope = self.scopes.len() - 1;
            self.scope = Some(scope);
            for (decl, trivia) in decls {
                self.register_local(w, scope, decl, trivia);
            }
        }
        w.frames.push(Vec::new());
        for stmt in &block.stmts {
            self.walk_stmt(w, stmt);
        }
        w.frames.pop();
        self.scope = outer;
    }

    /// Registers local definition `decl`, whose statement's comments are `trivia`, in
    /// `scope`, after the §2.4, §2.5, §4.4 and §7.2 checks. What stays top level, a `_` or
    /// a reserved word, and a second one of a name in the block are reported and not
    /// registered.
    fn register_local(
        &mut self,
        w: &Walk<'p>,
        scope: usize,
        decl: &'p ast::Decl,
        trivia: &'p ast::Trivia,
    ) {
        let (file, ident) = (w.file, &decl.name);
        let name = ident.name.as_str();
        if let DeclValue::Def(Definition {
            kind: kind @ (DefKind::Service | DefKind::Queue),
            ..
        }) = &decl.value
        {
            self.push(
                file,
                Diagnostic::error(
                    ident.span,
                    format!(
                        "a {} is declared at the top level, not inside a proc or slot",
                        kind.as_str()
                    ),
                )
                .hint(format!(
                    "move \"{name}\" to the top level of the file: the daemon finds services, queues and the daemon block only there"
                )),
            );
            return;
        }
        if let DeclValue::StructBody(body) = &decl.value {
            // A header that names no struct has its one error, the header's.
            if self.struct_body(file, body) == BodyHeader::NotStruct {
                self.check_type_name(file, &body.header, TypeUse::Header);
                return;
            }
            if let [ty, ..] = body.header.segments.as_slice() {
                self.record_use(file, &ty.name, ty.span);
            }
            let hint = struct_literal_hint(
                self.text(file, body.header.span),
                &body.body,
                self.program.source(file).text(),
            );
            self.push(
                file,
                Diagnostic::error(body.header.span, BODY_AT_TOP_LEVEL).hint(hint),
            );
            return;
        }
        if name == "_" {
            self.discard_declared(file, ident.span, "give it a name");
            return;
        }
        if is_prelude_function(name) || name == UNCONFINED {
            let taken = self.taken_outside(file, name);
            if let Some(taken) = taken {
                self.already(file, ident.span, name, taken);
            }
            return;
        }
        if is_reserved_word(name) {
            self.reserved(file, ident.span, name);
            return;
        }
        if self.global_type_declared(file, decl) {
            return;
        }
        let LocalScope { names, folded, .. } = &self.scopes[scope];
        if let Some(&first) = names.get(name) {
            let first = &self.locals[first].decl.name;
            let note = format!("the first is here {}", self.at(file, first.span));
            self.push(
                file,
                Diagnostic::error(
                    ident.span,
                    format!("\"{name}\" is declared twice in this block"),
                )
                .note(note)
                .hint("rename one of them, or delete one"),
            );
            return;
        }
        let other = folded
            .get(&Folded(name))
            .map(|&id| &self.locals[id].decl.name);
        let taken = self
            .taken_in_proc(w, name)
            .or_else(|| self.taken_type_param(name))
            .or_else(|| self.taken_outside(file, name));
        if let Some(taken) = taken {
            self.already(file, ident.span, name, taken);
        } else if let Some(other) = other {
            let note = format!(
                "\"{}\" is declared here {}",
                other.name,
                self.at(file, other.span)
            );
            self.push(file, case_only(ident.span, name, &other.name, note));
        }
        self.locals.push(LocalSite {
            decl,
            trivia,
            file,
            pkg: w.pkg,
            scope,
            owner: self.owner,
        });
        let id = self.locals.len() - 1;
        let scope = &mut self.scopes[scope];
        scope.names.insert(name, id);
        scope.folded.entry(Folded(name)).or_insert(id);
        self.local_ids.insert((file, ident.span.start), id);
    }

    /// Local definition `decl` (§4.4), walked as a top-level one is: the code's locals,
    /// parameters and loop variables set aside, the definitions in scope still visible.
    /// A constant is evaluated here.
    fn walk_local(&mut self, w: &mut Walk<'p>, decl: &'p ast::Decl) {
        let Some(&id) = self.local_ids.get(&(w.file, decl.name.span.start)) else {
            // Not registered, which is reported.
            return;
        };
        // An agent's block written as a local's value is refused for its form alone, so it
        // reads the code's locals as the call to write in its place would.
        if matches!(&decl.value, DeclValue::Def(def) if def.colon_eq) {
            return self.walk_decl(w, decl);
        }
        let frames = std::mem::take(&mut w.frames);
        // A local definition captures nothing (§4.4), so no type parameter of the proc it is
        // in either.
        let type_params = std::mem::take(&mut self.type_params);
        // No proc written inline around it is open to it either: it reads nothing of them.
        let inline = std::mem::take(&mut self.inline);
        let jailed = std::mem::take(&mut self.jailed);
        let hidden_type_params = self.hidden_type_params.len();
        self.hidden_type_params.extend(type_params.iter().cloned());
        self.hidden.push(Hidden {
            def: &decl.name.name,
            proc: matches!(decl.value, DeclValue::Proc(_)),
            frames,
        });
        let at = std::mem::replace(&mut w.at, In::Load);
        match &decl.value {
            DeclValue::Const(value) => {
                self.walk_expr(w, value, VALUE);
                self.force_local(id);
            }
            // A field's default is read as a constant's is: walked, then evaluated.
            DeclValue::Struct(of) => {
                self.walk_decl(w, decl);
                for default in of.fields.iter().filter_map(|f| f.default.as_ref()) {
                    self.walk_expr(w, default, VALUE);
                }
                self.force_local_defaults(id);
            }
            _ => self.walk_decl(w, decl),
        }
        w.at = at;
        self.hidden_type_params.truncate(hidden_type_params);
        self.type_params = type_params;
        self.inline = inline;
        self.jailed = jailed;
        let hidden = self.hidden.pop().expect("pushed above");
        debug_assert!(
            w.frames.is_empty(),
            "a local definition's walk closes its frames"
        );
        w.frames = hidden.frames;
    }

    fn walk_stmt(&mut self, w: &mut Walk<'p>, stmt: &'p Stmt) {
        match &stmt.kind {
            StmtKind::Let {
                mutable,
                name,
                ty,
                value,
            } => {
                if let Some(ty) = ty {
                    self.walk_type(w.file, ty, TypeUse::Signature);
                }
                self.walk_expr(w, value, VALUE);
                if let (ExprKind::Proc(proc), None, None) = (&value.kind, mutable, ty) {
                    self.proc_reads_no_locals(w, name, proc);
                }
                self.declare(w, name, Role::Local, *mutable);
            }
            StmtKind::LetMany { names, value } => {
                self.walk_expr(w, value, VALUE);
                for bound in names.iter().filter(|bound| bound.name.name != "_") {
                    self.declare(w, &bound.name, Role::Local, bound.mutable);
                }
            }
            StmtKind::Assign { target, op, value } => {
                // The value first: an undeclared target is bound once reported.
                self.walk_expr(w, value, VALUE);
                self.walk_assign(w, target, *op, value, None);
            }
            StmtKind::AssignMany { targets, value } => {
                self.walk_expr(w, value, VALUE);
                let span = Span::new(targets[0].span.start, targets[targets.len() - 1].span.end);
                let lhs = self.text(w.file, span);
                for target in targets {
                    self.walk_assign(w, target, AssignOp::Set, value, Some(lhs));
                }
            }
            StmtKind::If(stmt) => self.walk_if(w, stmt),
            StmtKind::Match(stmt) => self.walk_match(w, stmt),
            StmtKind::For(stmt) => self.walk_for(w, stmt),
            StmtKind::Parallel { max, body } => self.walk_parallel(w, max.as_ref(), body),
            StmtKind::With { scope, body } => {
                self.walk_expr(w, scope, VALUE);
                self.walk_block(w, body);
            }
            StmtKind::Jailed { jail, body } => self.walk_jailed(w, jail, body),
            StmtKind::Return(values) => {
                for value in values {
                    self.walk_expr(w, value, VALUE);
                }
            }
            StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Shell(line) => self.walk_shell(w, line),
            StmtKind::Block(block) => self.walk_block(w, block),
            StmtKind::Expr(value) => self.walk_expr(w, value, VALUE),
            StmtKind::Decl(decl) => self.walk_local(w, decl),
        }
    }

    /// An `if`, a statement or a value: each condition, then its block. A pattern head's
    /// value is walked in the enclosing scope and its names are the block's alone.
    fn walk_if(&mut self, w: &mut Walk<'p>, stmt: &'p IfStmt) {
        let mut next = Some(stmt);
        while let Some(stmt) = next {
            self.walk_expr(w, &stmt.cond, VALUE);
            if let Some(pattern) = &stmt.pattern {
                w.frames.push(Vec::new());
                self.declare_pattern(w, pattern, None);
                self.walk_block(w, &stmt.then);
                w.frames.pop();
            } else {
                self.walk_block(w, &stmt.then);
            }
            next = match &stmt.else_ {
                Some(Else::If(stmt)) => Some(stmt),
                Some(Else::Block(block)) => {
                    self.walk_block(w, block);
                    None
                }
                None => None,
            };
        }
    }

    /// A `match`, a statement or a value: its value, then each arm with the names its
    /// pattern binds. Two places of one pattern binding one name are reported.
    fn walk_match(&mut self, w: &mut Walk<'p>, stmt: &'p MatchStmt) {
        self.walk_expr(w, &stmt.value, VALUE);
        for (index, arm) in stmt.arms.iter().enumerate() {
            w.frames.push(Vec::new());
            let whole = self.whole_word(w.file, stmt, index);
            if whole.is_some() {
                self.bound_words.insert((w.file, arm.pattern.span));
            }
            self.declare_pattern(w, &arm.pattern, whole);
            if let Some(guard) = &arm.guard {
                self.walk_expr(w, guard, VALUE);
            }
            self.walk_stmt(w, &arm.body);
            w.frames.pop();
        }
    }

    /// Declares the names `pattern` binds, as arm names in the frame on top: its own, and
    /// `whole`, the bare word of a last match arm that binds the whole value. Two places
    /// of one pattern binding one name, and a `mut` on a member's word, are reported.
    fn declare_pattern(
        &mut self,
        w: &mut Walk<'p>,
        pattern: &'p ast::Pattern,
        whole: Option<&'p Ident>,
    ) {
        let mut names = pattern.bindings();
        let mut mutables: Vec<Option<Span>> = pattern
            .bound_places()
            .iter()
            .map(|place| place.mutable)
            .collect();
        if let Some(word) = whole {
            // naming.rs sees only what the parser bound, so the word's case is
            // judged here: a misspelled member is no local's name.
            if let Some(diag) = naming::binding_misnaming(word, "local") {
                self.push(w.file, diag);
            }
            names.push(word);
            mutables.push(None);
        }
        if let ast::PatternKind::Bind(place) = &pattern.kind {
            let word = place
                .name()
                .filter(|name| self.member_word(w.file, &name.name));
            if let (Some(word), Some(mutable)) = (word, place.mutable) {
                self.push(
                    w.file,
                    Diagnostic::error(
                        Span::new(mutable.start, word.span.end),
                        format!("\"{}\" is a member, so it cannot be bound", word.name),
                    )
                    .hint(format!(
                        "write {} alone to match the member, or bind another name",
                        word.name
                    )),
                );
                // Left undeclared, so its `mut` is not also warned of.
                names.clear();
                mutables.clear();
            }
        }
        for (i, name) in names.iter().enumerate() {
            if let Some(first) = names[..i].iter().find(|n| n.name == name.name) {
                let at = self.at(w.file, first.span);
                self.push(
                    w.file,
                    Diagnostic::error(name.span, format!("\"{}\" is already declared", name.name))
                        .note(format!("the first is here {at}"))
                        .hint("rename one"),
                );
                continue;
            }
            self.declare(w, name, Role::Arm, mutables[i]);
        }
    }

    /// The word of arm `index` of `stmt`, a match in `file`, when it binds the whole value
    /// (§4.14): the last arm's bare word that is not `_` and names no member of any enum
    /// `file` sees nor a result's `Ok` or `Err`. A word that does is the member's, which
    /// the checker judges against the matched type; one in an arm above the last is judged
    /// the same way, and is no binding.
    pub(crate) fn whole_word<'a>(
        &self,
        file: FileId,
        stmt: &'a MatchStmt,
        index: usize,
    ) -> Option<&'a Ident> {
        if index + 1 != stmt.arms.len() {
            return None;
        }
        let word = stmt.arms[index].pattern.bare_word()?;
        (word.name != "_" && !self.member_word(file, &word.name)).then_some(word)
    }

    /// A `for`: its iterated value in the scope around it, then its body with the loop
    /// variables bound.
    fn walk_for(&mut self, w: &mut Walk<'p>, stmt: &'p ForStmt) {
        match &stmt.head.iter {
            ForIter::Expr(iter) => self.walk_expr(w, iter, VALUE),
            ForIter::Range { lo, hi } => {
                self.walk_expr(w, lo, VALUE);
                self.walk_expr(w, hi, VALUE);
            }
        }
        w.frames.push(Vec::new());
        for bind in &stmt.head.binds {
            self.declare(w, bind, Role::Loop, None);
        }
        self.walk_block(w, &stmt.body);
        w.frames.pop();
    }

    /// A `$` line's command's interpolations.
    fn walk_shell(&mut self, w: &mut Walk<'p>, line: &'p ShellLine) {
        self.walk_str(w, &line.command);
    }

    fn walk_str(&mut self, w: &mut Walk<'p>, lit: &'p StrLit) {
        for part in &lit.parts {
            if let StrPart::Interp(value) = part {
                self.walk_expr(w, value, VALUE);
            }
        }
    }

    fn walk_expr(&mut self, w: &mut Walk<'p>, expr: &'p Expr, pos: Pos) {
        match &expr.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Bool(_)
            | ExprKind::Nil
            // A type where a value goes is the checker's to report.
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => {}
            ExprKind::SelfRef => match w.at {
                In::Slot | In::Bare => self.read_around(),
                In::Proc => self.push(w.file, self_outside(expr.span, true)),
                In::Load => self.push(w.file, self_outside(expr.span, false)),
            },
            ExprKind::Str(lit) => self.walk_str(w, lit),
            ExprKind::Shell(line) => self.walk_shell(w, line),
            ExprKind::Name(name) => {
                if !pos.setting && !pos.enum_word && self.bare_namespace(w, name, expr.span) {
                    return;
                }
                match self.walk_root(w, name, expr.span, pos.enum_word) {
                    // The schema's: one of the setting's words, else not a value (§4.3).
                    Some(Target::Std(_)) if pos.setting => {}
                    Some(target) => self.not_a_value(w.file, expr.span, target, name),
                    None => {}
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    self.walk_expr(w, item, VALUE);
                }
            }
            ExprKind::Map(entries) => {
                for entry in entries {
                    self.walk_expr(w, &entry.value, VALUE);
                }
            }
            ExprKind::StructLit {
                name,
                types,
                fields,
            } => {
                self.type_read(w.file, name);
                self.check_type_name(w.file, name, TypeUse::Literal);
                for ty in types {
                    self.walk_type(w.file, ty, TypeUse::Signature);
                }
                for field in fields {
                    if field.short {
                        self.short_name(w, &field.value);
                    } else {
                        self.walk_expr(w, &field.value, VALUE);
                    }
                }
            }
            ExprKind::Paren(inner) => self.walk_expr(w, inner, VALUE),
            // The asked call is walked as a call is, so its agent's use counts.
            ExprKind::Ask(call) => match &call.unparen().kind {
                ExprKind::Call { callee, args } => {
                    self.walk_call(w, call.unparen(), callee, args, true);
                }
                _ => self.walk_expr(w, call, VALUE),
            },
            ExprKind::Unary { operand, .. } => self.walk_expr(w, operand, VALUE),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.walk_expr(w, lhs, VALUE);
                self.walk_expr(w, rhs, VALUE);
            }
            ExprKind::If(stmt) => self.walk_if(w, stmt),
            ExprKind::Match(stmt) => self.walk_match(w, stmt),
            ExprKind::With(with) => {
                self.walk_expr(w, &with.scope, VALUE);
                self.walk_block(w, &with.body);
            }
            ExprKind::Jailed(jailed) => self.walk_jailed(w, &jailed.jail, &jailed.body),
            ExprKind::Parallel(parallel) => {
                self.walk_parallel(w, parallel.max.as_ref(), &parallel.body);
            }
            ExprKind::Proc(proc) => self.walk_inline(w, proc),
            ExprKind::Field { .. } => self.walk_chain(w, expr),
            ExprKind::Index { base, index } => {
                if let ExprKind::Name(name) = &base.kind {
                    if let Some(target @ (Target::Package(_) | Target::Plugin)) =
                        self.walk_root(w, name, base.span, false)
                    {
                        self.not_a_value(w.file, base.span, target, name);
                    }
                } else {
                    self.walk_expr(w, base, VALUE);
                }
                self.walk_expr(w, index, VALUE);
            }
            ExprKind::Call { callee, args } => self.walk_call(w, expr, callee, args, false),
        }
    }

    /// A call, `callee(args)`: its callee, then each argument. `asked` when it is the operand of
    /// an `ask`, whose callee may then carry the call's reply type in brackets,
    /// `ask critic[T](prompt)` (§9.3).
    fn walk_call(
        &mut self,
        w: &mut Walk<'p>,
        expr: &'p Expr,
        callee: &'p Expr,
        args: &'p [ast::Arg],
        asked: bool,
    ) {
        let mut enums = self.takes_enums(w, expr);
        if let Some((base, index)) = self.type_bracket(w, callee) {
            self.walk_expr(w, base, VALUE);
            self.type_argument(w, base, index);
        } else if let Some(made) = self.makes_agent(w, expr) {
            self.walk_made_agent(w, callee, made);
        } else if let Some((made, fix)) = self.unimported_agent(w, expr) {
            // The arguments go to the agent's settings, as with its import, so a
            // bare word among them is the checker's to report.
            enums = true;
            self.std_fix(w.file, made.callee, fix);
            self.walk_made_reply(w, made);
        } else if let Some((base, index)) = self.reply_bracket(w, callee).filter(|_| asked) {
            // The brackets hold the call's reply type, read as a type.
            self.walk_expr(w, base, VALUE);
            self.record_type_argument(w.file, base, index, false);
        } else if self.calls_retired_sleep(w, callee) {
            let args = Span {
                start: callee.span.end,
                end: expr.span.end,
            };
            let args = self.text(w.file, args);
            let diag = sleep_moved(callee.span, args, &self.names[&w.file].std);
            self.push(w.file, diag);
        } else {
            self.walk_expr(w, callee, VALUE);
        }
        let pos = if enums { ENUM } else { VALUE };
        for arg in args {
            if arg.mutable.is_some() {
                self.walk_mut_arg(w, &arg.value);
            } else {
                self.walk_expr(w, &arg.value, pos);
            }
        }
    }

    /// The base and the brackets of `callee` when it carries an asked call's reply type,
    /// `critic[T]` of `ask critic[T](prompt)` (§9.3): an index whose brackets read as a type,
    /// unless the type's head names a value, which keeps `ask crew[i](prompt)` an index read.
    fn reply_bracket<'e>(&self, w: &Walk<'p>, callee: &'e Expr) -> Option<(&'e Expr, &'e Expr)> {
        let ExprKind::Index { base, index } = &callee.kind else {
            return None;
        };
        parser::expr_type(index)?;
        (!self.names_a_value(w, index)).then_some((&**base, &**index))
    }

    /// Whether the head of `expr`, read as a type, names a value: a local, a prelude function,
    /// or a declaration, or a package's member, that is no struct, enum or alias. The head is
    /// a bare name or a `pkg.member`, seen through parentheses and down an index's base.
    fn names_a_value(&self, w: &Walk<'p>, expr: &Expr) -> bool {
        match &expr.unparen().kind {
            ExprKind::Index { base, .. } => self.names_a_value(w, base),
            ExprKind::Name(name) => {
                if w.local(name).is_some() {
                    return true;
                }
                // The primitive types, `int` and `float` among them, are type words first.
                if PRIMITIVE_TYPES.iter().any(|(word, _)| word == name) {
                    return false;
                }
                match self.lookup(w.file, name) {
                    Some(Target::Prelude(_)) => true,
                    Some(Target::Decl { decl, .. }) => is_value_decl(decl),
                    _ => false,
                }
            }
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => {
                let ExprKind::Name(name) = &base.kind else {
                    return false;
                };
                // A field of a local is a value read.
                if w.local(name).is_some() {
                    return true;
                }
                let Some(Target::Package(pkg)) = self.lookup_root(w.file, name) else {
                    return false;
                };
                self.tables[pkg]
                    .get(member.name.as_str())
                    .is_some_and(|top| is_value_decl(top.decl))
            }
            _ => false,
        }
    }

    /// A `parallel` (§7.7), a statement or a value: `max`, then the branches or the loop.
    fn walk_parallel(&mut self, w: &mut Walk<'p>, max: Option<&'p Expr>, body: &'p ParallelBody) {
        if let Some(max) = max {
            self.walk_expr(w, max, VALUE);
        }
        match body {
            ParallelBody::Block(block) => self.walk_block(w, block),
            ParallelBody::For(stmt) => self.walk_for(w, stmt),
        }
    }

    /// A `jailed` block (§8.2), a statement or a value: the jail's name, then the block, which
    /// reads each local and parameter of the code around it as a copy taken when it starts,
    /// so none of them may be changed there ([`Self::change`]).
    fn walk_jailed(&mut self, w: &mut Walk<'p>, jail: &'p Expr, body: &'p Block) {
        self.walk_jail_name(w, jail);
        self.jailed.push(OpenJailed {
            boundary: w.frames.bound(),
            jail: self.text(w.file, jail.span).to_owned(),
        });
        self.walk_block(w, body);
        self.jailed.pop();
    }

    /// The name after `jailed`, read as a value. A bare name that names nothing is reported as
    /// a service's `jail` setting reports one: the nearest declared jail, or how to declare it.
    fn walk_jail_name(&mut self, w: &mut Walk<'p>, jail: &'p Expr) {
        let ExprKind::Name(name) = &jail.kind else {
            return self.walk_expr(w, jail, VALUE);
        };
        let unknown = name != "_"
            && w.local(name).is_none()
            && self.hidden_local(name).is_none()
            && self.lookup(w.file, name).is_none()
            && !self.files[&w.file].std.is_gone(name);
        if !unknown {
            return self.walk_expr(w, jail, VALUE);
        }
        if w.at == In::Bare {
            return;
        }
        let jails: Vec<(&str, &Top<'p>)> = self.tables[self.file_pkg[&w.file]]
            .iter()
            .filter(|(_, top)| {
                self.visible(w.file, top)
                    && matches!(&top.decl.value, DeclValue::Def(def) if def.kind == DefKind::Sandbox)
            })
            .map(|(name, top)| (*name, top))
            .collect();
        let spellings: Vec<&str> = jails.iter().map(|(name, _)| *name).collect();
        let hint = match nearest(name, &spellings) {
            Some(near) => {
                let (_, top) = jails
                    .iter()
                    .find(|(name, _)| *name == near)
                    .expect("the nearest is a candidate");
                format!("did you mean \"{near}\" {}?", self.at(top.file, top.span))
            }
            None => format!("declare it: {name} :: jail {{ … }}"),
        };
        self.push(
            w.file,
            Diagnostic::error(jail.span, format!("unknown name \"{name}\"")).hint(hint),
        );
    }

    /// A proc written inline (§6.4): its parameters' and return types, then its body, with
    /// the parameters in a frame of their own so none repeats a name of the code around it
    /// (§7.2), which keeps what it copies unambiguous. Each local or parameter of the code
    /// around it that the body reads is recorded as a copy ([`Self::read_local`]). Nothing is
    /// walked where the value is read at load, a constant or a setting, which the evaluator
    /// and the checker report.
    fn walk_inline(&mut self, w: &mut Walk<'p>, proc: &'p ast::Proc) {
        self.last_inline = None;
        if w.at == In::Load {
            // Not walked, but its names are names all the same.
            self.name_proc(w.file, proc);
            return;
        }
        for param in &proc.params {
            if let Some(default) = &param.default {
                self.push(
                    w.file,
                    Diagnostic::error(default.span, "a proc written inline takes no default")
                        .hint("pass the value in, or declare the proc with ::"),
                );
            }
        }
        // A `jailed` block around it is not the nearer boundary of what the body changes.
        let jailed = std::mem::take(&mut self.jailed);
        self.inline.push(OpenInline {
            boundary: w.frames.bound(),
            span: proc.span,
            copies: Vec::new(),
            reads_around: false,
        });
        for param in &proc.params {
            if let Some(ty) = &param.ty {
                self.walk_type(w.file, ty, TypeUse::Signature);
            }
        }
        for ty in &proc.rets {
            self.walk_type(w.file, ty, TypeUse::Signature);
        }
        w.frames.push(Vec::new());
        for param in &proc.params {
            // A `~` parameter's name is part of the proc's type (§2.7): it is not warned of.
            let unread = param.named_only.is_none().then_some(Unread::Rename);
            let (mutable, site) = (param.mutable, param.span);
            self.declare_at(w, &param.name, Role::Param, mutable, site, unread);
        }
        self.walk_block(w, &proc.body);
        w.frames.pop();
        let open = self.inline.pop().expect("pushed above");
        self.jailed = jailed;
        let copies = open.copies.iter().map(|name| (*name).to_owned()).collect();
        self.copies.insert((w.file, proc.span), copies);
        self.last_inline = Some(open);
    }

    /// Records that `name`, a local, parameter or loop variable the walk reads, is read:
    /// each proc written inline whose body the walk is in and which it is of the code around
    /// copies it, and so reads something of the code around it.
    fn read_local(&mut self, w: &Walk<'p>, name: &str) {
        let (Some(at), Some(&Local { name, span, .. })) = (w.frames.position(name), w.local(name))
        else {
            return;
        };
        if let Some(bound) = self.bound.get_mut(&(w.file, span.start)) {
            bound.read = true;
        }
        for open in self.inline.iter_mut().filter(|open| at < open.boundary) {
            open.reads_around = true;
            if !open.copies.contains(&name) {
                open.copies.push(name);
            }
        }
    }

    /// Records a read of what no proc declared with `::` could read of the code around it:
    /// `self`, or a type parameter of the proc around it.
    fn read_around(&mut self) {
        for open in &mut self.inline {
            open.reads_around = true;
        }
    }

    /// The `proc-reads-no-locals` warning for `name := proc(…) { … }`, a local whose value
    /// `proc` was walked just now, when it reads nothing of the code around it, so `::` would
    /// declare it the same. A proc with a type left out or a default is an error's.
    fn proc_reads_no_locals(&mut self, w: &Walk<'p>, name: &Ident, proc: &ast::Proc) {
        let reads = self
            .last_inline
            .take()
            .is_none_or(|open| open.span != proc.span || open.reads_around);
        if reads
            || proc
                .params
                .iter()
                .any(|param| param.ty.is_none() || param.default.is_some())
        {
            return;
        }
        let header = Span::new(proc.span.start, proc.body.span.start);
        let header = self.text(w.file, header).trim_end();
        let written = self.text(w.file, proc.span);
        let declared = if written.contains('\n') && !header.contains('\n') {
            format!("{} :: {header} {{ … }}", name.name)
        } else if written.contains('\n') {
            format!("{} :: proc(…) {{ … }}", name.name)
        } else {
            format!("{} :: {written}", name.name)
        };
        self.push(
            w.file,
            Diagnostic::warning(
                Lint::ProcReadsNoLocals,
                name.span,
                format!(
                    "{} reads nothing of the code around it, so name it with ::",
                    name.name
                ),
            )
            .hint(declared),
        );
    }

    /// Resolves `value`, the name of a struct field alone (§5.8), which fills the field from
    /// that name in scope: reported as not declared when it names nothing, else walked as any
    /// value is. Not in code the checker reports as a slot missing its parentheses, as
    /// [`unbound`](Self::unbound) is not.
    fn short_name(&mut self, w: &mut Walk<'p>, value: &'p Expr) {
        let ExprKind::Name(name) = &value.kind else {
            return self.walk_expr(w, value, VALUE);
        };
        let declared = w.local(name).is_some()
            || self.declared(w.file, name)
            || self.hidden_local(name).is_some();
        if declared {
            return self.walk_expr(w, value, VALUE);
        }
        if w.at != In::Bare {
            self.push(w.file, not_declared(value.span, name, short_field_hint));
        }
    }

    /// Whether `name`, outside any local, names something in `file`: `_`, which reports
    /// itself, a top-level or imported name, or a name a gone import binds, whose import
    /// reports it.
    pub(crate) fn declared(&self, file: FileId, name: &str) -> bool {
        name == "_" || self.lookup(file, name).is_some() || self.files[&file].std.is_gone(name)
    }

    /// Each enum with a member `name` that `file` sees, written in full as the file writes
    /// it: its package's, bare, those of the packages it imports, qualified, an imported std
    /// package's, under the name the file binds it (an agent package's `Effort`, `time.Weekday`),
    /// and an imported provider plugin's. It reads what the checker's `enums_with` reads.
    pub(crate) fn enums_with_member(&self, file: FileId, name: &str) -> Vec<String> {
        let mut found = Vec::new();
        self.visit_enums(file, &mut |full, members| {
            if members.contains(&name) {
                found.push(full);
            }
        });
        found
    }

    /// The member `file` sees, written in full, `Target.Staging`, whose spelling is nearest
    /// `name`'s, for a hint on a word that names nothing.
    pub(crate) fn member_near(&self, file: FileId, name: &str) -> Option<String> {
        let mut seen: Vec<(String, String)> = Vec::new();
        self.visit_enums(file, &mut |full, members| {
            seen.extend(members.iter().map(|m| (full.clone(), (*m).to_owned())));
        });
        let spellings: Vec<&str> = seen.iter().map(|(_, member)| member.as_str()).collect();
        let near = nearest(name, &spellings)?;
        let (full, _) = seen.iter().find(|(_, member)| member == near)?;
        Some(format!("{full}.{near}"))
    }

    /// Calls `visit` with each enum `file` sees, written in full as the file writes it, and
    /// its members: its package's, bare, those of the packages it imports, qualified, an
    /// imported std package's, under the name the file binds it (an agent package's `Effort`,
    /// `time.Weekday`), and an imported provider plugin's.
    fn visit_enums(&self, file: FileId, visit: &mut dyn FnMut(String, &[&str])) {
        let mut packages: Vec<(&str, String)> = Vec::new();
        if let Some(pkg) = self.file_pkg.get(&file) {
            packages.push((*pkg, String::new()));
        }
        let scope = self.files.get(&file);
        if let Some(scope) = scope {
            packages.extend(
                scope
                    .packages
                    .iter()
                    .map(|(bound, pkg)| (pkg.as_str(), format!("{bound}."))),
            );
        }
        for (pkg, prefix) in packages {
            let Some(table) = self.tables.get(pkg) else {
                continue;
            };
            // Only the enums, which the table's names are indexed for once it is built: a
            // package of 10,000 constants is not walked for each name a constant reads.
            let declared: Vec<_> = match self.enum_names.get(pkg) {
                Some(enums) => enums
                    .iter()
                    .filter_map(|name| table.get_key_value(name))
                    .collect(),
                None => table.iter().collect(),
            };
            for (declared, top) in declared {
                if let DeclValue::Enum(decl) = &top.decl.value {
                    let members: Vec<&str> =
                        decl.members.iter().map(|m| m.name.name.as_str()).collect();
                    visit(format!("{prefix}{declared}"), &members);
                }
            }
        }
        // A local enum, declared in a block of this file, as bare as its own package's.
        for site in self.locals.iter().filter(|site| site.file == file) {
            if let DeclValue::Enum(decl) = &site.decl.value {
                let members: Vec<&str> =
                    decl.members.iter().map(|m| m.name.name.as_str()).collect();
                visit(site.decl.name.name.clone(), &members);
            }
        }
        let Some(scope) = scope else {
            return;
        };
        for bound in scope.std.names() {
            let Some(package) = scope.std.bound(bound) else {
                continue;
            };
            for ty in package.types() {
                if let Some(Type::Enum(e)) =
                    collection::std_enum(package.binds(), ty, scope.std.agents())
                {
                    let members: Vec<&str> = e.members.iter().map(String::as_str).collect();
                    visit(format!("{bound}.{ty}"), &members);
                }
            }
        }
        for bound in scope.plugins.keys() {
            let Some(schema) = self.plugin_schema(file, bound) else {
                continue;
            };
            for (declared, e) in &schema.enums {
                let members: Vec<&str> = e.members.iter().map(String::as_str).collect();
                visit(format!("{bound}.{declared}"), &members);
            }
        }
    }

    /// Whether `name` is spelled as a member `file` sees, or as a result's `Ok` or `Err`: a
    /// bare word the checker types against the enum or result its place expects, so the
    /// resolver leaves it unreported (§5.2).
    pub(crate) fn member_word(&self, file: FileId, name: &str) -> bool {
        parser::result_member(name).is_some() || !self.enums_with_member(file, name).is_empty()
    }

    /// Reports `name`, read bare at `span` as a value or a callee, as the unknown name it is
    /// when it is a std namespace the file does not import and other packages declare a name
    /// of it: `map(xs, f)` where `std:list` holds `map` is `map is in std:list: list.map`,
    /// not the namespace `map` whose import it lacks. Returns whether it reported it.
    fn bare_namespace(&mut self, w: &Walk<'p>, name: &str, span: Span) -> bool {
        if name == "_"
            || w.at == In::Bare
            || w.local(name).is_some()
            || self.hidden_local(name).is_some()
        {
            return false;
        }
        let Some(Target::Std(ns)) = self.lookup(w.file, name) else {
            return false;
        };
        let unimported = matches!(
            self.names[&w.file].std.value_target(name),
            Some((_, Some(_)))
        );
        if !unimported || !collection::is_namespace(ns, self.program.agents) {
            return false;
        }
        let Some(hint) = self.homes_hint(w.file, name) else {
            return false;
        };
        let diag = Diagnostic::error(span, format!("unknown name \"{name}\"")).hint(hint);
        self.push(w.file, diag);
        true
    }

    /// Resolves the name `name` at `span` in the walk, reporting it when it is `_` or
    /// undefined (unless `enum_word`), and recording what it names. Returns the target when it
    /// is a package, plugin or std namespace, for the caller to judge; `None` for anything else.
    fn walk_root(
        &mut self,
        w: &Walk<'p>,
        name: &str,
        span: Span,
        enum_word: bool,
    ) -> Option<Target<'p>> {
        if name == "_" {
            self.discard_read(w.file, span);
            return None;
        }
        if w.local(name).is_some() {
            self.read_local(w, name);
            return None;
        }
        let target = self.lookup_at(w.file, name, span);
        // Leave out a bare word a schema may take, which it reads as its own word before a
        // std package of that name (§4.3).
        if let Some(target) = target.filter(|t| !enum_word || !matches!(t, Target::Std(_))) {
            self.name_target(w.file, name, target);
        }
        match target {
            Some(target @ (Target::Package(_) | Target::Plugin | Target::Std(_))) => Some(target),
            Some(_) => None,
            // A gone import's error covers it.
            None if self.files[&w.file].std.is_gone(name) => None,
            None => {
                // A bare word is the schema's, but for a local that a local definition
                // cannot read; a member's spelling is the checker's to judge.
                if (!enum_word || self.hidden_local(name).is_some())
                    && !self.member_word(w.file, name)
                {
                    self.unbound(w, span, name, None);
                }
                None
            }
        }
    }

    /// Reports `name`, read at `span` in the walk, as unknown: an unbound `run` with where
    /// run data comes from. Not in code the checker reports as a slot missing its
    /// parentheses, whose parameters it would be.
    fn unbound(&mut self, w: &Walk<'p>, span: Span, name: &str, member: Option<&str>) {
        if let Some(diag) = self.captured(span, name) {
            self.captured.insert((w.file, span.start));
            return self.push(w.file, diag);
        }
        match w.at {
            In::Bare => {}
            _ if name == "run" => self.push(w.file, unknown_run(span, w.at != In::Load)),
            _ => {
                let locals = w.visible();
                self.undefined(w.file, span, name, member, &locals);
            }
        }
    }

    /// `name`, read at `span`, when it is a local, parameter or loop variable that the
    /// local definition being walked cannot read (§4.4, §8): it is evaluated at load, or
    /// is a proc that captures nothing.
    fn captured(&self, span: Span, name: &str) -> Option<Diagnostic> {
        let def = self.hidden.last()?;
        let local = self.hidden_local(name)?;
        let (noun, def_name) = (local.role.noun(), def.def);
        Some(if def.proc {
            Diagnostic::error(
                span,
                format!("{def_name} is bound at load with ::, so it cannot read the {noun} {name}"),
            )
            .hint(format!(
                "make it a value made when the code runs: {def_name} := proc(…) {{ … }}"
            ))
        } else {
            Diagnostic::error(
                span,
                format!("{noun} \"{name}\" cannot be read in a local definition"),
            )
            .note(format!(
                "\"{def_name}\" is evaluated at load, before any run, as a top-level definition is"
            ))
            .hint("use a literal, a constant or env.get(…)")
        })
    }

    /// The local, parameter or loop variable `name` that the local definitions being
    /// walked set aside, innermost first.
    fn hidden_local(&self, name: &str) -> Option<&Local<'p>> {
        self.hidden
            .iter()
            .rev()
            .find_map(|hidden| hidden.frames.get(name))
    }

    /// Whether `callee` is a bare `sleep` that names nothing, which is reported with a hint
    /// that writes the call to `time.sleep` (§14.8).
    fn calls_retired_sleep(&self, w: &Walk<'p>, callee: &Expr) -> bool {
        matches!(&callee.kind, ExprKind::Name(name) if name == "sleep")
            && w.at != In::Bare
            && w.local("sleep").is_none()
            && self.lookup(w.file, "sleep").is_none()
    }

    /// Whether `call` takes bare enum words: its callee is a std or plugin member, read without
    /// the brackets that give the call a type, `json.decode[T]` (§14.10) or a call's reply
    /// type, `ask agent[T](…)` (§9.3), so the call takes the words it takes without them.
    fn takes_enums(&self, w: &Walk<'p>, call: &Expr) -> bool {
        let ExprKind::Call { callee, .. } = &call.kind else {
            return false;
        };
        let callee = match &callee.kind {
            ExprKind::Index { base, .. }
                if self.takes_a_type(w, base) || ast::agent_callee(call).is_some() =>
            {
                base
            }
            _ => callee,
        };
        let (root, members) = flatten(callee);
        let ExprKind::Name(name) = &root.kind else {
            return false;
        };
        !members.is_empty()
            && w.local(name).is_none()
            && matches!(
                self.lookup_root(w.file, name),
                Some(Target::Std(_) | Target::Plugin)
            )
    }

    /// The parts of `call` when it makes an agent in code (reference §7.1): its leaf binds
    /// an agent package or a plugin, which the checker tells apart.
    fn makes_agent(&self, w: &Walk<'p>, call: &'p Expr) -> Option<AgentCallee<'p>> {
        let made = ast::agent_callee(call)?;
        let binds = w.local(made.leaf).is_none()
            && matches!(
                self.lookup(w.file, made.leaf),
                Some(Target::Std(_) | Target::Plugin)
            );
        binds.then_some(made)
    }

    /// The parts of `call` when it makes an agent of a declared kind whose package the
    /// file does not import, `claude.agent(…)` with no `import "ai:claude"`, and the
    /// import it needs: the error a declared agent's call gets, in place of an unknown
    /// leaf (§9.1).
    fn unimported_agent(&self, w: &Walk<'p>, call: &'p Expr) -> Option<(AgentCallee<'p>, StdFix)> {
        let made = ast::agent_callee(call)?;
        if made.kind.is_some() || w.local(made.leaf).is_some() {
            return None;
        }
        if self.lookup(w.file, made.leaf).is_some() {
            return None;
        }
        let (_, fix) = self.names[&w.file].std.agent_kind(made.leaf, false)?;
        Some((made, fix?))
    }

    /// The callee of `made`, a call that makes an agent, walked without its brackets,
    /// whose reply type (§9.3) is read as a type, as a type argument is. Brackets that
    /// spell no type are the checker's to report.
    fn walk_made_agent(&mut self, w: &mut Walk<'p>, callee: &'p Expr, made: AgentCallee<'p>) {
        // The call names the import that binds its leaf: `claude` of `claude.agent(…)`.
        self.name_import(w.file, made.leaf);
        match &callee.kind {
            ExprKind::Index { base, .. } => self.walk_expr(w, base, VALUE),
            _ => self.walk_expr(w, callee, VALUE),
        }
        self.walk_made_reply(w, made);
    }

    /// The reply type of `made`, a call that makes an agent, read as a type.
    fn walk_made_reply(&mut self, w: &Walk<'p>, made: AgentCallee<'p>) {
        let Some(reply) = made.reply else {
            return;
        };
        if let Some(ty) = parser::expr_type(reply) {
            self.retired_types(w.file, reply);
            self.walk_type(w.file, &ty, TypeUse::Signature);
            self.type_args.insert((w.file, reply.span), ty);
        }
    }

    /// The base and the brackets of `callee` when it is a std function that takes a type in
    /// brackets (§3.7), `json.decode[T]`, under any name its import gives the namespace, or a
    /// proc, whose brackets hold the types of its type parameters (§8.7), `first[int]`.
    fn type_bracket<'e>(&self, w: &Walk<'p>, callee: &'e Expr) -> Option<(&'e Expr, &'e Expr)> {
        let ExprKind::Index { base, index } = &callee.kind else {
            return None;
        };
        (self.takes_a_type(w, base) || self.proc_named(w, base).is_some())
            .then_some((&**base, &**index))
    }

    /// The proc `expr` names, by its name or through its package: `first`, `shared.first`.
    fn proc_named(&self, w: &Walk<'p>, expr: &Expr) -> Option<&'p ast::Decl> {
        let decl = match &expr.kind {
            ExprKind::Name(name) if w.local(name).is_none() => match self.lookup(w.file, name)? {
                Target::Decl { decl, .. } => decl,
                _ => return None,
            },
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => {
                let ExprKind::Name(name) = &base.kind else {
                    return None;
                };
                if w.local(name).is_some() {
                    return None;
                }
                let Some(Target::Package(pkg)) = self.lookup_root(w.file, name) else {
                    return None;
                };
                self.tables[pkg].get(member.name.as_str())?.decl
            }
            _ => return None,
        };
        matches!(decl.value, DeclValue::Proc(_)).then_some(decl)
    }

    /// Whether `callee` names a std function that takes a type in brackets (§3.7):
    /// `json.decode`.
    fn takes_a_type(&self, w: &Walk<'p>, callee: &Expr) -> bool {
        let ExprKind::Field {
            base,
            member: Member::Name(member),
        } = &callee.kind
        else {
            return false;
        };
        let ExprKind::Name(name) = &base.kind else {
            return false;
        };
        if w.local(name).is_some() {
            return false;
        }
        let Some(Target::Std(ns)) = self.lookup_root(w.file, name) else {
            return false;
        };
        stdlib::find(Some(ns), &member.name, self.program.agents).is_some_and(|f| f.takes_a_type())
    }

    /// Resolves `index`, the brackets after `base`, a function that takes a type (§3.7), as
    /// a type, whatever local, parameter or proc a word in it names, and records it: its names
    /// are checked as a parameter's type's are. Brackets that spell no type are reported.
    fn type_argument(&mut self, w: &Walk<'p>, base: &Expr, index: &Expr) {
        let proc = self.proc_named(w, base);
        // A proc that takes no types has its brackets reported by the checker.
        if proc.is_some_and(|decl| decl.type_params().is_empty()) {
            return;
        }
        // Several types are a generic proc's, each read by its own span.
        if let (ExprKind::Types(types), Some(_)) = (&index.kind, proc) {
            for ty in types {
                self.walk_type(w.file, ty, TypeUse::Argument);
                self.type_args.insert((w.file, ty.span), ty.clone());
            }
            return;
        }
        self.record_type_argument(w.file, base, index, proc.is_some());
    }

    /// [`type_argument`](Self::type_argument) for a std function that takes a type, written
    /// outside the code walk, in the value of a constant at load: the brackets `index` after
    /// `base`, in `file`, resolved and recorded for the checker.
    pub(crate) fn std_type_argument(&mut self, file: FileId, base: &Expr, index: &Expr) {
        self.record_type_argument(file, base, index, false);
    }

    /// Reads `index`, the brackets after `base` in `file`, as one type, `proc` when the
    /// callee is a proc, walks and records it.
    fn record_type_argument(&mut self, file: FileId, base: &Expr, index: &Expr, proc: bool) {
        let Some(ty) = parser::expr_type(index) else {
            // Brackets the parser could not read, `first[](xs)`, are its error.
            if proc && index.kind == ExprKind::Error {
                return;
            }
            let shown = self.text(file, base.span).to_owned();
            self.push(file, type_bracket_not_a_type(index.span, &shown, proc));
            return;
        };
        self.retired_types(file, index);
        self.walk_type(file, &ty, TypeUse::Argument);
        self.type_args.insert((file, index.span), ty);
    }

    /// Reports each recognised type word in `expr`, an expression read as a type, which
    /// [`parser::expr_type`] reads as the type it means: a bare [`parser::RETIRED_STR`], read
    /// as `str` in `json.decode[list[string]](text)`, and a capitalised container type before
    /// its brackets, read as `list` in `json.decode[List[str]](text)`; and each map written
    /// with one type, read as keyed by `str` in `json.decode[map[int]](text)`. A type the
    /// parser read as one reported its own already.
    fn retired_types(&mut self, file: FileId, expr: &Expr) {
        match &expr.kind {
            ExprKind::Name(word) if word == parser::RETIRED_STR => {
                self.push(file, parser::string_is_str(expr.span));
            }
            ExprKind::Index { base, index } => {
                if let ExprKind::Name(word) = &base.kind {
                    let new = parser::retired_type(word);
                    if let Some(new) = new {
                        self.push(file, parser::retired_type_word(base.span, word, new));
                    }
                    if new.unwrap_or(word) == MAP_TYPE {
                        let value = self.text(file, index.span).to_owned();
                        self.push(file, parser::map_without_key(expr.span, &value));
                    }
                }
                self.retired_types(file, index);
            }
            ExprKind::Paren(inner) => self.retired_types(file, inner),
            _ => {}
        }
    }

    /// A field chain, `a.b.c`: its root is resolved, and recorded when it is no local, and
    /// the member a package must have is checked. A std
    /// namespace's, a plugin's and a value's members are the type checker's.
    fn walk_chain(&mut self, w: &mut Walk<'p>, expr: &'p Expr) {
        let (root, members) = flatten(expr);
        let ExprKind::Name(name) = &root.kind else {
            self.walk_expr(w, root, VALUE);
            return;
        };
        if name == "_" {
            self.discard_read(w.file, root.span);
            return;
        }
        if w.local(name).is_some() {
            self.read_local(w, name);
            return;
        }
        let (member, _) = members[0];
        let Some(target) = self.lookup_root_at(w.file, name, root.span) else {
            let through = Span::new(root.span.start, member_span(member).end);
            if self.gone_read(w.file, name, member, through) {
                return;
            }
            let called = match member {
                Member::Name(called) => Some(called.name.as_str()),
                Member::Copy { .. } => None,
            };
            self.unbound(w, root.span, name, called);
            return;
        };
        self.name_target(w.file, name, target);
        if let Target::Package(pkg) = target {
            let key = member_key(member);
            match self.member_top(w.file, pkg, &key).map(|top| top.decl) {
                Some(decl) => self.name_top(pkg, &decl.name.name),
                None => self.unknown_member(w.file, member_span(member), pkg, &key),
            }
        }
    }

    /// Resolves the target of `target op value`. `lhs` is a destructuring's whole left
    /// side, `a, b`, for the hint on an undeclared name.
    fn walk_assign(
        &mut self,
        w: &mut Walk<'p>,
        target: &'p Expr,
        op: AssignOp,
        value: &Expr,
        lhs: Option<&str>,
    ) {
        let mut root = target;
        loop {
            match &root.kind {
                ExprKind::Field { base, .. } => root = base,
                ExprKind::Index { base, index } => {
                    self.walk_expr(w, index, VALUE);
                    root = base;
                }
                _ => break,
            }
        }
        // The parser takes only a name followed by fields and indexes as a target.
        let ExprKind::Name(name) = &root.kind else {
            return;
        };
        if name == "_" {
            // `_ = v` drops the value; anything else reads `_`.
            if op != AssignOp::Set || !matches!(target.kind, ExprKind::Name(_)) {
                self.discard_read(w.file, root.span);
            }
            return;
        }
        let (message, hint) = if let Some(&local) = w.local(name) {
            if local.role != Role::Loop {
                self.change(w, local, target, ChangeBy::Assignment);
                return;
            }
            (
                format!("cannot assign to loop variable \"{name}\""),
                "copy it into a local with mut copy := <name>, and change that",
            )
        } else {
            let fixed = "definitions are fixed at load";
            let local = "declare a local with mut name := … and assign to that";
            match self.lookup(w.file, name) {
                None if matches!(target.kind, ExprKind::Name(_))
                    && op == AssignOp::Set
                    && name != "run"
                    && w.at != In::Bare =>
                {
                    self.undeclared(w, root.span, name, value, lhs);
                    return;
                }
                None => {
                    self.unbound(w, root.span, name, None);
                    return;
                }
                Some(Target::Unknown) => return,
                Some(Target::Decl { decl, .. }) => match &decl.value {
                    // A struct's body is a constant of it.
                    DeclValue::StructBody(_) | DeclValue::Const(_) => (
                        format!("cannot assign to constant \"{name}\""),
                        "constants are immutable; copy it into a local with mut copy := <name>, and change that",
                    ),
                    DeclValue::Def(def) => (
                        format!("cannot assign to {} \"{name}\"", def.kind.as_str()),
                        fixed,
                    ),
                    DeclValue::Proc(_) => (format!("cannot assign to proc \"{name}\""), fixed),
                    DeclValue::Struct(_) => (
                        format!("cannot assign to struct \"{name}\""),
                        "a struct is a type",
                    ),
                    DeclValue::Enum(_) => (
                        format!("cannot assign to enum \"{name}\""),
                        "an enum is a type",
                    ),
                    DeclValue::Alias(_) => (
                        format!("cannot assign to type alias \"{name}\""),
                        "a type alias is a type",
                    ),
                },
                Some(Target::Package(pkg)) => (
                    format!("cannot assign to a name of package \"{pkg}\""),
                    local,
                ),
                Some(Target::Plugin) => (
                    format!("cannot assign to a name of plugin \"{name}\""),
                    local,
                ),
                Some(Target::Std(ns)) => (
                    format!(
                        "cannot assign to a name of {} \"{name}\"",
                        collection::noun(ns, self.program.agents)
                    ),
                    local,
                ),
                Some(Target::Prelude(p)) => {
                    (format!("cannot assign to prelude function \"{p}\""), local)
                }
                Some(Target::BuiltinJail) => (
                    "cannot assign to the built-in jail unconfined".to_owned(),
                    local,
                ),
            }
        };
        self.push(w.file, Diagnostic::error(target.span, message).hint(hint));
    }

    /// Resolves a call's argument written with `mut` (§6.6): the place it passes, rooted as
    /// an assignment's target is. A local or parameter is changed by the call; a loop
    /// variable, a name that is no local and a value that is no place cannot be, and are
    /// reported as not `mut`. Code written as a slot without its parentheses reports none.
    fn walk_mut_arg(&mut self, w: &mut Walk<'p>, value: &'p Expr) {
        let mut root = value;
        while let ExprKind::Field { base, .. } | ExprKind::Index { base, .. } = &root.kind {
            root = base;
        }
        let ExprKind::Name(name) = &root.kind else {
            self.walk_expr(w, value, VALUE);
            return self.not_a_mut_place(w, value);
        };
        let mut step = value;
        loop {
            match &step.kind {
                ExprKind::Field { base, .. } => step = base,
                ExprKind::Index { base, index } => {
                    self.walk_expr(w, index, VALUE);
                    step = base;
                }
                _ => break,
            }
        }
        if name == "_" {
            return self.discard_read(w.file, root.span);
        }
        match w.local(name) {
            Some(&local) if local.role != Role::Loop => {
                self.change(w, local, value, ChangeBy::MutArg);
            }
            Some(_) => self.not_a_mut_place(w, value),
            None => {
                self.walk_root(w, name, root.span, false);
                // A name that resolves to nothing is reported already.
                if !matches!(self.lookup(w.file, name), None | Some(Target::Unknown)) {
                    self.not_a_mut_place(w, value);
                }
            }
        }
    }

    /// Reports the argument `value`, written with `mut`, as no variable the call can
    /// change.
    fn not_a_mut_place(&mut self, w: &Walk<'p>, value: &Expr) {
        if w.at == In::Bare {
            return;
        }
        let text = snippet(self.text(w.file, value.span));
        self.push(
            w.file,
            Diagnostic::error(value.span, format!("`{text}` is not mut")).hint(format!(
                "copy it into a local with mut copy := {text}, and pass that"
            )),
        );
    }

    /// Records that `target`, a place rooted at `local`, is changed `by`, and reports it
    /// when `local` was not declared `mut` (§7.2, §6.6): every change to a name goes through
    /// here. Code written as a slot without its parentheses is the checker's to report, so
    /// its changes are recorded and none is an error.
    fn change(&mut self, w: &Walk<'p>, local: Local<'p>, target: &Expr, by: ChangeBy) {
        // A copy a proc written inline took when it was made (§6.4), or a `jailed` block took
        // when it started (§8.2), is not the local itself: the nearer boundary of the two that
        // the local sits before is the one that took it. A `jailed` block open here is always
        // the nearer, for none stays open across the body of a proc written inline.
        let at = w.frames.position(local.name);
        let copied = if w.at == In::Bare {
            None
        } else if let Some(open) = self
            .jailed
            .last()
            .filter(|open| at.is_some_and(|at| at < open.boundary))
        {
            Some(CopiedBy::Jailed(open.jail.clone()))
        } else {
            self.inline
                .last()
                .is_some_and(|open| at.is_some_and(|at| at < open.boundary))
                .then_some(CopiedBy::Proc)
        };
        let name = local.name;
        let diag = match &copied {
            Some(CopiedBy::Proc) => Some(
                Diagnostic::error(
                    target.span,
                    format!("{name} is a copy the proc took when it was made, and cannot be assigned"),
                )
                .hint(format!(
                    "copy it into a local of the proc's own, as in mut own := {name}, and change that"
                )),
            ),
            Some(CopiedBy::Jailed(jail)) => Some(
                Diagnostic::error(
                    target.span,
                    format!(
                        "{name} is a copy the jail took when the block started, and cannot be assigned"
                    ),
                )
                .hint(format!(
                    "give the new value back as the block's value, as in new_{name} := jailed {jail} {{ … }}"
                )),
            ),
            None => None,
        };
        let copied = diag.is_some();
        if let Some(diag) = diag {
            self.push(w.file, diag);
        }
        // A call's `mut` argument is read by the callee, and a `mut` parameter is the
        // caller's variable, so a change to it is seen there (§6.2): both are uses.
        if by == ChangeBy::MutArg || (local.role == Role::Param && local.mutable) {
            if let Some(bound) = self.bound.get_mut(&(w.file, local.span.start)) {
                bound.read = true;
            }
        }
        if local.mutable {
            if let Some(mutable) = self.muts.get_mut(&(w.file, local.span.start)) {
                mutable.changed = true;
            }
            return;
        }
        if w.at == In::Bare || copied {
            return;
        }
        let copy = |then: &str| format!("copy it into a local with mut copy := {name}, and {then}");
        let hint = match (local.role, by) {
            (Role::Local | Role::Loop, _) => format!("declare it mut {name} := …"),
            (Role::Param, ChangeBy::MutArg) => {
                format!("declare it mut {}", self.text(w.file, local.site))
            }
            (Role::Param | Role::SlotParam, ChangeBy::Assignment) => copy("change that"),
            (Role::SlotParam, ChangeBy::MutArg) => copy("pass that"),
            (Role::Arm, _) => format!("write mut before it where the arm binds it: mut {name}"),
        };
        self.push(
            w.file,
            Diagnostic::error(target.span, format!("`{name}` is not mut")).hint(hint),
        );
    }

    /// Reports `name = value` at `span`, `name` naming nothing yet, as the declaration
    /// another language would read it as, then binds `name` as a local so its later
    /// reads do not report again. `lhs` is a destructuring's whole left side.
    fn undeclared(
        &mut self,
        w: &mut Walk<'p>,
        span: Span,
        name: &'p str,
        value: &Expr,
        lhs: Option<&str>,
    ) {
        let value = snippet(self.text(w.file, value.span));
        let lhs = lhs.unwrap_or(name);
        self.push(
            w.file,
            Diagnostic::error(span, format!("\"{name}\" is not declared"))
                .hint(format!("declare it with `:=`: write `{lhs} := {value}`")),
        );
        // Bound `mut`, so the assignments that follow are no more errors than the reads.
        w.frames.bind(Local {
            name,
            span,
            role: Role::Local,
            mutable: true,
            site: span,
        });
    }

    /// Declares `ident` in the innermost frame as a `role`, after the §2.4, §2.5 and §12.6
    /// checks: no keyword or definition kind, and no name already in scope, a local,
    /// parameter, loop variable or local definition around it, a top-level name of the
    /// package, a name the file imports or a prelude function. The error is reported, and the
    /// name bound all the same. `_` binds nothing: it is
    /// legal only as a loop variable. `mutable` is the `mut` the name was written with: a
    /// name that has one is recorded, to be warned of unless something changes it. A name
    /// that does not start with `_` is recorded too, to be warned of unless something reads it.
    fn declare(&mut self, w: &mut Walk<'p>, ident: &'p Ident, role: Role, mutable: Option<Span>) {
        self.declare_at(w, ident, role, mutable, ident.span, Some(Unread::Rename));
    }

    /// [`declare`](Self::declare) a name whose hint to declare it `mut` writes `site`, a
    /// parameter's whole written span, and whose warning for being unread has the hint
    /// `unread`: none for a name that is part of its proc's type (§2.7).
    fn declare_at(
        &mut self,
        w: &mut Walk<'p>,
        ident: &'p Ident,
        role: Role,
        mutable: Option<Span>,
        site: Span,
        unread: Option<Unread>,
    ) {
        let (file, name) = (w.file, ident.name.as_str());
        if name == "_" {
            match role {
                Role::Loop => {}
                Role::Local | Role::Arm => self.discard_declared(
                    file,
                    ident.span,
                    "drop the value with `_ = …`, or give it a name",
                ),
                Role::Param | Role::SlotParam => {
                    self.discard_declared(file, ident.span, "give it a name");
                }
            }
            return;
        }
        let local = Local {
            name,
            span: ident.span,
            role,
            mutable: mutable.is_some(),
            site,
        };
        if is_prelude_function(name) {
            let taken = self.taken_outside(file, name);
            if let Some(taken) = taken {
                self.already(file, ident.span, name, taken);
            }
            w.frames.bind(local);
            return;
        }
        if is_reserved_word(name) {
            // Bound all the same, so its uses do not report again.
            self.reserved(file, ident.span, name);
            w.frames.bind(local);
            return;
        }
        if let Some(first) = w.frames.in_innermost(name) {
            let at = self.at(file, first.span);
            let diag = match role {
                Role::Param | Role::SlotParam => Diagnostic::error(
                    ident.span,
                    format!("parameter \"{name}\" is declared twice"),
                )
                .note(format!("the first is here {at}"))
                .hint("rename one"),
                Role::Local | Role::Arm => {
                    let hint = if first.mutable {
                        "use `=` to reassign".to_owned()
                    } else {
                        format!("declare the first mut, mut {name} := …, and assign it with `=`")
                    };
                    Diagnostic::error(
                        ident.span,
                        format!("\"{name}\" is already declared in this block"),
                    )
                    .note(format!("the first is here {at}"))
                    .hint(hint)
                }
                Role::Loop => {
                    Diagnostic::error(ident.span, format!("\"{name}\" is already declared"))
                        .note(format!("the first is here {at}"))
                        .hint("rename one")
                }
            };
            self.push(file, diag);
            return;
        }
        let taken = self
            .taken_in_proc(w, name)
            .or_else(|| self.taken_outside(file, name));
        if let Some(taken) = taken {
            self.already(file, ident.span, name, taken);
        } else if let Some(other) = w.frames.first_folded(name) {
            let note = format!(
                "\"{}\" is declared here {}",
                other.name,
                self.at(file, other.span)
            );
            self.push(file, case_only(ident.span, name, other.name, note));
        }
        if let Some(mutable) = mutable {
            self.muts
                .entry((file, ident.span.start))
                .or_insert_with(|| MutName {
                    span: Span::new(mutable.start, ident.span.end),
                    name: name.to_owned(),
                    changed: false,
                });
        }
        if let Some(hint) = unread.filter(|_| !name.starts_with('_')) {
            self.bound
                .entry((file, ident.span.start))
                .or_insert_with(|| BoundName {
                    span: ident.span,
                    name: name.to_owned(),
                    role,
                    hint,
                    read: false,
                });
        }
        w.frames.bind(local);
    }

    /// What `name` would hide in the proc or slot being walked (§12.6), if anything: a
    /// visible local, parameter or loop variable, one that a local definition being walked
    /// sets aside, or a local definition in scope.
    fn taken_in_proc(&self, w: &Walk<'p>, name: &str) -> Option<Taken> {
        if let Some(local) = w.local(name).or_else(|| self.hidden_local(name)) {
            let at = self.at(w.file, local.span);
            return Some(Taken {
                what: format!("a {}", local.role.noun()),
                note: Some(format!("declared here {at}")),
            });
        }
        self.taken_local_def(name)
    }

    /// The local definition `name` names in scope, which a name declared there would hide.
    fn taken_local_def(&self, name: &str) -> Option<Taken> {
        let id = self.local_def(name)?;
        let site = &self.locals[id];
        let at = self.at(site.file, site.decl.name.span);
        Some(Taken {
            what: "a local definition".to_owned(),
            note: Some(format!("declared here {at}")),
        })
    }

    /// The type parameter `name` of the proc being walked, or of one a local definition being
    /// walked sets aside, which a local definition of that name would hide (§12.6, §8.7). Its
    /// note points at the parameter in the declaration that holds it.
    fn taken_type_param(&self, name: &str) -> Option<Taken> {
        let var = (self.type_params.iter())
            .chain(&self.hidden_type_params)
            .find(|var| var.name == name)?;
        let (file, start) = var.owner;
        let decl = match self.local_ids.get(&(file, start)) {
            Some(&id) => Some(self.locals[id].decl),
            None => self.top(file, &var.proc).map(|top| top.decl),
        };
        let param = decl
            .filter(|decl| decl.name.span.start == start)
            .and_then(|decl| decl.type_params().get(var.index));
        Some(Taken {
            what: format!("a type parameter of {}", var.proc),
            note: param.map(|param| format!("declared here {}", self.at(file, param.span))),
        })
    }

    /// What `name` would hide outside the proc or slot in `file` (§12.6), if anything: a
    /// top-level name of the package, a package, plugin or std package the file imports, or
    /// a prelude function, or the built-in jail `unconfined`.
    fn taken_outside(&self, file: FileId, name: &str) -> Option<Taken> {
        if let Some(top) = self.top(file, name) {
            let at = self.at(top.file, top.span);
            return Some(Taken {
                what: format!("a top-level name of package {}", self.file_pkg[&file]),
                note: Some(format!("declared here {at}")),
            });
        }
        self.taken_import(file, name).or_else(|| {
            if name == UNCONFINED {
                return Some(Taken {
                    what: "the built-in jail unconfined".to_owned(),
                    note: None,
                });
            }
            is_prelude_function(name).then(|| Taken {
                what: format!("the prelude function {name}"),
                note: None,
            })
        })
    }

    /// The package, plugin or std package `file` imports under `name`, which a name declared
    /// in `file` would hide.
    fn taken_import(&self, file: FileId, name: &str) -> Option<Taken> {
        let names = &self.names[&file];
        let imported = |what: String, span: Span| Taken {
            what,
            note: Some(format!("imported here {}", self.at(file, span))),
        };
        if let Some(package) = names.packages.get(name) {
            return Some(imported(
                format!("the package {}", package.path),
                package.span,
            ));
        }
        if let Some(plugin) = names.plugins.get(name) {
            return Some(imported(
                format!("the plugin {}", plugin.install),
                plugin.span,
            ));
        }
        let (package, span) = (names.std.bound(name)?, names.std.span_of(name)?);
        Some(imported(format!("the package {}", package.path()), span))
    }

    /// Reports `name`, declared at `span` of `file`, as already `taken` (§12.6): no name
    /// hides another in scope.
    fn already(&mut self, file: FileId, span: Span, name: &str, taken: Taken) {
        let mut diag = Diagnostic::error(span, format!("`{name}` is already {}", taken.what));
        if let Some(note) = taken.note {
            diag = diag.note(note);
        }
        self.push(file, diag.hint("give it another name"));
    }

    /// Records the first segment of `name`, a written type of two or more segments in `file`,
    /// as naming the package, plugin or std package it is.
    fn type_read(&mut self, file: FileId, name: &QName) {
        let [first, _, ..] = name.segments.as_slice() else {
            return;
        };
        let target = self.lookup(file, &first.name);
        if let Some(target @ (Target::Package(_) | Target::Plugin | Target::Std(_))) = target {
            self.name_target(file, &first.name, target);
        }
    }

    /// Checks the kind of an `agent(K)`, an agent's call, `K.agent(…)`, or a `service(K)`
    /// (§4.2, §9.1, §13, §16.3), named in form `form`: an agent kind of an `ai` package or a
    /// service kind of a `svc` one (an error when the file does not import it), or a
    /// provider plugin this file imports, whose kinds the checker looks up in the plugin's
    /// schema.
    fn check_kind(&mut self, file: FileId, def: DefKind, form: KindForm, kind: &QName) {
        let first = kind.segments[0].name.as_str();
        // The import that binds the kind's first segment is named by it: `svc:manual` by
        // `service(manual)`, a plugin by `service(kanban.pr)`.
        self.name_import(file, first);
        let names = &self.names[&file];
        let plugin = names.plugins.contains_key(first);
        let (compiled, is_compiled): (Vec<&str>, bool) = match def {
            DefKind::Agent => match names.std.agent_kind(first, plugin) {
                Some((_, fix)) if kind.segments.len() == 1 => {
                    if let Some(fix) = fix {
                        self.std_fix(file, kind.span, fix);
                    }
                    return;
                }
                found => {
                    let declared = self
                        .program
                        .agents
                        .iter()
                        .map(|d| d.kind.as_str())
                        .collect();
                    (declared, found.is_some())
                }
            },
            DefKind::Service => match names.std.service_kind(first, plugin) {
                Some((_, fix)) if kind.segments.len() == 1 => {
                    if let Some(fix) = fix {
                        self.std_fix(file, kind.span, fix);
                    }
                    return;
                }
                found => (TRIGGER_KINDS.to_vec(), found.is_some()),
            },
            DefKind::Queue | DefKind::Sandbox => return,
        };
        if is_compiled && kind.segments.len() == 1 {
            return;
        }
        let names = &self.names[&file];
        if !is_compiled {
            if let Some(plugin) = names.plugins.get(first) {
                match plugin.index.map(|i| self.opts.installed[i].shape) {
                    // Not installed, or a companion: the loader reported the import. A
                    // provider's kinds are the checker's, against its schema.
                    None | Some(PluginShape::Companion | PluginShape::Provider) => return,
                    Some(PluginShape::ConfPack) => {}
                }
            }
        }
        let written = self.text(file, kind.span);
        let what = def.as_str();
        let mut diag = Diagnostic::error(kind.span, format!("unknown {what} kind \"{written}\""));
        let imported: HashSet<&str> = names.plugins.values().map(|p| p.install).collect();
        let installs: Vec<&str> = self
            .opts
            .installed
            .iter()
            .filter(|p| {
                p.shape == PluginShape::Provider
                    && p.leaf() == first
                    && !imported.contains(p.name.as_str())
            })
            .map(|p| p.name.as_str())
            .collect();
        let mut providers: Vec<&str> = names
            .plugins
            .iter()
            .filter(|(_, p)| {
                p.index
                    .is_some_and(|i| self.opts.installed[i].shape == PluginShape::Provider)
            })
            .map(|(name, _)| *name)
            .collect();
        providers.sort_unstable();
        let candidates: Vec<&str> = compiled.iter().chain(&providers).copied().collect();
        let renamed = names
            .renamed_plugin(first)
            .filter(|(_, bound)| providers.contains(bound))
            .or_else(|| names.std.renamed_kind(first));
        if !is_compiled && !installs.is_empty() {
            diag = diag.hint(import_hint(first, &installs));
        } else if let Some((path, bound)) = renamed {
            diag = diag.hint(format!(
                "this file imports \"{path}\" as {bound}: write {}",
                kind_written(def, form, bound, None)
            ));
        } else if let Some(near) = nearest(first, &candidates).filter(|_| !is_compiled) {
            diag = diag.hint(format!(
                "did you mean \"{}\"?",
                kind_spelled(def, form, near, None)
            ));
        } else {
            diag = diag.hint(format!(
                "compiled-in {what} kinds are {}; a plugin adds its kinds where it is imported",
                and_list(&compiled)
            ));
        }
        self.push(file, diag);
    }

    fn finish(mut self) -> Resolved<'p> {
        for ((file, _), (span, fix)) in std::mem::take(&mut self.std_fixes) {
            self.push(file, collection::std_fix_error(span, &fix));
        }
        for (file, span, path) in std::mem::take(&mut self.gone_imports) {
            let uses = self.gone_uses.get(&file).cloned().unwrap_or_default();
            self.push(file, collection::strconv_gone(span, path, &uses));
        }
        for ((file, _), mutable) in std::mem::take(&mut self.muts) {
            if !mutable.changed {
                let name = &mutable.name;
                let warning = Diagnostic::warning(
                    Lint::UnusedMut,
                    mutable.span,
                    format!("`{name}` is mut but never changed"),
                )
                .hint("drop the mut");
                self.push(file, warning);
            }
        }
        for ((file, _), bound) in std::mem::take(&mut self.bound) {
            if bound.read {
                continue;
            }
            let name = &bound.name;
            let noun = bound.role.noun();
            let hint = match bound.hint {
                Unread::Rename => format!("rename it _{name} if it is unread on purpose"),
                Unread::DropMain => "drop it: write main :: proc()".to_owned(),
            };
            let message = format!("{noun} `{name}` {UNREAD_TAIL}");
            // A parameter is the caller's to call, so it only warns; any other name
            // is the proc's own and is an error.
            let diagnostic = match bound.role {
                Role::Param | Role::SlotParam => {
                    Diagnostic::warning(Lint::UnusedParameter, bound.span, message)
                }
                Role::Local | Role::Arm | Role::Loop => Diagnostic::error(bound.span, message),
            };
            self.push(file, diagnostic.hint(hint));
        }
        // Each value moves out of the memo, so a load never holds two copies of it.
        let mut memo = std::mem::take(&mut self.memo);
        let mut packages = BTreeMap::new();
        for (&pkg, table) in &self.tables {
            // The table iterates in name order, so `collect` builds the map in one pass.
            let names = table
                .iter()
                .map(|(&name, top)| {
                    let (value, size) = memo.take_const(pkg, name).unzip();
                    let declared = Declared {
                        identity: identity(pkg, name),
                        file: top.file,
                        decl: top.decl,
                        value,
                        size: size.unwrap_or_default(),
                    };
                    (name.to_owned(), declared)
                })
                .collect();
            let enums = self.enum_names.get(pkg).cloned().unwrap_or_default();
            let enums = enums.into_iter().map(str::to_owned).collect();
            packages.insert(pkg.to_owned(), PackageNames { names, enums });
        }
        let mut struct_defaults = HashMap::new();
        for (&pkg, table) in &self.tables {
            for (&name, top) in table {
                let DeclValue::Struct(of) = &top.decl.value else {
                    continue;
                };
                for (index, field) in of.fields.iter().enumerate() {
                    if let Some(value) = memo.take_field_default(pkg, name, index) {
                        struct_defaults.insert((top.file, field.name.span.start), value);
                    }
                }
            }
        }
        for (id, site) in self.locals.iter().enumerate() {
            let DeclValue::Struct(of) = &site.decl.value else {
                continue;
            };
            for (index, field) in of.fields.iter().enumerate() {
                if let Some(value) = memo.take_local_field_default(id, index) {
                    struct_defaults.insert((site.file, field.name.span.start), value);
                }
            }
        }
        let mains = self
            .mains
            .iter()
            .map(|(&file, top)| {
                let declared = Declared {
                    identity: self.main_identity_of(file),
                    file,
                    decl: top.decl,
                    value: None,
                    size: Size::default(),
                };
                (file, declared)
            })
            .collect();
        let key = |site: &LocalSite<'p>| (site.file, site.decl.name.span.start);
        let defs = self
            .locals
            .iter()
            .enumerate()
            .map(|(id, site)| {
                let (value, size) = memo.take_local(id).unzip();
                let def = LocalDef {
                    decl: site.decl,
                    trivia: site.trivia,
                    file: site.file,
                    pkg: site.pkg,
                    value,
                    size: size.unwrap_or_default(),
                };
                (key(site), def)
            })
            .collect();
        let uses = self
            .uses
            .iter()
            .map(|(&at, &id)| (at, key(&self.locals[id])))
            .collect();
        settle(&mut self.diags);
        Resolved {
            packages,
            mains,
            files: self.files,
            diagnostics: self.diags,
            locals: LocalDefs {
                defs,
                uses,
                captured: self.captured,
            },
            struct_defaults,
            reads: memo.reads(),
            type_args: self.type_args,
            type_vars: self.type_vars,
            bound_words: self.bound_words,
            copies: self.copies,
            load_calls: self.load_calls,
            namespace_roots: self.namespace_roots,
            alias_ends: self.alias_ends,
            tests: self.tests,
            snapshots: self.snapshots,
            named: self.named,
            imports_named: self.imports_named,
        }
    }
}

/// The error for the brackets after `shown`, a function that takes a type (§3.7) or a
/// `proc` that takes type parameters (§8.7), at `span`, when they hold no type:
/// `json.decode[1](text)`, `first[1](xs)`.
fn type_bracket_not_a_type(span: Span, shown: &str, proc: bool) -> Diagnostic {
    if proc {
        return Diagnostic::error(span, format!("the brackets after {shown} hold its types"))
            .hint(format!("write a type, as in {shown}[str](…)"));
    }
    Diagnostic::error(
        span,
        format!("the brackets after {shown} hold the type it reads"),
    )
    .hint(format!("write a type, as in {shown}[list[Row]](text)"))
}

/// `struct "Repo" is a type, not a value`, at `span` where `shown`, declared as `decl`,
/// is read as one.
pub(crate) fn type_not_value(span: Span, shown: &str, decl: &DeclValue) -> Diagnostic {
    let hint = match decl {
        DeclValue::Enum(decl) => match decl.members.first() {
            Some(first) => format!("write one of its members: {shown}.{}", first.built()),
            None => "an enum value is one of its members".to_owned(),
        },
        DeclValue::Alias(_) => "write a value of the type it names".to_owned(),
        _ => format!("build one with {shown}{{ … }}"),
    };
    let noun = type_noun(decl);
    Diagnostic::error(span, format!("{noun} \"{shown}\" is a type, not a value")).hint(hint)
}

/// What a message calls a type declared as `decl`: `enum`, `type alias`, and `struct` for
/// any other.
fn type_noun(decl: &DeclValue) -> &'static str {
    match decl {
        DeclValue::Enum(_) => "enum",
        DeclValue::Alias(_) => "type alias",
        _ => "struct",
    }
}

/// Whether `decl` declares a value, not a type: anything but a struct, an enum or an alias.
fn is_value_decl(decl: &ast::Decl) -> bool {
    !matches!(
        decl.value,
        DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_)
    )
}

/// Whether `name` is one of §2.5's reserved words, which nothing may declare. No local,
/// parameter, loop variable, binding or declaration takes a prelude function's name either:
/// no name hides one already in scope (§12.6), so a prelude function's name is refused
/// wherever it is declared, as an error of its own.
#[must_use]
pub fn is_reserved_word(name: &str) -> bool {
    RESERVED.contains(&name)
}

/// Whether `name` is a prelude function's name that is no definition kind too. `queue` is
/// read by its spelling as a definition kind, so it keeps the reserved-word error.
fn is_prelude_function(name: &str) -> bool {
    PRELUDE.contains(&name) && name != DefKind::Queue.as_str()
}

/// §2.5's reserved words, in the spec's order.
#[cfg(any(test, feature = "testutil"))]
#[must_use]
pub fn reserved_words() -> &'static [&'static str] {
    &RESERVED
}

/// The qualified identity of `name` in package `pkg` (§3.6).
pub(crate) fn identity(pkg: &str, name: &str) -> String {
    if pkg == MAIN {
        name.to_owned()
    } else {
        format!("{pkg}.{name}")
    }
}

/// The identity of the `main` proc of the package main file whose name, less its `.afk`,
/// is `stem`: `main~<escaped stem>`. Every char of the stem that is alphanumeric, `_` or `-`
/// stays; every other char, `~` included, is written as `~` and two uppercase hex digits for
/// each of its UTF-8 bytes, `deploy.v2` as `main~deploy~2Ev2`. Since `~` escapes itself the
/// mapping is one-to-one, as percent-encoding is, so `a.b` and `a~b` stay apart. The result
/// holds no `.`, `::`, `#` or `/`, so §3.6's split at the last `.` and `instance_split` never
/// cut it. No identifier holds a `~`, so the name cannot be written by hand or collide with a
/// local's or a package's identity, and `is_inline_tail` matches only `proc@<digits>`.
fn main_identity(stem: &str) -> String {
    let mut identity = format!("{MAIN}~");
    for c in stem.chars() {
        if c.is_alphanumeric() || c == '_' || c == '-' {
            identity.push(c);
        } else {
            let mut utf8 = [0; 4];
            for byte in c.encode_utf8(&mut utf8).bytes() {
                // Writing to a `String` cannot fail.
                let _ = write!(identity, "~{byte:02X}");
            }
        }
    }
    identity
}

/// Whether `identity` is that of a file's `main` proc of package main (§4.4): `main~<escaped
/// stem>`, with no `::` in it, which a local of that `main` has after the stem.
#[must_use]
pub(crate) fn is_main_identity(identity: &str) -> bool {
    identity
        .strip_prefix(MAIN)
        .and_then(|rest| rest.strip_prefix('~'))
        .is_some_and(|file| !file.is_empty() && !file.contains("::"))
}

/// The identity of proc field `field` of the struct constant whose identity is `constant`
/// (§5.3): `staging::on_done`, `deploy.staging::on_done`, the proc a field written in place
/// is.
pub(crate) fn slot_identity(constant: &str, field: &str) -> String {
    format!("{constant}::{field}")
}

/// The name an identity was written under: the text after its last `::` (a local's
/// `<parent>::` and a struct constant's proc field). A package prefix and a `[…]` type suffix
/// stay: `add::ag` is `ag`, `main~b::critic` is `critic`, `shared.reviewer` is itself. A
/// file's `main` (§4.4) is written `main`, whatever its file. A proc written inline (§6.4)
/// has no name of its own, so it keeps what holds it, before its `proc@<line>`, and loses the
/// `#<n>` that tells a second on one line, or an instance whose types print alike, apart:
/// `review::proc@12#2` is `review::proc@12`, `develop::on_start::proc@4` is
/// `on_start::proc@4`. A proc held by a file's `main` is held by `main`, never by its hidden
/// name: `main~deploy~2Ev2::proc@3#2` is `main::proc@3`.
#[must_use]
pub fn written_name(identity: &str) -> Cow<'_, str> {
    if is_main_identity(identity) {
        return Cow::Borrowed(MAIN);
    }
    let named = without_count(identity);
    if let Some((before, tail)) = named.rsplit_once("::") {
        if is_inline_tail(tail) {
            let holder = before.rfind("::").map_or(0, |at| at + "::".len());
            if is_main_identity(&before[holder..]) {
                return Cow::Owned(format!("{MAIN}::{tail}"));
            }
            return Cow::Borrowed(&named[holder..]);
        }
    }
    let tail = identity.rsplit("::").next().unwrap_or(identity);
    Cow::Borrowed(without_count(tail))
}

/// The owner `identity` names, as the source writes it: a leading file's `main` segment
/// (§4.4) is `main`, whatever its file, and the rest stays. `main~deploy~2Ev2` is `main` and
/// `main~deploy~2Ev2::helper` is `main::helper`, so an error names what the user can find,
/// never the hidden `main~` name nobody can write.
#[must_use]
pub fn written_owner(identity: &str) -> Cow<'_, str> {
    let (head, rest) = match identity.split_once("::") {
        Some((head, rest)) => (head, Some(rest)),
        None => (identity, None),
    };
    match (is_main_identity(head), rest) {
        (false, _) => Cow::Borrowed(identity),
        (true, None) => Cow::Borrowed(MAIN),
        (true, Some(rest)) => Cow::Owned(format!("{MAIN}::{rest}")),
    }
}

/// Whether `identity` is that of a proc written inline (§6.4), `<holder>::proc@<line>` with
/// any `#<n>` after it.
#[must_use]
pub fn is_inline_proc(identity: &str) -> bool {
    without_count(identity)
        .rsplit_once("::")
        .is_some_and(|(_, tail)| is_inline_tail(tail))
}

/// Whether `tail` is the `proc@<line>` an inline proc's identity ends in.
fn is_inline_tail(tail: &str) -> bool {
    tail.strip_prefix("proc@")
        .is_some_and(|line| !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()))
}

/// `name` without a trailing `#<n>`.
fn without_count(name: &str) -> &str {
    match name.rsplit_once('#') {
        Some((name, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => name,
    }
}

/// An `as` name for `install` that no other plugin shares: its scope and leaf.
fn alias_for(install: &str) -> String {
    install
        .trim_start_matches('@')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// The package import of `path` under another name than its last segment:
/// `import "clients/acme" as acme_pkg`.
fn package_rename(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    format!("import \"{path}\" as {name}_pkg")
}

/// The plugin import of `install` under [`alias_for`]'s name.
fn plugin_rename(install: &str) -> String {
    format!("import \"{install}\" as {}", alias_for(install))
}

/// The std import of `package` under [`collection::alias_for`]'s name.
fn std_rename(package: PackageRef) -> String {
    format!(
        "import \"{}\" as {}",
        package.path(),
        collection::alias_for(package)
    )
}

/// The warning for an `as` name at `span` that is `name`, the name its import binds
/// without it (§18.3).
fn renames_nothing(span: Span, name: &str) -> Diagnostic {
    Diagnostic::warning(
        Lint::RedundantAs,
        span,
        format!("\"as {name}\" renames nothing: the import binds {name} without it"),
    )
    .hint(format!("drop `as {name}`"))
}

/// Where a did-you-mean candidate for an unknown name comes from, which its hint says.
pub(crate) enum Origin<'a> {
    /// A local or top-level name, declared at this `(path:line)`.
    At(String),
    /// An import, an imported std namespace, a prelude function or a literal.
    Visible,
    /// The leaf of this installed plugin, or the default name of this std package, which
    /// the file does not import (`@local/inbox`, `std:str`).
    Unimported(&'a str),
}

impl Origin<'_> {
    /// The origin of a std namespace's name, `import` being the path of the import an
    /// unimported one needs.
    pub(crate) fn of_std(import: Option<&'static str>) -> Self {
        import.map_or(Origin::Visible, Origin::Unimported)
    }

    /// The hint suggesting `near`, the candidate from here.
    pub(crate) fn did_you_mean(&self, near: &str) -> String {
        match self {
            Origin::At(at) => format!("did you mean \"{near}\" {at}?"),
            Origin::Visible => format!("did you mean \"{near}\"?"),
            Origin::Unimported(install) => {
                format!("did you mean \"{near}\"? add import \"{install}\"")
            }
        }
    }
}

/// §16.1's hint for a plugin named `name` that the file does not import, any of
/// `installs` being the plugin meant.
fn import_hint(name: &str, installs: &[&str]) -> String {
    let imports: Vec<String> = installs
        .iter()
        .map(|install| format!("import \"{install}\""))
        .collect();
    format!(
        "no plugin named {name} is imported in this file: add {}",
        imports.join(" or ")
    )
}

/// `a, b and c`.
pub(crate) fn and_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// `"name" is not declared` at `span`, a name written alone that names nothing, with the fix
/// `hint` writes for it.
pub(crate) fn not_declared(span: Span, name: &str, hint: fn(&str) -> String) -> Diagnostic {
    Diagnostic::error(span, format!("\"{name}\" is not declared")).hint(hint(name))
}

/// The fix for a struct field alone (§5.8) that names nothing.
pub(crate) fn short_field_hint(name: &str) -> String {
    format!("give it a value: {name}: …")
}

/// `unknown name "run"` at `span`, in code or in what is read at load (§14.7).
pub(crate) fn unknown_run(span: Span, in_code: bool) -> Diagnostic {
    let hint = if in_code {
        "there is no run namespace: run data is a run slot's first parameter, as in on_run proc(run) { … }, and a proc takes it as run: afkd.Run"
    } else {
        "settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR"
    };
    Diagnostic::error(span, "unknown name \"run\"").hint(hint)
}

/// A hint naming the std packages that declare a function called `member`, as a file with
/// std imports `std` reads them, for an unknown name read as `name.member` or a bare unknown
/// `member`: `svc.stop()` is `stop is in afkd: afkd.stop`, and `read_line()` is `read_line is
/// in std:io: io.read_line`. Where several namespaces hold one, the one the file imports is
/// meant; where it imports none of them, each is named: `decode is in std:csv and std:json:
/// csv.decode or json.decode`. A function one of them is meant for is named alone, however
/// the file imports: `sha256()` is `str.sha256`, and `push()` is `list.push`.
pub(crate) fn std_member_hint(member: &str, std: &StdBindings) -> Option<String> {
    homes_hint(member, &std_homes(member, std))
}

/// The std packages that declare a function called `member`, each with its import path and the
/// call to it as the file `std` writes it, in the order [`std_member_hint`] names them: the
/// one the file imports where several hold one, else each of them. Empty where none does, or
/// where the file imports more than one.
pub(crate) fn std_homes(member: &str, std: &StdBindings) -> Vec<(&'static str, String)> {
    let namespaces = stdlib::meant_namespace(member).map_or_else(
        || stdlib::namespaces_of(member, std.agents()),
        |ns| vec![ns],
    );
    let imported: Vec<&str> = namespaces
        .iter()
        .copied()
        .filter(|ns| {
            collection::all(std.agents()).any(|p| p.binds() == *ns && std.imports(p.path()))
        })
        .collect();
    let meant = match imported.as_slice() {
        [] => namespaces,
        [_] => imported,
        _ => return Vec::new(),
    };
    meant
        .iter()
        .filter_map(|ns| {
            let package = collection::all(std.agents()).find(|p| p.binds() == *ns)?;
            Some((
                package.path(),
                format!("{}.{member}", std.namespace_name(ns)),
            ))
        })
        .collect()
}

/// `name is in std:str and std:list: str.name or list.name`: the hint that names each package
/// that declares `name`, by its import path, and the call to it as the file writes it. `None`
/// for no `homes`.
pub(crate) fn homes_hint(name: &str, homes: &[(&str, String)]) -> Option<String> {
    if homes.is_empty() {
        return None;
    }
    let paths: Vec<&str> = homes.iter().map(|(path, _)| *path).collect();
    let calls: Vec<String> = homes.iter().map(|(_, call)| call.clone()).collect();
    Some(format!(
        "{name} is in {}: {}",
        and_list(&paths),
        or_list(&calls)
    ))
}

/// A did-you-mean for the `list` function `name`, the bare name, given a string where it
/// takes a list, naming the `str` function of that name as a file with std imports `std`
/// writes it, and the import to add where the file lacks `std:str`:
/// `list.contains("abc", "b")` is `str.contains()`. `None` where `str` has no function
/// `name`, as for `reverse`.
pub(crate) fn str_twin_hint(name: &str, std: &StdBindings) -> Option<String> {
    stdlib::lookup(Some("str"), name)?;
    let call = format!("did you mean \"{}.{name}()\"?", std.namespace_name("str"));
    Some(if std.imports("std:str") {
        call
    } else {
        format!("{call} add import \"std:str\" at the top of the file")
    })
}

/// The error at `span` for a type written `written` that no package declares (§5.1), with
/// `hint`: what any unknown type gets, and what a word the parser recognises as meaning a
/// type gets with the hint that writes that type.
pub(crate) fn unknown_type(span: Span, written: &str, hint: String) -> Diagnostic {
    Diagnostic::error(span, format!("unknown type \"{written}\"")).hint(hint)
}

/// The error at `span` for a bare `sleep` that names nothing (§14.8): the unknown name it is,
/// whose hint writes the call to `time.sleep` as a file with std imports `std` writes it:
/// `args` is the call's argument list as written, or `(d)` for a read that is no call.
fn sleep_moved(span: Span, args: &str, std: &StdBindings) -> Diagnostic {
    let args = match args.trim_start() {
        args if args.contains('\n') => "(…)".to_owned(),
        args => shortened(args),
    };
    let call = format!("{}.sleep{args}", std.namespace_name("time"));
    let hint = if std.imports("std:time") {
        format!("write {call}")
    } else {
        format!("write {call}, and add import \"std:time\" at the top of the file")
    };
    Diagnostic::error(span, "unknown name \"sleep\"").hint(hint)
}

/// `self` at `span` outside a service's own slots (§12.6): in a proc, or in a constant
/// or setting.
pub(crate) fn self_outside(span: Span, in_proc: bool) -> Diagnostic {
    let hint = if in_proc {
        "a proc takes the service as a parameter, such as s: afkd.Service, and the slot passes self"
    } else {
        "name the service instead"
    };
    Diagnostic::error(span, "self is valid only in a service's own slots").hint(hint)
}

/// §2.4's case-only duplicate, `name` at `span` against `other`, which `note` locates.
fn case_only(span: Span, name: &str, other: &str, note: String) -> Diagnostic {
    Diagnostic::error(
        span,
        format!("\"{name}\" and \"{other}\" differ only in case"),
    )
    .note(note)
    .hint("names are case-sensitive but must not differ only in case; rename one")
}

/// `expr`'s field chain: its root and each member with the span of what it is read
/// off, innermost first. A root that is not a field is `expr` itself, with no members.
pub(crate) fn flatten(expr: &Expr) -> (&Expr, Vec<(&Member, Span)>) {
    let mut members = Vec::new();
    let mut root = expr;
    while let ExprKind::Field { base, member } = &root.kind {
        members.push((member, base.span));
        root = base;
    }
    members.reverse();
    (root, members)
}

/// A name an expression reads at load: a constant it may force, and the first member of
/// the field chain it roots, which names a package's constant when it is a package.
pub(crate) struct Read<'e> {
    pub(crate) name: &'e str,
    pub(crate) span: Span,
    pub(crate) member: Option<&'e Member>,
}

/// Every name `expr` reads where the constant evaluator evaluates, in the order it
/// evaluates them, so the evaluator and the checker can force what a constant reads
/// before it, on a work stack, rather than one native frame per link of a chain. A
/// read it misses is still forced when the constant is evaluated, natively. A call's
/// arguments are read, for a member that carries values (§5.2); its callee is not, as
/// `env.get(…)` and an enum's member are the only ones a constant calls.
pub(crate) fn reads<'e>(expr: &'e Expr, out: &mut Vec<Read<'e>>) {
    match &expr.kind {
        ExprKind::Name(name) => out.push(Read {
            name,
            span: expr.span,
            member: None,
        }),
        ExprKind::Field { .. } => {
            let (root, members) = flatten(expr);
            match &root.kind {
                ExprKind::Name(name) => out.push(Read {
                    name,
                    span: root.span,
                    member: Some(members[0].0),
                }),
                _ => reads(root, out),
            }
        }
        ExprKind::Call { args, .. } => args.iter().for_each(|arg| reads(&arg.value, out)),
        ExprKind::Paren(inner) | ExprKind::Ask(inner) => reads(inner, out),
        ExprKind::Unary { operand, .. } => reads(operand, out),
        ExprKind::Binary { lhs, rhs, .. } => {
            reads(lhs, out);
            reads(rhs, out);
        }
        ExprKind::Index { base, index } => {
            reads(base, out);
            reads(index, out);
        }
        ExprKind::List(items) => items.iter().for_each(|item| reads(item, out)),
        ExprKind::Map(entries) => entries.iter().for_each(|e| reads(&e.value, out)),
        ExprKind::StructLit { fields, .. } => fields.iter().for_each(|f| reads(&f.value, out)),
        ExprKind::Str(lit) => {
            for part in &lit.parts {
                if let StrPart::Interp(expr) = part {
                    reads(expr, out);
                }
            }
        }
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Duration { .. }
        | ExprKind::Bool(_)
        | ExprKind::Nil
        | ExprKind::SelfRef
        | ExprKind::Shell(_)
        | ExprKind::Type(_)
        | ExprKind::Types(_)
        // Code, which the evaluator reports at load.
        | ExprKind::If(_)
        | ExprKind::Match(_)
        | ExprKind::With(_)
        | ExprKind::Jailed(_)
        | ExprKind::Parallel(_)
        | ExprKind::Proc(_)
        | ExprKind::Error => {}
    }
}

/// A member as a key: its name, or a copy index in decimal (§12.5).
pub(crate) fn member_key(member: &Member) -> String {
    match member {
        Member::Name(name) => name.name.clone(),
        Member::Copy { index, .. } => index.to_string(),
    }
}

pub(crate) fn member_span(member: &Member) -> Span {
    match member {
        Member::Name(name) => name.span,
        Member::Copy { span, .. } => *span,
    }
}

/// The manifest of the provider plugin `file` imports as `leaf`, read off `files`, each
/// file's imports, and `schemas`, the installed manifests (§16.3).
pub(crate) fn provider_schema<'o>(
    files: &BTreeMap<FileId, FileScope>,
    schemas: &'o dyn Schemas,
    file: FileId,
    leaf: &str,
) -> Option<&'o PluginSchema> {
    let plugin = files.get(&file)?.plugins.get(leaf)?;
    if plugin.shape != Some(PluginShape::Provider) {
        return None;
    }
    schemas.plugin(&plugin.install)
}

/// The type `<leaf>.<Name>`, `name` written in `file`, names among those `of` picks out of
/// the manifest of the provider plugin `file` imports as `<leaf>`: its [`structs`] or its
/// [`enums`] (§16.3).
pub(crate) fn provider_type<'o, T>(
    files: &BTreeMap<FileId, FileScope>,
    schemas: &'o dyn Schemas,
    file: FileId,
    name: &QName,
    of: for<'s> fn(&'s PluginSchema, &str) -> Option<&'s T>,
) -> Option<&'o T> {
    let [leaf, ty] = name.segments.as_slice() else {
        return None;
    };
    let schema = provider_schema(files, schemas, file, &leaf.name)?;
    of(schema, &ty.name)
}

/// A manifest's struct `name`, for [`provider_type`].
pub(crate) fn structs<'s>(schema: &'s PluginSchema, name: &str) -> Option<&'s StructSchema> {
    schema.structs.get(name)
}

/// A manifest's enum `name`, for [`provider_type`].
pub(crate) fn enums<'s>(schema: &'s PluginSchema, name: &str) -> Option<&'s EnumType> {
    schema.enums.get(name).map(Arc::as_ref)
}

#[cfg(test)]
mod test_file_tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;
    use crate::package::{load_from, LoadOptions, Tree};

    struct NoPlugins;

    impl Schemas for NoPlugins {
        fn plugin(&self, _: &str) -> Option<&PluginSchema> {
            None
        }

        fn has_skill(&self, _: &str) -> bool {
            true
        }

        fn agents(&self) -> &'static [AgentDecl] {
            crate::agent::fixture()
        }
    }

    #[test]
    fn a_main_a_test_file_declares_enters_no_table() {
        // The loader refuses it, and the resolver declares nowhere what a test file may not
        // declare, so no `main` stands for a file that is no script's (§3.7, §3.8).
        let files: BTreeMap<String, String> = [
            ("daemon.afk", "\n"),
            (
                "main_test.afk",
                "main :: proc() {\n}\n\nhelp :: proc() {\n}\n",
            ),
        ]
        .into_iter()
        .map(|(path, text)| (path.to_owned(), text.to_owned()))
        .collect();
        let program = load_from(
            Tree::Memory(&files),
            Path::new("daemon.afk"),
            &LoadOptions {
                installed: &[],
                by_hand: false,
                agents: crate::agent::fixture(),
                tests: Tests::Check,
            },
        );
        let hostname = || "build-01".to_owned();
        let mut opts = ResolveOptions::new(&[], &NoPlugins, &hostname);
        opts.tests = Tests::Check;
        let resolved = resolve(&program, &opts);
        assert!(resolved.mains.is_empty());
        let names: Vec<&str> = resolved.packages[MAIN]
            .names
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(names, ["help"]);
    }
}

#[cfg(test)]
mod written_name_tests {
    use super::{is_inline_proc, is_main_identity, main_identity, written_name, written_owner};

    #[test]
    fn a_local_keeps_only_its_own_name() {
        assert_eq!(written_name("add::ag"), "ag");
        assert_eq!(written_name("a::b::c"), "c");
        assert_eq!(written_name("ship::on_run::critic"), "critic");
        assert_eq!(written_name("staging::on_done"), "on_done");
        assert_eq!(written_name("main~b::critic"), "critic");
    }

    #[test]
    fn a_files_main_is_named_by_its_file() {
        let named = [
            ("a", "main~a"),
            ("deploy.v2", "main~deploy~2Ev2"),
            ("x.7", "main~x~2E7"),
            ("a.b", "main~a~2Eb"),
            ("a~b", "main~a~7Eb"),
            ("a::b", "main~a~3A~3Ab"),
            ("看板-1_x", "main~看板-1_x"),
        ];
        for (stem, identity) in named {
            assert_eq!(main_identity(stem), identity);
            assert!(!identity.contains(['.', ':', '#', '/']), "{identity}");
            assert!(is_main_identity(identity), "{identity}");
        }
        assert_eq!(crate::model::instance_split("main~x~2E7"), None);
        assert!(!is_main_identity("main~a::critic"));
        assert!(!is_main_identity("main::critic"));
        assert!(!is_main_identity("main~"));
        assert!(!is_main_identity("main"));
        assert!(!is_main_identity("maine~a"));
    }

    #[test]
    fn a_files_main_is_written_main() {
        assert_eq!(written_name("main~a"), "main");
        assert_eq!(written_name("main~sub~20dir"), "main");
    }

    #[test]
    fn a_proc_written_in_a_files_main_is_held_by_main() {
        assert_eq!(written_name("main~daemon::proc@3"), "main::proc@3");
        assert_eq!(written_name("main~deploy~2Ev2::proc@3#2"), "main::proc@3");
        // A nested holder is the nearest one, as everywhere.
        assert_eq!(written_name("main~a::helper::proc@4"), "helper::proc@4");
        assert_eq!(written_name("main~a::proc@3::proc@5"), "proc@3::proc@5");
    }

    #[test]
    fn a_files_main_is_written_main_as_an_owner_and_the_rest_stays() {
        assert_eq!(written_owner("main~deploy~2Ev2"), "main");
        assert_eq!(written_owner("main~deploy~2Ev2::helper"), "main::helper");
        assert_eq!(written_owner("main~a::critic"), "main::critic");
        assert_eq!(
            written_owner("ship::on_run::critic"),
            "ship::on_run::critic"
        );
        assert_eq!(written_owner("ship::on_run"), "ship::on_run");
        assert_eq!(written_owner("shared.review"), "shared.review");
        assert_eq!(written_owner("main"), "main");
    }

    #[test]
    fn a_package_prefix_and_a_type_suffix_stay() {
        assert_eq!(written_name("shared.reviewer"), "shared.reviewer");
        assert_eq!(written_name("lib.tidy[int]"), "lib.tidy[int]");
        assert_eq!(written_name("main"), "main");
    }

    #[test]
    fn a_proc_written_inline_keeps_what_holds_it() {
        assert_eq!(written_name("review::proc@12"), "review::proc@12");
        assert_eq!(written_name("review::proc@12#2"), "review::proc@12");
        assert_eq!(
            written_name("develop::on_start::proc@4"),
            "on_start::proc@4"
        );
        assert_eq!(
            written_name("shared.review::proc@7"),
            "shared.review::proc@7"
        );
        // One holding another, and a holder that is a local proc, keep the nearest holder.
        assert_eq!(written_name("review::proc@12::proc@14"), "proc@12::proc@14");
        assert_eq!(written_name("add::helper::proc@3"), "helper::proc@3");
        // A name that only looks like one is a name.
        assert_eq!(written_name("review::proc@x"), "proc@x");
        assert_eq!(written_name("proc@12"), "proc@12");
    }

    #[test]
    fn only_an_identity_ending_in_proc_at_a_line_is_inline() {
        assert!(is_inline_proc("review::proc@12"));
        assert!(is_inline_proc("review::proc@12#3"));
        assert!(!is_inline_proc("review"));
        assert!(!is_inline_proc("proc@12"));
        assert!(!is_inline_proc("review::proc@"));
        assert!(!is_inline_proc("review::proc@12::helper"));
    }
}
