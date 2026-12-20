//! Loading a config tree into the one [`LoadOutcome`] every surface renders.
//! [`load_config`] runs the pipeline over the entry file and lowers the result, every finding
//! carrying its §16.2 rendering, since the source text is gone once the load returns.
//! Load, resolve and check report together; build and lowering run only over a clean
//! program, so a construct the model cannot hold is reported only once nothing else is
//! wrong.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::consts::Zone;
use crate::error::ConfigError;
use crate::lower::{lower, LowerError};
use crate::model::Config;
use crate::pkgdoc::{config_packages, PackageDoc};
use crate::report::{
    Finding, ImportEdge, LintFinding, LoadOutcome, TestFailure, TestOutcome, WantEdit,
};
use crate::schema::{secrets_in, Secrets};
use crate::{
    CheckOptions, Diagnostic, Evaluation, FileDiagnostic, FileId, InstalledPlugin, LoadOptions,
    LoadedFile, Program, ResolveOptions, Resolved, Schemas, Severity, SourceFile, Span, Tests,
    Tree,
};

/// The extension every config file ends in (reference §1.1).
const AFK_EXT: &str = "afk";

/// What [`load_config`] needs besides the entry file.
pub struct ConfigOptions<'a> {
    /// The installed plugins, for plugin imports.
    pub installed: &'a [InstalledPlugin],
    /// The plugins' schemas and the skills that resolve.
    pub schemas: &'a dyn Schemas,
    /// The environment `env.get(name)` reads.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The name of the machine that loads the config, which `os.hostname()` gives a proc a
    /// constant calls at load (§5.2).
    pub hostname: &'a dyn Fn() -> String,
    /// The daemon's zone, which the `time` calculators a constant calls at load read (§14.8);
    /// `None` where there is none.
    pub zone: Option<&'a dyn Zone>,
    /// The entry file is run by hand (`afkd FILE`): a `main` proc makes it a script even
    /// beside services (§3.7). Every daemon-side load leaves it false.
    pub by_hand: bool,
    /// What the load does with `_test.afk` files and test blocks (§3.8): every load but
    /// `afk lint`'s and `afk test`'s skips them.
    pub tests: Tests<'a>,
}

impl std::fmt::Debug for ConfigOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigOptions")
            .field("installed", &self.installed)
            .field("by_hand", &self.by_hand)
            .field("tests", &self.tests)
            .finish_non_exhaustive()
    }
}

/// Loads the config tree whose entry file is `entry` into the collecting load's outcome: the
/// lowered config when nothing is wrong, and every error and warning as a [`Finding`] or
/// [`LintFinding`] rendered in the §18.1 shape. `files` lists the loaded packages' files,
/// `main`'s first (the entry file leading), then the other packages by name, and `imports`
/// every plugin import those files write, errors or not.
///
/// Two pre-checks run before anything is read: an `entry` that is not a file is
/// [`ConfigError::ReadMainConfig`], and one not named `.afk` is
/// [`ConfigError::NotAfkFile`]. Either is the load's one finding, with `stopped_early`
/// set.
///
/// It reads the disk; [`load_config_from`] reads another [`Tree`].
///
/// ```
/// use afkd_lang::{load_config, AgentDecl, ConfigOptions, PluginSchema, Schemas, Tests};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// struct NoPlugins;
/// impl Schemas for NoPlugins {
///     fn plugin(&self, _: &str) -> Option<&PluginSchema> {
///         None
///     }
///     fn has_skill(&self, _: &str) -> bool {
///         true
///     }
///     fn agents(&self) -> &'static [AgentDecl] {
///         &[]
///     }
/// }
///
/// let dir = tempfile::tempdir()?;
/// let entry = dir.path().join("daemon.afk");
/// std::fs::write(&entry, r#"import "afkd"; import "svc:manual"
///
/// hello :: service(manual) {
///   on_run proc(run: afkd.Run) {
///     $ echo hello
///   }
/// }
/// "#)?;
/// let env = |_: &str| None;
/// let hostname = || "build-01".to_owned();
/// let opts = ConfigOptions {
///     installed: &[],
///     schemas: &NoPlugins,
///     env: &env,
///     hostname: &hostname,
///     zone: None,
///     by_hand: false,
///     tests: Tests::Skip,
/// };
/// let outcome = load_config(&entry, &opts);
/// assert!(outcome.errors.is_empty());
/// assert_eq!(outcome.config.map(|c| c.services.len()), Some(1));
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn load_config(entry: &Path, opts: &ConfigOptions<'_>) -> LoadOutcome {
    load_config_from(Tree::Disk, entry, opts)
}

/// Loads the config tree whose entry file is `entry` as [`load_config`] does, reading every file
/// and directory from `files`. A [`Tree::Memory`] load reads nothing of the config from the
/// disk: its entry is a key of the map, such as `daemon.afk`, and its packages are the map's
/// directories. An installed conf pack whose directory is absolute is read from the disk.
#[must_use]
pub fn load_config_from(files: Tree<'_>, entry: &Path, opts: &ConfigOptions<'_>) -> LoadOutcome {
    let refusal = if !files.is_file(entry) {
        Some(ConfigError::ReadMainConfig {
            path: entry.to_path_buf(),
        })
    } else if entry.extension() != Some(OsStr::new(AFK_EXT)) {
        Some(ConfigError::NotAfkFile {
            path: entry.to_path_buf(),
        })
    } else {
        None
    };
    if let Some(error) = refusal {
        return LoadOutcome {
            errors: vec![Finding {
                file: entry.to_path_buf(),
                error,
            }],
            stopped_early: true,
            ..LoadOutcome::default()
        };
    }
    let (load, resolve, check) = stages(opts);
    let program = crate::load_from(files, entry, &load);
    let resolved = crate::resolve(&program, &resolve);
    let checked = crate::check(&program, &resolved, &check);

    let mut diagnostics: Vec<&FileDiagnostic> = program
        .diagnostics
        .iter()
        .chain(&resolved.diagnostics)
        .chain(&checked.diagnostics)
        .collect();
    diagnostics.sort_by_key(|d| (d.file, d.diagnostic.span.start));
    let (errors, warnings): (Vec<_>, Vec<_>) = diagnostics
        .into_iter()
        .partition(|d| d.diagnostic.severity == Severity::Error);
    let paths = Paths {
        entry,
        program: &program,
    };
    // An unused import is the checker's too, like `unused-value`; a declaration nothing names
    // and a `return` `afk fmt` takes out are lint's alone. Only a config that loads names
    // everything.
    let unused = if errors.is_empty() {
        let mut found = crate::unused_findings(&program, &resolved);
        found.extend(crate::needless_return_findings(&program));
        crate::package::settle(&mut found);
        found
    } else {
        Vec::new()
    };
    let mut outcome = LoadOutcome {
        lints: warnings
            .iter()
            .copied()
            .chain(&unused)
            .filter_map(|d| paths.lint(d))
            .collect(),
        files: paths.files(),
        imports: paths.imports(),
        ..LoadOutcome::default()
    };
    if !errors.is_empty() {
        outcome.errors = errors.iter().map(|d| paths.error(d)).collect();
        return outcome;
    }
    match crate::build(&program, &resolved, &checked, &check) {
        Ok(ir) => match lower(&ir) {
            Ok(mut config) => {
                paths.name_definitions(&mut config);
                config.plugin_imports = outcome
                    .imports
                    .iter()
                    .map(|edge| edge.plugin.clone())
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                outcome.config = Some(config);
            }
            Err(errors) => {
                outcome.errors = errors.iter().map(|e| paths.lower_error(e)).collect();
            }
        },
        Err(errors) => {
            outcome.errors = errors.iter().map(|d| paths.error(d)).collect();
        }
    }
    if outcome.errors.is_empty() {
        outcome.tests = paths.tests(&resolved);
        outcome.wants = paths.wants(&resolved);
    }
    outcome
}

/// The options of the load, resolve and check stages every load of a config runs, for `opts`.
fn stages<'a>(opts: &ConfigOptions<'a>) -> (LoadOptions<'a>, ResolveOptions<'a>, CheckOptions<'a>) {
    let load = LoadOptions {
        installed: opts.installed,
        by_hand: opts.by_hand,
        agents: opts.schemas.agents(),
        tests: opts.tests,
    };
    let resolve = ResolveOptions {
        installed: opts.installed,
        schemas: opts.schemas,
        env: opts.env,
        hostname: opts.hostname,
        zone: opts.zone,
        evaluation: Evaluation::Load,
        tests: opts.tests,
    };
    let check = CheckOptions {
        installed: opts.installed,
        schemas: opts.schemas,
        env: opts.env,
        evaluation: Evaluation::Load,
    };
    (load, resolve, check)
}

/// What `afk doc` shows of the config whose entry file is `entry`, read from `files`: each
/// package's declarations, `main` first, with the types and values the checker and the resolver
/// found. It loads, resolves and checks as [`load_config_from`] does and keeps what a config with
/// errors still names. `None` for an `entry` that is not a `.afk` file.
#[must_use]
pub fn load_docs_from(
    files: Tree<'_>,
    entry: &Path,
    opts: &ConfigOptions<'_>,
) -> Option<Vec<PackageDoc>> {
    if !files.is_file(entry) || entry.extension() != Some(OsStr::new(AFK_EXT)) {
        return None;
    }
    let (load, resolve, check) = stages(opts);
    let program = crate::load_from(files, entry, &load);
    let resolved = crate::resolve(&program, &resolve);
    let checked = crate::check_with_const_types(&program, &resolved, &check);
    // A secret field of a plugin struct shows as `***` in a constant's value (§13.3).
    let mut secrets = Secrets::new();
    for names in resolved.packages.values() {
        for declared in names.names.values() {
            if let Some(value) = &declared.value {
                secrets_in(value, opts.schemas, &mut secrets);
            }
        }
    }
    Some(config_packages(&program, &resolved, &checked, &secrets))
}

/// `diagnostic`, about `source`, as a [`ConfigError::Lang`].
fn rendered_error(diagnostic: &Diagnostic, source: &SourceFile) -> ConfigError {
    ConfigError::Lang {
        line: source.position(diagnostic.span.start).line,
        message: diagnostic.message.clone(),
        rendered: diagnostic.render(source),
        json: diagnostic.to_json(source),
    }
}

/// How a loaded program's files are named in findings: the entry file's directory joined
/// with each printed path, so one load spells every file the same way.
struct Paths<'a> {
    entry: &'a Path,
    program: &'a Program,
}

impl Paths<'_> {
    fn path(&self, id: FileId) -> PathBuf {
        let dir = self.entry.parent().unwrap_or(Path::new(""));
        dir.join(self.program.source(id).path())
    }

    fn error(&self, d: &FileDiagnostic) -> Finding {
        Finding {
            file: self.path(d.file),
            error: rendered_error(&d.diagnostic, self.program.source(d.file)),
        }
    }

    /// A warning as the finding of the rule it names, rendered with the rule's name leading
    /// its message. `None` for a diagnostic that names no rule, which no warning is.
    fn lint(&self, d: &FileDiagnostic) -> Option<LintFinding> {
        let source = self.program.source(d.file);
        let lint = d.diagnostic.lint?;
        let named = d.diagnostic.clone().named();
        Some(LintFinding {
            lint,
            file: self.path(d.file),
            rendered: named.render(source),
            json: named.to_json(source),
        })
    }

    /// A lowering error as a [`Finding`] rendered against its file, which the program
    /// read. Should its file somehow not be one of the program's, it is read again from
    /// disk.
    fn lower_error(&self, error: &LowerError) -> Finding {
        let (file, source) = if let Some(loaded) = self.read_from(&error.file) {
            (self.path(loaded.id), self.program.source(loaded.id).clone())
        } else {
            let text = std::fs::read_to_string(&error.file).unwrap_or_default();
            let shown = error.file.display().to_string();
            (error.file.clone(), SourceFile::new(shown, text))
        };
        Finding {
            file,
            error: rendered_error(&line_diagnostic(error, &source), &source),
        }
    }

    /// Names each agent's and service's file in `config` as a finding names it, so a
    /// diagnostic the wiring raises about one points where the load's own would.
    fn name_definitions(&self, config: &mut Config) {
        let agents = config.agents.iter_mut().map(|agent| &mut agent.file);
        let services = config.services.iter_mut().map(|service| &mut service.file);
        for file in agents.chain(services) {
            if let Some(loaded) = self.read_from(file) {
                *file = self.path(loaded.id);
            }
        }
    }

    /// The file the program read from `path`, if it read one.
    fn read_from(&self, path: &Path) -> Option<&LoadedFile> {
        self.program
            .packages
            .values()
            .flat_map(|package| &package.files)
            .find(|file| file.path == path)
    }

    /// How each test the load ran ended (§3.8), in the order they ran. A failure's file is
    /// named relative to the test's package directory when it is in it, as a test's own
    /// `commits_test.afk:12` is, and otherwise as the load's findings print it.
    fn tests(&self, resolved: &Resolved<'_>) -> Vec<TestOutcome> {
        let relative = |package: &str, id: FileId| {
            let own = self.program.packages.get(package)?;
            let loaded = self.program.loaded_files().find(|file| file.id == id)?;
            let inside = loaded.path.strip_prefix(&own.dir).ok()?;
            let parts: Vec<_> = inside
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect();
            Some(parts.join("/"))
        };
        resolved
            .tests
            .iter()
            .map(|ran| TestOutcome {
                package: ran.package.clone(),
                name: ran.name.clone(),
                failure: ran.failure.as_ref().map(|stop| {
                    let source = self.program.source(stop.file);
                    TestFailure {
                        reason: stop.reason.clone(),
                        file: relative(&ran.package, stop.file)
                            .unwrap_or_else(|| source.path().to_owned()),
                        line: source.position(stop.span.start).line,
                    }
                }),
            })
            .collect()
    }

    /// What each `inspect` of the tests the load updated wrote that its `want` does not say
    /// (§3.8), in the order they ran, each in the file it is written in.
    fn wants(&self, resolved: &Resolved<'_>) -> Vec<WantEdit> {
        resolved
            .snapshots
            .iter()
            .map(|snapshot| WantEdit {
                file: self.path(snapshot.file),
                call: snapshot.call,
                want: snapshot.want,
                text: snapshot.text.clone(),
            })
            .collect()
    }

    /// The loaded packages' files, in [`Program::loaded_files`]'s order.
    fn files(&self) -> Vec<PathBuf> {
        self.program
            .loaded_files()
            .map(|file| self.path(file.id))
            .collect()
    }

    /// Every plugin import the loaded files write, in [`Program::loaded_files`]'s order and then
    /// source order, each at the file and line it is written on.
    fn imports(&self) -> Vec<ImportEdge> {
        self.program
            .loaded_files()
            .flat_map(|file| {
                let source = self.program.source(file.id);
                file.imports.plugins.iter().map(move |import| ImportEdge {
                    file: self.path(file.id),
                    line: source.position(import.span.start).line,
                    plugin: import.name.clone(),
                })
            })
            .collect()
    }
}

/// `error` as a diagnostic spanning the text of its line in `source`.
fn line_diagnostic(error: &LowerError, source: &SourceFile) -> Diagnostic {
    let text = source.text();
    let start: usize = text
        .split_inclusive('\n')
        .take(error.line.saturating_sub(1))
        .map(str::len)
        .sum();
    let line = text[start..].split('\n').next().unwrap_or_default();
    let lead = line.len() - line.trim_start().len();
    let span = Span::new(start + lead, start + line.trim_end().len().max(lead));
    Diagnostic::error(span, error.message.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lowering_error_points_at_its_lines_first_character() {
        let source = SourceFile::new("tools/tools.afk", "\n\n  beat :: service(interval) {\r\n");
        let error = LowerError {
            file: PathBuf::from("/cfg/tools/tools.afk"),
            line: 3,
            message: "trigger hook `on_merged` has no moment the daemon runs; the daemon runs on_claim, on_done, on_park and on_fail (reference §11.9)".into(),
        };
        assert_eq!(
            line_diagnostic(&error, &source).render(&source),
            "tools/tools.afk:3:3: error: trigger hook `on_merged` has no moment the daemon runs; the daemon runs on_claim, on_done, on_park and on_fail (reference §11.9)\n  beat :: service(interval) {\n  ^^^^^^^^^^^^^^^^^^^^^^^^^^^\n"
        );
    }
}
