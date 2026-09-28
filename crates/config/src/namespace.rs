//! The one home for ADR-0073 §2's outward resolution walk, for §3's
//! unknown-namespace diagnosis, and for encoding a qualified name into a flat
//! path- or ref-safe segment.
//!
//! Two resolution surfaces fold the same rule — `consts.rs`'s `local_first` for
//! `@NAME` references and `validate.rs`'s `resolve_name` for sandbox/lifecycle
//! targets — so the chain gets one definition here rather than a copy each. The
//! same two surfaces raise `UnknownNamespace`, so [`first_unknown_prefix`] (which
//! prefix to blame) and [`nearest_sibling`] (what to hint) live here beside it.
//! [`name_segment`] is the same story one layer out: the run dir and the worktree
//! branch both need the `::` out of a name, so the encoding is defined once here
//! rather than once per consumer.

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
/// two names that fold alike are the same name, so `check_unique_names` rejects the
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

/// Every namespace path `path` names or lies beneath, **shortest first**,
/// including `path` itself: `"a::b::c"` yields `a`, `a::b`, `a::b::c`.
///
/// The global namespace `""` names no node, so it yields nothing — which is what
/// makes this the prefix-closing operator for a declared-namespace registry: a
/// global def contributes no namespace, exactly as the old `filter(!is_empty)` did.
pub(crate) fn prefixes(path: &str) -> impl Iterator<Item = &str> {
    // Every rung is a slice of `path` cut at a `::`, so the walk borrows.
    path.match_indices("::")
        .map(|(i, _)| &path[..i])
        .chain((!path.is_empty()).then_some(path))
}

/// Whether `node` is `ancestor` or lies beneath it — the "names a node" test for a
/// registry held as exact declared paths rather than prefix-closed.
///
/// Both sides fold ([`fold_name`]), so a namespace declared `Afkd` names the node an
/// `afkd::x` lives under: a namespace is a name like any other.
pub(crate) fn is_under(node: &str, ancestor: &str) -> bool {
    let (node, ancestor) = (fold_name(node), fold_name(ancestor));
    node == ancestor
        || node
            .strip_prefix(&ancestor)
            .is_some_and(|rest| rest.starts_with("::"))
}

/// ADR-0073 §3's blamed subject: the **shortest prefix of `path` that names
/// nothing**, per the `exists` oracle; `None` when the whole path is a real node.
///
/// For `a::b::typo::x`'s namespace `a::b::typo` with `a::b` declared, that is
/// `a::b::typo` — "everything up to here is real, this step is not". At depth 1 a
/// path has no proper prefixes, so this is byte-for-byte the flat membership test
/// it replaces.
pub(crate) fn first_unknown_prefix(path: &str, exists: impl Fn(&str) -> bool) -> Option<&str> {
    prefixes(path).find(|prefix| !exists(prefix))
}

/// The hint for a blamed `path` (ADR-0073 §3/§4): the nearest of its **siblings** —
/// the nodes `declared` names that share `path`'s parent, and so its segment count.
///
/// Candidates are every prefix of every declared path, so an intermediate namespace
/// holding no def of its own is still offerable; they are deduped and sorted for a
/// deterministic tie-break before [`suggest::nearest`] scores them segment-wise. At
/// depth 1 the siblings are the top-level namespaces and the scoring is the flat
/// bare-token path — today's behaviour, unchanged.
///
/// The **scoring** runs folded, not just the parent test: `suggest::nearest` tolerates
/// one differing segment, so a blamed `Afkd::typo` scored raw against a declared
/// `afkd::coder` differs in two and earns no hint at all. The winner is mapped back to
/// its **declared literal**, so did-you-mean offers the spelling the operator can paste.
pub(crate) fn nearest_sibling<'a>(
    path: &str,
    declared: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let parent = fold_name(parent_of(path));
    // (folded candidate, its declared literal): the fold is what `nearest` scores, the
    // literal is what the operator is offered. First literal wins per folded key, after
    // a sort, so the choice is deterministic even where two spellings are allowed.
    let mut cands: Vec<(String, &str)> = declared
        .flat_map(prefixes)
        .filter(|node| fold_name(parent_of(node)) == parent)
        .map(|node| (fold_name(node), node))
        .collect();
    cands.sort_unstable();
    cands.dedup_by(|a, b| a.0 == b.0);
    let folded: Vec<&str> = cands.iter().map(|(f, _)| f.as_str()).collect();
    let hit = crate::suggest::nearest(&fold_name(path), &folded)?;
    cands
        .iter()
        .find(|(f, _)| *f == hit)
        .map(|(_, literal)| (*literal).to_string())
}

/// The namespace `path` sits in — everything before its last `::`, or the global
/// `""` for a top-level path.
fn parent_of(path: &str) -> &str {
    path.rsplit_once("::").map_or("", |(head, _)| head)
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

    /// The prefix closure is shortest-first and includes the path itself; the
    /// global namespace contributes nothing.
    #[test]
    fn prefixes_are_shortest_first_and_skip_the_global() {
        assert_eq!(
            prefixes("a::b::c").collect::<Vec<_>>(),
            ["a", "a::b", "a::b::c"]
        );
        assert_eq!(prefixes("solo").collect::<Vec<_>>(), ["solo"]);
        assert!(prefixes("").next().is_none());
        assert_eq!(
            prefixes("räksmörgås::日本::e\u{0301}tage").collect::<Vec<_>>(),
            [
                "räksmörgås",
                "räksmörgås::日本",
                "räksmörgås::日本::e\u{0301}tage",
            ]
        );
    }

    #[test]
    fn is_under_matches_the_node_and_its_subtree_only() {
        assert!(is_under("a::b", "a::b"));
        assert!(is_under("a::b::c", "a"));
        // A shared segment *prefix* is not an ancestor: `ab` is not under `a`.
        assert!(!is_under("ab::c", "a"));
        assert!(!is_under("a", "a::b"));
        // A namespace is a name, so it names its node in either spelling — including
        // one whose fold is non-ASCII.
        assert!(is_under("Afkd::Develop", "afkd"));
        assert!(is_under("afkd::develop", "AFKD"));
        assert!(is_under("München::部署", "münchen"));
        // …and the fold does not make a segment prefix an ancestor.
        assert!(!is_under("Afkdx::y", "afkd"));
    }

    /// ADR-0073 §3: the shortest prefix that names nothing is blamed, so the real
    /// prefixes above it are not, and neither is the whole path.
    #[test]
    fn first_unknown_prefix_blames_the_first_missing_step() {
        let declared = ["a::b::name", "a::sib::name", "top::x"];
        let exists = |p: &str| declared.iter().any(|d| is_under(d, p));

        assert_eq!(first_unknown_prefix("a::b", exists), None);
        assert_eq!(
            first_unknown_prefix("a::b::typo", exists),
            Some("a::b::typo")
        );
        assert_eq!(first_unknown_prefix("a::bb", exists), Some("a::bb"));
        assert_eq!(first_unknown_prefix("aa::b", exists), Some("aa"));
        // A real node holding no def *directly* is still a node.
        assert_eq!(first_unknown_prefix("a", exists), None);
    }

    /// The hint stays at the blamed prefix's depth: a sibling, never a cousin and
    /// never a different arity.
    #[test]
    fn nearest_sibling_hints_at_the_blamed_depth() {
        let declared = ["a::b::name", "a::sib::name", "top::x"];
        let decl = || declared.iter().copied();

        // Middle segment: the siblings of `a::bb` are `a::b` and `a::sib`.
        assert_eq!(nearest_sibling("a::bb", decl()).as_deref(), Some("a::b"));
        // First segment: the siblings are the top-level namespaces, hinted bare.
        assert_eq!(nearest_sibling("aa", decl()).as_deref(), Some("a"));
        assert_eq!(nearest_sibling("topp", decl()).as_deref(), Some("top"));
        // A blame under a childless node has no siblings at all, so the shallower
        // `a::b::name` is never offered across depths (§4's same-arity rule).
        assert_eq!(nearest_sibling("a::b::c::zzz", decl()), None);
        // Siblings exist at this depth, but none is a plausible typo.
        assert_eq!(nearest_sibling("xyzzy", decl()), None);
    }

    /// The hint survives a differently-cased blame, and it is offered in the
    /// **declared** spelling — folding only the parent test would leave the siblings
    /// available but unscorable, since `Afkd::sbi` differs from `afkd::sib` in two
    /// segments and `suggest::nearest` tolerates one.
    #[test]
    fn nearest_sibling_scores_folded_and_hints_the_declared_spelling() {
        let declared = ["Afkd::Sib::name", "Afkd::other::name", "Top::x"];
        let decl = || declared.iter().copied();

        assert_eq!(
            nearest_sibling("afkd::sbi", decl()).as_deref(),
            Some("Afkd::Sib")
        );
        assert_eq!(nearest_sibling("topp", decl()).as_deref(), Some("Top"));
        // A wide, non-ASCII declaration is hinted as declared too.
        let wide = ["MÜNCHEN::Bereitstellung"];
        assert_eq!(
            nearest_sibling("münche", wide.iter().copied()).as_deref(),
            Some("MÜNCHEN")
        );
        // Still no cross-depth and no wild guess.
        assert_eq!(nearest_sibling("afkd::sib::c::zzz", decl()), None);
        assert_eq!(nearest_sibling("xyzzy", decl()), None);
    }

    /// The two diagnostic call shapes must not drift: `consts.rs` asks a
    /// prefix-closed `HashSet` and `validate.rs` scans `(full, namespace)` def pairs
    /// with [`is_under`], and both must blame the same prefix and offer the same
    /// hint over one fixture.
    #[test]
    fn both_oracles_agree_on_the_blame_and_the_hint() {
        // A def-less intermediate (`a::b` holds no const of its own), a sibling at
        // depth 2, a wide segment, and a top-level peer.
        let defs = [
            ("a::b::c::NAME", "a::b::c"),
            ("a::b::sib::NAME", "a::b::sib"),
            ("räksmörgås::日本::NAME", "räksmörgås::日本"),
            ("top::NAME", "top"),
        ];
        // As `consts.rs` builds it: the declared namespaces, prefix-closed.
        let closed: std::collections::HashSet<&str> =
            defs.iter().flat_map(|(_, ns)| prefixes(ns)).collect();
        // As `validate.rs` passes it: the raw def namespaces, scanned.
        let scanned = |p: &str| defs.iter().any(|(_, ns)| is_under(ns, p));

        for path in [
            "a::b::sbi",
            "a::b::c::deeper",
            "aa::b::c",
            "räksmörgås::日木",
            "top",
        ] {
            let via_set = first_unknown_prefix(path, |p| closed.contains(p));
            assert_eq!(
                via_set,
                first_unknown_prefix(path, scanned),
                "blame: {path}"
            );
            let Some(blamed) = via_set else { continue };
            assert_eq!(
                nearest_sibling(blamed, closed.iter().copied()),
                nearest_sibling(blamed, defs.iter().map(|(_, ns)| *ns)),
                "hint: {path}",
            );
        }
        // …and the fixture is not vacuous: the deep near-miss really does hint.
        assert_eq!(
            nearest_sibling("a::b::sbi", defs.iter().map(|(_, ns)| *ns)).as_deref(),
            Some("a::b::sib"),
        );
    }
}
