//! The one home for ADR-0073 §2's outward resolution walk.
//!
//! Two resolution surfaces fold the same rule — `consts.rs`'s `local_first` for
//! `@NAME` references and `validate.rs`'s `resolve_name` for sandbox/lifecycle
//! targets — so the chain gets one definition here rather than a copy each.

/// The namespaces an unqualified name is tried in, from inside a definition whose
/// enclosing namespace is `scope` — ADR-0073 §2's outward walk: the enclosing path
/// itself, then each shorter prefix, ending at the global `""`.
///
/// `"a::b::c"` yields `a::b::c`, `a::b`, `a`, `""`; the global scope `""` yields
/// just `""`. At depth ≤ 1 the chain is `[scope, ""]` — byte-for-byte the
/// local-first rule ADR-0072 §3 fixed, which is why widening is a no-op for every
/// config that predates nesting.
pub(crate) fn scope_chain(scope: &str) -> impl Iterator<Item = &str> {
    // Each rung is a prefix of `scope` cut at a `::`, so the walk borrows rather
    // than allocating; the final `""` is the global rung and is always yielded.
    std::iter::successors((!scope.is_empty()).then_some(scope), |p: &&str| {
        match p.rsplit_once("::") {
            Some((head, _)) => Some(head),
            None => None,
        }
    })
    .chain(std::iter::once(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chain walks outward: the enclosing path first, then each shorter prefix,
    /// and always the global `""` last — the shape both resolution surfaces fold.
    #[test]
    fn scope_chain_is_longest_first_to_global() {
        assert_eq!(
            scope_chain("a::b::c").collect::<Vec<_>>(),
            ["a::b::c", "a::b", "a", ""]
        );
        // Depth 1 is today's local-first pair, unchanged.
        assert_eq!(scope_chain("solo").collect::<Vec<_>>(), ["solo", ""]);
        // Global scope is the identity walk: one rung, the global one.
        assert_eq!(scope_chain("").collect::<Vec<_>>(), [""]);
        // Non-ASCII segments are cut at the `::` bytes like any other (the def side
        // never required `IDENT`), so a wide name walks outward intact.
        assert_eq!(
            scope_chain("räksmörgås::日本::e\u{0301}tage").collect::<Vec<_>>(),
            [
                "räksmörgås::日本::e\u{0301}tage",
                "räksmörgås::日本",
                "räksmörgås",
                ""
            ]
        );
    }
}
