//! The single source of truth for the **format** of a service log's tagged
//! narration lines (the overhaul of the `ShellCommandRunner`'s inline start/exit
//! prints into a column of `[RUN]`/`[OK]`/`[ERR]`/`[SIG]` start/result lines).
//!
//! Three sites emit narration into the per-service log ring — the interpreter
//! (every non-spawning step), the `ShellCommandRunner` (`run_cmd` start/exit), and
//! the `GitWorktrees` adapter (the real worktree git commands) — and each owns the
//! spawn it narrates around, so the format cannot live with any one of them without
//! the other two drifting. It lives here, in the `engine` leaf both `system`
//! adapters and the interpreter depend on, so all three render a byte-identical
//! tag column and duration form.
//!
//! This module is **format only**: it holds no sink, names no step, and measures
//! no time — the emit sites measure their own durations (the interpreter through
//! its [`Clock`](crate::clock::Clock) seam, the adapters with `Instant`) and pass
//! the result here to render.

use std::time::Duration;

/// Render a step/boundary `label` as its **natural-width** `[...]` tag, e.g.
/// `tag("RUN")` → `"[RUN]"`, `tag("OK")` → `"[OK]"`, `tag("fail")` → `"[fail]"`.
///
/// No padding and no alignment column (ADR-0042): the bracket closes immediately
/// after the label, so the tag is exactly `label.len() + 2` columns wide. Reclaiming
/// the old width-5 padding (`[ RUN ]`) returns those columns to the message. This is
/// a **single shared source**, so the unpadding necessarily reaches the headless
/// narration stream too (ADR-0042 §"Headless vs TUI split") — accepted and owned.
pub fn tag(label: &str) -> String {
    format!("[{label}]")
}

/// Render a measured span by magnitude, so a result line reads naturally at any
/// scale: `<1s` as whole milliseconds (`"5ms"`, `0` → `"0ms"`), `<60s` as seconds
/// to two decimals (`"7.23s"`), `<60m` as `"{m}m{s}s"` (`"2m48s"`), else `"{h}h{m}m"`
/// (`"1h3m"`). The chosen unit is the largest that keeps the leading number small.
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        // Sub-second: whole milliseconds (0 included → "0ms").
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

/// The conventional name of POSIX signal `sig` (e.g. `15` → `"SIGTERM"`), so a
/// signalled exit names the **real** signal rather than fabricating one. An
/// unmapped number falls back to `"SIG{n}"` — still truthful, never invented.
pub fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".to_string(),
        2 => "SIGINT".to_string(),
        3 => "SIGQUIT".to_string(),
        6 => "SIGABRT".to_string(),
        9 => "SIGKILL".to_string(),
        13 => "SIGPIPE".to_string(),
        15 => "SIGTERM".to_string(),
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

    /// A duration renders in the largest unit that keeps the number small.
    #[test]
    fn format_duration_by_magnitude() {
        assert_eq!(format_duration(Duration::from_millis(5)), "5ms");
        assert_eq!(format_duration(Duration::ZERO), "0ms");
        assert_eq!(format_duration(Duration::from_millis(7230)), "7.23s");
        assert_eq!(format_duration(Duration::from_secs(168)), "2m48s");
        assert_eq!(format_duration(Duration::from_secs(3780)), "1h3m");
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
