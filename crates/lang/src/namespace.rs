//! The one home for a name's identity key ([`fold_name`]) and for its on-disk and
//! on-ref segment ([`name_segment`]): the run dir and the worktree branch both name a
//! service by that segment, so it is defined once here rather than once per consumer.
//! A v2 identity (`pkg.name`, lang-v2 §3.6) is already path- and ref-safe, so today
//! the segment is the identity key itself.

/// A service's identity as a flat **path- or ref-safe segment**: the case fold
/// ([`fold_name`]) and nothing else, so `Selfdev.Develop.1` writes to
/// `…/runs/selfdev.develop.1` and cuts the branch `afkd/run/selfdev.develop.1/<token>`.
///
/// Nothing further needs encoding: a v2 identifier is `[A-Za-z_][A-Za-z0-9_]*`
/// (lang-v2 §2.4), a package joins it with one `.` (§3.6), and an instance copy's
/// `.<index>` suffix (§12.5) is the same byte. A `.` inside a path component or a
/// ref component is legal to every filesystem and to `git check-ref-format`. `::` is
/// not special: no loaded service name holds one.
///
/// The fold is deliberately **not** reversible, but it cannot collide within a
/// config: two names that fold alike are the same name, so the load rejects the
/// pair and only one of them can ever reach a run dir.
///
/// A pure seam, shared by the run-dir writer (`afkd-app`'s `scratch_root`) and its
/// readers, and by the worktree adapter (`afkd-system`'s `GitWorktrees`), so no site
/// rebuilds the segment by hand.
pub fn name_segment(name: &str) -> String {
    fold_name(name)
}

/// A name's **identity key**: two DSL names that fold alike are the same name, so
/// `Afkd.Develop` and `afkd.develop` are one service, one run corpus and one
/// branch. Every site that uses a definition, const or map name as a key or compares
/// two of them folds through here; [`name_segment`] is this fold.
///
/// [`str::to_lowercase`] is Unicode **simple lowercasing with no locale tailoring**,
/// so `I` maps to `i` on a Turkish host as everywhere else and the fold is identical
/// on every machine; it is idempotent, which the run-corpus reader
/// (`afkd-app`'s `runs.rs`) leans on when it folds a segment that is already folded.
/// It has exactly one context-sensitive rule — Greek final sigma, `ΟΔΟΣ` → `οδος`
/// with a final `ς` — so a name authored `οδοσ` stays a different name. Deterministic,
/// but worth knowing before it is met.
///
/// Deliberately **not** full case folding: `ß` and `SS` stay two names (full folding
/// would need a dependency, and the DSL has no need of it). Deliberately **not**
/// normalization either: an NFC `é` and an NFD `e\u{301}` stay two names, exactly as
/// today.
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
