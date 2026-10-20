//! **Pure** info/detail-view layout (ADR-0030): a [`DashboardModel`] in the info view
//! → a neutral [`InfoView`] the shell turns into `ratatui` widgets.
//!
//! No TTY, no clock, and **no `ratatui` types**: the detail rows are plain
//! `(label, value)` pairs the shell owns all alignment/styling for (the ADR-0024
//! boundary), so the whole thing is unit-tested without a terminal (mirroring
//! [`crate::logview`] for the log view). The info view is a **static** detail page —
//! no scrollback, no scrollbar — so it is simpler than the log view.

use std::time::{Duration, Instant};

use crate::keys::{act, Keys};
use crate::layout::{format_elapsed, format_tokens};
use crate::legend::Hint;
use crate::model::{Badge, CardModel, DashboardModel, POISON_RECOVERY};

/// Seconds in a day — the modulus the wall-clock projection wraps on (ADR-0034).
const SECS_PER_DAY: u32 = 86_400;

/// The header on the full-width `About` band (ADR-0030 amendment, 2026-09-01). Hoisted so
/// the shell that draws it and the Title-case drift guard read one source, the way every
/// other info-view header does.
pub(crate) const ABOUT_HEADER: &str = "About";

/// How many rows the `About` band wraps to before it elides. Two: the band is one
/// sentence, and the info page's height budget is already tight (a one-line band costs 3
/// body rows, a two-line one 4).
pub(crate) const ABOUT_MAX_ROWS: usize = 2;

/// One labelled group of detail rows in the info view (ADR-0030): a Title-case section
/// `header` followed by its laid-out [`Row`]s. The shell draws each section as a bordered
/// panel with the header riding its top border (the k9s/lazygit look), pads each `Field`
/// label to **this panel's own** widest label so its values line up independently, and lays a
/// `Pair`'s two short scalars two-up on one line. Purely `String` — no `ratatui` type leaks
/// into the pure core (the ADR-0024 boundary), so it is unit-tested without a terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The section header, one of `Overview` / `Trigger` / `Activity` / `Usage` / `Health`.
    pub header: String,
    /// The section's laid-out detail rows.
    pub rows: Vec<Row>,
}

/// One laid-out row in an info-view [`Section`]: either a single labelled field on its own
/// line, or two short scalar fields paired two-up on one line (the Usage counters), so the
/// page reads as a laid-out detail card rather than one field per line. Purely `String` — no
/// `ratatui` type — so the pure core stays terminal-free (the ADR-0024 boundary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    /// A single `(label, value)` field on its own line — the value aligned to its panel's own
    /// label column.
    Field((String, String)),
    /// Two `(label, value)` cells paired two-up on one line (short scalars, e.g. the Usage
    /// `Runs`/`Tokens` counters), so the page stays compact.
    Pair([(String, String); 2]),
}

impl Row {
    /// This row's 1–2 `(label, value)` cells, in display order — the flat cell stream both
    /// the value-lookup surface ([`InfoView::rows`]) and the render walk, so a `Pair`'s two
    /// scalars are found by label exactly like a `Field`.
    pub fn cells(&self) -> &[(String, String)] {
        match self {
            Row::Field(cell) => std::slice::from_ref(cell),
            Row::Pair(cells) => cells,
        }
    }
}

/// The neutral info/detail view (ADR-0030): a title bar, the grouped detail
/// [`Section`]s, and a footer of info-view keys. The shell pins the title/footer, draws
/// each section header, and renders the rows (aligned `label  value`) between them. The
/// `State` row's value carries a badge-consistent accent (`state_badge`) — the one
/// colored accent on the page; every other row is neutral.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoView {
    /// The title-bar text: `afkd › <name> · <state>`.
    pub title: String,
    /// The service's own sentence (its `description` key) for the full-width `About` band
    /// above the panel grid, or `None` when the service names none — then no band is drawn
    /// and no row is spent on it. Deliberately **not** a [`Section`]: the band is not a
    /// row, so ADR-0034 §C's locked row set is untouched. Raw and unwrapped — the shell
    /// hands the width to [`wrap_about`], which keeps this side terminal-free.
    pub about: Option<String>,
    /// The grouped detail sections, in display order (Overview → Health).
    pub sections: Vec<Section>,
    /// The detailed service's badge — the accent the shell layers on the `State` row value
    /// (via `badge_style`), so no `ratatui`/`Color` type leaks into the pure core.
    pub state_badge: Badge,
    /// The footer of info-view keybindings.
    pub footer: Vec<Hint>,
}

impl InfoView {
    /// Flatten every section's rows into one label→value stream — the section-aware value
    /// lookup the pure tests and the [`crate::layout`] poisoned-recovery parity test use, so a
    /// `(label, value)` can be found regardless of which section owns it.
    pub fn rows(&self) -> impl Iterator<Item = &(String, String)> {
        self.sections
            .iter()
            .flat_map(|s| s.rows.iter().flat_map(Row::cells))
    }
}

/// Lay the info view out into a neutral [`InfoView`] (ADR-0030). `now` is the shell's
/// tick clock (mirroring [`log_view`](crate::logview::log_view)'s hand-off): the total
/// run time is the cumulative **completed**-run `busy_total` *plus* the live remainder
/// of any still-in-flight run, so a long-running service mid-run reads an honest
/// running total rather than `0s`. Returns `None` when the model is not in the info view
/// or the detailed service is unknown. `keys` is the effective keymap the footer sources
/// its glyphs from (keybindings slice 3), handed in as data like `now`.
pub(crate) fn info_view(model: &DashboardModel, now: Instant, keys: Keys<'_>) -> Option<InfoView> {
    let card = model.info_card()?;

    let title = format!("afkd › {} · {}", card.name, card.badge.label());

    // Total run time = completed-run wall time + the live tail of an in-flight run, so
    // a busy service is not summarized as `0s` (impl-feedback #3). `saturating_*` keeps a
    // backwards clock from underflowing.
    let total_run_time = match card.in_flight_since {
        Some(since) => card.busy_total + now.saturating_duration_since(since),
        None => card.busy_total,
    };

    // **Overview** — who the service is and when it runs, at a glance: the accented state
    // phrase, its dashboard group, its `queue` exclusion lane when it joined one, and the live
    // next-run countdown (`Next run`, the same datum the list `Next` cell shows, routed through
    // the one `format_elapsed` formatter). The `Icon` row is intentionally gone — the diamond
    // already rides the list row and is not detail worth a line. The trigger block is its own
    // **Trigger** section now (below), so these at-a-glance scalars no longer sit level with
    // loose config keys.
    let overview = Section {
        header: "Overview".to_string(),
        rows: overview_rows(card, model, now),
    };

    // **Trigger** — the trigger kind + its structured config, pulled out of Overview into a
    // block of its own so the config keys read as one trigger group, not loose Overview fields.
    let trigger = Section {
        header: "Trigger".to_string(),
        rows: trigger_rows(card),
    };

    // **Activity** — the timing rows (`Started`/`Last run`, ADR-0034) projected from the
    // wall-clock anchor, plus the two run-time totals: the typical run (`Avg run time`) and the
    // running total that folds the live in-flight tail. The average sits *with* the timings it
    // belongs to rather than compressed into the Usage box's `Stats` cell, and both route
    // through the one `format_elapsed`, so the two durations are spelled identically at every
    // tier. Both read the daemon's whole run history (seeded on attach), so the page cannot
    // show a lifetime average above a session `Total run time` of `0s`.
    let activity = Section {
        header: "Activity".to_string(),
        rows: vec![
            Row::Field(("Started".to_string(), started_phrase(card, model, now))),
            Row::Field(("Last run".to_string(), last_run_phrase(card, model, now))),
            Row::Field((
                "Avg run time".to_string(),
                avg_run_phrase(card.runs, card.fail, card.ok_busy_total),
            )),
            Row::Field(("Total run time".to_string(), format_elapsed(total_run_time))),
        ],
    };

    // **Usage** — the counters (runs, tokens, cost) plus one derived `Stats` row the flat view
    // lacked: the ok/fail success rate, a cheap fold of the existing counters. The average run
    // time it used to share this cell with has its own Activity row above, where the timings
    // live. The four short scalars pair two-up (`Runs`/`Tokens`, then `Cost`/`Stats`) so the
    // section reads as a laid-out card and reclaims two body rows. A never-run (or non-agent)
    // service reads a calm `0` / `$0.00` / `n/a`.
    let usage = Section {
        header: "Usage".to_string(),
        rows: vec![
            Row::Pair([
                ("Runs".to_string(), card.runs.to_string()),
                ("Tokens".to_string(), format_tokens(card.tokens_total)),
            ]),
            Row::Pair([
                ("Cost".to_string(), format!("${:.2}", card.cost_total)),
                ("Stats".to_string(), stats_phrase(card.runs, card.fail)),
            ]),
        ],
    };

    // **Health** — the fault signals. `Failures` is the per-run fault count; this detail
    // page is the lone place afkd's swallowed-trigger `Diagnostics` count is surfaced, on its
    // own explicitly-labelled row, so the two signals stay distinct without making a healthy
    // service read as broken in the list (ADR-0030 §B). The conditional `Config` (orphan) and
    // `Recovery` (poisoned) rows append here when present.
    let mut health = Section {
        header: "Health".to_string(),
        rows: vec![
            Row::Field(("Failures".to_string(), card.fail.to_string())),
            Row::Field((
                "Diagnostics (swallowed)".to_string(),
                card.errors.to_string(),
            )),
            Row::Field((
                "Last error".to_string(),
                card.last_error
                    .clone()
                    .unwrap_or_else(|| "none".to_string()),
            )),
            Row::Field((
                "Sandbox".to_string(),
                sandbox_label(card.confined).to_string(),
            )),
        ],
    };

    // The ADR-0028 reconcile state, only when the service was orphaned (removed but still
    // running). A healthy service has no `Config` row, so the fixed-label contract sees it
    // only when present; the value sentence is actionable and lowercase.
    if card.orphan {
        health.rows.push(Row::Field((
            "Config".to_string(),
            "orphan - removed from config; restart to stop, or re-add it".to_string(),
        )));
    }

    // A force-abandoned (poisoned) `Crashed` service is the lone unstartable crash: while its
    // leaked thread runs it can't be re-armed, so `[s]` and `[r]` are both gated off
    // (Decision 2). This row states why the missing keys are correct and what lifts the gate
    // — that thread finishing, which reclaims the service with no daemon restart — in the
    // same wording as the force-abandon modal (`shell.rs`) so the surfaces agree. Independent of
    // the orphan branch (the two facts are orthogonal). `poisoned ⟹ Crashed`, so no badge
    // guard is needed; a plain init-fault crash stays re-armable and has no Recovery row.
    if card.poisoned {
        health.rows.push(Row::Field((
            "Recovery".to_string(),
            POISON_RECOVERY.to_string(),
        )));
    }

    Some(InfoView {
        title,
        // The card's own sentence, when it has one. Empty ⇒ `None` ⇒ no band: the same
        // "empty means absent" key the conditional `Queue` row folds on, so a husk card
        // (which carries no config metadata) draws nothing rather than an empty box.
        about: (!card.description.is_empty()).then(|| card.description.clone()),
        sections: vec![overview, trigger, activity, usage, health],
        state_badge: card.badge,
        footer: footer(keys, model.flash_message(now).as_deref()),
    })
}

/// Wrap the `About` band's sentence to at most [`ABOUT_MAX_ROWS`] rows of `width` display
/// cells, greedy word wrap; when text is left over, the leftover words are re-joined onto
/// the last row and that row is ellipsized through [`treeview::truncate_width`], so the `…`
/// appears exactly when something was lost. Every emitted row goes through the same
/// truncation (identity when it fits), so a single word wider than the band elides rather
/// than overflowing its panel.
///
/// Width is **display** width, not `chars`, so a CJK or emoji sentence breaks where it
/// paints. A zero `width` or a whitespace-only text yields no rows at all and the shell
/// then draws no band. **Pure** — the width is data, exactly as
/// [`legend::wrap_hints`](crate::legend) takes it for the footer, so this is unit-tested
/// without a terminal.
///
/// [`treeview::truncate_width`]: crate::treeview
pub(crate) fn wrap_about(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthStr;

    // Validation forbids control characters, so `split_whitespace` loses nothing but runs
    // of spaces — there are no newlines or tabs to preserve.
    let words: Vec<&str> = text.split_whitespace().collect();
    if width == 0 || words.is_empty() {
        return Vec::new();
    }

    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut leftover: Vec<&str> = Vec::new();
    for (i, word) in words.iter().enumerate() {
        // The cost of appending: the word, plus the separating space when the row is
        // already non-empty.
        let addition = UnicodeWidthStr::width(*word)
            + usize::from(!current.is_empty())
            + UnicodeWidthStr::width(current.as_str());
        if current.is_empty() || addition <= width {
            if !current.is_empty() {
                current.push(' ');
            }
            current.push_str(word);
            continue;
        }
        // The word does not fit: close the row. If that was the last row we may draw,
        // everything from here on rides it and gets elided away.
        if rows.len() + 1 == ABOUT_MAX_ROWS {
            leftover = words[i..].to_vec();
            break;
        }
        rows.push(std::mem::take(&mut current));
        current.push_str(word);
    }
    if !leftover.is_empty() {
        current.push(' ');
        current.push_str(&leftover.join(" "));
    }
    rows.push(current);
    rows.iter()
        .map(|row| crate::treeview::truncate_width(row, width))
        .collect()
}

/// The `Group` row value (ADR-0066): the card's dashboard group, or `top-level` for an
/// empty group (an un-namespaced service is a top-level row, not a bucket header — the same
/// empty == top-level convention the tree view folds on).
fn group_label(card: &CardModel) -> String {
    if card.group.is_empty() {
        "top-level".to_string()
    } else {
        card.group.clone()
    }
}

/// The Overview section's rows (ADR-0030): the `State`/`Group`/`Next run` at-a-glance
/// scalars, plus the conditional `Queue` lane between the two bucket rows. The trigger block
/// moved out to its own [`trigger_rows`] section, so Overview holds only these — no
/// variable-length key list to shift them.
fn overview_rows(card: &CardModel, model: &DashboardModel, now: Instant) -> Vec<Row> {
    let mut rows = vec![
        Row::Field(("State".to_string(), state_phrase(card, model, now))),
        Row::Field(("Group".to_string(), group_label(card))),
    ];
    // The `queue NAME` lane, only when the service joined one — a lane-less service is the
    // common case and a `none` row would be noise (the `Config`/`Recovery` shape below). The
    // value is the daemon's **resolved** canonical name, rendered verbatim: two cards reading
    // the same string are provably on the same lane. It sits under `Group` so the namespace
    // bucket and the exclusion bucket read as a pair. The lane carries the **level** it
    // waits at as a parenthetical (`ops::heavy (high)`, the shape `Next run`/`Last run`
    // already use), because a place on a lane is the pair: the level is what decides when a
    // waiting service actually gets its turn, so it is the fact that explains a long
    // `Queued` dwell. Shown for `normal` too — a bare `queue NAME` *is* normal, and hiding
    // it would leave the operator guessing whether the daemon knows the level. A card whose
    // lane is known but whose level is not (wire skew, or a husk that learned its lane from
    // a live `Queued` event) renders the bare lane, with no empty parenthetical.
    //
    // The lane's **parallelism** — how many runs it admits at once — follows on a ` · `
    // suffix, because it is the operator's aim before pressing `+`/`-`: the keys send an
    // absolute target computed from this very number. It is the daemon's *live* width, not
    // the declared one, so a lane widened at runtime reads what it currently is. A card whose
    // daemon sent **none** (wire skew, or a lane with no live slot) renders the bare lane with
    // no trailing separator, exactly as a missing level renders no parenthetical. A width of
    // `0` is not that case — it is a width the lane holds, so it reads `· parallelism 0`
    // (ADR-0079 §2h).
    if !card.queue.is_empty() {
        let mut lane = if card.queue_priority.is_empty() {
            card.queue.clone()
        } else {
            format!("{} ({})", card.queue, card.queue_priority)
        };
        if let Some(parallelism) = card.queue_parallelism {
            lane.push_str(&format!(" · parallelism {parallelism}"));
        }
        rows.push(Row::Field(("Queue".to_string(), lane)));
    }
    rows.push(Row::Field((
        "Next run".to_string(),
        next_run_phrase(card, model, now),
    )));
    rows
}

/// The Trigger section's rows (ADR-0030): the trigger **kind** on a `Kind` row, then the
/// **structured** config keys. The sub-field labels are **prettified** to sentence case
/// ([`pretty_key`]) so they read like every other Title-case field label (`docs/tui-style.md`),
/// not raw `snake_case`; a URL-shaped value (a board link) is trimmed to its meaningful tail
/// ([`trim_url_tail`]) so a long link does not dominate the panel — the render layer
/// width-ellipsizes whatever is still too wide.
fn trigger_rows(card: &CardModel) -> Vec<Row> {
    if card.trigger_fields.is_empty() {
        // Fallback: no structured fields (older daemon or a bare-kind trigger) → the flat line.
        return vec![Row::Field((
            "Kind".to_string(),
            card.trigger_detail.clone(),
        ))];
    }
    let mut rows = vec![Row::Field(("Kind".to_string(), trigger_kind(card)))];
    for (key, value) in &card.trigger_fields {
        rows.push(Row::Field((pretty_key(key), trim_url_tail(value))));
    }
    rows
}

/// Prettify a raw config key to a sentence-case field label: `_`→space and the first char
/// upper-cased (`pick_from`→`Pick from`, `require_member`→`Require member`, `board`→`Board`),
/// so a trigger sub-label reads like every other Title-case label instead of raw `snake_case`.
/// Only the first character is touched — an already-lowercase remainder is a word, not an
/// acronym, so `poll_interval`→`Poll interval` (not `Poll Interval`).
fn pretty_key(key: &str) -> String {
    let spaced = key.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => spaced,
    }
}

/// Returns the value unchanged when it carries no `://` scheme, or when the URL has no path
/// after the host (nothing to trim). Lossy on purpose, like the other pure info formatters
/// (`format_elapsed`/`format_tokens`); the render layer then width-ellipsizes whatever remains
/// over-long inside its panel.
fn trim_url_tail(value: &str) -> String {
    if let Some(scheme) = value.find("://") {
        let host_start = scheme + 3;
        if let Some(slash) = value[host_start..].find('/') {
            return format!("…{}", &value[host_start + slash..]);
        }
    }
    value.to_string()
}

/// The bare trigger **kind** for the structured `Trigger` row — the leading segment of the
/// flat `trigger_detail` (`"kanban · board …"` → `"kanban"`), which the app always builds as
/// `<kind>` + ` · <key> <value>` pairs, so the two projections name the same kind by
/// construction. Falls back to the whole string when it carries no ` · ` separator.
fn trigger_kind(card: &CardModel) -> String {
    card.trigger_detail
        .split(" · ")
        .next()
        .unwrap_or(&card.trigger_detail)
        .to_string()
}

/// The `Next run` row value (ADR-0070): the parked service's next-run moment as
/// `HH:MM (in <countdown>)` — the wall-clock time projected from the launch anchor plus the
/// two-unit countdown [`format_elapsed`] renders, so the info countdown and the list
/// `Next` cell are one formatter by construction (no divergent variant). Shown **only**
/// for an `Idle` card carrying a live `next_run_at` (mirroring the list `next_cell` gate);
/// every other case — running, stopped, crashed, or a no-schedule idle — reads `none`.
fn next_run_phrase(card: &CardModel, model: &DashboardModel, now: Instant) -> String {
    match card.next_run_at {
        Some(deadline) if card.badge == Badge::Idle => {
            let at = format_hm(time_of_day_secs(model, deadline));
            let countdown = format_elapsed(deadline.saturating_duration_since(now));
            format!("{at} (in {countdown})")
        }
        _ => "none".to_string(),
    }
}

/// The derived `Stats` row value: the ok/fail **success rate** over the daemon's whole run
/// history as `"<pct>% ok"` (e.g. `"75% ok"`). A service with no run on record reads a calm
/// `"n/a"` — no runs to derive from. The rate is `(runs - failures) * 100 / runs`, both sides
/// seeded off the wire; `saturating_sub` because a peer's counters are not an invariant this
/// client can enforce, so an impossible `failures > runs` reads `0% ok` rather than panicking.
/// The average run time this cell used to carry lives on its own Activity row
/// ([`avg_run_phrase`]), beside the timings it belongs with.
fn stats_phrase(runs: u64, fail: u64) -> String {
    if runs == 0 {
        return "n/a".to_string();
    }
    let pct = runs.saturating_sub(fail) * 100 / runs;
    format!("{pct}% ok")
}

/// The `Avg run time` row value: the **mean wall time of a successful run** over the daemon's
/// whole run history — `ok_busy_total / (runs - fail)` — formatted through the same
/// [`format_elapsed`] as `Total run time`, so the two durations are spelled identically at
/// every tier.
///
/// So a service whose every recorded run failed reads `"n/a"`, never a misleading `0s` — as
/// does one with no runs at all. `saturating_sub` for the same reason [`stats_phrase`] uses it:
/// both sides arrive off the wire, and an impossible `fail > runs` must read `"n/a"`, not
/// panic. Completed runs only — a still-in-flight run's live tail is not counted here (it lives
/// on `Total run time`).
fn avg_run_phrase(runs: u64, fail: u64, ok_busy_total: Duration) -> String {
    let ok = runs.saturating_sub(fail);
    if ok == 0 {
        return "n/a".to_string();
    }
    // The divisor arrives off the wire, so clamp rather than `as u32`: a count past `u32::MAX`
    // cannot happen on a real daemon, but a truncating cast could wrap one to a zero divisor.
    format_elapsed(ok_busy_total / u32::try_from(ok).unwrap_or(u32::MAX))
}

/// The sandbox/scope label for the info view's `sandbox` row (bonus context): whether
/// the service applies an `in_sandbox`/`in_worktree` scope (ADR-0024 §0.5), seeded from
/// config and never probed.
fn sandbox_label(confined: bool) -> &'static str {
    if confined {
        "scoped"
    } else {
        "host"
    }
}

/// The `State` row phrase for `card`'s current badge (ADR-0034 §4), one of four
/// families keyed off the badge:
/// - **active/transitional** (`Starting`/`Idle`/`Stopping`) →
///   `<Word> for <elapsed>`;
/// - **in flight** (`Busy`) → `Busy <elapsed> (running)`;
/// - **terminal** (`Stopped`/`Crashed`) → `<Word> since <HH:MM> (<elapsed> ago)`, the
///   wall-clock moment the service settled, at minute precision.
///
/// `<elapsed>` is always the time in the current state (`now − state_entered_at`),
/// falling back to the model launch instant if the anchor is somehow unset — the same
/// anchor the list's `State` cell reads for this badge, so the two surfaces cannot drift.
///
/// A **multi-copy family**'s row describes the service once, so its `State` row is the
/// family's breakdown instead — `3 copies: 2 busy, 1 idle` ([`crate::family::copies_breakdown`]).
fn state_phrase(card: &CardModel, model: &DashboardModel, now: Instant) -> String {
    if let Some(count) = &card.family {
        return crate::family::copies_breakdown(count);
    }
    let entered = card.state_entered_at.unwrap_or(model.started);
    let elapsed = format_elapsed(now.saturating_duration_since(entered));
    let word = card.badge.label();
    match card.badge {
        Badge::Busy => format!("{word} {elapsed} (running)"),
        Badge::Queued if !card.queue.is_empty() => {
            format!("{word} for {elapsed} (waiting on {})", card.queue)
        }
        Badge::Stopped | Badge::Crashed => {
            let at = format_hm(time_of_day_secs(model, entered));
            format!("{word} since {at} ({elapsed} ago)")
        }
        Badge::Starting | Badge::Idle | Badge::Queued | Badge::Checking | Badge::Stopping => {
            format!("{word} for {elapsed}")
        }
    }
}

/// The `Started` row value (ADR-0034): the service's last (re)start as
/// `HH:MM:SS (<elapsed> ago)`, the wall-clock time projected from the launch anchor and
/// the elapsed since. Falls back to the model launch instant when `started_at` is unset.
fn started_phrase(card: &CardModel, model: &DashboardModel, now: Instant) -> String {
    let at = card.started_at.unwrap_or(model.started);
    let tod = format_hms(time_of_day_secs(model, at));
    let ago = format_elapsed(now.saturating_duration_since(at));
    format!("{tod} ({ago} ago)")
}

/// The `Last run` row value (ADR-0034): the last **completed** run as
/// `HH:MM:SS (<outcome>, <duration>)` — the lowercase `ok`/`failed` word (a compact
/// value, not a status state). A completed run always wins; when there is none but a run
/// is in flight, show the current run as `HH:MM:SS (running, <elapsed>)` — its start time
/// plus the live tail `Total run time` folds from the same `in_flight_since` seam — so a
/// service running its first run never reads `none`. Only a never-run idle service reads
/// `none`.
fn last_run_phrase(card: &CardModel, model: &DashboardModel, now: Instant) -> String {
    match card.last_run {
        Some(run) => {
            let at = format_hms(time_of_day_secs(model, run.at));
            format!(
                "{at} ({}, {})",
                run.outcome.word(),
                format_elapsed(run.duration)
            )
        }
        None => match card.in_flight_since {
            Some(since) => {
                let at = format_hms(time_of_day_secs(model, since));
                let elapsed = format_elapsed(now.saturating_duration_since(since));
                format!("{at} (running, {elapsed})")
            }
            None => "none".to_string(),
        },
    }
}

/// The time of day (seconds since local midnight) at instant `t`, projected **purely**
/// from the launch anchor (`started_tod`) plus the monotonic delta since `started`
/// (ADR-0034). No clock read — `t` is the shell's `now` (or a stored per-card instant),
/// handed in as data; the result wraps at midnight.
///
/// The projection is signed: a stored anchor can sit *before* `model.started` (a card
/// seeded from the snapshot back-dates its state/activity instants to the daemon's real
/// transition, which predates the attach), so `t < started` projects *backwards* rather
/// than clamping to the launch minute — otherwise a service stopped two hours ago would
/// render the self-contradicting `Stopped since <attach HH:MM> (2h ago)`. Wraps at
/// midnight in both directions.
fn time_of_day_secs(model: &DashboardModel, t: Instant) -> u32 {
    let day = u64::from(SECS_PER_DAY);
    let tod = u64::from(model.started_tod);
    if t >= model.started {
        let delta = t.duration_since(model.started).as_secs();
        ((tod + delta) % day) as u32
    } else {
        // Subtract modulo a day: add a whole day before taking the remainder so a
        // pre-midnight anchor wraps to the previous day's clock instead of underflowing.
        let delta = model.started.duration_since(t).as_secs() % day;
        ((tod + day - delta) % day) as u32
    }
}

/// Format a time of day (seconds since midnight) as `HH:MM:SS` (ADR-0034) — the second
/// precision the `Started` / `Last run` rows show.
fn format_hms(tod: u32) -> String {
    let tod = tod % SECS_PER_DAY;
    format!("{:02}:{:02}:{:02}", tod / 3600, (tod % 3600) / 60, tod % 60)
}

/// Format a time of day (seconds since midnight) as `HH:MM` (ADR-0034) — the minute
/// precision the terminal `State`-row "since" anchor shows.
fn format_hm(tod: u32) -> String {
    let tod = tod % SECS_PER_DAY;
    format!("{:02}:{:02}", tod / 3600, (tod % 3600) / 60)
}

/// The info-view footer (ADR-0030): `i`/`Esc` back to the list, `?` help, `q` quits.
/// Stateless — the info view is a detail page with no scroll/follow surface — but not
/// static: each glyph comes from the effective keymap through [`Keys`], so a rebind shows
/// here too (an unbound action drops its hint).
///
/// A live `flash` replaces the whole footer for its window, as on the list and the run view
/// ([`crate::legend::flash_footer`], the one composer).
fn footer(keys: Keys<'_>, flash: Option<&str>) -> Vec<Hint> {
    if let Some(message) = flash {
        return crate::legend::flash_footer(message);
    }
    [
        keys.hint_all(act::INFO_BACK, "back"),
        keys.hint(act::HELP, "help"),
        keys.hint(act::QUIT, "quit"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::event::ServiceEvent;
    use crate::keys::testkit::{assert_no_literal_key_survives, keymap_of, stock, total_rebind};
    use crate::model::{CardModel, UiIntent, ViewMode};

    /// The info view laid out against the **stock** keymap — what every test that is not
    /// about a rebind wants, so today's default glyphs are what they assert.
    fn info_view_stock(model: &DashboardModel, now: Instant) -> Option<InfoView> {
        info_view(model, now, stock())
    }

    fn five() -> DashboardModel {
        DashboardModel::seed(
            "afkd.conf",
            Instant::now(),
            vec![
                CardModel::seed("deploy_stage", "interval 30s", false),
                CardModel::seed("nightly_docs", "fswatch·docs/", true),
            ],
        )
    }

    /// Open the info view for the selected service.
    fn open_info(m: &mut DashboardModel) {
        m.apply_intent(UiIntent::InfoToggle);
        assert!(matches!(m.ui.view(), ViewMode::Info { .. }));
    }

    #[test]
    fn no_info_view_yields_none() {
        let m = five();
        // Still in the list view → no info layout.
        assert!(info_view_stock(&m, m.started).is_none());
    }

    #[test]
    fn info_view_lists_runs_trigger_total_runtime_and_last_error() {
        let mut m = five();
        let t = m.started;
        // Two runs for deploy_stage, the second failing — runs=2, errors carries 1.
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(5),
            },
            t + Duration::from_secs(5),
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t + Duration::from_secs(10),
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "deploy_stage".into(),
                reason: "deploy boom".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(13),
        );
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        let get = |label: &str| -> String {
            v.rows()
                .find(|(l, _)| l == label)
                .map(|(_, val)| val.clone())
                .unwrap_or_default()
        };
        assert_eq!(get("Kind"), "interval 30s");
        assert_eq!(get("Runs"), "2");
        // The two error counts are disambiguated on their own rows (ADR-0030 §A): one
        // failed run, no swallowed trigger diagnostics.
        assert_eq!(get("Failures"), "1");
        assert_eq!(get("Diagnostics (swallowed)"), "0");
        // 5s + 3s of completed run time → "8s".
        assert_eq!(get("Total run time"), "8s");
        assert_eq!(get("Last error"), "deploy boom");
    }

    #[test]
    fn info_view_groups_into_sections() {
        // AC: the info view renders as grouped sections (not a flat list). The five headers
        // appear in the fixed display order (Trigger now its own section between Overview and
        // Activity), and a known row lands in its expected section.
        let mut m = five();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        let headers: Vec<&str> = v.sections.iter().map(|s| s.header.as_str()).collect();
        assert_eq!(
            headers,
            vec!["Overview", "Trigger", "Activity", "Usage", "Health"]
        );
        let section_of = |label: &str| -> &str {
            v.sections
                .iter()
                .find(|s| s.rows.iter().flat_map(Row::cells).any(|(l, _)| l == label))
                .map(|s| s.header.as_str())
                .unwrap_or("<none>")
        };
        assert_eq!(section_of("Runs"), "Usage");
        assert_eq!(section_of("Failures"), "Health");
        assert_eq!(section_of("Next run"), "Overview");
        assert_eq!(section_of("State"), "Overview");
        // The trigger kind now lives under `Trigger`, not `Overview`.
        assert_eq!(section_of("Kind"), "Trigger");
    }

    #[test]
    fn trigger_config_is_its_own_section_not_overview() {
        // The trigger kind + config keys render under their OWN `Trigger` section, and
        // the Overview section is exactly the at-a-glance scalars — no trigger config key leaks
        // in. The sub-labels are prettified to sentence case (`pick_from`→`Pick from`), not raw
        // `snake_case`. Adversarial values: a URL board and a space-containing `Up for Grabs`
        // pick list; `require_member` is the two-word key that proves the `_`→space prettify.
        let mut m = five();
        m.cards[0].trigger_detail = "kanban · board https://kanban.test/b/abc · \
             pick_from Up for Grabs · require_member self · poll_interval 30s · max_attempts 3"
            .to_string();
        m.cards[0].trigger_fields = vec![
            ("board".into(), "https://kanban.test/b/abc".into()),
            ("pick_from".into(), "Up for Grabs".into()),
            ("require_member".into(), "self".into()),
            ("poll_interval".into(), "30s".into()),
            ("max_attempts".into(), "3".into()),
        ];
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        let labels_of = |header: &str| -> Vec<String> {
            v.sections
                .iter()
                .find(|s| s.header == header)
                .map(|s| {
                    s.rows
                        .iter()
                        .flat_map(Row::cells)
                        .map(|(l, _)| l.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        // The Trigger section carries the `Kind` row + every config key (Title-cased), in order.
        assert_eq!(
            labels_of("Trigger"),
            vec![
                "Kind",
                "Board",
                "Pick from",
                "Require member",
                "Poll interval",
                "Max attempts"
            ]
        );
        // The Overview section is exactly the fixed scalars — no trigger key leaked back in.
        assert_eq!(labels_of("Overview"), vec!["State", "Group", "Next run"]);
        // No sub-label slipped through all-lowercase — checked through the one shared casing
        // guard that also backs `Badge::label`/`Column::label`, so the trigger labels can never
        // drift back to raw `snake_case` (see `docs/tui-style.md`).
        let trigger_labels = labels_of("Trigger");
        let trigger_labels: Vec<&str> = trigger_labels.iter().map(String::as_str).collect();
        crate::legend::assert_title_case_labels(&trigger_labels);
    }

    #[test]
    fn next_run_row_shows_wallclock_and_countdown() {
        // AC (new detail the flat view lacked): an armed `Idle` service carrying a live
        // next-run deadline reads `HH:MM (in <countdown>)` — the wall-clock projected from the
        // launch anchor plus the two-unit countdown the list `Next` cell uses.
        let mut m = five();
        let t = m.started;
        // Anchor the wall clock so launch reads 14:40, and arm deploy_stage → Idle with a
        // deadline 12 minutes out.
        m.set_started_tod(14 * 3600 + 40 * 60);
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.cards[0].next_run_at = Some(t + Duration::from_secs(12 * 60));
        open_info(&mut m);
        // Rendered at launch: 12m out from 14:40 → 14:52, countdown `12m`.
        let v = info_view_stock(&m, t).unwrap();
        assert_eq!(row_value(&v, "Next run"), "14:52 (in 12m)");
        // A never-scheduled (no deadline) service reads a calm `none`.
        let mut none = five();
        none.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            none.started,
        );
        open_info(&mut none);
        let v = info_view_stock(&none, none.started).unwrap();
        assert_eq!(row_value(&v, "Next run"), "none");
        // Adversarial: a *busy* card with a stale deadline still reads `none` — the gate is
        // `Idle`, mirroring the list `next_cell`, so a countdown and a `▶ Busy` badge are never
        // both live.
        let mut busy = five();
        let bt = busy.started;
        busy.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            bt,
        );
        busy.cards[0].next_run_at = Some(bt + Duration::from_secs(90));
        open_info(&mut busy);
        let v = info_view_stock(&busy, bt).unwrap();
        assert_eq!(row_value(&v, "Next run"), "none");
    }

    /// Drive `runs` through `m`'s `deploy_stage` card as real `RunStarted` +
    /// `RunOk`/`RunFailed` events — the live path a client folds — returning the instant
    /// after the last one. `(ok, secs)` per run, so a caller writes the *sample*, not the
    /// counters it should produce.
    fn drive_runs(m: &mut DashboardModel, runs: &[(bool, u64)]) -> Instant {
        let mut at = m.started;
        for &(ok, secs) in runs {
            m.apply(
                ServiceEvent::RunStarted {
                    service: "deploy_stage".into(),
                },
                at,
            );
            let ev = if ok {
                ServiceEvent::RunOk {
                    service: "deploy_stage".into(),
                    elapsed: Duration::from_secs(secs),
                }
            } else {
                ServiceEvent::RunFailed {
                    service: "deploy_stage".into(),
                    reason: "boom".into(),
                    elapsed: Duration::from_secs(secs),
                }
            };
            m.apply(ev, at + Duration::from_secs(secs));
            at += Duration::from_secs(secs + 1);
        }
        at
    }

    /// The realistic run sample both the stats and the average are asserted over: three
    /// successful runs of 90s / 30s / 60s and one **failed** run of 120s. Every figure it
    /// produces is discriminating — the failed run's 120s is deliberately *not* the ok mean, so
    /// a derivation that wrongly averages it in renders a different string (see
    /// [`avg_run_time_row_averages_successful_runs_only`]).
    const MIXED_RUNS: [(bool, u64); 4] = [(true, 90), (true, 30), (false, 120), (true, 60)];

    #[test]
    fn usage_stats_row_derives_the_success_rate() {
        // AC (a derived stat the flat view lacked): the `Stats` row folds the ok/fail success
        // rate — and only that; the average run time it used to share the cell with now has its
        // own Activity row.
        let mut m = five();
        let at = drive_runs(&mut m, &MIXED_RUNS);
        open_info(&mut m);
        let v = info_view_stock(&m, at).unwrap();
        assert_eq!(row_value(&v, "Stats"), "75% ok");
        // A never-run service reads a calm `n/a` (nothing to derive).
        let mut clean = five();
        open_info(&mut clean);
        let v = info_view_stock(&clean, clean.started).unwrap();
        assert_eq!(row_value(&v, "Stats"), "n/a");
    }

    #[test]
    fn avg_run_time_row_averages_successful_runs_only() {
        //
        // The 120s is chosen so all four candidate derivations render *differently*, i.e. the
        // expected `"1m"` is discriminating rather than a coincidence:
        //   ok_busy_total / (runs − fail) = 180s/3 → "1m"     ← correct
        //   busy_total    / runs          = 300s/4 → "1m 15s" ← "average every run"
        //   busy_total    / (runs − fail) = 300s/3 → "1m 40s"
        //   ok_busy_total / runs          = 180s/4 → "45s"
        // Driven through the real `RunOk`/`RunFailed` fold, so this also exercises
        // `complete_run`'s live `ok_busy_total` accumulation, not just the render.
        let mut m = five();
        let at = drive_runs(&mut m, &MIXED_RUNS);
        open_info(&mut m);
        let v = info_view_stock(&m, at).unwrap();
        assert_eq!(row_value(&v, "Runs"), "4");
        assert_eq!(row_value(&v, "Failures"), "1");
        assert_eq!(
            row_value(&v, "Total run time"),
            "5m",
            "the failed run's 120s still counts as time the service spent running",
        );
        assert_eq!(
            row_value(&v, "Avg run time"),
            "1m",
            "…but not toward how long a run usually takes: 180s over 3 ok runs",
        );
    }

    #[test]
    fn avg_run_time_reads_n_a_with_no_successful_run_on_record() {
        // `n/a`, never a misleading `0s` — for a service whose every recorded run failed
        // (the average has no sample, though `Runs`/`Failures`/`Total run time` are all real),
        // and for one that has never run at all.
        let mut failed_only = five();
        let at = drive_runs(&mut failed_only, &[(false, 90), (false, 30), (false, 240)]);
        open_info(&mut failed_only);
        let v = info_view_stock(&failed_only, at).unwrap();
        assert_eq!(row_value(&v, "Runs"), "3");
        assert_eq!(row_value(&v, "Failures"), "3");
        assert_eq!(row_value(&v, "Total run time"), "6m");
        assert_eq!(row_value(&v, "Avg run time"), "n/a");
        assert_eq!(row_value(&v, "Stats"), "0% ok");

        let mut never = five();
        open_info(&mut never);
        let v = info_view_stock(&never, never.started).unwrap();
        assert_eq!(row_value(&v, "Avg run time"), "n/a");
        assert_eq!(row_value(&v, "Stats"), "n/a");
        assert_eq!(row_value(&v, "Total run time"), "0s");
    }

    #[test]
    fn a_hostile_wire_counter_cannot_underflow_the_derived_rows() {
        // Both sides of `(runs − failures)` now arrive off the wire, and a peer's numbers
        // are not an invariant this client can enforce — so an impossible `fail > runs` must
        // render calmly rather than panic on the subtraction or the division.
        let mut m = five();
        m.cards[0].runs = 3;
        m.cards[0].fail = 7;
        m.cards[0].busy_total = Duration::from_secs(600);
        m.cards[0].ok_busy_total = Duration::from_secs(120);
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Stats"), "0% ok");
        assert_eq!(row_value(&v, "Avg run time"), "n/a");
    }

    #[test]
    fn avg_run_time_is_spelled_exactly_like_total_run_time_at_every_tier() {
        // `Avg run time` and `Total run time` are the same duration vocabulary —
        // both `layout::format_elapsed` — so the page never spells one run's length two ways.
        // Asserted by driving *both* rows off one shared value at each tier (a single ok run of
        // that length makes the average equal the total), not two hand-written strings.
        for secs in [45u64, 62, 134, 3_600, 14_580, 86_400, 273_600] {
            let mut m = five();
            let at = drive_runs(&mut m, &[(true, secs)]);
            open_info(&mut m);
            let v = info_view_stock(&m, at).unwrap();
            assert_eq!(
                row_value(&v, "Avg run time"),
                row_value(&v, "Total run time"),
                "one ok run of {secs}s: the two duration rows must spell it identically",
            );
        }
    }

    #[test]
    fn avg_run_time_matches_the_run_trees_took_cell_on_their_shared_band() {
        // The run tree's `TOOK` rail spells the *same* datum — a run's wall time
        // — so the two surfaces must agree wherever they can. They share the `[60s, 24h)` band,
        // where both pick the same two units and route through `layout::format_two_units`; the
        // bound is not invented here, it is the one the repo's own
        // `format_took_and_format_elapsed_agree_on_the_composite_form` (`treeview.rs`) already
        // pins.
        for secs in [60u64, 61, 742, 3_600, 3_661, 40_000, 86_399] {
            let mut m = five();
            let at = drive_runs(&mut m, &[(true, secs)]);
            open_info(&mut m);
            let v = info_view_stock(&m, at).unwrap();
            assert_eq!(
                row_value(&v, "Avg run time"),
                crate::treeview::format_took(Duration::from_secs(secs)),
                "one ok run of {secs}s, inside the shared band",
            );
        }
        // Outside it the two diverge **by design**, each documented on its own surface: the rail
        // is `{:.1}s` below a minute (a step's sub-second precision matters in a tree) and caps
        // at hours above a day, where `format_elapsed` rolls to days. Pinned as inequalities so
        // a future change to either surface surfaces here rather than being absorbed silently.
        for secs in [47u64, 86_400, 273_600] {
            let mut m = five();
            let at = drive_runs(&mut m, &[(true, secs)]);
            open_info(&mut m);
            let v = info_view_stock(&m, at).unwrap();
            assert_ne!(
                row_value(&v, "Avg run time"),
                crate::treeview::format_took(Duration::from_secs(secs)),
                "the documented per-surface bands still differ at {secs}s",
            );
        }
    }

    #[test]
    fn restart_leaves_the_cumulative_usage_counters_untouched() {
        // The warning-diamond fix resets the icon's per-arm `faulted_since_arm` flag on restart,
        // but the info view's `Runs`/`Failures`/`Stats`/`Avg run time` read the **cumulative**
        // `runs`/`fail` window and must survive a re-arm unchanged — else a 4-run/1-fail service,
        // restarted, would render `Runs 4 · Failures 0 · Stats 100% ok`, a user-visible lie. Drive
        // the realistic mixed sample, snapshot the four rows, re-arm, and assert they are
        // identical.
        let mut m = five();
        let at = drive_runs(&mut m, &MIXED_RUNS);
        open_info(&mut m);
        let v = info_view_stock(&m, at).unwrap();
        let before = (
            row_value(&v, "Runs"),
            row_value(&v, "Failures"),
            row_value(&v, "Stats"),
            row_value(&v, "Avg run time"),
        );
        assert_eq!(
            before,
            ("4".into(), "1".into(), "75% ok".into(), "1m".into()),
        );
        // The failed run lit the per-arm flag; a restart re-arms the service and clears it.
        assert!(m.cards[0].faulted_since_arm);
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            at,
        );
        assert!(
            !m.cards[0].faulted_since_arm,
            "the re-arm clears the icon's per-arm signal"
        );
        // …but the cumulative usage rows read the same true since-seed story as before the restart.
        let v = info_view_stock(&m, at).unwrap();
        let after = (
            row_value(&v, "Runs"),
            row_value(&v, "Failures"),
            row_value(&v, "Stats"),
            row_value(&v, "Avg run time"),
        );
        assert_eq!(after, before, "restart must not rewrite the usage history");
    }

    /// A description shows up as `InfoView::about` and — the second half of the claim —
    /// costs the page **nothing** when it is absent: the same model, laid out with and
    /// without a description, produces byte-identical section headers and row labels, so
    /// ADR-0034 §C's locked row set is provably untouched by the band.
    #[test]
    fn a_described_service_carries_an_about_band_and_an_undescribed_one_does_not() {
        let sentence = "mails the 每日 listing summary ✓ to the ops list";

        let mut bare = five();
        open_info(&mut bare);
        let without = info_view_stock(&bare, bare.started).unwrap();
        assert_eq!(without.about, None, "no description ⇒ no band");

        let mut described = five();
        described.cards[0].description = sentence.to_string();
        open_info(&mut described);
        let with = info_view_stock(&described, described.started).unwrap();
        // Raw and unwrapped: the width is the shell's business, not the pure layout's.
        assert_eq!(with.about.as_deref(), Some(sentence));

        // Not one label moved, not one section appeared: the band is not a row.
        let shape = |v: &InfoView| -> Vec<String> {
            v.sections
                .iter()
                .flat_map(|s| {
                    std::iter::once(s.header.clone())
                        .chain(s.rows.iter().flat_map(Row::cells).map(|(l, _)| l.clone()))
                })
                .collect()
        };
        assert_eq!(shape(&with), shape(&without));
    }

    /// The pure wrap helper, with no terminal — the `wrap_hints` posture. Realistic and
    /// adversarial inputs throughout: a sentence that fits, one that needs both rows, one
    /// that overruns and must elide, a CJK/emoji one where a `chars`-based wrap would split
    /// somewhere else entirely, a single word wider than the band, and the two degenerate
    /// inputs (zero width, whitespace-only text).
    #[test]
    fn wrap_about_fills_two_rows_then_elides() {
        use unicode_width::UnicodeWidthStr;

        // One row when it fits, with no padding and no ellipsis.
        assert_eq!(
            wrap_about("mails the daily listing summary", 40),
            vec!["mails the daily listing summary"]
        );

        // Two rows when it does not, greedily filled, with every word kept.
        let two = wrap_about("mails the daily listing summary to the ops list", 24);
        assert_eq!(
            two,
            vec!["mails the daily listing", "summary to the ops list"]
        );
        assert!(two.iter().all(|r| UnicodeWidthStr::width(r.as_str()) <= 24));
        assert!(two.iter().all(|r| !r.ends_with('…')));

        // Past two rows the leftover rides row 2 and is elided — the `…` marks the loss.
        let long = "mails the daily listing summary to the ops list every morning at a \
                    quarter past the hour without fail";
        let elided = wrap_about(long, 24);
        assert_eq!(elided.len(), ABOUT_MAX_ROWS);
        assert!(elided[1].ends_with('…'), "row 2 is {:?}", elided[1]);
        assert!(elided
            .iter()
            .all(|r| UnicodeWidthStr::width(r.as_str()) <= 24));

        // Width is **display** width, not `chars`: each 每日 glyph paints two cells, so a
        // 20-cell band takes far fewer characters than 20. A `chars`-based wrap would put
        // more words on row 1 and overflow the panel.
        let cjk = wrap_about("每日 每日 每日 每日 每日 每日", 12);
        assert!(cjk.iter().all(|r| UnicodeWidthStr::width(r.as_str()) <= 12));
        assert!(
            cjk[0].chars().count() < 12,
            "a chars-based wrap would have fitted more: {:?}",
            cjk[0]
        );
        // The same sentence with an emoji, which is also two cells wide.
        let emoji = wrap_about("📬 mails the 每日 digest ✓ to ops", 16);
        assert!(emoji
            .iter()
            .all(|r| UnicodeWidthStr::width(r.as_str()) <= 16));

        // A single word wider than the band elides rather than overflowing it.
        let word = wrap_about("supercalifragilisticexpialidocious", 12);
        assert_eq!(word.len(), 1);
        assert!(word[0].ends_with('…'));
        assert!(UnicodeWidthStr::width(word[0].as_str()) <= 12);

        // Degenerate: no width to draw in, and nothing to say — no rows, so no band.
        assert!(wrap_about("mails the digest", 0).is_empty());
        assert!(wrap_about("   ", 40).is_empty());
        assert!(wrap_about("", 40).is_empty());
    }

    #[test]
    fn field_labels_are_title_case() {
        // The info-view field labels + section headers obey the house Title/sentence-case rule
        // documented on `Column::label`, the same way the list's column labels do — none is
        // all-lowercase. This also proves nothing was dropped in the section overhaul: every
        // legacy value row still appears (flattened across the sections).
        let mut m = five();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        let labels: Vec<&str> = v.rows().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                // Overview — no `Icon` row (the diamond rides the list row, not a
                // detail line); the trigger block is its own section now. No `Queue` row
                // either: the `five()` fixture names no lane, and the row is conditional —
                // do not "fix" this vector by adding one, the queued case is asserted below.
                "State",
                "Group",
                "Next run",
                // Trigger — its own section (the `five()` fixture carries no structured
                // `trigger_fields`, so `Kind` is the lone flat-line row).
                "Kind",
                // Activity
                "Started",
                "Last run",
                "Avg run time",
                "Total run time",
                // Usage
                "Runs",
                "Tokens",
                "Cost",
                "Stats",
                // Health
                "Failures",
                "Diagnostics (swallowed)",
                "Last error",
                "Sandbox",
            ],
        );
        // No label or header slipped back to its old all-lowercase form — checked through the
        // one shared casing source that also guards `Badge::label` and `Column::label`, so the
        // Title-case label sets can never drift apart (see `docs/tui-style.md`). Headers and
        // row labels both go through the guard.
        let mut names: Vec<&str> = v.sections.iter().map(|s| s.header.as_str()).collect();
        names.extend(v.rows().map(|(l, _)| l.as_str()));
        crate::legend::assert_title_case_labels(&names);

        // The conditional `Queue` row is off the vector above (the fixture is lane-less), so
        // it goes through the very same guard on a queued fixture — a new label set copies the
        // nearest guard (`docs/tui-style.md`), it does not get an exemption. The row's *value*
        // carries the level word, which stays lowercase: it is config data echoed verbatim
        // (the §1 exemption the structured trigger sub-field values already take), not a label.
        let queued = model_on_lane_at("ops::heavy", "high");
        let v = info_view_stock(&queued, queued.started).unwrap();
        assert_eq!(
            section_labels(&v, "Overview"),
            vec!["State", "Group", "Queue", "Next run"],
        );
        assert_eq!(row_value(&v, "Queue"), "ops::heavy (high)");
        let mut names: Vec<&str> = v.sections.iter().map(|s| s.header.as_str()).collect();
        names.extend(v.rows().map(|(l, _)| l.as_str()));
        crate::legend::assert_title_case_labels(&names);

        // The `About` band's header is off the vector above too (it is not a section), so it
        // goes through the very same guard rather than taking an exemption.
        crate::legend::assert_title_case_labels(&[ABOUT_HEADER]);
    }

    #[test]
    fn total_run_time_folds_in_the_live_in_flight_tail() {
        let mut m = five();
        let t = m.started;
        // One completed 5s run, then a second run still in flight for 10s at render
        // time → 5s + 10s = "15s" (impl-feedback #3: a busy service is not shown as 0s).
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(5),
            },
            t + Duration::from_secs(5),
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t + Duration::from_secs(20),
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(30)).unwrap();
        let total = v.rows().find(|(l, _)| l == "Total run time").unwrap();
        assert_eq!(total.1, "15s", "completed 5s + live 10s tail");
    }

    #[test]
    fn info_view_shows_per_service_token_and_cost_usage() {
        let mut m = five();
        let t = m.started;
        // Two agent runs accumulate onto the service's per-card totals.
        m.apply(
            ServiceEvent::AgentFinished {
                service: "deploy_stage".into(),
                turns: Some(2),
                tokens: Some(1_200),
                cost: Some(0.05),
            },
            t,
        );
        m.apply(
            ServiceEvent::AgentFinished {
                service: "deploy_stage".into(),
                turns: Some(1),
                tokens: Some(300),
                cost: Some(0.02),
            },
            t,
        );
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Tokens"), "1.5k");
        assert_eq!(row_value(&v, "Cost"), "$0.07");
        // A never-run service reads a calm zero on both rows.
        let mut clean = five();
        open_info(&mut clean);
        let v = info_view_stock(&clean, clean.started).unwrap();
        assert_eq!(row_value(&v, "Tokens"), "0");
        assert_eq!(row_value(&v, "Cost"), "$0.00");
    }

    #[test]
    fn last_error_reads_none_when_clean() {
        let mut m = five();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        let last = v.rows().find(|(l, _)| l == "Last error").unwrap();
        assert_eq!(last.1, "none", "a clean service shows an explicit none");
    }

    #[test]
    fn title_carries_service_and_state() {
        let mut m = five();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert!(v.title.contains("afkd › deploy_stage"), "got {:?}", v.title);
        assert!(
            v.title.contains("Starting"),
            "freshly seeded → Starting, got {:?}",
            v.title
        );
    }

    #[test]
    fn footer_advertises_back_and_quit() {
        let mut m = five();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        // The keys whiten structurally now — no brackets. The rendered text pins the
        // bracket-free keys, the tight `i/Esc` join, and the two-space separators; the
        // structural check proves each entry is a `Hint::Key` (never a bracketed string).
        assert_eq!(
            crate::legend::render_text(&v.footer),
            "i/Esc back  ? help  q quit",
        );
        assert_eq!(
            v.footer,
            vec![
                Hint::key("i/Esc", "back"),
                Hint::key("?", "help"),
                Hint::key("q", "quit"),
            ],
        );
    }

    #[test]
    fn footer_key_glyphs_stay_canonical() {
        // Drift guard: the info footer's named/modifier keys stay in the canonical
        // Title-case form (`i/Esc`) — no lowercase glyph creeps back into a `Hint::Key`.
        crate::legend::assert_canonical_key_glyphs(&footer(stock(), None));
    }

    #[test]
    fn a_rebound_back_key_shows_in_the_info_footer() {
        // The back cell teaches *every* bound spelling, so a
        // `keys {}` block that moves `info.back` to `b`/`backspace` renders `b/Backspace`
        // — and nothing still advertises the default `i`. An unbound action drops its hint
        // entirely rather than painting a blank key cell.
        let keymap = keymap_of("keys { info { back [ \"b\", \"backspace\" ] } }");
        let rebound = footer(Keys::from(&keymap), None);
        assert_eq!(rebound[0], Hint::key("b/Backspace", "back"));
        assert!(
            !crate::legend::render_text(&rebound).contains("i/Esc"),
            "no stale glyph survives: {rebound:?}"
        );
        let unbound = keymap_of("keys { info { back [ ] } }");
        assert_eq!(
            footer(Keys::from(&unbound), None),
            vec![Hint::key("?", "help"), Hint::key("q", "quit")],
            "an unbound action advertises no key"
        );
        // Against a total rebind no default glyph survives anywhere in the footer.
        let total = total_rebind();
        assert_no_literal_key_survives(&footer(Keys::from(&total), None));
    }

    // ---- ADR-0034 timing rows: State / Started / Last run ---------------------

    /// The value of `v`'s row labelled `label`, or empty if absent — flattened across the
    /// sections so a lookup does not need to know which group owns the row.
    fn row_value(v: &InfoView, label: &str) -> String {
        v.rows()
            .find(|(l, _)| l == label)
            .map(|(_, val)| val.clone())
            .unwrap_or_default()
    }

    #[test]
    fn state_row_idle_reads_word_for_elapsed() {
        let mut m = five();
        let t = m.started;
        // Arm deploy_stage at launch → Idle; render 192 s later.
        m.apply(
            ServiceEvent::Armed {
                service: "deploy_stage".into(),
            },
            t,
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(192)).unwrap();
        assert_eq!(row_value(&v, "State"), "Idle for 3m 12s");
        // The "for" family carries no separator between the word and the phrase.
        assert!(!row_value(&v, "State").contains('·'));
    }

    #[test]
    fn state_row_busy_reads_running() {
        let mut m = five();
        let t = m.started;
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(8)).unwrap();
        assert_eq!(row_value(&v, "State"), "Busy 8s (running)");
        assert!(!row_value(&v, "State").contains('·'));
    }

    #[test]
    fn state_row_stopped_reads_since_wallclock_and_ago() {
        let mut m = five();
        let stop = m.started;
        // Settle deploy_stage Stopped at launch; anchor the wall clock so that instant
        // reads 14:40 (stop == started, so started_tod IS its time of day).
        m.apply(
            ServiceEvent::Paused {
                service: "deploy_stage".into(),
                paused: true,
            },
            stop,
        );
        m.set_started_tod(14 * 3600 + 40 * 60);
        open_info(&mut m);
        let v = info_view_stock(&m, stop + Duration::from_secs(300)).unwrap();
        assert_eq!(row_value(&v, "State"), "Stopped since 14:40 (5m ago)");
        assert!(!row_value(&v, "State").contains('·'));
    }

    #[test]
    fn non_mockup_badges_render_a_defined_state_phrase() {
        // Starting (freshly seeded), Stopping, and Crashed each render a non-empty State
        // phrase carrying their state word (Risk 4 — no broken State row).
        let cases: &[(Option<ServiceEvent>, &str)] = &[
            (None, "Starting"),
            (
                Some(ServiceEvent::Stopping {
                    service: "deploy_stage".into(),
                }),
                "Stopping",
            ),
            (
                Some(ServiceEvent::Crashed {
                    service: "deploy_stage".into(),
                    reason: "init failed".into(),
                    poisoned: false,
                }),
                "Crashed",
            ),
        ];
        for (drive, word) in cases {
            let mut m = five();
            let t = m.started;
            if let Some(ev) = drive.clone() {
                m.apply(ev, t);
            }
            open_info(&mut m);
            let v = info_view_stock(&m, t + Duration::from_secs(5)).unwrap();
            let state = row_value(&v, "State");
            assert!(
                state.starts_with(word) && state.len() > word.len(),
                "badge {word}: a defined, non-empty phrase, got {state:?}"
            );
        }
    }

    #[test]
    fn a_back_dated_state_anchor_reads_true_dwell_and_a_pre_attach_wallclock() {
        // After a fresh attach the State row reports the *true* dwell for **every** badge —
        // the client back-dates `state_entered_at` from the snapshot's `state_ms`, so the
        // anchor sits before `model.started`.
        let entered = Instant::now();
        let dwell = Duration::from_secs(6_780); // 1h 53m in the state before `top` connected
                                                // Project the attach instant forward instead of rewinding `Instant::now()`, so a
                                                // pre-attach anchor is representable on a freshly-booted machine's monotonic clock.
        let started = entered + dwell;
        let mut cards = vec![CardModel::seed("noodles_dev", "interval 30s", false)];
        cards[0].state_entered_at = Some(entered);
        let mut m = DashboardModel::seed("afkd.conf", started, cards);
        // The attach lands at 00:20 — so the projection back to the anchor crosses midnight,
        // the adversarial case for a modular subtraction (a mid-afternoon anchor would pass
        // even with a plain unsigned wrap).
        m.set_started_tod(20 * 60);
        open_info(&mut m);
        for (badge, want) in [
            (Badge::Stopping, "Stopping for 1h 53m"),
            (Badge::Starting, "Starting for 1h 53m"),
            (Badge::Idle, "Idle for 1h 53m"),
            (Badge::Queued, "Queued for 1h 53m"),
            // A check names no lane — it is past the door — so it reads as the bare phrase
            // whether or not the card carries a `queue`.
            (Badge::Checking, "Checking for 1h 53m"),
            (Badge::Busy, "Busy 1h 53m (running)"),
            (Badge::Stopped, "Stopped since 22:27 (1h 53m ago)"),
            (Badge::Crashed, "Crashed since 22:27 (1h 53m ago)"),
        ] {
            m.cards[0].badge = badge;
            let v = info_view_stock(&m, started).unwrap();
            assert_eq!(row_value(&v, "State"), want, "{badge:?} State row");
        }
        // The forward direction is untouched: an anchor *after* the attach still projects
        // ahead of `started_tod` (00:20 + 5m).
        m.cards[0].badge = Badge::Stopped;
        m.cards[0].state_entered_at = Some(started + Duration::from_secs(300));
        let v = info_view_stock(&m, started + Duration::from_secs(360)).unwrap();
        assert_eq!(row_value(&v, "State"), "Stopped since 00:25 (1m ago)");
    }

    #[test]
    fn the_badge_elapsed_and_the_state_row_read_one_dwell() {
        // Parity (the `crates/app/src/parity.rs` posture — one fixture, two assertions): the
        // list's badge elapsed and this view's `State` phrase render the **same**
        // `state_entered_at`, so a back-dated attach anchor cannot come out right on one
        // surface and wrong on the other.
        let entered = Instant::now();
        let dwell = Duration::from_secs(6_780);
        let started = entered + dwell;
        let mut cards = vec![CardModel::seed("noodles_dev", "interval 30s", false)];
        cards[0].state_entered_at = Some(entered);
        let mut m = DashboardModel::seed("afkd.conf", started, cards);
        m.cards[0].badge = Badge::Stopping;

        let list = crate::layout::list_view(&m, started, stock());
        let badge_elapsed = list
            .rows
            .iter()
            .find_map(|r| match &r.kind {
                crate::layout::RowKind::Service { elapsed, .. } => elapsed.clone(),
                _ => None,
            })
            .expect("a Stopping row carries a badge elapsed");
        open_info(&mut m);
        let state = row_value(&info_view_stock(&m, started).unwrap(), "State");
        assert_eq!(
            state,
            format!("Stopping for {badge_elapsed}"),
            "both surfaces fold the one anchor through the one formatter"
        );
        assert_eq!(
            badge_elapsed, "1h 53m",
            "…and that shared value is the real pre-attach dwell"
        );
    }

    #[test]
    fn a_queued_cards_badge_elapsed_and_state_row_read_one_dwell() {
        // The same parity claim for the lane wait, over one fixture driven through the
        // **real** fold: the list's `▷ Queued <elapsed>` cell and this view's `State`
        // phrase must read the one `state_entered_at`, so the two cannot disagree about
        // how long a service has been blocked. The fixture is deliberately in the hour
        // band (so the two-unit formatter is exercised, not a bare `12s`) with a
        // namespaced lane, which is what the resolver stamps and what the phrase renders.
        let mut m = five();
        let t = m.started;
        m.cards
            .iter_mut()
            .find(|c| c.name == "deploy_stage")
            .unwrap()
            .queue = "ops::heavy".to_string();
        m.apply(
            ServiceEvent::Queued {
                service: "deploy_stage".into(),
                queue: "ops::heavy".into(),
            },
            t,
        );
        let now = t + Duration::from_secs(4_412); // 1h 13m

        let list = crate::layout::list_view(&m, now, stock());
        let badge_elapsed = list
            .rows
            .iter()
            .find(|r| r.name == "deploy_stage")
            .and_then(|r| match &r.kind {
                crate::layout::RowKind::Service { elapsed, .. } => elapsed.clone(),
                _ => None,
            })
            .expect("a Queued row carries a badge elapsed");
        open_info(&mut m);
        let state = row_value(&info_view_stock(&m, now).unwrap(), "State");
        assert_eq!(
            state,
            format!("Queued for {badge_elapsed} (waiting on ops::heavy)"),
            "both surfaces fold the one anchor through the one formatter"
        );
        assert_eq!(badge_elapsed, "1h 13m", "…and it is the real dwell");
    }

    #[test]
    fn a_checking_cards_badge_elapsed_and_state_row_read_one_dwell() {
        // The same parity claim for the board check, over one fixture driven through the
        // **real** fold — `Queued → Checking`, the sequence a contended poller's beat
        // actually takes, so the check's dwell is measured from the hand-over and not from
        // the wait that preceded it.
        let mut m = five();
        let t = m.started;
        m.cards
            .iter_mut()
            .find(|c| c.name == "deploy_stage")
            .unwrap()
            .queue = "ops::heavy".to_string();
        m.apply(
            ServiceEvent::Queued {
                service: "deploy_stage".into(),
                queue: "ops::heavy".into(),
            },
            t,
        );
        let won = t + Duration::from_secs(4_412);
        m.apply(
            ServiceEvent::Checking {
                service: "deploy_stage".into(),
            },
            won,
        );
        let now = won + Duration::from_secs(95); // 1m 35s into the check

        let list = crate::layout::list_view(&m, now, stock());
        let badge_elapsed = list
            .rows
            .iter()
            .find(|r| r.name == "deploy_stage")
            .and_then(|r| match &r.kind {
                crate::layout::RowKind::Service { elapsed, .. } => elapsed.clone(),
                _ => None,
            })
            .expect("a Checking row carries a badge elapsed");
        open_info(&mut m);
        let state = row_value(&info_view_stock(&m, now).unwrap(), "State");
        assert_eq!(
            state,
            format!("Checking for {badge_elapsed}"),
            "both surfaces fold the one anchor through the one formatter"
        );
        assert_eq!(
            badge_elapsed, "1m 35s",
            "…and it is the check's own dwell, not the wait's"
        );
    }

    #[test]
    fn started_row_reads_wallclock_and_ago() {
        let mut m = five();
        let t = m.started;
        // started_at == started (seeded); anchor so that instant reads 14:02:11.
        m.set_started_tod(14 * 3600 + 2 * 60 + 11);
        open_info(&mut m);
        let now = t + Duration::from_secs(2280); // 38m
        let v = info_view_stock(&m, now).unwrap();
        assert_eq!(row_value(&v, "Started"), "14:02:11 (38m ago)");
        // The wall-clock time is fixed; only the `ago` advances as `now` advances.
        let later = info_view_stock(&m, now + Duration::from_secs(60)).unwrap();
        assert_eq!(row_value(&later, "Started"), "14:02:11 (39m ago)");
    }

    #[test]
    fn last_run_row_reads_wallclock_outcome_and_duration() {
        let mut m = five();
        let t = m.started;
        // Anchor so the completion (+4 s) reads 14:37:48.
        m.set_started_tod(14 * 3600 + 37 * 60 + 44);
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(4),
            },
            t + Duration::from_secs(4),
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(10)).unwrap();
        assert_eq!(row_value(&v, "Last run"), "14:37:48 (ok, 4s)");
    }

    #[test]
    fn last_run_row_reads_failed_and_none() {
        // A never-run idle service reads `none`.
        let mut none = five();
        open_info(&mut none);
        let v = info_view_stock(&none, none.started).unwrap();
        assert_eq!(row_value(&v, "Last run"), "none");
        // A failed run reads `(failed, …)`.
        let mut m = five();
        let t = m.started;
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "deploy_stage".into(),
                reason: "boom".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(3),
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(10)).unwrap();
        assert!(
            row_value(&v, "Last run").ends_with("(failed, 3s)"),
            "got {:?}",
            row_value(&v, "Last run")
        );
    }

    #[test]
    fn last_run_shows_in_flight_run_when_no_completed_run() {
        // A service running its **first** run has no completed run yet, but must not read
        // `none` under a busy State row — it shows the current run's start time + live
        // elapsed, the same `in_flight_since` tail `Total run time` folds from.
        let mut m = five();
        let t = m.started;
        // Anchor so the run's start reads 09:15:03; render a multi-unit elapsed later so
        // `format_elapsed` is exercised (not a single trivial second).
        m.set_started_tod(9 * 3600 + 15 * 60 + 3);
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(6 * 60 + 14)).unwrap();
        assert_eq!(row_value(&v, "Last run"), "09:15:03 (running, 6m 14s)");
        // The start wall-clock is fixed; only the live elapsed advances with `now`.
        let later = info_view_stock(&m, t + Duration::from_secs(6 * 60 + 44)).unwrap();
        assert_eq!(row_value(&later, "Last run"), "09:15:03 (running, 6m 44s)");
    }

    #[test]
    fn last_run_prefers_completed_over_in_flight() {
        // A completed run always wins (ADR-0034 — `Last run` is the last *completed* run):
        // a second run in flight at render does not shadow the finished one.
        let mut m = five();
        let t = m.started;
        m.set_started_tod(14 * 3600 + 37 * 60 + 44);
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::RunOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(4),
            },
            t + Duration::from_secs(4),
        );
        // A second run is now in flight and still running at render time.
        m.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t + Duration::from_secs(20),
        );
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(30)).unwrap();
        assert_eq!(
            row_value(&v, "Last run"),
            "14:37:48 (ok, 4s)",
            "the completed run wins over the in-flight one"
        );
    }

    #[test]
    fn info_view_shows_orphan_actionably() {
        // An orphan card surfaces an actionable Config row; a healthy card has none (B5).
        let mut orphan = five();
        orphan.apply(
            ServiceEvent::Orphaned {
                service: "deploy_stage".into(),
            },
            orphan.started,
        );
        open_info(&mut orphan);
        let v = info_view_stock(&orphan, orphan.started).unwrap();
        assert_eq!(
            row_value(&v, "Config"),
            "orphan - removed from config; restart to stop, or re-add it"
        );

        // A healthy service has no Config row at all.
        let mut healthy = five();
        open_info(&mut healthy);
        let v = info_view_stock(&healthy, healthy.started).unwrap();
        assert!(
            v.rows().all(|(l, _)| l != "Config"),
            "a healthy service has no Config row: {:?}",
            v.sections
        );
    }

    /// Fold a `queue` lane onto the `five()` fixture's selected card through the **real**
    /// `Changed` reducer — the seam a lane edit actually travels — and open the info view.
    /// The lane carries `normal`, the level a bare `queue NAME` buys and the one a real card
    /// on a lane almost always has, so the lane stays the only variable.
    fn model_on_lane(lane: &str) -> DashboardModel {
        model_on_lane_at(lane, "normal")
    }

    /// [`model_on_lane`] with the **level** named too, for the cases the level is the
    /// variable: an explicit `priority high`, or the degraded `""` a client whose daemon
    /// sent none carries. The lane's parallelism stays `None` — "the daemon sent none" — so
    /// the level is the only thing moving. Everything else is the card's stock metadata.
    fn model_on_lane_at(lane: &str, priority: &str) -> DashboardModel {
        model_on_lane_sized(lane, priority, None)
    }

    /// [`model_on_lane_at`] with the lane's **parallelism** named too — the third variable of
    /// the `Queue` row, and the one a runtime `+`/`-` moves. `None` is the degraded "the
    /// daemon sent none" value; `Some(0)` is a lane of width zero.
    fn model_on_lane_sized(lane: &str, priority: &str, parallelism: Option<u32>) -> DashboardModel {
        let mut m = five();
        m.apply(
            ServiceEvent::Changed {
                service: "deploy_stage".into(),
                trigger_label: "interval 30s".into(),
                trigger_detail: "interval · every 30s".into(),
                trigger_fields: Vec::new(),
                confined: false,
                group: "ops".into(),
                icon: "🔹".into(),
                description: String::new(),
                queue: lane.to_string(),
                queue_priority: priority.to_string(),
                queue_parallelism: parallelism,
                is_poller: false,
            },
            m.started,
        );
        open_info(&mut m);
        m
    }

    /// The row labels of `v`'s section headed `header`, in display order.
    fn section_labels<'a>(v: &'a InfoView, header: &str) -> Vec<&'a str> {
        v.sections
            .iter()
            .find(|s| s.header == header)
            .unwrap_or_else(|| panic!("no `{header}` section in {:?}", v.sections))
            .rows
            .iter()
            .flat_map(Row::cells)
            .map(|(l, _)| l.as_str())
            .collect()
    }

    #[test]
    fn overview_names_the_queue_lane_between_group_and_next_run() {
        // A service on a `queue` lane names it on the info view's Overview block, directly
        // under `Group` — the namespace bucket and the exclusion bucket read as a pair. The
        // lane crosses the *real* `Changed` fold, so this drives the reducer, not a poked field.
        // The lane is named with the **level** it waits at, the pair being what decides when
        // a waiting service gets its turn.
        let m = model_on_lane_at("ops::heavy", "high");
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Queue"), "ops::heavy (high)");
        assert_eq!(
            section_labels(&v, "Overview"),
            vec!["State", "Group", "Queue", "Next run"],
            "the `Queue` row sits between `Group` and `Next run`"
        );

        // A bare `queue NAME` *is* `normal` (the config default), and the row says so rather
        // than hiding it — otherwise the operator has to guess whether the daemon knows the
        // level or the service simply has none.
        let m = model_on_lane("ops::heavy");
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Queue"), "ops::heavy (normal)");

        // The value is the lane identity, rendered **verbatim** — it is not trimmed against the
        // card's group, prettified, or case-folded. Driven with the names a real config
        // produces: a deep namespace walk, a unicode/wide namespace, and a long
        // hyphen/underscore lane, none of which the pure layer may touch.
        for lane in [
            "ops::heavy",
            "infra::eu-west::batch::heavy_io",
            "インフラ::重いキュー",
            "platform::release::a-very-long-serialising-lane-name-for-one-runner",
        ] {
            let m = model_on_lane(lane);
            let v = info_view_stock(&m, m.started).unwrap();
            assert_eq!(
                row_value(&v, "Queue"),
                format!("{lane} (normal)"),
                "the lane renders verbatim, with the level suffixed"
            );
            assert_eq!(
                section_labels(&v, "Overview"),
                vec!["State", "Group", "Queue", "Next run"],
            );
        }
    }

    #[test]
    fn an_unqueued_service_has_no_queue_row() {
        // A service naming no lane gets **no** `Queue` row anywhere on the page — not a `none`
        // placeholder (the `Config`/`Recovery` conditional shape, asserted the same way).
        // Lane-less is the common case, so a placeholder would be noise on every service.
        let mut m = five();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert!(
            v.rows().all(|(l, _)| l != "Queue"),
            "a lane-less service has no Queue row: {:?}",
            v.sections
        );
        assert_eq!(
            section_labels(&v, "Overview"),
            vec!["State", "Group", "Next run"],
        );

        // …and a lane the daemon cleared (the service left its queue across a reload) drops the
        // row again rather than stranding the old name on the card. The fold still carries a
        // level, so this also proves a level can never conjure a row on its own.
        let m = model_on_lane("");
        let v = info_view_stock(&m, m.started).unwrap();
        assert!(
            v.rows().all(|(l, _)| l != "Queue"),
            "clearing the lane drops the row: {:?}",
            v.sections
        );
    }

    #[test]
    fn a_lane_with_no_level_renders_without_a_parenthetical() {
        // The degraded pair: the lane is known but the level is not. Two ways in — a daemon
        // older than the `queue_priority` field (wire skew, ADR-0060 §3), and the husk entry
        // the host appends for a service the attach snapshot never saw, which learns its lane
        // from a live `Queued` event and has no config metadata to read a level from. Both
        // render the bare lane: no `()`, no `(unknown)`, no invented default.
        for lane in [
            "ops::heavy",
            "インフラ::重いキュー",
            "platform::release::a-very-long-serialising-lane-name-for-one-runner",
        ] {
            let m = model_on_lane_at(lane, "");
            let v = info_view_stock(&m, m.started).unwrap();
            assert_eq!(row_value(&v, "Queue"), lane, "no level, no parenthetical");
            assert!(
                !row_value(&v, "Queue").contains('('),
                "an empty level renders no empty parenthetical"
            );
        }

        // The husk path, over the *real* `Queued` fold: a card that never saw a `Changed`
        // learns its lane from the live event and nothing else, so its row reads bare.
        let mut m = five();
        m.apply(
            ServiceEvent::Queued {
                service: "deploy_stage".into(),
                queue: "ops::heavy".into(),
            },
            m.started,
        );
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(
            row_value(&v, "Queue"),
            "ops::heavy",
            "a lane learned live carries no level"
        );
    }

    #[test]
    fn the_queue_row_suffixes_the_lanes_parallelism_and_never_a_stray_separator() {
        // The `Queue` row's third datum: how many runs the lane admits at once, which is
        // what the operator aims at before pressing `+`/`-`. Three shapes over one
        // wide-glyph, `::`-qualified lane name — the row composes three optional parts and
        // each seam has to hold on its own.
        let lane = "ops::媒体-gpu";

        // (a) The full shape — lane, level, parallelism — in that order, ` · ` between the
        // lane pair and the number (the connector `docs/tui-style.md` §6 fixes).
        let m = model_on_lane_sized(lane, "high", Some(2));
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(
            row_value(&v, "Queue"),
            "ops::媒体-gpu (high) · parallelism 2"
        );

        // (b) Lane + parallelism, no level: the degraded pair still suffixes the number, and
        // the missing level leaves no empty parenthetical behind.
        let m = model_on_lane_sized(lane, "", Some(4));
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Queue"), "ops::媒体-gpu · parallelism 4");
        assert!(
            !row_value(&v, "Queue").contains('('),
            "no empty parenthetical when only the level is missing"
        );

        // (c) A width of **zero** is a width, not silence (ADR-0079 §2h): it suffixes like
        // every other number rather than dropping out of the row.
        let m = model_on_lane_sized(lane, "normal", Some(0));
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(
            row_value(&v, "Queue"),
            "ops::媒体-gpu (normal) · parallelism 0"
        );

        // (d) `None` — the daemon sent none (wire skew, or a husk with no live slot behind
        // its lane): the row is exactly what it renders without the field, with **no trailing
        // separator**, which is the whole hazard of appending an optional suffix.
        let m = model_on_lane_sized(lane, "normal", None);
        let v = info_view_stock(&m, m.started).unwrap();
        let bare = row_value(&v, "Queue");
        assert_eq!(bare, "ops::媒体-gpu (normal)");
        assert!(
            !bare.contains('·') && !bare.contains("parallelism") && bare == bare.trim_end(),
            "an absent parallelism leaves no dangling separator: {bare:?}"
        );
        // …and with neither level nor parallelism, the row is the bare lane and nothing else.
        let m = model_on_lane_sized(lane, "", None);
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Queue"), lane);

        // The row stays in its place whatever the suffix — the `Group`/`Queue`/`Next run`
        // order the Overview block promises does not track the lane's width.
        assert_eq!(
            section_labels(&v, "Overview"),
            vec!["State", "Group", "Queue", "Next run"],
        );

        // A **lane-less** card is unmoved by a parallelism: nothing conjures the row.
        let m = model_on_lane_sized("", "", Some(8));
        let v = info_view_stock(&m, m.started).unwrap();
        assert!(
            v.rows().all(|(l, _)| l != "Queue"),
            "a parallelism cannot conjure a `Queue` row: {:?}",
            v.sections
        );
    }

    #[test]
    fn info_view_states_poisoned_recovery() {
        // A force-abandoned (poisoned) `Crashed` service surfaces an actionable Recovery
        // row stating why `[s]` is gone and that it comes back once the abandoned thread
        // finishes (no daemon restart); a plain
        // (non-poisoned) crash — re-armable via `[s]` — has no Recovery row (distinguish the
        // two per "Watch out"). Both render `✕ Crashed`, so the row is the only tell.
        let mut poisoned = five();
        poisoned.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "force-stopped; thread abandoned".into(),
                poisoned: true,
            },
            poisoned.started,
        );
        open_info(&mut poisoned);
        let v = info_view_stock(&poisoned, poisoned.started).unwrap();
        assert_eq!(row_value(&v, "Recovery"), POISON_RECOVERY);

        // A plain init-fault crash stays re-armable → no Recovery row.
        let mut plain = five();
        plain.apply(
            ServiceEvent::Crashed {
                service: "deploy_stage".into(),
                reason: "init failed".into(),
                poisoned: false,
            },
            plain.started,
        );
        open_info(&mut plain);
        let v = info_view_stock(&plain, plain.started).unwrap();
        assert!(
            v.rows().all(|(l, _)| l != "Recovery"),
            "a plain crash has no Recovery row: {:?}",
            v.sections
        );
    }

    #[test]
    fn trigger_row_carries_trigger_detail_verbatim() {
        // Wire back-compat (AC): with **no** structured `trigger_fields` (an older daemon, or
        // a kind outside the expansion set), the `Kind` row degrades to the stored flat
        // `trigger_detail` verbatim — the same one-row line the pre-overhaul view showed — and
        // no per-key sub-rows appear. `five()` seeds empty `trigger_fields`, so this is the
        // fallback path.
        let mut m = five();
        m.cards[0].trigger_detail =
            "fswatch · paths docs/ · events modify · match **/*.md".to_string();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert_eq!(
            row_value(&v, "Kind"),
            "fswatch · paths docs/ · events modify · match **/*.md"
        );
        // The flat line stays one row — the keys are *not* split into sub-rows in the fallback.
        assert!(
            v.rows()
                .all(|(l, _)| l != "paths" && l != "events" && l != "match"),
            "the fallback keeps the flat line, no sub-rows: {:?}",
            v.sections
        );
    }

    #[test]
    fn trigger_block_lays_structured_fields_not_a_dot_line() {
        // A card carrying structured `trigger_fields` renders the
        // trigger config as per-key sub-rows — the `Kind` row names the bare kind and each
        // key lays on its own row — never a ` · `-joined line. Adversarial values: a URL and a
        // space-containing list value (`Up for Grabs`), the shapes that break a naive split.
        let mut m = five();
        m.cards[0].trigger_detail = "kanban · board https://kanban.test/b/abc · \
             pick_from Up for Grabs · poll_interval 30s · max_attempts 3"
            .to_string();
        m.cards[0].trigger_fields = vec![
            ("board".into(), "https://kanban.test/b/abc".into()),
            ("pick_from".into(), "Up for Grabs".into()),
            ("poll_interval".into(), "30s".into()),
            ("max_attempts".into(), "3".into()),
        ];
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        // The `Kind` row is the bare kind — no separator, no key soup.
        assert_eq!(row_value(&v, "Kind"), "kanban");
        // Each config key is its own Title-cased row; the board URL is trimmed to its tail
        // (`…/b/abc`), the other (adversarial) values pass through verbatim.
        assert_eq!(row_value(&v, "Board"), "…/b/abc");
        assert_eq!(row_value(&v, "Pick from"), "Up for Grabs");
        assert_eq!(row_value(&v, "Poll interval"), "30s");
        assert_eq!(row_value(&v, "Max attempts"), "3");
        // No rendered row value is a ` · `-joined trigger line — the thing the overhaul kills.
        assert!(
            v.rows().all(|(_, val)| !val.contains(" · ")),
            "no row carries a ` · `-joined trigger line: {:?}",
            v.sections
        );
    }

    #[test]
    fn trim_url_tail_keeps_path_drops_scheme_host_and_passes_non_urls_through() {
        // A board URL is trimmed to its meaningful path tail; a URL with no
        // path, and any non-URL scalar, pass through untouched (nothing to trim). Adversarial:
        // a deep multi-segment path, a host-only URL, a bare value, and an empty string.
        assert_eq!(
            trim_url_tail("https://kanban.test/b/At7UjH6z/noodles"),
            "…/b/At7UjH6z/noodles"
        );
        assert_eq!(trim_url_tail("https://kanban.test/b/abc"), "…/b/abc");
        // A host-only URL has no path after the host → unchanged (nothing to trim).
        assert_eq!(trim_url_tail("https://kanban.test"), "https://kanban.test");
        // Non-URL scalars (a glob, a duration, empty) are never touched.
        assert_eq!(trim_url_tail("**/*.md"), "**/*.md");
        assert_eq!(trim_url_tail("1m–3m"), "1m–3m");
        assert_eq!(trim_url_tail(""), "");
    }

    #[test]
    fn pretty_key_sentence_cases_snake_case_config_keys() {
        // A raw config key reads as a sentence-case label — `_`→space, first char
        // upper — so only the leading word is capitalized (a word, not an acronym).
        assert_eq!(pretty_key("board"), "Board");
        assert_eq!(pretty_key("pick_from"), "Pick from");
        assert_eq!(pretty_key("require_member"), "Require member");
        assert_eq!(pretty_key("poll_interval"), "Poll interval");
        assert_eq!(pretty_key("max_attempts"), "Max attempts");
    }

    #[test]
    fn info_view_drops_the_icon_row_and_diamond() {
        // No `Icon` row anywhere, and no icon glyph appears as a row value — a service's
        // icon rides the list row, it is not detail worth a line. Drive a non-default icon so a
        // stray `Icon` row would surface a real glyph.
        let mut m = five();
        m.cards[0].icon = "🚀".to_string();
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).unwrap();
        assert!(
            v.rows().all(|(l, _)| l != "Icon"),
            "no Icon row: {:?}",
            v.sections
        );
        assert!(
            v.rows()
                .all(|(_, val)| !val.contains('🔹') && !val.contains('🚀')),
            "no icon glyph as a row value: {:?}",
            v.sections
        );
    }
    #[test]
    fn the_lane_row_and_every_members_queue_row_read_one_parallelism() {
        // Parity across a duplicated surface: the `Queues` row and the info view's `Queue`
        // row both render the lane's live width. One adversarial fixture, two readings, no
        // hand-written expected string on either side — after a `QueueParallelism` fold the
        // number the lane row shows is the number **every** member's info view shows.
        //
        // Anchored on the fold deliberately: before it the two legitimately differ, since a
        // member holding `None` renders no parallelism at all while the lane row shows the
        // `max` over its members — and the fold is the only way the number moves.
        let mut m = crate::model::testkit::queue_board();
        for width in [7u32, 2] {
            m.apply(
                ServiceEvent::QueueParallelism {
                    queue: "ops::gpu".into(),
                    parallelism: width,
                },
                m.started,
            );
            // The list's reading: the lane row's own number.
            let row = crate::layout::list_view(&m, m.started, stock())
                .rows
                .into_iter()
                .find(|r| r.name == "ops::gpu")
                .expect("the lane row");
            let crate::layout::RowKind::Queue { parallelism, .. } = row.kind else {
                panic!("the lane row carries its width");
            };
            assert_eq!(parallelism, Some(width));
            // The info view's reading, once per member of the lane.
            let members: Vec<String> = m
                .cards
                .iter()
                .filter(|c| c.queue == "ops::gpu")
                .map(|c| c.name.clone())
                .collect();
            assert!(members.len() > 1, "the lane has several members");
            for name in members {
                let mut m = m.clone();
                let idx = m
                    .visible_rows()
                    .iter()
                    .position(|r| matches!(r, crate::model::VisibleRow::Service { card, .. } if card.name == name))
                    .expect("the member's row");
                m.select_index(idx);
                open_info(&mut m);
                let view = info_view_stock(&m, m.started).expect("the info view");
                let queue_row = view
                    .rows()
                    .find(|(label, _)| label == "Queue")
                    .map(|(_, value)| value)
                    .unwrap_or_else(|| panic!("{name} shows a Queue row"));
                let parallelism = parallelism.expect("the fold gave the lane a width");
                assert!(
                    queue_row.ends_with(&format!(" · parallelism {parallelism}")),
                    "{name}: the info view reads the lane row's number, got {queue_row:?}"
                );
            }
        }
    }

    #[test]
    fn a_family_state_row_is_a_breakdown() {
        // A multi-copy family's info page describes the service once: its `State` row breaks
        // the copies down by state, most urgent first, and its counters read the family's.
        let mut m = crate::model::testkit::family_board();
        let t = m.started;
        m.apply(
            ServiceEvent::RunOk {
                service: "selfdev.develop.2".into(),
                elapsed: Duration::from_secs(5),
            },
            t + Duration::from_secs(5),
        );
        m.apply(
            ServiceEvent::RunFailed {
                service: "selfdev.develop.0".into(),
                reason: "exit 101: 解析 failed".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(9),
        );
        m.apply(
            ServiceEvent::RunStarted {
                service: "selfdev.develop.0".into(),
            },
            t + Duration::from_secs(10),
        );
        m.apply_intent(UiIntent::SelectDown);
        assert_eq!(m.selected_card().unwrap().name, "selfdev.develop");
        open_info(&mut m);
        let v = info_view_stock(&m, t + Duration::from_secs(60)).unwrap();
        let get = |label: &str| -> String {
            v.rows()
                .find(|(l, _)| l == label)
                .map(|(_, val)| val.clone())
                .unwrap_or_default()
        };
        assert_eq!(get("State"), "3 copies: 2 busy, 1 idle");
        assert_eq!(get("Runs"), "2");
        assert_eq!(get("Failures"), "1");
        assert_eq!(get("Last error"), "exit 101: 解析 failed");
        assert!(
            get("Last run").contains("(failed, 3s)"),
            "{}",
            get("Last run")
        );
        // A pool of one is singular, and a crash leads the list.
        let mut one = crate::model::testkit::family_board();
        one.cards[5].badge = Badge::Crashed;
        one.regroup_families();
        let count = one
            .row_card("harbour.夜間_backup")
            .unwrap()
            .family
            .clone()
            .unwrap();
        assert_eq!(crate::family::copies_breakdown(&count), "1 copy: 1 crashed");
    }
}
