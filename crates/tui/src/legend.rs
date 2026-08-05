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
//! from the hint beside it, so the wrap points match the old flat-string tokenisation —
//! the list footer's whole `icon name · ` prefix stays one wrap atom with the first key.
//!
//! So does the **column grid** ([`grid_rows`]): a footer whose builder marked its category
//! seams with [`Hint::Break`] lays each category down a short column instead of wrapping
//! greedily, so the seams stop moving with the terminal width. The flat wrap stays the
//! narrow and short-terminal fallback, and strips the markers first — the flat projection
//! of a marked-up footer is byte-for-byte the unmarked one.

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
    /// A zero-width category seam, emitted by a footer builder *between* two categories.
    /// It carries nothing — the grouping is positional — and paints nothing: [`grid_rows`]
    /// splits on it, [`wrap_hints`] and [`render_text`] strip it first.
    Break,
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
/// renders `field label` with a single joining space; a `Bare` is its raw text; a `Break`
/// is a marker and takes no columns.
pub(crate) fn hint_width(h: &Hint) -> usize {
    match h {
        Hint::Key { keys, label } => {
            UnicodeWidthStr::width(keys.as_str()) + 1 + UnicodeWidthStr::width(label.as_str())
        }
        Hint::Note { glyph, label } => {
            UnicodeWidthStr::width(glyph.as_str()) + 1 + UnicodeWidthStr::width(label.as_str())
        }
        Hint::Bare(s) => UnicodeWidthStr::width(s.as_str()),
        Hint::Break => 0,
    }
}

/// Whether a hint **glues** to its neighbour — a `Bare` carries its own connector spacing
/// inside the string, so it is never split from the hint beside it. A `Break` glues too:
/// the wrap strips it, and a marker that somehow survived must not inject a gap either.
fn glued(h: &Hint) -> bool {
    matches!(h, Hint::Bare(_) | Hint::Break)
}

/// The load-bearing separator between two adjacent `Key`/`Note` hints — and, in the column
/// grid, between the columns of one category that spilled past [`GRID_ROWS`].
const COLUMN_GAP: usize = 2;

/// The gap in spaces between two consecutive hints. A glued hint (a `Bare`) takes 0 on
/// either side; two `Key`/`Note` hints take the load-bearing two-space separator.
pub(crate) fn gap(prev: &Hint, next: &Hint) -> usize {
    if glued(prev) || glued(next) {
        0
    } else {
        COLUMN_GAP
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

/// A footer's hints without its category seams — what the flat projection works on.
fn strip_breaks(hints: &[Hint]) -> Vec<Hint> {
    hints
        .iter()
        .filter(|h| !matches!(h, Hint::Break))
        .cloned()
        .collect()
}

/// Wrap a footer's hints to rows of at most `width` display columns, breaking only
/// between two-space-gap hints so a `Key`/`Note` (or a glued `Bare` and the hint it hugs)
/// is never split. When the whole row already fits it is returned as one row (the
/// fits-case, identity). Otherwise glued runs pack as one atom, greedily filled two-space
/// separated, breaking before an atom that would overflow; a lone over-wide atom takes its
/// own row (the caller clips). Always returns ≥ 1 row. **Pure** — the sole footer-wrap
/// source of truth.
///
/// [`Hint::Break`] markers are stripped first, so a categorised footer's flat fallback is
/// byte-for-byte the uncategorised one's.
pub(crate) fn wrap_hints(hints: &[Hint], width: usize) -> Vec<Vec<Hint>> {
    let hints = &strip_breaks(hints)[..];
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

/// The tallest one category's column runs before it spills into a sibling column beside it.
const GRID_ROWS: usize = 3;

/// The gutter carrying a category seam — wide enough to read as a break without a rule or a
/// label, against the ordinary [`COLUMN_GAP`] inside a category that spilled.
const CATEGORY_GUTTER: usize = 4;

/// Lay a footer whose builder marked its category seams ([`Hint::Break`]) out as a **column
/// grid**: each category runs *down* a column of at most [`GRID_ROWS`], the columns sit side
/// by side. The grouping is spatial, so it costs no label — and the seams are identical at
/// every width the grid fits, rather than re-ragging on every resize.
///
/// `None` — the caller falls back to [`wrap_hints`] — when the footer carries no seam (the
/// info footer, a flash, the filter prompt), when the state gating left no category alive,
/// or when the grid does not fit `width`. There is no narrower shape to fall back to: the
/// minimum *is* one column per category.
///
/// Not grid cells: a leading `Bare` prefix and a trailing `Bare` affordance compose the
/// **header row** above the grid (the prefix's trailing ` · ` trimmed), and each
/// [`Hint::Note`] takes its own full-width row under it. Only the grid block is measured
/// against `width`, so a long service name can never flip the footer's shape.
///
/// Padding is baked in as whitespace `Bare`s — glued, so the shell's `hint_line` paints a
/// grid row like any other row and injects nothing. No trailing spacer is emitted.
pub(crate) fn grid_rows(hints: &[Hint], width: usize) -> Option<Vec<Vec<Hint>>> {
    if !hints.iter().any(|h| matches!(h, Hint::Break)) {
        return None;
    }
    // Lift the rows that are never cells. The notes go first, so a mid-list note (the poison
    // ✕ line) cannot hide the trailing affordance behind it.
    let notes: Vec<&Hint> = hints
        .iter()
        .filter(|h| matches!(h, Hint::Note { .. }))
        .collect();
    let mut cells: Vec<Hint> = hints
        .iter()
        .filter(|h| !matches!(h, Hint::Note { .. }))
        .cloned()
        .collect();
    let prefix = match cells.first() {
        Some(Hint::Bare(s)) => {
            let s = s.clone();
            cells.remove(0);
            Some(s)
        }
        _ => None,
    };
    let affordance = match cells.last() {
        Some(Hint::Bare(s)) => {
            let s = s.clone();
            cells.pop();
            Some(s)
        }
        _ => None,
    };
    // With a prefix the affordance rides beside it verbatim (it carries its own ` · `);
    // alone, the affordance *is* the header row and sheds that leading connector.
    let header = match (prefix, affordance) {
        (Some(prefix), affordance) => Some(format!(
            "{}{}",
            prefix.strip_suffix(" · ").unwrap_or(&prefix),
            affordance.unwrap_or_default()
        )),
        (None, Some(affordance)) => Some(
            affordance
                .strip_prefix(" · ")
                .unwrap_or(&affordance)
                .to_string(),
        ),
        (None, None) => None,
    };

    // A category with no live keys is simply a column that is not there.
    let categories: Vec<&[Hint]> = cells
        .split(|h| matches!(h, Hint::Break))
        .filter(|c| !c.is_empty())
        .collect();
    let rows = categories.iter().map(|c| c.len()).max()?.min(GRID_ROWS);
    // (gutter before this column, its cells) — a category past `rows` continues in a sibling
    // column at the ordinary gap rather than at the category gutter.
    let columns: Vec<(usize, &[Hint])> = categories
        .iter()
        .flat_map(|cat| cat.chunks(rows).enumerate())
        .enumerate()
        .map(|(col, (chunk, cells))| {
            let gutter = match (col, chunk) {
                (0, _) => 0,
                (_, 0) => CATEGORY_GUTTER,
                _ => COLUMN_GAP,
            };
            (gutter, cells)
        })
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .map(|(_, cells)| cells.iter().map(hint_width).max().unwrap_or(0))
        .collect();
    let total: usize = widths.iter().chain(columns.iter().map(|(g, _)| g)).sum();
    if total > width {
        return None;
    }

    let mut out: Vec<Vec<Hint>> = header.map(|h| vec![Hint::bare(h)]).into_iter().collect();
    for r in 0..rows {
        let mut row: Vec<Hint> = Vec::new();
        // The pad owed to the row so far — flushed as one spacer before the next cell, and
        // dropped at the end of the row, so a short column costs no trailing whitespace.
        let mut pad = 0usize;
        for (col, (gutter, cells)) in columns.iter().enumerate() {
            pad += gutter;
            match cells.get(r) {
                Some(cell) => {
                    if pad > 0 {
                        row.push(Hint::bare(" ".repeat(pad)));
                    }
                    pad = widths[col] - hint_width(cell);
                    row.push(cell.clone());
                }
                None => pad += widths[col],
            }
        }
        out.push(row);
    }
    out.extend(notes.into_iter().map(|n| vec![n.clone()]));
    Some(out)
}

/// Render a footer's hints to plain text — the styled `hint_line` output stripped of
/// styling (and, by construction, of brackets): `keys label` / `glyph label` joined by the
/// [`gap`] rule (two spaces between keys, glued around a `Bare`). Lets the pure footer
/// tests assert against a flat string with bracket-free needles, mirroring what the shell
/// paints. [`Hint::Break`] markers are stripped first, like [`wrap_hints`].
/// **Test-only** — the shell renders via `hint_line`, never this.
#[cfg(test)]
pub(crate) fn render_text(hints: &[Hint]) -> String {
    let hints = &strip_breaks(hints)[..];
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
            Hint::Break => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::keys::testkit::stock;
    use crate::model::{Badge, CardModel, DashboardModel, Pane, UiIntent};

    /// The **production** selected-service list footer (`layout::footer`'s service arm),
    /// built over the wide-glyph, namespace-qualified, non-ASCII name the other footer tests
    /// ship — `mutate` sets the state under test (the badge, the poison flag, a live filter).
    /// The grid fixtures are real footers, never hand-written hint vectors.
    fn list_footer(mutate: impl FnOnce(&mut DashboardModel)) -> Vec<Hint> {
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox::stäubchen-north",
                "Every 5m",
                false,
            )],
        );
        m.cards[0].badge = Badge::Idle;
        m.select_initial();
        mutate(&mut m);
        crate::layout::list_view(&m, m.started, stock()).footer
    }

    /// The production **group-header** footer: a two-member group, one member idle so every
    /// fan-out operator key is live, selected on its header row.
    fn group_footer() -> Vec<Hint> {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("lunchbox::stäubchen-north", "Every 5m", false),
                CardModel::seed("lunchbox::deploy", "Manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "lunchbox.conf".to_string();
            card.badge = Badge::Idle;
        }
        m.apply_intent(UiIntent::ViewToggle); // the grouped board
        m.select_initial(); // the group header
        m.apply_intent(UiIntent::ToggleCollapse); // expand it, so the toggle reads `collapse`
        m.apply_intent(UiIntent::SelectFirst); // back onto the header
        crate::layout::list_view(&m, m.started, stock()).footer
    }

    /// The production **no-selection** footer: a needle no service matches, so the list has
    /// no rows to select and the footer keeps only what needs none.
    fn no_selection_footer() -> Vec<Hint> {
        list_footer(|m| {
            m.apply_intent(UiIntent::FilterBegin);
            for c in "zzz".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            m.apply_intent(UiIntent::FilterConfirm);
        })
    }

    /// The rendered text of each grid row — what the shell paints, read back flat.
    fn grid_text(hints: &[Hint], width: usize) -> Vec<String> {
        grid_rows(hints, width)
            .expect("the footer grids at this width")
            .iter()
            .map(|row| render_text(row))
            .collect()
    }

    /// The screen column each cell of `row` starts at, keyed by its rendered text — the rails
    /// an operator scans down.
    fn cell_offsets(row: &[Hint]) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut at = 0usize;
        for hint in row {
            match hint {
                Hint::Bare(pad) => at += UnicodeWidthStr::width(pad.as_str()),
                _ => {
                    out.push((render_text(std::slice::from_ref(hint)), at));
                    at += hint_width(hint);
                }
            }
        }
        out
    }

    #[test]
    fn key_width_is_brackets_free() {
        // `keys label` with a single joining space, no bracket columns reserved.
        assert_eq!(hint_width(&Hint::key("q", "quit")), 1 + 1 + 4);
        assert_eq!(hint_width(&Hint::key("Ctrl+R", "reload")), 6 + 1 + 6);
        assert_eq!(hint_width(&Hint::note("!", "orphan")), 1 + 1 + 6);
        assert_eq!(hint_width(&Hint::bare("no changes…")), 11);
        // A `Bare` measures its raw text in **display columns**, so the wrap math sees the
        // list footer's card icon at its real width (🔷 is 2 columns, not 1 char).
        assert_eq!(hint_width(&Hint::bare("🔷 svc · ")), 9);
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
        // A `Bare` glues on **both** sides — the list footer's prefix carries its own ` · `
        // connector, so no two-space separator may be injected around it.
        assert_eq!(gap(&bare, &Hint::bare(" · ")), 0);
        assert_eq!(gap(&note, &bare), 0);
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
    fn a_glued_bare_prefix_hugs_the_first_key() {
        // The two-`Bare` shape every footer shares — the list arm's real prefix (a wide-glyph
        // icon and a non-ASCII, namespace-qualified name), keys, and the `(esc)` affordance:
        // the prefix must stay one atom on the same row as the first key, in order and with no
        // injected separator, and the affordance welded to the last key.
        let prefix = Hint::bare("🔷 lunchbox::stäubchen-north · ");
        let hints = vec![
            prefix.clone(),
            Hint::key("x", "stop"),
            Hint::key("r", "restart"),
            Hint::key("q", "quit"),
            Hint::bare(" · /dep (esc)"),
        ];
        let rows = wrap_hints(&hints, 20);
        assert!(rows.len() > 1, "wraps: {rows:?}");
        assert_eq!(rows[0][..2], [prefix, Hint::key("x", "stop")]);
        // Rendered, the prefix run reads back as one unbroken string — no two-space gap crept
        // in between the name's ` · ` connector and the key it hugs.
        assert!(
            render_text(&rows[0]).starts_with("🔷 lunchbox::stäubchen-north · x stop"),
            "the prefix run is one atom: {:?}",
            render_text(&rows[0])
        );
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

    #[test]
    fn break_is_invisible_to_the_flat_projection() {
        // The seam markers cost the flat fallback nothing: at every width, over the marked-up
        // footers that actually ship (a live filter's affordance, the poison note), the wrap
        // and the render are what they would be with no markers at all.
        for footer in [
            list_footer(|_| {}),
            list_footer(|m| {
                m.cards[0].badge = Badge::Crashed;
                m.cards[0].poisoned = true;
            }),
            list_footer(|m| {
                m.apply_intent(UiIntent::FilterBegin);
                for c in "dép".chars() {
                    m.apply_intent(UiIntent::FilterPush(c));
                }
                m.apply_intent(UiIntent::FilterConfirm);
            }),
            group_footer(),
            crate::treeview::split_footer(Pane::Log, true, true, stock()),
        ] {
            assert!(
                footer.iter().any(|h| matches!(h, Hint::Break)),
                "the fixture is marked up: {footer:?}"
            );
            let unmarked: Vec<Hint> = strip_breaks(&footer);
            for width in [20, 40, 58, 80, 200] {
                assert_eq!(
                    wrap_hints(&footer, width),
                    wrap_hints(&unmarked, width),
                    "the flat wrap at {width} ignores the seams: {footer:?}"
                );
            }
            assert_eq!(render_text(&footer), render_text(&unmarked));
        }
        assert_eq!(hint_width(&Hint::Break), 0, "a seam takes no columns");
    }

    #[test]
    fn grid_rows_lays_the_categories_down_columns() {
        // The card's target shape, byte for byte: the selection prefix alone on the header row
        // (its trailing ` · ` trimmed), then act · inspect · move · daemon down four columns.
        assert_eq!(
            grid_text(&list_footer(|_| {}), 80),
            [
                "🔹 lunchbox::stäubchen-north",
                "x stop       o output      g/G first/last    Ctrl+R reload",
                "t trigger    i info        v grouped         ? help",
                "r restart    Enter peek    / find            q quit",
            ]
        );
        // No row pays for a trailing spacer.
        for row in grid_text(&list_footer(|_| {}), 80) {
            assert_eq!(row, row.trim_end(), "no trailing whitespace: {row:?}");
        }
    }

    #[test]
    fn the_grid_is_byte_identical_at_every_width_it_fits() {
        // Resizing moves nothing: the gutters are constants, so the same grid renders at its
        // minimum width and at 160. One column narrower than the minimum there is no grid at
        // all — the caller falls back to the flat wrap.
        let footer = list_footer(|_| {});
        let at_58 = grid_rows(&footer, 58).expect("the service grid measures 58 columns");
        for width in [80, 100, 120, 160] {
            assert_eq!(
                grid_rows(&footer, width).as_ref(),
                Some(&at_58),
                "the grid is width-stable at {width}"
            );
        }
        assert_eq!(
            grid_rows(&footer, 57),
            None,
            "below its minimum there is no grid"
        );
    }

    #[test]
    fn an_all_gated_category_contributes_no_column() {
        // A `Starting` card has no `s`/`x`/`t`/`r` at all, so the actions category is empty —
        // and an empty category is a column that is not there, not a blank one: the inspect
        // column opens the row at offset 0.
        let starting = list_footer(|m| m.cards[0].badge = Badge::Starting);
        assert_eq!(
            grid_text(&starting, 80),
            [
                "🔷 lunchbox::stäubchen-north",
                "o output      g/G first/last    Ctrl+R reload",
                "i info        v grouped         ? help",
                "Enter peek    / find            q quit",
            ]
        );
        // The group arm has no inspect category and the no-selection arm no actions category;
        // neither leaves a hole where it would have been.
        assert_eq!(
            grid_text(&group_footer(), 80),
            [
                "📜 lunchbox.conf · 2 services",
                "x stop       Enter/h collapse  g/G first/last    Ctrl+R reload",
                "t trigger    H/L fold all      / find            ? help",
                "r restart    v flat                              q quit",
            ]
        );
        assert_eq!(
            grid_text(&no_selection_footer(), 80),
            [
                "/zzz (esc)",
                "o output    g/G first/last    Ctrl+R reload",
                "i info      / find            ? help",
                "                              q quit",
            ]
        );
    }

    #[test]
    fn a_short_category_leaves_one_blank_cell_and_holds_the_rails() {
        // A stopped card's actions column is two tall, so the grid's third row opens on a blank
        // cell — the column width plus the category gutter — and every other column's rail is
        // exactly where rows 1–2 put it.
        let stopped = list_footer(|m| m.cards[0].badge = Badge::Stopped);
        let rows = grid_rows(&stopped, 80).expect("the stopped grid fits 80");
        let grid = &rows[1..]; // past the header row
        assert_eq!(
            grid.iter().map(|r| render_text(r)).collect::<Vec<_>>(),
            [
                "s start      o output      g/G first/last    Ctrl+R reload",
                "r restart    i info        v grouped         ? help",
                "             Enter peek    / find            q quit",
            ]
        );
        // `r restart` is the widest actions cell (9), so the blank leading cell measures 9 + the
        // 4-column category gutter.
        let blank = match &grid[2][0] {
            Hint::Bare(pad) => pad.clone(),
            other => panic!("the short column leads with a spacer, got {other:?}"),
        };
        assert_eq!(blank, " ".repeat(9 + CATEGORY_GUTTER));
        // Every column keeps one rail across all three rows.
        let rails: Vec<Vec<usize>> = grid
            .iter()
            .map(|r| cell_offsets(r).into_iter().map(|(_, at)| at).collect())
            .collect();
        assert_eq!(rails[0], rails[1], "rows 1 and 2 share their rails");
        assert_eq!(
            rails[2],
            rails[0][1..],
            "the short row keeps the remaining rails: {rails:?}"
        );
    }

    #[test]
    fn a_note_takes_a_full_width_row_under_the_grid() {
        // The poison `✕` line is 50 columns of prose — it would blow any column it landed in,
        // so it is never a cell: it takes its own full-width row under the grid, and the grid
        // above it is the one the same footer draws with the note removed (parity, not a
        // hand-written expectation).
        let poisoned = list_footer(|m| {
            m.cards[0].badge = Badge::Crashed;
            m.cards[0].poisoned = true;
        });
        let rows = grid_rows(&poisoned, 80).expect("the poisoned grid fits 80");
        let note: Vec<Hint> = poisoned
            .iter()
            .filter(|h| matches!(h, Hint::Note { .. }))
            .cloned()
            .collect();
        assert_eq!(note.len(), 1, "the fixture is poisoned: {poisoned:?}");
        assert_eq!(rows.last(), Some(&note), "the note owns the last row");
        let without: Vec<Hint> = poisoned
            .iter()
            .filter(|h| !matches!(h, Hint::Note { .. }))
            .cloned()
            .collect();
        assert_eq!(
            &rows[..rows.len() - 1],
            &grid_rows(&without, 80).expect("the note-free grid fits 80")[..],
            "the note disturbs no grid row"
        );
    }

    #[test]
    fn the_filter_affordance_rides_the_header_row() {
        // An active filter's ` · /needle (esc)` is a `Bare`, so it joins the prefix on the
        // header row — and nothing below it moves.
        let filtered = list_footer(|m| {
            m.apply_intent(UiIntent::FilterBegin);
            // A needle that *matches* — an unmatched one leaves nothing selected, which is the
            // no-selection arm rather than this one.
            for c in "stäub".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            m.apply_intent(UiIntent::FilterConfirm);
        });
        let rows = grid_rows(&filtered, 80).expect("the filtered grid fits 80");
        assert_eq!(
            render_text(&rows[0]),
            "🔹 lunchbox::stäubchen-north · /stäub (esc)"
        );
        let plain = grid_rows(&list_footer(|_| {}), 80).expect("the plain grid fits 80");
        assert_eq!(
            rows[1..],
            plain[1..],
            "only the header row carries the filter"
        );
    }

    #[test]
    fn grid_rows_is_none_without_a_seam() {
        // The footers that carry no category: the info view's three globals, a flash, and the
        // filter-typing prompt. Each renders exactly as it does today, through the flat wrap.
        let info = crate::infoview::info_view(
            &{
                let mut m = DashboardModel::seed(
                    "lunchbox.conf",
                    Instant::now(),
                    vec![CardModel::seed(
                        "lunchbox::stäubchen-north",
                        "Every 5m",
                        false,
                    )],
                );
                m.select_initial();
                m.apply_intent(UiIntent::InfoToggle);
                m
            },
            Instant::now(),
            stock(),
        )
        .expect("the info view opens")
        .footer;
        for footer in [
            info,
            vec![Hint::bare("Config reloaded - no changes")],
            list_footer(|m| {
                m.apply_intent(UiIntent::FilterBegin);
                for c in "dép".chars() {
                    m.apply_intent(UiIntent::FilterPush(c));
                }
            }),
        ] {
            for width in [16, 80, 200] {
                assert_eq!(
                    grid_rows(&footer, width),
                    None,
                    "an uncategorised footer never grids: {footer:?}"
                );
            }
        }
    }

    #[test]
    fn a_long_category_spills_at_the_two_space_gap() {
        // The run view's nav category is five hints, one more than a column holds, so it
        // continues in a sibling column at the ordinary 2-space gap — the 4-space gutter is
        // reserved for the seam to the *next* category.
        let split = crate::treeview::split_footer(Pane::Log, false, false, stock());
        assert_eq!(
            grid_text(&split, 80),
            [
                "k/j or ↑↓ scroll  g/G top/bot    Tab switch    o/Esc back",
                "Ctrl+U/D ½page    f follow ○     z zoom        ? help",
                "PgUp/PgDn page                   s scope       q quit",
            ]
        );
        // Read the two gaps off the widest row rather than the strings: `k/j or ↑↓ scroll` (16,
        // its column's widest) is followed by the intra-category gap, `g/G top/bot` (11, its
        // column's widest) by the category seam.
        let rows = grid_rows(&split, 80).expect("the log-focus grid fits 80");
        let offsets = cell_offsets(&rows[0]);
        assert_eq!(offsets[1].1 - (offsets[0].1 + 16), COLUMN_GAP);
        assert_eq!(offsets[2].1 - (offsets[1].1 + 11), CATEGORY_GUTTER);
        // The tree pane's nav category spills the same way, and a zoomed pane's `maximized`
        // tag is the header row (no prefix precedes it, so its ` · ` connector goes).
        assert_eq!(
            grid_text(
                &crate::treeview::split_footer(Pane::Tree, false, true, stock()),
                80
            ),
            [
                "maximized",
                "j/k move             g/G top/frontier    Tab switch    o/Esc back",
                "Enter toggle         f follow ○          z split       ? help",
                "h/l collapse/expand                      s scope       q quit",
            ]
        );
    }

    #[test]
    fn the_grid_drops_no_hint_on_any_arm() {
        // Grid ↔ flat parity, over every arm and every state that reaches a footer: the cells
        // the grid paints are exactly the hints the flat wrap paints, same multiset, no cell
        // invented and none lost to a gated-off category or a spilled column.
        let mut footers = vec![
            group_footer(),
            no_selection_footer(),
            list_footer(|m| {
                m.cards[0].badge = Badge::Crashed;
                m.cards[0].poisoned = true;
            }),
        ];
        for badge in [
            Badge::Idle,
            Badge::Busy,
            Badge::Starting,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
            Badge::Queued,
        ] {
            footers.push(list_footer(move |m| m.cards[0].badge = badge));
        }
        for focus in [Pane::Tree, Pane::Log] {
            for maximized in [false, true] {
                footers.push(crate::treeview::split_footer(
                    focus,
                    false,
                    maximized,
                    stock(),
                ));
            }
        }
        for footer in footers {
            let rows = grid_rows(&footer, 200).expect("every arm grids at 200 columns");
            let mut painted: Vec<&Hint> = rows
                .iter()
                .flatten()
                .filter(|h| !matches!(h, Hint::Bare(_)))
                .collect();
            let mut flat: Vec<&Hint> = footer
                .iter()
                .filter(|h| !matches!(h, Hint::Bare(_) | Hint::Break))
                .collect();
            painted.sort_by_key(|h| render_text(std::slice::from_ref(h)));
            flat.sort_by_key(|h| render_text(std::slice::from_ref(h)));
            assert_eq!(painted, flat, "the grid drops no hint: {footer:?}");
        }
    }
}
