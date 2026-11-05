//! `afkd --install FILE`: a `.afkd` file copied into the daemon's config folder, so its
//! services run there by their own names (lang-v2 §3.7). The file joins package `main` beside
//! `daemon.afkd`, and the config is validated with it in place; a config that does not
//! validate gets the file removed again, so a refusal leaves the folder as it was. A running
//! daemon then reloads and arms the file's services, since a reload parks the services it
//! adds.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use afkd_lang::{instance_family, ConfigError, ConfigWarning, Finding};

use crate::control::{family_reports, ControlVerb};
use crate::factories::ProviderRegistry;
use crate::reloadclient::request_reload;
use crate::top::Target;
use crate::{
    configload, default_config_path, running_instance_pid, service_names, socket_path,
    splice_manifest_faults, validate_report, DefaultConfigPathError, Outcome, ValidationReport,
    WarningPrinter,
};

/// The extension every config file ends in (lang-v2 §2.1).
const AFKD_EXT: &str = "afkd";

/// The config folder's own files, which an installed file may not replace.
const RESERVED: [&str; 2] = ["daemon.afkd", "top.afkd"];

/// A file `afkd --install` put in place, as data: the CLI owns the wording.
#[derive(Debug)]
pub struct InstalledFile {
    /// Where it now lives, in the config folder.
    pub dest: PathBuf,
    /// The config's warnings with the file in place.
    pub warnings: Vec<ConfigWarning>,
    /// Its services that start with the daemon, by declared name: a reload arms them.
    pub arm: Vec<String>,
    /// Its `autostart false` services, by declared name, which stay stopped.
    pub parked: Vec<String>,
}

/// Why `afkd --install` copied nothing, or took the file back out.
#[derive(Debug, thiserror::Error)]
pub enum InstallFileError {
    /// The file is not a regular `.afkd` file.
    #[error("{} is not a .afkd file", path.display())]
    NotAfkdFile {
        /// The file as given.
        path: PathBuf,
    },
    /// The file is named after one of the config folder's own files.
    #[error("{name} is the daemon config's own file: give the file another name")]
    Reserved {
        /// Its file name.
        name: String,
    },
    /// The config folder holds no `daemon.afkd` to install beside.
    #[error("no daemon config at {}: run afkd once to seed it", entry.display())]
    NoConfig {
        /// The entry file that is missing.
        entry: PathBuf,
    },
    /// A file of that name is already in the config folder.
    #[error("{} is already there: remove or rename it first", dest.display())]
    AlreadyThere {
        /// The file in the way.
        dest: PathBuf,
    },
    /// The file could not be read.
    #[error("cannot read {}: {source}", path.display())]
    Read {
        /// The file as given.
        path: PathBuf,
        /// The read's error.
        source: io::Error,
    },
    /// The copy could not be written.
    #[error("cannot copy it to {}: {source}", dest.display())]
    Copy {
        /// Where it was being written.
        dest: PathBuf,
        /// The write's error.
        source: io::Error,
    },
    /// The config does not validate with the file in place: the report says why.
    #[error("the config does not validate with it, so it was not copied")]
    Invalid {
        /// The config's entry file, which the report is rendered under.
        entry: PathBuf,
        /// What `afkd validate` reports for it.
        report: ValidationReport,
    },
    /// The config validated and still did not load.
    #[error("{source}; it was not copied")]
    Load {
        /// The load's first fault.
        source: ConfigError,
    },
    /// No config folder resolves.
    #[error(transparent)]
    Home(#[from] DefaultConfigPathError),
}

/// Copies `file` into the default config folder and validates the config with it there, the
/// whole `afkd validate` pass; [`install_file_live`] hands it to a running daemon.
///
/// # Errors
///
/// Returns an [`InstallFileError`] when no config folder resolves, when `file` is not a regular
/// `.afkd` file that can go beside `daemon.afkd`, when it cannot be read or copied, or when the
/// config does not validate or load with it in place.
pub fn install_file(file: &Path) -> Result<InstalledFile, InstallFileError> {
    let entry = default_config_path()?;
    let (providers, faults) = ProviderRegistry::installed();
    install_file_into(file, &entry, &providers, faults)
}

/// The env-free core of [`install_file`]: `file` copied beside the entry file `entry`, the
/// config validated under `providers` with the manifest `faults` spliced in. Every refusal
/// after the copy removes it again.
fn install_file_into(
    file: &Path,
    entry: &Path,
    providers: &ProviderRegistry,
    faults: Vec<Finding>,
) -> Result<InstalledFile, InstallFileError> {
    let not_afkd = || InstallFileError::NotAfkdFile {
        path: file.to_path_buf(),
    };
    let name = file.file_name().ok_or_else(not_afkd)?;
    if file.extension().is_none_or(|ext| ext != AFKD_EXT)
        || !fs::metadata(file).is_ok_and(|meta| meta.is_file())
    {
        return Err(not_afkd());
    }
    if let Some(reserved) = RESERVED
        .iter()
        .find(|reserved| name == OsStr::new(reserved))
    {
        return Err(InstallFileError::Reserved {
            name: reserved.to_string(),
        });
    }
    if !entry.is_file() {
        return Err(InstallFileError::NoConfig {
            entry: entry.to_path_buf(),
        });
    }
    let dest = entry.with_file_name(name);
    let already = || InstallFileError::AlreadyThere { dest: dest.clone() };
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(already());
    }
    let bytes = fs::read(file).map_err(|source| InstallFileError::Read {
        path: file.to_path_buf(),
        source,
    })?;
    // `create_new`, so a file that appeared since the check is never overwritten.
    let mut copy = match OpenOptions::new().write(true).create_new(true).open(&dest) {
        Ok(copy) => copy,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(already()),
        Err(source) => return Err(InstallFileError::Copy { dest, source }),
    };
    if let Err(source) = copy.write_all(&bytes).and_then(|()| copy.sync_all()) {
        let _ = fs::remove_file(&dest);
        return Err(InstallFileError::Copy { dest, source });
    }
    let refused = |err: InstallFileError| {
        let _ = fs::remove_file(&dest);
        Err(err)
    };
    let mut report = validate_report(entry, providers);
    splice_manifest_faults(&mut report, faults);
    if !report.errors.is_empty() {
        return refused(InstallFileError::Invalid {
            entry: entry.to_path_buf(),
            report,
        });
    }
    let config = match configload::strict(entry, providers) {
        Ok((config, _)) => config,
        Err(source) => return refused(InstallFileError::Load { source }),
    };
    // The file's services are package main's, so they lower ungrouped under their own
    // names, a pool as its copies.
    let roots = || {
        config
            .services
            .iter()
            .filter(|service| service.group.is_empty())
    };
    let (mut arm, mut parked) = (Vec::new(), Vec::new());
    for name in service_names(&dest) {
        let family = instance_family(&name, roots().map(|service| service.name.as_str()));
        let starts = roots().any(|service| service.autostart && family.contains(&service.name));
        if starts {
            arm.push(name);
        } else {
            parked.push(name);
        }
    }
    Ok(InstalledFile {
        dest,
        warnings: report.warnings,
        arm,
        parked,
    })
}

/// Hands an installed file to the daemon, when one runs: reloads it, then arms each of the
/// file's services that starts with the daemon, since a reload parks the services it adds.
/// Prints as `afkd reload` and `afkd start` do, the daemon's warnings through
/// `print_warning`. A refused reload or start keeps the file and fails.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError`] when a daemon runs and the state directory that holds its
/// socket cannot be named. A refused reload or start is a failed outcome, not an `Err`.
pub fn install_file_live(
    installed: &InstalledFile,
    print_warning: WarningPrinter,
) -> Result<Outcome, DefaultConfigPathError> {
    if running_instance_pid().is_none() {
        println!("no afkd daemon is running: the services start with it");
        return Ok(Outcome::Success);
    }
    let dest = installed.dest.display();
    let mut target = Target::Uds(socket_path()?);
    let (report, warnings) = match request_reload(&mut target) {
        Ok(answer) => answer,
        Err(message) => {
            eprintln!("afkd --install: {message}; {dest} is installed");
            return Ok(Outcome::Failure);
        }
    };
    // The validation that installed the file printed the config's own warnings already.
    let printed: Vec<String> = installed.warnings.iter().map(ToString::to_string).collect();
    for warning in warnings.iter().filter(|w| !printed.contains(w)) {
        print_warning(warning);
    }
    if !report.ok {
        eprintln!("{}", report.line);
        eprintln!("afkd --install: {dest} is installed, but the daemon did not take it");
        return Ok(Outcome::Failure);
    }
    println!("{}", report.line);
    let mut outcome = Outcome::Success;
    for name in &installed.arm {
        for report in family_reports(ControlVerb::Start, name, &mut target) {
            if report.ok {
                println!("{}", report.line);
            } else {
                eprintln!("{}", report.line);
                outcome = Outcome::Failure;
            }
        }
    }
    for name in &installed.parked {
        println!("{name} stays stopped (autostart false): afkd start {name} arms it");
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testconfig::write_tree;

    /// The config folder's entry file: one service, `hello`.
    const DAEMON: &str = "import \"core\"; import \"service:manual\"\n\nhello :: service(manual) {\n  on_run proc(run: core.Run) {\n    $ echo 日本\n  }\n}\n";

    /// A file to install: `main` and services, a pool of two among them, and one that does
    /// not start with the daemon.
    const UPDATE: &str = "import \"core\"; import \"service:manual\"\n\nmain :: proc(args: list[string]) {\n  for a in args {\n    $ echo \"更新 #{a}\"\n  }\n}\n\nupdate :: service(manual) {\n  on_run proc(run: core.Run) {\n    $ echo update\n  }\n}\n\npool :: service(manual) {\n  instances 2\n  on_run proc(run: core.Run) {\n    $ echo pool\n  }\n}\n\nlater :: service(manual) {\n  autostart false\n  on_run proc(run: core.Run) {\n    $ echo later\n  }\n}\n";

    /// A config folder holding `files`, and a file `name` holding `text` outside it.
    fn setup(
        files: &[(&str, &str)],
        name: &str,
        text: &str,
    ) -> (tempfile::TempDir, PathBuf, tempfile::TempDir, PathBuf) {
        let (config, entry) = write_tree(files);
        let outside = tempfile::tempdir().expect("a temp dir");
        let file = outside.path().join(name);
        fs::write(&file, text).expect("write the file");
        (config, entry, outside, file)
    }

    fn install(file: &Path, entry: &Path) -> Result<InstalledFile, InstallFileError> {
        install_file_into(file, entry, &ProviderRegistry::builtin(), Vec::new())
    }

    /// The names in the config folder, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read the config folder")
            .map(|e| {
                e.expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_is_copied_beside_the_entry_and_its_services_sorted_by_autostart() {
        let (_config, entry, _outside, file) =
            setup(&[("daemon.afkd", DAEMON)], "update.afkd", UPDATE);
        let installed = install(&file, &entry).expect("it installs");
        assert_eq!(installed.dest, entry.with_file_name("update.afkd"));
        assert_eq!(fs::read(&installed.dest).unwrap(), UPDATE.as_bytes());
        // A pool is armed by its base name, once.
        assert_eq!(installed.arm, ["update", "pool"]);
        assert_eq!(installed.parked, ["later"]);
        assert!(installed.warnings.is_empty(), "{:?}", installed.warnings);
    }

    #[test]
    fn a_file_already_there_is_left_as_it_was() {
        let (config, entry, _outside, file) = setup(
            &[("daemon.afkd", DAEMON), ("update.afkd", "// 既存\n")],
            "update.afkd",
            UPDATE,
        );
        let err = install(&file, &entry).expect_err("refused");
        assert!(
            matches!(err, InstallFileError::AlreadyThere { .. }),
            "{err}"
        );
        assert!(err
            .to_string()
            .ends_with("is already there: remove or rename it first"));
        let kept = fs::read_to_string(config.path().join("update.afkd")).unwrap();
        assert_eq!(kept, "// 既存\n");
    }

    /// A second file with its own `main` installs beside the first: each file's `main` is
    /// local to it (§3.7).
    #[test]
    fn a_second_file_with_its_own_main_installs_beside_the_first() {
        let first = UPDATE
            .replace("更新", "最初")
            .replace("update", "first")
            .replace("pool", "first_pool")
            .replace("later", "first_later");
        let (config, entry, _outside, file) = setup(
            &[("daemon.afkd", DAEMON), ("first.afkd", &first)],
            "update.afkd",
            UPDATE,
        );
        let installed = install(&file, &entry).expect("it installs");
        assert_eq!(fs::read(&installed.dest).unwrap(), UPDATE.as_bytes());
        assert_eq!(installed.arm, ["update", "pool"]);
        assert!(installed.warnings.is_empty(), "{:?}", installed.warnings);
        assert_eq!(
            listing(config.path()),
            ["daemon.afkd", "first.afkd", "update.afkd"]
        );
    }

    /// A config that does not validate with the file takes it back out: a service of the
    /// same name as the entry's, or a reference to another file's `main`.
    #[test]
    fn a_config_that_does_not_validate_with_the_file_gets_nothing() {
        let duplicate = DAEMON.replace("echo 日本", "echo 重複");
        let first_main = "main :: proc(args: list[string]) {\n}\n";
        let calls_main = DAEMON
            .replace("hello", "rerun")
            .replace("$ echo 日本", "main([\"再\"])");
        for (others, text, needle) in [
            (&[][..], duplicate.as_str(), "\"hello\" is declared twice"),
            (
                &[("first.afkd", first_main)][..],
                calls_main.as_str(),
                "cannot name \"main\"",
            ),
        ] {
            let mut files = vec![("daemon.afkd", DAEMON)];
            files.extend_from_slice(others);
            let (config, entry, _outside, file) = setup(&files, "noop.afkd", text);
            let before = listing(config.path());
            let err = install(&file, &entry).expect_err("refused");
            let InstallFileError::Invalid { report, .. } = &err else {
                panic!("{needle}: {err}")
            };
            let headlines: Vec<String> =
                report.errors.iter().map(|f| f.error.to_string()).collect();
            assert!(
                headlines.iter().any(|h| h.contains(needle)),
                "{needle}: {headlines:?}"
            );
            assert_eq!(
                listing(config.path()),
                before,
                "{needle}: the copy was removed"
            );
        }
    }

    #[test]
    fn a_file_that_cannot_join_the_config_is_refused_before_anything_is_written() {
        let (config, entry, outside, _file) = setup(&[("daemon.afkd", DAEMON)], "x.afkd", UPDATE);
        let at = |name: &str| outside.path().join(name);
        fs::write(at("daemon.afkd"), DAEMON).unwrap();
        fs::write(at("top.afkd"), "").unwrap();
        fs::write(at("notes.txt"), UPDATE).unwrap();
        fs::create_dir(at("dir.afkd")).unwrap();
        let before = listing(config.path());
        let cases: [(PathBuf, &Path, &str); 6] = [
            (
                at("daemon.afkd"),
                &entry,
                "daemon.afkd is the daemon config's own file",
            ),
            (
                at("top.afkd"),
                &entry,
                "top.afkd is the daemon config's own file",
            ),
            (at("notes.txt"), &entry, "notes.txt is not a .afkd file"),
            (at("dir.afkd"), &entry, "dir.afkd is not a .afkd file"),
            (
                at("missing.afkd"),
                &entry,
                "missing.afkd is not a .afkd file",
            ),
            (
                at("x.afkd"),
                &config.path().join("nowhere/daemon.afkd"),
                "run afkd once to seed it",
            ),
        ];
        for (file, entry, needle) in cases {
            let err = install(&file, entry).expect_err(needle);
            assert!(err.to_string().contains(needle), "{needle}: {err}");
        }
        assert_eq!(listing(config.path()), before);
    }
}
