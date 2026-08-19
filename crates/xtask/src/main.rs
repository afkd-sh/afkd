//! afkd build/dev automation, in the standard `cargo-xtask` style.
//!
//! This is an isolated build tool: it is NOT a dependency of any production
//! crate, and it depends on no production crate. It only shells out to `cargo`
//! and copies files around. Invoke it via the workspace alias:
//!
//! ```text
//! cargo xtask install
//! ```
//!
//! New subcommands slot into the [`main`] dispatch `match`.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// The binary we ship to users (built from `crates/cli`).
const BIN_NAME: &str = "afkd";

fn main() -> ExitCode {
    // args[0] is the xtask binary itself; the subcommand is the first real arg.
    let args: Vec<String> = env::args().skip(1).collect();
    run(&args)
}

/// Dispatch parsed `args` to a subcommand and map its outcome to an exit code.
/// Split out of `main` so the dispatch (including the usage branches) is
/// unit-testable; `main` only supplies the real process arguments.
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
            // Missing subcommand is a usage error; unknown one likewise.
            ExitCode::FAILURE
        }
    }
}

/// The dispatch outcome of parsing the command-line arguments (everything after
/// the xtask binary name itself).
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// Run the `install` subcommand.
    Install,
    /// Print usage and exit non-zero. `unknown` carries the offending
    /// subcommand name (when one was given) so `main` can name it; a missing
    /// subcommand leaves it `None`.
    Usage { unknown: Option<String> },
}

/// Route raw arguments to a dispatch [`Action`]. Pure: depends only on `args`,
/// so it is unit-testable without touching the process environment.
///
/// `install` selects [`Action::Install`]; a missing subcommand or an
/// unrecognised one yields [`Action::Usage`] (the latter naming the offender).
fn route(args: &[String]) -> Action {
    match args.first().map(String::as_str) {
        Some("install") => Action::Install,
        Some(unknown) => Action::Usage {
            unknown: Some(unknown.to_string()),
        },
        None => Action::Usage { unknown: None },
    }
}

/// One-line usage banner printed for missing/unknown subcommands.
fn usage() -> &'static str {
    "usage: cargo xtask <command>\n\ncommands:\n  install    build the release `afkd` binary and copy it to ~/.local/bin/"
}

/// Build the release `afkd` binary and install it into the user's personal
/// bin directory.
///
/// ## What it does
/// 1. Runs `cargo build --release --bin afkd`, inheriting stdout/stderr so
///    the build output streams live. A non-success exit aborts the install.
/// 2. Locates the freshly built binary at `<target-dir>/release/afkd`.
/// 3. Installs it at `~/.local/bin/afkd`, creating the directory if needed, by
///    writing a sibling temp file and **atomically renaming** it over any existing
///    copy (ADR-0049 §7 — see the rationale inline in [`install_core`]), with the
///    executable bit set (`0o755`).
/// 4. Prints a `source -> dest` confirmation, and warns (best-effort) if
///    `~/.local/bin` is not on `$PATH`.
///
/// ## Where / why `~/.local/bin`
/// `~/.local/bin` is the XDG / systemd convention for a user's own
/// executables: it needs no root, it's per-user, and most modern distros add
/// it to `$PATH` automatically. We install there (rather than `/usr/local/bin`)
/// so a plain `cargo xtask install` never requires elevated privileges.
///
/// ## Target directory resolution
/// Cargo places build artifacts under the workspace `target/` dir unless
/// overridden by `CARGO_TARGET_DIR`. We honour that override; otherwise we
/// derive the workspace root from this crate's own manifest dir
/// (`<root>/crates/xtask`, so the root is two parents up) and use
/// `<root>/target`. This is robust regardless of the caller's CWD.
///
/// Errors are returned as human-readable strings; `main` prints them and exits
/// non-zero.
fn install() -> Result<(), String> {
    let workspace_root = workspace_root();
    let source = built_binary_path(&workspace_root);
    let dest_dir = install_dir()?;

    // The real build, streaming cargo's own output. Isolated to this closure so
    // `install_core` (and its tests) never spawn a process.
    let build = || run_cargo_build(&workspace_root);

    install_core(build, &source, &dest_dir, &dir_on_path)
}

/// Spawn the real `cargo build --release --bin afkd`, streaming cargo's own
/// output, and report a non-success exit as an error. This is the single
/// genuinely-untestable I/O line (the actual process spawn), isolated behind the
/// `install_core` injection seam.
fn run_cargo_build(workspace_root: &Path) -> Result<(), String> {
    let status = Command::new(cargo_bin())
        .current_dir(workspace_root)
        .args(["build", "--release", "--bin", BIN_NAME])
        .status()
        .map_err(|e| format!("failed to spawn cargo: {e}"))?;
    if !status.success() {
        return Err(format!("`cargo build --release --bin {BIN_NAME}` failed"));
    }
    Ok(())
}

/// The orchestration of `install`, with its effects/paths injected so it can be
/// driven against temp dirs without running a real `cargo build` or writing the
/// real `~/.local/bin`. The real [`install`] resolves the live paths, supplies
/// [`run_cargo_build`] and [`dir_on_path`], and calls this.
///
/// Parameters:
/// - `build`: the build step, run first; a returned error aborts the install.
/// - `source`: the freshly built binary to copy (must exist after `build`).
/// - `dest_dir`: the install destination directory (e.g. `~/.local/bin`).
/// - `on_path`: predicate telling whether `dest_dir` is on `$PATH`, used for the
///   best-effort hint.
///
/// The install is **binary-only** (ADR-0020 §6): the bundled skills ship inside the
/// binary and are sourced straight from the embed at run time (ADR-0062 amendment),
/// not written to disk by the installer. `afkd unpack-skills` writes a copy into
/// `~/.config/afkd/skills` on demand.
fn install_core(
    mut build: impl FnMut() -> Result<(), String>,
    source: &Path,
    dest_dir: &Path,
    on_path: &dyn Fn(&Path) -> bool,
) -> Result<(), String> {
    // 1. Build the release binary.
    build()?;

    // 2. The built artifact must exist.
    if !source.is_file() {
        return Err(format!(
            "expected built binary at {} but it is missing",
            source.display()
        ));
    }

    // 3. Create dest dir and install the binary via write-temp + atomic rename.
    fs::create_dir_all(dest_dir)
        .map_err(|e| format!("failed to create {}: {e}", dest_dir.display()))?;
    let dest = dest_dir.join(BIN_NAME);

    // Write to a sibling temp file in the dest directory, then atomically
    // rename it over `dest` (ADR-0049 §7). This is what makes self-update work:
    // the rename gives the installed binary a **fresh inode** (the directory
    // watch sees a new file swapped in) and can't clobber the currently-running
    // process (a live text image can't be `open(…, O_TRUNC)`ed — that is
    // `ETXTBSY` — but its now-unlinked old inode survives until it exits). The
    // temp name is a fixed sibling: a stale temp from a crashed prior run is
    // simply overwritten by the next write, and the rename cleans it up.
    let temp = dest_dir.join(".afkd.new");
    fs::copy(source, &temp).map_err(|e| {
        format!(
            "failed to copy {} -> {}: {e}",
            source.display(),
            temp.display()
        )
    })?;

    // Set the executable bit (0o755) on the temp file before the rename.
    // fs::copy preserves perms from the source, which is already +x, but we set
    // it explicitly so the result is correct even if the source perms are ever
    // unusual.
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

    // 4. Best-effort PATH hint.
    if !on_path(dest_dir) {
        println!(
            "note: {} is not on your $PATH; add it to run `{BIN_NAME}` directly",
            dest_dir.display()
        );
    }

    Ok(())
}

/// The `cargo` executable to invoke. Cargo sets `$CARGO` when it runs us;
/// fall back to the bare name (resolved via `$PATH`) otherwise.
fn cargo_bin() -> OsString {
    env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"))
}

/// The workspace root, derived from this crate's manifest dir.
///
/// `CARGO_MANIFEST_DIR` for xtask is `<root>/crates/xtask`, so the root is two
/// directory levels up.
fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

/// Path to the built release binary, honouring `CARGO_TARGET_DIR`.
///
/// Pure (depends only on its inputs + env), so it is unit-testable without
/// touching the filesystem.
fn built_binary_path(workspace_root: &Path) -> PathBuf {
    target_dir(workspace_root).join("release").join(BIN_NAME)
}

/// The cargo target directory: `$CARGO_TARGET_DIR` if set, else
/// `<workspace_root>/target`.
fn target_dir(workspace_root: &Path) -> PathBuf {
    match env::var_os("CARGO_TARGET_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => workspace_root.join("target"),
    }
}

/// The install destination directory, `~/.local/bin`. Errors if `$HOME` is
/// unset.
fn install_dir() -> Result<PathBuf, String> {
    let home = env::var_os("HOME").ok_or("HOME is not set; cannot resolve ~/.local/bin")?;
    Ok(PathBuf::from(home).join(".local").join("bin"))
}

/// Whether `dir` appears as an entry in `$PATH`. Best-effort: a missing
/// `$PATH` is treated as "not present" so we err toward showing the hint.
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

    /// Set an env var to `val` (or remove it when `None`), returning the prior
    /// value so the test can restore it. Keeps the global env tidy across tests.
    fn swap_env(key: &str, val: Option<&str>) -> Option<OsString> {
        let prior = env::var_os(key);
        match val {
            Some(v) => unsafe { env::set_var(key, v) },
            None => unsafe { env::remove_var(key) },
        }
        prior
    }

    fn restore_env(key: &str, prior: Option<OsString>) {
        match prior {
            Some(v) => unsafe { env::set_var(key, v) },
            None => unsafe { env::remove_var(key) },
        }
    }

    #[test]
    fn built_binary_path_uses_workspace_target_release() {
        // With CARGO_TARGET_DIR unset the path is EXACTLY <root>/target/release/<bin>.
        // The env is process-global but it is controllable — the file's own
        // ENV_LOCK/swap_env do it for four other tests — so this asserts the whole
        // path rather than a `release/afkd` suffix, which a helper that ignored
        // `workspace_root` altogether would also satisfy. The env is restored before
        // the assertion so a failure cannot leak a cleared var into a sibling test.
        let _guard = ENV_LOCK.lock().unwrap();
        let prior = swap_env("CARGO_TARGET_DIR", None);
        let got = built_binary_path(Path::new("/some/root"));
        restore_env("CARGO_TARGET_DIR", prior);
        assert_eq!(
            got,
            PathBuf::from("/some/root/target/release").join(BIN_NAME)
        );
    }

    #[test]
    fn route_maps_install_missing_and_unknown_subcommands() {
        // `install` selects the install action.
        assert_eq!(route(&["install".to_string()]), Action::Install);
        // No subcommand -> usage error with no named offender.
        assert_eq!(route(&[]), Action::Usage { unknown: None });
        // Unknown subcommand -> usage error naming the offender.
        assert_eq!(
            route(&["bogus".to_string()]),
            Action::Usage {
                unknown: Some("bogus".to_string()),
            }
        );
        // Extra args after a known subcommand are ignored (only the first counts).
        assert_eq!(
            route(&["install".to_string(), "extra".to_string()]),
            Action::Install
        );
    }

    /// Build a temp source binary (mode 0o644), returning `(tmp, source_bin)`. The
    /// source is deliberately non-executable so the chmod-to-0o755 step is
    /// observable. The install is binary-only (ADR-0020 §6), so no skills tree.
    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();

        let source = root.join("build").join("release").join(BIN_NAME);
        fs::create_dir_all(source.parent().unwrap()).expect("create release dir");
        fs::write(&source, b"#!/bin/sh\necho afkd\n").expect("write fake binary");
        fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).expect("chmod source");

        (tmp, source)
    }

    #[test]
    fn install_core_copies_the_binary_and_sets_its_mode() {
        let (tmp, source) = fixture();
        let dest_dir = tmp.path().join("nested").join("bin");

        let mut built = false;
        // Treat dest as not-on-PATH so the hint branch runs.
        install_core(
            || {
                built = true;
                Ok(())
            },
            &source,
            &dest_dir,
            &|_| false,
        )
        .expect("install_core succeeds");
        assert!(built, "build action ran");

        // Binary copied and chmod'd to 0o755 (dest dir was created on the way).
        let dest_bin = dest_dir.join(BIN_NAME);
        assert!(dest_bin.is_file(), "binary copied");
        let mode = fs::metadata(&dest_bin).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "binary chmod 0o755 (got {mode:o})");

        // Binary-only install: no skills tree is dropped beside the binary.
        assert!(
            !dest_dir.join("skills").exists(),
            "installer drops no skills tree (ADR-0020 §6)"
        );
    }

    #[test]
    fn install_core_aborts_when_the_build_fails() {
        // A failing build action aborts before any copy happens.
        let (tmp, source) = fixture();
        let dest_dir = tmp.path().join("bin");
        let err = install_core(|| Err("boom".to_string()), &source, &dest_dir, &|_| true)
            .expect_err("build failure aborts install");
        assert_eq!(err, "boom");
        assert!(!dest_dir.exists(), "no copy attempted after a failed build");
    }

    #[test]
    fn install_core_errors_when_the_built_binary_is_missing() {
        // If the build "succeeds" but the artifact is absent, the install errors
        // with a message naming the missing path.
        let (tmp, _source) = fixture();
        let missing = tmp.path().join("build").join("release").join("absent-bin");
        let dest_dir = tmp.path().join("bin");
        let err = install_core(|| Ok(()), &missing, &dest_dir, &|_| true)
            .expect_err("missing artifact errors");
        assert!(err.contains("absent-bin"), "names missing path: {err}");
    }

    #[test]
    fn install_core_reports_a_dest_dir_failure_with_the_path() {
        // If the dest dir can't be created (here: a regular file already sits at
        // that path), the step surfaces a human-readable error naming it.
        let (tmp, source) = fixture();
        let dest_dir = tmp.path().join("not-a-dir");
        fs::write(&dest_dir, b"i am a file").expect("seed a file where a dir is expected");

        let err = install_core(|| Ok(()), &source, &dest_dir, &|_| true)
            .expect_err("creating a dir over a file must error");
        assert!(
            err.contains("not-a-dir"),
            "names the failing dest path: {err}"
        );
    }

    #[test]
    fn install_core_reports_a_rename_failure_with_the_paths() {
        // The temp file writes fine, but if the atomic rename onto `dest` fails
        // (here: a *directory* already occupies the dest binary path), the error
        // names the temp -> dest paths.
        let (tmp, source) = fixture();
        let dest_dir = tmp.path().join("bin");
        // Block the rename by pre-creating a directory at <dest_dir>/afkd.
        fs::create_dir_all(dest_dir.join(BIN_NAME)).expect("seed dir over the binary dest");

        let err = install_core(|| Ok(()), &source, &dest_dir, &|_| true)
            .expect_err("renaming onto a directory must error");
        assert!(err.contains(BIN_NAME), "names the binary dest: {err}");
        assert!(err.contains("failed to rename"), "is a rename error: {err}");
    }

    #[test]
    fn install_core_swaps_in_a_fresh_inode_on_reinstall() {
        // Self-update relies on the install being a temp-write + atomic rename,
        // not a truncate-in-place: two successive installs into the same dest
        // dir must leave `dest` on a **different inode** so the directory watch
        // sees a new file swapped into place (ADR-0049 §7).
        use std::os::unix::fs::MetadataExt;

        let (tmp, source) = fixture();
        let dest_dir = tmp.path().join("bin");
        let dest_bin = dest_dir.join(BIN_NAME);

        install_core(|| Ok(()), &source, &dest_dir, &|_| true).expect("first install");
        let first_ino = fs::metadata(&dest_bin).unwrap().ino();

        install_core(|| Ok(()), &source, &dest_dir, &|_| true).expect("second install");
        let second_ino = fs::metadata(&dest_bin).unwrap().ino();

        assert_ne!(
            first_ino, second_ino,
            "reinstall swaps in a fresh inode (temp + rename, not in-place)"
        );
    }

    #[test]
    fn install_core_replaces_an_existing_dest_with_the_new_contents() {
        // Re-installing over an existing binary replaces its contents (the swap
        // that can't clobber a running process — ADR-0049 §7).
        let (tmp, source) = fixture();
        let dest_dir = tmp.path().join("bin");
        let dest_bin = dest_dir.join(BIN_NAME);

        // Seed a stale binary at the dest so the install must replace it.
        fs::create_dir_all(&dest_dir).expect("create dest dir");
        fs::write(&dest_bin, b"stale contents").expect("seed stale binary");

        install_core(|| Ok(()), &source, &dest_dir, &|_| true).expect("install over stale");

        let got = fs::read(&dest_bin).expect("read installed binary");
        assert_eq!(
            got, b"#!/bin/sh\necho afkd\n",
            "install replaced the stale contents"
        );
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
        assert!(err.contains("cargo build"), "names the failed build: {err}");
        restore_env("CARGO", prior);
    }

    #[test]
    fn run_install_drives_the_full_flow_against_temp_dirs() {
        // Drive the real `install()` (via `run(["install"])`) end-to-end with the
        // build stubbed by pointing $CARGO at `/bin/true`, the target dir + HOME
        // at tempdirs, and a fake built artifact pre-placed where
        // `built_binary_path` expects it. This exercises `run`'s Install arm +
        // `install` + `run_cargo_build`'s success path without a real compile or
        // writing the real ~/.local/bin.
        let _guard = ENV_LOCK.lock().unwrap();

        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("target");
        let release = target.join("release");
        fs::create_dir_all(&release).expect("create release dir");
        let artifact = release.join(BIN_NAME);
        fs::write(&artifact, b"#!/bin/sh\n").expect("write fake artifact");
        fs::set_permissions(&artifact, fs::Permissions::from_mode(0o644)).expect("chmod artifact");

        let home = tmp.path().join("home");
        fs::create_dir_all(&home).expect("create home");

        let prior_cargo = swap_env("CARGO", Some("/bin/true"));
        let prior_ctd = swap_env("CARGO_TARGET_DIR", Some(target.to_str().unwrap()));
        let prior_home = swap_env("HOME", Some(home.to_str().unwrap()));

        let code = run(&["install".to_string()]);

        restore_env("CARGO", prior_cargo);
        restore_env("CARGO_TARGET_DIR", prior_ctd);
        restore_env("HOME", prior_home);

        assert_eq!(code, ExitCode::SUCCESS);
        let installed = home.join(".local").join("bin").join(BIN_NAME);
        assert!(installed.is_file(), "binary landed in ~/.local/bin");
        let mode = fs::metadata(&installed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "installed binary is 0o755");
    }

    #[test]
    fn run_install_failure_exits_nonzero() {
        // When the install errors (here: a failing build via `/bin/false`),
        // `run`'s Install arm maps it to a FAILURE exit. Covers the error arm.
        let _guard = ENV_LOCK.lock().unwrap();
        let prior_cargo = swap_env("CARGO", Some("/bin/false"));
        let code = run(&["install".to_string()]);
        restore_env("CARGO", prior_cargo);
        assert_eq!(code, ExitCode::FAILURE);
    }

    #[test]
    fn run_usage_branches_exit_nonzero() {
        // No subcommand and an unknown subcommand both map to a FAILURE exit
        // (the two Usage arms). No env needed: these never reach `install`.
        assert_eq!(run(&[]), ExitCode::FAILURE);
        assert_eq!(run(&["bogus".to_string()]), ExitCode::FAILURE);
    }

    #[test]
    fn target_dir_falls_back_to_workspace_when_unset_or_empty() {
        // Both fallback arms of the `Some(dir) if !dir.is_empty()` guard, asserted
        // unconditionally: an ABSENT var and an EMPTY one alike resolve to
        // <root>/target. The assertion used to sit behind
        // `if env::var_os("CARGO_TARGET_DIR").is_none()`, so it proved nothing on a
        // runner that set the var — and it took no ENV_LOCK, racing the tests that
        // do. (The non-empty override arm is asserted in
        // `pure_helpers_resolve_from_the_environment`.)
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
