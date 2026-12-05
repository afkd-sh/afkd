//! `tools/timing-tests` runs the adversarial cases and nothing else, from the repo root, on
//! the target the gate built. The test runs a copy of the real script against a stub `cargo`,
//! which logs where it ran, the target dir it saw and its arguments, so it checks what the
//! script asks cargo for without building anything.
//!
//! The rig's `copy_executable` sets the exec bit on its copy whatever the source's mode is, so
//! the runs above cannot show that the script is committed executable. A test of its own asks
//! git for the tracked mode: the configuration runs `tools/timing-tests` as a command, and a
//! 100644 file fails there with "Permission denied".

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use tempfile::TempDir;

use crate::common::{copy_executable, write_executable};

/// The stub `cargo`: one log line of `pwd -P`, `CARGO_TARGET_DIR` or `-`, and its arguments,
/// tab-separated, then exit with `TIMING_STUB_STATUS`.
const CARGO_STUB: &str = r#"#!/bin/sh
printf '%s\t%s\t%s\n' "$(pwd -P)" "${CARGO_TARGET_DIR:--}" "$*" >> "$TIMING_STUB_LOG"
exit "$TIMING_STUB_STATUS"
"#;

/// A worktree in miniature: `repo/tools/timing-tests` is a copy of the real script.
struct Rig {
    _tmp: TempDir,
    repo: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonical tempdir");
        let repo = root.join("repo");
        let bin = root.join("bin");
        for dir in [repo.join("tools"), bin.clone()] {
            std::fs::create_dir_all(&dir).expect("mk rig dir");
        }
        let real = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/timing-tests");
        copy_executable(&real, &repo.join("tools/timing-tests"));
        write_executable(&bin.join("cargo"), CARGO_STUB);
        Self {
            log: root.join("cargo.log"),
            _tmp: tmp,
            repo,
            bin,
        }
    }

    /// `tools/timing-tests args…` from a dir that is not the repo root, with the stub cargo
    /// first on `PATH` and exiting `status`.
    fn run(&self, args: &[&str], status: &str) -> Output {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.bin.clone()];
        paths.extend(std::env::split_paths(&path));
        Command::new(self.repo.join("tools/timing-tests"))
            .args(args)
            .current_dir(self.repo.join("tools"))
            .env("PATH", std::env::join_paths(paths).expect("join PATH"))
            .env("TIMING_STUB_LOG", &self.log)
            .env("TIMING_STUB_STATUS", status)
            .env_remove("CARGO_TARGET_DIR")
            .stdin(Stdio::null())
            .output()
            .expect("run tools/timing-tests")
    }

    /// The stub cargo's calls: the working dir, the target dir (`-` for none) and the arguments.
    fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log).map_or_default(|text| {
            text.lines()
                .map(|line| line.split('\t').map(str::to_owned).collect())
                .collect()
        })
    }
}

/// A run's status and output, for a failure message.
fn describe(out: &Output) -> String {
    format!(
        "status {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn it_runs_one_cargo_test_of_the_cli_program_from_the_repo_root() {
    let rig = Rig::new();

    let out = rig.run(&[], "0");
    assert!(
        out.status.success(),
        "a green run failed:\n{}",
        describe(&out)
    );

    assert_eq!(
        rig.calls(),
        [[
            rig.repo.to_string_lossy().into_owned(),
            "-".to_owned(),
            "test --workspace --locked --test cli_tests -- adversarial::".to_owned(),
        ]],
        "the script's one cargo call is not the cli program's adversarial cases from the root:\n{}",
        describe(&out)
    );
}

#[test]
fn a_red_cargo_exit_status_passes_through() {
    let rig = Rig::new();

    let out = rig.run(&[], "101");

    assert_eq!(
        out.status.code(),
        Some(101),
        "a red cargo did not red the script:\n{}",
        describe(&out)
    );
    assert_eq!(rig.calls().len(), 1, "the script ran cargo more than once");
}

#[test]
fn the_script_is_tracked_executable() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args(["ls-files", "-s", "--", "tools/timing-tests"])
        .output()
        .unwrap_or_else(|e| panic!("cannot run `git ls-files` in {}: {e}", root.display()));
    assert!(
        output.status.success(),
        "`git ls-files` failed in {}: the gate needs a git checkout: {}",
        root.display(),
        String::from_utf8_lossy(&output.stderr)
    );

    let listing = String::from_utf8(output.stdout).expect("git lists UTF-8 paths");
    let lines: Vec<&str> = listing.lines().collect();
    assert!(
        lines.len() == 1 && lines[0].starts_with("100755 "),
        "tools/timing-tests is not tracked as one executable file (mode 100755); git printed:\n{listing}"
    );
}

#[test]
fn an_argument_is_refused_before_cargo_runs() {
    let rig = Rig::new();

    let out = rig.run(&["--nocapture"], "0");

    assert_eq!(
        out.status.code(),
        Some(2),
        "an argument was not refused:\n{}",
        describe(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("usage: tools/timing-tests"),
        "the refusal does not say the usage:\n{}",
        describe(&out)
    );
    assert_eq!(
        rig.calls(),
        Vec::<Vec<String>>::new(),
        "a refused run called cargo"
    );
}
