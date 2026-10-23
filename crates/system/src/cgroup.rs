//! The daemon's empty-cgroup guarantee at final exit (ADR-0058): a process can stay
//! pinned in the unit's cgroup outside afkd's process tree, and systemd will not restart
//! a unit until its cgroup is empty, so [`sweep_own_cgroup`] SIGKILLs every other member
//! as afkd's last act.
//!
//! Neither the cgroup name nor the inherited environment can tell the two apart; only the
//! `--managed` argv flag the systemd unit sets can.

use std::fs;

use nix::sys::signal::{kill, Signal};
use nix::unistd::{getpid, Pid};

/// The PIDs in a `cgroup.procs` body other than `self_pid`, skipping blank and
/// unparseable lines.
pub(crate) fn cgroup_stragglers(procs_listing: &str, self_pid: i32) -> Vec<i32> {
    procs_listing
        .lines()
        .filter_map(|line| line.trim().parse::<i32>().ok())
        .filter(|&pid| pid != self_pid)
        .collect()
}

/// SIGKILL every other member of this process's own cgroup, returning the reaped PIDs. A
/// no-op unless `managed`, however readable the cgroup is; on a missing file or a non-v2
/// host it degrades to `vec![]`, since this is a backstop, never a dependency of exit.
pub fn sweep_own_cgroup(managed: bool) -> Vec<i32> {
    if !managed {
        // The explicit guard; see the module docs.
        return Vec::new();
    }
    // coverage: reads the live `/proc` and `/sys` and SIGKILLs real PIDs, which cannot run
    // inside `cargo test`; the logic is `cgroup_stragglers`, and the guard's inertness is
    // tested live.
    let Some(procs_path) = own_cgroup_procs_path() else {
        return Vec::new();
    };
    let Ok(listing) = fs::read_to_string(&procs_path) else {
        return Vec::new();
    };
    let stragglers = cgroup_stragglers(&listing, getpid().as_raw());
    for &pid in &stragglers {
        // A pid that exited since the read gives ESRCH: already gone, which is the goal.
        let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
    }
    stragglers
}

/// This process's cgroup-v2 `cgroup.procs` path, `/sys/fs/cgroup<relpath>/cgroup.procs`
/// from the `0::<relpath>` line, or `None` on any other layout.
fn own_cgroup_procs_path() -> Option<std::path::PathBuf> {
    let content = fs::read_to_string("/proc/self/cgroup").ok()?;
    // A v1-only host has no `0::` line, so this degrades to `None`.
    let relpath = content.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(std::path::PathBuf::from(format!(
        "/sys/fs/cgroup{relpath}/cgroup.procs"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stragglers_per_listing() {
        // (the `cgroup.procs` body, afkd's own pid, what is left to reap). The parser
        // must survive a truncated read or a stray blank line without panicking or
        // emitting a bogus pid.
        let cases: [(&str, i32, Vec<i32>); 5] = [
            // A realistic roster: self is dropped, every other pid survives in order.
            ("840500\n840514\n840511\n", 840500, vec![840514, 840511]),
            ("\n123\n  \nnot-a-pid\n456\n", 999, vec![123, 456]),
            // The healthy exit: afkd is the last member, so there is nothing to reap.
            ("840500\n", 840500, vec![]),
            ("", 840500, vec![]),
            ("111\n222", 111, vec![222]),
        ];
        for (listing, self_pid, expected) in cases {
            assert_eq!(
                cgroup_stragglers(listing, self_pid),
                expected,
                "{listing:?}"
            );
        }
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
