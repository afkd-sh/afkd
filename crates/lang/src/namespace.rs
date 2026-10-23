//! The one home for a name's identity key ([`fold_name`]) and its on-disk and on-ref
//! segment ([`name_segment`]), which the run dir and the worktree branch both use.

/// A service's identity as a path- and ref-safe segment: the case fold and nothing else,
/// so `Selfdev.Develop.1` writes `…/runs/selfdev.develop.1`. A v2 identifier joined by
/// `.` is already legal to every filesystem and to git. The fold cannot collide within a
/// config, since two names that fold alike are refused as one.
pub fn name_segment(name: &str) -> String {
    fold_name(name)
}

/// A name's identity key: two names that fold alike are the same name. Unicode simple
/// lowercasing with no locale tailoring, so the fold is identical on every host and
/// idempotent; its one context rule is Greek final sigma. Not full case folding (`ß` and
/// `SS` stay two names) and no normalization (NFC and NFD stay two names).
pub fn fold_name(name: &str) -> String {
    name.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one segment both the run dir and the worktree branch use, pinned for every
    /// name shape the DSL can produce: the case fold alone.
    #[test]
    fn name_segment_is_the_case_fold_alone() {
        let cases = [
            // `::` is not special: the v1 separator is gone, so nothing substitutes it.
            ("a::b", "a::b"),
            ("Afkd::Develop", "afkd::develop"),
            // A packaged instance copy is written exactly as authored, bar case.
            ("selfdev.develop.0", "selfdev.develop.0"),
            ("Selfdev.Develop.1", "selfdev.develop.1"),
            // The fold is Unicode, not ASCII — an ASCII-only `make_ascii_lowercase`
            // would leave `MÜNCHEN`'s `Ü` standing and start a second corpus beside it.
            ("MÜNCHEN.Bereitstellung", "münchen.bereitstellung"),
            ("prune_runs", "prune_runs"),
            // A lone `:` is not touched either.
            ("a:b", "a:b"),
        ];
        for (name, segment) in cases {
            assert_eq!(name_segment(name), segment, "{name}");
            assert_eq!(name_segment(name), fold_name(name), "{name}");
            // Idempotent: the readers fold a segment that has already been folded
            // (`runs.rs`), so `f(f(x))` must be `f(x)`.
            assert_eq!(name_segment(segment), segment, "idempotence: {name}");
        }
    }

    /// The fold is simple lowercasing, and the card's two non-goals are pinned so a
    /// later reader does not reach for a case-folding or normalization crate.
    #[test]
    fn fold_name_is_simple_lowercase_not_case_folding_or_normalization() {
        assert_eq!(fold_name("Afkd.Develop"), "afkd.develop");
        assert_eq!(fold_name("MÜNCHEN"), "münchen");
        // Not full case folding: `ß` and `SS` stay two distinct names.
        assert_ne!(fold_name("straße"), fold_name("STRASSE"));
        assert_eq!(fold_name("STRASSE"), "strasse");
        // Not normalization: a composed `é` and a decomposed `e` + U+0301 stay two
        // names, as they already do today.
        assert_ne!(fold_name("\u{e9}tage"), fold_name("e\u{301}tage"));
        // The one context-sensitive rule: final sigma. `ΟΔΟΣ` lowercases to a *final*
        // sigma, so a name authored with a medial `σ` is a different name.
        assert_eq!(fold_name("ΟΔΟΣ"), "οδος");
        assert_ne!(fold_name("ΟΔΟΣ"), "οδοσ");
        // Idempotent, which every keyed lookup relies on.
        for name in ["Afkd.Develop", "MÜNCHEN", "ΟΔΟΣ", "straße", "已部署"] {
            assert_eq!(fold_name(&fold_name(name)), fold_name(name), "{name}");
        }
    }
}
