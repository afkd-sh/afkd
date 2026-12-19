//! Terminal rendering owned by the binary: usage text, the aligned findings card,
//! the pre-config load banner, the generic unexpected-error path, and the run-mode
//! lines. All styling lives here; `afkd-app` stays free of terminal concerns.

use afkd_app::afkd_lang::diag::{rendered_parts, Role};
use afkd_app::afkd_lang::{
    ConfigError, Finding, LabelKind, Severity, TestOutcome, MAX_QUEUE_CAPACITY,
};
use afkd_app::{
    BootstrapError, Done, FmtFault, InstalledFile, LintFinding, ProbeFinding, ProbeOutcome,
    ReadinessReport, Removal, RunningCopy, ServiceDescription, Survey,
};
use afkd_client::stdout;
use afkd_plugin_host::install::{
    InstallReport, PluginUpdate, UninstallReport, UpdateOutcome, UpdateReport,
};
use afkd_plugin_host::plugins::PluginsReport;
use afkd_wire::card::{CardLine, CardRow, ValidateCard, ValidationReport};
use afkd_wire::paths::DefaultConfigPathError;
use afkd_wire::runs::RunsReport;
use afkd_wire::status::StatusReport;
use termcolor::{
    BufferedStandardStream, Color, ColorChoice, ColorSpec, StandardStream, WriteColor,
};
use unicode_width::UnicodeWidthStr;

use std::fmt::{Display, Write as _};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// One-line description of what afkd does, shown under the title.
const TAGLINE: &str = "Turn tasks from a configurable source into AI-driven changes.";

/// One-line description of the daemon, shown under afkd's title.
const DAEMON_TAGLINE: &str = "The afkd daemon: it supervises the services of a config, headless.";

/// Where to send users for more than the built-in help can say.
const DOCS_URL: &str = "https://afkd.sh";

/// Label-column width for the `COMMANDS`/`OPTIONS` rows: two clear of afk's longest label
/// (`queue [LANE] [CAPACITY]`, 23 columns), so every description of afk's screen starts at one
/// column. afkd's screen shares it, and its `jail-net NETWORK -- PROGRAM…` row (28 columns)
/// overruns the column: `row` keeps that label's two-space gutter, so its description starts
/// further right.
const ITEM_WIDTH: usize = 25;

/// Label-column width for the (wider) `EXAMPLES` invocations.
const EXAMPLE_WIDTH: usize = 24;

/// Label-column width for the `OPTIONS` rows of the `afk test` screen: its usage line's label,
/// `afk test [PATH] [NAME…]`, is 23 columns, with the two a row's gutter keeps.
const TEST_WIDTH: usize = 25;

/// Label-column width for the `FAKES` rows of the `afk test` screen: two clear of the longest,
/// `Err({ code, message, stdout, stderr })`, 38.
const FAKES_WIDTH: usize = 40;

/// The example the `FAKES` section of the `afk test` screen shows, the one reference §19.6 and
/// guide §13.4 show: an `upgrade` proc and its test, over the three fakes.
const FAKES_EXAMPLE: &str = r##"import "std:fs"
import "std:list"
import "std:net"
import "std:path"
import "std:str"
import "std:test"

upgrade :: proc() -> list[str] {
  mut upgraded: list[str] = []
  mut latest := ""
  if Ok(r) := net.http_get("https://releases.example.com/latest") {
    latest = r.body |> str.trim
  }
  if Ok(apps) := fs.glob("/apps/*") {
    for app in apps {
      file := path.join([app, "VERSION"])
      current := (fs.read_file(file) |> ok ?? "") |> str.trim
      if current != latest {
        name := path.base(app)
        $ systemctl restart app-#{name}
        _ = fs.write_file(file, "#{latest}\n")
        upgraded = upgraded |> list.concat([name])
      }
    }
  }
  upgraded
}

test "an app that is behind is restarted and its version rewritten" {
  test.fake_fs({ "/apps/api/VERSION": "1.2.0\n", "/apps/web/VERSION": "1.3.0\n" })
  test.fake_http("https://releases.example.com/*", Ok({ status: 200, body: "1.3.0" }))
  test.fake_sh("systemctl restart *", Ok(""))
  inspect(fs.glob("/apps/*") |> ok, want="[ \"/apps/api\", \"/apps/web\" ]")
  inspect(upgrade(), want="[ \"api\" ]")
}"##;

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

/// Writes to [`stdout_stream`] through `write` as [`stdout::line()`] writes a line: not at all
/// once a write to stdout has failed, and a fault handled the same way.
fn to_stdout(write: impl FnOnce(&mut StandardStream) -> io::Result<()>) {
    stdout::write_with(|| {
        let mut out = stdout_stream();
        write(&mut out)?;
        out.flush()
    });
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

/// Prints afk's help screen to stdout.
pub(crate) fn afk_help(version: &str) {
    to_stdout(|out| write_afk_usage(out, version));
}

/// Prints afkd's help screen to stdout.
pub(crate) fn afkd_help(version: &str) {
    to_stdout(|out| write_afkd_usage(out, version));
}

/// Renders afkd's title, tagline and its `USAGE`/`COMMANDS`/`OPTIONS` sections, the last line
/// pointing to afk's screen, which holds every command a person types.
fn write_afkd_usage(out: &mut dyn WriteColor, version: &str) -> io::Result<()> {
    bold(out, "afkd")?;
    writeln!(out, " {version}")?;
    writeln!(out, "{DAEMON_TAGLINE}")?;
    writeln!(out)?;

    header(out, "USAGE")?;
    row(
        out,
        "afkd [PATH]",
        "Supervise the services (headless; the server/daemon path).",
        ITEM_WIDTH,
    )?;
    writeln!(out)?;

    header(out, "COMMANDS")?;
    for (label, desc) in [
        (
            "tool-proxy SOCKET",
            "The bridge afkd starts for an agent's tools; not run by hand.",
        ),
        (
            "jail-net NETWORK -- PROGRAM…",
            "The launcher a jail starts through, behind its network walls; not run by hand.",
        ),
        (
            "jail-connect HOST PORT",
            "The bridge a confined ssh reaches a listed name through, as its ProxyCommand; not run by hand.",
        ),
        (
            "jail-eval SETUP…",
            "The process a jail's code runs in, which afkd starts; not run by hand.",
        ),
    ] {
        row(out, label, desc, ITEM_WIDTH)?;
    }
    writeln!(out)?;

    header(out, "OPTIONS")?;
    for (label, desc) in [
        (
            "--log-format",
            "console (default) or json: afkd's own log records, on stdout and in daemon.log.",
        ),
        ("-h, --help", "Show this help."),
        ("-V, --version", "Print the version."),
    ] {
        row(out, label, desc, ITEM_WIDTH)?;
    }
    writeln!(out)?;

    writeln!(out, "Every command a person types is afk's: afk --help.")
}

/// Renders afk's title, tagline and the `USAGE`/`COMMANDS`/`OPTIONS`/`EXAMPLES` sections.
fn write_afk_usage(out: &mut dyn WriteColor, version: &str) -> io::Result<()> {
    bold(out, "afk")?;
    writeln!(out, " {version}")?;
    writeln!(out, "{TAGLINE}")?;
    writeln!(out)?;

    header(out, "USAGE")?;
    for (label, desc) in [
        ("afk", "Print this help."),
        (
            "afk [-v] FILE [ARGS...]",
            "Run a script once, in the foreground (a file with a main proc).",
        ),
        (
            "afk --install FILE",
            "Copy FILE into the daemon's config, validate it and reload.",
        ),
        (
            "afk <command> [PATH]",
            "Run one of the COMMANDS below (not all take a PATH).",
        ),
        (
            "afk @host[:port] top",
            "Aim the dashboard at a daemon on another host.",
        ),
        (
            "afk stop SERVICE",
            "Send one control verb to a daemon, without the dashboard.",
        ),
    ] {
        row(out, label, desc, ITEM_WIDTH)?;
    }
    writeln!(out)?;

    // The bound is **interpolated**, never restated: the help screen and `docs/cli.md` both
    // read `RUNS_LIMIT`, so the documented default cannot drift from the code.
    let runs = format!(
        "List a daemon's runs, newest first (the newest {} per service).",
        afkd_wire::runs::RUNS_LIMIT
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
            "test [PATH] [NAME…]",
            "Run the tests of a config's packages, or those whose name holds a NAME (local only).",
        ),
        (
            "doc [PATH] PACKAGE [NAME]",
            "Show what a package declares, or one of its names in full (local only).",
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
            "Advance one installed plugin, or every one of them; afkd itself: self-update.",
        ),
        (
            "uninstall NAME",
            "Remove an installed plugin: its directory under the plugins root and its state directory.",
        ),
        (
            "self-uninstall",
            "Remove everything afkd left on this machine, asking per item; keeps your config.",
        ),
        (
            "self-update",
            "Replace this afk and the afkd beside it with the newest release of its channel, nightly or stable.",
        ),
        (
            "trace RUN",
            "Render a run's tree from its trace.jsonl, or a service's newest run (offline; no daemon).",
        ),
        (
            "fmt [PATH...]",
            "Format .afk files in place (a directory recursively; - for stdin).",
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
            "Run an armed service now, once per live copy (the only way to run a manual service).",
        ),
        (
            "reload",
            "Re-read a daemon's config and apply it (local, or the @host target).",
        ),
        (
            "queue [LANE] [CAPACITY]",
            "Read or set a queue lane's capacity on a running daemon.",
        ),
        (
            "cloud [join|leave]",
            "Join this machine to an organization on app.afkd.sh, leave it, or show which it is in.",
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
            "-v, --verbose",
            "Before a script's path: narrate every step on stderr, not only what went wrong.",
        ),
        (
            "--log-format",
            "console (default) or json: a script's narration, or validate/doctor/lint diagnostics.",
        ),
        (
            "--install FILE",
            "Copy a .afk file into the daemon's config, validate, reload and start its services.",
        ),
        // An OPTIONS row rather than a `stop --abandon SERVICE` command row: it is a flag of
        // `stop`, not a command word.
        (
            "--abandon",
            "With stop: abandon a service wedged in a stop, leaking its thread.",
        ),
        // An OPTIONS row for the same reason: it is a flag of `fmt`, not a command word.
        (
            "--check",
            "With fmt: change nothing; list what would change and exit 1.",
        ),
        (
            "--update",
            "With test: write each inspect's missing or changed want into its file.",
        ),
        (
            "--key KEY",
            "With cloud join: join with an organization's key, no browser.",
        ),
        (
            "--yes, --config",
            "With self-uninstall: remove every item but your config without asking; --config adds it.",
        ),
        (
            "--dry-run",
            "With self-uninstall: list what would be removed, and change nothing.",
        ),
        (
            "--nightly, --stable",
            "With self-update: move to that channel's newest release.",
        ),
        ("-h, --help", "Show this help."),
        ("-V, --version", "Print the version."),
    ] {
        row(out, label, desc, ITEM_WIDTH)?;
    }
    writeln!(out)?;

    header(out, "EXAMPLES")?;
    for (label, desc) in [
        // The one place this screen points to the daemon: bare `afkd` is the process that
        // supervises, not an `afk <verb>`, and a bare `afk` prints this help.
        (
            "afkd",
            "Supervise the services headlessly: the daemon (a server / systemd unit).",
        ),
        ("afk validate", "Check daemon.afk is well-formed."),
        ("afk doctor", "Check this host can run daemon.afk."),
        ("afk top", "Attach the dashboard to a running daemon."),
        (
            "afk @10.0.0.4 top",
            "Attach to a remote daemon's TCP bind endpoint.",
        ),
        (
            "afk @orion stop web",
            "Stop one service on another host's daemon.",
        ),
        (
            "afk runs web",
            "List a service's recent runs, newest first.",
        ),
        (
            "afk trace svc/260714-...",
            "Render a run's tree from its trace.jsonl.",
        ),
        (
            "afk queue heavy 3",
            "Widen a lane to three, for as long as the daemon lives.",
        ),
        (
            "afk install ./my-plugin",
            "Install a plugin from a checkout you already have.",
        ),
        (
            "afk fmt --check .",
            "Fail CI if any .afk file is not formatted.",
        ),
        ("afk --help", "Show this help."),
        ("afk --version", "Print the version."),
    ] {
        row(out, label, desc, EXAMPLE_WIDTH)?;
    }
    writeln!(out)?;

    writeln!(out, "See {DOCS_URL} for documentation.")
}

/// Prints the `afk test` screen to stdout.
pub(crate) fn test_help(version: &str) {
    to_stdout(|out| write_test_usage(out, version));
}

/// Renders the title and the `USAGE`/`OPTIONS`/`FAKES` sections of `afk test -h`: how to name
/// what runs, `--update`, and how a test fakes the commands it reaches (reference §19.6).
fn write_test_usage(out: &mut dyn WriteColor, version: &str) -> io::Result<()> {
    bold(out, "afk test")?;
    writeln!(out, " {version}")?;
    writeln!(
        out,
        "Run the tests of a config's packages: each `test \"name\" {{ … }}` block, each `_test.afk` file's"
    )?;
    writeln!(out, "tests and each `afk test` example in a description.")?;
    writeln!(out)?;

    header(out, "USAGE")?;
    // Written out, not a `row`: its label's `…` is three bytes and one column.
    writeln!(
        out,
        "  afk test [PATH] [NAME…]  Run every test of PATH's config, or those whose name holds a NAME (local only)."
    )?;
    writeln!(out)?;

    header(out, "OPTIONS")?;
    row(
        out,
        "--update",
        "Write each inspect's missing or changed want into its file.",
        TEST_WIDTH,
    )?;
    row(out, "-h, --help", "Show this screen.", TEST_WIDTH)?;
    writeln!(out)?;

    header(out, "FAKES")?;
    writeln!(
        out,
        "  A test that calls test.fake_sh, test.fake_http or test.fake_fs is a faked test: the sh, exec and"
    )?;
    writeln!(
        out,
        "  $ lines, the net.http_get, net.http_post and net.http_request calls and the fs calls it reaches,"
    )?;
    writeln!(
        out,
        "  in its body and in the procs it calls, run nothing and are answered by its fakes."
    )?;
    writeln!(out)?;
    writeln!(out, "    import \"std:test\"")?;
    writeln!(out)?;
    writeln!(out, "    test \"lists the commits\" {{")?;
    writeln!(
        out,
        "      test.fake_sh(\"git log *\", Ok(\"abc fix: a bug\\n\"))"
    )?;
    writeln!(
        out,
        "      test.fake_sh(\"git push *\", Err({{ code: 1, message: \"rejected\" }}))"
    )?;
    writeln!(
        out,
        "      test.fake_http(\"https://api.example.com/*\", Ok({{ status: 200, body: \"v2\" }}))"
    )?;
    writeln!(out, "      …")?;
    writeln!(out, "    }}")?;
    writeln!(out)?;
    for (label, desc) in [
        (
            "test.fake_sh(command, answer)",
            "Answer the commands that match command, from here on in the test.",
        ),
        (
            "*",
            "In a command, any text, / and spaces included; every other character is itself.",
        ),
        (
            "",
            "The whole command must match; the last fake set that matches answers.",
        ),
        (
            "",
            "No fake matching fails the test: no test.fake_sh answers <command>.",
        ),
        (
            "Ok(text)",
            "The command printed text, and exited 0.",
        ),
        (
            "Err({ code, message, stdout, stderr })",
            "The command failed: code is 1, message `exit status <code>` and the output \"\" unless given.",
        ),
        (
            "test.fake_http(url, answer)",
            "Answer the net.http_get, net.http_post and net.http_request calls whose url matches, whatever the method; * and the last fake set work as in a command.",
        ),
        (
            "",
            "No fake matching fails the test: no test.fake_http answers <url>.",
        ),
        (
            "Ok({ status, body, headers })",
            "The response: headers is { } unless given.",
        ),
        (
            "Err({ message })",
            "The call got no answer, and why.",
        ),
        (
            "test.fake_fs(files)",
            "Write files, a map of paths to text, into the test's own in-memory file system.",
        ),
        (
            "",
            "A fresh tree for each test, rooted at / (the current directory), with /home/test made.",
        ),
        (
            "",
            "Each file is written with its missing directories, in the byte-wise order of the paths.",
        ),
        (
            "",
            "It answers every fs call but fs.temp_dir and fs.lock, and path.abs and path.home (/home/test).",
        ),
        (
            "",
            "No disk is read or written; each write is stamped one second after the last, from 2000-01-01.",
        ),
    ] {
        row(out, label, desc, FAKES_WIDTH)?;
    }
    writeln!(out)?;
    writeln!(out, "  The three fakes together:")?;
    writeln!(out)?;
    for line in FAKES_EXAMPLE.lines() {
        if line.is_empty() {
            writeln!(out)?;
        } else {
            writeln!(out, "    {line}")?;
        }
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
/// spaces so an over-wide label still separates from its description. The label is measured in
/// display columns, not bytes, so a `…` (three bytes, one column) pads like any other character.
fn row(out: &mut dyn WriteColor, label: &str, desc: &str, width: usize) -> io::Result<()> {
    let gap = width.saturating_sub(label.width()).max(2);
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
        stdout::line(&line);
    }
}

/// Renders a fault to stderr as `<who>: <message>`: the printing binary, `afk` or `afkd`, for a
/// refusal of the invocation itself, `afk <verb>` where the verb has to be named.
pub(crate) fn fault(who: &str, message: impl Display) {
    eprintln!("{who}: {message}");
}

/// Refuses unrecognized input to stderr as `binary`, with the `→` line under it when there is
/// one.
pub(crate) fn refusal(binary: &str, words: &[String], hint: Option<&str>) {
    for line in refusal_lines(binary, words, hint) {
        eprintln!("{line}");
    }
}

/// The exact refusal lines: the body, which `binary` prints under its own name, then the `→`
/// hint when there is one.
pub(crate) fn refusal_lines(binary: &str, words: &[String], hint: Option<&str>) -> Vec<String> {
    let mut lines = vec![format!(
        "{binary}: refusing unrecognized input: {}",
        words.join(" ")
    )];
    if let Some(hint) = hint {
        lines.push(format!("  → {hint}"));
    }
    lines
}

/// A failed script's reason, then where its scratch dir is kept, on stderr.
pub(crate) fn script_failed(reason: &str, kept: &Path) {
    eprintln!("afk: {reason}");
    script_kept(kept);
}

/// An interrupted script's line, then where its scratch dir is kept, on stderr.
pub(crate) fn script_interrupted(kept: &Path) {
    eprintln!("afk: interrupted");
    script_kept(kept);
}

/// Where a script that did not succeed left its scratch dir.
fn script_kept(kept: &Path) {
    eprintln!("afk: the run's scratch dir is kept: {}", kept.display());
}

/// The run-mode refusal for a script, which runs only as `afk [-v] [--log-format json] PATH
/// [ARGS...]`: the daemon is never what runs it.
pub(crate) fn script_needs_bare(path: &str) {
    eprintln!("afkd: {path} is a script");
    eprintln!("  → {}", script_run_hint(path));
}

/// The hint for a script `path` that a binary refused to run: it runs from afk, with no other
/// word before the path.
pub(crate) fn script_run_hint(path: &str) -> String {
    format!(
        "run it as afk [-v] [--log-format json] {path} [ARGS...], with no other word before the path"
    )
}

/// The run-mode refusal when no runnable service is configured.
pub(crate) fn no_service() {
    eprintln!("No runnable service is configured.");
}

/// The plural suffix for a count: `""` for one, `"s"` otherwise.
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Prints the `afk plugins` listing, composed in `afkd-app`, to stdout.
pub(crate) fn plugins_report(report: &PluginsReport) {
    print_lines(&report.lines);
}

/// The `afk install` usage line, for a missing source; the caller exits 2.
pub(crate) const INSTALL_USAGE: &str =
    "afk: install needs a source: afk install NAME|PATH|GIT_URL|TARBALL_URL";

/// The `afk doc` usage line, for a missing package; the caller exits 2.
pub(crate) const DOC_USAGE: &str = "afk: doc needs a package: afk doc [PATH] PACKAGE [NAME]";

/// The `afk --install` usage line, for a missing file; the caller exits 2.
pub(crate) const INSTALL_FILE_USAGE: &str = "afk: --install needs a file: afk --install FILE";

/// Prints where `afk --install` put the file, on stdout.
pub(crate) fn file_installed(file: &str, installed: &InstalledFile) {
    stdout::line(format_args!(
        "installed {file} as {}",
        installed.dest.display()
    ));
}

/// The `afk uninstall` usage line, [`INSTALL_USAGE`]'s twin.
pub(crate) const UNINSTALL_USAGE: &str =
    "afk: uninstall needs a plugin: afk uninstall NAME (as `afk plugins` names it)";

/// Prints the `afk install` confirmation to stdout: what was placed, its version, and the
/// recorded source, echoed because a local path is canonicalised.
pub(crate) fn install_report(report: &InstallReport) {
    print_lines(install_report_lines(report));
}

/// The exact `afk install` confirmation lines.
pub(crate) fn install_report_lines(report: &InstallReport) -> Vec<String> {
    let mut lines = vec![format!(
        "Installed {} {} ({}) from {}",
        report.name, report.version, report.shape, report.source
    )];
    // Installing a companion is the opt-in to running it, its settings read from
    // `plugins/<name>.afk`, so that is the file this line points at.
    if report.shape == COMPANION_SHAPE {
        lines.push(format!(
            "  → the daemon runs it from its next start or reload, configured by plugins/{}.afk",
            report.name
        ));
    }
    lines
}

/// The shape word [`install_report_lines`] keys its second line on: `PluginShape`'s
/// `Display`, carried across the crate boundary as a string.
const COMPANION_SHAPE: &str = "companion";

/// Prints the `afk uninstall` confirmation to stdout, and any advisory to stderr.
pub(crate) fn uninstall_report(report: &UninstallReport) {
    stdout::line(format_args!("Uninstalled {}", report.name));
    plugin_verb_warnings(&report.warnings);
}

/// Prints an `afk update` sweep: one line per plugin, then the summary. A refusal or fault
/// goes to stderr, so `afk update > log` keeps the reasons visible; the summary always
/// prints on stdout, as the sweep's verdict.
pub(crate) fn update_report(report: &UpdateReport) {
    plugin_verb_warnings(&report.warnings);
    for entry in &report.plugins {
        let line = update_line(entry);
        match entry.outcome {
            UpdateOutcome::Advanced { .. }
            | UpdateOutcome::Restored { .. }
            | UpdateOutcome::AlreadyCurrent { .. } => {
                stdout::line(&line);
            }
            UpdateOutcome::Refused { .. } | UpdateOutcome::Failed { .. } => eprintln!("{line}"),
        }
    }
    stdout::line(update_summary_line(report));
}

/// One plugin's line in an `afk update` sweep. A refusal names every service holding one
/// of the plugin's kinds and every error its new version would raise in the config: an
/// operator who fixes only the first is still refused by the next.
pub(crate) fn update_line(entry: &PluginUpdate) -> String {
    let name = &entry.name;
    match &entry.outcome {
        UpdateOutcome::Advanced { from, to } => format!("{name}: {from} → {to}"),
        UpdateOutcome::Restored { to } => format!("{name}: did not load → {to}"),
        UpdateOutcome::AlreadyCurrent { version } => {
            format!("{name}: already current at {version}")
        }
        UpdateOutcome::Refused {
            version,
            holders,
            problems,
        } => format!(
            "afk update: {name}: refused — {}, and {version} breaks the config: {}",
            holders.join("; "),
            problems.join("; ")
        ),
        UpdateOutcome::Failed { problem } => format!("afk update: {name}: {problem}"),
    }
}

/// The sweep's trailing verdict, naming only the outcomes that happened.
pub(crate) fn update_summary_line(report: &UpdateReport) -> String {
    if report.plugins.is_empty() {
        return "afk: no plugins installed".to_owned();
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
        fault("afk", warning);
    }
}

/// Prints the `afk self-uninstall` survey to stdout: one numbered row per item with its
/// size, the paths and refs under it, and what is kept or was skipped.
pub(crate) fn self_uninstall_list(survey: &Survey) {
    print_lines(self_uninstall_list_lines(survey));
}

/// The exact `afk self-uninstall` survey lines.
pub(crate) fn self_uninstall_list_lines(survey: &Survey) -> Vec<String> {
    let mut lines = Vec::new();
    if survey.items.is_empty() {
        lines.push("nothing of afkd's is left on this machine".to_owned());
    } else {
        lines.push("afk self-uninstall — what afkd left on this machine:".to_owned());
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
    stdout::line(self_uninstall_dry_run_line(chosen));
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
        stdout::line(format_args!("removed {removed}"));
    }
    for skipped in &removal.skipped {
        eprintln!("skipped {skipped}");
    }
    for note in &removal.notes {
        fault("afk", note);
    }
}

/// The off-a-terminal refusal without `--yes`; the caller exits 2.
pub(crate) const SELF_UNINSTALL_USAGE: &str =
    "afk: self-uninstall asks before it removes anything, and there is no terminal to ask on: \
     re-run with --yes (add --config to remove your configuration too)";

/// The line before the release binary's download, on stderr beside the install progress.
pub(crate) fn self_update_downloading(url: &str) {
    eprintln!("Downloading {url}");
}

/// Prints how `afk self-update` ended, on stdout.
pub(crate) fn self_update_done(done: &Done) {
    stdout::line(self_update_done_line(done));
}

/// The exact line for how `afk self-update` ended: already the newest, or replaced.
pub(crate) fn self_update_done_line(done: &Done) -> String {
    match done {
        Done::Newest { channel, version } => {
            format!("afkd {version} is the newest {channel} release: nothing to update.")
        }
        Done::Updated {
            afk,
            afkd: daemon,
            channel,
            from,
            to,
            ..
        } => format!(
            "Updated {} and {}: {from} → {to} ({channel}).",
            afk.display(),
            daemon.display()
        ),
    }
}

/// Prints the restart of a daemon a process manager runs, on stdout.
pub(crate) fn self_update_restarting(pid: u32) {
    stdout::line(self_update_restarting_line(pid));
}

/// The exact line for a daemon asked to drain so its process manager starts the new binary.
pub(crate) fn self_update_restarting_line(pid: u32) -> String {
    format!(
        "Restarting the daemon (pid {pid}): it drains its runs, and its process manager starts \
         the new afkd."
    )
}

/// Renders a daemon that could not be asked to restart, to stderr. The binary was replaced,
/// so the caller still exits 0.
pub(crate) fn self_update_restart_failed(pid: u32, err: &io::Error) {
    fault(
        "afk",
        format_args!(
            "could not restart the daemon (pid {pid}): {err}; restart it yourself, e.g. \
             systemctl restart afkd"
        ),
    );
}

/// Prints a process left running the replaced binary, on stdout.
pub(crate) fn self_update_left_running(copy: &RunningCopy) {
    stdout::line(self_update_left_running_line(copy));
}

/// The exact line for a process nothing would start again, which runs the old binary until
/// it is restarted: its pid, the command it was started as, and which binary it ran, `afk`
/// or `afkd`, by the file name of its path.
pub(crate) fn self_update_left_running_line(copy: &RunningCopy) -> String {
    let name = copy
        .exe
        .file_name()
        .map_or_else(|| "afkd".into(), |name| name.to_string_lossy());
    let command = std::iter::once(&*name)
        .chain(copy.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "pid {} ({command}) runs the old {name} until it is restarted.",
        copy.pid
    )
}

/// The `afk trace` usage line, for a missing run; the caller exits 2.
pub(crate) fn trace_usage() {
    eprintln!(
        "afk: trace needs a run: a trace.jsonl path, a run dir, <service>/<run>, or a service"
    );
}

/// The usage line for `tool-proxy` given no socket, printed by the daemon; the caller exits 2.
pub(crate) fn tool_proxy_usage() {
    eprintln!("afkd: tool-proxy needs the socket of the tool server afkd opened for an agent");
}

/// The usage line for a control verb given no service; the caller exits 2.
pub(crate) fn control_usage(verb: afkd_wire::verb::ControlVerb) {
    eprintln!("{}", control_usage_line(verb));
}

/// The exact usage line for a control verb.
pub(crate) fn control_usage_line(verb: afkd_wire::verb::ControlVerb) -> String {
    let invocation = verb.invocation();
    format!("afk: {invocation} needs a service: afk {invocation} SERVICE (as the daemon names it)")
}

/// The usage line for an `afk queue` capacity outside `0..=MAX_QUEUE_CAPACITY`. The daemon
/// would clamp it, so `afk queue heavy 99` would quietly do 32, a number a script would go
/// on to trust.
pub(crate) fn queue_usage() {
    eprintln!("{}", queue_usage_line());
}

/// The exact `afk queue` capacity refusal, its bound read from `MAX_QUEUE_CAPACITY`.
pub(crate) fn queue_usage_line() -> String {
    let max = MAX_QUEUE_CAPACITY;
    format!(
        "afk: queue capacity must be a whole number from 0 to {max}: \
         afk queue LANE [0-{max}]"
    )
}

/// Prints one path `afk fmt` changed, or would change, alone on its line.
pub(crate) fn fmt_changed(path: &str) {
    stdout::line(path);
}

/// Renders why `afk fmt` left one file as it was, to stderr. The caller exits 1.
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
/// [`MAX_ERRORS_PER_FILE`](afkd_wire::card::MAX_ERRORS_PER_FILE) collapsed into one line, or one
/// `afk fmt: <path>: <reason>` line for any other fault.
pub(crate) fn fmt_fault_lines(path: &str, fault: &FmtFault) -> Vec<String> {
    match fault {
        FmtFault::Syntax(diagnostics) => {
            let mut lines: Vec<String> = diagnostics
                .iter()
                .take(afkd_wire::card::MAX_ERRORS_PER_FILE)
                .cloned()
                .collect();
            let more = diagnostics.len().saturating_sub(lines.len());
            if more > 0 {
                lines.push(afkd_wire::card::more_errors_line(path, more) + "\n");
            }
            lines
        }
        _ => vec![format!("afk fmt: {path}: {fault}\n")],
    }
}

/// Prints what `afk test` ran to stdout, a line a test and then the totals, and returns how
/// many tests failed.
pub(crate) fn test_report(tests: &[TestOutcome]) -> usize {
    for line in test_lines(tests) {
        stdout::line(line);
    }
    tests.iter().filter(|test| test.failure.is_some()).count()
}

/// The lines [`test_report`] prints: `ok   <package>  <name>` for a test that passed and
/// `FAIL <package>  <name>: <reason> (<file>:<line>)` for one that failed, with the package
/// column as wide as the widest package shown, each as its test's package directory names it;
/// a reason of several lines is printed as it is. Then `<n> passed, <m> failed`.
pub(crate) fn test_lines(tests: &[TestOutcome]) -> Vec<String> {
    let width = tests
        .iter()
        .map(|test| test.package.width())
        .max()
        .unwrap_or(0);
    let mut lines: Vec<String> = tests
        .iter()
        .map(|test| {
            let package = pad_to(&test.package, width);
            match &test.failure {
                None => format!("ok   {package}  {}", test.name),
                Some(failure) => format!(
                    "FAIL {package}  {}: {} ({}:{})",
                    test.name, failure.reason, failure.file, failure.line
                ),
            }
        })
        .collect();
    let failed = tests.iter().filter(|test| test.failure.is_some()).count();
    lines.push(format!("{} passed, {failed} failed", tests.len() - failed));
    lines
}

/// Prints a line for each file `afk test --update` wrote wants into.
pub(crate) fn wants_written(written: &[(PathBuf, usize)]) {
    for line in wants_lines(written) {
        stdout::line(line);
    }
}

/// The lines [`wants_written`] prints: `updated <file>: <n> want(s)`, a file each, in the order
/// of their first want.
pub(crate) fn wants_lines(written: &[(PathBuf, usize)]) -> Vec<String> {
    written
        .iter()
        .map(|(file, wants)| format!("updated {}: {wants} want(s)", file.display()))
        .collect()
}

/// Prints the `afk status` report, composed in `afkd-app`, to stdout.
pub(crate) fn status_report(report: &StatusReport) {
    print_lines(&report.lines);
}

/// Prints the `afk runs` listing, composed in `afkd-app`, to stdout.
pub(crate) fn runs_report(report: &RunsReport) {
    print_lines(&report.lines);
}

/// One line per configured service, printed before headless supervision starts. A line that
/// cannot be written is dropped, as the daemon's log records are.
pub(crate) fn service_plan(services: &[ServiceDescription]) {
    for svc in services {
        stdout::record(service_plan_line(svc));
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

/// The stream a findings card's verdict goes to, or none; its findings always go to stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VerdictTo {
    /// Stdout, apart from the findings: every card but a script's.
    Stdout,
    /// Stderr, after the findings: a script's, whose stdout is what the script prints.
    Stderr,
    /// Nowhere: the run under `--log-format json`, whose stdout holds JSON records alone.
    Omitted,
}

/// Renders the local `validate` report of the config at `path` through [`validate_card`].
pub(crate) fn validate_report(path: &str, report: &ValidationReport, json: bool, to: VerdictTo) {
    validate_card(&afkd_wire::card::validate_card(path, report), json, to);
}

/// Renders one composed findings card, the one renderer both transports end at, so a config's
/// faults cannot be worded twice. The findings go to stderr, the verdict where `to` says, or
/// none; under `json` each row is its JSON object instead.
pub(crate) fn validate_card(card: &ValidateCard, json: bool, to: VerdictTo) {
    let mut err = stderr_buffered();
    let _ = write_findings(&mut err, &card.rows, json);
    match to {
        VerdictTo::Stdout => {
            let _ = err.flush();
            to_stdout(|out| write_verdict(out, card));
        }
        VerdictTo::Stderr => {
            let _ = write_verdict(&mut err, card);
            let _ = err.flush();
        }
        VerdictTo::Omitted => {
            let _ = err.flush();
        }
    }
}

/// Writes a findings card's verdict: the invalid line when it holds an error, else the valid
/// line and the files it covered.
fn write_verdict(out: &mut dyn WriteColor, card: &ValidateCard) -> io::Result<()> {
    if card.n_errors > 0 {
        // The verdict names the files the errors live in, never a clean root: an
        // include-only break must not brand the main config.
        let verdict = afkd_wire::card::invalid_verdict(
            &card.subject,
            card.n_errors,
            card.stopped_early,
            card.k_files,
        );
        return write_invalid_verdict(out, &verdict, card.n_errors);
    }

    let verdict = afkd_wire::card::valid_verdict(&card.config_path);
    write_severity_line(out, &verdict)?;
    // The closure the verdict covered, relative to the root config's directory.
    let root_dir = Path::new(&card.config_path).parent();
    let files: Vec<PathBuf> = card.files.iter().map(PathBuf::from).collect();
    for line in afkd_wire::card::checked_files_lines(&files, card.stopped_early, root_dir) {
        writeln!(out, "{line}")?;
    }
    Ok(())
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
pub(crate) fn findings_rows(errors: &[Finding], root: &str) -> Vec<String> {
    let rows = afkd_wire::card::card_rows(errors, root);
    let lines = afkd_wire::card::card_lines(&rows);
    let (w1, w2) = card_widths(&lines);
    lines
        .into_iter()
        .map(|line| match line {
            CardLine::Row(r) => format!("  {}{}", r.glyph, row_tail(r, w1, w2)),
            CardLine::More { file, more } => afkd_wire::card::more_errors_line(file, more),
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

/// The one severity palette shared across `validate`, `doctor` and `lint`: `✗` red, `✓`
/// green; any other char has no severity colour.
fn glyph_color(glyph: char) -> Option<Color> {
    match glyph {
        '✗' => Some(Color::Red),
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

/// Writes the invalid verdict: its glyph coloured and its error count in red. A plain sink gets
/// `line + "\n"`, and a line whose count is not where [`afkd_wire::card::invalid_verdict`] puts it
/// is written as [`write_severity_line`] writes it.
fn write_invalid_verdict(out: &mut dyn WriteColor, line: &str, n_errors: usize) -> io::Result<()> {
    // The tail holds only the count and fixed words, so the last separator is the verdict's
    // own even when the subject contains it.
    const SEPARATOR: &str = ": invalid — ";
    let errors = format!("{n_errors} error{}", plural(n_errors));
    let Some(tail_at) = line
        .rfind(SEPARATOR)
        .map(|at| at + SEPARATOR.len())
        .filter(|&at| line[at..].starts_with(&errors))
    else {
        return write_severity_line(out, line);
    };
    write_glyph_coloured(out, &line[..tail_at])?;
    write_styled(out, &errors, ColorSpec::new().set_fg(Some(Color::Red)))?;
    writeln!(out, "{}", &line[tail_at + errors.len()..])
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
/// [`MAX_ERRORS_PER_FILE`](afkd_wire::card::MAX_ERRORS_PER_FILE) collapse into one
/// `... and N more in <file>` line.
fn write_findings_card(out: &mut dyn WriteColor, rows: &[CardRow]) -> io::Result<()> {
    let lines = afkd_wire::card::card_lines(rows);
    let (w1, w2) = card_widths(&lines);
    for line in lines {
        match line {
            CardLine::Row(row) if !row.block.is_empty() => write_diagnostic(out, &row.block)?,
            CardLine::Row(row) => {
                let line = format!("  {}{}", row.glyph, row_tail(row, w1, w2));
                write_severity_line(out, &line)?;
            }
            CardLine::More { file, more } => {
                writeln!(out, "{}", afkd_wire::card::more_errors_line(file, more))?;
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
    to_stdout(|out| write_severity_line(out, &verdict));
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
    to_stdout(|out| write_report(out, report));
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

/// One failing check's identity: `jail/<policy>`, or the bare tool name.
fn finding_id(finding: &ProbeFinding) -> String {
    match &finding.target {
        Some(target) => format!("{}/{}", finding.label, target),
        None => finding.label.clone(),
    }
}

/// Renders an error escaping to the top: the config banner for the two pre-config faults
/// (HOME unset, bootstrap I/O), else the generic unexpected-error banner with its causes, which
/// names `binary`, the one printing it.
pub(crate) fn error(binary: &str, err: &anyhow::Error) {
    if let Some(path_err) = err.downcast_ref::<DefaultConfigPathError>() {
        // An app-owned type, but to the user a configuration-loading failure.
        config_message(path_err);
    } else if let Some(boot_err) = err.downcast_ref::<BootstrapError>() {
        config_message(boot_err);
    } else {
        let mut out = stderr_stream();
        let _ = write_unexpected_error(&mut out, binary, err);
    }
}

/// Writes the generic unexpected-error banner: a bold-red headline naming `binary`, the report
/// request, then the cause chain, each cause indented one step deeper than the last. The cause
/// chain is the only diagnostic available at the top.
fn write_unexpected_error(
    out: &mut dyn WriteColor,
    binary: &str,
    err: &anyhow::Error,
) -> io::Result<()> {
    bold_red(out, &format!("An unexpected error occurred in {binary}"));
    writeln!(out)?;
    writeln!(out, "  Please report this if it persists.")?;
    for (depth, cause) in err.chain().enumerate() {
        let indent = "  ".repeat(depth + 1);
        writeln!(out, "{indent}{cause}")?;
    }
    Ok(())
}

/// Writes the bold-red "Could not load configuration:" banner with `err`'s message.
fn config_message(err: &dyn Display) {
    let mut out = stderr_stream();
    bold_red(&mut out, "Could not load configuration:");
    let _ = writeln!(out, " {err}");
}

/// Renders a single `ConfigError` from the run, script or doctor path on the findings card,
/// its verdict where `to` says: the fallback for the rare fault the strict load raises that the
/// collecting pass recovered from.
pub(crate) fn config_fault(path: &Path, err: ConfigError, json: bool, to: VerdictTo) {
    let finding = Finding {
        file: path.to_path_buf(),
        error: err,
    };
    // A fatal fault means the count is not exhaustive.
    let stopped_early = finding.error.is_fatal();
    let report = ValidationReport {
        errors: vec![finding],
        lints: Vec::new(),
        stopped_early,
        // This fallback ran no collecting walk, so empty is the honest value.
        files: Vec::new(),
    };
    validate_report(&path.display().to_string(), &report, json, to);
}

/// Writes `text` in bold red (best effort), then reset.
fn bold_red(out: &mut dyn WriteColor, text: &str) {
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
    use afkd_wire::card::{card_rows, checked_files_lines, invalid_verdict};
    use termcolor::{Ansi, NoColor};

    #[test]
    fn the_self_update_lines_read_the_way_the_manual_prints_them() {
        use afkd_app::{Channel, CopyKind};
        let cli_md = include_str!("../../../docs/cli.md");
        let updated = Done::Updated {
            afk: PathBuf::from("/home/you/.local/bin/afk"),
            afkd: PathBuf::from("/home/you/.local/bin/afkd"),
            channel: Channel::Stable,
            from: "0.2.600".to_owned(),
            to: "0.2.612".to_owned(),
            copies: Vec::new(),
        };
        let newest = Done::Newest {
            channel: Channel::Stable,
            version: "0.2.612".to_owned(),
        };
        let hand_run = RunningCopy {
            pid: 41207,
            exe: PathBuf::from("/home/you/.local/bin/afkd"),
            args: Vec::new(),
            kind: CopyKind::Other,
        };
        // The manual's transcripts quote each line whole.
        for line in [
            self_update_done_line(&updated),
            self_update_done_line(&newest),
            self_update_left_running_line(&hand_run),
            self_update_restarting_line(1312),
        ] {
            assert!(
                cli_md.lines().any(|quoted| quoted == line),
                "docs/cli.md quotes {line:?}"
            );
        }

        // A nightly names its commit, a path keeps its spaces and wide glyphs, and a copy is
        // named by the command it was started as.
        let nightly = Done::Updated {
            afk: PathBuf::from("/opt/my tools/夜間/afk"),
            afkd: PathBuf::from("/opt/my tools/夜間/afkd"),
            channel: Channel::Nightly,
            from: "0.2.597 (nightly 1c0ffee1c0ffee1c0ffee1c0ffee1c0ffee1c0ff)".to_owned(),
            to: "0.2.598 (nightly d6dc0f4e8a1b2c3d4e5f60718293a4b5c6d7e8f9)".to_owned(),
            copies: Vec::new(),
        };
        assert_eq!(
            self_update_done_line(&nightly),
            "Updated /opt/my tools/夜間/afk and /opt/my tools/夜間/afkd: 0.2.597 (nightly \
             1c0ffee1c0ffee1c0ffee1c0ffee1c0ffee1c0ff) → 0.2.598 (nightly \
             d6dc0f4e8a1b2c3d4e5f60718293a4b5c6d7e8f9) (nightly)."
        );
        let script = RunningCopy {
            pid: 7,
            exe: PathBuf::from("/opt/my tools/夜間/afkd"),
            args: vec![
                "--log-format".into(),
                "json".into(),
                "./ops/夜間 job.afk".into(),
            ],
            kind: CopyKind::Other,
        };
        assert_eq!(
            self_update_left_running_line(&script),
            "pid 7 (afkd --log-format json ./ops/夜間 job.afk) runs the old afkd until it is \
             restarted."
        );
        let top = RunningCopy {
            pid: 7,
            exe: PathBuf::from("/opt/my tools/夜間/afk"),
            args: vec!["top".into()],
            kind: CopyKind::Other,
        };
        assert_eq!(
            self_update_left_running_line(&top),
            "pid 7 (afk top) runs the old afk until it is restarted."
        );
    }

    #[test]
    fn the_plugin_verb_lines_read_the_way_the_manual_prints_them() {
        // The three verbs' wording, pinned without capturing a process stream (the
        // `control_usage_line` idiom) — and against the *same* strings `docs/cli.md`'s
        // transcripts show, since a manual that quotes a line the binary no longer prints
        // is worse than one that quotes none.
        assert_eq!(
            INSTALL_USAGE,
            "afk: install needs a source: afk install NAME|PATH|GIT_URL|TARBALL_URL"
        );
        assert!(
            UNINSTALL_USAGE.starts_with("afk: uninstall needs a plugin:"),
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
                 plugins/web.afk"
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
                            "daemon.afk:7:3: error: unknown setting \"team\" for service(linear)"
                                .into(),
                            "ops/看板.afk:3:15: error: unknown agent kind \"linear.linear-bot\""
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
                "afk update: linear: refused — trigger linear is held by service cards; \
                 worker linear-bot is held by service cards (agent coder), and 0.4.0 breaks \
                 the config: daemon.afk:7:3: error: unknown setting \"team\" for \
                 service(linear); ops/看板.afk:3:15: error: unknown agent kind \
                 \"linear.linear-bot\""
                    .to_owned(),
                "notify: 1.2.0 → 1.3.0".to_owned(),
                "pager: already current at 0.9.1".to_owned(),
                "afk update: リニア: GET https://example.com/x.tar.gz answered HTTP 502".to_owned(),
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
        assert_eq!(update_summary_line(&nothing), "afk: no plugins installed");

        // …and a clean one names only what happened.
        let clean = UpdateReport {
            plugins: sweep.plugins[1..3].to_vec(),
            warnings: Vec::new(),
        };
        assert_eq!(update_summary_line(&clean), "1 advanced, 1 already current");

        // A plugin whose manifest did not load says so where an advance names its old
        // version, and is counted as advanced.
        let restored = PluginUpdate {
            name: "@acme/linear".into(),
            outcome: UpdateOutcome::Restored { to: "0.4.0".into() },
        };
        assert_eq!(update_line(&restored), "@acme/linear: did not load → 0.4.0");
        let swept = UpdateReport {
            plugins: vec![restored, sweep.plugins[1].clone()],
            warnings: Vec::new(),
        };
        assert_eq!(update_summary_line(&swept), "2 advanced");
    }

    #[test]
    fn error_routes_pre_config_faults_and_generic_faults_to_their_banners() {
        // `error` routes the two pre-config, app-owned faults ($HOME-unset,
        // bootstrap) to the "Could not load configuration:" banner and any other
        // error to the generic unexpected-error path. Config-core `ConfigError`s never
        // reach here — they render through the aligned findings card — so this
        // drives none. Both write to stderr, so here we only drive each arm so no
        // renderer is dead; the generic banner's text is asserted through
        // `write_unexpected_error` in the next test.
        //
        // The app's `$HOME`-unset path fault routes to the config banner (its own
        // downcast arm, ADR-0020 §7); drive it so that arm is not dead.
        let home: anyhow::Error = DefaultConfigPathError::HomeUnset {
            family: afkd_wire::paths::Family::Config,
        }
        .into();
        error("afk", &home);
        // The app's bootstrap fault routes to the SAME config banner (its own
        // downcast arm, ADR-0020 §3); drive both variants so that arm is not dead.
        let boot_home: anyhow::Error = BootstrapError::HomeUnset.into();
        error("afkd", &boot_home);
        let boot_io: anyhow::Error = BootstrapError::Io {
            path: "/nope/.config/afkd".into(),
            source: io::Error::other("disk gone"),
        }
        .into();
        error("afk", &boot_io);
        let generic = anyhow::anyhow!("a non-config failure").context("while doing a thing");
        error("afk", &generic);
    }

    #[test]
    fn the_unexpected_error_banner_names_the_binary_that_prints_it() {
        let err = anyhow::anyhow!("disk gone")
            .context("while saving")
            .context("a non-config failure");
        for binary in ["afk", "afkd"] {
            let mut buf = NoColor::new(Vec::new());
            write_unexpected_error(&mut buf, binary, &err).expect("a Vec sink does not fail");
            let text = String::from_utf8(buf.into_inner()).expect("utf-8");
            assert_eq!(
                text,
                format!(
                    "An unexpected error occurred in {binary}\n  Please report this if it \
                     persists.\n  a non-config failure\n    while saving\n      disk gone\n"
                ),
            );
        }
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
    fn the_test_screen_shows_its_usage_update_and_the_fakes() {
        let mut buf = NoColor::new(Vec::new());
        write_test_usage(&mut buf, "1.2.3").expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        assert!(text.starts_with("afk test 1.2.3\n"), "{text}");
        for want in [
            "USAGE\n  afk test [PATH] [NAME…]  Run every test",
            "OPTIONS\n  --update",
            "FAKES\n",
            "import \"std:test\"",
            "test.fake_sh(command, answer)",
            "any text, / and spaces included",
            "The whole command must match; the last fake set that matches answers.",
            "no test.fake_sh answers <command>",
            "Ok(text)",
            "Err({ code, message, stdout, stderr })",
            "`exit status <code>`",
            "test.fake_http(\"https://api.example.com/*\", Ok({ status: 200, body: \"v2\" }))",
            "test.fake_http(url, answer)",
            "net.http_get, net.http_post and net.http_request calls whose url matches, whatever the method",
            "no test.fake_http answers <url>",
            "Ok({ status, body, headers })",
            "headers is { } unless given",
            "Err({ message })",
            "test.fake_fs(files)",
            "into the test's own in-memory file system",
            "rooted at / (the current directory), with /home/test made",
            "in the byte-wise order of the paths",
            "every fs call but fs.temp_dir and fs.lock, and path.abs and path.home (/home/test)",
            "stamped one second after the last, from 2000-01-01",
            "The three fakes together:",
            "    test.fake_fs({ \"/apps/api/VERSION\": \"1.2.0\\n\", \"/apps/web/VERSION\": \"1.3.0\\n\" })",
            "    inspect(upgrade(), want=\"[ \\\"api\\\" ]\")",
        ] {
            assert!(text.contains(want), "{want}\n{text}");
        }
        // Every line of the example is on the screen, indented four columns.
        for line in FAKES_EXAMPLE.lines().filter(|line| !line.is_empty()) {
            assert!(text.contains(&format!("\n    {line}\n")), "{line}\n{text}");
        }
        // The options' descriptions start where the usage line's does.
        let column = |line: &str, at: &str| line.find(at).map(|i| line[..i].chars().count());
        let usage = text
            .lines()
            .find(|l| l.contains("afk test [PATH]"))
            .unwrap();
        let update = text.lines().find(|l| l.contains("--update")).unwrap();
        assert_eq!(column(usage, "Run every"), column(update, "Write each"));
    }

    #[test]
    fn the_test_lines_pad_the_package_column_and_print_a_reason_as_written() {
        use afkd_app::afkd_lang::TestFailure;
        let ran = |package: &str, name: &str, failure: Option<(&str, &str, usize)>| TestOutcome {
            package: package.to_owned(),
            name: name.to_owned(),
            failure: failure.map(|(reason, file, line)| TestFailure {
                reason: reason.to_owned(),
                file: file.to_owned(),
                line,
            }),
        };
        let tests = [
            ran("main", "accepts 日本語 ✓", None),
            ran("共有", "x", None),
            ran(
                "shared",
                "rejects a full stop",
                Some(("no colon:\n  got \"fix. 日本\"", "commits_test.afk", 12)),
            ),
        ];
        assert_eq!(
            test_lines(&tests),
            [
                "ok   main    accepts 日本語 ✓",
                "ok   共有    x",
                "FAIL shared  rejects a full stop: no colon:\n  got \"fix. 日本\" (commits_test.afk:12)",
                "2 passed, 1 failed",
            ]
        );
        // Nothing selected is no failure, and says so.
        assert_eq!(test_lines(&[]), ["0 passed, 0 failed"]);
    }

    #[test]
    fn a_wants_line_names_its_file_and_how_many_wants_it_took() {
        let written = [
            (PathBuf::from("shared/commits.afk"), 1),
            (PathBuf::from("媒体/commits_test.afk"), 12),
        ];
        assert_eq!(
            wants_lines(&written),
            [
                "updated shared/commits.afk: 1 want(s)",
                "updated 媒体/commits_test.afk: 12 want(s)",
            ]
        );
        assert_eq!(wants_lines(&[]), Vec::<String>::new());
    }

    #[test]
    fn a_fmt_fault_is_its_diagnostics_or_one_verb_named_line() {
        // A syntax error prints the §18.1 diagnostics untouched — the renderer's shape is the
        // whole message — while an I/O fault or a printer bug names the verb and the path.
        let diagnostics = vec![
            "媒体/a.afk:2:1: error: x\nA :: \n^\n".to_owned(),
            "媒体/a.afk:3:1: error: y\nB\n^\n".to_owned(),
        ];
        assert_eq!(
            fmt_fault_lines("媒体/a.afk", &FmtFault::Syntax(diagnostics.clone())),
            diagnostics
        );
        assert_eq!(
            fmt_fault_lines(
                "missing.afk",
                &FmtFault::Io("No such file or directory (os error 2)".into())
            ),
            ["afk fmt: missing.afk: No such file or directory (os error 2)\n"]
        );
        assert_eq!(
            fmt_fault_lines("<stdin>", &FmtFault::Unsound("does not parse".into())),
            [
                "afk fmt: <stdin>: the formatted text does not parse (a printer bug); \
              nothing written\n"
            ]
        );
    }

    /// `n` syntax errors of one file, each a multi-line §18.1 block under a CJK path with
    /// wide glyphs ahead of its carets: what `afk fmt` and a v2 card row both print.
    fn many_syntax_errors(n: usize) -> Vec<String> {
        (1..=n)
            .map(|line| {
                format!(
                    "媒体/a.afk:{line}:9: error: unexpected character `'`\nNAME :: 'カンバン'\n        \
                     ^^^^^^^^^^\n  hint: strings are written in double quotes: \"カンバン\"\n"
                )
            })
            .collect()
    }

    /// The v2 findings `afk validate` reports for `diagnostics`, all of file `file`.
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
        let max = afkd_wire::card::MAX_ERRORS_PER_FILE;
        let many = many_syntax_errors(max + 3);
        let few: Vec<String> = many_syntax_errors(2)
            .iter()
            .map(|d| d.replace("媒体/a.afk", "b.afk"))
            .collect();
        let mut errors = lang_findings("媒体/a.afk", &many);
        errors.extend(lang_findings("b.afk", &few));
        let rows = card_rows(&errors, "b.afk");

        let mut buf = NoColor::new(Vec::new());
        write_findings(&mut buf, &rows, false).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");
        let expected = few.concat() + &many[..max].concat() + "... and 3 more in 媒体/a.afk\n";
        assert_eq!(text, expected);

        let mut buf = NoColor::new(Vec::new());
        write_findings(&mut buf, &rows, true).expect("write");
        let json = String::from_utf8(buf.into_inner()).expect("utf-8");
        assert_eq!(json.lines().count(), max + 5, "{json}");
    }

    #[test]
    fn the_card_and_fmt_collapse_one_file_alike() {
        // Parity: one file's syntax errors past the cap print the same bytes on the
        // `validate` card and from `afk fmt`, overflow line included, so the two surfaces
        // cannot drift on how they cap.
        let diagnostics = many_syntax_errors(afkd_wire::card::MAX_ERRORS_PER_FILE + 7);
        let rows = card_rows(&lang_findings("媒体/a.afk", &diagnostics), "媒体/a.afk");
        let mut buf = NoColor::new(Vec::new());
        write_findings_card(&mut buf, &rows).expect("write");
        let card = String::from_utf8(buf.into_inner()).expect("utf-8");
        let fmt = fmt_fault_lines("媒体/a.afk", &FmtFault::Syntax(diagnostics)).concat();
        assert_eq!(card, fmt);
        assert!(card.ends_with("... and 7 more in 媒体/a.afk\n"), "{card}");
    }

    #[test]
    fn a_hinted_refusal_prints_the_arrow_line_after_the_body() {
        // ADR-0074's shape, reused by the retired-`top`-positional refusal (ADR-0079): the
        // body names the offenders, the `→` line names what to type instead. The hint
        // carries the operator's own word, so it is worth typing.
        assert_eq!(
            refusal_lines(
                "afk",
                &["orion".to_owned()],
                Some("name the daemon with a target: afk @orion top")
            ),
            vec![
                "afk: refusing unrecognized input: orion".to_owned(),
                "  → name the daemon with a target: afk @orion top".to_owned(),
            ]
        );
        // …and without a hint it is still ONE line: the arrow cannot leak into every
        // refusal. Multiple offenders share the single body line, space-joined.
        assert_eq!(
            refusal_lines("afk", &["--bogus".to_owned(), "-z".to_owned()], None),
            vec!["afk: refusing unrecognized input: --bogus -z".to_owned()]
        );
        // The binary that prints the refusal names itself: the daemon's carries its own name.
        assert_eq!(
            refusal_lines("afkd", &["validate".to_owned()], Some("afk validate")),
            vec![
                "afkd: refusing unrecognized input: validate".to_owned(),
                "  → afk validate".to_owned(),
            ]
        );
    }

    /// A help screen as plain text, its `write` given a colour-free sink.
    fn screen(write: fn(&mut dyn WriteColor, &str) -> io::Result<()>) -> String {
        let mut buf = NoColor::new(Vec::new());
        write(&mut buf, "1.2.3").expect("write");
        String::from_utf8(buf.into_inner()).expect("utf-8")
    }

    /// The labels of `section`'s rows: the first column of each indented line up to the blank
    /// one that ends the section.
    fn labels(text: &str, section: &str) -> Vec<String> {
        text.lines()
            .skip_while(|line| *line != section)
            .skip(1)
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.strip_prefix("  "))
            .map(|row| row.split("  ").next().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn afks_screen_has_no_daemon_row_but_the_one_example() {
        let text = screen(write_afk_usage);
        assert!(text.starts_with("afk 1.2.3\n"), "{text}");
        assert!(
            !text.contains("afkd [PATH]"),
            "the daemon's usage row is afkd's: {text}"
        );
        assert!(text.contains("\n  afk  "), "bare afk prints this help");
        let commands = labels(&text, "COMMANDS");
        for helper in ["tool-proxy", "jail-net", "jail-connect", "jail-eval"] {
            assert!(
                !commands.iter().any(|label| label.starts_with(helper)),
                "{helper} is the daemon's: {commands:?}"
            );
        }
        assert!(
            commands.contains(&"validate [PATH]".to_owned()),
            "{commands:?}"
        );
        // The bare daemon is the one row that names `afkd`, under its own label.
        assert_eq!(
            labels(&text, "EXAMPLES")
                .iter()
                .filter(|label| label.starts_with("afkd"))
                .collect::<Vec<_>>(),
            ["afkd"]
        );
        assert!(
            text.contains(
                "Supervise the services headlessly: the daemon (a server / systemd unit)."
            ),
            "{text}"
        );
        for row in ["afk validate  ", "afk --help  ", "afk --version  "] {
            assert!(text.contains(row), "{row}\n{text}");
        }
        assert!(!text.contains("afkd validate"), "{text}");
        assert!(!text.contains("--managed"), "{text}");
    }

    #[test]
    fn every_commands_row_starts_its_description_at_one_column() {
        for (name, write) in [
            ("afk", write_afk_usage as fn(&mut dyn WriteColor, &str) -> _),
            ("afkd", write_afkd_usage),
        ] {
            let text = screen(write);
            let mut columns = Vec::new();
            for row in text
                .lines()
                .skip_while(|line| *line != "COMMANDS")
                .skip(1)
                .take_while(|line| !line.is_empty())
            {
                let row = row.strip_prefix("  ").expect("an indented row");
                let label = row.split("  ").next().expect("a label");
                // A label that fills the column keeps its two-space gutter instead.
                if label.width() + 2 > ITEM_WIDTH {
                    continue;
                }
                let gutter = row[label.len()..].len() - row[label.len()..].trim_start().len();
                columns.push((label, 2 + label.width() + gutter));
            }
            assert!(!columns.is_empty(), "{name} lists commands: {text}");
            assert!(
                columns.iter().all(|(_, column)| *column == 2 + ITEM_WIDTH),
                "{name}'s descriptions start at column {}: {columns:?}",
                2 + ITEM_WIDTH
            );
        }
    }

    #[test]
    fn afks_screen_names_trace_s_run_and_queue_s_lane() {
        let commands = labels(&screen(write_afk_usage), "COMMANDS");
        for label in ["trace RUN", "queue [LANE] [CAPACITY]"] {
            assert!(
                commands.contains(&label.to_owned()),
                "{label:?} is a COMMANDS label: {commands:?}"
            );
        }
        assert!(
            !commands.iter().any(|label| label.starts_with("trace [")),
            "trace's run is required, so it is not bracketed: {commands:?}"
        );
        assert!(
            !commands
                .iter()
                .any(|label| label.contains("[NAME]") && label.starts_with("queue")),
            "queue names a lane, not a name: {commands:?}"
        );
    }

    #[test]
    fn afkds_screen_lists_its_four_helpers_and_points_to_afk() {
        let text = screen(write_afkd_usage);
        assert!(text.starts_with("afkd 1.2.3\n"), "{text}");
        assert_eq!(labels(&text, "USAGE"), ["afkd [PATH]"]);
        let commands = labels(&text, "COMMANDS");
        assert_eq!(
            commands,
            [
                "tool-proxy SOCKET",
                "jail-net NETWORK -- PROGRAM…",
                "jail-connect HOST PORT",
                "jail-eval SETUP…"
            ]
        );
        for row in text
            .lines()
            .skip_while(|line| *line != "COMMANDS")
            .take_while(|line| !line.is_empty())
            .skip(1)
        {
            assert!(row.ends_with("not run by hand."), "{row}");
        }
        assert_eq!(
            labels(&text, "OPTIONS"),
            ["--log-format", "-h, --help", "-V, --version"]
        );
        assert_eq!(
            text.lines().last(),
            Some("Every command a person types is afk's: afk --help.")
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

    /// A jail finding, labelled `jail` and naming its policy as the target.
    fn sandbox(policy: &str, outcome: ProbeOutcome, reason: &str) -> ProbeFinding {
        ProbeFinding {
            label: "jail".to_owned(),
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
                    "found at /srv/acme/widgets/.afkd/skills/kanban/SKILL.md",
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
✓ jail    afkd_selfdev  → confinable on this host
✓ jail    媒体-ingest   → confinable on this host
✓ claude  claude 2.1.4
✓ skill   kanban        → found at /srv/acme/widgets/.afkd/skills/kanban/SKILL.md

✓ ready — 4 of 4 checks passed
"
        );
    }

    #[test]
    fn a_not_ready_report_reads_as_this() {
        // A failing row flips its glyph and states its cause, and the readiness line names
        // each failing check in finding order — `jail/<policy>`, `skill/<name>`, the bare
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
✓ true    true 8.32
✗ jail    afkd_selfdev  → no confinement backend on this host
✗ claude  `claude` was not found on PATH

✗ not ready — 1 of 3 checks passed (2 failed: jail/afkd_selfdev, claude)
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
✓ true    true 8.32
✗ jail    afkd_selfdev  → no confinement backend on this host
✗ claude  `claude` was not found on PATH
✗ git     could not be run
✗ skill   校閲/査読     → resolves nowhere

✗ not ready — 1 of 5 checks passed \
             (4 failed: jail/afkd_selfdev, claude, git, skill/校閲/査読; 1 could not be determined)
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

    // --- the `validate` findings card ------------------------------------------

    /// An error finding at `file:line` carrying `error`.
    fn err_finding(file: &str, error: ConfigError) -> Finding {
        Finding {
            file: PathBuf::from(file),
            error,
        }
    }

    #[test]
    fn findings_rows_share_one_arrow_column_and_sort_by_location() {
        // The rows form ONE aligned, source-sorted block: the `→ fix` column is shared, and
        // rows read in `file:line` order (line 3 before 11 before 22), not discovery order.
        // A fault with no one-line fix renders with no `→` at all.
        let errors = vec![
            err_finding(
                "afkd.conf",
                ConfigError::InvalidSetting {
                    kind: "jail".into(),
                    key: "jail".into(),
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
        let rows = findings_rows(&errors, "afkd.conf");
        assert_eq!(rows.len(), 3);
        assert!(
            rows[0].contains("afkd.conf:3") && !rows[0].contains('→'),
            "no fix ⇒ no arrow: {rows:?}"
        );
        let rows = &rows[1..];
        // Source order by line: 11 (worker kind), 22 (trigger kind).
        assert!(
            rows[0].contains("afkd.conf:11") && rows[0].contains('✗'),
            "{rows:?}"
        );
        assert!(
            rows[1].contains("afkd.conf:22") && rows[1].contains('✗'),
            "{rows:?}"
        );
        // The `→` column is shared, measured in terminal columns.
        let arrows: Vec<usize> = rows.iter().map(|r| arrow_column(r)).collect();
        assert_eq!(arrows[0], arrows[1], "{rows:?}");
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
                &format!("{WIDE}.afk"),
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
        let card = findings_rows(&errors, "afkd.conf");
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
        // `N errors`, singular/plural per count, and no warnings clause, since `validate`
        // counts none; a stopped-early bail flags it; the subject is the first error-bearing
        // file — an include, never a falsely branded root — and `k > 1` such files append
        // ` across K files`.
        for ((path, errors, stopped_early, files), want) in [
            (
                ("afkd.conf", 3, false, 1),
                "✗ afkd.conf: invalid — 3 errors",
            ),
            (("afkd.conf", 1, false, 1), "✗ afkd.conf: invalid — 1 error"),
            (
                ("afkd.conf", 1, true, 1),
                "✗ afkd.conf: invalid — 1 error (stopped early; fix and re-run)",
            ),
            (
                ("child.conf", 1, false, 1),
                "✗ child.conf: invalid — 1 error",
            ),
            (
                ("a.conf", 3, false, 2),
                "✗ a.conf: invalid — 3 errors across 2 files",
            ),
        ] {
            assert_eq!(invalid_verdict(path, errors, stopped_early, files), want);
        }
    }

    /// A v2 fault as the collecting load produces it: its §18.1 block rendered over a wide,
    /// multi-line source (a CJK path, a unicode string, a hint), so a renderer that indents,
    /// wraps or measures it shows up.
    fn lang_finding() -> Finding {
        err_finding(
            "/home/ops/.config/afkd/tools/媒体.afk",
            ConfigError::Lang {
                line: 4,
                message: "unknown name \"sya\"".into(),
                rendered: "tools/媒体.afk:4:5: error: unknown name \"sya\"\n    sya(\"héllo wörld ✓ 日本\")\n    ^^^\n  hint: did you mean \"say\"? (tools/媒体.afk:2)\n".into(),
                json: r#"{"file":"tools/媒体.afk","line":4,"col":5,"end_line":4,"end_col":8,"severity":"error","message":"unknown name \"sya\"","source":"    sya(\"héllo wörld ✓ 日本\")","hints":["did you mean \"say\"? (tools/媒体.afk:2)"],"notes":[]}"#.into(),
            },
        )
    }

    #[test]
    fn a_v2_block_renders_verbatim_and_widens_no_column() {
        // reference §16.2: a v2 fault's row is its rendered block, byte for byte, and the v1
        // row beside it keeps exactly the aligned columns it has without it: its long location
        // takes no part in the measurement.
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
        let errors = vec![v1_error(), lang_finding()];
        let mut buf = NoColor::new(Vec::new());
        write_findings_card(&mut buf, &card_rows(&errors, "afkd.conf")).expect("write");
        let text = String::from_utf8(buf.into_inner()).expect("utf-8");

        let ConfigError::Lang { rendered, .. } = &lang_finding().error else {
            unreachable!("the fixture is a v2 fault")
        };
        assert!(
            text.contains(rendered.as_str()),
            "the block is verbatim: {text}"
        );
        let columned: Vec<&str> = text.lines().filter(|l| l.starts_with("  ")).collect();
        let without = findings_rows(&v1_errors, "afkd.conf");
        assert_eq!(
            columned
                .iter()
                .filter(|l| l.starts_with("  ✗"))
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
        let rows = card_rows(&errors, "afkd.conf");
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
        // A colour-capable sink wraps `✗` in SGR codes but leaves the aligned tail plain; a
        // `NoColor` sink drops the codes while keeping glyphs + alignment.
        let errors = vec![err_finding(
            "afkd.conf",
            ConfigError::UnknownKind {
                role: "trigger".into(),
                kind: "s".into(),
                line: 5,
                suggestion: None,
            },
        )];

        let mut ansi = Ansi::new(Vec::new());
        write_findings_card(&mut ansi, &card_rows(&errors, "afkd.conf")).expect("write");
        let coloured = String::from_utf8(ansi.into_inner()).expect("utf-8");
        assert!(
            coloured.contains('\u{1b}'),
            "expected SGR codes: {coloured:?}"
        );
        // Red (31) wraps `✗`.
        assert!(coloured.contains("\u{1b}[31m"), "{coloured:?}");

        let mut plain = NoColor::new(Vec::new());
        write_findings_card(&mut plain, &card_rows(&errors, "afkd.conf")).expect("write");
        let plain = String::from_utf8(plain.into_inner()).expect("utf-8");
        assert!(
            !plain.contains('\u{1b}'),
            "no codes on a plain sink: {plain:?}"
        );
        assert!(plain.contains('✗'), "glyph kept: {plain:?}");
        // The plain sink's rows match the pure `findings_rows` bytes exactly.
        let rows = findings_rows(&errors, "afkd.conf").join("\n");
        assert_eq!(plain.trim_end(), rows);
    }

    #[test]
    fn severity_line_colours_each_glyph_by_severity() {
        // "✗ red, ✓ green": the one palette, on the leading glyph of a line. Proves the
        // verdict-line and readiness-row colours (both route through this seam). A `NoColor`
        // sink strips to exactly `line + "\n"` — the plain lock.
        for (line, code) in [
            ("✗ afkd.conf: invalid — 1 error", "\u{1b}[31m"),
            ("  ✗ afkd.conf:7  Unknown trigger kind `媒体`", "\u{1b}[31m"),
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
        let rows = findings_rows(&errors, "afkd.conf");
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
    const ERROR_BLOCK: &str = "t.afk:16:16: error: expected string, found int\n    io.println(f)\n               ^\n  note: parameter text of io.println takes a string\n  hint: write int.to_str(f)\n";

    /// A warning over a CJK path and a tab-indented source line.
    const WARNING_BLOCK: &str = "services/媒体.afk:3:2: warning: queue \"媒体\" is paused\n\t媒体 :: queue { capacity 0 }\n\t^^^^\n  hint: give it a capacity above 0\n";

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
            "\u{1b}[0m\u{1b}[1mt.afk:16:16\u{1b}[0m: \u{1b}[0m\u{1b}[1m\u{1b}[31merror:\u{1b}[0m \
             \u{1b}[0m\u{1b}[1mexpected string, found int\u{1b}[0m\n    io.println(f)\n          \
             \x20    \u{1b}[0m\u{1b}[1m\u{1b}[31m^\u{1b}[0m\n  \u{1b}[0m\u{1b}[1m\u{1b}[34mnote:\
             \u{1b}[0m parameter text of io.println takes a string\n  \u{1b}[0m\u{1b}[1m\
             \u{1b}[32mhint:\u{1b}[0m write int.to_str(f)\n"
        );
    }

    #[test]
    fn a_warning_is_coloured_yellow() {
        let (coloured, _) = on_sinks(|out| write_diagnostic(out, WARNING_BLOCK));
        assert_eq!(
            coloured,
            "\u{1b}[0m\u{1b}[1mservices/媒体.afk:3:2\u{1b}[0m: \u{1b}[0m\u{1b}[1m\u{1b}[33mwarning:\
             \u{1b}[0m \u{1b}[0m\u{1b}[1mqueue \"媒体\" is paused\u{1b}[0m\n\t媒体 :: queue \
             { capacity 0 }\n\t\u{1b}[0m\u{1b}[1m\u{1b}[33m^^^^\u{1b}[0m\n  \u{1b}[0m\u{1b}[1m\
             \u{1b}[32mhint:\u{1b}[0m give it a capacity above 0\n"
        );
    }

    /// The verdict lines a card ends on, each with the bytes a colour sink gets.
    fn verdicts() -> Vec<(String, usize, &'static str)> {
        vec![
            (
                invalid_verdict("t.afk", 4, false, 1),
                4,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afk: invalid — \u{1b}[0m\u{1b}[31m4 errors\
                 \u{1b}[0m\n",
            ),
            (
                invalid_verdict("t.afk", 1, false, 1),
                1,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afk: invalid — \u{1b}[0m\u{1b}[31m1 error\
                 \u{1b}[0m\n",
            ),
            (
                invalid_verdict("t.afk", 2, false, 3),
                2,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afk: invalid — \u{1b}[0m\u{1b}[31m2 errors\
                 \u{1b}[0m across 3 files\n",
            ),
            (
                invalid_verdict("t.afk", 2, true, 1),
                2,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m t.afk: invalid — \u{1b}[0m\u{1b}[31m2 errors\
                 \u{1b}[0m (stopped early; fix and re-run)\n",
            ),
            // A subject holding the verdict's own words: only the tail's count is coloured.
            (
                invalid_verdict("媒体: invalid — 9 errors", 1, false, 1),
                1,
                "\u{1b}[0m\u{1b}[31m✗\u{1b}[0m 媒体: invalid — 9 errors: invalid — \
                 \u{1b}[0m\u{1b}[31m1 error\u{1b}[0m\n",
            ),
        ]
    }

    #[test]
    fn the_verdict_counts_take_their_colour() {
        for (line, n_errors, want) in verdicts() {
            let (coloured, _) = on_sinks(|out| write_invalid_verdict(out, &line, n_errors));
            assert_eq!(coloured, want, "{line}");
        }
        // A count the line does not hold is left to the glyph alone.
        let line = invalid_verdict("t.afk", 3, false, 1);
        let (coloured, _) = on_sinks(|out| write_invalid_verdict(out, &line, 4));
        let (glyph_only, _) = on_sinks(|out| write_severity_line(out, &line));
        assert_eq!(coloured, glyph_only);
        // The valid verdict has no counts, and keeps its green glyph alone.
        let (coloured, _) = on_sinks(|out| write_severity_line(out, "✓ t.afk: valid"));
        assert_eq!(coloured, "\u{1b}[0m\u{1b}[32m✓\u{1b}[0m t.afk: valid\n");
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
            "x.afk:7:1: warning: hello is a service and is skipped when the file runs as a \
             script"
                .to_owned(),
            afkd_wire::card::more_errors_line("t.afk", 3) + "\n",
            "afk fmt: t.afk: permission denied\n".to_owned(),
            "  ✗ afkd.conf:7  Unknown trigger kind `媒体`".to_owned(),
        ]
    }

    #[test]
    fn uncoloured_diagnostics_keep_their_bytes() {
        // A pipe, a redirect, `TERM=dumb` and `NO_COLOR` all write through a plain sink.
        for block in blocks() {
            let (_, plain) = on_sinks(|out| write_diagnostic(out, &block));
            assert_eq!(plain, block);
        }
        for (line, n_errors, _) in verdicts() {
            let (_, plain) = on_sinks(|out| write_invalid_verdict(out, &line, n_errors));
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
        let rows = card_rows(&errors, "afkd.conf");
        let (_, plain) = on_sinks(|out| write_findings_card(out, &rows));
        let lines = afkd_wire::card::card_lines(&rows);
        let (w1, w2) = card_widths(&lines);
        let verbatim: String = lines
            .into_iter()
            .map(|line| match line {
                CardLine::Row(row) if !row.block.is_empty() => row.block.clone(),
                CardLine::Row(row) => format!("  {}{}\n", row.glyph, row_tail(row, w1, w2)),
                CardLine::More { file, more } => {
                    afkd_wire::card::more_errors_line(file, more) + "\n"
                }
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
        coloured.extend(verdicts().into_iter().map(|(line, n_errors, _)| {
            on_sinks(|out| write_invalid_verdict(out, &line, n_errors)).0
        }));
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
        let rows = card_rows(&[err_finding("t.afk", lang(ERROR_BLOCK))], "t.afk");
        let (card, _) = on_sinks(|out| write_findings_card(out, &rows));
        assert_eq!(card, want, "the card");

        // `afk fmt` on a file that does not parse.
        let fault = FmtFault::Syntax(vec![ERROR_BLOCK.to_owned()]);
        let (fmt, _) = on_sinks(|out| write_fmt_fault(out, "t.afk", &fault));
        assert_eq!(fmt, want, "afk fmt");

        // `afk lint`'s findings, each block trimmed of its last newline.
        let (want_warning, _) = on_sinks(|out| write_diagnostic(out, WARNING_BLOCK));
        let lines = [WARNING_BLOCK.trim_end()];
        let (lint, _) = on_sinks(|out| write_warning_lines(out, &lines, false));
        assert_eq!(lint, want_warning, "afk lint");
        assert!(lint.contains("\u{1b}[33mwarning:"), "{lint:?}");

        // Under `--log-format json` nothing is coloured.
        let object = r#"{"message":"paused-queue: queue \"媒体\" is paused","severity":"warning"}"#;
        let (json, _) = on_sinks(|out| write_warning_lines(out, &[object], true));
        assert_eq!(json, format!("{object}\n"), "json");
    }
}
