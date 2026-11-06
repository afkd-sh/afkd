//! Terminal rendering owned by the binary: usage text, the aligned findings card,
//! the pre-config load banner, the generic unexpected-error path, and the run-mode
//! lines. All styling lives here; `afkd-app` stays free of terminal concerns.

use afkd_app::afkd_lang::diag::{rendered_parts, Role};
use afkd_app::afkd_lang::{
    ConfigError, ConfigWarning, Finding, LabelKind, Severity, MAX_QUEUE_CAPACITY,
};
use afkd_app::{
    BootstrapError, CardLine, CardRow, DefaultConfigPathError, FmtFault, InstallReport,
    InstalledFile, LintFinding, PluginUpdate, PluginsReport, ProbeFinding, ProbeOutcome,
    ReadinessReport, Removal, RunsReport, ServiceDescription, StatusReport, Survey,
    UninstallReport, UnpackReport, UpdateOutcome, UpdateReport, ValidateCard, ValidationReport,
};
use termcolor::{
    BufferedStandardStream, Color, ColorChoice, ColorSpec, StandardStream, WriteColor,
};
use unicode_width::UnicodeWidthStr;

use std::fmt::{Display, Write as _};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// One-line description of what afkd does, shown under the title.
const TAGLINE: &str = "Turn tasks from a configurable source into AI-driven changes.";

/// Where to send users for more than the built-in help can say.
const DOCS_URL: &str = "https://afkd.sh";

/// Label-column width for the `COMMANDS`/`OPTIONS` rows: two clear of the longest label
/// (`queue [NAME] [CAPACITY]`, 23), so every description starts at one column.
const ITEM_WIDTH: usize = 25;

/// Label-column width for the (wider) `EXAMPLES` invocations.
const EXAMPLE_WIDTH: usize = 24;

/// Decides a stream's [`ColorChoice`] from whether that stream is a terminal: `termcolor`'s
/// `Auto` consults only `TERM`/`NO_COLOR`, so alone it would write escapes into a redirect.
fn color_choice(is_tty: bool) -> ColorChoice {
    if is_tty {
        ColorChoice::Auto
    } else {
        ColorChoice::Never
    }
}

/// Opens stdout as a color-aware sink, coloured only when stdout itself is a terminal.
fn stdout_stream() -> StandardStream {
    StandardStream::stdout(color_choice(io::stdout().is_terminal()))
}

/// Opens stderr as a color-aware sink, coloured only when stderr itself is a terminal.
fn stderr_stream() -> StandardStream {
    StandardStream::stderr(color_choice(io::stderr().is_terminal()))
}

/// [`stderr_stream`] behind a buffer, for a card of many rows: stderr is unbuffered, so
/// each row would otherwise cost its own writes. Flush it before anything goes to stdout,
/// so the two interleave as they would unbuffered.
fn stderr_buffered() -> BufferedStandardStream {
    BufferedStandardStream::stderr(color_choice(io::stderr().is_terminal()))
}

/// Prints the help screen to stdout.
pub(crate) fn help(version: &str) {
    let mut out = stdout_stream();
    let _ = write_usage(&mut out, version);
}

/// Renders the title, tagline and the `USAGE`/`COMMANDS`/`OPTIONS`/`EXAMPLES` sections.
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
        "  afkd FILE [ARGS...]      Run a script once, in the foreground (a file with a main proc)."
    )?;
    writeln!(
        out,
        "  afkd --install FILE      Copy FILE into the daemon's config, validate it and reload."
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

    // The bound is **interpolated**, never restated: the help screen and `docs/cli.md` both
    // read `RUNS_LIMIT`, so the documented default cannot drift from the code.
    let runs = format!(
        "List a daemon's runs, newest first (the newest {} per service).",
        afkd_app::RUNS_LIMIT
    );
    header(out, "COMMANDS")?;
    for (label, desc) in [
        (
            "validate [PATH]",
            "Check a config loads and constructs, then report (local, or the @host target).",
        ),
        (
            "doctor [PATH]",
            "Check a host can run its config, then report (local, or the @host target).",
        ),
        (
            "lint [PATH]",
            "Check a config loads, then hold its files to the style rules (local only).",
        ),
        (
            "status",
            "Report a daemon's liveness and per-service state (local, or the @host target).",
        ),
        ("runs [SERVICE]", &runs),
        (
            "top",
            "Attach the live dashboard to a running daemon (local, or the @host target).",
        ),
        (
            "unpack-skills",
            "Unpack the bundled skills into ~/.config/afkd/skills to inspect or modify them.",
        ),
        (
            "plugins",
            "List the plugins installed under ~/.config/afkd/plugins and what each provides.",
        ),
        // `SOURCE` and `NAME` are bare where required and bracketed where optional.
        (
            "install SOURCE",
            "Fetch a plugin by name, path, git URL or tarball URL, and place it.",
        ),
        (
            "update [NAME]",
            "Advance one installed plugin, or every one of them. Not afkd's own update.",
        ),
        (
            "uninstall NAME",
            "Remove an installed plugin: its directory under the plugins root.",
        ),
        (
            "self-uninstall",
            "Remove everything afkd left on this machine, asking per item; keeps your config.",
        ),
        (
            "trace [PATH]",
            "Render a past run's tree from its trace.jsonl (offline; no daemon).",
        ),
        (
            "fmt [PATH...]",
            "Format .afkd files in place (a directory recursively; - for stdin).",
        ),
        // `SERVICE` is bare: brackets mean optional in this file, and it is required.
        (
            "start SERVICE",
            "Re-arm a stopped service, and every live copy of it, on a running daemon.",
        ),
        (
            "stop SERVICE",
            "Park a service and its live copies, draining whatever they have in flight.",
        ),
        (
            "restart SERVICE",
            "Drain a service and its live copies and re-arm each, in one command.",
        ),
        (
            "run SERVICE",
            "Run an armed service now, once per live copy (the only way to run a manual trigger).",
        ),
        (
            "reload",
            "Re-read a daemon's config and apply it (local, or the @host target).",
        ),
        (
            "queue [NAME] [CAPACITY]",
            "Read or set a queue lane's capacity on a running daemon.",
        ),
    ] {
        row(out, label, desc, ITEM_WIDTH)?;
    }
    writeln!(out)?;

    header(out, "OPTIONS")?;
    for (label, desc) in [
        (
            "@host[:port]",
            "Name the daemon to aim at, anywhere in the arguments; the port defaults to 8788.",
        ),
        (
            "--log-format",
            "console (default) or json: afkd's own log records, or validate/doctor/lint diagnostics.",
        ),
        (
            "--install FILE",
            "Copy a .afkd file into the daemon's config, validate, reload and start its services.",
        ),
        // An OPTIONS row rather than a `stop --abandon SERVICE` command row, whose label
        // would overrun ITEM_WIDTH.
        (
            "--abandon",
            "With stop: abandon a service wedged in a stop, leaking its thread.",
        ),
        // An OPTIONS row for the same reason: `fmt [--check] [PATH...]` is 23 wide.
        (
            "--check",
            "With fmt: change nothing; list what would change and exit 1.",
        ),
        (
            "--yes, --config",
            "With self-uninstall: remove items 1-6 without asking; --config takes your config too.",
        ),
        (
            "--dry-run",
            "With self-uninstall: list what would be removed, and change nothing.",
        ),
        ("-h, --help", "Show this help."),
        ("-V, --version", "Print the version."),
    ] {
        row(out, label, desc, ITEM_WIDTH)?;
    }
    writeln!(out)?;

    header(out, "EXAMPLES")?;
    for (label, desc) in [
        (
            "afkd",
            "Supervise the services headlessly (a server / systemd unit).",
        ),
        ("afkd validate", "Check daemon.afkd is well-formed."),
        ("afkd doctor", "Check this host can run daemon.afkd."),
        ("afkd top", "Attach the dashboard to a running daemon."),
        (
            "afkd @10.0.0.4 top",
            "Attach to a remote daemon's TCP bind endpoint.",
        ),
        (
            "afkd @orion stop web",
            "Stop one service on another host's daemon.",
        ),
        (
            "afkd runs web",
            "List a service's recent runs, newest first.",
        ),
        (
            "afkd trace svc/260714-...",
            "Render a completed run's tree from its trace.jsonl.",
        ),
        (
            "afkd queue heavy 3",
            "Widen a lane to three, for as long as the daemon lives.",
        ),
        (
            "afkd install ./my-plugin",
            "Install a plugin from a checkout you already have.",
        ),
        (
            "afkd fmt --check .",
            "Fail CI if any .afkd file is not formatted.",
        ),
        ("afkd --help", "Show this help."),
        ("afkd --version", "Print the version."),
    ] {
        row(out, label, desc, EXAMPLE_WIDTH)?;
    }
    writeln!(out)?;

    writeln!(out, "See {DOCS_URL} for documentation.")
}

/// A bold section header on its own line.
fn header(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    bold(out, text)?;
    writeln!(out)
}

/// One two-column row: `label` padded to `width`, then `desc`, with a gutter of at least two
/// spaces so an over-wide label still separates from its description.
fn row(out: &mut dyn WriteColor, label: &str, desc: &str, width: usize) -> io::Result<()> {
    let gap = width.saturating_sub(label.len()).max(2);
    writeln!(out, "  {label}{blank:gap$}{desc}", blank = "")
}

fn bold(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    let mut spec = ColorSpec::new();
    spec.set_bold(true);
    out.set_color(&spec)?;
    write!(out, "{text}")?;
    out.reset()
}

/// Writes each line of a report `afkd-app` composed to stdout.
fn print_lines(lines: impl IntoIterator<Item = impl Display>) {
    for line in lines {
        println!("{line}");
    }
}

/// Renders a fault to stderr as `<who>: <message>`: a bare `afkd` for a refusal of the
/// invocation itself, `afkd <verb>` where the verb has to be named.
pub(crate) fn fault(who: &str, message: impl Display) {
    eprintln!("{who}: {message}");
}

/// Refuses unrecognized input to stderr, with the `→` line under it when there is one.
pub(crate) fn refusal(words: &[String], hint: Option<&str>) {
    for line in refusal_lines(words, hint) {
        eprintln!("{line}");
    }
}

/// The exact refusal lines: the body, then the `→` hint when there is one.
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

/// A failed script's reason, then where its scratch dir is kept, on stderr.
pub(crate) fn script_failed(reason: &str, kept: &Path) {
    eprintln!("afkd: {reason}");
    script_kept(kept);
}

/// An interrupted script's line, then where its scratch dir is kept, on stderr.
pub(crate) fn script_interrupted(kept: &Path) {
    eprintln!("afkd: interrupted");
    script_kept(kept);
}

/// Where a script that did not succeed left its scratch dir.
fn script_kept(kept: &Path) {
    eprintln!("afkd: the run's scratch dir is kept: {}", kept.display());
}

/// The run-mode refusal for a script, which runs only as `afkd PATH [ARGS...]`.
pub(crate) fn script_needs_bare(path: &str) {
    eprintln!("afkd: {path} is a script");
    eprintln!("  → run it as afkd {path} [ARGS...], with nothing before the path");
}

/// The run-mode refusal when no runnable service is configured.
pub(crate) fn no_service() {
    eprintln!("No runnable service is configured.");
}

/// Prints the `afkd unpack-skills` confirmation to stdout.
pub(crate) fn unpack_skills_success(report: &UnpackReport) {
    println!("{}", unpack_skills_success_line(report));
}

/// The plural suffix for a count: `""` for one, `"s"` otherwise.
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

/// Prints the `afkd plugins` listing, composed in `afkd-app`, to stdout.
pub(crate) fn plugins_report(report: &PluginsReport) {
    print_lines(&report.lines);
}

/// The `afkd install` usage line, for a missing source; the caller exits 2.
pub(crate) const INSTALL_USAGE: &str =
    "afkd: install needs a source: afkd install NAME|PATH|GIT_URL|TARBALL_URL";

/// The `afkd --install` usage line, for a missing file; the caller exits 2.
pub(crate) const INSTALL_FILE_USAGE: &str = "afkd: --install needs a file: afkd --install FILE";

/// Prints what `afkd --install` put in place: the config's warnings with it there on stderr,
/// then where it went on stdout.
pub(crate) fn file_installed(file: &str, installed: &InstalledFile) {
    config_warnings(&installed.warnings, false);
    println!("installed {file} as {}", installed.dest.display());
}

/// The `afkd uninstall` usage line, [`INSTALL_USAGE`]'s twin.
pub(crate) const UNINSTALL_USAGE: &str =
    "afkd: uninstall needs a plugin: afkd uninstall NAME (as `afkd plugins` names it)";

/// Prints the `afkd install` confirmation to stdout: what was placed, its version, and the
/// recorded source, echoed because a local path is canonicalised.
pub(crate) fn install_report(report: &InstallReport) {
    print_lines(install_report_lines(report));
}

/// The exact `afkd install` confirmation lines.
pub(crate) fn install_report_lines(report: &InstallReport) -> Vec<String> {
    let mut lines = vec![format!(
        "Installed {} {} ({}) from {}",
        report.name, report.version, report.shape, report.source
    )];
    // Installing a companion is the opt-in to running it, its settings read from
    // `plugins/<name>.afkd`, so that is the file this line points at.
    if report.shape == COMPANION_SHAPE {
        lines.push(format!(
            "  → the daemon runs it from its next start or reload, configured by plugins/{}.afkd",
            report.name
        ));
    }
    lines
}

/// The shape word [`install_report_lines`] keys its second line on: `PluginShape`'s
/// `Display`, carried across the crate boundary as a string.
const COMPANION_SHAPE: &str = "companion";

/// Prints the `afkd uninstall` confirmation to stdout, and any advisory to stderr.
pub(crate) fn uninstall_report(report: &UninstallReport) {
    println!("Uninstalled {}", report.name);
    plugin_verb_warnings(&report.warnings);
}

/// Prints an `afkd update` sweep: one line per plugin, then the summary. A refusal or fault
/// goes to stderr, so `afkd update > log` keeps the reasons visible; the summary always
/// prints on stdout, as the sweep's verdict.
pub(crate) fn update_report(report: &UpdateReport) {
    plugin_verb_warnings(&report.warnings);
    for entry in &report.plugins {
        let line = update_line(entry);
        match entry.outcome {
            UpdateOutcome::Advanced { .. } | UpdateOutcome::AlreadyCurrent { .. } => {
                println!("{line}");
            }
            UpdateOutcome::Refused { .. } | UpdateOutcome::Failed { .. } => eprintln!("{line}"),
        }
    }
    println!("{}", update_summary_line(report));
}

/// One plugin's line in an `afkd update` sweep. A refusal names every service holding one
/// of the plugin's kinds and every error its new version would raise in the config: an
/// operator who fixes only the first is still refused by the next.
pub(crate) fn update_line(entry: &PluginUpdate) -> String {
    let name = &entry.name;
    match &entry.outcome {
        UpdateOutcome::Advanced { from, to } => format!("{name}: {from} → {to}"),
        UpdateOutcome::AlreadyCurrent { version } => {
            format!("{name}: already current at {version}")
        }
        UpdateOutcome::Refused {
            version,
            holders,
            problems,
        } => format!(
            "afkd update: {name}: refused — {}, and {version} breaks the config: {}",
            holders.join("; "),
            problems.join("; ")
        ),
        UpdateOutcome::Failed { problem } => format!("afkd update: {name}: {problem}"),
    }
}

/// The sweep's trailing verdict, naming only the outcomes that happened.
pub(crate) fn update_summary_line(report: &UpdateReport) -> String {
    if report.plugins.is_empty() {
        return "afkd: no plugins installed".to_owned();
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

/// Renders a plugin verb's advisories to stderr. Never a failure on its own: the caller still
/// exits 0.
pub(crate) fn plugin_verb_warnings(warnings: &[String]) {
    for warning in warnings {
        fault("afkd", warning);
    }
}

/// Prints the `afkd self-uninstall` survey to stdout: one numbered row per item with its
/// size, the paths and refs under it, and what is kept or was skipped.
pub(crate) fn self_uninstall_list(survey: &Survey) {
    print_lines(self_uninstall_list_lines(survey));
}

/// The exact `afkd self-uninstall` survey lines.
pub(crate) fn self_uninstall_list_lines(survey: &Survey) -> Vec<String> {
    let mut lines = Vec::new();
    if survey.items.is_empty() {
        lines.push("nothing of afkd's is left on this machine".to_owned());
    } else {
        lines.push("afkd self-uninstall — what afkd left on this machine:".to_owned());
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

/// The question asked for one item on a terminal; the capital letter is the default.
pub(crate) fn self_uninstall_prompt(label: &str, default_yes: bool) -> String {
    let choices = if default_yes { "[Y/n]" } else { "[y/N]" };
    format!("Remove {label}? {choices} ")
}

/// The `--dry-run` verdict, on stdout after the list.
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
        let _ = write!(line, " remove {}", remove.join(", "));
    }
    if !keep.is_empty() {
        if !remove.is_empty() {
            line.push_str(" and");
        }
        let _ = write!(
            line,
            " keep {} (add --config to remove your configuration too)",
            keep.join(", ")
        );
    }
    line
}

/// Prints what removing one item did: each removal to stdout, each thing left behind and
/// each note to stderr.
pub(crate) fn self_uninstall_removal(removal: &Removal) {
    for removed in &removal.removed {
        println!("removed {removed}");
    }
    for skipped in &removal.skipped {
        eprintln!("skipped {skipped}");
    }
    for note in &removal.notes {
        fault("afkd", note);
    }
}

/// The off-a-terminal refusal without `--yes`; the caller exits 2.
pub(crate) const SELF_UNINSTALL_USAGE: &str =
    "afkd: self-uninstall asks before it removes anything, and there is no terminal to ask on: \
     re-run with --yes (add --config to remove your configuration too)";

/// The `afkd trace` usage line, for a missing run; the caller exits 2.
pub(crate) fn trace_usage() {
    eprintln!("afkd: trace needs a run: a trace.jsonl path, a run dir, or <service>/<run>");
}

/// The usage line for a control verb given no service; the caller exits 2.
pub(crate) fn control_usage(verb: afkd_app::ControlVerb) {
    eprintln!("{}", control_usage_line(verb));
}

/// The exact usage line for a control verb.
pub(crate) fn control_usage_line(verb: afkd_app::ControlVerb) -> String {
    let invocation = verb.invocation();
    format!(
        "afkd: {invocation} needs a service: afkd {invocation} SERVICE (as the daemon names it)"
    )
}

/// The usage line for an `afkd queue` capacity outside `0..=MAX_QUEUE_CAPACITY`. The daemon
/// would clamp it, so `afkd queue heavy 99` would quietly do 32, a number a script would go
/// on to trust.
pub(crate) fn queue_usage() {
    eprintln!("{}", queue_usage_line());
}

/// The exact `afkd queue` capacity refusal, its bound read from `MAX_QUEUE_CAPACITY`.
pub(crate) fn queue_usage_line() -> String {
    let max = MAX_QUEUE_CAPACITY;
    format!(
        "afkd: queue capacity must be a whole number from 0 to {max}: \
         afkd queue NAME [0-{max}]"
    )
}

/// Prints one path `afkd fmt` changed, or would change, alone on its line.
pub(crate) fn fmt_changed(path: &str) {
    println!("{path}");
}

/// Renders why `afkd fmt` left one file as it was, to stderr. The caller exits 1.
pub(crate) fn fmt_fault(path: &str, fault: &FmtFault) {
    let _ = write_fmt_fault(&mut stderr_stream(), path, fault);
}

/// Writes [`fmt_fault_lines`], each diagnostic styled by [`write_diagnostic`].
fn write_fmt_fault(out: &mut dyn WriteColor, path: &str, fault: &FmtFault) -> io::Result<()> {
    for text in fmt_fault_lines(path, fault) {
        write_diagnostic(out, &text)?;
    }
    Ok(())
}

/// The exact text [`fmt_fault`] writes: a syntax error's diagnostics, the rest past
/// [`MAX_ERRORS_PER_FILE`](afkd_app::MAX_ERRORS_PER_FILE) collapsed into one line, or one
/// `afkd fmt: <path>: <reason>` line for any other fault.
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

/// Prints the `afkd status` report, composed in `afkd-app`, to stdout.
pub(crate) fn status_report(report: &StatusReport) {
    print_lines(&report.lines);
}

/// Prints the `afkd runs` listing, composed in `afkd-app`, to stdout.
pub(crate) fn runs_report(report: &RunsReport) {
    print_lines(&report.lines);
}

/// One line per configured service, printed before headless supervision starts.
pub(crate) fn service_plan(services: &[ServiceDescription]) {
    for svc in services {
        println!("{}", service_plan_line(svc));
    }
}

/// The descriptive line for a single service: name, trigger kind, working location.
pub(crate) fn service_plan_line(svc: &ServiceDescription) -> String {
    format!(
        "{} - {} trigger, in {}",
        svc.name,
        svc.trigger_kind,
        svc.working_location.display()
    )
}

/// Renders the local `validate` report of the config at `path` through [`validate_card`].
pub(crate) fn validate_report(path: &str, report: &ValidationReport, json: bool) {
    validate_card(&afkd_app::validate_card(path, report), json);
}

/// Renders one composed findings card, the one renderer both transports end at, so a config's
/// faults cannot be worded twice. The findings go to stderr, the verdict to stdout; under
/// `json` each row is its JSON object instead.
pub(crate) fn validate_card(card: &ValidateCard, json: bool) {
    // Without errors the warnings are the same card minus the `✗` rows.
    let mut err = stderr_buffered();
    let _ = write_findings(&mut err, &card.rows, json);
    let _ = err.flush();
    if card.n_errors > 0 {
        // The verdict names the files the errors live in, never a clean root: an
        // include-only break must not brand the main config.
        let verdict = afkd_app::invalid_verdict(
            &card.subject,
            card.n_errors,
            card.n_warnings,
            card.stopped_early,
            card.k_files,
        );
        let _ = write_invalid_verdict(
            &mut stdout_stream(),
            &verdict,
            card.n_errors,
            card.n_warnings,
        );
        return;
    }

    let verdict = afkd_app::valid_verdict(&card.config_path);
    let mut out = stdout_stream();
    let _ = write_severity_line(&mut out, &verdict);
    // The closure the verdict covered, relative to the root config's directory.
    let root_dir = Path::new(&card.config_path).parent();
    let files: Vec<PathBuf> = card.files.iter().map(PathBuf::from).collect();
    for line in afkd_app::checked_files_lines(&files, card.stopped_early, root_dir) {
        let _ = writeln!(out, "{line}");
    }
}

/// The shared `location` / `body` column widths, in terminal columns: a quoted service name
/// or a CJK path may be wide, and a `char` count would ragged the `→` column.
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

/// The findings card as plain strings, the rows [`write_findings_card`] colours.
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

/// The row text after the glyph. The `(included by …)` trail comes last, so it never widens
/// the aligned columns.
fn row_tail(row: &CardRow, w1: usize, w2: usize) -> String {
    let loc = pad_to(&row.loc, w1);
    if row.fix.is_empty() {
        format!(" {loc}  {}{}", row.body, row.trail)
    } else {
        let body = pad_to(&row.body, w2);
        format!(" {loc}  {body}  → {}{}", row.fix, row.trail)
    }
}

/// The one severity palette shared across `validate` and `doctor`: `✗` red, `⚠` yellow,
/// `✓` green; any other char has no severity colour.
fn glyph_color(glyph: char) -> Option<Color> {
    match glyph {
        '✗' => Some(Color::Red),
        '⚠' => Some(Color::Yellow),
        '✓' => Some(Color::Green),
        _ => None,
    }
}

/// The colour of a severity, [`glyph_color`]'s twin: errors red, warnings yellow.
fn severity_color(severity: Severity) -> Color {
    match severity {
        Severity::Error => Color::Red,
        Severity::Warning => Color::Yellow,
    }
}

/// Writes one line, colouring only its leading severity glyph; a piped capture is exactly
/// `line + "\n"`.
fn write_severity_line(out: &mut dyn WriteColor, line: &str) -> io::Result<()> {
    write_glyph_coloured(out, line)?;
    writeln!(out)
}

/// Writes `text` with its first severity glyph coloured, and no newline.
fn write_glyph_coloured(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    if let Some((idx, glyph, color)) = text
        .char_indices()
        .find_map(|(i, c)| glyph_color(c).map(|color| (i, c, color)))
    {
        write!(out, "{}", &text[..idx])?;
        write_styled(
            out,
            &glyph.to_string(),
            ColorSpec::new().set_fg(Some(color)),
        )?;
        write!(out, "{}", &text[idx + glyph.len_utf8()..])
    } else {
        write!(out, "{text}")
    }
}

/// Writes `text` in `spec`, then resets.
fn write_styled(out: &mut dyn WriteColor, text: &str, spec: &ColorSpec) -> io::Result<()> {
    out.set_color(spec)?;
    write!(out, "{text}")?;
    out.reset()
}

/// Writes the invalid verdict: its glyph coloured, a nonzero error count in red and a
/// nonzero warning count in yellow. A plain sink gets `line + "\n"`, and a line whose counts
/// are not where [`afkd_app::invalid_verdict`] puts them is written as
/// [`write_severity_line`] writes it.
fn write_invalid_verdict(
    out: &mut dyn WriteColor,
    line: &str,
    n_errors: usize,
    n_warnings: usize,
) -> io::Result<()> {
    // The tail holds only counts and fixed words, so the last separator is the verdict's own
    // even when the subject contains it.
    const SEPARATOR: &str = ": invalid — ";
    let errors = format!("{n_errors} error{}", plural(n_errors));
    let Some(tail_at) = line
        .rfind(SEPARATOR)
        .map(|at| at + SEPARATOR.len())
        .filter(|&at| line[at..].starts_with(&errors))
    else {
        return write_severity_line(out, line);
    };
    let warnings = format!("{n_warnings} warning{}", plural(n_warnings));
    let rest = &line[tail_at + errors.len()..];
    let middle = rest
        .strip_suffix(&warnings)
        .filter(|middle| middle.ends_with(", "))
        .unwrap_or(rest);
    let count = |out: &mut dyn WriteColor, text: &str, n: usize, color: Color| {
        if n == 0 {
            write!(out, "{text}")
        } else {
            write_styled(out, text, ColorSpec::new().set_fg(Some(color)))
        }
    };
    write_glyph_coloured(out, &line[..tail_at])?;
    count(out, &errors, n_errors, Color::Red)?;
    write!(out, "{middle}")?;
    if middle.len() < rest.len() {
        count(out, &warnings, n_warnings, Color::Yellow)?;
    }
    writeln!(out)
}

/// Writes one diagnostic's text, each [`Role`] in its style: the location and the message
/// bold, `error:`/`warning:` and the carets bold in the severity's colour, `note:` bold blue
/// and `hint:` bold green, the rest plain. Any other text, and every text on a plain sink, is
/// written byte for byte.
fn write_diagnostic(out: &mut dyn WriteColor, text: &str) -> io::Result<()> {
    for part in rendered_parts(text) {
        let color = match part.role {
            Role::Plain => {
                write!(out, "{}", part.text)?;
                continue;
            }
            Role::Location | Role::Message => None,
            Role::Severity(severity) | Role::Carets(severity) => Some(severity_color(severity)),
            Role::Label(LabelKind::Note) => Some(Color::Blue),
            Role::Label(LabelKind::Hint) => Some(Color::Green),
        };
        write_styled(
            out,
            part.text,
            ColorSpec::new().set_bold(true).set_fg(color),
        )?;
    }
    Ok(())
}

/// Writes the findings card: a v1 row with only its glyph coloured, a §18.1 block through
/// [`write_diagnostic`]. A file's errors past
/// [`MAX_ERRORS_PER_FILE`](afkd_app::MAX_ERRORS_PER_FILE) collapse into one
/// `... and N more in <file>` line.
fn write_findings_card(out: &mut dyn WriteColor, rows: &[CardRow]) -> io::Result<()> {
    let lines = afkd_app::card_lines(rows);
    let (w1, w2) = card_widths(&lines);
    for line in lines {
        match line {
            CardLine::Row(row) if !row.block.is_empty() => write_diagnostic(out, &row.block)?,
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

/// The card's rows as the aligned card, or as one JSON object per line.
fn write_findings(out: &mut dyn WriteColor, rows: &[CardRow], json: bool) -> io::Result<()> {
    if !json {
        return write_findings_card(out, rows);
    }
    for row in rows {
        writeln!(out, "{}", row.json)?;
    }
    Ok(())
}

/// The wiring-seam warnings (an unrecognized `model`, an unbundled `skills` name) as plain
/// lines. Only those two: `load()` returns the config-layer ones, printed after it, and does
/// not produce these,
/// so without this the bare run would stay silent about a skill it is about to drop.
pub(crate) fn worker_warning_lines(warnings: &[ConfigWarning]) -> Vec<String> {
    warnings
        .iter()
        .filter(|w| {
            matches!(
                w,
                ConfigWarning::UnknownModel { .. } | ConfigWarning::UnbundledSkill { .. }
            )
        })
        .map(ToString::to_string)
        .collect()
}

/// Every validation warning as plain lines, for `doctor`, the one surface that prints the
/// config-layer warnings itself; under `json`, one JSON object each.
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
            ConfigWarning::Lang { rendered, .. } => rendered.trim_end().to_owned(),
            w => w.to_string(),
        })
        .collect()
}

/// Prints `doctor`'s [`warning_lines`] to stderr, a §18.1 one styled by [`write_diagnostic`]:
/// `doctor` and `lint` print a loaded config's warnings this way.
pub(crate) fn doctor_warnings(warnings: &[ConfigWarning], json: bool) {
    let lines = warning_lines(warnings, json);
    let _ = write_warning_lines(&mut stderr_stream(), &lines, json);
}

/// Prints `lint`'s findings to stderr, each as a §18.1 warning styled by [`write_diagnostic`]
/// or as its JSON object under `json`, then the verdict over `files` files to stdout.
pub(crate) fn lint_report(root: &str, findings: &[LintFinding], files: usize, json: bool) {
    let lines: Vec<&str> = findings
        .iter()
        .map(|finding| {
            if json {
                finding.json.as_str()
            } else {
                finding.rendered.trim_end()
            }
        })
        .collect();
    let mut err = stderr_buffered();
    let _ = write_warning_lines(&mut err, &lines, json);
    let _ = err.flush();
    let verdict = afkd_app::lint_verdict(root, findings.len(), files);
    let _ = write_severity_line(&mut stdout_stream(), &verdict);
}

/// Prints each config warning on its line to stderr, as its `Display` words it, a §18.1
/// headline styled by [`write_diagnostic`]; under `json`, plain.
pub(crate) fn config_warnings(warnings: &[ConfigWarning], json: bool) {
    let lines: Vec<String> = warnings.iter().map(ToString::to_string).collect();
    let _ = write_warning_lines(&mut stderr_stream(), &lines, json);
}

/// Prints one config warning's text on its line to stderr, styled as [`config_warnings`]
/// styles one: the [`afkd_app::WarningPrinter`] the binary hands afkd-app.
pub(crate) fn config_warning(text: &str) {
    let _ = write_warning_lines(&mut stderr_stream(), &[text], false);
}

/// Writes each line and a newline, through [`write_diagnostic`] unless `json`: a JSON object,
/// or a line beside them, never carries an escape.
fn write_warning_lines(
    out: &mut dyn WriteColor,
    lines: &[impl AsRef<str>],
    json: bool,
) -> io::Result<()> {
    for line in lines {
        if json {
            write!(out, "{}", line.as_ref())?;
        } else {
            write_diagnostic(out, line.as_ref())?;
        }
        writeln!(out)?;
    }
    Ok(())
}

/// Prints the `doctor` readiness report, for both verdicts: the check rows, then the
/// readiness line. An indeterminate probe adds a caveat there, so the operator knows part of
/// the gap is "investigate the probe", not "provision a tool".
pub(crate) fn report(report: &ReadinessReport) {
    let _ = write_report(&mut stdout_stream(), report);
}

/// Renders a readiness report to any color-aware sink: the rows, a blank line when there
/// were any, then the readiness line.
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

/// The aligned readiness rows, one `{glyph} {label}  [{target}  → ]{detail}` per finding.
/// An executable finding has no target, so its detail follows the label column directly.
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

/// `text` right-padded to `width` terminal columns: `{:<w$}` pads by `char` count and
/// under-pads a CJK skill or service name. The one padding helper for both cards, so they
/// measure alike. Never truncates.
fn pad_to(text: &str, width: usize) -> String {
    let mut padded = text.to_owned();
    padded.extend(std::iter::repeat_n(' ', width.saturating_sub(text.width())));
    padded
}

/// The readiness summary line: `✓ ready — N of M checks passed`, or `✗ not ready — K of M
/// checks passed (J failed: <names>)`, plus `; N could not be determined` when a probe was
/// indeterminate.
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
        let _ = write!(detail, "; {indeterminate} could not be determined");
    }
    format!("✗ not ready — {passed} of {total} checks passed ({detail})")
}

/// One failing check's identity: `sandbox/<policy>`, or the bare tool name.
fn finding_id(finding: &ProbeFinding) -> String {
    match &finding.target {
        Some(target) => format!("{}/{}", finding.label, target),
        None => finding.label.clone(),
    }
}

/// Renders an error escaping to the top: the config banner for the two pre-config faults
/// (HOME unset, bootstrap I/O), else the generic unexpected-error banner with its causes.
pub(crate) fn error(err: &anyhow::Error) {
    if let Some(path_err) = err.downcast_ref::<DefaultConfigPathError>() {
        // An app-owned type, but to the user a configuration-loading failure.
        config_message(path_err);
    } else if let Some(boot_err) = err.downcast_ref::<BootstrapError>() {
        config_message(boot_err);
    } else {
        // The cause chain is the only diagnostic available here.
        let mut out = stderr_stream();
        bold_red(&mut out, "An unexpected error occurred");
        let _ = writeln!(out);
        let _ = writeln!(out, "  Please report this if it persists.");
        for (depth, cause) in err.chain().enumerate() {
            let indent = "  ".repeat(depth + 1);
            let _ = writeln!(out, "{indent}{cause}");
        }
    }
}

/// Writes the bold-red "Could not load configuration:" banner with `err`'s message.
fn config_message(err: &dyn Display) {
    let mut out = stderr_stream();
    bold_red(&mut out, "Could not load configuration:");
    let _ = writeln!(out, " {err}");
}

/// Renders a single `ConfigError` from the run or doctor path on the findings card: the
/// fallback for the rare fault the strict load raises that the collecting pass recovered from.
pub(crate) fn config_fault(path: &Path, err: ConfigError, json: bool) {
    let finding = Finding {
        file: path.to_path_buf(),
        error: err,
    };
    // A fatal fault means the count is not exhaustive.
    let stopped_early = finding.error.is_fatal();
    let report = ValidationReport {
        errors: vec![finding],
        warnings: Vec::new(),
        stopped_early,
        // This fallback ran no collecting walk, so empty is the honest value.
        files: Vec::new(),
    };
    validate_report(&path.display().to_string(), &report, json);
}

/// Writes `text` in bold red (best effort), then reset.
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
    use afkd_app::{card_rows, checked_files_lines, invalid_verdict};
    use termcolor::{Ansi, NoColor};

    #[test]
    fn the_plugin_verb_lines_read_the_way_the_manual_prints_them() {
        // The three verbs' wording, pinned without capturing a process stream (the
        // `control_usage_line` idiom) — and against the *same* strings `docs/cli.md`'s
        // transcripts show, since a manual that quotes a line the binary no longer prints
        // is worse than one that quotes none.
        assert_eq!(
            INSTALL_USAGE,
            "afkd: install needs a source: afkd install NAME|PATH|GIT_URL|TARBALL_URL"
        );
        assert!(
            UNINSTALL_USAGE.starts_with("afkd: uninstall needs a plugin:"),
            "{}",
            UNINSTALL_USAGE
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
                    .to_owned()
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
                    .to_owned(),
                "  → the daemon runs it from its next start or reload, configured by \
                 plugins/web.afkd"
                    .to_owned(),
            ]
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
                        version: "0.4.0".into(),
                        holders: vec![
                            "trigger linear is held by service cards".into(),
                            "worker linear-bot is held by service cards (agent coder)".into(),
                        ],
                        problems: vec![
                            "daemon.afkd:7:3: error: unknown setting \"team\" for service(linear)"
                                .into(),
                            "ops/看板.afkd:3:15: error: unknown agent kind \"linear.linear-bot\""
                                .into(),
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
                // Every holder and every error is on the one line: an operator who fixes only
                // the first is still refused by the second.
                "afkd update: linear: refused — trigger linear is held by service cards; \
                 worker linear-bot is held by service cards (agent coder), and 0.4.0 breaks \
                 the config: daemon.afkd:7:3: error: unknown setting \"team\" for \
                 service(linear); ops/看板.afkd:3:15: error: unknown agent kind \
                 \"linear.linear-bot\""
                    .to_owned(),
                "notify: 1.2.0 → 1.3.0".to_owned(),
                "pager: already current at 0.9.1".to_owned(),
                "afkd update: リニア: GET https://example.com/x.tar.gz answered HTTP 502"
                    .to_owned(),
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
    fn error_routes_pre_config_faults_and_generic_faults_to_their_banners() {
        // `error` routes the two pre-config, app-owned faults ($HOME-unset,
        // bootstrap) to the "Could not load configuration:" banner and any other
        // error to the generic unexpected-error path. Config-core `ConfigError`s never
        // reach here — they render through the aligned findings card — so this
        // drives none. Both write to stderr; here we only drive each arm so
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
            source: io::Error::other("disk gone"),
        }
        .into();
        error(&boot_io);
        let generic = anyhow::anyhow!("a non-config failure").context("while doing a thing");
        error(&generic);
    }

    #[test]
    fn row_pads_to_its_column_and_never_glues() {
        // A label shorter than its column is padded out to `width`, so a section's
        // descriptions share one column; one as long as it, or longer, still keeps a
        // two-space gutter rather than gluing, as a bare `{label:<width$}` would.
        for (label, want) in [
            ("ab", "  ab      desc\n"),
            ("abcdefgh", "  abcdefgh  desc\n"),
            (
                "a-label-that-is-way-too-long",
                "  a-label-that-is-way-too-long  desc\n",
            ),
        ] {
            let mut buf = NoColor::new(Vec::new());
            row(&mut buf, label, "desc", 8).expect("write");
            assert_eq!(String::from_utf8(buf.into_inner()).expect("utf-8"), want);
        }
    }

    #[test]
    fn a_fmt_fault_is_its_diagnostics_or_one_verb_named_line() {
        // A syntax error prints the §18.1 diagnostics untouched — the renderer's shape is the
        // whole message — while an I/O fault or a printer bug names the verb and the path.
        let diagnostics = vec![
            "媒体/a.afkd:2:1: error: x\nA :: \n^\n".to_owned(),
            "媒体/a.afkd:3:1: error: y\nB\n^\n".to_owned(),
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
    fn a_hinted_refusal_prints_the_arrow_line_after_the_body() {
        // ADR-0074's shape, reused by the retired-`top`-positional refusal (ADR-0079): the
        // body names the offenders, the `→` line names what to type instead. The hint
        // carries the operator's own word, so it is worth typing.
        assert_eq!(
            refusal_lines(
                &["orion".to_owned()],
                Some("name the daemon with a target: afkd @orion top")
            ),
            vec![
                "afkd: refusing unrecognized input: orion".to_owned(),
                "  → name the daemon with a target: afkd @orion top".to_owned(),
            ]
        );
        // …and without a hint it is still ONE line: the arrow cannot leak into every
        // refusal. Multiple offenders share the single body line, space-joined.
        assert_eq!(
            refusal_lines(&["--bogus".to_owned(), "-z".to_owned()], None),
            vec!["afkd: refusing unrecognized input: --bogus -z".to_owned()]
        );
    }

    /// Renders a readiness report to a plain (color-stripped) in-memory buffer. The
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
            label: label.to_owned(),
            target: None,
            outcome,
            reason: reason.to_owned(),
        }
    }

    /// A sandbox finding, labelled `sandbox` and naming its policy as the target.
    fn sandbox(policy: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: "sandbox".to_owned(),
            target: Some(policy.to_owned()),
            outcome,
            reason: reason.to_owned(),
        }
    }

    /// A skill finding, labelled `skill` and naming the declared skill as the target
    /// (ADR-0017 §5) — the same label/target shape a sandbox finding carries.
    fn skill(name: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: "skill".to_owned(),
            target: Some(name.to_owned()),
            outcome,
            reason: reason.to_owned(),
        }
    }

    #[test]
    fn a_ready_report_reads_as_this() {
        // The whole plain block, byte for byte: every row's glyph at column 0, the readiness
        // line its sole summary (`doctor` reports host readiness only, so no `: valid`), and
        // an empty probe set — a config with no host need — vacuously ready. Two sandbox
        // targets of unequal width, one of them wide CJK (two chars, four columns), share the
        // `→` column with the skill row in terminal columns, while the executable row carries
        // no target column and reads its version flush after its label.
        let ready = ReadinessReport {
            findings: vec![
                sandbox(
                    "afkd_selfdev",
                    ProbeOutcome::Ready,
                    "confinable on this host",
                ),
                sandbox(
                    "媒体-ingest",
                    ProbeOutcome::Ready,
                    "confinable on this host",
                ),
                finding("claude", ProbeOutcome::Ready, "claude 2.1.4"),
                skill(
                    "kanban",
                    ProbeOutcome::Ready,
                    "provided by the bundled skills",
                ),
            ],
        };
        assert_eq!(
            report_to_string(&ReadinessReport { findings: vec![] }),
            "✓ ready — 0 of 0 checks passed\n"
        );
        assert_eq!(
            report_to_string(&ready),
            "\
✓ sandbox  afkd_selfdev  → confinable on this host
✓ sandbox  媒体-ingest   → confinable on this host
✓ claude   claude 2.1.4
✓ skill    kanban        → provided by the bundled skills

✓ ready — 4 of 4 checks passed
"
        );
    }

    #[test]
    fn a_not_ready_report_reads_as_this() {
        // A failing row flips its glyph and states its cause, and the readiness line names
        // each failing check in finding order — `sandbox/<policy>`, `skill/<name>`, the bare
        // tool — with the "could not be determined" caveat only when a probe was
        // indeterminate (ADR-0014 §12).
        let failing = vec![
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
        ];
        assert_eq!(
            report_to_string(&ReadinessReport {
                findings: failing.clone()
            }),
            "\
✓ true     true 8.32
✗ sandbox  afkd_selfdev  → no confinement backend on this host
✗ claude   `claude` was not found on PATH

✗ not ready — 1 of 3 checks passed (2 failed: sandbox/afkd_selfdev, claude)
"
        );
        let mut findings = failing;
        findings.push(finding(
            "git",
            ProbeOutcome::Indeterminate,
            "could not be run",
        ));
        findings.push(skill(
            "校閲/査読",
            ProbeOutcome::NotReady,
            "resolves nowhere",
        ));
        assert_eq!(
            report_to_string(&ReadinessReport { findings }),
            "\
✓ true     true 8.32
✗ sandbox  afkd_selfdev  → no confinement backend on this host
✗ claude   `claude` was not found on PATH
✗ git      could not be run
✗ skill    校閲/査読     → resolves nowhere

✗ not ready — 1 of 5 checks passed \
             (4 failed: sandbox/afkd_selfdev, claude, git, skill/校閲/査読; 1 could not be determined)
"
        );
    }

    /// The checked-file listing over `paths`, spelled as the renderer receives them,
    /// under `root_dir` (the root config's own directory, or none).
    fn checked_lines(paths: &[&str], stopped_early: bool, root_dir: Option<&str>) -> Vec<String> {
        let files: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        checked_files_lines(&files, stopped_early, root_dir.map(Path::new))
    }

    #[test]
    fn checked_files_lines_name_the_closure_once() {
        // The header names the root config's directory ONCE and every file under it renders
        // relative to it, keeping its own directories (a bare basename could not tell two
        // same-named fragments apart) — over a nested fragment and a unicode file name. A
        // file outside that directory keeps its absolute path; a root with no nameable
        // directory drops the `under <dir>` clause; a one-file closure would only repeat the
        // verdict's own path; and a stopped-early walk's partial list is not the closure, so
        // presenting it would be the false confidence the listing exists to remove.
        // `(paths, stopped_early, root_dir, the lines it renders)`.
        type Row<'a> = (&'a [&'a str], bool, Option<&'a str>, &'a [&'a str]);
        let root = Some("/home/u/.config/afkd");
        let rows: [Row<'_>; 7] = [
            (
                &[
                    "/home/u/.config/afkd/afkd.conf",
                    "/home/u/.config/afkd/services/team/selfdev.conf",
                    "/home/u/.config/afkd/services/媒体-ingest.conf",
                ],
                false,
                root,
                &[
                    "  Checked 3 files under /home/u/.config/afkd:",
                    "    afkd.conf",
                    "    services/team/selfdev.conf",
                    "    services/媒体-ingest.conf",
                ],
            ),
            (
                &["/home/u/.config/afkd/afkd.conf", "/etc/afkd/shared.conf"],
                false,
                root,
                &[
                    "  Checked 2 files under /home/u/.config/afkd:",
                    "    afkd.conf",
                    "    /etc/afkd/shared.conf",
                ],
            ),
            (
                &["a.conf", "conf/b.conf"],
                false,
                None,
                &["  Checked 2 files:", "    a.conf", "    conf/b.conf"],
            ),
            (
                &["a.conf", "conf/b.conf"],
                false,
                Some(""),
                &["  Checked 2 files:", "    a.conf", "    conf/b.conf"],
            ),
            (&["afkd.conf"], false, root, &[]),
            (&[], false, root, &[]),
            (&["main.conf", "a.conf"], true, Some("/home/u"), &[]),
        ];
        for (paths, stopped_early, root_dir, want) in rows {
            assert_eq!(
                checked_lines(paths, stopped_early, root_dir),
                want,
                "{paths:?} stopped_early={stopped_early} root_dir={root_dir:?}"
            );
        }
    }

    /// A `KeySteal` warning fixture: a config-layer warning that carries a fix.
    fn key_steal(file: &str, line: usize) -> ConfigWarning {
        ConfigWarning::KeySteal {
            key: "x".to_owned(),
            loser: "service_stop".to_owned(),
            winner: "service_run".to_owned(),
            scope: "overview".to_owned(),
            line,
            file: PathBuf::from(file),
        }
    }

    // --- the unified `validate` findings card (errors + warnings) --------------

    /// An error finding at `file:line` carrying `error`.
    fn err_finding(file: &str, error: ConfigError) -> Finding {
        Finding {
            file: PathBuf::from(file),
            error,
        }
    }

    #[test]
    fn findings_rows_measure_errors_and_warnings_together_and_sort_by_location() {
        // AC A/C: errors (`✗`) and warnings (`⚠`) merge into ONE aligned, source-sorted
        // block — the `→ fix` column is shared across the mixed set, and rows read in
        // `file:line` order (line 3 before 11 before 22 before 27), not "errors then
        // warnings". A fault with no one-line fix renders with no `→` at all.
        let errors = vec![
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
            file: PathBuf::from("afkd.conf"),
        }];
        let rows = findings_rows(&errors, &warnings, "afkd.conf");
        assert_eq!(rows.len(), 4);
        assert!(
            rows[0].contains("afkd.conf:3") && !rows[0].contains('→'),
            "no fix ⇒ no arrow: {rows:?}"
        );
        let rows = &rows[1..];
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
        // under a `char` count, which is exactly the measurement a `char`-counting
        // `card_widths`/`pad` would make.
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
    fn the_invalid_verdict_line() {
        // `N errors, M warnings`, singular/plural per count; a stopped-early bail flags it and
        // omits the warnings clause; the subject is the first error-bearing file — an
        // include, never a falsely branded root — and `k > 1` such files append
        // ` across K files`.
        for ((path, errors, warnings, stopped_early, files), want) in [
            (
                ("afkd.conf", 3, 2, false, 1),
                "✗ afkd.conf: invalid — 3 errors, 2 warnings",
            ),
            (
                ("afkd.conf", 1, 1, false, 1),
                "✗ afkd.conf: invalid — 1 error, 1 warning",
            ),
            (
                ("afkd.conf", 1, 0, true, 1),
                "✗ afkd.conf: invalid — 1 error (stopped early; fix and re-run)",
            ),
            (
                ("child.conf", 1, 0, false, 1),
                "✗ child.conf: invalid — 1 error, 0 warnings",
            ),
            (
                ("a.conf", 3, 0, false, 2),
                "✗ a.conf: invalid — 3 errors across 2 files, 0 warnings",
            ),
        ] {
            assert_eq!(
                invalid_verdict(path, errors, warnings, stopped_early, files),
                want
            );
        }
    }

    /// One fixture per [`ConfigWarning`] variant, in declaration order, but `Lang`, which
    /// renders as its block rather than a row — the corpus the `✓`-path drift guard folds. A
    /// variant the card cannot render (or renders empty) makes
    /// `every_warning_variant_renders_on_the_valid_path` red: on the `✓` path the config is
    /// reported clean, so a swallowed nudge is silent.
    ///
    /// The data is the realistic shape, not `foo`/`bar`: a CJK service and skill (wide
    /// cells the shared `→` column must measure in terminal columns), a namespaced skill
    /// name, and one file per variant so the source sort has something to sort.
    fn one_warning_per_variant() -> Vec<ConfigWarning> {
        vec![
            ConfigWarning::UnknownModel {
                agent: "coder".to_owned(),
                model: "opus-4-8".to_owned(),
                line: 3,
                suggestion: Some("claude-opus-4-8".to_owned()),
                file: PathBuf::from("model.afkd"),
            },
            ConfigWarning::MonthlyDayOvershoot {
                service: "媒体-billing".to_owned(),
                days: vec![31],
                line: 4,
                file: PathBuf::from("monthly.afkd"),
            },
            ConfigWarning::MonthlyOrdinalOvershoot {
                service: "billing".to_owned(),
                tokens: vec!["fifth-mon".to_owned()],
                line: 5,
                file: PathBuf::from("monthly.afkd"),
            },
            ConfigWarning::AutoInstancesWithoutClaims {
                service: "媒体-sweep".to_owned(),
                kind: "interval".to_owned(),
                line: 6,
                file: PathBuf::from("pool.afkd"),
            },
            ConfigWarning::KeySteal {
                key: "x".to_owned(),
                loser: "service_stop".to_owned(),
                winner: "service_run".to_owned(),
                scope: "overview".to_owned(),
                line: 8,
                file: PathBuf::from("keys.afkd"),
            },
            ConfigWarning::UnbundledSkill {
                agent: "編集者".to_owned(),
                skill: "kanban/commenting".to_owned(),
                line: 11,
                file: PathBuf::from("skill.afkd"),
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
        let warnings = vec![key_steal("afkd.conf", 1)];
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
        let warnings = vec![key_steal("afkd.conf", 1)];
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
        let warnings = vec![key_steal("afkd.conf", 7)];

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

    /// What `write` puts on a colour sink and on a plain one.
    fn on_sinks(write: impl Fn(&mut dyn WriteColor) -> io::Result<()>) -> (String, String) {
        let mut ansi = Ansi::new(Vec::new());
        write(&mut ansi).expect("write");
        let mut plain = NoColor::new(Vec::new());
        write(&mut plain).expect("write");
        (
            String::from_utf8(ansi.into_inner()).expect("utf-8"),
            String::from_utf8(plain.into_inner()).expect("utf-8"),
        )
    }

    /// An error with a note and a hint, as `Diagnostic::render` writes a type error a script
    /// makes.
    const ERROR_BLOCK: &str = "t.afkd:16:16: error: expected string, found int\n    io.println(f)\n               ^\n  note: parameter text of io.println takes a string\n  hint: interpolate it: \"#{f}\"\n";

    /// A warning over a CJK path and a tab-indented source line.
    const WARNING_BLOCK: &str = "services/媒体.afkd:3:2: warning: queue \"媒体\" is paused\n\t媒体 :: queue { capacity 0 }\n\t^^^^\n  hint: give it a capacity above 0\n";

    /// Every SGR sequence's parameters in `text`.
    fn sgr_params(text: &str) -> Vec<&str> {
        text.split('\u{1b}')
            .skip(1)
            .map(|seq| {
                let seq = seq.strip_prefix('[').expect("a CSI sequence");
                &seq[..seq.find('m').expect("an SGR sequence")]
            })
            .collect()
    }

    #[test]
    fn a_diagnostic_is_coloured_on_a_colour_sink() {
        // The location and message bold, `error:` and its carets bold red, `note:` bold blue
        // and `hint:` bold green; the source line, the label text and every separator plain.
        let (coloured, _) = on_sinks(|out| write_diagnostic(out, ERROR_BLOCK));
        assert_eq!(
            coloured,
            "\u{1b}[0m\u{1b}[1mt.afkd:16:16\u{1b}[0m: \u{1b}[0m\u{1b}[1m\u{1b}[31merror:\u{1b}[0m \
             \u{1b}[0m\u{1b}[1mexpected string, found int\u{1b}[0m\n    io.println(f)\n          \
             \x20    \u{1b}[0m\u{1b}[1m\u{1b}[31m^\u{1b}[0m\n  \u{1b}[0m\u{1b}[1m\u{1b}[34mnote:\
             \u{1b}[0m parameter text of io.println takes a string\n  \u{1b}[0m\u{1b}[1m\
             \u{1b}[32mhint:\u{1b}[0m interpolate it: \"#{f}\"\n"
        );
    }

    #[test]
    fn a_warning_is_coloured_yellow() {
        let (coloured, _) = on_sinks(|out| write_diagnostic(out, WARNING_BLOCK));
        assert_eq!(
            coloured,
            "\u{1b}[0m\u{1b}[1mservices/媒体.afkd:3:2\u{1b}[0m: \u{1b}[0m\u{1b}[1m\u{1b}[33mwarning:\
             \u{1b}[0m \u{1b}[0m\u{1b}[1mqueue \"媒体\" is paused\u{1b}[0m\n\t媒体 :: queue \
             { capacity 0 }\n\t\u{1b}[0m\u{1b}[1m\u{1b}[33m^^^^\u{1b}[0m\n  \u{1b}[0m\u{1b}[1m\
             \u{1b}[32mhint:\u{1b}[0m give it a capacity above 0\n"
        );
    }

    /// The verdict lines a card ends on, each with the bytes a colour sink gets.
    fn verdicts() -> Vec<(String, usize, usize, &'static str)> {
        vec![
            (
                invalid_verdict("t.afkd", 4, 1, false, 1),
                4,
                1,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afkd: invalid — \u{1b}[0m\u{1b}[31m4 errors\
                 \u{1b}[0m, \u{1b}[0m\u{1b}[33m1 warning\u{1b}[0m\n",
            ),
            (
                invalid_verdict("t.afkd", 1, 0, false, 1),
                1,
                0,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afkd: invalid — \u{1b}[0m\u{1b}[31m1 error\
                 \u{1b}[0m, 0 warnings\n",
            ),
            (
                invalid_verdict("t.afkd", 2, 3, false, 3),
                2,
                3,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afkd: invalid — \u{1b}[0m\u{1b}[31m2 errors\
                 \u{1b}[0m across 3 files, \u{1b}[0m\u{1b}[33m3 warnings\u{1b}[0m\n",
            ),
            (
                invalid_verdict("t.afkd", 2, 5, true, 1),
                2,
                5,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afkd: invalid — \u{1b}[0m\u{1b}[31m2 errors\
                 \u{1b}[0m (stopped early; fix and re-run)\n",
            ),
            // A subject holding the verdict's own words: only the tail's counts are coloured.
            (
                invalid_verdict("媒体: invalid — 9 errors, 9 warnings", 1, 0, false, 1),
                1,
                0,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m 媒体: invalid — 9 errors, 9 warnings: invalid — \
                 \u{1b}[0m\u{1b}[31m1 error\u{1b}[0m, 0 warnings\n",
            ),
        ]
    }

    #[test]
    fn the_verdict_counts_take_their_colour() {
        for (line, n_errors, n_warnings, want) in verdicts() {
            let (coloured, _) =
                on_sinks(|out| write_invalid_verdict(out, &line, n_errors, n_warnings));
            assert_eq!(coloured, want, "{line}");
        }
        // Counts the line does not hold are left to the glyph alone.
        let line = invalid_verdict("t.afkd", 3, 1, false, 1);
        let (coloured, _) = on_sinks(|out| write_invalid_verdict(out, &line, 4, 1));
        let (glyph_only, _) = on_sinks(|out| write_severity_line(out, &line));
        assert_eq!(coloured, glyph_only);
        // The valid verdict has no counts, and keeps its green glyph alone.
        let (coloured, _) = on_sinks(|out| write_severity_line(out, "✓ t.afkd: valid"));
        assert_eq!(coloured, "\u{1b}[0m\u{1b}[32m✓\u{1b}[0m t.afkd: valid\n");
    }

    /// Every block the colour tests write: the two above, the card's v2 fixture, a headline
    /// alone, and lines that are no diagnostic at all.
    fn blocks() -> Vec<String> {
        let ConfigError::Lang { rendered, .. } = lang_finding().error else {
            unreachable!("the fixture is a v2 fault")
        };
        vec![
            ERROR_BLOCK.to_owned(),
            WARNING_BLOCK.to_owned(),
            rendered,
            "x.afkd:7:1: warning: hello is a service and is skipped when the file runs as a \
             script"
                .to_owned(),
            afkd_app::more_errors_line("t.afkd", 3) + "\n",
            "afkd fmt: t.afkd: permission denied\n".to_owned(),
            "  ⚠ afkd.conf:7  sandbox `loose` widens network to `host`".to_owned(),
        ]
    }

    #[test]
    fn uncoloured_diagnostics_keep_their_bytes() {
        // A pipe, a redirect, `TERM=dumb` and `NO_COLOR` all write through a plain sink.
        for block in blocks() {
            let (_, plain) = on_sinks(|out| write_diagnostic(out, &block));
            assert_eq!(plain, block);
        }
        for (line, n_errors, n_warnings, _) in verdicts() {
            let (_, plain) =
                on_sinks(|out| write_invalid_verdict(out, &line, n_errors, n_warnings));
            assert_eq!(plain, format!("{line}\n"));
        }
        // The card, v1 and v2 rows together, is what it is with each block written verbatim.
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
        let rows = card_rows(&errors, &[key_steal("afkd.conf", 1)], "afkd.conf");
        let (_, plain) = on_sinks(|out| write_findings_card(out, &rows));
        let lines = afkd_app::card_lines(&rows);
        let (w1, w2) = card_widths(&lines);
        let verbatim: String = lines
            .into_iter()
            .map(|line| match line {
                CardLine::Row(row) if !row.block.is_empty() => row.block.clone(),
                CardLine::Row(row) => format!("  {}{}\n", row.glyph, row_tail(row, w1, w2)),
                CardLine::More { file, more } => afkd_app::more_errors_line(file, more) + "\n",
            })
            .collect();
        assert_eq!(plain, verbatim);
    }

    #[test]
    fn diagnostic_colours_are_the_sixteen_base_ones() {
        // Bold and the four base colours a theme maps to its own palette: no 256-colour, RGB
        // or bright sequence.
        let mut coloured: Vec<String> = blocks()
            .iter()
            .map(|block| on_sinks(|out| write_diagnostic(out, block)).0)
            .collect();
        coloured.extend(
            verdicts()
                .into_iter()
                .map(|(line, n_errors, n_warnings, _)| {
                    on_sinks(|out| write_invalid_verdict(out, &line, n_errors, n_warnings)).0
                }),
        );
        for text in &coloured {
            for params in sgr_params(text) {
                assert!(
                    ["0", "1", "31", "32", "33", "34"].contains(&params),
                    "{params:?} in {text:?}"
                );
            }
        }
        assert!(
            coloured.iter().any(|text| !sgr_params(text).is_empty()),
            "the fixtures are coloured"
        );
    }

    #[test]
    fn every_diagnostic_writer_colours_alike() {
        let (want, _) = on_sinks(|out| write_diagnostic(out, ERROR_BLOCK));
        let lang = |rendered: &str| ConfigError::Lang {
            line: 16,
            message: "expected string, found int".into(),
            rendered: rendered.to_owned(),
            json: "{}".into(),
        };

        // `validate`, a script that does not load, and the run's card.
        let rows = card_rows(&[err_finding("t.afkd", lang(ERROR_BLOCK))], &[], "t.afkd");
        let (card, _) = on_sinks(|out| write_findings_card(out, &rows));
        assert_eq!(card, want, "the card");

        // `afkd fmt` on a file that does not parse.
        let fault = FmtFault::Syntax(vec![ERROR_BLOCK.to_owned()]);
        let (fmt, _) = on_sinks(|out| write_fmt_fault(out, "t.afkd", &fault));
        assert_eq!(fmt, want, "afkd fmt");

        // `doctor`'s warning lines, a block trimmed of its last newline.
        let warning = ConfigWarning::Lang {
            file: PathBuf::from("services/媒体.afkd"),
            line: 3,
            message: "queue \"媒体\" is paused".into(),
            rendered: WARNING_BLOCK.to_owned(),
            json: "{}".into(),
        };
        let (want_warning, _) = on_sinks(|out| write_diagnostic(out, WARNING_BLOCK));
        let lines = warning_lines(std::slice::from_ref(&warning), false);
        let (doctor, _) = on_sinks(|out| write_warning_lines(out, &lines, false));
        assert_eq!(doctor, want_warning, "doctor");

        // A load's warnings and the daemon's after a reload, each its headline alone.
        let headline = warning.to_string();
        let (want_headline, _) = on_sinks(|out| write_diagnostic(out, &headline));
        assert!(
            want_headline.contains("\u{1b}[33mwarning:"),
            "{want_headline:?}"
        );
        let lines: Vec<String> = [warning].iter().map(ToString::to_string).collect();
        let (load, _) = on_sinks(|out| write_warning_lines(out, &lines, false));
        let (reload, _) = on_sinks(|out| write_warning_lines(out, &[headline.as_str()], false));
        assert_eq!(load, format!("{want_headline}\n"), "a load's warnings");
        assert_eq!(reload, load, "the daemon's warnings");

        // Under `--log-format json` nothing is coloured.
        let (json, _) = on_sinks(|out| write_warning_lines(out, &lines, true));
        assert_eq!(json, format!("{headline}\n"), "json");
    }
}
