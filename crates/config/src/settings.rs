//! A generic, vendor-blind settings tree (ADR-0006 §4, revised by ADR-0007 §3).
//!
//! The core stores a [`SettingsTree`] per agent and per trigger and **never
//! interprets it**. An entry follows the uniform grammar `entry := KEY value?
//! block?`: it carries an optional inline [`SettingsValue`] (a [scalar] or a
//! space-separated [list]) **and** an optional nested block, as two separate
//! parts (ADR-0007 §2.3) — so a flag is "no value and no block", and
//! `move_to "Done" { at top }` is a scalar value beside a block, with no magic
//! `to` key folded in. Each provider (a separate crate) reads whichever parts it
//! wants through the typed accessors below, validating and defaulting at
//! construction time and pointing diagnostics at the right source line via
//! [`SettingsError`].
//!
//! [scalar]: SettingsValue::Scalar
//! [list]: SettingsValue::List
//!
//! This module is pure: it parses no tokens and performs no I/O. The tree is
//! built by [`crate::grammar`] alongside the typed model during the parse; the
//! accessors here are the read side the providers will use.

use std::time::Duration;

use crate::cursor::parse_duration;
use crate::duration::{parse_duration_spec, DurationSpec};
use crate::suggest;

/// An ordered settings block: entries in source order (order can be meaningful,
/// e.g. a lifecycle sequence), each tagged with its source line for diagnostics.
///
/// `block_line` is the source line of the block's own opening brace, carried so a
/// provider can point a **missing required key** diagnostic at the real block line
/// instead of `0` (an absent key has no line of its own — [`Self::require_present`]).
/// It is deliberately **not** part of equality: two trees with the same entries are
/// equal regardless of where the block opened, so a directly-assembled tree (block
/// line `0`) still compares equal to the same-shaped parsed tree.
#[derive(Debug, Clone, Default)]
pub struct SettingsTree {
    /// The block's entries, in the order they appeared in the source.
    entries: Vec<SettingsEntry>,
    /// The source line of the block's opening brace (`0` when unknown — a
    /// directly-assembled tree). Not compared (see the struct doc).
    block_line: usize,
}

impl PartialEq for SettingsTree {
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
    }
}

impl Eq for SettingsTree {}

/// One `KEY value? block?` statement inside a [`SettingsTree`] (ADR-0007 §3).
///
/// The inline value and the nested block are independent parts: either, both, or
/// neither may be present. `value: None, block: None` is a bare flag; a value
/// beside a block (`move_to "Done" { at top }`) keeps both, with no fold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsEntry {
    /// The setting key (the leading word of the statement).
    pub key: String,
    /// Source line the key appears on (for diagnostics).
    pub line: usize,
    /// The inline value, if any (`None` ⇒ no inline value).
    pub value: Option<SettingsValue>,
    /// The nested block, if any (`None` ⇒ no nested block).
    pub block: Option<SettingsTree>,
}

/// The inline value carried by a [`SettingsEntry`]: one atom is a scalar, many
/// space-separated atoms are a list (ADR-0007 §2.1/§3). The flag ("no value") and
/// the block are no longer value variants — they live on [`SettingsEntry`] as
/// `value: None` and the `block` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsValue {
    /// A key with one inline atom: `board "https://…"`, `model opus`.
    Scalar(String),
    /// A key with many space-separated atoms: `skills code/review git/commit`.
    List(Vec<String>),
}

/// A provider-validation fault against a [`SettingsTree`]: a bad or missing
/// setting, naming the key, its source line, and a plain-language problem.
///
/// Providers surface these at construction time; the wiring layer maps them into
/// a user-facing configuration error (ADR-0006 §6, a later slice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError {
    /// The setting key the fault is about.
    pub key: String,
    /// Source line of the offending setting (`0` when the setting is absent).
    pub line: usize,
    /// Plain-language description of what is wrong.
    pub problem: String,
}

impl SettingsTree {
    /// Build a tree from its entries, in source order. Used by the grammar while
    /// it parses each agent/trigger block, and by providers (and their tests)
    /// that assemble a tree directly.
    pub fn from_entries(entries: Vec<SettingsEntry>) -> Self {
        SettingsTree {
            entries,
            block_line: 0,
        }
    }

    /// Build a tree from its entries **and** the source line of its opening brace.
    /// Used by the grammar, which knows where the block opened, so a
    /// [`Self::require_present`] diagnostic about an absent key can point at the real
    /// block line rather than `0`.
    pub fn from_entries_at(entries: Vec<SettingsEntry>, block_line: usize) -> Self {
        SettingsTree {
            entries,
            block_line,
        }
    }

    /// The block's entries, in source order.
    pub fn entries(&self) -> &[SettingsEntry] {
        &self.entries
    }

    /// The block's entries, mutably — used by the const-substitution pass
    /// ([`crate::consts`]) to rewrite `@`-references in place (ADR-0051), and by the
    /// span-stripping pass ([`crate::semantic`]).
    /// Crate-internal: the public read surface stays [`Self::entries`].
    pub(crate) fn entries_mut(&mut self) -> &mut [SettingsEntry] {
        &mut self.entries
    }

    /// The source line of the block's opening brace (`0` when unknown).
    pub fn block_line(&self) -> usize {
        self.block_line
    }

    /// Forget where the block opened — the tree's one span field. Crate-internal,
    /// for [`crate::semantic`]; `block_line` is already excluded from equality, so
    /// this only makes "a stripped tree carries no span" literally true.
    pub(crate) fn clear_block_line(&mut self) {
        self.block_line = 0;
    }

    /// Whether the block has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The number of entries in the block.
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
            key: key.to_string(),
            line: 0,
            problem: format!("missing required setting `{key}`"),
        })
    }

    /// The scalar value of a required setting, or an error if it is absent or not
    /// a single value.
    pub fn scalar(&self, key: &str) -> Result<&str, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => Ok(s.as_str()),
            _ => Err(SettingsError {
                key: key.to_string(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single value"),
            }),
        }
    }

    /// The scalar value of an optional setting, or `None` when it is absent or is
    /// not a single value.
    pub fn opt_scalar(&self, key: &str) -> Option<&str> {
        match self.find(key) {
            Some(SettingsEntry {
                value: Some(SettingsValue::Scalar(s)),
                ..
            }) => Some(s.as_str()),
            _ => None,
        }
    }

    /// A required setting parsed as a non-negative integer.
    pub fn u32(&self, key: &str) -> Result<u32, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => s.parse::<u32>().map_err(|_| SettingsError {
                key: key.to_string(),
                line: entry.line,
                problem: format!("setting `{key}` is not a non-negative integer: `{s}`"),
            }),
            _ => Err(SettingsError {
                key: key.to_string(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single integer value"),
            }),
        }
    }

    /// A required setting parsed as a duration (`30s`, `5m`, `1h`).
    pub fn duration(&self, key: &str) -> Result<Duration, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => parse_duration(s).ok_or_else(|| SettingsError {
                key: key.to_string(),
                line: entry.line,
                problem: format!(
                    "setting `{key}` is not a duration (try `30s`, `5m`, `1h`): `{s}`"
                ),
            }),
            _ => Err(SettingsError {
                key: key.to_string(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single duration value"),
            }),
        }
    }

    /// A required setting parsed as a [`DurationSpec`]: a plain `30s`/`5m`/`1h`, or
    /// a `2m..3m` range sampled per read (jittered intervals). A range is accepted
    /// only on the keys read through this method (`every`, `poll_interval`) — a
    /// plain-[`Self::duration`] key still rejects a range as "not a duration".
    ///
    /// A range whose bounds fail [`DurationSpec::bounds_ok`] (`lo == hi` or
    /// `lo > hi`) is a [`SettingsError`] naming the key and line, so `validate`
    /// surfaces it without ever sampling.
    pub fn duration_spec(&self, key: &str) -> Result<DurationSpec, SettingsError> {
        let entry = self.require(key)?;
        match &entry.value {
            Some(SettingsValue::Scalar(s)) => {
                let spec = parse_duration_spec(s).ok_or_else(|| SettingsError {
                    key: key.to_string(),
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
                        key: key.to_string(),
                        line: entry.line,
                        problem: format!("setting `{key}` range low must be below high: `{s}`"),
                    })
                }
            }
            _ => Err(SettingsError {
                key: key.to_string(),
                line: entry.line,
                problem: format!("setting `{key}` expects a single duration value"),
            }),
        }
    }

    /// An optional [`DurationSpec`] setting: `default` when the key is absent, else
    /// parsed by [`Self::duration_spec`] (erroring when present but unparseable or
    /// out-of-bounds).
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

    /// The list value of a setting. A genuine [`SettingsValue::List`] is returned
    /// as-is; a lone [`SettingsValue::Scalar`] is treated as a one-element list;
    /// anything else (absent, or a value-less flag/block-only entry) yields an
    /// empty list.
    pub fn list(&self, key: &str) -> Vec<String> {
        match self.find(key) {
            Some(SettingsEntry {
                value: Some(SettingsValue::List(items)),
                ..
            }) => items.clone(),
            Some(SettingsEntry {
                value: Some(SettingsValue::Scalar(s)),
                ..
            }) => vec![s.clone()],
            _ => Vec::new(),
        }
    }

    /// The nested block of a setting, if the key carries one. Returned regardless
    /// of any value beside it (ADR-0007 §3), so `move_to "Done" { at top }` yields
    /// both a [`Self::scalar`] and this block.
    pub fn block(&self, key: &str) -> Option<&SettingsTree> {
        self.find(key).and_then(|e| e.block.as_ref())
    }

    /// A command-step boolean prop (ADR-0033 §3): absent ⇒ `false`; a present
    /// scalar parsed by the shared [`parse_bool`]; a bad value or a non-scalar
    /// shape ⇒ a "not a boolean" [`SettingsError`].
    ///
    /// This is the engine read side of a `force`/`recurse`/`create_parents` prop.
    /// The grammar already validated every stored value with [`parse_bool`], so a
    /// tree the grammar produced never trips the error arms here — they guard a
    /// directly-assembled tree (and document the contract).
    pub fn bool(&self, key: &str) -> Result<bool, SettingsError> {
        match self.find(key) {
            None => Ok(false),
            Some(entry) => match &entry.value {
                Some(SettingsValue::Scalar(s)) => parse_bool(s).ok_or_else(|| SettingsError {
                    key: key.to_string(),
                    line: entry.line,
                    problem: format!(
                        "setting `{key}` is not a boolean \
                         (try yes/no, true/false, 1/0, on/off): `{s}`"
                    ),
                }),
                _ => Err(SettingsError {
                    key: key.to_string(),
                    line: entry.line,
                    problem: format!("setting `{key}` expects a single boolean value"),
                }),
            },
        }
    }

    /// Whether the tree carries an entry named `key`, of any shape.
    ///
    /// Distinct from [`Self::flag`], which is true only for a *bare* flag (no
    /// value and no block); this is true for any entry with the key. It backs the
    /// `opt_*` readers below — "is the key present at all?" — and the providers'
    /// presence checks (e.g. a value-less `author_me` flag).
    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    /// An optional `u32` setting: `default` when the key is absent, else parsed by
    /// [`Self::u32`] (erroring when present but not a non-negative integer).
    pub fn opt_u32(&self, key: &str, default: u32) -> Result<u32, SettingsError> {
        if self.has(key) {
            self.u32(key)
        } else {
            Ok(default)
        }
    }

    /// An optional duration setting: `default` when the key is absent, else parsed by
    /// [`Self::duration`] (erroring when present but unparseable). **No production
    /// reader**: every optional duration in the grammar wants a [`DurationSpec`] and goes
    /// through [`Self::opt_duration_spec`], so only this module's tests call this.
    pub fn opt_duration(&self, key: &str, default: Duration) -> Result<Duration, SettingsError> {
        if self.has(key) {
            self.duration(key)
        } else {
            Ok(default)
        }
    }

    /// The source line `key`'s entry appears on, or `0` when the key is absent —
    /// the line a provider attaches to a diagnostic about that setting.
    pub fn line_of(&self, key: &str) -> usize {
        self.find(key).map_or(0, |e| e.line)
    }

    /// Whether a bare flag with `key` is present: an entry with no value and no
    /// block (ADR-0007 §3).
    pub fn flag(&self, key: &str) -> bool {
        matches!(
            self.find(key),
            Some(SettingsEntry {
                value: None,
                block: None,
                ..
            })
        )
    }

    /// Reject any key not in `allowed`, with a "did you mean …?" hint — the
    /// ADR-0004 §3 strictness, relocated from the grammar to provider validation.
    /// Reuses the crate's `suggest::nearest` helper so providers inherit the same
    /// typo diagnostics the grammar gives core keys.
    pub fn reject_unknown(&self, allowed: &[&str]) -> Result<(), SettingsError> {
        for entry in &self.entries {
            if !allowed.contains(&entry.key.as_str()) {
                let hint = suggest::nearest(&entry.key, allowed)
                    .map(|s| format!("; did you mean `{s}`?"))
                    .unwrap_or_default();
                return Err(SettingsError {
                    key: entry.key.clone(),
                    line: entry.line,
                    problem: format!("unknown setting `{}`{hint}", entry.key),
                });
            }
        }
        Ok(())
    }

    /// Require that `key` is present (of any shape), or a "missing required setting"
    /// error located at the **block line** — the mirror of watch's `require_non_empty`
    /// for a provider's required-credential audit. Unlike [`Self::require`] (which
    /// reports the absent key at line `0`), this points the diagnostic at the block's
    /// opening brace, so an omitted required key surfaces a usable `path:line` instead
    /// of the meaningless `(line 0)`.
    pub fn require_present(&self, key: &str) -> Result<(), SettingsError> {
        if self.has(key) {
            Ok(())
        } else {
            Err(SettingsError {
                key: key.to_string(),
                line: self.block_line,
                problem: format!("missing required setting `{key}`"),
            })
        }
    }

    /// Remove the entry named `key` and return its [list](Self::list) value,
    /// leaving the rest of the tree intact.
    ///
    /// This is how the grammar **promotes a generic list key out of the opaque
    /// settings into a typed core field** (the precedent is `timeout`, a typed
    /// `Agent` field never carried in `settings`): `skills` is pulled out of a
    /// parsed `worker { … }` block into [`Agent::skills`](crate::Agent), so the
    /// vendor settings tree no longer carries it (ADR-0017 §3). A scalar value is
    /// read as a one-element list and a value-less / block-only entry as empty,
    /// matching [`list`](Self::list); an absent key yields an empty list and
    /// changes nothing. Only the **first** entry of that key is removed (duplicate
    /// keys are not a shape the uniform grammar produces for a list setting).
    pub fn take_list(&mut self, key: &str) -> Vec<String> {
        let Some(pos) = self.entries.iter().position(|e| e.key == key) else {
            return Vec::new();
        };
        let removed = self.entries.remove(pos);
        match removed.value {
            Some(SettingsValue::List(items)) => items,
            Some(SettingsValue::Scalar(s)) => vec![s],
            _ => Vec::new(),
        }
    }
}

/// Parse a command-step boolean prop value (ADR-0033 §3): the single shared
/// parser every `force`/`recurse`/`create_parents` prop reads through.
///
/// `yes`/`true`/`1`/`on` ⇒ `true`; `no`/`false`/`0`/`off` ⇒ `false`; any other
/// token ⇒ `None` (a "not a boolean" load error at the grammar, [`Self::bool`]
/// at read time). Deliberately small and case-sensitive — the DSL's tokens are
/// lowercase bare words, matching `parse_duration`'s strictness.
///
/// [`Self::bool`]: SettingsTree::bool
pub(crate) fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "yes" | "true" | "1" | "on" => Some(true),
        "no" | "false" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// Merge a call-site override tree `over` onto a definition tree `base`, yielding
/// the *effective* settings of one `run_agent` invocation (ADR-0007 §5).
///
/// The merge is **key-wise**, in `base`'s source order with any override-only
/// keys appended in `over`'s order:
///
/// - A key present in `over` **replaces** `base`'s entry for scalars, lists, and
///   flags — and **lists replace, they do not append** (`worker { skills b }`
///   over `skills a b` yields just `[b]`; a future union form would be an
///   explicit operator, never the default).
/// - A key whose entry carries a **block in both** trees is merged
///   **recursively**, so a deep override touches only the inner keys it names.
///   When only one side carries a block (or the value-vs-block shapes differ),
///   the override's entry replaces wholesale — the override is authoritative for
///   any key it mentions.
/// - A key present only in `base` is carried through unchanged; a key present
///   only in `over` is appended.
///
/// Each merged entry keeps the **override's** source line where the override
/// supplies it (so a bad override setting points at the call site), else the
/// definition's line — exactly what load-time validation of the resulting
/// effective variant wants to report (ADR-0007 §5.1).
pub(crate) fn deep_merge(base: &SettingsTree, over: &SettingsTree) -> SettingsTree {
    let mut entries: Vec<SettingsEntry> = Vec::with_capacity(base.entries.len());
    // Carry every base entry, merging in the override's entry of the same key.
    for base_entry in &base.entries {
        match over.find(&base_entry.key) {
            None => entries.push(base_entry.clone()),
            Some(over_entry) => entries.push(merge_entry(base_entry, over_entry)),
        }
    }
    // Append override-only keys (those base never had), in the override's order.
    for over_entry in &over.entries {
        if base.find(&over_entry.key).is_none() {
            entries.push(over_entry.clone());
        }
    }
    // The merged tree takes the base block's line (its structure is the base's); the
    // field is inert to equality, so this only affects a missing-key diagnostic.
    SettingsTree {
        entries,
        block_line: base.block_line,
    }
}

/// Merge one override entry onto the base entry of the same key (ADR-0007 §5).
///
/// Blocks present on **both** sides merge recursively; otherwise the override's
/// inline value and block replace wholesale (lists therefore replace, never
/// append). The merged entry takes the override's line.
fn merge_entry(base: &SettingsEntry, over: &SettingsEntry) -> SettingsEntry {
    let block = match (&base.block, &over.block) {
        (Some(b), Some(o)) => Some(deep_merge(b, o)),
        // A block on only one side, or none: the override wins wholesale.
        _ => over.block.clone(),
    };
    SettingsEntry {
        key: over.key.clone(),
        line: over.line,
        value: over.value.clone(),
        block,
    }
}

#[cfg(test)]
mod tests {
    //! Accessor tests: the typed reads providers use against a [`SettingsTree`]
    //! (scalar/optional/u32/duration/list/block/flag) and the unknown-key
    //! rejection with a typo hint. Trees are assembled directly here — no parsing —
    //! since this module interprets no tokens.

    use std::time::Duration;

    use super::*;

    /// Build a one-level tree from `(key, value)` pairs at line 0, each entry
    /// carrying only the inline value (no nested block).
    fn tree(entries: Vec<(&str, Option<SettingsValue>)>) -> SettingsTree {
        SettingsTree::from_entries(
            entries
                .into_iter()
                .map(|(key, value)| SettingsEntry {
                    key: key.to_string(),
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
    fn settings_list_scalar_and_flag() {
        let t = tree(vec![
            (
                "skills",
                Some(SettingsValue::List(vec!["a".into(), "b".into()])),
            ),
            ("model", Some(SettingsValue::Scalar("opus".into()))),
            ("done", None),
        ]);
        assert_eq!(t.list("skills"), vec!["a".to_string(), "b".to_string()]);
        // A lone scalar reads as a one-element list; an absent key as an empty one.
        assert_eq!(t.list("model"), vec!["opus".to_string()]);
        assert!(t.list("missing").is_empty());
        assert!(t.flag("done"));
        assert!(!t.flag("model"));
        assert!(!t.flag("missing"));
    }

    #[test]
    fn settings_has_reports_presence() {
        // `has` is true for any present key — a scalar or a value-less flag — and
        // false for an absent one (distinct from `flag`, which the flag-shaped
        // entry below would also satisfy but the scalar would not).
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
    fn settings_opt_duration_defaults_and_parses() {
        // Absent ⇒ the default; present-valid ⇒ the parsed duration; present-invalid
        // ⇒ an error (the `duration` error arm).
        let t = tree(vec![
            ("span", Some(SettingsValue::Scalar("30s".into()))),
            ("bad", Some(SettingsValue::Scalar("soon".into()))),
        ]);
        let default = Duration::from_secs(10);
        assert_eq!(t.opt_duration("missing", default).unwrap(), default);
        assert_eq!(
            t.opt_duration("span", default).unwrap(),
            Duration::from_secs(30)
        );
        assert!(t.opt_duration("bad", default).is_err());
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
                key: "poll_interval".into(),
                line,
                value: Some(SettingsValue::Scalar(spelling.into())),
                block: None,
            }]);
            let err = t.duration_spec("poll_interval").unwrap_err();
            assert_eq!(err.key, "poll_interval");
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
            vec!["opus".to_string(), "sonnet".to_string()]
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
        // ADR-0007 §2.3: `move_to "Done" { at top }` keeps its scalar value AND its
        // block as separate parts — no `to` key is folded into the block, and the
        // entry is therefore not a flag.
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
        assert!(!t.flag("move_to"), "a value+block entry is not a flag");
    }

    #[test]
    fn take_list_removes_the_key_and_returns_its_list() {
        // `take_list` promotes a generic list key out of the opaque settings into a
        // typed core field (ADR-0017 §3): the entry is removed and its list value
        // returned. A scalar reads as a one-element list; an absent key is empty
        // and removes nothing.
        let mut t = SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "skills".into(),
                line: 1,
                value: Some(SettingsValue::List(vec![
                    "code/review".into(),
                    "git/commit".into(),
                ])),
                block: None,
            },
            SettingsEntry {
                key: "model".into(),
                line: 2,
                value: Some(SettingsValue::Scalar("opus".into())),
                block: None,
            },
        ]);
        assert_eq!(t.take_list("skills"), vec!["code/review", "git/commit"]);
        // The key is gone; the rest of the tree is intact.
        assert!(t.list("skills").is_empty());
        assert_eq!(t.scalar("model").unwrap(), "opus");
        assert_eq!(t.len(), 1);

        // A lone scalar reads as a one-element list.
        let mut scalar_tree = SettingsTree::from_entries(vec![SettingsEntry {
            key: "skills".into(),
            line: 1,
            value: Some(SettingsValue::Scalar("review".into())),
            block: None,
        }]);
        assert_eq!(scalar_tree.take_list("skills"), vec!["review"]);
        assert!(scalar_tree.is_empty());

        // An absent key yields an empty list and removes nothing.
        let mut empty = SettingsTree::from_entries(vec![SettingsEntry {
            key: "model".into(),
            line: 1,
            value: Some(SettingsValue::Scalar("opus".into())),
            block: None,
        }]);
        assert!(empty.take_list("skills").is_empty());
        assert_eq!(empty.len(), 1);
    }

    // --- deep_merge (ADR-0007 §5) ------------------------------------------

    /// Build an entry carrying a scalar value.
    fn scalar(key: &str, v: &str) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 1,
            value: Some(SettingsValue::Scalar(v.into())),
            block: None,
        }
    }

    /// Build an entry carrying a list value.
    fn list(key: &str, items: &[&str]) -> SettingsEntry {
        SettingsEntry {
            key: key.into(),
            line: 1,
            value: Some(SettingsValue::List(
                items.iter().map(|s| s.to_string()).collect(),
            )),
            block: None,
        }
    }

    #[test]
    fn deep_merge_replaces_a_scalar() {
        let base =
            SettingsTree::from_entries(vec![scalar("model", "opus"), scalar("effort", "low")]);
        let over = SettingsTree::from_entries(vec![scalar("effort", "high")]);
        let merged = deep_merge(&base, &over);
        // `model` is carried through; `effort` is replaced by the override.
        assert_eq!(merged.scalar("model").unwrap(), "opus");
        assert_eq!(merged.scalar("effort").unwrap(), "high");
    }

    #[test]
    fn deep_merge_replaces_a_list_rather_than_appending() {
        // ADR-0007 §5: lists replace, they do not append.
        let base = SettingsTree::from_entries(vec![list("skills", &["code/review", "git/commit"])]);
        let over = SettingsTree::from_entries(vec![list("skills", &["git/commit"])]);
        let merged = deep_merge(&base, &over);
        assert_eq!(merged.list("skills"), vec!["git/commit".to_string()]);
    }

    #[test]
    fn deep_merge_merges_a_block_recursively() {
        // A block present in BOTH trees merges key-wise: the override touches only
        // the inner key it names, leaving the base's other inner keys intact.
        let base_inner = SettingsTree::from_entries(vec![scalar("at", "top"), scalar("note", "x")]);
        let base = SettingsTree::from_entries(vec![SettingsEntry {
            key: "move_to".into(),
            line: 1,
            value: Some(SettingsValue::Scalar("Done".into())),
            block: Some(base_inner),
        }]);
        let over_inner = SettingsTree::from_entries(vec![scalar("at", "bottom")]);
        let over = SettingsTree::from_entries(vec![SettingsEntry {
            key: "move_to".into(),
            line: 9,
            value: Some(SettingsValue::Scalar("Done".into())),
            block: Some(over_inner),
        }]);
        let merged = deep_merge(&base, &over);
        let blk = merged.block("move_to").expect("merged block");
        assert_eq!(blk.scalar("at").unwrap(), "bottom"); // replaced
        assert_eq!(blk.scalar("note").unwrap(), "x"); // base-only inner key kept
    }

    #[test]
    fn deep_merge_replaces_a_flag_and_carries_disjoint_keys() {
        // A flag in the override replaces the base entry; a key only in base is
        // carried through; a key only in the override is appended.
        let base = SettingsTree::from_entries(vec![
            scalar("model", "opus"),
            SettingsEntry {
                key: "verbose".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("on".into())),
                block: None,
            },
        ]);
        let over = SettingsTree::from_entries(vec![
            // a bare flag replacing the scalar `verbose`
            SettingsEntry {
                key: "verbose".into(),
                line: 9,
                value: None,
                block: None,
            },
            scalar("effort", "high"), // override-only key
        ]);
        let merged = deep_merge(&base, &over);
        assert_eq!(merged.scalar("model").unwrap(), "opus"); // base-only kept
        assert!(merged.flag("verbose")); // replaced by the override flag
        assert_eq!(merged.scalar("effort").unwrap(), "high"); // override-only appended
                                                              // The merged entry took the override's line.
        let verbose = merged
            .entries()
            .iter()
            .find(|e| e.key == "verbose")
            .unwrap();
        assert_eq!(verbose.line, 9);
    }

    #[test]
    fn deep_merge_with_empty_override_is_the_definition() {
        let base = SettingsTree::from_entries(vec![scalar("model", "opus")]);
        let merged = deep_merge(&base, &SettingsTree::default());
        assert_eq!(merged, base);
    }

    #[test]
    fn duplicate_keys_read_find_first() {
        // G76 (read half): the tree preserves *both* entries of a duplicated key
        // (nothing is collapsed), and every value accessor is find-first — the
        // FIRST occurrence wins. This is the read counterpart to the grammar
        // recording a duplicate bool prop rather than rejecting it.
        let t = SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "force".into(),
                line: 1,
                value: Some(SettingsValue::Scalar("true".into())),
                block: None,
            },
            SettingsEntry {
                key: "force".into(),
                line: 2,
                value: Some(SettingsValue::Scalar("false".into())),
                block: None,
            },
        ]);
        assert_eq!(t.len(), 2, "both duplicate entries are kept");
        assert!(t.bool("force").unwrap(), "bool reads the first occurrence");
        assert_eq!(t.opt_scalar("force"), Some("true"));
        assert_eq!(
            t.line_of("force"),
            1,
            "line_of reports the first occurrence"
        );
    }

    #[test]
    fn require_present_faults_at_the_block_line_when_absent() {
        // A present key of any shape passes; an absent one faults at the BLOCK line
        // (never a meaningless `0`) so a missing required setting points at its block.
        let t = SettingsTree::from_entries_at(
            vec![SettingsEntry {
                key: "board".into(),
                line: 6,
                value: Some(SettingsValue::Scalar("x".into())),
                block: None,
            }],
            5,
        );
        assert!(t.require_present("board").is_ok());
        let err = t.require_present("token").unwrap_err();
        assert_eq!(err.key, "token");
        assert_eq!(err.line, 5, "the block line, not 0");
        assert!(err.problem.contains("missing required setting"));
    }

    #[test]
    fn settings_reject_unknown_offers_a_hint() {
        let t = tree(vec![("modle", Some(SettingsValue::Scalar("opus".into())))]);
        let err = t.reject_unknown(&["model", "effort"]).unwrap_err();
        assert_eq!(err.key, "modle");
        assert!(err.problem.contains("unknown setting"));
        assert!(
            err.problem.contains("did you mean `model`?"),
            "expected a typo hint, got: {}",
            err.problem
        );
        // A known key set passes.
        let ok = tree(vec![("model", None)]);
        assert!(ok.reject_unknown(&["model", "effort"]).is_ok());
    }
}
