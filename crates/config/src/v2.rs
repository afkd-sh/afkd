//! Loading a config language v2 tree (ADR-0083, lang-v2 §21.3) into what the v1 loader
//! produces: the one [`LoadOutcome`] every surface already renders, so the app needs a
//! language switch at its one load seam and nothing downstream of it.
//!
//! [`is_v2_source`] is the switch: an entry file whose first line that is not blank or a
//! comment opens `package` is v2. [`load_v2`] runs `afkd_lang`'s pipeline over it (load,
//! resolve, check, then build) and [`lower`](crate::lower()) over the result, turning each
//! diagnostic into a [`Finding`] or [`ConfigWarning`] that carries its §18.1 rendering,
//! since the source text it is rendered against is gone once the load returns.
//! [`load_top`] reads the client's `top.conf` (§17.2).
//!
//! Decisions the spec leaves to this seam:
//! - **Every error, one pass.** Load, resolve and check each report what they find, and
//!   all of it comes back together, ordered by file and position; `build` and the
//!   lowering run only over a program that checked clean, so a model that cannot hold a
//!   construct is reported only once nothing else is wrong. The scan never stops early.
//! - **A lowering error renders in §18.1 shape too.** It knows its file and line, not a
//!   column, so it points at that line's first non-blank character.

use std::path::{Path, PathBuf};

use afkd_lang::{
    CheckOptions, Diagnostic, FileDiagnostic, FileId, InstalledPlugin, LoadOptions, Program,
    ResolveOptions, Schemas, Severity, SourceFile, Span,
};

use crate::error::ConfigError;
use crate::keymap::Keymap;
use crate::lower::{lower, lower_top, LowerError};
use crate::model::TopSetting;
use crate::report::{Finding, LoadOutcome};
use crate::warning::ConfigWarning;

/// Whether `text`, an entry file's contents, is config language v2 (lang-v2 §21.3): its
/// first line that is not blank, a `//` or `#` comment (a `#!` line included) or inside
/// a `/* … */` block comment starts with the word `package`.
pub fn is_v2_source(text: &str) -> bool {
    let mut depth = 0usize;
    for line in text.lines() {
        let mut rest = line.trim();
        loop {
            if depth > 0 {
                let open = rest.find("/*");
                let close = rest.find("*/");
                match (open, close) {
                    (Some(o), Some(c)) if o < c => {
                        depth += 1;
                        rest = &rest[o + 2..];
                    }
                    (_, Some(c)) => {
                        depth -= 1;
                        rest = rest[c + 2..].trim_start();
                    }
                    (Some(o), None) => {
                        depth += 1;
                        rest = &rest[o + 2..];
                    }
                    (None, None) => rest = "",
                }
                if rest.is_empty() {
                    break;
                }
            } else if let Some(after) = rest.strip_prefix("/*") {
                depth = 1;
                rest = after;
            } else {
                break;
            }
        }
        if rest.is_empty() || rest.starts_with("//") || rest.starts_with('#') {
            continue;
        }
        return rest
            .strip_prefix("package")
            .is_some_and(|after| after.is_empty() || after.starts_with(char::is_whitespace));
    }
    false
}

/// What [`load_v2`] needs besides the entry file.
pub struct V2Options<'a> {
    /// The installed plugins, for plugin imports.
    pub installed: &'a [InstalledPlugin],
    /// The plugins' schemas and the skills that resolve.
    pub schemas: &'a dyn Schemas,
    /// The environment `env.NAME` reads.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// The default runs directory, which the scan skips when it lies under the root.
    pub runs_dir: Option<&'a Path>,
}

/// Loads the v2 tree whose entry file is `entry` into the collecting load's outcome: the
/// lowered config when nothing is wrong, and every error and warning as a [`Finding`] or
/// [`ConfigWarning`] rendered in the §18.1 shape. `files` lists the loaded packages' files,
/// `main`'s first (the entry file leading), then the other packages by name; a v2 tree has
/// no includes, and the scan never stops early.
pub fn load_v2(entry: &Path, opts: &V2Options) -> LoadOutcome {
    let load = LoadOptions {
        installed: opts.installed,
        runs_dir: opts.runs_dir,
    };
    let program = afkd_lang::load(entry, &load);
    let resolve = ResolveOptions {
        installed: opts.installed,
        env: opts.env,
    };
    let resolved = afkd_lang::resolve(&program, &resolve);
    let check = CheckOptions {
        installed: opts.installed,
        schemas: opts.schemas,
        env: opts.env,
    };
    let checked = afkd_lang::check(&program, &resolved, &check);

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
        ..LoadOutcome::default()
    };
    if !errors.is_empty() {
        outcome.errors = errors.iter().map(|d| paths.error(d)).collect();
        return outcome;
    }
    match afkd_lang::build(&program, &resolved, &checked, &check) {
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

/// The client settings `top.conf` holds (§17.2), lowered as a v1 config's `top`/`keys`.
#[derive(Debug, Default)]
pub struct TopConf {
    /// `endpoint`, `password` and `color`, as a v1 `top { … }` block; `None` when the file
    /// writes none of them.
    pub top: Option<TopSetting>,
    /// The default keymap with the file's `keys` merged onto it.
    pub keymap: Keymap,
    /// The §18.1 headline of the fault that set a bad `color` aside, when one did: the
    /// file is read without it, and the caller prints this one line.
    pub color_fault: Option<String>,
}

/// Reads `top.conf` at `path` (§17.2), reading `env.NAME` from `env`. No file is the
/// defaults. A bad `color` alone is set aside ([`TopConf::color_fault`]); any other fault
/// is `Err` with every finding, so the caller falls back to the defaults for the whole
/// file, as a v1 config that does not load does.
pub fn load_top(
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<TopConf, Vec<Finding>> {
    let Some(file) = afkd_lang::load_settings(path, &path.display().to_string()) else {
        return Ok(TopConf::default());
    };
    let read = afkd_lang::top_settings(&file, env).map_err(|diagnostics| {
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

    /// The loaded packages' files: `main`'s first, the entry file leading, then the other
    /// packages by name.
    fn files(&self) -> Vec<PathBuf> {
        let packages = &self.program.packages;
        let main = packages.get("main").into_iter();
        let others = packages
            .iter()
            .filter(|(name, _)| *name != "main")
            .map(|(_, package)| package);
        main.chain(others)
            .flat_map(|package| package.files.iter().map(|file| self.path(file.id)))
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
    fn the_switch_reads_the_first_line_that_is_not_a_comment() {
        let v2 = [
            "package main\n",
            "package main",
            "package\tmain\n",
            "\n\n   package main\n",
            "#!/usr/bin/env afkd\npackage main\n",
            "// the daemon's config\n//\npackage main\n",
            // A `#` line counts as a comment, so a v1 header above `package` still
            // routes to v2.
            "# comment\npackage main\n",
            "/* one\n   two */\npackage main\n",
            "/* outer /* inner */ still outer\n */ package main\n",
            "/* a */ /* b */\npackage main\n",
            "/* 日本 ✓ */package main\n",
        ];
        for src in v2 {
            assert!(is_v2_source(src), "v2: {src:?}");
        }
        let v1 = [
            "",
            "\n  \n",
            "packaged main\n",
            "packages\n",
            "# afkd.conf\nservice x { trigger interval { every 1h } }\n",
            "/* package main */\nservice x { }\n",
            "/* never closed\npackage main\n",
            "service x { }\npackage main\n",
        ];
        for src in v1 {
            assert!(!is_v2_source(src), "v1: {src:?}");
        }
    }

    #[test]
    fn a_lowering_error_points_at_its_lines_first_character() {
        let source = SourceFile::new(
            "tools/tools.conf",
            "package tools\n\n  beat :: service(interval) {\r\n",
        );
        let error = LowerError {
            file: PathBuf::from("/cfg/tools/tools.conf"),
            line: 3,
            message: "trigger hook `on_merged` has no moment afkd runs; afkd runs on_claim, on_done, on_park and on_fail (lang-v2 §13.8)".into(),
        };
        assert_eq!(
            line_diagnostic(&error, &source).render(&source),
            "tools/tools.conf:3:3: error: trigger hook `on_merged` has no moment afkd runs; afkd runs on_claim, on_done, on_park and on_fail (lang-v2 §13.8)\n  beat :: service(interval) {\n  ^^^^^^^^^^^^^^^^^^^^^^^^^^^\n"
        );
    }
}
