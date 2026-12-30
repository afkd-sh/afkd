//! The two binaries over `afkd-app`: `afk`, which takes every command a person types, and
//! `afkd`, the daemon alone. Each is a thin shell: it parses its arguments, dispatches to a
//! mode, and renders any error that escapes. A bare `afkd` supervises the services
//! headlessly; the dashboard is the separate `afk top` client.

#![deny(clippy::expect_used)]
#![deny(
    clippy::print_stdout,
    reason = "a print! panics on a stdout that cannot be written: print through afkd_client::stdout"
)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        reason = "a failing test panics, so an expect is its assertion"
    )
)]
use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use afkd_app::afkd_lang::{Config, Tests, MAX_QUEUE_CAPACITY};
use afkd_app::{plan_run, Item, ItemKind, RunPlan};
use afkd_client::{stdout, Dialer};
use afkd_wire::paths::{default_config_path, ENTRY_FILENAME};
use afkd_wire::Outcome;
use anyhow::Result;

use crate::args::Route;
use crate::daemon_args::DaemonRoute;
use crate::progress::Progress;
use crate::render::VerdictTo;

mod args;
mod daemon_args;
mod progress;
mod render;

/// The config path a command operates on: an explicit `[PATH]` unchanged, else the default
/// `daemon.afk` under the home. A HOME-unset `DefaultConfigPathError` propagates to the
/// binary's banner, so this `?` is the only place the default can fail.
fn resolve_config_path(path: Option<String>) -> Result<PathBuf> {
    match path {
        Some(explicit) => Ok(PathBuf::from(explicit)),
        None => Ok(default_config_path()?),
    }
}

/// The version `--version` and the help screen print: the package version, and on a nightly
/// release binary the commit it was built from.
fn version() -> String {
    version_line(
        env!("CARGO_PKG_VERSION"),
        option_env!("AFKD_NIGHTLY_COMMIT"),
    )
}

/// What this binary is, read from the same `AFKD_NIGHTLY_COMMIT` stamp as [`version`]: unset
/// on a source build, empty on a stable release binary and the commit on a nightly.
fn build() -> afkd_app::Build {
    afkd_app::Build::from_stamp(option_env!("AFKD_NIGHTLY_COMMIT"))
}

/// Joins the package version and, when there is one, the nightly commit: `0.2.600` or
/// `0.2.600 (nightly <sha>)`. An empty commit counts as none, as the release build sets the
/// variable empty on a stable tag.
fn version_line(version: &str, nightly_commit: Option<&str>) -> String {
    match nightly_commit {
        Some(commit) if !commit.is_empty() => format!("{version} (nightly {commit})"),
        _ => version.to_owned(),
    }
}

/// Exits 0 when the mode's question came back clean, 1 when it did not.
fn verdict(ok: bool) -> Outcome {
    if ok {
        Outcome::Success
    } else {
        Outcome::Failure
    }
}

/// `doctor`'s gate: a ready host exits 0, any failed or indeterminate probe 3.
fn readiness_outcome(readiness: &afkd_app::ReadinessReport) -> Outcome {
    if readiness.is_ready() {
        Outcome::Success
    } else {
        Outcome::NotReady
    }
}

/// The `afk` binary: every command a person types, a script run, `--install FILE` and a call
/// to a daemon, whichever host. It ends with the command's exit code, and any error that
/// escapes is rendered under `afk`'s name.
pub fn afk_main() -> ExitCode {
    finish("afk", afk_run())
}

/// The `afkd` binary: the daemon alone. A bare run, or a run given a `PATH`, supervises the
/// services, and the helper modes the daemon re-executes into (`jail-net`, `jail-connect`,
/// `jail-eval` and `tool-proxy`) are served here, never from `afk`. It ends with the mode's exit
/// code, and any error that escapes is rendered under `afkd`'s name.
pub fn afkd_main() -> ExitCode {
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = network_mode(&words).or_else(|| jail_mode(&words)) {
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    finish("afkd", afkd_run(words))
}

/// The exit code of a mode's `result`: an error that escaped is rendered under `binary`'s name
/// and fails the run.
fn finish(binary: &str, result: Result<Outcome>) -> ExitCode {
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(err) => {
            render::error(binary, &err);
            Outcome::Failure
        }
    };
    // Fail a command whose stdout could not be written. A reader that went away is no fault:
    // the command's own outcome stands.
    let outcome = if outcome == Outcome::Success && stdout::failed() {
        Outcome::Failure
    } else {
        outcome
    };
    ExitCode::from(outcome.exit_code())
}

/// `afkd jail-net` and `afkd jail-connect`, the launcher and the bridge a jail's
/// network runs through (ADR-0084), when `words` names one: their words go to
/// `afkd-netguard` as they are, since a network list's `--list` is no flag of the daemon's, and
/// they end with their program's exit code. `None` for any other command.
fn network_mode(words: &[OsString]) -> Option<i32> {
    let (first, rest) = words.split_first()?;
    let rest: Vec<String> = rest
        .iter()
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    if first == afkd_netguard::NET_LAUNCHER {
        Some(afkd_netguard::launch(&rest))
    } else if first == afkd_netguard::NET_CONNECTOR {
        Some(afkd_netguard::connect(&rest))
    } else {
        None
    }
}

/// `afkd jail-eval`, the process a jail's whole block runs in (ADR-0086), when `words` names
/// it: the daemon starts it, never a person, with the setup its words carry and the channel its
/// environment names, and it ends with its exit code. `None` for any other command.
fn jail_mode(words: &[OsString]) -> Option<i32> {
    let (first, rest) = words.split_first()?;
    (first == afkd_app::jaileval::JAIL_EVAL)
        .then(|| afkd_app::jaileval::run(rest, Arc::new(Dialer)))
}

/// The daemon's arguments `words` dispatched: help, the version, the run, the tool bridge, or a
/// refusal of anything that is afk's. No `ConfigError` escapes: every config fault is rendered
/// by the mode that raised it, so only the pre-config faults reach the binary's banner.
fn afkd_run(words: Vec<OsString>) -> Result<Outcome> {
    match daemon_args::parse(words)? {
        DaemonRoute::Help => {
            render::afkd_help(&version());
            Ok(Outcome::Success)
        }
        DaemonRoute::Version => {
            stdout::line(version());
            Ok(Outcome::Success)
        }
        DaemonRoute::Unrecognized { words, hint } => {
            render::refusal("afkd", &words, hint.as_deref());
            Ok(Outcome::Usage)
        }
        DaemonRoute::Run { path, json } => {
            // `--log-format` governs afkd's own records, on stdout and in `daemon.log`; child
            // output is passed through as-is, so `run.log` ignores it.
            run_mode(path, log_format(json))
        }
        DaemonRoute::ToolProxy(socket) => Ok(tool_proxy_mode(socket)),
    }
}

/// Parses afk's arguments and dispatches: a file named first that declares a `main` proc runs
/// once as a script, or reports why it cannot, and anything else routes as typed. No
/// `ConfigError` escapes: every config fault is rendered by the mode that raised it, so only
/// the pre-config faults reach the binary's banner.
fn afk_run() -> Result<Outcome> {
    let words: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(call) = args::script_candidate(&words) {
        if afkd_app::declares_main(Path::new(&call.path)) {
            return Ok(script_mode(call));
        }
    }
    match args::parse(words)? {
        Route::Help => {
            render::afk_help(&version());
            Ok(Outcome::Success)
        }
        Route::TestHelp => {
            render::test_help(&version());
            Ok(Outcome::Success)
        }
        Route::Version => {
            stdout::line(version());
            Ok(Outcome::Success)
        }
        Route::Unrecognized { words, hint } => {
            render::refusal("afk", &words, hint.as_deref());
            Ok(Outcome::Usage)
        }
        Route::Validate { path, target, json } => validate_mode(path, target, json),
        Route::Doctor { path, target, json } => doctor_mode(path, target, json),
        Route::Lint { path, json } => lint_mode(path, json),
        Route::Test {
            path,
            names,
            update,
        } => test_mode(path, &names, update),
        Route::Doc {
            path,
            package,
            name,
        } => Ok(doc_mode(path, package, name.as_deref())),
        Route::Status { target } => Ok(status_mode(target)),
        // These verbs' one fallible pre-flight is resolving the socket path; its HOME-unset
        // `DefaultConfigPathError` propagates to `main`'s banner.
        Route::Top { target } => Ok(afkd_client::run_top(target)?),
        Route::Plugins => Ok(plugins_mode()),
        Route::Install(source) => Ok(install_mode(source)),
        Route::InstallFile(file) => install_file_mode(file),
        Route::Update(name) => Ok(update_mode(name.as_deref())),
        Route::Uninstall(name) => Ok(uninstall_mode(name)),
        Route::Trace(arg) => Ok(trace_mode(arg)),
        Route::Control {
            verb,
            service,
            target,
        } => control_mode(verb, service, target),
        Route::Reload { target } => Ok(afkd_client::run_reload(target)?),
        Route::Runs { service, target } => Ok(runs_mode(service, target)),
        Route::Queue {
            queue,
            capacity,
            target,
        } => queue_mode(queue, capacity, target),
        Route::Fmt { paths, check } => Ok(fmt_mode(&paths, check)),
        // Its one fallible pre-flight is naming the state directory the credential file is in.
        Route::Cloud(action) => Ok(afkd_client::run_cloud(action, &file_services)?),
        Route::SelfUninstall {
            yes,
            config,
            dry_run,
        } => self_uninstall_mode(yes, config, dry_run),
        Route::SelfUpdate { channel } => Ok(self_update_mode(channel)),
    }
}

/// The format `--log-format` named: JSON records for `json`, else the console's lines.
fn log_format(json: bool) -> afkd_app::LogFormat {
    if json {
        afkd_app::LogFormat::Json
    } else {
        afkd_app::LogFormat::Console
    }
}

/// The `afk self-update` mode: replace both binaries, `afk` and `afkd`, with the newest
/// release of this one's channel, or of the one `channel` names, then restart each daemon a
/// process manager runs from them and name every other process left on an old binary.
fn self_update_mode(channel: Option<afkd_app::Channel>) -> Outcome {
    let done = afkd_app::Request::from_env(build(), channel, version())
        .and_then(|req| afkd_app::self_update(&req, &render::self_update_downloading));
    let done = match done {
        Ok(done) => done,
        Err(fault) => {
            render::fault("afk self-update", fault);
            return Outcome::Failure;
        }
    };
    render::self_update_done(&done);
    if let afkd_app::Done::Updated { copies, .. } = &done {
        for copy in copies {
            match copy.kind {
                afkd_app::CopyKind::Managed => match afkd_app::ask_to_restart(copy.pid) {
                    Ok(()) => render::self_update_restarting(copy.pid),
                    // The binary is replaced either way, so the update still succeeded.
                    Err(err) => render::self_update_restart_failed(copy.pid, &err),
                },
                afkd_app::CopyKind::Other => render::self_update_left_running(copy),
            }
        }
    }
    Outcome::Success
}

/// The `afk self-uninstall` mode: list everything afkd left on this machine, decide what
/// goes (`--yes`, or one question per item on a terminal), stop the daemon, and remove it.
/// The configuration goes before the binaries, `afk` and `afkd`, which unlink last.
fn self_uninstall_mode(yes: bool, config: bool, dry_run: bool) -> Result<Outcome> {
    let survey = afkd_app::survey_self_uninstall()?;
    render::self_uninstall_list(&survey);
    if survey.items.is_empty() {
        return Ok(Outcome::Success);
    }
    let chosen = if dry_run {
        render::self_uninstall_dry_run(&unattended(&survey.items, config));
        return Ok(Outcome::Success);
    } else if yes {
        unattended(&survey.items, config)
    } else if io::stdin().is_terminal() {
        // `--config` turns the configuration's default to yes.
        let questions: Vec<(&str, bool)> = survey
            .items
            .iter()
            .map(|item| {
                let config_yes = config && item.kind == ItemKind::Config;
                (item.label.as_str(), item.default_yes || config_yes)
            })
            .collect();
        choose(&questions, &mut io::stdin().lock(), &mut io::stderr())
    } else {
        eprintln!("{}", render::SELF_UNINSTALL_USAGE);
        return Ok(Outcome::Usage);
    };
    if !chosen.contains(&true) {
        return Ok(Outcome::Success);
    }
    if let Err(refusal) = afkd_app::stop_daemon(&survey) {
        render::fault("afk", refusal);
        return Ok(Outcome::Failure);
    }

    let last = |item: &Item| matches!(item.kind, ItemKind::Config | ItemKind::Binary);
    let picked = |want_last: bool| {
        survey
            .items
            .iter()
            .zip(&chosen)
            .filter(move |(item, chosen)| **chosen && last(item) == want_last)
            .map(|(item, _)| item)
    };
    let mut clean = true;
    // An item the survey did not find is as gone as one removed: the state dir is swept
    // once neither the history nor the runtime files are left in it.
    let found = |kind: ItemKind| survey.items.iter().any(|item| item.kind == kind);
    let (mut history, mut runtime) = (!found(ItemKind::History), !found(ItemKind::Runtime));
    for item in picked(false) {
        let removal = afkd_app::remove_item(item);
        render::self_uninstall_removal(&removal);
        let whole = removal.skipped.is_empty();
        clean &= whole;
        match item.kind {
            ItemKind::History => history = whole,
            ItemKind::Runtime => runtime = whole,
            _ => {}
        }
    }
    if let Some(removal) = afkd_app::sweep_state_dir(&survey, history, runtime) {
        render::self_uninstall_removal(&removal);
        clean &= removal.skipped.is_empty();
    }
    let mut finale: Vec<&Item> = picked(true).collect();
    finale.sort_by_key(|item| matches!(item.kind, ItemKind::Binary));
    for item in finale {
        let removal = afkd_app::remove_item(item);
        render::self_uninstall_removal(&removal);
        clean &= removal.skipped.is_empty();
    }
    Ok(verdict(clean))
}

/// What `--yes` removes: every item but the configuration, which only `--config` adds.
fn unattended(items: &[Item], config: bool) -> Vec<bool> {
    items
        .iter()
        .map(|item| config || item.kind != ItemKind::Config)
        .collect()
}

/// Asks each `(label, default)` question in turn: an empty reply takes the default, anything
/// but yes/no asks again, and the end of input answers no to every question left.
fn choose(
    questions: &[(&str, bool)],
    mut input: impl BufRead,
    mut prompt: impl Write,
) -> Vec<bool> {
    let mut answers = Vec::with_capacity(questions.len());
    let mut ended = false;
    for &(label, default) in questions {
        while !ended {
            let _ = write!(prompt, "{}", render::self_uninstall_prompt(label, default));
            let _ = prompt.flush();
            let mut line = String::new();
            if input.read_line(&mut line).unwrap_or(0) == 0 {
                let _ = writeln!(prompt);
                ended = true;
                break;
            }
            let answer = match line.trim().to_lowercase().as_str() {
                "" => default,
                "y" | "yes" => true,
                "n" | "no" => false,
                _ => continue,
            };
            answers.push(answer);
            break;
        }
        if ended {
            answers.push(false);
        }
    }
    answers
}

/// The `afk fmt` mode: rewrite `.afk` files in place, or under `--check` only list what
/// would change. A lone `-` is stdin: its formatted text always goes to stdout, so an editor
/// can replace its buffer with it.
fn fmt_mode(paths: &[String], check: bool) -> Outcome {
    use afkd_app::{FmtFault, FmtOutcome, STDIN_NAME};
    if paths == ["-"] {
        let src = match io::read_to_string(io::stdin()) {
            Ok(src) => src,
            Err(err) => {
                render::fmt_fault(STDIN_NAME, &FmtFault::Io(err.to_string()));
                return Outcome::Failure;
            }
        };
        return match afkd_app::format_text(STDIN_NAME, false, &src) {
            Ok(out) if check => {
                if out != src {
                    render::fmt_changed(STDIN_NAME);
                }
                verdict(out == src)
            }
            Ok(out) => {
                stdout::text(&out);
                Outcome::Success
            }
            Err(fault) => {
                render::fmt_fault(STDIN_NAME, &fault);
                Outcome::Failure
            }
        };
    }
    let report = afkd_app::format_paths(paths, check);
    for file in &report.files {
        match &file.outcome {
            FmtOutcome::Unchanged => {}
            FmtOutcome::Changed => render::fmt_changed(&file.path),
            FmtOutcome::Faulted(fault) => render::fmt_fault(&file.path, fault),
        }
    }
    verdict(!(report.faulted() || (check && report.changed())))
}

/// The `afk runs` mode: list the runs on this host's disk, or on the daemon the invocation
/// names. There is no HOME-unset `?`: neither arm needs the socket path, and a home that
/// does not resolve is one of the reasons it prints.
fn runs_mode(service: Option<String>, target: Option<String>) -> Outcome {
    match afkd_client::query_runs(service, target) {
        afkd_client::RunsAnswer::Report(report) => {
            render::runs_report(&report);
            Outcome::Success
        }
        // No listing at all: the reason goes to stderr, and exit 1 rather than an empty table.
        afkd_client::RunsAnswer::Unanswered(message) => {
            render::fault("afk runs", message);
            Outcome::Failure
        }
    }
}

/// The one-shot control modes: `afk start|stop|restart|run <service>` and
/// `afk stop --abandon <service>`. A missing service name is a usage refusal (exit 2).
fn control_mode(
    verb: afkd_wire::verb::ControlVerb,
    service: Option<String>,
    target: Option<String>,
) -> Result<Outcome> {
    let Some(service) = service else {
        render::control_usage(verb);
        return Ok(Outcome::Usage);
    };
    Ok(afkd_client::run_control(verb, &service, target)?)
}

/// The `afk queue [LANE] [CAPACITY]` mode. The capacity arrives as typed, so this is where
/// it becomes a number: one outside `0..=MAX_QUEUE_CAPACITY` is refused before anything
/// dials, since the daemon would clamp it to a capacity the operator never asked for.
fn queue_mode(
    queue: Option<String>,
    capacity: Option<String>,
    target: Option<String>,
) -> Result<Outcome> {
    let capacity = match capacity {
        Some(word) => {
            let max = MAX_QUEUE_CAPACITY as u32;
            match word.parse::<u32>() {
                Ok(capacity) if (0..=max).contains(&capacity) => Some(capacity),
                _ => {
                    render::queue_usage();
                    return Ok(Outcome::Usage);
                }
            }
        }
        None => None,
    };
    Ok(afkd_client::run_queue(queue, capacity, target)?)
}

/// The width `afk trace` cuts its lines at when stdout is no terminal.
const TRACE_WIDTH_OFF_A_TERMINAL: usize = 120;

/// The `afk trace` mode: print the narration tree of a run from its `trace.jsonl`, offline,
/// cut at stdout's terminal width. The argument is a path, a run directory, a
/// `<service>/<run>`, or a service alone, whose newest run renders under the pair it picked.
/// A missing positional is a usage refusal (exit 2).
fn trace_mode(arg: Option<String>) -> Outcome {
    let Some(arg) = arg else {
        render::trace_usage();
        return Outcome::Usage;
    };
    let width = afkd_app::terminal_columns(&io::stdout()).unwrap_or(TRACE_WIDTH_OFF_A_TERMINAL);
    match afkd_wire::tracefile::render_run_tree(&arg, width) {
        Ok(lines) => {
            for line in lines {
                stdout::line(&line);
            }
            Outcome::Success
        }
        Err(err) => {
            render::fault("afk", err);
            Outcome::Failure
        }
    }
}

/// The `afkd tool-proxy SOCKET` mode: the bridge an agent's CLI starts as its MCP server,
/// moving its stdin to the tool server at `socket` and the answers to its stdout until the
/// server closes.
fn tool_proxy_mode(socket: Option<String>) -> Outcome {
    let Some(socket) = socket else {
        render::tool_proxy_usage();
        return Outcome::Usage;
    };
    match afkd_app::tool_proxy(Path::new(&socket), io::stdin(), io::stdout()) {
        Ok(()) => Outcome::Success,
        Err(err) => {
            render::fault(
                "afkd",
                format!("cannot reach the tool server at {socket}: {err}"),
            );
            Outcome::Failure
        }
    }
}

/// The `afk plugins` mode: list the installed plugins. Any broken manifest is exit 1, so a
/// manifest afkd could not believe is never a silently ignored directory.
fn plugins_mode() -> Outcome {
    let report = afkd_plugin_host::plugins::installed_plugins();
    render::plugins_report(&report);
    for fault in &report.faults {
        render::fault("afk plugins", fault);
    }
    verdict(report.faults.is_empty())
}

/// The `afk install` mode: fetch a plugin from a source and place it under the plugins
/// root. A missing source is a usage refusal (exit 2). Progress is drawn only on a terminal
/// and finished before the report or fault renders, so both start on a clean line.
fn install_mode(source: Option<String>) -> Outcome {
    let Some(source) = source else {
        eprintln!("{}", render::INSTALL_USAGE);
        return Outcome::Usage;
    };
    let mut progress = io::stderr().is_terminal().then(Progress::stderr);
    let result = afkd_plugin_host::install::install_plugin(
        &source,
        afkd_plugin_host::install::InstalledFor::Operator,
        &|event| {
            if let Some(progress) = &progress {
                progress.install(&event);
            }
        },
    );
    if let Some(progress) = &mut progress {
        progress.finish();
    }
    match result {
        Ok(report) => {
            render::install_report(&report);
            Outcome::Success
        }
        Err(err) => {
            render::fault("afk install", err);
            Outcome::Failure
        }
    }
}

/// The `afk --install FILE` mode: copy the file into the daemon's config folder, validate
/// the config with it there, and hand it to a running daemon. A config that does not
/// validate is carded as `afk validate` cards it, and nothing is copied (exit 1); a missing
/// file is a usage refusal (exit 2).
fn install_file_mode(file: Option<String>) -> Result<Outcome> {
    let Some(file) = file else {
        eprintln!("{}", render::INSTALL_FILE_USAGE);
        return Ok(Outcome::Usage);
    };
    match afkd_app::install_file(Path::new(&file)) {
        Ok(installed) => {
            render::file_installed(&file, &installed);
            Ok(afkd_client::install_file_live(
                &installed.dest,
                &installed.arm,
                &installed.parked,
            )?)
        }
        Err(err) => {
            if let afkd_app::InstallFileError::Invalid { entry, report } = &err {
                render::validate_report(
                    &entry.display().to_string(),
                    report,
                    false,
                    VerdictTo::Stdout,
                );
            }
            render::fault("afk --install", err);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afk update` mode: advance one named plugin, or every one. A bare `afk update`
/// updates plugins, never afkd itself. Any refused or failed plugin is exit 1, so a script
/// gating on it cannot read a partial sweep as success.
fn update_mode(name: Option<&str>) -> Outcome {
    let mut progress = io::stderr().is_terminal().then(Progress::stderr);
    let result =
        afkd_plugin_host::install::update_plugins(name, afkd_app::agents(), &|plugin, event| {
            if let Some(progress) = &progress {
                progress.update(plugin, &event);
            }
        });
    if let Some(progress) = &mut progress {
        progress.finish();
    }
    match result {
        Ok(report) => {
            render::update_report(&report);
            verdict(report.ok())
        }
        Err(err) => {
            render::fault("afk update", err);
            Outcome::Failure
        }
    }
}

/// The `afk uninstall` mode: remove an installed plugin's directory and its state directory.
/// A service still naming one of its kinds is a fault (exit 1) naming that service.
fn uninstall_mode(name: Option<String>) -> Outcome {
    let Some(name) = name else {
        eprintln!("{}", render::UNINSTALL_USAGE);
        return Outcome::Usage;
    };
    match afkd_plugin_host::install::uninstall_plugin(&name, afkd_app::agents()) {
        Ok(report) => {
            render::uninstall_report(&report);
            Outcome::Success
        }
        Err(err) => {
            render::fault("afk uninstall", err);
            Outcome::Failure
        }
    }
}

/// The `afk status` mode: a daemon's liveness and per-service state, this host's or the
/// named daemon's. Exit 0 when a daemon answered, 1 when none did, so `afk status && …`
/// gates on liveness. There is no HOME-unset `?`: a home that does not resolve reads as
/// "not running".
fn status_mode(target: Option<String>) -> Outcome {
    match afkd_client::query_status(target) {
        afkd_client::StatusAnswer::Report(report) => {
            render::status_report(&report);
            verdict(report.running)
        }
        // No report at all: a diagnostic about the invocation, on stderr, and exit 1.
        afkd_client::StatusAnswer::Unanswered(message) => {
            render::fault("afk status", message);
            Outcome::Failure
        }
    }
}

/// The `afk validate` mode: load and construct the config, discard the runtime, and print
/// the findings card (exit 1 on any error). The supervisor is never started. A `target`
/// asks that daemon to validate its own config instead.
fn validate_mode(path: Option<String>, target: Option<String>, json: bool) -> Result<Outcome> {
    // A daemon that could not be asked is exit 1 with its reason on stderr and nothing on
    // stdout, so a script never reads "could not ask" as "invalid".
    if let Some(host) = target {
        return Ok(match afkd_client::query_validate(&host) {
            afkd_client::ValidateAnswer::Card(card) => {
                render::validate_card(&card, json, VerdictTo::Stdout);
                verdict(card.n_errors == 0)
            }
            afkd_client::ValidateAnswer::Unanswered(message) => {
                render::fault("afk validate", message);
                Outcome::Failure
            }
        });
    }
    // A missing or broken main file is a finding on the card, not the run-path banner.
    let path = resolve_config_path(path)?;
    // A broken plugin manifest is a finding spliced ahead of the config's own errors: the
    // environment is broken before the config is read.
    let (report, _providers) = afkd_app::validate_report_installed(&path);
    render::validate_report(
        &path.display().to_string(),
        &report,
        json,
        VerdictTo::Stdout,
    );
    Ok(verdict(report.errors.is_empty()))
}

/// The `afk doctor` mode: `validate`, then a readiness pass whose verdict gates the exit
/// code (0 ready, 3 not, 1 for an invalid config). A `target` asks that daemon to run the
/// pass on its own host instead.
fn doctor_mode(path: Option<String>, target: Option<String>, json: bool) -> Result<Outcome> {
    // A daemon that could not be asked is exit 1: "could not ask" and "not ready" are
    // different answers, and only the second may be a 3.
    if let Some(host) = target {
        return Ok(match afkd_client::query_doctor(&host) {
            afkd_client::DoctorAnswer::Report(readiness) => {
                render::report(&readiness);
                readiness_outcome(&readiness)
            }
            afkd_client::DoctorAnswer::Unanswered(message) => {
                render::fault("afk doctor", message);
                Outcome::Failure
            }
        });
    }
    let path = resolve_config_path(path)?;
    let (report, providers) = afkd_app::validate_report_installed(&path);
    if !report.errors.is_empty() {
        render::validate_report(
            &path.display().to_string(),
            &report,
            json,
            VerdictTo::Stdout,
        );
        return Ok(Outcome::Failure);
    }
    // The collecting pass can recover from a fault the strict load raises; render that one
    // through the same card too. A local pass is never the daemon, so it cannot tell what
    // the host's daemon caps runs with; `afk @host doctor` asks the daemon. Whether this
    // machine is joined to afkd.sh says whether the services of `on` run here.
    let joined = afkd_wire::cloud::read().is_ok_and(|membership| membership.is_some());
    let readiness = match afkd_app::doctor(
        &path,
        &providers,
        &afkd_app::MemoryCeilings::undetected(),
        joined,
    ) {
        Ok(readiness) => readiness,
        Err(err) => {
            render::config_fault(&path, err, json, VerdictTo::Stdout);
            return Ok(Outcome::Failure);
        }
    };
    render::report(&readiness);
    Ok(readiness_outcome(&readiness))
}

/// The `afk lint` mode: `validate`, then every style rule over each file the config loads,
/// its `_test.afk` files and test blocks among them, none of which runs (0 no finding, 1 for an
/// invalid config or any finding). No rule runs on a config that does not load: it gets
/// `validate`'s card alone.
fn lint_mode(path: Option<String>, json: bool) -> Result<Outcome> {
    let path = resolve_config_path(path)?;
    let display = path.display().to_string();
    let (checked, providers) = afkd_app::test_report_installed(&path, Tests::Check);
    let report = checked.report;
    if !report.errors.is_empty() {
        render::validate_report(&display, &report, json, VerdictTo::Stdout);
        return Ok(Outcome::Failure);
    }
    match afkd_app::lint_files(&path, &report, &providers) {
        Ok(findings) => {
            render::lint_report(&display, &findings, report.files.len(), json);
            Ok(verdict(findings.is_empty()))
        }
        Err(message) => {
            render::fault("afk lint", message);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afk test` mode: load the config at `path`, every loaded package's test files too, and
/// run each test whose name holds one of `names`, or every test when there are none (exit 0
/// when each selected test passes, none selected included; 1 when one fails or the config does
/// not load). A config that does not load gets `validate`'s card alone, and no test runs. With
/// `update`, the tests run as `Run` runs them but an `inspect` whose `want` is missing or differs
/// records what it wrote, and once the totals are printed each such `want` is written into its
/// file, one `updated <file>: <n> want(s)` line a file; a file that cannot be written is a fault
/// (exit 1).
fn test_mode(path: Option<String>, names: &[String], update: bool) -> Result<Outcome> {
    let path = resolve_config_path(path)?;
    let tests = if update {
        Tests::Update(names)
    } else {
        Tests::Run(names)
    };
    let (ran, _providers) = afkd_app::test_report_installed(&path, tests);
    if !ran.report.errors.is_empty() {
        render::validate_report(
            &path.display().to_string(),
            &ran.report,
            false,
            VerdictTo::Stdout,
        );
        return Ok(Outcome::Failure);
    }
    let failed = render::test_report(&ran.tests);
    if update {
        match afkd_app::update_wants(&ran.wants) {
            Ok(written) => render::wants_written(&written),
            Err(message) => {
                render::fault("afk test", message);
                return Ok(Outcome::Failure);
            }
        }
    }
    Ok(verdict(failed == 0))
}

/// The `afk doc` mode: print what `package` declares, or its `name` in full, over the std
/// packages, the installed plugins and the config at `path`, which is a directory's
/// `daemon.afk` or a file, and the current directory's `daemon.afk` by default. Without a config
/// there are no config packages, so a std package is looked up anywhere. A missing package is a
/// usage refusal (exit 2); one nobody has, a short name two share and a name the package does not
/// declare are faults (exit 1), written to stderr with the nearest name when there is one.
fn doc_mode(path: Option<String>, package: Option<String>, name: Option<&str>) -> Outcome {
    let Some(package) = package else {
        eprintln!("{}", render::DOC_USAGE);
        return Outcome::Usage;
    };
    let entry = match path.map(PathBuf::from) {
        Some(dir) if dir.is_dir() => dir.join(ENTRY_FILENAME),
        Some(file) => file,
        None => Path::new(".").join(ENTRY_FILENAME),
    };
    match afkd_app::doc_installed(&entry, &package, name) {
        Ok(text) => {
            if !text.is_empty() {
                stdout::line(text.trim_end());
            }
            Outcome::Success
        }
        Err(err) => {
            render::fault("afk doc", err);
            Outcome::Failure
        }
    }
}

/// The script mode, `afk [-v] [--log-format FORMAT] FILE [ARGS...]`: load the script alone,
/// as `afk validate` would, and run its `main` once in the foreground. No lock and no home: it
/// is not the daemon. Its stdout is the script's own, so a load error's card goes to stderr
/// whole, its verdict too. Exit 0 when it returns, 1 when it fails, does not load (a file that
/// also declares a service included) or is given arguments its `main` does not take, 130 when
/// interrupted.
fn script_mode(call: args::ScriptCall) -> Outcome {
    let args::ScriptCall {
        path,
        args,
        verbose,
        json,
    } = call;
    let path = Path::new(&path);
    let (report, providers) = afkd_app::validate_script_installed(path);
    if !report.errors.is_empty() {
        render::validate_report(
            &path.display().to_string(),
            &report,
            json,
            VerdictTo::Stderr,
        );
        return Outcome::Failure;
    }
    let config = match afkd_app::load_script(path, &providers) {
        Ok(config) => config,
        Err(err) => {
            render::config_fault(path, err, json, VerdictTo::Stderr);
            return Outcome::Failure;
        }
    };
    // It was read once to route here; an edit since can have made it a daemon config.
    if config.main.is_none() {
        render::fault("afk", format!("{} is no longer a script", path.display()));
        return Outcome::Failure;
    }
    // A word given to a script that reads none is a mistyped call, not one to ignore.
    if !args.is_empty()
        && config
            .main
            .as_ref()
            .is_some_and(|main| main.slot_params.is_empty())
    {
        render::fault(
            "afk",
            format!(
                "{} takes no arguments, given {}",
                path.display(),
                args.len()
            ),
        );
        return Outcome::Failure;
    }
    let output = afkd_app::ScriptOutput {
        verbose,
        format: log_format(json),
    };
    match afkd_app::run_script(&config, path, args, output, &providers, Arc::new(Dialer)) {
        Ok(afkd_app::ScriptEnd::Succeeded) => Outcome::Success,
        Ok(afkd_app::ScriptEnd::Failed { reason, kept }) => {
            render::script_failed(&reason, &kept);
            Outcome::Failure
        }
        Ok(afkd_app::ScriptEnd::Interrupted { kept }) => {
            render::script_interrupted(&kept);
            Outcome::Interrupted
        }
        Err(err) => {
            render::config_fault(path, err, json, VerdictTo::Stderr);
            Outcome::Failure
        }
    }
}

/// The working mode: the only path that bootstraps the home and supervises.
fn run_mode(path: Option<String>, format: afkd_app::LogFormat) -> Result<Outcome> {
    // A script runs from `afk [-v] [--log-format FORMAT] PATH [ARGS...]` alone; the daemon
    // is never what runs one.
    if let Some(script) = path
        .as_deref()
        .filter(|path| afkd_app::is_script(Path::new(path)))
    {
        render::script_needs_bare(script);
        return Ok(Outcome::Usage);
    }
    // Take the single-instance lock before any filesystem mutation: a second afkd refused
    // here must not seed the config directory the running daemon owns.
    let lock = match afkd_app::acquire_instance_lock() {
        Ok(lock) => lock,
        Err(afkd_app::InstanceLockError::HomeUnset) => {
            // No anchor for the lock means no config directory to seed either: raise the
            // same fault `bootstrap_home` would. Nothing was written.
            return Err(afkd_app::BootstrapError::HomeUnset.into());
        }
        Err(err) => {
            // Another afkd holds the state dir, or an I/O fault. Nothing was touched.
            render::fault("afkd", err);
            return Ok(Outcome::Failure);
        }
    };
    // A machine joined to an organization runs none of its files, so they are neither seeded
    // nor read. A credential file that does not read refuses the start: taken for none, it
    // would run the files of a machine meant to run an organization's configurations.
    match afkd_wire::cloud::read() {
        Ok(None) => {}
        Ok(Some(membership)) => return joined_mode(path.as_deref(), &membership, format, lock),
        Err(err) => {
            render::fault("afkd", err);
            return Ok(Outcome::Failure);
        }
    }
    // Seed `~/.config/afkd/` under the lock, even when an explicit `[PATH]` is given.
    afkd_app::bootstrap_home()?;
    let path = resolve_config_path(path)?;
    // Validate the whole config before the supervisor starts, so a bad vendor or trigger
    // setting faults on the findings card rather than after the run has begun.
    let json = matches!(format, afkd_app::LogFormat::Json);
    // JSON omits the human verdict: the stream must be pure JSON, and exit 1 says it.
    let verdict_to = if json {
        VerdictTo::Omitted
    } else {
        VerdictTo::Stdout
    };
    let (report, providers) = afkd_app::validate_report_installed(&path);
    if !report.errors.is_empty() {
        render::validate_report(&path.display().to_string(), &report, json, verdict_to);
        return Ok(Outcome::Failure);
    }
    // The collecting pass is not a provable superset of the strict `load`: where it
    // recovers, `load` may still reject, and that fault goes on the same card too.
    let config = match afkd_app::load(&path, &providers) {
        Ok(config) => config,
        Err(err) => {
            render::config_fault(&path, err, json, verdict_to);
            return Ok(Outcome::Failure);
        }
    };
    // The default `daemon.afk` can be a script too.
    if config.main.is_some() {
        render::script_needs_bare(&path.display().to_string());
        return Ok(Outcome::Usage);
    }
    match plan_run(&config) {
        RunPlan::NoService => {
            render::no_service();
            Ok(Outcome::Failure)
        }
        RunPlan::Describe(services) => {
            // JSON suppresses the service plan: the stream must be pure JSON.
            if matches!(format, afkd_app::LogFormat::Console) {
                render::service_plan(&services);
            }
            Ok(afkd_app::run_headless(
                config,
                &path,
                format,
                lock,
                Arc::new(Dialer),
                None,
            )?)
        }
    }
}

/// The run mode of a machine joined to an organization: the daemon starts from the empty
/// config and runs none of this machine's files, so a `PATH` naming one is refused. The
/// default config path only names where a reload would read once the machine leaves, and the
/// daemon warns as it starts when a config is there.
fn joined_mode(
    path: Option<&str>,
    membership: &afkd_wire::cloud::Membership,
    format: afkd_app::LogFormat,
    lock: afkd_app::InstanceLock,
) -> Result<Outcome> {
    let afkd_wire::cloud::Membership {
        organization,
        machine,
        ..
    } = membership;
    if path.is_some() {
        render::fault(
            "afkd",
            format!(
                "this machine is joined to {organization} and runs none of its files; afk \
                 cloud leave first"
            ),
        );
        return Ok(Outcome::Usage);
    }
    // On stderr in both formats, so a JSON stdout stays pure.
    if let Some(warning) = afkd_wire::cloud::plain_http_warning(&membership.server) {
        eprintln!("{warning}");
    }
    // JSON suppresses the line, as it does the service plan: the stream must be pure JSON.
    if matches!(format, afkd_app::LogFormat::Console) {
        stdout::record(format_args!(
            "afkd: {machine} is joined to {organization}: it runs none of this machine's files \
             (afk cloud shows its configurations)"
        ));
    }
    Ok(afkd_app::run_headless(
        Config::default(),
        &resolve_config_path(None)?,
        format,
        lock,
        Arc::new(Dialer),
        Some(membership),
    )?)
}

/// The services of the files a running daemon reads, split by `autostart` as its boot splits
/// them, for `afk cloud leave` to arm: the config its status snapshot names, or the default
/// config when there is no snapshot.
fn file_services() -> Result<afkd_client::FileServices, String> {
    let started_on = afkd_wire::paths::status_file_path()
        .ok()
        .and_then(|status| std::fs::read_to_string(status).ok())
        .and_then(|snapshot| afkd_wire::status::config_path(&snapshot));
    let path = match started_on {
        Some(path) => path,
        None => default_config_path().map_err(|err| err.to_string())?,
    };
    let (providers, _) = afkd_app::ProviderRegistry::installed();
    let config =
        afkd_app::load(&path, &providers).map_err(|err| format!("{}: {err}", path.display()))?;
    let (arm, parked): (Vec<_>, Vec<_>) = config
        .services
        .into_iter()
        .partition(|service| service.autostart);
    Ok(afkd_client::FileServices {
        arm: arm.into_iter().map(|service| service.name).collect(),
        parked: parked.into_iter().map(|service| service.name).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nightly_version_names_its_commit_and_a_stable_one_is_bare() {
        // A source or stable build carries no commit, and a stable release build sets the
        // variable empty; a nightly carries the full hash it was built from.
        let commit = "05da7689bdb7e3bd263843fbb94220bdfa8e56d6";
        assert_eq!(version_line("0.2.600", None), "0.2.600", "no commit");
        assert_eq!(
            version_line("0.2.600", Some("")),
            "0.2.600",
            "an empty commit"
        );
        assert_eq!(
            version_line("0.2.600", Some(commit)),
            format!("0.2.600 (nightly {commit})"),
            "a nightly commit"
        );
    }

    /// The uninstall's seven questions with the defaults a terminal session gives them: the unit
    /// and the configuration default to no.
    const QUESTIONS: [(&str, bool); 7] = [
        ("run worktrees and afkd/run/ branches in /srv/ノート", true),
        ("run history, logs and daemon state", true),
        ("installed plugins", true),
        ("the systemd user unit afkd.service, which runs afkd", false),
        (
            "runtime files: the run lock, the control socket and temp scratch",
            true,
        ),
        ("the afk and afkd binaries in /home/ゆき/.local/bin", true),
        ("your configuration in /home/ゆき/.config/afkd", false),
    ];

    fn answers(questions: &[(&str, bool)], typed: &str) -> (Vec<bool>, String) {
        let mut prompt = Vec::new();
        let got = choose(questions, &mut io::Cursor::new(typed), &mut prompt);
        (got, String::from_utf8(prompt).expect("utf-8 prompt"))
    }

    #[test]
    fn a_reply_answers_by_default_case_blind_or_no_at_eof() {
        // Each row: how many of the questions are asked, what is typed, the answers, and how
        // many prompts were printed. An empty reply takes each question's default; a reply is
        // case-blind and anything else asks again — `maybe` re-asks the third, and the
        // whitespace reply then takes its default; and the end of input answers no for the
        // rest, after asking once more.
        let rows: [(usize, &str, &[bool], usize); 4] = [
            (
                7,
                "\n\n\n\n\n\n\n",
                &[true, true, true, false, true, true, false],
                7,
            ),
            (4, "yes\nN\nmaybe\n  \t\nY\n", &[true, false, true, true], 5),
            (
                7,
                "y\n",
                &[true, false, false, false, false, false, false],
                2,
            ),
            (2, "", &[false, false], 1),
        ];
        for (asked, typed, want, prompts) in rows {
            let (got, prompt) = answers(&QUESTIONS[..asked], typed);
            assert_eq!(got, want, "{typed:?}");
            assert_eq!(prompt.matches("Remove ").count(), prompts, "{prompt}");
        }
        // Each prompt names its question and capitalises its default.
        let (_, prompt) = answers(&QUESTIONS, "\n\n\n\n\n\n\n");
        assert!(prompt
            .starts_with("Remove run worktrees and afkd/run/ branches in /srv/ノート? [Y/n] "));
        assert!(
            prompt.contains("Remove the systemd user unit afkd.service, which runs afkd? [y/N] ")
        );
        assert!(prompt.ends_with("Remove your configuration in /home/ゆき/.config/afkd? [y/N] "));
    }
}
