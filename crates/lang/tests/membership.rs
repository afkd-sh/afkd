//! Membership (reference §3.3, §14.24, §14.25): `map.has_key(m, key)` and
//! `list.contains(xs, x)` format as `|>` steps (§3.8), a negated one in parentheses. Whether a
//! program's membership checks (the calls' rules, and `in`, which is no operator) is the
//! conformance cases in `tests/conformance/calls/`, which stay as written.

use afkd_lang::format;

use crate::support;

/// The case `has_key_and_contains`: both calls over every kind of map and list a program
/// holds, a member taking the list's enum, an empty `[ ]` its item type from the item,
/// and `!` negating either without parentheses, in conditions, assignments and arguments.
const CALLS: &str = include_str!("conformance/calls/has_key_and_contains/apps/calls.afk");

#[test]
fn has_key_and_contains_format_as_steps() {
    let formatted = format(CALLS, support::agents()).expect("the case formats");
    assert_eq!(
        format(&formatted, support::agents()).as_deref(),
        Ok(formatted.as_str()),
        "the formatted case is a fixed point"
    );
    for step in [
        "if counts |> map.has_key(t) {",
        "if !(TARGETS |> list.contains(t)) && TARGETS |> list.contains(Staging) {",
        "found = found || !(OWNERS |> map.has_key(\"web-ui\"))",
        "report(!([Target.Production, Staging] |> list.contains(t)))",
        // A map literal does not head a chain, so that call stays; so does a `mut` argument.
        "found = found && map.has_key({ \"naïve — 素朴\": 1 }, site.name)",
        "map.delete(mut counts, t)",
    ] {
        assert!(formatted.contains(step), "{step}\n{formatted}");
    }
}
