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
//! drain/filter/flash message, or the list footer's affordance) is **glued** to its
//! neighbour: it carries its own connector spacing inside the string and is never split
//! from the hint beside it, so the wrap points match the old flat-string tokenisation —
//! the list footer's whole ` · /needle (esc)` affordance stays one wrap atom with the last
//! key.
//!
//! So does the **column grid** ([`grid_rows`]): a footer whose builder marked its category
//! seams with [`Hint::Break`] lays each category down a short column instead of wrapping
//! greedily. The grid is a *ladder* — the widest (shortest) shape that fits the terminal, so
//! the seams hold still **within a width band** and step to a shorter, wider shape at each
//! band edge. [`GRID_ROWS`] is the ceiling: a terminal too narrow for even that rung hides
//! the hotkeys ([`hidden_rows`]) rather than reflowing to a fourth row. The flat wrap stays
//! the fallback for a footer that carries no seam, and strips the markers first — the flat
//! projection of a marked-up footer is byte-for-byte the unmarked one.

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
        /// Whether the key is pressable **right now**. A state-gated key the selection
        /// cannot take is still composed — the cell holds its slot, so the footer's shape is
        /// a constant of the arm rather than of the badge — and only the *weight* the shell
        /// paints it at tracks the gate (`shell::hint_line`). An **unbound** action is a
        /// different thing entirely: it has no glyph to print, so it yields no `Hint` at all
        /// (`keys::Keys::hint_gated`).
        live: bool,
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
    /// affordance. Never whitened, and **glued** to its neighbour (no wrap break;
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
            live: true,
        }
    }

    /// The same cell for a key the selection **cannot take right now** — composed and
    /// measured exactly like a live one, painted muted (see [`Hint::Key::live`]).
    pub(crate) fn dim_key(keys: impl Into<String>, label: impl Into<String>) -> Self {
        Hint::Key {
            keys: keys.into(),
            label: label.into(),
            live: false,
        }
    }

    /// A non-key legend row aligned in the key column (the 🪦 orphan marker).
    pub(crate) fn note(glyph: impl Into<String>, label: impl Into<String>) -> Self {
        Hint::Note {
            glyph: glyph.into(),
            label: label.into(),
        }
    }

    /// A free-prose, glued hint (dynamic drain/filter/flash text or a list affordance).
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
/// source for the five Title-case label sets (`Badge::label`, `Column::label`,
/// `QueueColumn::label`, the info-view field labels, and the host-load strip's
/// `layout::LOAD_CPU_LABEL`/`LOAD_MEM_LABEL`/`LOAD_NET_LABEL`), so a new Title-case label set
/// has an obvious guard to copy.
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
        // A dim cell measures like any other — that is what holds the slot still.
        Hint::Key { keys, label, .. } => {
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
    // so a `Bare` affordance stays welded to the last key. Gluing is two-sided — a leading
    // `Bare` would weld to the first key — but no footer supplies that side any more.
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

/// The **tallest** rung of the grid ladder: the most rows of hotkeys a footer ever paints,
/// and so the tallest one category's column runs before it spills into a sibling column
/// beside it. It is also a hard limit — a terminal too narrow for this rung does not reflow
/// to a fourth row, it hides the hotkeys ([`hidden_rows`]).
const GRID_ROWS: usize = 3;

/// The gutter carrying a category seam — wide enough to read as a break without a rule or a
/// label, against the ordinary [`COLUMN_GAP`] inside a category that spilled.
const CATEGORY_GUTTER: usize = 4;

/// The label of the help hint, shared by the four categorised footer builders
/// (`layout::footer`'s three arms and `treeview::split_footer`) and by [`hidden_rows`], which
/// matches a cell against it to find the one key it keeps. One constant so the match cannot
/// drift from what the builders emit.
pub(crate) const HELP_LABEL: &str = "help";

/// A categorised footer split into the parts that are never grid cells and the cells that
/// are — the single decomposition [`grid_rows`] and [`hidden_rows`] share, so the hide branch
/// cannot compose a different header or lose a note.
struct FooterParts {
    /// The header row: the trailing `Bare` affordance alone, its leading ` · ` connector
    /// shed. No categorised footer opens with a `Bare`, so nothing precedes it.
    header: Option<String>,
    /// The [`Hint::Note`] rows, in source order.
    notes: Vec<Hint>,
    /// The remaining hints — notes and the trailing affordance removed, the
    /// [`Hint::Break`] seams retained.
    cells: Vec<Hint>,
}

/// Split a footer into its non-cell parts and its cells. `None` for an uncategorised footer
/// (no [`Hint::Break`]: the info footer, a flash, the filter prompt) — the single gate both
/// entry points share.
fn decompose(hints: &[Hint]) -> Option<FooterParts> {
    if !hints.iter().any(|h| matches!(h, Hint::Break)) {
        return None;
    }
    // Lift the rows that are never cells. The notes go first, so a mid-list note (the poison
    // ✕ line) cannot hide the trailing affordance behind it.
    let notes: Vec<Hint> = hints
        .iter()
        .filter(|h| matches!(h, Hint::Note { .. }))
        .cloned()
        .collect();
    let mut cells: Vec<Hint> = hints
        .iter()
        .filter(|h| !matches!(h, Hint::Note { .. }))
        .cloned()
        .collect();
    // The affordance *is* the header row — nothing precedes it (no categorised footer opens
    // with a `Bare`, pinned by `no_categorised_footer_opens_with_a_bare`) — so it sheds the
    // leading ` · ` connector it carries for the wrap.
    let header = match cells.last() {
        Some(Hint::Bare(s)) => {
            let header = s.strip_prefix(" · ").unwrap_or(s).to_string();
            cells.pop();
            Some(header)
        }
        _ => None,
    };
    Some(FooterParts {
        header,
        notes,
        cells,
    })
}

/// The categories of a decomposed footer: the cells split on their seams, a category with no
/// cells at all simply a column that is not there. A *dim* cell is still a cell — only a
/// shed footer ([`shed_dim`]) or an arm that composes no such category leaves the column out.
/// Free rather than an inherent fn so the caller can move the other [`FooterParts`] fields
/// out while this still borrows `cells`.
fn categories_of(cells: &[Hint]) -> Vec<&[Hint]> {
    cells
        .split(|h| matches!(h, Hint::Break))
        .filter(|c| !c.is_empty())
        .collect()
}

/// One rung of the ladder: the grid block laid out at an explicit `rows` count — the painted
/// rows (padding baked in as whitespace `Bare`s, no trailing spacer) and the block's total
/// rendered width. Measured against nothing; the caller decides whether that width fits.
fn grid_shape(categories: &[&[Hint]], rows: usize) -> (Vec<Vec<Hint>>, usize) {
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

    let mut out: Vec<Vec<Hint>> = Vec::with_capacity(rows);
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
    (out, total)
}

/// Lay a footer whose builder marked its category seams ([`Hint::Break`]) out as a **column
/// grid**: each category runs *down* a column, the columns sit side by side. The grouping is
/// spatial, so it costs no label.
///
/// The shape is a **ladder**: the fewest rows in `1..=natural` whose measured block fits
/// `width`, where `natural` is the tallest category capped at [`GRID_ROWS`]. So a wide
/// terminal collapses the legend onto fewer, wider rows and gives the body back the rest,
/// while within a width band nothing moves at all — the gutters are constants, only the rung
/// changes, and it changes only at a band edge.
///
/// `None` — the caller falls back to [`shed_dim`], then to [`hidden_rows`], then to
/// [`wrap_hints`] — when the footer carries no seam (the info footer, a flash, the filter
/// prompt), when it has no cells at all, or when even the `natural` rung overflows `width`.
/// There is no taller shape to fall back to: [`GRID_ROWS`] is the ceiling.
///
/// Not grid cells: a trailing `Bare` affordance is the **header row** above the grid (its
/// leading ` · ` shed), and each [`Hint::Note`] takes its own full-width row under it. Only
/// the grid block is measured against `width`, so a long filter needle riding that
/// affordance can never flip the footer's shape.
///
/// Padding is baked in as whitespace `Bare`s — glued, so the shell's `hint_line` paints a
/// grid row like any other row and injects nothing. No trailing spacer is emitted.
pub(crate) fn grid_rows(hints: &[Hint], width: usize) -> Option<Vec<Vec<Hint>>> {
    let FooterParts {
        header,
        notes,
        cells,
    } = decompose(hints)?;
    let categories = categories_of(&cells);
    let natural = categories.iter().map(|c| c.len()).max()?.min(GRID_ROWS);
    // Walk up from the shortest rung and take the first that fits. The measure is monotone on
    // every footer that ships (a taller rung is never wider), so this is also the *fewest*
    // rows that fit — but taking the first fit rather than trusting monotonicity means a
    // future chunking edge case cannot pick a wrong rung.
    for rows in 1..=natural {
        let (block, total) = grid_shape(&categories, rows);
        if total <= width {
            let mut out: Vec<Vec<Hint>> = header.map(|h| vec![Hint::bare(h)]).into_iter().collect();
            out.extend(block);
            out.extend(notes.into_iter().map(|n| vec![n]));
            return Some(out);
        }
    }
    None
}

/// The categorised footer with its hotkeys **hidden**: the shape a terminal too narrow for
/// even the [`GRID_ROWS`] rung — or too short for any rung — paints instead of reflowing to a
/// fourth row or truncating a flat wrap mid-legend. Three things survive, in painted order:
/// the header row (a confirmed filter still shows its needle), then one row per
/// [`Hint::Note`] in source order (the poisoned card's ✕
/// recovery line), then one row holding the help hint alone — so the way *into* the hotkeys
/// is never lost, at the effective keymap's own glyph.
///
/// `None` for an uncategorised footer, the same gate [`grid_rows`] uses. Takes no `width`:
/// nothing here is measured, the terminal clips. May be empty, when a footer has no header,
/// no note and no help hint (only reachable with the help action unbound).
pub(crate) fn hidden_rows(hints: &[Hint]) -> Option<Vec<Vec<Hint>>> {
    let FooterParts {
        header,
        notes,
        cells,
    } = decompose(hints)?;
    let mut out: Vec<Vec<Hint>> = header.map(|h| vec![Hint::bare(h)]).into_iter().collect();
    out.extend(notes.into_iter().map(|n| vec![n]));
    // Searched among the cells, so a `Bare` affordance carrying the word can never masquerade
    // as the key.
    out.extend(
        cells
            .into_iter()
            .find(|h| matches!(h, Hint::Key { label, .. } if label == HELP_LABEL))
            .map(|help| vec![help]),
    );
    Some(out)
}

/// The footer with its **unavailable** key cells dropped — the rung between the full grid
/// and the hide (`shell::footer_rows`). A terminal too narrow for the whole block sheds the
/// cells that cannot be pressed *before* it hides the ones that can, so a narrow terminal
/// keeps exactly the footer it has always had (the shed cell set is the old build-time
/// gate's) rather than losing every hotkey to the ceiling.
///
/// Everything that is not a state-gated key is untouched — a `Note`, a `Bare` and the seam
/// markers all survive — so a category shed empty is dropped by [`categories_of`] exactly as
/// an all-gated one was before.
pub(crate) fn shed_dim(hints: &[Hint]) -> Vec<Hint> {
    hints
        .iter()
        .filter(|h| !matches!(h, Hint::Key { live: false, .. }))
        .cloned()
        .collect()
}

/// The footer a live flash composes: the notice's whole line as one [`Hint::bare`], which
/// replaces the view's contextual footer for its [`FLASH_TIMEOUT`] window. The **one**
/// composer the list, run and info views all call, so "a flash owns the footer" cannot read
/// differently on one of them (`docs/tui-style.md` §7). A `Bare` never whitens, and a footer
/// with no seam wraps flat through [`wrap_hints`], so a long line wraps rather than clips.
///
/// [`FLASH_TIMEOUT`]: crate::model::FLASH_TIMEOUT
pub(crate) fn flash_footer(message: &str) -> Vec<Hint> {
    vec![Hint::bare(message)]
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
            Hint::Key { keys, label, .. } => {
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

    /// The production **filtered-service** footer: a needle that matches, so the selection
    /// survives and the ` · /needle (esc)` affordance rides the header row.
    fn filtered_footer() -> Vec<Hint> {
        list_footer(|m| {
            m.apply_intent(UiIntent::FilterBegin);
            for c in "stäub".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            m.apply_intent(UiIntent::FilterConfirm);
        })
    }

    /// The production **poisoned-`Crashed`** footer: neither `s` nor `r` is live, and the ✕
    /// recovery note rides its own full-width row.
    fn poisoned_footer() -> Vec<Hint> {
        list_footer(|m| {
            m.cards[0].badge = Badge::Crashed;
            m.cards[0].poisoned = true;
        })
    }

    /// The production **queue-lane** footer: a service on a lane, so the board grows its
    /// `Queues` section, with the cursor stepped onto the lane row (`G` — the lane rows are
    /// the last thing on the board).
    fn queue_footer() -> Vec<Hint> {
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
        m.cards[0].queue = "ops::gpu".to_string();
        m.cards[0].queue_parallelism = Some(3);
        m.select_initial();
        m.apply_intent(UiIntent::SelectLast);
        crate::layout::list_view(&m, m.started, stock()).footer
    }

    /// The service arm's band edges — **one** set for every badge but `Stopping`, which is
    /// the whole point of the fixed four-cell actions category: the cells and their widths no
    /// longer move with the state, so neither do the rungs. Named so the equality is visible
    /// in [`bands`] rather than buried in eight repeated literals; asserted directly by
    /// `every_badge_shares_one_service_band`.
    const SERVICE_BAND: [usize; 3] = [77, 105, 168];

    /// Every arm that reaches a categorised footer, with its measured **band edges**: the
    /// widths at which the 3-, 2- and 1-row rung first fits. One table, so a label change
    /// re-baselines every rung test in one edit — and so a drifting label fails loudly rather
    /// than silently re-shaping a footer.
    fn bands() -> Vec<(String, Vec<Hint>, [usize; 3])> {
        let mut arms = vec![
            (
                "service idle".to_string(),
                list_footer(|_| {}),
                SERVICE_BAND,
            ),
            (
                "service filtered".to_string(),
                filtered_footer(),
                SERVICE_BAND,
            ),
            (
                "service poisoned".to_string(),
                poisoned_footer(),
                SERVICE_BAND,
            ),
            ("group header".to_string(), group_footer(), [73, 99, 165]),
            ("queue row".to_string(), queue_footer(), [51, 61, 97]),
            (
                "no selection".to_string(),
                no_selection_footer(),
                [43, 59, 85],
            ),
        ];
        for (badge, edges) in [
            (Badge::Idle, SERVICE_BAND),
            (Badge::Busy, SERVICE_BAND),
            (Badge::Queued, SERVICE_BAND),
            (Badge::Checking, SERVICE_BAND),
            (Badge::Stopped, SERVICE_BAND),
            (Badge::Crashed, SERVICE_BAND),
            // The one residual jump: `x force-stop` is 12 columns against `x stop`'s 6, so a
            // wedged card's actions column widens by 3 and every rung with it.
            (Badge::Stopping, [80, 110, 174]),
            (Badge::Starting, SERVICE_BAND),
        ] {
            arms.push((
                format!("service {badge:?}"),
                list_footer(move |m| m.cards[0].badge = badge),
                edges,
            ));
        }
        for focus in [Pane::Tree, Pane::Log] {
            // The tree's nav cells are wider (`h/l collapse/expand`) and its frame category
            // carries the longer `s node output`, so every rung needs more columns than the
            // log's.
            let edges = if focus == Pane::Tree {
                [68, 84, 129]
            } else {
                [55, 78, 124]
            };
            arms.push((
                format!("run {focus:?}"),
                crate::treeview::split_footer(focus, false, None, stock()),
                edges,
            ));
        }
        arms
    }

    /// The rows of `footer` at `width` that carry a hotkey — the ladder's rung, read past the
    /// header and note rows so neither can be mistaken for one.
    fn rung(footer: &[Hint], width: usize) -> Option<usize> {
        grid_rows(footer, width).map(|rows| {
            rows.iter()
                .filter(|row| row.iter().any(|h| matches!(h, Hint::Key { .. })))
                .count()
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
        // A `Bare` glues on **both** sides — the list footer's affordance carries its own
        // ` · ` connector, so no two-space separator may be injected around it.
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
    fn a_glued_bare_hugs_the_key_beside_it() {
        // Gluing is a `Hint::Bare` contract, not a footer one — `wrap_hints` is shared with the
        // run/help/info footers — so it is asserted on both sides over an adversarial atom: a
        // leading `Bare` carrying a wide-glyph icon and a non-ASCII, namespace-qualified name
        // stays one atom on the same row as the key after it, in order and with no injected
        // separator, and a trailing one (the `(esc)` affordance, the only side any footer
        // still supplies) stays welded to the key before it.
        let leading = Hint::bare("🔷 lunchbox::stäubchen-north · ");
        let hints = vec![
            leading.clone(),
            Hint::key("x", "stop"),
            Hint::key("r", "restart"),
            Hint::key("q", "quit"),
            Hint::bare(" · /dep (esc)"),
        ];
        let rows = wrap_hints(&hints, 20);
        assert!(rows.len() > 1, "wraps: {rows:?}");
        assert_eq!(rows[0][..2], [leading, Hint::key("x", "stop")]);
        // Rendered, the leading run reads back as one unbroken string — no two-space gap crept
        // in between the atom's ` · ` connector and the key it hugs.
        assert!(
            render_text(&rows[0]).starts_with("🔷 lunchbox::stäubchen-north · x stop"),
            "the leading run is one atom: {:?}",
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
            crate::treeview::split_footer(Pane::Log, true, None, stock()),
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
        // The card's target shape, byte for byte: no header row at all — act · inspect ·
        // move · daemon down four columns, and nothing else. Two categories are four cells
        // against a rung of three, so each spills its fourth — `r restart`, `/ find` — into a
        // sibling column at the ordinary 2-space gap.
        assert_eq!(
            grid_text(&list_footer(|_| {}), 80),
            [
                "s start    r restart    o output      g/G first/last  / find    Ctrl+R reload",
                "x stop     + widen      i info        v grouped                 ? help",
                "t run now  - narrow     Enter peek    b busy ○                  q quit",
            ]
        );
        // A middling terminal takes the two-row rung: the same categories, still read *down*
        // then right, now spilling into a sibling column apiece.
        assert_eq!(
            grid_text(&list_footer(|_| {}), 105),
            [
                "s start  t run now  + widen     o output  Enter peek    g/G first/last  b busy ○    Ctrl+R reload  q quit",
                "x stop   r restart  - narrow    i info                  v grouped       / find      ? help",
            ]
        );
        // A wide one collapses the whole legend onto a single line: one row of chrome where
        // today's fixed shape spends four.
        assert_eq!(
            grid_text(&list_footer(|_| {}), 168),
            [
                "s start  x stop  t run now  r restart  + widen  - narrow    o output  i info  Enter peek    g/G first/last  v grouped  b busy ○  / find    Ctrl+R reload  ? help  q quit",
            ]
        );
        // No row pays for a trailing spacer, on any rung.
        for width in [80, 105, 168] {
            for row in grid_text(&list_footer(|_| {}), width) {
                assert_eq!(row, row.trim_end(), "no trailing whitespace: {row:?}");
            }
        }
    }

    #[test]
    fn the_grid_is_byte_identical_within_a_band_and_steps_at_its_edges() {
        // Resizing moves nothing *within a band*: the gutters are constants, so the same grid
        // renders at 77 and at 104. It steps at the band edge — 105 is a different, shorter and
        // wider shape — and holds still again until the next one. One column narrower than the
        // narrowest band there is no grid at all; the caller sheds the dim cells, then hides
        // the hotkeys.
        let footer = list_footer(|_| {});
        for band in [[77, 90, 104], [105, 130, 167], [168, 200, 240]] {
            let at_edge = grid_rows(&footer, band[0])
                .unwrap_or_else(|| panic!("the service grid fits {}", band[0]));
            for width in band {
                assert_eq!(
                    grid_rows(&footer, width).as_ref(),
                    Some(&at_edge),
                    "the grid is width-stable across the band {band:?}, at {width}"
                );
            }
        }
        // Each edge is a genuine step: strictly fewer hotkey rows, and a shape that differs.
        for (below, at) in [(104, 105), (167, 168)] {
            assert!(
                rung(&footer, at) < rung(&footer, below),
                "the grid steps down a rung at {at}"
            );
            assert_ne!(
                grid_rows(&footer, at),
                grid_rows(&footer, below),
                "the shape at {at} differs from the one at {below}"
            );
        }
        assert_eq!(
            grid_rows(&footer, 76),
            None,
            "below its narrowest band there is no grid"
        );
    }

    #[test]
    fn every_badge_shares_one_service_band() {
        // The eight badges used to land on four different ladders — `[58,95,130]`,
        // `[58,84,119]`, `[58,84,120]`, `[45,71,98]` — so the same terminal width painted a
        // different number of hotkey rows depending on what the service was doing, and every
        // band edge moved under the operator on a state change. With the actions category
        // fixed at four cells they collapse onto **one**, bar the `Stopping` label flip.
        // Read off `bands()`, so it also keeps
        // `the_grid_is_byte_identical_within_a_band_and_steps_at_its_edges` and
        // `the_grid_steps_down_a_rung_at_each_band_edge` honest — both walk the same table.
        let service: Vec<(String, [usize; 3])> = bands()
            .into_iter()
            .filter(|(name, _, _)| name.starts_with("service "))
            .map(|(name, _, edges)| (name, edges))
            .collect();
        // Every service arm the table carries: the eight badges plus the idle/filtered/
        // poisoned fixtures, so the equality covers the poisoned card (four cells, three of
        // them dim) and the filtered one (its needle rides the unmeasured header row).
        assert_eq!(
            service.len(),
            11,
            "every service arm is measured: {service:?}"
        );
        for (name, edges) in &service {
            let want = if name == "service Stopping" {
                [80, 110, 174]
            } else {
                SERVICE_BAND
            };
            assert_eq!(
                *edges, want,
                "{name} rides the shared service ladder (bar the `force-stop` flip)"
            );
        }
        // …and `Stopping` is the *only* exemption: exactly one arm differs.
        assert_eq!(
            service
                .iter()
                .filter(|(_, edges)| *edges != SERVICE_BAND)
                .count(),
            1,
            "one residual jump, no more: {service:?}"
        );
    }

    #[test]
    fn the_grid_steps_down_a_rung_at_each_band_edge() {
        // Every arm has all three rungs, and each one first fits at the measured width in
        // `bands()`: three hotkey rows from the arm's 3-row width up to one column below its
        // 2-row width, two from there, one from the 1-row width up to a very wide terminal —
        // and no grid at all one column below the narrowest band.
        for (name, footer, [w3, w2, w1]) in bands() {
            assert_eq!(
                rung(&footer, w3 - 1),
                None,
                "{name} does not grid at {w3}-1"
            );
            for (width, want) in [
                (w3, 3),
                (w2 - 1, 3),
                (w2, 2),
                (w1 - 1, 2),
                (w1, 1),
                (240, 1),
            ] {
                assert_eq!(
                    rung(&footer, width),
                    Some(want),
                    "{name} paints {want} hotkey row(s) at {width}"
                );
            }
        }
    }

    #[test]
    fn a_part_gated_category_still_contributes_its_column() {
        // A `Starting` card can take `x`/`r` but neither `s` nor `t` — and its actions column
        // is there all the same, the gated pair dim, opening the row at offset 0 exactly
        // where an `Idle` card's does. That is the reversal: the column is a constant of the
        // arm, only the weight tracks the badge, so nothing right of it slides when the
        // daemon moves the card. The rendered grid is byte-identical to the `Idle` one, at
        // every rung.
        let starting = list_footer(|m| m.cards[0].badge = Badge::Starting);
        let idle = list_footer(|_| {});
        for width in SERVICE_BAND {
            assert_eq!(
                grid_text(&starting, width),
                grid_text(&idle, width),
                "the gated arm paints the live arm's grid at {width}"
            );
        }
        assert_eq!(
            grid_text(&starting, 80),
            [
                "s start    r restart    o output      g/G first/last  / find    Ctrl+R reload",
                "x stop     + widen      i info        v grouped                 ? help",
                "t run now  - narrow     Enter peek    b busy ○                  q quit",
            ]
        );
        // `s start` and `t run now` are the two gated cells; `x stop`/`r restart` reach a
        // service still running its `init`. The row still opens flush at column 0.
        let rows = grid_rows(&starting, 80).expect("the starting grid fits 80");
        assert_eq!(cell_offsets(&rows[0])[0], ("s start".to_string(), 0));
        let actions: Vec<(String, bool)> = starting
            .iter()
            .take_while(|h| !matches!(h, Hint::Break))
            .map(|h| match h {
                Hint::Key { live, .. } => (render_text(std::slice::from_ref(h)), *live),
                other => panic!("the actions category is keys, got {other:?}"),
            })
            .collect();
        assert_eq!(
            actions,
            vec![
                ("s start".to_string(), false),
                ("x stop".to_string(), true),
                ("t run now".to_string(), false),
                ("r restart".to_string(), true),
                ("+ widen".to_string(), false),
                ("- narrow".to_string(), false),
            ],
            "a Starting card's actions category is part-gated: {starting:?}"
        );
        // Shed, the two gated cells go and the two live ones hold the actions column open —
        // the shape a terminal too narrow for the full block still gets
        // (`shell::footer_rows`). `r restart` is the widest survivor, so the rail stays the
        // same 13 columns the unshed grid opens with.
        assert_eq!(
            grid_text(&shed_dim(&starting), 68),
            [
                "x stop       o output      g/G first/last  / find    Ctrl+R reload",
                "r restart    i info        v grouped                 ? help",
                "             Enter peek    b busy ○                  q quit",
            ]
        );
        // The group arm has no inspect category and the no-selection arm no actions category;
        // neither leaves a hole where it would have been.
        assert_eq!(
            grid_text(&group_footer(), 80),
            [
                "s start    r restart    Enter/h collapse  g/G first/last    Ctrl+R reload",
                "x stop     + widen      H/L fold all      b busy ○          ? help",
                "t run now  - narrow     v flat            / find            q quit",
            ]
        );
        // The no-selection arm's legend is the shortest of the lot — it takes its three-row
        // shape only inside its 43–58 band, and is down to two rows by 80.
        assert_eq!(
            grid_text(&no_selection_footer(), 45),
            [
                "/zzz (esc)",
                "o output    g/G first/last    Ctrl+R reload",
                "i info      b busy ○          ? help",
                "            / find            q quit",
            ]
        );
        assert_eq!(
            grid_text(&no_selection_footer(), 80),
            [
                "/zzz (esc)",
                "o output    g/G first/last  / find    Ctrl+R reload  q quit",
                "i info      b busy ○                  ? help",
            ]
        );
    }

    #[test]
    fn a_short_category_leaves_one_blank_cell_and_holds_the_rails() {
        // The view category is four cells against a three-row rung, so it spills its fourth
        // (`/ find`) into a sibling column one cell tall — and rows 2–3 of that column are
        // blank, absorbed into the pad before the next category. Every other column's rail is
        // exactly where row 1 put it.
        let stopped = list_footer(|m| m.cards[0].badge = Badge::Stopped);
        let rows = grid_rows(&stopped, 80).expect("the stopped grid fits 80");
        let grid = &rows[..]; // the whole footer: a list arm carries no header row
        assert_eq!(
            grid.iter().map(|r| render_text(r)).collect::<Vec<_>>(),
            [
                "s start    r restart    o output      g/G first/last  / find    Ctrl+R reload",
                "x stop     + widen      i info        v grouped                 ? help",
                "t run now  - narrow     Enter peek    b busy ○                  q quit",
            ]
        );
        // The spacer after row 2's `v grouped` swallows the blank cell whole: the slack left
        // in the view column (14 − `v grouped`'s 9), the 2-space spill gap, the empty 6-wide
        // `/ find` column, and the 4-column category gutter after it.
        let blank = match &grid[1][7] {
            Hint::Bare(pad) => pad.clone(),
            other => panic!("the blank cell is a spacer, got {other:?}"),
        };
        assert_eq!(
            blank,
            " ".repeat((14 - 9) + COLUMN_GAP + 6 + CATEGORY_GUTTER)
        );
        // Every column keeps one rail across all three rows; the spilled one drops out of
        // rows 2–3 without moving anything to its right.
        let rails: Vec<Vec<usize>> = grid
            .iter()
            .map(|r| cell_offsets(r).into_iter().map(|(_, at)| at).collect())
            .collect();
        assert_eq!(rails[1], rails[2], "rows 2 and 3 share their rails");
        let mut without_spills = rails[0].clone();
        // The one spilled column — `/ find` at index 4 — drops out. (The actions category is
        // six cells against the rung of three, so it fills two whole columns and spills
        // nothing; only the four-cell view category does.)
        without_spills.remove(4);
        assert_eq!(
            rails[1], without_spills,
            "the short rows keep the remaining rails: {rails:?}"
        );
        // The rails hold on a shorter rung too: at the two-row width every column keeps one,
        // and the second row's rails are a subset of the first's — columns fill top-down, so
        // a short one can only leave the bottom cell blank.
        let two_row = grid_rows(&stopped, 105).expect("the stopped grid takes two rows at 105");
        let rails: Vec<Vec<usize>> = two_row[..]
            .iter()
            .map(|r| cell_offsets(r).into_iter().map(|(_, at)| at).collect())
            .collect();
        assert_eq!(rails.len(), 2, "the two-row rung: {two_row:?}");
        assert!(
            rails[1].iter().all(|at| rails[0].contains(at)),
            "the second row's rails are the first's: {rails:?}"
        );
    }

    #[test]
    fn a_note_takes_a_full_width_row_under_the_grid() {
        // The poison `✕` line is 50 columns of prose — it would blow any column it landed in,
        // so it is never a cell: it takes its own full-width row under the grid, and the grid
        // above it is the one the same footer draws with the note removed (parity, not a
        // hand-written expectation).
        let poisoned = poisoned_footer();
        let note: Vec<Hint> = poisoned
            .iter()
            .filter(|h| matches!(h, Hint::Note { .. }))
            .cloned()
            .collect();
        assert_eq!(note.len(), 1, "the fixture is poisoned: {poisoned:?}");
        let without: Vec<Hint> = poisoned
            .iter()
            .filter(|h| !matches!(h, Hint::Note { .. }))
            .cloned()
            .collect();
        // On every rung of this arm's ladder — it rides the shared service band now that its
        // dim `s`/`r` still hold their slots, so three rows at 77, two at 105, one at 168.
        for (width, want_rung) in [(77, 3), (105, 2), (168, 1)] {
            let rows = grid_rows(&poisoned, width).expect("the poisoned grid fits this width");
            assert_eq!(
                rung(&poisoned, width),
                Some(want_rung),
                "the rung at {width}"
            );
            assert_eq!(
                rows.last(),
                Some(&note),
                "the note owns the last row at {width}"
            );
            assert_eq!(
                &rows[..rows.len() - 1],
                &grid_rows(&without, width).expect("the note-free grid fits this width")[..],
                "the note disturbs no grid row at {width}"
            );
        }
    }

    #[test]
    fn the_filter_affordance_rides_the_header_row() {
        // An active filter's ` · /needle (esc)` is the trailing `Bare`, so it *is* the header
        // row (nothing precedes it, so its leading ` · ` connector goes) — and nothing below it
        // moves. The header is never measured, so a long needle cannot flip the rung either: at
        // 80 (three rows) and at 149 (one) the filtered arm's grid is the plain arm's, verbatim.
        let filtered = filtered_footer();
        for width in [80, 149] {
            let rows = grid_rows(&filtered, width).expect("the filtered grid fits this width");
            assert_eq!(
                render_text(&rows[0]),
                "/stäub (esc)",
                "the filter is the header row at {width}"
            );
            let plain =
                grid_rows(&list_footer(|_| {}), width).expect("the plain grid fits this width");
            assert_eq!(
                rows[1..],
                plain[..],
                "the filter costs the plain grid nothing but its header row at {width}"
            );
        }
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
        let split = crate::treeview::split_footer(Pane::Log, false, None, stock());
        assert_eq!(
            grid_text(&split, 70),
            [
                "k/j or ↑↓ scroll  g/G top/bot    Tab tree    o/Esc back",
                "Ctrl+U/D ½page    f follow ○     s scope     ? help",
                "PgUp/PgDn page                               q quit",
            ]
        );
        // Read the two gaps off the widest row rather than the strings: `k/j or ↑↓ scroll` (16,
        // its column's widest) is followed by the intra-category gap, `g/G top/bot` (11, its
        // column's widest) by the category seam.
        let rows = grid_rows(&split, 70).expect("the log grid fits 70");
        let offsets = cell_offsets(&rows[0]);
        assert_eq!(offsets[1].1 - (offsets[0].1 + 16), COLUMN_GAP);
        assert_eq!(offsets[2].1 - (offsets[1].1 + 11), CATEGORY_GUTTER);
        // On the two-row rung the same category spills *twice* — three columns of two — and
        // both spill seams stay the ordinary gap, with the category gutter still reserved for
        // the seam to `Tab tree`.
        assert_eq!(
            grid_text(&split, 78),
            [
                "k/j or ↑↓ scroll  PgUp/PgDn page  f follow ○    Tab tree    o/Esc back  q quit",
                "Ctrl+U/D ½page    g/G top/bot                   s scope     ? help",
            ]
        );
        let two_row = grid_rows(&split, 78).expect("the log grid takes two rows at 78");
        let offsets = cell_offsets(&two_row[0]);
        // `k/j or ↑↓ scroll` (16), `PgUp/PgDn page` (14) and `f follow ○` (10) are their
        // columns' widest cells, so each gap reads straight off the offsets.
        assert_eq!(offsets[1].1 - (offsets[0].1 + 16), COLUMN_GAP);
        assert_eq!(offsets[2].1 - (offsets[1].1 + 14), COLUMN_GAP);
        assert_eq!(offsets[3].1 - (offsets[2].1 + 10), CATEGORY_GUTTER);
        // The tree pane's nav category spills the same way, and its footer opens straight on a
        // hotkey row — the run footer composes no `Hint::bare`, so there is no header row (the
        // confirmed filter's needle is the surviving example of that row).
        let tree = crate::treeview::split_footer(Pane::Tree, false, None, stock());
        assert_eq!(
            grid_text(&tree, 80),
            [
                "j/k move             g/G top/frontier    Tab log          o/Esc back",
                "Enter toggle         f follow ○          s node output    ? help",
                "h/l collapse/expand                                       q quit",
            ]
        );
        assert!(
            !matches!(
                grid_rows(&tree, 80).expect("the tree grid fits 80")[0].first(),
                Some(Hint::Bare(_))
            ),
            "the run footer grids header-less"
        );
    }

    #[test]
    fn the_grid_drops_no_hint_on_any_arm() {
        // Grid ↔ flat parity, over every arm and every state that reaches a footer, and on
        // **every rung** of each arm's ladder: the cells the grid paints are exactly the hints
        // the flat wrap paints, same multiset, no cell invented and none lost to a gated-off
        // category or a spilled column.
        for (name, footer, [w3, w2, w1]) in bands() {
            let mut flat: Vec<&Hint> = footer
                .iter()
                .filter(|h| !matches!(h, Hint::Bare(_) | Hint::Break))
                .collect();
            flat.sort_by_key(|h| render_text(std::slice::from_ref(h)));
            for width in [w3, w2, w1, 240] {
                let rows = grid_rows(&footer, width)
                    .unwrap_or_else(|| panic!("{name} grids at {width} columns"));
                let mut painted: Vec<&Hint> = rows
                    .iter()
                    .flatten()
                    .filter(|h| !matches!(h, Hint::Bare(_)))
                    .collect();
                painted.sort_by_key(|h| render_text(std::slice::from_ref(h)));
                assert_eq!(painted, flat, "{name} drops no hint at {width}");
            }
        }
    }

    #[test]
    fn no_categorised_footer_opens_with_a_bare() {
        // The invariant `decompose` rests on: a categorised footer's first painted hint is a
        // key, never a `Bare`. Only the *trailing* `Bare` is lifted now, so a prefix that ever
        // came back would be read as an affordance and silently paint at the wrong end of the
        // header row — or, with an affordance already there, land in the actions column as a
        // grid cell. `bands()` is every arm that reaches a categorised footer, so walking it
        // is the whole guard.
        //
        // `Break` is skipped: an arm that composes no first category at all (the no-selection
        // arm, which acts on nothing) is a genuine leading seam marker. State gating no longer
        // produces one — a `Starting` card's actions category is four dim cells, not none.
        // `Note` too — the poison ✕ line is lifted to its own row wherever it sits.
        for (name, footer, _) in bands() {
            let first = footer
                .iter()
                .find(|h| !matches!(h, Hint::Break | Hint::Note { .. }))
                .unwrap_or_else(|| panic!("{name} paints nothing"));
            assert!(
                !matches!(first, Hint::Bare(_)),
                "{name} opens with a Bare — `decompose` would lift it as the trailing \
                 affordance: {first:?}"
            );
        }
    }

    #[test]
    fn hidden_rows_keeps_the_header_its_notes_and_the_help_key() {
        // The ceiling's shape, on every arm: the header row when there is one (a confirmed
        // filter's needle), then the notes in source order,
        // then one row carrying the help hint alone — the way *into* the hotkeys — and no
        // other key at all. The header is the grid's own, so the two cannot compose a
        // different one.
        for (name, footer, _) in bands() {
            let rows = hidden_rows(&footer).unwrap_or_else(|| panic!("{name} is categorised"));
            let grid = grid_rows(&footer, 240).unwrap_or_else(|| panic!("{name} grids at 240"));
            let mut want: Vec<Vec<Hint>> = grid
                .first()
                .filter(|row| matches!(row.first(), Some(Hint::Bare(_))))
                .cloned()
                .into_iter()
                .collect();
            want.extend(
                footer
                    .iter()
                    .filter(|h| matches!(h, Hint::Note { .. }))
                    .map(|n| vec![n.clone()]),
            );
            want.push(vec![Hint::key("?", HELP_LABEL)]);
            assert_eq!(rows, want, "{name} hides down to header + notes + help");
        }
        // An uncategorised footer never reaches the hide shape — it keeps the flat wrap.
        for footer in [
            vec![Hint::bare("Config reloaded - no changes")],
            list_footer(|m| {
                m.apply_intent(UiIntent::FilterBegin);
                for c in "dép".chars() {
                    m.apply_intent(UiIntent::FilterPush(c));
                }
            }),
        ] {
            assert_eq!(
                hidden_rows(&footer),
                None,
                "an uncategorised footer never hides: {footer:?}"
            );
        }
        // The help row carries the *effective* keymap's glyph, so a rebound help key shows here
        // too: the label is what is matched, never the key.
        let keymap = crate::keys::testkit::total_rebind();
        let rebound = {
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
            crate::layout::list_view(&m, m.started, crate::keys::Keys::from(&keymap)).footer
        };
        let rows = hidden_rows(&rebound).expect("the rebound footer is categorised");
        match rows.last().expect("the help row").as_slice() {
            [Hint::Key { keys, label, .. }] => {
                assert_eq!(label, HELP_LABEL);
                assert_ne!(keys, "?", "the rebound glyph, not the default: {rows:?}");
            }
            other => panic!("the last row is the help key alone, got {other:?}"),
        }
        // A list arm whose help action is unbound has nothing left to keep — no header, no
        // note, no help key — so the hide shape is empty rather than a blank filler row.
        // Documented as legal above; `shell::shed_hidden` ranks an empty vec to nothing.
        let helpless: Vec<Hint> = list_footer(|_| {})
            .into_iter()
            .filter(|h| !matches!(h, Hint::Key { label, .. } if label == HELP_LABEL))
            .collect();
        assert_eq!(
            hidden_rows(&helpless),
            Some(vec![]),
            "no header, no note, no help hint, no rows"
        );
    }
}
