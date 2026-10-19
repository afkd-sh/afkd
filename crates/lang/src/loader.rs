//! Loading a config language v2 tree (ADR-0083, lang-v2 §21.3) into the one
//! [`LoadOutcome`] every surface renders.
//!
//! [`load_v2`] runs the language's pipeline over the entry file (load, resolve, check,
//! then build) and [`lower`](crate::lower()) over the result, turning each diagnostic into
//! a [`Finding`] or [`ConfigWarning`] that carries its §18.1 rendering, since the source
//! text it is rendered against is gone once the load returns. [`load_top`] reads the
//! client's `top.afkd` (§17.2).
//!
//! Decisions the spec leaves to this seam:
//! - **Every error, one pass.** Load, resolve and check each report what they find, and
//!   all of it comes back together, ordered by file and position; `build` and the
//!   lowering run only over a program that checked clean, so a model that cannot hold a
//!   construct is reported only once nothing else is wrong. Past the entry pre-checks the
//!   load never stops early: a missing entry or one not named `.afkd` is the one finding,
//!   with `stopped_early` set. Findings stay complete here; only the printed card caps how
//!   many it shows per file.
//! - **A lowering error renders in §18.1 shape too.** It knows its file and line, not a
//!   column, so it points at that line's first non-blank character.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::keymap::Keymap;
use crate::lower::{lower, lower_top, LowerError};
use crate::model::TopSetting;
use crate::report::{Finding, ImportEdge, LoadOutcome};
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
}

/// Loads the v2 tree whose entry file is `entry` into the collecting load's outcome: the
/// lowered config when nothing is wrong, and every error and warning as a [`Finding`] or
/// [`ConfigWarning`] rendered in the §18.1 shape. `files` lists the loaded packages' files,
/// `main`'s first (the entry file leading), then the other packages by name, and `imports`
/// every plugin import those files write, errors or not.
///
/// Two pre-checks run before anything is read. An `entry` that is not a file is
/// [`ConfigError::ReadMainConfig`], and one whose name does not end in `.afkd` (§2.1),
/// a v1 `afkd.conf` among them, is [`ConfigError::NotAfkdFile`]. Either is the load's one
/// finding, with `stopped_early` set and no files or imports.
///
/// ```
/// use afkd_lang::{load_v2, PluginSchema, Schemas, V2Options};
///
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
/// let dir = tempfile::tempdir().unwrap();
/// let entry = dir.path().join("daemon.afkd");
/// std::fs::write(&entry, r#"import "core"; import "core:manual"
///
/// hello :: service(manual) {
///   on_run(run: core.Run) {
///     $ echo hello
///   }
/// }
/// "#).unwrap();
/// let env = |_: &str| None;
/// let outcome = load_v2(&entry, &V2Options { installed: &[], schemas: &NoPlugins, env: &env });
/// assert!(outcome.errors.is_empty());
/// assert_eq!(outcome.config.unwrap().services.len(), 1);
/// ```
pub fn load_v2(entry: &Path, opts: &V2Options) -> LoadOutcome {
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
    };
    let program = crate::load(entry, &load);
    let resolve = ResolveOptions {
        installed: opts.installed,
        env: opts.env,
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
        warnings: warnings.iter().map(|d| paths.warning(d)).collect(),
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
            Ok(config) => outcome.config = Some(config),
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
}

/// Reads `top.afkd` at `path` (§17.2), reading `env.get(name)` from `env`. No file is the
/// defaults. A bad `color` alone is set aside ([`TopConf::color_fault`]); any other fault
/// is `Err` with every finding, so the caller falls back to the defaults for the whole
/// file.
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
    let (top, keymap) = lower_top(&read.settings, path).map_err(|faults| {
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
            .map(|d| crate::error::headline(&d.render(&file.source)).to_string()),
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
/// with the path its diagnostics print, so every file of one load is spelled the same way
/// — the entry file exactly as it was given, the rest beside it — and a card sorts and
/// counts them consistently.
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

    fn warning(&self, d: &FileDiagnostic) -> ConfigWarning {
        let source = self.program.source(d.file);
        ConfigWarning::Lang {
            file: self.path(d.file),
            line: source.position(d.diagnostic.span.start).line,
            message: d.diagnostic.message.clone(),
            rendered: d.diagnostic.render(source),
            json: d.diagnostic.to_json(source),
        }
    }

    /// A lowering error as a [`Finding`] rendered against its file, which the program
    /// read. Should its file somehow not be one of the program's, it is read again from
    /// disk.
    fn lower_error(&self, error: &LowerError) -> Finding {
        let loaded = self
            .program
            .packages
            .values()
            .flat_map(|package| &package.files)
            .find(|file| file.path == error.file);
        let (file, source) = match loaded {
            Some(loaded) => (self.path(loaded.id), self.program.source(loaded.id).clone()),
            None => {
                let text = std::fs::read_to_string(&error.file).unwrap_or_default();
                let shown = error.file.display().to_string();
                (error.file.clone(), SourceFile::new(shown, text))
            }
        };
        Finding {
            file,
            error: rendered_error(&line_diagnostic(error, &source), &source),
        }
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
