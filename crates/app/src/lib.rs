//! Orchestration the binary drives, with no terminal styling.
//!
//! This crate wraps configuration loading ([`load`]), exposes an iterator-based
//! [`service_plan`] of the descriptive lines the run mode prints, implements the
//! run-mode refusal path ([`plan_run`]), and defines the [`Outcome`] enum the
//! binary maps to process exit codes — so exit policy is testable without a
//! process.
//!
//! **`afkd-app` is the deliberate façade the binary talks to, and the one
//! vendor-aware composition root** (ADR-0006 §6). It is the single place the CLI
//! reaches the domain (the binary depends only on this crate and reaches config
//! types through the [`afkd_config`] re-export), and the single place that
//! names Claude and Trello: it holds the **provider registry** mapping a
//! `worker_kind`/`trigger_kind` to its provider, validates every agent and
//! trigger through that provider at wiring time (a bad vendor setting becomes a
//! [`ConfigError::InvalidSetting`], surfaced through the same banner as a syntax
//! fault, before any service runs), builds a vendor-blind **worker router** plus
//! one supervised service per service, and runs the engine [`Supervisor`]. It
//! only wires — no engine control-flow logic lives here.
//!
//! **A new vendor in 3 steps** — and *none* of them touches `config` or `engine`
//! (the one-way DAG physically forbids it):
//! 1. **Write a provider crate** implementing [`afkd_engine::worker::Worker`]
//!    (a worker) or [`afkd_engine::trigger::Trigger`] (a trigger). It owns all
//!    of that vendor's vocabulary, validates its own slice of the generic
//!    [`SettingsTree`], and exposes a `WORKER_KIND` / `TRIGGER_KIND` token.
//! 2. **Depend on it here** — one path line in this crate's `Cargo.toml`.
//! 3. **Register it** — one `insert` in `ProviderRegistry::builtin`, mapping its
//!    kind token to its factory.
//!
//! That is the whole change; the core never learns the vendor exists, and the
//! `worker_kind`/`trigger_kind` it stored as an opaque string now resolves.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use afkd_config::{
    daily_config, hourly_config, watch_config, Agent, AgentOverride, Config, ConfigError,
    ConfigLoader, EventKindToken, Sandbox, Service, SettingsError, SettingsTree, Step, Workflow,
};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::fswatch::EventKind;
use afkd_engine::interrupt::SignalSource;
use afkd_engine::readiness::HostRequirement;
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
use afkd_engine::schedule::{DailySchedule, HourlySchedule};
use afkd_engine::supervisor::{Shutdown, SupervisedService, Supervisor};
use afkd_engine::trigger::{DailyTrigger, HourlyTrigger, IntervalTrigger, Trigger};
use afkd_engine::wallclock::Weekday;
use afkd_engine::watch::{WatchFilter, WatchTrigger};
use afkd_engine::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use afkd_gitea::{Gitea, GiteaIssueTrigger, GiteaPrReviewTrigger};
use afkd_github::{Github, GithubIssueTrigger, GithubPrReviewTrigger};
use afkd_gitlab::{Gitlab, GitlabIssueTrigger, GitlabMrReviewTrigger};
use afkd_sandbox::Confiner;
use afkd_system::service::ScratchPolicy;
use afkd_system::{
    probe_host, ChildProcessGroups, LazyFsWatch, LinePrefix, ServiceDef, ServiceLabels,
    ServiceRunner, SignalListener, SystemClock, SystemLogClock, SystemWallClock,
};
use afkd_trello::{TrelloClient, TrelloTrigger};

mod confinement;
pub use confinement::{
    bwrap_available, select_confiner, ConfinementUnavailable, ConfinerSelection,
};

mod interactive;
pub use interactive::run_interactive;

pub use afkd_config;
pub use afkd_engine::worker;

// The host-readiness report types (ADR-0014 §8) the CLI renders. Re-exported from
// the system side so the binary reaches them through this one façade, the same way
// it reaches every other domain type (ADR-0006 §6).
pub use afkd_system::{ProbeFinding, ProbeOutcome, ReadinessReport};

/// afkd's per-user home subdir under `$HOME` — the `.afkd` in
/// `~/.afkd/...` (ADR-0020 §2). The default config and the user's skills both
/// live beneath it; this constant centralizes the **home-relative** `.afkd`
/// spelling so it is not duplicated across those home-anchored paths. The
/// *project-relative* `.afkd` (in [`PROJECT_SKILLS_SUBDIR`]) is a separate,
/// intentional namespace (ADR-0019) and is spelled there independently — the two
/// `.afkd`s name different roots and are deliberately not shared.
const AFKD_HOME_SUBDIR: &str = ".afkd";

/// The bare filename of the main configuration file (ADR-0020 §2): the
/// `afkd.conf` in `~/.afkd/afkd.conf`. The fixed name survives from the old
/// CWD-relative default; only its *location* moved to the `$HOME`-derived home.
const CONFIG_FILENAME: &str = "afkd.conf";

/// The failure to resolve the default config path because no home anchor is set
/// (ADR-0020 §7/§9).
///
/// The default main config lives at `<home>/.afkd/afkd.conf` (ADR-0020 §2),
/// where `<home>` is the `home_dir` anchor — `$AFKD_HOME` if set, else `$HOME`
/// (ADR-0020 §9). When neither is set there is no home to anchor it, so forming the
/// default is a hard, structured fault rather than a silent fall-back to a relative
/// path. (Setting `$AFKD_HOME` is the `$HOME`-less escape hatch, ADR-0020 §9; an
/// explicit `[PATH]` positional only overrides *which* file `run` loads, not whether
/// a home is required.)
///
/// `$HOME`/home-path resolution is an **app** concern, so this fault lives here
/// beside [`default_config_path`] — not in the `$HOME`-blind config core
/// (ADR-0020 §7). It is `pub` and implements [`std::error::Error`] so it
/// propagates through the binary's `anyhow` boundary and the CLI's render layer
/// can downcast it onto the same config banner (exit 1) the config faults use.
#[derive(Debug, thiserror::Error)]
pub enum DefaultConfigPathError {
    /// No home anchor is set — neither `$AFKD_HOME` nor `$HOME` (ADR-0020 §9) —
    /// so the `<home>/.afkd/afkd.conf` default cannot be formed. The message
    /// builds the path literal from the shared `AFKD_HOME_SUBDIR`/`CONFIG_FILENAME`
    /// constants and names BOTH vars (the default is rooted at `$AFKD_HOME` when
    /// that override is set, else `$HOME`), so the operator knows what to set.
    #[error(
        "neither $AFKD_HOME nor $HOME is set to a non-empty path; cannot resolve the \
         default config at <home>/{}/{} (where <home> is $AFKD_HOME or $HOME)",
        AFKD_HOME_SUBDIR,
        CONFIG_FILENAME
    )]
    HomeUnset,
}

/// The default main-config path, the absolute `<home>/.afkd/afkd.conf`
/// (ADR-0020 §2), shared by `run`/`validate`/`doctor` when no explicit `[PATH]`
/// positional (ADR-0018) is given. The `<home>` anchor is resolved at run time via
/// `home_dir` (`$AFKD_HOME` if set, else `$HOME`, ADR-0020 §9); when neither is
/// set the default cannot be formed and this returns a
/// structured [`DefaultConfigPathError::HomeUnset`], so a missing home is a clear
/// fault (the CLI renders it through the one config banner ⇒ exit 1) rather than a
/// silent fall-back to a relative path. The CLI carries no `$HOME` or `.afkd`
/// knowledge — that all lives here (ADR-0020 §7).
pub fn default_config_path() -> Result<PathBuf, DefaultConfigPathError> {
    let home = home_dir().ok_or(DefaultConfigPathError::HomeUnset)?;
    Ok(home.join(AFKD_HOME_SUBDIR).join(CONFIG_FILENAME))
}

// --- ADR-0020 §3/§4: embedded bundled assets + the first-run bootstrap -------

/// The repo's bundled `skills/` tree, **compiled into the binary** (ADR-0020 §4).
/// `afkd-app` is `crates/app`, so the repo `skills/` is two levels up; this
/// captures the bundled `trello` skill (its `SKILL.md`, `post_comment.py`,
/// and `list_comments.py`)
/// as file *bytes* (not Unix modes — see [`bootstrap_into`]'s chmod fix-up). The
/// bootstrap unpacks each skill from here into `~/.afkd/skills/` on first run, so
/// the binary is self-contained: nothing need sit on disk beside it.
static BUNDLED_SKILLS: include_dir::Dir<'static> =
    include_dir::include_dir!("$CARGO_MANIFEST_DIR/../../skills");

/// The self-contained, commented config template (ADR-0020 §5), **compiled into the
/// binary** (ADR-0020 §4) from the asset co-located with this bootstrap. The
/// bootstrap writes it verbatim to `~/.afkd/afkd.conf` when that file is absent.
const CONFIG_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/default-config.conf"
));

/// A first-run bootstrap failure (ADR-0020 §3). Bootstrap runs at the very top of
/// `run`, before any config load; a genuine I/O failure (a directory cannot be
/// created, a seed file cannot be written) aborts the run rather than proceeding to
/// load a home it just failed to seed, and an unset home anchor (neither
/// `$AFKD_HOME` nor `$HOME`, ADR-0020 §9) is likewise a failure (§2).
///
/// Like [`DefaultConfigPathError`], `$HOME`/home-path resolution is an **app**
/// concern, so this fault lives here beside [`bootstrap_home`]. It is `pub` and
/// implements [`std::error::Error`] so it propagates through the binary's `anyhow`
/// boundary and the CLI's render layer downcasts it onto the same config banner
/// (exit 1) — the CLI keeps zero `$HOME`/asset knowledge.
#[derive(Debug, thiserror::Error)]
pub enum BootstrapError {
    /// No home anchor is set — neither `$AFKD_HOME` nor `$HOME` (ADR-0020 §9) — so
    /// the `<home>/.afkd` home cannot be located to seed it. The message names BOTH
    /// vars and builds the home literal from the shared `AFKD_HOME_SUBDIR`, rather
    /// than re-spelling it, mirroring [`DefaultConfigPathError::HomeUnset`].
    #[error(
        "neither $AFKD_HOME nor $HOME is set to a non-empty path; cannot locate the \
         afkd home (<home>/{AFKD_HOME_SUBDIR}, where <home> is $AFKD_HOME or $HOME) \
         to seed it"
    )]
    HomeUnset,
    /// A filesystem effect failed while seeding the home — creating a directory or
    /// writing a seed file. The offending `path` is carried so the operator knows
    /// exactly what could not be written.
    #[error("could not seed the afkd home at {}: {source}", path.display())]
    Io {
        /// The path whose creation/write failed.
        path: PathBuf,
        /// The underlying I/O fault.
        source: std::io::Error,
    },
}

/// Seed afkd's user home `~/.afkd/` on first run, **filling only what is
/// missing** (ADR-0020 §3): ensure the tree, write the embedded config template if
/// absent, and write each bundled skill whose destination directory does not yet
/// exist. It is idempotent and **strictly additive** — it never overwrites an
/// existing config or skill, even an edited or empty one.
///
/// This is the `run`-only step (ADR-0020 §3 "why run only"): `validate`/`doctor`
/// are read-only diagnostics and never call it. `run` calls it **unconditionally**,
/// even when an explicit `[PATH]` is given (the positional overrides only the config
/// *location*, never whether the home is seeded — ADR-0020 §9). It resolves the home
/// anchor via `home_dir` (`$AFKD_HOME` if set, else `$HOME`; no XDG) and
/// delegates to `bootstrap_into`; an unset anchor is a [`BootstrapError::HomeUnset`].
/// The thin wrapper exists so the seeding logic is unit-testable against a temp home
/// without mutating the process environment.
pub fn bootstrap_home() -> Result<(), BootstrapError> {
    let home = home_dir().ok_or(BootstrapError::HomeUnset)?;
    bootstrap_into(&home)
}

/// The testable core of [`bootstrap_home`]: perform the §3 fill-missing seeding
/// against an explicit `home` (so unit tests drive it against a `TempDir` rather
/// than the process `$HOME`).
///
/// In order (each step idempotent and never-overwrite):
/// 1. `create_dir_all` for `<home>/.afkd/` and `<home>/.afkd/skills/`.
/// 2. Seed `<home>/.afkd/afkd.conf` with the embedded [`CONFIG_TEMPLATE`] iff
///    it does **not** already exist (an existing file — edited/empty/malformed — is
///    left untouched).
/// 3. Seed each bundled skill at **skill-directory granularity** (ADR-0020 §3,
///    mirroring ADR-0017's `link_skill` "never overwrites an existing leaf"): for
///    every skill in the embed (a directory holding a `SKILL.md`), if its
///    destination `<home>/.afkd/skills/<relpath>/` does not exist, write the whole
///    subtree there with `*.sh` helpers made executable (§4); if it exists, leave it
///    entirely untouched (no merge, no refresh).
fn bootstrap_into(home: &Path) -> Result<(), BootstrapError> {
    let afkd_home = home.join(AFKD_HOME_SUBDIR);
    let skills_root = afkd_home.join(SKILLS_SUBDIR_LEAF);
    // 1. Ensure the tree (create_dir_all is itself a no-op when present).
    create_dir_all(&skills_root)?;

    // 2. Seed the config only when absent — never clobber the user's file.
    let config_path = afkd_home.join(CONFIG_FILENAME);
    if !config_path.exists() {
        write_file(&config_path, CONFIG_TEMPLATE.as_bytes())?;
    }

    // 3. Seed each missing bundled skill, whole-or-nothing.
    for skill in bundled_skills() {
        let dest = skills_root.join(&skill.relpath);
        if dest.exists() {
            // The skill dir is already present — leave it entirely alone (no merge).
            continue;
        }
        write_skill(&dest, &skill)?;
    }
    Ok(())
}

/// A bundled skill located in the embed: its path relative to the embed root (e.g.
/// `trello`) and every file it carries (each file's path relative to the
/// skill dir, e.g. `SKILL.md`/`post_comment.py`, plus its embedded bytes).
struct BundledSkill<'a> {
    relpath: PathBuf,
    files: Vec<BundledFile<'a>>,
}

/// One file inside a [`BundledSkill`]: its path relative to the skill directory and
/// its embedded bytes.
struct BundledFile<'a> {
    relpath: PathBuf,
    contents: &'a [u8],
}

/// Enumerate every bundled skill in the embed (ADR-0020 §3/§4) — a *skill* is a
/// directory containing a `SKILL.md` manifest, named by the local [`SKILL_MANIFEST`]
/// const ("SKILL.md") which matches the engine's private `SKILL.md` manifest
/// convention (kept in lock-step with the engine's own resolution). Walks the
/// embedded tree recursively; for each directory that holds a `SKILL.md`, yields its
/// path relative to the embed root plus the full set of files beneath it. The walk is
/// done over the compiled-in [`include_dir::Dir`], so it touches no real filesystem.
fn bundled_skills() -> Vec<BundledSkill<'static>> {
    let mut skills = Vec::new();
    collect_bundled_skills(&BUNDLED_SKILLS, &mut skills);
    skills
}

/// The marker filename that identifies a skill directory, kept in lock-step with the
/// engine's `SKILL_MANIFEST` ("SKILL.md"). Named here so the embed walk uses the
/// same manifest convention the engine's resolution does.
const SKILL_MANIFEST: &str = "SKILL.md";

/// The skill frontmatter key naming a skill's required host executables (ADR-0044),
/// duplicated here (like [`SKILL_MANIFEST`]) so a malformed value maps onto the
/// config's own `InvalidSetting` banner under the right key label.
const SKILL_REQUIRES_EXECUTABLES_KEY: &str = "requires-executables";

/// The benign probe arguments a skill-declared executable is verified with
/// (ADR-0044): `python3`/`git` are resolve-and-run checked via `--version`, reusing
/// the existing [`HostRequirement::Executable`] semantics — no version floor.
const SKILL_PROBE_ARG: &str = "--version";

/// Recurse into `dir`, appending every skill directory (one holding a `SKILL.md`)
/// found at or below it. A skill dir's whole subtree is captured as its files; the
/// walk does not descend *past* a skill into nested sub-skills (skills are leaves in
/// this tree — the bundled `trello` is a flat leaf, not a nested skill).
fn collect_bundled_skills<'a>(dir: &'a include_dir::Dir<'a>, out: &mut Vec<BundledSkill<'a>>) {
    let is_skill = dir
        .files()
        .any(|f| f.path().file_name().and_then(|n| n.to_str()) == Some(SKILL_MANIFEST));
    if is_skill {
        let root = dir.path();
        let mut files = Vec::new();
        collect_skill_files(dir, root, &mut files);
        out.push(BundledSkill {
            relpath: root.to_path_buf(),
            files,
        });
        return;
    }
    for sub in dir.dirs() {
        collect_bundled_skills(sub, out);
    }
}

/// Gather every file beneath a skill `dir`, each as a path **relative to the skill
/// root** (`skill_root`) plus its embedded bytes — recursing into helper
/// subdirectories so the whole skill subtree is captured.
fn collect_skill_files<'a>(
    dir: &'a include_dir::Dir<'a>,
    skill_root: &Path,
    out: &mut Vec<BundledFile<'a>>,
) {
    for file in dir.files() {
        // `file.path()` is relative to the embed root; strip the skill root so the
        // destination is anchored under `<home>/.afkd/skills/<relpath>/`.
        let rel = file
            .path()
            .strip_prefix(skill_root)
            .unwrap_or(file.path())
            .to_path_buf();
        out.push(BundledFile {
            relpath: rel,
            contents: file.contents(),
        });
    }
    for sub in dir.dirs() {
        collect_skill_files(sub, skill_root, out);
    }
}

/// Write a whole bundled skill subtree to `dest` (ADR-0020 §3), creating parent
/// directories as needed and re-applying the executable bit to helper scripts
/// (ADR-0020 §4 — `include_dir` captures bytes, not modes, so a `post_comment.py`
/// would otherwise be non-executable and the skill broken). Called only when `dest`
/// is confirmed absent, so it never overwrites.
fn write_skill(dest: &Path, skill: &BundledSkill) -> Result<(), BootstrapError> {
    for file in &skill.files {
        let target = dest.join(&file.relpath);
        if let Some(parent) = target.parent() {
            create_dir_all(parent)?;
        }
        write_file(&target, file.contents)?;
        if is_executable_helper(&target) {
            set_executable(&target)?;
        }
    }
    Ok(())
}

/// Whether `path` names a helper script (a `*.sh` or `*.py` file) that must carry
/// the executable bit (ADR-0020 §4). A `SKILL.md` is a normal file and is excluded.
fn is_executable_helper(path: &Path) -> bool {
    matches!(path.extension().and_then(|e| e.to_str()), Some("sh" | "py"))
}

/// `create_dir_all`, mapping any I/O fault to a [`BootstrapError::Io`] carrying the
/// offending `path` (ADR-0020 §3 structured failure). Idempotent: an existing dir is
/// a no-op, not an error.
fn create_dir_all(path: &Path) -> Result<(), BootstrapError> {
    std::fs::create_dir_all(path).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Write `bytes` to `path`, mapping any I/O fault to a [`BootstrapError::Io`]
/// carrying the offending `path`.
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), BootstrapError> {
    std::fs::write(path, bytes).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Set mode `0o755` on `path` (ADR-0020 §4 executable-bit fix-up). On unix — this
/// workspace's target — it applies the bit via
/// [`PermissionsExt`](std::os::unix::fs::PermissionsExt), matching how the existing
/// `fs::copy` paths preserve a helper script's executable bit; on any non-unix target it
/// is a no-op (see the shim below), so [`write_skill`]'s call site stays cfg-free and
/// the crate compiles on every target.
#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), BootstrapError> {
    use std::os::unix::fs::PermissionsExt;
    let perms = std::fs::Permissions::from_mode(0o755);
    std::fs::set_permissions(path, perms).map_err(|source| BootstrapError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Non-unix no-op shim for [`set_executable`]: there is no unix mode bit to set, so
/// the executable-bit fix-up is simply a no-op here. It exists so [`write_skill`]'s
/// call site needs no `#[cfg]` and the crate compiles on every target (this workspace
/// targets unix, where the real impl above runs).
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<(), BootstrapError> {
    Ok(())
}

/// The default worker kind used when an agent names none. Sourced from the Claude
/// provider so the core stores no vendor token (ADR-0006 §6, superseding
/// ADR-0004 §7).
pub const DEFAULT_WORKER_KIND: &str = afkd_claude::WORKER_KIND;

/// The relative skills subdir under the **project root** — search root 1
/// (ADR-0017 §5): a project-local directory afkd **searches** for named skills
/// if it is present. Whether the project commits anything there is the project's
/// choice; this is not afkd-owned, required, or written — afkd only reads it
/// (ADR-0019 §4, consistent with §2's read/write split). A call-site constant so
/// the spelling lives in one place rather than being repeated inline.
const PROJECT_SKILLS_SUBDIR: &str = ".afkd/skills";

/// The bare `skills` leaf under the user's home — search root 2 (ADR-0017 §5):
/// the user's personal, machine-local skills, at `~/.afkd/skills`. Joined onto
/// `$HOME` **beneath** [`AFKD_HOME_SUBDIR`], which holds the lone home-relative
/// `.afkd` spelling (ADR-0020 §2) — this constant is only the trailing leaf, not
/// the `.afkd/skills` path. Plain `~/.afkd`, no XDG vocabulary (owner
/// instruction).
const SKILLS_SUBDIR_LEAF: &str = "skills";

/// The built-in interval trigger's kind (registered against
/// [`engine::IntervalTrigger`](afkd_engine::trigger::IntervalTrigger) so even
/// the built-in is wired uniformly through the registry — no special case).
const INTERVAL_KIND: &str = "interval";

/// The built-in `daily` wall-clock trigger's kind (ADR-0016 §2). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const DAILY_KIND: &str = "daily";

/// The built-in `hourly` wall-clock trigger's kind (ADR-0016 §2). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`].
const HOURLY_KIND: &str = "hourly";

/// The built-in `watch` filesystem trigger's kind (ADR-0016 §2/§6). Core, not a
/// vendor — registered next to [`INTERVAL_KIND`]. The watch *library* lives only in
/// `afkd-system`; this name is the engine-native `watch`.
const WATCH_KIND: &str = "watch";

/// Load and validate the configuration rooted at `path` from the filesystem.
///
/// A missing or unreadable main file surfaces as a structured
/// [`ConfigError::ReadMainConfig`] (ADR-0002/0003), not as a generic error.
pub fn load(path: impl AsRef<Path>) -> Result<Config, ConfigError> {
    ConfigLoader::builder()
        .root(path.as_ref().to_path_buf())
        .load()
}

/// Load and validate the configuration at `path` through **both** layers — the
/// load-time check (`afkd-config`: lex → grammar → resolve includes →
/// `validate`) and the wire-time construction (`build_services`: the worker
/// router and per-service trigger providers, plus the hermetic sandbox-policy
/// check) — then **discard** the built runtime and return.
///
/// This is the `run` path **minus the supervisor** (ADR-0010): it reuses the
/// exact construction [`run`] reaches (`build_services`), so the two stay in
/// lock-step and a fault the binary would hit at start-up is caught here first —
/// `UnknownKind`, `InvalidSetting`, a bad sandbox key, a missing trigger — all
/// surfaced as a structured [`ConfigError`].
///
/// **Hermetic by contract** (ADR-0010 §Hermeticity): this does no network, no
/// process spawn, no credential requirement, and no filesystem mutation. It holds
/// because every provider factory is pure at construction (it validates and
/// stores settings, deferring all I/O to run-time) and because confinement
/// selection — the one part of `run` that probes the environment — is **not**
/// reached: it lives in `run`, never in `build_services`, so `validate` builds
/// over a plain (unconfined) [`ChildProcessGroups`] adapter that is constructed
/// and dropped without ever spawning. The build-time skill-executable collection
/// (ADR-0044) **reads** each service's resolved skill manifests to fold their
/// declared host executables into the requirements — read-only (no spawn, no
/// network, no mutation, no staging), so the "no mutation" contract still holds
/// (config load already reads the tree).
///
/// The supervisor is never started; the built services are dropped on return.
///
/// Named `validate` to mirror the `validate` command word, paired with [`run`]
/// as the two public command backends (ADR-0010).
pub fn validate(path: impl AsRef<Path>) -> Result<(), ConfigError> {
    load_and_build(path)?;
    Ok(())
}

/// The shared front-half both [`validate`] and [`doctor`] drive: load the config
/// and construct it through `build_services`, returning the built services on
/// success (or the structured [`ConfigError`] the first failing layer raises).
///
/// Factored out so `validate` and `doctor` reuse the ADR-0010 load + construct
/// path **verbatim** — there is one construction path, not two copies that could
/// drift, and `doctor` builds the graph exactly **once**. `validate` discards the
/// result; `doctor` walks the returned graph reading each node's stored
/// host-readiness requirement data (ADR-0014 §3/§7) before the construction is
/// dropped.
///
/// **Hermetic by contract** (ADR-0010 §Hermeticity): no network, no process
/// spawn, no credential requirement, no filesystem mutation. It holds because
/// every provider factory is pure at construction (it validates and stores
/// settings, deferring all I/O to run-time) and because confinement selection —
/// the one part of `run` that probes the environment — is **not** reached: it
/// lives in `run`, never in `build_services`, so this builds over a plain
/// (unconfined) [`ChildProcessGroups`] adapter that is constructed and dropped
/// without ever spawning. `build_services`'s ADR-0044 skill-executable collection
/// **reads** the resolved skill manifests (read-only — no spawn, no network, no
/// mutation, no staging) at build time, so `doctor` sees the declared host
/// executables while the hermeticity contract is preserved.
fn load_and_build(path: impl AsRef<Path>) -> Result<Vec<SupervisedService>, ConfigError> {
    let config = load(path)?;
    // A plain, unconfined chokepoint: construction never spawns, so no backend is
    // needed or probed (confiner selection is a RUN-time concern, ADR-0010/0011).
    let process_groups = ChildProcessGroups::new();
    // Drive both validation layers and return the built services.
    build_services(&config, &process_groups, None, None)
}

/// Host-readiness diagnosis (ADR-0014): `doctor` is **`validate` plus a readiness
/// pass** — it answers the question `validate` deliberately cannot, *"can this
/// host actually run this config?"* (ADR-0014 §2).
///
/// `doctor(config) = load(config)? → build_services(config)? → probe(host)? → report`
/// versus `validate(config) = load(config)? → build_services(config)? → drop`
/// (ADR-0014 §2). It reuses `validate`'s exact load + construct front-half
/// (`load_and_build`) — a config that fails to construct **short-circuits**
/// through the existing [`ConfigError`] path (exit 1) and the host is never
/// probed, because the set of probes is undefined until construction succeeds
/// and readiness is meaningless for a config that is not well-formed
/// (ADR-0014 §3).
///
/// It then selects the platform confinement backend (`probe_confiner`) and drives
/// the system-side probe executor ([`afkd_system::probe_host`]) against the real
/// machine, returning a structured [`ReadinessReport`] (host-ready ⇒ exit 0,
/// not-ready/indeterminate ⇒ exit 3, ADR-0014 §6/§8). Collect-all: every probe runs
/// and every gap is reported in one pass.
///
/// The return type carries that verdict (reshaped from Slice A's `()`); a config
/// that fails to construct still short-circuits through the [`ConfigError`] path
/// (exit 1) and the host is **never** probed (ADR-0014 §3) — the set of probes is
/// undefined until construction succeeds.
pub fn doctor(path: impl AsRef<Path>) -> Result<ReadinessReport, ConfigError> {
    // Front-half: construct the config exactly ONCE via the shared `validate` path
    // (`load_and_build`). An invalid config short-circuits here with the structured
    // ConfigError and the host is never probed (ADR-0014 §3). Then walk the built
    // graph, reading each node's stored host-requirement DATA (gathered at build
    // time from the standalone `DeclaresHostNeeds` impls + composed sandbox stacks).
    let services = load_and_build(path)?;
    let requirements = gather_host_requirements(&services);
    // Readiness pass: select the platform backend the sandbox probe dry-runs
    // against, then drive the system-side executor over every declaration. A fresh
    // unconfined chokepoint serves the executable probes' benign spawns.
    let confiner = probe_confiner();
    let process_groups = ChildProcessGroups::new();
    Ok(probe_host(
        &requirements,
        confiner.as_deref(),
        &process_groups,
    ))
}

///
/// This is a pure, OS-free walk over `SupervisedService::host_requirements` — the
/// data each node captured at build time from its worker's standalone
/// [`DeclaresHostNeeds`](afkd_engine::readiness::DeclaresHostNeeds) declaration
/// and its composed **sandbox** stack. `doctor` reads it generically, naming no
/// construct by kind and downcasting no `dyn Worker`: a node with no host need
/// carries an empty list (its constructs simply did not implement the trait), and
/// triggers (interval, Trello) contribute nothing — their only dependency is the
/// network, out of scope (ADR-0014 §4) — so `doctor` stays silent about them.
fn gather_host_requirements(services: &[SupervisedService]) -> Vec<HostRequirement> {
    let mut requirements: Vec<HostRequirement> = Vec::new();
    for service in services {
        for req in &service.host_requirements {
            if !requirements.contains(req) {
                requirements.push(req.clone());
            }
        }
    }
    requirements
}

/// The platform confinement backend the sandbox readiness probe dry-runs against
/// (ADR-0014 §7), or `None` when this platform has no backend. Reuses the existing
/// ADR-0011 §6/§8 platform selection ([`bwrap_available`]) — the **same** decision
/// `run` makes — so `doctor` surfaces, ahead of time, the precise fail-closed
/// condition `run` would otherwise hit at the spawn chokepoint (ADR-0014 §7). It
/// names a backend only here, the one vendor-aware composition root, exactly as
/// [`select_confiner`] does.
fn probe_confiner() -> Option<Box<dyn Confiner>> {
    if bwrap_available() {
        Some(Box::new(afkd_bwrap::BwrapConfiner))
    } else {
        None
    }
}

/// One descriptive line the run mode prints for a configured service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDescription {
    /// The service's name.
    pub name: String,
    /// The kind of trigger that fires the service (`interval` / `trello` / …),
    /// read from the generic trigger shell.
    pub trigger_kind: String,
    /// The working location the service runs in.
    pub working_location: PathBuf,
}

/// Iterate the configured services as descriptive lines, lazily (no pre-built
/// `Vec`), in configuration order.
pub fn service_plan(config: &Config) -> impl Iterator<Item = ServiceDescription> + '_ {
    config.services.iter().map(|svc| ServiceDescription {
        name: svc.name.clone(),
        trigger_kind: svc.trigger.kind.clone(),
        working_location: svc.root.clone(),
    })
}

/// What the run mode should do for a loaded configuration.
///
/// The concurrent supervisor that drives `Worker`s is out of scope for this
/// slice; this models only the deterministic decision the binary renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunPlan {
    /// No runnable service is configured: the run mode refuses (a failure).
    NoService,
    /// Services to describe (and, in a later slice, supervise concurrently).
    Describe(Vec<ServiceDescription>),
}

/// Decide the run-mode plan: refuse when no service is configured, otherwise
/// describe the services to run.
pub fn plan_run(config: &Config) -> RunPlan {
    let services: Vec<ServiceDescription> = service_plan(config).collect();
    if services.is_empty() {
        RunPlan::NoService
    } else {
        RunPlan::Describe(services)
    }
}

/// Drive the configured services until shutdown, returning the exit intent.
///
/// First validates every agent and trigger through its provider (a bad vendor
/// setting or an unknown kind is a [`ConfigError`], surfaced before any run),
/// then builds the shared [`ChildProcessGroups`] adapter, installs the SIGINT
/// [`SignalListener`], assembles one supervised loop per service, and **blocks**
/// in the engine [`Supervisor`] until the first interrupt drains gracefully (or a
/// second forces). The caller (the binary) prints the service plan lines and the
/// no-service refusal *before* calling this; here we only validate, wire, and run.
pub fn run(config: Config) -> Result<Outcome, ConfigError> {
    let notify = |message: &str| eprintln!("{message}");

    // Confiner selection + service construction (the shared build path, also used
    // by the interactive run-loop, ADR-0024 §3).
    let (supervisor, process_groups) = match build_supervisor(&config)? {
        SupervisorBuild::Ready {
            supervisor,
            process_groups,
        } => (supervisor, process_groups),
        // A declared sandbox cannot be honored here: refuse to start the run rather
        // than run unconfined (ADR-0011 §5 fail-closed). The config is well-formed;
        // this is a liveness refusal, surfaced to stderr.
        SupervisorBuild::Refused(why) => {
            notify(&why);
            return Ok(Outcome::Failure);
        }
    };

    let signals: Arc<dyn SignalSource + Send + Sync> = match SignalListener::install() {
        Ok(listener) => Arc::new(listener),
        // The signal handler is essential to graceful/forced shutdown; without
        // it the run cannot be supervised safely, so refuse rather than run
        // unstoppable.
        Err(_) => return Ok(Outcome::Failure),
    };
    Ok(outcome_of(supervisor.run(
        signals,
        process_groups.as_ref(),
        &notify,
    )))
}

/// A borrowed per-service log-sink factory (ADR-0027): given a service name, mint that
/// service's [`LogSink`](afkd_engine::log::LogSink) (the interactive front-end's
/// capturing `ChannelLogSink`). Threaded through the service-build path so the
/// interactive wiring can route output off the alternate screen; `None` (headless
/// `run`) leaves every service on the console `StdioSink`.
pub(crate) type SinkFor<'a> = &'a dyn Fn(&str) -> Arc<dyn afkd_engine::log::LogSink>;

/// The outcome of the shared confiner-selection + service-construction path
/// ([`build_supervisor`]).
pub(crate) enum SupervisorBuild {
    /// The supervisor and the chokepoint it spawns through were built.
    Ready {
        /// The unstarted supervisor (one supervised loop per service).
        supervisor: Supervisor,
        /// The shared process-group chokepoint the supervisor spawns through.
        process_groups: Arc<ChildProcessGroups>,
    },
    /// A declared sandbox cannot be honored on this host (ADR-0011 §5): the message
    /// to surface. The caller decides how (stderr for `run`, a pinned footer flash
    /// for the interactive dashboard).
    Refused(String),
}

/// The shared build path both [`run`] and [`run_interactive`] take, verbatim, so
/// the two never drift: select the platform confinement backend at RUN time (never
/// in the hermetic `build_services`, ADR-0010), construct one supervised loop per
/// service through it, and return the unstarted [`Supervisor`] paired with the
/// chokepoint — or a [`SupervisorBuild::Refused`] message when a declared sandbox
/// cannot be honored. A `ConfigError` (an unknown kind, a bad vendor setting) still
/// short-circuits exactly as before.
pub(crate) fn build_supervisor(config: &Config) -> Result<SupervisorBuild, ConfigError> {
    build_supervisor_with_sink(config, None, None)
}

/// [`build_supervisor`] with an optional per-service log-sink factory (ADR-0027): the
/// interactive front-end passes `Some(f)` so every service's `run_cmd` output and the
/// supervisor's init/cleanup-fault diagnostics route into that service's capturing
/// sink (off the alternate screen); headless `run` passes `None` for the default
/// `StdioSink`. Either way the emitted line is timestamp-prefixed by the `StampingSink`
/// the build wraps around the inner sink (only the inner `StdioSink`'s own bytes are
/// unchanged). The build path is otherwise identical, so the two never drift.
pub(crate) fn build_supervisor_with_sink(
    config: &Config,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
) -> Result<SupervisorBuild, ConfigError> {
    match build_first(config, sink_for, reporter)? {
        FirstBuild::Ready {
            process_groups,
            services,
        } => Ok(SupervisorBuild::Ready {
            supervisor: Supervisor::new(services),
            process_groups,
        }),
        FirstBuild::Refused(why) => Ok(SupervisorBuild::Refused(why)),
    }
}

/// The first-build outcome (ADR-0028): the selected chokepoint paired with the
/// constructed services (so the interactive front-end can retain a recipe map for cold
/// reload), or a fail-closed refusal message.
pub(crate) enum FirstBuild {
    /// The chokepoint and the services were built.
    Ready {
        /// The shared process-group chokepoint the supervisor spawns through — the
        /// **same** Arc a later cold reload builds against and a forced `kill_all` runs
        /// on (so reloaded children never outlive a `Q`).
        process_groups: Arc<ChildProcessGroups>,
        /// The constructed services (one supervised loop per service).
        services: Vec<SupervisedService>,
    },
    /// A declared sandbox cannot be honored on this host (ADR-0011 §5).
    Refused(String),
}

/// Select the chokepoint for `config` and construct its services through it
/// (ADR-0028), returning **both** so the interactive front-end can keep a recipe map
/// for cold reload. This is the chokepoint-selection + `build_services` core that
/// [`build_supervisor_with_sink`] (and thus headless `run`) reaches, factored so the
/// reload retention and the start-up build cannot drift.
pub(crate) fn build_first(
    config: &Config,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
) -> Result<FirstBuild, ConfigError> {
    let process_groups = match select_confiner(config) {
        // No sandbox declared anywhere ⇒ the chokepoint needs no backend.
        ConfinerSelection::Unconfined => ChildProcessGroups::new(),
        // A backend was selected: install it so every policy-carrying spawn is
        // confined (one stateless confiner serves all).
        ConfinerSelection::Confiner(confiner) => ChildProcessGroups::with_confiner(confiner),
        ConfinerSelection::Refused(why) => return Ok(FirstBuild::Refused(why.message())),
    };
    let services = build_services(config, &process_groups, sink_for, reporter)?;
    Ok(FirstBuild::Ready {
        process_groups,
        services,
    })
}

// --- ADR-0028 cold reload: the reload build path + pure reconcile ------------

/// The outcome of a cold-reload build (ADR-0028): either the freshly loaded
/// [`Config`] paired with its confined + log-wired services (the start-up build path
/// reused verbatim), or a **refusal** the front-end surfaces as a transient footer
/// flash while keeping the last-good config-of-record untouched.
pub(crate) enum ReloadBuild {
    /// The reload loaded and constructed: the new config-of-record plus the built
    /// services (to be reconciled against the running set and inserted/restarted).
    Ready {
        /// The freshly loaded config (the new config-of-record).
        config: Config,
        /// The constructed services, built against the **retained** chokepoint.
        services: Vec<SupervisedService>,
    },
    /// The reload cannot be honored — an unhonorable sandbox on this host, or a reload
    /// that newly needs confinement the running chokepoint lacks (ADR-0011 §6/§7). The
    /// message is surfaced as a footer flash; nothing running is touched (keep-last-good).
    Refused(String),
}

/// The reload-time message when a reload **newly requires** sandbox confinement that
/// the running chokepoint was not started with (ADR-0028, Feedback #1).
fn reload_needs_confiner_message() -> String {
    "this reload now requires sandbox confinement, but afkd was started without a \
     confiner installed; restart afkd to adopt it (a confiner cannot be hot-swapped \
     onto a running supervisor - keeping the previous configuration)"
        .to_string()
}

/// Build a cold reload (ADR-0028): load the config at `path`, **reconcile its
/// confinement need against the running chokepoint**, and — when honorable — construct
/// the services through the **same** `build_services` start-up path
/// (`validate`/`run`/`run_interactive` all reach), against the **retained** chokepoint
/// `process_groups`.
///
/// **Why the retained chokepoint, not a fresh one:** a forced shutdown calls `kill_all`
/// on the chokepoint passed to `Supervisor::run`. Reloaded services must spawn through
/// that **same** chokepoint or their children would survive a `Q`, so the reload builds
/// against the retained `Arc`.
///
/// **The confiner-presence guard (Feedback #1):** the chokepoint's confiner is baked in
/// at construction. `select_confiner` on the new config is reconciled against
/// [`ChildProcessGroups::has_confiner`]:
/// - `Refused(why)` → [`ReloadBuild::Refused`] (an unhonorable sandbox on this host).
/// - `Confiner(_)` but the chokepoint has **no** confiner installed → refuse at reload
///   time (a confiner cannot be hot-swapped, [`reload_needs_confiner_message`]).
/// - `Unconfined`, or `Confiner(_)` with a confiner installed → honorable; build.
///
/// The freshly-selected confiner is inspected for presence only and dropped — every
/// spawn still goes through the retained chokepoint (confiner-*kind* hot-swap is out of
/// scope for Phase 1).
pub(crate) fn build_reload(
    path: impl AsRef<Path>,
    process_groups: &Arc<ChildProcessGroups>,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
) -> Result<ReloadBuild, ConfigError> {
    let config = load(path)?;
    match select_confiner(&config) {
        // An unhonorable sandbox on this host: refuse, keep last-good.
        ConfinerSelection::Refused(why) => Ok(ReloadBuild::Refused(why.message())),
        // The reload now needs a confiner the running chokepoint was not started with:
        // refuse at reload time rather than half-apply (Feedback #1).
        ConfinerSelection::Confiner(_) if !process_groups.has_confiner() => {
            Ok(ReloadBuild::Refused(reload_needs_confiner_message()))
        }
        // Honorable: unconfined (empty policy composes to identity on any chokepoint),
        // or confinement that the installed confiner can enforce. Build through the
        // shared start-up path so the reload gate and the start-up gate cannot drift.
        ConfinerSelection::Unconfined | ConfinerSelection::Confiner(_) => {
            let services = build_services(&config, process_groups, sink_for, reporter)?;
            Ok(ReloadBuild::Ready { config, services })
        }
    }
}

/// The app-held **config-of-record** (ADR-0028): the last-good [`Config`] plus the
/// per-service arm-recipe map the front-end clones from when it (re-)arms a service.
/// Lives beside the dashboard model in `run_interactive`; swapped wholesale on a
/// successful reload.
pub(crate) struct ConfigOfRecord {
    /// The last-good loaded config (the reconcile baseline).
    pub config: Config,
    /// One arm-recipe per service name, cloned to carry on a `Start`/`Insert`.
    pub recipes: HashMap<String, SupervisedService>,
}

/// A service's **effective definition** (ADR-0028): the cloned service block plus the
/// cloned definitions of every shared resource it reaches — the referenced agents,
/// sandboxes, and reachable workflows. Two effective defs compare structurally (every
/// config type is `Clone + Eq`), so a reload that edits a service **or any shared
/// definition it depends on** is detectable as drift, marking a running service stale.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveDef {
    service: Service,
    /// The reachable workflow definitions, sorted by name (a `run_workflow` target,
    /// transitively), so an edit to a shared workflow drifts every caller.
    workflows: Vec<Workflow>,
    /// The referenced agent definitions, sorted by name, so an edit to a shared agent
    /// drifts every referencing service.
    agents: Vec<Agent>,
    /// The referenced sandbox definitions, sorted by name, so an edit to a shared
    /// sandbox policy drifts every referencing service.
    sandboxes: Vec<Sandbox>,
}

/// The distinct shared-resource names a service reaches: workflow targets, agent
/// names, and sandbox names, gathered across its reachable bodies.
#[derive(Default)]
struct ReachableRefs {
    workflows: Vec<String>,
    agents: Vec<String>,
    sandboxes: Vec<String>,
}

/// Compute a service's [`EffectiveDef`] (ADR-0028): walk its `init`/`on_trigger`/
/// `cleanup` (descending into nested bodies and `run_workflow` targets once) for the
/// shared resources it references, then snapshot those definitions resolved against
/// `config`. Pure — no I/O, no host read.
fn effective_def(config: &Config, service: &Service) -> EffectiveDef {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    for body in [&service.init, &service.on_trigger, &service.cleanup] {
        collect_reachable_refs(body, config, &mut refs, &mut seen_workflows);
    }
    EffectiveDef {
        service: service.clone(),
        workflows: resolve_sorted(&refs.workflows, &config.workflows, |w| &w.name),
        agents: resolve_sorted(&refs.agents, &config.agents, |a| &a.name),
        sandboxes: resolve_sorted(&refs.sandboxes, &config.sandboxes, |s| &s.name),
    }
}

/// Resolve `names` to their definitions in `defs` (dropping any that no longer exist)
/// and sort by name, so the comparison is order-independent and structural.
fn resolve_sorted<T: Clone>(names: &[String], defs: &[T], name_of: impl Fn(&T) -> &str) -> Vec<T> {
    let mut out: Vec<T> = names
        .iter()
        .filter_map(|n| defs.iter().find(|d| name_of(d) == n.as_str()).cloned())
        .collect();
    out.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    out
}

/// Walk `steps` (and nested bodies, plus `run_workflow` targets once) appending the
/// distinct shared-resource names referenced. Mirrors the existing reachability walks
/// ([`collect_in_sandbox_names`]/[`collect_retuning`]); `seen_workflows` breaks a
/// `run_workflow` reference cycle so the walk terminates.
fn collect_reachable_refs<'a>(
    steps: &'a [Step],
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    for step in steps {
        match step {
            Step::RunAgent { name, .. } => push_unique(&mut refs.agents, name),
            Step::InSandbox { name, body } => {
                push_unique(&mut refs.sandboxes, name);
                collect_reachable_refs(body, config, refs, seen_workflows);
            }
            // `if` has two bodies: a ref inside an `else` branch is still reachable.
            Step::If {
                body, else_body, ..
            } => {
                collect_reachable_refs(body, config, refs, seen_workflows);
                collect_reachable_refs(else_body, config, refs, seen_workflows);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => {
                collect_reachable_refs(body, config, refs, seen_workflows);
            }
            Step::RunWorkflow { name } if !seen_workflows.contains(&name.as_str()) => {
                push_unique(&mut refs.workflows, name);
                seen_workflows.push(name);
                if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                    collect_reachable_refs(&wf.steps, config, refs, seen_workflows);
                }
            }
            _ => {}
        }
    }
}

/// Push `name` onto `out` if it is not already present (the small de-dup the
/// reachability walks share).
fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_string());
    }
}

/// The pure result of reconciling a reloaded config against the running set
/// (ADR-0028), each a list of service names:
/// - `added` — a new id (not in the old config, not running): inserted as Stopped.
/// - `replaced` — an id present in both: its recipe is replaced.
/// - `orphaned` — a removed id that is still running: kept running, flagged orphan.
/// - `adopted` — a returning id (back in the config) that is still running as an
///   orphan: re-bound to its running instance, no duplicate.
/// - `stale` — the subset of `replaced ∪ adopted` that is currently **running** and
///   whose [`EffectiveDef`] drifted: its running instance no longer matches the config.
pub(crate) struct Reconcile {
    pub added: Vec<String>,
    /// Ids present in both configs. Part of the reconcile contract (and asserted by the
    /// reconcile tests), but the reload wiring needs no per-id action for them: the
    /// config-of-record (and its recipe map) is swapped wholesale, and the user-visible
    /// signal for a replaced-and-drifted running service is `stale`. Hence no non-test
    /// reader — annotated rather than dropped, to keep the contract complete.
    #[allow(dead_code)]
    pub replaced: Vec<String>,
    pub orphaned: Vec<String>,
    pub adopted: Vec<String>,
    pub stale: Vec<String>,
}

/// Reconcile a reloaded `new` config against the last-good config-of-record `old` and
/// the set of currently `running` service names (ADR-0028). Pure — distinguishes the
/// four ADR cases by membership (in-old / in-new / running) and computes `stale` by
/// [`EffectiveDef`] drift on the running subset.
pub(crate) fn reconcile(
    old: &ConfigOfRecord,
    new: &Config,
    running: &HashSet<String>,
) -> Reconcile {
    let old_names: HashSet<&str> = old
        .config
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let new_names: HashSet<&str> = new.services.iter().map(|s| s.name.as_str()).collect();

    let mut added = Vec::new();
    let mut replaced = Vec::new();
    let mut adopted = Vec::new();
    for svc in &new.services {
        let name = &svc.name;
        if old_names.contains(name.as_str()) {
            // Present in both → its recipe is replaced.
            replaced.push(name.clone());
        } else if running.contains(name) {
            // A returning id whose running orphan is still live → re-bind (adopt).
            adopted.push(name.clone());
        } else {
            // Brand-new id → inserted as Stopped.
            added.push(name.clone());
        }
    }

    // A removed id that is still running is orphaned (kept running, flagged).
    let mut orphaned = Vec::new();
    for svc in &old.config.services {
        let name = &svc.name;
        if !new_names.contains(name.as_str()) && running.contains(name) {
            orphaned.push(name.clone());
        }
    }

    // Stale: the running subset of `replaced` whose effective def drifted, plus every
    // `adopted` id. An adopted id re-binds a running orphan whose old definition the cor
    // no longer retains, so its running instance is presumed to predate the readded
    // definition — flagged stale until a restart proves the match.
    let mut stale = Vec::new();
    for name in &replaced {
        if !running.contains(name) {
            continue; // stale is running-only (a stopped service is never stale).
        }
        let old_svc = old.config.services.iter().find(|s| &s.name == name);
        let new_svc = new.services.iter().find(|s| &s.name == name);
        if let (Some(o), Some(n)) = (old_svc, new_svc) {
            if effective_def(&old.config, o) != effective_def(new, n) {
                stale.push(name.clone());
            }
        }
    }
    // Adopted ids are running by construction; mark them stale (def predates the readd).
    stale.extend(adopted.iter().cloned());

    Reconcile {
        added,
        replaced,
        orphaned,
        adopted,
        stale,
    }
}

/// Map an engine [`Shutdown`] to the binary's [`Outcome`]. Kept separate so the
/// exit-intent policy is unit-testable without spawning processes or signals.
pub fn outcome_of(shutdown: Shutdown) -> Outcome {
    match shutdown {
        Shutdown::Graceful => Outcome::Success,
        Shutdown::Forced => Outcome::Interrupted,
    }
}

// --- The provider registry: the one vendor-aware composition point ----------

/// Builds a worker provider for the agents of one `worker_kind`: validates each
/// agent's settings and returns the boxed [`Worker`] **paired with the host
/// requirements it declares** (a bad setting ⇒ `ConfigError`).
///
/// A provider with no host need (one that does not implement the trait) yields an
/// empty list.
type WorkerFactory =
    fn(
        &[&Agent],
        &Arc<ChildProcessGroups>,
    ) -> Result<(Box<dyn Worker + Send + Sync>, Vec<HostRequirement>), ConfigError>;

/// Builds a trigger provider from a trigger's settings and its service context:
/// validates the settings and returns a [`BuiltTrigger`] (a bad setting ⇒
/// `ConfigError`).
type TriggerFactory =
    fn(&SettingsTree, &ServiceCtx, &Arc<ChildProcessGroups>) -> Result<BuiltTrigger, ConfigError>;

struct BuiltTrigger {
    // `Arc<dyn Trigger + Send + Sync>` (not `Box`) so the supervisor can retain the
    // recipe and re-arm the service on a fresh thread after a control Stop/Start
    // (ADR-0026): the trigger is shared across re-arms.
    trigger: Arc<dyn Trigger + Send + Sync>,
    prepares_scratch: bool,
}

/// The per-service context a trigger factory needs (the working location and the
/// scratch root the per-run/per-attempt subdir is created beneath), plus the
/// service's log sink (ADR-0027) so a trigger's own drive-path diagnostics route
/// through the same capturing sink the runner and supervisor use — never raw stderr
/// inside the TUI's alternate screen. Under the default [`StdioSink`](afkd_engine::log::StdioSink)
/// (headless `run`) those diagnostics still reach the console, timestamp-prefixed by the
/// wrapping `StampingSink` (only the inner `StdioSink`'s own bytes are unchanged).
struct ServiceCtx {
    root: PathBuf,
    scratch_root: PathBuf,
    /// The service's log sink, shared with the runner + supervisor fault path.
    sink: Arc<dyn afkd_engine::log::LogSink>,
    /// The service's report handle (ADR-0024): the no-op handle headless, the
    /// observer-bound handle under `run -i` so a trigger's own non-fire diagnostics
    /// reach the dashboard.
    report: afkd_engine::report::ReportHandle,
}

/// The `kind → provider` map. The only vendor-aware place in the system;
/// `config` and `engine` never learn a vendor exists.
struct ProviderRegistry {
    workers: HashMap<&'static str, WorkerFactory>,
    triggers: HashMap<&'static str, TriggerFactory>,
}

impl ProviderRegistry {
    /// The registry the binary builds once: the built-in interval trigger plus
    /// every vendor provider. Adding a vendor is one more `insert` here.
    fn builtin() -> Self {
        let mut workers: HashMap<&'static str, WorkerFactory> = HashMap::new();
        workers.insert(afkd_claude::WORKER_KIND, claude_worker_factory);

        let mut triggers: HashMap<&'static str, TriggerFactory> = HashMap::new();
        triggers.insert(INTERVAL_KIND, interval_trigger_factory);
        triggers.insert(DAILY_KIND, daily_trigger_factory);
        triggers.insert(HOURLY_KIND, hourly_trigger_factory);
        triggers.insert(WATCH_KIND, watch_trigger_factory);
        triggers.insert(afkd_trello::TRIGGER_KIND, trello_trigger_factory);
        triggers.insert(afkd_gitea::ISSUE_TRIGGER_KIND, gitea_issue_trigger_factory);
        triggers.insert(
            afkd_gitea::PR_REVIEW_TRIGGER_KIND,
            gitea_pr_review_trigger_factory,
        );
        triggers.insert(
            afkd_gitlab::ISSUE_TRIGGER_KIND,
            gitlab_issue_trigger_factory,
        );
        triggers.insert(
            afkd_gitlab::MR_REVIEW_TRIGGER_KIND,
            gitlab_mr_review_trigger_factory,
        );
        triggers.insert(
            afkd_github::ISSUE_TRIGGER_KIND,
            github_issue_trigger_factory,
        );
        triggers.insert(
            afkd_github::PR_REVIEW_TRIGGER_KIND,
            github_pr_review_trigger_factory,
        );

        Self { workers, triggers }
    }

    fn worker(&self, kind: &str) -> Option<WorkerFactory> {
        self.workers.get(kind).copied()
    }

    fn trigger(&self, kind: &str) -> Option<TriggerFactory> {
        self.triggers.get(kind).copied()
    }

    /// The registered worker kinds, sorted — the candidate set for a
    /// "did you mean …?" hint on an unknown worker kind.
    fn worker_kinds(&self) -> Vec<&'static str> {
        let mut kinds: Vec<&'static str> = self.workers.keys().copied().collect();
        kinds.sort_unstable();
        kinds
    }

    /// The registered trigger kinds, sorted — the candidate set for a
    /// "did you mean …?" hint on an unknown trigger kind.
    fn trigger_kinds(&self) -> Vec<&'static str> {
        let mut kinds: Vec<&'static str> = self.triggers.keys().copied().collect();
        kinds.sort_unstable();
        kinds
    }
}

/// The vendor-blind worker router: dispatches a [`WorkerTask`] to the provider
/// registered for its `worker_kind`. Part of the registry, so all routing lives
/// in this one wiring crate (ADR-0006 §6).
struct WorkerRouter {
    workers: HashMap<String, Box<dyn Worker + Send + Sync>>,
}

impl Worker for WorkerRouter {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        match self.workers.get(&task.worker_kind) {
            Some(worker) => worker.run(task),
            // Unreachable in practice: every agent's kind was validated at wiring
            // (an unknown one is a ConfigError before any run). Defensive only.
            None => Ok(RunOutcome::NoReply),
        }
    }
}

/// The Claude worker provider's factory: validate the agents' settings, gather the
/// concrete worker's standalone host-readiness declaration (ADR-0014 §7) while its
/// type is still known, then box it — mapping a bad setting to a configuration
/// error.
fn claude_worker_factory(
    agents: &[&Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<(Box<dyn Worker + Send + Sync>, Vec<HostRequirement>), ConfigError> {
    use afkd_engine::readiness::DeclaresHostNeeds;
    let worker = afkd_claude::build_worker(agents, Arc::clone(process_groups))
        .map_err(|e| invalid_setting(afkd_claude::WORKER_KIND, e))?;
    // Capture the requirement DATA here, at the construct boundary: the concrete
    // `ClaudeWorker` implements the standalone `DeclaresHostNeeds`, but the boxed
    // `dyn Worker` below cannot (Worker no longer supertraits it).
    let requirements = worker.host_requirements();
    Ok((Box::new(worker), requirements))
}

/// The built-in interval trigger's factory: read `every` (defaulting when absent
/// or malformed, matching the grammar's prior leniency) and build the trigger.
fn interval_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let every = settings
        .duration("every")
        .unwrap_or(IntervalTrigger::DEFAULT_INTERVAL);
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    Ok(BuiltTrigger {
        trigger: Arc::new(IntervalTrigger::new(every, base)),
        prepares_scratch: false,
    })
}

/// The built-in `daily` wall-clock trigger's factory (ADR-0016 §2/§7): validate the
/// `at`/`days`/`timezone` settings through the config layer, lower the day ordinals
/// to the engine's [`Weekday`], and assemble a [`DailyTrigger`] wired to the real
/// system [`SystemWallClock`] (the composition root is the one place the system
/// calendar adapter is named).
fn daily_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = daily_config(settings).map_err(|e| invalid_setting(DAILY_KIND, e))?;
    let schedule = DailySchedule::new(cfg.at, days_to_weekdays(&cfg.days), cfg.timezone);
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    Ok(BuiltTrigger {
        trigger: Arc::new(DailyTrigger::new(
            schedule,
            Box::new(SystemWallClock::new()),
            base,
        )),
        prepares_scratch: false,
    })
}

/// The built-in `hourly` wall-clock trigger's factory (ADR-0016 §2/§7): validate the
/// `at`/`between`/`days`/`timezone` settings, lower the day ordinals, and assemble an
/// [`HourlyTrigger`] wired to the real system [`SystemWallClock`].
fn hourly_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = hourly_config(settings).map_err(|e| invalid_setting(HOURLY_KIND, e))?;
    let schedule = HourlySchedule::new(
        cfg.at,
        cfg.between,
        days_to_weekdays(&cfg.days),
        cfg.timezone,
    );
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    Ok(BuiltTrigger {
        trigger: Arc::new(HourlyTrigger::new(
            schedule,
            Box::new(SystemWallClock::new()),
            base,
        )),
        prepares_scratch: false,
    })
}

/// The built-in `watch` filesystem trigger's factory (ADR-0016 §3/§6/§7): validate
/// the `paths`/`events`/`glob`/`ignore`/`debounce` settings through the config layer,
/// lower the event tokens to the engine's [`EventKind`], anchor the glob/ignore
/// filter at the service root, and assemble a [`WatchTrigger`] over the real system
/// file-watch source ([`LazyFsWatch`]).
///
/// The watched roots are the service `root` joined with each (relative) `paths`
/// entry. The source is **lazy**: the OS watch — and thus the **absent-root check**
/// (ADR-0016 §9) — happens at arm time inside the supervisor's drive loop, not here,
/// so this factory stays FS-free and the shared `build_services` path keeps offline
/// `validate` hermetic (ADR-0010). The debounce quiet window is timed on the same
/// real [`SystemClock`] the supervisor waits on (handed in as an `Arc` the debounce
/// timer thread shares).
fn watch_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = watch_config(settings).map_err(|e| invalid_setting(WATCH_KIND, e))?;
    // The watched roots: each configured path resolved against the service root.
    let roots: Vec<PathBuf> = cfg.paths.iter().map(|p| ctx.root.join(p)).collect();
    let filter = WatchFilter::new(
        cfg.events.iter().copied().map(event_kind).collect(),
        cfg.glob,
        cfg.ignore,
        &ctx.root,
    );
    let base = RunContext::new(&ctx.root, ctx.scratch_root.clone(), RunToken::new("base"));
    // Hand the lazy watcher the service's sink (ADR-0027) so its arm-time
    // "cannot arm the file watcher" diagnostic routes through the same capturing sink
    // as everything else in interactive mode — never raw stderr inside the TUI's
    // alternate screen — and prints to the console under the headless default
    // `StdioSink`, timestamp-prefixed by the wrapping `StampingSink` (only the inner
    // `StdioSink`'s own bytes are unchanged).
    let trigger = WatchTrigger::new(
        Box::new(LazyFsWatch::with_sink(roots, Arc::clone(&ctx.sink))),
        filter,
        cfg.debounce,
        Arc::new(SystemClock::new()),
        base,
    );
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: false,
    })
}

/// Lower the config layer's [`EventKindToken`] to the engine's [`EventKind`] — the
/// one place the two coarse event vocabularies meet (both `create`/`modify`/`delete`).
fn event_kind(token: EventKindToken) -> EventKind {
    match token {
        EventKindToken::Create => EventKind::Create,
        EventKindToken::Modify => EventKind::Modify,
        EventKindToken::Delete => EventKind::Delete,
    }
}

/// Lower the config layer's Monday-first `0..=6` weekday ordinals to the engine's
/// [`Weekday`]. The config validated the range, so an out-of-range ordinal cannot
/// arise; it is mapped defensively to Monday rather than panicking.
fn days_to_weekdays(days: &[u8]) -> Vec<Weekday> {
    days.iter()
        .map(|&d| match d {
            0 => Weekday::Mon,
            1 => Weekday::Tue,
            2 => Weekday::Wed,
            3 => Weekday::Thu,
            4 => Weekday::Fri,
            5 => Weekday::Sat,
            6 => Weekday::Sun,
            _ => Weekday::Mon,
        })
        .collect()
}

fn trello_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_trello::board_config(settings)
        .map_err(|e| invalid_setting(afkd_trello::TRIGGER_KIND, e))?;
    let board = TrelloClient::new(cfg.api_key.clone(), cfg.token.clone());
    let owner = format!("afkd-{}", std::process::id());
    let trigger = TrelloTrigger::new(
        Box::new(board),
        &cfg,
        &ctx.root,
        ctx.scratch_root.clone(),
        owner,
    )
    // Route the trigger's own diagnostics (poll/claim/lifecycle/scratch faults) to the
    // service's scrollback + a non-fire status signal (ADR-0024/ADR-0027): the same `Arc`
    // sink the runner/supervisor share, and the observer-bound report handle. Headless
    // both default to the console/no-op; the console line now carries the timestamp the
    // wrapping `StampingSink` prepends (the `eprintln!`-to-`StdioSink` routing is otherwise
    // as before).
    .with_sink(Arc::clone(&ctx.sink))
    .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// The Gitea issue trigger provider's factory: validate the issue settings, build
/// the real REST client from `base_url`+`token`, and assemble the issue trigger
/// (which prepares its own per-issue-attempt scratch directories).
fn gitea_issue_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_gitea::issue_config(settings)
        .map_err(|e| invalid_setting(afkd_gitea::ISSUE_TRIGGER_KIND, e))?;
    let client = Gitea::new(cfg.base_url.clone(), cfg.token.clone());
    let trigger =
        GiteaIssueTrigger::new(Box::new(client), &cfg, &ctx.root, ctx.scratch_root.clone())
            // Route the trigger's own diagnostics to the service scrollback + a non-fire
            // status signal, exactly as the Trello factory does.
            .with_sink(Arc::clone(&ctx.sink))
            .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// The Gitea PR-review trigger provider's factory: validate the PR-review
/// settings, build the real REST client, and assemble the PR-review trigger.
fn gitea_pr_review_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_gitea::pr_review_config(settings)
        .map_err(|e| invalid_setting(afkd_gitea::PR_REVIEW_TRIGGER_KIND, e))?;
    let client = Gitea::new(cfg.base_url.clone(), cfg.token.clone());
    let trigger =
        GiteaPrReviewTrigger::new(Box::new(client), &cfg, &ctx.root, ctx.scratch_root.clone())
            .with_sink(Arc::clone(&ctx.sink))
            .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// The GitLab issue trigger provider's factory: validate the issue settings, build
/// the real REST client from `base_url`+`token`, and assemble the issue trigger
/// (which prepares its own per-issue-attempt scratch directories).
fn gitlab_issue_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_gitlab::issue_config(settings)
        .map_err(|e| invalid_setting(afkd_gitlab::ISSUE_TRIGGER_KIND, e))?;
    let client = Gitlab::new(cfg.base_url.clone(), cfg.token.clone());
    let trigger =
        GitlabIssueTrigger::new(Box::new(client), &cfg, &ctx.root, ctx.scratch_root.clone())
            .with_sink(Arc::clone(&ctx.sink))
            .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// The GitLab MR-review trigger provider's factory: validate the MR-review
/// settings, build the real REST client, and assemble the MR-review trigger.
fn gitlab_mr_review_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_gitlab::mr_review_config(settings)
        .map_err(|e| invalid_setting(afkd_gitlab::MR_REVIEW_TRIGGER_KIND, e))?;
    let client = Gitlab::new(cfg.base_url.clone(), cfg.token.clone());
    let trigger =
        GitlabMrReviewTrigger::new(Box::new(client), &cfg, &ctx.root, ctx.scratch_root.clone())
            .with_sink(Arc::clone(&ctx.sink))
            .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// The GitHub issue trigger provider's factory: validate the issue settings, build
/// the real REST client from `host`+`token`, and assemble the issue trigger.
fn github_issue_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_github::issue_config(settings)
        .map_err(|e| invalid_setting(afkd_github::ISSUE_TRIGGER_KIND, e))?;
    let client = Github::new(cfg.host.clone(), cfg.token.clone());
    let trigger =
        GithubIssueTrigger::new(Box::new(client), &cfg, &ctx.root, ctx.scratch_root.clone())
            .with_sink(Arc::clone(&ctx.sink))
            .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// The GitHub PR-review trigger provider's factory: validate the PR-review
/// settings, build the real REST client, and assemble the PR-review trigger.
fn github_pr_review_trigger_factory(
    settings: &SettingsTree,
    ctx: &ServiceCtx,
    _process_groups: &Arc<ChildProcessGroups>,
) -> Result<BuiltTrigger, ConfigError> {
    let cfg = afkd_github::pr_review_config(settings)
        .map_err(|e| invalid_setting(afkd_github::PR_REVIEW_TRIGGER_KIND, e))?;
    let client = Github::new(cfg.host.clone(), cfg.token.clone());
    let trigger =
        GithubPrReviewTrigger::new(Box::new(client), &cfg, &ctx.root, ctx.scratch_root.clone())
            .with_sink(Arc::clone(&ctx.sink))
            .with_report(ctx.report.clone());
    Ok(BuiltTrigger {
        trigger: Arc::new(trigger),
        prepares_scratch: true,
    })
}

/// Map a provider's [`SettingsError`] into the user-facing
/// [`ConfigError::InvalidSetting`], tagging it with the provider `kind`.
fn invalid_setting(kind: &str, err: SettingsError) -> ConfigError {
    ConfigError::InvalidSetting {
        kind: kind.to_string(),
        key: err.key,
        line: err.line,
        problem: err.problem,
    }
}

/// The agent shells the providers validate and the interpreter runs against:
/// every defined agent **plus** one **effective agent variant** per distinct
/// retuning call-site override (ADR-0007 §5.1), each with its `worker_kind`
/// defaulted.
///
/// An override is "sugar for an anonymous, pre-validated agent variant"
/// (ADR-0007 §5.1): so that a typo'd or unsupported override key is a load-time
/// configuration error — through the *same* provider validation as a named
/// agent — every `(agent, override)` combination written in the config is
/// resolved here to its effective variant ([`Agent::effective_variant`]) and
/// added to the list the worker router validates. The interpreter selects the
/// matching variant at run time by recomputing its name
/// ([`afkd_config::variant_name`]), so the worker task stays settings-free
/// (ADR-0006 §5).
///
/// An empty `worker_kind` becomes [`DEFAULT_WORKER_KIND`] here (on both the base
/// agents and the variants, which inherit the base kind), so the router routes
/// by a concrete kind and the core stores no vendor default.
fn resolved_agents(config: &Config) -> Vec<Agent> {
    let by_name: HashMap<&str, &Agent> =
        config.agents.iter().map(|a| (a.name.as_str(), a)).collect();

    // Start with every defined agent.
    let mut agents: Vec<Agent> = config.agents.clone();

    // Add one variant per distinct retuning call-site override, de-duplicated by
    // the variant's (content-derived) name so each is validated/registered once.
    let mut seen: std::collections::HashSet<String> =
        agents.iter().map(|a| a.name.clone()).collect();
    for (name, over) in retuning_calls(config) {
        let Some(base) = by_name.get(name.as_str()) else {
            // An unknown agent name is the interpreter's fault to report at run
            // time (as today); nothing to register here.
            continue;
        };
        let variant = base.effective_variant(&over);
        if seen.insert(variant.name.clone()) {
            agents.push(variant);
        }
    }

    for agent in &mut agents {
        if agent.worker_kind.is_empty() {
            agent.worker_kind = DEFAULT_WORKER_KIND.to_string();
        }
    }
    agents
}

/// Collect every **retuning** `run_agent` call in the config — its agent name and
/// override — across all service step bodies and all workflows (descending into
/// nested `repeat`/`if`/`in_worktree`/`in_sandbox`/`in_parallel` bodies).
/// Prompt-only calls are skipped: they do not vary the agent (they reuse its base
/// variant), so they need no separate registration ([`AgentOverride::retunes`]).
fn retuning_calls(config: &Config) -> Vec<(String, AgentOverride)> {
    let mut calls = Vec::new();
    for service in &config.services {
        collect_retuning(&service.on_trigger, &mut calls);
    }
    for workflow in &config.workflows {
        collect_retuning(&workflow.steps, &mut calls);
    }
    calls
}

/// Walk `steps` (and their nested bodies) appending every retuning `run_agent`
/// call to `out`.
fn collect_retuning(steps: &[Step], out: &mut Vec<(String, AgentOverride)>) {
    for step in steps {
        match step {
            Step::RunAgent { name, over } if over.retunes() => {
                out.push((name.clone(), over.clone()));
            }
            // A retuning call inside an `else` branch retunes just the same.
            Step::If {
                body, else_body, ..
            } => {
                collect_retuning(body, out);
                collect_retuning(else_body, out);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body } => {
                collect_retuning(body, out);
            }
            _ => {}
        }
    }
}

/// Build the worker router: group the agents by kind, validate+construct each
/// kind's provider, and dispatch by kind. An unknown kind is a configuration
/// error.
///
/// Returns the router **paired with the de-duplicated host requirements** every
/// routed provider declared (ADR-0014 §7): each factory yields its concrete
/// worker's standalone [`DeclaresHostNeeds`](afkd_engine::readiness::DeclaresHostNeeds)
/// declaration as data (the worker is shared by every service, so its requirements
/// are config-wide). Iterated in sorted-kind order for a deterministic probe
/// order; a provider with no host need contributes nothing.
fn build_worker_router(
    providers: &ProviderRegistry,
    agents: &[Agent],
    process_groups: &Arc<ChildProcessGroups>,
) -> Result<(Arc<dyn Worker + Send + Sync>, Vec<HostRequirement>), ConfigError> {
    let mut groups: BTreeMap<String, Vec<&Agent>> = BTreeMap::new();
    for agent in agents {
        groups
            .entry(agent.worker_kind.clone())
            .or_default()
            .push(agent);
    }
    let mut workers: HashMap<String, Box<dyn Worker + Send + Sync>> = HashMap::new();
    // `groups` is a BTreeMap, so this iterates kinds in sorted order — a stable,
    // deterministic probe order without the wiring naming any provider.
    let mut requirements: Vec<HostRequirement> = Vec::new();
    for (kind, group) in groups {
        let factory = providers
            .worker(&kind)
            .ok_or_else(|| ConfigError::UnknownKind {
                role: "worker".to_string(),
                suggestion: afkd_config::nearest_keyword(&kind, &providers.worker_kinds()),
                kind: kind.clone(),
                line: group.first().map(|a| a.line).unwrap_or(0),
            })?;
        let (worker, reqs) = factory(&group, process_groups)?;
        for req in reqs {
            if !requirements.contains(&req) {
                requirements.push(req);
            }
        }
        workers.insert(kind, worker);
    }
    Ok((Arc::new(WorkerRouter { workers }), requirements))
}

/// Assemble one [`SupervisedService`] per service in `config`, validating every
/// agent and trigger through its provider.
///
/// Each service's trigger is looked up by its generic `kind` and built from its
/// settings (an unknown kind ⇒ [`ConfigError::UnknownKind`]); its
/// [`ServiceRunner`] injects the shared worker router and the system adapters,
/// using the scratch policy the trigger provider declares.
fn build_services(
    config: &Config,
    process_groups: &Arc<ChildProcessGroups>,
    sink_for: Option<SinkFor>,
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
) -> Result<Vec<SupervisedService>, ConfigError> {
    let providers = ProviderRegistry::builtin();
    let agents = resolved_agents(config);
    // The router is shared by every service; its providers' host requirements are
    // therefore config-wide and stamped onto each built service node (ADR-0014 §7).
    let (router, worker_requirements) = build_worker_router(&providers, &agents, process_groups)?;

    // Load-time well-formedness of every defined sandbox policy (ADR-0011 §6),
    // HERMETICALLY (ADR-0010): `afkd_sandbox::validate` checks each policy's
    // intent keys offline — no spawn, no probe — so a malformed policy (unknown key
    // incl. the removed `enforcement`, bad `network`, non-string path) fails HERE
    // with a source line, not at first spawn. ADR-0015: a policy is no longer
    // attached per-service, so every *defined* sandbox is validated up front
    // (whether or not an `in_sandbox` step uses it), as one stack of attachments.
    // The name→policy registry, built ONCE here and reused for the whole-config
    // validate stack below *and* threaded into every `build_service` — so the
    // per-service walk resolves `in_sandbox` names against this shared registry
    // instead of rebuilding it per service (O(services × sandboxes) → built once).
    let registry = sandbox_registry(&config.sandboxes);
    let all_stack = SandboxStack(registry.iter().map(|(_, p)| p.clone()).collect());
    afkd_sandbox::validate(&all_stack).map_err(|err| ConfigError::InvalidSetting {
        kind: "sandbox".to_string(),
        key: "sandbox".to_string(),
        line: err.line(),
        problem: err.message().to_string(),
    })?;

    // The width the `[service-name]` console labels align to: the longest service
    // name across the whole config, computed once here so every per-service prefix
    // pads its closing bracket to the same column (message text starts in a fixed
    // column regardless of name length). A plain `usize` carried as data — no global
    // state in the engine.
    let name_width = config
        .services
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(0);

    // The real filesystem the per-service build reads skill manifests through
    // (ADR-0044): constructed once and shared, mirroring how the engine's resolution
    // takes a `&dyn FileSystem`. Read-only at build time — no staging, no mutation —
    // so the ADR-0010 hermeticity contract holds.
    let fs = afkd_system::RealFileSystem::new();
    let shared = ConfigWiring {
        providers: &providers,
        config,
        agents: &agents,
        router: &router,
        worker_requirements: &worker_requirements,
        registry: &registry,
        process_groups,
        fs: &fs,
        name_width,
        sink_for,
        reporter,
        // The one place the real system log clock is named (beside the trigger
        // providers' `SystemWallClock`): resolved once here, shared by every
        // service's stamping sink.
        stamp_clock: Arc::new(SystemLogClock::new()),
    };
    let mut services = Vec::with_capacity(config.services.len());
    for service in &config.services {
        services.push(build_service(&shared, service)?);
    }
    Ok(services)
}

/// The config-wide wiring `build_services` assembles **once** and every
/// per-service [`build_service`] call reads identically: the provider registry,
/// the whole config, the resolved agents, the shared worker router and its
/// config-wide host requirements, the prebuilt name→policy sandbox registry, and
/// the shared process-groups chokepoint. Grouped so the per-service builder takes
/// the shared context plus the one `service` it is building, rather than threading
/// each shared input as a separate argument.
struct ConfigWiring<'a> {
    providers: &'a ProviderRegistry,
    config: &'a Config,
    agents: &'a [Agent],
    router: &'a Arc<dyn Worker + Send + Sync>,
    worker_requirements: &'a [HostRequirement],
    registry: &'a [(String, SandboxPolicy)],
    process_groups: &'a Arc<ChildProcessGroups>,
    /// The real filesystem seam the per-service build reads skill manifests through
    /// (ADR-0044): each service resolves its agents' skills and folds their declared
    /// executables into its host requirements at build time, **read-only** (no
    /// staging, no mutation), so `doctor` sees them. Borrowed for the whole build,
    /// the same way the engine's resolution takes a `&dyn FileSystem`.
    fs: &'a dyn afkd_engine::filesystem::FileSystem,
    /// The column the per-service `[name]` console labels align to: the longest
    /// service name across the config, so each built service's [`LinePrefix`] pads
    /// to a common width.
    name_width: usize,
    /// The optional per-service log-sink factory (ADR-0027): `Some(f)` mints a
    /// capturing sink per service name (the interactive front-end's `ChannelLogSink`);
    /// `None` (headless `run`) leaves every service on the default console
    /// [`StdioSink`](afkd_engine::log::StdioSink). This chooses only the *inner*
    /// sink — both branches are then wrapped in the `yymmdd hh:mm:ss.sss`
    /// stamping decorator, so on either surface the service's console stream is
    /// timestamp-prefixed (the inner `StdioSink` bytes are unchanged; the emitted
    /// line is not). Borrowed for the duration of the build.
    sink_for: Option<SinkFor<'a>>,
    /// Binds the **same** `Arc<dyn Reporter>` the supervisor binds, so events land on the
    /// right card with no double-counting.
    reporter: Option<Arc<dyn afkd_engine::report::Reporter>>,
    /// The civil-time clock every service's log sink is stamped against (the
    /// `yymmdd hh:mm:ss.sss` log-timestamp feature). Built once at the composition
    /// root over the real [`SystemLogClock`] (system zone resolved once) and shared
    /// across services, so each per-service sink wraps the same cheap clock.
    stamp_clock: Arc<dyn afkd_engine::logclock::LogClock>,
}

/// The per-surface line prefix (ADR-0042): the **interactive** TUI path renders a
/// truly empty prefix (the `[service]` segment is dropped — the view is per-service and
/// its header carries the name), while the **headless** path keeps the aligned
/// `[service]` label padded to the config-wide `width`. A small pure seam so the
/// per-surface choice is unit-testable without exercising the whole `build_service`.
fn service_prefix(interactive: bool, name: &str, width: usize) -> LinePrefix {
    if interactive {
        LinePrefix::empty()
    } else {
        LinePrefix::aligned(name, width)
    }
}

/// Build one supervised service: look up + construct its trigger provider, then
/// wrap it in a [`ServiceRunner`] over the shared router.
fn build_service(
    shared: &ConfigWiring,
    service: &Service,
) -> Result<SupervisedService, ConfigError> {
    let ConfigWiring {
        providers,
        config,
        agents,
        router,
        worker_requirements,
        registry,
        process_groups,
        fs,
        name_width,
        sink_for,
        reporter,
        stamp_clock,
    } = shared;
    let kind = service.trigger.kind.clone();
    let factory = providers
        .trigger(&kind)
        .ok_or_else(|| ConfigError::UnknownKind {
            role: "trigger".to_string(),
            suggestion: afkd_config::nearest_keyword(&kind, &providers.trigger_kinds()),
            kind: kind.clone(),
            line: service.trigger.line,
        })?;
    // The service's log sink (ADR-0027), minted ONCE here so the same `Arc` reaches
    // every consumer: the trigger (its drive-path diagnostics, e.g. a failed watch
    // arm), the command runner, and the supervisor's init/cleanup fault path. The
    // interactive front-end's `sink_for` builds a capturing `ChannelLogSink`; headless
    // `run` (`None`) falls back to the default console `StdioSink`. Minting one sink —
    // not one per consumer — keeps a service's whole output (child stdout/stderr,
    // trigger faults, lifecycle faults) flowing into the one scrollback ring.
    // The per-surface divergence lives here (ADR-0042 §"Where the divergence lives"):
    //  - **Interactive** (`sink_for` is `Some`): the clock-aware `ChannelLogSink`
    //    captures each line already stamped with a structured `StampTime`; it is **not**
    //    wrapped in `StampingSink`, so no `yymmdd hh:mm:ss.sss` date string is baked onto
    //    the TUI path — the pure view renders a time-only stamp from the structured value.
    //  - **Headless** (`None`): the console `StdioSink` wrapped in the stamping decorator,
    //    byte-for-byte as before (the headless date + `[service]` label are unchanged).
    // `stamp_clock` is therefore consumed only on the headless branch.
    let interactive = sink_for.is_some();
    let sink: Arc<dyn afkd_engine::log::LogSink> = match sink_for {
        Some(make) => make(&service.name),
        None => Arc::new(afkd_engine::log::StampingSink::new(
            Arc::clone(stamp_clock),
            SupervisedService::stdio_sink(),
        )),
    };

    // The per-service report handle (ADR-0024), bound to the SAME observer Arc and
    // service name the supervisor binds for fire events — so a trigger's own non-fire
    // diagnostics land on the right card without double-counting fires. The no-op handle
    // headless (`reporter` is `None`), where the trigger's diagnostics stay on the
    // console via its default `StdioSink`.
    let report = match reporter {
        Some(r) => afkd_engine::report::ReportHandle::new(Arc::clone(r), &service.name),
        None => afkd_engine::report::ReportHandle::noop(),
    };

    let ctx = ServiceCtx {
        root: service.root.clone(),
        scratch_root: scratch_root(service),
        sink: Arc::clone(&sink),
        report,
    };
    let built = factory(&service.trigger.settings, &ctx, process_groups)?;

    // The named confinement policies the engine resolves `in_sandbox NAME` scopes
    // against (ADR-0015 §2) — the shared, prebuilt registry (one construction for
    // the whole config, threaded in by `build_services`): key-blind (each pairs a
    // name with its opaque policy tree). The runner hands it to the interpreter,
    // which pushes a named policy onto the run's confinement stack for an
    // `in_sandbox` body's dynamic extent. There is no per-service seed (ADR-0015 §3).

    // A config with no `in_sandbox` step declares no confinement requirement (no
    // probe); a config that uses one declares a sandbox readiness probe — without
    // naming any construct by kind. `doctor` walks the built graph reading this
    // field; the supervisor ignores it.
    let mut host_requirements: Vec<HostRequirement> = worker_requirements.to_vec();
    for stack in confinable_stacks(config, service, registry) {
        let req = HostRequirement::Confinable(stack);
        if !host_requirements.contains(&req) {
            host_requirements.push(req);
        }
    }

    // The skill-preparation config this service resolves/stages its agents' skills
    // with (ADR-0017 §4/§8): computed once here so it drives BOTH the build-time
    // skill-executable collection below and the runner's `with_skill_prep` (its final
    // use, below). Its search roots depend on `service.root`, which is why collection
    // lives per-service in `build_service` rather than hoisted config-wide.
    let skill_prep = skill_prep_for(service);

    // Fold each skill-declared executable into this service's host requirements
    // (ADR-0044): resolve every config agent's base skills through the SAME
    // `SkillPrep` the runner stages with, read each resolved skill's
    // `requires-executables` frontmatter, and add an `Executable` probe (verified
    // with `--version`) per program — DEDUPED BY PROGRAM, so the `python3` shared
    // across several skills collapses to one requirement. This is READ-ONLY: it
    // resolves and reads manifests, never links or stages, so `validate`/`doctor`
    // (which reach this via `build_services`) stay hermetic. `doctor` unions +
    // dedupes across every service, so attributing all agents' skill executables to
    // each service yields the correct config-wide verdict. A malformed manifest is a
    // hard load fault (strict-prop), mapped onto the config's own `InvalidSetting` so
    // it fails cleanly rather than silently mis-declaring.
    for agent in *agents {
        for resolved in skill_prep.resolve(&agent.skills, *fs) {
            let programs =
                afkd_engine::skills::declared_executables(&resolved.dir, *fs).map_err(|err| {
                    ConfigError::InvalidSetting {
                        kind: "skill".to_string(),
                        key: SKILL_REQUIRES_EXECUTABLES_KEY.to_string(),
                        line: 0,
                        problem: format!("{} ({})", err.problem(), err.dir().display()),
                    }
                })?;
            for program in programs {
                let already = host_requirements.iter().any(|r| {
                    matches!(r, HostRequirement::Executable { program: p, .. } if *p == program)
                });
                if !already {
                    host_requirements.push(HostRequirement::Executable {
                        program,
                        probe_args: vec![SKILL_PROBE_ARG.to_string()],
                    });
                }
            }
        }
    }

    // The service's line prefix. Headless keeps the `[name]` console label aligned to
    // the config-wide column so every service's message text starts in the same place;
    // the interactive TUI drops the `[service]` segment entirely (its view is already
    // per-service and the header carries the name, ADR-0042). The `[source]`/narration
    // tags survive either way — they are appended *after* this prefix.
    let prefix = service_prefix(interactive, &service.name, *name_width);

    // The per-fire captured-output payload for a `run_agent` worker (ADR-0027): the
    // SAME `Arc` sink minted above plus the service's rendered prefix bytes, so an
    // agent's child stdout/stderr streams into the very ring the `run_cmd` path uses,
    // byte-aligned. `Some` only in the interactive front-end (`sink_for` is `Some`
    // only under `run -i`); `None` headless ⇒ the worker drains its pipes as before.
    let captured_output = sink_for.as_ref().map(|_| afkd_engine::log::CapturedOutput {
        sink: Arc::clone(&sink),
        prefix: Arc::from(prefix.as_bytes()),
    });

    // The per-service NARRATION channel (the service-log overhaul) — the same `Arc`
    // sink plus the service's prefix, built **unconditionally** (both modes). Unlike
    // `captured_output` (interactive-only, so headless never echoes agent child
    // output), narration must appear on BOTH surfaces: the stamped sink is the console
    // `StdioSink` headless and the capturing `ChannelLogSink` interactive, so the
    // interpreter's tagged step lines reach the console under `afkd run` and the
    // scrollback under the TUI alike.
    let narration = afkd_engine::log::CapturedOutput {
        sink: Arc::clone(&sink),
        prefix: Arc::from(prefix.as_bytes()),
    };

    // The service's "program" (body + the registries its steps resolve names
    // against), grouped so the always-together values travel as one. The `env`
    // baseline rides along (ADR-0023).
    let def = ServiceDef {
        on_trigger: service.on_trigger.clone(),
        workflows: config.workflows.clone(),
        agents: agents.to_vec(),
        env: service.env.clone(),
    };

    let runner = if built.prepares_scratch {
        ServiceRunner::with_scratch_policy(
            Arc::clone(router),
            Arc::clone(process_groups),
            &service.root,
            def,
            ScratchPolicy::CallerPrepared,
            prefix,
        )
    } else {
        ServiceRunner::new(
            Arc::clone(router),
            Arc::clone(process_groups),
            &service.root,
            def,
            ServiceLabels {
                token_prefix: service.name.clone(),
                prefix,
            },
        )
    }
    .with_sandboxes(registry.to_vec())
    // Inject the skill-preparation config (ADR-0017 §4/§8 Revision §2): the search
    // roots + the providers' `kind → staging-subdir` declarations, the same way the
    // sandbox registry is injected. A config that names no skills is unaffected
    // (resolution finds nothing, stages nothing). Reuses the `skill_prep` built above
    // for the ADR-0044 executable collection — one construction, two consumers.
    .with_skill_prep(skill_prep);

    // The base context the supervisor's `init`/`cleanup` runs (ADR-0012 §2/§4)
    // derive from — built the SAME way the trigger's base is (the service root as
    // working dir, the service scratch root). The base is unsandboxed (ADR-0015 §3);
    // an `in_sandbox` scope inside a lifecycle body pushes its policy per the §2 rule.
    let lifecycle_base = RunContext::new(
        service.root.clone(),
        scratch_root(service),
        RunToken::new(format!("{}-lifecycle", service.name)),
    );

    // Route the command runner's prefixed `run_cmd` output through the SAME sink minted
    // above (ADR-0027). One sink per service (not one per consumer): the runner, the
    // supervisor fault path, and the trigger drive path all share this `Arc`, so a
    // service's whole output lands in one scrollback. Headless `run` shares the default
    // console `StdioSink`, but this `sink` is the stamping decorator wrapping it, so the
    // service's `run_cmd` output is timestamp-prefixed on both surfaces (only the inner
    // `StdioSink` bytes are unchanged).
    let runner = runner
        .with_sink(Arc::clone(&sink))
        // Stamp the per-fire captured-output payload so a `run_agent` worker streams
        // its child output into the same scrollback as `run_cmd` (ADR-0027). `None`
        // headless ⇒ no streaming, but the streamed lines that do flow share the same
        // timestamp-prefixed sink (only the inner `StdioSink` bytes are unchanged).
        .with_worker_capture(captured_output)
        // Stamp the per-service narration channel (the service-log overhaul), shared
        // with the worktree adapter, so the interpreter's tagged step start/result
        // lines and the real git-command lines ride the one stamped sink — on both
        // surfaces.
        .with_narration(Some(narration));

    Ok(SupervisedService {
        name: service.name.clone(),
        // ADR-0043: carry the validated boot-arming flag onto the recipe. Read only at
        // boot (`arm_all`); the reload recipe carries it too but it is not consulted on
        // reload.
        autostart: service.autostart,
        trigger: built.trigger,
        runner: Arc::new(runner),
        clock: Arc::new(SystemClock::new()),
        init: service.init.clone(),
        cleanup: service.cleanup.clone(),
        lifecycle_base,
        host_requirements,
        sink,
    })
}

/// The per-service scratch root (the per-run/per-attempt subdir is created
/// beneath it): `<tmp>/afkd/<service>`.
fn scratch_root(service: &Service) -> std::path::PathBuf {
    std::env::temp_dir().join("afkd").join(&service.name)
}

/// Assemble the skill-preparation config the engine resolves/stages/grants an
/// agent's skills with (ADR-0017 §4/§8, Revision §2): the **search roots** (in
/// precedence order) and the **`kind → staging-subdir` map** declared by each worker
/// provider, injected into the interpreter the same way the sandbox registry is.
///
/// The two roots are the ADR-0017 §5 spellings behind the call-site constants
/// ([`PROJECT_SKILLS_SUBDIR`], [`SKILLS_SUBDIR_LEAF`]), resolved per service, in
/// precedence order (a project-local skill of the same name shadows the user's):
/// 1. `<service root>/.afkd/skills` — a project-local dir afkd *searches* (not
///    afkd-owned committed content — ADR-0019 §4).
/// 2. `<home>/.afkd/skills` — the user's machine-local skills, where `<home>` is
///    the [`home_dir`] anchor (`$AFKD_HOME` if set, else `$HOME`; ADR-0020 §9), now
///    afkd-populated by the first-run bootstrap (ADR-0020 §3); the bundled skills
///    reach the user here. Omitted if no home anchor is set, so resolution stays
///    well-defined.
///
/// The staging-subdir map reads each provider's standalone declaration (the
/// ADR-0014 pattern): the claude provider declares a scratch-relative plugin dir
/// ([`afkd_claude::skill_staging_subdir`]); a worker kind with no skills concept
/// declares nothing, so its agents' skill staging is a no-op. The app is the one
/// place that names a vendor declaration, exactly as it is the one place that names
/// a vendor provider. The engine stages each resolved skill flat under
/// `<scratch>/<staging-subdir>/skills/<flat>` — never under `working_dir` or
/// `.claude/` (ADR-0019 §2/§5).
fn skill_prep_for(service: &Service) -> afkd_engine::skills::SkillPrep {
    let mut roots: Vec<PathBuf> = vec![service.root.join(PROJECT_SKILLS_SUBDIR)];
    if let Some(home) = home_dir() {
        roots.push(home.join(AFKD_HOME_SUBDIR).join(SKILLS_SUBDIR_LEAF));
    }
    let mut staging_subdirs: HashMap<String, PathBuf> = HashMap::new();
    // The vendor providers' skill-staging declarations (ADR-0017 Revision §2): the
    // claude provider declares its scratch-relative plugin subdir; a kind that
    // declares none is simply absent.
    staging_subdirs.insert(
        afkd_claude::WORKER_KIND.to_string(),
        afkd_claude::skill_staging_subdir().to_path_buf(),
    );
    afkd_engine::skills::SkillPrep::new(roots, staging_subdirs)
}

/// The afkd home anchor (search root 2's base, ADR-0017 §5; the bootstrap +
/// default-config root, ADR-0020 §2/§3/§9) — the single place any home/`.afkd`
/// resolution reads the environment.
///
/// Precedence (ADR-0020 §9): `$AFKD_HOME` when set and non-empty (the explicit
/// override — it wins, so a `$HOME`-less deploy can name its own home), else `$HOME`
/// when set and non-empty, else `None`. An **empty or whitespace-only** value of
/// *either* var counts as **unset** (so a stray empty `$HOME` no longer drops a
/// `.afkd/` tree into the CWD). Plain `$HOME`-style, no XDG vocabulary (owner
/// instruction). `None` (neither anchor set) makes the user search root omitted and
/// the bootstrap/default-config a hard `HomeUnset` fault.
fn home_dir() -> Option<PathBuf> {
    fn non_empty(var: &str) -> Option<PathBuf> {
        std::env::var_os(var)
            .filter(|v| !v.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
    }
    non_empty("AFKD_HOME").or_else(|| non_empty("HOME"))
}

/// Assemble the **name → opaque policy** registry the engine resolves an
/// `in_sandbox NAME` scope against (ADR-0015 §2) — **key-blind**: each entry pairs
/// a top-level `sandbox` name with its policy tree moved whole into an opaque
/// [`SandboxPolicy`]. The app reads **no** intent key; the `afkd-sandbox`
/// algebra interprets the keys when the chokepoint composes the stack (ADR-0011
/// §6). The registry holds every *defined* sandbox; an unused one is simply never
/// looked up at run time.
pub(crate) fn sandbox_registry(sandboxes: &[Sandbox]) -> Vec<(String, SandboxPolicy)> {
    sandboxes
        .iter()
        .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
        .collect()
}

/// The distinct confinement [`SandboxStack`]s a `service` **actually applies** via
/// `in_sandbox` scopes in its reachable bodies (ADR-0015 §2), each as a
/// single-element stack the platform backend must be able to confine on this host
/// (ADR-0014 §7). This is the doctor-only readiness gathering: it walks the
/// constructed graph — the service's `init`/`on_trigger`/`cleanup` plus every
/// `workflow` reachable through `run_workflow` — for `in_sandbox NAME` steps,
/// resolves each named policy through `registry`, and yields one stack per
/// distinct policy used.
///
/// A service with no `in_sandbox` anywhere yields **nothing** (no probe); one that
/// uses `in_sandbox` yields a sandbox readiness probe. No construct is named by
/// kind: the walk dispatches on `Step` shape, exactly as the break-in-parallel and
/// retuning walks do. Each named policy resolves through the *opaque* registry — no
/// intent key is read here (that is the `afkd-sandbox` algebra's job, ADR-0011
/// §6); the system-side probe asks the backend for a dry-run.
fn confinable_stacks(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> Vec<SandboxStack> {
    let mut names: Vec<String> = Vec::new();
    let mut seen_workflows: Vec<&str> = Vec::new();
    for body in [&service.init, &service.on_trigger, &service.cleanup] {
        collect_in_sandbox_names(body, config, &mut names, &mut seen_workflows);
    }
    names
        .into_iter()
        .filter_map(|name| {
            registry
                .iter()
                .find(|(n, _)| n == &name)
                .map(|(_, policy)| SandboxStack(vec![policy.clone()]))
        })
        .collect()
}

/// Whether a `service` **applies** any sandbox — i.e. its reachable bodies use an
/// `in_sandbox` scope referencing a defined policy (ADR-0015 §2). The run-time
/// confiner selection (fail-closed) and the doctor gathering share this one
/// key-blind reachability fact, so a service is "sandboxed" by the same definition
/// in both. `registry`-resolved names are filtered, so an `in_sandbox` to an
/// undefined name (already a load-time fault) does not count here.
///
/// Takes the **prebuilt** name→policy registry so the caller computes it **once**
/// (via [`sandbox_registry`]) and reuses it across every service, rather than
/// rebuilding it per service — `select_confiner` walks all services, so building
/// the registry inside this per-service call would be O(services × sandboxes)
/// registry constructions for no behavioral difference.
pub(crate) fn uses_in_sandbox(
    config: &Config,
    service: &Service,
    registry: &[(String, SandboxPolicy)],
) -> bool {
    !confinable_stacks(config, service, registry).is_empty()
}

/// Walk `steps` (and every nested body, plus `run_workflow` targets) appending the
/// distinct `in_sandbox` names used. `seen_workflows` guards against a
/// `run_workflow` reference cycle so the walk terminates.
fn collect_in_sandbox_names<'a>(
    steps: &'a [Step],
    config: &'a Config,
    names: &mut Vec<String>,
    seen_workflows: &mut Vec<&'a str>,
) {
    for step in steps {
        match step {
            Step::InSandbox { name, body } => {
                if !names.contains(name) {
                    names.push(name.clone());
                }
                collect_in_sandbox_names(body, config, names, seen_workflows);
            }
            // `if` has two bodies: an `in_sandbox` inside an `else` branch counts too.
            Step::If {
                body, else_body, ..
            } => {
                collect_in_sandbox_names(body, config, names, seen_workflows);
                collect_in_sandbox_names(else_body, config, names, seen_workflows);
            }
            Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InParallel { body } => {
                collect_in_sandbox_names(body, config, names, seen_workflows);
            }
            // `in_env` is a body-bearing wrapper too: an `in_sandbox` nested inside
            // an `in_env` must still be reached (ADR-0023).
            Step::InEnv { body, .. } => {
                collect_in_sandbox_names(body, config, names, seen_workflows);
            }
            // Descend into a `run_workflow` target once (the `seen` guard breaks a
            // reference cycle so the walk terminates).
            Step::RunWorkflow { name } if !seen_workflows.contains(&name.as_str()) => {
                seen_workflows.push(name);
                if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                    collect_in_sandbox_names(&wf.steps, config, names, seen_workflows);
                }
            }
            _ => {}
        }
    }
}

/// The exit intent of a completed invocation, mapped by the binary to a process
/// exit code (ADR-0003). Kept here so exit policy is unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A mode ran and succeeded (version/help printed, or run wound down cleanly).
    Success,
    /// A mode ran but failed, config could not load, or an unexpected error
    /// reached the top boundary.
    Failure,
    /// No mode was named (usage shown), or unrecognized words were given.
    Usage,
    /// `doctor` ran on a valid config but the host is **not ready** (≥1 readiness
    /// probe failed or was indeterminate, ADR-0014 §6/§8) — exit 3, distinct from
    /// a config fault (exit 1): the config is fine, the box is not provisioned.
    NotReady,
    /// A second keyboard interrupt forced an immediate quit during run mode.
    Interrupted,
}

impl Outcome {
    /// The numeric process exit code this outcome maps to.
    pub fn exit_code(self) -> u8 {
        match self {
            Outcome::Success => 0,
            Outcome::Failure => 1,
            Outcome::Usage => 2,
            // Config valid but host not ready (ADR-0014 §8) — deliberately distinct
            // from 1 (config invalid) so automation routes the two to their owners.
            Outcome::NotReady => 3,
            Outcome::Interrupted => 130,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use afkd_config::MemoryLoader;

    /// ADR-0042: the interactive surface drops the `[service]` segment (an empty
    /// prefix, so the `[source]`/tag that follows starts at column 0), while the headless
    /// surface keeps the aligned `[service]` label padded to the config-wide width. The
    /// named seam that makes the per-surface choice provable without the whole builder.
    #[test]
    fn service_prefix_diverges_by_surface() {
        assert_eq!(service_prefix(true, "svc", 8).as_bytes(), b"");
        // width 8 − name 3 = 5 pad spaces, plus the one field separator = 6 trailing.
        assert_eq!(service_prefix(false, "svc", 8).as_bytes(), b"[svc]      ");
    }

    /// One shipped example config and the contract it must honour. Keep in
    /// lockstep with the files under `examples/` — `every_shipped_example_config_is_a_tested_contract`
    /// asserts the directory and this table name the same set, so a newly shipped
    /// `.conf` that is not listed here fails the build (the data-driven
    /// guarantee). The trigger kinds are read verbatim from each file's
    /// `trigger <kind>` token, the same word the model stores (`*_KIND` above).
    struct ExpectedConfig {
        /// Path relative to the `examples/` root (e.g. `"afkd.conf"`,
        /// `"gallery/02-interval-job.conf"`).
        file: &'static str,
        disposition: Disposition,
    }

    /// What a shipped `.conf` is, and so which assertions apply to it.
    enum Disposition {
        /// Declares ≥1 service: the expected trigger kind of each service, in
        /// declaration order (the load-bearing per-service assertion).
        Standalone(&'static [&'static str]),
        /// No service; designed to be `include`d. Asserted to load and to be
        /// spliced into its including config.
        Fragment {
            /// The standalone config (relative to the examples root) that
            /// `include`s this fragment and into which it must splice.
            included_by: &'static str,
        },
    }

    /// Every config shipped under `examples/`, with the contract it must honour.
    /// This is the single source of truth for *what we ship and expect*; the
    /// directory walk in the test is checked against it, so an added or removed
    /// file is caught. The ADR rationale once carried by the per-file example
    /// tests now lives here:
    /// - `afkd.conf` (`include`s `agents.conf`) is the canonical service set
    ///   spanning every trigger kind (ADR-0006 Q-2: braced lifecycle form).
    /// - `gallery/08-service-lifecycle.conf` exercises the migrated
    ///   `delete_file "…" { force true }` idiom and an `if`-guarded `init`
    ///   (ADR-0033 §6).
    /// - `gallery/11-gitea-workflow.conf` pairs a `gitea` issue trigger with the
    ///   bundled `gitea` write-back skill (ADR-0031).
    /// - `gallery/17-github-workflow.conf` is the GitHub counterpart, pairing a
    ///   `github` issue + `github_pr_review` trigger with the bundled `github`
    ///   write-back skill (ADR-0041).
    /// - `gallery/18-gitlab-workflow.conf` is the GitLab counterpart, pairing a
    ///   `gitlab` issue + `gitlab_mr_review` trigger with the bundled `gitlab`
    ///   write-back skill (ADR-0041).
    const SHIPPED_EXAMPLES: &[ExpectedConfig] = &[
        ExpectedConfig {
            file: "afkd.conf",
            disposition: Disposition::Standalone(&[
                "trello", "interval", "daily", "hourly", "watch",
            ]),
        },
        ExpectedConfig {
            file: "agents.conf",
            disposition: Disposition::Fragment {
                included_by: "afkd.conf",
            },
        },
        ExpectedConfig {
            file: "gallery/01-trello-workflow.conf",
            disposition: Disposition::Standalone(&["trello"]),
        },
        ExpectedConfig {
            file: "gallery/02-interval-job.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/03-daily-schedule.conf",
            disposition: Disposition::Standalone(&["daily"]),
        },
        ExpectedConfig {
            file: "gallery/04-hourly-window.conf",
            disposition: Disposition::Standalone(&["hourly"]),
        },
        ExpectedConfig {
            file: "gallery/05-watch-rebuild.conf",
            disposition: Disposition::Standalone(&["watch"]),
        },
        ExpectedConfig {
            file: "gallery/06-sandbox.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/07-worktree.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/08-service-lifecycle.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/09-named-agent-override.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/10-shared-workflow.conf",
            disposition: Disposition::Standalone(&["daily", "watch"]),
        },
        ExpectedConfig {
            file: "gallery/11-gitea-workflow.conf",
            disposition: Disposition::Standalone(&["gitea", "gitea_pr_review"]),
        },
        ExpectedConfig {
            file: "gallery/12-include.conf",
            disposition: Disposition::Standalone(&["daily"]),
        },
        ExpectedConfig {
            file: "gallery/shared-agents.conf",
            disposition: Disposition::Fragment {
                included_by: "gallery/12-include.conf",
            },
        },
        ExpectedConfig {
            file: "gallery/13-environment.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/14-parallel.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/15-background-service.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/16-control-flow.conf",
            disposition: Disposition::Standalone(&["interval"]),
        },
        ExpectedConfig {
            file: "gallery/17-github-workflow.conf",
            disposition: Disposition::Standalone(&["github", "github_pr_review"]),
        },
        ExpectedConfig {
            file: "gallery/18-gitlab-workflow.conf",
            disposition: Disposition::Standalone(&["gitlab", "gitlab_mr_review"]),
        },
    ];

    /// The `examples/` root, anchored at the crate so the walk is hermetic — the
    /// same anchor the example tests have always used.
    const EXAMPLES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

    /// Collect every `.conf` under `examples/` and `examples/gallery/` as paths
    /// relative to the examples root (e.g. `"afkd.conf"`,
    /// `"gallery/02-interval-job.conf"`). Two explicit dirs, not a deep recursive
    /// walker: the gallery is the only subdir today, and a new subdir is itself a
    /// structural change worth a deliberate test edit. Non-`.conf` files (today
    /// `README.md`) are filtered out by extension, so they are never treated as
    /// configs.
    fn discover_shipped_configs() -> std::collections::BTreeSet<String> {
        fn conf_files(dir: &Path, prefix: &str, out: &mut std::collections::BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).expect("examples dir is readable") {
                let path = entry.expect("dir entry").path();
                if path.extension().and_then(|e| e.to_str()) == Some("conf") {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .expect("utf-8 name");
                    out.insert(format!("{prefix}{name}"));
                }
            }
        }
        let root = Path::new(EXAMPLES_ROOT);
        let mut found = std::collections::BTreeSet::new();
        conf_files(root, "", &mut found);
        conf_files(&root.join("gallery"), "gallery/", &mut found);
        found
    }

    /// Count the leaf **action** steps reachable from `steps` for one fire:
    /// descend every nested body (`repeat`/`if`/`in_worktree`/`in_env`/
    /// `in_parallel`/`in_sandbox`) and follow each `run_workflow` target once
    /// (guarded by `seen_workflows`, so a workflow cycle terminates), tallying
    /// every action leaf — `run_agent`/`run_workflow`/`run_cmd`/`file_exists`/
    /// `delete_file`/`delete_dir`/`create_dir`/`sleep`/`break`. Mirrors
    /// [`collect_reachable_refs`]' shape; the contract test asserts this is `> 0`
    /// for every shipped service, making "non-empty reachable step set" an
    /// explicit, structural guarantee rather than an incidental one. The
    /// exhaustive `match` (no `_` arm) makes a newly added `Step` variant a
    /// compile error here, so the walk cannot silently miss a new step shape.
    fn count_reachable_action_steps<'a>(
        steps: &'a [Step],
        config: &'a Config,
        seen_workflows: &mut Vec<&'a str>,
    ) -> usize {
        let mut count = 0;
        for step in steps {
            match step {
                Step::RunAgent { .. }
                | Step::RunCmd { .. }
                | Step::FileExists { .. }
                | Step::DeleteFile { .. }
                | Step::DeleteDir { .. }
                | Step::CreateDir { .. }
                | Step::Sleep { .. }
                | Step::Break { .. }
                // `fail` is a terminal action leaf: a service whose only reachable
                // step is a `fail` still has a non-empty action set (ADR-0039).
                | Step::Fail { .. } => count += 1,
                Step::RunWorkflow { name } => {
                    count += 1;
                    if !seen_workflows.contains(&name.as_str()) {
                        seen_workflows.push(name);
                        if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                            count +=
                                count_reachable_action_steps(&wf.steps, config, seen_workflows);
                        }
                    }
                }
                Step::If {
                    body, else_body, ..
                } => {
                    count += count_reachable_action_steps(body, config, seen_workflows);
                    count += count_reachable_action_steps(else_body, config, seen_workflows);
                }
                Step::InSandbox { body, .. }
                | Step::Repeat { body, .. }
                | Step::InWorktree { body, .. }
                | Step::InEnv { body, .. }
                | Step::InParallel { body } => {
                    count += count_reachable_action_steps(body, config, seen_workflows);
                }
            }
        }
        count
    }

    #[test]
    fn every_shipped_example_config_is_a_tested_contract() {
        // One authoritative, data-driven guard over EVERY config we ship under
        // `examples/`. It subsumes the former per-file example/gallery validation
        // tests (afkd.conf, the lifecycle gallery, the gitea gallery) by asserting
        // a strict superset for those files — load + validate + per-service trigger
        // kind — without leaving duplicated, drifting assertions. Hermetic: it only
        // reads in-repo files via CARGO_MANIFEST_DIR and constructs/drops config
        // models; `load`/`validate` do no network, no spawn, no `~/.afkd`, no
        // filesystem mutation.

        // (1) Total coverage: the directory and the manifest must name the SAME
        // set of `.conf` files. A new config slipped in untested, or a renamed /
        // deleted one, fails here with the symmetric difference — the documented
        // data-driven mechanism, and the reason adding an example costs one
        // manifest line.
        let on_disk = discover_shipped_configs();
        let in_manifest: std::collections::BTreeSet<String> = SHIPPED_EXAMPLES
            .iter()
            .map(|e| e.file.to_string())
            .collect();
        let unlisted: Vec<&String> = on_disk.difference(&in_manifest).collect();
        let missing: Vec<&String> = in_manifest.difference(&on_disk).collect();
        assert!(
            unlisted.is_empty() && missing.is_empty(),
            "examples/ and SHIPPED_EXAMPLES disagree.\n  \
             on disk but not in the manifest (a new config slipped in untested): {unlisted:?}\n  \
             in the manifest but not on disk (a renamed/deleted config): {missing:?}"
        );

        // (2) Per-file contract, dispatched on disposition.
        for entry in SHIPPED_EXAMPLES {
            let path = format!("{EXAMPLES_ROOT}/{}", entry.file);
            match &entry.disposition {
                Disposition::Standalone(expected_kinds) => {
                    // (2a) Loads + validates through the binary's load → build_services
                    // path (minus the supervisor). `validate` Ok IS the no-dangling-
                    // reference guarantee — undefined run_workflow/run_agent/in_sandbox
                    // names are rejected at load time.
                    let config =
                        load(&path).unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.file));
                    validate(&path).unwrap_or_else(|e| panic!("{} validates: {e:?}", entry.file));

                    // (2b) Trigger kind per service, in declaration order. An
                    // `interval` silently parsed as `watch`, or a dropped/extra
                    // service, fails here.
                    let kinds: Vec<String> =
                        service_plan(&config).map(|d| d.trigger_kind).collect();
                    assert_eq!(
                        kinds, *expected_kinds,
                        "{} trigger kinds differ",
                        entry.file
                    );

                    // (2c) Non-empty reachable per-fire step set for every service.
                    // The "no dangling references" half is carried by (2a); this is
                    // the "non-empty" half.
                    for service in &config.services {
                        let mut seen = Vec::new();
                        let reachable =
                            count_reachable_action_steps(&service.on_trigger, &config, &mut seen);
                        assert!(
                            reachable > 0,
                            "{} service `{}` has an empty reachable step set",
                            entry.file,
                            service.name
                        );
                    }
                }
                Disposition::Fragment { included_by } => {
                    // Loads / parses.
                    let frag =
                        load(&path).unwrap_or_else(|e| panic!("{} parses: {e:?}", entry.file));
                    // Is genuinely a fragment — confirms the classification rather
                    // than trusting the manifest label, and documents why the
                    // standalone per-service assertions are skipped.
                    assert!(
                        frag.services.is_empty(),
                        "{} is labelled a fragment but declares services",
                        entry.file
                    );
                    // Reachable via its including config: `include`ing it actually
                    // splices the fragment in (the includer's full validation is
                    // covered by its own standalone arm). Read the agent names from
                    // the fragment itself, so nothing is hardcoded.
                    let includer_path = format!("{EXAMPLES_ROOT}/{included_by}");
                    let includer = load(&includer_path)
                        .unwrap_or_else(|e| panic!("{included_by} parses: {e:?}"));
                    for agent in &frag.agents {
                        assert!(
                            includer.agents.iter().any(|a| a.name == agent.name),
                            "{included_by} does not include fragment agent `{}` from {}",
                            agent.name,
                            entry.file
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn default_config_template_parses_and_validates() {
        // The embedded `assets/default-config.conf` is the commented template
        // afkd seeds into ~/.afkd/afkd.conf on first run (ADR-0020 §5). Its
        // one ACTIVE service is the harmless `welcome` echo; the rest is a
        // commented walkthrough. This guard proves the active config parses AND
        // validates structurally through the SAME load + build_services path the
        // binary wires at `run` (mirroring the shipped-example guards above).
        // Hermetic: no network, no spawn. If the DSL ever changes, this keeps the
        // template honest.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/default-config.conf");
        let config = load(path).expect("the embedded config template parses");
        let process_groups = ChildProcessGroups::new();
        build_services(&config, &process_groups, None, None)
            .expect("the embedded config template constructs");
        validate(path).expect("the embedded config template validates through the public wrapper");
    }

    #[test]
    fn default_config_template_runs_only_the_welcome_service() {
        // Friendly-first-run invariant (the whole point of the reshaped template):
        // a fresh `afkd run` must do ONLY the harmless `welcome` echo — every
        // realistic example is commented out, so it cannot run by default and
        // produce the old placeholder failures (mkdir/watch-arm/rm). Enumerate the
        // ACTIVE services via the same load + build_services path `run` uses and
        // assert it is exactly one service named `welcome`.
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/default-config.conf");
        let config = load(path).expect("the embedded config template parses");
        let names: Vec<&str> = config.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["welcome"],
            "the active config must run exactly the welcome service, got {names:?}"
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(&config, &process_groups, None, None)
            .expect("the welcome service constructs");
        assert_eq!(
            services.len(),
            1,
            "exactly one supervised service builds from the active config"
        );
    }

    #[test]
    fn default_config_template_has_no_replace_me_in_active_config() {
        // Locks in "the active config needs zero edits": every REPLACE_ME / placeholder
        // spelling must live ONLY on a commented line, never in active config. Read the
        // embedded asset and assert no non-comment (trimmed start not `#`) line contains
        // `REPLACE_ME`.
        const TEMPLATE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/default-config.conf"
        ));
        for (i, line) in TEMPLATE.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            assert!(
                !line.contains("REPLACE_ME"),
                "active (non-comment) line {} contains REPLACE_ME: {line:?}",
                i + 1
            );
        }
    }

    #[test]
    fn default_config_template_has_no_em_dash() {
        // The scaffolded template is written to the user's disk at bootstrap, so its
        // prose (comments + the active `welcome` echo) is text afkd emits. Lock in the
        // UI-string sweep: no U+2014 anywhere in the embedded template.
        assert!(
            !CONFIG_TEMPLATE.contains('\u{2014}'),
            "the scaffolded config template must use plain hyphens, not em dashes"
        );
    }

    #[test]
    fn validate_rejects_an_unknown_trigger_kind() {
        // Wire-time (not just load-time): an unknown trigger kind is caught by
        // `build_services`, exactly what `run` would catch at start-up.
        let dir = std::env::temp_dir().join(format!("afkd-validate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad-trigger.conf");
        std::fs::write(&path, "service s { trigger bogus { } }").expect("write config");
        let err = validate(&path).expect_err("an unknown trigger kind must fail validation");
        assert!(
            matches!(err, ConfigError::UnknownKind { ref role, .. } if role == "trigger"),
            "{err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_rejects_a_missing_trigger_at_load() {
        // Load-time layer: a service with no trigger fails in `afkd-config`'s
        // `validate`, before construction — `validate` surfaces it the same way.
        let dir = std::env::temp_dir().join(format!("afkd-validate-mt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("no-trigger.conf");
        std::fs::write(&path, r#"service s { on_trigger { run_cmd "true" } }"#)
            .expect("write config");
        let err = validate(&path).expect_err("a service with no trigger must fail validation");
        assert!(
            matches!(err, ConfigError::ServiceWithoutTrigger { ref name, .. } if name == "s"),
            "expected a load-time ServiceWithoutTrigger fault, got {err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn validate_rejects_a_bad_sandbox_key() {
        // Wire-time hermetic sandbox check: a malformed sandbox policy (the
        // removed `enforcement` key) fails in `build_services` with no spawn.
        let dir = std::env::temp_dir().join(format!("afkd-validate-sb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad-sandbox.conf");
        std::fs::write(
            &path,
            r#"
            sandbox bad { network none; enforcement required }
            service s {
              root "/repo"
              trigger interval { }
              on_trigger { in_sandbox bad { run_cmd "true" } }
            }
            "#,
        )
        .expect("write config");
        let err = validate(&path).expect_err("a bad sandbox key must fail validation");
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "sandbox"),
            "{err:?}"
        );
        let _ = std::fs::remove_file(&path);
    }

    fn load_src(src: &str) -> Config {
        let loader = MemoryLoader::new().with("afkd.conf", src);
        ConfigLoader::builder()
            .loader(loader)
            .root("afkd.conf")
            .load()
            .unwrap()
    }

    #[test]
    fn service_plan_describes_each_service() {
        let cfg = load_src(
            r#"
            service work {
              root "/repo"
              trigger trello { board "https://trello.com/b/X/y" }
              on_trigger { run_cmd "a" run_cmd "b" }
            }
            service tick {
              trigger interval { every 5s }
            }
            "#,
        );
        let plan: Vec<_> = service_plan(&cfg).collect();
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].name, "work");
        assert_eq!(plan[0].trigger_kind, "trello");
        assert_eq!(plan[0].working_location, PathBuf::from("/repo"));
        assert_eq!(plan[1].trigger_kind, "interval");
    }

    #[test]
    fn run_with_no_service_refuses() {
        let cfg = load_src(r#"workflow w { run_cmd "true" }"#);
        assert_eq!(plan_run(&cfg), RunPlan::NoService);
    }

    #[test]
    fn run_with_services_describes_them() {
        let cfg = load_src(r#"service s { trigger interval { } }"#);
        match plan_run(&cfg) {
            RunPlan::Describe(lines) => assert_eq!(lines.len(), 1),
            other => panic!("expected describe, got {other:?}"),
        }
    }

    #[test]
    fn outcome_exit_codes() {
        assert_eq!(Outcome::Success.exit_code(), 0);
        assert_eq!(Outcome::Failure.exit_code(), 1);
        assert_eq!(Outcome::Usage.exit_code(), 2);
        assert_eq!(Outcome::NotReady.exit_code(), 3);
        assert_eq!(Outcome::Interrupted.exit_code(), 130);
    }

    #[test]
    fn shutdown_intent_maps_to_outcome() {
        assert_eq!(outcome_of(Shutdown::Graceful), Outcome::Success);
        assert_eq!(outcome_of(Shutdown::Forced), Outcome::Interrupted);
    }

    #[test]
    fn build_services_drives_both_interval_and_trello() {
        let cfg = load_src(
            r#"
            service tick { trigger interval { every 5s } on_trigger { run_cmd "true" } }
            service board {
              root "/repo"
              trigger trello {
                board "https://trello.com/b/X/y"
                on_start { move_to "In Progress" }
              }
              on_trigger { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(&cfg, &process_groups, None, None).expect("valid providers");
        // Both kinds are now wired through the same process-groups + supervisor seam.
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "tick");
        assert_eq!(services[1].name, "board");
    }

    #[test]
    fn build_services_drives_both_gitea_kinds() {
        // A config naming each Gitea kind validates and builds a service, the same
        // way interval/trello do — proving both factories are registered and wired
        // through the shared process-groups + supervisor seam (ADR-0031 AC#8).
        let cfg = load_src(
            r#"
            service issues {
              root "/repo"
              trigger gitea {
                base_url "https://gitea.example.com"
                repo "acme/widgets"
                token "PAT"
                source_label "afkd/ready"
                on_start { assign_me; label_add "afkd/claimed" }
                on_finish { close }
              }
              on_trigger { run_cmd "a" }
            }
            service reviews {
              root "/repo"
              trigger gitea_pr_review {
                base_url "https://gitea.example.com"
                repo "acme/widgets"
                token "PAT"
                author_me
                on_fail { label_remove "afkd/claimed"; unassign }
              }
              on_trigger { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(&cfg, &process_groups, None, None).expect("valid providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "issues");
        assert_eq!(services[1].name, "reviews");
    }

    #[test]
    fn unknown_gitea_setting_is_invalid_setting_tagged_with_the_kind() {
        // A bad setting under each Gitea kind is a load-time InvalidSetting tagged
        // with that kind — the same provider-validation path interval/trello take.
        let issue = load_src(
            r#"service s { root "/r" trigger gitea { repo "a/b" bogus "x" } on_trigger { run_cmd "t" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&issue, &process_groups, None, None) else {
            panic!("expected a bad gitea setting to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitea"),
            "got {err:?}"
        );
        // `source_label` is an issue-only key: under the PR-review kind it is an
        // unknown setting, tagged with that kind.
        let pr = load_src(
            r#"service s { root "/r" trigger gitea_pr_review { repo "a/b" source_label "x" } on_trigger { run_cmd "t" } }"#,
        );
        let Err(err) = build_services(&pr, &process_groups, None, None) else {
            panic!("expected source_label to be rejected under gitea_pr_review");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitea_pr_review"),
            "got {err:?}"
        );
    }

    #[test]
    fn both_gitea_kinds_are_registered_trigger_kinds() {
        // Both kinds appear in the registry's candidate set (so the "did you mean…?"
        // hint and kind resolution see them).
        let kinds = ProviderRegistry::builtin().trigger_kinds();
        assert!(kinds.contains(&"gitea"), "gitea kind registered: {kinds:?}");
        assert!(
            kinds.contains(&"gitea_pr_review"),
            "gitea_pr_review kind registered: {kinds:?}"
        );
    }

    #[test]
    fn the_four_new_kinds_are_registered_trigger_kinds() {
        // The two GitLab + two GitHub kinds all appear in the registry's candidate
        // set (ADR-0041), alongside gitea's (parallel to the gitea assertion above).
        let kinds = ProviderRegistry::builtin().trigger_kinds();
        for kind in ["gitlab", "gitlab_mr_review", "github", "github_pr_review"] {
            assert!(kinds.contains(&kind), "{kind} kind registered: {kinds:?}");
        }
    }

    #[test]
    fn build_services_drives_the_gitlab_kinds() {
        // A config naming each GitLab kind validates and builds a service, proving
        // both factories are registered and wired through the shared seam (ADR-0041).
        let cfg = load_src(
            r#"
            service issues {
              root "/repo"
              trigger gitlab {
                base_url "https://gitlab.example.com"
                project "group/widgets"
                token "PAT"
                source_label "afkd::ready"
                on_start { assign_me; label_add "afkd::claimed" }
                on_finish { close }
              }
              on_trigger { run_cmd "a" }
            }
            service reviews {
              root "/repo"
              trigger gitlab_mr_review {
                base_url "https://gitlab.example.com"
                project "group/widgets"
                token "PAT"
                author_me
                on_fail { label_remove "afkd::claimed"; unassign }
              }
              on_trigger { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(&cfg, &process_groups, None, None).expect("valid providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "issues");
        assert_eq!(services[1].name, "reviews");
    }

    #[test]
    fn build_services_drives_the_github_kinds() {
        // A config naming each GitHub kind validates and builds a service (ADR-0041).
        let cfg = load_src(
            r#"
            service issues {
              root "/repo"
              trigger github {
                host "github.com"
                repo "acme/widgets"
                token "PAT"
                source_label "afkd/ready"
                on_start { assign_me; label_add "afkd/claimed" }
                on_finish { close }
              }
              on_trigger { run_cmd "a" }
            }
            service reviews {
              root "/repo"
              trigger github_pr_review {
                repo "acme/widgets"
                token "PAT"
                author_me
                on_fail { label_remove "afkd/claimed"; unassign }
              }
              on_trigger { run_cmd "a" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services = build_services(&cfg, &process_groups, None, None).expect("valid providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "issues");
        assert_eq!(services[1].name, "reviews");
    }

    #[test]
    fn unknown_gitlab_setting_is_invalid_setting_tagged_with_the_kind() {
        // A bad setting under the intake kind is a load-time InvalidSetting tagged
        // with that kind; `source_label` is rejected under the review kind.
        let issue = load_src(
            r#"service s { root "/r" trigger gitlab { project "g/w" bogus "x" } on_trigger { run_cmd "t" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&issue, &process_groups, None, None) else {
            panic!("expected a bad gitlab setting to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitlab"),
            "got {err:?}"
        );
        let mr = load_src(
            r#"service s { root "/r" trigger gitlab_mr_review { project "g/w" source_label "x" } on_trigger { run_cmd "t" } }"#,
        );
        let Err(err) = build_services(&mr, &process_groups, None, None) else {
            panic!("expected source_label to be rejected under gitlab_mr_review");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "gitlab_mr_review"),
            "got {err:?}"
        );
    }

    #[test]
    fn unknown_github_setting_is_invalid_setting_tagged_with_the_kind() {
        // A bad setting under the intake kind is a load-time InvalidSetting tagged
        // with that kind; `source_label` is rejected under the review kind.
        let issue = load_src(
            r#"service s { root "/r" trigger github { repo "a/b" bogus "x" } on_trigger { run_cmd "t" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&issue, &process_groups, None, None) else {
            panic!("expected a bad github setting to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "github"),
            "got {err:?}"
        );
        let pr = load_src(
            r#"service s { root "/r" trigger github_pr_review { repo "a/b" source_label "x" } on_trigger { run_cmd "t" } }"#,
        );
        let Err(err) = build_services(&pr, &process_groups, None, None) else {
            panic!("expected source_label to be rejected under github_pr_review");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "github_pr_review"),
            "got {err:?}"
        );
    }

    #[test]
    fn docs_triggers_section_covers_every_registered_kind() {
        // The trigger reference must document exactly the registered kind set: no
        // missing kind (a born-incomplete reference) and no stale or renamed one.
        // Slice the `## Triggers` section and compare its `### \`<kind>\`` headings
        // against the registry's `trigger_kinds()` (the same path reaches the doc
        // as `repo_bundled_gitea_skills_*` reaches `../../skills`).
        let doc = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/configuration.md"
        ))
        .expect("the configuration reference");

        // The section runs from its `## Triggers` heading to the next level-2 (`## `)
        // heading; the kind sub-headings inside are level-3 (`### `), so they survive.
        let after = doc
            .split_once("## Triggers")
            .expect("a `## Triggers` section")
            .1;
        let section = after.split_once("\n## ").map_or(after, |(s, _)| s);

        // Each kind heading is `### \`<kind>\` …`; take the first backtick-quoted
        // token of every `### ` line (so `### \`gitea\` (issues)` reads as `gitea`).
        let documented: Vec<&str> = section
            .lines()
            .filter_map(|l| l.strip_prefix("### "))
            .filter_map(|l| l.strip_prefix('`'))
            .filter_map(|l| l.split('`').next())
            .collect();

        let kinds = ProviderRegistry::builtin().trigger_kinds();
        for kind in &kinds {
            assert!(
                documented.contains(kind),
                "trigger kind `{kind}` has no `### \\`{kind}\\`` heading in the Triggers \
                 reference; documented: {documented:?}"
            );
        }
        // ...and no heading for a kind the registry does not know (a stale/renamed one).
        for got in &documented {
            assert!(
                kinds.contains(got),
                "Triggers reference has a `### \\`{got}\\`` heading for an unregistered \
                 kind; registered: {kinds:?}"
            );
        }
    }

    #[test]
    fn repo_bundled_gitea_skills_are_valid_with_executable_helpers() {
        // The repo's bundled tree: the flat `gitea/` dir carries a SKILL.md with a
        // `description` and executable `list_comments.py` / `post_comment.py` /
        // `open_pr.py` helpers — the same validity bar the trello skill passes
        // (ADR-0031 AC#9).
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills/gitea"));
        let manifest =
            std::fs::read_to_string(dir.join("SKILL.md")).expect("the bundled SKILL.md is present");
        // Valid skill: YAML frontmatter with a non-empty `description`.
        assert!(manifest.starts_with("---"), "SKILL.md has frontmatter");
        let frontmatter = manifest
            .trim_start_matches("---")
            .split("---")
            .next()
            .expect("a frontmatter block");
        assert!(
            frontmatter.lines().any(|l| {
                let l = l.trim_start();
                l.starts_with("description:") && l.trim_end().len() > "description:".len()
            }),
            "SKILL.md declares a non-empty description"
        );

        for helper in ["list_comments.py", "post_comment.py", "open_pr.py"] {
            let script = dir.join(helper);
            let meta = std::fs::metadata(&script).unwrap_or_else(|_| panic!("{helper} is present"));
            assert_ne!(
                meta.permissions().mode() & 0o111,
                0,
                "{helper} is executable"
            );
        }
    }

    #[test]
    fn bundled_skills_enumerates_the_gitea_skill() {
        // The embed walk finds the bundled `gitea` skill by its SKILL.md marker,
        // at its embed-relative path, with all three helpers captured — proving the
        // flat reshape needs no embed/bootstrap code change (ADR-0031 AC#9).
        let skills = bundled_skills();
        let gitea = skills
            .iter()
            .find(|s| s.relpath == Path::new("gitea"))
            .expect("the bundled gitea skill is enumerated");
        let names: Vec<_> = gitea
            .files
            .iter()
            .map(|f| f.relpath.to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "SKILL.md"), "{names:?}");
        assert!(names.iter().any(|n| n == "list_comments.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "post_comment.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "open_pr.py"), "{names:?}");
    }

    #[test]
    fn repo_bundled_github_skills_are_valid_with_executable_helpers() {
        // The repo's bundled tree: the flat `github/` dir carries a SKILL.md with a
        // `description` and executable `list_comments.py` / `post_comment.py` /
        // `open_pr.py` helpers — the same validity bar the gitea skill passes,
        // re-pointed at the GitHub REST surface (ADR-0041).
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills/github"));
        let manifest =
            std::fs::read_to_string(dir.join("SKILL.md")).expect("the bundled SKILL.md is present");
        // Valid skill: YAML frontmatter with a non-empty `description`.
        assert!(manifest.starts_with("---"), "SKILL.md has frontmatter");
        let frontmatter = manifest
            .trim_start_matches("---")
            .split("---")
            .next()
            .expect("a frontmatter block");
        assert!(
            frontmatter.lines().any(|l| {
                let l = l.trim_start();
                l.starts_with("description:") && l.trim_end().len() > "description:".len()
            }),
            "SKILL.md declares a non-empty description"
        );

        for helper in ["list_comments.py", "post_comment.py", "open_pr.py"] {
            let script = dir.join(helper);
            let meta = std::fs::metadata(&script).unwrap_or_else(|_| panic!("{helper} is present"));
            assert_ne!(
                meta.permissions().mode() & 0o111,
                0,
                "{helper} is executable"
            );
        }
    }

    #[test]
    fn bundled_skills_enumerates_the_github_skill() {
        // The embed walk finds the bundled `github` skill by its SKILL.md marker,
        // at its embed-relative path, with all three helpers captured — proving the
        // gitea-mirroring skill needs no embed/bootstrap code change (ADR-0041).
        let skills = bundled_skills();
        let github = skills
            .iter()
            .find(|s| s.relpath == Path::new("github"))
            .expect("the bundled github skill is enumerated");
        let names: Vec<_> = github
            .files
            .iter()
            .map(|f| f.relpath.to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "SKILL.md"), "{names:?}");
        assert!(names.iter().any(|n| n == "list_comments.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "post_comment.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "open_pr.py"), "{names:?}");
    }

    #[test]
    fn repo_bundled_gitlab_skills_are_valid_with_executable_helpers() {
        // The repo's bundled tree: the flat `gitlab/` dir carries a SKILL.md with a
        // `description` and executable `list_comments.py` / `post_comment.py` /
        // `open_mr.py` helpers — the same validity bar the gitea skill passes,
        // re-pointed at the GitLab REST v4 surface (ADR-0041).
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills/gitlab"));
        let manifest =
            std::fs::read_to_string(dir.join("SKILL.md")).expect("the bundled SKILL.md is present");
        // Valid skill: YAML frontmatter with a non-empty `description`.
        assert!(manifest.starts_with("---"), "SKILL.md has frontmatter");
        let frontmatter = manifest
            .trim_start_matches("---")
            .split("---")
            .next()
            .expect("a frontmatter block");
        assert!(
            frontmatter.lines().any(|l| {
                let l = l.trim_start();
                l.starts_with("description:") && l.trim_end().len() > "description:".len()
            }),
            "SKILL.md declares a non-empty description"
        );

        for helper in ["list_comments.py", "post_comment.py", "open_mr.py"] {
            let script = dir.join(helper);
            let meta = std::fs::metadata(&script).unwrap_or_else(|_| panic!("{helper} is present"));
            assert_ne!(
                meta.permissions().mode() & 0o111,
                0,
                "{helper} is executable"
            );
        }
    }

    #[test]
    fn bundled_skills_enumerates_the_gitlab_skill() {
        // The embed walk finds the bundled `gitlab` skill by its SKILL.md marker,
        // at its embed-relative path, with all three helpers captured — proving the
        // gitea-mirroring skill needs no embed/bootstrap code change (ADR-0041).
        let skills = bundled_skills();
        let gitlab = skills
            .iter()
            .find(|s| s.relpath == Path::new("gitlab"))
            .expect("the bundled gitlab skill is enumerated");
        let names: Vec<_> = gitlab
            .files
            .iter()
            .map(|f| f.relpath.to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "SKILL.md"), "{names:?}");
        assert!(names.iter().any(|n| n == "list_comments.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "post_comment.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "open_mr.py"), "{names:?}");
    }

    #[test]
    fn skill_prep_declares_the_claude_staging_subdir_and_project_root() {
        // ADR-0017 §4/§8 Revision §2: the assembled skill-prep config (a) maps the
        // claude worker kind to its declared scratch-relative staging subdir (read
        // from the provider, not spelled here) and leaves an unknown kind unmapped
        // (no skills concept), and (b) resolves the project search root under
        // `<service root>/.afkd/skills`.
        let cfg = load_src(r#"service s { root "/repo" trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        assert_eq!(
            prep.staging_subdir(afkd_claude::WORKER_KIND),
            Some(afkd_claude::skill_staging_subdir())
        );
        assert_eq!(prep.staging_subdir("no-such-kind"), None);
        // The project root (search root 1) is the service root joined with the
        // committed-skills subdir — a real, resolvable name would link from there.
        let prep_root = skill_prep_for(&cfg.services[0]);
        // A name resolves nowhere here (no SKILL.md planted), so it is dropped — the
        // resolution stays well-defined when neither the project root nor the user
        // root holds the name.
        let fs = afkd_system::RealFileSystem::new();
        assert!(prep_root
            .resolve(&["nonexistent/skill".into()], &fs)
            .is_empty());
    }

    #[test]
    fn skill_prep_resolves_a_bundled_skill_via_the_user_home_root() {
        // ADR-0020 §6: with root 3 (exe-relative) gone, a bundled skill reaches the
        // user through root 2 — `~/.afkd/skills` — which the first-run bootstrap
        // populates. Drive the REAL `skill_prep_for` against a temp `$HOME` seeded
        // with the real bundled `trello` tree under `~/.afkd/skills`, so this proves
        // resolution finds it there (not beside the binary).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_skill = tmp.path().join(".afkd").join("skills").join("trello");
        std::fs::create_dir_all(&user_skill).expect("seed user skill dir");
        let src = repo_bundled_skill_dir();
        std::fs::copy(src.join("SKILL.md"), user_skill.join("SKILL.md")).expect("copy SKILL.md");
        std::fs::copy(
            src.join("post_comment.py"),
            user_skill.join("post_comment.py"),
        )
        .expect("copy post_comment.py");
        std::fs::copy(
            src.join("list_comments.py"),
            user_skill.join("list_comments.py"),
        )
        .expect("copy list_comments.py");

        let prior = swap_home(Some(tmp.path().to_str().expect("utf8 temp path")));
        let cfg = load_src(r#"service s { root "/no-project-skills-here" trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "the bundled skill resolves via root 2");
        assert_eq!(resolved[0].name, "trello");
        assert_eq!(resolved[0].dir, user_skill);
    }

    #[test]
    fn skill_prep_root_2_derives_from_afkd_home_when_set() {
        // ADR-0020 §9: root 2 (`<home>/.afkd/skills`) follows the `home_dir` anchor,
        // so when `$AFKD_HOME` is set it is `$AFKD_HOME/.afkd/skills` — the
        // `$HOME`-less escape hatch reaches a bundled skill there. Seed the skill under
        // an `$AFKD_HOME` temp dir, point `$HOME` at a DIFFERENT (unseeded) dir, and
        // prove resolution finds it via the override.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let afkd_home = tempfile::tempdir().expect("tempdir");
        let other_home = tempfile::tempdir().expect("tempdir");
        let user_skill = afkd_home.path().join(".afkd").join("skills").join("trello");
        std::fs::create_dir_all(&user_skill).expect("seed user skill dir");
        let src = repo_bundled_skill_dir();
        std::fs::copy(src.join("SKILL.md"), user_skill.join("SKILL.md")).expect("copy SKILL.md");
        std::fs::copy(
            src.join("post_comment.py"),
            user_skill.join("post_comment.py"),
        )
        .expect("copy post_comment.py");
        std::fs::copy(
            src.join("list_comments.py"),
            user_skill.join("list_comments.py"),
        )
        .expect("copy list_comments.py");

        let prior = swap_afkd_home(afkd_home.path().to_str(), other_home.path().to_str());
        let cfg = load_src(r#"service s { root "/no-project-skills-here" trigger interval { } }"#);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["trello".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "root 2 derives from $AFKD_HOME");
        assert_eq!(resolved[0].dir, user_skill);
    }

    #[test]
    fn skill_prep_precedence_project_root_shadows_user_root() {
        // ADR-0020 §6: precedence is preserved with root 3 gone — a project-local
        // skill (root 1, `<service root>/.afkd/skills`) of the same name shadows the
        // user's (root 2, `~/.afkd/skills`). Plant the SAME skill name under both
        // roots and assert `skill_prep_for` resolves it from the PROJECT dir.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");

        // Same skill name under each root, distinguishable by its dir path.
        let user_skill = home.join(".afkd").join("skills").join("dup").join("skill");
        let project_skill = project
            .join(".afkd")
            .join("skills")
            .join("dup")
            .join("skill");
        for dir in [&user_skill, &project_skill] {
            std::fs::create_dir_all(dir).expect("seed skill dir");
            std::fs::write(dir.join("SKILL.md"), "---\ndescription: d\n---\n").expect("write");
        }

        let prior = swap_home(Some(home.to_str().expect("utf8 home")));
        let src = format!(
            r#"service s {{ root "{}" trigger interval {{ }} }}"#,
            project.display()
        );
        let cfg = load_src(&src);
        let prep = skill_prep_for(&cfg.services[0]);
        let fs = afkd_system::RealFileSystem::new();
        let resolved = prep.resolve(&["dup/skill".into()], &fs);
        restore_home(prior);

        assert_eq!(resolved.len(), 1, "the duplicated name resolves once");
        assert_eq!(
            resolved[0].dir, project_skill,
            "project root (1) shadows the user root (2)"
        );
    }

    #[test]
    fn repo_bundled_trello_is_a_valid_skill_with_executable_helpers() {
        // The repo's bundled tree (the embed source the bootstrap unpacks into
        // `~/.afkd/skills`): `trello/` carries a SKILL.md with a
        // `description` (a valid
        // skill manifest, ADR-0017 §2) and executable `post_comment.py` +
        // `list_comments.py` helpers.
        let dir = repo_bundled_skill_dir();
        let manifest =
            std::fs::read_to_string(dir.join("SKILL.md")).expect("the bundled SKILL.md is present");
        // Valid skill: YAML frontmatter with a non-empty `description`.
        assert!(manifest.starts_with("---"), "SKILL.md has frontmatter");
        let frontmatter = manifest
            .trim_start_matches("---")
            .split("---")
            .next()
            .expect("a frontmatter block");
        assert!(
            frontmatter.lines().any(|l| {
                let l = l.trim_start();
                l.starts_with("description:") && l.trim_end().len() > "description:".len()
            }),
            "SKILL.md declares a non-empty description"
        );

        use std::os::unix::fs::PermissionsExt;
        for helper in ["post_comment.py", "list_comments.py"] {
            let script = dir.join(helper);
            let meta = std::fs::metadata(&script).unwrap_or_else(|_| panic!("{helper} is present"));
            assert_ne!(
                meta.permissions().mode() & 0o111,
                0,
                "{helper} is executable"
            );
        }
    }

    /// The repo's bundled `trello` skill dir (the embed source the first-run
    /// bootstrap unpacks into the user-home skills root), relative to this crate's
    /// manifest: `<root>/skills/trello`.
    fn repo_bundled_skill_dir() -> PathBuf {
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../skills/trello"))
    }

    #[test]
    fn build_services_wires_daily_and_hourly() {
        // The two new core wall-clock kinds resolve through the registry next to
        // interval — a service on each builds with no vendor and no spawn (ADR-0016).
        let cfg = load_src(
            r#"
            service report {
              root "/repo"
              trigger daily { at "09:00" "17:00"; days mon tue wed thu fri; timezone "Europe/Amsterdam" }
              on_trigger { run_cmd "true" }
            }
            service sweep {
              root "/repo"
              trigger hourly { at ":15" ":45"; between "08:00" "20:00" }
              on_trigger { run_cmd "true" }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let services =
            build_services(&cfg, &process_groups, None, None).expect("valid wall-clock providers");
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].name, "report");
        assert_eq!(services[1].name, "sweep");
    }

    #[test]
    fn build_services_rejects_a_bad_daily_time() {
        // A malformed `at` time is a load-time InvalidSetting tagged to the daily
        // kind — the same provider-validation path interval/trello take.
        let cfg =
            load_src(r#"service r { trigger daily { at "9:00" } on_trigger { run_cmd "true" } }"#);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected a bad daily time to fail validation");
        };
        match err {
            ConfigError::InvalidSetting { kind, key, .. } => {
                assert_eq!(kind, DAILY_KIND);
                assert_eq!(key, "at");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
    }

    #[test]
    fn build_services_rejects_an_hourly_without_at() {
        // `at` is required for hourly; its absence is an InvalidSetting.
        let cfg = load_src(
            r#"service r { trigger hourly { between "08:00" "20:00" } on_trigger { run_cmd "true" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected a missing hourly `at` to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, ref key, .. } if kind == HOURLY_KIND && key == "at"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_wires_a_watch_trigger() {
        // A valid `watch` service constructs through the same `build_services` path
        // (FS-free: the lazy source defers the OS watch to arm time, so this builds
        // even though the watched root may be absent on the building host).
        let cfg = load_src(
            r#"service docs {
                root "/tmp/afkd-watch-example"
                trigger watch { paths "content"; events modify; debounce 200ms }
                on_trigger { run_cmd "true" }
            }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let services =
            build_services(&cfg, &process_groups, None, None).expect("valid watch provider");
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].name, "docs");
    }

    #[test]
    fn build_services_rejects_a_bad_watch_event_kind() {
        // An unknown `events` token is an InvalidSetting tagged to the watch kind —
        // the same provider-validation path the other triggers take.
        let cfg = load_src(
            r#"service r { root "/tmp" trigger watch { paths "x"; events touch } on_trigger { run_cmd "true" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected a bad watch event kind to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, ref key, .. } if kind == WATCH_KIND && key == "events"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_rejects_a_watch_without_paths() {
        // `paths` is required for watch; its absence is an InvalidSetting.
        let cfg = load_src(
            r#"service r { root "/tmp" trigger watch { debounce 1s } on_trigger { run_cmd "true" } }"#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected a missing watch `paths` to fail validation");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, ref key, .. } if kind == WATCH_KIND && key == "paths"),
            "{err:?}"
        );
    }

    #[test]
    fn event_kind_lowers_every_token() {
        // Each config event token lowers to its engine EventKind (both coarse
        // create/modify/delete vocabularies meet here).
        assert_eq!(event_kind(EventKindToken::Create), EventKind::Create);
        assert_eq!(event_kind(EventKindToken::Modify), EventKind::Modify);
        assert_eq!(event_kind(EventKindToken::Delete), EventKind::Delete);
    }

    #[test]
    fn days_to_weekdays_maps_every_ordinal() {
        // Each validated 0..=6 ordinal lowers to its engine Weekday; the defensive
        // out-of-range arm maps to Monday (cannot arise post-validation).
        assert_eq!(
            days_to_weekdays(&[0, 1, 2, 3, 4, 5, 6]),
            vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
                Weekday::Sat,
                Weekday::Sun,
            ]
        );
        assert_eq!(days_to_weekdays(&[99]), vec![Weekday::Mon]);
    }

    #[test]
    fn build_services_rejects_an_unknown_worker_kind() {
        let cfg = load_src(
            r#"
            agent bot { worker github-cli }
            service tick { trigger interval { } }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected an unknown-worker-kind error");
        };
        assert!(
            matches!(err, ConfigError::UnknownKind { ref role, .. } if role == "worker"),
            "{err:?}"
        );
    }

    #[test]
    fn build_services_rejects_an_unknown_trigger_kind_with_a_suggestion() {
        // The same unified variant serves triggers, and the suggestion is
        // computed from the registry's registered kinds (no dead `None`).
        let cfg = load_src(r#"service tick { trigger intervl { } }"#);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected an unknown-trigger-kind error");
        };
        match err {
            ConfigError::UnknownKind {
                role,
                kind,
                suggestion,
                ..
            } => {
                assert_eq!(role, "trigger");
                assert_eq!(kind, "intervl");
                assert_eq!(suggestion.as_deref(), Some("interval"));
            }
            other => panic!("expected UnknownKind, got {other:?}"),
        }
    }

    #[test]
    fn build_services_validates_call_site_override_variants() {
        // A retuning override resolves to an effective agent variant the worker
        // provider validates up front, the SAME path as a named agent: a bad
        // override worker setting is therefore a load-time InvalidSetting with the
        // override's source line, before anything runs (ADR-0007 §5.1).
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              on_trigger { run_agent coder { worker { effort ludicrous } } }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected the override variant to fail provider validation");
        };
        match err {
            ConfigError::InvalidSetting { kind, key, .. } => {
                assert_eq!(kind, afkd_claude::WORKER_KIND);
                assert_eq!(key, "effort");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
    }

    #[test]
    fn build_services_accepts_a_valid_call_site_override() {
        // A valid override merges cleanly and validates: the effective variant
        // (definition + override) passes the provider, so the config loads.
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low; model sonnet } }
            service tick {
              trigger interval { }
              on_trigger { run_agent coder { prompt """ship it"""; worker { model opus } } }
            }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        build_services(&cfg, &process_groups, None, None)
            .expect("a valid override variant validates");
    }

    #[test]
    fn collect_retuning_descends_into_in_parallel_bodies() {
        // Regression (ADR-0015 Slice 1): a retuning `run_agent` override nested
        // inside an `in_parallel` body MUST be collected/registered. Before the fix
        // `collect_retuning` skipped `in_parallel` bodies, so this retune went
        // unregistered — its effective variant was never validated/registered and
        // the interpreter would fault at run time recomputing a variant name that no
        // built worker answered to. The walk now descends into `in_parallel`, so the
        // nested retune is present in the collected set.
        let cfg = load_src(
            r#"
            agent coder { worker claude { effort low } }
            service tick {
              trigger interval { }
              on_trigger {
                in_parallel { run_agent coder { worker { model opus } } }
              }
            }
            "#,
        );
        let calls = retuning_calls(&cfg);
        assert!(
            calls
                .iter()
                .any(|(name, over)| name == "coder" && over.retunes()),
            "the in_parallel-nested retune must be collected, got {calls:?}"
        );
    }

    #[test]
    fn sandbox_registry_pairs_each_name_with_its_opaque_policy() {
        // The registry is key-blind (ADR-0015 §2): each defined sandbox name pairs
        // with its opaque policy tree, moved whole — no intent key is read.
        let cfg = load_src(
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            sandbox open { network host }
            workflow w { in_sandbox repo-only { run_cmd "true" } }
            "#,
        );
        let registry = sandbox_registry(&cfg.sandboxes);
        assert_eq!(registry.len(), 2);
        let (name, policy) = &registry[0];
        assert_eq!(name, "repo-only");
        assert_eq!(policy.policy(), &cfg.sandboxes[0].policy);
    }

    #[test]
    fn uses_in_sandbox_tracks_application_via_scopes_only() {
        // A service is "sandboxed" iff its reachable bodies apply an `in_sandbox`
        // scope (ADR-0015 §2/§3) — defining a `sandbox` but never wrapping with it
        // is NOT confinement; wrapping (even via a reachable workflow) is.
        let cfg = load_src(
            r#"
            sandbox repo-only { network none }
            workflow ship { in_sandbox repo-only { run_cmd "true" } }
            service applies {
              trigger interval { }
              on_trigger { run_workflow ship }
            }
            service defines_only {
              trigger interval { }
              on_trigger { run_cmd "true" }
            }
            "#,
        );
        let by_name = |n: &str| cfg.services.iter().find(|s| s.name == n).unwrap();
        let registry = sandbox_registry(&cfg.sandboxes);
        assert!(uses_in_sandbox(&cfg, by_name("applies"), &registry));
        assert!(!uses_in_sandbox(&cfg, by_name("defines_only"), &registry));
    }

    #[test]
    fn build_services_rejects_a_malformed_sandbox_policy_at_load() {
        // A malformed sandbox policy (here the removed `enforcement` key, now
        // unknown — ADR-0011 §5) fails HERMETICALLY at load with a source line,
        // not at first spawn (the well-formedness guarantee, preserved via
        // afkd_sandbox::validate in build_services). Every *defined* policy is
        // validated up front, whether or not an `in_sandbox` step uses it.
        let cfg = load_src(
            r#"
            sandbox bad { network none; enforcement required }
            workflow w { in_sandbox bad { run_cmd "true" } }
            service s { root "/repo"; trigger interval { } on_trigger { run_workflow w } }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        match build_services(&cfg, &process_groups, None, None) {
            Err(ConfigError::InvalidSetting { kind, problem, .. }) => {
                assert_eq!(kind, "sandbox");
                assert!(
                    problem.contains("unknown setting `enforcement`"),
                    "{problem}"
                );
            }
            Err(other) => panic!("expected a load-time InvalidSetting, got {other:?}"),
            Ok(_) => panic!("a malformed sandbox policy must fail at load, not build"),
        }
    }

    /// Build a config's service graph and walk it for host requirements — the
    /// EXACT `doctor` front-half (`build_services` then `gather_host_requirements`),
    /// so the gather tests exercise the real graph-walk over stored node data.
    fn gather_for(src: &str) -> Vec<HostRequirement> {
        let cfg = load_src(src);
        let process_groups = ChildProcessGroups::new();
        let services = build_services(&cfg, &process_groups, None, None).expect("constructs");
        gather_host_requirements(&services)
    }

    #[test]
    fn gather_collects_a_claude_executable_requirement() {
        // A config wiring a claude agent declares an executable requirement for
        // `claude` — captured at the construct boundary as node data and read back
        // by the graph-walk, with no construct named here (ADR-0014 §7).
        let reqs = gather_for(
            r#"
            agent coder { worker claude { } }
            service tick {
              trigger interval { }
              on_trigger { run_agent coder { prompt "hi" } }
            }
            "#,
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "claude"
            )),
            "expected a claude executable requirement, got {reqs:?}"
        );
        // No sandbox declared ⇒ no Confinable requirement.
        assert!(!reqs
            .iter()
            .any(|r| matches!(r, HostRequirement::Confinable(_))));
    }

    #[test]
    fn gather_collects_a_confinable_requirement_for_a_service_applying_a_sandbox() {
        // A service whose reachable bodies apply a policy via `in_sandbox`
        // contributes one Confinable requirement (the applied policy's stack),
        // expressed against the existing carriage (ADR-0015 §2).
        let reqs = gather_for(
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              root "/repo"
              trigger interval { }
              on_trigger { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let confinables: Vec<_> = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Confinable(_)))
            .collect();
        assert_eq!(confinables.len(), 1, "one applied sandbox ⇒ one probe");
    }

    #[test]
    fn gather_is_silent_when_a_sandbox_is_defined_but_never_applied() {
        // ADR-0015 §2: defining a `sandbox` is not confinement — only an
        // `in_sandbox` scope applies one. A config that defines a policy but never
        // wraps with it declares NO Confinable probe.
        let reqs = gather_for(
            r#"
            sandbox repo-only { network none }
            service s { trigger interval { } on_trigger { run_cmd "true" } }
            "#,
        );
        assert!(
            !reqs
                .iter()
                .any(|r| matches!(r, HostRequirement::Confinable(_))),
            "an unused sandbox declares no probe: {reqs:?}"
        );
    }

    #[test]
    fn gather_is_silent_for_an_interval_only_config() {
        // No claude worker, no sandbox: nothing to probe. Triggers declare nothing
        // (they do not implement `DeclaresHostNeeds`, their only dependency is the
        // network, out of scope) — the SoC payoff (silence by omission).
        let reqs =
            gather_for(r#"service tick { trigger interval { } on_trigger { run_cmd "true" } }"#);
        assert!(
            reqs.is_empty(),
            "interval-only config declares nothing: {reqs:?}"
        );
    }

    #[test]
    fn gather_dedupes_identical_sandbox_stacks() {
        // Two services applying the same named sandbox ⇒ one Confinable probe (the
        // graph-walk de-duplicates identical requirement data across nodes).
        let reqs = gather_for(
            r#"
            sandbox repo-only { network none }
            service a {
              root "/repo"
              trigger interval { }
              on_trigger { in_sandbox repo-only { run_cmd "true" } }
            }
            service b {
              root "/repo"
              trigger interval { }
              on_trigger { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let confinables = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Confinable(_)))
            .count();
        assert_eq!(confinables, 1, "identical stacks de-duplicate");
    }

    #[test]
    fn doctor_front_half_gathers_skill_executables_deduped() {
        // ADR-0044: the app folds each resolved skill's declared executables into the
        // owning service's requirements, DEDUPED BY PROGRAM. Two skills sharing
        // `python3` collapse to one requirement; a git-using forge skill also adds
        // `git`. Driven through the EXACT front-half `doctor` uses (`build_services` →
        // `gather_host_requirements`), planting under the service's PROJECT root only
        // (no `$HOME` mutation) so the resolution is deterministic.
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills = tmp.path().join(".afkd").join("skills");
        for (name, decl) in [("forge", "[python3, git]"), ("other", "[python3]")] {
            let dir = skills.join(name);
            std::fs::create_dir_all(&dir).expect("skill dir");
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\nrequires-executables: {decl}\n---\n"),
            )
            .expect("write SKILL.md");
        }
        let src = format!(
            r#"
            agent a {{ worker claude {{ skills forge other }} }}
            service s {{
              root "{}"
              trigger interval {{ }}
              on_trigger {{ run_agent a {{ prompt "x" }} }}
            }}
            "#,
            tmp.path().display()
        );
        let reqs = gather_for(&src);
        let python3 = reqs
            .iter()
            .filter(|r| matches!(r, HostRequirement::Executable { program, .. } if program == "python3"))
            .count();
        assert_eq!(python3, 1, "the shared python3 collapses to one: {reqs:?}");
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                HostRequirement::Executable { program, .. } if program == "git"
            )),
            "the forge skill declares git: {reqs:?}"
        );
    }

    #[test]
    fn build_services_rejects_a_malformed_requires_executables() {
        // Strict-prop (ADR-0044): a present-but-broken `requires-executables` in a
        // resolved skill's manifest is a hard load fault, mapped onto the config's own
        // `InvalidSetting` (kind `skill`) — so `validate`/`doctor` fail cleanly rather
        // than silently mis-declaring. Absent-is-fine is proven by the many configs
        // that resolve skills without the field; here present-but-broken-is-fatal.
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join(".afkd").join("skills").join("broken");
        std::fs::create_dir_all(&dir).expect("skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: broken\nrequires-executables: python3\n---\n", // no inline-list brackets
        )
        .expect("write SKILL.md");
        let src = format!(
            r#"
            agent a {{ worker claude {{ skills broken }} }}
            service s {{
              root "{}"
              trigger interval {{ }}
              on_trigger {{ run_agent a {{ prompt "x" }} }}
            }}
            "#,
            tmp.path().display()
        );
        let cfg = load_src(&src);
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("a malformed skill manifest must fail the build");
        };
        assert!(
            matches!(err, ConfigError::InvalidSetting { ref kind, .. } if kind == "skill"),
            "{err:?}"
        );
    }

    #[test]
    fn an_absent_skill_executable_makes_doctor_not_ready() {
        // ADR-0044/0014: a skill-declared executable that does not resolve on PATH
        // makes the host non-ready. The probe treats every `Executable` identically, so
        // a guaranteed-absent sentinel faithfully exercises the same absent→NotReady
        // chain `python3`/`git` flow through (CI hosts HAVE those, and mutating `PATH`
        // in a parallel test is racy).
        let pg = ChildProcessGroups::new();
        let report = probe_host(
            &[HostRequirement::Executable {
                program: "afkd-surely-absent-skill-executable-zzq".to_string(),
                probe_args: vec![SKILL_PROBE_ARG.to_string()],
            }],
            None,
            &pg,
        );
        assert!(
            !report.is_ready(),
            "an absent executable is not ready: {report:?}"
        );
        assert_eq!(report.findings.len(), 1, "one probe ran");
        assert_eq!(report.findings[0].outcome, ProbeOutcome::NotReady);
    }

    /// The stdlib modules the bundled skills are allowed to import (ADR-0044),
    /// seeded from what they actually import across all five skills (top-level names
    /// only — `http.client` → `http`, `urllib.parse` → `urllib`). A future skill
    /// importing a new *stdlib* module fails the enforcement test until this list is
    /// extended — the intended, conscious gate, not a bug.
    const PY_STDLIB_ALLOWLIST: &[&str] = &[
        "argparse",
        "datetime",
        "http",
        "json",
        "os",
        "subprocess",
        "sys",
        "time",
        "urllib",
    ];

    /// The top-level module names a Python source imports (ADR-0044 enforcement):
    /// each `import`/`from` line reduced to its first dotted segment. Handles
    /// `import a`, `import a.b`, `import a as x`, `import a, b`, `from a import b`,
    /// and `from a.b import c`. A relative import (`from . import x`) has no
    /// top-level name and contributes nothing.
    fn python_top_level_imports(src: &str) -> Vec<String> {
        let mut modules = Vec::new();
        let mut push_top = |dotted: &str| {
            if let Some(top) = dotted.split('.').next() {
                if !top.is_empty() {
                    modules.push(top.to_string());
                }
            }
        };
        for line in src.lines() {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("import ") {
                for item in rest.split(',') {
                    // Drop any ` as alias` suffix, keep the dotted module path.
                    let name = item.split_whitespace().next().unwrap_or("");
                    push_top(name);
                }
            } else if let Some(rest) = line.strip_prefix("from ") {
                let module = rest.split_whitespace().next().unwrap_or("");
                push_top(module);
            }
        }
        modules
    }

    /// The imported top-level modules **not** on the allowlist (ADR-0044): empty ⇒
    /// stdlib-only.
    fn non_allowlisted_imports(src: &str, allow: &[&str]) -> Vec<String> {
        python_top_level_imports(src)
            .into_iter()
            .filter(|m| !allow.contains(&m.as_str()))
            .collect()
    }

    #[test]
    fn python_top_level_imports_parses_the_import_forms() {
        // The parser reduces every recognised form to its first dotted segment.
        let src = "\
import json
import http.client
import urllib.parse as up
import os, sys
from datetime import timezone
from urllib.request import urlopen
from . import helper
";
        assert_eq!(
            python_top_level_imports(src),
            vec![
                "json".to_string(),
                "http".to_string(),
                "urllib".to_string(),
                "os".to_string(),
                "sys".to_string(),
                "datetime".to_string(),
                "urllib".to_string(),
            ]
        );
    }

    #[test]
    fn stdlib_check_flags_a_planted_non_stdlib_import() {
        // The catches-bad half (ADR-0044): a planted non-stdlib import is
        // reported. The fixture lives only in this in-memory string — never in a real
        // skill (their sources are unchanged).
        assert_eq!(
            non_allowlisted_imports("import json\nimport requests\n", PY_STDLIB_ALLOWLIST),
            vec!["requests".to_string()]
        );
    }

    #[test]
    fn bundled_skill_python_is_stdlib_only() {
        // The passes-clean half (ADR-0044): every `*.py` in the compiled-in
        // bundled skills imports only allowlisted stdlib modules. Runs over the embed
        // (`bundled_skills()`), so it needs no on-disk dependency and rides the normal
        // `cargo test --locked` path.
        for skill in bundled_skills() {
            for file in &skill.files {
                if file.relpath.extension().and_then(|e| e.to_str()) != Some("py") {
                    continue;
                }
                let src = std::str::from_utf8(file.contents).expect("skill .py is UTF-8");
                let bad = non_allowlisted_imports(src, PY_STDLIB_ALLOWLIST);
                assert!(
                    bad.is_empty(),
                    "{}/{} imports non-stdlib modules {:?}",
                    skill.relpath.display(),
                    file.relpath.display(),
                    bad
                );
            }
        }
    }

    #[test]
    fn doctor_short_circuits_an_invalid_config_without_probing() {
        // An unknown trigger kind fails construction: doctor returns the ConfigError
        // and never probes the host (ADR-0014 §3).
        let dir = std::env::temp_dir().join(format!("afkd-doctor-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("bad.conf");
        std::fs::write(&path, "service s { trigger bogus { } }").expect("write config");
        let err = doctor(&path).expect_err("invalid config short-circuits");
        assert!(matches!(err, ConfigError::UnknownKind { .. }), "{err:?}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn doctor_on_an_interval_only_config_is_ready() {
        // No host need declared ⇒ vacuously ready (empty report).
        let dir = std::env::temp_dir().join(format!("afkd-doctor-ok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("ok.conf");
        std::fs::write(&path, r#"service s { trigger interval { } }"#).expect("write config");
        let report = doctor(&path).expect("a valid config probes");
        assert!(report.is_ready());
        assert!(report.findings.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn doctor_on_a_claude_config_probes_the_executable() {
        // A claude-wiring config probes for `claude` on PATH. On a host without it,
        // the report is not-ready with a claude finding; with it, ready. Either way
        // exactly one claude finding is produced (the probe ran).
        let dir = std::env::temp_dir().join(format!("afkd-doctor-cl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("claude.conf");
        std::fs::write(
            &path,
            r#"
            agent coder { worker claude { } }
            service s { trigger interval { } on_trigger { run_agent coder { prompt "hi" } } }
            "#,
        )
        .expect("write config");
        let report = doctor(&path).expect("a valid config probes");
        assert_eq!(
            report
                .findings
                .iter()
                .filter(|f| f.label == "claude")
                .count(),
            1,
            "the claude executable was probed exactly once"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn probe_confiner_matches_platform_availability() {
        // The doctor sandbox probe selects the SAME backend `run` does: present iff
        // a platform backend is available (ADR-0014 §7 reuses ADR-0011 §6/§8).
        assert_eq!(probe_confiner().is_some(), bwrap_available());
    }

    #[test]
    fn build_services_rejects_a_bad_vendor_setting() {
        let cfg = load_src(
            r#"
            agent bot { worker { effort ludicrous } }
            service tick { trigger interval { } }
            "#,
        );
        let process_groups = ChildProcessGroups::new();
        let Err(err) = build_services(&cfg, &process_groups, None, None) else {
            panic!("expected a bad-setting error");
        };
        match err {
            ConfigError::InvalidSetting { kind, key, .. } => {
                assert_eq!(kind, afkd_claude::WORKER_KIND);
                assert_eq!(key, "effort");
            }
            other => panic!("expected InvalidSetting, got {other:?}"),
        }
    }

    /// Serialises the `$HOME`-mutating tests below: `std::env::set_var`/`remove_var`
    /// are process-global, so a test that swaps `HOME` to drive `default_config_path`
    /// must not run concurrently with another doing the same. (Mirrors xtask's
    /// `ENV_LOCK`; other tests in this binary that read `home_dir` via
    /// `skill_prep_for` do not depend on root 2's contents, so they are unaffected.)
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The saved prior state of BOTH home-anchor vars (ADR-0020 §9), so a test that
    /// mutates them under `ENV_LOCK` can restore the global env exactly afterwards.
    struct HomeEnv {
        afkd_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    }

    /// Set one env var to `val` (or remove it when `None`).
    fn set_or_remove(key: &str, val: Option<&str>) {
        match val {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }

    /// Point `$HOME` at `val` (or remove it when `None`) AND **always remove**
    /// `$AFKD_HOME`, so a stray override in the developer's environment cannot
    /// perturb a `$HOME`-based assertion. Returns the prior state of both vars for
    /// [`restore_home`]. (For the override case use [`swap_afkd_home`].)
    fn swap_home(val: Option<&str>) -> HomeEnv {
        let prior = HomeEnv {
            afkd_home: std::env::var_os("AFKD_HOME"),
            home: std::env::var_os("HOME"),
        };
        set_or_remove("AFKD_HOME", None);
        set_or_remove("HOME", val);
        prior
    }

    /// Set `$AFKD_HOME` to `afkd` and `$HOME` to `home` (each removed when
    /// `None`), returning the prior state of both for [`restore_home`]. Used by the
    /// precedence tests that exercise the override winning over (or falling back to)
    /// `$HOME`.
    fn swap_afkd_home(afkd: Option<&str>, home: Option<&str>) -> HomeEnv {
        let prior = HomeEnv {
            afkd_home: std::env::var_os("AFKD_HOME"),
            home: std::env::var_os("HOME"),
        };
        set_or_remove("AFKD_HOME", afkd);
        set_or_remove("HOME", home);
        prior
    }

    fn restore_home(prior: HomeEnv) {
        match prior.afkd_home {
            Some(v) => unsafe { std::env::set_var("AFKD_HOME", v) },
            None => unsafe { std::env::remove_var("AFKD_HOME") },
        }
        match prior.home {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    // --- ADR-0020 §9: the `home_dir()` anchor precedence (AFKD_HOME > HOME) ----

    #[test]
    fn home_dir_afkd_home_wins_over_home() {
        // ADR-0020 §9: `$AFKD_HOME` is the explicit override and wins when both are
        // set, so a `$HOME`-less deploy (or one that just wants a different home) can
        // name its own anchor.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/var/lib/afkd"), Some("/home/tester"));
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, Some(PathBuf::from("/var/lib/afkd")));
    }

    #[test]
    fn home_dir_falls_back_to_home_when_afkd_home_empty() {
        // ADR-0020 §9: an empty/whitespace-only `$AFKD_HOME` counts as UNSET, so the
        // anchor falls back to `$HOME` (the override does not shadow with a blank).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("   "), Some("/home/tester"));
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, Some(PathBuf::from("/home/tester")));
    }

    #[test]
    fn home_dir_is_none_when_home_empty_and_no_afkd_home() {
        // ADR-0020 §9: an empty/whitespace-only `$HOME` with no `$AFKD_HOME` is no
        // anchor at all — `None`, NOT a relative `.afkd/` dropped into the CWD (the
        // known empty-`$HOME` bug this slice also fixes).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(None, Some(""));
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, None);
    }

    #[test]
    fn home_dir_is_none_when_both_unset() {
        // ADR-0020 §9: neither anchor set ⇒ no home ⇒ `None` (the fatal case the
        // bootstrap/default-config turn into a structured `HomeUnset`).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(None, None);
        let got = home_dir();
        restore_home(prior);
        assert_eq!(got, None);
    }

    #[test]
    fn default_config_path_is_home_dot_afkd_afkd_conf() {
        // ADR-0020 §2: with `$HOME` set (and no override), the default resolves to the
        // absolute `$HOME/.afkd/afkd.conf` — built from the shared `.afkd`/filename
        // constants, so the spelling is asserted end-to-end here. `swap_home` also
        // clears any stray `$AFKD_HOME` so the developer's env cannot perturb it.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(Some("/home/tester"));
        let got = default_config_path().expect("HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/home/tester/.afkd/afkd.conf"));
    }

    #[test]
    fn default_config_path_uses_afkd_home_when_set() {
        // ADR-0020 §9: when `$AFKD_HOME` is set it anchors the default config —
        // `$AFKD_HOME/.afkd/afkd.conf` — overriding `$HOME` entirely.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_afkd_home(Some("/var/lib/afkd"), Some("/home/tester"));
        let got = default_config_path().expect("AFKD_HOME set ⇒ a default path");
        restore_home(prior);
        assert_eq!(got, PathBuf::from("/var/lib/afkd/.afkd/afkd.conf"));
    }

    #[test]
    fn default_config_path_errors_when_home_is_unset() {
        // ADR-0020 §2/§7: `$HOME` unset ⇒ no home to anchor the default ⇒ the
        // app-owned, structured `DefaultConfigPathError::HomeUnset` fault (which the CLI
        // renders through the config banner ⇒ exit 1), never a silent relative
        // fall-back. The fault lives here in the app, not the `$HOME`-blind config core.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let err = default_config_path().expect_err("HOME unset ⇒ an error");
        restore_home(prior);
        assert!(matches!(err, DefaultConfigPathError::HomeUnset), "{err:?}");
        // The message names BOTH home-anchor vars (ADR-0020 §9) so the operator knows
        // what to set, and the path literal is built from the shared `.afkd`/filename
        // constants.
        let message = err.to_string();
        assert!(message.contains("$AFKD_HOME"), "{message}");
        assert!(message.contains("$HOME"), "{message}");
        assert!(
            message.contains(".afkd/afkd.conf"),
            "the default-path literal, built from AFKD_HOME_SUBDIR/CONFIG_FILENAME: {message}"
        );
    }

    // --- ADR-0020 §3/§4: the first-run bootstrap --------------------------------

    use std::os::unix::fs::PermissionsExt;

    /// The seeded `.afkd` paths beneath a bootstrapped home, for assertions.
    fn afkd_paths(home: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let afkd = home.join(".afkd");
        let skills = afkd.join("skills");
        let config = afkd.join("afkd.conf");
        let skill = skills.join("trello");
        (afkd, skills, config, skill)
    }

    #[test]
    fn bootstrap_into_fresh_home_seeds_tree_config_and_skill() {
        // ADR-0020 §3: a fresh home gets the tree, the embedded config template, and
        // every bundled skill written whole — with the helper script executable (§4).
        let home = tempfile::TempDir::new().expect("tempdir");
        bootstrap_into(home.path()).expect("fresh bootstrap succeeds");

        let (afkd, skills, config, skill) = afkd_paths(home.path());
        assert!(afkd.is_dir(), "the ~/.afkd/ tree exists");
        assert!(skills.is_dir(), "the ~/.afkd/skills/ tree exists");

        // The seeded config is the embedded template, and it parses + validates
        // (the same structural pass `validate` makes).
        assert!(config.is_file(), "the config was seeded");
        assert_eq!(
            std::fs::read_to_string(&config).expect("read config"),
            CONFIG_TEMPLATE,
            "the seeded config is the embedded template verbatim"
        );
        validate(&config).expect("the seeded template validates");

        // The bundled skill is written at directory granularity: its manifest and
        // both helper scripts, with each helper carrying the executable bit (§4).
        let manifest = skill.join("SKILL.md");
        assert!(manifest.is_file(), "the skill manifest was seeded");
        for helper_name in ["post_comment.py", "list_comments.py"] {
            let helper = skill.join(helper_name);
            assert!(helper.is_file(), "the {helper_name} helper was seeded");
            let mode = std::fs::metadata(&helper)
                .expect("helper metadata")
                .permissions()
                .mode();
            assert!(
                mode & 0o111 != 0,
                "{helper_name} must be executable (mode {mode:o})"
            );
        }
    }

    #[test]
    fn bootstrap_into_is_idempotent() {
        // ADR-0020 §3: a second bootstrap on the same home is a no-op and still Ok —
        // every present file/dir is skipped, never re-written or errored on.
        let home = tempfile::TempDir::new().expect("tempdir");
        bootstrap_into(home.path()).expect("first bootstrap");
        bootstrap_into(home.path()).expect("second bootstrap is a no-op");

        let (_afkd, _skills, config, skill) = afkd_paths(home.path());
        assert!(config.is_file());
        assert!(skill.join("SKILL.md").is_file());
    }

    #[test]
    fn bootstrap_never_overwrites_an_existing_config() {
        // ADR-0020 §3: a pre-existing config — even sentinel/edited content — is left
        // untouched (never clobbered on start).
        let home = tempfile::TempDir::new().expect("tempdir");
        let (afkd, _skills, config, _skill) = afkd_paths(home.path());
        std::fs::create_dir_all(&afkd).expect("mk .afkd");
        let sentinel = "# my own edited config\n";
        std::fs::write(&config, sentinel).expect("pre-write config");

        bootstrap_into(home.path()).expect("bootstrap over an existing config");
        assert_eq!(
            std::fs::read_to_string(&config).expect("read config"),
            sentinel,
            "the user's config is untouched"
        );
    }

    #[test]
    fn bootstrap_never_overwrites_an_existing_skill_dir() {
        // ADR-0020 §3: a pre-existing skill directory is left ENTIRELY untouched (no
        // merge, no refresh) — a sentinel inside it survives and the bundled SKILL.md
        // is NOT written over it (the skill dir is the unit of "missing").
        let home = tempfile::TempDir::new().expect("tempdir");
        let (_afkd, _skills, _config, skill) = afkd_paths(home.path());
        std::fs::create_dir_all(&skill).expect("pre-create skill dir");
        let sentinel = skill.join("MINE.txt");
        std::fs::write(&sentinel, "do not touch").expect("pre-write sentinel");

        bootstrap_into(home.path()).expect("bootstrap over an existing skill dir");
        assert!(sentinel.is_file(), "the sentinel survives");
        assert_eq!(
            std::fs::read_to_string(&sentinel).expect("read sentinel"),
            "do not touch"
        );
        assert!(
            !skill.join("SKILL.md").exists(),
            "the bundled SKILL.md is NOT merged into the present skill dir"
        );
    }

    #[test]
    fn bootstrap_io_failure_surfaces_the_offending_path() {
        // ADR-0020 §3: a genuine I/O failure aborts with a structured `BootstrapError`
        // carrying the path. Here the home's `.afkd` slot is blocked by a *file*, so
        // `create_dir_all(<home>/.afkd/skills)` fails with a path-bearing error.
        let home = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(home.path().join(".afkd"), "i am a file, not a dir")
            .expect("block .afkd with a file");

        let err = bootstrap_into(home.path()).expect_err("bootstrap must fail");
        match err {
            BootstrapError::Io { path, .. } => {
                assert!(
                    path.starts_with(home.path().join(".afkd")),
                    "the error names the offending path: {}",
                    path.display()
                );
            }
            other => panic!("expected a structured Io error, got {other:?}"),
        }
    }

    #[test]
    fn bootstrap_error_io_display_names_the_path() {
        // The `Io` variant's Display carries the offending path so the operator sees
        // exactly what could not be written.
        let err = BootstrapError::Io {
            path: PathBuf::from("/some/where/.afkd"),
            source: std::io::Error::other("boom"),
        };
        let message = err.to_string();
        assert!(message.contains("/some/where/.afkd"), "{message}");
        assert!(message.contains("boom"), "{message}");
    }

    #[test]
    fn bootstrap_home_errors_when_home_is_unset() {
        // ADR-0020 §2/§3: the public wrapper resolves the real `$HOME`; unset ⇒ the
        // structured `BootstrapError::HomeUnset` (rendered through the config banner).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let prior = swap_home(None);
        let err = bootstrap_home().expect_err("HOME unset ⇒ an error");
        restore_home(prior);
        assert!(matches!(err, BootstrapError::HomeUnset), "{err:?}");
        let message = err.to_string();
        assert!(message.contains("$AFKD_HOME"), "{message}");
        assert!(message.contains("$HOME"), "{message}");
    }

    #[test]
    fn bootstrap_home_wrapper_seeds_the_real_home() {
        // ADR-0020 §3: the thin wrapper resolves `$HOME` and delegates to
        // `bootstrap_into` — pointed at a temp `$HOME` it seeds the config there,
        // proving the real-`$HOME` shim is wired (never the developer's home).
        let _guard = ENV_LOCK.lock().expect("env lock");
        let home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_home(home.path().to_str());
        let result = bootstrap_home();
        restore_home(prior);
        result.expect("bootstrap_home seeds the (temp) real home");
        assert!(
            home.path().join(".afkd").join("afkd.conf").is_file(),
            "the wrapper seeded the temp $HOME"
        );
    }

    #[test]
    fn bootstrap_home_seeds_the_afkd_home_override() {
        // ADR-0020 §9: the wrapper resolves through `home_dir`, so `$AFKD_HOME`
        // (winning over `$HOME`) is the seeded home — the `$HOME`-less escape hatch.
        // Point `$AFKD_HOME` at one temp dir and `$HOME` at a DIFFERENT one, then
        // prove ONLY the override is seeded.
        let _guard = ENV_LOCK.lock().expect("env lock");
        let override_home = tempfile::TempDir::new().expect("tempdir");
        let other_home = tempfile::TempDir::new().expect("tempdir");
        let prior = swap_afkd_home(override_home.path().to_str(), other_home.path().to_str());
        let result = bootstrap_home();
        restore_home(prior);
        result.expect("bootstrap_home seeds the AFKD_HOME-resolved home");
        assert!(
            override_home
                .path()
                .join(".afkd")
                .join("afkd.conf")
                .is_file(),
            "the override home ($AFKD_HOME) was seeded"
        );
        assert!(
            !other_home.path().join(".afkd").exists(),
            "$HOME was NOT seeded when the override wins"
        );
    }

    #[test]
    fn bundled_skills_enumerates_the_trello_skill() {
        // The embed walk finds the bundled `trello` skill by its SKILL.md
        // marker, at its embed-relative path, with all its files captured.
        let skills = bundled_skills();
        let trello = skills
            .iter()
            .find(|s| s.relpath == Path::new("trello"))
            .expect("the bundled trello skill is enumerated");
        let names: Vec<_> = trello
            .files
            .iter()
            .map(|f| f.relpath.to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "SKILL.md"), "{names:?}");
        assert!(names.iter().any(|n| n == "post_comment.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "list_comments.py"), "{names:?}");
    }

    #[test]
    fn bundled_skills_enumerates_the_telegram_skill() {
        // The embed walk finds the bundled `telegram` skill by its SKILL.md
        // marker, at its embed-relative path, with both helpers captured —
        // proving discovery with no embed/bootstrap code change.
        let skills = bundled_skills();
        let telegram = skills
            .iter()
            .find(|s| s.relpath == Path::new("telegram"))
            .expect("the bundled telegram skill is enumerated");
        let names: Vec<_> = telegram
            .files
            .iter()
            .map(|f| f.relpath.to_string_lossy().to_string())
            .collect();
        assert!(names.iter().any(|n| n == "SKILL.md"), "{names:?}");
        assert!(names.iter().any(|n| n == "send_message.py"), "{names:?}");
        assert!(names.iter().any(|n| n == "list_messages.py"), "{names:?}");
    }

    // --- ADR-0028 cold reload: build_reload + confiner-presence guard ----------

    /// Write `src` to a temp config file and return its path (the dir is leaked for the
    /// test process lifetime — these are small, throwaway scratch files).
    fn temp_config(tag: &str, src: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("afkd-reload-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let path = dir.join("afkd.conf");
        std::fs::write(&path, src).expect("write config");
        path
    }

    #[test]
    fn build_reload_is_ready_for_a_valid_edited_tree() {
        // A well-formed, unconfined reload builds Ready through the same construction
        // path `run`/`validate` take, against the retained (no-confiner) chokepoint.
        let path = temp_config(
            "ready",
            r#"service s { root "/repo" trigger interval { every "1s" } on_trigger { run_cmd "true" } }"#,
        );
        let groups = ChildProcessGroups::new();
        match build_reload(&path, &groups, None, None).expect("loads + builds") {
            ReloadBuild::Ready { config, services } => {
                assert_eq!(config.services.len(), 1);
                assert_eq!(services.len(), 1);
            }
            ReloadBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn build_reload_refuses_when_a_reload_newly_needs_a_confiner_the_chokepoint_lacks() {
        // Feedback #1: a `new()` (no-confiner) chokepoint + a reload that adds an
        // `in_sandbox` is REFUSED at reload time — either the unhonorable-sandbox refusal
        // (no bwrap) or the confiner-presence refusal (bwrap present but the running
        // chokepoint has none). Either way the last-good is untouched (no Ready).
        let path = temp_config(
            "needs-confiner",
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              root "/repo"
              trigger interval { every "1s" }
              on_trigger { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let groups = ChildProcessGroups::new(); // started without a confiner
        let build = build_reload(&path, &groups, None, None).expect("loads");
        assert!(
            matches!(build, ReloadBuild::Refused(_)),
            "a reload that newly needs a confiner the chokepoint lacks must be refused"
        );
    }

    #[test]
    fn build_reload_is_ready_for_an_unconfined_reload_on_a_confiner_chokepoint() {
        // An unconfined reload on a confiner-installed chokepoint is honorable: the empty
        // policy composes to identity and the installed confiner is never consulted.
        let path = temp_config(
            "unconfined-on-confiner",
            r#"service s { root "/repo" trigger interval { every "1s" } on_trigger { run_cmd "true" } }"#,
        );
        let groups = ChildProcessGroups::with_confiner(Box::new(afkd_bwrap::BwrapConfiner));
        match build_reload(&path, &groups, None, None).expect("loads + builds") {
            ReloadBuild::Ready { .. } => {}
            ReloadBuild::Refused(why) => panic!("unexpected refusal: {why}"),
        }
    }

    #[test]
    fn build_reload_is_ready_when_a_confiner_is_installed_and_still_needed() {
        // A sandboxed reload on a confiner-installed chokepoint is Ready — but only when
        // a backend is actually available on this host (selection probes it). Gated on
        // the live probe so the test is correct on a host without bwrap too.
        let path = temp_config(
            "confiner-needed",
            r#"
            sandbox repo-only { network none; read_write "/repo" }
            service s {
              root "/repo"
              trigger interval { every "1s" }
              on_trigger { in_sandbox repo-only { run_cmd "true" } }
            }
            "#,
        );
        let groups = ChildProcessGroups::with_confiner(Box::new(afkd_bwrap::BwrapConfiner));
        let build = build_reload(&path, &groups, None, None).expect("loads");
        if bwrap_available() {
            assert!(
                matches!(build, ReloadBuild::Ready { .. }),
                "honorable confinement builds"
            );
        } else {
            // No backend on this host: selection refuses regardless of the installed one.
            assert!(matches!(build, ReloadBuild::Refused(_)));
        }
    }

    #[test]
    fn build_reload_propagates_a_config_error() {
        // A malformed reload surfaces the structured ConfigError (exit-1 path), not a
        // Refused — the load layer fails before confiner selection.
        let path = temp_config("bad", r#"service s { trigger bogus { } }"#);
        let groups = ChildProcessGroups::new();
        // `ReloadBuild` is not `Debug` (it carries built services), so match rather than
        // `expect_err`.
        match build_reload(&path, &groups, None, None) {
            Err(ConfigError::UnknownKind { role, .. }) => assert_eq!(role, "trigger"),
            Err(other) => panic!("unexpected error kind: {other:?}"),
            Ok(_) => panic!("a malformed reload must surface a ConfigError, not build"),
        }
    }

    // --- ADR-0028 cold reload: pure reconcile + effective-def drift ------------

    /// Build a config-of-record from `src` (empty recipe map — `reconcile` reads only
    /// the config + the running set).
    fn cor(src: &str) -> ConfigOfRecord {
        ConfigOfRecord {
            config: load_src(src),
            recipes: HashMap::new(),
        }
    }

    /// A running set from the given names.
    fn running(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn reconcile_new_id_is_added() {
        // A brand-new id (not in old, not running) is `added` (inserted as Stopped).
        let old = cor(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        let new = load_src(
            r#"
            service a { trigger interval { } on_trigger { run_cmd "x" } }
            service b { trigger interval { } on_trigger { run_cmd "y" } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.added, vec!["b"]);
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.orphaned.is_empty() && r.adopted.is_empty());
    }

    #[test]
    fn reconcile_present_in_both_replaces_recipe() {
        let old = cor(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        let new = load_src(r#"service a { trigger interval { } on_trigger { run_cmd "x2" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.added.is_empty() && r.orphaned.is_empty());
    }

    #[test]
    fn reconcile_removed_running_id_is_orphaned() {
        // An id removed from the config but still running is `orphaned` (kept running).
        let old = load_src(
            r#"
            service a { trigger interval { } on_trigger { run_cmd "x" } }
            service b { trigger interval { } on_trigger { run_cmd "y" } }
            "#,
        );
        let old = ConfigOfRecord {
            config: old,
            recipes: HashMap::new(),
        };
        let new = load_src(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        assert_eq!(r.orphaned, vec!["b"]);
        assert_eq!(r.replaced, vec!["a"]);
        // A removed id that is NOT running is simply gone — never orphaned.
        let r2 = reconcile(&old, &new, &running(&["a"]));
        assert!(r2.orphaned.is_empty());
    }

    #[test]
    fn reconcile_returning_id_adopts_the_orphan_without_duplicate() {
        // A returning id (back in the config) that is still running as an orphan is
        // `adopted` (re-bound), never `added` — so no duplicate is inserted.
        let old = cor(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        // `b` is running (a prior orphan) but absent from old.cor.config; the reload re-adds it.
        let new = load_src(
            r#"
            service a { trigger interval { } on_trigger { run_cmd "x" } }
            service b { trigger interval { } on_trigger { run_cmd "y" } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        assert_eq!(r.adopted, vec!["b"]);
        assert!(
            r.added.is_empty(),
            "a returning running id is adopted, not added"
        );
    }

    #[test]
    fn reconcile_effective_def_drift_via_the_service_block_marks_stale() {
        // An edit to a running service's own body drifts its effective def → stale.
        let old = cor(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        let new = load_src(r#"service a { trigger interval { } on_trigger { run_cmd "EDITED" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.stale, vec!["a"]);
        // The same edit on a STOPPED service is never stale (running-only).
        let r2 = reconcile(&old, &new, &running(&[]));
        assert!(r2.stale.is_empty(), "stale is running-only");
    }

    #[test]
    fn reconcile_effective_def_drift_via_a_shared_agent_marks_every_referencing_service_stale() {
        // Editing a SHARED agent drifts the effective def of every running service that
        // references it — even though the service blocks themselves are byte-identical.
        let old = cor(r#"
            agent shared { worker claude { model opus } }
            service a { trigger interval { } on_trigger { run_agent shared } }
            service b { trigger interval { } on_trigger { run_agent shared } }
            "#);
        let new = load_src(
            r#"
            agent shared { worker claude { model sonnet } }
            service a { trigger interval { } on_trigger { run_agent shared } }
            service b { trigger interval { } on_trigger { run_agent shared } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        let mut stale = r.stale.clone();
        stale.sort();
        assert_eq!(
            stale,
            vec!["a", "b"],
            "both referencing services drift via the shared agent"
        );
    }

    #[test]
    fn reload_flipping_autostart_on_a_running_service_does_not_stop_it() {
        // ADR-0043: `autostart` is initial-state-only. A reload that flips a RUNNING
        // service's `autostart` to `false` puts it in `replaced` — never
        // `added`/`orphaned` — so the reload issues no stop and no start (it never stops
        // a running service).
        let old = cor(
            r#"service svc { autostart true trigger interval { } on_trigger { run_cmd "x" } }"#,
        );
        let new = load_src(
            r#"service svc { autostart false trigger interval { } on_trigger { run_cmd "x" } }"#,
        );
        let r = reconcile(&old, &new, &running(&["svc"]));
        assert_eq!(r.replaced, vec!["svc"]);
        assert!(
            r.added.is_empty() && r.orphaned.is_empty(),
            "an autostart edit is neither an add nor an orphan"
        );
        assert_eq!(
            r.stale,
            vec!["svc"],
            "flipping autostart drifts the effective def → stale (but not stopped)"
        );
    }

    #[test]
    fn reconcile_unchanged_running_service_is_not_stale() {
        // An identical reload of a running service is replaced but NOT stale (no drift).
        let old = cor(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        let new = load_src(r#"service a { trigger interval { } on_trigger { run_cmd "x" } }"#);
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.replaced, vec!["a"]);
        assert!(
            r.stale.is_empty(),
            "an unchanged running service is not stale"
        );
    }
}
