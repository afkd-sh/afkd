//! afkd's directory vocabulary: the config directory the operator edits and the state
//! directory afkd rewrites live, one per XDG family, resolved here, the one place their
//! environment variables are read, plus the leaves and filenames beneath them. The project
//! `.afkd` namespace is separate and stays in the daemon's `afkd_app`.

use std::path::{Path, PathBuf};

/// The `afkd` leaf appended to an `$XDG_*_HOME` base; never to `$AFKD_HOME`, which names
/// afkd's directory itself.
const AFKD_LEAF: &str = "afkd";

/// One of afkd's two directories. `pub`, since [`DefaultConfigPathError::HomeUnset`] says
/// which could not be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// `~/.config/afkd`: the operator's own files, never rewritten by afkd beyond the
    /// fill-missing config seed.
    Config,
    /// `~/.local/state/afkd`: the lock, socket, status and journals, the daemon log, the
    /// credential file, the run corpus under [`RUNS_LEAF`] and each installed plugin's own
    /// directory under [`PLUGIN_STATE_LEAF`], rewritten live.
    State,
}

impl Family {
    /// The XDG variable that relocates this family alone.
    const fn xdg_var(self) -> &'static str {
        match self {
            Self::Config => "XDG_CONFIG_HOME",
            Self::State => "XDG_STATE_HOME",
        }
    }

    /// The family's `$HOME`-relative default, afkd's leaf appended.
    const fn home_relative(self) -> &'static str {
        match self {
            Self::Config => ".config/afkd",
            Self::State => ".local/state/afkd",
        }
    }
}

impl std::fmt::Display for Family {
    /// The family noun and its default spelling, so a fault shows where afkd was reaching.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let noun = match self {
            Self::Config => "config",
            Self::State => "state",
        };
        write!(f, "afkd's {noun} directory (~/{})", self.home_relative())
    }
}

/// The config's entry filename, named for the daemon it configures, in the language's extension
/// (reference §12.2).
pub const ENTRY_FILENAME: &str = "daemon.afk";

/// The v1 entry file, never read. While one is present the first-run seed writes nothing, so
/// an unmigrated home fails naming [`ENTRY_FILENAME`] rather than running a starter config.
pub const RETIRED_ENTRY_FILENAME: &str = "afkd.conf";

/// No anchor is set to resolve one of afkd's directories: a hard fault rather than a silent
/// relative path. `pub`, so the CLI renders it on the config banner.
#[derive(Debug, thiserror::Error)]
pub enum DefaultConfigPathError {
    /// No anchor for `family`'s directory.
    #[error("{}", anchor_unset(*family))]
    HomeUnset {
        /// Which of afkd's two directories could not be resolved.
        family: Family,
    },
}

/// The sentence every `HomeUnset` fault opens with, before its own tail ("to seed it", "to
/// lock"): the three anchors that could have resolved `family`. `$AFKD_HOME` is described
/// as afkd's own directory, since setting it puts both families flat in it.
#[must_use]
pub fn anchor_unset(family: Family) -> String {
    format!(
        "no afkd directory anchor is set — neither $AFKD_HOME (afkd's own directory) nor \
         ${} nor $HOME is set to a non-empty path; cannot resolve {family}",
        family.xdg_var()
    )
}

/// The default main-config path, `<config dir>/daemon.afk`, for `run`, `validate` and
/// `doctor` without a `[PATH]`.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the config directory cannot be named.
pub fn default_config_path() -> Result<PathBuf, DefaultConfigPathError> {
    let config_dir = config_dir().ok_or(DefaultConfigPathError::HomeUnset {
        family: Family::Config,
    })?;
    Ok(config_dir.join(ENTRY_FILENAME))
}

/// afkd's config directory, `~/.config/afkd` by default.
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    family_dir(Family::Config)
}

/// afkd's state directory, `~/.local/state/afkd` by default. Its files are per directory,
/// and the run lock keeps one afkd per directory.
#[must_use]
pub fn state_dir() -> Option<PathBuf> {
    family_dir(Family::State)
}

/// The `runs` leaf under the state directory, where each service's run dirs collect. A
/// `runs_dir` directive relocates the whole base, used verbatim.
pub const RUNS_LEAF: &str = "runs";

/// The run-lock filename: a `flock` a headless run holds, carrying its pid, so a second afkd
/// refuses and `afkd status` reads liveness.
pub const RUN_LOCK_FILENAME: &str = "lock";

/// The status-snapshot filename.
pub const STATUS_FILENAME: &str = "status.json";

/// The claim-journal filename.
pub const CLAIM_JOURNAL_FILENAME: &str = "claims.json";

/// The due-journal filename.
pub const DUE_JOURNAL_FILENAME: &str = "due.json";

/// The credential-file filename: the organization this machine is joined to, and the
/// credential it joined with. Absent while the machine runs its own files.
pub const CLOUD_FILENAME: &str = "cloud.json";

/// The codex session-map filename: codex mints its own conversation ids, so resuming one
/// across runs means remembering it.
pub const CODEX_SESSIONS_FILENAME: &str = "codex-sessions.json";

/// The control-socket filename.
pub const SOCKET_FILENAME: &str = "sock";

/// The daemon-log filename, rotated to [`DAEMON_LOG_OLD_FILENAME`] on each start.
pub const DAEMON_LOG_FILENAME: &str = "daemon.log";

/// The previous life's daemon log, so the log never grows unbounded.
pub const DAEMON_LOG_OLD_FILENAME: &str = "daemon.log.old";

/// The `skills` leaf under the config directory: the user's skills tier. Nothing creates it;
/// resolution skips it while absent, and an override placed here always wins.
pub const SKILLS_SUBDIR_LEAF: &str = "skills";

/// The `plugins` leaf under the config directory, one directory per installed plugin. On the
/// config family, so `AFKD_HOME=/var/lib/afkd` carries the plugins along. Nothing creates it.
pub const PLUGINS_SUBDIR_LEAF: &str = "plugins";

/// The `plugin-state` leaf under the state directory, holding each installed plugin's own
/// directory at its install name, `plugin-state/@acme/kanban`, which every child of the plugin
/// is handed. A leaf of its own rather than [`PLUGINS_SUBDIR_LEAF`]: under `$AFKD_HOME` both
/// families are one directory, so `plugins/@acme/kanban` would be the plugin's install
/// directory itself, which `afkd update` swaps out whole and a confined child must not write.
pub const PLUGIN_STATE_LEAF: &str = "plugin-state";

/// Resolves one of afkd's two directories: an absolute `$AFKD_HOME` verbatim, flat for both
/// families; else the family's absolute `$XDG_*_HOME` plus `afkd`; else `$HOME`'s default;
/// else `None`. A relative or blank value counts as unset, as the XDG spec requires, so a
/// stray empty `$HOME` never drops a tree into the cwd.
fn family_dir(family: Family) -> Option<PathBuf> {
    if let Some(flat) = absolute("AFKD_HOME") {
        return Some(flat);
    }
    if let Some(base) = absolute(family.xdg_var()) {
        return Some(base.join(AFKD_LEAF));
    }
    non_blank("HOME").map(|home| home.join(family.home_relative()))
}

/// A var's value when it is set and not blank, else `None`.
fn non_blank(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
}

/// A var's value when set, non-blank and absolute: a relative anchor is no anchor.
fn absolute(var: &str) -> Option<PathBuf> {
    non_blank(var).filter(|p| p.is_absolute())
}

/// Where a user systemd unit is written, for `self-uninstall`. Not one of afkd's
/// directories, so `$AFKD_HOME` plays no part; systemd reads `$XDG_CONFIG_HOME`, else
/// `$HOME/.config`.
#[must_use]
pub fn systemd_user_unit_dir() -> Option<PathBuf> {
    user_unit_dir_from(absolute("XDG_CONFIG_HOME"), non_blank("HOME"))
}

/// The env-free core of [`systemd_user_unit_dir`], over the two already-filtered values.
fn user_unit_dir_from(xdg_config: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = xdg_config.or_else(|| home.map(|home| home.join(".config")))?;
    Some(base.join("systemd").join("user"))
}

/// The temp-dir leaf for a `persist_runs false` service's ephemeral scratch base, under
/// [`ephemeral_runs_base`]. Un-dotted: nothing under temp is a project tree.
pub const TEMP_RUNS_SUBDIR: &str = "afkd/runs";

/// The shared parent of every service's ephemeral scratch base, `<temp>/afkd/runs`, which the
/// daemon mints `persist_runs false` runs under, and `self-uninstall` and the run readers read.
#[must_use]
pub fn ephemeral_runs_base(temp: &Path) -> PathBuf {
    temp.join(TEMP_RUNS_SUBDIR)
}

/// The pid of the `afkd` supervising this state directory, or `None`: probes the `flock`
/// non-destructively, reading the pid only when contended.
#[must_use]
pub fn running_instance_pid() -> Option<u32> {
    running_instance_pid_at(&state_dir()?)
}

/// The env-free core of [`running_instance_pid`]: probe `<state dir>/lock`.
fn running_instance_pid_at(home: &Path) -> Option<u32> {
    let lock_path = home.join(RUN_LOCK_FILENAME);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(&lock_path)
        .ok()?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        Err(std::fs::TryLockError::WouldBlock) => read_lock_pid(&lock_path),
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// Reads the pid stamped in the run-lock file, `None` on any fault.
#[must_use]
pub fn read_lock_pid(lock_path: &Path) -> Option<u32> {
    std::fs::read_to_string(lock_path).ok()?.trim().parse().ok()
}

/// The status-snapshot path, `<state dir>/status.json`.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the state directory cannot be named.
pub fn status_file_path() -> Result<PathBuf, DefaultConfigPathError> {
    state_path(STATUS_FILENAME)
}

/// The control-socket path, `<state dir>/sock`, the default local endpoint.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the state directory cannot be named.
pub fn socket_path() -> Result<PathBuf, DefaultConfigPathError> {
    state_path(SOCKET_FILENAME)
}

/// The state file `leaf` under afkd's state directory.
///
/// # Errors
///
/// Returns [`DefaultConfigPathError::HomeUnset`] when the state directory cannot be named.
pub fn state_path(leaf: &str) -> Result<PathBuf, DefaultConfigPathError> {
    state_dir()
        .map(|state| state.join(leaf))
        .ok_or(DefaultConfigPathError::HomeUnset {
            family: Family::State,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_unit_dir_prefers_xdg_config_home_over_home() {
        assert_eq!(
            user_unit_dir_from(Some("/xdg/c".into()), Some("/home/tester".into())),
            Some(PathBuf::from("/xdg/c/systemd/user"))
        );
        assert_eq!(
            user_unit_dir_from(None, Some("/home/tester".into())),
            Some(PathBuf::from("/home/tester/.config/systemd/user"))
        );
        assert_eq!(user_unit_dir_from(None, None), None);
    }
}
