//! `afk self-uninstall`: find everything afkd left on this machine and remove it item by
//! item, leaving nothing but the operator's configuration. A read-only survey, then the
//! daemon stopped, then one removal per chosen [`Item`], in the order the verb asks: run
//! worktrees and branches per repository (found from the run history's traces, so surveyed
//! first), history and state, plugins, a user systemd unit, runtime files, the `afk` and `afkd`
//! binaries beside the running one, the configuration. Only what afkd made goes: in a
//! repository that is decided by afkd's own namespaces alone, and nothing is forced. Every
//! environment and config read happens once, in [`Layout::from_env`], through the daemon's own
//! resolvers; below it everything is pure over a [`Layout`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::File;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use afkd_lang::{instance_base, instance_name, name_segment, Config, MAX_INSTANCES};

use afkd_engine::log::TRACE_FILE;
use afkd_engine::trace::{NodeKind, TraceEvent};
use afkd_wire::paths::{self, DefaultConfigPathError, Family};
use afkd_wire::tracefile::read_trace_events;

/// How long [`stop_daemon`] waits for the drain to release the run lock before it refuses;
/// a long agent run can outlive it, and then nothing is removed rather than forced.
const STOP_WAIT: Duration = Duration::from_secs(60);

/// How often the lock is re-probed while waiting for the drain.
const STOP_POLL: Duration = Duration::from_millis(100);

/// How deep under a run base a `trace.jsonl` is looked for: `<service>/<run>/trace.jsonl`
/// under the persistent base, with a level to spare for an attempt directory.
const TRACE_DEPTH: usize = 4;

/// The branch namespace every run's branch is cut under (`afkd/run/<service>/<token>`).
const RUN_BRANCH_PREFIX: &str = "afkd/run/";

/// The directory namespace every run's worktree is checked out under, inside a repo.
const WORKTREE_NAMESPACE: [&str; 2] = [".afkd", "worktrees"];

/// The state files of item 2; the lock and socket are runtime, item 5's.
const STATE_FILES: [&str; 7] = [
    paths::DAEMON_LOG_FILENAME,
    paths::DAEMON_LOG_OLD_FILENAME,
    paths::STATUS_FILENAME,
    paths::CLAIM_JOURNAL_FILENAME,
    paths::DUE_JOURNAL_FILENAME,
    paths::RUN_TALLY_FILENAME,
    paths::CODEX_SESSIONS_FILENAME,
];

/// The binaries one release installs together, `afk` then `afkd`.
const BINARY_NAMES: [&str; 2] = ["afk", "afkd"];

/// The system unit directories: a unit there is the operator's or a package's, so it is
/// listed as kept, never removed.
const SYSTEM_UNIT_DIRS: [&str; 4] = [
    "/etc/systemd/system",
    "/etc/systemd/user",
    "/usr/lib/systemd/system",
    "/usr/lib/systemd/user",
];

/// What the survey and the removals read, resolved once: from the environment, or by hand
/// in tests.
#[derive(Debug, Clone)]
pub(crate) struct Layout {
    /// afkd's config directory.
    config_dir: PathBuf,
    /// afkd's state directory.
    state_dir: PathBuf,
    /// `<temp>/afkd/runs`, the parent of every ephemeral per-service scratch tree.
    temp_runs: PathBuf,
    /// This home's ephemeral scratch trees, one per name the config could have run under.
    temp_trees: Vec<(String, PathBuf)>,
    /// The config's `runs_dir`, when it sets one.
    runs_dir: Option<PathBuf>,
    /// The per-service trees under `runs_dir`.
    runs_dir_trees: Vec<PathBuf>,
    /// The configured services' absolute `work_dir`s.
    service_roots: Vec<PathBuf>,
    /// The config of record, when it exists but could not be read, so the items say what
    /// went unseen.
    config_unread: Option<PathBuf>,
    /// Where a user systemd unit is written.
    user_unit_dir: Option<PathBuf>,
    /// Where a system unit is written.
    system_unit_dirs: Vec<PathBuf>,
    /// The `afk` and `afkd` binaries beside the running one: the paths, whether or not
    /// each exists.
    binaries: Vec<PathBuf>,
}

impl Layout {
    /// Resolves everything from the environment and the config of record: the only
    /// environment read here.
    fn from_env() -> Result<Self, DefaultConfigPathError> {
        let unset = |family| DefaultConfigPathError::HomeUnset { family };
        let config_dir = paths::config_dir().ok_or(unset(Family::Config))?;
        let state_dir = paths::state_dir().ok_or(unset(Family::State))?;
        let mut layout = Self {
            temp_runs: crate::ephemeral_runs_base(&std::env::temp_dir()),
            temp_trees: Vec::new(),
            runs_dir: None,
            runs_dir_trees: Vec::new(),
            service_roots: Vec::new(),
            config_unread: None,
            user_unit_dir: paths::systemd_user_unit_dir(),
            system_unit_dirs: SYSTEM_UNIT_DIRS.iter().map(PathBuf::from).collect(),
            binaries: std::env::current_exe().map_or_default(|exe| binaries_beside(&exe)),
            config_dir,
            state_dir,
        };
        match afkd_plugin_host::install::config_of_record(crate::agents()) {
            (Some(config), _) => layout.read_config(&config),
            (None, warnings) if !warnings.is_empty() => {
                layout.config_unread = Some(layout.config_dir.join(paths::ENTRY_FILENAME));
            }
            (None, _) => {}
        }
        Ok(layout)
    }

    /// Takes what the config names: each service's temp and `runs_dir` trees and its
    /// `work_dir`.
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
        // A relative `work_dir` depends on a start directory nothing records; the trace
        // scan still finds its repo.
        let roots: BTreeSet<PathBuf> = config
            .services
            .iter()
            .filter(|service| service.root.is_absolute())
            .map(|service| service.root.clone())
            .collect();
        self.service_roots = roots.into_iter().collect();
    }

    /// Every base a run's `trace.jsonl` may sit under, the temp trees included: a
    /// `keep_runs On_Fail` run killed with its daemon is never relocated.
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

/// The two binaries a release installs side by side, `afk` (every command) and `afkd` (the
/// daemon), as they sit beside the running binary `exe`: `<exe's dir>/afk` and
/// `<exe's dir>/afkd`. Nothing else in that directory is named.
fn binaries_beside(exe: &Path) -> Vec<PathBuf> {
    let dir = exe.parent().unwrap_or(Path::new(""));
    BINARY_NAMES.iter().map(|name| dir.join(name)).collect()
}

/// Every run-directory segment a service may have written under, each copy of an instance
/// family included, since a pool mints its copies at run time.
fn service_segments(config: &Config) -> BTreeMap<String, String> {
    let mut segments = BTreeMap::new();
    for service in &config.services {
        let base = instance_base(&service.name).unwrap_or(&service.name);
        let family = (0..MAX_INSTANCES).map(|index| instance_name(base, index));
        for name in std::iter::once(base.to_owned()).chain(family) {
            segments.entry(name_segment(&name)).or_insert(name);
        }
        segments
            .entry(name_segment(&service.name))
            .or_insert_with(|| service.name.clone());
    }
    segments
}

/// Which kind an [`Item`] is.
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
    /// The `afk` and `afkd` binaries beside the running one, whichever of them are there.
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
    /// Removes each path, then each of `then_rmdir` once empty, then reloads the user manager
    /// when `systemd_reload`.
    Paths {
        paths: Vec<PathBuf>,
        then_rmdir: Vec<PathBuf>,
        systemd_reload: bool,
    },
    /// The git work in one repository.
    Repo(RepoPlan),
}

/// The git work in one repository, decided at survey time. Removal re-reads the repo first,
/// since the drain may have torn runs down, and git re-checks the rest.
#[derive(Debug, Clone)]
struct RepoPlan {
    /// Where `git -C` runs: the main checkout.
    repo: PathBuf,
    /// afkd's worktrees by path, vanished directories included, whose stale entries
    /// `git worktree remove` drops.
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
    /// What runs afkd but is not afkd's to remove: a system unit.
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

/// Why [`stop_daemon`] would not go on; nothing has been removed.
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
    /// The daemon could not be signalled, most often another user's.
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

/// Surveys everything afkd left on this machine, changing nothing.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the config or the state directory cannot be
/// named.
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

/// One repository the history or the config names, by its git common dir.
#[derive(Debug)]
struct Repository {
    dirs: Vec<PathBuf>,
}

/// Every repository afkd ran in: each repo a run's trace records a worktree being cut in,
/// by the `Worktree` node afkd writes and not by any narration, and each configured
/// `work_dir`, de-duplicated by git common dir.
fn repositories(layout: &Layout) -> Vec<Repository> {
    let mut dirs = BTreeSet::new();
    for base in layout.run_bases() {
        for trace in run_traces(&base) {
            dirs.extend(worktree_repos_in(&trace));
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

/// Every `trace.jsonl` under `base`, at most [`TRACE_DEPTH`] down, not following symlinks:
/// where each run's `Worktree` nodes are recorded, not its narration.
fn run_traces(base: &Path) -> Vec<PathBuf> {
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
            } else if kind.is_file() && entry.file_name() == TRACE_FILE {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(base, TRACE_DEPTH, &mut found);
    found.sort();
    found
}

/// The repository of each run worktree the `trace` records cutting: the absolute checkout
/// path of each `Worktree` node afkd opened, inside a `.afkd/worktrees` namespace. Only afkd
/// writes such a node, so an agent echoing a command cannot pass for one.
fn worktree_repos_in(trace: &Path) -> BTreeSet<PathBuf> {
    read_trace_events(trace)
        .into_iter()
        .filter_map(|event| match event {
            TraceEvent::Opened { node, .. } if node.kind == NodeKind::Worktree => {
                let dir = PathBuf::from(node.detail);
                dir.is_absolute().then(|| repo_of(&dir)).flatten()
            }
            _ => None,
        })
        .collect()
}

/// The directory a run worktree at `dir` was cut from, before its last `.afkd/worktrees`.
fn repo_of(dir: &Path) -> Option<PathBuf> {
    let parts: Vec<Component<'_>> = dir.components().collect();
    let at = parts.windows(2).rposition(|pair| {
        pair[0].as_os_str() == WORKTREE_NAMESPACE[0] && pair[1].as_os_str() == WORKTREE_NAMESPACE[1]
    })?;
    Some(parts[..at].iter().collect())
}

/// The `.afkd` directory `path` sits under, inside a `.afkd/worktrees` namespace.
fn namespace_of(path: &Path) -> Option<PathBuf> {
    let repo = repo_of(path)?;
    let depth = path.components().count();
    (depth > repo.components().count() + 2).then(|| repo.join(WORKTREE_NAMESPACE[0]))
}

/// The canonical git common dir of the repository `dir` is in.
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
                    });
                }
                ("branch", Some(entry)) => {
                    entry.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).into());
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

/// The item for one repository, and what sits in afkd's namespaces there that afkd did not
/// make.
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
                        branch: branch.to_owned(),
                        reason,
                    });
                    held.insert(branch.to_owned());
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
                held.insert(branch.to_owned());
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
        .map(str::to_owned)
        .collect()
}

/// Whether the worktree at `path` has anything `git worktree remove` would refuse to
/// throw away: a modified or untracked file. A worktree git cannot read counts as dirty.
fn is_dirty(path: &Path) -> bool {
    git(path, ["status", "--porcelain"]).map_or(true, |out| !out.trim().is_empty())
}

/// Removes a repository's afkd worktrees and branches, then tidies the emptied namespaces,
/// judged against the repo as it is now: the stop's drain may already have torn a run down,
/// and what is gone is neither removed again nor reported as kept.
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

/// Removes every directory under and including `dir` that is left empty, deepest first.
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
/// state files, each atomic-write leftover, `<file>.json.….tmp`, included.
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "the state file names are afkd's own constants, each spelled `.json` exactly, \
              and an atomic-write leftover's name ends in `.tmp` exactly, as afkd writes it"
)]
fn history_item(layout: &Layout) -> Option<Item> {
    let state = &layout.state_dir;
    let entries = sorted_entries(state);
    // The conversations' rollouts sit beside the run corpus: each is a codex session's history.
    let mut paths = vec![
        state.join(paths::RUNS_LEAF),
        state.join(afkd_codex::ROLLOUTS_DIR),
    ];
    for leaf in STATE_FILES {
        if leaf.ends_with(".json") {
            let prefix = format!("{leaf}.");
            paths.extend(
                entries
                    .iter()
                    .filter(|entry| {
                        entry
                            .file_name()
                            .and_then(OsStr::to_str)
                            .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".tmp"))
                    })
                    .cloned(),
            );
        }
        paths.push(state.join(leaf));
    }
    paths.extend(layout.runs_dir_trees.iter().cloned());
    paths_item(
        ItemKind::History,
        "run history, logs and daemon state".to_owned(),
        paths,
        layout.runs_dir.iter().cloned().collect(),
        unread_note(layout, "a runs_dir it names, if any,"),
    )
}

/// Item 3: every installed plugin's directory, the plugins' state directories under
/// `<state dir>/plugin-state` and the install verbs' staging scratch, read from the filesystem
/// so a plugin whose manifest no longer parses is found too. A settings file is configuration,
/// so it and its scope directory stay.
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
    paths.push(layout.state_dir.join(paths::PLUGIN_STATE_LEAF));
    paths.push(
        layout
            .config_dir
            .join(afkd_plugin_host::install::STAGING_LEAF),
    );
    let notes = vec![
        "removed even where your configuration still uses them — afkd itself is going away"
            .to_owned(),
        "their settings files (plugins/<name>.afk) are configuration, and go only with it"
            .to_owned(),
    ];
    paths_item(
        ItemKind::Plugins,
        "installed plugins".to_owned(),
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
                "{} is shared by name with any other afkd home that runs a keep_runs On_Fail \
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
        "runtime files: the run lock, the control socket and temp scratch".to_owned(),
        paths,
        then_rmdir,
        notes,
    )
}

/// Item 6: the `afk` and `afkd` binaries beside the running one, unlinked last of all. Only
/// those that exist are listed, and `None` when neither does.
fn binary_item(layout: &Layout) -> Option<Item> {
    let present: Vec<PathBuf> = layout
        .binaries
        .iter()
        .filter(|path| path.symlink_metadata().is_ok())
        .cloned()
        .collect();
    let label = match present.as_slice() {
        [] => return None,
        [one] => {
            let name = one.file_name().unwrap_or_default().to_string_lossy();
            format!("the {name} binary {}", one.display())
        }
        [first, ..] => {
            let dir = first.parent().unwrap_or(Path::new(""));
            format!("the afk and afkd binaries in {}", dir.display())
        }
    };
    paths_item(ItemKind::Binary, label, present, Vec::new(), Vec::new())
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

/// Probes `<state dir>/lock` the way `afk status` does — opens it without creating it and
/// tries the `flock` — but keeps "held, pid unreadable" apart from "free".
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

/// Stops the daemon supervising this home, if any, and waits for its drain to release the run
/// lock: `SIGTERM`, or `systemctl --user stop` when a surveyed user unit runs it, so
/// `Restart=always` does not bring it back. Never forced: still running after the wait is a
/// refusal.
///
/// # Errors
///
/// Returns a [`StopRefusal`] when the lock's holder cannot be told, when the daemon cannot be
/// signalled, or when it still runs after the wait.
pub fn stop_daemon(survey: &Survey) -> Result<(), StopRefusal> {
    let units = survey
        .layout
        .user_unit_dir
        .as_deref()
        .map_or_default(units_running_afkd);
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

/// Removes one surveyed item. Every fault becomes a `skipped` entry; nothing panics and
/// nothing is forced.
#[must_use]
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
#[must_use]
pub fn sweep_state_dir(survey: &Survey, history_done: bool, runtime_done: bool) -> Option<Removal> {
    let state = &survey.layout.state_dir;
    if survey.layout.flat() || !history_done || !runtime_done || state.symlink_metadata().is_err() {
        return None;
    }
    let mut removal = Removal::default();
    removal.remove_path(state);
    Some(removal)
}

/// Tells the user manager its units changed, when `systemctl` is there to tell. A failure
/// is a note: the unit files are already gone.
fn reload_user_manager() -> Option<String> {
    match systemctl([OsStr::new("--user"), OsStr::new("daemon-reload")]) {
        Ok(_) | Err(None) => None,
        Err(Some(err)) => Some(format!("systemctl --user daemon-reload failed: {err}")),
    }
}

/// Runs `git -C <dir> <args>` with no terminal to prompt on and English messages, and
/// captures its stdout — or the first line it complained with.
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

/// Runs `systemctl <args>`. `Err(None)` when there is no `systemctl` to run.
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
        .map(str::to_owned)
}

/// The entries of `dir`, sorted; empty when it cannot be read.
fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_or_default(|entries| entries.flatten().map(|entry| entry.path()).collect());
    entries.sort();
    entries
}

/// Removes `path` — a directory recursively, anything else (a symlink included) as a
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
    std::fs::read_dir(path).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| tree_bytes_except(&entry.path(), except))
            .sum()
    })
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
            binaries: Vec::new(),
        }
    }

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    }

    /// Runs git in `dir`, with an identity for the commits, and insists it succeeded.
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

    /// Cuts a worktree at `<repo>/<rel>` on a new `branch`, as a run would.
    fn worktree(repo: &Path, rel: &str, branch: &str) -> PathBuf {
        let path = repo.join(rel);
        let spelled = path.display().to_string();
        run_git(
            repo,
            &["worktree", "add", "-q", "-b", branch, &spelled, "HEAD"],
        );
        path
    }

    /// Writes `nodes`, each as `(kind, label, detail)` opened and closed, through the real
    /// `JsonlTraceSink` to the `trace.jsonl` at `path`, as a run does.
    fn write_trace(path: &Path, nodes: &[(NodeKind, &str, &str)]) {
        use afkd_engine::log::JsonlTraceSink;
        use afkd_engine::logclock::StampTime;
        use afkd_engine::trace::{NodeStatus, TraceNode, TraceSink};

        let sink = JsonlTraceSink::new();
        let target = path.to_path_buf();
        sink.install(Box::new(move || {
            File::create(target)
                .ok()
                .map(|file| Box::new(file) as Box<dyn std::io::Write + Send>)
        }));
        let at = StampTime {
            year: 2026,
            month: 10,
            day: 21,
            hour: 4,
            minute: 57,
            second: 42,
            millis: 938,
        };
        for (id, (kind, label, detail)) in (1..).zip(nodes) {
            sink.emit(TraceEvent::Opened {
                node: TraceNode {
                    id,
                    parent: None,
                    kind: *kind,
                    label: (*label).into(),
                    detail: (*detail).into(),
                },
                at,
            });
            sink.emit(TraceEvent::Closed {
                id,
                status: NodeStatus::Ok,
                elapsed_ms: 94,
                out: None,
                cost: None,
                turns: None,
                tokens: None,
            });
        }
        sink.clear();
    }

    /// Writes the `trace.jsonl` of a run at `<base>/<rel>` that cut the worktree `dir`.
    fn run_trace(base: &Path, rel: &str, dir: &Path) {
        let run = base.join(rel);
        std::fs::create_dir_all(&run).expect("mk run dir");
        let dir = dir.display().to_string();
        write_trace(
            &run.join(TRACE_FILE),
            &[(NodeKind::Worktree, "origin/master", &dir)],
        );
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

    fn item<'a>(survey: &'a Survey, kind: &ItemKind) -> &'a Item {
        survey
            .items
            .iter()
            .find(|item| item.kind == *kind)
            .unwrap_or_else(|| panic!("no {kind:?} item in {:#?}", survey.items))
    }

    #[test]
    fn a_worktree_node_in_a_trace_names_its_repo() {
        let root = TempDir::new().expect("tempdir");
        let trace = root.path().join(TRACE_FILE);
        write_trace(
            &trace,
            &[
                // The node `in_worktree` writes.
                (
                    NodeKind::Worktree,
                    "origin/master",
                    "/srv/shop/.afkd/worktrees/shop.develop.1/260102-030405-unit-Ab12Cd34-1",
                ),
                // A repo path with a space and a CJK segment.
                (
                    NodeKind::Worktree,
                    "HEAD",
                    "/home/ゆき/My Projects/ノート/.afkd/worktrees/notes/tok",
                ),
                // A repo that is itself a run worktree: the last namespace is the one that
                // counts.
                (
                    NodeKind::Worktree,
                    "main",
                    "/srv/a/.afkd/worktrees/x/t/.afkd/worktrees/y/u",
                ),
                // A provider's tool call echoing a path, as an agent can.
                (NodeKind::Tool, "git worktree add", "/r/.afkd/worktrees/a/t"),
                // A relative directory names no repo afkd can find again.
                (NodeKind::Worktree, "HEAD", "r/.afkd/worktrees/a/t"),
                // Another kind of node, whatever it carries.
                (NodeKind::Cmd, "make", "/q/.afkd/worktrees/a/t"),
            ],
        );
        assert_eq!(
            worktree_repos_in(&trace),
            BTreeSet::from([
                PathBuf::from("/srv/shop"),
                PathBuf::from("/home/ゆき/My Projects/ノート"),
                PathBuf::from("/srv/a/.afkd/worktrees/x/t"),
            ])
        );
        assert_eq!(
            worktree_repos_in(&root.path().join("missing")),
            BTreeSet::new(),
            "no trace names nothing"
        );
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
        run_trace(&layout.state_dir.join(paths::RUNS_LEAF), "svc/r1", &clean);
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
                .contains(&"branch afkd/run/svc/t1".to_owned()),
            "{removal:?}"
        );
        assert!(
            removal
                .removed
                .contains(&"branch afkd/run/svc/t3".to_owned()),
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
        assert_eq!(branches(&repo), [] as [String; 0]);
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
        layout.temp_trees = vec![("alpha".to_owned(), alpha.clone())];
        // A `keep_runs On_Fail` run killed with its daemon: its record is in temp alone.
        run_trace(&alpha, "r1", &copy);
        let other = layout.temp_runs.join("other").join("keep");
        write(&other, "another home's scratch\n");
        layout.config_unread = Some(root.path().join("config/daemon.afk"));

        let survey = survey_at(layout.clone());
        assert_eq!(
            repo_items(&survey)[0].kind,
            ItemKind::Worktrees { repo: repo.clone() },
            "the temp tree's trace names the repo"
        );
        let runtime = item(&survey, &ItemKind::Runtime);
        assert_eq!(runtime.details, [alpha.display().to_string()]);
        assert!(
            runtime.notes.iter().any(|note| note.ends_with(
                "is shared by name with any other afkd home that runs a keep_runs On_Fail service called alpha"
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
        let runtime = item(&survey, &ItemKind::Runtime);
        assert!(
            !runtime
                .notes
                .iter()
                .any(|note| note.contains("shared by name")),
            "an empty tree holds nothing to share: {:?}",
            runtime.notes
        );
        let _ = remove_item(runtime);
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
        write(&home.join("daemon.afk"), "import \"afkd\"\n");
        write(&home.join("skills/review/SKILL.md"), "# review\n");
        write(&home.join("plugins/@a/b.afk"), "token \"…\"\n");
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
        let config = item(&survey, &ItemKind::Config);
        assert!(!config.default_yes);
        for kind in [ItemKind::History, ItemKind::Plugins, ItemKind::Runtime] {
            let item = item(&survey, &kind);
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
                "daemon.afk",
                "plugins",
                "plugins/@a",
                "plugins/@a/b.afk",
                "skills",
                "skills/review",
                "skills/review/SKILL.md",
            ]
        );
        // `daemon.afk`, `SKILL.md` and `b.afk`: only what the other items leave.
        assert_eq!(config.bytes, 14 + 9 + 12);
        let _ = remove_item(config);
        assert!(!home.exists());
    }

    #[test]
    fn the_history_item_takes_each_per_write_temp_file_in_a_flat_home() {
        // A crash between a write and its rename leaves `<file>.json.<pid>.<n>.tmp` (or the
        // app's shared `<file>.json.tmp`) in the state dir, which under `$AFKD_HOME` is the
        // config's too; only the history item may take it, and it must leave unrelated files be.
        let root = TempDir::new().expect("tempdir");
        let home = root.path().join("afkd-home");
        let mut layout = layout(root.path());
        layout.config_dir = home.clone();
        layout.state_dir = home.clone();
        let sessions = home.join("codex-sessions.json");
        let per_write = home.join("codex-sessions.json.4242.7.tmp");
        let shared = home.join("status.json.tmp");
        let notes = home.join("notes.tmp");
        let config = home.join("daemon.afk");
        let rollouts = home.join(afkd_codex::ROLLOUTS_DIR);
        let rollout = rollouts.join("9f86d081884c/2026/12/17/rollout-x.jsonl");
        for path in [&sessions, &per_write, &shared, &notes, &config, &rollout] {
            write(path, "x");
        }

        let survey = survey_at(layout);
        let item = item(&survey, &ItemKind::History);
        for taken in [&per_write, &shared, &rollouts] {
            assert!(
                item.details.contains(&taken.display().to_string()),
                "{:?}",
                item.details
            );
        }
        for kept in [&notes, &config] {
            assert!(
                !item.details.contains(&kept.display().to_string()),
                "{:?}",
                item.details
            );
        }
        let removal = remove_item(item);
        assert!(removal.skipped.is_empty(), "{removal:?}");
        for gone in [&per_write, &shared, &sessions, &rollout, &rollouts] {
            assert!(!gone.exists(), "{} is gone", gone.display());
        }
        for kept in [&config, &notes] {
            assert!(kept.exists(), "{} stays", kept.display());
        }
    }

    #[test]
    fn the_plugins_item_takes_their_state_directories_in_a_flat_home() {
        // Under `$AFKD_HOME` no sweep takes the state directory whole, so the plugins' state
        // goes with the plugins or not at all.
        let root = TempDir::new().expect("tempdir");
        let home = root.path().join("afkd-home");
        let mut layout = layout(root.path());
        layout.config_dir = home.clone();
        layout.state_dir = home.clone();
        write(
            &home.join("plugins/@acme/kanban/afkd-plugin.toml"),
            "name = \"@acme/kanban\"\n",
        );
        write(
            &home.join("plugin-state/@acme/kanban/token.json"),
            "{\"token\":\"tok — トークン\"}",
        );

        let survey = survey_at(layout);
        let item = item(&survey, &ItemKind::Plugins);
        let state = home.join(paths::PLUGIN_STATE_LEAF);
        assert!(
            item.details.contains(&state.display().to_string()),
            "{:?}",
            item.details
        );
        let removal = remove_item(item);
        assert!(removal.skipped.is_empty(), "{removal:?}");
        assert!(!state.exists(), "the plugins' state is gone");
        assert!(!home.join("plugins/@acme/kanban").exists());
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
        write(&plugins.join("@kept/tracker.afk"), "board \"週報\"\n");
        write(
            &plugins.join("@gone/broken/afkd-plugin.toml"),
            "[[[ not a manifest\n",
        );
        let survey = survey_at(layout.clone());
        let item = item(&survey, &ItemKind::Plugins);
        assert!(item
            .details
            .contains(&plugins.join("@gone/broken").display().to_string()));
        assert!(item.notes[0].contains("afkd itself is going away"));
        let _ = remove_item(item);
        assert_eq!(walk(&plugins), ["@kept", "@kept/tracker.afk"]);

        std::fs::remove_file(plugins.join("@kept/tracker.afk")).expect("rm settings");
        write(&plugins.join("@kept/tracker/afkd-plugin.toml"), "");
        let _ = remove_item(self::item(&survey_at(layout), &ItemKind::Plugins));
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
            ("[Service]\nExecStart = /opt/afkd/bin/afkd\n", true),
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
            "[Service]\nExecStart=%h/.local/bin/afkd\n",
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
            "[Service]\nUser=afkd\nExecStart=/usr/local/bin/afkd\n",
        );

        let survey = survey_at(layout.clone());
        let unit = item(&survey, &ItemKind::UserUnit);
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
            "import \"afkd\"; import \"svc:manual\"\n\n\
             develop :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
        );
        let segments = service_segments(&config);
        assert!(segments.contains_key("develop"), "{segments:?}");
        assert!(segments.contains_key("develop.0") && segments.contains_key("develop.9"));
        assert_eq!(segments.len(), 1 + MAX_INSTANCES);
    }

    /// A bin directory under `root` whose path has a space and CJK characters, holding `afk`,
    /// `afkd` and an `afkd-helper` that is not afkd's to remove, and a `Layout` whose binaries
    /// are the two beside the stand-in running binary `afkd`.
    fn bin_layout(root: &Path) -> (PathBuf, Layout) {
        let bin = root.join("ゆき の bin");
        for name in ["afk", "afkd", "afkd-helper"] {
            write(&bin.join(name), name);
        }
        let mut layout = layout(root);
        layout.binaries = binaries_beside(&bin.join("afkd"));
        (bin, layout)
    }

    #[test]
    fn the_binaries_are_the_afk_and_afkd_beside_the_running_one() {
        assert_eq!(
            binaries_beside(Path::new("/home/ゆき/.local/bin/afkd")),
            [
                PathBuf::from("/home/ゆき/.local/bin/afk"),
                PathBuf::from("/home/ゆき/.local/bin/afkd"),
            ]
        );
    }

    #[test]
    fn the_binary_item_lists_each_binary_present_and_none_when_neither_is() {
        /// The label from the bin dir, the names listed, and the bytes.
        type Expected<'a> = Option<(fn(&Path) -> String, &'a [&'a str], u64)>;
        // (case, binaries removed, `afkd` re-made as a dangling link, expected item). A
        // dangling link is a present binary, and `tree_bytes` counts the link itself, whose
        // size is the length of its target path ("nowhere"), not what it points at.
        let cases: [(&str, &[&str], bool, Expected<'_>); 4] = [
            (
                "both present",
                &[],
                false,
                Some((
                    |bin| format!("the afk and afkd binaries in {}", bin.display()),
                    &["afk", "afkd"],
                    "afk".len() as u64 + "afkd".len() as u64,
                )),
            ),
            (
                "afkd removed",
                &["afkd"],
                false,
                Some((
                    |bin| format!("the afk binary {}", bin.join("afk").display()),
                    &["afk"],
                    "afk".len() as u64,
                )),
            ),
            (
                "both removed, afkd a dangling link",
                &["afk", "afkd"],
                true,
                Some((
                    |bin| format!("the afkd binary {}", bin.join("afkd").display()),
                    &["afkd"],
                    "nowhere".len() as u64,
                )),
            ),
            ("both removed", &["afk", "afkd"], false, None),
        ];
        for (case, removed, dangling, expected) in cases {
            let root = TempDir::new().expect("tempdir");
            let (bin, layout) = bin_layout(root.path());
            for name in removed {
                std::fs::remove_file(bin.join(name)).expect("remove binary");
            }
            if dangling {
                symlink("nowhere", bin.join("afkd")).expect("link afkd");
            }

            let survey = survey_at(layout);
            let Some((label, names, bytes)) = expected else {
                assert!(
                    survey
                        .items
                        .iter()
                        .all(|item| item.kind != ItemKind::Binary),
                    "{case}: {:#?}",
                    survey.items
                );
                continue;
            };
            let binary = item(&survey, &ItemKind::Binary);
            assert_eq!(binary.label, label(&bin), "{case}: label");
            assert_eq!(
                binary.details,
                names
                    .iter()
                    .map(|name| bin.join(name).display().to_string())
                    .collect::<Vec<_>>(),
                "{case}: details"
            );
            assert_eq!(binary.bytes, bytes, "{case}: bytes");
        }
    }

    #[test]
    fn removing_the_binary_item_removes_both_and_leaves_other_files() {
        let root = TempDir::new().expect("tempdir");
        let (bin, layout) = bin_layout(root.path());

        let survey = survey_at(layout);
        let removal = remove_item(item(&survey, &ItemKind::Binary));
        assert!(removal.skipped.is_empty(), "{removal:?}");
        assert_eq!(
            removal.removed,
            [
                bin.join("afk").display().to_string(),
                bin.join("afkd").display().to_string(),
            ]
        );
        assert!(!bin.join("afk").exists() && !bin.join("afkd").exists());
        assert!(
            bin.join("afkd-helper").exists(),
            "afkd-helper is not afkd's"
        );
    }

    #[test]
    fn the_binary_item_comes_after_runtime_and_before_config() {
        let root = TempDir::new().expect("tempdir");
        let (_bin, layout) = bin_layout(root.path());
        write(&layout.state_dir.join(paths::RUN_LOCK_FILENAME), "");
        write(&layout.config_dir.join(paths::ENTRY_FILENAME), "");

        let survey = survey_at(layout);
        let kinds: Vec<&ItemKind> = survey.items.iter().map(|item| &item.kind).collect();
        assert_eq!(
            kinds,
            [&ItemKind::Runtime, &ItemKind::Binary, &ItemKind::Config]
        );
    }
}
