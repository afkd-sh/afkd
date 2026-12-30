//! End-to-end proof of **layer B** of the daemon-leak defense (ADR-0058):
//! `tools/sweep-test-daemons` kills and reports a leftover `<root>/target/*/afkd`
//! process, and — crucially — spares a differently-pathed control with the same
//! name. This is the post-`cargo test` cleanup `bcx` runs so a watchdog-orphaned
//! test daemon can never survive the step.
//!
//! Rather than run a real 10-minute daemon, the test stands in two long-lived copies
//! of **this test binary renamed `afkd`**, each re-run into [`planted_afkd_stand_in`]
//! (so they share a running daemon's comm, the exact ambiguity the sweep's
//! path-precision must resolve): one at the swept path `<tmp>/target/debug/afkd`, one
//! control at `<tmp>/other/afkd`. A copied `sleep` would not do: where `sleep` is a
//! multicall binary that picks its program by its own name (Rust coreutils), it dies
//! at once under any other. The sweep must take the first and leave the second —
//! proving it keys off the real `/proc/<pid>/exe` path, never the bare name a
//! production daemon or `afk top` session also carries.
//!
//! The group-kill leg (the `setsid` + pgid watchdog in `bcx`, 600s) is validated by
//! construction and a green `bcx`, not a ten-minute test — the standard treatment
//! for watchdog timing.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::common::{copy_executable, proc_live};

/// The absolute path to `tools/sweep-test-daemons` (workspace-root `tools/`, from the
/// `cli` crate's manifest dir). Breaks loudly if the tool moves rather than passing.
fn sweep_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/sweep-test-daemons")
}

/// Set on a planted stand-in's environment; the stand-in test sleeps only under it.
const STAND_IN: &str = "AFKD_SWEEP_STAND_IN";

/// Not a test: the body of the daemon stand-in [`plant_afkd`] runs. Under [`STAND_IN`]
/// it sleeps out the 600 s a leaked daemon would; anywhere else, as under
/// `cargo test -- --ignored`, it returns at once.
#[test]
#[ignore = "the sweep test's planted afkd stand-in; plant_afkd runs it"]
fn planted_afkd_stand_in() {
    if std::env::var_os(STAND_IN).is_some() {
        std::thread::sleep(Duration::from_secs(600));
    }
}

/// Copies this test binary to `<dir>/afkd` and runs it as the long-lived stand-in
/// ([`planted_afkd_stand_in`]): its comm is `afkd` and its exe is that path, on any
/// host — a copied `sleep` is not, where `sleep` is a multicall binary that picks its
/// program by name (Rust coreutils).
fn plant_afkd(dir: &Path) -> Child {
    std::fs::create_dir_all(dir).expect("mk afkd dir");
    let bin = dir.join("afkd");
    copy_executable(&std::env::current_exe().expect("test binary path"), &bin);
    // libtest's own chatter goes nowhere, not into this test's output.
    Command::new(&bin)
        .args(["sweep::planted_afkd_stand_in", "--exact", "--ignored"])
        .env(STAND_IN, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn planted afkd")
}

/// Whether `pid` is a live process executing `bin` — what the sweep's `pgrep -x afkd`
/// and `/proc/<pid>/exe` match will see. A bare signal-0 probe also passes for a
/// zombie and for a child between fork and exec.
fn runs_as(pid: i32, bin: &Path) -> bool {
    proc_live(pid) && std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|exe| exe == bin)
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

#[test]
fn sweeps_a_target_afkd_and_spares_a_differently_pathed_one() {
    let root = TempDir::new().expect("tempdir");
    // The leaked test daemon: exactly `<root>/target/<profile>/afkd`.
    let target_dir = root.path().join("target").join("debug");
    // The control: same binary, same name, a path OUTSIDE `target/` — a production
    // `~/.local/bin/afkd` / `afk top` stand-in the sweep must never touch.
    let control_dir = root.path().join("other");

    let mut swept = plant_afkd(&target_dir);
    let mut control = plant_afkd(&control_dir);
    let swept_pid = swept.id() as i32;
    let control_pid = control.id() as i32;
    // The kernel reports the physical path, and the temp dir may sit behind a symlink.
    let swept_bin = std::fs::canonicalize(target_dir.join("afkd")).expect("swept afkd path");
    let control_bin = std::fs::canonicalize(control_dir.join("afkd")).expect("control afkd path");

    // Both must be up (visible to `pgrep`) before the sweep runs, or the test would
    // race the exec and prove nothing.
    assert!(
        within(Duration::from_secs(5), || runs_as(swept_pid, &swept_bin)
            && runs_as(control_pid, &control_bin)),
        "planted afkd processes never came up"
    );

    let out = Command::new(sweep_script())
        .arg(root.path())
        .output()
        .expect("run sweep-test-daemons");
    assert!(
        out.status.success(),
        "sweep exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);

    // The target was swept: reported by pid, and gone (dead or a zombie awaiting our
    // reap) within a budget.
    assert!(
        stdout.contains(&swept_pid.to_string()),
        "sweep did not report the target pid {swept_pid}; stdout=\n{stdout}"
    );
    assert!(
        within(Duration::from_secs(5), || !proc_live(swept_pid)),
        "sweep left the target afkd (pid {swept_pid}) alive; stdout=\n{stdout}"
    );
    let _ = swept.wait(); // reap the zombie we (via the sweep) killed

    // The control — same name, different path — survived untouched and is not reported.
    assert!(
        proc_live(control_pid),
        "sweep killed the control afkd (pid {control_pid}) — path precision failed"
    );
    assert!(
        !stdout.contains(&control_pid.to_string()),
        "sweep reported the control pid {control_pid}; stdout=\n{stdout}"
    );

    // Clean up the control so the test host is left with no straggler.
    let _ = control.kill();
    let _ = control.wait();
}

#[test]
fn a_target_dir_passed_second_is_swept_in_place_of_root_target() {
    let root = TempDir::new().expect("tempdir");
    // A cold bcx's own target dir, passed through a link the sweep must resolve.
    let cold_dir = root.path().join("cold").join("debug");
    let link = root.path().join("cold-link");
    std::os::unix::fs::symlink(root.path().join("cold"), &link).expect("link the cold target");
    // The control: `<root>/target/<profile>/afkd`, which the sweep reads only when no target
    // dir is passed.
    let control_dir = root.path().join("target").join("debug");

    let mut swept = plant_afkd(&cold_dir);
    let mut control = plant_afkd(&control_dir);
    let swept_pid = swept.id() as i32;
    let control_pid = control.id() as i32;
    let swept_bin = std::fs::canonicalize(cold_dir.join("afkd")).expect("swept afkd path");
    let control_bin = std::fs::canonicalize(control_dir.join("afkd")).expect("control afkd path");
    assert!(
        within(Duration::from_secs(5), || runs_as(swept_pid, &swept_bin)
            && runs_as(control_pid, &control_bin)),
        "planted afkd processes never came up"
    );

    let out = Command::new(sweep_script())
        .arg(root.path())
        .arg(&link)
        .output()
        .expect("run sweep-test-daemons");
    assert!(
        out.status.success(),
        "sweep exited non-zero: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(
        stdout.contains(&swept_pid.to_string()),
        "sweep did not report the cold target's pid {swept_pid}; stdout=\n{stdout}"
    );
    assert!(
        within(Duration::from_secs(5), || !proc_live(swept_pid)),
        "sweep left the cold target's afkd (pid {swept_pid}) alive; stdout=\n{stdout}"
    );
    let _ = swept.wait();

    let control_alive = proc_live(control_pid);
    let _ = control.kill();
    let _ = control.wait();
    assert!(
        control_alive,
        "sweep killed <root>/target's afkd (pid {control_pid}) though a target dir was passed"
    );
    assert!(
        !stdout.contains(&control_pid.to_string()),
        "sweep reported the control pid {control_pid}; stdout=\n{stdout}"
    );
}
