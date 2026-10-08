//! The `afkd fmt` command: rewrite `.afkd` files in the one canonical style
//! [`afkd_lang::format`] prints, in place, or — under `--check` — only say which would change.
//!
//! **Which printer a file gets is decided by its path alone.** A settings file is a
//! `top.afkd`, or a plugin's config file at `plugins/@scope/name.afkd` (§16.4); every other
//! file is a package file. There is deliberately no fallback that tries the other parser on a
//! syntax error: a package file with a typo that happens to parse as settings would be
//! "formatted" and its error hidden.
//!
//! **The walk.** A directory is walked recursively for `.afkd` files, skipping dot-named
//! entries, any directory named `plugins` (installed plugins are not the operator's source)
//! and any symlink to a directory, in name order so the listing is deterministic. Those rules
//! apply only to what the walk *finds*: a root the operator names is always used, and a file
//! they name is formatted whatever its extension.
//!
//! A file is written only when its text changes, with [`fs::write`] in place — rustfmt's
//! choice, which keeps the inode, the mode and any symlink. Every file is attempted even after
//! an earlier one faults, so one broken file never hides the state of the rest.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use afkd_lang::{FormatError, SourceFile};

/// The name stdin's diagnostics carry, and the line `fmt --check -` prints when it would change.
pub const STDIN_NAME: &str = "<stdin>";

/// Why one file was not formatted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmtFault {
    /// The file does not parse; each diagnostic already rendered in the §18.1 text shape.
    Syntax(Vec<String>),
    /// The file (or a directory on the way to it) could not be read or written.
    Io(String),
    /// The printed text failed the check named here — a printer bug, so nothing was written.
    Unsound(String),
}

impl fmt::Display for FmtFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FmtFault::Syntax(diagnostics) => {
                write!(f, "the file has {} syntax error(s)", diagnostics.len())
            }
            FmtFault::Io(message) => f.write_str(message),
            FmtFault::Unsound(check) => {
                write!(
                    f,
                    "the formatted text {check} (a printer bug); nothing written"
                )
            }
        }
    }
}

/// What happened to one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmtOutcome {
    /// It was already canonical; nothing was written.
    Unchanged,
    /// It was rewritten — or, under `--check`, would have been.
    Changed,
    /// It was left as it was, for this reason.
    Faulted(FmtFault),
}

/// One file `afkd fmt` visited, named as the operator will read it: the argument as typed, or
/// joined with the path the walk found under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FmtFile {
    /// The path as printed — also the `file` of every diagnostic about it.
    pub path: String,
    /// What happened to it.
    pub outcome: FmtOutcome,
}

/// Every file one `afkd fmt` visited, in the order it visited them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FmtReport {
    /// The files, arguments in order and each directory in walk order.
    pub files: Vec<FmtFile>,
}

impl FmtReport {
    /// Whether any file changed (or, under `--check`, would have).
    pub fn changed(&self) -> bool {
        self.files
            .iter()
            .any(|file| file.outcome == FmtOutcome::Changed)
    }

    /// Whether any file faulted.
    pub fn faulted(&self) -> bool {
        self.files
            .iter()
            .any(|file| matches!(file.outcome, FmtOutcome::Faulted(_)))
    }
}

/// `src`'s canonical text, through the settings printer when `settings` is set and the package
/// printer otherwise. A syntax error comes back with its diagnostics rendered against `name`.
pub fn format_text(name: &str, settings: bool, src: &str) -> Result<String, FmtFault> {
    let printed = match settings {
        true => afkd_lang::format_settings(src),
        false => afkd_lang::format(src),
    };
    printed.map_err(|err| match err {
        FormatError::Syntax(diagnostics) => {
            let file = SourceFile::new(name, src);
            FmtFault::Syntax(diagnostics.iter().map(|d| d.render(&file)).collect())
        }
        FormatError::Unsound(check) => FmtFault::Unsound(check),
    })
}

/// Format every file `args` names — a directory recursively, `.` when `args` is empty — writing
/// each one that changes unless `check` is set.
pub fn format_paths(args: &[String], check: bool) -> FmtReport {
    let mut targets = Vec::new();
    let mut report = FmtReport::default();
    if args.is_empty() {
        // The no-argument form prints paths relative to the cwd, without a `./` in front.
        walk(Path::new("."), Path::new(""), &mut targets, &mut report);
    }
    for arg in args {
        let path = Path::new(arg);
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => walk(path, path, &mut targets, &mut report),
            Ok(_) => targets.push((path.to_path_buf(), arg.clone())),
            Err(err) => report.files.push(FmtFile {
                path: arg.clone(),
                outcome: FmtOutcome::Faulted(FmtFault::Io(err.to_string())),
            }),
        }
    }
    for (path, shown) in targets {
        let outcome = format_file(&path, &shown, check);
        report.files.push(FmtFile {
            path: shown,
            outcome,
        });
    }
    report
}

/// Format one file, read from `path` and named `shown` in its diagnostics.
fn format_file(path: &Path, shown: &str, check: bool) -> FmtOutcome {
    let io = |err: std::io::Error| FmtOutcome::Faulted(FmtFault::Io(err.to_string()));
    let src = match fs::read_to_string(path) {
        Ok(src) => src,
        Err(err) => return io(err),
    };
    let out = match format_text(shown, is_settings_file(path), &src) {
        Ok(out) => out,
        Err(fault) => return FmtOutcome::Faulted(fault),
    };
    if out == src {
        return FmtOutcome::Unchanged;
    }
    if !check {
        if let Err(err) = fs::write(path, out) {
            return io(err);
        }
    }
    FmtOutcome::Changed
}

/// Whether `path` is a settings file (§16.4): a `top.afkd`, or a plugin's config file at
/// `plugins/@scope/name.afkd`. Judged on the absolute path, so a file named from inside its
/// scope directory (`afkd fmt web_ui.afkd` in `plugins/@examples/`) is still recognized.
fn is_settings_file(path: &Path) -> bool {
    fn name(path: Option<&Path>) -> Option<&str> {
        path.and_then(Path::file_name)
            .and_then(|name| name.to_str())
    }
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if name(Some(&path)) == Some("top.afkd") {
        return true;
    }
    let scope = path.parent();
    name(scope).is_some_and(|scope| scope.starts_with('@'))
        && name(scope.and_then(Path::parent)) == Some("plugins")
}

/// Collect the `.afkd` files under `dir` into `targets`, each paired with its name as shown —
/// `shown` joined with the path below `dir`. A directory that cannot be listed is a fault in
/// `report`, and the walk goes on without it.
fn walk(dir: &Path, shown: &Path, targets: &mut Vec<(PathBuf, String)>, report: &mut FmtReport) {
    let listed = fs::read_dir(dir).and_then(|entries| entries.collect::<Result<Vec<_>, _>>());
    let mut entries = match listed {
        Ok(entries) => entries,
        Err(err) => {
            report.files.push(FmtFile {
                path: shown_path(dir, shown),
                outcome: FmtOutcome::Faulted(FmtFault::Io(err.to_string())),
            });
            return;
        }
    };
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let (path, below) = (entry.path(), shown.join(name));
        // `DirEntry::file_type` does not follow a symlink, so a link is told apart here and
        // only ever kept when it leads to a file — never walked into.
        let is_dir = match entry.file_type() {
            Ok(kind) if kind.is_symlink() => match fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => continue,
                _ => false,
            },
            Ok(kind) => kind.is_dir(),
            Err(_) => false,
        };
        if is_dir {
            if name != "plugins" {
                walk(&path, &below, targets, report);
            }
        } else if name.ends_with(".afkd") {
            targets.push((path, below.display().to_string()));
        }
    }
}

/// How a walked directory is named in a fault: its display path, or `.` for the cwd itself.
fn shown_path(dir: &Path, shown: &Path) -> String {
    match shown.as_os_str().is_empty() {
        true => dir.display().to_string(),
        false => shown.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A package file the printer changes: a misaligned trailing comment and a wide glyph.
    const MESSY: &str = "A :: 1   // 夜間ビルド\nLONG_NAME :: \"媒体 ✓ ingest\" // ok\n";

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("has parent")).expect("mkdir");
        fs::write(path, body).expect("write");
    }

    fn shown(report: &FmtReport) -> Vec<&str> {
        report.files.iter().map(|f| f.path.as_str()).collect()
    }

    #[test]
    fn a_settings_file_is_told_by_its_path_alone() {
        assert!(is_settings_file(Path::new("/h/.config/afkd/top.afkd")));
        assert!(is_settings_file(Path::new("x/top.afkd")));
        assert!(is_settings_file(Path::new(
            "/h/plugins/@examples/web_ui.afkd"
        )));
        // A conf pack's files sit one level deeper, and are packages.
        assert!(!is_settings_file(Path::new(
            "/h/plugins/@local/notes/z.afkd"
        )));
        assert!(!is_settings_file(Path::new("/h/@scope/name.afkd")));
        assert!(!is_settings_file(Path::new("/h/plugins/scope/name.afkd")));
        assert!(!is_settings_file(Path::new("/h/daemon.afkd")));
        // A relative path is resolved against the cwd before its parents are read.
        assert!(is_settings_file(Path::new("plugins/@x/y.afkd")));
        assert!(!is_settings_file(Path::new("plugins/@x/pack/z.afkd")));
    }

    #[test]
    fn the_walk_is_name_ordered_and_skips_dot_names_plugins_and_dir_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for rel in [
            "z.afkd",
            "a.afkd",
            "sub/b.afkd",
            "plugins/@s/n.afkd",
            ".hidden/c.afkd",
            ".d.afkd",
            "notes.txt",
        ] {
            write(root, rel, MESSY);
        }
        std::os::unix::fs::symlink(root.join("sub"), root.join("link")).expect("dir symlink");
        std::os::unix::fs::symlink(root.join("a.afkd"), root.join("m.afkd")).expect("file link");

        let mut targets = Vec::new();
        let mut report = FmtReport::default();
        walk(root, Path::new("d"), &mut targets, &mut report);
        let found: Vec<&str> = targets.iter().map(|(_, shown)| shown.as_str()).collect();
        assert_eq!(found, ["d/a.afkd", "d/m.afkd", "d/sub/b.afkd", "d/z.afkd"]);
        assert!(report.files.is_empty(), "{report:?}");
    }

    #[test]
    fn check_writes_nothing_and_a_format_pass_writes_only_what_changed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let canonical = afkd_lang::format(MESSY).expect("formats");
        assert_ne!(canonical, MESSY, "the fixture must need formatting");
        write(root, "messy.afkd", MESSY);
        write(root, "clean.afkd", &canonical);
        let args = [root.display().to_string()];

        let report = format_paths(&args, true);
        assert!(report.changed() && !report.faulted(), "{report:?}");
        let read = |rel: &str| fs::read_to_string(root.join(rel)).expect("read");
        assert_eq!(read("messy.afkd"), MESSY, "--check wrote");

        let report = format_paths(&args, false);
        let outcomes: Vec<_> = report.files.iter().map(|f| &f.outcome).collect();
        assert_eq!(outcomes, [&FmtOutcome::Unchanged, &FmtOutcome::Changed]);
        assert_eq!(read("messy.afkd"), canonical);
        assert!(!format_paths(&args, true).changed());
    }

    #[test]
    fn check_reports_an_sh_call_a_dollar_line_spells() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        // Canonical but for the call: `afkd fmt` writes it as the `$` value.
        let src = "import \"core\"\nimport \"core:schedule\"\n\nnightly :: service(manual) {\n  on_run(run: core.Run) {\n    \
                   _ = sh(\"cargo test -- 夜間 ✓\") // the suite\n  }\n}\n";
        write(root, "nightly.afkd", src);
        let args = [root.display().to_string()];

        let report = format_paths(&args, true);
        let outcomes: Vec<_> = report.files.iter().map(|f| &f.outcome).collect();
        assert_eq!(outcomes, [&FmtOutcome::Changed], "{report:?}");
        let read = || fs::read_to_string(root.join("nightly.afkd")).expect("read");
        assert_eq!(read(), src, "--check wrote");

        assert!(format_paths(&args, false).changed());
        assert_eq!(
            read(),
            "import \"core\"\nimport \"core:schedule\"\n\nnightly :: service(manual) {\n  on_run(run: core.Run) {\n    // the suite\n    \
             _ = $ cargo test -- 夜間 ✓\n  }\n}\n"
        );
        assert!(!format_paths(&args, true).changed());

        // A bare `sh(…)` statement is canonical as written: a `$` line would fail the run
        // where the call does not (§7.9).
        let bare = "import \"core\"\nimport \"core:schedule\"\n\nnightly :: service(manual) {\n  on_run(run: core.Run) {\n    \
                    sh(\"cargo test -- 夜間 ✓\") // the suite\n  }\n}\n";
        write(root, "nightly.afkd", bare);
        let report = format_paths(&args, true);
        let outcomes: Vec<_> = report.files.iter().map(|f| &f.outcome).collect();
        assert_eq!(outcomes, [&FmtOutcome::Unchanged], "{report:?}");
        assert!(!format_paths(&args, false).changed());
        assert_eq!(read(), bare);
    }

    #[test]
    fn unreadable_input_and_a_missing_path_are_io_faults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let latin1 = dir.path().join("latin1.afkd");
        fs::write(&latin1, b"A :: \"caf\xe9\"\n").expect("write");
        let missing = dir.path().join("missing.afkd");
        let args = [latin1.display().to_string(), missing.display().to_string()];

        let report = format_paths(&args, false);
        // The missing argument is found while stating, ahead of the files it read.
        assert_eq!(shown(&report), [args[1].as_str(), args[0].as_str()]);
        for file in &report.files {
            assert!(
                matches!(&file.outcome, FmtOutcome::Faulted(FmtFault::Io(_))),
                "{file:?}"
            );
        }
        assert_eq!(fs::read(&latin1).expect("read"), b"A :: \"caf\xe9\"\n");
    }

    #[test]
    fn a_syntax_error_renders_its_diagnostics_against_the_shown_name() {
        let src = "// 夜間ビルド\nTOOLS :: [ \"Bash\",\nA :: 1\n";
        let Err(FmtFault::Syntax(lines)) = format_text("d/broken.afkd", false, src) else {
            panic!("a syntax error");
        };
        let first =
            afkd_lang::parse(src).diagnostics[0].render(&SourceFile::new("d/broken.afkd", src));
        assert_eq!(lines[0], first);
        assert!(lines[0].starts_with("d/broken.afkd:"), "{}", lines[0]);
    }

    #[test]
    fn a_fault_names_its_reason_in_one_line() {
        assert_eq!(
            FmtFault::Unsound("does not parse".to_string()).to_string(),
            "the formatted text does not parse (a printer bug); nothing written"
        );
        assert_eq!(
            FmtFault::Io("No such file or directory (os error 2)".to_string()).to_string(),
            "No such file or directory (os error 2)"
        );
    }
}
