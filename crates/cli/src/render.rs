//! Terminal rendering owned by the binary: usage text, the structured
//! `ConfigError` banner, the generic unexpected-error path, and the run-mode
//! lines. All styling lives here; `afkd-app` stays free of terminal concerns.

use afkd_app::afkd_config::{ConfigError, ConfigWarning};
use afkd_app::{
    BootstrapError, DefaultConfigPathError, ProbeFinding, ProbeOutcome, ReadinessReport,
    ServiceDescription,
};
use termcolor::{Color, ColorChoice, ColorSpec, StandardStream, WriteColor};

use std::io::{self, Write};

/// One-line description of what afkd does, shown under the title.
const TAGLINE: &str = "Turn tasks from a configurable source into AI-driven changes.";

/// Where to send users for more than the built-in help can say.
const DOCS_URL: &str = "https://github.com/afkd/afkd";

/// Label-column width for the `COMMANDS`/`OPTIONS` two-column rows.
const ITEM_WIDTH: usize = 15;

/// Label-column width for the (wider) `EXAMPLES` invocations.
const EXAMPLE_WIDTH: usize = 18;

/// Print the polished help screen to stdout — the `-h`/`--help` path; the caller
/// exits with success.
pub fn help(version: &str) {
    let mut out = StandardStream::stdout(ColorChoice::Auto);
    let _ = write_usage(&mut out, version);
}

/// Render the title, tagline, and the aligned `USAGE`/`COMMANDS`/`OPTIONS`/
/// `EXAMPLES` sections to any color-aware sink. All styling lives here; color
/// auto-disables on a non-TTY and honors `NO_COLOR` because the public entry
/// point opens the stream with [`ColorChoice::Auto`].
fn write_usage(out: &mut dyn WriteColor, version: &str) -> io::Result<()> {
    bold(out, "afkd")?;
    writeln!(out, " {version}")?;
    writeln!(out, "{TAGLINE}")?;
    writeln!(out)?;

    header(out, "USAGE")?;
    writeln!(
        out,
        "  afkd [PATH] [options]    Poll the backlog for the next task and carry it out."
    )?;
    writeln!(
        out,
        "  afkd <command> [PATH]    Run a read-only diagnostic (validate, doctor)."
    )?;
    writeln!(out)?;

    header(out, "COMMANDS")?;
    row(
        out,
        "validate [PATH]",
        "Check a config loads and constructs, then report.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "doctor [PATH]",
        "Check this host can run the config, then report.",
        ITEM_WIDTH,
    )?;
    writeln!(out)?;

    header(out, "OPTIONS")?;
    row(
        out,
        "-i, --interactive",
        "Attach the live TUI dashboard instead of log output.",
        ITEM_WIDTH,
    )?;
    row(out, "-h, --help", "Show this help.", ITEM_WIDTH)?;
    row(out, "-V, --version", "Print the version.", ITEM_WIDTH)?;
    writeln!(out)?;

    header(out, "EXAMPLES")?;
    row(
        out,
        "afkd",
        "Carry out the next task, then wind down.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd -i",
        "Same, with the live TUI dashboard.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd validate",
        "Check afkd.conf is well-formed.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd doctor",
        "Check this host can run afkd.conf.",
        EXAMPLE_WIDTH,
    )?;
    row(out, "afkd --help", "Show this help.", EXAMPLE_WIDTH)?;
    row(out, "afkd --version", "Print the version.", EXAMPLE_WIDTH)?;
    writeln!(out)?;

    writeln!(out, "See {DOCS_URL} for documentation.")
}

/// A bold section header on its own line.
fn header(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    bold(out, text)?;
    writeln!(out)
}

/// One two-column row: a left-aligned `label` padded to `width`, then `desc`.
fn row(out: &mut dyn WriteColor, label: &str, desc: &str, width: usize) -> io::Result<()> {
    writeln!(out, "  {label:<width$}{desc}")
}

/// Write `text` in bold (best effort), then reset.
fn bold(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    let mut spec = ColorSpec::new();
    spec.set_bold(true);
    out.set_color(&spec)?;
    write!(out, "{text}")?;
    out.reset()
}

/// Refuse unrecognized input, naming the offending words; written to stderr.
pub fn refusal(words: &[String]) {
    eprintln!("afkd: refusing unrecognized input: {}", words.join(" "));
}

/// The one-line stderr deprecation notice for the hidden `run` alias (ADR-0029).
/// It is the *sole* intentional difference from a bare invocation — stdout and the
/// exit code stay byte-for-byte identical — steering the operator to bare `afkd`.
pub fn run_alias_deprecation() {
    eprintln!("{}", run_alias_deprecation_notice());
}

/// The exact deprecation-notice text, split out so a unit test can pin it without
/// capturing process stderr (mirrors the `service_plan_line` seam).
pub(crate) fn run_alias_deprecation_notice() -> &'static str {
    "afkd: `run` is deprecated - invoke afkd directly \
     (the `run` alias will be removed in a future release)."
}

/// The run-mode refusal when no runnable service is configured.
pub fn no_service() {
    eprintln!("No runnable service is configured.");
}

/// Render the full `validate` report: the deprecation-warning card (one aligned
/// `⚠ path:line … → use` line per occurrence) to **stderr**, then the `✓ path: valid`
/// verdict to **stdout**, then — when any warning is present — the `⚠ N deprecated
/// keys (…)` caveat to **stderr**. Warnings and caveat share the stderr block so the
/// column alignment is computed and printed together; the verdict rides stdout, the
/// established "notices to stderr, verdict to stdout" split.
///
/// The `⚠`/`✓` glyphs and the column alignment live **here** (the layer that owns
/// terminal presentation); the *wording* is composed from [`ConfigWarning`]'s own
/// accessors, never re-phrased.
pub fn validate_report(path: &str, warnings: &[ConfigWarning]) {
    for line in deprecation_lines(warnings) {
        eprintln!("{line}");
    }
    println!("{}", valid_verdict(path));
    if let Some(caveat) = deprecation_caveat(warnings) {
        eprintln!("{caveat}");
    }
}

/// The `✓ <path>: valid` verdict line — the single confirmation that the named config
/// parsed, resolved, and constructed cleanly (ADR-0010). Split out so its exact text
/// is assertable without capturing process stdout.
pub(crate) fn valid_verdict(path: &str) -> String {
    format!("✓ {path}: valid")
}

/// Render the deprecation warnings as an aligned card: one `⚠ <path:line>  <deprecated
/// key … in …>  → use <preferred>` line per occurrence, with the `path:line` and the
/// `deprecated key` body each padded into a column so the `→ use` fixes line up
/// vertically across the **whole set**. Empty input renders no lines.
///
/// Alignment is a set-level property (the columns are the max widths over every
/// warning), which is why this takes the whole slice rather than formatting one
/// warning at a time. The wording is [`ConfigWarning`]'s to phrase (via its
/// accessors); this only measures, pads, and prefixes the glyph.
pub(crate) fn deprecation_lines(warnings: &[ConfigWarning]) -> Vec<String> {
    let w1 = warnings
        .iter()
        .map(|w| w.location().chars().count())
        .max()
        .unwrap_or(0);
    let w2 = warnings
        .iter()
        .map(|w| w.deprecation_note().chars().count())
        .max()
        .unwrap_or(0);
    warnings
        .iter()
        .map(|w| {
            format!(
                "  ⚠ {loc:<w1$}  {note:<w2$}  → {fix}",
                loc = w.location(),
                note = w.deprecation_note(),
                fix = w.fix_note(),
            )
        })
        .collect()
}

/// The `⚠ N deprecated keys (<distinct mappings>)` caveat summarizing the warnings:
/// `N` is the total count and the parenthetical lists the distinct
/// deprecated→preferred mappings actually present, deduplicated in first-encounter
/// order. `None` when there are no warnings (the caveat only appears when N ≥ 1).
pub(crate) fn deprecation_caveat(warnings: &[ConfigWarning]) -> Option<String> {
    if warnings.is_empty() {
        return None;
    }
    let mut mappings: Vec<String> = Vec::new();
    for w in warnings {
        let mapping = w.mapping();
        if !mappings.contains(&mapping) {
            mappings.push(mapping);
        }
    }
    Some(format!(
        "⚠ {} deprecated keys ({})",
        warnings.len(),
        mappings.join(", ")
    ))
}

/// The `doctor` readiness report (ADR-0014 §8), for **both** the ready and the
/// not-ready verdicts. The caller derives the exit code from the report's own
/// `is_ready()` (0 / 3) and hands the same report here; this renderer derives the
/// per-row wording and the summary line from the findings, so there is **one**
/// presentation path rather than two near-identical entry points.
///
/// The output is (ADR-0014 §8 shape): the `validate` confirmation line that the
/// config is well-formed (a not-ready verdict means the *host* is the problem, not
/// the config), the per-probe `readiness:` block, and a final summary. An empty
/// probe set (no construct declared a host need) renders `readiness: ok
/// (0 checks)` — truthful about the *empty* set rather than claiming checks passed.
///
/// Slice C distinction (ADR-0014 §12): the two failing outcomes render with
/// **different markers and different prose** because the operator's next action
/// differs. [`ProbeOutcome::NotReady`] (the tool/backend is absent or cannot
/// confine) shows `FAILED` — *install/provision it*. [`ProbeOutcome::Indeterminate`]
/// (the probe itself could not run) shows `UNKNOWN` — *investigate why the probe
/// could not run*. Both still gate exit 3 (the marker is the only difference, not
/// the verdict). When any probe is indeterminate, the summary line adds a note
/// that some checks could not be determined.
pub fn report(path: &str, report: &ReadinessReport) {
    let _ = write_report(&mut io::stdout(), path, report);
}

/// Render a readiness report to any sink (ADR-0014 §8) — the implementation behind
/// [`report`], split out so the prose and markers are testable against an
/// in-memory buffer. Derives ready/not-ready and every row's wording from the
/// findings; carries no verdict argument of its own.
fn write_report(out: &mut dyn Write, path: &str, report: &ReadinessReport) -> io::Result<()> {
    writeln!(out, "{path}: valid")?;
    if report.findings.is_empty() {
        // An empty probe set: truthful about the empty set, not a passed-checks
        // claim (ADR-0014 §11).
        return writeln!(out, "readiness: ok (0 checks)");
    }
    writeln!(out, "readiness:")?;
    for finding in &report.findings {
        write_probe_row(out, finding)?;
    }
    write_summary(out, &report.findings)
}

/// The final summary line (ADR-0014 §8/§12). A ready report says all checks
/// passed; a not-ready report says how many failed. When ≥1 probe was
/// *indeterminate*, the not-ready line appends a note that some checks could not be
/// determined — so the operator knows part of the gap is "investigate the probe",
/// not "provision a tool", even though both count toward the same exit 3.
fn write_summary(out: &mut dyn Write, findings: &[ProbeFinding]) -> io::Result<()> {
    let total = findings.len();
    let failed = findings.iter().filter(|f| !f.outcome.is_ready()).count();
    if failed == 0 {
        return writeln!(out, "ready: {total} of {total} checks passed");
    }
    let indeterminate = findings
        .iter()
        .filter(|f| matches!(f.outcome, ProbeOutcome::Indeterminate))
        .count();
    if indeterminate == 0 {
        writeln!(out, "not ready: {failed} of {total} checks failed")
    } else {
        writeln!(
            out,
            "not ready: {failed} of {total} checks failed \
             ({indeterminate} could not be determined)"
        )
    }
}

/// One `readiness:` block row: the probe label, its status marker, and its reason
/// (ADR-0014 §8 example shape). The three outcomes map to three honest markers
/// (ADR-0014 §12): a ready probe shows `ok`; a not-ready probe (tool absent /
/// cannot confine) shows `FAILED`; an indeterminate probe (the probe itself could
/// not run) shows `UNKNOWN`. Both failing markers gate exit 3 alike (ADR-0014 §6) —
/// the marker only tells the operator *which* action the row calls for. The reason
/// string already carries the specific detail; it is surfaced verbatim.
fn write_probe_row(out: &mut dyn Write, finding: &ProbeFinding) -> io::Result<()> {
    let status = match finding.outcome {
        ProbeOutcome::Ready => "ok",
        ProbeOutcome::NotReady => "FAILED",
        ProbeOutcome::Indeterminate => "UNKNOWN",
    };
    writeln!(
        out,
        "  {:<10} {:<8} ({})",
        finding.label, status, finding.reason
    )
}

/// One descriptive line per configured service (name, trigger kind, working
/// location), written to stdout.
pub fn service_plan(services: &[ServiceDescription]) {
    for svc in services {
        println!("{}", service_plan_line(svc));
    }
}

/// The descriptive line for a single service (name, trigger kind, working
/// location). Split from `service_plan` so its exact text is assertable without
/// capturing process stdout.
pub(crate) fn service_plan_line(svc: &ServiceDescription) -> String {
    format!(
        "{} - {} trigger, in {}",
        svc.name,
        svc.trigger_kind,
        svc.working_location.display()
    )
}

/// Render an error escaping to the top boundary: the structured `ConfigError`
/// banner when the cause is a configuration fault, otherwise the generic
/// unexpected-error path with its cause chain.
pub fn error(err: &anyhow::Error) {
    if let Some(config_err) = err.downcast_ref::<ConfigError>() {
        config_error(config_err);
    } else if let Some(path_err) = err.downcast_ref::<DefaultConfigPathError>() {
        // The app's "$HOME unset ⇒ no default config path" fault (ADR-0020 §7) is a
        // distinct, app-owned type — `$HOME`/home-path resolution is not a config-core
        // concern — but it is a configuration-loading failure to the user, so it routes
        // to the SAME "Could not load configuration:" banner (exit 1) the config faults
        // use. `config_message` writes the banner from any Display, so HOME-unset still
        // renders identically without the core learning about `$HOME`.
        config_message(path_err);
    } else if let Some(boot_err) = err.downcast_ref::<BootstrapError>() {
        // A first-run bootstrap failure (ADR-0020 §3) — `$HOME` unset or an I/O
        // fault while seeding `~/.afkd/`. It is an app-owned type (the CLI carries
        // no `$HOME`/asset knowledge), but to the user it is a setup failure that
        // blocks the run, so it routes to the SAME "Could not load configuration:"
        // banner (exit 1) the config faults use — `config_message` formats any
        // Display, so the offending path renders without the CLI learning anything.
        config_message(boot_err);
    } else {
        unexpected_error(err);
    }
}

/// The bold-red "Could not load configuration:" banner with the specific reason.
///
/// Per ADR-0003, the message states the problem clearly and — only when the
/// fault is actionable — appends one specific hint. There is no blanket
/// "check the file exists / is valid" boilerplate: the suggestion, when present,
/// is the nearest valid keyword carried as data on the error (the renderer does
/// not know the key sets, it only formats the chosen candidate).
fn config_error(err: &ConfigError) {
    config_message(err);
    if let Some(candidate) = err.suggestion() {
        let mut out = StandardStream::stderr(ColorChoice::Auto);
        let _ = writeln!(out, "  Did you mean `{candidate}`?");
    }
}

/// Write the bold-red "Could not load configuration:" banner with `err`'s Display
/// message. The single banner both the config-core faults ([`config_error`]) and
/// the app's `$HOME`-unset path fault route through, so a load failure renders
/// identically whatever opaque error type carries it (ADR-0020 §7) — the renderer
/// only formats a `Display`, learning nothing of `$HOME` or the key sets.
fn config_message(err: &dyn std::fmt::Display) {
    let mut out = StandardStream::stderr(ColorChoice::Auto);
    bold_red(&mut out, "Could not load configuration:");
    let _ = writeln!(out, " {err}");
}

/// The bold-red "An unexpected error occurred" banner, a generic suggested fix,
/// and the indented cause chain (the only diagnostic available here).
fn unexpected_error(err: &anyhow::Error) {
    let mut out = StandardStream::stderr(ColorChoice::Auto);
    bold_red(&mut out, "An unexpected error occurred");
    let _ = writeln!(out);
    let _ = writeln!(out, "  Please report this if it persists.");
    for (depth, cause) in err.chain().enumerate() {
        let indent = "  ".repeat(depth + 1);
        let _ = writeln!(out, "{indent}{cause}");
    }
}

/// Write `text` in bold red (best effort), then reset.
fn bold_red(out: &mut StandardStream, text: &str) {
    let mut spec = ColorSpec::new();
    spec.set_fg(Some(Color::Red)).set_bold(true);
    let _ = out.set_color(&spec);
    let _ = write!(out, "{text}");
    let _ = out.reset();
}

#[cfg(test)]
mod tests {
    use super::*;
    use termcolor::{Ansi, NoColor};

    /// Render the usage screen to a plain (color-stripped) buffer.
    fn plain(version: &str) -> String {
        let mut buf = NoColor::new(Vec::new());
        write_usage(&mut buf, version).expect("write to in-memory buffer");
        String::from_utf8(buf.into_inner()).expect("utf-8")
    }

    #[test]
    fn error_routes_config_faults_and_generic_faults_to_their_banners() {
        // `error` routes a ConfigError to the config banner and any other error to
        // the generic unexpected-error path. Both write to stderr; here we only
        // drive both arms so neither renderer is dead (the banner text itself is
        // asserted end-to-end in the CLI integration tests).
        let cfg: anyhow::Error = ConfigError::ReadMainConfig {
            path: "afkd.conf".into(),
        }
        .into();
        error(&cfg);
        // The app's `$HOME`-unset path fault routes to the SAME config banner (its own
        // downcast arm, ADR-0020 §7); drive it so that arm is not dead.
        let home: anyhow::Error = DefaultConfigPathError::HomeUnset.into();
        error(&home);
        // The app's bootstrap fault routes to the SAME config banner (its own
        // downcast arm, ADR-0020 §3); drive both variants so that arm is not dead.
        let boot_home: anyhow::Error = BootstrapError::HomeUnset.into();
        error(&boot_home);
        let boot_io: anyhow::Error = BootstrapError::Io {
            path: "/nope/.afkd".into(),
            source: std::io::Error::other("disk gone"),
        }
        .into();
        error(&boot_io);
        let generic = anyhow::anyhow!("a non-config failure").context("while doing a thing");
        error(&generic);
    }

    #[test]
    fn usage_has_title_tagline_and_all_sections() {
        let text = plain("0.1.0");
        assert!(text.starts_with("afkd 0.1.0\n"));
        assert!(text.contains(TAGLINE));
        assert!(text.contains("USAGE"));
        // ADR-0029: running is the default action; the diagnostic line names the
        // command form. The "Poll the backlog" phrase now lives on the default line.
        assert!(text.contains("afkd [PATH] [options]"));
        assert!(text.contains("afkd <command> [PATH]"));
        assert!(text.contains("COMMANDS"));
        assert!(text.contains("Poll the backlog for the next task"));
        assert!(text.contains("OPTIONS"));
        assert!(text.contains("-h, --help"));
        assert!(text.contains("Print the version."));
        assert!(text.contains("EXAMPLES"));
        assert!(text.contains("See https://github.com/afkd/afkd for documentation."));
    }

    #[test]
    fn commands_section_lists_validate_doctor_only() {
        // ADR-0029: `validate` and `doctor` are the only public command words; the
        // hidden `run` alias and the `help` flag are not command rows.
        let text = plain("0.1.0");
        let commands = text
            .split("COMMANDS")
            .nth(1)
            .and_then(|s| s.split("OPTIONS").next())
            .expect("COMMANDS section present");
        assert!(commands.contains("validate ["));
        assert!(commands.contains("doctor ["));
        // Assert on the command FORM (left column), not a bare "run": `doctor`'s
        // retained description ("…can run the config…") still contains the substring.
        assert!(!commands.contains("run ["));
        assert!(!commands.contains("help"));
    }

    /// Render a readiness report to a plain in-memory buffer.
    fn report_to_string(path: &str, report: &ReadinessReport) -> String {
        let mut buf: Vec<u8> = Vec::new();
        write_report(&mut buf, path, report).expect("write to in-memory buffer");
        String::from_utf8(buf).expect("utf-8")
    }

    fn finding(label: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: label.to_string(),
            outcome,
            reason: reason.to_string(),
        }
    }

    #[test]
    fn ready_report_with_no_probes_says_zero_checks() {
        let report = ReadinessReport { findings: vec![] };
        let text = report_to_string("afkd.conf", &report);
        assert!(text.contains("afkd.conf: valid"));
        assert!(text.contains("readiness: ok (0 checks)"));
    }

    #[test]
    fn ready_report_with_probes_lists_each_ok_and_a_passed_summary() {
        let report = ReadinessReport {
            findings: vec![finding(
                "claude",
                ProbeOutcome::Ready,
                "resolved and runnable",
            )],
        };
        let text = report_to_string("afkd.conf", &report);
        assert!(text.contains("readiness:\n"));
        assert!(text.contains("claude"));
        assert!(text.contains("ok"));
        assert!(text.contains("resolved and runnable"));
        assert!(text.contains("ready: 1 of 1 checks passed"));
    }

    #[test]
    fn not_ready_distinguishes_failed_from_unknown_and_counts_both() {
        // A mixed report: one ready, one not-ready, one indeterminate. Slice C
        // (ADR-0014 §12): the not-ready row shows FAILED and the indeterminate row
        // shows UNKNOWN — distinct markers, because the operator's next action
        // differs (provision the tool vs. investigate the probe). Both still count
        // toward the failure total, and the summary notes the indeterminate one.
        let report = ReadinessReport {
            findings: vec![
                finding("true", ProbeOutcome::Ready, "ran"),
                finding("claude", ProbeOutcome::NotReady, "not found on PATH"),
                finding(
                    "sandbox",
                    ProbeOutcome::Indeterminate,
                    "probe spawn timed out",
                ),
            ],
        };
        let text = report_to_string("afkd.conf", &report);
        assert!(text.contains("afkd.conf: valid"));
        // The ready row, the not-ready marker, and the indeterminate marker each
        // appear exactly once — the two failing outcomes are visually distinct.
        assert_eq!(
            text.matches("FAILED").count(),
            1,
            "the not-ready row marker"
        );
        assert_eq!(
            text.matches("UNKNOWN").count(),
            1,
            "the indeterminate marker"
        );
        // Each row surfaces its own reason verbatim.
        assert!(text.contains("not found on PATH"));
        assert!(text.contains("probe spawn timed out"));
        // Both gaps count toward exit 3, and the summary flags the indeterminate one.
        assert!(text.contains("not ready: 2 of 3 checks failed"));
        assert!(text.contains("could not be determined"));
        assert!(text.contains("(1 could not be determined)"));
    }

    #[test]
    fn not_ready_with_only_determinate_failures_omits_the_indeterminate_note() {
        // When nothing is indeterminate, the summary is the plain failure count with
        // no "could not be determined" note — that note is reserved for the
        // investigate-the-probe case (ADR-0014 §12).
        let report = ReadinessReport {
            findings: vec![
                finding("claude", ProbeOutcome::NotReady, "not found on PATH"),
                finding("sandbox", ProbeOutcome::NotReady, "no backend can confine"),
            ],
        };
        let text = report_to_string("afkd.conf", &report);
        assert_eq!(
            text.matches("FAILED").count(),
            2,
            "both are determinate gaps"
        );
        assert!(!text.contains("UNKNOWN"));
        assert!(text.contains("not ready: 2 of 2 checks failed"));
        assert!(
            !text.contains("could not be determined"),
            "no indeterminate probe ⇒ no note"
        );
    }

    #[test]
    fn report_entry_point_emits_to_stdout_for_a_not_ready_verdict() {
        // Drive the public `report` entry point (the stdout path main.rs calls) so it
        // is not dead; the wording itself is asserted against the buffer above and
        // end-to-end in the CLI integration tests.
        let rep = ReadinessReport {
            findings: vec![finding("claude", ProbeOutcome::Indeterminate, "timed out")],
        };
        assert!(!rep.is_ready());
        report("afkd.conf", &rep);
    }

    #[test]
    fn nocolor_sink_emits_no_ansi_escapes() {
        // The NoColor sink stands in for a non-TTY / NO_COLOR target: no styling.
        assert!(!plain("0.1.0").contains('\u{1b}'));
    }

    #[test]
    fn color_capable_sink_styles_headers_bold() {
        // With a color-capable sink, headers are wrapped in SGR bold codes —
        // proving the styling is real and only suppressed on plain sinks.
        let mut buf = Ansi::new(Vec::new());
        write_usage(&mut buf, "0.1.0").expect("write to in-memory buffer");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        assert!(text.contains("\u{1b}[1m"), "expected a bold SGR escape");
    }

    #[test]
    fn service_plan_line_uses_a_plain_hyphen() {
        // The per-service stdout line separates name from trigger with a plain
        // hyphen, not an em dash (the UI-string sweep).
        let svc = ServiceDescription {
            name: "welcome".to_string(),
            trigger_kind: "interval".to_string(),
            working_location: std::path::PathBuf::from("/repo"),
        };
        let line = service_plan_line(&svc);
        assert_eq!(line, "welcome - interval trigger, in /repo");
        assert!(
            !line.contains('—'),
            "no em dash in the service line: {line:?}"
        );
    }

    /// A `DeprecatedServiceKey` warning fixture for the card renderers.
    fn dep(
        file: &str,
        line: usize,
        deprecated: &'static str,
        preferred: &'static str,
        service: &str,
    ) -> ConfigWarning {
        ConfigWarning::DeprecatedServiceKey {
            deprecated,
            preferred,
            service: service.to_string(),
            line,
            file: std::path::PathBuf::from(file),
        }
    }

    #[test]
    fn deprecation_lines_pins_the_card_layout() {
        // The exact per-occurrence line shape — `⚠`, `path:line`, the
        // `deprecated key … in …` body, and the `→ use …` fix.
        let warnings = vec![
            dep("a.conf", 3, "root", "work_dir", "web"),
            dep("b.conf", 12, "on_trigger", "run", "worker"),
        ];
        let lines = deprecation_lines(&warnings);
        assert_eq!(
            lines,
            vec![
                "  ⚠ a.conf:3   deprecated key `root` in `web`           → use `work_dir`"
                    .to_string(),
                "  ⚠ b.conf:12  deprecated key `on_trigger` in `worker`  → use `run`".to_string(),
            ]
        );
    }

    #[test]
    fn deprecation_lines_disambiguate_same_line_in_different_files() {
        // Two occurrences on the SAME per-file line but in DIFFERENT files
        // render with DISTINCT `path:line` prefixes — the bug being fixed.
        let warnings = vec![
            dep("a.conf", 1, "root", "work_dir", "sa"),
            dep("b.conf", 1, "root", "work_dir", "sb"),
        ];
        let lines = deprecation_lines(&warnings);
        assert!(lines[0].contains("a.conf:1"), "{}", lines[0]);
        assert!(lines[1].contains("b.conf:1"), "{}", lines[1]);
        assert_ne!(lines[0], lines[1]);
    }

    #[test]
    fn deprecation_lines_align_the_arrow_and_body_columns() {
        // With deliberately unequal `path:line` and service-name widths, the
        // `→` and the body column start at the same byte offset on every line.
        let warnings = vec![
            dep("short.conf", 1, "root", "work_dir", "x"),
            dep(
                "a-much-longer-file.conf",
                200,
                "on_trigger",
                "run",
                "a-long-service-name",
            ),
        ];
        let lines = deprecation_lines(&warnings);
        let arrow_offsets: Vec<usize> = lines
            .iter()
            .map(|l| l.find('→').expect("each line has an arrow"))
            .collect();
        assert_eq!(
            arrow_offsets[0], arrow_offsets[1],
            "the `→` column is shared across the set: {lines:?}"
        );
        // The body column (after the `⚠ path:line  ` prefix) also aligns: the
        // "deprecated key" body starts at the same offset on every line.
        let body_offsets: Vec<usize> = lines
            .iter()
            .map(|l| l.find("deprecated key").expect("each line names the key"))
            .collect();
        assert_eq!(body_offsets[0], body_offsets[1], "{lines:?}");
    }

    #[test]
    fn a_single_warning_still_renders_sensibly() {
        // An isolated warning aligns to its own widths (no panic, no padding
        // artifacts) and still carries the glyph, body, and fix.
        let lines = deprecation_lines(&[dep("only.conf", 9, "root", "work_dir", "svc")]);
        assert_eq!(
            lines,
            vec!["  ⚠ only.conf:9  deprecated key `root` in `svc`  → use `work_dir`".to_string()]
        );
    }

    #[test]
    fn valid_verdict_carries_the_check_glyph_and_path() {
        // The verdict line is `✓ <path>: valid`.
        assert_eq!(valid_verdict("other.conf"), "✓ other.conf: valid");
    }

    #[test]
    fn deprecation_caveat_lists_distinct_deduped_mappings_in_encounter_order() {
        // `N` is the total count; the parenthetical lists the DISTINCT
        // deprecated→preferred mappings in first-encounter order, deduplicated even
        // though `root` appears twice.
        let warnings = vec![
            dep("a.conf", 1, "root", "work_dir", "sa"),
            dep("a.conf", 5, "on_trigger", "run", "sa"),
            dep("b.conf", 1, "root", "work_dir", "sb"),
        ];
        assert_eq!(
            deprecation_caveat(&warnings),
            Some("⚠ 3 deprecated keys (root→work_dir, on_trigger→run)".to_string())
        );
    }

    #[test]
    fn a_clean_config_renders_no_card_and_no_caveat() {
        // Empty warnings ⇒ no `⚠` lines and no caveat (the caveat only appears
        // when N ≥ 1); the verdict is still produced by its own helper.
        assert!(deprecation_lines(&[]).is_empty());
        assert_eq!(deprecation_caveat(&[]), None);
        assert_eq!(valid_verdict("clean.conf"), "✓ clean.conf: valid");
    }

    #[test]
    fn run_alias_deprecation_notice_uses_a_plain_hyphen() {
        // The stderr deprecation notice reads with a plain hyphen, not an em dash
        // (the UI-string sweep), while still steering the operator to bare `afkd`.
        let notice = run_alias_deprecation_notice();
        assert!(notice.contains("is deprecated"), "{notice:?}");
        assert!(
            !notice.contains('—'),
            "no em dash in the deprecation notice: {notice:?}"
        );
    }
}
