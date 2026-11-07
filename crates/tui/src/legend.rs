//! The structured footer and legend model: a footer is a flat `Vec<Hint>`, and a
//! [`Hint::Key`] carries its keys apart from its label, so the shell whitens the key
//! structurally with no `[…]` delimiter. The one footer wrap ([`wrap_hints`]) and the
//! column grid ([`grid_rows`]) live here too: a footer with [`Hint::Break`] seams lays each
//! category down a column, at the fewest rows that fit, and a terminal too narrow for
//! [`GRID_ROWS`] hides the hotkeys ([`hidden_rows`]) rather than reflowing further.

use unicode_width::UnicodeWidthStr;

/// One footer or legend entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hint {
    /// A pressable key, rendered `keys label`.
    Key {
        /// The key glyphs, whitened by the styler (`q`, `Ctrl+R`, `k/j or ↑↓`).
        keys: String,
        /// The action label, rendered in the calm base tone.
        label: String,
        /// Whether the key is pressable right now. A gated key is still composed, so its
        /// cell holds its slot and the footer's shape does not track the badge; only the
        /// weight it is painted at does. An unbound action yields no `Hint` at all.
        live: bool,
    },
    /// A legend row in the key column that is not a key (the 🪦 orphan marker), never
    /// whitened.
    Note {
        /// The marker glyph, never whitened.
        glyph: String,
        /// The explanation label, rendered in the base tone.
        label: String,
    },
    /// Free prose, never whitened, and glued to its neighbour: its own connector spacing
    /// lives inside the string, so no wrap breaks beside it.
    Bare(String),
    /// A zero-width category seam between two categories: [`grid_rows`] splits on it, and
    /// the flat paths strip it.
    Break,
}

impl Hint {
    /// A pressable-key hint.
    pub(crate) fn key(keys: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Key {
            keys: keys.into(),
            label: label.into(),
            live: true,
        }
    }

    /// The same cell for a key the selection cannot take right now: measured like a live
    /// one, painted muted.
    pub(crate) fn dim_key(keys: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Key {
            keys: keys.into(),
            label: label.into(),
            live: false,
        }
    }

    /// A non-key legend row in the key column.
    pub(crate) fn note(glyph: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Note {
            glyph: glyph.into(),
            label: label.into(),
        }
    }

    /// A free-prose, glued hint.
    pub(crate) fn bare(s: impl Into<String>) -> Self {
        Self::Bare(s.into())
    }
}

/// Drift guard: every `Hint::Key` glyph uses the canonical spelling (`Ctrl+`, `Enter`,
/// `Esc`, `PgUp`) and no key cell wears a `[…]` bracket. Each surface's footer test calls it.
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

/// Casing guard: no label in `labels` is all-lowercase. The one guard for every Title-case
/// label set, so a new set has an obvious guard to copy.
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

/// Casing guard: every dialog title is Sentence case, a leading capital and no interior
/// capitalized word (`Start 5 services?`).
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

/// The rendered width of one hint in display columns; a `Break` takes none.
pub(crate) fn hint_width(h: &Hint) -> usize {
    match h {
        // A dim cell measures like any other: that is what holds the slot still.
        Hint::Key {
            keys: lead, label, ..
        }
        | Hint::Note { glyph: lead, label } => {
            UnicodeWidthStr::width(lead.as_str()) + 1 + UnicodeWidthStr::width(label.as_str())
        }
        Hint::Bare(s) => UnicodeWidthStr::width(s.as_str()),
        Hint::Break => 0,
    }
}

/// The separator between two adjacent `Key`/`Note` hints, and between the columns of one
/// category that spilled past [`GRID_ROWS`].
const COLUMN_GAP: usize = 2;

/// The gap between two consecutive hints: 0 beside a glued `Bare` or a `Break`, else
/// [`COLUMN_GAP`].
pub(crate) fn gap(prev: &Hint, next: &Hint) -> usize {
    let glued = |h: &Hint| matches!(h, Hint::Bare(_) | Hint::Break);
    if glued(prev) || glued(next) {
        0
    } else {
        COLUMN_GAP
    }
}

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

/// A footer's hints without its category seams.
fn strip_breaks(hints: &[Hint]) -> Vec<Hint> {
    hints
        .iter()
        .filter(|h| !matches!(h, Hint::Break))
        .cloned()
        .collect()
}

/// Wraps a footer's hints to rows of at most `width` columns, breaking only at two-space
/// gaps so a glued run is never split; a lone over-wide atom takes its own row and the
/// caller clips. Always at least one row. Seams are stripped first, so a categorised
/// footer's flat fallback is byte-for-byte the uncategorised one's.
pub(crate) fn wrap_hints(hints: &[Hint], width: usize) -> Vec<Vec<Hint>> {
    let hints = &strip_breaks(hints)[..];
    if hints.is_empty() {
        return vec![Vec::new()];
    }
    if row_width(hints) <= width {
        return vec![hints.to_vec()];
    }
    // Group hints into atoms: a run joined by 0-gap glue never breaks internally.
    let mut atoms: Vec<Vec<Hint>> = Vec::new();
    for (i, h) in hints.iter().enumerate() {
        match atoms.last_mut() {
            Some(last) if i > 0 && gap(&hints[i - 1], h) == 0 => last.push(h.clone()),
            _ => atoms.push(vec![h.clone()]),
        }
    }
    let mut rows: Vec<Vec<Hint>> = Vec::new();
    let mut current: Vec<Hint> = Vec::new();
    let mut current_w = 0usize;
    for atom in atoms {
        let aw: usize = atom.iter().map(hint_width).sum();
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
    // A degenerate width still leaves the one clipped row.
    if rows.is_empty() {
        rows.push(hints.to_vec());
    }
    rows
}

/// The tallest rung of the grid ladder, and a hard limit: a terminal too narrow for it hides
/// the hotkeys rather than reflowing to a fourth row.
const GRID_ROWS: usize = 3;

/// The gutter at a category seam, wide enough to read as a break without a rule.
const CATEGORY_GUTTER: usize = 4;

/// The help hint's label, shared by the footer builders and [`hidden_rows`], which keeps the
/// one cell carrying it.
pub(crate) const HELP_LABEL: &str = "help";

/// A categorised footer split into its non-cell parts and its cells, the one decomposition
/// [`grid_rows`] and [`hidden_rows`] share.
struct FooterParts {
    /// The header row: the trailing `Bare` affordance, its leading ` · ` shed.
    header: Option<String>,
    /// The [`Hint::Note`] rows, in source order.
    notes: Vec<Hint>,
    /// The remaining hints, seams retained.
    cells: Vec<Hint>,
}

/// Splits a footer into its parts; `None` for an uncategorised footer, with no seam.
fn decompose(hints: &[Hint]) -> Option<FooterParts> {
    if !hints.iter().any(|h| matches!(h, Hint::Break)) {
        return None;
    }
    // Lift the notes first, so a mid-list note cannot hide the trailing affordance.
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
    // The affordance is the header row and nothing precedes it, so it sheds its leading
    // ` · ` connector.
    let header = match cells.last() {
        Some(Hint::Bare(s)) => {
            let header = s.strip_prefix(" · ").unwrap_or(s).to_owned();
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

/// The categories of a decomposed footer: the cells split on their seams. Free rather than
/// inherent, so the caller can move the other [`FooterParts`] fields out meanwhile.
fn categories_of(cells: &[Hint]) -> Vec<&[Hint]> {
    cells
        .split(|h| matches!(h, Hint::Break))
        .filter(|c| !c.is_empty())
        .collect()
}

/// One rung of the ladder: the grid laid out at `rows` rows, and its rendered width.
fn grid_shape(categories: &[&[Hint]], rows: usize) -> (Vec<Vec<Hint>>, usize) {
    // A category past `rows` continues in a sibling column at the ordinary gap.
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
        // Pad owed so far, flushed before the next cell and dropped at row end, so a short
        // column costs no trailing whitespace.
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

/// Lays a footer with category seams out as a column grid: each category runs down a column,
/// at the fewest rows in `1..=natural` that fit `width`, so the shape holds still within a
/// width band. A trailing `Bare` affordance is the header row and each note its own row;
/// only the grid block is measured, so a long filter needle never flips the shape. `None`
/// with no seam, no cells, or no rung that fits.
pub(crate) fn grid_rows(hints: &[Hint], width: usize) -> Option<Vec<Vec<Hint>>> {
    let FooterParts {
        header,
        notes,
        cells,
    } = decompose(hints)?;
    let categories = categories_of(&cells);
    let natural = categories.iter().map(|c| c.len()).max()?.min(GRID_ROWS);
    // Take the first rung that fits rather than trusting monotonicity, so a chunking edge
    // case cannot pick a wrong one.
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

/// The categorised footer with its hotkeys hidden, for a terminal too narrow or short for
/// any rung: the header row, then each note, then the help hint alone, so the way into the
/// hotkeys is never lost. `None` for an uncategorised footer.
pub(crate) fn hidden_rows(hints: &[Hint]) -> Option<Vec<Vec<Hint>>> {
    let FooterParts {
        header,
        notes,
        cells,
    } = decompose(hints)?;
    let mut out: Vec<Vec<Hint>> = header.map(|h| vec![Hint::bare(h)]).into_iter().collect();
    out.extend(notes.into_iter().map(|n| vec![n]));
    // Searched among the cells, so a `Bare` carrying the word never passes for the key.
    out.extend(
        cells
            .into_iter()
            .find(|h| matches!(h, Hint::Key { label, .. } if label == HELP_LABEL))
            .map(|help| vec![help]),
    );
    Some(out)
}

/// The footer with its unavailable key cells dropped: the rung between the full grid and
/// the hide, so a narrow terminal sheds the cells it cannot press before the ones it can.
pub(crate) fn shed_dim(hints: &[Hint]) -> Vec<Hint> {
    hints
        .iter()
        .filter(|h| !matches!(h, Hint::Key { live: false, .. }))
        .cloned()
        .collect()
}

/// The footer a live flash composes: its line as one [`Hint::bare`], replacing the view's
/// footer. The one composer every view calls.
pub(crate) fn flash_footer(message: &str) -> Vec<Hint> {
    vec![Hint::bare(message)]
}

/// A footer rendered to plain text, as the shell paints it minus styling, for the tests.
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

    use afkd_lang::Scope;

    use super::*;
    use crate::keys::testkit::{assert_no_literal_key_survives, stock, total_rebind};
    use crate::keys::Keys;
    use crate::model::{Badge, CardModel, DashboardModel, Pane, UiIntent, ViewMode};

    /// The **production** selected-service list footer (`layout::footer`'s service arm),
    /// built over the wide-glyph, namespace-qualified, non-ASCII name the other footer tests
    /// ship — `mutate` sets the state under test (the badge, the poison flag, a live filter).
    /// The grid fixtures are real footers, never hand-written hint vectors.
    fn list_footer(mutate: impl FnOnce(&mut DashboardModel)) -> Vec<Hint> {
        list_footer_in(stock(), mutate)
    }

    /// [`list_footer`] against an arbitrary keymap — the cross-surface tables' seam.
    fn list_footer_in(keys: Keys<'_>, mutate: impl FnOnce(&mut DashboardModel)) -> Vec<Hint> {
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox.stäubchen-north",
                "Every 5m",
                false,
            )],
        );
        m.cards[0].badge = Badge::Idle;
        m.select_initial();
        mutate(&mut m);
        crate::layout::list_view(&m, m.started, keys).footer
    }

    /// The production **group-header** footer: a two-member group, one member idle so every
    /// fan-out operator key is live, selected on its header row.
    fn group_footer() -> Vec<Hint> {
        group_footer_in(stock(), false)
    }

    /// [`group_footer`] against an arbitrary keymap, folded or open.
    fn group_footer_in(keys: Keys<'_>, folded: bool) -> Vec<Hint> {
        let mut m = DashboardModel::seed(
            "root.conf",
            Instant::now(),
            vec![
                CardModel::seed("lunchbox.stäubchen-north", "Every 5m", false),
                CardModel::seed("lunchbox.deploy", "Manual", false),
            ],
        );
        for card in &mut m.cards {
            card.group = "lunchbox.conf".to_owned();
            card.badge = Badge::Idle;
        }
        m.apply_intent(UiIntent::ViewToggle); // the grouped board
        m.select_initial(); // the group header
        m.apply_intent(UiIntent::ToggleCollapse); // expand it, so the toggle reads `collapse`
        m.apply_intent(UiIntent::SelectFirst); // back onto the header
        if folded {
            m.apply_intent(UiIntent::ToggleCollapse);
        }
        crate::layout::list_view(&m, m.started, keys).footer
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
        queue_footer_in(stock())
    }

    /// [`queue_footer`] against an arbitrary keymap.
    fn queue_footer_in(keys: Keys<'_>) -> Vec<Hint> {
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox.stäubchen-north",
                "Every 5m",
                false,
            )],
        );
        m.cards[0].badge = Badge::Idle;
        m.cards[0].queue = "ops.gpu".to_owned();
        m.cards[0].queue_capacity = Some(3);
        crate::model::testkit::set_lane(&mut m, "ops.gpu", 3, 0, 0);
        m.select_initial();
        m.apply_intent(UiIntent::SelectLast);
        crate::layout::list_view(&m, m.started, keys).footer
    }

    /// The service arm's band edges — **one** set for every badge but `Stopping`, which is
    /// the whole point of the fixed four-cell actions category: the cells and their widths do
    /// not move with the state, so neither do the rungs. Named so the equality is visible
    /// in [`bands`] rather than buried in eight repeated literals; asserted directly by
    /// `every_badge_shares_one_service_band`.
    const SERVICE_BAND: [usize; 3] = [77, 105, 168];

    /// Every arm that reaches a categorised footer, with its measured **band edges**: the
    /// widths at which the 3-, 2- and 1-row rung first fits. One table, so a label change
    /// re-baselines every rung test in one edit — and so a drifting label fails loudly rather
    /// than silently re-shaping a footer.
    fn bands() -> Vec<(String, Vec<Hint>, [usize; 3])> {
        let mut arms = vec![
            ("service idle".to_owned(), list_footer(|_| {}), SERVICE_BAND),
            (
                "service filtered".to_owned(),
                filtered_footer(),
                SERVICE_BAND,
            ),
            (
                "service poisoned".to_owned(),
                poisoned_footer(),
                SERVICE_BAND,
            ),
            ("group header".to_owned(), group_footer(), [73, 99, 165]),
            ("queue row".to_owned(), queue_footer(), [51, 61, 97]),
            (
                "no selection".to_owned(),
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
            if let Hint::Bare(pad) = hint {
                at += UnicodeWidthStr::width(pad.as_str());
            } else {
                out.push((render_text(std::slice::from_ref(hint)), at));
                at += hint_width(hint);
            }
        }
        out
    }

    /// The service-row info footer against `keys`: the one service, opened in the info view.
    fn info_footer_in(keys: Keys<'_>) -> Vec<Hint> {
        let mut m = DashboardModel::seed(
            "lunchbox.conf",
            Instant::now(),
            vec![CardModel::seed(
                "lunchbox.stäubchen-north",
                "Every 5m",
                false,
            )],
        );
        m.select_initial();
        m.apply_intent(UiIntent::InfoToggle);
        crate::infoview::info_view(&m, m.started, keys)
            .expect("the info view opens")
            .footer
    }

    /// Every hint surface the dashboard draws, laid out against `keys`, by name: the list
    /// footer on every arm and in every state a card can wear, the info footer, the run view's
    /// split footer and the log pane's nav hints in both follow states, and every `?` legend —
    /// a drained one included.
    fn surfaces(keys: Keys<'_>) -> Vec<(String, Vec<Hint>)> {
        let filter = |m: &mut DashboardModel, confirm: bool| {
            m.apply_intent(UiIntent::FilterBegin);
            for c in "dép".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            if confirm {
                m.apply_intent(UiIntent::FilterConfirm);
            }
        };
        let mut out = vec![
            ("group header".to_owned(), group_footer_in(keys, false)),
            (
                "group header, folded".to_owned(),
                group_footer_in(keys, true),
            ),
            ("queue row".to_owned(), queue_footer_in(keys)),
            (
                "filter typing".to_owned(),
                list_footer_in(keys, |m| filter(m, false)),
            ),
            (
                "filter active".to_owned(),
                list_footer_in(keys, |m| filter(m, true)),
            ),
            (
                "no selection".to_owned(),
                list_footer_in(keys, |m| {
                    m.apply_intent(UiIntent::FilterBegin);
                    m.apply_intent(UiIntent::FilterPush('q'));
                    m.apply_intent(UiIntent::FilterConfirm);
                }),
            ),
            (
                "service poisoned".to_owned(),
                list_footer_in(keys, |m| {
                    m.cards[0].badge = Badge::Crashed;
                    m.cards[0].poisoned = true;
                }),
            ),
            ("info".to_owned(), info_footer_in(keys)),
        ];
        for badge in [
            Badge::Starting,
            Badge::Idle,
            Badge::Queued,
            Badge::Checking,
            Badge::Busy,
            Badge::Stopping,
            Badge::Stopped,
            Badge::Crashed,
        ] {
            out.push((
                format!("service {badge:?}"),
                list_footer_in(keys, move |m| m.cards[0].badge = badge),
            ));
        }
        for following in [false, true] {
            for focus in [Pane::Tree, Pane::Log] {
                out.push((
                    format!("run {focus:?}, following={following}"),
                    crate::treeview::split_footer(focus, following, None, keys),
                ));
            }
            out.push((
                format!("log nav, following={following}"),
                crate::logview::log_nav_hints(following, keys),
            ));
        }
        let run = |focus| ViewMode::Run {
            service: "lunchbox.stäubchen-north".into(),
            focus,
        };
        let info = ViewMode::Info {
            service: "lunchbox.stäubchen-north".into(),
        };
        for (name, view, flat, keys) in [
            ("help, grouped", ViewMode::List, false, keys),
            ("help, flat", ViewMode::List, true, keys),
            ("help, drained", ViewMode::List, false, keys.quitting(true)),
            ("help, info", info, true, keys),
            ("help, tree", run(Pane::Tree), true, keys),
            ("help, log", run(Pane::Log), true, keys),
        ] {
            out.push((name.to_owned(), crate::help::help_lines(&view, flat, keys)));
        }
        out
    }

    #[test]
    fn every_hint_surface_spells_canonical_glyphs_and_reads_the_keymap() {
        // The two drift guards, over every surface at once. On the stock keymap every key cell
        // spells its glyph in the canonical form (`Ctrl+R`, `Esc`, `PgUp` — never `ctrl-r` or
        // `[x]`); against a keymap that rebinds **every** action to a unique pool char, no
        // default glyph survives anywhere — in a key cell or in the prose that names a key — so
        // no surface hardcodes one.
        let rebound = total_rebind();
        for (stock_arm, rebound_arm) in surfaces(stock())
            .into_iter()
            .zip(surfaces(Keys::from(&rebound)))
        {
            let (name, hints) = stock_arm;
            assert!(
                hints.iter().any(|h| matches!(h, Hint::Key { .. }))
                    || name.starts_with("filter typing"),
                "{name} is a key surface: {hints:?}"
            );
            assert_canonical_key_glyphs(&hints);
            assert_no_literal_key_survives(&rebound_arm.1);
        }
    }

    #[test]
    fn a_rebind_moves_the_cell_on_every_surface_that_names_it() {
        // A rebind moves every cell that names the action — on each surface that
        // names it, composed cells and prose included — and leaves no stale default behind: a
        // multi-spelling cell teaches every bound alternative, a pair whose halves differ in
        // modifier keeps both spellings, and the scroll cell's ` or ` tail names the
        // alternatives only while both halves have one.
        // (rebound rows, surface → the stock cell, the rebound one).
        type Rows = &'static [(Scope, &'static str, &'static [&'static str])];
        let stop: Rows = &[(Scope::Overview, "service_stop", &["d"])];
        let filter: Rows = &[
            (Scope::Overview, "filter", &["w"]),
            (Scope::Overview, "filter_clear", &["z"]),
        ];
        let view: Rows = &[(Scope::Overview, "view", &["F"])];
        let lanes: Rows = &[
            (Scope::Queues, "narrow", &[","]),
            (Scope::Queues, "widen", &["."]),
        ];
        let back: Rows = &[(Scope::Info, "back", &["b", "backspace"])];
        let tree: Rows = &[
            (Scope::Output, "back", &["w", "esc"]),
            (Scope::OutputTree, "toggle", &["v"]),
        ];
        let log: Rows = &[
            (Scope::OutputLog, "half_up", &["v"]),
            (Scope::OutputLog, "up", &["e", "up"]),
            (Scope::OutputLog, "down", &["n", "down"]),
        ];
        let alias_free: Rows = &[
            (Scope::OutputLog, "up", &["e"]),
            (Scope::OutputLog, "down", &["n"]),
        ];
        let (run_tree, log_nav) = ("run Tree, following=false", "log nav, following=true");
        let cases = [
            (stop, "service Idle", "x stop", "d stop"),
            (stop, "service Stopping", "x force-stop", "d force-stop"),
            (stop, "group header", "x stop", "d stop"),
            (stop, "help, grouped", "x Stop service", "d Stop service"),
            (filter, "filter typing", "/ filter: dép_", "w filter: dép_"),
            (filter, "filter active", "/dép (esc)", "wdép (z)"),
            (view, "service Idle", "v grouped", "F grouped"),
            (view, "group header", "v flat", "F flat"),
            (view, "help, grouped", "v Flat view", "F Flat view"),
            (view, "help, flat", "v Grouped view", "F Grouped view"),
            (
                &[(Scope::Overview, "filter_busy", &["Y"])],
                "no selection",
                "b busy ○",
                "Y busy ○",
            ),
            (lanes, "queue row", "h narrow", ", narrow"),
            (lanes, "queue row", "l widen", ". widen"),
            (
                lanes,
                "help, grouped",
                "h Narrow the queue lane",
                ", Narrow the queue lane",
            ),
            (back, "info", "i/Esc back", "b/Backspace back"),
            (
                back,
                "help, info",
                "i/Esc Back to list",
                "b/Backspace Back to list",
            ),
            (tree, run_tree, "o/Esc back", "w/Esc back"),
            (tree, run_tree, "Enter toggle", "v toggle"),
            (log, log_nav, "k/j or ↑↓ scroll", "e/n or ↑↓ scroll"),
            (log, log_nav, "Ctrl+U/D ½page", "v/Ctrl+D ½page"),
            (alias_free, log_nav, "k/j or ↑↓ scroll", "e/n scroll  "),
        ];
        let rendered = |keys: Keys<'_>, surface: &str| -> String {
            let (_, hints) = surfaces(keys)
                .into_iter()
                .find(|(name, _)| name == surface)
                .unwrap_or_else(|| panic!("no surface {surface:?}"));
            render_text(&hints)
        };
        for (source, surface, before, after) in cases {
            let keymap = afkd_lang::Keymap::rebound(source);
            let (stock_text, moved) = (
                rendered(stock(), surface),
                rendered(Keys::from(&keymap), surface),
            );
            assert!(
                stock_text.contains(before),
                "{surface}: {before:?} in {stock_text}"
            );
            assert!(
                moved.contains(after),
                "{source:?} on {surface}: {after:?} in {moved}"
            );
            assert!(
                !moved.contains(before),
                "{source:?} on {surface}: a stale {before:?} in {moved}"
            );
        }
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
    fn wrap_hints_breaks_between_hints_and_glues_bares() {
        // Two spaces between key and note hints; a `Bare` glues on **both** sides (a list
        // footer's affordance carries its own ` · ` connector), so no separator is injected
        // around one. A footer that fits is one row, as given; one that does not breaks
        // *between* hints, never splitting a `keys label`; a lone `Bare` (the filter prompt,
        // a flash) never splits even when it overflows.
        let key = Hint::key("s", "start");
        let note = Hint::note("!", "orphan");
        let bare = Hint::bare("prose");
        for (a, b, want) in [
            (&key, &Hint::key("x", "stop"), 2),
            (&key, &note, 2),
            (&bare, &key, 0),
            (&key, &bare, 0),
            (&bare, &Hint::bare(" · "), 0),
            (&note, &bare, 0),
        ] {
            assert_eq!(gap(a, b), want, "{a:?} → {b:?}");
        }
        let fits = vec![Hint::key("o/Esc", "back"), Hint::key("q", "quit")];
        assert_eq!(wrap_hints(&fits, 80), vec![fits.clone()]);
        let prompt = vec![Hint::bare("/ filter: a_needle_being_typed")];
        assert_eq!(wrap_hints(&prompt, 8), vec![prompt.clone()]);

        // Gluing is a `Bare` contract, not a footer one: an adversarial leading atom (a
        // wide-glyph icon, a non-ASCII namespaced name) rides the key after it as one unbroken
        // run, a trailing one (the `(esc)` affordance) stays welded to the key before it, and
        // no hint is dropped or split in between.
        let leading = Hint::bare("🔷 lunchbox.stäubchen-north · ");
        let hints = vec![
            leading.clone(),
            Hint::key("x", "stop"),
            Hint::key("r", "restart"),
            Hint::key("q", "quit"),
            Hint::bare(" · /dep (esc)"),
        ];
        let rows = wrap_hints(&hints, 20);
        assert_eq!(
            rows.iter().map(|row| render_text(row)).collect::<Vec<_>>(),
            [
                "🔷 lunchbox.stäubchen-north · x stop",
                "r restart",
                "q quit · /dep (esc)"
            ]
        );
        assert_eq!(rows.concat(), hints, "no hint dropped or split");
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
        // The target shape, byte for byte: no header row at all — act · inspect · move · daemon
        // down four columns, and nothing else. Two categories are four cells against a rung of
        // three, so each spills its fourth — `r restart`, `/ find` — into a sibling column at the
        // ordinary 2-space gap.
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
        // a fixed shape would spend four.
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
    fn every_badge_shares_one_service_band() {
        // The eight badges land on **one** ladder, bar the `Stopping` label flip, because the
        // actions category is fixed at four cells. On four different ladders (`[58,95,130]`,
        // `[58,84,119]`, `[58,84,120]`, `[45,71,98]`) the same terminal width would paint a
        // different number of hotkey rows depending on what the service was doing, and every band
        // edge would move under the operator on a state change. Read off `bands()`, so it also
        // keeps `the_grid_is_byte_identical_within_a_band_and_steps_at_its_edges` honest — it walks
        // the same table.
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
        assert_eq!(cell_offsets(&rows[0])[0], ("s start".to_owned(), 0));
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
                ("s start".to_owned(), false),
                ("x stop".to_owned(), true),
                ("t run now".to_owned(), false),
                ("r restart".to_owned(), true),
                ("+ widen".to_owned(), false),
                ("- narrow".to_owned(), false),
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
    fn grid_rows_lays_each_footer_shape() {
        // One literal grid per shape the footer can take. A short category (the four-cell view
        // category against a rung of three) spills one cell and leaves its column's lower cells
        // blank, absorbed into the pad so every rail holds. The poison `✕` prose would blow any
        // column, so it takes its own full-width row under an untouched grid; an active
        // filter's needle *is* the header row, unmeasured, so it costs the grid nothing; and a
        // long category (the log pane's five nav hints) continues in a sibling column at the
        // ordinary two-space gap, the four-space gutter kept for the next category's seam. A
        // footer with no seam at all — the info view's globals, a flash, the filter prompt —
        // never grids; it keeps the flat wrap.
        type Case = (&'static str, Vec<Hint>, usize, Option<Vec<String>>);
        let idle = |rows: &[&str]| rows.iter().map(ToString::to_string).collect::<Vec<_>>();
        let three = idle(&[
            "s start    r restart    o output      g/G first/last  / find    Ctrl+R reload",
            "x stop     + widen      i info        v grouped                 ? help",
            "t run now  - narrow     Enter peek    b busy ○                  q quit",
        ]);
        let two = idle(&[
            "s start  t run now  + widen     o output  Enter peek    g/G first/last  b busy ○    Ctrl+R reload  q quit",
            "x stop   r restart  - narrow    i info                  v grouped       / find      ? help",
        ]);
        let one = idle(&[
            "s start  x stop  t run now  r restart  + widen  - narrow    o output  i info  Enter peek    g/G first/last  v grouped  b busy ○  / find    Ctrl+R reload  ? help  q quit",
        ]);
        let with = |head: &[String], grid: &[String], tail: &[String]| [head, grid, tail].concat();
        let note = vec![format!("✕ {}", crate::model::POISON_RECOVERY)];
        let needle = vec!["/stäub (esc)".to_owned()];
        let stopped = list_footer(|m| m.cards[0].badge = Badge::Stopped);
        let filtered = filtered_footer();
        let log = crate::treeview::split_footer(Pane::Log, false, None, stock());
        let tree_footer = crate::treeview::split_footer(Pane::Tree, false, None, stock());
        let typing = list_footer(|m| {
            m.apply_intent(UiIntent::FilterBegin);
            for c in "dép".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
        });
        let flash = vec![Hint::bare("Config reloaded - no changes")];
        let cases: Vec<Case> = vec![
            ("a short category", stopped, 80, Some(three.clone())),
            ("a note, three rows", poisoned_footer(), 77, Some(with(&[], &three, &note))),
            ("a note, two rows", poisoned_footer(), 105, Some(with(&[], &two, &note))),
            ("a note, one row", poisoned_footer(), 168, Some(with(&[], &one, &note))),
            ("a needle, three rows", filtered.clone(), 80, Some(with(&needle, &three, &[]))),
            ("a needle, two rows", filtered, 149, Some(with(&needle, &two, &[]))),
            (
                "a long category spills",
                log.clone(),
                70,
                Some(idle(&[
                    "k/j or ↑↓ scroll  g/G top/bot    Tab tree    o/Esc back",
                    "Ctrl+U/D ½page    f follow ○     s scope     ? help",
                    "PgUp/PgDn page                               q quit",
                ])),
            ),
            (
                "it spills twice on two rows",
                log,
                78,
                Some(idle(&[
                    "k/j or ↑↓ scroll  PgUp/PgDn page  f follow ○    Tab tree    o/Esc back  q quit",
                    "Ctrl+U/D ½page    g/G top/bot                   s scope     ? help",
                ])),
            ),
            (
                "the tree pane, header-less",
                tree_footer,
                80,
                Some(idle(&[
                    "j/k move             g/G top/frontier    Tab log          o/Esc back",
                    "Enter toggle         f follow ○          s node output    ? help",
                    "h/l collapse/expand                                       q quit",
                ])),
            ),
            ("the info footer", info_footer_in(stock()), 80, None),
            ("a flash", flash, 80, None),
            ("the filter prompt", typing, 80, None),
        ];
        for (case, footer, width, want) in cases {
            let got = grid_rows(&footer, width)
                .map(|rows| rows.iter().map(|r| render_text(r)).collect::<Vec<_>>());
            assert_eq!(got, want, "{case} at {width}");
        }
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
        // key, never a `Bare`. Only the *trailing* `Bare` is lifted, so a leading one would be
        // read as an affordance and silently paint at the wrong end of the
        // header row — or, with an affordance already there, land in the actions column as a
        // grid cell. `bands()` is every arm that reaches a categorised footer, so walking it
        // is the whole guard.
        //
        // `Break` is skipped: an arm that composes no first category at all (the no-selection
        // arm, which acts on nothing) is a genuine leading seam marker. State gating never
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
        let keymap = total_rebind();
        let rebound = {
            let mut m = DashboardModel::seed(
                "lunchbox.conf",
                Instant::now(),
                vec![CardModel::seed(
                    "lunchbox.stäubchen-north",
                    "Every 5m",
                    false,
                )],
            );
            m.cards[0].badge = Badge::Idle;
            m.select_initial();
            crate::layout::list_view(&m, m.started, Keys::from(&keymap)).footer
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
