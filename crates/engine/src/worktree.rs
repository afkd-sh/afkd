//! The worktree seam: creating and tearing down isolated working copies.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: the real `git worktree` work lives in the effectful adapter crate.
//! Keeping the definition here (and the implementation there) makes the
//! dependency arrow physically prevent effectful code from leaking into the
//! interpreter.

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::context::RunToken;

/// The **backing store** an isolated working copy needs reachable to persist its
/// work (ADR-0015 §1.2/§5/§6): a copy's working tree lives in [`Worktree::path`],
/// but the store it commits into lives **outside** that dir and is invisible under
/// deny-by-default confinement, so the adapter that creates the copy must contribute
/// the store's directories to a confined spawn alongside the working tree.
///
/// This is a **generic structural shape**: a set of directories granted
/// **read-write** plus a set of subpaths carved back to **read-only** inside them
/// (a read-only island in a read-write region). The engine carries it blindly — it
/// names no reason a directory is in the store or a subpath is carved out. The
/// worktree adapter (`afkd-system`) is the only layer that knows *which* paths a
/// real backing store comprises and *which* subpaths must stay read-only to close a
/// sandbox-escape vector (ADR-0015 §6); that knowledge never leaks here.
///
/// An empty backing store (the default) contributes nothing — a worktree that needs
/// no extra store reachable (or a test double) grants only its working tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackingStore {
    /// Directories of the store granted **read-write** to a confined spawn, so the
    /// copy can persist work into them. Bound read-write structurally, exactly like
    /// the working tree — never named in a policy (ADR-0015 §5).
    pub read_write: Vec<PathBuf>,
    /// Subpaths inside the [`read_write`](Self::read_write) directories forced back
    /// to **read-only** — the escape-vector carve-out (ADR-0015 §6). Applied after
    /// the read-write grant, so a read-only island survives inside its read-write
    /// parent. Empty when the store needs no carve-out.
    pub read_only: Vec<PathBuf>,
}

impl BackingStore {
    /// A backing store granting `read_write` directories with `read_only` carve-outs
    /// inside them (ADR-0015 §5/§6). Both lists are plain paths the engine carries
    /// blindly — the adapter that builds this decides their contents.
    pub fn new(read_write: Vec<PathBuf>, read_only: Vec<PathBuf>) -> Self {
        Self {
            read_write,
            read_only,
        }
    }

    /// Whether this store contributes nothing (no read-write dirs). An empty store
    /// leaves a confined spawn with only its working tree (the pre-ADR-0015 shape).
    pub fn is_empty(&self) -> bool {
        self.read_write.is_empty()
    }
}

/// An isolated working copy produced by [`Worktrees::create`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    path: PathBuf,
    branch: String,
    backing_store: BackingStore,
}

impl Worktree {
    /// Build a worktree handle rooted at `path` on `branch`, with an **empty**
    /// backing store (no extra store dirs reachable). Use
    /// [`Worktree::with_backing_store`] to contribute the store the copy commits
    /// into (ADR-0015 §5).
    pub fn new(path: impl Into<PathBuf>, branch: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            branch: branch.into(),
            backing_store: BackingStore::default(),
        }
    }

    /// A copy of this handle carrying `backing_store` — the store directories a
    /// confined spawn in this worktree must reach to persist its work (ADR-0015
    /// §5/§6). The adapter computes the store; the engine carries it blindly into a
    /// worktree body's structural grant.
    pub fn with_backing_store(mut self, backing_store: BackingStore) -> Self {
        self.backing_store = backing_store;
        self
    }

    /// The directory the isolated copy lives in (the run's working dir while
    /// the worktree body runs).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The per-run branch the copy was cut onto.
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// The store the copy commits into, contributed to a confined spawn's
    /// structural grant alongside the working tree (ADR-0015 §5/§6).
    pub fn backing_store(&self) -> &BackingStore {
        &self.backing_store
    }
}

/// A failure creating an isolated working copy.
#[derive(Debug, Error)]
#[error("could not create worktree from '{from}': {reason}")]
pub struct WorktreeError {
    /// The base revision the copy was to be cut from.
    pub from: String,
    /// A human-readable reason.
    pub reason: String,
}

impl WorktreeError {
    /// A creation failure off `from` with `reason`.
    pub fn new(from: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            reason: reason.into(),
        }
    }
}

/// Creates and tears down isolated working copies (real impl: `git worktree`).
pub trait Worktrees {
    /// Cut a fresh private copy off `from` on a per-run branch named from
    /// `token` (resetting an existing same-named branch rather than colliding).
    fn create(&self, from: &str, token: &RunToken) -> Result<Worktree, WorktreeError>;
    /// Remove a copy and delete its branch. Best-effort: never throws and never
    /// masks the body's outcome.
    fn teardown(&self, worktree: Worktree);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_exposes_path_and_branch() {
        let wt = Worktree::new("/tmp/copy", "run/abc");
        assert_eq!(wt.path(), Path::new("/tmp/copy"));
        assert_eq!(wt.branch(), "run/abc");
    }
}
