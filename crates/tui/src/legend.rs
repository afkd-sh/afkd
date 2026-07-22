//! **Pure** structured footer/legend model (no TTY, **no `ratatui`**): a footer is a flat
//! `Vec<Hint>` the shell's styler turns into styled spans. A [`Hint::Key`] carries its
//! `keys` and `label` as separate fields, so the shell whitens the key **structurally** —
//! no `[…]` delimiter is ever emitted or scanned.
//!
//! Dropping the brackets is a *look experiment* that is cheap to reverse precisely because
//! the key is whitened by *being* the `keys` field: re-bracketing is a one-line change in
//! the shell's `hint_line` (wrap the key span in `[`/`]`), with no re-parse and no
//! re-plumbing here.
//!
//! Wrapping lives here too ([`wrap_hints`]) — the single footer-wrap source of truth,
//! shared by the shell's height math and its render. A [`Hint::Bare`] (dynamic prose: the
//! drain/filter/flash message, or the list footer's prefix/affordance) is **glued** to its
//! neighbour: it carries its own connector spacing inside the string and is never split
//! from the hint beside it, so the wrap points match the old flat-string tokenisation. A
//! [`Hint::State`] — the list footer's badge segment, the one *hued* hint — glues the same
//! way, so the whole `▸ icon name · glyph label elapsed · ` prefix stays one wrap atom.

use crate::model::Badge;
use unicode_width::UnicodeWidthStr;

/// One footer/legend entry. `pub` because it rides the `pub footer` field of each view
/// struct ([`ListView`](crate::layout::ListView) and friends); its constructors and the
/// wrap/width helpers stay crate-internal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hint {
    /// A pressable key: `keys` (whitened by the styler) + `label`, rendered `keys label`
    /// with **no** brackets.
    Key {
        /// The key glyph(s) — whitened structurally by the styler (`q`, `Ctrl+R`, `k/j or ↑↓`).
        keys: String,
        /// The action label, rendered in the calm base tone.
        label: String,
    },
    /// A legend row that occupies the key column but is **not** a key — the list 🪦
    /// orphan marker. Rendered `glyph label`, never whitened, so the key-vs-legend
    /// distinction survives on colour alone.
    Note {
        /// The marker glyph aligned in the key column (the 🪦 orphan marker) — never whitened.
        glyph: String,
        /// The explanation label, rendered in the base tone.
        label: String,
    },
    /// Free prose: the drain/filter/flash message, or the list footer's dynamic
    /// prefix/affordance. Never whitened, and **glued** to its neighbour (no wrap break;
    /// its own connector spacing lives inside the string).
    Bare(String),
    /// The list footer's state segment — the **one hued hint**. Carries the neutral
    /// [`Badge`] plus the already-composed text, so the shell can ask
    /// `badge_style(badge, color)` for the hue at render time exactly as it does for the
    /// row's `State` cell, and neither this module nor the layout learns about `Color`.
    /// Glued like a [`Bare`](Hint::Bare).
    State {
        /// The badge the segment describes — the shell styles it, nothing here reads it.
        badge: Badge,
        /// The rendered text, which **must** come from `shell::badge_state_text` so the
        /// footer and the row's `State` cell cannot drift.
        text: String,
    },
}

impl Hint {
    /// A pressable-key hint (`keys label`, key whitened, no brackets).
    pub(crate) fn key(keys: impl Into<String>, label: impl Into<String>) -> Self {
        Hint::Key {
            keys: keys.into(),
            label: label.into(),
        }
    }

    /// A non-key legend row aligned in the key column (the 🪦 orphan marker).
    pub(crate) fn note(glyph: impl Into<String>, label: impl Into<String>) -> Self {
        Hint::Note {
            glyph: glyph.into(),
            label: label.into(),
        }
    }

    /// A free-prose, glued hint (dynamic drain/filter/flash text or a list prefix/affordance).
    pub(crate) fn bare(s: impl Into<String>) -> Self {
        Hint::Bare(s.into())
    }

    /// The list footer's hued state segment. `text` comes from `shell::badge_state_text`
    /// for this same `badge` — never hand-composed — so the segment and the row's `State`
    /// cell render one string.
    pub(crate) fn state(badge: Badge, text: impl Into<String>) -> Self {
        Hint::State {
            badge,
            text: text.into(),
        }
    }
}

/// Test-only drift guard: assert every `Hint::Key` glyph in a footer uses the help
/// overlay's canonical Title-case spelling for named/modifier keys — the lowercase forms
/// (`ctrl-`, `enter`, `esc`, `pgup`, `pgdn`) must never reappear in a key cell, and no key
/// cell wears a `[…]` bracket (keys whiten **structurally** via the `Hint` enum, never with
/// a delimiter — the retired `[y]` modal holdout must not creep back). Scoped to the `keys`
/// field so the deliberately-lowercase `(esc)` filter affordance (a `Bare`) is untouched.
/// Each surface's footer test calls this so a re-drift fails a unit test. The single
/// key-glyph contract feeding `layout.rs` / `help.rs` / `treeview.rs` / `logview.rs` /
/// `infoview.rs` — see `docs/tui-style.md`.
#[cfg(test)]
pub(crate) fn assert_canonical_key_glyphs(footer: &[Hint]) {
    for hint in footer {
        if let Hint::Key { keys, .. } = hint {
            for bad in ["ctrl-", "enter", "esc", "pgup", "pgdn"] {
                assert!(
                    !keys.contains(bad),
                    "footer key glyph {keys:?} contains lowercase {bad:?}; use the canonical \
                     Title-case form (Ctrl+R / Enter / Esc / PgUp / PgDn)"
                );
            }
            for bracket in ['[', ']'] {
                assert!(
                    !keys.contains(bracket),
                    "footer key glyph {keys:?} contains a {bracket:?} bracket; keys whiten \
                     structurally (the `Hint` enum), never with a `[…]` delimiter"
                );
            }
        }
    }
}

/// Test-only casing guard: assert no label in `labels` is all-lowercase — the Title-case
/// contract (ADR-0032) that status *values* and column/field *labels* obey. The **one**
/// source for the three Title-case label sets (`Badge::label`, `Column::label`, the
/// info-view field labels), so a new Title-case label set has an obvious guard to copy.
/// Scoped to label sets that are Title-case *by contract* — never applied to the
/// deliberately-lowercase key hints or the `orphan`/`stale` config-state tags (role, not
/// word) — see `docs/tui-style.md`.
#[cfg(test)]
pub(crate) fn assert_title_case_labels(labels: &[&str]) {
    for &label in labels {
        assert_ne!(
            label,
            label.to_lowercase(),
            "label {label:?} is all-lowercase; status values and column/field labels are \
             Title-case (ADR-0032)"
        );
    }
}

/// Test-only casing guard: assert every dialog *title* in `titles` is **Sentence case** — a
/// leading capital and no interior capitalized word (`Disconnected`, `Help`, `Force-stop`,
/// `Start 5 services?`). The counterpart of [`assert_title_case_labels`] for the popup
/// surfaces (`shell::render_popup`), which are prose phrases rather than field labels — see
/// `docs/tui-style.md` §8. Scoped to titles that name no proper noun: a title interpolating
/// a *service* name would need that word exempted, the way the label guard exempts the
/// lowercase config-key vocabulary. No title does today (the fan-out titles interpolate a
/// count).
#[cfg(test)]
pub(crate) fn assert_sentence_case_titles(titles: &[&str]) {
    for &title in titles {
        let mut words = title.split_whitespace();
        let first = words.next().unwrap_or_default();
        assert!(
            first.chars().next().is_some_and(char::is_uppercase),
            "dialog title {title:?} does not open on a capital; titles are Sentence case"
        );
        for word in words {
            assert!(
                !word.chars().next().is_some_and(char::is_uppercase),
                "dialog title {title:?} capitalizes the interior word {word:?}; titles are \
                 Sentence case, not Title Case"
            );
        }
    }
}

/// The rendered width of one hint in display columns — brackets-free. A `Key`/`Note`
/// renders `field label` with a single joining space; a `Bare`/`State` is its raw text.
pub(crate) fn hint_width(h: &Hint) -> usize {
    match h {
        Hint::Key { keys, label } => {
            UnicodeWidthStr::width(keys.as_str()) + 1 + UnicodeWidthStr::width(label.as_str())
        }
        Hint::Note { glyph, label } => {
            UnicodeWidthStr::width(glyph.as_str()) + 1 + UnicodeWidthStr::width(label.as_str())
        }
        Hint::Bare(s) => UnicodeWidthStr::width(s.as_str()),
        Hint::State { text, .. } => UnicodeWidthStr::width(text.as_str()),
    }
}

/// Whether a hint **glues** to its neighbour — a `Bare` (it carries its own connector
/// spacing inside the string) or the footer's `State` segment, which sits inside such a
/// connector run. A glued hint is never split from the hint beside it.
fn glued(h: &Hint) -> bool {
    matches!(h, Hint::Bare(_) | Hint::State { .. })
}

/// The gap in spaces between two consecutive hints. A glued hint (`Bare`/`State`) takes 0
/// on either side; two `Key`/`Note` hints take the load-bearing two-space separator.
pub(crate) fn gap(prev: &Hint, next: &Hint) -> usize {
    if glued(prev) || glued(next) {
        0
    } else {
        2
    }
}

/// The total rendered width of a hint row: each hint's width plus the inter-hint gaps.
fn row_width(hints: &[Hint]) -> usize {
    let mut w = 0;
    for (i, h) in hints.iter().enumerate() {
        if i > 0 {
            w += gap(&hints[i - 1], h);
        }
        w += hint_width(h);
    }
    w
}

/// The rendered width of a glued atom (a maximal run of hints joined by 0-gap glue).
fn atom_width(atom: &[Hint]) -> usize {
    atom.iter().map(hint_width).sum()
}

/// Wrap a footer's hints to rows of at most `width` display columns, breaking only
/// between two-space-gap hints so a `Key`/`Note` (or a glued `Bare` and the hint it hugs)
/// is never split. When the whole row already fits it is returned as one row (the
/// fits-case, identity). Otherwise glued runs pack as one atom, greedily filled two-space
/// separated, breaking before an atom that would overflow; a lone over-wide atom takes its
/// own row (the caller clips). Always returns ≥ 1 row. **Pure** — the sole footer-wrap
/// source of truth.
pub(crate) fn wrap_hints(hints: &[Hint], width: usize) -> Vec<Vec<Hint>> {
    if hints.is_empty() {
        return vec![Vec::new()];
    }
    if row_width(hints) <= width {
        return vec![hints.to_vec()];
    }
    // Group hints into atoms: a maximal run joined by 0-gap glue never breaks internally,
    // so a `Bare` prefix stays welded to the first key and a `Bare` affordance to the last.
    let mut atoms: Vec<Vec<Hint>> = Vec::new();
    for (i, h) in hints.iter().enumerate() {
        match atoms.last_mut() {
            Some(last) if i > 0 && gap(&hints[i - 1], h) == 0 => last.push(h.clone()),
            _ => atoms.push(vec![h.clone()]),
        }
    }
    // Greedy-pack atoms into rows, two-space separated (the only inter-atom gap).
    let mut rows: Vec<Vec<Hint>> = Vec::new();
    let mut current: Vec<Hint> = Vec::new();
    let mut current_w = 0usize;
    for atom in atoms {
        let aw = atom_width(&atom);
        if current.is_empty() {
            current_w = aw;
            current = atom;
        } else if current_w + 2 + aw > width {
            rows.push(std::mem::take(&mut current));
            current_w = aw;
            current = atom;
        } else {
            current_w += 2 + aw;
            current.extend(atom);
        }
    }
    if !current.is_empty() {
        rows.push(current);
    }
    // A degenerate width never leaves us with zero rows — the whole legend still occupies
    // its one (clipped) line.
    if rows.is_empty() {
        rows.push(hints.to_vec());
    }
    rows
}

/// Render a footer's hints to plain text — the styled `hint_line` output stripped of
/// styling (and, by construction, of brackets): `keys label` / `glyph label` joined by the
/// [`gap`] rule (two spaces between keys, glued around a `Bare`/`State`). Lets the pure footer
/// tests assert against a flat string with bracket-free needles, mirroring what the shell
/// paints. **Test-only** — the shell renders via `hint_line`, never this.
#[cfg(test)]
pub(crate) fn render_text(hints: &[Hint]) -> String {
    let mut out = String::new();
    for (i, h) in hints.iter().enumerate() {
        if i > 0 && gap(&hints[i - 1], h) == 2 {
            out.push_str("  ");
        }
        match h {
            Hint::Key { keys, label } => {
                out.push_str(keys);
                out.push(' ');
                out.push_str(label);
            }
            Hint::Note { glyph, label } => {
                out.push_str(glyph);
                out.push(' ');
                out.push_str(label);
            }
            Hint::Bare(s) => out.push_str(s),
            Hint::State { text, .. } => out.push_str(text),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_width_is_brackets_free() {
        // `keys label` with a single joining space, no bracket columns reserved.
        assert_eq!(hint_width(&Hint::key("q", "quit")), 1 + 1 + 4);
        assert_eq!(hint_width(&Hint::key("Ctrl+R", "reload")), 6 + 1 + 6);
        assert_eq!(hint_width(&Hint::note("!", "orphan")), 1 + 1 + 6);
        assert_eq!(hint_width(&Hint::bare("no changes…")), 11);
        // A `State` measures its composed text in **display columns**, so the wrap math sees
        // the badge glyph's real width alongside a long elapsed.
        assert_eq!(
            hint_width(&Hint::state(Badge::Stopping, "■ Stopping 365d 23h")),
            19
        );
    }

    #[test]
    fn canonical_glyph_guard_passes_on_title_case_and_ignores_bare() {
        // The canonical key glyphs pass; a lowercase `(esc)` filter affordance is a `Bare`,
        // not a `Hint::Key`, so it is (deliberately) ignored by the guard.
        assert_canonical_key_glyphs(&[
            Hint::key("Ctrl+U/D", "½page"),
            Hint::key("o/Esc", "back"),
            Hint::key("Enter/l", "expand"),
            Hint::bare(" · /dep (esc)"),
        ]);
    }

    #[test]
    #[should_panic(expected = "lowercase")]
    fn canonical_glyph_guard_fires_on_a_lowercase_key() {
        assert_canonical_key_glyphs(&[Hint::key("ctrl-r", "reload")]);
    }

    #[test]
    #[should_panic(expected = "bracket")]
    fn canonical_glyph_guard_fires_on_a_bracketed_key() {
        // The retired `[y]` modal holdout: a bracketed key cell must trip the guard, so a
        // re-bracketing (keys whiten structurally, not with `[…]`) fails a unit test.
        assert_canonical_key_glyphs(&[Hint::key("[y]", "yes")]);
    }

    #[test]
    fn title_case_guard_passes_status_labels_and_fires_on_lowercase() {
        // The Title-case label sets (`Badge::label`, `Column::label`, info fields) pass; a
        // slipped all-lowercase label trips the guard.
        assert_title_case_labels(&["State", "Service", "Last Activity", "Total run time"]);
        assert!(std::panic::catch_unwind(|| assert_title_case_labels(&["errors"])).is_err());
    }

    #[test]
    fn gap_glues_around_bare_and_two_spaces_between_keys() {
        let key = Hint::key("s", "start");
        let note = Hint::note("!", "orphan");
        let bare = Hint::bare("prose");
        assert_eq!(gap(&key, &Hint::key("x", "stop")), 2);
        assert_eq!(gap(&key, &note), 2);
        assert_eq!(gap(&bare, &key), 0);
        assert_eq!(gap(&key, &bare), 0);
        // The footer's state segment glues on **both** sides — it sits inside the prefix's
        // own ` · ` connectors, so no two-space separator may be injected around it.
        let state = Hint::state(Badge::Busy, "▶ Busy 1m 47s");
        assert_eq!(gap(&bare, &state), 0);
        assert_eq!(gap(&state, &bare), 0);
        assert_eq!(gap(&state, &key), 0);
        assert_eq!(gap(&key, &state), 0);
    }

    #[test]
    fn fits_case_is_identity_single_row() {
        let hints = vec![Hint::key("o/Esc", "back"), Hint::key("q", "quit")];
        let rows = wrap_hints(&hints, 80);
        assert_eq!(rows, vec![hints]);
    }

    #[test]
    fn wraps_to_multiple_rows_without_splitting_a_hint() {
        let hints = vec![
            Hint::key("o/Esc", "back"),
            Hint::key("k/j", "scroll"),
            Hint::key("q", "quit"),
        ];
        // Narrow enough to force a break, but each `keys label` stays intact on its row.
        let rows = wrap_hints(&hints, 12);
        assert!(rows.len() > 1, "wraps: {rows:?}");
        let flat: Vec<&Hint> = rows.iter().flatten().collect();
        assert_eq!(flat.len(), 3, "no hint dropped or split: {rows:?}");
        // `q quit` survives as its own intact hint.
        assert!(
            rows.iter().flatten().any(|h| *h == Hint::key("q", "quit")),
            "q quit intact: {rows:?}"
        );
    }

    #[test]
    fn a_glued_bare_never_splits_from_its_neighbour() {
        // The real list-footer prefix — `Bare` + `State` + `Bare` — plus keys and a `Bare`
        // affordance: the whole three-piece prefix must stay one atom on the same row as the
        // first key, in order and with no injected separator, and the affordance must stay on
        // the same row as the last key.
        let prefix = Hint::bare("▸ 🔷 lunchbox::stäubchen-north · ");
        let state = Hint::state(Badge::Busy, "▶ Busy 1m 47s");
        let join = Hint::bare(" · ");
        let hints = vec![
            prefix.clone(),
            state.clone(),
            join.clone(),
            Hint::key("x", "stop"),
            Hint::key("r", "restart"),
            Hint::key("q", "quit"),
            Hint::bare(" · /dep (esc)"),
        ];
        let rows = wrap_hints(&hints, 20);
        assert!(rows.len() > 1, "wraps: {rows:?}");
        assert_eq!(rows[0][..4], [prefix, state, join, Hint::key("x", "stop")]);
        // Rendered, the prefix run reads back as one unbroken string — no two-space gap crept
        // in between the name, the state segment and the ` · ` join.
        assert!(
            render_text(&rows[0]).starts_with("▸ 🔷 lunchbox::stäubchen-north · ▶ Busy 1m 47s · x"),
            "the prefix run is one atom: {:?}",
            render_text(&rows[0])
        );
        let last = rows.last().expect("≥1 row");
        assert_eq!(
            *last.last().expect("row nonempty"),
            Hint::bare(" · /dep (esc)")
        );
    }

    #[test]
    fn a_glued_bare_prefix_hugs_the_first_key() {
        // The simpler two-`Bare` shape (the log/tree footers): prefix welded to the first key,
        // affordance to the last.
        let hints = vec![
            Hint::bare("▸ svc · Idle · "),
            Hint::key("x", "stop"),
            Hint::key("r", "restart"),
            Hint::key("q", "quit"),
            Hint::bare(" · /dep (esc)"),
        ];
        let rows = wrap_hints(&hints, 20);
        assert!(rows.len() > 1, "wraps: {rows:?}");
        // The prefix Bare is glued to the first key on the first row.
        assert_eq!(rows[0][0], Hint::bare("▸ svc · Idle · "));
        assert_eq!(rows[0][1], Hint::key("x", "stop"));
        // The affordance Bare is glued to the last key on the last row.
        let last = rows.last().expect("≥1 row");
        assert_eq!(
            *last.last().expect("row nonempty"),
            Hint::bare(" · /dep (esc)")
        );
    }

    #[test]
    fn a_single_bare_stays_one_row() {
        // The filter prompt / flash footer is a lone `Bare` — never split, even when it
        // overflows.
        let hints = vec![Hint::bare("/ filter: a_needle_being_typed")];
        assert_eq!(wrap_hints(&hints, 8).len(), 1);
    }
}
