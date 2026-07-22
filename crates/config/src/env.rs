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

/// The environment variables afkd itself injects into **every** child it spawns
/// (`AFKD_SCRATCH_DIR` = the per-run scratch dir, `AFKD_INSTANCE` /
/// `AFKD_INSTANCE_COUNT` = the fire's copy index and total). A `@{env:NAME}`
/// reference to one of these is **deferred** by the const pass (left literal, never
/// faulted — see [`crate::consts`]) and late-bound at run time by
/// [`late_bind_run_env`], against the run's own child environment.
///
/// It lives here, beside [`EnvLookup`], rather than in `consts`: the deferral is a
/// cross-crate contract now — the interpreter binds a step's operands, the runner
/// binds `work_dir` and the `env` baseline, and the sandbox composer binds a policy
/// path — all through the one primitive below.
pub(crate) const RUN_INJECTED_ENV: [&str; 3] =
    ["AFKD_SCRATCH_DIR", "AFKD_INSTANCE", "AFKD_INSTANCE_COUNT"];

/// The opening token of an `@{env:NAME}` reference as it survives the const pass.
const ENV_REF_OPEN: &str = "@{env:";

/// Whether `s` carries a reference to a [`RUN_INJECTED_ENV`] variable. Matched by
/// substring so a composite like `@{env:AFKD_SCRATCH_DIR}/design.ok` counts too.
/// Callers use it as the cheap "is there anything to bind here" filter, so the
/// overwhelmingly common no-ref value is never rewritten or cloned.
pub fn has_run_injected_ref(s: &str) -> bool {
    RUN_INJECTED_ENV
        .iter()
        .any(|var| s.contains(&format!("{ENV_REF_OPEN}{var}}}")))
}

/// Late-bind every [`RUN_INJECTED_ENV`] reference in `raw` against `env` — the run's
/// child environment — returning the resolved string.
///
/// This is the **one** implementation of the late bind, shared by every surface that
/// carries such a literal to run time (the interpreter's step operands, the runner's
/// `work_dir` / `env` baseline, the sandbox composer's policy paths), so the surfaces
/// cannot drift. Only the run-injected names are bound: any *other* `@{env:…}` reaching
/// run time can only be an `@@{`-escaped literal (a typo already faulted `UndefinedEnv`
/// at load), so it is left verbatim, as is an unterminated `@{env:`.
///
/// # Errors
///
/// A message naming the variable when a run-injected reference has no value in `env` —
/// the fail-closed contract: a reference that cannot be resolved never falls through to
/// its own literal text. An **empty** value counts as absent, matching [`EnvLookup::get`].
pub fn late_bind_run_env(raw: &str, env: &BTreeMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(ENV_REF_OPEN) {
        let after = &rest[at + ENV_REF_OPEN.len()..];
        let Some(end) = after.find('}') else {
            // Unterminated `@{env:` — leave it verbatim and stop (no more refs).
            break;
        };
        let var = &after[..end];
        if !RUN_INJECTED_ENV.contains(&var) {
            // Not ours to bind: copy through the whole reference and keep scanning.
            out.push_str(&rest[..at + ENV_REF_OPEN.len() + end + 1]);
            rest = &after[end + 1..];
            continue;
        }
        let Some(value) = env.get(var).filter(|v| !v.is_empty()) else {
            return Err(format!(
                "run-injected variable `{var}` is not set in this run's environment"
            ));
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

    /// A run's child env, shaped like a real one: a stamped run dir under a
    /// namespaced service, and an instanced fire's copy index.
    fn run_env() -> BTreeMap<String, String> {
        [
            (
                "AFKD_SCRATCH_DIR".to_string(),
                "/home/u/.afkd/runs/afkd::selfdev/260721-073711-card-RpIanT60-1".to_string(),
            ),
            ("AFKD_INSTANCE".to_string(), "2".to_string()),
            ("AFKD_INSTANCE_COUNT".to_string(), "3".to_string()),
        ]
        .into_iter()
        .collect()
    }

    #[test]
    fn a_composite_string_binds_every_run_injected_ref() {
        let raw = "@{env:AFKD_SCRATCH_DIR}/résumé-@{env:AFKD_INSTANCE}\
                   -of-@{env:AFKD_INSTANCE_COUNT}/design.ok";
        assert_eq!(
            late_bind_run_env(raw, &run_env()).unwrap(),
            "/home/u/.afkd/runs/afkd::selfdev/260721-073711-card-RpIanT60-1/résumé-2-of-3/design.ok"
        );
    }

    #[test]
    fn a_non_injected_ref_and_an_unterminated_one_survive_verbatim() {
        // The `@@{`-escape survivor: a literal `@{env:OTHER}` reaching run time is
        // text, not a reference, and is left exactly as written — while a
        // run-injected ref in the same string still binds.
        let raw = "@{env:OTHER}/x/@{env:AFKD_INSTANCE}/@{env:UNTERMINATED";
        assert_eq!(
            late_bind_run_env(raw, &run_env()).unwrap(),
            "@{env:OTHER}/x/2/@{env:UNTERMINATED"
        );
        assert!(!has_run_injected_ref("@{env:OTHER}/x"));
        assert!(has_run_injected_ref(raw));
    }

    #[test]
    fn an_absent_or_empty_run_injected_value_fails_naming_the_variable() {
        // Fail-closed (never the literal), and empty reads as unset — the same rule
        // `EnvLookup::get` holds at load.
        let mut env = run_env();
        env.remove("AFKD_INSTANCE");
        let err = late_bind_run_env("/srv/w-@{env:AFKD_INSTANCE}", &env).unwrap_err();
        assert!(err.contains("AFKD_INSTANCE"), "{err}");
        env.insert("AFKD_INSTANCE".to_string(), String::new());
        assert!(late_bind_run_env("/srv/w-@{env:AFKD_INSTANCE}", &env).is_err());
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
