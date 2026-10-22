//! `afkd self-uninstall` — find everything afkd left on this machine, and remove it item
//! by item, so that nothing is left but the configuration the operator wrote.
//!
//! The work splits into a read-only **survey** ([`survey_self_uninstall`]) and a removal
//! per chosen [`Item`] ([`remove_item`]), with the daemon stopped in between
//! ([`stop_daemon`]). The items come in the order the verb asks about them:
//!
//! 1. run worktrees and `afkd/run/` branches, one item per repository — found from the
//!    run history's `run.log`s and the configured services' `work_dir`s, so this is
//!    surveyed before the history goes;
//! 2. run history, logs and daemon state;
//! 3. installed plugins (their settings files are configuration and stay);
//! 4. a systemd **user** unit that runs afkd;
//! 5. runtime files: the run lock, the control socket and this home's temp scratch;
//! 6. the binary itself;
//! 7. the operator's configuration.
//!
//! **Only what afkd made is removed.** In a repository that is decided by afkd's own
//! namespaces alone: a worktree registered under `.afkd/worktrees/` on an `afkd/run/`
//! branch, and a branch under `afkd/run/`. Nothing is forced — a dirty or locked
//! worktree, or a branch `git branch -d` refuses, is reported and left.
//!
//! Every environment and config read happens once, in [`Layout::from_env`], through the
//! resolvers the daemon itself uses ([`paths`], [`crate::install::config_of_record`],
//! [`crate::ephemeral_runs_base`]), so the directories cleaned are the ones that daemon
//! used. Below that the survey and the removals are pure over a [`Layout`], which is what
//! the tests drive over temp dirs. The CLI owns the questions and the rendering.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use afkd_lang::{instance_base, instance_name, name_segment, Config, MAX_INSTANCES};

use crate::paths::{self, DefaultConfigPathError, Family};
use afkd_engine::log::RUN_LOG_FILE;

/// How long [`stop_daemon`] waits for the daemon's graceful drain to release the run
/// lock before it refuses. A drain finishes the runs in flight, so a long agent run can
/// outlive this — and the verb then removes nothing rather than forcing.
const STOP_WAIT: Duration = Duration::from_secs(60);

/// How often the lock is re-probed while waiting for the drain.
const STOP_POLL: Duration = Duration::from_millis(100);

/// How deep under a run base a `run.log` is looked for: `<service>/<run>/run.log` under
/// the persistent base, with a level to spare for an attempt directory.
const RUN_LOG_DEPTH: usize = 4;

/// The narration line `afkd-system`'s worktree adapter writes, after the stamp, when it
/// cuts a run's worktree: `[RUN] git worktree add --force -B <branch> <dir> <from>`. The
/// trace does not record the directory, so this line is the run history's only record
/// of which repository a run worked in.
const WORKTREE_ADD: &str = "[RUN] git worktree add --force -B ";

/// The branch namespace every run's branch is cut under (`afkd/run/<service>/<token>`).
const RUN_BRANCH_PREFIX: &str = "afkd/run/";

/// The directory namespace every run's worktree is checked out under, inside a repo.
const WORKTREE_NAMESPACE: [&str; 2] = [".afkd", "worktrees"];

/// The state files of item 2 — the daemon's own history and bookkeeping. The lock and
/// the socket are item 5's: they are runtime, not history.
const STATE_FILES: [&str; 6] = [
    paths::DAEMON_LOG_FILENAME,
    paths::DAEMON_LOG_OLD_FILENAME,
    paths::STATUS_FILENAME,
    paths::CLAIM_JOURNAL_FILENAME,
    paths::DUE_JOURNAL_FILENAME,
    paths::CODEX_SESSIONS_FILENAME,
];

/// The system unit directories a unit that runs afkd may sit in. A unit there is the
/// operator's — written by a package or by root — so it is listed as kept, never removed.
const SYSTEM_UNIT_DIRS: [&str; 4] = [
    "/etc/systemd/system",
    "/etc/systemd/user",
    "/usr/lib/systemd/system",
    "/usr/lib/systemd/user",
];

/// What the survey and the removals read, resolved once. Built from the environment by
/// [`Layout::from_env`] and by hand in tests.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    /// afkd's config directory (under `$AFKD_HOME`, the same directory as `state_dir`).
    config_dir: PathBuf,
    /// afkd's state directory.
    state_dir: PathBuf,
    /// `<temp>/afkd/runs`, the parent of every ephemeral per-service scratch tree.
    temp_runs: PathBuf,
    /// This home's ephemeral scratch trees, `<temp>/afkd/runs/<segment>`, one per name the
    /// config of record could have run under, with that name.
    temp_trees: Vec<(String, PathBuf)>,
    /// The config's `runs_dir`, when it sets one.
    runs_dir: Option<PathBuf>,
    /// The per-service trees under `runs_dir`.
    runs_dir_trees: Vec<PathBuf>,
    /// The configured services' absolute `work_dir`s.
    service_roots: Vec<PathBuf>,
    /// The config of record, when it exists but could not be read: nothing it names was
    /// looked at, and the items say so.
    config_unread: Option<PathBuf>,
    /// Where a user systemd unit is written.
    user_unit_dir: Option<PathBuf>,
    /// Where a system unit is written.
    system_unit_dirs: Vec<PathBuf>,
    /// The running binary.
    exe: Option<PathBuf>,
}

impl Layout {
    /// Resolve every directory from the environment and the config of record — the only
    /// environment read in this module. Fails `HomeUnset` like every other verb.
    fn from_env() -> Result<Self, DefaultConfigPathError> {
        let unset = |family| DefaultConfigPathError::HomeUnset { family };
        let config_dir = paths::config_dir().ok_or(unset(Family::Config))?;
        let state_dir = paths::state_dir().ok_or(unset(Family::State))?;
        let mut layout = Layout {
            temp_runs: crate::ephemeral_runs_base(&std::env::temp_dir()),
            temp_trees: Vec::new(),
            runs_dir: None,
            runs_dir_trees: Vec::new(),
            service_roots: Vec::new(),
            config_unread: None,
            user_unit_dir: paths::systemd_user_unit_dir(),
            system_unit_dirs: SYSTEM_UNIT_DIRS.iter().map(PathBuf::from).collect(),
            exe: std::env::current_exe().ok(),
            config_dir,
            state_dir,
        };
        match crate::install::config_of_record() {
            (Some(config), _) => layout.read_config(&config),
            (None, warnings) if !warnings.is_empty() => {
                layout.config_unread = Some(layout.config_dir.join(paths::ENTRY_FILENAME));
            }
            (None, _) => {}
        }
        Ok(layout)
    }

    /// Take what the config of record names: each service's temp tree and `runs_dir`
    /// tree, and its `work_dir`.
    fn read_config(&mut self, config: &Config) {
        let segments = service_segments(config);
        self.temp_trees = segments
            .iter()
            .map(|(segment, name)| (name.clone(), self.temp_runs.join(segment)))
            .collect();
        if let Some(setting) = &config.runs_dir {
            let root = PathBuf::from(&setting.value);
            self.runs_dir_trees = segments.keys().map(|segment| root.join(segment)).collect();
            self.runs_dir = Some(root);
        }
        // A relative `work_dir` names a directory under whatever directory the daemon was
        // started in, which nothing records; the `run.log` scan still finds its repo.
        let roots: BTreeSet<PathBuf> = config
            .services
            .iter()
            .filter(|service| service.root.is_absolute())
            .map(|service| service.root.clone())
            .collect();
        self.service_roots = roots.into_iter().collect();
    }

    /// Every base a run's `run.log` may sit under: the persistent corpus, the `runs_dir`
    /// trees, and the temp trees (a `keep_runs on_fail` run killed with its daemon is never
    /// relocated, so its record exists only there).
    fn run_bases(&self) -> Vec<PathBuf> {
        let mut bases = vec![self.state_dir.join(paths::RUNS_LEAF)];
        bases.extend(self.runs_dir_trees.iter().cloned());
        bases.extend(self.temp_trees.iter().map(|(_, tree)| tree.clone()));
        bases
    }

    /// Whether config and state are one directory (`$AFKD_HOME`).
    fn flat(&self) -> bool {
        self.config_dir == self.state_dir
    }
}

/// Every run-directory segment a service of `config` may have written under, mapped to
/// the name it stands for: each service's own, and each copy of its instance family
/// (`develop.0` … `develop.9`), since a pool mints its copies at run time.
fn service_segments(config: &Config) -> BTreeMap<String, String> {
    let mut segments = BTreeMap::new();
    for service in &config.services {
        let base = instance_base(&service.name).unwrap_or(&service.name);
        let family = (0..MAX_INSTANCES).map(|index| instance_name(base, index));
        for name in std::iter::once(base.to_string()).chain(family) {
            segments.entry(name_segment(&name)).or_insert(name);
        }
        segments
            .entry(name_segment(&service.name))
            .or_insert_with(|| service.name.clone());
    }
    segments
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItemKind {
    /// Run worktrees and `afkd/run/` branches in one repository.
    Worktrees {
        /// The repository's main checkout.
        repo: PathBuf,
    },
    /// Run history, logs and daemon state.
    History,
    /// Installed plugins.
    Plugins,
    /// A systemd user unit that runs afkd.
    UserUnit,
    /// The run lock, the control socket and this home's temp scratch.
    Runtime,
    /// The `afkd` binary.
    Binary,
    /// The operator's configuration.
    Config,
}

/// One thing the verb asks about: what it is, how big, and what removing it does.
#[derive(Debug, Clone)]
pub struct Item {
    /// Which kind of item this is.
    pub kind: ItemKind,
    /// What the question names: `Remove <label>?`.
    pub label: String,
    /// The bytes it holds on disk (symlinks not followed).
    pub bytes: u64,
    /// One line per path or ref removing it takes.
    pub details: Vec<String>,
    /// What removing it does *not* do, or what was not looked at.
    pub notes: Vec<String>,
    /// The answer an empty reply on a terminal gives.
    pub default_yes: bool,
    plan: Plan,
}

/// How an item is removed.
#[derive(Debug, Clone)]
enum Plan {
    /// Remove each path (a directory recursively), then each of `then_rmdir` in order
    /// when it is left empty, then reload the user manager when `systemd_reload`.
    Paths {
        paths: Vec<PathBuf>,
        then_rmdir: Vec<PathBuf>,
        systemd_reload: bool,
    },
    /// The git work in one repository.
    Repo(RepoPlan),
}

/// The git work in one repository, decided at survey time. Removal re-reads the repo
/// first, since the daemon's drain may have torn runs down in between, and git itself
/// re-checks the rest (no `--force`, and `branch -d`).
#[derive(Debug, Clone)]
struct RepoPlan {
    /// Where `git -C` runs: the main checkout.
    repo: PathBuf,
    /// afkd's worktrees, by path — directories that are gone included, whose stale entry
    /// `git worktree remove` drops one by one.
    worktrees: Vec<PathBuf>,
    /// afkd's branches to delete, after their worktrees.
    branches: Vec<String>,
    /// The run worktrees afkd made here but will not remove.
    refused: Vec<Refusal>,
    /// The `.afkd` directories whose emptied `worktrees` parents are tidied afterwards.
    namespaces: Vec<PathBuf>,
}

/// A run worktree afkd made but will not remove, and the branch it holds.
#[derive(Debug, Clone)]
struct Refusal {
    worktree: PathBuf,
    branch: String,
    reason: &'static str,
}

impl Refusal {
    fn line(&self) -> String {
        format!(
            "worktree {}: {}, so it and {} stay",
            self.worktree.display(),
            self.reason,
            self.branch
        )
    }
}

/// What the survey found.
#[derive(Debug, Clone)]
pub struct Survey {
    /// The items, in the order they are asked about.
    pub items: Vec<Item>,
    /// What runs afkd but is not afkd's to remove — a system unit.
    pub kept: Vec<String>,
    /// What sits in afkd's namespaces but was not made by afkd, `<what>: <reason>`.
    pub skipped: Vec<String>,
    /// The pid of the daemon that holds this home's run lock, if one does.
    pub daemon: Option<u32>,
    /// Anything about the daemon the operator should know before answering.
    pub notes: Vec<String>,
    layout: Layout,
}

/// What removing one item did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removal {
    /// Each path or ref removed.
    pub removed: Vec<String>,
    /// Each one left behind, `<what>: <reason>`.
    pub skipped: Vec<String>,
    /// What went wrong after the removal itself, which leaves nothing behind.
    pub notes: Vec<String>,
}

impl Removal {
    fn remove_path(&mut self, path: &Path) {
        match remove_path(path) {
            Ok(true) => self.removed.push(path.display().to_string()),
            Ok(false) => {}
            Err(err) => self.skipped.push(format!("{}: {err}", path.display())),
        }
    }

    fn remove_dir_if_empty(&mut self, dir: &Path) {
        if std::fs::remove_dir(dir).is_ok() {
            self.removed.push(dir.display().to_string());
        }
    }
}

/// Why [`stop_daemon`] would not go on. Nothing has been removed when it refuses.
#[derive(Debug, thiserror::Error)]
pub enum StopRefusal {
    /// The daemon was asked to drain and still held the run lock when the wait ran out.
    #[error(
        "afkd (pid {pid}) was asked to stop and is still running after {}s, so nothing was \
         removed: let its runs finish, then re-run",
        waited.as_secs()
    )]
    StillRunning {
        /// The daemon's pid.
        pid: u32,
        /// How long the drain was given.
        waited: Duration,
    },
    /// The daemon could not be signalled — another user's, most often.
    #[error("afkd (pid {pid}) could not be asked to stop ({source}), so nothing was removed")]
    Signal {
        /// The daemon's pid.
        pid: u32,
        /// Why `kill` failed.
        source: std::io::Error,
    },
    /// The run lock is held, but the pid stamped in it cannot be read.
    #[error(
        "afkd holds {} but its pid stamp is unreadable, so nothing was removed: stop it \
         yourself, then re-run",
        lock.display()
    )]
    PidUnknown {
        /// The run lock.
        lock: PathBuf,
    },
}

/// Survey everything afkd left on this machine, without changing anything. The
/// environment and the config of record are read here, once.
pub fn survey_self_uninstall() -> Result<Survey, DefaultConfigPathError> {
    Ok(survey_at(Layout::from_env()?))
}

/// The env-free core of [`survey_self_uninstall`].
fn survey_at(layout: Layout) -> Survey {
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    for repo in repositories(&layout) {
        let (item, foreign) = repo_item(&repo);
        items.extend(item);
        skipped.extend(foreign);
    }
    items.extend(history_item(&layout));
    items.extend(plugins_item(&layout));
    let (unit, kept) = unit_items(&layout);
    items.extend(unit);
    items.extend(runtime_item(&layout));
    items.extend(binary_item(&layout));
    items.extend(config_item(&layout, &items));

    let mut notes = Vec::new();
    let daemon = match lock_holder(&layout.state_dir) {
        LockHolder::Free => None,
        LockHolder::Pid(pid) => Some(pid),
        LockHolder::Unknown => {
            notes.push(format!(
                "afkd holds {} but its pid stamp is unreadable: stop it yourself first",
                layout.state_dir.join(paths::RUN_LOCK_FILENAME).display()
            ));
            None
        }
    };
    Survey {
        items,
        kept,
        skipped,
        daemon,
        notes,
        layout,
    }
}

// --- item 1: run worktrees and branches -------------------------------------------------

/// One repository the run history or the config names, by its git common dir, with every
/// directory that named it.
#[derive(Debug)]
struct Repository {
    dirs: Vec<PathBuf>,
}

/// Every repository afkd ran in, as far as the run history and the config of record
/// say: the repo of each `git worktree add` a `run.log` recorded, and each configured
/// `work_dir`. De-duplicated by git common dir, so a repo two services share, or one
/// named through a linked worktree, is one item.
fn repositories(layout: &Layout) -> Vec<Repository> {
    let mut dirs = BTreeSet::new();
    for base in layout.run_bases() {
        for log in run_logs(&base) {
            dirs.extend(worktree_repos_in(&log));
        }
    }
    dirs.extend(layout.service_roots.iter().cloned());

    let mut by_common: BTreeMap<PathBuf, Repository> = BTreeMap::new();
    for dir in dirs {
        let Some(common) = common_dir(&dir) else {
            continue;
        };
        by_common
            .entry(common)
            .or_insert_with(|| Repository { dirs: Vec::new() })
            .dirs
            .push(dir);
    }
    by_common.into_values().collect()
}

/// Every `run.log` under `base`, at most [`RUN_LOG_DEPTH`] levels down. Symlinks are not
/// followed.
fn run_logs(base: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() && depth > 1 {
                walk(&path, depth - 1, found);
            } else if kind.is_file() && entry.file_name() == RUN_LOG_FILE {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(base, RUN_LOG_DEPTH, &mut found);
    found.sort();
    found
}

/// The repository of each run worktree `log` records cutting.
fn worktree_repos_in(log: &Path) -> BTreeSet<PathBuf> {
    let Ok(file) = File::open(log) else {
        return BTreeSet::new();
    };
    BufReader::new(file)
        .split(b'\n')
        .map_while(Result::ok)
        .filter_map(|line| {
            let line = String::from_utf8_lossy(&line);
            let (_, dir) = parse_worktree_add(&line)?;
            repo_of(&dir)
        })
        .collect()
}

/// The branch and directory of a `run.log` line recording a run worktree being cut —
/// `<YYMMDD> <HH:MM:SS.mmm> [RUN] git worktree add --force -B <branch> <dir> <from>` —
/// or `None` for any other line. Only the adapter's own `[RUN]` tag, right after the
/// stamp, matches: an agent's transcript line carries its own `[<agent>]` tag there, so
/// an echoed command cannot pass for one. Refs and revisions hold no spaces and a path
/// may, so the branch is the first word, the revision the last, and the path between.
fn parse_worktree_add(line: &str) -> Option<(String, PathBuf)> {
    let mut words = line.splitn(3, ' ');
    let date = words.next()?;
    let time = words.next()?;
    let stamped = date.len() == 6
        && date.bytes().all(|b| b.is_ascii_digit())
        && time.len() == 12
        && time.as_bytes()[2] == b':';
    let rest = words.next()?.strip_prefix(WORKTREE_ADD)?;
    if !stamped {
        return None;
    }
    let (branch, rest) = rest.split_once(' ')?;
    let (dir, from) = rest.trim_end().rsplit_once(' ')?;
    let dir = PathBuf::from(dir);
    (!branch.is_empty() && !from.is_empty() && dir.is_absolute()).then(|| (branch.to_string(), dir))
}

/// The directory a run worktree at `dir` was cut from: the part before its last
/// `.afkd/worktrees`. `None` when `dir` is not in that namespace.
fn repo_of(dir: &Path) -> Option<PathBuf> {
    let parts: Vec<Component> = dir.components().collect();
    let at = parts.windows(2).rposition(|pair| {
        pair[0].as_os_str() == WORKTREE_NAMESPACE[0] && pair[1].as_os_str() == WORKTREE_NAMESPACE[1]
    })?;
    Some(parts[..at].iter().collect())
}

/// The `.afkd` directory `path` sits under, when it is inside a `.afkd/worktrees`
/// namespace with at least one level below it.
fn namespace_of(path: &Path) -> Option<PathBuf> {
    let repo = repo_of(path)?;
    let depth = path.components().count();
    (depth > repo.components().count() + 2).then(|| repo.join(WORKTREE_NAMESPACE[0]))
}

/// The canonical git common dir of the repository `dir` is in, or `None` when it is not
/// in one.
fn common_dir(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    let out = git(dir, ["rev-parse", "--git-common-dir"]).ok()?;
    let common = dir.join(out.trim());
    common.canonicalize().ok()
}

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Default)]
struct WorktreeEntry {
    path: PathBuf,
    /// The checked-out branch, `refs/heads/` stripped; `None` when detached or bare.
    branch: Option<String>,
    locked: bool,
    prunable: bool,
}

/// The repository's worktrees, the main one first.
fn worktree_list(repo: &Path) -> Result<Vec<WorktreeEntry>, String> {
    let out = git(repo, ["worktree", "list", "--porcelain"])?;
    let mut entries = Vec::new();
    for block in out.split("\n\n") {
        let mut entry: Option<WorktreeEntry> = None;
        for line in block.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match (key, entry.as_mut()) {
                ("worktree", _) => {
                    entry = Some(WorktreeEntry {
                        path: PathBuf::from(value),
                        ..WorktreeEntry::default()
                    })
                }
                ("branch", Some(entry)) => {
                    entry.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).into())
                }
                ("locked", Some(entry)) => entry.locked = true,
                ("prunable", Some(entry)) => entry.prunable = true,
                _ => {}
            }
        }
        entries.extend(entry);
    }
    Ok(entries)
}

/// The item for one repository, and what sits in afkd's namespaces there that afkd did
/// not make.
fn repo_item(repository: &Repository) -> (Option<Item>, Vec<String>) {
    let Some(first) = repository.dirs.first() else {
        return (None, Vec::new());
    };
    let Ok(list) = worktree_list(first) else {
        return (None, Vec::new());
    };
    let Some((main, linked)) = list.split_first() else {
        return (None, Vec::new());
    };
    let repo = main.path.clone();

    let mut namespaces: BTreeSet<PathBuf> = repository
        .dirs
        .iter()
        .chain(std::iter::once(&repo))
        .map(|dir| dir.join(WORKTREE_NAMESPACE[0]))
        .filter(|ns| ns.join(WORKTREE_NAMESPACE[1]).is_dir())
        .collect();
    let mut plan = RepoPlan {
        repo: repo.clone(),
        worktrees: Vec::new(),
        branches: Vec::new(),
        refused: Vec::new(),
        namespaces: Vec::new(),
    };
    let mut details = Vec::new();
    let mut foreign = Vec::new();
    let mut bytes = 0;
    // Branches a worktree that stays has checked out: `branch -d` would refuse them anyway.
    let mut held = BTreeSet::new();

    for entry in linked {
        let path = entry.path.display();
        let ours = entry
            .branch
            .as_deref()
            .filter(|branch| branch.starts_with(RUN_BRANCH_PREFIX));
        let namespace = namespace_of(&entry.path);
        match (namespace, ours) {
            (Some(namespace), Some(branch)) => {
                namespaces.insert(namespace);
                let refusal = if entry.prunable {
                    None
                } else if entry.locked {
                    Some("locked: git worktree unlock it to let it go")
                } else if is_dirty(&entry.path) {
                    Some("has uncommitted changes")
                } else {
                    None
                };
                if let Some(reason) = refusal {
                    plan.refused.push(Refusal {
                        worktree: entry.path.clone(),
                        branch: branch.to_string(),
                        reason,
                    });
                    held.insert(branch.to_string());
                } else if entry.prunable {
                    details.push(format!(
                        "worktree {path} (its directory is gone) on {branch}"
                    ));
                    plan.worktrees.push(entry.path.clone());
                } else {
                    details.push(format!("worktree {path} on {branch}"));
                    bytes += tree_bytes(&entry.path);
                    plan.worktrees.push(entry.path.clone());
                }
            }
            (Some(_), None) => {
                let on = entry.branch.as_deref().unwrap_or("a detached HEAD");
                foreign.push(format!(
                    "worktree {path}: on {on}, not an afkd/run/ branch, so afkd did not make it"
                ));
            }
            (None, Some(branch)) => {
                foreign.push(format!(
                    "worktree {path}: outside .afkd/worktrees, so afkd did not make it, and \
                     {branch} stays with it"
                ));
                held.insert(branch.to_string());
            }
            (None, None) => {}
        }
    }

    for branch in run_branches(&repo) {
        if !held.contains(&branch) {
            details.push(format!("branch {branch}"));
            plan.branches.push(branch);
        }
    }

    for ns in &namespaces {
        let worktrees = ns.join(WORKTREE_NAMESPACE[1]);
        if only_directories(&worktrees) {
            details.push(format!(
                "empty run directories under {}",
                worktrees.display()
            ));
        }
    }
    plan.namespaces = namespaces.into_iter().collect();

    if details.is_empty() && plan.refused.is_empty() {
        return (None, foreign);
    }
    let notes = plan.refused.iter().map(Refusal::line).collect();
    let item = Item {
        kind: ItemKind::Worktrees { repo: repo.clone() },
        label: format!("run worktrees and afkd/run/ branches in {}", repo.display()),
        bytes,
        details,
        notes,
        default_yes: true,
        plan: Plan::Repo(plan),
    };
    (Some(item), foreign)
}

/// Every branch under `afkd/run/` in `repo`.
fn run_branches(repo: &Path) -> Vec<String> {
    let prefix = format!("refs/heads/{RUN_BRANCH_PREFIX}");
    let Ok(out) = git(
        repo,
        ["for-each-ref", "--format=%(refname)", prefix.as_str()],
    ) else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|line| line.strip_prefix("refs/heads/"))
        .map(str::to_string)
        .collect()
}

/// Whether the worktree at `path` has anything `git worktree remove` would refuse to
/// throw away: a modified or untracked file. A worktree git cannot read counts as dirty.
fn is_dirty(path: &Path) -> bool {
    git(path, ["status", "--porcelain"]).map_or(true, |out| !out.trim().is_empty())
}

/// Remove a repository's afkd worktrees and branches, then tidy the emptied namespaces.
///
/// The plan is judged against the repo as it is now, not as the survey saw it: a run in
/// flight then was drained by the daemon's stop, and its teardown already removed its
/// worktree and branch. What is gone is neither removed again nor reported as kept, and a
/// refusal stands only while its worktree or its branch is still there.
fn remove_repo(plan: &RepoPlan) -> Removal {
    let mut removal = Removal::default();
    let registered: BTreeSet<PathBuf> = match worktree_list(&plan.repo) {
        Ok(list) => list.into_iter().map(|entry| entry.path).collect(),
        Err(err) => {
            removal
                .skipped
                .push(format!("{}: {err}", plan.repo.display()));
            return removal;
        }
    };
    let branches: BTreeSet<String> = run_branches(&plan.repo).into_iter().collect();

    removal.skipped.extend(
        plan.refused
            .iter()
            .filter(|refusal| {
                registered.contains(&refusal.worktree) || branches.contains(&refusal.branch)
            })
            .map(Refusal::line),
    );
    for path in plan
        .worktrees
        .iter()
        .filter(|path| registered.contains(*path))
    {
        // No `--force`: git itself refuses a worktree that grew changes since the survey.
        let args = [
            OsStr::new("worktree"),
            OsStr::new("remove"),
            path.as_os_str(),
        ];
        match git(&plan.repo, args) {
            Ok(_) => removal.removed.push(format!("worktree {}", path.display())),
            Err(err) => removal
                .skipped
                .push(format!("worktree {}: {err}", path.display())),
        }
    }
    for branch in plan
        .branches
        .iter()
        .filter(|branch| branches.contains(*branch))
    {
        match git(&plan.repo, ["branch", "-d", branch.as_str()]) {
            Ok(_) => removal.removed.push(format!("branch {branch}")),
            Err(err) if err.contains("not fully merged") => removal.skipped.push(format!(
                "branch {branch}: not merged into {}'s HEAD: git branch -D {branch} to drop it",
                plan.repo.display()
            )),
            Err(err) => removal.skipped.push(format!("branch {branch}: {err}")),
        }
    }
    for ns in &plan.namespaces {
        let worktrees = ns.join(WORKTREE_NAMESPACE[1]);
        prune_empty_dirs(&worktrees);
        if std::fs::remove_dir(ns).is_ok() {
            removal.removed.push(ns.display().to_string());
        } else if !worktrees.exists() {
            removal.removed.push(worktrees.display().to_string());
        }
    }
    removal
}

/// Whether `dir` exists and holds nothing but directories, all the way down.
fn only_directories(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().all(|entry| {
        entry.file_type().is_ok_and(|kind| kind.is_dir()) && only_directories(&entry.path())
    })
}

/// Remove every directory under and including `dir` that is left empty, deepest first.
/// Anything holding a file stays, and so does every directory above it.
fn prune_empty_dirs(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                prune_empty_dirs(&entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

// --- items 2 to 7 -------------------------------------------------------------------------

/// A path-removal item over those of `paths` that exist, or `None` when none does.
fn paths_item(
    kind: ItemKind,
    label: String,
    paths: Vec<PathBuf>,
    then_rmdir: Vec<PathBuf>,
    notes: Vec<String>,
) -> Option<Item> {
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .filter(|path| path.symlink_metadata().is_ok())
        .collect();
    if paths.is_empty() {
        return None;
    }
    Some(Item {
        bytes: paths.iter().map(|path| tree_bytes(path)).sum(),
        details: paths
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        default_yes: !matches!(kind, ItemKind::UserUnit | ItemKind::Config),
        kind,
        label,
        notes,
        plan: Plan::Paths {
            paths,
            then_rmdir,
            systemd_reload: false,
        },
    })
}

/// The note an item carries when the config of record exists but could not be read.
fn unread_note(layout: &Layout, what: &str) -> Vec<String> {
    layout
        .config_unread
        .iter()
        .map(|config| {
            format!(
                "{} could not be read, so {what} was not looked at",
                config.display()
            )
        })
        .collect()
}

/// Item 2: the run corpus (and the `runs_dir` trees), the daemon logs and the daemon's
/// state files, each atomic-write leftover included.
fn history_item(layout: &Layout) -> Option<Item> {
    let state = &layout.state_dir;
    let mut paths = vec![state.join(paths::RUNS_LEAF)];
    for leaf in STATE_FILES {
        let path = state.join(leaf);
        if leaf.ends_with(".json") {
            paths.push(path.with_extension("json.tmp"));
        }
        paths.push(path);
    }
    paths.extend(layout.runs_dir_trees.iter().cloned());
    paths_item(
        ItemKind::History,
        "run history, logs and daemon state".to_string(),
        paths,
        layout.runs_dir.iter().cloned().collect(),
        unread_note(layout, "a runs_dir it names, if any,"),
    )
}

/// Item 3: every installed plugin's directory, and the install verbs' staging scratch.
/// Read from the filesystem rather than through plugin discovery, so a plugin whose
/// manifest no longer parses is found too. A settings file (`@scope/name.afkd`) is the
/// operator's configuration, so it — and the scope directory holding it — stays.
fn plugins_item(layout: &Layout) -> Option<Item> {
    let root = layout.config_dir.join(paths::PLUGINS_SUBDIR_LEAF);
    let mut paths = Vec::new();
    let mut then_rmdir = Vec::new();
    for entry in sorted_entries(&root) {
        let is_scope = entry
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('@'));
        if is_scope && entry.is_dir() && !entry.is_symlink() {
            paths.extend(sorted_entries(&entry).into_iter().filter(|p| p.is_dir()));
            then_rmdir.push(entry);
        } else if entry.is_dir() {
            paths.push(entry);
        }
    }
    then_rmdir.push(root);
    paths.push(layout.config_dir.join(crate::install::STAGING_LEAF));
    let notes = vec![
        "removed even where your configuration still uses them — afkd itself is going away"
            .to_string(),
        "their settings files (plugins/<name>.afkd) are configuration, and go only with it"
            .to_string(),
    ];
    paths_item(
        ItemKind::Plugins,
        "installed plugins".to_string(),
        paths,
        then_rmdir,
        notes,
    )
}

/// Item 4, and what is kept: the user units that run afkd, and the system units that do.
/// Removing a user unit takes its file, its `*.wants`/`*.requires` links and its
/// `<unit>.d` drop-ins, then reloads the user manager.
fn unit_items(layout: &Layout) -> (Option<Item>, Vec<String>) {
    let kept = layout
        .system_unit_dirs
        .iter()
        .flat_map(|dir| units_running_afkd(dir))
        .map(|unit| {
            format!(
                "{}: a system unit, the operator's to remove",
                unit.display()
            )
        })
        .collect();
    let Some(dir) = &layout.user_unit_dir else {
        return (None, kept);
    };
    let units = units_running_afkd(dir);
    let mut paths = Vec::new();
    let mut then_rmdir = Vec::new();
    for unit in &units {
        let Some(name) = unit.file_name() else {
            continue;
        };
        paths.push(unit.clone());
        let mut dropins = unit.clone().into_os_string();
        dropins.push(".d");
        paths.push(PathBuf::from(dropins));
        for links in sorted_entries(dir) {
            let leaf = links.file_name().unwrap_or_default().to_string_lossy();
            let wanted = leaf.ends_with(".wants") || leaf.ends_with(".requires");
            if wanted && links.join(name).symlink_metadata().is_ok() {
                paths.push(links.join(name));
                then_rmdir.push(links);
            }
        }
    }
    let names: Vec<String> = units
        .iter()
        .filter_map(|unit| unit.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let label = match names.as_slice() {
        [one] => format!("the systemd user unit {one}, which runs afkd"),
        many => format!("the systemd user units {}, which run afkd", many.join(", ")),
    };
    let mut item = paths_item(ItemKind::UserUnit, label, paths, then_rmdir, Vec::new());
    if let Some(Item {
        plan: Plan::Paths { systemd_reload, .. },
        ..
    }) = &mut item
    {
        *systemd_reload = true;
    }
    (item, kept)
}

/// The `*.service` units in `dir` whose `ExecStart` runs afkd.
fn units_running_afkd(dir: &Path) -> Vec<PathBuf> {
    sorted_entries(dir)
        .into_iter()
        .filter(|unit| unit.extension() == Some(OsStr::new("service")) && unit.is_file())
        .filter(|unit| std::fs::read_to_string(unit).is_ok_and(|text| unit_runs_afkd(&text)))
        .collect()
}

/// Whether a unit file's `ExecStart=` runs afkd: its program, past systemd's `-@:+!`
/// prefixes and through a leading `env` and its `VAR=value` words, is named exactly
/// `afkd`. `afkd-helper` or an `ExecStartPre=` does not count.
fn unit_runs_afkd(text: &str) -> bool {
    text.lines()
        .filter_map(|line| line.trim().split_once('='))
        .filter(|(key, _)| key.trim() == "ExecStart")
        .any(|(_, command)| {
            let command = command.trim().trim_start_matches(['-', '@', ':', '+', '!']);
            let mut words = command.split_whitespace();
            let named =
                |word: &str, name: &str| Path::new(word).file_name() == Some(OsStr::new(name));
            match words.next() {
                Some(program) if named(program, "env") => words
                    .find(|word| !word.contains('=') && !word.starts_with('-'))
                    .is_some_and(|program| named(program, "afkd")),
                Some(program) => named(program, "afkd"),
                None => false,
            }
        })
}

/// Item 5: the run lock and the control socket, and this home's temp scratch trees —
/// with `<temp>/afkd/runs` and `<temp>/afkd` after them only when that leaves them empty,
/// so another home's tree, and the parents holding it, survive.
fn runtime_item(layout: &Layout) -> Option<Item> {
    let state = &layout.state_dir;
    let mut paths = vec![
        state.join(paths::RUN_LOCK_FILENAME),
        state.join(paths::SOCKET_FILENAME),
    ];
    let mut notes = Vec::new();
    for (name, tree) in &layout.temp_trees {
        if tree.symlink_metadata().is_err() {
            continue;
        }
        if std::fs::read_dir(tree).is_ok_and(|mut entries| entries.next().is_some()) {
            notes.push(format!(
                "{} is shared by name with any other afkd home that runs a keep_runs on_fail \
                 service called {name}",
                tree.display()
            ));
        }
        paths.push(tree.clone());
    }
    notes.extend(unread_note(
        layout,
        &format!("afkd's temp scratch under {}", layout.temp_runs.display()),
    ));
    let then_rmdir = std::iter::once(layout.temp_runs.clone())
        .chain(layout.temp_runs.parent().map(Path::to_path_buf))
        .collect();
    paths_item(
        ItemKind::Runtime,
        "runtime files: the run lock, the control socket and temp scratch".to_string(),
        paths,
        then_rmdir,
        notes,
    )
}

/// Item 6: the running binary, unlinked last of all.
fn binary_item(layout: &Layout) -> Option<Item> {
    let exe = layout.exe.clone()?;
    paths_item(
        ItemKind::Binary,
        format!("the afkd binary {}", exe.display()),
        vec![exe],
        Vec::new(),
        Vec::new(),
    )
}

/// Item 7: the whole config directory — under `$AFKD_HOME` that is afkd's one directory,
/// so it goes after everything else in it. Its size counts only what the other items
/// leave there.
fn config_item(layout: &Layout, others: &[Item]) -> Option<Item> {
    let mut item = paths_item(
        ItemKind::Config,
        format!("your configuration in {}", layout.config_dir.display()),
        vec![layout.config_dir.clone()],
        Vec::new(),
        Vec::new(),
    )?;
    let inside: BTreeSet<&Path> = others
        .iter()
        .filter_map(|other| match &other.plan {
            Plan::Paths { paths, .. } => Some(paths),
            Plan::Repo(_) => None,
        })
        .flatten()
        .map(PathBuf::as_path)
        .filter(|path| path.starts_with(&layout.config_dir))
        .collect();
    item.bytes = tree_bytes_except(&layout.config_dir, &inside);
    Some(item)
}

// --- stopping the daemon ------------------------------------------------------------------

/// Who holds a state directory's run lock.
#[derive(Debug, PartialEq, Eq)]
enum LockHolder {
    /// Nobody: no daemon supervises this home.
    Free,
    /// The daemon whose pid is stamped in the lock.
    Pid(u32),
    /// Somebody, but the stamp cannot be read — never taken for "not running".
    Unknown,
}

/// Probe `<state dir>/lock` the way `afkd status` does — open it without creating it and
/// try the `flock` — but keep "held, pid unreadable" apart from "free".
fn lock_holder(state_dir: &Path) -> LockHolder {
    let lock = state_dir.join(paths::RUN_LOCK_FILENAME);
    let file = match File::open(&lock) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return LockHolder::Free,
        Err(_) => return LockHolder::Unknown,
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            LockHolder::Free
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            crate::read_lock_pid(&lock).map_or(LockHolder::Unknown, LockHolder::Pid)
        }
        Err(std::fs::TryLockError::Error(_)) => LockHolder::Unknown,
    }
}

/// Stop the daemon supervising this home, if one is, and wait for its drain to release
/// the run lock. It is asked the way a service manager asks — `SIGTERM`, the graceful
/// drain — or, when a user unit found by the survey runs it, through `systemctl --user
/// stop`, so `Restart=always` does not bring it back. It is never forced: a daemon still
/// running after the wait is a refusal, and nothing may be removed.
pub fn stop_daemon(survey: &Survey) -> Result<(), StopRefusal> {
    let units = survey
        .layout
        .user_unit_dir
        .as_deref()
        .map(units_running_afkd)
        .unwrap_or_default();
    stop_daemon_at(&survey.layout.state_dir, &units, STOP_WAIT)
}

/// The env-free core of [`stop_daemon`].
fn stop_daemon_at(
    state_dir: &Path,
    user_units: &[PathBuf],
    wait: Duration,
) -> Result<(), StopRefusal> {
    let lock = state_dir.join(paths::RUN_LOCK_FILENAME);
    let pid = match lock_holder(state_dir) {
        LockHolder::Free => return Ok(()),
        LockHolder::Unknown => return Err(StopRefusal::PidUnknown { lock }),
        LockHolder::Pid(pid) => pid,
    };
    // A stamp of 0 would signal this process's own group, and one past `pid_t` a group by
    // its negation: neither names a daemon.
    let target = match libc::pid_t::try_from(pid) {
        Ok(target) if target > 0 => target,
        _ => return Err(StopRefusal::PidUnknown { lock }),
    };
    let managed = user_units
        .iter()
        .filter_map(|unit| unit.file_name())
        .find(|unit| unit_main_pid(unit) == Some(pid));
    let stopped = managed
        .is_some_and(|unit| systemctl([OsStr::new("--user"), OsStr::new("stop"), unit]).is_ok());
    if !stopped {
        // SAFETY: `kill` with a positive pid and a valid signal number.
        if unsafe { libc::kill(target, libc::SIGTERM) } != 0 {
            let source = std::io::Error::last_os_error();
            return Err(StopRefusal::Signal { pid, source });
        }
    }
    let deadline = Instant::now() + wait;
    while lock_holder(state_dir) != LockHolder::Free {
        if Instant::now() >= deadline {
            return Err(StopRefusal::StillRunning { pid, waited: wait });
        }
        std::thread::sleep(STOP_POLL);
    }
    Ok(())
}

/// The main pid the user manager reports for `unit`, when it runs one.
fn unit_main_pid(unit: &OsStr) -> Option<u32> {
    let args = [
        OsStr::new("--user"),
        OsStr::new("show"),
        OsStr::new("--property=MainPID"),
        OsStr::new("--value"),
        unit,
    ];
    systemctl(args)
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|pid| *pid != 0)
}

// --- removing -----------------------------------------------------------------------------

/// Remove one surveyed item. Every fault becomes a `skipped` entry; nothing panics and
/// nothing is forced.
pub fn remove_item(item: &Item) -> Removal {
    match &item.plan {
        Plan::Repo(plan) => remove_repo(plan),
        Plan::Paths {
            paths,
            then_rmdir,
            systemd_reload,
        } => {
            let mut removal = Removal::default();
            for path in paths {
                removal.remove_path(path);
            }
            for dir in then_rmdir {
                removal.remove_dir_if_empty(dir);
            }
            if *systemd_reload {
                removal.notes.extend(reload_user_manager());
            }
            removal
        }
    }
}

/// Without `$AFKD_HOME` the state directory is afkd's alone, so once the history (item 2)
/// and the runtime files (item 5) are gone — removed, or never there — it is removed
/// whole, taking anything the survey did not list. `None` when that does not apply.
pub fn sweep_state_dir(survey: &Survey, history_done: bool, runtime_done: bool) -> Option<Removal> {
    let state = &survey.layout.state_dir;
    if survey.layout.flat() || !history_done || !runtime_done || state.symlink_metadata().is_err() {
        return None;
    }
    let mut removal = Removal::default();
    removal.remove_path(state);
    Some(removal)
}

/// Tell the user manager its units changed, when `systemctl` is there to tell. A failure
/// is a note: the unit files are already gone.
fn reload_user_manager() -> Option<String> {
    match systemctl([OsStr::new("--user"), OsStr::new("daemon-reload")]) {
        Ok(_) | Err(None) => None,
        Err(Some(err)) => Some(format!("systemctl --user daemon-reload failed: {err}")),
    }
}

// --- helpers ------------------------------------------------------------------------------

/// Run `git -C <dir> <args>` with no terminal to prompt on and English messages, and
/// capture its stdout — or the first line it complained with.
fn git<I, S>(dir: &Path, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("git could not run: {err}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(complaint(&output.stderr).unwrap_or_else(|| format!("git failed ({})", output.status)))
}

/// Run `systemctl <args>`. `Err(None)` when there is no `systemctl` to run.
fn systemctl<I, S>(args: I) -> Result<String, Option<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|_| None)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(Some(
        complaint(&output.stderr).unwrap_or_else(|| format!("exited {}", output.status)),
    ))
}

/// The first non-blank stderr line, its `fatal:`/`error:` lead dropped.
fn complaint(stderr: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .map(|line| {
            line.strip_prefix("fatal: ")
                .or_else(|| line.strip_prefix("error: "))
                .unwrap_or(line)
        })
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// The entries of `dir`, sorted; empty when it cannot be read.
fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    entries.sort();
    entries
}

/// Remove `path` — a directory recursively, anything else (a symlink included) as a
/// file. `Ok(false)` when it is already gone.
fn remove_path(path: &Path) -> std::io::Result<bool> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.is_dir() {
        std::fs::remove_dir_all(path)?;
    } else {
        std::fs::remove_file(path)?;
    }
    Ok(true)
}

/// The bytes under `path`, symlinks not followed.
fn tree_bytes(path: &Path) -> u64 {
    tree_bytes_except(path, &BTreeSet::new())
}

/// The bytes under `path`, leaving out each subtree in `except`.
fn tree_bytes_except(path: &Path, except: &BTreeSet<&Path>) -> u64 {
    if except.contains(path) {
        return 0;
    }
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| tree_bytes_except(&entry.path(), except))
                .sum()
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    /// A `Layout` over `root` alone: no environment, no config of record.
    fn layout(root: &Path) -> Layout {
        Layout {
            config_dir: root.join("config"),
            state_dir: root.join("state"),
            temp_runs: root.join("tmp").join("afkd").join("runs"),
            temp_trees: Vec::new(),
            runs_dir: None,
            runs_dir_trees: Vec::new(),
            service_roots: Vec::new(),
            config_unread: None,
            user_unit_dir: Some(root.join("units")),
            system_unit_dirs: vec![root.join("system-units")],
            exe: None,
        }
    }

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// Run git in `dir`, with an identity for the commits, and insist it succeeded.
    fn run_git(dir: &Path, args: &[&str]) -> String {
        let mut all = vec![
            "-c",
            "user.name=afkd",
            "-c",
            "user.email=afkd@example.invalid",
        ];
        all.extend_from_slice(args);
        git(dir, &all).unwrap_or_else(|err| panic!("git {args:?} in {}: {err}", dir.display()))
    }

    /// A repository at `dir` with one commit on `main`.
    fn repo_at(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).expect("mk repo dir");
        run_git(dir, &["init", "-q", "-b", "main"]);
        run_git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
        dir.canonicalize().expect("canonical repo")
    }

    /// Cut a worktree at `<repo>/<rel>` on a new `branch`, as a run would.
    fn worktree(repo: &Path, rel: &str, branch: &str) -> PathBuf {
        let path = repo.join(rel);
        let spelled = path.display().to_string();
        run_git(
            repo,
            &["worktree", "add", "-q", "-b", branch, &spelled, "HEAD"],
        );
        path
    }

    /// The narration line a run's `run.log` holds for a worktree it cut.
    fn add_line(branch: &str, dir: &Path) -> String {
        format!(
            "261021 04:57:42.938 [RUN] git worktree add --force -B {branch} {} origin/master",
            dir.display()
        )
    }

    /// Write a `run.log` holding `lines` at `<base>/<rel>/run.log`.
    fn run_log(base: &Path, rel: &str, lines: &[String]) {
        let dir = base.join(rel);
        std::fs::create_dir_all(&dir).expect("mk run dir");
        let mut body = String::from("261021 04:57:42.937 [wt] enter in_worktree origin/master\n");
        for line in lines {
            body.push_str(line);
            body.push('\n');
        }
        std::fs::write(dir.join(RUN_LOG_FILE), body).expect("write run.log");
    }

    fn write(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mk parent");
        std::fs::write(path, body).expect("write file");
    }

    fn branches(repo: &Path) -> Vec<String> {
        run_branches(repo)
    }

    fn repo_items(survey: &Survey) -> Vec<&Item> {
        survey
            .items
            .iter()
            .filter(|item| matches!(item.kind, ItemKind::Worktrees { .. }))
            .collect()
    }

    fn item(survey: &Survey, kind: ItemKind) -> &Item {
        survey
            .items
            .iter()
            .find(|item| item.kind == kind)
            .unwrap_or_else(|| panic!("no {kind:?} item in {:#?}", survey.items))
    }

    #[test]
    fn a_worktree_add_line_names_its_branch_and_directory() {
        let real = "261021 04:57:42.938 [RUN] git worktree add --force -B \
                    afkd/run/selfdev.develop.1/261021-045741-unit-4AK7KNpS-1 \
                    /srv/shop/.afkd/worktrees/shop.develop.1/260102-030405-unit-Ab12Cd34-1 \
                    origin/master";
        let (branch, dir) = parse_worktree_add(real).expect("the adapter's own line");
        assert_eq!(
            branch,
            "afkd/run/selfdev.develop.1/261021-045741-unit-4AK7KNpS-1"
        );
        assert_eq!(
            dir,
            Path::new(
                "/srv/shop/.afkd/worktrees/shop.develop.1/260102-030405-unit-Ab12Cd34-1"
            )
        );
        assert_eq!(repo_of(&dir), Some(PathBuf::from("/srv/dev/afkd")));

        // A repo path with a space and a CJK segment: the path is everything between the
        // branch and the revision.
        let spaced = "261021 04:57:42.938 [RUN] git worktree add --force -B afkd/run/notes/tok \
                      /home/ゆき/My Projects/ノート/.afkd/worktrees/notes/tok HEAD";
        let (_, dir) = parse_worktree_add(spaced).expect("a path with a space");
        assert_eq!(
            repo_of(&dir),
            Some(PathBuf::from("/home/ゆき/My Projects/ノート"))
        );

        // A repo that is itself a run worktree: the last namespace is the one that counts.
        let nested = Path::new("/srv/a/.afkd/worktrees/x/t/.afkd/worktrees/y/u");
        assert_eq!(
            repo_of(nested),
            Some(PathBuf::from("/srv/a/.afkd/worktrees/x/t"))
        );

        for other in [
            // The result line after it.
            "261021 04:57:43.032 [OK] git worktree add --force -B afkd/run/a/t /r/.afkd/worktrees/a/t HEAD (exit 0, 94ms)",
            // An agent transcript echoing the command, under its own tag.
            "261021 04:57:46.674 [selfdev.builder] [RUN] git worktree add --force -B afkd/run/a/t /r/.afkd/worktrees/a/t HEAD",
            // A line cut short by a crash: no revision.
            "261021 04:57:42.938 [RUN] git worktree add --force -B afkd/run/a/t",
            // No stamp.
            "[RUN] git worktree add --force -B afkd/run/a/t /r/.afkd/worktrees/a/t HEAD",
            // A relative directory names no repo afkd can find again.
            "261021 04:57:42.938 [RUN] git worktree add --force -B afkd/run/a/t r/.afkd/worktrees/a/t HEAD",
            "",
        ] {
            assert_eq!(parse_worktree_add(other), None, "{other:?}");
        }
        assert_eq!(repo_of(Path::new("/srv/elsewhere/worktrees/a/t")), None);
    }

    #[test]
    fn only_afkds_clean_worktrees_and_merged_branches_go() {
        if !git_available() {
            eprintln!("SKIP selfuninstall: `git` not found on PATH");
            return;
        }
        let root = TempDir::new().expect("tempdir");
        let repo = repo_at(&root.path().join("repo"));
        let clean = worktree(&repo, ".afkd/worktrees/svc/t1", "afkd/run/svc/t1");
        let dirty = worktree(&repo, ".afkd/worktrees/svc/t2", "afkd/run/svc/t2");
        write(&dirty.join("notes.txt"), "work in progress\n");
        let gone = worktree(&repo, ".afkd/worktrees/svc/t3", "afkd/run/svc/t3");
        std::fs::remove_dir_all(&gone).expect("rm a crashed run's copy");
        let foreign = worktree(&repo, ".afkd/worktrees/mine", "topic");
        let user = worktree(&repo, "../user-tree", "feature");
        // A leftover branch carrying a commit nothing merged.
        let unmerged = worktree(&repo, "../scratch", "afkd/run/x");
        run_git(
            &unmerged,
            &["commit", "-q", "--allow-empty", "-m", "unique"],
        );
        run_git(
            &repo,
            &["worktree", "remove", &unmerged.display().to_string()],
        );

        let mut layout = layout(root.path());
        run_log(
            &layout.state_dir.join(paths::RUNS_LEAF),
            "svc/r1",
            &[add_line("afkd/run/svc/t1", &clean)],
        );
        layout.service_roots = Vec::new();
        let survey = survey_at(layout);

        let repos = repo_items(&survey);
        assert_eq!(repos.len(), 1, "{:#?}", survey.items);
        let item = repos[0];
        assert_eq!(item.kind, ItemKind::Worktrees { repo: repo.clone() });
        let details = item.details.join("\n");
        assert!(
            details.contains(&format!("worktree {} on afkd/run/svc/t1", clean.display())),
            "{details}"
        );
        assert!(
            details.contains("(its directory is gone) on afkd/run/svc/t3"),
            "{details}"
        );
        assert!(details.contains("branch afkd/run/x"), "{details}");
        assert!(
            !details.contains("afkd/run/svc/t2"),
            "the dirty run's branch is held: {details}"
        );
        assert!(
            item.notes
                .iter()
                .any(|note| note.contains("t2: has uncommitted changes")),
            "{:?}",
            item.notes
        );
        assert!(
            survey
                .skipped
                .iter()
                .any(|line| line.contains("mine: on topic")),
            "{:?}",
            survey.skipped
        );
        assert!(
            !format!("{survey:?}").contains("user-tree"),
            "a user worktree is not afkd's business"
        );

        let removal = remove_item(item);
        assert!(
            removal
                .removed
                .contains(&format!("worktree {}", clean.display())),
            "{removal:?}"
        );
        assert!(
            removal
                .removed
                .contains(&"branch afkd/run/svc/t1".to_string()),
            "{removal:?}"
        );
        assert!(
            removal
                .removed
                .contains(&"branch afkd/run/svc/t3".to_string()),
            "{removal:?}"
        );
        assert!(
            removal.skipped.iter().any(|line| line
                == &format!(
                "branch afkd/run/x: not merged into {}'s HEAD: git branch -D afkd/run/x to drop it",
                repo.display()
            )),
            "{removal:?}"
        );
        assert!(removal
            .skipped
            .iter()
            .any(|line| line.contains("t2: has uncommitted changes")));

        assert!(!clean.exists());
        assert!(
            dirty.join("notes.txt").is_file(),
            "a dirty run worktree is never forced"
        );
        assert!(foreign.is_dir() && user.is_dir());
        assert_eq!(branches(&repo), ["afkd/run/svc/t2", "afkd/run/x"]);
        let listed = run_git(&repo, &["worktree", "list", "--porcelain"]);
        assert!(
            !listed.contains("svc/t3"),
            "the stale entry is dropped: {listed}"
        );
        assert!(
            listed.contains("svc/t2") && listed.contains("mine") && listed.contains("user-tree")
        );
        // What stays in the namespace keeps it.
        assert!(repo.join(".afkd/worktrees/svc").is_dir());
    }

    #[test]
    fn runs_the_drain_tore_down_after_the_survey_are_neither_removed_nor_kept() {
        if !git_available() {
            eprintln!("SKIP selfuninstall: `git` not found on PATH");
            return;
        }
        let root = TempDir::new().expect("tempdir");
        let repo = repo_at(&root.path().join("repo"));
        let clean = worktree(
            &repo,
            ".afkd/worktrees/notes.1/261021-045741-ノート-1",
            "afkd/run/notes.1/261021-045741-ノート-1",
        );
        let dirty = worktree(
            &repo,
            ".afkd/worktrees/notes.2/261021-045742-ノート-2",
            "afkd/run/notes.2/261021-045742-ノート-2",
        );
        write(&dirty.join("draft.md"), "# 下書き\n\nan agent mid-edit\n");
        // A dirty run the drain does not tear down: `keep_runs` kept it.
        let kept = worktree(&repo, ".afkd/worktrees/beta/t9", "afkd/run/beta/t9");
        write(&kept.join("notes.txt"), "work in progress\n");

        let mut layout = layout(root.path());
        layout.service_roots = vec![repo.clone()];
        let survey = survey_at(layout);
        let item = repo_items(&survey)[0];
        assert!(
            item.details
                .iter()
                .any(|line| line.contains("notes.1/261021-045741-ノート-1 on afkd/run/")),
            "{:?}",
            item.details
        );
        assert_eq!(item.notes.len(), 2, "{:?}", item.notes);

        // The daemon's stop drains both in-flight runs, and each teardown goes as a run's
        // does: `worktree remove --force`, then `branch -D`.
        for (dir, branch) in [
            (&clean, "afkd/run/notes.1/261021-045741-ノート-1"),
            (&dirty, "afkd/run/notes.2/261021-045742-ノート-2"),
        ] {
            let spelled = dir.display().to_string();
            run_git(&repo, &["worktree", "remove", "--force", &spelled]);
            run_git(&repo, &["branch", "-D", branch]);
        }

        let removal = remove_item(item);
        assert_eq!(
            removal.skipped,
            [format!(
                "worktree {}: has uncommitted changes, so it and afkd/run/beta/t9 stay",
                kept.display()
            )],
            "only the run still there is kept"
        );
        assert!(
            !removal.removed.iter().any(|line| line.contains("ノート")),
            "a run already gone is not removed again: {removal:?}"
        );
        assert!(kept.join("notes.txt").is_file());
        assert_eq!(branches(&repo), ["afkd/run/beta/t9"]);
        assert!(!repo.join(".afkd/worktrees/notes.1").exists());
        assert!(!repo.join(".afkd/worktrees/notes.2").exists());

        // With the kept run gone too, nothing is skipped and the namespace goes.
        let spelled = kept.display().to_string();
        run_git(&repo, &["worktree", "remove", "--force", &spelled]);
        run_git(&repo, &["branch", "-D", "afkd/run/beta/t9"]);
        let removal = remove_item(item);
        assert!(removal.skipped.is_empty(), "{removal:?}");
        assert!(!repo.join(".afkd").exists(), "{removal:?}");
    }

    #[test]
    fn a_service_root_names_a_repo_whose_runs_were_pruned() {
        if !git_available() {
            eprintln!("SKIP selfuninstall: `git` not found on PATH");
            return;
        }
        let root = TempDir::new().expect("tempdir");
        // A repo only the config names, holding a lifecycle worktree whose run dir is gone,
        // and a project's own `.afkd/skills` beside it.
        let repo = repo_at(&root.path().join("lifecycle"));
        let leftover = worktree(
            &repo,
            ".afkd/worktrees/svc/svc-lifecycle",
            "afkd/run/svc/svc-lifecycle",
        );
        write(&repo.join(".afkd/skills/review/SKILL.md"), "# review\n");
        // A second repo where only the emptied parents of past runs are left.
        let tidy = repo_at(&root.path().join("tidy"));
        std::fs::create_dir_all(tidy.join(".afkd/worktrees/svc")).expect("mk parents");

        let mut layout = layout(root.path());
        layout.service_roots = vec![repo.clone(), tidy.join(".")];
        let survey = survey_at(layout);
        let repos = repo_items(&survey);
        assert_eq!(repos.len(), 2, "{:#?}", survey.items);

        for item in repos {
            let removal = remove_item(item);
            assert!(removal.skipped.is_empty(), "{removal:?}");
        }
        assert!(!leftover.exists());
        assert!(branches(&repo).is_empty());
        assert!(
            repo.join(".afkd/skills/review/SKILL.md").is_file(),
            "the project's skills stay"
        );
        assert!(!repo.join(".afkd/worktrees").exists());
        assert!(
            !tidy.join(".afkd").exists(),
            "an emptied namespace goes whole"
        );
    }

    #[test]
    fn this_homes_temp_trees_are_scanned_and_removed_and_anothers_stay() {
        if !git_available() {
            eprintln!("SKIP selfuninstall: `git` not found on PATH");
            return;
        }
        let root = TempDir::new().expect("tempdir");
        let repo = repo_at(&root.path().join("only-in-temp"));
        let copy = worktree(&repo, ".afkd/worktrees/alpha/tok", "afkd/run/alpha/tok");
        let mut layout = layout(root.path());
        let alpha = layout.temp_runs.join("alpha");
        layout.temp_trees = vec![("alpha".to_string(), alpha.clone())];
        // A `keep_runs on_fail` run killed with its daemon: its record is in temp alone.
        run_log(&alpha, "r1", &[add_line("afkd/run/alpha/tok", &copy)]);
        let other = layout.temp_runs.join("other").join("keep");
        write(&other, "another home's scratch\n");
        layout.config_unread = Some(root.path().join("config/daemon.afkd"));

        let survey = survey_at(layout.clone());
        assert_eq!(
            repo_items(&survey)[0].kind,
            ItemKind::Worktrees { repo: repo.clone() },
            "the temp tree's run.log names the repo"
        );
        let runtime = item(&survey, ItemKind::Runtime);
        assert_eq!(runtime.details, [alpha.display().to_string()]);
        assert!(
            runtime.notes.iter().any(|note| note.ends_with(
                "is shared by name with any other afkd home that runs a keep_runs on_fail service called alpha"
            )),
            "{:?}",
            runtime.notes
        );
        assert!(
            runtime.notes.iter().any(|note| note.contains(&format!(
                "could not be read, so afkd's temp scratch under {} was not looked at",
                layout.temp_runs.display()
            ))),
            "{:?}",
            runtime.notes
        );
        let removal = remove_item(runtime);
        assert_eq!(removal.removed, [alpha.display().to_string()]);
        assert!(
            other.is_file(),
            "a tree for a name this home does not run stays"
        );

        // With nothing else there, the emptied parents go too.
        std::fs::remove_dir_all(layout.temp_runs.join("other")).expect("rm other");
        std::fs::create_dir_all(&alpha).expect("an empty alpha tree");
        let survey = survey_at(layout.clone());
        let runtime = item(&survey, ItemKind::Runtime);
        assert!(
            !runtime
                .notes
                .iter()
                .any(|note| note.contains("shared by name")),
            "an empty tree holds nothing to share: {:?}",
            runtime.notes
        );
        remove_item(runtime);
        assert!(!root.path().join("tmp/afkd").exists());
        assert!(
            root.path().join("tmp").is_dir(),
            "the temp dir itself is not afkd's"
        );
    }

    #[test]
    fn under_afkd_home_the_items_keep_the_config_until_it_is_asked_for() {
        let root = TempDir::new().expect("tempdir");
        let home = root.path().join("afkd-home");
        let mut layout = layout(root.path());
        layout.config_dir = home.clone();
        layout.state_dir = home.clone();
        write(&home.join("daemon.afkd"), "import \"core\"\n");
        write(&home.join("skills/review/SKILL.md"), "# review\n");
        write(&home.join("plugins/@a/b.afkd"), "token \"…\"\n");
        write(
            &home.join("plugins/@a/b/afkd-plugin.toml"),
            "name = \"b\"\n",
        );
        write(
            &home.join("plugins/legacy/afkd-plugin.toml"),
            "not toml at all [[[\n",
        );
        write(&home.join(".plugin-staging/half/afkd-plugin.toml"), "");
        write(
            &home.join("runs/svc/r1/run.log"),
            "261021 04:57:42.937 [wt] enter\n",
        );
        for leaf in [
            "daemon.log",
            "status.json",
            "status.json.tmp",
            "claims.json",
            "lock",
            "sock",
        ] {
            write(&home.join(leaf), "x");
        }

        let survey = survey_at(layout.clone());
        let config = item(&survey, ItemKind::Config);
        assert!(!config.default_yes);
        for kind in [ItemKind::History, ItemKind::Plugins, ItemKind::Runtime] {
            let item = item(&survey, kind.clone());
            assert!(item.default_yes, "{kind:?}");
            let removal = remove_item(item);
            assert!(removal.skipped.is_empty(), "{removal:?}");
        }
        assert!(
            sweep_state_dir(&survey, true, true).is_none(),
            "the flat dir is the config's too"
        );
        let mut left: Vec<String> = walk(&home);
        left.sort();
        assert_eq!(
            left,
            [
                "daemon.afkd",
                "plugins",
                "plugins/@a",
                "plugins/@a/b.afkd",
                "skills",
                "skills/review",
                "skills/review/SKILL.md",
            ]
        );
        // `daemon.afkd`, `SKILL.md` and `b.afkd`: only what the other items leave.
        assert_eq!(config.bytes, 14 + 9 + 12);
        remove_item(config);
        assert!(!home.exists());
    }

    /// Every path under `dir`, relative to it.
    fn walk(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for entry in sorted_entries(dir) {
            let rel = entry
                .strip_prefix(dir)
                .expect("under dir")
                .display()
                .to_string();
            found.push(rel.clone());
            if entry.is_dir() {
                found.extend(walk(&entry).into_iter().map(|sub| format!("{rel}/{sub}")));
            }
        }
        found
    }

    #[test]
    fn the_xdg_state_dir_is_swept_whole_once_history_and_runtime_are_gone() {
        let root = TempDir::new().expect("tempdir");
        let layout = layout(root.path());
        write(&layout.state_dir.join("daemon.log"), "x");
        write(&layout.state_dir.join("lock"), "");
        write(&layout.state_dir.join("stray-from-an-older-afkd"), "x");
        let survey = survey_at(layout.clone());
        assert!(sweep_state_dir(&survey, true, false).is_none());
        assert!(sweep_state_dir(&survey, false, true).is_none());
        let removal = sweep_state_dir(&survey, true, true).expect("a sweep");
        assert_eq!(removal.removed, [layout.state_dir.display().to_string()]);
        assert!(!layout.state_dir.exists());
    }

    #[test]
    fn a_plugin_with_a_broken_manifest_goes_and_a_settings_file_keeps_its_scope() {
        let root = TempDir::new().expect("tempdir");
        let layout = layout(root.path());
        let plugins = layout.config_dir.join(paths::PLUGINS_SUBDIR_LEAF);
        write(
            &plugins.join("@kept/tracker/afkd-plugin.toml"),
            "name = \"tracker\"\n",
        );
        write(&plugins.join("@kept/tracker.afkd"), "board \"週報\"\n");
        write(
            &plugins.join("@gone/broken/afkd-plugin.toml"),
            "[[[ not a manifest\n",
        );
        let survey = survey_at(layout.clone());
        let item = item(&survey, ItemKind::Plugins);
        assert!(item
            .details
            .contains(&plugins.join("@gone/broken").display().to_string()));
        assert!(item.notes[0].contains("afkd itself is going away"));
        remove_item(item);
        assert_eq!(walk(&plugins), ["@kept", "@kept/tracker.afkd"]);

        std::fs::remove_file(plugins.join("@kept/tracker.afkd")).expect("rm settings");
        write(&plugins.join("@kept/tracker/afkd-plugin.toml"), "");
        remove_item(self::item(&survey_at(layout), ItemKind::Plugins));
        assert!(!plugins.exists(), "an empty scope and root go");
    }

    #[test]
    fn a_user_unit_running_afkd_is_an_item_and_a_system_unit_is_kept() {
        // A unit runs afkd when its `ExecStart` program is afkd — through an `env`, a `-`
        // or `@` prefix, a spaced `=` — and not when afkd is only a prefix of the name, a
        // `Pre` hook, a comment or nothing.
        for (unit, runs) in [
            (
                "[Service]\nExecStart=/usr/local/bin/afkd --log-format json\n",
                true,
            ),
            ("[Service]\nExecStart=-%h/.local/bin/afkd\n", true),
            (
                "[Service]\nExecStart=/usr/bin/env AFKD_HOME=/x afkd\n",
                true,
            ),
            ("[Service]\nExecStart=@/usr/bin/afkd afkd\n", true),
            (
                "[Service]\nExecStart = /opt/afkd/bin/afkd --managed\n",
                true,
            ),
            ("[Service]\nExecStart=/usr/bin/afkd-helper\n", false),
            ("[Service]\nExecStart=/opt/afkdx\n", false),
            (
                "[Service]\nExecStartPre=/usr/bin/afkd\nExecStart=/usr/bin/true\n",
                false,
            ),
            (
                "# ExecStart=/usr/bin/afkd\n[Service]\nExecStart=/usr/bin/true\n",
                false,
            ),
            ("[Service]\nExecStart=\n", false),
        ] {
            assert_eq!(unit_runs_afkd(unit), runs, "{unit:?}");
        }

        // The survey: the user unit is one item with its drop-in and its wants link, a unit
        // running something else is no item, and a system unit is the operator's to remove.
        let root = TempDir::new().expect("tempdir");
        let layout = layout(root.path());
        let units = layout.user_unit_dir.clone().expect("a unit dir");
        write(
            &units.join("afkd.service"),
            "[Service]\nExecStart=%h/.local/bin/afkd --managed\n",
        );
        write(
            &units.join("afkd.service.d/override.conf"),
            "[Service]\nEnvironment=X=1\n",
        );
        write(
            &units.join("other.service"),
            "[Service]\nExecStart=/usr/bin/true\n",
        );
        std::fs::create_dir_all(units.join("default.target.wants")).expect("mk wants");
        symlink(
            units.join("afkd.service"),
            units.join("default.target.wants/afkd.service"),
        )
        .expect("link");
        let system = &layout.system_unit_dirs[0];
        write(
            &system.join("afkd.service"),
            "[Service]\nUser=afkd\nExecStart=/usr/local/bin/afkd --managed\n",
        );

        let survey = survey_at(layout.clone());
        let unit = item(&survey, ItemKind::UserUnit);
        assert!(!unit.default_yes, "a unit is asked with default no");
        assert_eq!(
            unit.label,
            "the systemd user unit afkd.service, which runs afkd"
        );
        assert_eq!(
            unit.details,
            [
                units.join("afkd.service").display().to_string(),
                units.join("afkd.service.d").display().to_string(),
                units
                    .join("default.target.wants/afkd.service")
                    .display()
                    .to_string(),
            ]
        );
        assert_eq!(
            survey.kept,
            [format!(
                "{}: a system unit, the operator's to remove",
                system.join("afkd.service").display()
            )]
        );
        // The removal itself reloads the user manager, so it is driven by the e2e under a
        // stub `systemctl`, never against the developer's own.
    }

    #[test]
    fn the_stop_waits_for_the_lock_and_refuses_rather_than_forcing() {
        let root = TempDir::new().expect("tempdir");
        let state = root.path();
        assert!(
            stop_daemon_at(state, &[], Duration::from_millis(300)).is_ok(),
            "no lock at all"
        );
        let lock = state.join(paths::RUN_LOCK_FILENAME);
        std::fs::write(&lock, "").expect("write lock");
        assert!(
            stop_daemon_at(state, &[], Duration::from_millis(300)).is_ok(),
            "a free lock"
        );

        // The lock held through an open file description of the test's own: flock is per
        // description, so the probe's second open still finds it contended.
        let holder = File::open(&lock).expect("open lock");
        holder.try_lock().expect("hold the lock");
        assert!(matches!(
            stop_daemon_at(state, &[], Duration::from_millis(300)),
            Err(StopRefusal::PidUnknown { .. })
        ));

        // A stand-in daemon that ignores SIGTERM: SIG_IGN survives the exec into sleep.
        let mut sleeper = Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 30"])
            .spawn()
            .expect("spawn sleeper");
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(&lock, sleeper.id().to_string()).expect("stamp pid");
        let refusal = stop_daemon_at(state, &[], Duration::from_millis(300));
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        match refusal {
            Err(StopRefusal::StillRunning { pid, .. }) => assert_eq!(pid, sleeper.id()),
            other => panic!("expected StillRunning, got {other:?}"),
        }

        // A stamp of 0 would be this process's own group: refused, never signalled.
        std::fs::write(&lock, "0").expect("stamp 0");
        assert!(matches!(
            stop_daemon_at(state, &[], Duration::from_millis(300)),
            Err(StopRefusal::PidUnknown { .. })
        ));
    }

    #[test]
    fn a_pool_service_names_every_copys_segment() {
        let config = crate::testconfig::load_src(
            "import \"core\"; import \"core:manual\"\n\n\
             develop :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        );
        let segments = service_segments(&config);
        assert!(segments.contains_key("develop"), "{segments:?}");
        assert!(segments.contains_key("develop.0") && segments.contains_key("develop.9"));
        assert_eq!(segments.len(), 1 + MAX_INSTANCES);
    }
}
