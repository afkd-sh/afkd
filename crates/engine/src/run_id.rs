//! The run-id grammar (ADR-0050 §5): the single builder every run-minting seam
//! calls, so the keyless, manual, and unit-driven run ids can never drift.
//!
//! afkd names runs at two distinct families of seams — the keyless `PerRunSubdir`
//! arm (interval/daily/hourly/watch/monthly and manual `t`) and the per-vendor
//! kind-bearing trigger leaves (issue/pr/mr/card). Both call [`run_id`] with the
//! same civil-time [`StampTime`] and an `exists` predicate, so a single source of
//! truth produces the grammar's every example row. Pure and OS-free: it names no
//! clock and no filesystem, so every row is a table-driven unit test.

use crate::logclock::StampTime;

/// What kind of run a name describes (ADR-0050 §5), selecting the grammar's optional
/// suffix after the `<yymmdd>-<hhmmss>[-<ms>]` timestamp.
pub enum RunKind<'a> {
    /// A keyless scheduled run (interval/daily/hourly/watch/monthly): no suffix.
    Interval,
    /// A manual `t` run: `m` in the attempt slot.
    Manual,
    /// A unit-driven forge/board run: `-<kind>-<id>-<attempt>`.
    Unit {
        /// The trigger's run-id word (`issue`/`pr`/`mr`/`card`, or a plugin kind's
        /// declared `run_kind`).
        kind: &'a str,
        /// The opaque provider-supplied id for the subject (an issue/pr/mr number, a
        /// card short link — the core never parses its shape).
        id: String,
        /// The 1-based retry counter within one claim.
        attempt: u32,
    },
}

impl RunKind<'_> {
    /// The grammar suffix that follows `<yymmdd>-<hhmmss>[-<ms>]` for this kind.
    fn suffix(&self) -> String {
        match self {
            RunKind::Interval => String::new(),
            RunKind::Manual => "-m".to_string(),
            RunKind::Unit { kind, id, attempt } => format!("-{kind}-{id}-{attempt}"),
        }
    }
}

/// Build a run id for `now` and `kind` (ADR-0050 §5).
///
/// The natural name is `<yymmdd>-<hhmmss>` plus the kind's suffix (nothing for an
/// interval run, `-m` for a manual run, `-<kind>-<id>-<attempt>` for a unit-driven
/// run). If `exists(natural)` reports a same-second collision, the `-<ms>` component
/// is inserted immediately after `hhmmss` — before the kind/`-m` suffix — and that
/// name is returned instead. The conflict rule is uniform across every kind.
pub fn run_id(now: StampTime, kind: &RunKind<'_>, exists: impl Fn(&str) -> bool) -> String {
    // Filesystem-safe (ADR-0050 §5): fixed-width, no colons or spaces, unlike the log
    // stamp.
    let stem = format!(
        "{:02}{:02}{:02}-{:02}{:02}{:02}",
        now.year.rem_euclid(100),
        now.month,
        now.day,
        now.hour,
        now.minute,
        now.second
    );
    let suffix = kind.suffix();
    let natural = format!("{stem}{suffix}");
    if exists(&natural) {
        format!("{stem}-{:03}{suffix}", now.millis % 1000)
    } else {
        natural
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `StampTime` fixed at the ADR's worked-example instant (2026-07-08).
    fn at(hour: u8, minute: u8, second: u8, millis: u16) -> StampTime {
        StampTime {
            year: 2026,
            month: 7,
            day: 8,
            hour,
            minute,
            second,
            millis,
        }
    }

    /// The natural (no-conflict) name for a given kind — `exists` always false.
    fn natural(now: StampTime, kind: &RunKind<'_>) -> String {
        run_id(now, kind, |_| false)
    }

    /// The conflicted name — `exists` always true, forcing the `-<ms>` insert.
    fn conflicted(now: StampTime, kind: &RunKind<'_>) -> String {
        run_id(now, kind, |_| true)
    }

    #[test]
    fn unit_driven_normal_names_match_the_grammar_rows() {
        // ADR-0050 §5 unit-driven "normal" example rows.
        assert_eq!(
            natural(
                at(9, 0, 0, 338),
                &RunKind::Unit {
                    kind: "issue",
                    id: "42".into(),
                    attempt: 1
                }
            ),
            "260708-090000-issue-42-1"
        );
        assert_eq!(
            natural(
                at(9, 30, 0, 0),
                &RunKind::Unit {
                    kind: "pr",
                    id: "7".into(),
                    attempt: 1
                }
            ),
            "260708-093000-pr-7-1"
        );
        assert_eq!(
            natural(
                at(10, 10, 0, 0),
                &RunKind::Unit {
                    kind: "mr",
                    id: "15".into(),
                    attempt: 1
                }
            ),
            "260708-101000-mr-15-1"
        );
        assert_eq!(
            natural(
                at(6, 52, 12, 0),
                &RunKind::Unit {
                    kind: "card",
                    id: "9Ywonlbz".into(),
                    attempt: 1
                }
            ),
            "260708-065212-card-9Ywonlbz-1"
        );
        // A second attempt lands its 1-based counter in the attempt slot.
        assert_eq!(
            natural(
                at(10, 45, 0, 0),
                &RunKind::Unit {
                    kind: "issue",
                    id: "42".into(),
                    attempt: 2
                }
            ),
            "260708-104500-issue-42-2"
        );
    }

    #[test]
    fn unit_driven_conflict_inserts_ms_before_the_kind() {
        // ADR-0050 §5: the `ms` sits immediately after `hhmmss`, before `-<kind>`.
        assert_eq!(
            conflicted(
                at(9, 0, 0, 338),
                &RunKind::Unit {
                    kind: "issue",
                    id: "42".into(),
                    attempt: 1
                }
            ),
            "260708-090000-338-issue-42-1"
        );
        assert_eq!(
            conflicted(
                at(6, 52, 12, 503),
                &RunKind::Unit {
                    kind: "card",
                    id: "9Ywonlbz".into(),
                    attempt: 1
                }
            ),
            "260708-065212-503-card-9Ywonlbz-1"
        );
    }

    /// Every component renders fixed-width with no colons or spaces (ADR-0050 §5),
    /// distinct from the colon-bearing log stamp.
    #[test]
    fn run_id_components_are_filesystem_safe() {
        let id = conflicted(at(9, 5, 3, 42), &RunKind::Interval);
        assert_eq!(id, "260708-090503-042");
        // No colon or space anywhere — safe as a path component.
        assert!(!id.contains(':') && !id.contains(' '));
    }

    #[test]
    fn interval_normal_and_conflict() {
        // ADR-0050 §5 interval rows: no kind/id/attempt; `ms` on conflict.
        assert_eq!(
            natural(at(14, 30, 0, 521), &RunKind::Interval),
            "260708-143000"
        );
        assert_eq!(
            conflicted(at(14, 30, 0, 521), &RunKind::Interval),
            "260708-143000-521"
        );
    }

    #[test]
    fn manual_normal_and_conflict_put_ms_before_the_m() {
        // ADR-0050 §5 manual rows: `-m` in the attempt slot; `ms` BEFORE the `-m`.
        assert_eq!(
            natural(at(15, 2, 33, 882), &RunKind::Manual),
            "260708-150233-m"
        );
        assert_eq!(
            conflicted(at(15, 2, 33, 882), &RunKind::Manual),
            "260708-150233-882-m"
        );
    }

    #[test]
    fn the_conflict_predicate_is_queried_on_the_natural_name() {
        // The `exists` closure receives exactly the natural name (no `ms`), so a seam
        // stats `<scratch_root>/<natural>` and gets the `-ms` fallback only on a real
        // same-second collision.
        let seen = std::cell::RefCell::new(Vec::new());
        let name = run_id(at(9, 0, 0, 338), &RunKind::Interval, |candidate| {
            seen.borrow_mut().push(candidate.to_string());
            false
        });
        assert_eq!(name, "260708-090000");
        assert_eq!(*seen.borrow(), vec!["260708-090000".to_string()]);
    }
}
