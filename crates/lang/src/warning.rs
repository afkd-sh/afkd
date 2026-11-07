//! The configuration warning type: a non-fatal note that rides beside a `top.afkd` that still
//! loads, which only `afkd lint` reports. Each variant words itself as a §18.1 warning,
//! [`ConfigWarning::message`] (what is wrong) and [`ConfigWarning::hint`] (what to type), so
//! the lint runner only places and prints it and never re-phrases.

use std::path::PathBuf;

/// A non-fatal note surfaced by a successful `top.afkd` load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigWarning {
    /// A `keys { … }` binding took a key already bound to a different action. Overriding is
    /// what a `keys` block is for, but a key silently changing action is worth naming.
    KeySteal {
        /// The stolen key, as written (`ctrl-c`).
        key: String,
        /// The action that lost the key.
        loser: String,
        /// The action that won the key.
        winner: String,
        /// The scope the steal is in (`output.tree`).
        scope: String,
        /// Line of the winning binding.
        line: usize,
        /// The source file the winning `keys` block was written in.
        file: PathBuf,
    },
}

impl ConfigWarning {
    /// The §18.1 message: the fault and its consequence, lower-case unless the first token is
    /// something the reader wrote.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::KeySteal {
                key,
                loser,
                winner,
                scope,
                ..
            } => format!(
                "key `{key}` moves from `{loser}` to `{winner}` in `{scope}` — \
                 the last binding wins"
            ),
        }
    }

    /// The §18.1 hint, in the imperative.
    #[must_use]
    pub fn hint(&self) -> String {
        match self {
            Self::KeySteal { .. } => "drop one binding, or rebind one action".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key-steal warning names the key and both actions, and that the last binding wins;
    /// the hint names the two edits that resolve it.
    #[test]
    fn key_steal_words_its_message_and_hint() {
        let w = ConfigWarning::KeySteal {
            key: "x".to_owned(),
            loser: "service_stop".to_owned(),
            winner: "service_start".to_owned(),
            scope: "overview".to_owned(),
            line: 3,
            file: PathBuf::from("top.afkd"),
        };
        assert_eq!(
            w.message(),
            "key `x` moves from `service_stop` to `service_start` in `overview` — \
             the last binding wins"
        );
        assert_eq!(w.hint(), "drop one binding, or rebind one action");
    }

    // --- the whole catalogue, walked -------------------------------------------

    /// The variant name of a warning, as the specimen-coverage check's identity.
    ///
    /// The match is **exhaustive on purpose**: a new [`ConfigWarning`] variant fails to
    /// compile here, and its author then adds an arm **and** a specimen to
    /// [`specimens`] below (the count assert alone cannot catch a missing specimen,
    /// only a removed one). Mirrors `error::tests::tag`.
    fn tag(warning: &ConfigWarning) -> &'static str {
        match warning {
            ConfigWarning::KeySteal { .. } => "KeySteal",
        }
    }

    /// The number of [`ConfigWarning`] variants [`specimens`] must witness.
    const WARNING_VARIANT_COUNT: usize = 1;

    /// One specimen per [`ConfigWarning`] variant, over realistic data rather than
    /// `foo`/`bar`, so a wording that mangles its operand shows up in the assertions below.
    fn specimens() -> Vec<ConfigWarning> {
        vec![ConfigWarning::KeySteal {
            key: "ctrl-r".to_owned(),
            loser: "reload".to_owned(),
            winner: "service_restart".to_owned(),
            scope: "overview".to_owned(),
            line: 13,
            file: PathBuf::from("/home/ops/.config/afkd/媒体/top.afkd"),
        }]
    }

    /// §18.1's prose, walked over **every** variant rather than sampled: each message and hint
    /// is one trimmed non-empty line that opens lower-case or on a literal, ends without a
    /// period, and carries no contraction. The exact wording of each variant stays the pinned
    /// tests' job.
    #[test]
    fn every_warning_variant_words_itself_as_a_diagnostic() {
        let mut seen = std::collections::BTreeSet::new();
        for warning in specimens() {
            let tag = tag(&warning);
            seen.insert(tag);
            for (field, text) in [("message", warning.message()), ("hint", warning.hint())] {
                assert!(!text.is_empty(), "{tag}: empty {field}");
                assert_eq!(text.trim(), text, "{tag}: {field} is not trimmed");
                assert!(!text.contains('\n'), "{tag}: multi-line {field}: {text}");
                assert!(
                    !text.starts_with(char::is_uppercase),
                    "{tag}: {field} opens upper-case: {text}"
                );
                assert!(
                    !text.ends_with('.'),
                    "{tag}: {field} ends in a period: {text}"
                );
                assert!(
                    !text.contains("n't"),
                    "{tag}: {field} carries a contraction: {text}"
                );
            }
        }

        assert_eq!(
            seen.len(),
            WARNING_VARIANT_COUNT,
            "every ConfigWarning variant needs a specimen in `specimens()`; witnessed: {seen:?}"
        );
    }
}
