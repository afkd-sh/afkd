//! The structured footer and legend model: a footer is a flat `Vec<Hint>`, and a
//! [`Hint::Key`] carries its keys apart from its label, so the shell whitens the key
//! structurally with no `[…]` delimiter. The one footer wrap ([`wrap_hints`]) and the
//! column grid ([`grid_rows`]) live here too: a footer with [`Hint::Break`] seams lays each
//! category down a column, at the fewest rows that fit, and a terminal too narrow for
//! [`GRID_ROWS`] hides the hotkeys ([`hidden_rows`]) rather than reflowing further. The run
//! view's footer is the one categorised footer. The list's is a [`ListFooter`] of key badges,
//! which a narrow terminal drops from the right ([`fit_badges`]).

use unicode_width::UnicodeWidthStr;

use crate::layout::Mark;

/// One footer or legend entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hint {
    /// A pressable key, rendered `keys label`.
    Key {
        /// The key glyphs, whitened by the styler (`q`, `Ctrl+R`, `k/j or ↑↓`).
        keys: String,
        /// The action label, rendered with its key: lit with it in a `hint_line` row, a
        /// caption beside it on a badge, and receded with it when the key is not live.
        label: String,
        /// Whether the key is pressable right now. A gated key is still composed, so its
        /// cell holds its slot and the footer's shape does not track the badge; only the
        /// weight it is painted at does. An unbound action yields no `Hint` at all.
        live: bool,
    },
    /// A legend row in the key column that is not a key (the 🪦 orphan marker), never
    /// whitened, and hued only as the mark it explains.
    Note {
        /// The marker glyph, never whitened.
        glyph: String,
        /// The explanation label, rendered in the base tone.
        label: String,
        /// The row mark the glyph explains, whose hue the painters give it at 24-bit; `None`
        /// for a glyph no row mark draws (the 🪦 and 🕸️ reconcile markers).
        mark: Option<Mark>,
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
    /// one, painted receded, key and label.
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
            mark: None,
        }
    }

    /// A legend row explaining a list row's `mark`, drawn as the list draws it.
    pub(crate) fn mark_note(mark: Mark, label: impl Into<String>) -> Self {
        Self::Note {
            glyph: mark.glyph().to_owned(),
            label: label.into(),
            mark: Some(mark),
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
        | Hint::Note {
            glyph: lead, label, ..
        } => UnicodeWidthStr::width(lead.as_str()) + 1 + UnicodeWidthStr::width(label.as_str()),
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

/// The categories of a categorised footer: its hints split on their seams. `None` for an
/// uncategorised footer, with no seam. The one decomposition [`grid_rows`] and
/// [`hidden_rows`] share.
fn categories_of(hints: &[Hint]) -> Option<Vec<&[Hint]>> {
    if !hints.iter().any(|h| matches!(h, Hint::Break)) {
        return None;
    }
    Some(
        hints
            .split(|h| matches!(h, Hint::Break))
            .filter(|c| !c.is_empty())
            .collect(),
    )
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
/// width band. `None` with no seam, no cells, or no rung that fits.
pub(crate) fn grid_rows(hints: &[Hint], width: usize) -> Option<Vec<Vec<Hint>>> {
    let categories = categories_of(hints)?;
    let natural = categories.iter().map(|c| c.len()).max()?.min(GRID_ROWS);
    // Take the first rung that fits rather than trusting monotonicity, so a chunking edge
    // case cannot pick a wrong one.
    (1..=natural)
        .map(|rows| grid_shape(&categories, rows))
        .find(|(_, total)| *total <= width)
        .map(|(block, _)| block)
}

/// The categorised footer with its hotkeys hidden, for a terminal too narrow or short for
/// any rung: the help hint alone, so the way into the hotkeys is never lost. No rows when
/// help is unbound, and `None` for an uncategorised footer.
pub(crate) fn hidden_rows(hints: &[Hint]) -> Option<Vec<Vec<Hint>>> {
    let help = categories_of(hints)?
        .into_iter()
        .flatten()
        .find(|h| matches!(h, Hint::Key { label, .. } if label == HELP_LABEL))
        .map(|help| vec![help.clone()]);
    Some(help.into_iter().collect())
}

/// The footer a live flash composes: its line as one [`Hint::bare`], replacing the view's
/// footer. The one composer every view calls.
pub(crate) fn flash_footer(message: &str) -> Vec<Hint> {
    vec![Hint::bare(message)]
}

/// The list view's footer: prose that owns the line, or the contextual keys drawn as badges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListFooter {
    /// The filter prompt while typing, or a live flash.
    Prose(Vec<Hint>),
    /// The contextual keys, each drawn as a badge closed by `ends`.
    Badges {
        /// The keys in painted order, dim ones included. [`fit_badges`] drops from the right
        /// of these on a narrow terminal.
        keys: Vec<Hint>,
        /// How each badge closes its key.
        ends: BadgeEnds,
        /// The lenses hiding rows, on a row of their own above the badges, or `None` while
        /// neither is on.
        affordance: Option<String>,
    },
}

impl ListFooter {
    /// The footer as one flat hint row: the prose, or the keys then the affordance glued on
    /// behind a ` · `, for the tests that read its text and cells.
    #[cfg(test)]
    pub(crate) fn hints(&self) -> Vec<Hint> {
        match self {
            Self::Prose(hints) => hints.clone(),
            Self::Badges {
                keys, affordance, ..
            } => keys
                .iter()
                .cloned()
                .chain(affordance.iter().map(|a| Hint::bare(format!(" · {a}"))))
                .collect(),
        }
    }
}

/// How a footer key badge closes its key: the cells either side of it, which the layout
/// measures and the shell paints. The ends follow the load chips': round caps where the
/// terminal draws them, a blank cell of the same width elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeEnds {
    /// [`CHIP_LEFT_CAP`](crate::layout::CHIP_LEFT_CAP) and
    /// [`CHIP_RIGHT_CAP`](crate::layout::CHIP_RIGHT_CAP), in the badge colour.
    Round,
    /// One blank cell either side, painted on the badge.
    Blank,
    /// No ends: the key alone, under `NO_COLOR`.
    Bare,
}

impl BadgeEnds {
    /// The glyphs that open and close a key, or `None` for [`BadgeEnds::Bare`].
    pub(crate) fn caps(self) -> Option<[&'static str; 2]> {
        use crate::layout::{CHIP_LEFT_CAP, CHIP_RIGHT_CAP, CHIP_SQUARE_CAP};
        match self {
            Self::Round => Some([CHIP_LEFT_CAP, CHIP_RIGHT_CAP]),
            Self::Blank => Some([CHIP_SQUARE_CAP, CHIP_SQUARE_CAP]),
            Self::Bare => None,
        }
    }

    /// The cells both ends take, measured over the glyphs [`caps`](Self::caps) draws.
    fn cells(self) -> usize {
        self.caps().map_or(0, |caps| {
            caps.iter().map(|cap| UnicodeWidthStr::width(*cap)).sum()
        })
    }
}

/// The spaces between two key badges.
pub(crate) const BADGE_GAP: usize = 3;

/// The drawn width of one badge: its key between its `ends`, a space, then its label. A hint
/// that is not a key measures as [`hint_width`] does.
fn badge_width(hint: &Hint, ends: BadgeEnds) -> usize {
    match hint {
        Hint::Key { .. } => hint_width(hint) + ends.cells(),
        _ => hint_width(hint),
    }
}

/// The badges that fit `width`: while the row is wider and holds more than one, the rightmost
/// key that is not the help key goes, so `? help` is dropped last of all and the way into
/// every key stays on screen. A lone badge too wide for `width` is kept for the caller to clip.
pub(crate) fn fit_badges(keys: &[Hint], width: usize, ends: BadgeEnds) -> Vec<Hint> {
    let row_width = |keys: &[Hint]| {
        keys.iter().map(|h| badge_width(h, ends)).sum::<usize>()
            + BADGE_GAP * keys.len().saturating_sub(1)
    };
    let is_help = |h: &Hint| matches!(h, Hint::Key { label, .. } if label == HELP_LABEL);
    let mut kept = keys.to_vec();
    while kept.len() > 1 && row_width(&kept) > width {
        let Some(last) = kept.iter().rposition(|h| !is_help(h)) else {
            break;
        };
        kept.remove(last);
    }
    kept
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
            Hint::Note { glyph, label, .. } => {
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
        crate::layout::list_view(&m, m.started, keys).footer.hints()
    }

    /// The production **group-header** footer against `keys`: a two-member group, one member
    /// idle so every fan-out operator key is live, selected on its header row, folded or open.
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
        crate::layout::list_view(&m, m.started, keys).footer.hints()
    }

    /// The production **queue-lane** footer against `keys`: a service on a lane, so the board
    /// grows its `Queues` section, with the cursor stepped onto the lane row (`G` — the lane
    /// rows are the last thing on the board).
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
        crate::layout::list_view(&m, m.started, keys).footer.hints()
    }

    /// Every footer that is categorised, the run view's split footer on each pane, with its
    /// measured **band edges**: the widths at which the 3-, 2- and 1-row rung first fits. One
    /// table, so a label change re-baselines every rung test in one edit — and so a drifting
    /// label fails loudly rather than silently re-shaping a footer.
    fn bands() -> Vec<(String, Vec<Hint>, [usize; 3])> {
        let mut arms = Vec::new();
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

    /// The rows of `footer` at `width` — the ladder's rung.
    fn rung(footer: &[Hint], width: usize) -> Option<usize> {
        grid_rows(footer, width).map(|rows| rows.len())
    }

    /// The rendered text of each grid row — what the shell paints, read back flat.
    fn grid_text(hints: &[Hint], width: usize) -> Vec<String> {
        grid_rows(hints, width)
            .expect("the footer grids at this width")
            .iter()
            .map(|row| render_text(row))
            .collect()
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
    /// footer on every arm, under each lens and in every state a card can wear, the info
    /// footer, the run view's split footer and the log pane's nav hints in both follow states,
    /// and every `?` legend — a drained one included.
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
            (
                "busy lens".to_owned(),
                list_footer_in(keys, |m| {
                    m.cards[0].badge = Badge::Busy;
                    m.apply_intent(UiIntent::FilterBusyToggle);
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
    fn fit_badges_drops_from_the_right_and_keeps_help_last() {
        // On the production service footer, at each edge of each count: a width one short of
        // a row drops its rightmost key that is not `? help`, so `x` goes, then `Enter`, then
        // `o`, then `t`, and the help key is kept even when it alone does not fit. A round cap
        // measures like a blank end, one cell, and no ends take two fewer cells a badge.
        let keys = list_footer(|_| {});
        let labels = |kept: &[Hint]| -> Vec<String> {
            kept.iter()
                .map(|h| match h {
                    Hint::Key { label, .. } => label.clone(),
                    other => panic!("a badge row holds keys only: {other:?}"),
                })
                .collect()
        };
        let counts = [
            vec!["run now", "output", "peek", "stop", "help"],
            vec!["run now", "output", "peek", "help"],
            vec!["run now", "output", "help"],
            vec!["run now", "help"],
            vec!["help"],
        ];
        for (ends, edges) in [
            (BadgeEnds::Blank, [61, 50, 35, 22]),
            (BadgeEnds::Round, [61, 50, 35, 22]),
            (BadgeEnds::Bare, [51, 42, 29, 18]),
        ] {
            for (i, edge) in edges.into_iter().enumerate() {
                assert_eq!(
                    labels(&fit_badges(&keys, edge, ends)),
                    counts[i],
                    "{ends:?} at {edge}"
                );
                assert_eq!(
                    labels(&fit_badges(&keys, edge - 1, ends)),
                    counts[i + 1],
                    "{ends:?} at {}",
                    edge - 1
                );
            }
            assert_eq!(
                labels(&fit_badges(&keys, 5, ends)),
                ["help"],
                "{ends:?} at 5"
            );
        }

        // With the help key unbound the same rule drops from the right.
        let unhelped: Vec<Hint> = keys
            .iter()
            .filter(|h| !matches!(h, Hint::Key { label, .. } if label == HELP_LABEL))
            .cloned()
            .collect();
        assert_eq!(
            labels(&fit_badges(&unhelped, 40, BadgeEnds::Blank)),
            ["run now", "output", "peek"],
            "`x` goes first with no help key"
        );
        assert_eq!(
            labels(&fit_badges(&unhelped, 5, BadgeEnds::Blank)),
            ["run now"],
            "the leftmost key is the last one kept"
        );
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
            (view, "help, grouped", "v Flat view", "F Flat view"),
            (view, "help, flat", "v Grouped view", "F Grouped view"),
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
        // wide glyph, a non-ASCII namespaced name) rides the key after it as one unbroken
        // run, a trailing one (the `(esc)` affordance) stays welded to the key before it, and
        // no hint is dropped or split in between.
        let leading = Hint::bare("🚀 lunchbox.stäubchen-north · ");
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
                "🚀 lunchbox.stäubchen-north · x stop",
                "r restart",
                "q quit · /dep (esc)"
            ]
        );
        assert_eq!(rows.concat(), hints, "no hint dropped or split");
    }

    #[test]
    fn break_is_invisible_to_the_flat_projection() {
        // The seam markers cost the flat fallback nothing: at every width, over the marked-up
        // footers that actually ship (the run view's, on both panes and both follow states),
        // the wrap and the render are what they would be with no markers at all.
        for (focus, following) in [
            (Pane::Tree, false),
            (Pane::Tree, true),
            (Pane::Log, false),
            (Pane::Log, true),
        ] {
            let footer = crate::treeview::split_footer(focus, following, None, stock());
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
        // The target shape, byte for byte, on the log pane's footer: navigate · frame · daemon
        // down three columns, and nothing else. The nav category is five cells against a rung
        // of three, so it spills its last two into a sibling column at the ordinary 2-space gap.
        let log = crate::treeview::split_footer(Pane::Log, false, None, stock());
        assert_eq!(
            grid_text(&log, 55),
            [
                "k/j or ↑↓ scroll  g/G top/bot    Tab tree    o/Esc back",
                "Ctrl+U/D ½page    f follow ○     s scope     ? help",
                "PgUp/PgDn page                               q quit",
            ]
        );
        // A middling terminal takes the two-row rung: the same categories, still read *down*
        // then right, now spilling into more sibling columns.
        assert_eq!(
            grid_text(&log, 78),
            [
                "k/j or ↑↓ scroll  PgUp/PgDn page  f follow ○    Tab tree    o/Esc back  q quit",
                "Ctrl+U/D ½page    g/G top/bot                   s scope     ? help",
            ]
        );
        // A wide one collapses the whole legend onto a single line.
        assert_eq!(
            grid_text(&log, 124),
            [
                "k/j or ↑↓ scroll  Ctrl+U/D ½page  PgUp/PgDn page  g/G top/bot  f follow ○    Tab tree  s scope    o/Esc back  ? help  q quit",
            ]
        );
        // No row pays for a trailing spacer, on any rung.
        for width in [55, 78, 124] {
            for row in grid_text(&log, width) {
                assert_eq!(row, row.trim_end(), "no trailing whitespace: {row:?}");
            }
        }
    }

    #[test]
    fn the_grid_is_byte_identical_within_a_band_and_steps_at_its_edges() {
        // Resizing moves nothing *within a band*: the gutters are constants, so the same grid
        // renders at 55 and at 77. It steps at the band edge — 78 is a different, shorter and
        // wider shape — and holds still again until the next one. One column narrower than the
        // narrowest band there is no grid at all; the caller hides the hotkeys.
        let footer = crate::treeview::split_footer(Pane::Log, false, None, stock());
        for band in [[55, 66, 77], [78, 100, 123], [124, 200, 240]] {
            let at_edge = grid_rows(&footer, band[0])
                .unwrap_or_else(|| panic!("the log grid fits {}", band[0]));
            for width in band {
                assert_eq!(
                    grid_rows(&footer, width).as_ref(),
                    Some(&at_edge),
                    "the grid is width-stable across the band {band:?}, at {width}"
                );
            }
        }
        // Each edge is a genuine step: strictly fewer hotkey rows, and a shape that differs.
        for (below, at) in [(77, 78), (123, 124)] {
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
            grid_rows(&footer, 54),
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
    fn grid_rows_lays_each_footer_shape() {
        // One literal grid per shape the footer can take. A long category (the log pane's five
        // nav hints) continues in a sibling column at the ordinary two-space gap, the
        // four-space gutter kept for the next category's seam, and a short one leaves its
        // column's lower cells blank, absorbed into the pad so every rail holds. A footer with
        // no seam at all — the list's five keys, the info view's globals, a flash, the filter
        // prompt — never grids; it keeps the flat wrap.
        type Case = (&'static str, Vec<Hint>, usize, Option<Vec<String>>);
        let idle = |rows: &[&str]| rows.iter().map(ToString::to_string).collect::<Vec<_>>();
        let log = crate::treeview::split_footer(Pane::Log, false, None, stock());
        let tree_footer = crate::treeview::split_footer(Pane::Tree, false, None, stock());
        let typing = list_footer(|m| {
            m.apply_intent(UiIntent::FilterBegin);
            for c in "dép".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
        });
        let filtered = list_footer(|m| {
            m.apply_intent(UiIntent::FilterBegin);
            for c in "stäub".chars() {
                m.apply_intent(UiIntent::FilterPush(c));
            }
            m.apply_intent(UiIntent::FilterConfirm);
        });
        let flash = vec![Hint::bare("Config reloaded - no changes")];
        let cases: Vec<Case> = vec![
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
                "the tree pane",
                tree_footer,
                80,
                Some(idle(&[
                    "j/k move             g/G top/frontier    Tab log          o/Esc back",
                    "Enter toggle         f follow ○          s node output    ? help",
                    "h/l collapse/expand                                       q quit",
                ])),
            ),
            ("the list footer", list_footer(|_| {}), 80, None),
            ("the list footer under a lens", filtered, 80, None),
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
        // Grid ↔ flat parity, over every categorised footer, and on **every rung** of each
        // one's ladder: the cells the grid paints are exactly the hints the flat wrap paints,
        // same multiset, no cell invented and none lost to a spilled column.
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
    fn no_categorised_footer_carries_a_bare() {
        // The invariant `grid_rows` rests on: a categorised footer is keys and seams alone.
        // A `Bare` or a `Note` would be laid down a column as one more cell, so prose would
        // set a column's width. `bands()` is every footer that is categorised, so walking it
        // is the whole guard.
        for (name, footer, _) in bands() {
            for hint in &footer {
                assert!(
                    matches!(hint, Hint::Key { .. } | Hint::Break),
                    "{name} carries a non-key cell the grid would lay down a column: {hint:?}"
                );
            }
        }
    }

    #[test]
    fn hidden_rows_keeps_only_the_help_key() {
        // The ceiling's shape, on every categorised footer: one row carrying the help hint
        // alone — the way *into* the hotkeys — and no other key at all.
        for (name, footer, _) in bands() {
            let rows = hidden_rows(&footer).unwrap_or_else(|| panic!("{name} is categorised"));
            assert_eq!(
                rows,
                [[Hint::key("?", HELP_LABEL)]],
                "{name} hides down to help"
            );
        }
        // An uncategorised footer never reaches the hide shape — it keeps the flat wrap.
        for footer in [
            vec![Hint::bare("Config reloaded - no changes")],
            list_footer(|_| {}),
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
        let rebound = crate::treeview::split_footer(Pane::Log, false, None, Keys::from(&keymap));
        let rows = hidden_rows(&rebound).expect("the rebound footer is categorised");
        match rows.last().expect("the help row").as_slice() {
            [Hint::Key { keys, label, .. }] => {
                assert_eq!(label, HELP_LABEL);
                assert_ne!(keys, "?", "the rebound glyph, not the default: {rows:?}");
            }
            other => panic!("the last row is the help key alone, got {other:?}"),
        }
        // A footer whose help action is unbound has nothing left to keep, so the hide shape is
        // empty rather than a blank filler row.
        let helpless: Vec<Hint> = crate::treeview::split_footer(Pane::Log, false, None, stock())
            .into_iter()
            .filter(|h| !matches!(h, Hint::Key { label, .. } if label == HELP_LABEL))
            .collect();
        assert_eq!(
            hidden_rows(&helpless),
            Some(vec![]),
            "no help hint, no rows"
        );
    }
}
