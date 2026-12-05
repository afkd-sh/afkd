//! The real [`Worktrees`] adapter over `git worktree`: each run gets a private checkout
//! off a base revision on a per-run branch, in the adapter's repository or another one the
//! run names, a leftover copy from a crashed run is removed and a leftover branch reset
//! rather than colliding, a copy the run already holds of the same repository on the same
//! branch is refused rather than removed, and teardowns of one repository take turns, a git
//! call that loses a lock to another process is tried again a few times, and a teardown git
//! still refuses is returned in git's words rather than dropped. All git path knowledge
//! lives here.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use afkd_engine::context::RunToken;
use afkd_engine::worktree::{BackingStore, Worktree, WorktreeError, Worktrees};

use afkd_engine::sandbox::SandboxStack;

use crate::subprocess::{ChildProcessGroups, SpawnSpec, SpawnStdio};

/// The directory under the repo that holds per-run worktree copies, inside afkd's
/// `.afkd/` namespace.
const WORKTREE_DIR: &str = ".afkd/worktrees";

// A worktree's store lives outside its checkout, so a confined spawn is granted the
// commondir read-write to commit. Inside it these three are carved read-only: a confined
// agent that planted a hook, or set `core.hooksPath`, `filter.*` or `core.fsmonitor`,
// would get code execution in the unconfined git the daemon runs around the repo.

/// The hooks dir inside the commondir, carved read-only.
const HOOKS_SUBPATH: &str = "hooks";
/// The repo config file inside the commondir, carved read-only.
const CONFIG_SUBPATH: &str = "config";
/// The per-worktree config override, carved read-only for the same reason as `config`.
/// Git creates it lazily, so the adapter touches an empty one at creation; an empty one
/// is inert, and carving it unconditionally means enabling `worktreeConfig` later cannot
/// open a hole.
const CONFIG_WORKTREE_FILE: &str = "config.worktree";

/// Creates and tears down `git` worktrees, under one repository unless a run names another.
#[derive(Debug)]
pub struct GitWorktrees {
    /// The repository a worktree is cut in when the run names none.
    repo: PathBuf,
    process_groups: Arc<ChildProcessGroups>,
    /// The owning service's name, a path segment in the branch `afkd/run/<ns>/<token>` and
    /// the dir `.afkd/worktrees/<ns>/<token>`: two services on one `work_dir` running in the
    /// same second mint the same run token and would otherwise reset or remove each other's
    /// checkout. Always held folded by [`afkd_lang::name_segment`], never as authored.
    namespace: Option<String>,
}

impl GitWorktrees {
    /// A worktree adapter rooted at `repo`, sharing `process_groups`.
    pub fn new(repo: impl Into<PathBuf>, process_groups: Arc<ChildProcessGroups>) -> Self {
        Self {
            repo: repo.into(),
            process_groups,
            namespace: None,
        }
    }

    /// The repository a worktree is cut in when the run names none.
    #[must_use]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    /// The namespace this adapter's branch and dir are qualified with, folded, if any.
    #[must_use]
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// This adapter qualified with the owning service's name, folded as the daemon's own is: a
    /// jail's child process rebuilds the daemon's adapter from what [`Self::namespace`] gave.
    #[must_use]
    pub fn with_namespace(mut self, namespace: Option<String>) -> Self {
        self.set_namespace(namespace);
        self
    }

    /// Qualifies this adapter's branch and dir with the owning service's name, in place; see
    /// [`Self::namespace`]. It folds here, so the invariant holds for every reader, and the
    /// fold is idempotent and lowercases, so a case-only rename keeps its prefix.
    pub(crate) fn set_namespace(&mut self, namespace: Option<String>) {
        self.namespace = namespace.map(|ns| afkd_lang::name_segment(&ns));
    }

    /// The per-run branch: `afkd/run/<service>/<token>`, or `afkd/run/<token>` without a
    /// namespace. A token holds no `/`, so the branch maps back to its leaf unambiguously.
    fn branch_for(&self, token: &RunToken) -> String {
        match &self.namespace {
            Some(ns) => format!("afkd/run/{ns}/{}", token.as_str()),
            None => format!("afkd/run/{}", token.as_str()),
        }
    }

    /// The per-run worktree directory in `repo`, `.afkd/worktrees/<service>/<token>`, or
    /// without the service segment when there is no namespace.
    fn dir_for(&self, repo: &Path, token: &RunToken) -> PathBuf {
        let root = repo.join(WORKTREE_DIR);
        match &self.namespace {
            Some(ns) => root.join(ns).join(token.as_str()),
            None => root.join(token.as_str()),
        }
    }

    /// Ensures an empty `config.worktree` exists in the copy's per-worktree gitdir before
    /// [`Self::backing_store_for`] runs. Its carve-out keeps only paths that exist, so an
    /// absent file would be left writable inside the read-write gitdir, reopening the
    /// `core.hooksPath` escape. Best-effort: an unresolvable path falls back to the
    /// conditional carve-out.
    fn touch_config_worktree(&self, dir: &Path) {
        let Some(lines) =
            self.git_lines_in(dir, &["rev-parse", "--path-format=absolute", "--git-dir"])
        else {
            return;
        };
        let Some(git_dir) = lines.first() else {
            return;
        };
        let path = PathBuf::from(git_dir).join(CONFIG_WORKTREE_FILE);
        if !path.exists() {
            // Create-new only: never truncate an existing per-worktree config.
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path);
        }
    }

    /// Runs a `git` subcommand in `repo`, tracked, returning whether it succeeded, its exit
    /// code and its stderr. Silent: the worktree's own node in the run's trace tells the step.
    fn git(&self, token: &str, repo: &Path, args: &[&str]) -> (bool, Option<i32>, String) {
        match self.git_output(token, repo, args) {
            Ok(out) => (
                out.status.success(),
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ),
            Err(err) => (false, None, err.to_string()),
        }
    }

    /// [`Self::git`] run again while it fails on a lock another process holds, up to
    /// [`LOCK_TRIES`] runs in all, waiting [`LOCK_FIRST_WAIT`] before the second and doubling
    /// the wait each time. Any other failure, and the last one, is returned as it is.
    fn git_retrying(&self, repo: &Path, args: &[&str]) -> (bool, Option<i32>, String) {
        let mut wait = LOCK_FIRST_WAIT;
        let mut tries = 1;
        loop {
            let result = self.git("", repo, args);
            if result.0 || tries == LOCK_TRIES || !lost_a_lock(&result.2) {
                return result;
            }
            thread::sleep(wait);
            wait *= 2;
            tries += 1;
        }
    }

    /// Runs `git -C <cwd> <args>` tracked under `token`, capturing its output.
    fn git_output(&self, token: &str, cwd: &Path, args: &[&str]) -> io::Result<Output> {
        let spec = SpawnSpec::new("git")
            .arg("-C")
            .arg(cwd.as_os_str())
            .args(args.iter().map(OsString::from))
            .stdio(SpawnStdio::PipedCapture);
        // afkd's own git spawns manage the worktree the workload runs in, so they are never
        // confined.
        self.process_groups
            .output_tracked(token, &spec, &SandboxStack::default())
    }

    /// A `git` subcommand's trimmed stdout lines, run inside `cwd`, or `None` on failure; the
    /// backing-store paths come from git itself rather than a guessed layout.
    fn git_lines_in(&self, cwd: &Path, args: &[&str]) -> Option<Vec<String>> {
        match self.git_output("", cwd, args) {
            Ok(out) if out.status.success() => Some(
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
                    .collect(),
            ),
            _ => None,
        }
    }

    /// The backing store a confined spawn in copy `dir` must reach to persist its work: the
    /// commondir and the per-worktree gitdir read-write, with `hooks`, `config` and
    /// `config.worktree` carved read-only after them. If git cannot be queried the store is
    /// empty, so nothing is silently widened.
    fn backing_store_for(&self, dir: &Path) -> BackingStore {
        // Absolute paths, since bind targets must be.
        let lines = match self.git_lines_in(
            dir,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-common-dir",
                "--git-dir",
            ],
        ) {
            Some(lines) if lines.len() >= 2 => lines,
            _ => return BackingStore::default(),
        };
        let common_dir = PathBuf::from(&lines[0]);
        let git_dir = PathBuf::from(&lines[1]);

        // The gitdir is distinct only in a split layout; granting both is harmless.
        let mut read_write = vec![common_dir.clone()];
        if git_dir != common_dir {
            read_write.push(git_dir.clone());
        }

        // A backend that binds by source path faults on a missing one, so candidates are
        // filtered to those that exist; `config.worktree` was touched, so it always does.
        let read_only = [
            common_dir.join(HOOKS_SUBPATH),
            common_dir.join(CONFIG_SUBPATH),
            git_dir.join(CONFIG_WORKTREE_FILE),
        ]
        .into_iter()
        .filter(|p| p.exists())
        .collect();

        BackingStore::new(read_write, read_only)
    }

    /// Whether the checkouts at `a` and `b` are of one repository: the same path, or two whose
    /// common dirs git reports as one, so a linked worktree, a directory inside one and a path
    /// through a symlink are of the repository they belong to.
    fn same_repository(&self, a: &Path, b: &Path) -> bool {
        a == b || matches!((self.common_dir(a), self.common_dir(b)), (Some(x), Some(y)) if x == y)
    }

    /// The absolute common dir of the repository at `cwd`, as git resolves it, or `None` when
    /// git finds no repository there.
    fn common_dir(&self, cwd: &Path) -> Option<PathBuf> {
        self.git_lines_in(
            cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?
        .into_iter()
        .next()
        .map(PathBuf::from)
    }
}

impl Worktrees for GitWorktrees {
    fn create(
        &self,
        from: &str,
        repo: Option<&Path>,
        token: &RunToken,
        enclosing: &[Worktree],
    ) -> Result<Worktree, WorktreeError> {
        let repo = repo.unwrap_or(&self.repo);
        let branch = self.branch_for(token);
        // Refuse a copy of a repository the run already holds one of on this branch, before
        // the leftover-clear below would remove it: only a copy no enclosing block holds is a
        // leftover.
        if let Some(outer) = enclosing
            .iter()
            .find(|outer| outer.branch() == branch && self.same_repository(outer.repo(), repo))
        {
            return Err(WorktreeError::new(
                from,
                format!(
                    "the run is inside the worktree {} of the same repository; a parallel branch \
                     can cut one of its own",
                    outer.path().display()
                ),
            ));
        }
        let dir = self.dir_for(repo, token);
        let dir_arg = path_str(&dir);
        let key = token.as_str();

        // Clear a leftover copy from a crashed run, one no enclosing block holds; it exits
        // non-zero on every clean run, so its result is not read.
        let _ = self.git(key, repo, &["worktree", "remove", "--force", &dir_arg]);

        // `worktree add` makes the copy's leading dirs itself, and only once it has found the
        // repository, so a `repo` that is no checkout is left as it was.
        let (ok, _, stderr) = self.git(
            key,
            repo,
            &["worktree", "add", "--force", "-B", &branch, &dir_arg, from],
        );
        if ok {
            // Before the store is computed, so its carve-out is always present.
            self.touch_config_worktree(&dir);
            // The copy's backing store, so a confined body can commit past teardown.
            let backing_store = self.backing_store_for(&dir);
            Ok(Worktree::new(repo, dir, branch).with_backing_store(backing_store))
        } else {
            Err(WorktreeError::new(from, stderr))
        }
    }

    fn teardown(&self, worktree: Worktree) -> Result<(), String> {
        // Never throws: a git call that fails is returned in git's own words, with the copy
        // and branch git kept left as they are. Untracked: the token is not on the handle,
        // and these short cleanups need no forced-shutdown chase.
        let repo = worktree.repo();
        let dir = path_str(worktree.path());
        // Teardowns of one repository take turns: two at once lose each other's admin dir
        // or lock file and leave a copy behind. Held across both git calls.
        let turn = repo_lock(repo);
        let _held = turn.lock().unwrap_or_else(PoisonError::into_inner);
        let (ok, _, stderr) = self.git_retrying(repo, &["worktree", "remove", "--force", &dir]);
        if !ok {
            // Git keeps the branch checked out in the copy it kept, so it is not deleted.
            return Err(format!(
                "git.worktree teardown: could not remove {dir}: {stderr}"
            ));
        }
        let branch = worktree.branch();
        let (ok, _, stderr) = self.git_retrying(repo, &["branch", "-D", branch]);
        if ok {
            Ok(())
        } else {
            Err(format!(
                "git.worktree teardown: could not delete branch {branch}: {stderr}"
            ))
        }
    }
}

/// The repositories teardowns are serialised on, by the repository's canonical path.
static TEARDOWN_TURNS: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());

/// The lock teardowns of the repository at `repo` take turns on, shared by every adapter in
/// the process. The key is the canonical path, or the path as given when that cannot be
/// resolved. A map poisoned by a panic elsewhere is still usable: it only holds locks.
fn repo_lock(repo: &Path) -> Arc<Mutex<()>> {
    let key = std::fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let mut turns = TEARDOWN_TURNS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(turns.entry(key).or_default())
}

/// How many times a git call that lost a lock is run in all.
const LOCK_TRIES: u32 = 6;

/// The wait before the second try; each later wait doubles it, about 3.1 s over the five.
const LOCK_FIRST_WAIT: Duration = Duration::from_millis(100);

/// Whether git's `stderr` says it lost a lock to another process: a lock file it could not
/// create, or a ref it could not lock. A locked working tree (`git worktree lock`) is no
/// lock to wait out.
fn lost_a_lock(stderr: &str) -> bool {
    stderr.contains(".lock': File exists") || stderr.contains("cannot lock ref")
}

/// A path as an owned string, lossily: a non-UTF-8 byte becomes a replacement character
/// rather than collapsing to an empty string that would target the wrong path.
fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::slice;
    use std::sync::Barrier;
    use tempfile::TempDir;

    /// Asserts real `git check-ref-format --branch` accepts `branch` — the oracle every
    /// branch these tests build is held to, rather than a hand-rolled rule set.
    fn assert_check_ref_format(branch: &str) {
        let out = Command::new("git")
            .args(["check-ref-format", "--branch", branch])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git check-ref-format refused `{branch}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Runs `git -C <dir> <args>`, asserting it succeeds; its stdout.
    fn git_stdout(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {dir:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// Makes a tiny git repo with one commit on `main`; returns its dir.
    fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            git_stdout(dir.path(), args);
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "t@t"]);
        run(&["config", "user.name", "t"]);
        // Enable per-worktree config so a `config.worktree` exists to be carved
        // read-only (ADR-0015 §6) — exercises that carve-out branch.
        run(&["config", "extensions.worktreeConfig", "true"]);
        std::fs::write(dir.path().join("seed.txt"), "seed").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "-qm", "seed"]);
        dir
    }

    #[test]
    fn create_then_teardown_a_real_worktree() {
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let token = RunToken::new("abc123");

        let wt = wts
            .create("main", None, &token, &[])
            .expect("create worktree");
        assert!(wt.path().exists(), "copy dir exists");
        assert!(wt.path().join("seed.txt").exists(), "copy has the commit");
        assert_eq!(wt.branch(), "afkd/run/abc123");

        // ADR-0015 §5/§6: the handle carries the copy's backing store.
        let store = wt.backing_store();
        assert!(
            !store.is_empty(),
            "a real worktree contributes a backing store"
        );
        // The read-write grant includes the shared commondir (the real `.git`),
        // which is where git writes objects/refs on commit.
        let common = std::fs::canonicalize(repo.path().join(".git")).unwrap();
        assert!(
            store
                .read_write
                .iter()
                .any(|p| std::fs::canonicalize(p).is_ok_and(|c| c == common)),
            "commondir granted read-write: {:?}",
            store.read_write
        );
        // The read-only carve-outs name the escape vectors (hooks + config) inside
        // that read-write store (ADR-0015 §6).
        let ro_names: Vec<String> = store
            .read_only
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert!(ro_names.contains(&"hooks".to_owned()), "{ro_names:?}");
        assert!(ro_names.contains(&"config".to_owned()), "{ro_names:?}");
        // `config.worktree` is touched at creation (ADR-0015 §6) so it is **always**
        // present and carved read-only unconditionally — never left writable, which
        // would re-open the `core.hooksPath` escape through the read-write gitdir.
        assert!(
            ro_names.contains(&"config.worktree".to_owned()),
            "config.worktree must be carved read-only unconditionally: {ro_names:?}"
        );
        // And the file really exists on disk (touched at create), so the carve-out
        // binds a real path rather than being a phantom the `.exists()` filter drops.
        assert!(
            store
                .read_only
                .iter()
                .any(|p| p.file_name().is_some_and(|n| n == "config.worktree") && p.exists()),
            "the touched config.worktree must exist on disk: {:?}",
            store.read_only
        );
        // Every carve-out is a subpath of a granted read-write dir (a read-only
        // island inside the read-write store, never a free-standing grant).
        for ro in &store.read_only {
            assert!(
                store.read_write.iter().any(|rw| ro.starts_with(rw)),
                "carve-out {ro:?} must sit inside a read-write grant {:?}",
                store.read_write
            );
        }

        wts.teardown(wt).expect("teardown");
        assert!(!repo.path().join(WORKTREE_DIR).join("abc123").exists());
        assert!(!branch_exists(repo.path(), "afkd/run/abc123"));
    }

    /// The abbreviated branch `HEAD` currently resolves to inside a worktree copy.
    fn head_branch(dir: &Path) -> String {
        git_stdout(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_owned()
    }

    /// Whether `repo` still holds a branch named exactly `branch`.
    fn branch_exists(repo: &Path, branch: &str) -> bool {
        !git_stdout(repo, &["branch", "--list", branch])
            .trim()
            .is_empty()
    }

    /// `repo`'s worktrees as git lists them, each with its head and branch.
    fn worktree_list(repo: &Path) -> String {
        git_stdout(repo, &["worktree", "list", "--porcelain"])
    }

    /// The `afkd/` branches `repo` holds, one ref per line.
    fn afkd_branches(repo: &Path) -> String {
        git_stdout(repo, &["for-each-ref", "refs/heads/afkd/"])
    }

    #[test]
    fn a_worktree_inside_another_of_the_same_repository_is_refused_and_the_outer_kept() {
        // However the inner one names the repository, by default, by its path, through a
        // symlink, as the outer copy's own `.` or by a directory inside the outer copy, it is
        // the outer's repository on the outer's branch: refused before git removes or cuts
        // anything, naming the outer, which keeps its file, its branch and its place in the
        // worktree list until its own teardown.
        let repo = init_repo();
        let mut wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        wts.set_namespace(Some("nest".into()));
        let token = RunToken::new("261116-163000");
        let outer = wts
            .create("main", None, &token, &[])
            .expect("the outer worktree");
        let file = outer.path().join("outer — 日本.txt");
        std::fs::write(&file, "outer ✓").unwrap();
        let sub = outer.path().join("sub — 日本");
        std::fs::create_dir(&sub).unwrap();
        let links = TempDir::new().unwrap();
        let link = links.path().join("link — 日本");
        std::os::unix::fs::symlink(repo.path(), &link).unwrap();
        let dot = outer.path().join(".");
        let listed = worktree_list(repo.path());
        let reason = format!(
            "the run is inside the worktree {} of the same repository; a parallel branch can cut \
             one of its own",
            outer.path().display()
        );

        for inner in [
            None,
            Some(repo.path()),
            Some(link.as_path()),
            Some(dot.as_path()),
            Some(sub.as_path()),
        ] {
            let err = wts
                .create("HEAD", inner, &token, slice::from_ref(&outer))
                .expect_err("a worktree of the same repository inside the outer");
            assert_eq!(err.from, "HEAD", "{inner:?}");
            assert_eq!(err.reason, reason, "{inner:?}");
            assert_eq!(
                std::fs::read_to_string(&file).unwrap(),
                "outer ✓",
                "{inner:?}"
            );
            assert_eq!(head_branch(outer.path()), outer.branch(), "{inner:?}");
            assert_eq!(worktree_list(repo.path()), listed, "{inner:?}");
            for dir in [outer.path(), sub.as_path()] {
                assert!(
                    !dir.join(WORKTREE_DIR).exists(),
                    "{inner:?} cut nothing in {dir:?}"
                );
            }
        }

        let (path, branch) = (outer.path().to_path_buf(), outer.branch().to_owned());
        wts.teardown(outer).expect("teardown");
        assert!(!path.exists(), "the outer is removed at its teardown");
        assert!(!branch_exists(repo.path(), &branch), "{branch} is deleted");
    }

    #[test]
    fn each_parallel_branch_cuts_a_worktree_of_its_own_inside_another() {
        // A `parallel` branch runs under a token of its own, so inside a worktree it cuts one
        // of its own beside the outer, which keeps its file and its branch.
        let repo = init_repo();
        let mut wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        wts.set_namespace(Some("fan".into()));
        let token = RunToken::new("261116-163000");
        let listed = worktree_list(repo.path());
        let outer = wts
            .create("main", None, &token, &[])
            .expect("the outer worktree");
        let file = outer.path().join("outer — 日本.txt");
        std::fs::write(&file, "outer ✓").unwrap();

        let mut branches = Vec::new();
        for n in [1, 2] {
            let wt = wts
                .create("main", None, &token.branch(n), slice::from_ref(&outer))
                .unwrap_or_else(|e| panic!("branch {n} cuts a worktree of its own: {e}"));
            let leaf = format!("261116-163000+{n}");
            assert_eq!(
                wt.path(),
                repo.path().join(WORKTREE_DIR).join("fan").join(&leaf)
            );
            assert_eq!(head_branch(wt.path()), format!("afkd/run/fan/{leaf}"));
            branches.push(wt);
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "outer ✓");
        assert_eq!(head_branch(outer.path()), outer.branch());

        for wt in branches.into_iter().chain([outer]) {
            wts.teardown(wt).expect("teardown");
        }
        assert_eq!(worktree_list(repo.path()), listed, "every worktree removed");
        assert_eq!(afkd_branches(repo.path()), "", "every branch deleted");
    }

    #[test]
    fn a_worktree_of_another_repository_nests_inside_one_of_the_own() {
        // Another repository is cut on the same branch name inside a worktree of the own one:
        // each copy is cut and removed in its own repository, and the own one's file, branch
        // and worktree list are untouched by the inner one.
        let own = init_repo();
        let other = init_repo();
        let mut wts = GitWorktrees::new(own.path(), ChildProcessGroups::new());
        wts.set_namespace(Some("selfdev.develop".into()));
        let token = RunToken::new("261116-163000");
        let (own_listed, other_listed) = (worktree_list(own.path()), worktree_list(other.path()));
        let outer = wts
            .create("main", None, &token, &[])
            .expect("the own worktree");
        let file = outer.path().join("outer — 日本.txt");
        std::fs::write(&file, "outer ✓").unwrap();
        let own_with_outer = worktree_list(own.path());

        let inner = wts
            .create("main", Some(other.path()), &token, slice::from_ref(&outer))
            .expect("a worktree of the other repository inside the own");
        assert_eq!(
            inner.path(),
            other
                .path()
                .join(WORKTREE_DIR)
                .join("selfdev.develop")
                .join(token.as_str())
        );
        assert_eq!(inner.branch(), outer.branch(), "the same branch name");
        assert_eq!(head_branch(inner.path()), inner.branch());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "outer ✓");
        assert_eq!(head_branch(outer.path()), outer.branch());
        assert_eq!(worktree_list(own.path()), own_with_outer);

        wts.teardown(inner).expect("teardown");
        wts.teardown(outer).expect("teardown");
        for (repo, listed) in [(&own, own_listed), (&other, other_listed)] {
            assert_eq!(worktree_list(repo.path()), listed, "worktree removed");
            assert_eq!(afkd_branches(repo.path()), "", "branch deleted");
        }
    }

    #[test]
    fn a_leftover_copy_from_a_crashed_run_is_cleared_before_a_new_one_is_cut() {
        // A copy no enclosing block holds is a crashed run's leftover, even on this run's dir
        // and branch: its files go, its branch is reset to the base, and a fresh copy is cut
        // in its place.
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let token = RunToken::new("abc123");
        let listed = worktree_list(repo.path());
        let crashed = wts
            .create("main", None, &token, &[])
            .expect("the crashed run's copy");
        std::fs::write(crashed.path().join("half-done — 日本.txt"), "half ✓").unwrap();
        git_stdout(
            crashed.path(),
            &["commit", "-q", "--allow-empty", "-m", "wip"],
        );
        // The crashed run never tears its copy down.
        let path = crashed.path().to_path_buf();

        let wt = wts
            .create("main", None, &token, &[])
            .expect("the leftover is cleared");
        assert_eq!(wt.path(), path);
        assert!(
            !wt.path().join("half-done — 日本.txt").exists(),
            "the leftover's file is gone"
        );
        assert_eq!(
            git_stdout(wt.path(), &["rev-parse", "HEAD"]),
            git_stdout(repo.path(), &["rev-parse", "main"]),
            "the branch is reset to the base"
        );

        wts.teardown(wt).expect("teardown");
        assert_eq!(worktree_list(repo.path()), listed, "worktree removed");
        assert_eq!(afkd_branches(repo.path()), "", "branch deleted");
    }

    #[test]
    fn two_packaged_services_sharing_a_repo_stay_distinct() {
        // Two services over one `work_dir` running the same second mint the SAME run
        // token (an interval or manual token is not service-qualified), and without the
        // service in the branch the second `create` would reset the first's branch and
        // remove its checkout mid-run. Two services sharing one repo on the same token
        // stay distinct, because the `pkg.name` identity is in the branch. Real repo,
        // real git: a mock would happily accept a string git refuses.
        let (name_a, name_b) = ("lunchbox.develop", "lunchbox.refine");
        let repo = init_repo();
        let pg = ChildProcessGroups::new();
        let mut a = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        a.set_namespace(Some(name_a.into()));
        let mut b = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        b.set_namespace(Some(name_b.into()));
        let token = RunToken::new("260722-145032-card-4iCkOmPk-1");
        let raw = token.as_str().to_owned();

        let wt_a = a
            .create("main", None, &token, &[])
            .expect("packaged create (a)");
        let wt_b = b
            .create("main", None, &token, &[])
            .expect("packaged create (b)");

        // The identity is the branch's service segment exactly as written, so the branch
        // is `afkd/run/<service>/<token>`.
        assert_eq!(wt_a.branch(), format!("afkd/run/{name_a}/{raw}"));
        assert_eq!(wt_b.branch(), format!("afkd/run/{name_b}/{raw}"));
        assert_check_ref_format(wt_a.branch());
        assert_check_ref_format(wt_b.branch());
        // Same package, different leaf — the pair that would collapse if only the package
        // (or only the leaf) reached the branch.
        assert_ne!(wt_a.branch(), wt_b.branch(), "branches must differ");
        assert_ne!(wt_a.path(), wt_b.path(), "dirs must differ");

        // The branch tail still round-trips to the dir leaf — the property the
        // `branch_for` doc claims, kept true by using the same segment for the dir.
        let tail = wt_a.branch().strip_prefix("afkd/run/").unwrap();
        assert_eq!(wt_a.path(), &repo.path().join(WORKTREE_DIR).join(tail));

        // The first checkout survives the second create and is still on its own branch.
        assert!(
            wt_a.path().exists() && wt_a.path().join("seed.txt").exists(),
            "{name_a}'s checkout survives {name_b}'s create"
        );
        assert_eq!(head_branch(wt_a.path()), format!("afkd/run/{name_a}/{raw}"));

        // Teardown must see the same segment the create used, or every run leaks a
        // branch: the dir goes AND `branch -D` lands.
        assert!(branch_exists(
            repo.path(),
            &format!("afkd/run/{name_a}/{raw}")
        ));
        let (path_a, branch_a) = (wt_a.path().to_path_buf(), wt_a.branch().to_owned());
        a.teardown(wt_a).expect("teardown a");
        b.teardown(wt_b).expect("teardown b");
        assert!(!path_a.exists(), "worktree dir removed: {path_a:?}");
        assert!(
            !branch_exists(repo.path(), &branch_a),
            "branch deleted, not leaked: {branch_a}"
        );
    }

    /// The service names a `daemon.afk` importing package `selfdev` (written from `src`)
    /// lowers to, through the config crate's own v2 load with no plugin installed.
    fn load_v2_names(src: &str) -> Vec<String> {
        struct NoPlugins;
        impl afkd_lang::Schemas for NoPlugins {
            fn plugin(&self, _: &str) -> Option<&afkd_lang::PluginSchema> {
                None
            }
            fn has_skill(&self, _: &str) -> bool {
                true
            }
            fn agents(&self) -> &'static [afkd_lang::AgentDecl] {
                afkd_engine::testutil::agents()
            }
        }
        let dir = tempfile::tempdir().expect("a temp dir");
        std::fs::write(dir.path().join("daemon.afk"), "\n\nimport \"selfdev\"\n")
            .expect("write the entry");
        std::fs::create_dir(dir.path().join("selfdev")).expect("mk the package dir");
        std::fs::write(dir.path().join("selfdev").join("selfdev.afk"), src)
            .expect("write the package");
        let env = |_: &str| None;
        let outcome = afkd_lang::load_v2(
            &dir.path().join("daemon.afk"),
            &afkd_lang::V2Options {
                installed: &[],
                schemas: &NoPlugins,
                env: &env,
                hostname: &|| "build-01".to_owned(),
                zone: None,
                by_hand: false,
                tests: afkd_lang::Tests::Skip,
            },
        );
        outcome
            .config
            .unwrap_or_else(|| panic!("an instances config loads: {:?}", outcome.errors))
            .services
            .into_iter()
            .map(|s| s.name)
            .collect()
    }

    #[test]
    fn an_instance_copys_name_cuts_a_real_branch() {
        // The branch side (reference §12.7/§10.6): a pool copy's name becomes the worktree
        // namespace (`afkd-app`'s `with_worktree_namespace`), and `name_segment` folds it to the
        // `pkg.name` segment — so `develop` of `n(3)` in package `selfdev` cuts
        // `afkd/run/selfdev.develop.1/<token>` for copy 1. Real repo, real git: a mock would
        // happily accept an invalid string.
        //
        // The base comes from the config crate's own load of a real tree, which names a pool
        // `.0`, and the other copies from the one naming rule the pool controller mints them
        // by, so the test tracks the naming rule instead of re-encoding it; only the expected
        // branch is spelled out, so the encoding cannot pass tautologically.
        let services = load_v2_names(
            r#"import "afkd"; import "svc:interval"

develop :: service(interval) {
  every     1h
  instances n(3)

  on_run proc(run: afkd.Run) {
    $ true
  }
}

bosse :: service(interval) {
  every     1h
  instances n(10)

  on_run proc(run: afkd.Run) {
    $ true
  }
}
"#,
        );
        let pool = |base: &str, copies: usize| -> Vec<String> {
            assert!(
                services.contains(&afkd_lang::instance_name(base, 0)),
                "a pool loads as its copy 0: {services:?}"
            );
            (0..copies)
                .map(|index| afkd_lang::instance_name(base, index))
                .collect()
        };
        let develop = pool("selfdev.develop", 3);
        assert_eq!(
            develop,
            [
                "selfdev.develop.0",
                "selfdev.develop.1",
                "selfdev.develop.2"
            ]
        );
        let bosse = pool("selfdev.bosse", 10);
        assert_eq!(bosse.len(), 10, "ten copies: {bosse:?}");

        let token = RunToken::new("260814-073028-card-c1h2LTPp-1");
        let raw = token.as_str().to_owned();
        // Every branch any of these copies would cut is one `check-ref-format` accepts.
        for name in develop.iter().chain(&bosse) {
            assert_check_ref_format(&format!("afkd/run/{}/{raw}", afkd_lang::name_segment(name)));
        }
        // A package named by its path, bare and under a configuration, nests the branch below
        // the path's segments.
        for name in [
            "harbor/webapp.build_service.1",
            "develop/harbor/webapp.build_service.1",
        ] {
            assert_check_ref_format(&format!("afkd/run/{}/{raw}", afkd_lang::name_segment(name)));
        }

        let repo = init_repo();
        let mut wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        wts.set_namespace(Some(develop[1].clone()));
        let wt = wts
            .create("main", None, &token, &[])
            .unwrap_or_else(|e| panic!("an instance copy `{}` must cut a branch: {e}", develop[1]));
        let expected = format!("afkd/run/selfdev.develop.1/{raw}");
        assert_eq!(wt.branch(), expected);
        // Git's own read-back, not just the string afkd built: the ref exists and HEAD
        // resolves to it.
        assert_eq!(head_branch(wt.path()), expected);
        assert!(branch_exists(repo.path(), &expected));

        wts.teardown(wt).expect("teardown");
        assert!(!branch_exists(repo.path(), &expected), "branch not leaked");
    }

    /// A case rename must not cut a second prefix of branches: `service Afkd.Develop`
    /// and `service afkd.develop` are one name, so both reach `afkd/run/afkd.develop/…`
    /// — over a real repo and a real `git`, since a folded segment must still be one
    /// `check-ref-format` accepts.
    #[test]
    fn a_pascal_case_service_cuts_the_branch_its_lowercase_spelling_does() {
        let repo = init_repo();
        let pg = ChildProcessGroups::new();
        let token = RunToken::new("260910-072958-card-40NPzFzr-1");
        let raw = token.as_str().to_owned();
        let expected = format!("afkd/run/afkd.develop/{raw}");

        let mut pascal = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        pascal.set_namespace(Some("Afkd.Develop".into()));
        let wt = pascal
            .create("main", None, &token, &[])
            .expect("a PascalCase packaged service cuts a branch");
        assert_eq!(wt.branch(), expected);
        assert_check_ref_format(wt.branch());
        // Git's own read-back, not just the string afkd built.
        assert_eq!(head_branch(wt.path()), expected);
        pascal.teardown(wt).expect("teardown");
        assert!(!branch_exists(repo.path(), &expected), "branch not leaked");

        // The lowercase spelling lands on the very same branch — one corpus, not two.
        let mut lower = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        lower.set_namespace(Some("afkd.develop".into()));
        let wt = lower
            .create("main", None, &token, &[])
            .expect("the lowercase twin too");
        assert_eq!(wt.branch(), expected);
        lower.teardown(wt).expect("teardown");

        // A non-ASCII uppercase name folds too — an ASCII-only fold would leave `Ü`
        // standing and cut a second prefix.
        let mut wide = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        wide.set_namespace(Some("MÜNCHEN.Bereitstellung".into()));
        let wt = wide
            .create("main", None, &token, &[])
            .expect("a wide name cuts a branch");
        assert_eq!(
            wt.branch(),
            format!("afkd/run/münchen.bereitstellung/{raw}")
        );
        assert_check_ref_format(wt.branch());
        assert_eq!(head_branch(wt.path()), wt.branch());
        wide.teardown(wt).expect("teardown");
    }

    #[test]
    fn non_repo_dir_yields_an_empty_store_and_touches_nothing() {
        // ADR-0015 §5/§6 fallback: when git cannot be queried — here a plain temp
        // dir that is not a git repo — `backing_store_for` returns an **empty**
        // store (the spawn still gets its working tree, but no backing store), and
        // `touch_config_worktree` is a silent no-op that writes no `config.worktree`.
        let tmp = TempDir::new().unwrap();
        let wts = GitWorktrees::new(tmp.path(), ChildProcessGroups::new());

        let store = wts.backing_store_for(tmp.path());
        assert!(
            store.is_empty(),
            "a non-repo dir contributes no backing store: {store:?}"
        );

        // No panic, and no stray per-worktree config file materialized.
        wts.touch_config_worktree(tmp.path());
        assert!(
            !tmp.path().join(CONFIG_WORKTREE_FILE).exists(),
            "no config.worktree is written outside a real worktree gitdir"
        );
    }

    #[test]
    fn create_off_a_bad_revision_faults() {
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let err = wts
            .create("no-such-rev", None, &RunToken::new("x"), &[])
            .expect_err("bad revision must fault");
        assert_eq!(err.from, "no-such-rev");
    }

    #[test]
    fn a_worktree_of_another_repository_is_cut_and_removed_there() {
        // A create given another repository cuts the copy under that repository's
        // `.afkd/worktrees/`, on the run's branch in that repository, with that repository's
        // backing store, and makes nothing in the adapter's own; teardown removes the copy
        // and the branch from where they were cut.
        let own = init_repo();
        let other = init_repo();
        let mut wts = GitWorktrees::new(own.path(), ChildProcessGroups::new());
        wts.set_namespace(Some("selfdev.develop".into()));
        let token = RunToken::new("260722-145032-card-4iCkOmPk-1");
        let branch = format!("afkd/run/selfdev.develop/{}", token.as_str());

        let wt = wts
            .create("main", Some(other.path()), &token, &[])
            .expect("a worktree of the other repository");
        assert_eq!(wt.repo(), other.path());
        assert_eq!(
            wt.path(),
            other
                .path()
                .join(WORKTREE_DIR)
                .join("selfdev.develop")
                .join(token.as_str())
        );
        assert!(
            wt.path().join("seed.txt").exists(),
            "the copy has the commit"
        );
        assert_eq!(head_branch(wt.path()), branch);
        assert!(branch_exists(other.path(), &branch));
        assert!(
            !branch_exists(own.path(), &branch),
            "the adapter's own repository has no such branch"
        );
        assert!(
            !own.path().join(WORKTREE_DIR).exists(),
            "nothing is cut in the own repository"
        );
        let common = std::fs::canonicalize(other.path().join(".git")).unwrap();
        assert!(
            wt.backing_store()
                .read_write
                .iter()
                .any(|p| std::fs::canonicalize(p).is_ok_and(|c| c == common)),
            "the other repository's commondir is granted: {:?}",
            wt.backing_store()
        );

        let path = wt.path().to_path_buf();
        wts.teardown(wt).expect("teardown");
        assert!(!path.exists(), "worktree dir removed: {path:?}");
        assert!(
            !branch_exists(other.path(), &branch),
            "branch deleted where it was cut: {branch}"
        );
    }

    #[test]
    fn a_repository_that_is_no_checkout_is_refused_and_left_as_it_was() {
        // A plain dir and a missing one are git's to refuse, in git's own words, and neither
        // gains a `.afkd/` or comes into being.
        let own = init_repo();
        let wts = GitWorktrees::new(own.path(), ChildProcessGroups::new());
        let plain = TempDir::new().unwrap();
        let gone = plain.path().join("gone — 日本");
        for (repo, said) in [
            (plain.path(), "fatal: not a git repository"),
            (gone.as_path(), "fatal: cannot change to"),
        ] {
            let err = wts
                .create("main", Some(repo), &RunToken::new("x"), &[])
                .expect_err("no checkout to cut in");
            assert_eq!(err.from, "main");
            assert!(err.reason.contains(said), "{err}");
        }
        assert_eq!(
            std::fs::read_dir(plain.path()).unwrap().count(),
            0,
            "nothing made in the plain dir"
        );
        assert!(!gone.exists(), "the missing dir stays missing");
        assert!(!own.path().join(WORKTREE_DIR).exists());
    }

    #[test]
    fn a_copy_git_refuses_to_remove_is_returned_in_gits_words_and_left_in_place() {
        // A copy locked with `git worktree lock` is one `remove --force` refuses: the
        // failure is returned in full, git's words and the lock's reason uncut, the branch
        // is not deleted, and nothing is waited out, since this is no lock file.
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let wt = wts
            .create("main", None, &RunToken::new("held"), &[])
            .expect("create worktree");
        let (path, branch) = (wt.path().to_path_buf(), wt.branch().to_owned());
        git_stdout(
            repo.path(),
            &[
                "worktree",
                "lock",
                "--reason",
                "held — 日本",
                &path_str(&path),
            ],
        );
        let listed = worktree_list(repo.path());

        let err = wts.teardown(wt).expect_err("a locked copy is not removed");
        let lead = format!(
            "git.worktree teardown: could not remove {}: ",
            path.display()
        );
        assert!(err.starts_with(&lead), "{err}");
        assert!(err.contains("locked working tree"), "{err}");
        assert!(err.contains("held — 日本"), "{err}");
        assert!(!lost_a_lock(&err), "a locked copy is no lock to wait out");
        assert!(path.join("seed.txt").exists(), "the copy is still there");
        assert_eq!(worktree_list(repo.path()), listed, "its listing too");
        assert!(branch_exists(repo.path(), &branch), "and its branch");
    }

    /// Makes `repo` give up at once on a lock it cannot take, makes a scratch branch, then
    /// holds `.git/packed-refs.lock` and checks that deleting the scratch branch fails on it.
    /// The lock file's path.
    fn hold_packed_refs(repo: &Path) -> PathBuf {
        git_stdout(repo, &["config", "core.packedRefsTimeout", "0"]);
        git_stdout(repo, &["branch", "scratch"]);
        let lock = repo.join(".git").join("packed-refs.lock");
        std::fs::write(&lock, "").unwrap();
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["branch", "-D", "scratch"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && stderr.contains("packed-refs.lock"),
            "the premise: a branch cannot be deleted while the lock is held: {stderr}"
        );
        lock
    }

    #[test]
    fn a_lock_another_process_lets_go_of_is_waited_out() {
        // The branch delete loses `packed-refs.lock` to a holder that lets go after 300 ms:
        // it is tried again, and the copy and the branch are gone with teardown `Ok`.
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let wt = wts
            .create("main", None, &RunToken::new("waits"), &[])
            .expect("create worktree");
        let (path, branch) = (wt.path().to_path_buf(), wt.branch().to_owned());
        let lock = hold_packed_refs(repo.path());

        let result = thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(300));
                std::fs::remove_file(&lock).unwrap();
            });
            wts.teardown(wt)
        });
        assert_eq!(result, Ok(()));
        assert!(!path.exists(), "the copy is removed");
        assert!(
            !branch_exists(repo.path(), &branch),
            "the branch is deleted"
        );
    }

    #[test]
    fn a_lock_held_for_the_whole_teardown_is_returned_naming_the_lock() {
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let wt = wts
            .create("main", None, &RunToken::new("stuck"), &[])
            .expect("create worktree");
        let (path, branch) = (wt.path().to_path_buf(), wt.branch().to_owned());
        let _lock = hold_packed_refs(repo.path());

        let err = wts.teardown(wt).expect_err("the lock is never let go of");
        assert!(
            err.starts_with("git.worktree teardown: could not delete branch afkd/run/"),
            "{err}"
        );
        assert!(err.contains("packed-refs.lock"), "{err}");
        assert!(
            !path.exists(),
            "the copy was removed before the branch failed"
        );
        assert!(branch_exists(repo.path(), &branch), "the branch is left");
    }

    #[test]
    fn two_teardowns_of_one_repository_at_once_leave_nothing_behind() {
        // The failure that left a copy behind: two `parallel` branches tearing down at the
        // same moment, through one adapter and, in alternate rounds, through two with
        // namespaces of their own.
        let repo = init_repo();
        let adapter = |namespace: &str| {
            let mut wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
            wts.set_namespace(Some(namespace.into()));
            wts
        };
        let (one, other) = (adapter("fan"), adapter("fan-other"));
        let token = RunToken::new("261116-163000");
        let listed = worktree_list(repo.path());

        for round in 0..50 {
            let second = if round % 2 == 0 { &one } else { &other };
            let first = one.create("main", None, &token.branch(1), &[]);
            let first = first.unwrap_or_else(|e| panic!("round {round}: {e}"));
            let next = second.create("main", None, &token.branch(2), &[]);
            let next = next.unwrap_or_else(|e| panic!("round {round}: {e}"));
            let barrier = &Barrier::new(2);
            let (one, second) = (&one, second);
            let (a, b) = thread::scope(|s| {
                let a = s.spawn(move || {
                    barrier.wait();
                    one.teardown(first)
                });
                let b = s.spawn(move || {
                    barrier.wait();
                    second.teardown(next)
                });
                (a.join().unwrap(), b.join().unwrap())
            });
            assert_eq!(a, Ok(()), "round {round}");
            assert_eq!(b, Ok(()), "round {round}");
            assert_eq!(worktree_list(repo.path()), listed, "round {round}");
            assert_eq!(afkd_branches(repo.path()), "", "round {round}");
        }
    }

    #[test]
    fn a_lock_is_lost_on_a_lock_file_or_a_ref_and_not_on_a_locked_copy() {
        assert!(lost_a_lock(
            "fatal: Unable to create '/r/.git/index.lock': File exists."
        ));
        assert!(lost_a_lock(
            "error: cannot lock ref 'refs/heads/x': Unable to create 'x.lock'"
        ));
        assert!(!lost_a_lock(
            "fatal: cannot remove a locked working tree, lock reason: held"
        ));
        assert!(!lost_a_lock("fatal: Invalid path '/r/.git/worktrees/x'"));
    }

    #[test]
    fn the_copy_is_added_and_removed_and_no_narration_is_written() {
        // The real worktree git commands (add on create, remove + branch -D on teardown) run
        // silently: the adapter holds no channel to write to, and the step is the trace's to
        // tell. The copy is still cut, on its branch, and gone with its branch after.
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let token = RunToken::new("narr");
        let branches = || {
            let out = Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(["branch", "--list", "afkd/run/narr"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };

        let wt = wts
            .create("main", None, &token, &[])
            .expect("create worktree");
        let path = wt.path().to_path_buf();
        assert!(path.join("seed.txt").exists(), "the copy is cut: {path:?}");
        assert!(branches().ends_with("afkd/run/narr"), "{}", branches());

        wts.teardown(wt).expect("teardown");
        assert!(!path.exists(), "the copy is removed: {path:?}");
        assert_eq!(branches(), "", "its branch is deleted");
    }
}
