//! The config layer's DSL keyword vocabulary as one queryable surface.
//!
//! Every keyword the config parser recognizes already lives in a table beside the
//! production that reads it — [`grammar`](crate::grammar)'s definition/step/key sets
//! and [`triggers`](crate::triggers)' per-kind key sets. This module unites those
//! tables (plus the two vocabulary sources with no table — the top-level directive
//! spellings dispatched inline in `parse_top_level_item`, and the `not`/`in`
//! connectives recognized mid-production) into one sorted, de-duped list.
//!
//! It adds no new source of truth: it is a *view* of the existing consts, so a new
//! keyword lands in the view the moment its table gains it. The tooling guard (the
//! VS Code grammar drift test) reads this to diff the parser's vocabulary against the
//! hand-authored syntax file — "derived instead of transcribed".
//!
//! Trigger *kinds* and worker *kinds* live in the app's provider registry, not here,
//! and vendor *settings* keys live in each provider crate; the guard unions those in
//! separately. This surface is exactly the vocabulary the config crate itself owns.

use crate::grammar::{
    AGENT_KEYS, AGENT_OVERRIDE_KEYS, COMMAND_KEYWORDS, CREATE_DIR_KEYS, DEFINITION_KINDS,
    DELETE_DIR_KEYS, DELETE_FILE_KEYS, LIFECYCLE_KEYS, PREDICATE_KEYS, QUEUE_DEF_KEYS, QUEUE_KEYS,
    RUN_CMD_KEYS, SERVICE_KEYS, STEP_KEYWORDS,
};
use crate::triggers::{
    DAILY_KEYS, FSWATCH_DURATION_KEYS, FSWATCH_KEYS, HOURLY_KEYS, INTERVAL_DURATION_KEYS,
    INTERVAL_KEYS, MANUAL_KEYS, MONTHLY_KEYS, WEBHOOK_KEYS,
};

/// The top-level directive spellings dispatched by `parse_top_level_item` that are
/// *not* definition kinds: one keyword taking an operand rather than a `NAME { … }`
/// body. `map` and `plugin` are spelled `NAME { … }` but are neither of them one of
/// the [`DEFINITION_KINDS`] (the kinds a `WORD NAME { … }` shape is matched against),
/// so they are named here — this is their only table.
const TOP_LEVEL_DIRECTIVES: &[&str] = &[
    "include", "const", "runs_dir", "map", "foreach", "bind", "top", "keys", "plugin",
];

/// The connective keywords that select no sub-production but are recognized inline:
/// `not` is the guard unary operator ([`crate::grammar`] parse_unary), `in` is the
/// `foreach … in` connective, and `else` is the positionally-recognized branch of an
/// `if <guard> { … } else { … }` step. None owns a key table, so they are named here.
const CONNECTIVES: &[&str] = &["not", "in", "else"];

/// The config crate's full DSL keyword vocabulary — the sorted, de-duped union of
/// every keyword table this crate owns. See the module docs for what is (and is not)
/// in scope.
pub fn dsl_keywords() -> Vec<&'static str> {
    let tables: &[&[&str]] = &[
        DEFINITION_KINDS,
        STEP_KEYWORDS,
        COMMAND_KEYWORDS,
        SERVICE_KEYS,
        AGENT_KEYS,
        AGENT_OVERRIDE_KEYS,
        RUN_CMD_KEYS,
        LIFECYCLE_KEYS,
        QUEUE_KEYS,
        QUEUE_DEF_KEYS,
        PREDICATE_KEYS,
        DELETE_FILE_KEYS,
        DELETE_DIR_KEYS,
        CREATE_DIR_KEYS,
        DAILY_KEYS,
        HOURLY_KEYS,
        MONTHLY_KEYS,
        FSWATCH_KEYS,
        WEBHOOK_KEYS,
        MANUAL_KEYS,
        INTERVAL_KEYS,
        INTERVAL_DURATION_KEYS,
        FSWATCH_DURATION_KEYS,
        TOP_LEVEL_DIRECTIVES,
        CONNECTIVES,
    ];
    let mut words: Vec<&'static str> = tables.iter().flat_map(|t| t.iter().copied()).collect();
    words.sort_unstable();
    words.dedup();
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dsl_keywords_is_sorted_deduped_and_carries_each_family() {
        let words = dsl_keywords();

        // Sorted and de-duped: the guard diffs it as a set, so a stray duplicate or
        // out-of-order entry would signal the union broke. Strictly increasing is
        // both properties in one predicate — asserted directly, not by re-running
        // `sort`/`dedup` over the answer (that would only prove they are idempotent).
        if let Some(pair) = words.windows(2).find(|w| w[0] >= w[1]) {
            panic!("dsl_keywords must be strictly increasing, but `{pair:?}` is not");
        }

        // One witness per table `dsl_keywords` unions, so a dropped table is caught
        // here and not only in the downstream grammar guard. Where a table is a
        // *subset* of a sibling (the command steps are also step keywords, `daily`'s
        // keys are all `hourly` keys too) no witness can single it out; those rows
        // name the table that would still supply the word.
        for (expected, table) in [
            ("workflow", "DEFINITION_KINDS"),
            ("afkd_reload", "STEP_KEYWORDS"),
            ("path_exists", "COMMAND_KEYWORDS (⊆ STEP_KEYWORDS)"),
            ("icon", "SERVICE_KEYS"),
            ("worker", "AGENT_KEYS"),
            ("prompt_file", "AGENT_OVERRIDE_KEYS"),
            ("detached", "RUN_CMD_KEYS"),
            ("wait", "LIFECYCLE_KEYS"),
            ("priority", "QUEUE_KEYS"),
            ("parallelism", "QUEUE_DEF_KEYS"),
            ("force", "DELETE_FILE_KEYS (⊆ DELETE_DIR_KEYS)"),
            ("recurse", "DELETE_DIR_KEYS"),
            ("create_parents", "CREATE_DIR_KEYS"),
            ("days", "DAILY_KEYS (⊆ HOURLY_KEYS)"),
            ("between", "HOURLY_KEYS"),
            ("day", "MONTHLY_KEYS"),
            ("glob", "FSWATCH_KEYS"),
            ("listen", "WEBHOOK_KEYS"),
            ("every", "INTERVAL_DURATION_KEYS (⊆ INTERVAL_KEYS)"),
            ("catch_up", "INTERVAL_KEYS (⊆ the three wall-clock kinds')"),
            ("debounce", "FSWATCH_DURATION_KEYS (⊆ FSWATCH_KEYS)"),
            ("runs_dir", "TOP_LEVEL_DIRECTIVES"),
            ("not", "CONNECTIVES"),
        ] {
            assert!(
                words.contains(&expected),
                "dsl_keywords is missing `{expected}` — {table} dropped out of the union"
            );
        }

        // The two remaining tables are deliberately **empty** (a `manual` trigger and
        // the filesystem predicates declare no keys), so they contribute no word to
        // witness. Should either gain one, it needs a row above.
        assert!(PREDICATE_KEYS.is_empty(), "PREDICATE_KEYS needs a witness");
        assert!(MANUAL_KEYS.is_empty(), "MANUAL_KEYS needs a witness");
    }
}
