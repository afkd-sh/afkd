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
    DELETE_DIR_KEYS, DELETE_FILE_KEYS, LIFECYCLE_KEYS, PREDICATE_KEYS, RUN_CMD_KEYS, SERVICE_KEYS,
    STEP_KEYWORDS,
};
use crate::triggers::{
    DAILY_KEYS, FSWATCH_DURATION_KEYS, FSWATCH_KEYS, HOURLY_KEYS, INTERVAL_DURATION_KEYS,
    MONTHLY_KEYS, NONE_KEYS, WEBHOOK_KEYS,
};

/// The top-level directive spellings dispatched by `parse_top_level_item` that are
/// *not* definition kinds: one keyword taking an operand rather than a `NAME { … }`
/// body. `map` is a definition kind (`map NAME { … }`) and so lives in
/// [`DEFINITION_KINDS`], but it is listed here too because it also reads as a
/// directive — the union folds the duplicate away.
const TOP_LEVEL_DIRECTIVES: &[&str] = &[
    "include",
    "const",
    "runs_dir",
    "sparkline_style",
    "map",
    "foreach",
    "bind",
    "top",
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
        PREDICATE_KEYS,
        DELETE_FILE_KEYS,
        DELETE_DIR_KEYS,
        CREATE_DIR_KEYS,
        DAILY_KEYS,
        HOURLY_KEYS,
        MONTHLY_KEYS,
        FSWATCH_KEYS,
        WEBHOOK_KEYS,
        NONE_KEYS,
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
        // out-of-order entry would signal the union broke.
        let mut sorted = words.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(words, sorted, "dsl_keywords must be sorted and de-duped");

        // A witness from each family so a dropped table is caught here, not only in
        // the downstream grammar guard.
        for expected in [
            "workflow",        // definition kind
            "afkd_reload",     // step keyword
            "group",           // service key
            "worker",          // agent key
            "detached",        // run_cmd key
            "create_parents",  // create_dir key
            "between",         // hourly trigger key
            "listen",          // webhook trigger key
            "every",           // interval duration key
            "sparkline_style", // top-level directive
            "not",             // connective
        ] {
            assert!(
                words.contains(&expected),
                "dsl_keywords is missing `{expected}`"
            );
        }
    }
}
