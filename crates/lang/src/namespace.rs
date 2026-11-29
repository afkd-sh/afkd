//! The one home for a name's identity key ([`fold_name`]), its on-disk and on-ref segment
//! ([`name_segment`]), which the run dir and the worktree branch both use, and the
//! configuration a name is declared under ([`qualified`]).

/// A service's identity as a path- and ref-safe segment: the case fold and nothing else,
/// so `Selfdev.Develop.1` writes `…/runs/selfdev.develop.1`. A v2 identifier joined by
/// `.` is already legal to every filesystem and to git. The fold cannot collide within a
/// config, since two names that fold alike are refused as one.
#[must_use]
pub fn name_segment(name: &str) -> String {
    fold_name(name)
}

/// A name's identity key: two names that fold alike are the same name. Unicode simple
/// lowercasing with no locale tailoring, so the fold is identical on every host and
/// idempotent; its one context rule is Greek final sigma. Not full case folding (`ß` and
/// `SS` stay two names) and no normalization (NFC and NFD stay two names).
#[must_use]
pub fn fold_name(name: &str) -> String {
    name.to_lowercase()
}

/// The character between a configuration's name and a name it declares, `develop/builder`.
/// A name does not say whether it has a configuration: a package path holds the character too,
/// `harbor/webapp.build_service`, and a configuration's name and a path's first segment
/// overlap (`develop`). What a name is declared under is data, `Service::configuration`, set by
/// [`Config::under`](crate::Config::under); only a name known to be under a configuration may
/// be split at the first one. A plugin's install name, `@scope/name`, holds one of its own, and
/// no configuration's name starts with `@`.
pub const CONFIGURATION_SEPARATOR: char = '/';

/// `name` as the configuration `configuration` declares it, `develop/builder`, or `name` itself
/// for none: a daemon running its own files, or a script.
#[must_use]
pub fn qualified(configuration: Option<&str>, name: &str) -> String {
    match configuration {
        Some(configuration) => format!("{configuration}{CONFIGURATION_SEPARATOR}{name}"),
        None => name.to_owned(),
    }
}

/// The name a [`qualified`] name's configuration wrote, `ops::worker.3` for
/// `develop/ops::worker.3`, or the whole of an install name, `@acme/kanban`. Only for a name
/// known to be qualified, a joined daemon's or an install name: a package path holds the
/// separator too, so a bare `harbor/webapp.build_service` would lose `harbor/`.
#[must_use]
pub fn unqualified(name: &str) -> &str {
    if name.starts_with('@') {
        return name;
    }
    name.split_once(CONFIGURATION_SEPARATOR)
        .map_or(name, |(_, declared)| declared)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one segment both the run dir and the worktree branch use, pinned for every
    /// name shape the language can produce: the case fold alone.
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
            // A package's path is part of the identity and holds `/`: the segment keeps it, so
            // a run dir and a worktree branch nest below the path.
            (
                "harbor/webapp.build_service.1",
                "harbor/webapp.build_service.1",
            ),
            ("Harbor/Webapp.Build_Service", "harbor/webapp.build_service"),
        ];
        for (name, segment) in cases {
            assert_eq!(name_segment(name), segment, "{name}");
            assert_eq!(name_segment(name), fold_name(name), "{name}");
            // Idempotent: the readers fold a segment that has already been folded
            // (`runs.rs`), so `f(f(x))` must be `f(x)`.
            assert_eq!(name_segment(segment), segment, "idempotence: {name}");
        }
    }

    /// A name known to be under a configuration splits at its first separator, and an install
    /// name, whatever it carries, is whole.
    #[test]
    fn a_qualified_name_splits_back_into_its_name() {
        let cases = [
            (None, "builder", "builder"),
            (None, "ops::worker", "ops::worker"),
            (None, "worker.3", "worker.3"),
            (Some("develop"), "builder", "develop/builder"),
            (Some("develop"), "ops::worker.3", "develop/ops::worker.3"),
            (Some("nightly-2"), "監視", "nightly-2/監視"),
            (
                Some("develop"),
                "harbor/webapp.build_service",
                "develop/harbor/webapp.build_service",
            ),
            // An install name's own separator ends no configuration's name.
            (None, "@acme/kanban", "@acme/kanban"),
            (Some("develop"), "@acme/kanban", "develop/@acme/kanban"),
            (None, "@local/x", "@local/x"),
        ];
        for (configuration, name, full) in cases {
            assert_eq!(qualified(configuration, name), full, "{full}");
            assert_eq!(unqualified(full), name, "{full}");
        }
        // A name written with a separator of its own, as a string can be, keeps all of it
        // after the first one: `ops/builder` from `develop` names `develop`'s `ops/builder`.
        let foreign = qualified(Some("develop"), "ops/builder");
        assert_eq!(foreign, "develop/ops/builder");
        assert_eq!(unqualified(&foreign), "ops/builder");
    }

    /// The fold is simple lowercasing, and its two non-goals are pinned so a later reader does not
    /// reach for a case-folding or normalization crate.
    #[test]
    fn fold_name_is_simple_lowercase_not_case_folding_or_normalization() {
        assert_eq!(fold_name("Afkd.Develop"), "afkd.develop");
        assert_eq!(fold_name("MÜNCHEN"), "münchen");
        // Not full case folding: `ß` and `SS` stay two distinct names.
        assert_ne!(fold_name("straße"), fold_name("STRASSE"));
        assert_eq!(fold_name("STRASSE"), "strasse");
        // Not normalization: a composed `é` and a decomposed `e` + U+0301 stay two names.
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
