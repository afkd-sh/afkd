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
            field("Started", started_phrase(card, model, now)),
            field("Last run", last_run_phrase(card, model, now)),
            field(
                "Avg run time",
                avg_run_phrase(card.runs, card.fail, card.ok_busy_total),
            ),
            field("Total run time", format_elapsed(total_run_time)),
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
            field("Failures", card.fail.to_string()),
            field("Diagnostics (swallowed)", card.errors.to_string()),
            field(
                "Last error",
                card.last_error
                    .clone()
                    .unwrap_or_else(|| "none".to_string()),
            ),
            field("Sandbox", sandbox_label(card.confined)),
        ],
    };

    // The ADR-0028 reconcile state, only when the service was orphaned (removed but still
    // running). A healthy service has no `Config` row, so the fixed-label contract sees it
    // only when present; the value sentence is actionable and lowercase.
    if card.orphan {
        health.rows.push(field(
            "Config",
            "orphan - removed from config; restart to stop, or re-add it",
        ));
    }

    // A force-abandoned (poisoned) `Crashed` service is the lone unstartable crash: while its
    // leaked thread runs it can't be re-armed, so `[s]` and `[r]` are both gated off
    // (Decision 2). This row states why the missing keys are correct and what lifts the gate
    // — that thread finishing, which reclaims the service with no daemon restart — in the
    // same wording as the force-abandon modal (`shell.rs`) so the surfaces agree. Independent of
    // the orphan branch (the two facts are orthogonal). `poisoned ⟹ Crashed`, so no badge
    // guard is needed; a plain init-fault crash stays re-armable and has no Recovery row.
    if card.poisoned {
        health.rows.push(field("Recovery", POISON_RECOVERY));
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

/// A single `label: value` [`Row::Field`].
fn field(label: &str, value: impl Into<String>) -> Row {
    Row::Field((label.to_string(), value.into()))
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
        field("State", state_phrase(card, model, now)),
        field("Group", group_label(card)),
    ];
    // The `queue NAME` lane, only when the service joined one — a lane-less service is the
    // common case and a `none` row would be noise (the `Config`/`Recovery` shape below). The
    // value is the daemon's **resolved** canonical name, rendered verbatim: two cards reading
    // the same string are provably on the same lane. It sits under `Group` so the namespace
    // bucket and the exclusion bucket read as a pair. The lane carries the **level** it
    // waits at as a parenthetical (`ops.heavy (high)`, the shape `Next run`/`Last run`
    // already use), because a place on a lane is the pair: the level is what decides when a
    // waiting service actually gets its turn, so it is the fact that explains a long
    // `Queued` dwell. Shown for `normal` too — a bare `queue NAME` *is* normal, and hiding
    // it would leave the operator guessing whether the daemon knows the level. A card whose
    // lane is known but whose level is not (wire skew, or a husk that learned its lane from
    // a live `Queued` event) renders the bare lane, with no empty parenthetical.
    //
    // The lane's **capacity** — how many runs it admits at once — follows on a ` · `
    // suffix, because it is the operator's aim before pressing `+`/`-`: the keys send an
    // absolute target computed from this very number. It is the daemon's *live* capacity, not
    // the declared one, so a lane widened at runtime reads what it currently is. A card whose
    // daemon sent **none** (wire skew, or a lane with no live slot) renders the bare lane with
    // no trailing separator, exactly as a missing level renders no parenthetical. A capacity of
    // `0` is not that case — it is a capacity the lane holds, so it reads `· capacity 0`
    // (ADR-0079 §2h).
    if !card.queue.is_empty() {
        let mut lane = if card.queue_priority.is_empty() {
            card.queue.clone()
        } else {
            format!("{} ({})", card.queue, card.queue_priority)
        };
        if let Some(capacity) = card.queue_capacity {
            lane.push_str(&format!(" · capacity {capacity}"));
        }
        rows.push(field("Queue", lane));
    }
    rows.push(field("Next run", next_run_phrase(card, model, now)));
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
        return vec![field("Kind", card.trigger_detail.clone())];
    }
    let mut rows = vec![field("Kind", trigger_kind(card))];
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
    use crate::event::{ServiceEvent, ServiceSpec};
    use crate::keys::testkit::stock;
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

    /// The page as text: the title, the `About` band when there is one, then each section's
    /// header over its `Label = value` rows (a `Pair`'s two cells on one line, split by
    /// ` | `), then the footer.
    fn page(v: &InfoView) -> String {
        let mut out = vec![v.title.clone()];
        if let Some(about) = &v.about {
            out.push(format!("{ABOUT_HEADER}: {about}"));
        }
        for section in &v.sections {
            out.push(section.header.clone());
            for row in &section.rows {
                let cells: Vec<String> = row
                    .cells()
                    .iter()
                    .map(|(label, value)| format!("{label} = {value}"))
                    .collect();
                out.push(format!("  {}", cells.join(" | ")));
            }
        }
        out.push(crate::legend::render_text(&v.footer));
        out.join("\n")
    }

    /// Every section header and row label on `v`'s page.
    fn labels(v: &InfoView) -> Vec<&str> {
        v.sections
            .iter()
            .flat_map(|s| {
                std::iter::once(s.header.as_str())
                    .chain(s.rows.iter().flat_map(Row::cells).map(|(l, _)| l.as_str()))
            })
            .collect()
    }

    #[test]
    fn the_info_view_reads_its_golden() {
        // ADR-0030/0034: the page is five sections in a fixed order. Overview holds the
        // at-a-glance scalars — the `Queue` row only on a lane, verbatim with its level and the
        // daemon's live capacity, and no `Icon` row (the diamond rides the list row); Trigger
        // lays structured config keys on sentence-cased rows (a board URL trimmed to its tail)
        // or degrades to the flat line; Activity projects the wall clock from the launch
        // anchor; Usage derives the success rate and averages successful runs only; Health
        // carries the conditional orphan `Config` and poisoned `Recovery` rows. Every label
        // and header is Title case.
        let rich = || {
            let mut m = model_on_lane_sized("インフラ.重いキュー", "high", Some(2));
            m.started_tod = 14 * 3600 + 40 * 60;
            let at = drive_runs(&mut m, &MIXED_RUNS);
            for (tokens, cost) in [(1_200, 0.05), (300, 0.02)] {
                m.apply(
                    ServiceEvent::AgentFinished {
                        service: "deploy_stage".into(),
                        turns: Some(2),
                        tokens: Some(tokens),
                        cost: Some(cost),
                    },
                    at,
                );
            }
            m.apply(
                ServiceEvent::Orphaned {
                    service: "deploy_stage".into(),
                },
                at,
            );
            let card = &mut m.cards[0];
            card.icon = "🚀".to_string();
            card.description = "mails the 每日 listing summary ✓ to the ops list".to_string();
            card.trigger_detail = "kanban · board https://kanban.test/b/At7UjH6z/noodles · \
                pick_from Up for Grabs · require_member self · poll_interval 30s"
                .to_string();
            card.trigger_fields = vec![
                (
                    "board".into(),
                    "https://kanban.test/b/At7UjH6z/noodles".into(),
                ),
                ("pick_from".into(), "Up for Grabs".into()),
                ("require_member".into(), "self".into()),
                ("poll_interval".into(), "30s".into()),
            ];
            card.next_run_at = Some(at + Duration::from_secs(12 * 60));
            (m, at)
        };
        let sparse = || {
            let mut m = five();
            m.started_tod = 9 * 3600 + 15 * 60 + 3;
            m.cards[0].trigger_detail =
                "fswatch · paths docs/ · events modify · match **/*.md".to_string();
            open_info(&mut m);
            let at = m.started + Duration::from_secs(2_280);
            (m, at)
        };
        let poisoned = || {
            let mut m = five();
            m.started_tod = 23 * 3600 + 58 * 60;
            m.apply(
                ServiceEvent::Crashed {
                    service: "deploy_stage".into(),
                    reason: "force-stopped; thread abandoned".into(),
                    poisoned: true,
                },
                m.started,
            );
            // A stale deadline: `Next run` counts down for an `Idle` card only.
            m.cards[0].next_run_at = Some(m.started + Duration::from_secs(90));
            open_info(&mut m);
            let at = m.started + Duration::from_secs(300);
            (m, at)
        };
        let goldens = [
            (
                "rich",
                rich(),
                "\
afkd › deploy_stage · Idle
About: mails the 每日 listing summary ✓ to the ops list
Overview
  State = Idle for 1s
  Group = ops
  Queue = インフラ.重いキュー (high) · capacity 2
  Next run = 14:57 (in 12m)
Trigger
  Kind = kanban
  Board = …/b/At7UjH6z/noodles
  Pick from = Up for Grabs
  Require member = self
  Poll interval = 30s
Activity
  Started = 14:40:00 (5m 4s ago)
  Last run = 14:45:03 (ok, 1m)
  Avg run time = 1m
  Total run time = 5m
Usage
  Runs = 4 | Tokens = 1.5k
  Cost = $0.07 | Stats = 75% ok
Health
  Failures = 1
  Diagnostics (swallowed) = 0
  Last error = boom
  Sandbox = host
  Config = orphan - removed from config; restart to stop, or re-add it
i/Esc back  ? help  q quit",
            ),
            (
                "sparse",
                sparse(),
                "\
afkd › deploy_stage · Starting
Overview
  State = Starting for 38m
  Group = top-level
  Next run = none
Trigger
  Kind = fswatch · paths docs/ · events modify · match **/*.md
Activity
  Started = 09:15:03 (38m ago)
  Last run = none
  Avg run time = n/a
  Total run time = 0s
Usage
  Runs = 0 | Tokens = 0
  Cost = $0.00 | Stats = n/a
Health
  Failures = 0
  Diagnostics (swallowed) = 0
  Last error = none
  Sandbox = host
i/Esc back  ? help  q quit",
            ),
            (
                "poisoned",
                poisoned(),
                "\
afkd › deploy_stage · Crashed
Overview
  State = Crashed since 23:58 (5m ago)
  Group = top-level
  Next run = none
Trigger
  Kind = interval 30s
Activity
  Started = 23:58:00 (5m ago)
  Last run = none
  Avg run time = n/a
  Total run time = 0s
Usage
  Runs = 0 | Tokens = 0
  Cost = $0.00 | Stats = n/a
Health
  Failures = 0
  Diagnostics (swallowed) = 1
  Last error = force-stopped; thread abandoned
  Sandbox = host
  Recovery = force-abandoned; its thread has not finished yet
i/Esc back  ? help  q quit",
            ),
        ];
        for (case, (m, at), want) in goldens {
            let v = info_view_stock(&m, at).expect("the info view is open");
            assert_eq!(page(&v), want, "{case}");
            let mut names = labels(&v);
            names.push(ABOUT_HEADER);
            crate::legend::assert_title_case_labels(&names);
        }

        // The `About` band is not a row: without its sentence the page draws no band and the
        // same sections and labels, so ADR-0034 §C's locked row set is untouched.
        let (mut m, at) = rich();
        let with = info_view_stock(&m, at).expect("open");
        m.cards[0].description.clear();
        let without = info_view_stock(&m, at).expect("open");
        assert_eq!(without.about, None);
        assert_eq!(labels(&with), labels(&without));

        // Outside the info view there is no page to lay out.
        let list = five();
        assert!(info_view_stock(&list, list.started).is_none());

        // A plain init-fault crash stays re-armable, so only the poisoned one names Recovery.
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
        let v = info_view_stock(&plain, plain.started).expect("open");
        assert!(v.rows().all(|(l, _)| l != "Recovery"), "{:?}", v.sections);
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
    /// [`the_info_view_reads_its_golden`]).
    const MIXED_RUNS: [(bool, u64); 4] = [(true, 90), (true, 30), (false, 120), (true, 60)];

    #[test]
    fn the_derived_usage_rows_never_fabricate() {
        // `Avg run time` reads `n/a`, never a misleading `0s`, for a service whose every run
        // failed (though `Runs`/`Failures`/`Total run time` are all real) and for one that never
        // ran. And both sides of `runs − failures` arrive off the wire, so an impossible
        // `fail > runs` renders calmly rather than panicking on the subtraction or the division.
        let mut failed_only = five();
        let failed_at = drive_runs(&mut failed_only, &[(false, 90), (false, 30), (false, 240)]);
        let mut hostile = five();
        (hostile.cards[0].runs, hostile.cards[0].fail) = (3, 7);
        hostile.cards[0].busy_total = Duration::from_secs(600);
        hostile.cards[0].ok_busy_total = Duration::from_secs(120);
        let never = five();
        let never_at = never.started;
        let hostile_at = hostile.started;
        // (case, model, now → Runs, Failures, Total run time, Avg run time, Stats).
        for (case, mut m, at, want) in [
            (
                "every run failed",
                failed_only,
                failed_at,
                ["3", "3", "6m", "n/a", "0% ok"],
            ),
            ("never ran", never, never_at, ["0", "0", "0s", "n/a", "n/a"]),
            (
                "fail > runs",
                hostile,
                hostile_at,
                ["3", "7", "10m", "n/a", "0% ok"],
            ),
        ] {
            open_info(&mut m);
            let v = info_view_stock(&m, at).expect("open");
            let got = [
                "Runs",
                "Failures",
                "Total run time",
                "Avg run time",
                "Stats",
            ]
            .map(|label| row_value(&v, label));
            assert_eq!(got, want, "{case}");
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
        // On this page `Avg run time` and `Total run time` are one duration vocabulary at every
        // tier, so one ok run (whose average is its total) is never spelled two ways.
        for secs in [45u64, 62, 134, 3_600, 14_580, 86_400, 273_600] {
            let mut m = five();
            let at = drive_runs(&mut m, &[(true, secs)]);
            open_info(&mut m);
            let v = info_view_stock(&m, at).unwrap();
            assert_eq!(
                row_value(&v, "Avg run time"),
                row_value(&v, "Total run time"),
                "one ok run of {secs}s",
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
    fn the_state_row_phrases_every_badge() {
        // ADR-0034 §4, one row per badge, each reached through the real fold: the active and
        // transitional words read `<Word> for <elapsed>`, a lane wait names its lane, a run in
        // flight reads `Busy <elapsed> (running)`, and the terminal pair reads the wall-clock
        // minute it settled (`since HH:MM`) and how long ago.
        let event = |make: fn(String) -> ServiceEvent| Some(make("deploy_stage".into()));
        let cases: [(Option<ServiceEvent>, &str); 8] = [
            (None, "Starting for 3m 12s"),
            (
                event(|service| ServiceEvent::Armed { service }),
                "Idle for 3m 12s",
            ),
            (
                event(|service| ServiceEvent::Queued {
                    service,
                    queue: "ops.heavy".into(),
                }),
                "Queued for 3m 12s (waiting on ops.heavy)",
            ),
            (
                event(|service| ServiceEvent::Checking { service }),
                "Checking for 3m 12s",
            ),
            (
                event(|service| ServiceEvent::RunStarted { service }),
                "Busy 3m 12s (running)",
            ),
            (
                event(|service| ServiceEvent::Stopping { service }),
                "Stopping for 3m 12s",
            ),
            (
                event(|service| ServiceEvent::Paused {
                    service,
                    paused: true,
                }),
                "Stopped since 14:40 (3m 12s ago)",
            ),
            (
                event(|service| ServiceEvent::Crashed {
                    service,
                    reason: "init failed".into(),
                    poisoned: false,
                }),
                "Crashed since 14:40 (3m 12s ago)",
            ),
        ];
        for (event, want) in cases {
            let mut m = five();
            m.started_tod = 14 * 3600 + 40 * 60;
            m.cards[0].queue = "ops.heavy".into();
            if let Some(event) = event {
                m.apply(event, m.started);
            }
            open_info(&mut m);
            let v = info_view_stock(&m, m.started + Duration::from_secs(192)).expect("open");
            assert_eq!(row_value(&v, "State"), want);
        }
    }

    /// The list's badge elapsed for `name` at `now`, if its row draws one.
    fn badge_elapsed(m: &DashboardModel, name: &str, now: Instant) -> Option<String> {
        crate::layout::list_view(m, now, stock())
            .rows
            .iter()
            .find(|r| r.name == name)
            .and_then(|r| match &r.kind {
                crate::layout::RowKind::Service { elapsed, .. } => elapsed.clone(),
                _ => None,
            })
    }

    #[test]
    fn the_badge_elapsed_and_the_state_row_read_one_dwell() {
        // Parity (the `crates/app/src/parity.rs` posture — one fixture, two assertions): the
        // list's badge elapsed and this view's `State` phrase render the **same**
        // `state_entered_at` through one formatter, so neither can come out right while the
        // other is wrong.
        //
        // A fresh attach back-dates the anchor from the snapshot's `state_ms`, to before
        // `model.started`: every badge reads the true dwell (1h 53m, a long drain, not
        // seconds counting from the attach), and the terminal pair's
        // `since HH:MM` projects *backwards* through midnight from the 00:20 attach. The attach
        // instant is projected forward from the anchor, so the pre-attach anchor is
        // representable on any machine's monotonic clock.
        let entered = Instant::now();
        let started = entered + Duration::from_secs(6_780);
        let mut cards = vec![CardModel::seed("noodles_dev", "interval 30s", false)];
        cards[0].state_entered_at = Some(entered);
        let mut attach = DashboardModel::seed("afkd.conf", started, cards);
        attach.started_tod = 20 * 60;
        open_info(&mut attach);
        for (badge, state) in [
            (Badge::Stopping, "Stopping for 1h 53m"),
            (Badge::Starting, "Starting for 1h 53m"),
            (Badge::Idle, "Idle for 1h 53m"),
            // A husk names no lane, so its wait reads the bare phrase.
            (Badge::Queued, "Queued for 1h 53m"),
            (Badge::Checking, "Checking for 1h 53m"),
            (Badge::Busy, "Busy 1h 53m (running)"),
            (Badge::Stopped, "Stopped since 22:27 (1h 53m ago)"),
            (Badge::Crashed, "Crashed since 22:27 (1h 53m ago)"),
        ] {
            attach.cards[0].badge = badge;
            let v = info_view_stock(&attach, started).expect("open");
            assert_eq!(row_value(&v, "State"), state, "{badge:?}");
            if let Some(elapsed) = badge_elapsed(&attach, "noodles_dev", started) {
                assert_eq!(
                    elapsed, "1h 53m",
                    "{badge:?}: the list reads the same dwell"
                );
            }
        }
        assert_eq!(
            badge_elapsed(&attach, "noodles_dev", started),
            None,
            "a Crashed row draws no elapsed"
        );
        attach.cards[0].badge = Badge::Stopping;
        assert_eq!(
            badge_elapsed(&attach, "noodles_dev", started).as_deref(),
            Some("1h 53m")
        );
        // The forward direction is untouched: an anchor after the attach projects ahead.
        attach.cards[0].badge = Badge::Stopped;
        attach.cards[0].state_entered_at = Some(started + Duration::from_secs(300));
        let v = info_view_stock(&attach, started + Duration::from_secs(360)).expect("open");
        assert_eq!(row_value(&v, "State"), "Stopped since 00:25 (1m ago)");

        // A lane wait, then the check it hands over to, through the **real** fold: each badge
        // reads its own dwell (the check's measured from the hand-over, not from the wait), and
        // only the wait names its lane — the check is past the door.
        let mut m = five();
        let t = m.started;
        m.cards[0].queue = "ops.heavy".to_string();
        m.apply(
            ServiceEvent::Queued {
                service: "deploy_stage".into(),
                queue: "ops.heavy".into(),
            },
            t,
        );
        open_info(&mut m);
        let waited = t + Duration::from_secs(4_412);
        let v = info_view_stock(&m, waited).expect("open");
        assert_eq!(
            row_value(&v, "State"),
            "Queued for 1h 13m (waiting on ops.heavy)"
        );
        assert_eq!(
            badge_elapsed(&m, "deploy_stage", waited).as_deref(),
            Some("1h 13m")
        );
        m.apply(
            ServiceEvent::Checking {
                service: "deploy_stage".into(),
            },
            waited,
        );
        let checked = waited + Duration::from_secs(95);
        let v = info_view_stock(&m, checked).expect("open");
        assert_eq!(row_value(&v, "State"), "Checking for 1m 35s");
        assert_eq!(
            badge_elapsed(&m, "deploy_stage", checked).as_deref(),
            Some("1m 35s")
        );
    }

    #[test]
    fn last_run_reads_the_completed_run_else_the_in_flight_one() {
        // ADR-0034: `Last run` is the last **completed** run, and one still in flight does not
        // shadow it; but a service on its very first run shows that run's start and live
        // elapsed (the `in_flight_since` tail `Total run time` folds), never `none` under a busy
        // State row. The start's wall clock is fixed; only the elapsed advances.
        let mut first = five();
        let t = first.started;
        first.started_tod = 9 * 3600 + 15 * 60 + 3;
        first.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        open_info(&mut first);
        for (secs, want) in [
            (374, "09:15:03 (running, 6m 14s)"),
            (404, "09:15:03 (running, 6m 44s)"),
        ] {
            let v = info_view_stock(&first, t + Duration::from_secs(secs)).expect("open");
            assert_eq!(row_value(&v, "Last run"), want);
        }

        let mut second = five();
        second.started_tod = 14 * 3600 + 37 * 60 + 44;
        let at = drive_runs(&mut second, &[(true, 4)]);
        second.apply(
            ServiceEvent::RunStarted {
                service: "deploy_stage".into(),
            },
            at + Duration::from_secs(15),
        );
        open_info(&mut second);
        let v = info_view_stock(&second, at + Duration::from_secs(25)).expect("open");
        assert_eq!(row_value(&v, "Last run"), "14:37:48 (ok, 4s)");
    }

    /// Fold a `queue` lane onto the `five()` fixture's selected card through the **real**
    /// `Changed` reducer — the seam a lane edit actually travels — with its **level** and its
    /// live **capacity** (`None`: the daemon sent none), and open the info view. Everything
    /// else is the card's stock metadata.
    fn model_on_lane_sized(lane: &str, priority: &str, capacity: Option<u32>) -> DashboardModel {
        let mut m = five();
        m.apply(
            ServiceEvent::Changed {
                service: "deploy_stage".into(),
                spec: ServiceSpec {
                    trigger_label: "interval 30s".into(),
                    trigger_detail: "interval · every 30s".into(),
                    group: "ops".into(),
                    icon: "🔹".into(),
                    queue: lane.to_string(),
                    queue_priority: priority.to_string(),
                    queue_capacity: capacity,
                    ..ServiceSpec::default()
                },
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
    fn the_queue_row_reads_lane_level_and_capacity() {
        // The `Queue` row composes three optional parts — the lane verbatim, its level as a
        // parenthetical, the daemon's live capacity on a ` · ` suffix — and each seam holds on
        // its own: a missing level leaves no empty `()`, a missing capacity no dangling `·`,
        // and a capacity of zero is a capacity (ADR-0079 §2h), not silence. Nothing but a lane
        // conjures the row, and it keeps its place between `Group` and `Next run`.
        let lane = "ops.媒体-gpu";
        // (lane, level, capacity → the row, or `None` for no row at all).
        let cases = [
            (
                lane,
                "high",
                Some(2),
                Some("ops.媒体-gpu (high) · capacity 2"),
            ),
            (lane, "", Some(4), Some("ops.媒体-gpu · capacity 4")),
            (
                lane,
                "normal",
                Some(0),
                Some("ops.媒体-gpu (normal) · capacity 0"),
            ),
            (lane, "normal", None, Some("ops.媒体-gpu (normal)")),
            (lane, "", None, Some(lane)),
            (
                "release.a-very-long-serialising-lane-name-for-one-runner",
                "normal",
                None,
                Some("release.a-very-long-serialising-lane-name-for-one-runner (normal)"),
            ),
            // The lane cleared across a reload: neither a level nor a capacity keeps the row.
            ("", "normal", Some(8), None),
        ];
        for (lane, level, capacity, want) in cases {
            let m = model_on_lane_sized(lane, level, capacity);
            let v = info_view_stock(&m, m.started).expect("open");
            let row = v
                .rows()
                .find(|(l, _)| l == "Queue")
                .map(|(_, value)| value.as_str());
            assert_eq!(row, want, "{lane:?} {level:?} {capacity:?}");
            let overview = if want.is_some() {
                vec!["State", "Group", "Queue", "Next run"]
            } else {
                vec!["State", "Group", "Next run"]
            };
            assert_eq!(section_labels(&v, "Overview"), overview);
        }

        // A husk learns its lane from a live `Queued` event and nothing else, so it reads bare.
        let mut m = five();
        m.apply(
            ServiceEvent::Queued {
                service: "deploy_stage".into(),
                queue: "ops.heavy".into(),
            },
            m.started,
        );
        open_info(&mut m);
        let v = info_view_stock(&m, m.started).expect("open");
        assert_eq!(row_value(&v, "Queue"), "ops.heavy");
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
    fn the_lane_row_and_every_members_queue_row_read_one_capacity() {
        // Parity across a duplicated surface: the `Queues` row and the info view's `Queue`
        // row both render the lane's live capacity. One adversarial fixture, two readings, no
        // hand-written expected string on either side — after a `QueueCapacity` fold the
        // number the lane row shows is the number **every** member's info view shows.
        //
        // Anchored on the fold deliberately: before it the two legitimately differ, since a
        // member holding `None` renders no capacity at all while the lane row shows the
        // `max` over its members — and the fold is the only way the number moves.
        let mut m = crate::model::testkit::queue_board();
        for target in [7u32, 2] {
            m.apply(
                ServiceEvent::QueueCapacity {
                    queue: "ops.gpu".into(),
                    capacity: target,
                },
                m.started,
            );
            // The list's reading: the lane row's own number.
            let row = crate::layout::list_view(&m, m.started, stock())
                .rows
                .into_iter()
                .find(|r| r.name == "ops.gpu")
                .expect("the lane row");
            let crate::layout::RowKind::Queue { capacity, .. } = row.kind else {
                panic!("the lane row carries its capacity");
            };
            assert_eq!(capacity, Some(target));
            // The info view's reading, once per member of the lane.
            let members: Vec<String> = m
                .cards
                .iter()
                .filter(|c| c.queue == "ops.gpu")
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
                let capacity = capacity.expect("the fold gave the lane a capacity");
                assert!(
                    queue_row.ends_with(&format!(" · capacity {capacity}")),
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
