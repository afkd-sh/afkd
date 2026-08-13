//! afkd's home/config-path vocabulary — where afkd's home is and how the paths
//! beneath it are spelled.
//!
//! This module owns the `$AFKD_HOME` > `$HOME` anchor ([`home_dir`], ADR-0020 §9),
//! the home-relative `.afkd` subdir ([`AFKD_HOME_SUBDIR`]), the config filename
//! ([`CONFIG_FILENAME`]), the user-skills leaf ([`SKILLS_SUBDIR_LEAF`]), the
//! `<home>/.afkd/afkd.conf` default resolver ([`default_config_path`]), and the
//! structured [`DefaultConfigPathError::HomeUnset`] fault — the config-path concern
//! the `bootstrap` split leaned on but did not own (it imports these from here).
//!
//! The *project*-relative `.afkd` ([`crate::PROJECT_SKILLS_SUBDIR`]) is a
//! deliberately separate namespace (ADR-0019) and stays in `lib.rs` — the two
//! `.afkd`s name different roots and are not shared.

use std::path::PathBuf;

/// afkd's per-user home subdir under `$HOME` — the `.afkd` in
/// `~/.afkd/...` (ADR-0020 §2). The default config and the user's skills both
/// live beneath it; this constant centralizes the **home-relative** `.afkd`
/// spelling so it is not duplicated across those home-anchored paths. The
/// *project-relative* `.afkd` (in [`crate::PROJECT_SKILLS_SUBDIR`]) is a separate,
/// intentional namespace (ADR-0019) and is spelled there independently — the two
/// `.afkd`s name different roots and are deliberately not shared.
pub(crate) const AFKD_HOME_SUBDIR: &str = ".afkd";

/// The bare filename of the main configuration file (ADR-0020 §2): the
/// `afkd.conf` in `~/.afkd/afkd.conf`. The fixed name survives from the old
/// CWD-relative default; only its *location* moved to the `$HOME`-derived home.
pub(crate) const CONFIG_FILENAME: &str = "afkd.conf";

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

/// afkd's per-user home directory, the absolute `<home>/.afkd` (ADR-0020 §2) — the
/// anchor for the **per-home daemon runtime files**: the run lock (ADR-0058), the
/// status snapshot, and the claim journal (ADR-0059). Resolves the same
/// `$AFKD_HOME` > `$HOME` anchor as [`default_config_path`], so an unset home is the
/// same structured [`DefaultConfigPathError::HomeUnset`]. These files are per-*home*,
/// not per-config: only one afkd supervises a given home at a time (the run lock),
/// so they never collide.
pub(crate) fn afkd_home_dir() -> Result<PathBuf, DefaultConfigPathError> {
    let home = home_dir().ok_or(DefaultConfigPathError::HomeUnset)?;
    Ok(home.join(AFKD_HOME_SUBDIR))
}

/// The per-home run-lock filename, `~/.afkd/lock` (ADR-0058/0059): an advisory
/// `flock` a headless run holds for its lifetime, carrying the holder's pid, so a
/// second `afkd` in the same home refuses and `afkd status` can read liveness + pid.
/// No ADR-0059 *state* file carries an `afkd.` prefix — the directory already said it.
/// A name read *outside* `.afkd/` keeps the stem instead ([`SOCKET_FILENAME`], and the
/// config `afkd.conf` of ADR-0020 §2).
pub(crate) const RUN_LOCK_FILENAME: &str = "lock";

/// The per-home status-snapshot filename, `~/.afkd/status.json` (ADR-0059): the
/// running daemon's last-written per-service state, which `afkd status` renders.
pub(crate) const STATUS_FILENAME: &str = "status.json";

/// The per-home claim-journal filename, `~/.afkd/claims.json` (ADR-0059): the
/// in-flight forge `unit_key`s a run is mid-fire on, so a crashed run's abandoned
/// claims are released (unclaimed) on the next start.
pub(crate) const CLAIM_JOURNAL_FILENAME: &str = "claims.json";

/// The per-home codex session-map filename, `~/.afkd/codex-sessions.json` (ADR-0067):
/// the codex worker provider's `<service>/<agent>/<key>` → conversation-thread-id map.
/// Codex mints its own conversation ids and cannot be told one, so resuming a
/// conversation across fires means remembering the id — the provider-owned map ADR-0067
/// anticipated for a second worker. In the same per-home state family as the run lock /
/// status snapshot / claim journal, and de-stuttered like them (no `afkd.` stem — the
/// directory already says it).
pub(crate) const CODEX_SESSIONS_FILENAME: &str = "codex-sessions.json";

/// The per-home control-socket filename, `~/.afkd/afkd.sock` (ADR-0060 §4, amended
/// 2026-08-05): the unix-domain listener a running daemon hosts for `afkd top` to
/// attach to, in the same per-home file family as the run lock / status snapshot /
/// claim journal. It keeps the `afkd.` stem the state files dropped because it is read
/// *outside* `.afkd/` — in `ss -lx` / `lsof`, in the no-daemon refusal, and in the
/// `socket bound: path=` line — and because `.sock` alone is a type suffix.
pub(crate) const SOCKET_FILENAME: &str = "afkd.sock";

/// The per-home daemon-log filename, `~/.afkd/daemon.log` (ADR-0065): afkd's own
/// always-on transcript — start/exit/signals/reloads/lifecycle/client events — rotated
/// to [`DAEMON_LOG_OLD_FILENAME`] on each start. A **new** file (no legacy alias), the
/// sibling of the run lock / status snapshot / claim journal / control socket. De-stuttered
/// like the rest of the state files (the `.afkd/` dir already says "afkd").
pub(crate) const DAEMON_LOG_FILENAME: &str = "daemon.log";

/// The rotated previous-life daemon log, `~/.afkd/daemon.log.old` (ADR-0065): each start
/// renames the current [`DAEMON_LOG_FILENAME`] here before opening a fresh one, so the
/// current life and the one before it are always on disk and the log cannot grow unbounded.
pub(crate) const DAEMON_LOG_OLD_FILENAME: &str = "daemon.log.old";

/// The bare `skills` leaf under the user's home — search root 2 (ADR-0017 §5):
/// the user's personal, machine-local skills, at `~/.afkd/skills`. Joined onto
/// `$HOME` **beneath** [`AFKD_HOME_SUBDIR`], which holds the lone home-relative
/// `.afkd` spelling (ADR-0020 §2) — this constant is only the trailing leaf, not
/// the `.afkd/skills` path. Plain `~/.afkd`, no XDG vocabulary (owner
/// instruction).
///
/// The bootstrap does **not** create it (ADR-0062 §13), and never seeds or
/// overwrites it — it exists only once `afkd unpack-skills` or the user puts
/// content there, and resolution skips it while absent. Bundled
/// skills are sourced from the binary at run time (a virtual lowest-precedence
/// root, ADR-0062 amendment) and an override placed here always wins; `afkd
/// unpack-skills` writes the full bundled set into this tier on demand.
pub(crate) const SKILLS_SUBDIR_LEAF: &str = "skills";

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
pub(crate) fn home_dir() -> Option<PathBuf> {
    fn non_empty(var: &str) -> Option<PathBuf> {
        std::env::var_os(var)
            .filter(|v| !v.to_string_lossy().trim().is_empty())
            .map(PathBuf::from)
    }
    non_empty("AFKD_HOME").or_else(|| non_empty("HOME"))
}
