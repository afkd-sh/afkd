//! The **per-run codex home** — the one seam deciding where a staged skill goes.
//!
//! Codex discovers skills from a fixed set of roots computed at start-up
//! (`codex-rs/ext/skills/src/host_roots.rs`), and one of them is exactly what afkd
//! needs: the User config layer contributes `<config folder>/skills`, i.e.
//! **`$CODEX_HOME/skills`**. There is no flag or config key that *adds* a discovery
//! root (`skills.config` only enables/disables already-discovered skills), so afkd
//! points codex at a home of its own instead: each run gets
//! `<scratch>/codex-home`, which is precisely where the engine already stages
//! resolved skills (`<scratch>/<staging-subdir>/skills/<flat>`, ADR-0017 Revision §2)
//! — no engine change.
//!
//! [`prepare`] materializes that home host-side before the spawn, exactly as the
//! claude provider writes its plugin manifest before its own (ADR-0019 §2: afkd's own
//! scratch, never the project tree), and [`crate::worker`] sets `CODEX_HOME` on the
//! spawn spec **before** the task's `env { … }`, so a service can still override it.
//!
//! **This module is the swap seam.** The `$CODEX_HOME/skills` root is one of the
//! three facts only a live `codex` can settle; if it turns out dead on the installed
//! binary, the fallbacks (packaging the staged dir as a plugin on a local marketplace
//! root, or linking it in as `.agents/skills` where the working dir is afkd's own
//! worktree copy) are all "what [`prepare`] writes and what the spawn points at" —
//! local, not a rewrite.
//!
//! **Two consequences, named where they bite.** A redirected home means the
//! operator's personal `~/.codex/config.toml` does not apply to afkd's agents (the
//! right default for a daemon). And auth has to reach the new home: an
//! `OPENAI_API_KEY`/`CODEX_API_KEY` in the daemon's environment reaches the child
//! unchanged (ADR-0023), while a saved CLI login is **symlinked** in — never copied,
//! since codex refreshes a ChatGPT-plan token in place. That symlink puts a
//! credential inside agent-reachable scratch (`crates/engine/src/worker.rs`), so
//! prefer the key when the service is confined.

use std::path::{Path, PathBuf};

use afkd_engine::worker::WorkerTask;

use crate::SKILL_STAGING_SUBDIR;

/// The environment variable naming codex's config home — where it reads
/// `config.toml`, `auth.json`, `skills/` and its rollouts (default `~/.codex`).
pub(crate) const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// The saved-login credential file codex refreshes in place under its home.
const AUTH_FILE: &str = "auth.json";

/// The inert marker config codex reads from its home.
const CONFIG_FILE: &str = "config.toml";

/// The body of the per-run [`CONFIG_FILE`]: a comment, nothing else.
///
/// It carries **no** setting the argv already states (one fact, one place) — its jobs
/// are to materialize the home before the spawn and to tell an operator reading a
/// run's scratch what the directory is. It is also the seam a future
/// config-file-only setting would land in.
const CONFIG_MARKER: &str = "\
# Written by afkd for this run only (ADR-0019 §2).
# This is the run's throwaway CODEX_HOME: `skills/` beneath it holds the skills the
# agent resolved, and the operator's own ~/.codex/config.toml deliberately does not
# apply. Every launch setting afkd owns is passed on the command line instead.
";

/// This run's codex home: the directory `CODEX_HOME` is set to for the spawn.
///
/// It is `<scratch>/codex-home` either way — read from `task.skill_staging_dir` when
/// the engine staged skills there (the engine already joined the provider's declared
/// subdir onto scratch), else derived from `task.scratch_dir`. The second branch is
/// load-bearing rather than defensive: `skill_staging_dir` is `None` whenever the
/// agent resolved **no** skill, and a skill-less codex agent still needs a home of its
/// own so it does not inherit the operator's.
///
/// `None` only when the task carries neither (a bare unit-test task) — the child then
/// inherits the host's own `CODEX_HOME`, unchanged.
pub(crate) fn codex_home(task: &WorkerTask) -> Option<PathBuf> {
    task.skill_staging_dir.clone().or_else(|| {
        task.scratch_dir
            .as_ref()
            .map(|scratch| scratch.join(SKILL_STAGING_SUBDIR))
    })
}

/// Materialize `home` host-side before the spawn: create it, write the inert
/// [`CONFIG_FILE`] marker, and link the host's saved login in when there is one.
///
/// Best-effort, exactly like the claude plugin manifest (ADR-0017 Revision policy):
/// the caller logs a failure and proceeds — an agent that cannot reach its skills or
/// its login still runs, and the CLI reports the auth problem itself.
pub(crate) fn prepare(home: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    std::fs::write(home.join(CONFIG_FILE), CONFIG_MARKER)?;
    link_auth(home);
    Ok(())
}

/// Symlink the host's saved codex login into `home`, when it has one and the run's
/// home does not already carry it.
///
/// A **symlink, never a copy**: codex rewrites `auth.json` in place when it refreshes
/// a ChatGPT-plan token, and a copy would strand that refresh in a scratch dir the
/// next run throws away. Silent on every failure — an API key in the environment is
/// the other supported route, and codex reports a missing login itself.
fn link_auth(home: &Path) {
    let Some(source) = host_auth_file() else {
        return;
    };
    let link = home.join(AUTH_FILE);
    // `symlink_metadata`, not `exists`: a dangling link from an earlier attempt is
    // still an entry in the way, and `symlink(2)` would fail on it anyway.
    if link.symlink_metadata().is_ok() {
        return;
    }
    let _ = std::os::unix::fs::symlink(source, link);
}

/// The host's own `auth.json`: under `$CODEX_HOME` when the daemon's environment sets
/// one, else `~/.codex`. `None` when neither resolves to an existing file.
fn host_auth_file() -> Option<PathBuf> {
    let home = match std::env::var_os(CODEX_HOME_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME")?).join(".codex"),
    };
    let auth = home.join(AUTH_FILE);
    auth.is_file().then_some(auth)
}

#[cfg(test)]
mod tests {
    use super::*;

    use afkd_engine::worker::WorkerTask;

    fn task_at(dir: &Path) -> WorkerTask {
        WorkerTask::new("bot", crate::WORKER_KIND, "go", dir)
    }

    #[test]
    fn codex_home_prefers_the_staged_dir_and_derives_from_scratch() {
        // Both inputs name the SAME directory — the engine stages under
        // `<scratch>/<staging-subdir>` — so the two branches must agree. A realistic
        // stamped run dir under a packaged `pkg.name` service.
        let scratch = PathBuf::from(
            "/home/u/.local/state/afkd/runs/afkd.selfdev/260813-210913-card-1OW0pvbF-1",
        );
        let staged = scratch.join(SKILL_STAGING_SUBDIR);

        let with_skills = WorkerTask {
            scratch_dir: Some(scratch.clone()),
            skill_staging_dir: Some(staged.clone()),
            ..task_at(Path::new("/repo"))
        };
        assert_eq!(codex_home(&with_skills), Some(staged.clone()));

        // No skill resolved ⇒ no staging dir, but the run still gets its own home.
        let no_skills = WorkerTask {
            scratch_dir: Some(scratch),
            ..task_at(Path::new("/repo"))
        };
        assert_eq!(codex_home(&no_skills), Some(staged));

        // Neither ⇒ the child inherits the host's own CODEX_HOME.
        assert_eq!(codex_home(&task_at(Path::new("/repo"))), None);
    }

    #[test]
    fn prepare_creates_the_home_and_writes_an_inert_config() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex-home");
        prepare(&home).expect("the home is prepared");
        assert!(home.is_dir(), "the home directory exists before the spawn");
        let config = std::fs::read_to_string(home.join(CONFIG_FILE)).expect("config.toml written");
        // Inert: comments only — every launch setting is stated on the command line,
        // so no key here can drift out of step with the argv.
        for line in config.lines().filter(|l| !l.trim().is_empty()) {
            assert!(line.starts_with('#'), "not a comment: {line:?}");
        }
    }

    #[test]
    fn auth_is_symlinked_never_copied() {
        // A saved login is linked, not copied, so codex's in-place token refresh
        // reaches the operator's real file rather than dying in a throwaway scratch.
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host-codex");
        std::fs::create_dir_all(&host).unwrap();
        let source = host.join(AUTH_FILE);
        std::fs::write(&source, r#"{"tokens":{"access_token":"first"}}"#).unwrap();

        let home = dir.path().join("run/codex-home");
        with_env(CODEX_HOME_ENV, Some(host.as_os_str()), || {
            prepare(&home).expect("prepared");
        });

        let link = home.join(AUTH_FILE);
        assert!(
            link.symlink_metadata().expect("linked").is_symlink(),
            "auth.json must be a symlink, not a copy"
        );
        // A refresh through the link is visible on the host file...
        std::fs::write(&source, r#"{"tokens":{"access_token":"refreshed"}}"#).unwrap();
        assert!(std::fs::read_to_string(&link)
            .unwrap()
            .contains("refreshed"));
    }

    #[test]
    fn a_missing_host_auth_links_nothing() {
        // No saved login on the host (the API-key route): the home is still prepared,
        // and no dangling link is left behind for codex to trip over.
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("empty-codex");
        std::fs::create_dir_all(&host).unwrap();
        let home = dir.path().join("codex-home");
        with_env(CODEX_HOME_ENV, Some(host.as_os_str()), || {
            prepare(&home).expect("prepared");
        });
        assert!(home.join(CONFIG_FILE).is_file());
        assert!(
            home.join(AUTH_FILE).symlink_metadata().is_err(),
            "no auth link when the host has no saved login"
        );
    }

    #[test]
    fn an_unwritable_home_is_an_error_the_caller_can_log() {
        // A regular file where the home's parent would be: `create_dir_all` fails, and
        // `prepare` reports it rather than panicking — the worker logs and runs anyway.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        assert!(prepare(&blocker.join("codex-home")).is_err());
    }

    /// Serializes the env-mutating tests below: the process environment is global and
    /// cargo runs a binary's tests on several threads, so two `with_env` calls could
    /// otherwise interleave their set/restore.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Run `body` with `var` set to `value` (or removed), restoring the previous value
    /// afterwards, holding [`ENV_LOCK`] for the duration.
    fn with_env<T>(var: &str, value: Option<&std::ffi::OsStr>, body: impl FnOnce() -> T) -> T {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let previous = std::env::var_os(var);
        match value {
            // SAFETY: single-threaded within this test body; restored below.
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
        let out = body();
        match previous {
            Some(v) => std::env::set_var(var, v),
            None => std::env::remove_var(var),
        }
        out
    }
}
