//! The per-run codex home. Codex discovers skills under `$CODEX_HOME/skills` and offers
//! no flag to add a root, so each run gets `<scratch>/codex-home`, exactly where the
//! engine already stages skills. [`prepare`] materializes it host-side before the spawn,
//! and the worker sets `CODEX_HOME` before the task's own `env`, so a service can still
//! override it. Should that root prove dead on a live binary, this module is the swap
//! seam.
//!
//! A redirected home drops the operator's `~/.codex/config.toml`, the right default for a
//! daemon. Auth must still reach it: an API key in the daemon's environment passes through,
//! inside a sandbox only when its `env` lists the key's name, while a saved login is
//! symlinked in, which puts a credential inside agent-reachable scratch, so prefer a key the
//! sandbox lists when the service is confined.
//!
//! Codex keeps a conversation's rollouts under `$CODEX_HOME/sessions`, which a throwaway home
//! would lose with the run. A keyed spawn therefore runs under [`prepare_conversation`]'s
//! home of its own, `<run home>/conversations/<digest>`: the same marker config and auth
//! link, `skills` linked to the run's staged skills, and `sessions` linked to the
//! conversation's dir in the afkd state, which outlives the run. One home per conversation
//! lets the several keyed and keyless spawns of one run, parallel lanes among them, share
//! the run home, and lets a confined spawn be granted that one dir alone.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use afkd_engine::worker::{WorkerError, WorkerTask};
use afkd_lang::{ReplyShape, SchemaForm};

use crate::SKILL_STAGING_SUBDIR;

/// The environment variable naming codex's config home.
pub(crate) const CODEX_HOME_ENV: &str = "CODEX_HOME";

/// The saved-login credential file codex refreshes in place under its home.
const AUTH_FILE: &str = "auth.json";

/// Where, under a run's home, each keyed conversation gets a home of its own.
const CONVERSATIONS_SUBDIR: &str = "conversations";

/// Where codex discovers skills under its home.
const SKILLS_SUBDIR: &str = "skills";

/// Where codex keeps its rollouts under its home.
const SESSIONS_SUBDIR: &str = "sessions";

/// The inert marker config codex reads from its home.
const CONFIG_FILE: &str = "config.toml";

/// The body of the per-run [`CONFIG_FILE`]: a comment only, carrying no setting the argv
/// already states; it materializes the home and tells a reader what the directory is.
const CONFIG_MARKER: &str = "\
# Written by afkd for this run only (ADR-0019 §2).
# This is the run's throwaway CODEX_HOME: `skills/` beneath it holds the skills the
# agent resolved, and the operator's own ~/.codex/config.toml deliberately does not
# apply. Every launch setting afkd owns is passed on the command line instead.
";

/// This run's codex home, `<scratch>/codex-home`: from `task.skill_staging_dir`, else
/// derived from `task.scratch_dir`, since a skill-less agent still needs a home of its own
/// rather than the operator's. `None` only for a task carrying neither.
pub(crate) fn codex_home(task: &WorkerTask) -> Option<PathBuf> {
    task.skill_staging_dir.clone().or_else(|| {
        task.scratch_dir
            .as_ref()
            .map(|scratch| scratch.join(SKILL_STAGING_SUBDIR))
    })
}

/// Materializes `home` before the spawn: creates it, writes the [`CONFIG_FILE`] marker, and
/// links the host's saved login in. Best-effort: the caller logs a failure and the CLI
/// reports any auth problem itself. A symlink, never a copy, since codex refreshes a
/// ChatGPT-plan token in place and a copy would strand the refresh in thrown-away scratch.
pub(crate) fn prepare(home: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(home)?;
    std::fs::write(home.join(CONFIG_FILE), CONFIG_MARKER)?;
    let host = match std::env::var_os(CODEX_HOME_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match std::env::var_os("HOME") {
            Some(user) => PathBuf::from(user).join(".codex"),
            None => return Ok(()),
        },
    };
    let (source, link) = (host.join(AUTH_FILE), home.join(AUTH_FILE));
    // A dangling link from an earlier attempt is still in the way.
    if source.is_file() && link.symlink_metadata().is_err() {
        let _ = std::os::unix::fs::symlink(source, link);
    }
    Ok(())
}

/// Makes the home of one keyed conversation, `<run_home>/conversations/<name of
/// conversation>`, and returns it. The `conversation` dir is the persistent store of that
/// conversation's rollouts, made first: when it cannot be made the error returns before
/// anything is linked, and the caller keeps the run home.
///
/// The keyed home is [`prepare`]d (config marker, auth link) and links `skills` to the run's
/// staged `<run_home>/skills`, when that exists, and `sessions` to `conversation`, so codex
/// reads and writes this conversation's rollouts and sees no other. One run home serves
/// every spawn of the run, keyed or not, so the `sessions` link lives in a home of its own.
/// A link is made only where nothing is yet, so a second call changes nothing. `skills` is
/// best-effort like the auth link, but `sessions` is the point of the home: without it codex
/// would write its rollouts to a plain dir in the run's scratch and lose them.
///
/// # Errors
///
/// Returns the I/O error of making `conversation` or the keyed home, or of linking
/// `sessions`, and an error when something other than a link to `conversation` is already at
/// `sessions`.
pub(crate) fn prepare_conversation(
    run_home: &Path,
    conversation: &Path,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(conversation)?;
    let name = conversation.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the conversation dir has no name",
        )
    })?;
    let home = run_home.join(CONVERSATIONS_SUBDIR).join(name);
    prepare(&home)?;
    let skills = run_home.join(SKILLS_SUBDIR);
    if skills.is_dir() {
        link_if_free(&skills, &home.join(SKILLS_SUBDIR));
    }
    link_sessions(conversation, &home.join(SESSIONS_SUBDIR))?;
    Ok(home)
}

/// Symlinks `link` to `target` unless something, even a dangling link, is already there.
/// Best-effort: a link that cannot be made leaves the home without it.
fn link_if_free(target: &Path, link: &Path) {
    if link.symlink_metadata().is_err() {
        let _ = std::os::unix::fs::symlink(target, link);
    }
}

/// Links `link` to the `conversation` dir, or accepts a link already made to it, also one a
/// concurrent call of the same conversation makes between the check and the link.
///
/// # Errors
///
/// Returns the I/O error of making the link, and an error when `link` is anything but a
/// symlink to `conversation`, since codex would then keep its rollouts somewhere else.
fn link_sessions(conversation: &Path, link: &Path) -> std::io::Result<()> {
    if link.symlink_metadata().is_err() {
        match std::os::unix::fs::symlink(conversation, link) {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err),
            Err(_) => {}
            Ok(()) => return Ok(()),
        }
    }
    match std::fs::read_link(link) {
        Ok(target) if target == conversation => Ok(()),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} is not a link to the conversation dir {}",
                link.display(),
                conversation.display()
            ),
        )),
    }
}

/// Writes the strict schema of a typed agent's reply `shape` into `home`, for
/// `--output-schema`, and returns its path. Named by a hash of its content, so the sends
/// of one agent share one file, and written whole under a name of its own first, then
/// renamed over, so a parallel send never reads it half written.
///
/// # Errors
///
/// Returns [`WorkerError::Prepare`] naming the path when the file cannot be written, or
/// when the run has no home to write it into: codex would run without the schema, and its
/// reply would be refused for a reason that is not its own.
pub(crate) fn write_schema(
    home: Option<&Path>,
    shape: &ReplyShape,
) -> Result<PathBuf, WorkerError> {
    /// Tells apart the temporary files of the sends this process writes at once.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(home) = home else {
        return Err(WorkerError::Prepare(
            "could not write the reply schema: the run has no scratch dir".to_owned(),
        ));
    };
    let schema = shape.schema(SchemaForm::Strict).to_string();
    let mut hasher = DefaultHasher::new();
    schema.hash(&mut hasher);
    let path = home.join(format!("reply-schema-{:016x}.json", hasher.finish()));
    let temp = home.join(format!(
        ".reply-schema-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&temp, &schema)
        .and_then(|()| std::fs::rename(&temp, &path))
        .map_err(|err| {
            let _ = std::fs::remove_file(&temp);
            WorkerError::Prepare(format!(
                "could not write the reply schema to {}: {err}",
                path.display()
            ))
        })?;
    Ok(path)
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

    /// A run home under `dir` and a conversation dir named by a realistic digest.
    fn run_and_conversation(dir: &Path) -> (PathBuf, PathBuf) {
        let digest = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        (
            dir.join("run/codex-home"),
            dir.join("state/codex-rollouts").join(digest),
        )
    }

    #[test]
    fn a_conversation_gets_a_home_whose_sessions_reach_its_dir() {
        let dir = tempfile::tempdir().unwrap();
        let (run_home, conversation) = run_and_conversation(dir.path());

        // No staged skills: the keyed home carries no `skills` link.
        let home = prepare_conversation(&run_home, &conversation).expect("the home is made");
        assert_eq!(
            home,
            run_home
                .join("conversations")
                .join(conversation.file_name().unwrap())
        );
        assert!(conversation.is_dir(), "the conversation dir is made");
        assert!(home.join(CONFIG_FILE).is_file(), "the marker config");
        let sessions = home.join("sessions");
        assert!(sessions.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            sessions.canonicalize().unwrap(),
            conversation.canonicalize().unwrap()
        );
        assert!(home.join("skills").symlink_metadata().is_err());

        // A rollout written through the link lands in the persistent dir.
        std::fs::create_dir_all(sessions.join("2026/12/17")).unwrap();
        std::fs::write(sessions.join("2026/12/17/rollout-x.jsonl"), "{}\n").unwrap();
        assert!(conversation.join("2026/12/17/rollout-x.jsonl").is_file());

        // With skills staged, the next call links them in.
        std::fs::create_dir_all(run_home.join("skills/review")).unwrap();
        let again = prepare_conversation(&run_home, &conversation).expect("idempotent");
        assert_eq!(again, home);
        assert_eq!(
            home.join("skills").canonicalize().unwrap(),
            run_home.join("skills").canonicalize().unwrap()
        );
        assert_eq!(
            sessions.canonicalize().unwrap(),
            conversation.canonicalize().unwrap()
        );
        assert!(conversation.join("2026/12/17/rollout-x.jsonl").is_file());
    }

    #[test]
    fn a_conversation_dir_that_cannot_be_made_leaves_no_home() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("state");
        std::fs::write(&blocker, "not a dir").unwrap();
        let run_home = dir.path().join("run/codex-home");
        let conversation = blocker.join("codex-rollouts/9f86d081");
        assert!(prepare_conversation(&run_home, &conversation).is_err());
        assert!(
            !run_home.join("conversations").exists(),
            "no keyed home, so no `sessions` link either"
        );
    }

    #[test]
    fn a_sessions_that_is_not_a_link_to_the_conversation_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (run_home, conversation) = run_and_conversation(dir.path());
        let home = prepare_conversation(&run_home, &conversation).expect("the home is made");
        let sessions = home.join("sessions");

        // A plain dir where the link belongs would swallow the rollouts.
        std::fs::remove_file(&sessions).unwrap();
        std::fs::create_dir(&sessions).unwrap();
        let err = prepare_conversation(&run_home, &conversation).expect_err("a plain dir");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        std::fs::remove_dir(&sessions).unwrap();

        // So would a link to another conversation.
        let other = dir.path().join("state/codex-rollouts/other");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, &sessions).unwrap();
        assert!(prepare_conversation(&run_home, &conversation).is_err());
    }

    #[test]
    fn link_sessions_accepts_the_right_link_and_refuses_any_other() {
        let dir = tempfile::tempdir().unwrap();
        let (conversation, other) = (dir.path().join("a"), dir.path().join("b"));
        let link = dir.path().join("sessions");
        link_sessions(&conversation, &link).expect("a free path is linked");
        // The link another call made already is the right one.
        link_sessions(&conversation, &link).expect("the right link counts");
        assert!(link_sessions(&other, &link).is_err(), "a link elsewhere");
        // It was made once, and points where the first call put it.
        assert_eq!(std::fs::read_link(&link).unwrap(), conversation);
    }

    #[test]
    fn spawns_of_one_conversation_racing_to_link_sessions_all_succeed() {
        // Parallel lanes of one run share the run home, so several spawns of one key can
        // find `sessions` free at once, and the losers of the link must not fail.
        for _ in 0..20 {
            let dir = tempfile::tempdir().unwrap();
            let (run_home, conversation) = run_and_conversation(dir.path());
            std::thread::scope(|scope| {
                let spawns: Vec<_> = (0..8)
                    .map(|_| scope.spawn(|| prepare_conversation(&run_home, &conversation)))
                    .collect();
                for spawn in spawns {
                    let home = spawn.join().unwrap().expect("every spawn gets the home");
                    assert_eq!(
                        home.join("sessions").canonicalize().unwrap(),
                        conversation.canonicalize().unwrap()
                    );
                }
            });
        }
    }

    #[test]
    fn a_keyed_home_that_cannot_be_made_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (run_home, conversation) = run_and_conversation(dir.path());
        // A regular file where the keyed home should be: `prepare` fails before linking.
        let keyed = run_home
            .join("conversations")
            .join(conversation.file_name().unwrap());
        std::fs::create_dir_all(keyed.parent().unwrap()).unwrap();
        std::fs::write(&keyed, "not a dir").unwrap();
        assert!(prepare_conversation(&run_home, &conversation).is_err());
    }

    #[test]
    fn prepare_writes_an_inert_config_and_links_host_auth() {
        let dir = tempfile::tempdir().unwrap();
        let host = dir.path().join("host-codex");
        std::fs::create_dir_all(&host).unwrap();
        let home = dir.path().join("run/codex-home");
        let previous = std::env::var_os(CODEX_HOME_ENV);
        std::env::set_var(CODEX_HOME_ENV, &host);

        // No saved login on the host (the API-key route): the home is still prepared,
        // and no dangling link is left behind for codex to trip over.
        prepare(&home).expect("the home is prepared");
        let config = std::fs::read_to_string(home.join(CONFIG_FILE)).expect("config.toml written");
        // Inert: comments only — every launch setting is stated on the command line,
        // so no key here can drift out of step with the argv.
        for line in config.lines().filter(|l| !l.trim().is_empty()) {
            assert!(line.starts_with('#'), "not a comment: {line:?}");
        }
        let link = home.join(AUTH_FILE);
        assert!(
            link.symlink_metadata().is_err(),
            "no auth link without a host login"
        );

        // A saved login is linked, not copied, so codex's in-place token refresh
        // reaches the operator's real file rather than dying in a throwaway scratch.
        let source = host.join(AUTH_FILE);
        std::fs::write(&source, r#"{"tokens":{"access_token":"first"}}"#).unwrap();
        prepare(&home).expect("the home is prepared again");
        match previous {
            Some(v) => std::env::set_var(CODEX_HOME_ENV, v),
            None => std::env::remove_var(CODEX_HOME_ENV),
        }
        assert!(link.symlink_metadata().expect("linked").is_symlink());
        std::fs::write(&source, r#"{"tokens":{"access_token":"refreshed"}}"#).unwrap();
        assert!(std::fs::read_to_string(&link)
            .unwrap()
            .contains("refreshed"));
    }
}
