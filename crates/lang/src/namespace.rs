//! The one home for a name's identity key ([`fold_name`]) and for encoding a qualified
//! name into a flat path- or ref-safe segment ([`name_segment`]): the run dir and the
//! worktree branch both need the `::` out of a name, so the encoding is defined once
//! here rather than once per consumer.

/// A service's qualified name (ADR-0072/ADR-0073) as a flat **path- or ref-safe
/// segment**: the `::` namespace separator becomes `.`, so `afkd::prune_runs`
/// writes to `…/runs/afkd.prune_runs` and cuts the branch
/// `afkd/run/afkd.prune_runs/<token>` — the `pkg.name` identity lang-v2 §3.6 fixes
/// for the run directory and the branch segment. An n-level name collapses the same
/// way at every depth (`a::b::c` → `a.b.c`), staying one segment rather than
/// nesting, and an instance copy's `.<index>` suffix (lang-v2 §12.5) passes through
/// untouched: `Afkd::Develop.1` → `afkd.develop.1`.
///
/// For a **path**, `::` is a legal POSIX filename byte but a hostile one — it reads
/// as a scheme/drive separator to half the tooling that touches a path, it splits
/// `host:path` for `scp`/`rsync`, and it is illegal on Windows and reserved by some
/// network filesystems, so a `runs_dir` on a mounted share breaks on the namespace
/// segment alone. For a **git ref** it is not hygiene but correctness:
/// `git check-ref-format` forbids `:` outright, so a raw namespaced name cannot name
/// a branch at all, while a `.` inside a component is legal. Identity itself is
/// untouched: `::` stays in the config, on the wire, and in the dashboard — only the
/// encoded leaf is affected.
///
/// The mapping is deliberately **not** reversible, and it collapses two ways. A
/// namespaced `a::b` and a flat service literally named `a.b` land on one directory
/// and one branch: accepted (two such services are already a config smell, and the
/// per-run token keeps their runs distinct), and left standing on purpose — ADR-0072
/// §3 keys uniqueness on `(namespace, bare)`, so the pair is a legal config. Case
/// collapses too, via [`fold_name`], but that one **cannot** happen within a config:
/// two names that fold alike are the same name, so the load rejects the
/// pair at load and only one of them can ever reach a run dir.
///
/// A pure seam, shared by the run-dir writer (`afkd-app`'s `scratch_root`) and its
/// readers, and by the worktree adapter (`afkd-system`'s `GitWorktrees`), so no site
/// rebuilds the segment by hand.
pub fn name_segment(name: &str) -> String {
    fold_name(name).replace("::", ".")
}

/// A name's **identity key**: two DSL names that fold alike are the same name, so
/// `Afkd::Develop` and `afkd::develop` are one service, one run corpus and one
/// branch. Every site that uses a definition, const or map name as a key or compares
/// two of them folds through here; [`name_segment`] is this fold plus the `::` → `.`
/// encoding.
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

    /// The one encoding both the run dir and the worktree branch fold, pinned for
    /// every name shape the DSL can produce.
    #[test]
    fn name_segment_encodes_only_the_namespace_separator() {
        // Flat, two-segment, and n-segment (ADR-0073's nested names).
        assert_eq!(name_segment("prune_runs"), "prune_runs");
        assert_eq!(name_segment("afkd::prune_runs"), "afkd.prune_runs");
        assert_eq!(name_segment("a::b::c"), "a.b.c");
        // Nothing but `::` is touched — a name with dashes/underscores/digits/unicode
        // survives byte-for-byte, and a lone `:` is not a separator.
        assert_eq!(
            name_segment("lunchbox::digest-2_v3"),
            "lunchbox.digest-2_v3"
        );
        assert_eq!(name_segment("grp::部署"), "grp.部署");
        assert_eq!(name_segment("a:b"), "a:b");
        // The accepted, documented collision: a flat `afkd.prune_runs` maps to itself, i.e.
        // onto the same dir/branch as `afkd::prune_runs`. A decision, not an oversight — a
        // reversible escape was rejected, so pin the collapse so nobody "fixes" it silently.
        assert_eq!(name_segment("afkd.prune_runs"), "afkd.prune_runs");
        // The property `git check-ref-format` actually checks: no `:` survives in a
        // qualified name at any depth, so the encoded segment can name a branch.
        assert!(!name_segment("lunchbox::promo::develop").contains(':'));
        // Case is not identity: a PascalCase rename reaches the corpus it already had.
        assert_eq!(name_segment("Afkd::Develop"), "afkd.develop");
        assert_eq!(name_segment("AFKD::DEVELOP"), "afkd.develop");
        // An instance copy's `.<index>` rides through: lang-v2 §12.5's on-disk form.
        assert_eq!(name_segment("Afkd::Develop.1"), "afkd.develop.1");
        // …and the fold is Unicode, not ASCII — an ASCII-only `make_ascii_lowercase`
        // would leave `MÜNCHEN`'s `Ü` standing and start a second corpus beside it.
        assert_eq!(name_segment("MÜNCHEN"), "münchen");
        assert_eq!(
            name_segment("München::Bereitstellung"),
            "münchen.bereitstellung"
        );
        // Idempotent over every shape above: the readers fold a segment that has
        // already been folded (`runs.rs`), so `f(f(x))` must be `f(x)`.
        for name in [
            "prune_runs",
            "afkd::prune_runs",
            "a::b::c",
            "lunchbox::digest-2_v3",
            "grp::部署",
            "a:b",
            "afkd.prune_runs",
            "Afkd::Develop",
            "Afkd::Develop.1",
            "MÜNCHEN",
            "München::Bereitstellung",
            "MÜNCHEN::Bereitstellung.0",
        ] {
            let once = name_segment(name);
            assert_eq!(name_segment(&once), once, "idempotence: {name}");
        }
    }

    /// The fold is simple lowercasing, and the card's two non-goals are pinned so a
    /// later reader does not reach for a case-folding or normalization crate.
    #[test]
    fn fold_name_is_simple_lowercase_not_case_folding_or_normalization() {
        assert_eq!(fold_name("Afkd::Develop"), "afkd::develop");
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
        for name in ["Afkd::Develop", "MÜNCHEN", "ΟΔΟΣ", "straße", "已部署"] {
            assert_eq!(fold_name(&fold_name(name)), fold_name(name), "{name}");
        }
    }
}
