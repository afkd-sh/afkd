//! Membership (reference §3.3, §14.24, §14.25): `map.has_key(m, key)` and
//! `list.contains(xs, x)` format as written. Whether a program's membership checks (the calls'
//! rules, and `in`, which is no operator) is the conformance cases in
//! `tests/conformance/calls/`.

use afkd_lang::format;

use crate::support;

/// The case `has_key_and_contains`: both calls over every kind of map and list a program
/// holds, a member taking the list's enum, an empty `[ ]` its item type from the item,
/// and `!` negating either without parentheses, in conditions, assignments and arguments.
const CALLS: &str = include_str!("conformance/calls/has_key_and_contains/apps/calls.afk");

#[test]
fn has_key_and_contains_format_as_written() {
    assert_eq!(format(CALLS, support::agents()).as_deref(), Ok(CALLS));
}
