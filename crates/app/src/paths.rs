//! afkd's directory vocabulary: the config directory the operator edits and the state
//! directory afkd rewrites live, one per XDG family, resolved here, the one place their
//! environment variables are read, plus the leaves and filenames beneath them. The project
//! `.afkd` namespace is separate and stays in `lib.rs`.

use std::path::PathBuf;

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
    /// `~/.local/state/afkd`: the lock, socket, status and journals, the daemon log, and the
    /// run corpus under [`RUNS_LEAF`], rewritten live.
    State,
}

impl Family {
    /// The XDG variable that relocates this family alone.
    const fn xdg_var(self) -> &'static str {
        match self {
            Family::Config => "XDG_CONFIG_HOME",
            Family::State => "XDG_STATE_HOME",
        }
    }

    /// The family's `$HOME`-relative default, afkd's leaf appended.
    const fn home_relative(self) -> &'static str {
        match self {
            Family::Config => ".config/afkd",
            Family::State => ".local/state/afkd",
        }
    }
}

impl std::fmt::Display for Family {
    /// The family noun and its default spelling, so a fault shows where afkd was reaching.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let noun = match self {
            Family::Config => "config",
            Family::State => "state",
        };
        write!(f, "afkd's {noun} directory (~/{})", self.home_relative())
    }
}

/// The config's entry filename. Unlike the state files it says afkd, in its extension: it is
/// typed on the command line, the one leaf that travels without its directory.
pub(crate) const ENTRY_FILENAME: &str = "daemon.afkd";

/// The v1 entry file, never read. While one is present the first-run seed writes nothing, so
/// an unmigrated home fails naming [`ENTRY_FILENAME`] rather than running a starter config.
pub(crate) const RETIRED_ENTRY_FILENAME: &str = "afkd.conf";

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
pub(crate) fn anchor_unset(family: Family) -> String {
    format!(
        "no afkd directory anchor is set — neither $AFKD_HOME (afkd's own directory) nor \
         ${} nor $HOME is set to a non-empty path; cannot resolve {family}",
        family.xdg_var()
    )
}

/// The default main-config path, `<config dir>/daemon.afkd`, for `run`, `validate` and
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
pub(crate) fn config_dir() -> Option<PathBuf> {
    family_dir(Family::Config)
}

/// afkd's state directory, `~/.local/state/afkd` by default. Its files are per directory,
/// and the run lock keeps one afkd per directory.
pub(crate) fn state_dir() -> Option<PathBuf> {
    family_dir(Family::State)
}

/// The `runs` leaf under the state directory, where each service's run dirs collect. A
/// `runs_dir` directive relocates the whole base, used verbatim.
pub(crate) const RUNS_LEAF: &str = "runs";

/// The run-lock filename: a `flock` a headless run holds, carrying its pid, so a second afkd
/// refuses and `afkd status` reads liveness.
pub(crate) const RUN_LOCK_FILENAME: &str = "lock";

/// The status-snapshot filename.
pub(crate) const STATUS_FILENAME: &str = "status.json";

/// The claim-journal filename.
pub(crate) const CLAIM_JOURNAL_FILENAME: &str = "claims.json";

/// The due-journal filename.
pub(crate) const DUE_JOURNAL_FILENAME: &str = "due.json";

/// The codex session-map filename: codex mints its own conversation ids, so resuming one
/// across runs means remembering it.
pub(crate) const CODEX_SESSIONS_FILENAME: &str = "codex-sessions.json";

/// The control-socket filename.
pub(crate) const SOCKET_FILENAME: &str = "sock";

/// The daemon-log filename, rotated to [`DAEMON_LOG_OLD_FILENAME`] on each start.
pub(crate) const DAEMON_LOG_FILENAME: &str = "daemon.log";

/// The previous life's daemon log, so the log never grows unbounded.
pub(crate) const DAEMON_LOG_OLD_FILENAME: &str = "daemon.log.old";

/// The `skills` leaf under the config directory: the user's skills tier. Nothing creates it;
/// resolution skips it while absent, and an override placed here always wins.
pub(crate) const SKILLS_SUBDIR_LEAF: &str = "skills";

/// The `plugins` leaf under the config directory, one directory per installed plugin. On the
/// config family, so `AFKD_HOME=/var/lib/afkd` carries the plugins along. Nothing creates it.
pub(crate) const PLUGINS_SUBDIR_LEAF: &str = "plugins";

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
pub(crate) fn systemd_user_unit_dir() -> Option<PathBuf> {
    user_unit_dir_from(absolute("XDG_CONFIG_HOME"), non_blank("HOME"))
}

/// The env-free core of [`systemd_user_unit_dir`], over the two already-filtered values.
fn user_unit_dir_from(xdg_config: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let base = xdg_config.or_else(|| home.map(|home| home.join(".config")))?;
    Some(base.join("systemd").join("user"))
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
