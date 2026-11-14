//! End-to-end proof of **layer A** of the daemon-leak defense (ADR-0058): every
//! test-spawned `afkd` carries `PR_SET_PDEATHSIG(SIGKILL)`, so the **kernel** ends
//! it the instant its spawning thread dies — even when the [`Daemon`] `Drop` guard
//! is skipped (a `SIGKILL`ed / panicking / orphaned test binary never unwinds).
//!
//! What this defends against: a leaked test daemon has no exit condition and its
//! cgroup membership survives reparenting, so a test run started by afkd itself
//! pins the `afkd.service` cgroup open and stalls the next self-update restart for
//! the full `TimeoutStopSec`. Drop alone cannot close the hole — it only runs on orderly
//! unwind — so the kernel-level pdeathsig is the backstop.
//!
//! The test drives exactly the abnormal path Drop cannot reach: it spawns a real
//! daemon from a **dedicated thread**, **defuses** the `Daemon` guard
//! ([`Daemon::into_child`] leaks a bare `Child`, which — by documented std
//! behaviour — does *not* kill on drop), then lets that thread exit. Nothing in the
//! test reaps the daemon, so if it dies it can only be the kernel's pdeathsig doing
//! it. A survivor is the exact regression, and fails the test loudly.

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::common::*;

/// A minimal interval service whose first run touches the shared sentinel — the
/// signal that the daemon is fully up (past `execve` + the pdeathsig arming), so the
/// parent-death disposition is provably in force before we let the spawner exit.
const CONFIG: &str = r#"import "afkd"; import "service:interval"

worker :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      .ok(_) => {
        $ touch done.marker
      }
      .err(_) => { }
    }
  }
}
"#;

// The test deliberately leaks the raw `Child` without `wait()`ing it: the whole point
// is that *nothing in the test* reaps the daemon, so a death can only be the kernel's
// pdeathsig. The zombie is reaped by the test process at exit (its parent), or by init.
#[expect(
    clippy::zombie_processes,
    reason = "the test leaks the child, so only pdeathsig can kill it"
)]
#[test]
fn pdeathsig_kills_a_spawned_daemon_when_its_spawner_thread_exits() {
    let dir = dir_with_config(CONFIG);
    let dir_path = dir.path().to_path_buf();
    let (tx, rx) = mpsc::channel();

    // The spawning thread owns the daemon's whole lifetime. PR_SET_PDEATHSIG fires on
    // *this thread's* exit, so when it returns the kernel SIGKILLs the daemon — with no
    // Drop guard, no wait, nothing else that could reap it.
    let spawner = thread::spawn(move || {
        let daemon = spawn_headless(&dir_path, &[]);
        // Wait until the daemon has run (sentinel on disk): it is now provably past
        // exec and the pdeathsig arming, so the parent-death signal is armed.
        assert!(
            wait_for(&dir_path.join(DONE), Duration::from_secs(10)),
            "daemon never reached its sentinel"
        );
        // Defuse the Drop guard and leak the raw Child: std's `Child` does NOT kill on
        // drop, so from here nothing in the test can reap the daemon — only the kernel's
        // pdeathsig can end it once this thread exits.
        let child = Daemon::into_child(daemon);
        tx.send(child.id() as i32).expect("send daemon pid");
        // Thread returns; the bare `child` drops WITHOUT killing → the daemon is now
        // reachable only through pdeathsig.
    });

    let pid = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("daemon pid from spawner");
    spawner.join().expect("join spawner thread");

    // The spawning thread has exited, so the kernel must have SIGKILLed the daemon. Poll
    // for it to become non-live (dead, or a zombie awaiting the test-process parent's
    // reap) within a budget.
    let deadline = Instant::now() + Duration::from_secs(5);
    let gone = loop {
        if !proc_live(pid) {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(20));
    };

    if !gone {
        // A surviving live daemon is the exact leak this layer defends against. Kill it so
        // the host is not left with a straggler, then fail loudly.
        let _ = std::process::Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .status();
        panic!("daemon (pid {pid}) survived its spawner thread's exit — pdeathsig regressed");
    }
}
