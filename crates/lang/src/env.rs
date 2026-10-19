//! The run context a `@{run:KEY}` reference late-binds against (ADR-0064): its keys,
//! the scratch-dir env var every child gets, and the one late bind.

use std::collections::BTreeMap;

/// The environment variable naming the per-run scratch directory, injected into
/// **every** child afkd spawns (ADR-0050 §5). A config *value* names the scratch dir
/// not through this env var but through the `@{run:scratch_dir}` run-context reference
/// (below); the env var is what a `run_cmd` body's `$AFKD_SCRATCH_DIR` reads, expanded
/// by `/bin/sh`, not by afkd. The single workspace definition — `afkd_engine::context`
/// and the system crate's service runner read it from here.
pub const ENV_SCRATCH_DIR: &str = "AFKD_SCRATCH_DIR";

/// The keys of the **run context** — the run's live state a `@{run:KEY}` reference may
/// name at a late-binding position: `scratch_dir` (the per-run scratch directory) and
/// `name` (its last path component). This is the one list the run-time resolver
/// ([`bind_run_context`], which binds these two against a `key → value` map every
/// late-bind caller builds from its `RunContext`) reads. `afkd_engine::run_ref`
/// re-exports it and renders each key.
///
/// It lives here, in the config crate, because the late bind is a cross-crate contract:
/// the interpreter binds a step's operands, the runner binds `work_dir` and the `env`
/// baseline, and the sandbox composer binds a policy path — all through the one
/// primitive below.
pub const CONTEXT_KEYS: [&str; 2] = ["scratch_dir", "name"];

/// The opening token of a `@{run:KEY}` reference.
const RUN_REF_OPEN: &str = "@{run:";

/// Whether `s` carries a reference to a [`CONTEXT_KEYS`] key. Matched by substring so a
/// composite like `@{run:scratch_dir}/design.ok` counts too. Callers use it as the cheap
/// "is there anything to bind here" filter, so the overwhelmingly common no-ref value is
/// never rewritten or cloned. A non-context `@{run:…}` (a `@{run:cost}` reaching a step
/// operand as literal text) is not bindable and reads `false` here.
pub fn has_context_ref(s: &str) -> bool {
    CONTEXT_KEYS
        .iter()
        .any(|k| s.contains(&format!("{RUN_REF_OPEN}{k}}}")))
}

/// Late-bind every [`CONTEXT_KEYS`] reference in `raw` against `map` — the run context's
/// `key → value` map — returning the resolved string.
///
/// This is the **one** implementation of the late bind, shared by every surface that
/// carries such a literal to run time (the interpreter's step operands, the runner's
/// `work_dir` / `env` baseline, the sandbox composer's policy paths), so the surfaces
/// cannot drift. `map` is keyed by **context key** (`scratch_dir`, `name`), not by env-var
/// name: the value comes from the run's `RunContext`, never from its child environment,
/// so an `env { AFKD_SCRATCH_DIR "…" }` binding cannot move it. Only the context keys are
/// bound: any *other* `@{run:…}` reaching run time is literal text, so it is left
/// verbatim, as is an unterminated `@{run:`.
///
/// # Errors
///
/// A message naming the key when a context reference has no value in `map` — the
/// fail-closed contract: a reference that cannot be resolved never falls through to its
/// own literal text. An **empty** value counts as absent.
pub fn bind_run_context(raw: &str, map: &BTreeMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(RUN_REF_OPEN) {
        let after = &rest[at + RUN_REF_OPEN.len()..];
        let Some(end) = after.find('}') else {
            // Unterminated `@{run:` — leave it verbatim and stop (no more refs).
            break;
        };
        let key = &after[..end];
        if !CONTEXT_KEYS.contains(&key) {
            // Not ours to bind: copy through the whole reference and keep scanning.
            out.push_str(&rest[..at + RUN_REF_OPEN.len() + end + 1]);
            rest = &after[end + 1..];
            continue;
        }
        let Some(value) = map.get(key).filter(|v| !v.is_empty()) else {
            return Err(format!("run-context key `{key}` has no value for this run"));
        };
        out.push_str(&rest[..at]);
        out.push_str(value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run's context map, shaped like a real one: a stamped run dir under a
    /// namespaced service, and its last-component `name`, the two keys a late-bind
    /// position may reference.
    fn run_context() -> BTreeMap<String, String> {
        [
            (
                "scratch_dir".to_string(),
                "/home/u/.local/state/afkd/runs/afkd::selfdev/260721-073711-card-RpIanT60-1"
                    .to_string(),
            ),
            (
                "name".to_string(),
                "260721-073711-card-RpIanT60-1".to_string(),
            ),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn a_composite_string_binds_every_context_ref() {
        let raw = "@{run:scratch_dir}/résumé-of-@{run:name}/design.ok";
        assert_eq!(
            bind_run_context(raw, &run_context()).unwrap(),
            "/home/u/.local/state/afkd/runs/afkd::selfdev/260721-073711-card-RpIanT60-1/\
             résumé-of-260721-073711-card-RpIanT60-1/design.ok"
        );
    }

    #[test]
    fn a_non_context_ref_and_an_unterminated_one_survive_verbatim() {
        // A literal `@{run:cost}` reaching run time is text, not a reference, and is
        // left exactly as written — while a context ref in the same string still binds.
        let raw = "@{run:cost}/x/@{run:name}/@{run:scratch_dir";
        assert_eq!(
            bind_run_context(raw, &run_context()).unwrap(),
            "@{run:cost}/x/260721-073711-card-RpIanT60-1/@{run:scratch_dir"
        );
        assert!(!has_context_ref("@{run:cost}/x"));
        assert!(has_context_ref(raw));
    }

    #[test]
    fn an_absent_or_empty_context_value_fails_naming_the_key() {
        // Fail-closed (never the literal), and empty reads as unset.
        let mut map = run_context();
        map.remove("name");
        let err = bind_run_context("/srv/w-@{run:name}", &map).unwrap_err();
        assert!(err.contains("name"), "{err}");
        map.insert("name".to_string(), String::new());
        assert!(bind_run_context("/srv/w-@{run:name}", &map).is_err());
    }
}
