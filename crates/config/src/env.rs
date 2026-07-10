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

use std::collections::HashMap;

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
