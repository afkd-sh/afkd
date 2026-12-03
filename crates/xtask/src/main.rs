//! afkd build and dev automation, `cargo-xtask` style: an isolated tool that depends on
//! no production crate and only shells out to `cargo` and copies files.
//!
//! ```text
//! cargo xtask install
//! ```

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The binaries we ship to users, both built from `crates/cli` and installed side by side:
/// `afk` (every command) and `afkd` (the daemon).
const BIN_NAMES: [&str; 2] = ["afk", "afkd"];

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    run(&args)
}

/// Dispatches `args` to a subcommand and maps its outcome to an exit code; split from `main`
/// so the dispatch is testable.
fn run(args: &[String]) -> ExitCode {
    match route(args) {
        Action::Install => match install() {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("xtask install: {msg}");
                ExitCode::FAILURE
            }
        },
        Action::Usage { unknown } => {
            if let Some(cmd) = unknown {
                eprintln!("xtask: unknown subcommand `{cmd}`");
            }
            eprintln!("{}", usage());
            ExitCode::FAILURE
        }
    }
}

/// The dispatch outcome of parsing the command-line arguments.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Runs the `install` subcommand.
    Install,
    /// Prints usage and exits non-zero, naming the unknown subcommand when one was given.
    Usage { unknown: Option<String> },
}

/// Routes raw arguments to a dispatch [`Action`].
fn route(args: &[String]) -> Action {
    match args.first().map(String::as_str) {
        Some("install") => Action::Install,
        Some(unknown) => Action::Usage {
            unknown: Some(unknown.to_owned()),
        },
        None => Action::Usage { unknown: None },
    }
}

/// The usage banner printed for a missing or unknown subcommand.
fn usage() -> &'static str {
    "usage: cargo xtask <command>\n\ncommands:\n  install    build the release `afk` and `afkd` binaries and copy both to ~/.local/bin/"
}

/// Builds the release `afk` and `afkd` binaries and installs both into `~/.local/bin`, which
/// needs no root and is on most distros' `$PATH`. The target dir honours `CARGO_TARGET_DIR`,
/// else the workspace root's `target/`, whatever the caller's working directory.
fn install() -> Result<(), String> {
    let workspace_root = workspace_root();
    let source_dir = built_dir(&workspace_root);
    let dest_dir = install_dir()?;

    // The real build, kept out of `install_core` so its tests never spawn a process.
    let build = || run_cargo_build(&workspace_root);

    install_core(build, &source_dir, &dest_dir, &dir_on_path)
}

/// Spawns the real `cargo build --release --bin afk --bin afkd`, streaming cargo's output.
fn run_cargo_build(workspace_root: &Path) -> Result<(), String> {
    let mut args = vec!["build", "--release"];
    for name in BIN_NAMES {
        args.extend(["--bin", name]);
    }
    let status = Command::new(cargo_bin())
        .current_dir(workspace_root)
        .args(&args)
        .status()
        .map_err(|e| format!("failed to spawn cargo: {e}"))?;
    if !status.success() {
        return Err(format!("`cargo {}` failed", args.join(" ")));
    }
    Ok(())
}

/// The orchestration of `install`, its effects and paths injected so tests can run it
/// against temp dirs. `build` runs first and aborts on error; `source_dir` is where it left
/// the binaries, and every one of [`BIN_NAMES`] must be there before any is copied; `on_path`
/// decides the `$PATH` hint. Binaries only: the config template ships inside them.
fn install_core(
    mut build: impl FnMut() -> Result<(), String>,
    source_dir: &Path,
    dest_dir: &Path,
    on_path: &dyn Fn(&Path) -> bool,
) -> Result<(), String> {
    build()?;

    for name in BIN_NAMES {
        let source = source_dir.join(name);
        if !source.is_file() {
            return Err(format!(
                "expected built binary at {} but it is missing",
                source.display()
            ));
        }
    }

    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create {}: {e}", dest_dir.display()))?;

    for name in BIN_NAMES {
        let source = source_dir.join(name);
        let dest = dest_dir.join(name);

        // A sibling temp renamed over `dest` gives the binary a fresh inode, which is what
        // makes self-update work: the running process's text image cannot be truncated
        // (`ETXTBSY`), but its unlinked old inode survives until it exits. A stale temp from
        // a crashed run is just overwritten.
        let temp = dest_dir.join(format!(".{name}.new"));
        fs::copy(&source, &temp).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                source.display(),
                temp.display()
            )
        })?;

        // Explicit, so the result is executable even with unusual source perms.
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("failed to chmod {}: {e}", temp.display()))?;

        fs::rename(&temp, &dest).map_err(|e| {
            format!(
                "failed to rename {} -> {}: {e}",
                temp.display(),
                dest.display()
            )
        })?;

        println!("installed {} -> {}", source.display(), dest.display());
    }

    if !on_path(dest_dir) {
        println!(
            "note: {} is not on your $PATH; add it to run `{}` directly",
            dest_dir.display(),
            BIN_NAMES[0]
        );
    }

    Ok(())
}

/// The `cargo` executable to invoke: `$CARGO` when cargo runs us, else the bare name.
fn cargo_bin() -> OsString {
    env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

/// The workspace root, two levels above this crate's manifest dir.
fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

/// The directory the release build leaves its binaries in, honouring `CARGO_TARGET_DIR`.
fn built_dir(workspace_root: &Path) -> PathBuf {
    target_dir(workspace_root).join("release")
}

/// The cargo target directory: `$CARGO_TARGET_DIR` if set, else
/// `<workspace_root>/target`.
fn target_dir(workspace_root: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => workspace_root.join("target"),
    }
}

/// The install destination, `~/.local/bin`; an error if `$HOME` is unset.
fn install_dir() -> Result<PathBuf, String> {
    let home = env::var_os("HOME").ok_or("HOME is not set; cannot resolve ~/.local/bin")?;
    Ok(PathBuf::from(home).join(".local").join("bin"))
}

/// Whether `dir` is an entry in `$PATH`; a missing `$PATH` errs toward showing the hint.
fn dir_on_path(dir: &Path) -> bool {
    match env::var_os("PATH") {
        Some(path) => env::split_paths(&path).any(|p| p == dir),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Serialises the env-mutating tests: `std::env::set_var` is process-global,
    /// so the tests that drive `cargo_bin`/`workspace_root`-adjacent helpers and
    /// the full `install` flow must not run concurrently with each other.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Sets an env var to `val` (or removes it when `None`), returning the prior
    /// value so the test can restore it. Keeps the global env tidy across tests.
    fn swap_env(key: &str, val: Option<&str>) -> Option<OsString> {
        let prior = env::var_os(key);
        match val {
            // SAFETY: std's environment lock orders this write against every `std::env` read
            // and every `Command` spawn, and xtask reads the environment no other way: it
            // opens no socket, so it never resolves a hostname through `getaddrinfo`, which
            // reads the environment without the lock, and it makes no C call of its own.
            Some(v) => unsafe { env::set_var(key, v) },
            // SAFETY: as on `swap_env`'s `set_var`: xtask resolves no hostname and makes no C
            // call of its own.
            None => unsafe { env::remove_var(key) },
        }
        prior
    }

    fn restore_env(key: &str, prior: Option<OsString>) {
        match prior {
            // SAFETY: as on `swap_env`'s `set_var`: xtask resolves no hostname and makes no C
            // call of its own.
            Some(v) => unsafe { env::set_var(key, v) },
            // SAFETY: as on `swap_env`'s `set_var`: xtask resolves no hostname and makes no C
            // call of its own.
            None => unsafe { env::remove_var(key) },
        }
    }

    #[test]
    fn built_dir_uses_workspace_target_release() {
        // With CARGO_TARGET_DIR unset the dir is EXACTLY <root>/target/release.
        // The env is process-global but it is controllable — the file's own
        // ENV_LOCK/swap_env do it for four other tests — so this asserts the whole
        // path rather than a `target/release` suffix, which a helper that ignored
        // `workspace_root` altogether would also satisfy. The env is restored before
        // the assertion so a failure cannot leak a cleared var into a sibling test.
        let _guard = ENV_LOCK.lock().unwrap();
        let prior = swap_env("CARGO_TARGET_DIR", None);
        let got = built_dir(Path::new("/some/root"));
        restore_env("CARGO_TARGET_DIR", prior);
        assert_eq!(got, PathBuf::from("/some/root/target/release"));
    }

    #[test]
    fn route_maps_install_missing_and_unknown_subcommands() {
        // `install` selects the install action.
        assert_eq!(route(&["install".to_owned()]), Action::Install);
        // No subcommand -> usage error with no named offender.
        assert_eq!(route(&[]), Action::Usage { unknown: None });
        // Unknown subcommand -> usage error naming the offender.
        assert_eq!(
            route(&["bogus".to_owned()]),
            Action::Usage {
                unknown: Some("bogus".to_owned()),
            }
        );
        // Extra args after a known subcommand are ignored (only the first counts).
        assert_eq!(
            route(&["install".to_owned(), "extra".to_owned()]),
            Action::Install
        );
    }

    /// The contents `fixture` gives the built binary `name`, distinct per binary.
    fn built_contents(name: &str) -> Vec<u8> {
        format!("#!/bin/sh\necho {name}\n").into_bytes()
    }

    /// Builds a temp source dir holding both binaries (mode 0o644), returning
    /// `(tmp, source_dir)`. The sources are deliberately non-executable so the
    /// chmod-to-0o755 step is observable. The install is binaries-only (ADR-0020 §6), so
    /// no skills tree.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source_dir = tmp.path().join("build").join("release");
        fs::create_dir_all(&source_dir).expect("create release dir");
        for name in BIN_NAMES {
            let source = source_dir.join(name);
            fs::write(&source, built_contents(name)).expect("write fake binary");
            fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).expect("chmod source");
        }
        (tmp, source_dir)
    }

    #[test]
    fn install_core_copies_both_binaries_and_sets_their_mode() {
        let (tmp, source_dir) = fixture();
        let dest_dir = tmp.path().join("nested").join("bin");

        let mut built = false;
        // Treat dest as not-on-PATH so the hint branch runs.
        install_core(
            || {
                built = true;
                Ok(())
            },
            &source_dir,
            &dest_dir,
            &|_| false,
        )
        .expect("install_core succeeds");
        assert!(built, "build action ran");

        // Both binaries copied and chmod'd to 0o755 (dest dir was created on the way).
        for name in BIN_NAMES {
            let dest_bin = dest_dir.join(name);
            assert!(dest_bin.is_file(), "{name} copied");
            let mode = fs::metadata(&dest_bin).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "{name} chmod 0o755 (got {mode:o})");
            assert_eq!(
                fs::read(&dest_bin).unwrap(),
                built_contents(name),
                "{name} is its own build"
            );
        }

        // Binaries-only install: no skills tree and no temp is left beside them.
        assert!(
            !dest_dir.join("skills").exists(),
            "installer drops no skills tree (ADR-0020 §6)"
        );
        let mut left: Vec<_> = fs::read_dir(&dest_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["afk", "afkd"], "no temp left behind");
    }

    #[test]
    fn install_core_aborts_when_the_build_fails() {
        // A failing build action aborts before any copy happens.
        let (tmp, source_dir) = fixture();
        let dest_dir = tmp.path().join("bin");
        let err = install_core(|| Err("boom".to_owned()), &source_dir, &dest_dir, &|_| true)
            .expect_err("build failure aborts install");
        assert_eq!(err, "boom");
        assert!(!dest_dir.exists(), "no copy attempted after a failed build");
    }

    #[test]
    fn install_core_errors_with_only_afk_built_and_leaves_the_dest_empty() {
        // The build "succeeds" but `afkd` is absent: the error names its path, and `afk`,
        // which is there, is not installed either.
        let (tmp, source_dir) = fixture();
        fs::remove_file(source_dir.join("afkd")).expect("remove built afkd");
        let dest_dir = tmp.path().join("bin");
        fs::create_dir_all(&dest_dir).expect("create dest dir");

        let err = install_core(|| Ok(()), &source_dir, &dest_dir, &|_| true)
            .expect_err("only afk built errors");
        assert!(
            err.contains(source_dir.join("afkd").to_str().unwrap()),
            "names the missing path: {err}"
        );
        assert_eq!(
            fs::read_dir(&dest_dir).unwrap().count(),
            0,
            "the dest dir is left empty"
        );
    }

    #[test]
    fn install_core_reports_a_dest_dir_failure_with_the_path() {
        // If the dest dir can't be created (here: a regular file already sits at
        // that path), the step surfaces a human-readable error naming it.
        let (tmp, source_dir) = fixture();
        let dest_dir = tmp.path().join("not-a-dir");
        fs::write(&dest_dir, b"i am a file").expect("seed a file where a dir is expected");

        let err = install_core(|| Ok(()), &source_dir, &dest_dir, &|_| true)
            .expect_err("creating a dir over a file must error");
        assert!(
            err.contains("not-a-dir"),
            "names the failing dest path: {err}"
        );
    }

    #[test]
    fn install_core_reports_a_rename_failure_with_the_paths() {
        // The temp file writes fine, but if the atomic rename onto `dest` fails
        // (here: a *directory* already occupies one binary's dest path), the error
        // names the temp -> dest paths. Each binary is blocked in turn.
        for blocked in BIN_NAMES {
            let (tmp, source_dir) = fixture();
            let dest_dir = tmp.path().join("bin");
            // Block the rename by pre-creating a directory at <dest_dir>/<blocked>.
            fs::create_dir_all(dest_dir.join(blocked)).expect("seed dir over the binary dest");

            let err = install_core(|| Ok(()), &source_dir, &dest_dir, &|_| true)
                .expect_err("renaming onto a directory must error");
            assert!(
                err.contains(dest_dir.join(blocked).to_str().unwrap()),
                "names the {blocked} dest: {err}"
            );
            assert!(err.contains("failed to rename"), "is a rename error: {err}");
        }
    }

    #[test]
    fn install_core_swaps_in_a_fresh_inode_on_reinstall() {
        // Self-update relies on the install being a temp-write + atomic rename,
        // not a truncate-in-place: two successive installs into the same dest
        // dir must leave each binary on a **different inode** so the directory watch
        // sees a new file swapped into place (ADR-0049 §7).
        use std::os::unix::fs::MetadataExt;

        let (tmp, source_dir) = fixture();
        let dest_dir = tmp.path().join("bin");

        install_core(|| Ok(()), &source_dir, &dest_dir, &|_| true).expect("first install");
        let first: Vec<u64> = BIN_NAMES
            .map(|name| fs::metadata(dest_dir.join(name)).unwrap().ino())
            .to_vec();

        install_core(|| Ok(()), &source_dir, &dest_dir, &|_| true).expect("second install");
        let second: Vec<u64> = BIN_NAMES
            .map(|name| fs::metadata(dest_dir.join(name)).unwrap().ino())
            .to_vec();

        for ((name, first), second) in BIN_NAMES.iter().zip(first).zip(second) {
            assert_ne!(
                first, second,
                "reinstall swaps in a fresh inode for {name} (temp + rename, not in-place)"
            );
        }
    }

    #[test]
    fn install_core_replaces_existing_dests_with_the_new_contents() {
        // Re-installing over existing binaries replaces their contents (the swap
        // that can't clobber a running process — ADR-0049 §7).
        let (tmp, source_dir) = fixture();
        let dest_dir = tmp.path().join("bin");

        // Seed stale binaries at the dests so the install must replace them.
        fs::create_dir_all(&dest_dir).expect("create dest dir");
        for name in BIN_NAMES {
            fs::write(dest_dir.join(name), b"stale contents").expect("seed stale binary");
        }

        install_core(|| Ok(()), &source_dir, &dest_dir, &|_| true).expect("install over stale");

        for name in BIN_NAMES {
            let got = fs::read(dest_dir.join(name)).expect("read installed binary");
            assert_eq!(
                got,
                built_contents(name),
                "install replaced the stale {name}"
            );
        }
    }

    #[test]
    fn usage_banner_names_the_install_command() {
        let banner = usage();
        assert!(banner.contains("cargo xtask"), "mentions the alias");
        assert!(banner.contains("install"), "lists the install command");
    }

    #[test]
    fn pure_helpers_resolve_from_the_environment() {
        let _guard = ENV_LOCK.lock().unwrap();

        // cargo_bin: honours $CARGO, falls back to the bare name.
        let prior_cargo = swap_env("CARGO", Some("/opt/cargo"));
        assert_eq!(cargo_bin(), OsString::from("/opt/cargo"));
        swap_env("CARGO", None);
        assert_eq!(cargo_bin(), OsString::from("cargo"));
        restore_env("CARGO", prior_cargo);

        // install_dir: <HOME>/.local/bin, and errors when HOME is unset.
        let prior_home = swap_env("HOME", Some("/home/tester"));
        assert_eq!(
            install_dir().unwrap(),
            PathBuf::from("/home/tester/.local/bin")
        );
        swap_env("HOME", None);
        assert!(install_dir().is_err(), "missing HOME is an error");
        restore_env("HOME", prior_home);

        // dir_on_path: present vs absent entry, and the no-$PATH branch.
        let prior_path = swap_env("PATH", Some("/usr/bin:/home/tester/.local/bin"));
        assert!(dir_on_path(Path::new("/home/tester/.local/bin")));
        assert!(!dir_on_path(Path::new("/nowhere")));
        swap_env("PATH", None);
        assert!(
            !dir_on_path(Path::new("/usr/bin")),
            "no $PATH -> not present"
        );
        restore_env("PATH", prior_path);

        // workspace_root: two parents up from this crate's manifest dir, which
        // ends `crates/xtask`; the root therefore does not.
        let root = workspace_root();
        assert!(
            !root.ends_with("crates/xtask"),
            "root climbs out of crates/xtask: {}",
            root.display()
        );

        // target_dir: honours a non-empty $CARGO_TARGET_DIR override.
        let prior_ctd = swap_env("CARGO_TARGET_DIR", Some("/custom/target"));
        assert_eq!(
            target_dir(Path::new("/ignored")),
            PathBuf::from("/custom/target")
        );
        restore_env("CARGO_TARGET_DIR", prior_ctd);
    }

    #[test]
    fn run_cargo_build_succeeds_and_fails_per_cargo_exit() {
        let _guard = ENV_LOCK.lock().unwrap();
        let here = Path::new(".");

        // A "cargo" that exits 0 -> Ok.
        let prior = swap_env("CARGO", Some("/bin/true"));
        assert!(run_cargo_build(here).is_ok(), "exit 0 -> Ok");

        // A "cargo" that exits non-zero -> a build-failed error.
        swap_env("CARGO", Some("/bin/false"));
        let err = run_cargo_build(here).expect_err("non-zero exit -> Err");
        assert!(
            err.contains("cargo build --release --bin afk --bin afkd"),
            "names the failed build: {err}"
        );
        restore_env("CARGO", prior);
    }

    #[test]
    fn run_install_drives_the_full_flow_against_temp_dirs() {
        // Drive the real `install()` (via `run(["install"])`) end-to-end with the
        // build stubbed by pointing $CARGO at `/bin/true`, the target dir + HOME
        // at tempdirs, and fake built artifacts pre-placed where
        // `built_dir` expects them. This exercises `run`'s Install arm +
        // `install` + `run_cargo_build`'s success path without a real compile or
        // writing the real ~/.local/bin.
        let _guard = ENV_LOCK.lock().unwrap();

        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("target");
        let release = target.join("release");
        fs::create_dir_all(&release).expect("create release dir");
        for name in BIN_NAMES {
            let artifact = release.join(name);
            fs::write(&artifact, b"#!/bin/sh\n").expect("write fake artifact");
            fs::set_permissions(&artifact, fs::Permissions::from_mode(0o644))
                .expect("chmod artifact");
        }

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("create home");

        let prior_cargo = swap_env("CARGO", Some("/bin/true"));
        let prior_ctd = swap_env("CARGO_TARGET_DIR", Some(target.to_str().unwrap()));
        let prior_home = swap_env("HOME", Some(home.to_str().unwrap()));

        let code = run(&["install".to_owned()]);

        restore_env("CARGO", prior_cargo);
        restore_env("CARGO_TARGET_DIR", prior_ctd);
        restore_env("HOME", prior_home);

        assert_eq!(code, ExitCode::SUCCESS);
        for name in BIN_NAMES {
            let installed = home.join(".local").join("bin").join(name);
            assert!(installed.is_file(), "{name} landed in ~/.local/bin");
            let mode = fs::metadata(&installed).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "installed {name} is 0o755");
        }
    }

    #[test]
    fn run_install_failure_exits_nonzero() {
        // When the install errors (here: a failing build via `/bin/false`),
        // `run`'s Install arm maps it to a FAILURE exit. Covers the error arm.
        let _guard = ENV_LOCK.lock().unwrap();
        let prior_cargo = swap_env("CARGO", Some("/bin/false"));
        let code = run(&["install".to_owned()]);
        restore_env("CARGO", prior_cargo);
        assert_eq!(code, ExitCode::FAILURE);
    }

    #[test]
    fn run_usage_branches_exit_nonzero() {
        // No subcommand and an unknown subcommand both map to a FAILURE exit
        // (the two Usage arms). No env needed: these never reach `install`.
        assert_eq!(run(&[]), ExitCode::FAILURE);
        assert_eq!(run(&["bogus".to_owned()]), ExitCode::FAILURE);
    }

    #[test]
    fn target_dir_falls_back_to_workspace_when_unset_or_empty() {
        // Both fallback arms of the `Some(dir) if !dir.is_empty()` guard, asserted
        // unconditionally: an ABSENT var and an EMPTY one alike resolve to
        // <root>/target. Behind `if env::var_os("CARGO_TARGET_DIR").is_none()` the
        // assertion would prove nothing on a runner that sets the var, and without
        // ENV_LOCK it would race the tests that do. (The non-empty override arm is
        // asserted in `pure_helpers_resolve_from_the_environment`.)
        let _guard = ENV_LOCK.lock().unwrap();
        let root = Path::new("/some/root");
        let prior = swap_env("CARGO_TARGET_DIR", None);
        let unset = target_dir(root);
        swap_env("CARGO_TARGET_DIR", Some(""));
        let empty = target_dir(root);
        restore_env("CARGO_TARGET_DIR", prior);

        assert_eq!(unset, root.join("target"));
        assert_eq!(
            empty,
            root.join("target"),
            "an empty CARGO_TARGET_DIR is not an override"
        );
    }
}
