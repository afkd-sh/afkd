//! The daemon's **empty-cgroup guarantee** at final exit (ADR-0058).
//!
//! A supervisor guarantees nothing it transitively spawned outlives it. On the
//! `afkd_quit` path every drain has completed and every fire's process group has
//! been reaped, but a process can still be *pinned* inside the unit's cgroup
//! without being in afkd's process tree — an e2e test daemon whose `Drop` guard
//! was skipped by a SIGKILL, a tool orphaned by a watchdog. cgroup membership
//! survives reparenting, and systemd will not restart a unit until its cgroup is
//! empty, so such a straggler stalls the next self-update restart for the full
//! `TimeoutStopSec`. [`sweep_own_cgroup`] closes that hole: as afkd's last act it
//! SIGKILLs every other member of its own cgroup, so the restart is immediate.
//!
//! ## Why the `managed` guard is load-bearing
//!
//! The sweep is **catastrophic** if it runs for the wrong process. Under selfdev,
//! `cargo test` runs *inside* the `afkd.service` cgroup, so a test-spawned `afkd`
//! has a perfectly readable `/proc/self/cgroup` whose `cgroup.procs` holds cargo,
//! the shell, the real daemon, and the running `bcx` — an ungated sweep
//! at its drain would SIGKILL all of them. Neither the cgroup basename nor any
//! **environment** signal can tell the real daemon apart from a transient test
//! daemon: the test daemon is *also* under `afkd.service`, and env is inherited by
//! children. The discriminator must be something a transient `afkd` cannot carry
//! even in-cgroup. That is an explicit, non-inherited argv marker: the run-only
//! `--managed` flag the systemd unit sets in `ExecStart`. A harness- or
//! hand-spawned `afkd` never has it, so the sweep is inert everywhere except the
//! one managed daemon the operator opted in. The cost is that an operator who runs
//! `afkd` without `--managed` gets no sweep — documented, and the test-harness
//! `PR_SET_PDEATHSIG` plus the `bcx` post-step sweep still stop the common leak.

use std::fs;

use nix::sys::signal::{kill, Signal};
use nix::unistd::{getpid, Pid};

/// The PIDs in a cgroup's `cgroup.procs` body that are **not** `self_pid` — the
/// stragglers a supervisor must reap before it exits. Pure and total: the body is
/// one PID per line (the cgroup-v2 `cgroup.procs` format), blank and unparseable
/// lines are skipped, and `self_pid` is excluded so the caller never signals
/// itself. Duplicate lines are preserved as-is (the kernel never emits them; a
/// caller SIGKILLing the same pid twice is harmless).
pub(crate) fn cgroup_stragglers(procs_listing: &str, self_pid: i32) -> Vec<i32> {
    procs_listing
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .filter(|&pid| pid != self_pid)
        .collect()
}

/// SIGKILL every other member of this process's own cgroup, returning the reaped
/// PIDs — the daemon's final act on the `afkd_quit` path (ADR-0058).
///
/// **Gated on `managed`**: when `false` (every dev / test / harness / manual
/// `afkd`) this is a no-op returning `vec![]`, *even when `/proc/self/cgroup` is
/// perfectly readable* — see the module docs for why nothing weaker is safe. Only
/// a daemon the systemd unit launched with `--managed` ever sweeps.
///
/// Degrades silently to `vec![]` on any missing file, non-cgroup-v2 host, or read
/// error (dev runs, non-Linux, an unusual cgroup layout): the guarantee is a
/// backstop, never a hard dependency of the exit path.
pub fn sweep_own_cgroup(managed: bool) -> Vec<i32> {
    if !managed {
        // The explicit guard: a non-managed afkd is inert regardless of cgroup
        // readability, so a test daemon inside a selfdev `afkd.service` cgroup can
        // never SIGKILL cargo, the shell, or the real daemon alongside it.
        return Vec::new();
    }
    // coverage: Category-A effectful body — it reads the live `/proc`+`/sys`
    // pseudo-filesystems and SIGKILLs real PIDs, so it cannot run hermetically (a
    // `managed == true` sweep inside `cargo test` would kill cargo). All liftable
    // logic is `cgroup_stragglers`, unit-tested; the guard's inertness is proven by
    // the `sweep_own_cgroup(false)` test running live inside the test process.
    let Some(procs_path) = own_cgroup_procs_path() else {
        return Vec::new();
    };
    let Ok(listing) = fs::read_to_string(&procs_path) else {
        return Vec::new();
    };
    let stragglers = cgroup_stragglers(&listing, getpid().as_raw());
    for &pid in &stragglers {
        // Best-effort: a pid that exited between the read and here yields ESRCH,
        // which we ignore — it is already gone, which is the goal.
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
    stragglers
}

/// The path to this process's cgroup-v2 `cgroup.procs`, or `None` on any non-v2 /
/// unreadable layout. `/proc/self/cgroup` on a unified (v2) host is a single line
/// `0::<relpath>`; the `cgroup.procs` roster lives at
/// `/sys/fs/cgroup<relpath>/cgroup.procs`.
fn own_cgroup_procs_path() -> Option<std::path::PathBuf> {
    let content = fs::read_to_string("/proc/self/cgroup").ok()?;
    // The cgroup-v2 line has an empty controller and hierarchy id (`0::`); take its
    // relative path. A legacy v1-only host has no such line → None (degrade).
    let relpath = content.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(std::path::PathBuf::from(format!(
        "/sys/fs/cgroup{relpath}/cgroup.procs"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stragglers_excludes_self_and_keeps_the_rest() {
        // A realistic multi-pid roster with a trailing newline: self is dropped, every
        // other pid survives in order.
        let listing = "840500\n840514\n840511\n";
        assert_eq!(cgroup_stragglers(listing, 840500), vec![840514, 840511]);
    }

    #[test]
    fn stragglers_ignores_blank_and_garbage_lines() {
        // The parser must survive a truncated read / a stray blank line without
        // panicking or emitting a bogus pid.
        let listing = "\n123\n  \nnot-a-pid\n456\n";
        assert_eq!(cgroup_stragglers(listing, 999), vec![123, 456]);
    }

    #[test]
    fn stragglers_self_only_is_empty() {
        // The healthy exit case: afkd is the last member, so there is nothing to reap.
        assert!(cgroup_stragglers("840500\n", 840500).is_empty());
        assert!(cgroup_stragglers("", 840500).is_empty());
    }

    #[test]
    fn stragglers_tolerates_no_trailing_newline() {
        // A `cgroup.procs` body without a trailing newline still parses its last pid.
        assert_eq!(cgroup_stragglers("111\n222", 111), vec![222]);
    }

    #[test]
    fn unmanaged_sweep_is_inert_even_with_a_readable_cgroup() {
        // The round-1 guard proof: this runs *inside the live cargo-test process*,
        // which shares cargo's real, readable cgroup (holding cargo, the shell, and
        // maybe a daemon that runs them). `sweep_own_cgroup(false)` must return
        // `vec![]` and kill nothing, so a non-managed afkd is provably inert even when
        // `/proc/self/cgroup` is readable — exactly the hazard a test run has.
        //
        // We never call `sweep_own_cgroup(true)` in a test: it would SIGKILL cargo. The
        // managed real-kill branch is covered by `cgroup_stragglers` plus production.
        assert!(sweep_own_cgroup(false).is_empty());
    }
}
