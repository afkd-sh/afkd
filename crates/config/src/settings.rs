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

use afkd_config_derive::StripSpans;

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
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub struct SettingsEntry {
    /// The setting key (the leading word of the statement).
    #[strip_spans(keep)]
    pub key: String,
    /// Source line the key appears on (for diagnostics).
    #[strip_spans(span)]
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
#[derive(Debug, Clone, PartialEq, Eq, StripSpans)]
pub enum SettingsValue {
    /// A key with one inline atom: `board "https://…"`, `model opus`.
    // Span-free: an opaque scalar atom, kept wherever it was written.
    Scalar(#[strip_spans(keep)] String),
    /// A key with many space-separated atoms: `skills code/review git/commit`.
    List(#[strip_spans(keep)] Vec<String>),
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
    pub(crate) fn block_line(&self) -> usize {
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
    pub(crate) fn duration_spec(&self, key: &str) -> Result<DurationSpec, SettingsError> {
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

    /// The list value of a setting: **every** occurrence of `key`, concatenated in
    /// source order. A list key may therefore be written on several lines —
    /// `read_write "/a"` then `read_write "/b"` reads exactly as
    /// `read_write "/a" "/b"` — for every block that carries one.
    ///
    /// A genuine [`SettingsValue::List`] contributes its items; a lone
    /// [`SettingsValue::Scalar`] contributes itself; anything else (a value-less
    /// flag/block-only entry) contributes nothing, and an absent key yields an
    /// empty list.
    ///
    /// The scalar accessors stay **first-wins** ([`Self::find`]), which is sound
    /// rather than lossy: a block that reached them declared its cardinality at
    /// [`Self::reject_unknown`], so a key repeated there is one the block reads as a
    /// sequence — anything else already faulted at load.
    pub fn list(&self, key: &str) -> Vec<String> {
        let mut out = Vec::new();
        for entry in self.entries.iter().filter(|e| e.key == key) {
            match &entry.value {
                Some(SettingsValue::List(items)) => out.extend(items.iter().cloned()),
                Some(SettingsValue::Scalar(s)) => out.push(s.clone()),
                // A value-less flag / block-only entry contributes nothing.
                None => {}
            }
        }
        out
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
    ///
    /// Then reject any key written **more than once** that is not in `repeatable`:
    /// a block declares its cardinality beside its vocabulary, because the scalar
    /// accessors are first-wins ([`Self::find`]) and would otherwise drop the
    /// repeat in silence. `repeatable` is the keys this block reads as a
    /// **sequence** — through [`list`](Self::list)/[`take_list`](Self::take_list),
    /// or every key of a forge lifecycle body, where each entry is one action.
    ///
    /// It is deliberately *not* "every key that goes through `list`": `hourly`'s
    /// `between` is read as a list but is a two-bound *window*, so a second
    /// `between` line can never compose a legal one and wants this fault by name
    /// rather than a downstream complaint about four times.
    ///
    /// Both passes report the first fault in source order, the unknown-key pass
    /// first — so a repeated *unknown* key reads as "unknown setting".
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
                    .map(|s| format!("; did you mean `{s}`?"))
                    .unwrap_or_default();
                return Err(SettingsError {
                    key: entry.key.clone(),
                    line: entry.line,
                    problem: format!("unknown setting `{}`{hint}", entry.key),
                });
            }
        }
        // A block holds a handful of entries, so a linear scan of what we have seen
        // matches the `allowed.contains` style above and allocates no map.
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

    /// Remove every entry named `key` and return their [list](Self::list) value,
    /// leaving the rest of the tree intact.
    ///
    /// This is how the grammar **promotes a generic list key out of the opaque
    /// settings into a typed core field** (the precedent is `timeout`, a typed
    /// `Agent` field never carried in `settings`): `skills` is pulled out of a
    /// parsed `worker { … }` block into [`Agent::skills`](crate::Agent), so the
    /// vendor settings tree no longer carries it (ADR-0017 §3). A scalar value is
    /// read as a one-element list and a value-less / block-only entry as empty,
    /// matching [`list`](Self::list); an absent key yields an empty list and
    /// changes nothing. Written on **several lines**, every occurrence is removed
    /// and their values concatenate in source order — so the promotion leaves no
    /// leftover entry behind for a provider's `reject_unknown` to misreport as an
    /// unknown setting.
    pub fn take_list(&mut self, key: &str) -> Vec<String> {
        let out = self.list(key);
        self.entries.retain(|e| e.key != key);
        out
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
/// - A key present in `over` **replaces** `base`'s entries for that key — for
///   scalars, lists, and flags — and **lists replace, they do not append**
///   (`worker { skills b }` over `skills a b` yields just `[b]`; a future union
///   form would be an explicit operator, never the default). The rule is stated
///   per **key**, not per entry: all of `over`'s occurrences of the key are
///   emitted at the position of `base`'s first one, so an override written on
///   several lines folds through [`SettingsTree::list`] just as it would in a
///   definition, and `base`'s other occurrences of that key are dropped.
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
    // Carry every base entry, merging in the override's entries of the same key.
    for (i, base_entry) in base.entries.iter().enumerate() {
        let mut over_hits = over.entries.iter().filter(|e| e.key == base_entry.key);
        let Some(over_first) = over_hits.next() else {
            entries.push(base_entry.clone());
            continue;
        };
        // The override replaces the key wholesale, so only base's FIRST occurrence
        // gets a merged slot — a later base occurrence of an overridden key is
        // dropped, never merged a second time.
        if base.entries[..i].iter().any(|e| e.key == base_entry.key) {
            continue;
        }
        entries.push(merge_entry(base_entry, over_first));
        // The override's own further lines are carried as written, so a multi-line
        // override folds in `list` exactly as it would in a definition.
        entries.extend(over_hits.cloned());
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
                value: Some(SettingsValue::Scalar("none".into())),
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
                "/srv/données".to_string(),
                "/srv/데이터".to_string(),
                "@{run:scratch_dir}".to_string(),
                "/var/lib/very/long/path/with spaces/and-dashes".to_string(),
            ]
        );
        // An absent key is still empty, and a key with a single occurrence reads
        // exactly as it always did — no repeat, no change.
        assert!(t.list("read_only").is_empty());
        assert_eq!(t.list("network"), vec!["none".to_string()]);
        // The scalar side of a folded key stays first-wins.
        assert_eq!(t.line_of("read_write"), 3);
    }

    #[test]
    fn take_list_drains_every_occurrence() {
        // The promotion out of the opaque settings takes *every* line of the key,
        // so nothing is left behind for a provider's `reject_unknown` to misreport
        // as an unknown setting. The surrounding entries keep their order and lines.
        let mut t = SettingsTree::from_entries(vec![
            SettingsEntry {
                key: "model".into(),
                line: 2,
                value: Some(SettingsValue::Scalar("opus".into())),
                block: None,
            },
            SettingsEntry {
                key: "skills".into(),
                line: 3,
                value: Some(SettingsValue::List(vec![
                    "code/review".into(),
                    "git/commit".into(),
                ])),
                block: None,
            },
            SettingsEntry {
                key: "allowed_tools".into(),
                line: 4,
                value: Some(SettingsValue::Scalar("Bash(git *)".into())),
                block: None,
            },
            SettingsEntry {
                key: "skills".into(),
                line: 5,
                value: Some(SettingsValue::Scalar("docs/adr".into())),
                block: None,
            },
        ]);
        assert_eq!(
            t.take_list("skills"),
            vec!["code/review", "git/commit", "docs/adr"]
        );
        // No occurrence survives the drain.
        assert!(t.list("skills").is_empty());
        assert!(!t.has("skills"));
        let rest: Vec<(&str, usize)> = t
            .entries()
            .iter()
            .map(|e| (e.key.as_str(), e.line))
            .collect();
        assert_eq!(rest, vec![("model", 2), ("allowed_tools", 4)]);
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
    fn an_override_replaces_a_duplicated_base_key_once() {
        // The replace rule is per KEY, not per entry: an override that names a key
        // the definition wrote on two lines replaces both with its own single line
        // — the override's value must not be cloned once per base occurrence.
        let base = SettingsTree::from_entries(vec![
            list("allowed_tools", &["Bash(git *)"]),
            list("skills", &["code/review"]),
            list("allowed_tools", &["Read"]),
            list("skills", &["docs/adr"]),
        ]);
        let over = SettingsTree::from_entries(vec![SettingsEntry {
            key: "allowed_tools".into(),
            line: 42,
            value: Some(SettingsValue::List(vec!["Edit(src/**)".into()])),
            block: None,
        }]);
        let merged = deep_merge(&base, &over);
        assert_eq!(
            merged.list("allowed_tools"),
            vec!["Edit(src/**)".to_string()]
        );
        // A key the override never mentions keeps both of its base lines and folds.
        assert_eq!(
            merged.list("skills"),
            vec!["code/review".to_string(), "docs/adr".to_string()]
        );
        // The merged entry still carries the override's line.
        assert_eq!(merged.line_of("allowed_tools"), 42);
    }

    #[test]
    fn an_override_written_on_several_lines_folds_over_a_base_key() {
        let over = SettingsTree::from_entries(vec![
            list("allowed_tools", &["Bash(git *)"]),
            scalar("model", "opus"),
            list("allowed_tools", &["Edit(src/**)", "Read"]),
        ]);
        let expected = vec![
            "Bash(git *)".to_string(),
            "Edit(src/**)".to_string(),
            "Read".to_string(),
        ];
        let with_base = deep_merge(
            &SettingsTree::from_entries(vec![list("allowed_tools", &["WebFetch"])]),
            &over,
        );
        assert_eq!(with_base.list("allowed_tools"), expected);
        // …and the same override text reads the same way when the definition never
        // declared the key, so the reading does not depend on the base's shape.
        let without_base = deep_merge(
            &SettingsTree::from_entries(vec![scalar("model", "opus")]),
            &over,
        );
        assert_eq!(without_base.list("allowed_tools"), expected);
    }

    #[test]
    fn deep_merge_with_empty_override_is_the_definition() {
        let base = SettingsTree::from_entries(vec![scalar("model", "opus")]);
        let merged = deep_merge(&base, &SettingsTree::default());
        assert_eq!(merged, base);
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
            vec!["@{run:scratch_dir}".to_string(), "/srv/data".to_string()]
        );
        let mut drained = t.clone();
        assert_eq!(
            drained.take_list("read_write"),
            vec!["@{run:scratch_dir}".to_string(), "/srv/data".to_string()]
        );
        assert!(drained.is_empty(), "take_list drains every occurrence");
        // The very same tree, with the key left *undeclared*, is rejected.
        let err = t
            .reject_unknown(&["network", "read_write"], &[])
            .unwrap_err();
        assert_eq!(err.key, "read_write");
        assert_eq!(err.line, 5);
    }

    /// Build an entry at an explicit source line — the new-fault tests are about
    /// *which* line each diagnostic names, so they cannot use the line-`0` helpers.
    fn entry_at(key: &str, line: usize, value: Option<SettingsValue>) -> SettingsEntry {
        SettingsEntry {
            key: key.to_string(),
            line,
            value,
            block: None,
        }
    }

    /// A one-atom inline value.
    fn scalar_value(v: &str) -> Option<SettingsValue> {
        Some(SettingsValue::Scalar(v.to_string()))
    }

    /// A realistic sandbox-policy body: several distinct keys around the repeat, so
    /// the duplicate has to be found among neighbours rather than as the only entry.
    /// The fs grants carry the paths that actually turn up — a `@{run:…}` reference,
    /// a wide/unicode directory name, a long nested path.
    fn policy_body(second_network_line: usize) -> SettingsTree {
        SettingsTree::from_entries_at(
            vec![
                entry_at("read_only", 2, scalar_value("/usr/lib/afkd/skills")),
                entry_at("network", 3, scalar_value("none")),
                entry_at("read_write", 4, scalar_value("@{run:scratch_dir}")),
                entry_at("read_write", 5, scalar_value("/home/dev/Ünïcødé 空間/📦")),
                entry_at("network", second_network_line, scalar_value("host")),
            ],
            1,
        )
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
        let t = SettingsTree::from_entries_at(
            vec![
                entry_at("read_only", 2, scalar_value("/usr/lib/afkd/skills")),
                entry_at("network", 3, scalar_value("none")),
                entry_at("read_write", 4, scalar_value("@{run:scratch_dir}")),
                entry_at("read_write", 5, scalar_value("/home/dev/Ünïcødé 空間/📦")),
            ],
            1,
        );
        assert!(t
            .reject_unknown(
                &["network", "read_only", "read_write"],
                &["read_only", "read_write"],
            )
            .is_ok());
        assert_eq!(
            t.list("read_write"),
            vec![
                "@{run:scratch_dir}".to_string(),
                "/home/dev/Ünïcødé 空間/📦".to_string()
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
        entries.push(entry_at("netwrok", 7, scalar_value("none")));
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
                key: "on_done".to_string(),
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
