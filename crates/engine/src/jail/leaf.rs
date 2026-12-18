//! Where a jail's cgroup leaves come from. A jail child cannot make a cgroup itself, so the
//! daemon that runs it does: a [`RemoteLeaves`] is asked for a leaf for one child, hands back
//! the open `cgroup.procs` the child joins, and removes the leaf when the child has left it.

use std::os::fd::OwnedFd;

/// A leaf made for one child: its number, and its open `cgroup.procs`, which the child writes
/// `0` into to join it.
#[derive(Debug)]
pub struct LeafGrant {
    /// The leaf's number, which [`RemoteLeaves::left`] is given.
    pub number: u64,
    /// The leaf's open `cgroup.procs`.
    pub procs: OwnedFd,
}

/// What makes a jail's cgroup leaves: a daemon's run scopes, or the channel to the daemon that
/// makes them.
pub trait RemoteLeaves: Send + Sync + std::fmt::Debug {
    /// A leaf for one child named by `token`, under the memory and swap ceilings in bytes
    /// `ceiling` asks for, an axis `None` where it asks for none. `None` is no leaf: the daemon
    /// caps nothing and nothing was asked.
    ///
    /// # Errors
    ///
    /// `Err` is why there is no leaf: a ceiling was asked for that cannot be enforced, or the
    /// leaf could not be made.
    fn enter(
        &self,
        token: &str,
        ceiling: (Option<u64>, Option<u64>),
    ) -> Result<Option<LeafGrant>, String>;

    /// Removes the leaf `leaf`, whose child has left it. Gives the memory ceiling in bytes of
    /// the leaf when the OOM killer killed in it, `None` when it killed nothing.
    ///
    /// # Errors
    ///
    /// `Err` is why not: the leaf is unknown.
    fn left(&self, leaf: u64) -> Result<Option<u64>, String>;

    /// Lets go of the leaf `leaf` without ending it: its child was detached, so the leaf lives
    /// until its last process exits or the daemon's unit stops. Nothing of it is read or killed.
    ///
    /// # Errors
    ///
    /// `Err` is why not: the leaf is unknown.
    fn released(&self, leaf: u64) -> Result<(), String>;
}

/// The source of a jail whose host makes no leaves.
#[derive(Debug)]
pub(crate) struct NoLeaves;

impl RemoteLeaves for NoLeaves {
    fn enter(
        &self,
        _token: &str,
        _ceiling: (Option<u64>, Option<u64>),
    ) -> Result<Option<LeafGrant>, String> {
        Err("this jail's host makes no cgroup leaves".to_owned())
    }

    fn left(&self, leaf: u64) -> Result<Option<u64>, String> {
        Err(format!("unknown leaf {leaf}"))
    }

    fn released(&self, leaf: u64) -> Result<(), String> {
        Err(format!("unknown leaf {leaf}"))
    }
}
