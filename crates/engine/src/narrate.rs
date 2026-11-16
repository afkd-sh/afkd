//! The format of a service log's tagged narration lines, and which of them a channel shows.
//! The interpreter, the shell command runner and the worktree adapter each narrate around
//! their own spawns, so the format and the [`NarrationLevel`] live here, below all three, to
//! keep the tag column and duration form byte-identical and the three agreed on what a quiet
//! channel shows. No sink, and no time measured.

use std::time::Duration;

/// Which of its narration lines a channel shows, decided by each line's tag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NarrationLevel {
    /// Every line: a service's log, and a script run with `-v`.
    #[default]
    Every,
    /// Only what went wrong: an `ERR` or `SIG` line, and the `wf` line that says an agent ran
    /// past its deadline, the cause of the `SIG` after it. A script run without `-v`, whose
    /// failed run ends with its own reason, so its `fail` line is not shown twice.
    Failures,
}

impl NarrationLevel {
    /// Whether a line tagged `tag_label` (`RUN`, `ERR`, …) is shown at this level.
    #[must_use]
    pub fn shows(self, tag_label: &str) -> bool {
        match self {
            Self::Every => true,
            Self::Failures => matches!(tag_label, "ERR" | "SIG" | "wf"),
        }
    }
}

/// Renders `label` as its natural-width tag, `[RUN]`, `[OK]`, with no padding (ADR-0042).
#[must_use]
pub fn tag(label: &str) -> String {
    format!("[{label}]")
}

/// Renders a measured span by magnitude: `5ms`, `7.23s`, `2m48s`, `1h3m`.
#[must_use]
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        return format!("{}ms", d.as_millis());
    }
    if secs < 60 {
        return format!("{:.2}s", d.as_secs_f64());
    }
    if secs < 3600 {
        return format!("{}m{}s", secs / 60, secs % 60);
    }
    format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
}

/// The conventional name of POSIX signal `sig`, `SIGTERM`, or `SIG{n}` when unmapped, so
/// a signalled exit names the real signal.
#[must_use]
pub fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".to_owned(),
        2 => "SIGINT".to_owned(),
        3 => "SIGQUIT".to_owned(),
        6 => "SIGABRT".to_owned(),
        9 => "SIGKILL".to_owned(),
        13 => "SIGPIPE".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tag renders at its natural width — no leading space, no width-5
    /// padding — so the reclaimed columns return to the message (ADR-0042).
    #[test]
    fn tag_renders_natural_width_forms() {
        assert_eq!(tag("RUN"), "[RUN]");
        assert_eq!(tag("OK"), "[OK]");
        assert_eq!(tag("ERR"), "[ERR]");
        assert_eq!(tag("SIG"), "[SIG]");
        assert_eq!(tag("wf"), "[wf]");
        assert_eq!(tag("sbox"), "[sbox]");
        assert_eq!(tag("wt"), "[wt]");
        assert_eq!(tag("if"), "[if]");
        assert_eq!(tag("fail"), "[fail]");
        // The tag is exactly the label plus its two brackets — no alignment padding.
        for label in ["RUN", "OK", "ERR", "SIG", "wf", "sbox", "wt", "if", "fail"] {
            assert_eq!(tag(label).len(), label.len() + 2, "{label}");
        }
    }

    /// Every tag is shown at `Every`; `Failures` shows only the lines that say what went
    /// wrong, the deadline's `wf` with them, and hides the steps that went well and the run's
    /// closing `fail`, which a script prints as its own last line.
    #[test]
    fn a_level_shows_the_tags_it_names() {
        let shown = ["ERR", "SIG", "wf"];
        let hidden = [
            "RUN", "OK", "BG", "fail", "queue", "lock", "wt", "sbox", "if",
        ];
        for label in shown.iter().chain(&hidden) {
            assert!(NarrationLevel::Every.shows(label), "Every hides {label}");
        }
        for label in shown {
            assert!(
                NarrationLevel::Failures.shows(label),
                "Failures hides {label}"
            );
        }
        for label in hidden {
            assert!(
                !NarrationLevel::Failures.shows(label),
                "Failures shows {label}"
            );
        }
        // A tag is matched whole and case and all.
        for label in ["err", "ERRR", "[ERR]", "", "Sig"] {
            assert!(
                !NarrationLevel::Failures.shows(label),
                "Failures shows {label:?}"
            );
        }
        assert_eq!(NarrationLevel::default(), NarrationLevel::Every);
    }

    /// A duration renders in the largest unit that keeps the number small.
    #[test]
    fn format_duration_by_magnitude() {
        assert_eq!(format_duration(Duration::from_millis(5)), "5ms");
        assert_eq!(format_duration(Duration::ZERO), "0ms");
        assert_eq!(format_duration(Duration::from_millis(7230)), "7.23s");
        assert_eq!(format_duration(Duration::from_secs(168)), "2m48s");
        assert_eq!(format_duration(Duration::from_mins(63)), "1h3m");
    }

    /// A signal renders its conventional name; an unmapped one is `SIG{n}`,
    /// never a fabricated name. The whole mapped table is pinned — a missing arm would
    /// silently degrade to the `SIG{n}` fallback, which reads plausible and is exactly
    /// the failure the "never invents a name" contract is about.
    #[test]
    fn signal_name_is_truthful() {
        for (sig, name) in [
            (1, "SIGHUP"),
            (2, "SIGINT"),
            (3, "SIGQUIT"),
            (6, "SIGABRT"),
            (9, "SIGKILL"),
            (13, "SIGPIPE"),
            (15, "SIGTERM"),
        ] {
            assert_eq!(signal_name(sig), name, "signal {sig}");
        }
        // Unmapped numbers fall back to the numeric form rather than borrowing a
        // neighbour's name: an in-range gap, a real-time signal, the boundaries, and a
        // nonsense value a `WEXITSTATUS`-style decode could hand us.
        for sig in [0, 4, 14, 16, 31, 34, 64, 255, -1, i32::MAX] {
            assert_eq!(signal_name(sig), format!("SIG{sig}"), "signal {sig}");
        }
    }
}
