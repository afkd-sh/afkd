//! `tools/bcx`'s cold form builds in a fresh target of its own and clears it away. The test
//! runs a copy of the real script against a stub `cargo`, which records the target dir each
//! step sees and writes into it, so it checks where a cold build goes and that the build is
//! removed, green, red or killed, without building anything.
//!
//! The rig is a develop worktree in miniature: `repo/target` links to a shared dir holding one
//! sentinel file, as a run's `target/` links to its copy's cargo target. `TMPDIR` is a dir of
//! the test's own, and a stub `df` reports its free space, so the host's never decides a result.
//! The stub `sweep-test-daemons` only logs its arguments.
//!
//! `rust-toolchain.toml` in the rig pins `1.100.0`, and the stub `rustc` and `cargo clippy
//! --version` print the shapes the real ones do, so a bcx that checks its toolchain passes the
//! other tests unchanged.

use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::common::{copy_executable, proc_live, signal_child, write_executable};

/// Free space the stub `df` reports by default, in KiB: 16 GB, room for a cold build.
const ROOMY_KB: &str = "16000000";

/// The pin the rig's `rust-toolchain.toml` holds.
const PIN: &str = "1.100.0";

/// What the rig's stub `rustc -vV` prints by default: `rustc 1.100.0`'s output in shape, with a
/// 9-character short hash on its first line and the 40-character `commit-hash`.
const RUSTC_VV: &str = "\
rustc 1.100.0 (4a7e0b3d1 2026-11-19)
binary: rustc
commit-hash: 4a7e0b3d1c9f2e86a5b7d3c10f4e8a926b1d7c35
commit-date: 2026-11-19
host: x86_64-unknown-linux-gnu
release: 1.100.0
";

/// What the rig's stub `cargo clippy --version` prints by default: the first 10 characters of
/// [`RUSTC_VV`]'s `commit-hash` and its `commit-date`, as `rustc_tools_util` stamps them.
const CLIPPY_VERSION: &str = "clippy 0.1.100 (4a7e0b3d1c 2026-11-19)";

/// The stub `rustc`: it prints `BCX_STUB_RUSTC_VV` whatever it is asked.
const RUSTC_STUB: &str = r#"#!/bin/sh
printf '%s\n' "$BCX_STUB_RUSTC_VV"
"#;

/// The stub `cargo`. `clippy --version` prints `BCX_STUB_CLIPPY_VERSION` and is not logged.
/// Any other call writes `debug/<subcommand>` into `CARGO_TARGET_DIR` when one is set,
/// so a cleanup has real content to remove, and logs the physical target (`-` for none) and
/// its arguments. `BCX_STUB_FAIL=<subcommand>` makes that step exit 101; `BCX_STUB_HANG`
/// makes it record its pid and sleep in place of returning.
const CARGO_STUB: &str = r#"#!/bin/sh
if [ "$*" = "clippy --version" ]; then
  printf '%s\n' "$BCX_STUB_CLIPPY_VERSION"
  exit 0
fi
target=-
if [ -n "${CARGO_TARGET_DIR-}" ]; then
  mkdir -p "$CARGO_TARGET_DIR/debug"
  target=$(cd "$CARGO_TARGET_DIR" && pwd -P)
  : > "$target/debug/$1"
fi
printf '%s\t%s\n' "$target" "$*" >> "$BCX_STUB_LOG/cargo.log"
if [ "$1" = "${BCX_STUB_FAIL-}" ]; then exit 101; fi
if [ "$1" = "${BCX_STUB_HANG-}" ]; then
  echo $$ > "$BCX_STUB_LOG/hang.pid"
  exec sleep 60
fi
"#;

/// The stub `df -Pk`: the POSIX header and one line whose `Available` is `BCX_STUB_DF_KB`.
const DF_STUB: &str = r#"#!/bin/sh
echo "Filesystem 1024-blocks Used Available Capacity Mounted on"
echo "tmpfs 16777216 0 $BCX_STUB_DF_KB 0% /tmp"
"#;

/// The stub `sweep-test-daemons`: one line per call, its arguments tab-separated.
const SWEEP_STUB: &str = r#"#!/bin/sh
(IFS='	'; printf '%s\n' "$*") >> "$BCX_STUB_LOG/sweep.log"
"#;

/// One test's miniature worktree, with the paths its assertions read.
struct Rig {
    _tmp: TempDir,
    /// The worktree, with `tools/bcx` and `target` linked to [`Rig::shared`].
    repo: PathBuf,
    /// The linked target, physical.
    shared: PathBuf,
    /// The `TMPDIR`, physical.
    mem: PathBuf,
    /// Where the stubs log.
    logs: PathBuf,
    bin: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let root = std::fs::canonicalize(tmp.path()).expect("canonical tempdir");
        let repo = root.join("repo");
        let shared = root.join("shared");
        let mem = root.join("mem");
        let logs = root.join("logs");
        let bin = root.join("bin");
        for dir in [
            repo.join("tools"),
            shared.clone(),
            mem.clone(),
            logs.clone(),
            bin.clone(),
        ] {
            std::fs::create_dir_all(&dir).expect("mk rig dir");
        }
        let real = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/bcx");
        // A copy, not the checkout's own: `bcx` works in the repo its own dir sits in.
        copy_executable(&real, &repo.join("tools/bcx"));
        write_executable(&repo.join("tools/sweep-test-daemons"), SWEEP_STUB);
        std::os::unix::fs::symlink(&shared, repo.join("target")).expect("link target");
        std::fs::write(shared.join("sentinel"), "warm\n").expect("write sentinel");
        write_executable(&bin.join("cargo"), CARGO_STUB);
        write_executable(&bin.join("rustc"), RUSTC_STUB);
        std::fs::write(
            repo.join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = \"{PIN}\"\ncomponents = [\"rustfmt\", \"clippy\"]\n"),
        )
        .expect("write rust-toolchain.toml");
        write_executable(&bin.join("df"), DF_STUB);
        Self {
            _tmp: tmp,
            repo,
            shared,
            mem,
            logs,
            bin,
        }
    }

    /// `repo/tools/bcx args…`, with the stubs first on `PATH`, free space `df_kb`, the rig's
    /// `TMPDIR` and the pinned toolchain's version output. A cold bcx running this suite
    /// exports its own `CARGO_TARGET_DIR`, so it is removed here.
    fn command(&self, args: &[&str], df_kb: &str) -> Command {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.bin.clone()];
        paths.extend(std::env::split_paths(&path));
        let mut cmd = Command::new(self.repo.join("tools/bcx"));
        cmd.args(args)
            .current_dir(&self.repo)
            .env("PATH", std::env::join_paths(paths).expect("join PATH"))
            .env("TMPDIR", &self.mem)
            .env("BCX_STUB_LOG", &self.logs)
            .env("BCX_STUB_DF_KB", df_kb)
            .env("BCX_STUB_RUSTC_VV", RUSTC_VV)
            .env("BCX_STUB_CLIPPY_VERSION", CLIPPY_VERSION)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("BCX_STUB_FAIL")
            .env_remove("BCX_STUB_HANG")
            .stdin(Stdio::null());
        cmd
    }

    /// The stub cargo's calls, in order: the target it saw (`-` for none) and its arguments.
    fn calls(&self) -> Vec<(String, String)> {
        read_lines(&self.logs.join("cargo.log"))
            .into_iter()
            .map(|line| {
                let (target, args) = line.split_once('\t').expect("a cargo.log line has a tab");
                (target.to_owned(), args.to_owned())
            })
            .collect()
    }

    /// The stub sweep's calls, each one's arguments.
    fn sweeps(&self) -> Vec<Vec<String>> {
        read_lines(&self.logs.join("sweep.log"))
            .into_iter()
            .map(|line| line.split('\t').map(str::to_owned).collect())
            .collect()
    }

    /// The one target every cargo call saw; panics unless they all saw the same one.
    fn cold_target(&self) -> PathBuf {
        let calls = self.calls();
        let first = &calls.first().expect("cargo ran").0;
        assert!(
            calls.iter().all(|(target, _)| target == first),
            "cargo steps saw different targets: {calls:#?}"
        );
        assert_ne!(
            first, "-",
            "a cold bcx ran cargo with no CARGO_TARGET_DIR: {calls:#?}"
        );
        PathBuf::from(first)
    }

    /// Spawns bcx with its output piped and waits until the stub cargo is hanging in `step`.
    fn spawn_hung(&self, step: &str, group: bool) -> Child {
        let mut cmd = self.command(&[], ROOMY_KB);
        cmd.env("BCX_STUB_HANG", step)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if group {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().expect("spawn bcx");
        if !within(Duration::from_secs(10), || {
            self.logs.join("hang.pid").exists()
        }) {
            let _ = child.kill();
            let out = child.wait_with_output().expect("collect bcx output");
            panic!("the stub cargo never hung in {step}:\n{}", describe(&out));
        }
        child
    }

    /// The hanging stub cargo's pid.
    fn hung_pid(&self) -> i32 {
        std::fs::read_to_string(self.logs.join("hang.pid"))
            .expect("read hang.pid")
            .trim()
            .parse()
            .expect("hang.pid is a pid")
    }
}

/// The lines of `path`, or none when it does not exist.
fn read_lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path).map_or_default(|text| text.lines().map(str::to_owned).collect())
}

/// The sorted relative paths under `dir`, links listed and not followed.
fn listing(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            let rel = path.strip_prefix(base).expect("under base");
            out.push(rel.to_string_lossy().into_owned());
            if path.symlink_metadata().expect("lstat").is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Polls `pred` to a deadline at 20 ms cadence; whether it became true in `budget`.
fn within(budget: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if pred() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Waits up to `budget` for `child` to exit and collects its output; kills it and panics
/// with what it printed if it does not.
fn exit_within(mut child: Child, budget: Duration) -> Output {
    let exited = within(budget, || child.try_wait().expect("poll bcx").is_some());
    if !exited {
        let _ = child.kill();
    }
    let out = child.wait_with_output().expect("collect bcx output");
    assert!(
        exited,
        "bcx did not exit within {budget:?}:\n{}",
        describe(&out)
    );
    out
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

/// The subcommand of each call, with `--release` marked, in order.
fn steps(calls: &[(String, String)]) -> Vec<String> {
    calls
        .iter()
        .map(|(_, args)| {
            let sub = args.split(' ').next().unwrap_or_default();
            if args.contains("--release") {
                format!("{sub} --release")
            } else {
                sub.to_owned()
            }
        })
        .collect()
}

/// The test step's arguments: the whole workspace, less the adversarial cases, which
/// `tools/timing-tests` runs.
const TEST_ARGS: &str = "test --workspace --locked -- --skip adversarial::";

/// The arguments of the one `test` call, panicking unless there is exactly one.
fn test_args(calls: &[(String, String)]) -> &str {
    let tests: Vec<&str> = calls
        .iter()
        .map(|(_, args)| args.as_str())
        .filter(|args| args.split(' ').next() == Some("test"))
        .collect();
    assert!(
        matches!(tests.as_slice(), [_]),
        "bcx did not run one test step: {calls:#?}"
    );
    tests[0]
}

#[test]
fn a_cold_bcx_builds_in_a_fresh_target_under_tmpdir_and_removes_it() {
    let rig = Rig::new();
    let before = listing(&rig.repo);

    let out = rig.command(&[], ROOMY_KB).output().expect("run bcx");
    assert!(
        out.status.success(),
        "a green cold bcx failed:\n{}",
        describe(&out)
    );

    let calls = rig.calls();
    assert_eq!(
        steps(&calls),
        ["fmt", "clippy", "doc", "build", "test", "build --release"],
        "a cold bcx ran other steps than the gate's:\n{}",
        describe(&out)
    );
    assert_eq!(
        test_args(&calls),
        TEST_ARGS,
        "a cold bcx's test step does not leave the adversarial cases out"
    );
    let cold = rig.cold_target();
    assert_eq!(
        cold.parent(),
        Some(rig.mem.as_path()),
        "the cold target is not in TMPDIR"
    );
    let name = cold
        .file_name()
        .expect("cold target name")
        .to_string_lossy();
    assert!(
        name.starts_with("bcx-cold."),
        "the cold target is named {name}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains(&format!("bcx: cold target {}", cold.display())),
        "bcx did not say where it builds:\n{}",
        describe(&out)
    );

    assert!(
        !cold.exists(),
        "bcx left its cold target {}",
        cold.display()
    );
    assert_eq!(
        listing(&rig.mem),
        Vec::<String>::new(),
        "bcx left files in TMPDIR"
    );
    assert_eq!(
        std::fs::read_link(rig.repo.join("target")).expect("target is still a link"),
        rig.shared,
        "bcx changed the worktree's target link"
    );
    assert_eq!(
        listing(&rig.shared),
        ["sentinel"],
        "bcx wrote into the linked target"
    );
    assert_eq!(listing(&rig.repo), before, "bcx wrote into the worktree");
    let cold_arg = cold.to_string_lossy().into_owned();
    assert!(
        matches!(rig.sweeps().as_slice(), [args] if args.len() == 2 && args[1] == cold_arg),
        "bcx did not sweep the cold target once: {:?}",
        rig.sweeps()
    );
}

#[test]
fn a_red_step_still_removes_the_cold_target() {
    let rig = Rig::new();

    let out = rig
        .command(&[], ROOMY_KB)
        .env("BCX_STUB_FAIL", "clippy")
        .output()
        .expect("run bcx");
    assert_eq!(
        out.status.code(),
        Some(101),
        "a red clippy did not red bcx:\n{}",
        describe(&out)
    );

    assert_eq!(
        steps(&rig.calls()),
        ["fmt", "clippy"],
        "bcx ran on past a red step"
    );
    let cold = rig.cold_target();
    assert!(
        !cold.exists(),
        "a red bcx left its cold target {}",
        cold.display()
    );
    assert_eq!(
        listing(&rig.mem),
        Vec::<String>::new(),
        "a red bcx left files in TMPDIR"
    );
    assert_eq!(
        listing(&rig.shared),
        ["sentinel"],
        "a red bcx wrote into the linked target"
    );
}

#[test]
fn a_bcx_killed_in_its_test_step_stops_the_tests_and_removes_the_cold_target() {
    let rig = Rig::new();
    let child = rig.spawn_hung("test", false);
    let hung = rig.hung_pid();

    // TERM bcx alone: the tests run in a session of their own, so they do not see it.
    signal_child(&child, libc::SIGTERM);
    let out = exit_within(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(143),
        "a TERMed bcx did not exit as killed:\n{}",
        describe(&out)
    );

    assert!(
        within(Duration::from_secs(5), || !proc_live(hung)),
        "bcx left its test step (pid {hung}) running"
    );
    let cold = rig.cold_target();
    let cold_arg = cold.to_string_lossy().into_owned();
    assert!(
        rig.sweeps()
            .iter()
            .any(|args| args.get(1) == Some(&cold_arg)),
        "a killed bcx did not sweep the cold target: {:?}",
        rig.sweeps()
    );
    assert!(
        !cold.exists(),
        "a killed bcx left its cold target {}",
        cold.display()
    );
    assert_eq!(
        listing(&rig.mem),
        Vec::<String>::new(),
        "a killed bcx left files in TMPDIR"
    );
}

#[test]
fn a_bcx_whose_group_is_killed_in_a_step_removes_the_cold_target() {
    let rig = Rig::new();
    let child = rig.spawn_hung("clippy", true);

    // TERM the whole group, as Ctrl-C or a stopped run does.
    let pgid = child.id() as libc::pid_t;
    // SAFETY: `kill` with the group id of a live child that leads its own group, and a valid
    // signal number.
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let out = exit_within(child, Duration::from_secs(10));
    assert_eq!(
        out.status.code(),
        Some(143),
        "a TERMed bcx did not exit as killed:\n{}",
        describe(&out)
    );

    let cold = rig.cold_target();
    assert!(
        !cold.exists(),
        "a killed bcx left its cold target {}",
        cold.display()
    );
    assert_eq!(
        listing(&rig.mem),
        Vec::<String>::new(),
        "a killed bcx left files in TMPDIR"
    );
}

#[test]
fn low_free_space_under_tmpdir_builds_in_bcx_cold_and_removes_it() {
    let rig = Rig::new();

    // About 1.07 GB free.
    let out = rig.command(&[], "1048576").output().expect("run bcx");
    assert!(
        out.status.success(),
        "a green cold bcx failed:\n{}",
        describe(&out)
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("1.1 GB free")
            && stderr.contains("less than the 6 GB")
            && stderr.contains("bcx-cold"),
        "bcx did not say it builds outside TMPDIR:\n{}",
        describe(&out)
    );
    let cold = rig.cold_target();
    assert_eq!(
        cold.parent(),
        Some(rig.shared.join("bcx-cold").as_path()),
        "the fallback target is not under the usual target's bcx-cold/"
    );
    assert_eq!(
        listing(&rig.shared),
        ["sentinel"],
        "bcx left its fallback target or bcx-cold/"
    );
    assert_eq!(
        listing(&rig.mem),
        Vec::<String>::new(),
        "bcx left files in TMPDIR"
    );
}

#[test]
fn a_warm_bcx_keeps_the_ambient_target() {
    let rig = Rig::new();

    let out = rig
        .command(&["--warm"], ROOMY_KB)
        .output()
        .expect("run bcx");
    assert!(
        out.status.success(),
        "a green warm bcx failed:\n{}",
        describe(&out)
    );

    let calls = rig.calls();
    assert_eq!(
        steps(&calls),
        ["fmt", "clippy", "doc", "build", "test", "build --release"],
        "a warm bcx ran other steps than the gate's"
    );
    assert_eq!(
        test_args(&calls),
        TEST_ARGS,
        "a warm bcx's test step does not leave the adversarial cases out"
    );
    assert!(
        calls.iter().all(|(target, _)| target == "-"),
        "a warm bcx set a target dir: {calls:#?}"
    );
    assert!(
        matches!(rig.sweeps().as_slice(), [args] if args.len() == 1 && args[0].is_empty()),
        "a warm bcx did not sweep once, bare: {:?}",
        rig.sweeps()
    );
}

/// Runs bcx with the stub toolchain's outputs overridden, and asserts it refuses at once:
/// exit 1, a `bcx:` line on stderr holding every one of `mentions` and `rust-toolchain.toml`,
/// no cargo step run and nothing left in `TMPDIR`.
fn assert_refused(rig: &Rig, args: &[&str], rustc_vv: &str, clippy: &str, mentions: &[&str]) {
    let out = rig
        .command(args, ROOMY_KB)
        .env("BCX_STUB_RUSTC_VV", rustc_vv)
        .env("BCX_STUB_CLIPPY_VERSION", clippy)
        .output()
        .expect("run bcx");
    assert_eq!(
        out.status.code(),
        Some(1),
        "bcx did not refuse the toolchain:\n{}",
        describe(&out)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("bcx: "),
        "bcx did not say why on stderr:\n{}",
        describe(&out)
    );
    for needle in mentions.iter().chain(&["rust-toolchain.toml"]) {
        assert!(
            stderr.contains(needle),
            "the refusal does not mention `{needle}`:\n{}",
            describe(&out)
        );
    }
    assert_eq!(
        rig.calls(),
        [],
        "bcx ran a cargo step on a refused toolchain"
    );
    assert_eq!(
        listing(&rig.mem),
        Vec::<String>::new(),
        "a refused bcx left files in TMPDIR"
    );
}

#[test]
fn an_unstamped_clippy_of_the_pinned_release_passes() {
    let rig = Rig::new();

    let out = rig
        .command(&[], ROOMY_KB)
        .env("BCX_STUB_CLIPPY_VERSION", "clippy 0.1.100")
        .output()
        .expect("run bcx");
    assert!(
        out.status.success(),
        "an unstamped clippy of the pin was refused:\n{}",
        describe(&out)
    );
}

#[test]
fn a_rustc_of_another_release_is_refused_before_any_step() {
    let rig = Rig::new();
    let other = RUSTC_VV.replace("release: 1.100.0", "release: 1.99.1");

    let out = rig
        .command(&[], ROOMY_KB)
        .env("BCX_STUB_RUSTC_VV", &other)
        .output()
        .expect("run bcx");
    assert_eq!(
        out.status.code(),
        Some(1),
        "bcx did not refuse the toolchain:\n{}",
        describe(&out)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim_end(),
        "bcx: `rustc -vV` printed release `1.99.1`, not the pin 1.100.0: install 1.100.0, or \
         move the pin in rust-toolchain.toml",
        "the refusal's text changed"
    );
    assert_eq!(
        rig.calls(),
        [],
        "bcx ran a cargo step on a refused toolchain"
    );
}

#[test]
fn a_warm_bcx_with_another_rustc_is_refused_before_any_step() {
    let rig = Rig::new();
    let other = RUSTC_VV.replace("release: 1.100.0", "release: 1.98.0");

    assert_refused(
        &rig,
        &["--warm"],
        &other,
        CLIPPY_VERSION,
        &["rustc -vV", "1.98.0", PIN],
    );
}

#[test]
fn a_clippy_of_another_minor_is_refused_before_any_step() {
    let rig = Rig::new();

    assert_refused(
        &rig,
        &[],
        RUSTC_VV,
        "clippy 0.1.99 (4a7e0b3d1c 2026-11-19)",
        &["cargo clippy --version", "clippy 0.1.99", PIN],
    );
}

#[test]
fn a_clippy_whose_hash_diverges_from_rustcs_is_refused_before_any_step() {
    let rig = Rig::new();

    // The first nine characters are rustc's short hash, the tenth is not rustc's.
    assert_refused(
        &rig,
        &[],
        RUSTC_VV,
        "clippy 0.1.100 (4a7e0b3d10 2026-11-19)",
        &["cargo clippy --version", "4a7e0b3d10", PIN],
    );
}

#[test]
fn a_clippy_of_another_date_is_refused_before_any_step() {
    let rig = Rig::new();

    assert_refused(
        &rig,
        &[],
        RUSTC_VV,
        "clippy 0.1.100 (4a7e0b3d1c 2026-11-20)",
        &["cargo clippy --version", "2026-11-20", PIN],
    );
}

#[test]
fn a_toolchain_file_without_one_pin_is_refused_before_any_step() {
    let rig = Rig::new();
    let file = rig.repo.join("rust-toolchain.toml");

    for text in [
        "[toolchain]\ncomponents = [\"clippy\"]\n",
        "[toolchain]\nchannel = \"stable\"\n",
    ] {
        std::fs::write(&file, text).expect("rewrite rust-toolchain.toml");
        assert_refused(&rig, &[], RUSTC_VV, CLIPPY_VERSION, &["channel"]);
    }
}
