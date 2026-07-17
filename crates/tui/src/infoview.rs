//! **Pure** info/detail-view layout (ADR-0030): a [`DashboardModel`] in the info view
//! → a neutral [`InfoView`] the shell turns into `ratatui` widgets.
//!
//! No TTY, no clock, and **no `ratatui` types**: the detail rows are plain
//! `(label, value)` pairs the shell owns all alignment/styling for (the ADR-0024
//! boundary), so the whole thing is unit-tested without a terminal (mirroring
//! [`crate::logview`] for the log view). The info view is a **static** detail page —
//! no scrollback, no scrollbar — so it is simpler than the log view.

use std::time::Instant;

use crate::layout::{format_elapsed, format_tokens};
use crate::legend::Hint;
use crate::model::{Badge, CardModel, DashboardModel, POISON_RECOVERY};

/// Seconds in a day — the modulus the wall-clock projection wraps on (ADR-0034).
const SECS_PER_DAY: u32 = 86_400;

/// The neutral info/detail view (ADR-0030): a title bar, the labelled detail rows, and
/// a footer of info-view keys. The shell pins the title/footer and renders the rows
/// (aligned `label  value`) between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfoView {
    /// The title-bar text: `afkd › <name> · <state>`.
    pub title: String,
    /// The labelled detail rows as neutral `(label, value)` pairs — the shell owns the
    /// alignment/styling so no `ratatui` type leaks into the pure core.
    pub rows: Vec<(String, String)>,
    /// The footer of info-view keybindings.
    pub footer: Vec<Hint>,
}

/// Lay the info view out into a neutral [`InfoView`] (ADR-0030). `now` is the shell's
/// tick clock (mirroring [`log_view`](crate::logview::log_view)'s hand-off): the total
/// run time is the cumulative **completed**-fire `busy_total` *plus* the live remainder
/// of any still-in-flight fire, so a long-running service mid-fire reads an honest
/// running total rather than `0s`. Returns `None` when the model is not in the info view
/// or the detailed service is unknown.
pub fn info_view(model: &DashboardModel, now: Instant) -> Option<InfoView> {
    let card = model.info_card()?;

    let title = format!("afkd › {} · {}", card.name, card.badge.label());

    // Total run time = completed-fire wall time + the live tail of an in-flight fire, so
    // a busy service is not summarized as `0s` (impl-feedback #3). `saturating_*` keeps a
    // backwards clock from underflowing.
    let total_run_time = match card.in_flight_since {
        Some(since) => card.busy_total + now.saturating_duration_since(since),
        None => card.busy_total,
    };

    // The list row shows only the bare `failures` count (ADR-0030 §B); this detail page is
    // the lone place afkd's swallowed-trigger `diagnostics` count is surfaced, on its own
    // explicitly-labelled row, so the two signals stay distinct without making a healthy
    // service read as broken in the list. The timing rows (`State`/`Started`/`Last run`,
    // ADR-0034) project from the wall-clock anchor.
    let mut rows = vec![
        ("Trigger".to_string(), card.trigger_detail.clone()),
        ("State".to_string(), state_phrase(card, model, now)),
        ("Started".to_string(), started_phrase(card, model, now)),
        ("Runs".to_string(), card.fires.to_string()),
        ("Failures".to_string(), card.fail.to_string()),
        (
            "Diagnostics (swallowed)".to_string(),
            card.errors.to_string(),
        ),
        ("Total run time".to_string(), format_elapsed(total_run_time)),
        // The per-service usage counter (session-only): tokens + cost summed from each
        // `AgentFinished`. A never-fired (or non-agent) service reads a calm `0` / `$0.00`.
        ("Tokens".to_string(), format_tokens(card.tokens_total)),
        ("Cost".to_string(), format!("${:.2}", card.cost_total)),
        ("Last run".to_string(), last_fire_phrase(card, model, now)),
        (
            "Last error".to_string(),
            card.last_error
                .clone()
                .unwrap_or_else(|| "none".to_string()),
        ),
        (
            "Sandbox".to_string(),
            sandbox_label(card.confined).to_string(),
        ),
    ];

    // The ADR-0028 reconcile state, only when the service was orphaned (removed but still
    // running). A healthy service has no `Config` row, so the fixed-label contract sees it
    // only when present; the value sentence is actionable and lowercase.
    if card.orphan {
        rows.push((
            "Config".to_string(),
            "orphan - removed from config; restart to stop, or re-add it".to_string(),
        ));
    }

    // A force-abandoned (poisoned) `Crashed` service is the lone unstartable crash: its
    // leaked thread can't be reclaimed, so `[s]` is gated off (Decision 2). This row states
    // why the missing key is correct and that a daemon restart is the recovery — the same
    // wording as the force-abandon modal (`shell.rs`) so the surfaces agree. Independent of
    // the orphan branch (the two facts are orthogonal). `poisoned ⟹ Crashed`, so no badge
    // guard is needed; a plain init-fault crash stays re-armable and has no Recovery row.
    if card.poisoned {
        rows.push(("Recovery".to_string(), POISON_RECOVERY.to_string()));
    }

    Some(InfoView {
        title,
        rows,
        footer: footer(),
    })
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

/// The `State` row phrase for `card`'s current badge (ADR-0034 §4), one of three
/// families keyed off the badge:
/// - **active/transitional** (`Starting`/`Idle`/`Stopping`) →
///   `<Word> for <elapsed>`;
/// - **in flight** (`Busy`) → `Busy <elapsed> (running)`;
/// - **terminal** (`Stopped`/`Crashed`) → `<Word> since <HH:MM> (<elapsed> ago)`, the
///   wall-clock moment the service settled, at minute precision.
///
/// `<elapsed>` is always the time in the current state (`now − state_entered_at`),
/// falling back to the model launch instant if the anchor is somehow unset.
fn state_phrase(card: &CardModel, model: &DashboardModel, now: Instant) -> String {
    let entered = card.state_entered_at.unwrap_or(model.started);
    let elapsed = format_elapsed(now.saturating_duration_since(entered));
    let word = card.badge.label();
    match card.badge {
        Badge::Busy => format!("{word} {elapsed} (running)"),
        Badge::Stopped | Badge::Crashed => {
            let at = format_hm(time_of_day_secs(model, entered));
            format!("{word} since {at} ({elapsed} ago)")
        }
        Badge::Starting | Badge::Idle | Badge::Stopping => {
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
/// service running its first fire never reads `none`. Only a never-run idle service reads
/// `none`.
fn last_fire_phrase(card: &CardModel, model: &DashboardModel, now: Instant) -> String {
    match card.last_fire {
        Some(fire) => {
            let at = format_hms(time_of_day_secs(model, fire.at));
            format!(
                "{at} ({}, {})",
                fire.outcome.word(),
                format_elapsed(fire.duration)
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
fn time_of_day_secs(model: &DashboardModel, t: Instant) -> u32 {
    let delta = t.saturating_duration_since(model.started).as_secs();
    ((u64::from(model.started_tod) + delta) % u64::from(SECS_PER_DAY)) as u32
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
/// Static — the info view is a detail page with no scroll/follow surface.
fn footer() -> Vec<Hint> {
    vec![
        Hint::key("i/Esc", "back"),
        Hint::key("?", "help"),
        Hint::key("q", "quit"),
    ]
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::event::ServiceEvent;
    use crate::model::{CardModel, UiIntent, ViewMode};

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
        assert!(info_view(&m, m.started).is_none());
    }

    #[test]
    fn info_view_lists_runs_trigger_total_runtime_and_last_error() {
        let mut m = five();
        let t = m.started;
        // Two fires for deploy_stage, the second failing — runs=2, errors carries 1.
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(5),
            },
            t + Duration::from_secs(5),
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t + Duration::from_secs(10),
        );
        m.apply(
            ServiceEvent::FireFailed {
                service: "deploy_stage".into(),
                reason: "deploy boom".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(13),
        );
        open_info(&mut m);
        let v = info_view(&m, m.started).unwrap();
        let get = |label: &str| -> String {
            v.rows
                .iter()
                .find(|(l, _)| l == label)
                .map(|(_, val)| val.clone())
                .unwrap_or_default()
        };
        assert_eq!(get("Trigger"), "interval 30s");
        assert_eq!(get("Runs"), "2");
        // The two error counts are disambiguated on their own rows (ADR-0030 §A): one
        // failed fire, no swallowed trigger diagnostics.
        assert_eq!(get("Failures"), "1");
        assert_eq!(get("Diagnostics (swallowed)"), "0");
        // 5s + 3s of completed fire time → "8s".
        assert_eq!(get("Total run time"), "8s");
        assert_eq!(get("Last error"), "deploy boom");
    }

    #[test]
    fn field_labels_are_title_case() {
        // The info-view field labels obey the house Title/sentence-case rule documented on
        // `Column::label`, the same way the list's column labels do — none is all-lowercase.
        let mut m = five();
        open_info(&mut m);
        let v = info_view(&m, m.started).unwrap();
        let labels: Vec<&str> = v.rows.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Trigger",
                "State",
                "Started",
                "Runs",
                "Failures",
                "Diagnostics (swallowed)",
                "Total run time",
                "Tokens",
                "Cost",
                "Last run",
                "Last error",
                "Sandbox",
            ],
        );
        // No label slipped back to its old all-lowercase form — checked through the one shared
        // casing source that also guards `Badge::label` and `Column::label`, so the three
        // Title-case label sets can never drift apart (see `docs/tui-style.md`).
        let names: Vec<&str> = v.rows.iter().map(|(l, _)| l.as_str()).collect();
        crate::legend::assert_title_case_labels(&names);
    }

    #[test]
    fn total_run_time_folds_in_the_live_in_flight_tail() {
        let mut m = five();
        let t = m.started;
        // One completed 5s fire, then a second fire still in flight for 10s at render
        // time → 5s + 10s = "15s" (impl-feedback #3: a busy service is not shown as 0s).
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(5),
            },
            t + Duration::from_secs(5),
        );
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t + Duration::from_secs(20),
        );
        open_info(&mut m);
        let v = info_view(&m, t + Duration::from_secs(30)).unwrap();
        let total = v.rows.iter().find(|(l, _)| l == "Total run time").unwrap();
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
        let v = info_view(&m, m.started).unwrap();
        assert_eq!(row_value(&v, "Tokens"), "1.5k");
        assert_eq!(row_value(&v, "Cost"), "$0.07");
        // A never-fired service reads a calm zero on both rows.
        let mut clean = five();
        open_info(&mut clean);
        let v = info_view(&clean, clean.started).unwrap();
        assert_eq!(row_value(&v, "Tokens"), "0");
        assert_eq!(row_value(&v, "Cost"), "$0.00");
    }

    #[test]
    fn last_error_reads_none_when_clean() {
        let mut m = five();
        open_info(&mut m);
        let v = info_view(&m, m.started).unwrap();
        let last = v.rows.iter().find(|(l, _)| l == "Last error").unwrap();
        assert_eq!(last.1, "none", "a clean service shows an explicit none");
    }

    #[test]
    fn title_carries_service_and_state() {
        let mut m = five();
        open_info(&mut m);
        let v = info_view(&m, m.started).unwrap();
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
        let v = info_view(&m, m.started).unwrap();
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
        crate::legend::assert_canonical_key_glyphs(&footer());
    }

    // ---- ADR-0034 timing rows: State / Started / Last run ---------------------

    /// The value of `v`'s row labelled `label`, or empty if absent.
    fn row_value(v: &InfoView, label: &str) -> String {
        v.rows
            .iter()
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
        let v = info_view(&m, t + Duration::from_secs(192)).unwrap();
        assert_eq!(row_value(&v, "State"), "Idle for 3m 12s");
        // The "for" family carries no separator between the word and the phrase.
        assert!(!row_value(&v, "State").contains('·'));
    }

    #[test]
    fn state_row_busy_reads_running() {
        let mut m = five();
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        open_info(&mut m);
        let v = info_view(&m, t + Duration::from_secs(8)).unwrap();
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
        let v = info_view(&m, stop + Duration::from_secs(300)).unwrap();
        assert_eq!(row_value(&v, "State"), "Stopped since 14:40 (5m 0s ago)");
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
            let v = info_view(&m, t + Duration::from_secs(5)).unwrap();
            let state = row_value(&v, "State");
            assert!(
                state.starts_with(word) && state.len() > word.len(),
                "badge {word}: a defined, non-empty phrase, got {state:?}"
            );
        }
    }

    #[test]
    fn started_row_reads_wallclock_and_ago() {
        let mut m = five();
        let t = m.started;
        // started_at == started (seeded); anchor so that instant reads 14:02:11.
        m.set_started_tod(14 * 3600 + 2 * 60 + 11);
        open_info(&mut m);
        let now = t + Duration::from_secs(2280); // 38m
        let v = info_view(&m, now).unwrap();
        assert_eq!(row_value(&v, "Started"), "14:02:11 (38m 0s ago)");
        // The wall-clock time is fixed; only the `ago` advances as `now` advances.
        let later = info_view(&m, now + Duration::from_secs(60)).unwrap();
        assert_eq!(row_value(&later, "Started"), "14:02:11 (39m 0s ago)");
    }

    #[test]
    fn last_run_row_reads_wallclock_outcome_and_duration() {
        let mut m = five();
        let t = m.started;
        // Anchor so the completion (+4 s) reads 14:37:48.
        m.set_started_tod(14 * 3600 + 37 * 60 + 44);
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(4),
            },
            t + Duration::from_secs(4),
        );
        open_info(&mut m);
        let v = info_view(&m, t + Duration::from_secs(10)).unwrap();
        assert_eq!(row_value(&v, "Last run"), "14:37:48 (ok, 4s)");
    }

    #[test]
    fn last_run_row_reads_failed_and_none() {
        // A never-run idle service reads `none`.
        let mut none = five();
        open_info(&mut none);
        let v = info_view(&none, none.started).unwrap();
        assert_eq!(row_value(&v, "Last run"), "none");
        // A failed run reads `(failed, …)`.
        let mut m = five();
        let t = m.started;
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireFailed {
                service: "deploy_stage".into(),
                reason: "boom".into(),
                elapsed: Duration::from_secs(3),
            },
            t + Duration::from_secs(3),
        );
        open_info(&mut m);
        let v = info_view(&m, t + Duration::from_secs(10)).unwrap();
        assert!(
            row_value(&v, "Last run").ends_with("(failed, 3s)"),
            "got {:?}",
            row_value(&v, "Last run")
        );
    }

    #[test]
    fn last_run_shows_in_flight_run_when_no_completed_fire() {
        // A service running its **first** fire has no completed run yet, but must not read
        // `none` under a busy State row — it shows the current run's start time + live
        // elapsed, the same `in_flight_since` tail `Total run time` folds from.
        let mut m = five();
        let t = m.started;
        // Anchor so the run's start reads 09:15:03; render a multi-unit elapsed later so
        // `format_elapsed` is exercised (not a single trivial second).
        m.set_started_tod(9 * 3600 + 15 * 60 + 3);
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        open_info(&mut m);
        let v = info_view(&m, t + Duration::from_secs(6 * 60 + 14)).unwrap();
        assert_eq!(row_value(&v, "Last run"), "09:15:03 (running, 6m 14s)");
        // The start wall-clock is fixed; only the live elapsed advances with `now`.
        let later = info_view(&m, t + Duration::from_secs(6 * 60 + 44)).unwrap();
        assert_eq!(row_value(&later, "Last run"), "09:15:03 (running, 6m 44s)");
    }

    #[test]
    fn last_run_prefers_completed_over_in_flight() {
        // A completed run always wins (ADR-0034 — `Last run` is the last *completed* run):
        // a second fire in flight at render does not shadow the finished one.
        let mut m = five();
        let t = m.started;
        m.set_started_tod(14 * 3600 + 37 * 60 + 44);
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t,
        );
        m.apply(
            ServiceEvent::FireOk {
                service: "deploy_stage".into(),
                elapsed: Duration::from_secs(4),
            },
            t + Duration::from_secs(4),
        );
        // A second fire is now in flight and still running at render time.
        m.apply(
            ServiceEvent::FireStarted {
                service: "deploy_stage".into(),
            },
            t + Duration::from_secs(20),
        );
        open_info(&mut m);
        let v = info_view(&m, t + Duration::from_secs(30)).unwrap();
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
        let v = info_view(&orphan, orphan.started).unwrap();
        assert_eq!(
            row_value(&v, "Config"),
            "orphan - removed from config; restart to stop, or re-add it"
        );

        // A healthy service has no Config row at all.
        let mut healthy = five();
        open_info(&mut healthy);
        let v = info_view(&healthy, healthy.started).unwrap();
        assert!(
            v.rows.iter().all(|(l, _)| l != "Config"),
            "a healthy service has no Config row: {:?}",
            v.rows
        );
    }

    #[test]
    fn info_view_states_poisoned_recovery() {
        // A force-abandoned (poisoned) `Crashed` service surfaces an actionable Recovery
        // row stating why `[s]` is gone and that a daemon restart reclaims it; a plain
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
        let v = info_view(&poisoned, poisoned.started).unwrap();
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
        let v = info_view(&plain, plain.started).unwrap();
        assert!(
            v.rows.iter().all(|(l, _)| l != "Recovery"),
            "a plain crash has no Recovery row: {:?}",
            v.rows
        );
    }

    #[test]
    fn trigger_row_carries_trigger_detail_verbatim() {
        // The pure passthrough (ADR-0034 §2/§3): the `Trigger` row renders the stored
        // `trigger_detail` exactly, whatever the app put there.
        let mut m = five();
        m.cards[0].trigger_detail =
            "fswatch · paths docs/ · events modify · glob **/*.md".to_string();
        open_info(&mut m);
        let v = info_view(&m, m.started).unwrap();
        assert_eq!(
            row_value(&v, "Trigger"),
            "fswatch · paths docs/ · events modify · glob **/*.md"
        );
    }
}
