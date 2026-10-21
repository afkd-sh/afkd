//! Terminal rendering owned by the binary: usage text, the aligned findings card,
//! the pre-config load banner, the generic unexpected-error path, and the run-mode
//! lines. All styling lives here; `afkd-app` stays free of terminal concerns.

use afkd_app::afkd_lang::{ConfigError, ConfigWarning, Finding};
use afkd_app::{
    BootstrapError, CardLine, CardRow, DefaultConfigPathError, FmtFault, InstallReport,
    PluginUpdate, PluginVerbError, PluginsReport, ProbeFinding, ProbeOutcome, ReadinessReport,
    Removal, RunsReport, ServiceDescription, StatusReport, StopRefusal, Survey, TraceReadError,
    UninstallReport, UnpackReport, UnpackSkillsError, UpdateOutcome, UpdateReport, ValidateCard,
    ValidationReport,
};
use termcolor::{
    BufferedStandardStream, Color, ColorChoice, ColorSpec, StandardStream, WriteColor,
};
use unicode_width::UnicodeWidthStr;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// One-line description of what afkd does, shown under the title.
const TAGLINE: &str = "Turn tasks from a configurable source into AI-driven changes.";

/// Where to send users for more than the built-in help can say.
const DOCS_URL: &str = "https://afkd.sh";

/// Label-column width for the `COMMANDS`/`OPTIONS` two-column rows. Two clear of the longest
/// label the sections ship (`queue [NAME] [CAPACITY]`, 23), so every description starts at one
/// column — a label at or past this width pushes its own out, which
/// `the_commands_section_lists_every_control_verb_in_one_column` holds the block to.
const ITEM_WIDTH: usize = 25;

/// Label-column width for the (wider) `EXAMPLES` invocations.
const EXAMPLE_WIDTH: usize = 24;

/// Decide a stream's [`ColorChoice`] from whether that stream is a terminal.
///
/// `termcolor`'s [`ColorChoice::Auto`] consults `TERM`/`NO_COLOR` only — it leaves tty
/// detection to the caller, so `Auto` alone would write escapes into a redirect from any
/// shell with `TERM` set. Off a terminal we therefore ask for `Never`; on one we keep
/// `Auto`, so `NO_COLOR` and `TERM=dumb` still suppress colour exactly as before.
fn color_choice(is_tty: bool) -> ColorChoice {
    if is_tty {
        ColorChoice::Auto
    } else {
        ColorChoice::Never
    }
}

/// Open stdout as a color-aware sink, coloured only when stdout itself is a terminal.
fn stdout_stream() -> StandardStream {
    StandardStream::stdout(color_choice(io::stdout().is_terminal()))
}

/// Open stderr as a color-aware sink, coloured only when stderr itself is a terminal.
/// Decided from stderr's own handle: one stream may be a terminal while the other is piped.
fn stderr_stream() -> StandardStream {
    StandardStream::stderr(color_choice(io::stderr().is_terminal()))
}

/// [`stderr_stream`] behind a buffer, for a card of many rows: stderr is unbuffered, so
/// each row would otherwise cost its own writes. Flush it before anything goes to stdout,
/// so the two interleave as they would unbuffered.
fn stderr_buffered() -> BufferedStandardStream {
    BufferedStandardStream::stderr(color_choice(io::stderr().is_terminal()))
}

/// Print the polished help screen to stdout — the `-h`/`--help` path; the caller
/// exits with success.
pub(crate) fn help(version: &str) {
    let mut out = stdout_stream();
    let _ = write_usage(&mut out, version);
}

/// Render the title, tagline, and the aligned `USAGE`/`COMMANDS`/`OPTIONS`/
/// `EXAMPLES` sections to any color-aware sink. All styling lives here; the public
/// entry point opens the stream `Never` off a terminal and `Auto` on one (see
/// [`color_choice`]), so a redirect is plain and `NO_COLOR` still honoured on a TTY.
fn write_usage(out: &mut dyn WriteColor, version: &str) -> io::Result<()> {
    bold(out, "afkd")?;
    writeln!(out, " {version}")?;
    writeln!(out, "{TAGLINE}")?;
    writeln!(out)?;

    header(out, "USAGE")?;
    writeln!(
        out,
        "  afkd [PATH]              Supervise the services (headless; the server/daemon path)."
    )?;
    writeln!(
        out,
        "  afkd <command> [PATH]    Run one of the COMMANDS below (not all take a PATH)."
    )?;
    writeln!(
        out,
        "  afkd @host[:port] top    Aim the dashboard at a daemon on another host."
    )?;
    writeln!(
        out,
        "  afkd stop SERVICE        Send one control verb to a daemon, without the dashboard."
    )?;
    writeln!(out)?;

    header(out, "COMMANDS")?;
    row(
        out,
        "validate [PATH]",
        "Check a config loads and constructs, then report (local, or the @host target).",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "doctor [PATH]",
        "Check a host can run its config, then report (local, or the @host target).",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "status",
        "Report a daemon's liveness and per-service state (local, or the @host target).",
        ITEM_WIDTH,
    )?;
    // The bound is **interpolated**, never restated: the help screen and `docs/cli.md` both
    // read `RUNS_LIMIT`, so the documented default cannot drift from the code.
    row(
        out,
        "runs [SERVICE]",
        &format!(
            "List a daemon's runs, newest first (the newest {} per service).",
            afkd_app::RUNS_LIMIT
        ),
        ITEM_WIDTH,
    )?;
    row(
        out,
        "top",
        "Attach the live dashboard to a running daemon (local, or the @host target).",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "unpack-skills",
        "Unpack the bundled skills into ~/.config/afkd/skills to inspect or modify them.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "plugins",
        "List the plugins installed under ~/.config/afkd/plugins and what each provides.",
        ITEM_WIDTH,
    )?;
    // The three plugin verbs (ADR-0082 §10). `SOURCE` and `NAME` are bare where they are
    // required and bracketed where they are not — the same bracket rule the control verbs
    // above follow.
    row(
        out,
        "install SOURCE",
        "Fetch a plugin by name, path, git URL or tarball URL, and place it.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "update [NAME]",
        "Advance one installed plugin, or every one of them. Not afkd's own update.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "uninstall NAME",
        "Remove an installed plugin: its directory under the plugins root.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "self-uninstall",
        "Remove everything afkd left on this machine, asking per item; keeps your config.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "trace [PATH]",
        "Render a past run's tree from its trace.jsonl (offline; no daemon).",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "fmt [PATH...]",
        "Format .afkd files in place (a directory recursively; - for stdin).",
        ITEM_WIDTH,
    )?;
    // The five one-shot control verbs (ADR-0079 §2a). `SERVICE` is bare, not `<SERVICE>`:
    // brackets mean *optional* in this file and the positional is required. The longest label
    // in the column is `queue [NAME] [CAPACITY]` below, whose two optional positionals do take
    // brackets.
    row(
        out,
        "start SERVICE",
        "Re-arm a stopped service, and every live copy of it, on a running daemon.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "stop SERVICE",
        "Park a service and its live copies, draining whatever they have in flight.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "restart SERVICE",
        "Drain a service and its live copies and re-arm each, in one command.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "run SERVICE",
        "Run an armed service now, once per live copy (the only way to run a manual trigger).",
        ITEM_WIDTH,
    )?;
    // The sixth verb (ADR-0079 §2a amendment), and the only one with no `SERVICE`: the
    // reload it sends is global, so the label is bare.
    row(
        out,
        "reload",
        "Re-read a daemon's config and apply it (local, or the @host target).",
        ITEM_WIDTH,
    )?;
    // The seventh verb (ADR-0079 §2e), and the only one with two positionals: both are
    // optional, so both are bracketed — no lane lists them all, a lane alone reads one.
    row(
        out,
        "queue [NAME] [CAPACITY]",
        "Read or set a queue lane's capacity on a running daemon.",
        ITEM_WIDTH,
    )?;
    writeln!(out)?;

    header(out, "OPTIONS")?;
    row(
        out,
        "@host[:port]",
        "Name the daemon to aim at, anywhere in the arguments; the port defaults to 8788.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "--log-format",
        "console (default) or json: afkd's own log records, or validate/doctor diagnostics.",
        ITEM_WIDTH,
    )?;
    // `stop`'s one modifier (ADR-0083 §1.4): an OPTIONS row rather than a
    // `stop --abandon SERVICE` command row, whose label would overrun ITEM_WIDTH.
    row(
        out,
        "--abandon",
        "With stop: abandon a service wedged in a stop, leaking its thread.",
        ITEM_WIDTH,
    )?;
    // `fmt`'s one modifier: an OPTIONS row for the same reason, since `fmt [--check] [PATH...]`
    // is 23 wide.
    row(
        out,
        "--check",
        "With fmt: change nothing; list what would change and exit 1.",
        ITEM_WIDTH,
    )?;
    // `self-uninstall`'s three modifiers, as OPTIONS rows for the same reason.
    row(
        out,
        "--yes, --config",
        "With self-uninstall: remove items 1-6 without asking; --config takes your config too.",
        ITEM_WIDTH,
    )?;
    row(
        out,
        "--dry-run",
        "With self-uninstall: list what would be removed, and change nothing.",
        ITEM_WIDTH,
    )?;
    row(out, "-h, --help", "Show this help.", ITEM_WIDTH)?;
    row(out, "-V, --version", "Print the version.", ITEM_WIDTH)?;
    writeln!(out)?;

    header(out, "EXAMPLES")?;
    row(
        out,
        "afkd",
        "Supervise the services headlessly (a server / systemd unit).",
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
    row(
        out,
        "afkd top",
        "Attach the dashboard to a running daemon.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd @10.0.0.4 top",
        "Attach to a remote daemon's TCP bind endpoint.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd @orion stop web",
        "Stop one service on another host's daemon.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd runs web",
        "List a service's recent runs, newest first.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd trace svc/260714-...",
        "Render a completed run's tree from its trace.jsonl.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd queue heavy 3",
        "Widen a lane to three, for as long as the daemon lives.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd install ./my-plugin",
        "Install a plugin from a checkout you already have.",
        EXAMPLE_WIDTH,
    )?;
    row(
        out,
        "afkd fmt --check .",
        "Fail CI if any .afkd file is not formatted.",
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
///
/// The gutter is at least two spaces, so a label that meets or exceeds `width`
/// still separates from its description instead of gluing straight onto it.
fn row(out: &mut dyn WriteColor, label: &str, desc: &str, width: usize) -> io::Result<()> {
    let gap = width.saturating_sub(label.len()).max(2);
    writeln!(out, "  {label}{blank:gap$}{desc}", blank = "")
}

/// Write `text` in bold (best effort), then reset.
fn bold(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    let mut spec = ColorSpec::new();
    spec.set_bold(true);
    out.set_color(&spec)?;
    write!(out, "{text}")?;
    out.reset()
}

/// Refuse unrecognized input, naming the offending words; written to stderr. A refusal
/// with a spelling to point at adds the `→` line under it (ADR-0074's shape: the body
/// states the fault, the arrow states what to type).
pub(crate) fn refusal(words: &[String], hint: Option<&str>) {
    for line in refusal_lines(words, hint) {
        eprintln!("{line}");
    }
}

/// The exact refusal lines: the body, then the `→` hint when there is one. Split from
/// [`refusal`] so a unit test pins the text without capturing process stderr (the
/// [`service_plan_line`] idiom).
pub(crate) fn refusal_lines(words: &[String], hint: Option<&str>) -> Vec<String> {
    let mut lines = vec![format!(
        "afkd: refusing unrecognized input: {}",
        words.join(" ")
    )];
    if let Some(hint) = hint {
        lines.push(format!("  → {hint}"));
    }
    lines
}

/// The run-mode refusal when no runnable service is configured.
pub(crate) fn no_service() {
    eprintln!("No runnable service is configured.");
}

/// Print the `afkd unpack-skills` confirmation to stdout: how many bundled skills were
/// unpacked and where (ADR-0062 amendment). The wording is split into
/// [`unpack_skills_success_line`] so a unit test pins it without capturing stdout.
pub(crate) fn unpack_skills_success(report: &UnpackReport) {
    println!("{}", unpack_skills_success_line(report));
}

/// The plural suffix for a count: `""` for one, `"s"` otherwise. Private per module, the way
/// `runs.rs` and `card.rs` each keep their own — a three-line pluralizer is not worth a shared
/// public spelling.
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// The exact `afkd unpack-skills` success line.
pub(crate) fn unpack_skills_success_line(report: &UnpackReport) -> String {
    format!(
        "Unpacked {} bundled skill{} into {}",
        report.count,
        plural(report.count),
        report.dest.display()
    )
}

/// Render an `afkd unpack-skills` failure to stderr (ADR-0062 amendment): a refusal
/// (non-empty tier / HOME-unset) or I/O fault, worded by the error's own `Display`
/// (which names the offending path). Plain `afkd: <message>`, matching the
/// unrecognized-input refusal idiom; the caller exits 1.
pub(crate) fn unpack_skills_error(err: &UnpackSkillsError) {
    eprintln!("afkd: {err}");
}

/// Print the `afkd plugins` listing to stdout (ADR-0082): the header line, then the table
/// rows. The whole report is composed in `afkd-app` (discovery, column widths in terminal
/// cells); the CLI only writes the lines, so a `plugins` piped to a file is plain.
pub(crate) fn plugins_report(report: &PluginsReport) {
    for line in &report.lines {
        println!("{line}");
    }
}

/// Render one broken manifest to stderr (ADR-0082 §9): `afkd plugins: <path>: <problem>`,
/// the `afkd: <message>` refusal idiom with the verb named, because a listing that printed
/// rows *and* a bare `afkd:` line would not say which of the two it is about. The caller
/// exits 1 — an unreadable manifest is never a silently ignored directory.
pub(crate) fn plugins_fault(fault: &str) {
    eprintln!("afkd plugins: {fault}");
}

/// The `afkd install` usage line (ADR-0082 §10), written to stderr when no source was
/// given — `install` needs to be told *what* to install, and there is no default. The
/// [`trace_usage`] twin; the caller exits 2 (usage).
pub(crate) fn install_usage() {
    eprintln!("{}", install_usage_line());
}

/// The exact `afkd install` usage line, split from [`install_usage`] so a unit test pins
/// the wording without capturing process stderr (the [`control_usage_line`] idiom).
pub(crate) fn install_usage_line() -> String {
    "afkd: install needs a source: afkd install NAME|PATH|GIT_URL|TARBALL_URL".to_string()
}

/// The `afkd uninstall` usage line, [`install_usage`]'s twin.
pub(crate) fn uninstall_usage() {
    eprintln!("{}", uninstall_usage_line());
}

/// The exact `afkd uninstall` usage line.
pub(crate) fn uninstall_usage_line() -> String {
    "afkd: uninstall needs a plugin: afkd uninstall NAME (as `afkd plugins` names it)".to_string()
}

/// Print the `afkd install` confirmation to stdout (ADR-0082 §10): what was placed, its
/// version, and the source that was recorded so `update` can re-resolve it.
///
/// The source is echoed because it is **not** always what the operator typed — a local path
/// is canonicalised — and it is the line `afkd plugins` will show from now on. Nothing goes
/// to stderr: this verb has no advisory left to raise, now that it places nothing outside
/// the plugins root.
pub(crate) fn install_report(report: &InstallReport) {
    for line in install_report_lines(report) {
        println!("{line}");
    }
}

/// The exact `afkd install` confirmation lines, split from [`install_report`] so a unit
/// test pins the wording without capturing stdout.
pub(crate) fn install_report_lines(report: &InstallReport) -> Vec<String> {
    let mut lines = vec![format!(
        "Installed {} {} ({}) from {}",
        report.name, report.version, report.shape, report.source
    )];
    // A companion is the one shape the daemon runs, and installing it is the opt-in: every
    // installed companion runs from the daemon's next start or reload, its settings read
    // from `plugins/<name>.afkd` (lang-v2 §16.1, §16.4), so that is the file this line points
    // at. It names a path, so it takes the `→` glyph.
    if report.shape == COMPANION_SHAPE {
        lines.push(format!(
            "  → the daemon runs it from its next start or reload, configured by plugins/{}.afkd",
            report.name
        ));
    }
    lines
}

/// The shape word [`install_report_lines`] keys its second line on — `PluginShape`'s own
/// `Display`, which [`InstallReport::shape`] carries as a string across the crate boundary.
const COMPANION_SHAPE: &str = "companion";

/// Print the `afkd uninstall` confirmation to stdout, and any advisory to stderr.
pub(crate) fn uninstall_report(report: &UninstallReport) {
    for line in uninstall_report_lines(report) {
        println!("{line}");
    }
    plugin_verb_warnings(&report.warnings);
}

/// The exact `afkd uninstall` confirmation lines.
pub(crate) fn uninstall_report_lines(report: &UninstallReport) -> Vec<String> {
    vec![format!("Uninstalled {}", report.name)]
}

/// Print an `afkd update` sweep (ADR-0082 §10): one line per plugin, then the summary.
///
/// The two streams are split by **outcome**, not by verb: a plugin that advanced or was
/// already current is the answer the operator asked for and goes to stdout, while a refusal
/// or a fault is a diagnostic and goes to stderr — so `afkd update > log` keeps the reasons
/// visible. The summary always prints, on stdout, because it is the sweep's verdict and a
/// partial run has to be readable as one.
pub(crate) fn update_report(report: &UpdateReport) {
    plugin_verb_warnings(&report.warnings);
    for entry in &report.plugins {
        let line = update_line(entry);
        match entry.outcome {
            UpdateOutcome::Advanced { .. } | UpdateOutcome::AlreadyCurrent { .. } => {
                println!("{line}")
            }
            UpdateOutcome::Refused { .. } | UpdateOutcome::Failed { .. } => eprintln!("{line}"),
        }
    }
    println!("{}", update_summary_line(report));
}

/// One plugin's line in an `afkd update` sweep.
///
/// A refusal names **every** service that holds one of the plugin's kinds, joined onto the
/// one line, because an operator who stops only the first is still refused by the second.
pub(crate) fn update_line(entry: &PluginUpdate) -> String {
    let name = &entry.name;
    match &entry.outcome {
        UpdateOutcome::Advanced { from, to } => format!("{name}: {from} → {to}"),
        UpdateOutcome::AlreadyCurrent { version } => {
            format!("{name}: already current at {version}")
        }
        UpdateOutcome::Refused { holders } => {
            format!("afkd update: {name}: refused — {}", holders.join("; "))
        }
        UpdateOutcome::Failed { problem } => format!("afkd update: {name}: {problem}"),
    }
}

/// The sweep's trailing verdict: how many plugins ended in each outcome, naming only the
/// outcomes that happened. With nothing installed at all it says so rather than printing a
/// row of zeroes.
pub(crate) fn update_summary_line(report: &UpdateReport) -> String {
    if report.plugins.is_empty() {
        return "afkd: no plugins installed".to_string();
    }
    let [advanced, current, refused, failed] = report.tally();
    let parts: Vec<String> = [
        (advanced, "advanced"),
        (current, "already current"),
        (refused, "refused"),
        (failed, "failed"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, word)| format!("{count} {word}"))
    .collect();
    parts.join(", ")
}

/// Render a plugin verb's failure to stderr (ADR-0082 §10), worded by the error's own
/// `Display` and prefixed with the verb that raised it — `afkd install: …`, the
/// [`plugins_fault`] idiom, because three verbs share one error type and a bare `afkd:`
/// would not say which of them is speaking. The caller exits 1.
pub(crate) fn plugin_verb_error(verb: &str, err: &PluginVerbError) {
    eprintln!("afkd {verb}: {err}");
}

/// Render a plugin verb's advisories to stderr — today, that the config-of-record could not
/// be read, so whether a service still names one of the plugin's kinds could not be checked.
/// Never a failure on its own — the verb did what it was asked — so these ride beside a
/// success and the caller still exits 0.
pub(crate) fn plugin_verb_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("afkd: {warning}");
    }
}

/// Print the `afkd self-uninstall` survey to stdout: one numbered row per item with its
/// size, the paths and refs under it, and what is kept or was skipped.
pub(crate) fn self_uninstall_list(survey: &Survey) {
    for line in self_uninstall_list_lines(survey) {
        println!("{line}");
    }
}

/// The exact `afkd self-uninstall` survey lines, split from [`self_uninstall_list`] so a
/// unit test pins them without capturing stdout.
pub(crate) fn self_uninstall_list_lines(survey: &Survey) -> Vec<String> {
    let mut lines = Vec::new();
    if survey.items.is_empty() {
        lines.push("nothing of afkd's is left on this machine".to_string());
    } else {
        lines.push("afkd self-uninstall — what afkd left on this machine:".to_string());
    }
    for (index, item) in survey.items.iter().enumerate() {
        lines.push(format!(
            "  {}. {} ({})",
            index + 1,
            item.label,
            crate::progress::format_bytes(item.bytes)
        ));
        lines.extend(item.details.iter().map(|detail| format!("       {detail}")));
        lines.extend(item.notes.iter().map(|note| format!("       note: {note}")));
    }
    lines.extend(survey.kept.iter().map(|kept| format!("  kept: {kept}")));
    lines.extend(
        survey
            .skipped
            .iter()
            .map(|skip| format!("  skipped: {skip}")),
    );
    if let Some(pid) = survey.daemon {
        lines.push(format!(
            "  daemon: afkd is running (pid {pid}); it is stopped before anything is removed"
        ));
    }
    lines.extend(survey.notes.iter().map(|note| format!("  note: {note}")));
    lines
}

/// The question asked for one item on a terminal, written to stderr: the brackets
/// capitalise the answer an empty reply gives.
pub(crate) fn self_uninstall_prompt(label: &str, default_yes: bool) -> String {
    let choices = if default_yes { "[Y/n]" } else { "[y/N]" };
    format!("Remove {label}? {choices} ")
}

/// The `--dry-run` verdict, on stdout after the list: which rows `--yes` (with `--config`
/// when given) would take, which it would keep, and that nothing changed.
pub(crate) fn self_uninstall_dry_run(chosen: &[bool]) {
    println!("{}", self_uninstall_dry_run_line(chosen));
}

/// The exact `--dry-run` verdict line.
pub(crate) fn self_uninstall_dry_run_line(chosen: &[bool]) -> String {
    let rows = |want: bool| -> Vec<String> {
        (1..=chosen.len())
            .filter(|row| chosen[row - 1] == want)
            .map(|row| row.to_string())
            .collect()
    };
    let (remove, keep) = (rows(true), rows(false));
    let mut line = String::from("dry run, nothing changed: this would");
    if !remove.is_empty() {
        line.push_str(&format!(" remove {}", remove.join(", ")));
    }
    if !keep.is_empty() {
        if !remove.is_empty() {
            line.push_str(" and");
        }
        line.push_str(&format!(
            " keep {} (add --config to remove your configuration too)",
            keep.join(", ")
        ));
    }
    line
}

/// Print what removing one item did: each removal to stdout, each thing left behind and
/// each note to stderr.
pub(crate) fn self_uninstall_removal(removal: &Removal) {
    for removed in &removal.removed {
        println!("removed {removed}");
    }
    for skipped in &removal.skipped {
        eprintln!("skipped {skipped}");
    }
    for note in &removal.notes {
        eprintln!("afkd: {note}");
    }
}

/// The off-a-terminal refusal: `self-uninstall` asks before it removes anything, so with
/// no terminal and no `--yes` it removes nothing. The caller exits 2 (usage).
pub(crate) fn self_uninstall_usage() {
    eprintln!("{}", self_uninstall_usage_line());
}

/// The exact off-a-terminal refusal line.
pub(crate) fn self_uninstall_usage_line() -> String {
    "afkd: self-uninstall asks before it removes anything, and there is no terminal to ask on: \
     re-run with --yes (add --config to remove your configuration too)"
        .to_string()
}

/// Render why the daemon could not be stopped, in its own words; the caller exits 1 with
/// nothing removed.
pub(crate) fn self_uninstall_refusal(refusal: &StopRefusal) {
    eprintln!("afkd: {refusal}");
}

/// The `afkd trace` usage line (ADR-0068), written to stderr when no positional was given —
/// `trace` needs to be told *which* run. Plain `afkd: <message>`, matching the
/// unrecognized-input refusal idiom; the caller exits 2 (usage).
pub(crate) fn trace_usage() {
    eprintln!("afkd: trace needs a run: a trace.jsonl path, a run dir, or <service>/<run>");
}

/// The usage line for a control verb given no service (ADR-0079 §2a), written to stderr —
/// `afkd stop` needs to be told *which* service. The [`trace_usage`] twin: plain
/// `afkd: <message>`, the unrecognized-input refusal idiom; the caller exits 2 (usage).
pub(crate) fn control_usage(verb: afkd_app::ControlVerb) {
    eprintln!("{}", control_usage_line(verb));
}

/// The exact usage line for a control verb, split from [`control_usage`] so a unit test
/// pins the wording without capturing process stderr (the [`refusal_lines`] idiom).
pub(crate) fn control_usage_line(verb: afkd_app::ControlVerb) -> String {
    let invocation = verb.invocation();
    format!(
        "afkd: {invocation} needs a service: afkd {invocation} SERVICE (as the daemon names it)"
    )
}

/// The usage line for `afkd queue NAME CAPACITY` given a capacity that is not a whole number in
/// `0..=MAX_QUEUE_CAPACITY` (ADR-0079 §2h), written to stderr before anything dials. The
/// [`control_usage`] twin: plain `afkd: <message>`; the caller exits 2 (usage).
///
/// Refusing here is not a duplicated validation. The daemon *clamps* an out-of-range capacity
/// into the accepted band and answers with what the lane ended up holding, so
/// `afkd queue heavy 99` would otherwise quietly do 32 — a number the operator did not ask
/// for, and one a script would go on to trust.
pub(crate) fn queue_usage() {
    eprintln!("{}", queue_usage_line());
}

/// The exact `afkd queue` capacity refusal, split from [`queue_usage`] so a unit test pins the
/// wording without capturing process stderr (the [`control_usage_line`] idiom). The bound is
/// **interpolated** from `MAX_QUEUE_CAPACITY`, never restated, so it cannot drift from the
/// band the config layer and the daemon enforce.
pub(crate) fn queue_usage_line() -> String {
    let max = afkd_app::afkd_lang::MAX_QUEUE_CAPACITY;
    format!(
        "afkd: queue capacity must be a whole number from 0 to {max}: \
         afkd queue NAME [0-{max}]"
    )
}

/// Render an `afkd trace` failure to stderr (ADR-0068): a HOME-unset / not-found / I/O
/// fault, worded by the error's own `Display` (which names the offending path). Plain
/// `afkd: <message>`, the unpack-skills refusal idiom; the caller exits 1.
pub(crate) fn trace_error(err: &TraceReadError) {
    eprintln!("afkd: {err}");
}

/// Print one path `afkd fmt` changed — or, under `--check`, would change — to stdout, alone
/// on its line so a script can read the list.
pub(crate) fn fmt_changed(path: &str) {
    println!("{path}");
}

/// Render why `afkd fmt` left one file as it was, to stderr. The caller exits 1.
pub(crate) fn fmt_fault(path: &str, fault: &FmtFault) {
    for text in fmt_fault_lines(path, fault) {
        eprint!("{text}");
    }
}

/// The exact text [`fmt_fault`] writes, split out so a unit test pins the wording without
/// capturing process stderr (the [`control_usage_line`] idiom). A syntax error is its §18.1
/// diagnostics, each already ending in a newline, and nothing else; past
/// [`MAX_ERRORS_PER_FILE`](afkd_app::MAX_ERRORS_PER_FILE), the rest collapse into one line,
/// as on the `validate` card. Any other fault is one `afkd fmt: <path>: <reason>` line,
/// ADR-0074's verb-named idiom.
pub(crate) fn fmt_fault_lines(path: &str, fault: &FmtFault) -> Vec<String> {
    match fault {
        FmtFault::Syntax(diagnostics) => {
            let mut lines: Vec<String> = diagnostics
                .iter()
                .take(afkd_app::MAX_ERRORS_PER_FILE)
                .cloned()
                .collect();
            let more = diagnostics.len().saturating_sub(lines.len());
            if more > 0 {
                lines.push(afkd_app::more_errors_line(path, more) + "\n");
            }
            lines
        }
        _ => vec![format!("afkd fmt: {path}: {fault}\n")],
    }
}

/// Print the `afkd status` report (ADR-0059): the header line to stdout, then one line
/// per service. The whole report is composed in `afkd-app` (liveness + relative ages);
/// the CLI only writes the lines, so a `status` piped to a file is plain.
pub(crate) fn status_report(report: &StatusReport) {
    for line in &report.lines {
        println!("{line}");
    }
}

/// Print the `afkd runs` listing (ADR-0079 §2d): the column header, then one line per run —
/// preceded, for a listing that came off the wire, by one line naming the daemon that answered.
/// The whole table is composed in `afkd-app` (the widths, the relative ages, the outcomes); the
/// CLI only writes the lines, so a `runs` piped to a file is plain.
pub(crate) fn runs_report(report: &RunsReport) {
    for line in &report.lines {
        println!("{line}");
    }
}

/// Render an `afkd runs` failure to stderr (ADR-0079 §2d): a corpus that could not be listed —
/// no anchor, no runs base, an unknown service, a service that has only ever armed, an empty
/// corpus — or a daemon that could not be reached. Prefixed `afkd runs: `, the `afkd <verb>: `
/// shape [`status_error`] uses, which is what separates a statement about the *invocation* from
/// the listing itself. The caller exits 1, and prints no table.
pub(crate) fn runs_error(message: &str) {
    eprintln!("afkd runs: {message}");
}

/// Render an `afkd status` failure to stderr (ADR-0079 §2b): a daemon that could not be
/// reached, refused the query, or never answered it. Prefixed `afkd status: ` — the
/// `afkd <verb>: ` shape the control verbs' diagnostics use, which is what separates a
/// statement about the *invocation* from the report itself. The caller exits 1, and prints
/// no report.
pub(crate) fn status_error(message: &str) {
    eprintln!("afkd status: {message}");
}

/// Render an `afkd @host doctor` failure to stderr (ADR-0079 §2f): a daemon that could not be
/// reached, refused the readiness pass (an unauthenticated endpoint, a pass already in flight,
/// a config that no longer builds, its own deadline), or never answered. Prefixed
/// `afkd doctor: `, the `afkd <verb>: ` shape [`status_error`] and [`runs_error`] use — a
/// statement about the *invocation*, kept apart from the readiness rows themselves. A fresh
/// function rather than a generalization of its siblings, so their bytes cannot move. The
/// caller exits **1** and prints no report: only a real verdict may be a 3.
pub(crate) fn doctor_error(message: &str) {
    eprintln!("afkd doctor: {message}");
}

/// Render an `afkd @host validate` failure to stderr (ADR-0079 §2g): a daemon that could
/// not be reached, refused the query (a host with no config to check, a card too large to
/// frame), never answered, or served a card this build cannot read. Prefixed `afkd validate: `,
/// the `afkd <verb>: ` shape [`status_error`] and [`doctor_error`] use — a statement about the
/// *invocation*, kept apart from the findings themselves. A fresh function rather than a
/// generalization of its siblings, so their bytes cannot move. The caller exits **1** and
/// prints no verdict at all: "could not ask" must never be readable as "invalid".
pub(crate) fn validate_error(message: &str) {
    eprintln!("afkd validate: {message}");
}

/// One descriptive line per configured service (name, trigger kind, working
/// location), written to stdout on the headless run path before supervision starts.
pub(crate) fn service_plan(services: &[ServiceDescription]) {
    for svc in services {
        println!("{}", service_plan_line(svc));
    }
}

/// The descriptive line for a single service (name, trigger kind, working
/// location). Split from [`service_plan`] so its exact text is assertable without
/// capturing process stdout.
pub(crate) fn service_plan_line(svc: &ServiceDescription) -> String {
    format!(
        "{} - {} trigger, in {}",
        svc.name,
        svc.trigger_kind,
        svc.working_location.display()
    )
}

/// Render the full `validate` report of the config at `path`, on the "notices to stderr,
/// verdict to stdout" split — the **local** transport's entry point, a two-line wrapper that
/// composes the card in `afkd-app` and hands it to [`validate_card`], which is where the whole
/// surface actually lives. Its three call sites (`validate`, `doctor`'s up-front gate, the run
/// path's) are therefore unchanged by the remote arm, and so are their bytes.
pub(crate) fn validate_report(path: &str, report: &ValidationReport, json: bool) {
    validate_card(&afkd_app::validate_card(path, report), json);
}

/// Render one composed findings card — the **one** renderer both transports end at (ADR-0079
/// §2g): a local `validate` composes the card in-process, `afkd @host validate` decodes the one
/// the daemon composed off its own disk, and neither can word a config's faults differently
/// because there is nowhere for a second wording to live.
///
/// **One card, both verdicts** (ADR-0074): the findings — errors (`✗`) and warnings (`⚠`)
/// interleaved in source order with a shared `→ fix` column — always go to stderr (glyph
/// coloured), each row from an included file trailing `(included by <root>)`. Only the verdict
/// differs: with any error it is `✗ <subject>: invalid — N error(s)[ across K files][, M
/// warning(s)]` to stdout — `subject` is the file(s) the errors live in, never the clean root —
/// and with none it is `✓ path: valid` plus the checked-files listing.
///
/// The glyphs and column alignment live **here** (the presentation layer); the *wording* is
/// composed in `afkd-app` from the config core's own accessors, never re-phrased.
///
/// A config language v2 fault's row is its §18.1 block, written as it is. With `json`
/// (`--log-format json`) each row is instead its §18.1 JSON object, one per line, on the same
/// stderr; the verdict and the checked-files listing are unchanged.
pub(crate) fn validate_card(card: &ValidateCard, json: bool) {
    // Any error ⇒ the unified aligned card: the mixed error+warning findings to
    // **stderr** (the glyph coloured through a color-aware sink), the verdict to
    // **stdout** (the established "notices to stderr, verdict to stdout" split).
    if card.n_errors > 0 {
        let mut out = stderr_buffered();
        let _ = write_findings(&mut out, &card.rows, json);
        let _ = out.flush();
        // The verdict names the file(s) the errors actually live in, never the root when
        // the root is clean (an include-only break must not brand the main config).
        let verdict = afkd_app::invalid_verdict(
            &card.subject,
            card.n_errors,
            card.n_warnings,
            card.stopped_early,
            card.k_files,
        );
        let _ = write_severity_line(&mut stdout_stream(), &verdict);
        return;
    }

    // No errors ⇒ the `✓ valid` path. Warnings (if any) render through the SAME card the
    // `✗` path renders — aligned and source-sorted, minus the `✗` rows — so a reader
    // learns one shape rather than two (ADR-0074).
    let mut err = stderr_buffered();
    let _ = write_findings(&mut err, &card.rows, json);
    let _ = err.flush();
    let verdict = afkd_app::valid_verdict(&card.config_path);
    let mut out = stdout_stream();
    let _ = write_severity_line(&mut out, &verdict);
    // The closure the verdict actually covered, under it, relative to the root config's
    // own directory: these lines carry no severity glyph, so they are written plainly
    // rather than through `write_severity_line`.
    let root_dir = Path::new(&card.config_path).parent();
    let files: Vec<PathBuf> = card.files.iter().map(PathBuf::from).collect();
    for line in afkd_app::checked_files_lines(&files, card.stopped_early, root_dir) {
        let _ = writeln!(out, "{line}");
    }
}

/// The shared `location` / `body` column widths across the mixed set, in **terminal
/// columns** — the unit [`pad_to`] then pads to. A service name quoted into a body (or a
/// CJK path in a location) may be wide, and a `char` count would under-measure it and
/// ragged the shared `→` column.
fn card_widths(lines: &[CardLine<'_>]) -> (usize, usize) {
    let columned = || {
        lines.iter().filter_map(|line| match line {
            CardLine::Row(row) if row.block.is_empty() => Some(*row),
            _ => None,
        })
    };
    let w1 = columned().map(|r| r.loc.width()).max().unwrap_or(0);
    let w2 = columned().map(|r| r.body.width()).max().unwrap_or(0);
    (w1, w2)
}

/// The unified aligned findings card as plain strings — errors (`✗`) and warnings
/// (`⚠`) interleaved in source order, with the `location` and `→ fix` columns aligned
/// across the **whole mixed set**. A row whose
/// fault has no one-line fix omits the `→` column. Colour-free, so a unit test pins the
/// bytes; the colour writer ([`write_findings_card`]) reuses the same rows.
///
/// Test-only: production always renders through [`write_findings_card`] (which colours
/// the glyph and, on a piped/non-TTY sink, emits this exact plain block).
#[cfg(test)]
pub(crate) fn findings_rows(
    errors: &[Finding],
    warnings: &[ConfigWarning],
    root: &str,
) -> Vec<String> {
    let rows = afkd_app::card_rows(errors, warnings, root);
    let lines = afkd_app::card_lines(&rows);
    let (w1, w2) = card_widths(&lines);
    lines
        .into_iter()
        .map(|line| match line {
            CardLine::Row(r) => format!("  {}{}", r.glyph, row_tail(r, w1, w2)),
            CardLine::More { file, more } => afkd_app::more_errors_line(file, more),
        })
        .collect()
}

/// The row text **after** the glyph: ` {loc:<w1}  {body}[  → {fix}]{trail}`. Split out
/// so the colour writer can emit the glyph coloured and this tail plain. The
/// `(included by …)` trail is appended last, after the `→ fix` column, so it never
/// widens the aligned `loc`/`body` columns.
fn row_tail(row: &CardRow, w1: usize, w2: usize) -> String {
    let loc = pad_to(&row.loc, w1);
    if row.fix.is_empty() {
        format!(" {loc}  {}{}", row.body, row.trail)
    } else {
        let body = pad_to(&row.body, w2);
        format!(" {loc}  {body}  → {}{}", row.fix, row.trail)
    }
}

/// The one severity palette shared across `validate` and `doctor`: `✗`→red (error),
/// `⚠`→yellow (warning), `✓`→green (success); any other char has no severity colour.
/// The single source of truth for glyph colours, so every surface stays consistent.
fn glyph_color(glyph: char) -> Option<Color> {
    match glyph {
        '✗' => Some(Color::Red),
        '⚠' => Some(Color::Yellow),
        '✓' => Some(Color::Green),
        _ => None,
    }
}

/// Write one line to a color-aware sink, colouring **only** the leading severity glyph
/// (the first char [`glyph_color`] recognizes) in place and leaving the prefix, the
/// tail, and the newline plain. A line carrying no severity glyph is written wholly
/// plain. Production sinks are opened `Never` off a terminal and `Auto` on one (see
/// [`color_choice`]), so a piped capture is exactly `line + "\n"` — the byte-for-byte
/// plain lock every helper guards — and `NO_COLOR` still suppresses on a TTY.
fn write_severity_line(out: &mut dyn WriteColor, line: &str) -> io::Result<()> {
    if let Some((idx, glyph, color)) = line
        .char_indices()
        .find_map(|(i, c)| glyph_color(c).map(|color| (i, c, color)))
    {
        write!(out, "{}", &line[..idx])?;
        let mut spec = ColorSpec::new();
        spec.set_fg(Some(color));
        out.set_color(&spec)?;
        write!(out, "{glyph}")?;
        out.reset()?;
        write!(out, "{}", &line[idx + glyph.len_utf8()..])?;
    } else {
        write!(out, "{line}")?;
    }
    writeln!(out)
}

/// Write the unified findings card to a color-aware sink, colouring **only** the glyph
/// (`✗` red, `⚠` yellow, via [`glyph_color`]) and leaving the aligned tail plain.
/// Degrades exactly as the existing banner (the sink is opened `Never` off a terminal,
/// `Auto` on one — see [`color_choice`]), so a piped capture is the plain aligned block
/// [`findings_rows`] returns.
///
/// The **one** card the `validate` surface renders (ADR-0074 §4): the `✓` path calls it
/// with a rows list carrying no `✗` rather than through a second per-variant renderer, so a
/// warnings-only config gets the same aligned, source-sorted block minus the `✗` rows.
///
/// A v2 row writes its §18.1 block in its place, uncoloured and unindented, exactly as the
/// config language renders it. A file's errors past the first
/// [`MAX_ERRORS_PER_FILE`](afkd_app::MAX_ERRORS_PER_FILE) collapse into one plain
/// `... and N more in <file>` line after its last row ([`afkd_app::card_lines`]).
fn write_findings_card(out: &mut dyn WriteColor, rows: &[CardRow]) -> io::Result<()> {
    let lines = afkd_app::card_lines(rows);
    let (w1, w2) = card_widths(&lines);
    for line in lines {
        match line {
            CardLine::Row(row) if !row.block.is_empty() => write!(out, "{}", row.block)?,
            CardLine::Row(row) => {
                let line = format!("  {}{}", row.glyph, row_tail(row, w1, w2));
                write_severity_line(out, &line)?;
            }
            CardLine::More { file, more } => {
                writeln!(out, "{}", afkd_app::more_errors_line(file, more))?;
            }
        }
    }
    Ok(())
}

/// The card's rows in the chosen form: the aligned card ([`write_findings_card`]), or, for
/// `--log-format json`, each row's §18.1 JSON object on a line of its own.
fn write_findings(out: &mut dyn WriteColor, rows: &[CardRow], json: bool) -> io::Result<()> {
    if !json {
        return write_findings_card(out, rows);
    }
    for row in rows {
        writeln!(out, "{}", row.json)?;
    }
    Ok(())
}

/// The **wiring-seam** warnings — an unrecognized worker `model`
/// ([`ConfigWarning::UnknownModel`]) and an unbundled `skills` name
/// ([`ConfigWarning::UnbundledSkill`]) — as plain per-line `{w}` strings: the
/// run/doctor stderr emit, matching the app's own plain `eprintln!` warning idiom (no
/// glyph, no aligned card). Filtered to those two so the config-layer warnings the
/// run path already emits through its `load()` call are not double-printed; neither is
/// produced by `load()`, so without this filter entry the bare `afkd` run would stay
/// silent about a skill it is about to drop.
pub(crate) fn worker_warning_lines(warnings: &[ConfigWarning]) -> Vec<String> {
    warnings
        .iter()
        .filter(|w| {
            matches!(
                w,
                ConfigWarning::UnknownModel { .. } | ConfigWarning::UnbundledSkill { .. }
            )
        })
        .map(|w| w.to_string())
        .collect()
}

/// **Every** validation warning as a plain per-line `{w}` string — the all-warnings
/// sibling of [`worker_warning_lines`], and `doctor`'s single warning emit. `doctor`
/// is the one surface that presents config-layer warnings itself (the app's `doctor()`
/// stays silent), so it prints the whole union — config-layer *and* worker warnings —
/// as one block ahead of the host section, in the config core's own [`Display`] wording
/// (no glyph, no aligned card), matching the run path's plain-`eprintln!` idiom.
///
/// A config language v2 warning prints as its whole §18.1 block, as `validate` shows it; with
/// `json` (`--log-format json`) every warning is its §18.1 JSON object instead, the form
/// `validate` writes it in.
pub(crate) fn warning_lines(warnings: &[ConfigWarning], json: bool) -> Vec<String> {
    if json {
        return afkd_app::card_rows(&[], warnings, "")
            .into_iter()
            .map(|row| row.json)
            .collect();
    }
    warnings
        .iter()
        .map(|w| match w {
            ConfigWarning::Lang { rendered, .. } => rendered.trim_end().to_string(),
            w => w.to_string(),
        })
        .collect()
}

/// The `doctor` readiness report (ADR-0014 §8), for **both** the ready and the
/// not-ready verdicts. The caller derives the exit code from the report's own
/// `is_ready()` (0 / 3) and hands the same report here; this renderer derives every
/// row's glyph/columns and the readiness line from the findings, so there is
/// **one** presentation path rather than two near-identical entry points.
///
/// The shape mirrors the sibling `validate` reformat (`2a0160a`, "option D"): a
/// fixed-position glyph column (`✓`/`✗`), a per-check label (and, for a sandbox
/// check, its policy name in its own aligned column), an aligned detail strip, and
/// a trailing readiness line. `doctor` is a *host-readiness* check, so it renders
/// **no** config verdict / checked-file listing — that block belongs to `validate`;
/// any validation warning the CLI has is printed as its own block ahead of this
/// section. An empty probe set (no construct declared a host need) drops straight to
/// a `✓ ready — 0 of 0 checks passed` readiness line — truthful about the *empty* set
/// rather than claiming checks passed.
///
/// Slice C distinction (ADR-0014 §12) is preserved in the readiness line rather
/// than a per-row marker: both failing outcomes flip the row glyph to `✗` and gate
/// exit 3, but a [`ProbeOutcome::Indeterminate`] probe (the probe itself could not
/// run) still adds a "could not be determined" caveat to the summary — so the
/// operator knows part of the gap is "investigate the probe", not "provision a
/// tool".
pub(crate) fn report(report: &ReadinessReport) {
    let _ = write_report(&mut stdout_stream(), report);
}

/// Render a readiness report to any color-aware sink (ADR-0014 §8) — the implementation
/// behind [`report`], split out so the prose and glyphs are testable against an
/// in-memory buffer. Composes the aligned check rows ([`readiness_rows`]), a blank
/// separator when any row was written, then the readiness line ([`readiness_line`]).
/// Each row and the summary line routes through [`write_severity_line`], so a passing
/// `✓` is green and a failing `✗` red on a TTY and plain when piped. The empty-probe-set
/// case writes no rows and no separator, dropping straight to the readiness line.
///
/// No config verdict or checked-file listing is written here — `doctor` reports host
/// readiness only; the `✓ valid` block is `validate`'s (see [`validate_report`]).
fn write_report(out: &mut dyn WriteColor, report: &ReadinessReport) -> io::Result<()> {
    let rows = readiness_rows(&report.findings);
    for row in &rows {
        write_severity_line(out, row)?;
    }
    if !rows.is_empty() {
        writeln!(out)?;
    }
    write_severity_line(out, &readiness_line(&report.findings))
}

/// The aligned readiness check rows — one `{glyph} {label}  [{target}  → ]{detail}`
/// line per finding, returning strings so a unit test pins them exactly (mirrors
/// [`findings_rows`]). Empty input renders no lines.
///
/// The glyph is `✓` when the check passed the gate (`is_ready()`) and `✗` otherwise
/// — the fixed-position left column a reader scans for faults. The `label` column is
/// padded to the widest label; a sandbox finding then names its policy in a second
/// column (padded to the widest target across the sandbox rows) and leads its detail
/// with `→`. An executable finding carries no target, so its detail follows the
/// label column directly — no spurious empty target column that would misalign it.
/// The aligned "detail strip" is therefore the `→`/detail alignment **across the
/// sandbox rows**; widths are measured in **terminal columns** ([`pad_to`]), so
/// neither the multi-byte glyphs nor a wide (CJK) target skews the columns.
pub(crate) fn readiness_rows(findings: &[ProbeFinding]) -> Vec<String> {
    let label_w = findings.iter().map(|f| f.label.width()).max().unwrap_or(0);
    let target_w = findings
        .iter()
        .filter_map(|f| f.target.as_deref())
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0);
    findings
        .iter()
        .map(|f| {
            let glyph = if f.outcome.is_ready() { '✓' } else { '✗' };
            match &f.target {
                Some(target) => format!(
                    "{glyph} {}  {}  → {}",
                    pad_to(&f.label, label_w),
                    pad_to(target, target_w),
                    f.reason,
                ),
                None => format!("{glyph} {}  {}", pad_to(&f.label, label_w), f.reason),
            }
        })
        .collect()
}

/// `text` right-padded with spaces to `width` **terminal columns** — the
/// column-correct `{:<w$}`, which pads by `char` count and so under-pads any string
/// holding a double-width character. A skill name is an arbitrary relative path and
/// may well be CJK (`team/校閲`), as may a service name quoted into a finding's body,
/// so a doctor row or a findings row would otherwise ragged its `→` column the moment
/// one appears. The single padding helper for **both** cards ([`readiness_rows`] and
/// [`row_tail`]), so the two measure alike by construction. Never truncates: over-wide
/// text simply pushes its row's tail right, exactly as `{:<w$}` does.
fn pad_to(text: &str, width: usize) -> String {
    let mut padded = text.to_string();
    padded.extend(std::iter::repeat_n(' ', width.saturating_sub(text.width())));
    padded
}

/// The readiness summary line (ADR-0014 §8/§12), the second of the two trailing
/// lines. A ready report (no failing check) says `✓ ready — N of M checks passed`
/// (covering the empty set as `✓ ready — 0 of 0 checks passed`). A not-ready report
/// says `✗ not ready — K of M checks passed (J failed: <names>)`, where `<names>`
/// lists each failing check's identity ([`finding_id`]) in finding order so the
/// operator knows which one(s) to act on. When ≥1 probe was *indeterminate*, the
/// parenthetical appends `; N could not be determined` — preserving the Slice C
/// caveat that part of the gap is "investigate the probe", not "provision a tool",
/// even though both count toward the same exit 3.
pub(crate) fn readiness_line(findings: &[ProbeFinding]) -> String {
    let total = findings.len();
    let passed = findings.iter().filter(|f| f.outcome.is_ready()).count();
    let failed = total - passed;
    if failed == 0 {
        return format!("✓ ready — {passed} of {total} checks passed");
    }
    let names: Vec<String> = findings
        .iter()
        .filter(|f| !f.outcome.is_ready())
        .map(finding_id)
        .collect();
    let mut detail = format!("{failed} failed: {}", names.join(", "));
    let indeterminate = findings
        .iter()
        .filter(|f| matches!(f.outcome, ProbeOutcome::Indeterminate))
        .count();
    if indeterminate > 0 {
        detail.push_str(&format!("; {indeterminate} could not be determined"));
    }
    format!("✗ not ready — {passed} of {total} checks passed ({detail})")
}

/// One failing check's identity for the readiness-line name list, sharing the row's
/// `label`/`target` pair: `sandbox/<policy>` for a sandbox finding, the bare tool
/// name for an executable.
fn finding_id(finding: &ProbeFinding) -> String {
    match &finding.target {
        Some(target) => format!("{}/{}", finding.label, target),
        None => finding.label.clone(),
    }
}

/// Render an error escaping to the top boundary: the pre-config load banner for the
/// two genuinely pre-config, app-owned faults (`$HOME` unset, bootstrap I/O) that fail
/// before there is a config path to validate, otherwise the generic unexpected-error
/// path with its cause chain.
///
/// A config-core `ConfigError` no longer reaches here: `run`/`doctor`/`validate` all
/// validate up front and render every load/construct fault through the aligned findings
/// card ([`validate_report`] / [`config_fault`]). Should one somehow escape, it falls
/// through to `unexpected_error`.
pub(crate) fn error(err: &anyhow::Error) {
    if let Some(path_err) = err.downcast_ref::<DefaultConfigPathError>() {
        // The app's "$HOME unset ⇒ no default config path" fault (ADR-0020 §7) is a
        // distinct, app-owned type — `$HOME`/home-path resolution is not a config-core
        // concern — but it is a configuration-loading failure to the user, so it routes
        // to the SAME "Could not load configuration:" banner (exit 1) the config faults
        // use. `config_message` writes the banner from any Display, so HOME-unset still
        // renders identically without the core learning about `$HOME`.
        config_message(path_err);
    } else if let Some(boot_err) = err.downcast_ref::<BootstrapError>() {
        // A first-run bootstrap failure (ADR-0020 §3) — `$HOME` unset or an I/O
        // fault while seeding `~/.config/afkd/`. It is an app-owned type (the CLI carries
        // no `$HOME`/asset knowledge), but to the user it is a setup failure that
        // blocks the run, so it routes to the SAME "Could not load configuration:"
        // banner (exit 1) the config faults use — `config_message` formats any
        // Display, so the offending path renders without the CLI learning anything.
        config_message(boot_err);
    } else {
        unexpected_error(err);
    }
}

/// Write the bold-red "Could not load configuration:" banner with `err`'s Display
/// message. The banner the two pre-config, app-owned faults (`$HOME`-unset path
/// resolution and bootstrap I/O) route through, so a pre-config failure renders
/// identically whatever opaque error type carries it (ADR-0020 §7) — the renderer
/// only formats a `Display`, learning nothing of `$HOME`. Config-core faults no
/// longer reach here: they render through the aligned findings card ([`validate_report`]).
fn config_message(err: &dyn std::fmt::Display) {
    let mut out = stderr_stream();
    bold_red(&mut out, "Could not load configuration:");
    let _ = writeln!(out, " {err}");
}

/// Render a single load/construct `ConfigError` from the run/doctor path through the
/// **same** aligned findings card [`validate_report`] produces, wrapping it as a
/// one-[`Finding`] report so a config fault is *always* the card, never the generic
/// unexpected-error banner.
///
/// `run_mode`/`doctor_mode` validate up front with the accumulating `validate_report`
/// and render its findings directly; this is the fallback for the rare fault the strict
/// `load`/`doctor` raises that the collecting pass recovered from, keeping the two
/// paths on one card and off the `unexpected_error` path. The fault's `file` is the
/// config the run tried to load (its own path), so the row carries no
/// `(included by …)` trail.
pub(crate) fn config_fault(path: &Path, err: ConfigError, json: bool) {
    let finding = Finding {
        file: path.to_path_buf(),
        error: err,
    };
    // A fatal (structural) fault means the count is not exhaustive, mirroring the
    // `validate` card's `stopped early` shape for the same class of break.
    let stopped_early = finding.error.is_fatal();
    let report = ValidationReport {
        errors: vec![finding],
        warnings: Vec::new(),
        stopped_early,
        // The `✗` card carries no file listing, and this fallback ran no collecting
        // walk: empty is the honest value.
        files: Vec::new(),
    };
    validate_report(&path.display().to_string(), &report, json);
}

/// The bold-red "An unexpected error occurred" banner, a generic suggested fix,
/// and the indented cause chain (the only diagnostic available here).
fn unexpected_error(err: &anyhow::Error) {
    let mut out = stderr_stream();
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
    // The verdict/listing composers moved into `afkd-app` with the card itself (ADR-0079 §2g),
    // so the daemon can compose what this crate writes. Imported under their own names here so
    // the assertions below — the byte-level lock on the *local* `validate` output — are the
    // ones that were always there, with no expectation edited.
    use afkd_app::{card_rows, checked_files_lines, invalid_verdict, valid_verdict};
    use termcolor::{Ansi, NoColor};

    /// Render the usage screen to a plain (color-stripped) buffer.
    fn plain(version: &str) -> String {
        let mut buf = NoColor::new(Vec::new());
        write_usage(&mut buf, version).expect("write to in-memory buffer");
        String::from_utf8(buf.into_inner()).expect("utf-8")
    }

    #[test]
    fn the_plugin_verb_lines_read_the_way_the_manual_prints_them() {
        // The three verbs' wording, pinned without capturing a process stream (the
        // `control_usage_line` idiom) — and against the *same* strings `docs/cli.md`'s
        // transcripts show, since a manual that quotes a line the binary no longer prints
        // is worse than one that quotes none.
        assert_eq!(
            install_usage_line(),
            "afkd: install needs a source: afkd install NAME|PATH|GIT_URL|TARBALL_URL"
        );
        assert!(
            uninstall_usage_line().starts_with("afkd: uninstall needs a plugin:"),
            "{}",
            uninstall_usage_line()
        );

        // A provider prints the one line; a companion is told how it gets run, and nothing
        // is placed on `PATH` for either.
        let provider = InstallReport {
            name: "linear".into(),
            version: "0.3.1".into(),
            shape: "provider".into(),
            source: "https://github.com/example/afkd-linear".into(),
        };
        assert_eq!(
            install_report_lines(&provider),
            vec![
                "Installed linear 0.3.1 (provider) from https://github.com/example/afkd-linear"
                    .to_string()
            ]
        );
        let conf_pack = InstallReport {
            name: "house-style".into(),
            shape: "conf-pack".into(),
            ..provider.clone()
        };
        assert_eq!(
            install_report_lines(&conf_pack).len(),
            1,
            "only the shape the daemon runs earns the second line"
        );
        let companion = InstallReport {
            name: "web".into(),
            shape: "companion".into(),
            ..provider.clone()
        };
        assert_eq!(
            install_report_lines(&companion),
            vec![
                "Installed web 0.3.1 (companion) from https://github.com/example/afkd-linear"
                    .to_string(),
                "  → the daemon runs it from its next start or reload, configured by \
                 plugins/web.afkd"
                    .to_string(),
            ]
        );

        let removed = UninstallReport {
            name: "web".into(),
            warnings: Vec::new(),
        };
        assert_eq!(
            uninstall_report_lines(&removed),
            vec!["Uninstalled web".to_string()],
            "uninstall removes the plugin directory and says so; there is nothing else"
        );
    }

    #[test]
    fn an_update_sweep_reads_one_line_per_plugin_and_one_verdict() {
        // The four outcomes side by side, because the sweep's whole readability is that a
        // partial run says which plugins did what — and the summary names only the outcomes
        // that happened, so a clean sweep does not print a row of zeroes.
        let sweep = UpdateReport {
            plugins: vec![
                PluginUpdate {
                    name: "linear".into(),
                    outcome: UpdateOutcome::Refused {
                        holders: vec![
                            "trigger linear is held by service cards".into(),
                            "worker linear-bot is held by service cards (agent coder)".into(),
                        ],
                    },
                },
                PluginUpdate {
                    name: "notify".into(),
                    outcome: UpdateOutcome::Advanced {
                        from: "1.2.0".into(),
                        to: "1.3.0".into(),
                    },
                },
                PluginUpdate {
                    name: "pager".into(),
                    outcome: UpdateOutcome::AlreadyCurrent {
                        version: "0.9.1".into(),
                    },
                },
                PluginUpdate {
                    name: "リニア".into(),
                    outcome: UpdateOutcome::Failed {
                        problem: "GET https://example.com/x.tar.gz answered HTTP 502".into(),
                    },
                },
            ],
            warnings: Vec::new(),
        };
        let lines: Vec<String> = sweep.plugins.iter().map(update_line).collect();
        assert_eq!(
            lines,
            vec![
                // Every holder is on the one line: an operator who stops only the first is
                // still refused by the second.
                "afkd update: linear: refused — trigger linear is held by service cards; \
                 worker linear-bot is held by service cards (agent coder)"
                    .to_string(),
                "notify: 1.2.0 → 1.3.0".to_string(),
                "pager: already current at 0.9.1".to_string(),
                "afkd update: リニア: GET https://example.com/x.tar.gz answered HTTP 502"
                    .to_string(),
            ]
        );
        assert_eq!(
            update_summary_line(&sweep),
            "1 advanced, 1 already current, 1 refused, 1 failed"
        );

        // A sweep with nothing to sweep says so rather than printing an empty verdict.
        let nothing = UpdateReport {
            plugins: Vec::new(),
            warnings: Vec::new(),
        };
        assert_eq!(update_summary_line(&nothing), "afkd: no plugins installed");

        // …and a clean one names only what happened.
        let clean = UpdateReport {
            plugins: sweep.plugins[1..3].to_vec(),
            warnings: Vec::new(),
        };
        assert_eq!(update_summary_line(&clean), "1 advanced, 1 already current");
    }

    #[test]
    fn color_choice_is_auto_on_a_tty_and_never_off_it() {
        // The whole fix in one seam: `Auto` never inspects the stream, so off a terminal
        // we must say `Never` outright. Keeping `Auto` (not `Always`) on the tty branch is
        // what leaves `NO_COLOR`/`TERM=dumb` working there.
        assert_eq!(color_choice(true), ColorChoice::Auto);
        assert_eq!(color_choice(false), ColorChoice::Never);
    }

    #[test]
    fn error_routes_pre_config_faults_and_generic_faults_to_their_banners() {
        // `error` routes the two pre-config, app-owned faults ($HOME-unset,
        // bootstrap) to the "Could not load configuration:" banner and any other
        // error to the generic unexpected-error path. Config-core `ConfigError`s no
        // longer reach here — they render through the aligned findings card — so this
        // no longer drives one. Both write to stderr; here we only drive each arm so
        // no renderer is dead (the banner text itself is asserted end-to-end in the
        // CLI integration tests).
        //
        // The app's `$HOME`-unset path fault routes to the config banner (its own
        // downcast arm, ADR-0020 §7); drive it so that arm is not dead.
        let home: anyhow::Error = DefaultConfigPathError::HomeUnset {
            family: afkd_app::Family::Config,
        }
        .into();
        error(&home);
        // The app's bootstrap fault routes to the SAME config banner (its own
        // downcast arm, ADR-0020 §3); drive both variants so that arm is not dead.
        let boot_home: anyhow::Error = BootstrapError::HomeUnset.into();
        error(&boot_home);
        let boot_io: anyhow::Error = BootstrapError::Io {
            path: "/nope/.config/afkd".into(),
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
        // Running is the default action: a bare `afkd [PATH]` supervises headlessly. The
        // live dashboard is the separate `afkd top` client (ADR-0060 [D3]), never a `-i`
        // flag — the help no longer advertises `-i`/`--interactive`.
        assert!(text.contains("afkd [PATH]"));
        assert!(!text.contains("afkd [PATH] [options]"));
        assert!(!text.contains("--interactive"));
        assert!(text.contains("afkd top"));
        assert!(text.contains("afkd <command> [PATH]"));
        // ADR-0079: the daemon's address is the invocation's `@host[:port]` target, shown
        // in USAGE, listed in OPTIONS and exemplified — and `top`'s retired `<ip:port>`
        // positional appears nowhere, in either the COMMANDS row or the examples.
        assert!(text.contains("afkd @host[:port] top"));
        assert!(text.contains("@host[:port]  "), "the OPTIONS row: {text}");
        assert!(text.contains("afkd @10.0.0.4 top"));
        // ADR-0079 §2b: `status` answers for a named daemon too, so its COMMANDS row says
        // so — the same clause `top`'s row carries, since they resolve one endpoint the
        // same way.
        assert!(
            text.contains(
                "Report a daemon's liveness and per-service state (local, or the @host target)."
            ),
            "the status row does not name the target: {text}"
        );
        assert!(!text.contains("top [<ip:port>]"));
        assert!(!text.contains("afkd top 10.0.0.4:8787"));
        // The `<command>` line points at the COMMANDS section rather than enumerating a
        // two-command CLI: six commands are listed below it, one of which writes and
        // three of which take no PATH.
        assert!(text.contains("Run one of the COMMANDS below (not all take a PATH)."));
        assert!(!text.contains("Run a read-only diagnostic"));
        assert!(text.contains("COMMANDS"));
        assert!(text.contains("Supervise the services"));
        assert!(text.contains("OPTIONS"));
        assert!(text.contains("-h, --help"));
        assert!(text.contains("Print the version."));
        assert!(text.contains("EXAMPLES"));
        assert!(text.contains("See https://afkd.sh for documentation."));
    }

    #[test]
    fn row_keeps_a_two_space_gutter_when_the_label_meets_or_exceeds_its_width() {
        // The invariant, pinned independent of the concrete labels: a label as long
        // as (or longer than) its column must still separate from the description by
        // at least two spaces, never gluing. This fails under the old
        // `{label:<width$}` formula, which yields a zero-width gutter here.
        let mut buf = NoColor::new(Vec::new());
        row(&mut buf, "a-label-that-is-way-too-long", "desc", 8).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        assert!(
            text.contains("long  desc"),
            "overrun label must gap ≥2: {text:?}"
        );
        assert!(!text.contains("longdesc"));
    }

    #[test]
    fn row_pads_a_short_label_out_to_its_full_column() {
        // The companion to the min-gutter floor: a label shorter than its column is
        // still padded out to `width`, so a section's descriptions share one column.
        let mut buf = NoColor::new(Vec::new());
        row(&mut buf, "ab", "desc", 8).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        // "  " indent + "ab" + 6 spaces (padded to width 8) + "desc".
        assert_eq!(text, "  ab      desc\n");
    }

    #[test]
    fn the_boundary_width_labels_separate_from_their_descriptions() {
        // A *shipped* label on each width boundary, so the min-gutter rule is exercised by
        // the real help screen and not only by `row`'s synthetic tests: `queue [NAME] [CAPACITY]`
        // sits 2 short of ITEM_WIDTH (the exactly-2 gutter, the role `validate [PATH]` played
        // against the old 17) and the `trace` example overruns EXAMPLE_WIDTH (the clamped-to-2
        // gutter, which only starts at a 23-character label).
        let text = plain("0.1.0");
        assert!(text.contains("queue [NAME] [CAPACITY]  Read"), "{text}");
        assert!(text.contains("afkd trace svc/260714-...  Render"), "{text}");
    }

    /// The rows of a named help section, as `(label, description-start-column)`. The split
    /// is the gutter itself — the first run of two-or-more spaces — so the column is read
    /// off the rendered text rather than recomputed from `ITEM_WIDTH`, which is the whole
    /// point of the alignment assertion below.
    fn section_rows(text: &str, header: &str, next: &str) -> Vec<(String, usize)> {
        let section = text
            .split(&format!("\n{header}\n"))
            .nth(1)
            .and_then(|s| s.split(&format!("\n{next}\n")).next())
            .unwrap_or_else(|| panic!("{header} section present"));
        section
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let rest = line.strip_prefix("  ").expect("every row is indented");
                let gap = rest
                    .find("  ")
                    .expect("label and description are gutter-split");
                let pad = rest[gap..].chars().take_while(|c| *c == ' ').count();
                (rest[..gap].to_string(), 2 + gap + pad)
            })
            .collect()
    }

    #[test]
    fn the_commands_section_lists_every_control_verb_in_one_column() {
        // ADR-0079 §2a: the four one-shot control verb words are commands, so they are in
        // COMMANDS with the `SERVICE` positional their grammar requires — and an example
        // shows the target alongside one. The fifth verb is `stop`'s `--abandon` flag
        // (ADR-0083 §1.4), an OPTIONS row, and the retired `fire`/`force` rows are gone.
        let text = plain("0.1.0");
        let commands = section_rows(&text, "COMMANDS", "OPTIONS");
        let labels: Vec<&str> = commands.iter().map(|(label, _)| label.as_str()).collect();
        for verb in ["start", "stop", "restart", "run"] {
            assert!(
                labels.contains(&format!("{verb} SERVICE").as_str()),
                "`{verb} SERVICE` is not a COMMANDS row: {labels:?}"
            );
        }
        for retired in ["fire SERVICE", "force SERVICE"] {
            assert!(
                !labels.contains(&retired),
                "`{retired}` is retired: {labels:?}"
            );
        }
        let options = section_rows(&text, "OPTIONS", "EXAMPLES");
        assert!(
            options.iter().any(|(label, _)| label == "--abandon"),
            "`--abandon` is not an OPTIONS row: {options:?}"
        );
        // …and the asymmetric sixth: `reload` is global on the wire, so its label carries
        // **no** positional. Both halves are asserted — a bare `reload` row exists, and no
        // `reload SERVICE` row does — because a row that grew a positional would still be
        // "listed" and would promise a per-service reload afkd cannot perform.
        assert!(
            labels.contains(&"reload"),
            "a bare `reload` is not a COMMANDS row: {labels:?}"
        );
        assert!(
            !labels.contains(&"reload SERVICE"),
            "`reload` takes no service: {labels:?}"
        );
        assert!(
            text.contains("afkd @orion stop web"),
            "the EXAMPLES row: {text}"
        );
        // The alignment property `ITEM_WIDTH` exists for, which nothing pinned before: every
        // row's description starts at the same column. A label at or past the width silently
        // pushes its own description out (`row` clamps the gutter to 2), so the block would
        // misalign with no test failing — `queue [NAME] [CAPACITY]` is 23 and clears 25 by two.
        for section in [("COMMANDS", "OPTIONS"), ("OPTIONS", "EXAMPLES")] {
            let rows = section_rows(&text, section.0, section.1);
            let columns: std::collections::BTreeSet<usize> =
                rows.iter().map(|(_, col)| *col).collect();
            assert_eq!(
                columns,
                std::collections::BTreeSet::from([2 + ITEM_WIDTH]),
                "{} descriptions do not share one column: {rows:?}",
                section.0
            );
        }
    }

    #[test]
    fn the_runs_row_names_its_bound_from_the_constant() {
        // The `runs [SERVICE]` row exists, and its description **interpolates** `RUNS_LIMIT`
        // rather than restating it — so a bound changed in one constant cannot leave the help
        // promising the old number. Asserted by rebuilding the sentence from the constant,
        // which a hard-coded "20" here would not catch.
        let text = plain("0.1.0");
        let labels: Vec<String> = section_rows(&text, "COMMANDS", "OPTIONS")
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        assert!(
            labels.contains(&"runs [SERVICE]".to_string()),
            "`runs [SERVICE]` is not a COMMANDS row: {labels:?}"
        );
        assert!(
            text.contains(&format!(
                "List a daemon's runs, newest first (the newest {} per service).",
                afkd_app::RUNS_LIMIT
            )),
            "the runs row does not name the bound from the constant: {text}"
        );
        // …and an example shows the narrowed form, which is what an operator types next.
        assert!(text.contains("afkd runs web"), "the EXAMPLES row: {text}");
    }

    #[test]
    fn the_queue_row_shows_both_positionals_optional() {
        // ADR-0079 §2e: `queue` has three forms — list, read one, set one — so a help row
        // that showed either positional as required would promise a grammar the parser does
        // not have. Both halves are asserted: the bracketed label is a COMMANDS row, and no
        // bare-positional spelling of it is.
        let text = plain("0.1.0");
        let labels: Vec<String> = section_rows(&text, "COMMANDS", "OPTIONS")
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        assert!(
            labels.contains(&"queue [NAME] [CAPACITY]".to_string()),
            "`queue [NAME] [CAPACITY]` is not a COMMANDS row: {labels:?}"
        );
        for wrong in ["queue", "queue NAME", "queue NAME CAPACITY"] {
            assert!(
                !labels.contains(&wrong.to_string()),
                "`{wrong}` misstates the verb's grammar: {labels:?}"
            );
        }
        // …and an example shows the form an operator types, which is the set one.
        assert!(
            text.contains("afkd queue heavy 3"),
            "the EXAMPLES row: {text}"
        );
    }

    #[test]
    fn the_fmt_rows_name_the_command_and_its_flag() {
        // `fmt` takes any number of paths, so its label says so with `...`; `--check` is its
        // own OPTIONS row (the column test above holds both to one column).
        let text = plain("0.1.0");
        let labels: Vec<String> = section_rows(&text, "COMMANDS", "OPTIONS")
            .into_iter()
            .map(|(label, _)| label)
            .collect();
        assert!(
            labels.contains(&"fmt [PATH...]".to_string()),
            "`fmt [PATH...]` is not a COMMANDS row: {labels:?}"
        );
        let options = section_rows(&text, "OPTIONS", "EXAMPLES");
        assert!(
            options.iter().any(|(label, _)| label == "--check"),
            "`--check` is not an OPTIONS row: {options:?}"
        );
        assert!(
            text.contains("afkd fmt --check ."),
            "the EXAMPLES row: {text}"
        );
    }

    #[test]
    fn a_fmt_fault_is_its_diagnostics_or_one_verb_named_line() {
        // A syntax error prints the §18.1 diagnostics untouched — the renderer's shape is the
        // whole message — while an I/O fault or a printer bug names the verb and the path.
        let diagnostics = vec![
            "媒体/a.afkd:2:1: error: x\nA :: \n^\n".to_string(),
            "媒体/a.afkd:3:1: error: y\nB\n^\n".to_string(),
        ];
        assert_eq!(
            fmt_fault_lines("媒体/a.afkd", &FmtFault::Syntax(diagnostics.clone())),
            diagnostics
        );
        assert_eq!(
            fmt_fault_lines(
                "missing.afkd",
                &FmtFault::Io("No such file or directory (os error 2)".into())
            ),
            ["afkd fmt: missing.afkd: No such file or directory (os error 2)\n"]
        );
        assert_eq!(
            fmt_fault_lines("<stdin>", &FmtFault::Unsound("does not parse".into())),
            [
                "afkd fmt: <stdin>: the formatted text does not parse (a printer bug); \
              nothing written\n"
            ]
        );
    }

    /// `n` syntax errors of one file, each a multi-line §18.1 block under a CJK path with
    /// wide glyphs ahead of its carets: what `afkd fmt` and a v2 card row both print.
    fn many_syntax_errors(n: usize) -> Vec<String> {
        (1..=n)
            .map(|line| {
                format!(
                    "媒体/a.afkd:{line}:9: error: unexpected character `'`\nNAME :: 'カンバン'\n        \
                     ^^^^^^^^^^\n  hint: strings are written in double quotes: \"カンバン\"\n"
                )
            })
            .collect()
    }

    /// The v2 findings `afkd validate` reports for `diagnostics`, all of file `file`.
    fn lang_findings(file: &str, diagnostics: &[String]) -> Vec<Finding> {
        diagnostics
            .iter()
            .enumerate()
            .map(|(i, rendered)| {
                err_finding(
                    file,
                    ConfigError::Lang {
                        line: i + 1,
                        message: "unexpected character `'`".into(),
                        rendered: rendered.clone(),
                        json: format!(r#"{{"file":"{file}","line":{}}}"#, i + 1),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn a_fmt_fault_collapses_past_two_hundred_errors() {
        let max = afkd_app::MAX_ERRORS_PER_FILE;
        let diagnostics = many_syntax_errors(max + 3);
        let lines = fmt_fault_lines("媒体/a.afkd", &FmtFault::Syntax(diagnostics.clone()));
        assert_eq!(lines[..max], diagnostics[..max]);
        assert_eq!(lines[max..], ["... and 3 more in 媒体/a.afkd\n"]);
        // Exactly the limit prints whole.
        let diagnostics = many_syntax_errors(max);
        assert_eq!(
            fmt_fault_lines("媒体/a.afkd", &FmtFault::Syntax(diagnostics.clone())),
            diagnostics
        );
    }

    #[test]
    fn findings_card_collapses_past_two_hundred_in_one_file() {
        // 203 errors in one file and two in another: the text card ends the first file's
        // block with one line for the 3 it leaves out, and prints the other whole; JSON
        // writes every one.
        let max = afkd_app::MAX_ERRORS_PER_FILE;
        let many = many_syntax_errors(max + 3);
        let few: Vec<String> = many_syntax_errors(2)
            .iter()
            .map(|d| d.replace("媒体/a.afkd", "b.afkd"))
            .collect();
        let mut errors = lang_findings("媒体/a.afkd", &many);
        errors.extend(lang_findings("b.afkd", &few));
        let rows = card_rows(&errors, &[], "b.afkd");

        let mut buf = NoColor::new(Vec::new());
        write_findings(&mut buf, &rows, false).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        let expected = few.concat() + &many[..max].concat() + "... and 3 more in 媒体/a.afkd\n";
        assert_eq!(text, expected);

        let mut buf = NoColor::new(Vec::new());
        write_findings(&mut buf, &rows, true).expect("write");
        let json = String::from_utf8(buf.into_inner()).expect("utf-8");
        assert_eq!(json.lines().count(), max + 5, "{json}");
    }

    #[test]
    fn the_card_and_fmt_collapse_one_file_alike() {
        // Parity: one file's syntax errors past the cap print the same bytes on the
        // `validate` card and from `afkd fmt`, overflow line included, so the two surfaces
        // cannot drift on how they cap.
        let diagnostics = many_syntax_errors(afkd_app::MAX_ERRORS_PER_FILE + 7);
        let rows = card_rows(
            &lang_findings("媒体/a.afkd", &diagnostics),
            &[],
            "媒体/a.afkd",
        );
        let mut buf = NoColor::new(Vec::new());
        write_findings_card(&mut buf, &rows).expect("write");
        let card = String::from_utf8(buf.into_inner()).expect("utf-8");
        let fmt = fmt_fault_lines("媒体/a.afkd", &FmtFault::Syntax(diagnostics)).concat();
        assert_eq!(card, fmt);
        assert!(card.ends_with("... and 7 more in 媒体/a.afkd\n"), "{card}");
    }

    #[test]
    fn the_queue_usage_line_names_its_bound_from_the_constant() {
        // The `runs [SERVICE]` row's rule, applied to a refusal: the accepted band is
        // **rebuilt** from `MAX_QUEUE_CAPACITY` rather than restated, so a bound changed in
        // one constant cannot leave the CLI refusing by the old number. A hard-coded `32`
        // here would not catch that, so the expectation is composed the same way.
        let max = afkd_app::afkd_lang::MAX_QUEUE_CAPACITY;
        assert_eq!(
            queue_usage_line(),
            format!(
                "afkd: queue capacity must be a whole number from 0 to {max}: \
                 afkd queue NAME [0-{max}]"
            )
        );
        // Non-vacuous: the band really is a band, and it really is the config layer's.
        assert!(queue_usage_line().contains("from 0 to 32"), "{max}");
    }

    #[test]
    fn a_control_verb_with_no_service_names_itself_in_its_usage_line() {
        // The `trace_usage` twin (ADR-0079 §2a): the line names the verb the operator
        // actually typed and the argument it is missing, so five verbs give five lines
        // rather than one generic refusal.
        assert_eq!(
            control_usage_line(afkd_app::ControlVerb::Stop),
            "afkd: stop needs a service: afkd stop SERVICE (as the daemon names it)"
        );
        assert_eq!(
            control_usage_line(afkd_app::ControlVerb::Restart),
            "afkd: restart needs a service: afkd restart SERVICE (as the daemon names it)"
        );
        assert_eq!(
            control_usage_line(afkd_app::ControlVerb::Run),
            "afkd: run needs a service: afkd run SERVICE (as the daemon names it)"
        );
        // `abandon` is typed as a flag on `stop`, so its line quotes that spelling back.
        assert_eq!(
            control_usage_line(afkd_app::ControlVerb::Abandon),
            "afkd: stop --abandon needs a service: afkd stop --abandon SERVICE (as the daemon names it)"
        );
    }

    #[test]
    fn a_hinted_refusal_prints_the_arrow_line_after_the_body() {
        // ADR-0074's shape, reused by the retired-`top`-positional refusal (ADR-0079): the
        // body names the offenders, the `→` line names what to type instead. The hint
        // carries the operator's own word, so it is worth typing.
        assert_eq!(
            refusal_lines(
                &["orion".to_string()],
                Some("name the daemon with a target: afkd @orion top")
            ),
            vec![
                "afkd: refusing unrecognized input: orion".to_string(),
                "  → name the daemon with a target: afkd @orion top".to_string(),
            ]
        );
        // …and without a hint it is still ONE line: the arrow cannot leak into every
        // refusal. Multiple offenders share the single body line, space-joined.
        assert_eq!(
            refusal_lines(&["--bogus".to_string(), "-z".to_string()], None),
            vec!["afkd: refusing unrecognized input: --bogus -z".to_string()]
        );
    }

    #[test]
    fn commands_section_lists_validate_doctor_only() {
        // ADR-0029: the COMMANDS section lists command *forms* — `validate [PATH]` and
        // `doctor [PATH]` among them — and neither a `run [PATH]` nor `help` is one of them
        // (starting the daemon is the bare invocation; help is the `-h`/`--help` flag).
        // `run SERVICE` is a row now, but it is the service verb, not a config-taking form.
        let text = plain("0.1.0");
        // Anchored on the header *line*, not the bare word: the USAGE line above points
        // the reader at this section by name, so a bare `"COMMANDS"` split would slice
        // there instead.
        let commands = text
            .split("\nCOMMANDS\n")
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

    /// Render a readiness report to a plain (color-stripped) in-memory buffer. The
    /// `NoColor` sink stands in for a non-TTY / `NO_COLOR` target, so every exact-byte
    /// doctor assertion also proves colour auto-strips to the identical plain bytes.
    fn report_to_string(report: &ReadinessReport) -> String {
        let mut buf = NoColor::new(Vec::new());
        write_report(&mut buf, report).expect("write to in-memory buffer");
        String::from_utf8(buf.into_inner()).expect("utf-8")
    }

    /// An executable finding (no target — its label is its identity).
    fn finding(label: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: label.to_string(),
            target: None,
            outcome,
            reason: reason.to_string(),
        }
    }

    /// A sandbox finding, labelled `sandbox` and naming its policy as the target.
    fn sandbox(policy: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: "sandbox".to_string(),
            target: Some(policy.to_string()),
            outcome,
            reason: reason.to_string(),
        }
    }

    /// A skill finding, labelled `skill` and naming the declared skill as the target
    /// (ADR-0017 §5) — the same label/target shape a sandbox finding carries.
    fn skill(name: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: "skill".to_string(),
            target: Some(name.to_string()),
            outcome,
            reason: reason.to_string(),
        }
    }

    /// The byte offset of the (multi-byte) glyph on a rendered row — the fixed
    /// left column both `✓` and `✗` occupy. `find` on either finds the first, and a
    /// row carries exactly one, so this is the glyph's column.
    fn glyph_offset(row: &str) -> usize {
        row.find(['✓', '✗']).expect("each row carries a glyph")
    }

    #[test]
    fn ready_report_with_no_probes_shows_only_the_zero_check_readiness_line() {
        // An interval-only config declares no host need. The report
        // drops straight to the sole summary line — no rows, no leading blank, and no
        // `✓ valid`/checked-files block (`doctor` reports host readiness only) — with a
        // zero-count readiness line (vacuously ready, exit 0).
        let report = ReadinessReport { findings: vec![] };
        let text = report_to_string(&report);
        assert_eq!(text, "✓ ready — 0 of 0 checks passed\n");
    }

    /// The checked-file listing over `paths`, spelled as the renderer receives them,
    /// under `root_dir` (the root config's own directory, or none).
    fn checked_lines(paths: &[&str], stopped_early: bool, root_dir: Option<&str>) -> Vec<String> {
        let files: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        checked_files_lines(&files, stopped_early, root_dir.map(Path::new))
    }

    #[test]
    fn checked_files_lines_names_the_closure_relative_to_the_root_dir() {
        // The header names the root config's directory ONCE; every file under it renders
        // relative to it, keeping its own directories (a bare basename could not tell two
        // same-named fragments apart). Driven over the real shape — a nested
        // `services/team/` fragment and a unicode file name — not three flat siblings.
        assert_eq!(
            checked_lines(
                &[
                    "/home/u/.config/afkd/afkd.conf",
                    "/home/u/.config/afkd/services/team/selfdev.conf",
                    "/home/u/.config/afkd/services/媒体-ingest.conf",
                ],
                false,
                Some("/home/u/.config/afkd"),
            ),
            [
                "  Checked 3 files under /home/u/.config/afkd:",
                "    afkd.conf",
                "    services/team/selfdev.conf",
                "    services/媒体-ingest.conf",
            ]
        );
    }

    #[test]
    fn a_file_outside_the_root_dir_keeps_its_absolute_path() {
        // An `include "/etc/afkd/shared.conf"` lies outside the root's directory, so a
        // relative spelling would be a `../..`-heavy path worse than the full one. It
        // stays absolute, in the same list, under the same header.
        assert_eq!(
            checked_lines(
                &["/home/u/.config/afkd/afkd.conf", "/etc/afkd/shared.conf"],
                false,
                Some("/home/u/.config/afkd"),
            ),
            [
                "  Checked 2 files under /home/u/.config/afkd:",
                "    afkd.conf",
                "    /etc/afkd/shared.conf",
            ]
        );
    }

    #[test]
    fn a_root_with_no_nameable_directory_falls_back_to_full_paths() {
        // `afkd validate a.conf` resolves a relative root whose parent is `""` — there is
        // no directory to name, and inventing `.` would be worse. The header drops the
        // `under <dir>` clause and every entry keeps the path the walk used.
        for root in [None, Some("")] {
            assert_eq!(
                checked_lines(&["a.conf", "conf/b.conf"], false, root),
                ["  Checked 2 files:", "    a.conf", "    conf/b.conf"],
                "root_dir {root:?}"
            );
        }
    }

    #[test]
    fn a_single_file_config_renders_no_file_list() {
        // A one-file closure's listing would only repeat the verdict's own path, so a
        // config with no includes renders exactly as it did before this listing existed.
        assert!(checked_lines(&["afkd.conf"], false, Some("/home/u/.config/afkd")).is_empty());
        assert!(checked_lines(&[], false, Some("/home/u/.config/afkd")).is_empty());
    }

    #[test]
    fn a_stopped_early_walk_renders_no_file_list() {
        // A fatal bail truncates the walk, so the files it managed to read are NOT the
        // closure. Presenting that partial list as coverage is the very false confidence
        // the listing exists to remove — suppress it, however many files are in hand.
        assert!(checked_lines(&["main.conf", "a.conf"], true, Some("/home/u")).is_empty());
    }

    #[test]
    fn rows_share_a_fixed_glyph_column_regardless_of_label_or_target_width() {
        // Every row begins with `✓`/`✗` in a fixed column, even with wildly
        // unequal label and target widths.
        let rows = readiness_rows(&[
            finding("x", ProbeOutcome::Ready, "x 1.0.0"),
            sandbox(
                "a-much-longer-policy-name",
                ProbeOutcome::NotReady,
                "no confinement backend on this host",
            ),
        ]);
        assert!(rows[0].contains('✓'));
        assert!(rows[1].contains('✗'), "a failing row flips its glyph");
        assert_eq!(
            glyph_offset(&rows[0]),
            glyph_offset(&rows[1]),
            "the glyph column is shared across the set: {rows:?}"
        );
    }

    #[test]
    fn rows_render_flush_left_sharing_column_zero_with_the_summary() {
        // Check rows are flush-left — the `✓`/`✗` gutter sits at column 0, the
        // same column as the `✓ <path>: valid` verdict and the readiness line, so
        // `doctor` and `validate` agree. Neither arm (target / no-target) is indented.
        let rows = readiness_rows(&[
            finding("claude", ProbeOutcome::Ready, "claude 2.1.4"),
            sandbox(
                "afkd_selfdev",
                ProbeOutcome::NotReady,
                "no confinement backend on this host",
            ),
        ]);
        for row in &rows {
            assert!(
                !row.starts_with(' '),
                "row carries no leading indent: {row:?}"
            );
            assert_eq!(glyph_offset(row), 0, "glyph sits at column 0: {row:?}");
        }
    }

    #[test]
    fn readiness_rows_names_a_skill_row_like_a_sandbox_row() {
        // A `skill` finding is a named row in exactly the sandbox row's three-column
        // shape — `✗ skill  <name>  → <reason>` — so an unresolvable skill is as
        // legible as an unconfinable policy. Driven over a set that actually exercises
        // the padding: a short name, the long live typo, and a wide (CJK) name, mixed
        // with a sandbox row so both targets share one column.
        let rows = readiness_rows(&[
            skill(
                "kanban",
                ProbeOutcome::Ready,
                "provided by the bundled skills",
            ),
            skill(
                "kanban/commenting",
                ProbeOutcome::NotReady,
                "no SKILL.md in any skills root and not a bundled skill \
                 (looked in /repo/.afkd/skills/kanban/commenting/SKILL.md, the bundled skills)",
            ),
            skill("校閲/査読", ProbeOutcome::NotReady, "resolves nowhere"),
            sandbox("repo-only", ProbeOutcome::Ready, "confinable on this host"),
        ]);
        assert!(rows[0].starts_with("✓ skill  "), "{}", rows[0]);
        assert!(rows[1].starts_with("✗ skill  "), "{}", rows[1]);
        for row in &rows {
            assert_eq!(glyph_offset(row), 0, "glyph sits at column 0: {row:?}");
            assert!(
                row.contains("  → "),
                "named rows lead their detail: {row:?}"
            );
        }
        // The target column is shared with the sandbox row and padded in TERMINAL
        // COLUMNS — a CJK name is two chars but four columns wide, so a char-counting
        // pad would ragged this row's `→` against the others on a real terminal.
        let arrows: Vec<usize> = rows
            .iter()
            .map(|r| r.split('→').next().expect("arrow").width())
            .collect();
        assert!(
            arrows.windows(2).all(|w| w[0] == w[1]),
            "one shared detail column across skill and sandbox rows: {rows:?}"
        );
        // Its readiness-line identity is `skill/<name>`, the sandbox row's form.
        let line = readiness_line(&[skill(
            "kanban/commenting",
            ProbeOutcome::NotReady,
            "resolves nowhere",
        )]);
        assert!(
            line.contains("skill/kanban/commenting"),
            "the failing check is named in the summary: {line}"
        );
    }

    #[test]
    fn each_sandbox_row_names_its_own_policy() {
        // Two sandbox checks for two different policies render as two distinct
        // rows, each naming its policy — never collapsing into identical text.
        let rows = readiness_rows(&[
            sandbox(
                "afkd_selfdev",
                ProbeOutcome::Ready,
                "confinable on this host",
            ),
            sandbox(
                "lunchbox_dev",
                ProbeOutcome::Ready,
                "confinable on this host",
            ),
        ]);
        assert!(rows[0].contains("afkd_selfdev"), "{}", rows[0]);
        assert!(rows[1].contains("lunchbox_dev"), "{}", rows[1]);
        assert_ne!(rows[0], rows[1]);
    }

    #[test]
    fn executable_rows_carry_no_target_column() {
        // An executable row keeps its tool name as label and its detail follows
        // the label column directly — it is not pushed out to the sandbox detail
        // column (no spurious empty target padding).
        let rows = readiness_rows(&[
            finding("claude", ProbeOutcome::Ready, "claude 2.1.4"),
            sandbox(
                "afkd_selfdev",
                ProbeOutcome::Ready,
                "confinable on this host",
            ),
        ]);
        // The exec detail starts at the target-column position (right after the label
        // column), strictly before where the sandbox row's `→` detail begins.
        let exec_detail = rows[0].find("2.1.4").expect("exec detail present");
        let arrow = rows[1].find('→').expect("sandbox arrow present");
        assert!(
            exec_detail < arrow,
            "exec detail not pushed to the sandbox detail column: {rows:?}"
        );
    }

    #[test]
    fn an_executable_row_renders_its_version_flush_left() {
        // A ready executable's reason is now its version; it reads cleanly under the
        // flush-left format — the glyph at column 0 and the version present in the row.
        let rows = readiness_rows(&[finding("git", ProbeOutcome::Ready, "git 2.43.0")]);
        assert_eq!(
            glyph_offset(&rows[0]),
            0,
            "glyph sits at column 0: {rows:?}"
        );
        assert!(
            rows[0].contains("2.43.0"),
            "row carries the version: {rows:?}"
        );
    }

    #[test]
    fn the_arrow_aligns_across_sandbox_rows() {
        // With unequal target widths, the `→` starts at the same offset on every
        // sandbox row (the detail reads as a vertical strip).
        let rows = readiness_rows(&[
            sandbox("x", ProbeOutcome::Ready, "confinable on this host"),
            sandbox(
                "a-much-longer-policy-name",
                ProbeOutcome::NotReady,
                "no confinement backend on this host",
            ),
        ]);
        let arrows: Vec<usize> = rows
            .iter()
            .map(|r| r.find('→').expect("each sandbox row has an arrow"))
            .collect();
        assert_eq!(
            arrows[0], arrows[1],
            "the `→` column is shared across the sandbox rows: {rows:?}"
        );
    }

    #[test]
    fn a_full_ready_report_ends_with_only_the_readiness_line() {
        // A passing report ends with the ready readiness line as its sole
        // summary — no `✓ valid` config verdict trails the host rows (that block is
        // `validate`'s). The `: valid` substring is absent entirely.
        let report = ReadinessReport {
            findings: vec![
                finding("claude", ProbeOutcome::Ready, "claude 2.1.4"),
                sandbox("selfdev", ProbeOutcome::Ready, "confinable on this host"),
            ],
        };
        let text = report_to_string(&report);
        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(*lines.last().unwrap(), "✓ ready — 2 of 2 checks passed");
        assert!(
            !text.contains(": valid"),
            "no config verdict in doctor: {text}"
        );
    }

    #[test]
    fn readiness_line_reports_all_passed_when_ready() {
        // An all-pass report's readiness line is `✓ ready — N of M` with N == M.
        let findings = vec![
            finding("claude", ProbeOutcome::Ready, "claude 2.1.4"),
            sandbox("selfdev", ProbeOutcome::Ready, "confinable on this host"),
        ];
        assert_eq!(readiness_line(&findings), "✓ ready — 2 of 2 checks passed");
    }

    #[test]
    fn not_ready_line_names_each_failing_check() {
        // A report with a failing sandbox row and a failing executable ends with
        // `✗ not ready — K of M checks passed (J failed: <names>)`, where `<names>`
        // is `sandbox/<policy>` and the bare tool name, comma-joined in finding order.
        let report = ReadinessReport {
            findings: vec![
                finding("true", ProbeOutcome::Ready, "true 8.32"),
                sandbox(
                    "afkd_selfdev",
                    ProbeOutcome::NotReady,
                    "no confinement backend on this host",
                ),
                finding(
                    "claude",
                    ProbeOutcome::NotReady,
                    "`claude` was not found on PATH",
                ),
            ],
        };
        let text = report_to_string(&report);
        // The not-ready render also loses the `✓ valid`/checked-files block.
        assert!(
            !text.contains(": valid"),
            "no config verdict in doctor: {text}"
        );
        // The failing sandbox row shows `✗` and states its cause.
        assert!(text.contains("✗ sandbox"), "{text}");
        assert!(
            text.contains("→ no confinement backend on this host"),
            "{text}"
        );
        // The readiness line names both failing checks, comma-joined, in order.
        assert!(
            text.contains(
                "✗ not ready — 1 of 3 checks passed (2 failed: sandbox/afkd_selfdev, claude)"
            ),
            "{text}"
        );
        // No indeterminate probe ⇒ no "could not be determined" note.
        assert!(!text.contains("could not be determined"), "{text}");
    }

    #[test]
    fn not_ready_line_appends_the_indeterminate_caveat() {
        // An indeterminate check still counts as a failure (`✗`) but its
        // "could not be determined" note is appended inside the parenthetical, so the
        // operator knows part of the gap is "investigate the probe" (ADR-0014 §12).
        let findings = vec![
            finding("claude", ProbeOutcome::NotReady, "not found on PATH"),
            finding("git", ProbeOutcome::Indeterminate, "could not be run"),
        ];
        assert_eq!(
            readiness_line(&findings),
            "✗ not ready — 0 of 2 checks passed \
             (2 failed: claude, git; 1 could not be determined)"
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
        report(&rep);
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
    fn valid_verdict_carries_the_check_glyph_and_path() {
        // The verdict line is `✓ <path>: valid`.
        assert_eq!(valid_verdict("other.conf"), "✓ other.conf: valid");
    }

    /// A `WeakWebhookId` warning fixture: a config-layer warning that carries a fix.
    fn weak_id(file: &str, line: usize) -> ConfigWarning {
        ConfigWarning::WeakWebhookId {
            service: "hook".to_string(),
            id_len: 6,
            line,
            file: std::path::PathBuf::from(file),
        }
    }

    /// An `UnknownModel` worker warning fixture (the sole worker-build warning kind).
    fn unknown_model(agent: &str, model: &str) -> ConfigWarning {
        ConfigWarning::UnknownModel {
            agent: agent.to_string(),
            model: model.to_string(),
            line: 3,
            suggestion: None,
            file: std::path::PathBuf::from("afkd.conf"),
        }
    }

    #[test]
    fn warning_lines_emits_every_warning_kind_as_a_plain_line() {
        // `doctor`'s single warning emit prints the WHOLE union — a config-layer
        // webhook-id warning AND a worker `UnknownModel` — each as a plain `{w}` line in
        // the config core's own wording (unlike `worker_warning_lines`, which filters to
        // the worker kind so the two run/reload surfaces don't double-print). Both kinds
        // survive, in source order, so the block is faithful ahead of the host section.
        let warnings = vec![weak_id("afkd.conf", 5), unknown_model("bot", "gpt-5")];
        let lines = warning_lines(&warnings, false);
        assert_eq!(
            lines,
            vec![warnings[0].to_string(), warnings[1].to_string()]
        );
        // The worker filter would drop the config-layer warning; the union keeps it.
        assert!(
            lines[0].contains("Webhook id in `hook`"),
            "config-layer kept: {lines:?}"
        );
        assert!(lines[1].contains("gpt-5"), "worker kept: {lines:?}");
    }

    #[test]
    fn the_stderr_notice_entry_points_emit_without_faulting() {
        // The bare-stderr notices (`refusal`/`no_service`) are the operator-facing
        // lines main.rs prints on its refusal/usage paths. Drive each so its body is
        // not dead; the exact wording is pinned end-to-end in the CLI integration
        // tests.
        refusal(&["--frob".to_string(), "bar".to_string()], None);
        refusal(&["bar".to_string()], Some("type this instead"));
        no_service();
    }

    // --- the unified `validate` findings card (errors + warnings) --------------

    /// An error finding at `file:line` carrying `error`.
    fn err_finding(file: &str, error: ConfigError) -> Finding {
        Finding {
            file: std::path::PathBuf::from(file),
            error,
        }
    }

    #[test]
    fn findings_rows_measure_errors_and_warnings_together_and_sort_by_location() {
        // AC A/C: errors (`✗`) and warnings (`⚠`) merge into ONE aligned, source-sorted
        // block — the `→ fix` column is shared across the mixed set, and rows read in
        // `file:line` order (line 11 before 22 before 27), not "errors then warnings".
        let errors = vec![
            err_finding(
                "afkd.conf",
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: "intervl".into(),
                    line: 22,
                    suggestion: Some("interval".into()),
                },
            ),
            err_finding(
                "afkd.conf",
                ConfigError::UnknownKind {
                    role: "worker".into(),
                    kind: "claud".into(),
                    line: 11,
                    suggestion: Some("claude".into()),
                },
            ),
        ];
        let warnings = vec![ConfigWarning::MonthlyDayOvershoot {
            service: "s".into(),
            days: vec![31],
            line: 27,
            file: std::path::PathBuf::from("afkd.conf"),
        }];
        let rows = findings_rows(&errors, &warnings, "afkd.conf");
        assert_eq!(rows.len(), 3);
        // Source order by line: 11 (kind), 22 (plugin), 27 (monthly overshoot).
        assert!(
            rows[0].contains("afkd.conf:11") && rows[0].contains('✗'),
            "{rows:?}"
        );
        assert!(
            rows[1].contains("afkd.conf:22") && rows[1].contains('✗'),
            "{rows:?}"
        );
        assert!(
            rows[2].contains("afkd.conf:27") && rows[2].contains('⚠'),
            "{rows:?}"
        );
        // The `→` column is shared across the whole mixed set (errors + the warning),
        // measured in terminal columns — the bodies carry em dashes, so a byte offset
        // would disagree with what the terminal lays out.
        let arrows: Vec<usize> = rows.iter().map(|r| arrow_column(r)).collect();
        assert_eq!(arrows[0], arrows[1], "{rows:?}");
        assert_eq!(arrows[1], arrows[2], "{rows:?}");
        // The wording flows from the config core verbatim.
        assert!(rows[0].contains("Unknown worker kind `claud`"));
        assert!(rows[0].contains("→ Did you mean `claude`?"));
    }

    #[test]
    fn a_fix_less_finding_omits_the_arrow_column() {
        // A fault with no one-line fix (e.g. a bare `InvalidSetting`) renders with no
        // `→` column, while a fix-bearing sibling still shows its arrow.
        let rows = findings_rows(
            &[
                err_finding(
                    "afkd.conf",
                    ConfigError::InvalidSetting {
                        kind: "sandbox".into(),
                        key: "sandbox".into(),
                        line: 3,
                        problem: "bad".into(),
                    },
                ),
                err_finding(
                    "afkd.conf",
                    ConfigError::UnknownKind {
                        role: "trigger".into(),
                        kind: "intreval".into(),
                        line: 5,
                        suggestion: Some("interval".into()),
                    },
                ),
            ],
            &[],
            "afkd.conf",
        );
        assert!(!rows[0].contains('→'), "no fix ⇒ no arrow: {rows:?}");
        assert!(rows[1].contains("→ Did you mean `interval`?"), "{rows:?}");
    }

    /// The shared adversarial token both halves of the column-parity test below measure:
    /// the codebase's own realistic CJK case (a service or skill named `校閲`), **2**
    /// `char`s but **4** terminal columns — so a `char`-counting pad under-measures it by
    /// exactly 2 per occurrence.
    const WIDE: &str = "校閲";

    /// The display width of a row up to (but excluding) its `→` — the position of the
    /// shared detail column, read the way a terminal lays the row out. One helper for
    /// both cards, so neither half can drift onto its own notion of "column".
    fn arrow_column(row: &str) -> usize {
        let (head, _) = row.split_once('→').expect("each row carries a fix");
        head.width()
    }

    #[test]
    fn both_cards_align_their_arrow_in_terminal_columns() {
        // The findings card and the readiness card fold the *same* datum — an arbitrary,
        // possibly wide config name padded into a shared column — through the one padding
        // helper ([`pad_to`]). The property, asserted **within** each surface: a wide row
        // and an ASCII row in the same rendered set put `→` at the same display width.
        // (The two surfaces emit structurally different lines, so their arrow columns
        // cannot and should not coincide with each other — only with their own siblings.)
        //
        // The fixture is genuinely adversarial: `WIDE` is off by 2 columns per occurrence
        // under a `char` count, which is exactly the measurement the findings card used to
        // make in `card_widths`/`pad`.
        assert_eq!(WIDE.chars().count() + 2, WIDE.width(), "the token bites");

        // (a) The findings card, over a wide row and an ASCII row that both carry a `→`.
        // The wide row is wide *twice*: a CJK file name in the `loc` column and a CJK
        // kind name quoted into the body, plus the `(included by …)` trail a fault in
        // another file carries (which sits past the arrow and must not move it).
        let errors = vec![
            err_finding(
                &format!("{WIDE}.afkd"),
                ConfigError::UnknownKind {
                    role: "worker".into(),
                    kind: format!("{WIDE}-bot"),
                    line: 12,
                    suggestion: Some("claude".into()),
                },
            ),
            err_finding(
                "afkd.conf",
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: "web".into(),
                    line: 3,
                    suggestion: Some("webhook".into()),
                },
            ),
        ];
        let card = findings_rows(&errors, &[], "afkd.conf");
        assert!(
            card.iter().any(|r| r.contains(WIDE)),
            "the wide row really rendered: {card:?}"
        );
        let card_arrows: Vec<usize> = card.iter().map(|r| arrow_column(r)).collect();
        assert!(
            card_arrows.windows(2).all(|w| w[0] == w[1]),
            "one shared `→` column across the findings card's wide and ASCII rows: {card:?}"
        );

        // (b) The readiness card, over the same token as a probe target beside an ASCII
        // one. This half is green before *and* after: it pins that the fixed surface now
        // measures the way the already-correct one does, over the identical datum, rather
        // than against a second hand-written expected string.
        let readiness = readiness_rows(&[
            skill(WIDE, ProbeOutcome::NotReady, "resolves nowhere"),
            sandbox("repo-only", ProbeOutcome::Ready, "confinable on this host"),
        ]);
        let readiness_arrows: Vec<usize> = readiness.iter().map(|r| arrow_column(r)).collect();
        assert!(
            readiness_arrows.windows(2).all(|w| w[0] == w[1]),
            "one shared `→` column across the readiness card's rows: {readiness:?}"
        );
    }

    #[test]
    fn invalid_verdict_pluralises_and_flags_stopped_early() {
        // AC A: `N errors, M warnings`, singular/plural per count. A single error-bearing
        // file (`k_files == 1`) renders byte-for-byte as before — no "across" clause.
        assert_eq!(
            invalid_verdict("afkd.conf", 3, 2, false, 1),
            "✗ afkd.conf: invalid — 3 errors, 2 warnings"
        );
        assert_eq!(
            invalid_verdict("afkd.conf", 1, 1, false, 1),
            "✗ afkd.conf: invalid — 1 error, 1 warning"
        );
        // AC B: a stopped-early bail flags it and OMITS the warnings clause.
        assert_eq!(
            invalid_verdict("afkd.conf", 1, 0, true, 1),
            "✗ afkd.conf: invalid — 1 error (stopped early; fix and re-run)"
        );
    }

    #[test]
    fn invalid_verdict_names_the_include_and_spans_files() {
        // A single include-sourced error names the INCLUDE, not the root — the
        // subject is the include and there is one error-bearing file (no "across").
        assert_eq!(
            invalid_verdict("child.conf", 1, 0, false, 1),
            "✗ child.conf: invalid — 1 error, 0 warnings"
        );
        // `k > 1` (two broken includes, clean root) appends ` across K files`, naming the
        // first include as subject — the root is never falsely branded.
        assert_eq!(
            invalid_verdict("a.conf", 3, 0, false, 2),
            "✗ a.conf: invalid — 3 errors across 2 files, 0 warnings"
        );
    }

    /// One fixture per [`ConfigWarning`] variant, in declaration order, but `Lang`, which
    /// renders as its block rather than a row — the corpus the `✓`-path drift guard folds. A variant the card cannot render (or renders empty)
    /// makes `every_warning_variant_renders_on_the_valid_path` red: on the `✓` path the
    /// config is reported clean, so a swallowed nudge is silent.
    ///
    /// The data is the realistic shape, not `foo`/`bar`: a CJK service and skill (wide
    /// cells the shared `→` column must measure in terminal columns), a namespaced skill
    /// name, and one file per variant so the source sort has something to sort.
    fn one_warning_per_variant() -> Vec<ConfigWarning> {
        vec![
            ConfigWarning::UnknownModel {
                agent: "coder".to_string(),
                model: "opus-4-8".to_string(),
                line: 3,
                suggestion: Some("claude-opus-4-8".to_string()),
                file: std::path::PathBuf::from("model.afkd"),
            },
            ConfigWarning::MonthlyDayOvershoot {
                service: "媒体-billing".to_string(),
                days: vec![31],
                line: 4,
                file: std::path::PathBuf::from("monthly.afkd"),
            },
            ConfigWarning::MonthlyOrdinalOvershoot {
                service: "billing".to_string(),
                tokens: vec!["fifth-mon".to_string()],
                line: 5,
                file: std::path::PathBuf::from("monthly.afkd"),
            },
            ConfigWarning::AutoInstancesWithoutClaims {
                service: "媒体-sweep".to_string(),
                kind: "interval".to_string(),
                line: 6,
                file: std::path::PathBuf::from("pool.afkd"),
            },
            weak_id("hook.afkd", 7),
            ConfigWarning::KeySteal {
                key: "x".to_string(),
                loser: "service_stop".to_string(),
                winner: "service_run".to_string(),
                scope: "overview".to_string(),
                line: 8,
                file: std::path::PathBuf::from("keys.afkd"),
            },
            ConfigWarning::UnbundledSkill {
                agent: "編集者".to_string(),
                skill: "kanban/commenting".to_string(),
                line: 11,
                file: std::path::PathBuf::from("skill.afkd"),
            },
        ]
    }

    #[test]
    fn every_warning_variant_renders_on_the_valid_path() {
        // The drift guard: a warning variant that renders NOWHERE on the `✓ valid` path
        // is a silent swallow — the config is reported clean and the nudge is lost.
        // Feeding one fixture per variant through the real writer and counting the
        // emitted lines catches that the moment a variant stops being rendered.
        let warnings = one_warning_per_variant();
        let mut buf = NoColor::new(Vec::new());
        write_findings_card(&mut buf, &card_rows(&[], &warnings, "afkd.conf")).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            warnings.len(),
            "one `⚠` line per variant — an unrendered variant is a silent swallow: {text}"
        );
        for line in &lines {
            assert!(
                line.starts_with("  ⚠ "),
                "each notice carries the glyph: {line}"
            );
        }
        // Every fixture's own wording reaches the output verbatim (the card only
        // measures, pads and prefixes — it never re-phrases), body AND fix.
        for warning in &warnings {
            let body = warning.card_body();
            assert!(
                lines.iter().any(|l| l.contains(&body)),
                "variant body rendered nowhere: {body}"
            );
            let fix = warning.card_fix();
            assert!(
                fix.is_empty() || lines.iter().any(|l| l.contains(&format!("→ {fix}"))),
                "variant fix rendered nowhere: {fix}"
            );
        }
    }

    #[test]
    fn a_warnings_only_config_renders_the_same_aligned_card() {
        // AC: with zero errors the warnings render through the SAME card the `✗` path
        // renders — source-sorted by `file:line` and sharing one `→` column across the
        // whole set — not grouped by enum variant and unaligned as the retired per-kind
        // notices were. Driven over three different kinds, deliberately out of source
        // order in the input, one of them carrying a wide CJK name so the shared column
        // is measured in terminal columns rather than `char`s.
        let warnings = vec![
            ConfigWarning::KeySteal {
                key: "x".to_string(),
                loser: "service_stop".to_string(),
                winner: "service_run".to_string(),
                scope: "overview".to_string(),
                line: 7,
                file: std::path::PathBuf::from("afkd.conf"),
            },
            weak_id("afkd.conf", 1),
            ConfigWarning::MonthlyDayOvershoot {
                service: WIDE.to_string(),
                days: vec![31],
                line: 6,
                file: std::path::PathBuf::from("afkd.conf"),
            },
        ];
        let mut buf = NoColor::new(Vec::new());
        write_findings_card(&mut buf, &card_rows(&[], &warnings, "afkd.conf")).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        let rows: Vec<&str> = text.lines().collect();

        // Source order, not variant order: line 1 (webhook), 6 (monthly), 7 (keys).
        assert_eq!(rows.len(), 3, "{text}");
        assert!(rows[0].contains("afkd.conf:1"), "{text}");
        assert!(
            rows[1].contains("afkd.conf:6") && rows[1].contains(WIDE),
            "{text}"
        );
        assert!(rows[2].contains("afkd.conf:7"), "{text}");

        // One shared `→` column across the whole set, measured in display width.
        let arrows: Vec<usize> = rows.iter().map(|r| arrow_column(r)).collect();
        assert!(
            arrows.windows(2).all(|w| w[0] == w[1]),
            "one shared `→` column on the warnings-only path: {text}"
        );

        // And it is the *same* card: the plain sink's bytes are exactly what
        // `findings_rows` composes for the same input with no errors.
        assert_eq!(
            text.trim_end(),
            findings_rows(&[], &warnings, "afkd.conf").join("\n")
        );
    }

    /// A v2 fault as the collecting load produces it: its §18.1 block rendered over a wide,
    /// multi-line source (a CJK path, a unicode string, a hint), so a renderer that indents,
    /// wraps or measures it shows up.
    fn lang_finding() -> Finding {
        err_finding(
            "/home/ops/.config/afkd/tools/媒体.afkd",
            ConfigError::Lang {
                line: 4,
                message: "unknown name \"sya\"".into(),
                rendered: "tools/媒体.afkd:4:5: error: unknown name \"sya\"\n    sya(\"héllo wörld ✓ 日本\")\n    ^^^\n  hint: did you mean \"say\"? (tools/媒体.afkd:2)\n".into(),
                json: r#"{"file":"tools/媒体.afkd","line":4,"col":5,"end_line":4,"end_col":8,"severity":"error","message":"unknown name \"sya\"","source":"    sya(\"héllo wörld ✓ 日本\")","hints":["did you mean \"say\"? (tools/媒体.afkd:2)"],"notes":[]}"#.into(),
            },
        )
    }

    #[test]
    fn a_v2_block_renders_verbatim_and_widens_no_column() {
        // lang-v2 §18.1: a v2 fault's row is its rendered block, byte for byte, and the v1
        // rows beside it (a wiring fault, a warning) keep exactly the aligned columns they
        // have without it: its long location takes no part in the measurement.
        let v1_error = || {
            err_finding(
                "afkd.conf",
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: WIDE.into(),
                    line: 2,
                    suggestion: None,
                },
            )
        };
        let v1_errors = vec![v1_error()];
        let warnings = vec![weak_id("afkd.conf", 1)];
        let errors = vec![v1_error(), lang_finding()];
        let mut buf = NoColor::new(Vec::new());
        write_findings_card(&mut buf, &card_rows(&errors, &warnings, "afkd.conf")).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");

        let ConfigError::Lang { rendered, .. } = &lang_finding().error else {
            unreachable!("the fixture is a v2 fault")
        };
        assert!(
            text.contains(rendered.as_str()),
            "the block is verbatim: {text}"
        );
        let columned: Vec<&str> = text.lines().filter(|l| l.starts_with("  ")).collect();
        let without = findings_rows(&v1_errors, &warnings, "afkd.conf");
        assert_eq!(
            columned
                .iter()
                .filter(|l| l.starts_with("  ✗") || l.starts_with("  ⚠"))
                .copied()
                .collect::<Vec<_>>(),
            without,
            "the v1 rows are byte-identical with and without the v2 row: {text}"
        );
    }

    #[test]
    fn json_mode_writes_one_object_per_row() {
        // `--log-format json`: every row, v2 and v1 alike, is one parseable §18.1 object on a
        // line of its own, in the card's order, and nothing else is written.
        let errors = vec![
            lang_finding(),
            err_finding(
                "afkd.conf",
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: WIDE.into(),
                    line: 2,
                    suggestion: None,
                },
            ),
        ];
        let warnings = vec![weak_id("afkd.conf", 1)];
        let rows = card_rows(&errors, &warnings, "afkd.conf");
        let mut buf = NoColor::new(Vec::new());
        write_findings(&mut buf, &rows, true).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), rows.len(), "{text}");
        for (line, row) in lines.iter().zip(&rows) {
            assert_eq!(*line, row.json);
            let object: serde_json::Value = serde_json::from_str(line).expect("one JSON object");
            for field in [
                "file", "line", "col", "severity", "message", "source", "hints",
            ] {
                assert!(object.get(field).is_some(), "{field} missing: {line}");
            }
        }
        // And the text form of the same rows is untouched by the flag's existence.
        let mut plain = NoColor::new(Vec::new());
        write_findings(&mut plain, &rows, false).expect("write");
        let mut card = NoColor::new(Vec::new());
        write_findings_card(&mut card, &rows).expect("write");
        assert_eq!(plain.into_inner(), card.into_inner());
    }

    #[test]
    fn doctor_prints_a_v2_warning_as_its_block_or_its_json() {
        let rendered = "tools/媒体.afkd:1:1: warning: package 媒体 is never imported\npackage 媒体\n^^^^^^^^^^^\n";
        let json = r#"{"file":"tools/媒体.afkd","line":1,"severity":"warning"}"#;
        let warnings = vec![
            ConfigWarning::Lang {
                file: std::path::PathBuf::from("/cfg/tools/媒体.afkd"),
                line: 1,
                message: "package 媒体 is never imported".into(),
                rendered: rendered.into(),
                json: json.into(),
            },
            unknown_model("bot", "gpt-5"),
        ];
        assert_eq!(
            warning_lines(&warnings, false),
            vec![rendered.trim_end().to_string(), warnings[1].to_string()]
        );
        let lines = warning_lines(&warnings, true);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.contains(&json.to_string()), "{lines:?}");
    }

    #[test]
    fn findings_card_colours_only_the_glyph() {
        // AC C: a colour-capable sink wraps `✗`/`⚠` in SGR codes but leaves the aligned
        // tail plain; a `NoColor` sink drops the codes while keeping glyphs + alignment.
        let errors = vec![err_finding(
            "afkd.conf",
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "s".into(),
                line: 5,
                suggestion: None,
            },
        )];
        let warnings = vec![weak_id("afkd.conf", 7)];

        let mut ansi = Ansi::new(Vec::new());
        write_findings_card(&mut ansi, &card_rows(&errors, &warnings, "afkd.conf")).expect("write");
        let coloured = String::from_utf8(ansi.into_inner()).expect("utf-8");
        assert!(
            coloured.contains('\u{1b}'),
            "expected SGR codes: {coloured:?}"
        );
        // Red (31) wraps `✗`; yellow (33) wraps `⚠`.
        assert!(coloured.contains("\u{1b}[31m"), "{coloured:?}");
        assert!(coloured.contains("\u{1b}[33m"), "{coloured:?}");

        let mut plain = NoColor::new(Vec::new());
        write_findings_card(&mut plain, &card_rows(&errors, &warnings, "afkd.conf"))
            .expect("write");
        let plain = String::from_utf8(plain.into_inner()).expect("utf-8");
        assert!(
            !plain.contains('\u{1b}'),
            "no codes on a plain sink: {plain:?}"
        );
        assert!(
            plain.contains('✗') && plain.contains('⚠'),
            "glyphs kept: {plain:?}"
        );
        // The plain sink's rows match the pure `findings_rows` bytes exactly.
        let rows = findings_rows(&errors, &warnings, "afkd.conf").join("\n");
        assert_eq!(plain.trim_end(), rows);
    }

    #[test]
    fn severity_line_colours_each_glyph_by_severity() {
        // AC "✗ red, ⚠ yellow, ✓ green": the one palette, on the leading glyph of a
        // line. Proves the verdict-line and warnings-line colours (both route through
        // this seam). A `NoColor` sink strips to exactly `line + "\n"` — the plain lock.
        for (line, code) in [
            ("✗ afkd.conf: invalid — 1 error", "\u{1b}[31m"),
            (
                "  ⚠ afkd.conf:7  sandbox `loose` widens network to `host`",
                "\u{1b}[33m",
            ),
            ("✓ afkd.conf: valid", "\u{1b}[32m"),
        ] {
            let mut ansi = Ansi::new(Vec::new());
            write_severity_line(&mut ansi, line).expect("write");
            let coloured = String::from_utf8(ansi.into_inner()).expect("utf-8");
            assert!(coloured.contains(code), "expected {code:?} in {coloured:?}");

            let mut plain = NoColor::new(Vec::new());
            write_severity_line(&mut plain, line).expect("write");
            let plain = String::from_utf8(plain.into_inner()).expect("utf-8");
            assert_eq!(plain, format!("{line}\n"));
        }
    }

    #[test]
    fn warning_notices_colour_the_glyph() {
        // The warnings-only `✓` path colours each `⚠` yellow (33) and a `NoColor` sink
        // emits the plain block — the same degradation the mixed card makes, since it IS
        // the mixed card with an empty error slice.
        let warnings = vec![weak_id("afkd.conf", 7)];

        let mut ansi = Ansi::new(Vec::new());
        write_findings_card(&mut ansi, &card_rows(&[], &warnings, "afkd.conf")).expect("write");
        let coloured = String::from_utf8(ansi.into_inner()).expect("utf-8");
        assert!(coloured.contains("\u{1b}[33m"), "yellow ⚠: {coloured:?}");

        let mut plain = NoColor::new(Vec::new());
        write_findings_card(&mut plain, &card_rows(&[], &warnings, "afkd.conf")).expect("write");
        let plain = String::from_utf8(plain.into_inner()).expect("utf-8");
        let expected = findings_rows(&[], &warnings, "afkd.conf");
        assert_eq!(plain, format!("{}\n", expected.join("\n")));
    }

    #[test]
    fn readiness_report_colours_glyphs_by_severity() {
        // AC (doctor): the shared palette — a passing `✓ git` row is green (32), the
        // failing `✗ claude` row and the `✗ not ready` line red (31). The plain locks
        // (via `report_to_string`'s `NoColor` sink) already prove auto-strip.
        let report = ReadinessReport {
            findings: vec![
                finding("git", ProbeOutcome::Ready, "git 2.0.0"),
                finding("claude", ProbeOutcome::NotReady, "not on PATH"),
            ],
        };
        let mut ansi = Ansi::new(Vec::new());
        write_report(&mut ansi, &report).expect("write");
        let coloured = String::from_utf8(ansi.into_inner()).expect("utf-8");
        assert!(coloured.contains("\u{1b}[32m"), "green ✓: {coloured:?}");
        assert!(coloured.contains("\u{1b}[31m"), "red ✗: {coloured:?}");
    }

    #[test]
    fn a_row_from_an_included_file_trails_included_by_the_root() {
        // An error finding whose file differs from the root trails `(included by
        // <root>)`; a finding in the root itself carries no trail. The trail sits after
        // the `→ fix` column (or the body when there is no fix), so it never widens the
        // aligned columns.
        let errors = vec![
            err_finding(
                "child.conf",
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: "t".into(),
                    line: 1,
                    suggestion: None,
                },
            ),
            err_finding(
                "afkd.conf",
                ConfigError::UnknownKind {
                    role: "trigger".into(),
                    kind: "s".into(),
                    line: 2,
                    suggestion: None,
                },
            ),
        ];
        let rows = findings_rows(&errors, &[], "afkd.conf");
        // Sorted by file:line — `afkd.conf:2` sorts before `child.conf:1` (file first).
        assert!(rows[0].contains("afkd.conf:2"), "{rows:?}");
        assert!(
            !rows[0].contains("included by"),
            "a root finding has no trail: {rows:?}"
        );
        assert!(rows[1].contains("child.conf:1"), "{rows:?}");
        assert!(
            rows[1].ends_with("(included by afkd.conf)"),
            "the include row trails the root: {rows:?}"
        );
    }

    #[test]
    fn service_plan_line_uses_a_plain_hyphen() {
        // The per-service stdout line separates name from trigger with a plain hyphen,
        // not an em dash (the UI-string sweep).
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

    #[test]
    fn the_self_uninstall_lines_are_exact() {
        assert_eq!(
            self_uninstall_prompt("installed plugins", true),
            "Remove installed plugins? [Y/n] "
        );
        assert_eq!(
            self_uninstall_prompt("your configuration in /home/ゆき/.config/afkd", false),
            "Remove your configuration in /home/ゆき/.config/afkd? [y/N] "
        );
        assert_eq!(
            self_uninstall_usage_line(),
            "afkd: self-uninstall asks before it removes anything, and there is no terminal to \
             ask on: re-run with --yes (add --config to remove your configuration too)"
        );
        assert_eq!(
            self_uninstall_dry_run_line(&[true, true, true, true, true, true, false]),
            "dry run, nothing changed: this would remove 1, 2, 3, 4, 5, 6 and keep 7 (add \
             --config to remove your configuration too)"
        );
        assert_eq!(
            self_uninstall_dry_run_line(&[true, true]),
            "dry run, nothing changed: this would remove 1, 2"
        );
        assert_eq!(
            self_uninstall_dry_run_line(&[false]),
            "dry run, nothing changed: this would keep 1 (add --config to remove your \
             configuration too)"
        );
    }
}
