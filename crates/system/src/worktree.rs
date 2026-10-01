//! The real [`Worktrees`] adapter over `git worktree`.
//!
//! Each run gets a private checkout off a base revision, into a hidden per-run
//! directory, on a per-run branch named from the run token. A same-named branch
//! left over from a crashed run is **reset** (`-B`) rather than colliding.
//! Teardown force-removes the copy and deletes the branch and never throws.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use afkd_engine::context::RunToken;
use afkd_engine::log::{CapturedOutput, LogStream};
use afkd_engine::worktree::{BackingStore, Worktree, WorktreeError, Worktrees};

use afkd_engine::sandbox::SandboxStack;

use crate::subprocess::{ChildProcessGroups, SpawnSpec, SpawnStdio};

/// The directory under the repo that holds per-run worktree copies, inside the
/// `.afkd/` runtime namespace afkd owns (ADR-0019 §2/§3): a copy lives at
/// `.afkd/worktrees/<token>`, a sibling of the per-run scratch area rather than
/// the old sibling `.afkd-worktrees`. The `.afkd/` ignore line covers it.
const WORKTREE_DIR: &str = ".afkd/worktrees";

// ADR-0015 §6 backing-store layout — the **only** place these git path names live
// (the engine, the sandbox policy algebra, and `config` name none of them; this
// adapter owns all VCS knowledge, ADR-0015 §5). A worktree's `.git` is a file
// pointing at the per-worktree gitdir; the shared **commondir** holds the store git
// writes on `add`/`commit` (`objects`, `refs`, `logs`, …). Granting the commondir
// read-write covers all of those *and* the per-worktree gitdir (which lives under
// it). Within that read-write store these three subdirs/files are carved **read-only**
// to close the sandbox-escape vector: a confined agent that could plant a hook or
// set `core.hooksPath`/`filter.*`/`core.fsmonitor` would get code execution in the
// **unconfined** git afkd runs around the repo (e.g. `git worktree remove`).

/// The hooks dir inside the commondir — read-only carve-out (a planted hook would
/// run unconfined at the next git invocation, ADR-0015 §6).
const HOOKS_SUBPATH: &str = "hooks";
/// The repo config file inside the commondir — read-only carve-out (config-injected
/// `core.hooksPath`/`filter.*` would execute unconfined, ADR-0015 §6).
const CONFIG_SUBPATH: &str = "config";
/// The per-worktree config override, in the per-worktree gitdir — read-only
/// carve-out for the same reason as `config`: if writable it could set
/// `core.hooksPath` (honored per-worktree when `extensions.worktreeConfig` is on),
/// planting code the **unconfined** git runs (ADR-0015 §6). Git creates this file
/// only lazily (on the first per-worktree config write), so the adapter **touches**
/// an empty one at worktree creation (see [`GitWorktrees::touch_config_worktree`])
/// to guarantee it exists before the backing store is computed — then it is carved
/// read-only **unconditionally**, so a confined agent can never create or modify it
/// (and enabling `worktreeConfig` later cannot open a hole). An empty
/// `config.worktree` is semantically inert: git reads it as no per-worktree
/// overrides whether or not the extension is enabled.
const CONFIG_WORKTREE_FILE: &str = "config.worktree";

/// Creates and tears down `git` worktrees under one repository.
pub struct GitWorktrees {
    repo: PathBuf,
    process_groups: Arc<ChildProcessGroups>,
    /// The per-service narration channel (the service-log overhaul): the `{sink,
    /// prefix}` pair the **real** worktree git commands narrate their tagged `[RUN]`
    /// / result lines through, so they land in the same per-service ring as the
    /// `run_cmd` path and the interpreter's `[wt]` enter/leave lines. `None` (the
    /// default, and unit-test construction) ⇒ the adapter narrates nothing; the
    /// `ServiceRunner` shares the one sink onto it via `set_narration`.
    narration: Option<CapturedOutput>,
    /// The owning service's name, prepended as a path segment to the two repo-global
    /// worktree namespaces (branch `afkd/run/<ns>/<token>`, dir
    /// `.afkd/worktrees/<ns>/<token>`) so two services sharing a `work_dir` and running
    /// on the same second — thus minting the SAME run token (`RunKind::Interval`/
    /// `Manual` are not service-qualified) — can never mint the same branch/dir and
    /// reset or remove each other's live checkout. `None` (the default, and unit-test
    /// construction) ⇒ today's un-namespaced `afkd/run/<token>` shape; the
    /// `ServiceRunner` sets it via `set_namespace`. Uniqueness now lives in the
    /// `<service>/<token>` pair, mirroring the per-service scratch root
    /// (`.afkd/runs/<service>`) and the service-qualified lifecycle token.
    ///
    /// **Invariant: already encoded, never a raw qualified name.** `set_namespace`
    /// runs the name through [`afkd_config::name_segment`] on the way in, so a
    /// namespaced `lunchbox::develop` is held (and formatted) as the single segment
    /// `lunchbox.develop` — git's `check-ref-format` forbids `:` in a ref, so the raw
    /// spelling could not name a branch at all.
    namespace: Option<String>,
}

impl GitWorktrees {
    /// A worktree adapter rooted at `repo`, sharing `process_groups`.
    pub fn new(repo: impl Into<PathBuf>, process_groups: Arc<ChildProcessGroups>) -> Self {
        Self {
            repo: repo.into(),
            process_groups,
            narration: None,
            namespace: None,
        }
    }

    /// Route the **real** worktree git commands' narration through `narration` (the
    /// consuming builder form). The per-service runner mirrors this via
    /// [`Self::set_narration`] so the adapter and the interpreter share the one
    /// channel.
    pub fn with_narration(mut self, narration: Option<CapturedOutput>) -> Self {
        self.narration = narration;
        self
    }

    /// Set the adapter's narration channel in place — the `&mut self` form
    /// [`ServiceRunner::with_narration`](crate::service::ServiceRunner::with_narration)
    /// uses, which holds the adapter behind a field and so cannot consume + rebuild it.
    pub(crate) fn set_narration(&mut self, narration: Option<CapturedOutput>) {
        self.narration = narration;
    }

    /// Qualify this adapter's worktree branch and dir with the owning service's name in
    /// place — the `&mut self` form
    /// [`ServiceRunner::with_worktree_namespace`](crate::service::ServiceRunner::with_worktree_namespace)
    /// uses, which holds the adapter behind a field and so cannot consume + rebuild it.
    /// See [`Self::namespace`] for why: two services sharing a `work_dir` mint the same
    /// run token, so the service segment is what disambiguates their checkouts.
    ///
    /// Encodes here rather than at either formatter, so the field's ref-safety
    /// invariant holds for every present and future reader of it — and so a direct
    /// caller cannot hand the adapter a `::` name it could never turn into a branch.
    /// [`afkd_config::name_segment`] is idempotent, so an already-encoded segment is
    /// passed through untouched — and it **lowercases**, since a name's identity ignores
    /// case: a PascalCase rename keeps cutting branches under the prefix it already had.
    pub(crate) fn set_namespace(&mut self, namespace: Option<String>) {
        self.namespace = namespace.map(|ns| afkd_config::name_segment(&ns));
    }

    /// Emit one tagged narration line for a real git command into the per-service
    /// ring, framed identically to the `run_cmd` and interpreter narration via the
    /// shared `engine::narrate` tag column. A no-op when no channel is installed.
    fn narrate(&self, tag_label: &str, text: &str) {
        if let Some(narration) = &self.narration {
            narration.emit(
                LogStream::Stderr,
                &format!("{} {text}", afkd_engine::narrate::tag(tag_label)),
            );
        }
    }

    /// The per-run branch name derived from a run token, qualified by the owning
    /// service when a [`Self::namespace`] is set: `afkd/run/<service>/<token>`, or the
    /// un-namespaced `afkd/run/<token>` (unit-test default). The `<service>` is the
    /// service's qualified name **encoded** by [`afkd_config::name_segment`] (`::` →
    /// `.`, because `git check-ref-format` forbids `:` in a ref) — one flat segment at
    /// any namespace depth — and the `<token>` never contains a `/`, so the branch
    /// still round-trips unambiguously to its `<service>/<token>` scratch/dir leaf.
    fn branch_for(&self, token: &RunToken) -> String {
        match &self.namespace {
            Some(ns) => format!("afkd/run/{ns}/{}", token.as_str()),
            None => format!("afkd/run/{}", token.as_str()),
        }
    }

    /// The per-run worktree directory for a run token, qualified by the owning service
    /// when a [`Self::namespace`] is set: `.afkd/worktrees/<service>/<token>`, or the
    /// un-namespaced `.afkd/worktrees/<token>` (unit-test default). The (now one-level-
    /// deeper) intermediate dir is created by `create`'s `create_dir_all(parent)`.
    /// Consumes the same encoded segment [`Self::branch_for`] does — one dir level at
    /// any namespace depth — which is what keeps the branch tail a plain `join` onto
    /// this path.
    fn dir_for(&self, token: &RunToken) -> PathBuf {
        let root = self.repo.join(WORKTREE_DIR);
        match &self.namespace {
            Some(ns) => root.join(ns).join(token.as_str()),
            None => root.join(token.as_str()),
        }
    }

    /// Ensure an empty `config.worktree` exists in the copy's per-worktree gitdir,
    /// so it is **always** present before [`Self::backing_store_for`] computes the
    /// store and can be carved read-only unconditionally (ADR-0015 §6).
    ///
    /// Git creates `config.worktree` only lazily (on the first per-worktree config
    /// write); were it absent at spawn, the backing store's `.exists()` filter would
    /// drop the carve-out and leave the file **writable** inside the read-write
    /// gitdir — a confined agent could then write `[core] hooksPath = …` there and
    /// get code execution in the unconfined git afkd runs around the worktree.
    /// An empty `config.worktree` is inert (git reads it as no per-worktree
    /// overrides), so materializing it changes no behavior but closes the vector.
    ///
    /// Resolves the per-worktree gitdir by asking git from inside the copy (all VCS
    /// path knowledge stays here, ADR-0015 §5). Best-effort: if the path cannot be
    /// resolved the create still proceeds; the carve-out simply falls back to its
    /// prior conditional behavior, and the spawn's working tree is unaffected.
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

    /// Run a `git` subcommand in the repo, tracked in its own process group,
    /// returning whether it succeeded, its exit code (when it exited with one), and
    /// its captured stderr. **Silent** — the narrated callers wrap it; the best-effort
    /// pre-`add` leftover-clear and the internal rev-parse queries use it directly so
    /// they emit nothing (the clear is not a real workflow command — the card §9 says
    /// not to log it).
    fn git(&self, token: &str, args: &[&str]) -> (bool, Option<i32>, String) {
        // The chokepoint builds the `Command` from this spec (mechanism (b)); the
        // capture stdio (null stdin, piped stdout+stderr) is requested here and
        // applied there, so it survives any (unused-here) launcher prefix.
        let spec = SpawnSpec::new("git")
            .arg("-C")
            .arg(self.repo.as_os_str())
            .args(args.iter().map(OsString::from))
            .stdio(SpawnStdio::PipedCapture);
        // afkd's own git infrastructure spawns are never confined: they manage
        // the worktree the confined workload runs *in*, so they pass an empty
        // stack (compose → None ⇒ unconfined).
        match self
            .process_groups
            .output_tracked(token, &spec, &SandboxStack::default())
        {
            Ok(out) => (
                out.status.success(),
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ),
            Err(err) => (false, None, err.to_string()),
        }
    }

    /// Run a **real** worktree git command (worktree add/remove, branch -D) with
    /// narration: a `[RUN] git <args>` start line, then `[{OK|ERR}] git <args>
    /// (exit N, <dur>)` — rendered without the `-C <repo>` noise so the line reads as a
    /// real git command. Returns `(ok, stderr)` for the caller's control flow. The
    /// best-effort leftover-clear and the rev-parse queries stay on the silent
    /// [`Self::git`] (card §9: the clear is not logged).
    fn git_narrated(&self, token: &str, args: &[&str]) -> (bool, String) {
        let rendered = format!("git {}", args.join(" "));
        self.narrate("RUN", &rendered);
        let started = Instant::now();
        let (ok, code, stderr) = self.git(token, args);
        let dur = started.elapsed();
        let tag = if ok { "OK" } else { "ERR" };
        self.narrate(
            tag,
            &format!(
                "{rendered} (exit {}, {})",
                code.unwrap_or(127),
                afkd_engine::narrate::format_duration(dur)
            ),
        );
        (ok, stderr)
    }

    /// Capture a `git` subcommand's **stdout** (trimmed lines), run inside `cwd`
    /// (the worktree copy, so relative-to-this-worktree resolutions are correct),
    /// or `None` on failure. Used to resolve the backing-store paths from git itself
    /// rather than guessing the `.git` layout (ADR-0015 §6).
    fn git_lines_in(&self, cwd: &Path, args: &[&str]) -> Option<Vec<String>> {
        let spec = SpawnSpec::new("git")
            .arg("-C")
            .arg(cwd.as_os_str())
            .args(args.iter().map(OsString::from))
            .stdio(SpawnStdio::PipedCapture);
        match self
            .process_groups
            .output_tracked("", &spec, &SandboxStack::default())
        {
            Ok(out) if out.status.success() => Some(
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect(),
            ),
            _ => None,
        }
    }

    /// The backing store a confined spawn in worktree copy `dir` must reach to
    /// persist its work (ADR-0015 §5/§6).
    ///
    /// Resolves, by asking git from inside the copy:
    /// - the **commondir** (the shared store: `objects`, `refs`, `logs`,
    ///   `packed-refs`, `HEAD`, `config`, `hooks`, …) — granted **read-write**;
    /// - the **per-worktree gitdir** — also granted read-write (it usually lives
    ///   under the commondir, but is granted explicitly for split layouts).
    ///
    /// Inside that read-write store, carves **read-only**: `hooks`, `config` (in the
    /// commondir), and the per-worktree `config.worktree` — the escape vectors of
    /// ADR-0015 §6. The carve-outs are subpaths of a read-write grant; the policy
    /// algebra forces them read-only *after* the read-write parent, so they survive
    /// as read-only islands (the security property, proven by the live test).
    ///
    /// All git path knowledge is confined to this method (ADR-0015 §5). If git
    /// cannot be queried (a non-repo `dir`, or a git failure), returns an **empty**
    /// store — the spawn still gets its working tree, but no backing store; the
    /// failure is the caller's to surface, not silently widened.
    fn backing_store_for(&self, dir: &Path) -> BackingStore {
        // `--path-format=absolute` so both paths are absolute (bind targets must be).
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

        // Read-write: the shared store + the per-worktree gitdir (distinct only in a
        // split layout; harmless to grant both).
        let mut read_write = vec![common_dir.clone()];
        if git_dir != common_dir {
            read_write.push(git_dir.clone());
        }

        // Read-only carve-outs (ADR-0015 §6), inside the read-write grant above.
        // A carve-out binds a real path, so a backend that binds by source path
        // (e.g. bwrap) faults on a missing one — every candidate is filtered to
        // those that exist on disk. `hooks`/`config` always exist in a fresh repo;
        // `config.worktree` is git-created only lazily, so the adapter touches an
        // empty one at worktree creation ([`Self::touch_config_worktree`]) so it is
        // **always** present here and thus carved read-only unconditionally — never
        // left writable, which would re-open the `core.hooksPath` escape (ADR-0015
        // §6). The filter then only ever drops a genuinely-impossible path.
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
}

impl Worktrees for GitWorktrees {
    fn create(&self, from: &str, token: &RunToken) -> Result<Worktree, WorktreeError> {
        let branch = self.branch_for(token);
        let dir = self.dir_for(token);
        let dir_arg = path_str(&dir);
        let key = token.as_str();

        // Ensure the `.afkd/worktrees/` parent exists before `git worktree add`
        // creates the per-run leaf (ADR-0019 §3): the copy now nests one level
        // deeper under the `.afkd/` namespace, so the intermediate dir must be
        // present. Best-effort: a failure here surfaces as the `add` below failing.
        if let Some(parent) = dir.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        // Clear any leftover copy from a crashed run so `add` does not collide
        // on the directory (best-effort; the branch is reset by `-B` below). This is
        // **not** narrated (card §9): it exits non-zero on a clean run and would look
        // alarming in the log.
        let _ = self.git(key, &["worktree", "remove", "--force", &dir_arg]);

        let (ok, stderr) = self.git_narrated(
            key,
            &["worktree", "add", "--force", "-B", &branch, &dir_arg, from],
        );
        if ok {
            // ADR-0015 §6: materialize an empty `config.worktree` *before* the store
            // is computed, so the per-worktree config carve-out is always present and
            // thus carved read-only unconditionally (closing the `core.hooksPath`
            // escape through the otherwise read-write gitdir).
            self.touch_config_worktree(&dir);
            // ADR-0015 §5/§6: contribute the copy's backing store so a confined
            // spawn in the body can persist its work (commit) past teardown, with
            // the hooks/config escape vectors carved read-only.
            let backing_store = self.backing_store_for(&dir);
            Ok(Worktree::new(dir, branch).with_backing_store(backing_store))
        } else {
            Err(WorktreeError::new(from, stderr))
        }
    }

    fn teardown(&self, worktree: Worktree) {
        // Best-effort, never throws: remove the copy, then delete the branch.
        // The token is not carried on the handle, so these run untracked — they
        // are short-lived cleanups that the forced-shutdown path need not chase.
        let dir = path_str(worktree.path());
        let _ = self.git_narrated("", &["worktree", "remove", "--force", &dir]);
        let _ = self.git_narrated("", &["branch", "-D", worktree.branch()]);
    }
}

/// A path as an owned string, lossily. Git paths in tests and real repos are
/// UTF-8; should a non-UTF-8 path ever appear, its bytes become replacement
/// characters (a best-effort argument git may still resolve) rather than
/// collapsing to an empty string that would silently target the wrong path.
fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_engine::testutil::RecordingSink;
    use std::process::Command;
    use tempfile::TempDir;

    /// Assert real `git check-ref-format --branch` accepts `branch` — the oracle every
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

    /// Make a tiny git repo with one commit on `main`; return its dir.
    fn init_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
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

        let wt = wts.create("main", &token).expect("create worktree");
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
            store.read_write.iter().any(|p| std::fs::canonicalize(p)
                .map(|c| c == common)
                .unwrap_or(false)),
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
        assert!(ro_names.contains(&"hooks".to_string()), "{ro_names:?}");
        assert!(ro_names.contains(&"config".to_string()), "{ro_names:?}");
        // `config.worktree` is touched at creation (ADR-0015 §6) so it is **always**
        // present and carved read-only unconditionally — never left writable, which
        // would re-open the `core.hooksPath` escape through the read-write gitdir.
        assert!(
            ro_names.contains(&"config.worktree".to_string()),
            "config.worktree must be carved read-only unconditionally: {ro_names:?}"
        );
        // And the file really exists on disk (touched at create), so the carve-out
        // binds a real path rather than being a phantom the `.exists()` filter drops.
        assert!(
            store.read_only.iter().any(|p| p
                .file_name()
                .map(|n| n == "config.worktree")
                .unwrap_or(false)
                && p.exists()),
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

        // Creating again with the same token resets rather than colliding.
        let wt2 = wts.create("main", &token).expect("recreate resets");
        assert_eq!(wt2.path(), wt.path());

        wts.teardown(wt2);
        assert!(!repo.path().join(WORKTREE_DIR).join("abc123").exists());
    }

    /// The abbreviated branch `HEAD` currently resolves to inside a worktree copy.
    fn head_branch(dir: &Path) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert!(out.status.success(), "rev-parse HEAD in {dir:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn two_services_sharing_a_repo_get_independent_worktrees() {
        // The bug: two services over one `work_dir`, running the same second, mint the
        // SAME run token (`RunKind::Interval`/`Manual` are not service-qualified). Under
        // the pre-fix code both collapse to `afkd/run/<token>` at `.afkd/worktrees/<token>`,
        // so the second `create` resets the first's branch and removes its checkout
        // mid-run. With the per-service namespace the branch/dir carry a leading
        // `<service>` segment, so the two runs are independent. Token-agnostic: exercise
        // all three exposed kinds' shapes — Interval (no suffix), Manual (`-m`), and Unit
        // (two providers both claiming the same subject id) — since the service segment is what
        // disambiguates, not the token.
        for raw in [
            "260709-141530",            // Interval — no suffix
            "260709-141530-m",          // Manual — the `t` forced-run path
            "260709-141530-issue-42-1", // Unit — a provider service over one repo
        ] {
            let repo = init_repo();
            let pg = ChildProcessGroups::new();
            let mut a = GitWorktrees::new(repo.path(), Arc::clone(&pg));
            a.set_namespace(Some("svcA".into()));
            let mut b = GitWorktrees::new(repo.path(), Arc::clone(&pg));
            b.set_namespace(Some("svcB".into()));
            let token = RunToken::new(raw);

            let wt_a = a.create("main", &token).expect("svcA create");
            // The second service runs with the identical token. Pre-fix this would
            // reset svcA's branch and remove its checkout.
            let wt_b = b.create("main", &token).expect("svcB create");

            // Two distinct branches, each qualified by its service — the segment is the
            // *encoded* name, so it is folded to lowercase (`name_segment`), which the
            // two services stay distinct under.
            assert_eq!(wt_a.branch(), format!("afkd/run/svca/{raw}"));
            assert_eq!(wt_b.branch(), format!("afkd/run/svcb/{raw}"));
            assert_ne!(wt_a.branch(), wt_b.branch(), "branches must differ ({raw})");

            // Two distinct dirs, each under its service segment.
            assert_ne!(wt_a.path(), wt_b.path(), "dirs must differ ({raw})");
            assert!(
                wt_a.path()
                    .starts_with(repo.path().join(WORKTREE_DIR).join("svca")),
                "svcA dir under its namespace: {:?}",
                wt_a.path()
            );

            // The hard AC: svcA's checkout still exists after svcB's create, and still
            // sits on its own branch — neither removed nor reset.
            assert!(
                wt_a.path().exists() && wt_a.path().join("seed.txt").exists(),
                "svcA's checkout survives svcB's create ({raw})"
            );
            assert_eq!(
                head_branch(wt_a.path()),
                format!("afkd/run/svca/{raw}"),
                "svcA's HEAD is still its own branch, not reset by svcB ({raw})"
            );

            // Round-trip (card test 6, unit level): the branch's `<service>/<token>`
            // tail reconstructs the worktree dir under WORKTREE_DIR.
            let tail = wt_a.branch().strip_prefix("afkd/run/").unwrap();
            assert_eq!(wt_a.path(), &repo.path().join(WORKTREE_DIR).join(tail));

            a.teardown(wt_a);
            b.teardown(wt_b);
        }
    }

    /// Whether `repo` still holds a branch named exactly `branch`.
    fn branch_exists(repo: &Path, branch: &str) -> bool {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["branch", "--list", branch])
            .output()
            .unwrap();
        assert!(out.status.success(), "git branch --list {branch}");
        !String::from_utf8_lossy(&out.stdout).trim().is_empty()
    }

    #[test]
    fn two_namespaced_services_sharing_a_repo_stay_distinct() {
        // The bug this fixes: since ADR-0072/ADR-0073 a service name is `ns::name`, and
        // `git check-ref-format` forbids `:` in a ref — so the raw name made `create`
        // fail outright ("is not a valid branch name") for every namespaced service.
        // Real repo, real git: a mock would happily accept the invalid string. Both
        // services share one repo and run on the SAME token (the reason the namespace
        // is in the branch at all), and the pair is n-level as well as two-level.
        for (name_a, name_b, seg_a, seg_b) in [
            (
                "lunchbox::develop",
                "lunchbox::refine",
                "lunchbox.develop",
                "lunchbox.refine",
            ),
            (
                "lunchbox::promo::develop",
                "lunchbox::promo::refine",
                "lunchbox.promo.develop",
                "lunchbox.promo.refine",
            ),
        ] {
            let repo = init_repo();
            let pg = ChildProcessGroups::new();
            let mut a = GitWorktrees::new(repo.path(), Arc::clone(&pg));
            a.set_namespace(Some(name_a.into()));
            let mut b = GitWorktrees::new(repo.path(), Arc::clone(&pg));
            b.set_namespace(Some(name_b.into()));
            let token = RunToken::new("260722-145032-card-4iCkOmPk-1");
            let raw = token.as_str().to_string();

            let wt_a = a.create("main", &token).expect("namespaced create (a)");
            let wt_b = b.create("main", &token).expect("namespaced create (b)");

            // The namespace collapses to ONE encoded segment at any depth, so the branch
            // is still `afkd/run/<service>/<token>` — three components, no `:` anywhere.
            assert_eq!(wt_a.branch(), format!("afkd/run/{seg_a}/{raw}"));
            assert_eq!(wt_b.branch(), format!("afkd/run/{seg_b}/{raw}"));
            assert!(!wt_a.branch().contains(':'), "ref-safe: {}", wt_a.branch());
            assert_check_ref_format(wt_a.branch());
            assert_check_ref_format(wt_b.branch());
            assert_eq!(
                wt_a.branch()
                    .strip_prefix("afkd/run/")
                    .unwrap()
                    .split('/')
                    .count(),
                2,
                "one flat namespace segment, not one per level: {}",
                wt_a.branch()
            );
            // Same namespace, different leaf — the pair that would collapse if only the
            // namespace prefix (or only the leaf) reached the branch.
            assert_ne!(
                wt_a.branch(),
                wt_b.branch(),
                "branches must differ ({name_a})"
            );
            assert_ne!(wt_a.path(), wt_b.path(), "dirs must differ ({name_a})");

            // The branch tail still round-trips to the dir leaf — the property the
            // `branch_for` doc claims, kept true by encoding the dir segment too.
            let tail = wt_a.branch().strip_prefix("afkd/run/").unwrap();
            assert_eq!(wt_a.path(), &repo.path().join(WORKTREE_DIR).join(tail));

            // The first checkout survives the second create and is still on its own branch.
            assert!(
                wt_a.path().exists() && wt_a.path().join("seed.txt").exists(),
                "{name_a}'s checkout survives {name_b}'s create"
            );
            assert_eq!(head_branch(wt_a.path()), format!("afkd/run/{seg_a}/{raw}"));

            // Teardown must see the same encoded name the create used, or every run leaks
            // a branch: the dir goes AND `branch -D` lands.
            assert!(branch_exists(
                repo.path(),
                &format!("afkd/run/{seg_a}/{raw}")
            ));
            let (path_a, branch_a) = (wt_a.path().to_path_buf(), wt_a.branch().to_string());
            a.teardown(wt_a);
            b.teardown(wt_b);
            assert!(!path_a.exists(), "worktree dir removed: {path_a:?}");
            assert!(
                !branch_exists(repo.path(), &branch_a),
                "branch deleted, not leaked: {branch_a}"
            );
        }
    }

    /// The service names a `daemon.afkd` importing package `selfdev` (written from `src`)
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
        }
        let dir = tempfile::tempdir().expect("a temp dir");
        std::fs::write(
            dir.path().join("daemon.afkd"),
            "package main\n\nimport \"selfdev\"\n",
        )
        .expect("write the entry");
        std::fs::create_dir(dir.path().join("selfdev")).expect("mk the package dir");
        std::fs::write(dir.path().join("selfdev").join("selfdev.afkd"), src)
            .expect("write the package");
        let env = |_: &str| None;
        let outcome = afkd_config::load_v2(
            &dir.path().join("daemon.afkd"),
            &afkd_config::V2Options {
                installed: &[],
                schemas: &NoPlugins,
                env: &env,
                runs_dir: None,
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
        // Real repo, real git: a mock would happily accept an invalid string.
        //
        // The names come from the config crate's own load of a real tree rather than a
        // hardcoded list, so the test tracks the naming rule instead of re-encoding it; only
        // the expected branch is spelled out, so the encoding cannot pass tautologically.
        let services = load_v2_names(
            r#"package selfdev

develop :: service(interval) {
  every     1h
  instances 3

  on_run() {
    $ true
  }
}

bosse :: service(interval) {
  every     1h
  instances 10

  on_run() {
    $ true
  }
}
"#,
        );
        let develop: Vec<String> = services
            .iter()
            .filter(|name| name.starts_with("selfdev.develop."))
            .cloned()
            .collect();
        assert_eq!(
            develop,
            [
                "selfdev.develop.0",
                "selfdev.develop.1",
                "selfdev.develop.2"
            ]
        );
        let bosse: Vec<&String> = services
            .iter()
            .filter(|name| name.starts_with("selfdev.bosse."))
            .collect();
        assert_eq!(bosse.len(), 10, "ten copies: {bosse:?}");

        let token = RunToken::new("260814-073028-card-c1h2LTPp-1");
        let raw = token.as_str().to_string();
        // Every branch any of these copies would cut is one `check-ref-format` accepts.
        for name in develop.iter().chain(bosse) {
            assert_check_ref_format(&format!(
                "afkd/run/{}/{raw}",
                afkd_config::name_segment(name)
            ));
        }

        let repo = init_repo();
        let mut wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        wts.set_namespace(Some(develop[1].clone()));
        let wt = wts
            .create("main", &token)
            .unwrap_or_else(|e| panic!("an instance copy `{}` must cut a branch: {e}", develop[1]));
        let expected = format!("afkd/run/selfdev.develop.1/{raw}");
        assert_eq!(wt.branch(), expected);
        // Git's own read-back, not just the string afkd built: the ref exists and HEAD
        // resolves to it.
        assert_eq!(head_branch(wt.path()), expected);
        assert!(branch_exists(repo.path(), &expected));

        wts.teardown(wt);
        assert!(!branch_exists(repo.path(), &expected), "branch not leaked");
    }

    /// A case rename must not cut a second prefix of branches: `service Afkd::Develop`
    /// and `service afkd::develop` are one name, so both reach `afkd/run/afkd.develop/…`
    /// — over a real repo and a real `git`, since the whole point of the encoding is that
    /// `check-ref-format` accepts it.
    #[test]
    fn a_pascal_case_service_cuts_the_branch_its_lowercase_spelling_does() {
        let repo = init_repo();
        let pg = ChildProcessGroups::new();
        let token = RunToken::new("260910-072958-card-40NPzFzr-1");
        let raw = token.as_str().to_string();
        let expected = format!("afkd/run/afkd.develop/{raw}");

        let mut pascal = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        pascal.set_namespace(Some("Afkd::Develop".into()));
        let wt = pascal
            .create("main", &token)
            .expect("a PascalCase namespaced service cuts a branch");
        assert_eq!(wt.branch(), expected);
        assert_check_ref_format(wt.branch());
        // Git's own read-back, not just the string afkd built.
        assert_eq!(head_branch(wt.path()), expected);
        pascal.teardown(wt);
        assert!(!branch_exists(repo.path(), &expected), "branch not leaked");

        // The lowercase spelling lands on the very same branch — one corpus, not two.
        let mut lower = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        lower.set_namespace(Some("afkd::develop".into()));
        let wt = lower
            .create("main", &token)
            .expect("the lowercase twin too");
        assert_eq!(wt.branch(), expected);
        lower.teardown(wt);

        // A non-ASCII uppercase name folds too — an ASCII-only fold would leave `Ü`
        // standing and cut a second prefix.
        let mut wide = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        wide.set_namespace(Some("MÜNCHEN::Bereitstellung".into()));
        let wt = wide
            .create("main", &token)
            .expect("a wide name cuts a branch");
        assert_eq!(
            wt.branch(),
            format!("afkd/run/münchen.bereitstellung/{raw}")
        );
        assert_check_ref_format(wt.branch());
        assert_eq!(head_branch(wt.path()), wt.branch());
        wide.teardown(wt);
    }

    #[test]
    fn lifecycle_tokens_stay_collision_free_under_the_namespace() {
        // Regression lock (card test 4): the lifecycle token is already service-
        // qualified (`<service>-lifecycle`); adding the worktree namespace keeps
        // init/cleanup worktrees independent across two services — the redundant
        // `afkd/run/<svc>/<svc>-lifecycle` is harmless and still unique.
        let repo = init_repo();
        let pg = ChildProcessGroups::new();
        let mut a = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        a.set_namespace(Some("svcA".into()));
        let mut b = GitWorktrees::new(repo.path(), Arc::clone(&pg));
        b.set_namespace(Some("svcB".into()));

        let wt_a = a
            .create("main", &RunToken::new("svcA-lifecycle"))
            .expect("svcA lifecycle");
        let wt_b = b
            .create("main", &RunToken::new("svcB-lifecycle"))
            .expect("svcB lifecycle");

        // The namespace segment folds (`name_segment`); the token is the caller's own
        // text and does not.
        assert_eq!(wt_a.branch(), "afkd/run/svca/svcA-lifecycle");
        assert_eq!(wt_b.branch(), "afkd/run/svcb/svcB-lifecycle");
        assert_check_ref_format(wt_a.branch());
        assert_check_ref_format(wt_b.branch());
        assert_ne!(wt_a.path(), wt_b.path());

        a.teardown(wt_a);
        b.teardown(wt_b);
    }

    #[test]
    fn config_worktree_is_carved_read_only_when_present() {
        // When a per-worktree config holds real content, it must still be carved
        // read-only (ADR-0015 §6: it can set `core.hooksPath` per worktree). The file
        // is already touched empty at create; here it is filled with a per-worktree
        // value, and the carve-out must persist.
        let repo = init_repo();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new());
        let token = RunToken::new("cfgwt");

        let wt = wts.create("main", &token).expect("create worktree");
        // `--worktree` writes a value into the per-worktree gitdir's `config.worktree`
        // (already touched empty by create). Recreating would reset the copy, so
        // resolve the store directly off this copy.
        let ok = Command::new("git")
            .arg("-C")
            .arg(wt.path())
            .args(["config", "--worktree", "user.name", "isolated"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "writing a per-worktree config");

        // Re-resolve the backing store now that config.worktree exists on disk.
        let store = wts.backing_store_for(wt.path());
        let ro_names: Vec<String> = store
            .read_only
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert!(
            ro_names.contains(&"config.worktree".to_string()),
            "a present config.worktree must be carved read-only: {ro_names:?}"
        );
        wts.teardown(wt);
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
            .create("no-such-rev", &RunToken::new("x"))
            .expect_err("bad revision must fault");
        assert_eq!(err.from, "no-such-rev");
    }

    #[test]
    fn narrates_real_git_commands_and_suppresses_the_pre_add_clear() {
        // The real worktree git commands (add on create, remove + branch -D on
        // teardown) narrate `[RUN]`/result lines through the per-service channel,
        // while the best-effort pre-`add` leftover-clear `worktree remove` is NOT
        // logged — so exactly one narrated `worktree remove` appears (the teardown's).
        let repo = init_repo();
        let captured = RecordingSink::shared();
        let wts = GitWorktrees::new(repo.path(), ChildProcessGroups::new()).with_narration(Some(
            CapturedOutput {
                sink: Arc::clone(&captured) as _,
                prefix: Arc::from(&b"[svc] "[..]),
                node: None,
            },
        ));
        let token = RunToken::new("narr");

        let wt = wts.create("main", &token).expect("create worktree");
        wts.teardown(wt);

        let lines = captured.trimmed();
        let joined = lines.join("\n");
        assert!(
            joined.contains("[RUN] git worktree add"),
            "worktree add narrated: {lines:?}"
        );
        assert!(
            joined.contains("git worktree remove"),
            "worktree remove narrated: {lines:?}"
        );
        assert!(
            joined.contains("git branch -D afkd/run/narr"),
            "branch delete narrated as a real git command: {lines:?}"
        );
        // The pre-`add` leftover-clear remove is silent: only the teardown's remove
        // start line appears.
        let remove_starts = lines
            .iter()
            .filter(|l| l.contains("[RUN] git worktree remove"))
            .count();
        assert_eq!(
            remove_starts, 1,
            "the pre-add clear must not be logged: {lines:?}"
        );
    }
}
