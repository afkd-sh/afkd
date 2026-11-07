//! Loading a v2 tree (lang-v2 §21.3) into the one [`LoadOutcome`] every surface renders.
//! [`load_v2`] runs the pipeline over the entry file and lowers the result, every finding
//! carrying its §18.1 rendering, since the source text is gone once the load returns.
//! Load, resolve and check report together; build and lowering run only over a clean
//! program, so a construct the model cannot hold is reported only once nothing else is
//! wrong. [`load_top`] reads the client's `top.afkd`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::keymap::Keymap;
use crate::lower::{lower, lower_top, LowerError};
use crate::model::{Config, TopSetting};
use crate::report::{Finding, ImportEdge, LintFinding, LoadOutcome};
use crate::warning::ConfigWarning;
use crate::{
    CheckOptions, Diagnostic, FileDiagnostic, FileId, InstalledPlugin, LoadOptions, LoadedFile,
    Program, ResolveOptions, Schemas, Severity, SourceFile, Span,
};

/// The extension every config file ends in (lang-v2 §2.1).
const AFKD_EXT: &str = "afkd";

/// What [`load_v2`] needs besides the entry file.
pub struct V2Options<'a> {
    /// The installed plugins, for plugin imports.
    pub installed: &'a [InstalledPlugin],
    /// The plugins' schemas and the skills that resolve.
    pub schemas: &'a dyn Schemas,
    /// The environment `env.get(name)` reads.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The name of the machine that loads the config, which `os.hostname()` gives a proc a
    /// constant calls at load (§5.2).
    pub hostname: &'a dyn Fn() -> String,
    /// The entry file is run by hand (`afkd FILE`): a `main` proc makes it a script even
    /// beside services (§3.7). Every daemon-side load leaves it false.
    pub by_hand: bool,
}

impl std::fmt::Debug for V2Options<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("V2Options")
            .field("installed", &self.installed)
            .field("by_hand", &self.by_hand)
            .finish_non_exhaustive()
    }
}

/// Loads the v2 tree whose entry file is `entry` into the collecting load's outcome: the
/// lowered config when nothing is wrong, and every error and warning as a [`Finding`] or
/// [`LintFinding`] rendered in the §18.1 shape. `files` lists the loaded packages' files,
/// `main`'s first (the entry file leading), then the other packages by name, and `imports`
/// every plugin import those files write, errors or not.
///
/// Two pre-checks run before anything is read: an `entry` that is not a file is
/// [`ConfigError::ReadMainConfig`], and one not named `.afkd` is
/// [`ConfigError::NotAfkdFile`]. Either is the load's one finding, with `stopped_early`
/// set.
///
/// ```
/// use afkd_lang::{load_v2, PluginSchema, Schemas, V2Options};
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
/// }
///
/// let dir = tempfile::tempdir()?;
/// let entry = dir.path().join("daemon.afkd");
/// std::fs::write(&entry, r#"import "afkd"; import "service:manual"
///
/// hello :: service(manual) {
///   on_run proc(run: afkd.Run) {
///     $ echo hello
///   }
/// }
/// "#)?;
/// let env = |_: &str| None;
/// let hostname = || "build-01".to_owned();
/// let opts = V2Options {
///     installed: &[],
///     schemas: &NoPlugins,
///     env: &env,
///     hostname: &hostname,
///     by_hand: false,
/// };
/// let outcome = load_v2(&entry, &opts);
/// assert!(outcome.errors.is_empty());
/// assert_eq!(outcome.config.map(|c| c.services.len()), Some(1));
/// # Ok(())
/// # }
/// ```
#[must_use]
pub fn load_v2(entry: &Path, opts: &V2Options<'_>) -> LoadOutcome {
    let refusal = if !entry.is_file() {
        Some(ConfigError::ReadMainConfig {
            path: entry.to_path_buf(),
        })
    } else if entry.extension() != Some(OsStr::new(AFKD_EXT)) {
        Some(ConfigError::NotAfkdFile {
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
    let load = LoadOptions {
        installed: opts.installed,
        by_hand: opts.by_hand,
    };
    let program = crate::load(entry, &load);
    let resolve = ResolveOptions {
        installed: opts.installed,
        env: opts.env,
        hostname: opts.hostname,
    };
    let resolved = crate::resolve(&program, &resolve);
    let check = CheckOptions {
        installed: opts.installed,
        schemas: opts.schemas,
        env: opts.env,
    };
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
    let mut outcome = LoadOutcome {
        lints: warnings.iter().filter_map(|d| paths.lint(d)).collect(),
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
    outcome
}

/// The client settings `top.afkd` holds (§17.2), lowered onto the model's
/// [`TopSetting`] and [`Keymap`].
#[derive(Debug, Default)]
pub struct TopConf {
    /// `endpoint`, `password` and `color`, as the settings of a [`TopSetting`]; `None` when
    /// the file writes none of them.
    pub top: Option<TopSetting>,
    /// The default keymap with the file's `keys` merged onto it.
    pub keymap: Keymap,
    /// The §18.1 headline of the fault that set a bad `color` aside, when one did: the
    /// file is read without it, and the caller prints this one line.
    pub color_fault: Option<String>,
    /// Each key a `keys` binding took from another action, in the file's order: `afkd lint`'s
    /// `key-steal` findings, which no other reader prints.
    pub steals: Vec<ConfigWarning>,
}

/// Reads `top.afkd` at `path` (§17.2), reading `env.get(name)` from `env`. No file is the
/// defaults. A bad `color` alone is set aside ([`TopConf::color_fault`]); any other fault
/// is `Err` with every finding, so the caller falls back to the defaults for the whole
/// file.
///
/// # Errors
///
/// Returns every [`Finding`] of the file when it holds a fault other than a bad `color`.
pub fn load_top(
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<TopConf, Vec<Finding>> {
    let Some(file) = crate::load_settings(path, &path.display().to_string()) else {
        return Ok(TopConf::default());
    };
    let read = crate::top_settings(&file, env).map_err(|diagnostics| {
        diagnostics
            .iter()
            .map(|d| Finding {
                file: path.to_path_buf(),
                error: rendered_error(d, &file.source),
            })
            .collect::<Vec<_>>()
    })?;
    let (top, keymap, steals) = lower_top(&read.settings, path).map_err(|faults| {
        faults
            .lower
            .iter()
            .map(|e| Finding {
                file: path.to_path_buf(),
                error: rendered_error(&line_diagnostic(e, &file.source), &file.source),
            })
            .chain(faults.keys)
            .collect::<Vec<_>>()
    })?;
    Ok(TopConf {
        top,
        keymap,
        color_fault: read
            .color_fault
            .map(|d| crate::error::headline(&d.render(&file.source)).to_owned()),
        steals,
    })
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

    /// The loaded files: `main`'s first, the entry file leading, then the other packages'
    /// by package name.
    fn loaded(&self) -> impl Iterator<Item = &LoadedFile> {
        let packages = &self.program.packages;
        let main = packages.get("main").into_iter();
        let others = packages
            .iter()
            .filter(|(name, _)| *name != "main")
            .map(|(_, package)| package);
        main.chain(others).flat_map(|package| &package.files)
    }

    /// The loaded packages' files, in [`Self::loaded`]'s order.
    fn files(&self) -> Vec<PathBuf> {
        self.loaded().map(|file| self.path(file.id)).collect()
    }

    /// Every plugin import the loaded files write, in [`Self::loaded`]'s order and then
    /// source order, each at the file and line it is written on.
    fn imports(&self) -> Vec<ImportEdge> {
        self.loaded()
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
        let source = SourceFile::new("tools/tools.afkd", "\n\n  beat :: service(interval) {\r\n");
        let error = LowerError {
            file: PathBuf::from("/cfg/tools/tools.afkd"),
            line: 3,
            message: "trigger hook `on_merged` has no moment afkd runs; afkd runs on_claim, on_done, on_park and on_fail (lang-v2 §13.8)".into(),
        };
        assert_eq!(
            line_diagnostic(&error, &source).render(&source),
            "tools/tools.afkd:3:3: error: trigger hook `on_merged` has no moment afkd runs; afkd runs on_claim, on_done, on_park and on_fail (lang-v2 §13.8)\n  beat :: service(interval) {\n  ^^^^^^^^^^^^^^^^^^^^^^^^^^^\n"
        );
    }
}
