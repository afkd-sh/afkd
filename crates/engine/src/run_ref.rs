//! The `@{run:…}` reference form's engine half (ADR-0064/0067): the run-context keys
//! rendered from a run's scratch dir, and the pre-run `thread` key the app's load-time
//! keyless-gate check looks for.
//!
//! `@{run:KEY}` is a **second reserved namespace** beside `@{env:NAME}`
//! (ADR-0056). The config core (`afkd-lang`) owns the context key set
//! ([`afkd_lang::CONTEXT_KEYS`]) and late-binds it against the map this module builds
//! ([`context_map`]), so the syntax and the key set are agreed in one place.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_lang::CONTEXT_KEYS;

/// The **pre-run** run facts a `@{run:KEY}` reference may name in a session `key` — the
/// one-key set legal *before* a run, in a claim-bearing context. Consumed by the app's
/// load-time keyless-gate check via [`mentions_pre_run`].
///
/// One `@{run:…}` namespace, two key sets split by **where the value lives**, each
/// with its own position and legality (ADR-0064/0067):
///
/// - the **context** set ([`CONTEXT_KEYS`]: `scratch_dir`, `name`) — live throughout
///   `init`/`run`/`cleanup`, legal at every position that late-binds (a step operand, a
///   sandbox path, `work_dir`, an `env` value), rendered by [`render_context`];
/// - the **pre-run** set (`thread`, here) — legal only in a session `key`.
pub(crate) const PRE_RUN_KEYS: [&str; 1] = ["thread"];

/// The spelled-out reference to [`PRE_RUN_KEYS`]`[0]`, the form a session `key`
/// substitutes the run's claim for
/// ([`WorkerTask::session_key`](crate::worker::WorkerTask::session_key)).
pub(crate) const THREAD_REF: &str = "@{run:thread}";

/// The `@{run:` opener a genuine reference starts with (the `run:` namespace inside
/// the const pass's `@{…}` interpolation form).
const OPENER: &str = "@{run:";

/// Render one **context** key ([`CONTEXT_KEYS`]) from a run's `scratch_dir`, for the
/// late bind that runs throughout `init`/`run`/`cleanup`: `scratch_dir` → the per-run
/// scratch directory at full resolution, `name` → its last path component (the run's
/// name, the SAME leaf `RunFacts::run_id` reads back off the run dir). An unknown key,
/// or a scratch dir with no final component (`/`, `..`), is `None`.
///
/// It takes the scratch dir rather than the whole
/// [`RunContext`](crate::context::RunContext) because that is the only field a context
/// key reads — which is what lets the dry-run stand-in ([`probe_context`]) render
/// through this same per-key renderer instead of a second, forgettable list.
fn render_context(key: &str, scratch_dir: &Path) -> Option<String> {
    match key {
        "scratch_dir" => Some(scratch_dir.to_string_lossy().into_owned()),
        "name" => scratch_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string),
        _ => None,
    }
}

/// Build the `key → value` bind map for every [`CONTEXT_KEYS`] key from one
/// `scratch_dir` — the **one** place a context bind map is built, whether it is a live
/// run's (via
/// [`RunContext::run_context_map`](crate::context::RunContext::run_context_map)) or the
/// dry-run stand-in ([`probe_context`]). Iterating the key set through the single
/// per-key renderer [`render_context`] is what makes the map **total**: a key added to
/// `CONTEXT_KEYS` tomorrow takes its value here from the same renderer that gives it its
/// live one, so it cannot be bound in one place and forgotten in the other.
pub fn context_map(scratch_dir: &Path) -> BTreeMap<String, String> {
    CONTEXT_KEYS
        .iter()
        .filter_map(|k| render_context(k, scratch_dir).map(|v| ((*k).to_string(), v)))
        .collect()
}

/// The leaf of the stand-in scratch dir [`probe_context`] renders from — shaped like a
/// run directory's leaf, so `@{run:name}` renders it exactly as a live run's name.
const PROBE_SCRATCH_LEAF: &str = "afkd-doctor-probe";

/// The stand-in run context a **dry-run** composition binds `@{run:KEY}` against
/// (ADR-0014 §7): the confinement probe asks whether this host can confine this *shape*
/// of policy, and that needs a path, not the run's path. The dir is **never created** —
/// `doctor` writes nothing (ADR-0014 §4) — and this builds a `PathBuf`, touching no
/// filesystem.
///
/// Fixed, not derived from the config's own runs dir: the verdict must depend on the
/// policy and the host, not on where a run would land, or the same config could answer
/// differently on two machines for a reason the report cannot explain.
pub fn probe_context() -> BTreeMap<String, String> {
    context_map(&probe_scratch_dir())
}

/// The stand-in scratch dir itself (`$TMPDIR/afkd-doctor-probe`). Private: a caller
/// wants the bound map, not the path — the path reaches the composer only through
/// [`probe_context`].
fn probe_scratch_dir() -> PathBuf {
    std::env::temp_dir().join(PROBE_SCRATCH_LEAF)
}

/// Whether `text` mentions any **pre-run** run fact ([`PRE_RUN_KEYS`], i.e.
/// `@{run:thread}`) — the single source of truth the app's load-time keyless-gate
/// check calls, so "is this a pre-run reference" is decided here rather than
/// re-implemented as a raw string scan.
pub fn mentions_pre_run(text: &str) -> bool {
    refs(text)
        .iter()
        .any(|k| PRE_RUN_KEYS.contains(&k.as_str()))
}

/// Yield each genuine `@{run:KEY}` reference's key in order — the `@{run:` opener up
/// to the first `}`. An unterminated opener yields nothing (it is literal text).
fn refs(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(OPENER) {
        let after = &rest[start + OPENER.len()..];
        match after.find('}') {
            Some(end) => {
                keys.push(after[..end].to_string());
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_pre_run_finds_thread_only_and_keeps_the_sets_apart() {
        // `@{run:thread}` is the pre-run set; no other `run:` key is.
        assert!(mentions_pre_run("x @{run:thread} y"));
        assert!(!mentions_pre_run("@{run:cost}"));
        assert!(!mentions_pre_run("@{run:duration} @{run:turns}"));
        assert!(!mentions_pre_run("@{run:name}"));
        assert!(!mentions_pre_run("no refs at all"));
        assert_eq!(PRE_RUN_KEYS, ["thread"]);
    }

    #[test]
    fn name_renders_the_run_dirs_leaf_from_the_context() {
        // `name` is the run dir's leaf — the same string the runner stamps as
        // `RunFacts::run_id` from the dir the context carries. Over one realistic
        // packaged, stamped run dir, the renderer reads it.
        use crate::context::{RunContext, RunToken};
        let run_dir = "/home/u/.local/state/afkd/runs/afkd.selfdev/260722-141802-card-IZBI0GeQ-1";
        let leaf = "260722-141802-card-IZBI0GeQ-1";
        let ctx = RunContext::new("/work", run_dir, RunToken::new(leaf));
        assert_eq!(
            render_context("name", &ctx.scratch_dir).as_deref(),
            Some(leaf)
        );
        // And `scratch_dir` renders the dir at full resolution.
        assert_eq!(
            render_context("scratch_dir", &ctx.scratch_dir).as_deref(),
            Some(run_dir)
        );
        // The live map is the same loop over the same renderer (the delegation
        // `RunContext::run_context_map` makes), so the two cannot drift.
        assert_eq!(context_map(&ctx.scratch_dir), ctx.run_context_map());
    }

    #[test]
    fn probe_context_binds_every_context_key() {
        // Totality: the dry-run stand-in renders through the SAME per-key renderer as a
        // live run, so a key added to CONTEXT_KEYS tomorrow gets a stand-in for free —
        // and fails HERE if it ever renders nothing, rather than resurfacing as a
        // `doctor` failure on every config that names it.
        let map = probe_context();
        for key in CONTEXT_KEYS {
            assert!(
                map.contains_key(key),
                "the probe context binds `{key}`: {map:?}"
            );
        }
        assert_eq!(
            map.len(),
            CONTEXT_KEYS.len(),
            "and binds nothing beyond the key set: {map:?}"
        );
        // Both values come off the one stand-in path — `name` from the same leaf rule a
        // live run's name renders with, not a second literal.
        let scratch = std::env::temp_dir().join("afkd-doctor-probe");
        assert_eq!(
            map.get("scratch_dir").map(String::as_str),
            Some(scratch.to_string_lossy().as_ref())
        );
        assert_eq!(
            map.get("name").map(String::as_str),
            Some("afkd-doctor-probe")
        );
    }

    #[test]
    fn probe_context_names_a_dir_it_never_creates() {
        // ADR-0014 §4: `doctor` writes nothing, so the stand-in is a path — building the
        // map performs no filesystem call at all. Guarded on the path being absent to
        // begin with, so a stray dir left by another process cannot flake the suite.
        let path = probe_scratch_dir();
        if path.exists() {
            return;
        }
        let _ = probe_context();
        let _ = probe_context();
        assert!(
            !path.exists(),
            "building the probe context must not create {}",
            path.display()
        );
    }
}
