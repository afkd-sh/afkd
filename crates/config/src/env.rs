//! The environment seam the `@{env:NAME}` reference resolves against (ADR-0056).
//!
//! Config loading stays **pure** in the sense ADR-0051 gave the word: the
//! substitution pass in [`crate::consts`] never touches the live process
//! environment itself. It reads through this trait, and the caller decides what
//! sits behind it — the real environment on the run path, a fixed map in tests.
//! That is what keeps a config's meaning a function of its text plus one declared
//! input, rather than of whatever happened to be exported.
//!
//! An **empty** value is deliberately not a value: see [`EnvLookup::get`].

use std::collections::{BTreeMap, HashMap};

/// The environment variable naming the per-run scratch directory, injected into
/// **every** child afkd spawns (ADR-0050 §5). A config *value* names the scratch dir
/// not through this env var but through the `@{run:scratch_dir}` run-context reference
/// (below); the env var is what a `run_cmd` body's `$AFKD_SCRATCH_DIR` reads, expanded
/// by `/bin/sh`, not by afkd. The single workspace definition — [`crate::validate`] and
/// `afkd_engine::context` both read it from here.
pub const ENV_SCRATCH_DIR: &str = "AFKD_SCRATCH_DIR";

/// The keys of the **run context** — the fire's live state a `@{run:KEY}` reference may
/// name at a late-binding position: `scratch_dir` (the per-run scratch directory) and
/// `name` (its last path component). This is the one list read by both the load-time
/// gate ([`crate::validate`]'s `reject_illegal_run_refs`, which faults any other key in
/// a config-owned value) and the run-time resolver ([`bind_run_context`], which binds
/// these two against a `key → value` map every late-bind caller builds from its
/// `RunContext`). `afkd_engine::run_ref` re-exports it and renders each key.
///
/// It lives here, beside [`EnvLookup`], because the late bind is a cross-crate contract:
/// the interpreter binds a step's operands, the runner binds `work_dir` and the `env`
/// baseline, and the sandbox composer binds a policy path — all through the one
/// primitive below.
pub const CONTEXT_KEYS: [&str; 2] = ["scratch_dir", "name"];

/// The opening token of a `@{run:KEY}` reference as it survives the const pass
/// (the `run:` namespace stays literal — `Lookup::Reserved`, `crate::consts`).
const RUN_REF_OPEN: &str = "@{run:";

/// Whether `s` carries a reference to a [`CONTEXT_KEYS`] key. Matched by substring so a
/// composite like `@{run:scratch_dir}/design.ok` counts too. Callers use it as the cheap
/// "is there anything to bind here" filter, so the overwhelmingly common no-ref value is
/// never rewritten or cloned. A non-context `@{run:…}` (a `@{run:cost}` reaching a step
/// operand as an `@@{`-escaped literal) is not bindable and reads `false` here — the
/// load-time gate already faulted any genuine one.
pub fn has_context_ref(s: &str) -> bool {
    CONTEXT_KEYS
        .iter()
        .any(|k| s.contains(&format!("{RUN_REF_OPEN}{k}}}")))
}

/// Yield the key of every genuine `@{run:KEY}` reference in `s`, in order — the
/// position-blind scan the load-time gate ([`crate::validate`]) runs to judge each key
/// against its position's legal set. Unlike [`has_context_ref`] this yields **every**
/// key, context or not, so an illegal `@{run:cost}` is seen and faulted. An unterminated
/// `@{run:` opener yields nothing (it is literal text). Kept beside `has_context_ref` so
/// the gate and the binder scan the same reference form.
pub fn run_ref_keys(s: &str) -> Vec<&str> {
    let mut keys = Vec::new();
    let mut rest = s;
    while let Some(at) = rest.find(RUN_REF_OPEN) {
        let after = &rest[at + RUN_REF_OPEN.len()..];
        match after.find('}') {
            Some(end) => {
                keys.push(&after[..end]);
                rest = &after[end + 1..];
            }
            None => break,
        }
    }
    keys
}

/// Late-bind every [`CONTEXT_KEYS`] reference in `raw` against `map` — the run context's
/// `key → value` map — returning the resolved string.
///
/// This is the **one** implementation of the late bind, shared by every surface that
/// carries such a literal to run time (the interpreter's step operands, the runner's
/// `work_dir` / `env` baseline, the sandbox composer's policy paths), so the surfaces
/// cannot drift. `map` is keyed by **context key** (`scratch_dir`, `name`), not by env-var
/// name: the value comes from the fire's `RunContext`, never from its child environment,
/// so an `env { AFKD_SCRATCH_DIR "…" }` binding cannot move it. Only the context keys are
/// bound: any *other* `@{run:…}` reaching run time can only be an `@@{`-escaped literal (a
/// genuine one already faulted at load, [`crate::validate`]'s gate), so it is left
/// verbatim, as is an unterminated `@{run:`.
///
/// # Errors
///
/// A message naming the key when a context reference has no value in `map` — the
/// fail-closed contract: a reference that cannot be resolved never falls through to its
/// own literal text. An **empty** value counts as absent, matching [`EnvLookup::get`].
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

/// A read-only view of the environment `@{env:NAME}` resolves against.
pub trait EnvLookup {
    /// The value bound to `name`, or `None` when it is unset **or empty**.
    ///
    /// Empty counts as unset because this reference exists to carry credentials
    /// out of the config file. An unset secret must fault at load, loudly, rather
    /// than interpolate to `""` and authenticate as the anonymous user at the
    /// first poll — which is the failure mode a shell's `$UNSET` would give and
    /// the one this design is meant to foreclose.
    fn get(&self, name: &str) -> Option<String>;
}

/// The live process environment: what the run path resolves against.
pub struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.is_empty())
    }
}

/// A fixed environment, for tests and for any caller that wants a config's meaning
/// pinned to an explicit set of names.
///
/// Note the inherent `HashMap::get` shadows this one at a direct call site; the
/// loader only ever calls it through `dyn EnvLookup`, where there is no ambiguity.
impl EnvLookup for HashMap<String, String> {
    fn get(&self, name: &str) -> Option<String> {
        HashMap::get(self, name).filter(|v| !v.is_empty()).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_value_reads_as_unset() {
        // The load-bearing rule: `export TOK=` must not resolve to `""`.
        // Called through the trait, since `HashMap`'s inherent `get` shadows it.
        let env: HashMap<String, String> = [
            ("SET".to_string(), "value".to_string()),
            ("EMPTY".to_string(), String::new()),
        ]
        .into_iter()
        .collect();
        let lookup: &dyn EnvLookup = &env;
        assert_eq!(lookup.get("SET"), Some("value".to_string()));
        assert_eq!(lookup.get("EMPTY"), None, "empty must read as unset");
        assert_eq!(lookup.get("ABSENT"), None);
    }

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
        // The `@@{`-escape survivor: a literal `@{run:cost}` reaching run time is
        // text, not a reference (the load-time gate faulted any genuine one), and is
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
    fn run_ref_keys_yields_every_key_context_or_not() {
        // The gate's position-blind scan: every `@{run:KEY}`, so an illegal key is seen.
        assert_eq!(
            run_ref_keys("@{run:scratch_dir}/x/@{run:cost}/@{run:name}"),
            ["scratch_dir", "cost", "name"]
        );
        // An unterminated opener is literal text and yields nothing past it.
        assert_eq!(run_ref_keys("ok @{run:name} then @{run:dangl"), ["name"]);
        assert!(run_ref_keys("no refs at all").is_empty());
    }

    #[test]
    fn an_absent_or_empty_context_value_fails_naming_the_key() {
        // Fail-closed (never the literal), and empty reads as unset — the same rule
        // `EnvLookup::get` holds at load.
        let mut map = run_context();
        map.remove("name");
        let err = bind_run_context("/srv/w-@{run:name}", &map).unwrap_err();
        assert!(err.contains("name"), "{err}");
        map.insert("name".to_string(), String::new());
        assert!(bind_run_context("/srv/w-@{run:name}", &map).is_err());
    }

    #[test]
    fn the_process_env_reads_through_and_filters_empty() {
        // Two names this test owns, so it never depends on the ambient environment.
        std::env::set_var("AFKD_TEST_ENV_SET", "v");
        std::env::set_var("AFKD_TEST_ENV_EMPTY", "");
        assert_eq!(ProcessEnv.get("AFKD_TEST_ENV_SET"), Some("v".to_string()));
        assert_eq!(ProcessEnv.get("AFKD_TEST_ENV_EMPTY"), None);
        std::env::remove_var("AFKD_TEST_ENV_SET");
        std::env::remove_var("AFKD_TEST_ENV_EMPTY");
    }
}
