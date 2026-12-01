//! `afkd fmt`: rewrite `.afk` files in the canonical style, or under `--check` only say
//! which would change. The printer is chosen by path alone: a plugin's config file is a
//! settings file, everything else a package file. No fallback tries the other
//! parser, since a package file whose typo parses as settings would hide its error.
//!
//! A walk skips dot-named entries, `plugins` directories and symlinked directories, in name
//! order; a root or file the operator names is always used. A file is written in place only
//! when it changes, keeping the inode, mode and any symlink, and one faulting file never stops
//! the rest.
//!
//! Whether a struct literal constant becomes a settings body depends on the struct, which the
//! tree's declarations say, so each argument has a config root whose packages are read: with
//! no argument, `.`; a directory argument is its own root, and the files it walks are the
//! index; a file argument's own directory is the root, and fmt reads that directory's `.afk`
//! files and, transitively, every package directory their imports name, each once. A literal
//! whose struct those declarations do not place is left as written.
//!
//! The printer driver and the report are `afkd_lang::fmt`'s; this module walks the disk, reads
//! and writes.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use afkd_lang::fmt::{FmtFault, FmtFile, FmtOutcome, FmtReport, TreeDecls};

/// The name stdin's diagnostics carry, and the line `fmt --check -` prints when it would change.
pub const STDIN_NAME: &str = "<stdin>";

/// `src`'s canonical text through the settings or the package printer, with afkd's agent
/// kinds; a syntax error comes back rendered against `name`.
///
/// `name` also says whether a package file is a test file, by the file name it ends in: the
/// constants of a `_test.afk` file stay struct literals, as it may hold no settings body.
///
/// `src` is read alone, as standard input is: a struct literal constant becomes a settings
/// body only where the struct is declared in `src` itself.
///
/// # Errors
///
/// Returns [`FmtFault::Syntax`] when `src` does not parse, and [`FmtFault::Unsound`] when the
/// printed text fails the check that guards the printer.
pub fn format_text(name: &str, settings: bool, src: &str) -> Result<String, FmtFault> {
    afkd_lang::fmt::format_text(name, settings, src, crate::agents())
}

/// One argument's files to format, and the declarations of its config root they are
/// formatted against.
struct Group {
    decls: Rc<TreeDecls>,
    targets: Vec<Target>,
}

/// One file to format.
struct Target {
    /// Where it is read from and written to.
    path: PathBuf,
    /// The name it is shown and diagnosed as.
    shown: String,
    /// Its path relative to its config root, which its declarations are indexed by.
    rel: String,
}

/// Formats every file `args` names, `.` when empty, writing each change unless `check`.
#[must_use]
pub fn format_paths(args: &[String], check: bool) -> FmtReport {
    let mut groups = Vec::new();
    let mut report = FmtReport::default();
    // The declarations read from a file argument's directory, once per directory.
    let mut gathered: HashMap<PathBuf, Rc<TreeDecls>> = HashMap::new();
    if args.is_empty() {
        // Paths relative to the cwd, with no `./` in front.
        let mut targets = Vec::new();
        walk(Path::new("."), Path::new(""), &mut targets, &mut report);
        groups.push(walked(targets, Path::new("")));
    }
    for arg in args {
        let path = Path::new(arg);
        match fs::metadata(path) {
            Ok(meta) if meta.is_dir() => {
                let mut targets = Vec::new();
                walk(path, path, &mut targets, &mut report);
                groups.push(walked(targets, path));
            }
            Ok(_) => groups.push(named(path, arg, &mut gathered)),
            Err(err) => report.files.push(FmtFile {
                path: arg.clone(),
                outcome: FmtOutcome::Faulted(FmtFault::Io(err.to_string())),
            }),
        }
    }
    for Group { decls, targets } in groups {
        for target in targets {
            let outcome = format_file(&target, &decls, check);
            report.files.push(FmtFile {
                path: target.shown,
                outcome,
            });
        }
    }
    report
}

/// The group of the files a walk of the root `prefix` found, `(path, shown)`: the root's
/// declarations are those of the files, read once more here.
fn walked(targets: Vec<(PathBuf, String)>, prefix: &Path) -> Group {
    let mut files = Vec::new();
    let mut found = Vec::new();
    for (path, shown) in targets {
        let rel = Path::new(&shown)
            .strip_prefix(prefix)
            .map_or_else(|_| shown.clone(), |rel| rel.display().to_string());
        if !is_settings_file(&path) {
            if let Ok(src) = fs::read_to_string(&path) {
                files.push((rel.clone(), src));
            }
        }
        found.push(Target { path, shown, rel });
    }
    Group {
        decls: Rc::new(TreeDecls::new(&files)),
        targets: found,
    }
}

/// The group of file `path`, named `shown`: its own directory is the config root, and its
/// declarations are those of that directory's package files and of every package they import.
/// A settings file reads none.
fn named(path: &Path, shown: &str, gathered: &mut HashMap<PathBuf, Rc<TreeDecls>>) -> Group {
    let root = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let decls = if is_settings_file(path) {
        Rc::new(TreeDecls::default())
    } else {
        let gather = || Rc::new(TreeDecls::gather(&[""], |dir| read_package_dir(root, dir)));
        Rc::clone(gathered.entry(root.to_path_buf()).or_insert_with(gather))
    };
    let rel = path.file_name().map_or_else(
        || shown.to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    Group {
        decls,
        targets: vec![Target {
            path: path.to_path_buf(),
            shown: shown.to_owned(),
            rel,
        }],
    }
}

/// The package files directly in `dir`, relative to the config root `root`, as `(path, text)`
/// with each path relative to the root: the visible regular `.afk` files, a symlink to a file
/// included and a directory skipped, in name order. A file it cannot read as UTF-8 is left
/// out, and so is a directory it cannot list.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a config file ends in `.afk` exactly; `.AFK` is not one"
)]
fn read_package_dir(root: &Path, dir: &str) -> Vec<(String, String)> {
    let Ok(listed) = fs::read_dir(root.join(dir)).and_then(Iterator::collect::<Result<Vec<_>, _>>)
    else {
        return Vec::new();
    };
    let mut entries = listed;
    entries.sort_by_key(fs::DirEntry::file_name);
    let mut files = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') || !name.ends_with(".afk") {
            continue;
        }
        // `fs::metadata` follows a link: one is kept only when it leads to a file.
        if !fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        if let Ok(src) = fs::read_to_string(entry.path()) {
            let path = if dir.is_empty() {
                name.to_owned()
            } else {
                format!("{dir}/{name}")
            };
            files.push((path, src));
        }
    }
    files
}

/// Formats one file, read from its path and named as it is shown in its diagnostics, against
/// `decls`, the declarations of its config root.
fn format_file(target: &Target, decls: &TreeDecls, check: bool) -> FmtOutcome {
    let Target { path, shown, rel } = target;
    let io = |err: std::io::Error| FmtOutcome::Faulted(FmtFault::Io(err.to_string()));
    let src = match fs::read_to_string(path) {
        Ok(src) => src,
        Err(err) => return io(err),
    };
    let settings = is_settings_file(path);
    let agents = crate::agents();
    let out = match afkd_lang::fmt::format_text_in(shown, settings, &src, decls, rel, agents) {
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

/// Whether `path` is a settings file, judged on the absolute path so a file named from inside
/// its scope directory is still recognized.
fn is_settings_file(path: &Path) -> bool {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    afkd_lang::fmt::is_settings_path(&path)
}

/// Collects the `.afk` files under `dir` into `targets`, each with its shown name. A directory
/// that cannot be listed is a fault, and the walk goes on.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a config file ends in `.afk` exactly; `.AFK` is not one"
)]
fn walk(dir: &Path, shown: &Path, targets: &mut Vec<(PathBuf, String)>, report: &mut FmtReport) {
    let listed = fs::read_dir(dir).and_then(Iterator::collect::<Result<Vec<_>, _>>);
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
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let (path, below) = (entry.path(), shown.join(name));
        // `DirEntry::file_type` does not follow a link: one is kept only when it leads to a file.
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
        } else if name.ends_with(".afk") {
            targets.push((path, below.display().to_string()));
        }
    }
}

/// How a walked directory is named in a fault: its display path, or `.`.
fn shown_path(dir: &Path, shown: &Path) -> String {
    if shown.as_os_str().is_empty() {
        dir.display().to_string()
    } else {
        shown.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use afkd_lang::SourceFile;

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
        assert!(is_settings_file(Path::new(
            "/h/plugins/@examples/web_ui.afk"
        )));
        // A file beside the entry file is a file of package main, whatever its name.
        assert!(!is_settings_file(Path::new("/h/.config/afkd/client.afk")));
        // A conf pack's files sit one level deeper, and are packages.
        assert!(!is_settings_file(Path::new(
            "/h/plugins/@local/notes/z.afk"
        )));
        assert!(!is_settings_file(Path::new("/h/@scope/name.afk")));
        assert!(!is_settings_file(Path::new("/h/plugins/scope/name.afk")));
        assert!(!is_settings_file(Path::new("/h/daemon.afk")));
        // A relative path is resolved against the cwd before its parents are read.
        assert!(is_settings_file(Path::new("plugins/@x/y.afk")));
        assert!(!is_settings_file(Path::new("plugins/@x/pack/z.afk")));
    }

    #[test]
    fn the_walk_is_name_ordered_and_skips_dot_names_plugins_and_dir_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for rel in [
            "z.afk",
            "a.afk",
            "sub/b.afk",
            "plugins/@s/n.afk",
            ".hidden/c.afk",
            ".d.afk",
            "notes.txt",
        ] {
            write(root, rel, MESSY);
        }
        std::os::unix::fs::symlink(root.join("sub"), root.join("link")).expect("dir symlink");
        std::os::unix::fs::symlink(root.join("a.afk"), root.join("m.afk")).expect("file link");

        let mut targets = Vec::new();
        let mut report = FmtReport::default();
        walk(root, Path::new("d"), &mut targets, &mut report);
        let found: Vec<&str> = targets.iter().map(|(_, shown)| shown.as_str()).collect();
        assert_eq!(found, ["d/a.afk", "d/m.afk", "d/sub/b.afk", "d/z.afk"]);
        assert!(report.files.is_empty(), "{report:?}");
    }

    #[test]
    fn a_file_argument_reads_its_directory_and_the_packages_it_imports() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        write(
            root,
            "daemon.afk",
            "import \"team\"\n\nG :: Box{ value: 7 }\n\nOPS :: team.Team{ key: \"OPS\" }\n",
        );
        write(root, "types.afk", "Box[T] :: struct {\n  value: T,\n}\n");
        write(root, "team/team.afk", "Team :: struct {\n  key: str,\n}\n");
        let args = [root.join("daemon.afk").display().to_string()];

        let report = format_paths(&args, false);
        assert_eq!(shown(&report), [args[0].as_str()]);
        assert!(report.changed(), "{report:?}");
        let read = fs::read_to_string(root.join("daemon.afk")).expect("read");
        // `Box` takes a type, so its literal stays; the imported `Team` takes none.
        assert!(read.contains("G :: Box{ value: 7 }"), "{read}");
        assert!(read.contains("OPS :: team.Team {"), "{read}");
        assert!(!read.contains("team.Team{"), "{read}");
        assert!(!format_paths(&args, true).changed());
    }

    #[test]
    fn check_reports_an_sh_call_a_dollar_line_spells() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        // Canonical but for the call: `afkd fmt` writes it as the `$` value.
        let src = "import \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    \
                   _ = sh(\"cargo test -- 夜間 ✓\") // the suite\n  }\n}\n";
        write(root, "nightly.afk", src);
        let args = [root.display().to_string()];

        let report = format_paths(&args, true);
        let outcomes: Vec<_> = report.files.iter().map(|f| &f.outcome).collect();
        assert_eq!(outcomes, [&FmtOutcome::Changed], "{report:?}");
        let read = || fs::read_to_string(root.join("nightly.afk")).expect("read");
        assert_eq!(read(), src, "--check wrote");

        assert!(format_paths(&args, false).changed());
        assert_eq!(
            read(),
            "import \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    // the suite\n    \
             _ = $ cargo test -- 夜間 ✓\n  }\n}\n"
        );
        assert!(!format_paths(&args, true).changed());

        // An `sh(…)` call whose result is read is canonical as written: a `$` line would fail
        // the run where the call does not (§7.9).
        let bare = "import \"afkd\"\nimport \"svc:manual\"\n\nnightly :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    \
                    if Err(e) := sh(\"cargo test -- 夜間 ✓\", timeout=30m) {\n      fail(e.message)\n    }\n  }\n}\n";
        write(root, "nightly.afk", bare);
        let report = format_paths(&args, true);
        let outcomes: Vec<_> = report.files.iter().map(|f| &f.outcome).collect();
        assert_eq!(outcomes, [&FmtOutcome::Unchanged], "{report:?}");
        assert!(!format_paths(&args, false).changed());
        assert_eq!(read(), bare);
    }

    #[test]
    fn every_fault_names_its_reason_in_one_line() {
        // An unreadable input (not UTF-8) and a missing path are I/O faults — the missing one
        // found while stating, ahead of the files it read — and nothing is written over the
        // unreadable one. A syntax error renders the parser's own diagnostics against the
        // shown name. And each fault's one line says why.
        let dir = tempfile::tempdir().expect("tempdir");
        let latin1 = dir.path().join("latin1.afk");
        fs::write(&latin1, b"A :: \"caf\xe9\"\n").expect("write");
        let missing = dir.path().join("missing.afk");
        let args = [latin1.display().to_string(), missing.display().to_string()];
        let report = format_paths(&args, false);
        assert_eq!(shown(&report), [args[1].as_str(), args[0].as_str()]);
        for file in &report.files {
            assert!(
                matches!(&file.outcome, FmtOutcome::Faulted(FmtFault::Io(_))),
                "{file:?}"
            );
        }
        assert_eq!(fs::read(&latin1).expect("read"), b"A :: \"caf\xe9\"\n");

        let src = "// 夜間ビルド\nTOOLS :: [ \"Bash\",\nA :: 1\n";
        let Err(FmtFault::Syntax(lines)) = format_text("d/broken.afk", false, src) else {
            panic!("a syntax error");
        };
        let first = afkd_lang::parse(src, crate::agents()).diagnostics[0]
            .render(&SourceFile::new("d/broken.afk", src));
        assert_eq!(lines[0], first);
        assert!(lines[0].starts_with("d/broken.afk:"), "{}", lines[0]);

        for (fault, line) in [
            (
                FmtFault::Unsound("does not parse".to_owned()),
                "the formatted text does not parse (a printer bug); nothing written",
            ),
            (
                FmtFault::Io("No such file or directory (os error 2)".to_owned()),
                "No such file or directory (os error 2)",
            ),
        ] {
            assert_eq!(fault.to_string(), line);
        }
    }
}
