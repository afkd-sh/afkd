//! A generic, vendor-blind settings tree the core stores per agent and trigger and never
//! interprets. An entry is `KEY value? block?`, its inline value and nested block
//! independent, so `move_to "Done" { at Top }` keeps both. Each provider reads the parts
//! it wants through the typed accessors here, pointing a [`SettingsError`] at the
//! source line.

use std::time::Duration;

use afkd_lang_derive::StripSpans;
use serde::{Deserialize, Serialize};

use crate::duration::{parse_duration, parse_duration_spec, DurationSpec};
use crate::suggest;

/// An ordered settings block: entries in source order, which can be meaningful, each
/// with its source line.
#[derive(Debug, Clone, Default, PartialEq, Eq, StripSpans, Serialize, Deserialize)]
pub struct SettingsTree {
    /// The block's entries, in the order they appeared in the source.
    entries: Vec<SettingsEntry>,
}

/// One `KEY value? block?` statement; `value: None, block: None` is a bare flag.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans, Serialize, Deserialize)]
pub struct SettingsEntry {
    /// The setting key.
    #[strip_spans(keep)]
    pub key: String,
    /// Source line the key appears on.
    #[strip_spans(span)]
    pub line: usize,
    /// The inline value, if any.
    pub value: Option<SettingsValue>,
    /// The nested block, if any.
    pub block: Option<SettingsTree>,
}

/// The inline value of a [`SettingsEntry`]: one atom is a scalar, many are a list.
#[derive(Debug, Clone, PartialEq, Eq, StripSpans, Serialize, Deserialize)]
pub enum SettingsValue {
    /// A key with one inline atom: `board "https://…"`, `model opus`.
    // Span-free: an opaque scalar atom, kept wherever it was written.
    Scalar(#[strip_spans(keep)] String),
    /// A key with many space-separated atoms: `skills code/review git/commit`.
    List(#[strip_spans(keep)] Vec<String>),
    /// A plugin's optional setting, or a field of its struct, set to `nil` (reference §13.6),
    /// which its plugin is sent as `null`.
    Nil,
}

/// A provider-validation fault against a [`SettingsTree`]: the key, its source line and
/// a plain-language problem. It reads as [`crate::ConfigError::InvalidSetting`] does after
/// the provider kind, which the tree does not know.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("setting `{key}`: {problem} (line {line})")]
pub struct SettingsError {
    /// The setting key the fault is about.
    pub key: String,
    /// Source line of the offending setting, `0` when it is absent.
    pub line: usize,
    /// Plain-language description of what is wrong.
    pub problem: String,
}

impl SettingsTree {
    /// Builds a tree from its entries, in source order.
    #[must_use]
    pub fn from_entries(entries: Vec<SettingsEntry>) -> Self {
        Self { entries }
    }

    /// The block's entries, in source order.
    #[must_use]
    pub fn entries(&self) -> &[SettingsEntry] {
        &self.entries
    }

    /// The block's entries, mutably, for the span-stripping and canonicalization passes.
    pub(crate) fn entries_mut(&mut self) -> &mut [SettingsEntry] {
        &mut self.entries
    }

    /// Whether the block has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of entries in the block.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// The first entry with `key`, if any.
    fn find(&self, key: &str) -> Option<&SettingsEntry> {
        self.entries.iter().find(|e| e.key == key)
    }

    /// The entry with `key`, or a "missing required setting" error.
    fn require(&self, key: &str) -> Result<&SettingsEntry, SettingsError> {
        self.find(key).ok_or_else(|| SettingsError {
            key: key.to_owned(),
            line: 0,
            problem: format!("missing required setting `{key}`"),
        })
    }

    /// The scalar value of a required setting, or an error if absent or not a single value.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when `key` is absent or not a single value.
    pub fn scalar(&self, key: &str) -> Result<&str, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => Ok(s.as_str()),
            _ => Err(SettingsError {
                key: key.to_owned(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single value"),
            }),
        }
    }

    /// The scalar value of an optional setting, or `None` when absent or not a single value.
    #[must_use]
    pub fn opt_scalar(&self, key: &str) -> Option<&str> {
        match self.find(key) {
            Some(SettingsEntry {
                value: Some(SettingsValue::Scalar(s)),
                ..
            }) => Some(s.as_str()),
            _ => None,
        }
    }

    /// The scalar value of an optional setting that must be one of `allowed`; anything else
    /// is a [`SettingsError`] reading `` `{value}` {problem} ``.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when `key` is set to a value outside `allowed`.
    pub fn opt_member(
        &self,
        key: &str,
        allowed: &[&str],
        problem: &str,
    ) -> Result<Option<String>, SettingsError> {
        match self.opt_scalar(key) {
            None => Ok(None),
            Some(value) if allowed.contains(&value) => Ok(Some(value.to_owned())),
            Some(value) => Err(SettingsError {
                key: key.to_owned(),
                line: self.line_of(key),
                problem: format!("`{value}` {problem}"),
            }),
        }
    }

    /// A required setting parsed as a non-negative integer.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when `key` is absent, not a single value, or not a non-negative
    /// integer.
    pub fn u32(&self, key: &str) -> Result<u32, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => s.parse::<u32>().map_err(|_| SettingsError {
                key: key.to_owned(),
                line: entry.line,
                problem: format!("setting `{key}` is not a non-negative integer: `{s}`"),
            }),
            _ => Err(SettingsError {
                key: key.to_owned(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single integer value"),
            }),
        }
    }

    /// A required setting parsed as a duration (`30s`, `5m`, `1h`).
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when `key` is absent, not a single value, or not a duration.
    pub fn duration(&self, key: &str) -> Result<Duration, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => parse_duration(s).ok_or_else(|| SettingsError {
                key: key.to_owned(),
                line: entry.line,
                problem: format!(
                    "setting `{key}` is not a duration (try `30s`, `5m`, `1h`): `{s}`"
                ),
            }),
            _ => Err(SettingsError {
                key: key.to_owned(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single duration value"),
            }),
        }
    }

    /// A required setting parsed as a [`DurationSpec`]: a plain duration, or a `2m..3m`
    /// range sampled per read. Only keys read through here accept a range, and a range with
    /// `lo >= hi` faults so `validate` reports it without sampling.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when `key` is absent, not a single value, neither a duration nor
    /// a range, or a range whose low end is not below its high end.
    pub fn duration_spec(&self, key: &str) -> Result<DurationSpec, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => {
                let spec = parse_duration_spec(s).ok_or_else(|| SettingsError {
                    key: key.to_owned(),
                    line: entry.line,
                    problem: format!(
                        "setting `{key}` is not a duration \
                         (try `30s`, `5m`, `1h`, or a range `2m..3m`): `{s}`"
                    ),
                })?;
                if spec.bounds_ok() {
                    Ok(spec)
                } else {
                    Err(SettingsError {
                        key: key.to_owned(),
                        line: entry.line,
                        problem: format!("setting `{key}` range low must be below high: `{s}`"),
                    })
                }
            }
            _ => Err(SettingsError {
                key: key.to_owned(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single duration value"),
            }),
        }
    }

    /// An optional [`DurationSpec`] setting: `default` when absent, else
    /// [`Self::duration_spec`].
    ///
    /// # Errors
    ///
    /// Returns the [`SettingsError`] of [`Self::duration_spec`] when `key` is set.
    pub fn opt_duration_spec(
        &self,
        key: &str,
        default: DurationSpec,
    ) -> Result<DurationSpec, SettingsError> {
        if self.has(key) {
            self.duration_spec(key)
        } else {
            Ok(default)
        }
    }

    /// Every occurrence of `key`, concatenated in source order, so a list may span several
    /// lines; a scalar contributes itself and a value-less or `nil` entry nothing.
    ///
    /// The scalar accessors stay first-wins, which is sound: [`Self::reject_unknown`] already
    /// faulted any repeat of a key the block does not read as a sequence.
    #[must_use]
    pub fn list(&self, key: &str) -> Vec<String> {
        let mut out = Vec::new();
        for entry in self.entries.iter().filter(|e| e.key == key) {
            match &entry.value {
                Some(SettingsValue::List(items)) => out.extend(items.iter().cloned()),
                Some(SettingsValue::Scalar(s)) => out.push(s.clone()),
                Some(SettingsValue::Nil) | None => {}
            }
        }
        out
    }

    /// The nested block of a setting, regardless of any value beside it.
    #[must_use]
    pub fn block(&self, key: &str) -> Option<&Self> {
        self.find(key).and_then(|e| e.block.as_ref())
    }

    /// A boolean prop: absent is `false`, a scalar is parsed by [`parse_bool`], anything else
    /// is a "not a boolean" [`SettingsError`].
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] when `key` is set to anything but a boolean.
    pub fn bool(&self, key: &str) -> Result<bool, SettingsError> {
        match self.find(key) {
            None => Ok(false),
            Some(entry) => match &entry.value {
                Some(SettingsValue::Scalar(s)) => parse_bool(s).ok_or_else(|| SettingsError {
                    key: key.to_owned(),
                    line: entry.line,
                    problem: format!(
                        "setting `{key}` is not a boolean \
                         (try yes/no, true/false, 1/0, on/off): `{s}`"
                    ),
                }),
                _ => Err(SettingsError {
                    key: key.to_owned(),
                    line: entry.line,
                    problem: format!("setting `{key}` expects a single boolean value"),
                }),
            },
        }
    }

    /// Whether the tree carries an entry named `key`, of any shape.
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    /// An optional `u32` setting: `default` when absent, else [`Self::u32`].
    ///
    /// # Errors
    ///
    /// Returns the [`SettingsError`] of [`Self::u32`] when `key` is set.
    pub fn opt_u32(&self, key: &str, default: u32) -> Result<u32, SettingsError> {
        if self.has(key) {
            self.u32(key)
        } else {
            Ok(default)
        }
    }

    /// The source line `key`'s entry appears on, or `0` when absent.
    #[must_use]
    pub fn line_of(&self, key: &str) -> usize {
        self.find(key).map_or(0, |e| e.line)
    }

    /// Rejects any key not in `allowed`, with a "did you mean …?" hint, then any key written
    /// more than once that is not in `repeatable`, since the scalar accessors are first-wins
    /// and would drop the repeat silently. `repeatable` is what the block reads as a
    /// sequence, which is not every listed key: `hourly`'s `between` is a two-bound window. The
    /// first fault in source order is reported, unknown keys first.
    ///
    /// # Errors
    ///
    /// Returns a [`SettingsError`] naming the first unknown key, or else the first key written
    /// twice that is not `repeatable`.
    pub fn reject_unknown(
        &self,
        allowed: &[&str],
        repeatable: &[&str],
    ) -> Result<(), SettingsError> {
        debug_assert!(
            repeatable.iter().all(|k| allowed.contains(k)),
            "repeatable keys must be a subset of the allowed keys: {repeatable:?} ⊄ {allowed:?}"
        );
        for entry in &self.entries {
            if !allowed.contains(&entry.key.as_str()) {
                let hint = suggest::nearest(&entry.key, allowed)
                    .map_or_default(|s| format!("; did you mean `{s}`?"));
                return Err(SettingsError {
                    key: entry.key.clone(),
                    line: entry.line,
                    problem: format!("unknown setting `{}`{hint}", entry.key),
                });
            }
        }
        // A block holds a handful of entries, so a linear scan allocates no map.
        let mut seen: Vec<(&str, usize)> = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let key = entry.key.as_str();
            if let Some((_, first)) = seen.iter().find(|(k, _)| *k == key) {
                if !repeatable.contains(&key) {
                    return Err(SettingsError {
                        key: entry.key.clone(),
                        line: entry.line,
                        problem: format!(
                            "setting `{key}` is set more than once \
                             (line {first} already set it); keep one"
                        ),
                    });
                }
            } else {
                seen.push((key, entry.line));
            }
        }
        Ok(())
    }
}

/// Parses a boolean prop value: `yes`/`true`/`1`/`on` or `no`/`false`/`0`/`off`, else
/// `None`. Case-sensitive, as strict as the duration literals.
pub(crate) fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "yes" | "true" | "1" | "on" => Some(true),
        "no" | "false" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// Accessor tests: the typed reads providers use against a [`SettingsTree`]
/// (scalar/optional/u32/duration/list/block/bool) and the unknown-key
/// rejection with a typo hint. Trees are assembled directly here — no parsing —
/// since this module interprets no tokens.
#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn a_settings_error_reads_as_the_tail_of_an_invalid_setting() {
        fn is_error<E: std::error::Error + Send + Sync + 'static>() {}
        let err = SettingsError {
            key: "between".into(),
            line: 12,
            problem: "`9:00..夜` is not a window (try `9:00..17:00`)".into(),
        };
        assert_eq!(
            err.to_string(),
            "setting `between`: `9:00..夜` is not a window (try `9:00..17:00`) (line 12)"
        );
        let invalid = crate::ConfigError::InvalidSetting {
            kind: "hourly".into(),
            key: err.key.clone(),
            line: err.line,
            problem: err.problem.clone(),
        };
        assert_eq!(invalid.to_string(), format!("invalid hourly {err}"));
        is_error::<SettingsError>();
    }

    /// Builds a one-level tree from `(key, value)` pairs at line 0, each entry
    /// carrying only the inline value (no nested block).
    fn tree(entries: Vec<(&str, Option<SettingsValue>)>) -> SettingsTree {
        SettingsTree::from_entries(
            entries
                .into_iter()
                .map(|(key, value)| SettingsEntry {
                    key: key.to_owned(),
                    line: 0,
                    value,
                    block: None,
                })
                .collect(),
        )
    }

    #[test]
    fn settings_scalar_and_opt_scalar() {
        let t = tree(vec![("model", Some(SettingsValue::Scalar("opus".into())))]);
        assert_eq!(t.scalar("model").unwrap(), "opus");
        assert_eq!(t.opt_scalar("model"), Some("opus"));
        assert_eq!(t.opt_scalar("missing"), None);
        // A required scalar that is absent is an error, not a panic.
        assert!(t.scalar("missing").is_err());
    }

    #[test]
    fn settings_u32_and_duration_parse() {
        let t = tree(vec![
            ("count", Some(SettingsValue::Scalar("3".into()))),
            ("span", Some(SettingsValue::Scalar("30s".into()))),
            ("bad", Some(SettingsValue::Scalar("lots".into()))),
        ]);
        assert_eq!(t.u32("count").unwrap(), 3);
        assert_eq!(t.duration("span").unwrap(), Duration::from_secs(30));
        // A non-numeric / non-duration scalar surfaces a SettingsError on its line.
        assert!(t.u32("bad").is_err());
        assert!(t.duration("bad").is_err());
        assert!(t.u32("missing").is_err());
    }

    #[test]
    fn settings_list_and_scalar() {
        let t = tree(vec![
            (
                "skills",
                Some(SettingsValue::List(vec!["a".into(), "b".into()])),
            ),
            ("model", Some(SettingsValue::Scalar("opus".into()))),
            ("done", None),
        ]);
        assert_eq!(t.list("skills"), vec!["a".to_owned(), "b".to_owned()]);
        // A lone scalar reads as a one-element list; an absent key as an empty one.
        assert_eq!(t.list("model"), vec!["opus".to_owned()]);
        assert_eq!(t.list("missing"), Vec::<String>::new());
    }

    #[test]
    fn settings_has_reports_presence() {
        // `has` is true for any present key — a scalar or a value-less flag — and
        // false for an absent one.
        let t = tree(vec![
            ("model", Some(SettingsValue::Scalar("opus".into()))),
            ("done", None),
        ]);
        assert!(t.has("model"));
        assert!(t.has("done"));
        assert!(!t.has("missing"));
    }

    #[test]
    fn settings_opt_u32_defaults_and_parses() {
        // Absent ⇒ the default; present-valid ⇒ the parsed value; present-invalid
        // ⇒ an error on the setting's line (the `u32` error arm).
        let t = tree(vec![
            ("count", Some(SettingsValue::Scalar("3".into()))),
            ("bad", Some(SettingsValue::Scalar("lots".into()))),
        ]);
        assert_eq!(t.opt_u32("missing", 1).unwrap(), 1);
        assert_eq!(t.opt_u32("count", 1).unwrap(), 3);
        assert!(t.opt_u32("bad", 1).is_err());
    }

    #[test]
    fn settings_duration_spec_fixed_and_range() {
        // A plain duration reads as `Fixed`; a range as `Range`.
        let t = tree(vec![
            ("fixed", Some(SettingsValue::Scalar("3m".into()))),
            ("range", Some(SettingsValue::Scalar("2m..3m".into()))),
        ]);
        assert_eq!(
            t.duration_spec("fixed").unwrap(),
            DurationSpec::Fixed(Duration::from_secs(180))
        );
        assert_eq!(
            t.duration_spec("range").unwrap(),
            DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            }
        );
    }

    #[test]
    fn settings_duration_spec_bad_bounds_names_key_and_line() {
        // `lo == hi` and `lo > hi` are both errors naming the key and its line;
        // `validate` never samples, so the check is deterministic.
        for (spelling, line) in [("2m..2m", 4), ("3m..2m", 9)] {
            let t = SettingsTree::from_entries(vec![SettingsEntry {
                key: "every".into(),
                line,
                value: Some(SettingsValue::Scalar(spelling.into())),
                block: None,
            }]);
            let err = t.duration_spec("every").unwrap_err();
            assert_eq!(err.key, "every");
            assert_eq!(err.line, line);
            assert!(err.problem.contains("low must be below high"), "{err:?}");
        }
    }

    #[test]
    fn settings_duration_spec_typo_is_an_error() {
        // A malformed value (bad end, non-scalar) is rejected like any duration typo.
        let t = tree(vec![
            ("bad", Some(SettingsValue::Scalar("2m..soon".into()))),
            (
                "listy",
                Some(SettingsValue::List(vec!["2m".into(), "3m".into()])),
            ),
        ]);
        assert!(t.duration_spec("bad").is_err());
        assert!(t.duration_spec("listy").is_err());
    }

    #[test]
    fn settings_opt_duration_spec_defaults_and_parses() {
        // Absent ⇒ the default; present-valid ⇒ the parsed spec; present-invalid ⇒
        // an error (the `duration_spec` bounds arm).
        let t = tree(vec![
            ("range", Some(SettingsValue::Scalar("2m..3m".into()))),
            ("bad", Some(SettingsValue::Scalar("3m..2m".into()))),
        ]);
        let default = DurationSpec::Fixed(Duration::from_secs(10));
        assert_eq!(t.opt_duration_spec("missing", default).unwrap(), default);
        assert_eq!(
            t.opt_duration_spec("range", default).unwrap(),
            DurationSpec::Range {
                lo: Duration::from_secs(120),
                hi: Duration::from_secs(180),
            }
        );
        assert!(t.opt_duration_spec("bad", default).is_err());
    }

    #[test]
    fn settings_line_of_returns_line_or_zero() {
        // A present key reports its source line; an absent one reports `0`.
        let t = SettingsTree::from_entries(vec![SettingsEntry {
            key: "effort".into(),
            line: 7,
            value: Some(SettingsValue::Scalar("high".into())),
            block: None,
        }]);
        assert_eq!(t.line_of("effort"), 7);
        assert_eq!(t.line_of("missing"), 0);
    }

    #[test]
    fn parse_bool_accepts_every_token_and_rejects_others() {
        // Every accepted true/false token parses to the right value.
        for t in ["yes", "true", "1", "on"] {
            assert_eq!(parse_bool(t), Some(true), "{t}");
        }
        for t in ["no", "false", "0", "off"] {
            assert_eq!(parse_bool(t), Some(false), "{t}");
        }
        // Anything else is not a boolean.
        for t in ["maybe", "True", "YES", "2", "", "onoff"] {
            assert_eq!(parse_bool(t), None, "{t}");
        }
    }

    #[test]
    fn settings_bool_absent_false_present_parsed_bad_errors() {
        // `bool` reads absent ⇒ false, an accepted scalar ⇒ its value, and a
        // bad value or a non-scalar shape ⇒ a SettingsError.
        let t = tree(vec![
            ("force", Some(SettingsValue::Scalar("true".into()))),
            ("recurse", Some(SettingsValue::Scalar("off".into()))),
            ("bad", Some(SettingsValue::Scalar("maybe".into()))),
            ("flag", None),
        ]);
        assert!(!t.bool("absent").unwrap());
        assert!(t.bool("force").unwrap());
        assert!(!t.bool("recurse").unwrap());
        let err = t.bool("bad").unwrap_err();
        assert!(err.problem.contains("not a boolean"), "{}", err.problem);
        assert_eq!(err.key, "bad");
        // A value-less flag is not a scalar boolean.
        assert!(t.bool("flag").is_err());
    }

    #[test]
    fn settings_len_counts_entries() {
        assert_eq!(SettingsTree::default().len(), 0);
        let t = tree(vec![
            ("a", Some(SettingsValue::Scalar("1".into()))),
            ("b", None),
        ]);
        assert_eq!(t.len(), 2);
        assert!(!t.is_empty());
    }

    #[test]
    fn typed_accessors_reject_a_non_scalar_value_shape() {
        // A key present but carrying a LIST (not a scalar) is the "expects a single
        // value" branch of each typed accessor — distinct from the parse-failure
        // branch a malformed scalar takes. A bare flag (no value) hits it too.
        let t = tree(vec![
            (
                "models",
                Some(SettingsValue::List(vec!["opus".into(), "sonnet".into()])),
            ),
            ("flag", None),
        ]);

        // scalar(): a list value is not a single value.
        let err = t.scalar("models").unwrap_err();
        assert!(err.problem.contains("expects a single value"));
        assert_eq!(err.key, "models");
        // A flag (no value) likewise fails scalar().
        assert!(t.scalar("flag").is_err());

        // u32(): a list value is not a single integer.
        let err = t.u32("models").unwrap_err();
        assert!(err.problem.contains("expects a single integer value"));
        assert!(t.u32("flag").is_err());

        // duration(): a list value is not a single duration.
        let err = t.duration("models").unwrap_err();
        assert!(err.problem.contains("expects a single duration value"));
        assert!(t.duration("flag").is_err());

        // opt_scalar()/list() treat the list and flag per their documented shapes.
        assert_eq!(t.opt_scalar("models"), None);
        assert_eq!(
            t.list("models"),
            vec!["opus".to_owned(), "sonnet".to_owned()]
        );
    }

    #[test]
    fn settings_block_accessor() {
        let inner = tree(vec![("at", Some(SettingsValue::Scalar("top".into())))]);
        let t = SettingsTree::from_entries(vec![SettingsEntry {
            key: "place".into(),
            line: 0,
            value: None,
            block: Some(inner),
        }]);
        let blk = t.block("place").expect("place is a block");
        assert_eq!(blk.scalar("at").unwrap(), "top");
        assert!(t.block("missing").is_none());
    }

    #[test]
    fn settings_value_and_block_coexist_without_a_fold() {
        // ADR-0007 §2.3: `move_to "Done" { at Top }` keeps its scalar value AND its
        // block as separate parts — no `to` key is folded into the block.
        let inner = tree(vec![("at", Some(SettingsValue::Scalar("top".into())))]);
        let t = SettingsTree::from_entries(vec![SettingsEntry {
            key: "move_to".into(),
            line: 0,
            value: Some(SettingsValue::Scalar("Done".into())),
            block: Some(inner),
        }]);
        assert_eq!(t.scalar("move_to").unwrap(), "Done");
        let blk = t.block("move_to").expect("move_to carries a block");
        assert_eq!(blk.scalar("at").unwrap(), "top");
        assert!(blk.opt_scalar("to").is_none(), "no `to` key is folded in");
    }

    #[test]
    fn list_folds_every_occurrence_in_source_order() {
        // A list key written on several lines reads as the concatenation of those
        // lines: `read_write "/a"` then `read_write "/b"` is `read_write "/a" "/b"`.
        // A value-less occurrence contributes nothing, and the fold keeps source
        // order across the List / Scalar spellings alike.
        let t = SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "read_write".into(),
                line: 3,
                value: Some(SettingsValue::List(vec![
                    "/srv/données".into(),
                    "/srv/데이터".into(),
                ])),
                block: None,
            },
            SettingsEntry {
                key: "network".into(),
                line: 4,
                value: Some(SettingsValue::Scalar("off".into())),
                block: None,
            },
            SettingsEntry {
                key: "read_write".into(),
                line: 5,
                value: Some(SettingsValue::Scalar("@{run:scratch_dir}".into())),
                block: None,
            },
            // A value-less line of the same key: present, but contributes nothing.
            SettingsEntry {
                key: "read_write".into(),
                line: 6,
                value: None,
                block: None,
            },
            SettingsEntry {
                key: "read_write".into(),
                line: 7,
                value: Some(SettingsValue::List(vec![
                    "/var/lib/very/long/path/with spaces/and-dashes".into(),
                ])),
                block: None,
            },
        ]);
        assert_eq!(
            t.list("read_write"),
            vec![
                "/srv/données".to_owned(),
                "/srv/데이터".to_owned(),
                "@{run:scratch_dir}".to_owned(),
                "/var/lib/very/long/path/with spaces/and-dashes".to_owned(),
            ]
        );
        // An absent key is still empty, and a key with a single occurrence reads
        // exactly as it always did — no repeat, no change.
        assert_eq!(t.list("read_only"), Vec::<String>::new());
        assert_eq!(t.list("network"), vec!["off".to_owned()]);
        // The scalar side of a folded key stays first-wins.
        assert_eq!(t.line_of("read_write"), 3);
    }

    #[test]
    fn duplicate_keys_read_find_first_only_where_the_block_declared_it() {
        // G76 (read half), as amended by the cardinality rule: a repeated key is
        // legal only where the block *declared* it repeatable, and there the tree
        // preserves both entries (nothing is collapsed) — the list accessors fold
        // every occurrence, while the scalar accessors stay find-first. A key the
        // block did NOT declare repeatable never reaches those accessors: it is a
        // load-time fault, so find-first is sound rather than lossy.
        let t = SettingsTree::from_entries(vec![
            entry_at("read_write", 4, scalar_value("@{run:scratch_dir}")),
            entry_at("read_write", 5, scalar_value("/srv/data")),
        ]);
        assert!(t
            .reject_unknown(&["network", "read_write"], &["read_write"])
            .is_ok());
        assert_eq!(t.len(), 2, "both duplicate entries are kept");
        assert_eq!(
            t.opt_scalar("read_write"),
            Some("@{run:scratch_dir}"),
            "the scalar accessors stay find-first"
        );
        assert_eq!(
            t.line_of("read_write"),
            4,
            "line_of reports the first occurrence"
        );
        // …while the list accessors fold both occurrences, in source order.
        assert_eq!(
            t.list("read_write"),
            vec!["@{run:scratch_dir}".to_owned(), "/srv/data".to_owned()]
        );
        // The very same tree, with the key left *undeclared*, is rejected.
        let err = t
            .reject_unknown(&["network", "read_write"], &[])
            .unwrap_err();
        assert_eq!(err.key, "read_write");
        assert_eq!(err.line, 5);
    }

    /// Builds an entry at an explicit source line — the new-fault tests are about
    /// *which* line each diagnostic names, so they cannot use the line-`0` helpers.
    fn entry_at(key: &str, line: usize, value: SettingsValue) -> SettingsEntry {
        SettingsEntry {
            key: key.to_owned(),
            line,
            value: Some(value),
            block: None,
        }
    }

    /// A one-atom inline value.
    fn scalar_value(v: &str) -> SettingsValue {
        SettingsValue::Scalar(v.to_owned())
    }

    /// A realistic sandbox-policy body: several distinct keys around the repeat, so
    /// the duplicate has to be found among neighbours rather than as the only entry.
    /// The fs grants carry the paths that actually turn up — a `@{run:…}` reference,
    /// a wide/unicode directory name, a long nested path.
    fn policy_body(second_network_line: usize) -> SettingsTree {
        SettingsTree::from_entries(vec![
            entry_at("read_only", 2, scalar_value("/usr/lib/afkd/skills")),
            entry_at("network", 3, scalar_value("off")),
            entry_at("read_write", 4, scalar_value("@{run:scratch_dir}")),
            entry_at("read_write", 5, scalar_value("/home/dev/Ünïcødé 空間/📦")),
            entry_at("network", second_network_line, scalar_value("host")),
        ])
    }

    #[test]
    fn reject_unknown_faults_a_repeated_single_valued_key() {
        // `network` is set on line 3 and again on line 6. Keeping the first would
        // leave the OPEN one unapplied in silence; the fault names the key, the line
        // to delete, and the line that already set it.
        let err = policy_body(6)
            .reject_unknown(
                &["network", "read_only", "read_write"],
                &["read_only", "read_write"],
            )
            .unwrap_err();
        assert_eq!(err.key, "network");
        assert_eq!(err.line, 6, "the repeat's line — the one to delete");
        assert_eq!(
            err.problem,
            "setting `network` is set more than once (line 3 already set it); keep one"
        );
    }

    #[test]
    fn reject_unknown_allows_a_declared_repeatable_key() {
        // The declared half of the either/or: the same body without the second
        // `network` loads, and *every* occurrence of the repeated grant is read.
        let t = SettingsTree::from_entries(vec![
            entry_at("read_only", 2, scalar_value("/usr/lib/afkd/skills")),
            entry_at("network", 3, scalar_value("off")),
            entry_at("read_write", 4, scalar_value("@{run:scratch_dir}")),
            entry_at("read_write", 5, scalar_value("/home/dev/Ünïcødé 空間/📦")),
        ]);
        assert!(t
            .reject_unknown(
                &["network", "read_only", "read_write"],
                &["read_only", "read_write"],
            )
            .is_ok());
        assert_eq!(
            t.list("read_write"),
            vec![
                "@{run:scratch_dir}".to_owned(),
                "/home/dev/Ünïcødé 空間/📦".to_owned()
            ]
        );
    }

    #[test]
    fn reject_unknown_reports_the_first_repeat_of_three() {
        // Three occurrences report the SECOND against the FIRST and stop there —
        // the same first-fault-wins shape as the unknown-key pass.
        let mut entries = policy_body(6).entries().to_vec();
        entries.push(entry_at("network", 9, scalar_value("loopback")));
        let err = SettingsTree::from_entries(entries)
            .reject_unknown(
                &["network", "read_only", "read_write"],
                &["read_only", "read_write"],
            )
            .unwrap_err();
        assert_eq!(err.line, 6, "the second occurrence, not the third");
        assert!(
            err.problem.contains("(line 3 already set it)"),
            "reported against the first occurrence, got: {}",
            err.problem
        );
    }

    #[test]
    fn reject_unknown_prefers_an_unknown_key_over_a_duplicate() {
        // Pass order: the unknown-key pass runs fully first, so an unknown key
        // anywhere preempts a duplicate anywhere — including a repeat that appears
        // EARLIER in the block than the typo.
        let mut entries = policy_body(6).entries().to_vec();
        entries.push(entry_at("netwrok", 7, scalar_value("off")));
        let err = SettingsTree::from_entries(entries)
            .reject_unknown(
                &["network", "read_only", "read_write"],
                &["read_only", "read_write"],
            )
            .unwrap_err();
        assert_eq!(err.key, "netwrok");
        assert!(
            err.problem.contains("unknown setting")
                && err.problem.contains("did you mean `network`?"),
            "the typo diagnostic wins, got: {}",
            err.problem
        );
    }

    #[test]
    fn reject_unknown_ignores_a_repeat_inside_a_nested_block() {
        // Cardinality is per block: the pass walks this tree's own entries, so a
        // nested `on_done { … }` body is judged by its own `reject_unknown` call
        // (with the lifecycle vocabulary), never by the enclosing block's.
        let inner = SettingsTree::from_entries(vec![
            entry_at("label_add", 4, scalar_value("shipped")),
            entry_at("label_add", 5, scalar_value("reviewed")),
        ]);
        let t = SettingsTree::from_entries(vec![
            entry_at("repo", 2, scalar_value("afkd/afkd")),
            SettingsEntry {
                key: "on_done".to_owned(),
                line: 3,
                value: None,
                block: Some(inner),
            },
        ]);
        assert!(t.reject_unknown(&["repo", "on_done"], &[]).is_ok());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "repeatable keys must be a subset")]
    fn repeatable_keys_must_be_allowed_keys() {
        // The guard that catches a typo in a `REPEATABLE_KEYS` declaration, which
        // would otherwise make a legal repeat fault. Every provider's own tests
        // exercise it for free against their real declarations.
        let _ = SettingsTree::default().reject_unknown(&["network"], &["netwrok"]);
    }

    #[test]
    fn settings_reject_unknown_offers_a_hint() {
        let t = tree(vec![("modle", Some(SettingsValue::Scalar("opus".into())))]);
        let err = t.reject_unknown(&["model", "effort"], &[]).unwrap_err();
        assert_eq!(err.key, "modle");
        assert!(err.problem.contains("unknown setting"));
        assert!(
            err.problem.contains("did you mean `model`?"),
            "expected a typo hint, got: {}",
            err.problem
        );
        // A known key set passes.
        let ok = tree(vec![("model", None)]);
        assert!(ok.reject_unknown(&["model", "effort"], &[]).is_ok());
    }
}
