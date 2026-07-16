//! End-to-end proof of **layer B** of the daemon-leak defense (ADR-0058):
//! `tools/sweep-test-daemons` kills and reports a leftover `<root>/target/*/afkd`
//! process, and — crucially — spares a differently-pathed control with the same
//! name. This is the post-`cargo test` cleanup `bcx` runs so a watchdog-orphaned
//! test daemon can never survive the step.
//!
//! Rather than run a real 10-minute daemon, the test stands in two long-lived
//! `sleep` binaries **renamed `afkd`** (so they share a running daemon's comm,
//! the exact ambiguity the sweep's path-precision must resolve): one at the
//! swept path `<tmp>/target/debug/afkd`, one control at `<tmp>/other/afkd`.
//!
//! The group-kill leg (the `setsid` + pgid watchdog in `bcx`, 600s) is validated by
//! construction and a green `bcx`, not a ten-minute test — the standard treatment
//! for watchdog timing.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use common::{pid_present, proc_live};
use tempfile::TempDir;

/// The absolute path to `tools/sweep-test-daemons` (workspace-root `tools/`, from the
/// `cli` crate's manifest dir). Breaks loudly if the tool moves rather than passing.
fn sweep_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/sweep-test-daemons")
}

/// The first `sleep` on `PATH` — the stand-in binary the test renames to `afkd` so it
/// shares a running daemon's comm. Absolute so the copy's `/proc/<pid>/exe`
/// resolves back to the target path we planted it at.
fn sleep_path() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("sleep"))
        .find(|p| p.is_file())
        .expect("`sleep` on PATH")
}

/// Copy `sleep` to `<dir>/afkd`, marking it executable, and spawn it as a long-lived
/// process — a daemon stand-in whose comm is `afkd` and whose exe lives at that path.
fn plant_afkd(dir: &Path) -> Child {
    std::fs::create_dir_all(dir).expect("mk afkd dir");
    let bin = dir.join("afkd");
    std::fs::copy(sleep_path(), &bin).expect("copy sleep → afkd");
    // `fs::copy` carries the source's mode on Unix, so the copy is already executable.
    Command::new(&bin)
        .arg("600")
        .spawn()
        .expect("spawn planted afkd")
}

/// Poll `pred` to a deadline at 20 ms cadence; whether it became true in `budget`.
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
    // `~/.local/bin/afkd` / `afkd top` stand-in the sweep must never touch.
    let control_dir = root.path().join("other");

    let mut swept = plant_afkd(&target_dir);
    let mut control = plant_afkd(&control_dir);
    let swept_pid = swept.id() as i32;
    let control_pid = control.id() as i32;

    // Both must be up (visible to `pgrep`) before the sweep runs, or the test would
    // race the exec and prove nothing.
    assert!(
        within(Duration::from_secs(5), || pid_present(swept_pid)
            && pid_present(control_pid)),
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
