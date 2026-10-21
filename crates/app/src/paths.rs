//! afkd's directory vocabulary — which of afkd's two directories a file belongs
//! to, and how the leaves beneath them are spelled.
//!
//! afkd owns two directories, one per XDG base-directory family (ADR-0075): the
//! **config** dir the operator hand-edits ([`config_dir`]) and the **state** dir afkd
//! rewrites live ([`state_dir`]), which the run corpus grows under too. This module
//! owns their resolution — the single place any of the four environment variables is
//! read ([`family_dir`]), and the one place the systemd user-unit directory is resolved
//! for `self-uninstall` ([`systemd_user_unit_dir`]) — plus the entry filename
//! ([`ENTRY_FILENAME`]) and the retired one the first-run seed stays away from
//! ([`RETIRED_ENTRY_FILENAME`]), the user-skills
//! leaf ([`SKILLS_SUBDIR_LEAF`]), the installed-plugin leaf ([`PLUGINS_SUBDIR_LEAF`]), the
//! runs leaf ([`RUNS_LEAF`]), the state filenames, the `<config dir>/daemon.afkd` default
//! resolver ([`default_config_path`]), and the structured
//! [`DefaultConfigPathError::HomeUnset`] fault — the config-path concern the
//! `bootstrap` split leaned on but did not own (it imports these from here).
//!
//! The *project*-relative `.afkd` ([`crate::PROJECT_SKILLS_SUBDIR`],
//! [`crate::PROJECT_RUNS_SUBDIR`]) is a deliberately separate namespace (ADR-0019)
//! and stays in `lib.rs` — it names a project tree, not one of afkd's own
//! directories, and the two are not shared.

use std::path::PathBuf;

/// The `afkd` leaf appended to an `$XDG_*_HOME` base (ADR-0075): with
/// `$XDG_STATE_HOME=/x` afkd's state dir is `/x/afkd`. Not appended to `$AFKD_HOME`,
/// which names afkd's directory itself and is used verbatim.
const AFKD_LEAF: &str = "afkd";

/// One of afkd's two directories (ADR-0075) — which XDG base-directory family a
/// path belongs to. Each has exactly one `$XDG_*_HOME` variable and one
/// `$HOME`-relative default; [`family_dir`] resolves them both through one
/// precedence, so no call site joins a leaf onto an anchor.
///
/// `pub` because [`DefaultConfigPathError::HomeUnset`] carries one: a fault that
/// crosses the `anyhow` boundary must say *which* directory could not be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// `~/.config/afkd` — `daemon.afkd` and its packages, `top.afkd`, `skills/`,
    /// `plugins/`. The
    /// operator's own files: hand-edited, worth backing up, never rewritten by afkd
    /// (beyond the fill-missing config seed).
    Config,
    /// `~/.local/state/afkd` — the run lock, the control socket, `status.json`,
    /// `claims.json`, `codex-sessions.json`, the daemon log and the run corpus under
    /// [`RUNS_LEAF`]. afkd's own, machine-local, rewritten every few seconds; the
    /// corpus is the actions history the XDG spec files under this family too.
    State,
}

impl Family {
    /// The XDG base-directory variable that relocates **this family only**
    /// (ADR-0075): each moves its own family and leaves the other where it is.
    const fn xdg_var(self) -> &'static str {
        match self {
            Family::Config => "XDG_CONFIG_HOME",
            Family::State => "XDG_STATE_HOME",
        }
    }

    /// The family's `$HOME`-relative default (the XDG spec's own defaults, with
    /// afkd's leaf already appended) — the last resort when no `$AFKD_HOME` and no
    /// `$XDG_*_HOME` is set.
    const fn home_relative(self) -> &'static str {
        match self {
            Family::Config => ".config/afkd",
            Family::State => ".local/state/afkd",
        }
    }
}

impl std::fmt::Display for Family {
    /// How a fault names the directory it could not resolve: the family noun plus
    /// its default spelling, so the operator sees the place afkd was reaching for.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let noun = match self {
            Family::Config => "config",
            Family::State => "state",
        };
        write!(f, "afkd's {noun} directory (~/{})", self.home_relative())
    }
}

/// The bare filename of the config's entry file (ADR-0020 §2, ADR-0075, lang-v2 §3.2):
/// the `daemon.afkd` in `~/.config/afkd/daemon.afkd`, named for what it configures — the
/// daemon; its directory is `package main`. It **keeps** a name that says afkd, in its
/// extension, where the state files dropped theirs — it is typed on the command line as an
/// explicit `[PATH]`, the one case where the leaf really does travel without its directory.
pub(crate) const ENTRY_FILENAME: &str = "daemon.afkd";

/// The v1 entry file, which afkd never reads (lang-v2 §3.2). While one sits in the
/// config dir the first-run seed writes nothing, so a home that was not moved to v2 fails
/// to load naming [`ENTRY_FILENAME`] rather than starting on a starter config.
pub(crate) const RETIRED_ENTRY_FILENAME: &str = "afkd.conf";

/// The failure to resolve one of afkd's two directories because no anchor is set
/// (ADR-0075).
///
/// afkd's directories are resolved from `$AFKD_HOME`, the family's `$XDG_*_HOME`, or
/// `$HOME` ([`family_dir`]). When none of the three is set there is nothing to anchor
/// them to, so forming the path is a hard, structured fault rather than a silent
/// fall-back to a relative one. (`$AFKD_HOME` is the `$HOME`-less escape hatch and
/// names afkd's directory itself; an explicit `[PATH]` positional only overrides
/// *which* file `run` loads, not whether a directory is required.)
///
/// Home/XDG-path resolution is an **app** concern, so this fault lives here beside
/// [`default_config_path`] — not in the `$HOME`-blind config core (ADR-0020 §7). It is
/// `pub` and implements [`std::error::Error`] so it propagates through the binary's
/// `anyhow` boundary and the CLI's render layer can downcast it onto the same config
/// banner (exit 1) the config faults use.
#[derive(Debug, thiserror::Error)]
pub enum DefaultConfigPathError {
    /// No anchor is set — neither `$AFKD_HOME`, nor the family's `$XDG_*_HOME`, nor
    /// `$HOME` (ADR-0075) — so the directory in `family` cannot be formed. The message
    /// is the shared [`anchor_unset`] sentence, which names all three vars, describes
    /// `$AFKD_HOME` as afkd's own directory, and names the directory that could not be
    /// resolved (this variant is reused across two families, so the payload is what
    /// lets it).
    #[error("{}", anchor_unset(*family))]
    HomeUnset {
        /// Which of afkd's two directories could not be resolved.
        family: Family,
    },
}

/// The one sentence every `HomeUnset` fault in the tree opens with (ADR-0075): the
/// three anchors that could have resolved `family`, and the directory that therefore
/// could not be formed. The five faults — [`DefaultConfigPathError`],
/// [`crate::BootstrapError`], [`crate::UnpackSkillsError`],
/// [`crate::InstanceLockError`] and [`crate::TraceReadError`] — each append their own
/// tail ("to seed it", "to lock", …), so the operator always reads the same opening
/// and one sentence about what afkd was about to do.
///
/// `$AFKD_HOME` is described as **afkd's own directory**, not as a `$HOME`
/// replacement: setting it puts both families flat in that one directory.
pub(crate) fn anchor_unset(family: Family) -> String {
    format!(
        "no afkd directory anchor is set — neither $AFKD_HOME (afkd's own directory) nor \
         ${} nor $HOME is set to a non-empty path; cannot resolve {family}",
        family.xdg_var()
    )
}

/// The default main-config path, the absolute `<config dir>/daemon.afkd` (ADR-0075),
/// shared by `run`/`validate`/`doctor` when no explicit `[PATH]` positional
/// (ADR-0018) is given. The config dir is resolved at run time by [`config_dir`];
/// when no anchor is set the default cannot be formed and this returns a structured
/// [`DefaultConfigPathError::HomeUnset`], so a missing anchor is a clear fault (the
/// CLI renders it through the one config banner ⇒ exit 1) rather than a silent
/// fall-back to a relative path. The CLI carries no `$HOME`/XDG knowledge — that all
/// lives here (ADR-0020 §7).
pub fn default_config_path() -> Result<PathBuf, DefaultConfigPathError> {
    let config_dir = config_dir().ok_or(DefaultConfigPathError::HomeUnset {
        family: Family::Config,
    })?;
    Ok(config_dir.join(ENTRY_FILENAME))
}

/// afkd's **config** directory, the absolute `~/.config/afkd` by default (ADR-0075):
/// the main config, the fragments it `include`s, and the user's `skills/` tier
/// (search root 2, ADR-0017 §5). The operator's own files — the bootstrap seeds the
/// config here and nothing else in afkd writes to this family.
pub(crate) fn config_dir() -> Option<PathBuf> {
    family_dir(Family::Config)
}

/// afkd's **state** directory, the absolute `~/.local/state/afkd` by default
/// (ADR-0075): the per-home daemon runtime files — the run lock (ADR-0058), the
/// control socket (ADR-0060), the status snapshot and claim journal (ADR-0059), the
/// codex session map (ADR-0067) and the daemon log (ADR-0065) — plus the run corpus
/// under [`RUNS_LEAF`]. These are per-*directory*, not per-config: only one afkd
/// supervises a given state dir at a time (the run lock), so they never collide.
pub(crate) fn state_dir() -> Option<PathBuf> {
    family_dir(Family::State)
}

/// The `runs` leaf under afkd's **state** directory (ADR-0050 §2/§6b, ADR-0075
/// corrected): the persistent `<state dir>/runs/<service-name>/` under which each
/// run's per-run dir (which holds its `run.log`) is created, so runs collect
/// centrally instead of scattering across each service's `work_dir`. It is an
/// actions history — the XDG spec's own example of state — and `runs_dir` is how it
/// relocates alone: a top-level directive that overrides the whole base wholesale,
/// used verbatim without this leaf — see
/// [`crate::runs_base`]. Deliberately **not** shared with the project-relative
/// [`crate::PROJECT_RUNS_SUBDIR`]: that is ADR-0019's per-project namespace and does
/// not move with afkd's home.
pub(crate) const RUNS_LEAF: &str = "runs";

/// The run-lock filename, `~/.local/state/afkd/lock` (ADR-0058/0059): an advisory
/// `flock` a headless run holds for its lifetime, carrying the holder's pid, so a
/// second `afkd` on the same state dir refuses and `afkd status` can read liveness +
/// pid. No ADR-0059 *state* file carries an `afkd.` prefix — the directory is already
/// named `afkd`. Only the config's entry keeps a name that says afkd
/// ([`ENTRY_FILENAME`]), because it is typed on the command line.
pub(crate) const RUN_LOCK_FILENAME: &str = "lock";

/// The status-snapshot filename, `~/.local/state/afkd/status.json` (ADR-0059): the
/// running daemon's last-written per-service state, which `afkd status` renders.
pub(crate) const STATUS_FILENAME: &str = "status.json";

/// The claim-journal filename, `~/.local/state/afkd/claims.json` (ADR-0059): the
/// in-flight forge `unit_key`s a run is mid-run on, so a crashed run's abandoned
/// claims are released (unclaimed) on the next start.
pub(crate) const CLAIM_JOURNAL_FILENAME: &str = "claims.json";

/// The due-journal filename, `~/.local/state/afkd/due.json` (`catch_up`): the next-due
/// instant of each timed service that opted in, so a schedule survives the daemon not
/// running — one missed occurrence is made up, and an `interval` restart no longer starts
/// its period over. In the same state family as the run lock / status snapshot / claim
/// journal, and de-stuttered like them (no `afkd.` stem — the directory already says it).
pub(crate) const DUE_JOURNAL_FILENAME: &str = "due.json";

/// The codex session-map filename, `~/.local/state/afkd/codex-sessions.json`
/// (ADR-0067): the codex worker provider's `<service>/<agent>/<key>` →
/// conversation-thread-id map. Codex mints its own conversation ids and cannot be told
/// one, so resuming a conversation across runs means remembering the id — the
/// provider-owned map ADR-0067 anticipated for a second worker. In the same state
/// family as the run lock / status snapshot / claim journal, and de-stuttered like
/// them (no `afkd.` stem — the directory already says it).
pub(crate) const CODEX_SESSIONS_FILENAME: &str = "codex-sessions.json";

/// The control-socket filename, `~/.local/state/afkd/sock` (ADR-0060 §4, amended by
/// ADR-0075): the unix-domain listener a running daemon hosts for `afkd top` to attach
/// to, in the same state family as the run lock / status snapshot / claim journal.
///
/// It **dropped** the `afkd.` stem ADR-0060 gave it. That stem was justified by the
/// name being read *outside* `.afkd/` — in `ss -lx` / `lsof`, in the no-daemon refusal,
/// and in the `socket bound: path=` line — where the old dotfolder gave no context. The
/// split killed that premise: the containing directory is now literally named `afkd`
/// (or is afkd's own flat `$AFKD_HOME`), and all four of those readers show the full
/// path anyway. So it de-stutters like the state files beside it, and the stem rule has
/// exactly one member left: [`ENTRY_FILENAME`].
pub(crate) const SOCKET_FILENAME: &str = "sock";

/// The daemon-log filename, `~/.local/state/afkd/daemon.log` (ADR-0065): afkd's own
/// always-on transcript — start/exit/signals/reloads/lifecycle/client events — rotated
/// to [`DAEMON_LOG_OLD_FILENAME`] on each start. A **new** file (no legacy alias), the
/// sibling of the run lock / status snapshot / claim journal / control socket.
/// De-stuttered like the rest of the state files (the directory already says "afkd").
pub(crate) const DAEMON_LOG_FILENAME: &str = "daemon.log";

/// The rotated previous-life daemon log, `~/.local/state/afkd/daemon.log.old`
/// (ADR-0065): each start renames the current [`DAEMON_LOG_FILENAME`] here before
/// opening a fresh one, so the current life and the one before it are always on disk
/// and the log cannot grow unbounded.
pub(crate) const DAEMON_LOG_OLD_FILENAME: &str = "daemon.log.old";

/// The bare `skills` leaf under afkd's **config** directory — search root 2
/// (ADR-0017 §5): the user's personal, machine-local skills, at
/// `~/.config/afkd/skills`. Hand-edited content the operator owns, so it sits in the
/// config family beside `daemon.afkd`, not with the state files.
///
/// The bootstrap does **not** create it (ADR-0062 §13), and never seeds or
/// overwrites it — it exists only once `afkd unpack-skills` or the user puts
/// content there, and resolution skips it while absent. Bundled
/// skills are sourced from the binary at run time (a virtual lowest-precedence
/// root, ADR-0062 amendment) and an override placed here always wins; `afkd
/// unpack-skills` writes the full bundled set into this tier on demand.
pub(crate) const SKILLS_SUBDIR_LEAF: &str = "skills";

/// The bare `plugins` leaf under afkd's **config** directory (ADR-0082 §9) — the
/// installed-plugin root, at `~/.config/afkd/plugins`, holding one directory per
/// installed plugin (`<name>/afkd-plugin.toml` plus whatever that manifest names).
///
/// A leaf on the **config** family for the same reason [`SKILLS_SUBDIR_LEAF`] is
/// (ADR-0017 root 2): an installed plugin is the operator's own machine-local content,
/// hand-placed or fetched on demand, never something afkd rewrites live. Resolving it
/// through [`family_dir`] rather than a new environment variable is what makes a
/// systemd unit's `Environment=AFKD_HOME=/var/lib/afkd` carry the plugins along with
/// everything else. Deliberately **not** on the state family: ADR-0075 retired the data
/// family, and a root spelled under `.local/share` reddens the tree-wide sweep.
///
/// Like the skills tier, nothing creates it: it exists once a plugin is installed, and
/// discovery over an absent root yields no plugins and no fault.
pub(crate) const PLUGINS_SUBDIR_LEAF: &str = "plugins";

/// Resolve one of afkd's two directories (ADR-0075) — the **single** place any of
/// the four environment variables is read.
///
/// Precedence, identical for both families:
/// 1. `$AFKD_HOME` when set, non-blank and **absolute** → that path **verbatim**, for
///    every family: the collapse-everything-flat override, which is how the parallel
///    e2e suite runs several daemons under one uid and how the packaged unit gets one
///    `StateDirectory`. No leaf is appended and no dot-directory is nested inside it —
///    it names afkd's directory itself, not a `$HOME` stand-in.
/// 2. else the family's own `$XDG_*_HOME` when set, non-blank and **absolute** →
///    `<that>/afkd`, relocating that family alone.
/// 3. else `$HOME` when set and non-blank → the family's `home_relative` default.
/// 4. else `None` — no anchor, which every caller turns into its own `HomeUnset` fault
///    (or, for the user skills root, simply omits).
///
/// A **relative** `$AFKD_HOME`/`$XDG_*_HOME` counts as **unset** and falls through: the
/// XDG spec requires it, and it is the same defensive rule the blank check applies. An
/// **empty or whitespace-only** value of any of the four likewise counts as unset (so a
/// stray empty `$HOME` no longer drops a tree into the CWD). `$HOME` itself keeps only
/// the blank rule — it is not required to be absolute, as before.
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

/// A var's value when it is set, non-blank **and absolute**, else `None` — a relative
/// anchor is no anchor.
fn absolute(var: &str) -> Option<PathBuf> {
    non_blank(var).filter(|p| p.is_absolute())
}

/// The directory a **user** systemd unit is written to, `~/.config/systemd/user` by
/// default — where `afkd self-uninstall` looks for a unit that runs afkd. It is not one of
/// afkd's directories, so `$AFKD_HOME` plays no part: systemd itself reads
/// `$XDG_CONFIG_HOME`, under the same absolute-and-non-blank rule [`family_dir`] applies,
/// else `$HOME/.config`. `None` with neither set.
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
