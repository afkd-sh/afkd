//! The worktree seam: creating and tearing down isolated working copies. The real
//! `git worktree` work lives in the adapter crate.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::context::RunToken;

/// The backing store an isolated copy commits into: it lives outside the copy's working
/// tree and is invisible under deny-by-default confinement, so a confined spawn must be
/// granted it. Read-write dirs plus read-only carve-outs inside them, carried blindly:
/// only the worktree adapter knows which paths close a sandbox-escape vector. The store a
/// worktree body's context carries also holds the copy itself, first among the read-write
/// dirs: it is the body's current dir, which a jail binds only as its policy grants it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackingStore {
    /// Directories granted read-write to a confined spawn, structurally, never via a policy.
    pub read_write: Vec<PathBuf>,
    /// Subpaths inside the read-write dirs forced back to read-only, the escape-vector
    /// carve-outs.
    pub read_only: Vec<PathBuf>,
}

impl BackingStore {
    /// A backing store granting `read_write` directories with `read_only` carve-outs.
    #[must_use]
    pub fn new(read_write: Vec<PathBuf>, read_only: Vec<PathBuf>) -> Self {
        Self {
            read_write,
            read_only,
        }
    }

    /// Whether this store contributes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read_write.is_empty()
    }
}

/// An isolated working copy produced by [`Worktrees::create`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worktree {
    repo: PathBuf,
    path: PathBuf,
    branch: String,
    backing_store: BackingStore,
}

impl Worktree {
    /// Builds a handle on a copy of the repository at `repo`, rooted at `path` on `branch`, with
    /// an empty backing store.
    pub fn new(
        repo: impl Into<PathBuf>,
        path: impl Into<PathBuf>,
        branch: impl Into<String>,
    ) -> Self {
        Self {
            repo: repo.into(),
            path: path.into(),
            branch: branch.into(),
            backing_store: BackingStore::default(),
        }
    }

    /// A copy of this handle carrying `backing_store`.
    #[must_use]
    pub fn with_backing_store(mut self, backing_store: BackingStore) -> Self {
        self.backing_store = backing_store;
        self
    }

    /// The repository the copy was cut in, where its teardown removes it and its branch.
    #[must_use]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// The directory the copy lives in, the run's working dir while the body runs.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The per-run branch the copy was cut onto.
    #[must_use]
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// The store the copy commits into.
    #[must_use]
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
    /// Cuts a fresh private copy off `from` on a per-run branch named from `token`, in the
    /// repository at `repo`, or in the adapter's own when `repo` is `None`. `enclosing` are
    /// the copies whose blocks this one stands in. A copy of that name left over from a
    /// crashed run is removed and a branch of that name reset, rather than colliding.
    ///
    /// # Errors
    ///
    /// Returns a [`WorktreeError`] when the copy or its branch cannot be made, a `repo` that
    /// is no checkout among the reasons, and when one of `enclosing` is a copy of the same
    /// repository on the same branch: the reason names that copy, and the copy is left as it
    /// is.
    fn create(
        &self,
        from: &str,
        repo: Option<&Path>,
        token: &RunToken,
        enclosing: &[Worktree],
    ) -> Result<Worktree, WorktreeError>;
    /// Removes a copy and deletes its branch, in the repository it was cut in. It never masks
    /// the body's outcome: a refusal is the caller's to report, not to raise.
    ///
    /// # Errors
    ///
    /// Returns the failure worded in full, `git.worktree teardown: <why>`, when the copy
    /// cannot be removed or its branch cannot be deleted. The copy and branch git kept are
    /// left as they are.
    fn teardown(&self, worktree: Worktree) -> Result<(), String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worktree with a backing store and unicode paths and branch comes back equal from
    /// its JSON, as does the store alone.
    #[test]
    fn a_worktree_and_its_backing_store_round_trip_through_serde_json() {
        let store = BackingStore::new(
            vec![PathBuf::from("/repos/prøject/.git")],
            vec![PathBuf::from("/repos/prøject/.git/hooks")],
        );
        let worktree = Worktree::new("/repos/prøject", "/tmp/wt/日本語", "afkd/run-é")
            .with_backing_store(store.clone());
        let text = serde_json::to_string(&store).unwrap();
        assert_eq!(serde_json::from_str::<BackingStore>(&text).unwrap(), store);
        let text = serde_json::to_string(&worktree).unwrap();
        assert_eq!(serde_json::from_str::<Worktree>(&text).unwrap(), worktree);
    }
}
