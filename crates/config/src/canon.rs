//! **Provider-declared** duration-typed settings keys (ADR-0028 amendment).
//!
//! [`semantic`](crate::semantic) reduces the model to a span-blind canonical form, but it
//! stops at an opaque [`SettingsTree`]: the core never interprets one, so a scalar's
//! *spelling* is its identity and `every "60s"` drifts against `every "1m"`. Meanwhile the
//! typed fields beside it (an agent `timeout`) are parsed and compare by value. Same
//! concept, two behaviours, decided purely by where the value lives.
//!
//! The rule that closes the gap is that the value's **type is declared, not inferred**.
//! Parsing every scalar that happens to look like a duration would trade the false positive
//! for a false negative, which is strictly worse: a provider list literally named `1m` and one
//! named `60s` are different lists, and no comparison may call them equal. So each provider
//! declares which of *its own* keys hold a duration — a `&'static [&'static str]` beside the
//! reader that consumes them — and this module applies the declaration.
//!
//! [`SettingsSchema`] is that declaration's shape. The core learns only *that* a key is a
//! duration, never which vendor said so: an unknown kind returns `&[]` and keeps today's
//! byte-compare, by construction rather than by omission.
//!
//! [`canonicalize_durations`] is a **projection**, in the same family as
//! [`StripSpans`](crate::StripSpans): lossy, one-way, and only ever compared. A canonical
//! scalar is never rendered in the TUI, never handed to a provider, and never re-parsed —
//! which is what makes `<n>ms` an acceptable canonical spelling.

use std::time::Duration;

use crate::duration::parse_duration;
use crate::model::Config;
use crate::settings::{SettingsTree, SettingsValue};

/// What a provider declares about its own opaque settings tree: which keys hold a duration,
/// and so compare by **value** rather than by spelling.
///
/// Implemented once, by the wiring layer that already maps `kind → provider` — the one place
/// that may name a vendor (ADR-0006 §6). Every method takes the kind as an opaque string and
/// answers with `&[]` for one it does not know, so a config carrying an unregistered kind
/// canonicalizes nothing and compares exactly as it did before this seam existed.
pub trait SettingsSchema {
    /// The duration-typed keys of a `trigger <kind> { … }` block's settings.
    fn trigger_duration_keys(&self, kind: &str) -> &[&str];

    /// The duration-typed keys of an agent definition's `worker <kind> { … }` settings.
    fn worker_duration_keys(&self, worker_kind: &str) -> &[&str];
}

/// Rewrite every **declared** duration scalar in `config` to its canonical spelling, so two
/// configs that differ only in how a duration was written compare equal.
///
/// Covers a service's [`Trigger`](crate::Trigger) settings and an agent **definition**'s
/// worker settings. It deliberately does *not* cover a call-site `run_agent a { worker { … } }`
/// override: [`variant_name`](crate::variant_name) hashes that tree verbatim to mint the
/// anonymous variant's identity (ADR-0007 §5.1), and canonicalizing one of the two notions of
/// "the same agent" without the other would split them.
///
/// Only an entry at the **top level** of a tree is rewritten. Every declared key is read
/// there by its provider; a nested key of the same spelling (inside an `on_claim { … }`
/// block) is a different key.
pub fn canonicalize_durations(cfg: &mut Config, schema: &dyn SettingsSchema) {
    for svc in &mut cfg.services {
        let keys = schema.trigger_duration_keys(&svc.trigger.kind);
        canonicalize_tree(&mut svc.trigger.settings, keys);
    }
    for agent in &mut cfg.agents {
        let keys = schema.worker_duration_keys(&agent.worker_kind);
        canonicalize_tree(&mut agent.settings, keys);
    }
}

/// Canonicalize the top-level entries of `tree` whose key is declared in `keys` **and** whose
/// value is a scalar [`parse_duration`] accepts.
///
/// A list, a bare flag, a block, or a scalar that is not a duration is left byte-for-byte
/// alone: the tree is still the one the provider will read, so a malformed `every "soon"`
/// surfaces the user's own spelling in the provider's `SettingsError`.
///
/// Public for `afkd_app`'s companion reconcile, which canonicalizes a `plugin` block's tree
/// against the manifest's own `durations` list before comparing two blocks by value.
/// [`canonicalize_durations`] cannot do that for it: a companion has no kind, so there is
/// nothing to key a [`SettingsSchema`] lookup on.
pub fn canonicalize_tree(tree: &mut SettingsTree, keys: &[&str]) {
    if keys.is_empty() {
        return;
    }
    for entry in tree.entries_mut() {
        if !keys.contains(&entry.key.as_str()) {
            continue;
        }
        if let Some(SettingsValue::Scalar(spelling)) = &mut entry.value {
            if let Some(dur) = parse_duration(spelling) {
                *spelling = canonical_duration(dur);
            }
        }
    }
}

/// The canonical spelling of a duration: whole milliseconds.
///
/// [`parse_duration`] accepts only whole `ms`/`s`/`m`/`h`, so `as_millis` is injective over
/// its entire image — two scalars canonicalize equal **iff** their durations are equal. That
/// is the only property needed, since the result is compared and never re-parsed.
fn canonical_duration(dur: Duration) -> String {
    format!("{}ms", dur.as_millis())
}

#[cfg(test)]
mod tests {
    //! The mechanism, against a hand-built schema: a declared scalar canonicalizes, an
    //! undeclared one of the same value does not, every non-scalar shape is untouched, and
    //! an unknown kind declares nothing.

    use super::*;
    use crate::semantic::StripSpans;
    use crate::settings::SettingsEntry;
    use crate::testload;

    /// `entries` as a settings tree of scalars, each on a line of its own.
    fn tree(entries: &[(&str, &str)]) -> SettingsTree {
        SettingsTree::from_entries(
            entries
                .iter()
                .enumerate()
                .map(|(i, (key, value))| SettingsEntry {
                    key: key.to_string(),
                    line: i + 2,
                    value: Some(SettingsValue::Scalar(value.to_string())),
                    block: None,
                })
                .collect(),
        )
    }

    /// A lowered v2 config of one service and one agent, whose trigger is then set to
    /// `kind` with `settings` and whose agent to `worker_kind` with `worker`. The trees
    /// are set by hand because the lowering already spells a duration in its largest
    /// whole unit, so text never hands canonicalization two spellings of one value.
    fn config(
        kind: &str,
        settings: &[(&str, &str)],
        worker_kind: &str,
        worker: &[(&str, &str)],
    ) -> Config {
        let mut cfg = testload::v2(&[(
            "daemon.afkd",
            "import \"core\"\nimport \"core:manual\"\nimport \"vendor:claude\"\n\ncoder :: agent(claude) {\n}\n\na :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo x\n  }\n}\n",
        )]);
        cfg.services[0].trigger.kind = kind.to_string();
        cfg.services[0].trigger.settings = tree(settings);
        cfg.agents[0].worker_kind = worker_kind.to_string();
        cfg.agents[0].settings = tree(worker);
        cfg
    }

    /// `interval` declares `every`; `test-worker` declares `poll`. Nothing else declares
    /// anything — the `&[]` arm every unregistered kind takes.
    struct TestSchema;

    impl SettingsSchema for TestSchema {
        fn trigger_duration_keys(&self, kind: &str) -> &[&str] {
            match kind {
                "interval" => &["every"],
                _ => &[],
            }
        }

        fn worker_duration_keys(&self, worker_kind: &str) -> &[&str] {
            match worker_kind {
                "test-worker" => &["poll"],
                _ => &[],
            }
        }
    }

    fn canonical(mut cfg: Config) -> Config {
        canonicalize_durations(&mut cfg, &TestSchema);
        cfg
    }

    #[test]
    fn a_declared_trigger_key_compares_by_value() {
        let src = |every: &str| config("interval", &[("every", every)], "claude", &[]);
        let secs = canonical(src("60s")).stripped();
        assert_eq!(
            secs.services[0].trigger.settings.scalar("every").unwrap(),
            "60000ms",
            "a declared duration is rewritten to whole milliseconds"
        );
        assert_eq!(secs, canonical(src("1m")).stripped());
        // Values, not spellings: a different cadence still differs.
        assert_ne!(secs, canonical(src("90s")).stripped());
    }

    #[test]
    fn a_declared_worker_key_compares_by_value() {
        let src = |poll: &str| config("manual", &[], "test-worker", &[("poll", poll)]);
        let secs = canonical(src("60s")).stripped();
        assert_eq!(secs.agents[0].settings.scalar("poll").unwrap(), "60000ms");
        assert_eq!(secs, canonical(src("1m")).stripped());
        assert_ne!(secs, canonical(src("90s")).stripped());
    }

    #[test]
    fn an_undeclared_key_holding_a_duration_shaped_value_is_untouched() {
        // The regression lock against type-guessing: `pick_from` is a *name*, and a list
        // named `1m` is not the list named `60s`.
        let src = |pick: &str| {
            config(
                "interval",
                &[("every", "1m"), ("pick_from", pick)],
                "claude",
                &[],
            )
        };
        let one = canonical(src("1m"));
        assert_eq!(
            one.services[0]
                .trigger
                .settings
                .scalar("pick_from")
                .unwrap(),
            "1m",
            "an undeclared scalar keeps its spelling"
        );
        assert_ne!(one.stripped(), canonical(src("60s")).stripped());
    }

    #[test]
    fn an_unknown_kind_declares_nothing() {
        // A `fswatch` trigger is not in `TestSchema`, so its `debounce` keeps its spelling —
        // today's byte-compare, reached by the `&[]` arm rather than by omission.
        let src = |debounce: &str| {
            config(
                "fswatch",
                &[("paths", "."), ("debounce", debounce)],
                "claude",
                &[],
            )
        };
        let one = canonical(src("1s"));
        assert_eq!(
            one.services[0].trigger.settings.scalar("debounce").unwrap(),
            "1s"
        );
        assert_ne!(one.stripped(), canonical(src("1000ms")).stripped());
    }

    #[test]
    fn only_a_parseable_top_level_scalar_is_rewritten() {
        // A declared key holding a list, a bare flag, a block, or an unparseable scalar is
        // left byte-for-byte alone — the provider still reads the user's own spelling. So is
        // a nested `every`, which is a different key.
        let mut cfg = config("interval", &[("every", "soon")], "claude", &[]);
        let before = cfg.clone();
        canonicalize_durations(&mut cfg, &TestSchema);
        assert_eq!(cfg, before, "an unparseable scalar is not a duration");

        // The other three shapes, built directly.
        let entry = |value, block| SettingsEntry {
            key: "every".into(),
            line: 1,
            value,
            block,
        };
        let nested = SettingsTree::from_entries(vec![SettingsEntry {
            key: "every".into(),
            line: 2,
            value: Some(SettingsValue::Scalar("1m".into())),
            block: None,
        }]);
        let mut tree = SettingsTree::from_entries(vec![
            entry(
                Some(SettingsValue::List(vec!["1m".into(), "2m".into()])),
                None,
            ),
            entry(None, None),
            entry(None, Some(nested)),
        ]);
        let before = tree.clone();
        canonicalize_tree(&mut tree, &["every"]);
        assert_eq!(tree, before);
    }

    #[test]
    fn canonicalization_is_idempotent_and_commutes_with_stripping() {
        let src = || {
            config(
                "interval",
                &[("every", "1m")],
                "test-worker",
                &[("poll", "1m")],
            )
        };
        let once = canonical(src());
        let mut twice = once.clone();
        canonicalize_durations(&mut twice, &TestSchema);
        assert_eq!(once, twice, "`60000ms` re-canonicalizes to itself");

        // Strip-then-canonicalize and canonicalize-then-strip agree: the two projections
        // touch disjoint parts of the model, so the reload may compose them in either order.
        let mut strip_first = src().stripped();
        canonicalize_durations(&mut strip_first, &TestSchema);
        assert_eq!(strip_first, once.stripped());
    }
}
