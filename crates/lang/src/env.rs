//! The run context a `@{run:KEY}` reference late-binds against (ADR-0064): its keys,
//! the scratch-dir env var every child gets, and the one late bind; and the rule an
//! environment variable's name follows, which a service's `env` keys and a sandbox's `env`
//! entries share.

use std::collections::BTreeMap;

/// The environment variable naming the per-run scratch directory, injected into every
/// child afkd spawns and expanded by the shell, not by afkd; a config value names the
/// scratch dir through `@{run:scratch_dir}` instead.
pub const ENV_SCRATCH_DIR: &str = "AFKD_SCRATCH_DIR";

/// The run's scratch dir as a path in a sandbox's `read_write`: the literal lowering adds
/// to every sandbox (§10.1) and the composer binds late. Lowered text may not hold a
/// `@{run:` reference otherwise, so this literal in a lowered level is always lowering's
/// own bind, which does not count as the level naming a path.
pub const SCRATCH_BIND: &str = "@{run:scratch_dir}";

/// The keys of the run context a `@{run:KEY}` reference may name at a late-binding
/// position: `scratch_dir` and `name`, its last component. Here because the late bind is a
/// cross-crate contract: the interpreter, the runner and the sandbox composer all bind
/// through [`bind_run_context`].
pub const CONTEXT_KEYS: [&str; 2] = ["scratch_dir", "name"];

/// The opening token of a `@{run:KEY}` reference.
const RUN_REF_OPEN: &str = "@{run:";

/// Whether `name` is an environment variable's name, `[A-Za-z_][A-Za-z0-9_]*` (§10.1,
/// §12.1): letters, digits and `_`, not starting with a digit.
#[must_use]
pub fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `name` as an environment variable name: every other character `_`, and `_` before a
/// leading digit.
pub(crate) fn env_name(name: &str) -> String {
    let fixed: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if fixed.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{fixed}")
    } else {
        fixed
    }
}

/// Whether `s` carries a reference to a [`CONTEXT_KEYS`] key, by substring, so a
/// composite like `@{run:scratch_dir}/design.ok` counts; the cheap filter that spares the
/// common no-ref value a rewrite.
#[must_use]
pub fn has_context_ref(s: &str) -> bool {
    CONTEXT_KEYS
        .iter()
        .any(|k| s.contains(&format!("{RUN_REF_OPEN}{k}}}")))
}

/// Late-binds every [`CONTEXT_KEYS`] reference in `raw` against `map`, the one
/// implementation every surface shares. `map` is keyed by context key and built from the
/// `RunContext`, never the child environment, so an `env` binding cannot move it; any
/// other `@{run:…}` is literal text and left verbatim.
///
/// # Errors
///
/// A message naming the key when a context reference has no value, or an empty one: an
/// unresolvable reference never falls through to its own literal text.
pub fn bind_run_context(raw: &str, map: &BTreeMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(RUN_REF_OPEN) {
        let after = &rest[at + RUN_REF_OPEN.len()..];
        let Some(end) = after.find('}') else {
            // Unterminated: leave it verbatim and stop.
            break;
        };
        let key = &after[..end];
        if !CONTEXT_KEYS.contains(&key) {
            // Not ours to bind: copy the whole reference through.
            out.push_str(&rest[..=(at + RUN_REF_OPEN.len() + end)]);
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
                "scratch_dir".to_owned(),
                "/home/u/.local/state/afkd/runs/afkd.selfdev/260721-073711-card-RpIanT60-1"
                    .to_owned(),
            ),
            (
                "name".to_owned(),
                "260721-073711-card-RpIanT60-1".to_owned(),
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
            "/home/u/.local/state/afkd/runs/afkd.selfdev/260721-073711-card-RpIanT60-1/\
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
        map.insert("name".to_owned(), String::new());
        assert!(bind_run_context("/srv/w-@{run:name}", &map).is_err());
    }
}
