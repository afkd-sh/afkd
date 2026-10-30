//! The `@{run:…}` reference form's engine half (ADR-0067): the context keys rendered from
//! a run's scratch dir, and the pre-run `thread` key the app's keyless-gate check looks
//! for. `afkd-lang` owns the context key set and late-binds against [`context_map`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use afkd_lang::CONTEXT_KEYS;

/// The pre-run keys a `@{run:KEY}` may name, legal only in a session `key` and only in a
/// claim-bearing context; the context keys, by contrast, are live throughout a run.
pub(crate) const PRE_RUN_KEYS: [&str; 1] = ["thread"];

/// The spelled-out `@{run:thread}`, which a session `key` substitutes the run's claim for.
pub(crate) const THREAD_REF: &str = "@{run:thread}";

/// The `@{run:` opener a genuine reference starts with.
const OPENER: &str = "@{run:";

/// Renders one context key from a run's `scratch_dir`: `scratch_dir` itself, or `name`,
/// its last component, the same leaf `RunFacts::run_id` reads. `None` for an unknown key
/// or a dir with no final component. Taking only the scratch dir lets [`probe_context`]
/// render through this same function.
fn render_context(key: &str, scratch_dir: &Path) -> Option<String> {
    match key {
        "scratch_dir" => Some(scratch_dir.to_string_lossy().into_owned()),
        "name" => scratch_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned),
        _ => None,
    }
}

/// The `key → value` bind map for every context key, the one place it is built, for a
/// live run and the dry-run stand-in alike, so a new key cannot be bound in one and
/// forgotten in the other.
#[must_use]
pub fn context_map(scratch_dir: &Path) -> BTreeMap<String, String> {
    CONTEXT_KEYS
        .iter()
        .filter_map(|k| render_context(k, scratch_dir).map(|v| ((*k).to_owned(), v)))
        .collect()
}

/// The leaf of the stand-in scratch dir, shaped like a run directory's leaf.
const PROBE_SCRATCH_LEAF: &str = "afkd-doctor-probe";

/// The stand-in run context a dry-run composition binds `@{run:KEY}` against: the probe
/// needs a path, not the run's. Never created, since `doctor` writes nothing, and fixed so
/// the verdict depends only on the policy and the host.
#[must_use]
pub fn probe_context() -> BTreeMap<String, String> {
    context_map(&probe_scratch_dir())
}

/// The stand-in scratch dir itself, `$TMPDIR/afkd-doctor-probe`.
fn probe_scratch_dir() -> PathBuf {
    std::env::temp_dir().join(PROBE_SCRATCH_LEAF)
}

/// Whether `text` mentions a pre-run key, `@{run:thread}`.
#[must_use]
pub fn mentions_pre_run(text: &str) -> bool {
    refs(text)
        .iter()
        .any(|k| PRE_RUN_KEYS.contains(&k.as_str()))
}

/// Each genuine `@{run:KEY}` reference's key, in order; an unterminated opener is literal.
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
        let existed = probe_scratch_dir().exists();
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
        // ADR-0014 §4: `doctor` writes nothing, so the stand-in is a path: building the
        // map performs no filesystem call at all. Guarded on the path being absent to
        // begin with, so a stray dir left by another process cannot flake the suite.
        assert!(
            existed || !scratch.exists(),
            "building the probe context must not create {}",
            scratch.display()
        );
    }
}
