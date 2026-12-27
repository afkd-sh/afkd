//! End-to-end `install.sh`, piped on stdin to a shell as `curl … | sh` runs it, against
//! release files served on loopback.
//!
//! A case runs twice: in `dash` with the host's tools, so it downloads with `curl`, and in
//! busybox's `sh` on a `PATH` holding only busybox's applets, so it downloads with `wget`. Both
//! shells are required: a missing one fails the case rather than skipping it.
//!
//! The served "binaries" are `#!/bin/sh` scripts that print a version line. The running-daemon
//! case installs over a copy of the built `afkd` while it runs.

use std::io::Write as _;
use std::net::TcpListener;
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use tempfile::TempDir;

use crate::common::releases::*;
use crate::common::*;

/// The script under test.
const SCRIPT: &str = include_str!("../../../install.sh");

/// The version line the installed scripts report before a run.
const OLD_VERSION: &str = "0.2.597 (nightly 1c0ffee1c0ffee1c0ffee1c0ffee1c0ffee1c0ff)";

/// The version line the served scripts print.
const NEW_VERSION: &str = "0.2.598 (nightly d6dc0f4e8a1b2c3d4e5f60718293a4b5c6d7e8f9)";

/// The programs `install.sh` may run, and the `sh` that runs it, each an applet of busybox.
const APPLETS: [&str; 15] = [
    "[",
    "cat",
    "chmod",
    "mkdir",
    "mktemp",
    "mv",
    "readlink",
    "rm",
    "rmdir",
    "sed",
    "sh",
    "sha256sum",
    "tr",
    "uname",
    "wget",
];

/// One shell the script is piped into, with the `PATH` it finds its tools on.
struct Shell {
    name: &'static str,
    program: PathBuf,
    path: String,
    /// The directory of busybox's applets, when `path` is that.
    _applets: Option<TempDir>,
}

impl Shell {
    /// `dash` with the host's tools, `curl` among them.
    fn dash() -> Self {
        on_path("curl", "curl");
        Self {
            name: "dash",
            program: on_path("dash", "dash"),
            path: std::env::var("PATH").expect("a PATH in UTF-8"),
            _applets: None,
        }
    }

    /// busybox's `sh`, with a symlink to busybox for each of [`APPLETS`] and nothing else.
    fn busybox() -> Self {
        let applets = applet_dir(&APPLETS);
        Self {
            name: "busybox sh",
            program: applets.path().join("sh"),
            path: applets.path().to_str().expect("a UTF-8 path").to_owned(),
            _applets: Some(applets),
        }
    }

    /// Both shells, in the order every case runs them.
    fn both() -> [Self; 2] {
        [Self::dash(), Self::busybox()]
    }

    /// Pipes `prelude` and then the script into the shell, with an environment holding only
    /// `PATH`, `HOME` as `home`, `AFKD_RELEASES_URL` as `releases` and `env`, which may
    /// replace any of them.
    fn run(&self, home: &Home, releases: &Releases, env: &[(&str, &str)], prelude: &str) -> Ran {
        let mut child = Command::new(&self.program)
            .env_clear()
            .env("PATH", &self.path)
            .env("HOME", &home.root)
            .env("AFKD_RELEASES_URL", &releases.base)
            .envs(env.iter().copied())
            .current_dir(&home.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn the shell");
        child
            .stdin
            .take()
            .expect("the shell's stdin is piped")
            .write_all(format!("{prelude}{SCRIPT}").as_bytes())
            .expect("pipe the script to the shell");
        let out = wait_or_kill(Daemon::new(child), Duration::from_secs(60));
        Ran {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// [`run`](Self::run) with no added environment and no prelude.
    fn install(&self, home: &Home, releases: &Releases) -> Ran {
        self.run(home, releases, &[], "")
    }
}

/// How one run of the script ended.
#[derive(Debug)]
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// A temp `HOME`, its symlinks resolved.
struct Home {
    _dir: TempDir,
    root: PathBuf,
}

impl Home {
    fn new() -> Self {
        let dir = TempDir::new().expect("a home");
        let root = dir.path().canonicalize().expect("resolve the home");
        Self { _dir: dir, root }
    }

    /// A home with an `afk` and an `afkd` of [`OLD_VERSION`] in the default install directory.
    fn installed() -> Self {
        let home = Self::new();
        std::fs::create_dir_all(home.bin()).expect("mk the install dir");
        write_executable(&home.bin().join("afk"), script(OLD_VERSION));
        write_executable(&home.bin().join("afkd"), afkd_script(OLD_VERSION));
        home
    }

    /// The default install directory, `~/.local/bin`.
    fn bin(&self) -> PathBuf {
        self.root.join(".local").join("bin")
    }
}

/// A directory holding a symlink to busybox for each of `applets`, to serve as a `PATH`.
fn applet_dir(applets: &[&str]) -> TempDir {
    let busybox = on_path("busybox", "busybox-static");
    let dir = TempDir::new().expect("the applets' dir");
    for applet in applets {
        symlink(&busybox, dir.path().join(applet)).expect("link an applet");
    }
    dir
}

/// The first `program` on `PATH`; a test without it fails naming the `package` to install.
fn on_path(program: &str, package: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("no `{program}` on PATH: install the {package} package"))
}

/// The names in `dir`, sorted. A temp directory of the script's shows among them.
fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("list {}: {err}", dir.display()))
        .map(|entry| entry.expect("a dir entry").file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The `afk` and `afkd` bodies in `dir`.
fn bodies(dir: &Path) -> (Vec<u8>, Vec<u8>) {
    (
        std::fs::read(dir.join("afk")).expect("read the installed afk"),
        std::fs::read(dir.join("afkd")).expect("read the installed afkd"),
    )
}

/// Asserts that the run succeeded and left `dir` holding the served pair of [`NEW_VERSION`],
/// both mode 0755, and nothing else.
fn assert_installed(ran: &Ran, dir: &Path, row: &str) {
    assert_eq!(ran.code, Some(0), "{row} installs: {ran:?}");
    assert_eq!(
        bodies(dir),
        (script(NEW_VERSION), afkd_script(NEW_VERSION)),
        "{row}: each installed binary is the served one"
    );
    for name in ["afk", "afkd"] {
        assert_eq!(mode_of(&dir.join(name)), 0o755, "{row}: {name}'s mode");
    }
    assert_eq!(names_in(dir), ["afk", "afkd"], "{row}: no temp dir is left");
}

/// Asserts that the run failed saying each of `said`, and left the pair of
/// [`Home::installed`] as it was, with no temp directory beside it.
fn assert_refused(ran: &Ran, home: &Home, said: &[&str], row: &str) {
    assert_eq!(ran.code, Some(1), "{row} is refused: {ran:?}");
    for text in said {
        assert!(ran.stderr.contains(text), "{row} says {text:?}: {ran:?}");
    }
    assert_eq!(
        bodies(&home.bin()),
        (script(OLD_VERSION), afkd_script(OLD_VERSION)),
        "{row}: neither installed binary is touched"
    );
    assert_eq!(
        names_in(&home.bin()),
        ["afk", "afkd"],
        "{row}: no temp dir is left"
    );
}

/// A release of [`NEW_VERSION`] served under `dir`.
fn new_release(dir: &str) -> Releases {
    Releases::release(dir, &script(NEW_VERSION), &afkd_script(NEW_VERSION))
}

/// A `uname` for the script that reports `os` and `machine`, as a shell function, since
/// busybox's shell may run its own applet past a fake on `PATH`.
fn fake_uname(os: &str, machine: &str) -> String {
    format!("uname() {{ case $1 in -s) echo {os} ;; -m) echo {machine} ;; esac; }}\n")
}

#[test]
fn a_fresh_install_puts_both_stable_binaries_in_the_local_bin() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::new();
        let releases = new_release(STABLE);

        let ran = shell.install(&home, &releases);

        assert_installed(&ran, &home.bin(), row);
        assert_eq!(
            releases.paths(),
            release_paths(STABLE),
            "{row}: SHA256SUMS, afk then afkd, all the newest stable's"
        );
        assert!(
            ran.stdout.contains(&format!(
                "Installed afk and afkd {NEW_VERSION} in {}.\n",
                home.bin().display()
            )),
            "{row} says what went where: {ran:?}"
        );
        assert_eq!(
            names_in(&home.root),
            [".local"],
            "{row}: nothing else in HOME"
        );
        assert_eq!(
            names_in(&home.root.join(".local")),
            ["bin"],
            "{row}: nothing else under ~/.local"
        );
    }
}

#[test]
fn a_tampered_sum_for_either_binary_replaces_neither() {
    let listed = "0123456789abcdef".repeat(4);
    for shell in Shell::both() {
        for tampered in [afk_asset(), afkd_asset()] {
            let row = format!("{}, a tampered sum for {tampered}", shell.name);
            let home = Home::installed();
            let (new_afk, new_afkd) = (script(NEW_VERSION), afkd_script(NEW_VERSION));
            let sum_of = |name: &str, body: &[u8]| {
                if name == tampered {
                    listed.clone()
                } else {
                    sha256(body)
                }
            };
            let releases = Releases::serve(vec![
                (
                    format!("{STABLE}/SHA256SUMS"),
                    sums(&[
                        (&sum_of(&afk_asset(), &new_afk), &afk_asset()),
                        (&sum_of(&afkd_asset(), &new_afkd), &afkd_asset()),
                    ]),
                ),
                (format!("{STABLE}/{}", afk_asset()), new_afk.clone()),
                (format!("{STABLE}/{}", afkd_asset()), new_afkd.clone()),
            ]);

            let ran = shell.install(&home, &releases);

            let got = sha256(if tampered == afk_asset() {
                &new_afk
            } else {
                &new_afkd
            });
            assert_refused(
                &ran,
                &home,
                &[&tampered, &listed, &got, "nothing was installed"],
                &row,
            );
        }
    }
}

#[test]
fn a_release_missing_its_second_binary_replaces_neither() {
    for shell in Shell::both() {
        let home = Home::installed();
        let new_afk = script(NEW_VERSION);
        let releases = Releases::serve(vec![
            (
                format!("{STABLE}/SHA256SUMS"),
                pair_sums(&new_afk, &afkd_script(NEW_VERSION)),
            ),
            (format!("{STABLE}/{}", afk_asset()), new_afk),
        ]);

        let ran = shell.install(&home, &releases);

        let url = format!("{}{STABLE}/{}", releases.base, afkd_asset());
        assert_refused(
            &ran,
            &home,
            &[&format!(
                "GET {url} answered HTTP 404; nothing was installed"
            )],
            shell.name,
        );
    }
}

#[test]
fn a_binary_that_does_not_run_replaces_neither() {
    for shell in Shell::both() {
        let home = Home::installed();
        let releases = Releases::release(STABLE, &script(NEW_VERSION), b"#!/bin/sh\nexit 1\n");

        let ran = shell.install(&home, &releases);

        let url = format!("{}{STABLE}/{}", releases.base, afkd_asset());
        assert_refused(
            &ran,
            &home,
            &[&format!(
                "the download from {url} does not run here; nothing was installed"
            )],
            shell.name,
        );
    }
}

#[test]
fn a_second_run_replaces_both_binaries() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::new();
        let old = Releases::release(STABLE, &script(OLD_VERSION), &afkd_script(OLD_VERSION));
        let first = shell.install(&home, &old);
        assert_eq!(first.code, Some(0), "{row}: the first run: {first:?}");

        let ran = shell.install(&home, &new_release(STABLE));

        assert_installed(&ran, &home.bin(), row);
    }
}

#[test]
fn a_missing_stable_release_points_at_the_nightly() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::installed();
        let releases = Releases::serve(Vec::new());

        let ran = shell.install(&home, &releases);

        assert_refused(
            &ran,
            &home,
            &[
                "no stable release is published yet",
                "nothing was installed",
                "| AFKD_VERSION=nightly sh",
            ],
            row,
        );
        assert_eq!(
            releases.paths(),
            [format!("{STABLE}/SHA256SUMS")],
            "{row}: no binary is fetched"
        );

        // A pinned version that is not there is a plain 404, not a missing stable release.
        let ran = shell.run(&home, &releases, &[("AFKD_VERSION", "v9.9.9")], "");
        assert_refused(&ran, &home, &["answered HTTP 404"], row);
        assert!(!ran.stderr.contains("nightly"), "{row}: {ran:?}");
    }
}

#[test]
fn the_nightly_and_a_pinned_version_are_fetched_from_their_tags() {
    for shell in Shell::both() {
        for (version, dir) in [("nightly", NIGHTLY), ("v0.3.0", "/download/v0.3.0")] {
            let row = format!("{}, AFKD_VERSION={version}", shell.name);
            let home = Home::installed();
            let releases = new_release(dir);
            // One trailing slash on the base is trimmed.
            let base = format!("{}/", releases.base);

            let ran = shell.run(
                &home,
                &releases,
                &[("AFKD_VERSION", version), ("AFKD_RELEASES_URL", &base)],
                "",
            );

            assert_installed(&ran, &home.bin(), &row);
            assert_eq!(releases.paths(), release_paths(dir), "{row}");
        }
    }
}

#[test]
fn each_machine_name_fetches_its_architectures_binaries() {
    for shell in Shell::both() {
        for (machine, arch) in [
            ("x86_64", "x86_64"),
            ("amd64", "x86_64"),
            ("aarch64", "aarch64"),
            ("arm64", "aarch64"),
        ] {
            let row = format!("{}, {machine}", shell.name);
            let home = Home::new();
            let (new_afk, new_afkd) = (script(NEW_VERSION), afkd_script(NEW_VERSION));
            let (cli_asset, daemon_asset) =
                (format!("afk-{arch}-linux"), format!("afkd-{arch}-linux"));
            let releases = Releases::serve(vec![
                (
                    format!("{STABLE}/SHA256SUMS"),
                    sums(&[
                        (&sha256(&new_afk), &cli_asset),
                        (&sha256(&new_afkd), &daemon_asset),
                    ]),
                ),
                (format!("{STABLE}/{cli_asset}"), new_afk),
                (format!("{STABLE}/{daemon_asset}"), new_afkd),
            ]);

            let ran = shell.run(&home, &releases, &[], &fake_uname("Linux", machine));

            assert_installed(&ran, &home.bin(), &row);
        }
    }
}

#[test]
fn an_unknown_machine_or_system_is_refused_by_name() {
    for shell in Shell::both() {
        for (os, machine, named) in [
            ("Linux", "riscv64", "riscv64"),
            ("Darwin", "arm64", "Darwin"),
        ] {
            let row = format!("{}, {os} on {machine}", shell.name);
            let home = Home::installed();
            let releases = new_release(STABLE);

            let ran = shell.run(&home, &releases, &[], &fake_uname(os, machine));

            assert_refused(&ran, &home, &[named, "nothing was installed"], &row);
            assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
        }
    }
}

#[test]
fn afkd_install_dir_names_another_directory() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::new();
        let dir = home.root.join("my tools 道具").join("bin");
        let named = dir.to_str().expect("a UTF-8 path");

        let ran = shell.run(
            &home,
            &new_release(STABLE),
            &[("AFKD_INSTALL_DIR", named)],
            "",
        );

        assert_installed(&ran, &dir, row);
        assert!(!home.bin().exists(), "{row}: ~/.local/bin is not made");
        assert!(
            ran.stdout
                .contains(&format!("  export PATH=\"{named}:$PATH\"\n")),
            "{row}: the PATH line names the dir: {ran:?}"
        );
    }
}

#[test]
fn a_directory_where_a_binary_goes_is_refused() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::new();
        std::fs::create_dir_all(home.bin().join("afkd")).expect("mk the dir in the way");
        write_executable(&home.bin().join("afk"), script(OLD_VERSION));
        let releases = new_release(STABLE);

        let ran = shell.install(&home, &releases);

        assert_eq!(ran.code, Some(1), "{row} is refused: {ran:?}");
        assert!(ran.stderr.contains("afkd is a directory"), "{row}: {ran:?}");
        assert_eq!(
            std::fs::read(home.bin().join("afk")).expect("read afk"),
            script(OLD_VERSION),
            "{row}: afk is untouched"
        );
        assert_eq!(names_in(&home.bin()), ["afk", "afkd"], "{row}: no temp dir");
        assert_eq!(
            names_in(&home.bin().join("afkd")),
            Vec::<String>::new(),
            "{row}: nothing is moved into the directory"
        );
        assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
    }
}

#[test]
fn a_malformed_variable_is_refused_before_any_request() {
    for shell in Shell::both() {
        for (name, value) in [
            ("AFKD_VERSION", "0.3.0"),
            ("AFKD_VERSION", "v0.3"),
            ("AFKD_VERSION", "v0.3.0.1"),
            ("AFKD_VERSION", "v0..3"),
            ("AFKD_VERSION", "v0.3.0-rc1"),
            ("AFKD_VERSION", "latest"),
            ("AFKD_RELEASES_URL", "ftp://releases.example/afkd"),
            ("AFKD_RELEASES_URL", "releases.example"),
        ] {
            let row = format!("{}, {name}={value}", shell.name);
            let home = Home::installed();
            let releases = new_release(STABLE);

            let ran = shell.run(&home, &releases, &[(name, value)], "");

            assert_refused(&ran, &home, &[&format!("{name} is '{value}'")], &row);
            assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
        }
    }
}

#[test]
fn the_path_line_is_printed_only_when_the_directory_is_off_path() {
    for shell in Shell::both() {
        let home = Home::new();
        let link = home.root.join("linked");
        std::fs::create_dir_all(home.bin()).expect("mk the install dir");
        symlink(home.bin(), &link).expect("link to the install dir");
        let export_line = |dir: &Path| format!("  export PATH=\"{}:$PATH\"\n", dir.display());
        let with = |dir: &Path| format!("{}:{}", shell.path, dir.display());

        for (row, install_dir, path, printed) in [
            ("off PATH", home.bin(), shell.path.clone(), true),
            ("on PATH", home.bin(), with(&home.bin()), false),
            (
                "on PATH with a trailing slash",
                home.bin(),
                with(&home.bin().join("")),
                false,
            ),
            (
                "a link whose target is on PATH with a trailing slash",
                link.clone(),
                with(&home.bin().join("")),
                false,
            ),
            (
                "a link whose target is on PATH",
                link.clone(),
                with(&home.bin()),
                false,
            ),
        ] {
            let row = format!("{}, {row}", shell.name);
            let named = install_dir.to_str().expect("a UTF-8 path");

            let ran = shell.run(
                &home,
                &new_release(STABLE),
                &[("AFKD_INSTALL_DIR", named), ("PATH", &path)],
                "",
            );

            assert_eq!(ran.code, Some(0), "{row} installs: {ran:?}");
            assert_eq!(
                ran.stdout.contains(&export_line(&install_dir)),
                printed,
                "{row}: {ran:?}"
            );
            assert_eq!(
                ran.stdout.contains("export PATH"),
                printed,
                "{row}: {ran:?}"
            );
        }
    }
}

#[test]
fn a_sums_file_missing_one_of_the_pair_names_it() {
    // The last row is a release for the other platform only, so `afk`, the first of the
    // pair, is named.
    let [other_afk, other_afkd] = other_assets().map(str::to_owned);
    for shell in Shell::both() {
        for (listed, missing) in [
            (vec![afk_asset()], afkd_asset()),
            (vec![afkd_asset()], afk_asset()),
            (vec![other_afk.clone(), other_afkd.clone()], afk_asset()),
        ] {
            let row = format!("{}, SHA256SUMS lists only {listed:?}", shell.name);
            let home = Home::installed();
            let sum = "a".repeat(64);
            let entries: Vec<(&str, &str)> = listed
                .iter()
                .map(|name| (sum.as_str(), name.as_str()))
                .collect();
            let sums_path = format!("{STABLE}/SHA256SUMS");
            let releases = Releases::serve(vec![(sums_path.clone(), sums(&entries))]);

            let ran = shell.install(&home, &releases);

            let refusal = format!(
                "{}{sums_path} lists no {missing}; nothing was installed",
                releases.base
            );
            assert_refused(&ran, &home, &[&refusal], &row);
            assert_eq!(releases.paths(), [sums_path], "{row}: no binary is fetched");
        }
    }
}

#[test]
fn an_install_directory_that_cannot_be_made_is_refused() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::installed();
        let file = home.root.join("file");
        std::fs::write(&file, "").expect("write the file in the way");
        let dir = file.join("bin");
        let named = dir.to_str().expect("a UTF-8 path");
        let releases = new_release(STABLE);

        let ran = shell.run(&home, &releases, &[("AFKD_INSTALL_DIR", named)], "");

        let refusal = format!("cannot write to {named}: set AFKD_INSTALL_DIR");
        assert_refused(&ran, &home, &[&refusal], row);
        assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
    }
}

#[test]
fn an_unwritable_install_directory_is_refused() {
    // SAFETY: `geteuid` takes no argument and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("SKIP: root writes a 0555 directory, so it cannot be made unwritable");
        return;
    }
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::installed();
        let releases = new_release(STABLE);
        let mode = std::fs::Permissions::from_mode;
        std::fs::set_permissions(home.bin(), mode(0o555)).expect("lock the install dir");

        let ran = shell.install(&home, &releases);

        std::fs::set_permissions(home.bin(), mode(0o755)).expect("unlock the install dir");
        let refusal = format!("cannot write to {}: set", home.bin().display());
        assert_refused(&ran, &home, &[&refusal], row);
        assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
    }
}

#[test]
fn a_relative_install_directory_is_made_absolute() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::new();
        // The script runs with `HOME` as its working directory.
        let dir = home.root.join("tools").join("bin");

        let ran = shell.run(
            &home,
            &new_release(STABLE),
            &[("AFKD_INSTALL_DIR", "tools/bin")],
            "",
        );

        assert_installed(&ran, &dir, row);
        for line in [
            format!(
                "Installed afk and afkd {NEW_VERSION} in {}.\n",
                dir.display()
            ),
            format!("  export PATH=\"{}:$PATH\"\n", dir.display()),
        ] {
            assert!(ran.stdout.contains(&line), "{row} prints {line:?}: {ran:?}");
        }
    }
}

#[test]
fn no_home_and_no_install_directory_is_refused() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::installed();
        let releases = new_release(STABLE);

        let ran = shell.run(&home, &releases, &[("HOME", "")], "");

        assert_refused(&ran, &home, &["HOME is not set: set AFKD_INSTALL_DIR"], row);
        assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
    }
}

#[test]
fn a_missing_download_or_checksum_tool_is_refused() {
    // In `dash` only: busybox's shell runs its own applets, whatever `PATH` holds.
    let shell = Shell::dash();
    for (left_out, said) in [
        ("wget", "needs curl or wget"),
        ("sha256sum", "needs sha256sum"),
    ] {
        let row = format!("{}, no {left_out}", shell.name);
        let home = Home::installed();
        let releases = new_release(STABLE);
        let kept: Vec<&str> = APPLETS
            .into_iter()
            .filter(|applet| *applet != left_out)
            .collect();
        let applets = applet_dir(&kept);
        let path = applets.path().to_str().expect("a UTF-8 path");

        let ran = shell.run(&home, &releases, &[("PATH", path)], "");

        assert_refused(&ran, &home, &[said, "nothing was installed"], &row);
        assert_eq!(releases.paths(), Vec::<String>::new(), "{row}: no request");
    }
}

#[test]
fn a_request_that_gets_no_answer_is_reported() {
    // A port that was just free, with nothing listening on it any more.
    let port = TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port();
    let base = format!("http://127.0.0.1:{port}");
    for shell in Shell::both() {
        let home = Home::installed();
        // Each downloader says why in its own words, which reach the user.
        let why = if shell.name == "dash" {
            "curl: (7)"
        } else {
            "Connection refused"
        };

        let ran = shell.run(
            &home,
            &new_release(STABLE),
            &[("AFKD_RELEASES_URL", &base)],
            "",
        );

        let refusal = format!("GET {base}{STABLE}/SHA256SUMS failed; nothing was installed");
        assert_refused(&ran, &home, &[why, &refusal], shell.name);
    }
}

#[test]
fn a_404_in_gnu_wgets_words_is_read() {
    // A `PATH` without `curl`, and a `wget` that answers as GNU's does.
    let applets = applet_dir(&APPLETS);
    let path = applets.path().to_str().expect("a UTF-8 path");
    let gnu_wget = "wget() { echo '2026-12-27 12:00:00 ERROR 404: Not Found.' >&2; return 8; }\n";
    for shell in Shell::both() {
        let home = Home::installed();

        let ran = shell.run(&home, &new_release(STABLE), &[("PATH", path)], gnu_wget);

        assert_refused(
            &ran,
            &home,
            &["no stable release is published yet"],
            shell.name,
        );
    }
}

/// An `mv` for the script that fails to rename onto a `name` and renames anything else.
fn failing_mv(name: &str) -> String {
    format!("mv() {{ case $3 in */{name}) return 1 ;; esac; command mv \"$@\"; }}\n")
}

#[test]
fn a_failed_first_rename_replaces_neither() {
    for shell in Shell::both() {
        let home = Home::installed();

        let ran = shell.run(&home, &new_release(STABLE), &[], &failing_mv("afkd"));

        let refusal = format!(
            "cannot replace {}; nothing was installed",
            home.bin().join("afkd").display()
        );
        assert_refused(&ran, &home, &[&refusal], shell.name);
    }
}

#[test]
fn a_failed_second_rename_says_afkd_was_replaced() {
    for shell in Shell::both() {
        let row = shell.name;
        let home = Home::installed();

        let ran = shell.run(&home, &new_release(STABLE), &[], &failing_mv("afk"));

        assert_eq!(ran.code, Some(1), "{row} fails: {ran:?}");
        let fault = format!(
            "cannot replace {}, though {} was replaced\n",
            home.bin().join("afk").display(),
            home.bin().join("afkd").display()
        );
        assert!(ran.stderr.contains(&fault), "{row}: {ran:?}");
        assert_eq!(
            bodies(&home.bin()),
            (script(OLD_VERSION), afkd_script(NEW_VERSION)),
            "{row}: only afkd is the new one"
        );
        assert_eq!(names_in(&home.bin()), ["afk", "afkd"], "{row}: no temp dir");
    }
}

#[test]
fn every_helper_mode_is_left_out_of_the_daemons_to_restart() {
    let helpers = [
        afkd_system::tools::PROXY_COMMAND,
        afkd_sandbox::NET_LAUNCHER,
        afkd_sandbox::NET_CONNECTOR,
        afkd_system::jail::JAIL_EVAL,
    ]
    .join(" | ");

    assert!(
        SCRIPT.contains(&format!("{helpers}) return 0 ;;")),
        "install.sh's is_helper lists {helpers:?}: a new or renamed helper mode goes there too"
    );
}

#[test]
fn a_running_daemon_is_named_until_it_is_restarted() {
    let home = Home::new();
    std::fs::create_dir_all(home.bin()).expect("mk the install dir");
    let exe = home.bin().join("afkd");
    copy_executable(&afkd_path(), &exe);
    let daemon_home = dir_with_config(NEUTRAL);
    let daemon = spawn_headless_from(&exe, daemon_home.path(), &[], &[]);
    // Beside it, a tool proxy of the same binary, connected to its socket and with its stdin
    // held open, so it stays up.
    let socket = home.root.join("s");
    let listener = UnixListener::bind(&socket).expect("bind the proxy's socket");
    let proxy = Daemon::new(
        Command::new(&exe)
            .arg("tool-proxy")
            .arg(&socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn the tool proxy"),
    );
    let _server_side = accept_within(&listener);

    // The second shell's run finds a daemon that was left from the first one's.
    for shell in Shell::both() {
        let row = shell.name;

        let ran = shell.install(&home, &new_release(STABLE));

        assert_eq!(ran.code, Some(0), "{row} installs: {ran:?}");
        let named: Vec<&str> = ran
            .stdout
            .lines()
            .filter(|line| line.starts_with("pid "))
            .collect();
        assert_eq!(
            named,
            [format!(
                "pid {} (afkd) runs the old afkd until it is restarted.",
                daemon.id()
            )],
            "{row} names the daemon and not its tool proxy, {}: {ran:?}",
            proxy.id()
        );
        assert!(proc_live(daemon.id() as i32), "{row}: the daemon runs on");
    }
}
