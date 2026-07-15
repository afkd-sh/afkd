//! The `@{run:…}` reference form: run-fact interpolation in a lifecycle comment
//! (ADR-0064).
//!
//! `@{run:KEY}` is a **second reserved namespace** beside `@{env:NAME}`
//! (ADR-0056), but a two-layer one. The config core (`afkd-config`'s const pass)
//! leaves it intact — it is vendor-blind (ADR-0006) and cannot tell an `on_claim`
//! comment from an `on_done` one, so it neither resolves nor faults on a `run:`
//! reference. This module is the **downstream** half both a vendor settings parser
//! and a vendor dispatch call, so the syntax and the key set are agreed in one
//! place:
//!
//! - [`check`] runs at parse time, where the vendor *does* know it is reading a
//!   `comment` inside a given lifecycle moment: a `@{run:…}` in a claim-time
//!   comment — where no run has happened — is a hard fault, and an unknown key is a
//!   hard fault, never a silent empty string.
//! - [`substitute`] runs at run end, replacing each `@{run:KEY}` with the rendered
//!   value from the attempt's [`RunFacts`].
//!
//! Escaping is **not** this module's concern: the const pass already collapses
//! `@@{` → `@{` before a vendor ever sees the comment, so by here every
//! `@{run:KEY}` is a genuine reference (ADR-0064, the accepted limitation).

use crate::narrate;
use crate::step::RunFacts;

/// The run facts a `@{run:KEY}` reference may name — the single source of truth the
/// legality check and the substitution both read. Kept to exactly the three keys
/// ADR-0064 names; a later change extends run-fact interpolation by adding a key here
/// (and its rendering in [`render`]). `tokens`/`outcome` are deliberately absent.
pub const KEYS: [&str; 3] = ["duration", "cost", "turns"];

/// The **pre-run** run facts a `@{run:KEY}` reference may name — the fact set legal
/// *before* a run, in a unit-bearing (claim-bearing) context, deliberately **disjoint**
/// from [`KEYS`] (the post-run set for lifecycle comments). One `@{run:…}` namespace,
/// two fact sets, two legality rules (ADR-0067): folding `thread` into [`KEYS`] would
/// legalize `@{run:thread}` inside an `on_claim` comment and `@{run:cost}` inside a
/// session key, so the two lists are kept apart. Consumed by the app's load-time
/// keyless-gate check via [`mentions_pre_run`].
pub const PRE_RUN_KEYS: [&str; 1] = ["thread"];

/// The `@{run:` opener a genuine reference starts with (the `run:` namespace inside
/// the const pass's `@{…}` interpolation form).
const OPENER: &str = "@{run:";

/// A malformed `@{run:…}` reference found by [`check`] — the **first** fault only,
/// mapped by the vendor into its own `SettingsError` at the comment's `path:line`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRefFault {
    /// A `@{run:…}` reference appears in a comment dispatched with no run behind it
    /// (a claim-time `on_claim` comment, where no fire has happened). Carries the
    /// key so the fault can name it.
    ReservedContext {
        /// The referenced key, so the fault names the offending reference.
        key: String,
    },
    /// A `@{run:KEY}` reference whose `KEY` is none of [`KEYS`].
    UnknownKey {
        /// The unrecognized key.
        key: String,
    },
}

/// Check a comment's text for `@{run:…}` legality, given whether run facts are
/// available at this moment (`true` for `on_done`/`on_fail`/`on_needs_input`,
/// `false` for `on_claim`). Returns the first fault, or `Ok(())` when every
/// reference is legal (or there are none).
///
/// When facts are unavailable, any reference at all is a [`RunRefFault::ReservedContext`].
/// When they are available, each referenced key must be in [`KEYS`]; the first
/// unknown key is a [`RunRefFault::UnknownKey`].
pub fn check(text: &str, run_available: bool) -> Result<(), RunRefFault> {
    for key in refs(text) {
        if !run_available {
            return Err(RunRefFault::ReservedContext { key });
        }
        if !KEYS.contains(&key.as_str()) {
            return Err(RunRefFault::UnknownKey { key });
        }
    }
    Ok(())
}

/// Substitute each `@{run:KEY}` in `text` with its rendered value from `facts`.
/// A key outside [`KEYS`] cannot occur once [`check`] has passed at parse time, so
/// it defensively survives literal here rather than faulting at run end.
pub fn substitute(text: &str, facts: &RunFacts) -> String {
    // The overwhelmingly common no-reference case scans and allocates nothing extra.
    if !text.contains(OPENER) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPENER) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPENER.len()..];
        match after.find('}') {
            Some(end) => {
                let key = &after[..end];
                match render(key, facts) {
                    Some(value) => out.push_str(&value),
                    // An unknown key survives literal (check has already passed).
                    None => {
                        out.push_str(OPENER);
                        out.push_str(key);
                        out.push('}');
                    }
                }
                rest = &after[end + 1..];
            }
            // An unterminated `@{run:` has no closing `}`: copy it verbatim and stop.
            None => {
                out.push_str(OPENER);
                rest = after;
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Render one run-fact key against `facts`, matching the interpreter's finished
/// line (`interp.rs`): `duration` via [`narrate::format_duration`], `cost` as
/// `$<2dp>`, `turns` as a bare integer (`0` when no agent confirmed a count — the
/// user writes the literal `" turns"` after it). An unknown key is `None`.
fn render(key: &str, facts: &RunFacts) -> Option<String> {
    match key {
        "duration" => Some(narrate::format_duration(facts.duration)),
        "cost" => Some(format!("${:.2}", facts.cost)),
        "turns" => Some(facts.turns.unwrap_or(0).to_string()),
        _ => None,
    }
}

/// Whether `text` mentions any **pre-run** run fact ([`PRE_RUN_KEYS`], i.e.
/// `@{run:thread}`) — the single source of truth the app's load-time keyless-gate
/// check calls, so "is this a pre-run reference" is decided beside [`check`]/
/// [`substitute`] rather than re-implemented as a raw string scan.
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
    use crate::signal::Signal;
    use std::time::Duration;

    /// Facts with crafted duration/cost/turns for the render assertions.
    fn facts() -> RunFacts {
        RunFacts {
            outcome: Signal::Proceed,
            duration: Duration::from_secs(5),
            cost: 1.5,
            turns: Some(3),
            tokens: None,
        }
    }

    #[test]
    fn check_accepts_a_known_key_when_run_available() {
        assert_eq!(check("done in @{run:duration}", true), Ok(()));
        assert_eq!(check("cost @{run:cost}, @{run:turns} turns", true), Ok(()));
    }

    #[test]
    fn check_accepts_a_comment_with_no_run_ref_at_claim_time() {
        assert_eq!(check("just a literal comment", false), Ok(()));
    }

    #[test]
    fn check_rejects_any_ref_when_run_unavailable() {
        assert_eq!(
            check("done in @{run:duration}", false),
            Err(RunRefFault::ReservedContext {
                key: "duration".to_string()
            })
        );
    }

    #[test]
    fn check_rejects_an_unknown_key() {
        assert_eq!(
            check("@{run:bogus}", true),
            Err(RunRefFault::UnknownKey {
                key: "bogus".to_string()
            })
        );
        // `tokens` and `outcome` are on RunFacts but deliberately not referenceable.
        assert_eq!(
            check("@{run:tokens}", true),
            Err(RunRefFault::UnknownKey {
                key: "tokens".to_string()
            })
        );
    }

    #[test]
    fn substitute_renders_each_key() {
        assert_eq!(
            substitute(
                "done in @{run:duration} — @{run:cost}, @{run:turns} turns",
                &facts()
            ),
            "done in 5.00s — $1.50, 3 turns"
        );
    }

    #[test]
    fn substitute_renders_absent_turns_as_zero() {
        let facts = RunFacts::none();
        assert_eq!(substitute("@{run:turns} turns", &facts), "0 turns");
    }

    #[test]
    fn substitute_leaves_a_non_run_ref_untouched() {
        // A `@{…}` that is not a `run:` reference never reaches this module (the
        // const pass owns it); substitute only touches `@{run:` openers.
        let facts = facts();
        assert_eq!(
            substitute("literal @{env:X} text", &facts),
            "literal @{env:X} text"
        );
        assert_eq!(substitute("no refs at all", &facts), "no refs at all");
    }

    #[test]
    fn mentions_pre_run_finds_thread_only_and_keeps_the_sets_apart() {
        // `@{run:thread}` is the pre-run set; the post-run keys are not.
        assert!(mentions_pre_run("x @{run:thread} y"));
        assert!(!mentions_pre_run("@{run:cost}"));
        assert!(!mentions_pre_run("@{run:duration} @{run:turns}"));
        assert!(!mentions_pre_run("no refs at all"));
        // The two fact sets stay disjoint: the post-run set is untouched.
        assert_eq!(KEYS, ["duration", "cost", "turns"]);
        assert_eq!(PRE_RUN_KEYS, ["thread"]);
    }

    #[test]
    fn substitute_survives_an_unterminated_opener() {
        assert_eq!(
            substitute("dangling @{run:dur", &facts()),
            "dangling @{run:dur"
        );
    }
}
