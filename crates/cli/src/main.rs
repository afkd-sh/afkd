//! The `afkd` binary: a thin shell over `afkd-app`.
//!
//! It parses arguments first (ADR-0003/0029), dispatches to a mode, and renders
//! any escaping error. Running is the **default action**: a bare `afkd` supervises
//! the services **headlessly** (the server/daemon path); the live dashboard is the
//! separate `afkd top` client (ADR-0060), not a flag on the run. The run path and the
//! `validate`/`doctor` modes load configuration through the CLI (ADR-0010/0014); `top`,
//! `status`, `reload`, `runs`, `queue` and the five service control verbs
//! (`start`/`stop`/`restart`/`run` and `stop --abandon`, ADR-0079 §2a/§2b/§2d/§2e) read it best-effort
//! inside `afkd-app` for their client defaults, and `self-uninstall` for the directories
//! its services used, while `trace`/`unpack-skills` never load config (they do read the home), and `fmt` reads and writes only the files it is given. The version and help paths resolve entirely from the
//! parsed arguments and the compile-time version string, and never touch the filesystem.

#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

mod args;
mod progress;
mod render;

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use afkd_app::{default_config_path, plan_run, Item, ItemKind, Outcome, RunPlan};
use anyhow::Result;

use crate::args::Route;
use crate::progress::Progress;

/// Resolve the config path a command operates on: an explicit positional `[PATH]`
/// (ADR-0018) wins unchanged; otherwise the default `daemon.afkd` under the home anchor
/// (`$AFKD_HOME` when set, else `$HOME` — `crates/app/src/paths.rs`, ADR-0020 §2). All
/// afkd-directory knowledge lives in `afkd-app::default_config_path`; the CLI only
/// chooses override-or-default and propagates its structured "HOME unset"
/// `DefaultConfigPathError` through `main`'s banner (exit 1). The `?` keeps that the
/// *only* place the default can fail.
fn resolve_config_path(path: Option<String>) -> Result<PathBuf> {
    match path {
        Some(explicit) => Ok(PathBuf::from(explicit)),
        None => Ok(default_config_path()?),
    }
}

/// The compile-time version string (e.g. `0.1.0`).
const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let outcome = match run() {
        Ok(outcome) => outcome,
        Err(err) => {
            render::error(&err);
            Outcome::Failure
        }
    };
    ExitCode::from(outcome.exit_code())
}

/// Parse arguments and dispatch. Returns the exit intent; any error escaping here is
/// rendered by `main` — the two pre-config, app-owned faults (`DefaultConfigPathError`
/// from resolving a home-derived path, `BootstrapError` from seeding the home) through
/// the config banner, anything else through the generic unexpected-error path. No
/// `ConfigError` escapes: every config fault is rendered on the aligned card by the mode
/// that raised it.
fn run() -> Result<Outcome> {
    match args::parse()? {
        Route::Help => {
            render::help(VERSION);
            Ok(Outcome::Success)
        }
        Route::Version => {
            println!("{VERSION}");
            Ok(Outcome::Success)
        }
        Route::Unrecognized { words, hint } => {
            render::refusal(&words, hint.as_deref());
            Ok(Outcome::Usage)
        }
        Route::Run {
            path,
            json,
            managed,
        } => {
            // Running is the default action: the headless (console) supervisor — the
            // server/daemon path. `--log-format` governs afkd's *own* records — the
            // headless stdout stream AND the `~/.local/state/afkd/daemon.log` file (ADR-0065) —
            // `json` choosing the structured form; child output is passed through as-is
            // (so `run.log` ignores the flag). The live dashboard is the separate `afkd
            // top` client (ADR-0060).
            let format = if json {
                afkd_app::LogFormat::Json
            } else {
                afkd_app::LogFormat::Console
            };
            run_mode(path, format, managed)
        }
        Route::Validate { path, target, json } => validate_mode(path, target, json),
        Route::Doctor { path, target, json } => doctor_mode(path, target, json),
        Route::Status { target } => status_mode(target),
        Route::Top { target } => top_mode(target),
        Route::UnpackSkills => unpack_skills_mode(),
        Route::Plugins => plugins_mode(),
        Route::Install(source) => install_mode(source),
        Route::Update(name) => update_mode(name),
        Route::Uninstall(name) => uninstall_mode(name),
        Route::Trace(arg) => trace_mode(arg),
        Route::Control {
            verb,
            service,
            target,
        } => control_mode(verb, service, target),
        Route::Reload { target } => reload_mode(target),
        Route::Runs { service, target } => runs_mode(service, target),
        Route::Queue {
            queue,
            parallelism,
            target,
        } => queue_mode(queue, parallelism, target),
        Route::Fmt { paths, check } => fmt_mode(paths, check),
        Route::SelfUninstall {
            yes,
            config,
            dry_run,
        } => self_uninstall_mode(yes, config, dry_run),
    }
}

/// The `afkd self-uninstall` mode: list everything afkd left on this machine, decide what
/// goes — `--yes`, or one question per item on a terminal — stop the daemon, and remove
/// it. The survey, the stop and every removal live in `afkd-app`; the CLI only asks and
/// renders.
///
/// Nothing changes, the daemon included, under `--dry-run` (exit 0) or off a terminal
/// without `--yes` (the list, a usage line, exit 2). Exit 1 when the daemon would not stop
/// — nothing is removed then — or when anything chosen was left behind.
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
        // `--config` turns the configuration's default to yes; every other default is the
        // item's own.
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
        render::self_uninstall_usage();
        return Ok(Outcome::Usage);
    };
    if !chosen.contains(&true) {
        return Ok(Outcome::Success);
    }
    if let Err(refusal) = afkd_app::stop_daemon(&survey) {
        render::self_uninstall_refusal(&refusal);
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
    Ok(match clean {
        true => Outcome::Success,
        false => Outcome::Failure,
    })
}

/// What `--yes` removes: every item but the configuration, which only `--config` adds.
fn unattended(items: &[Item], config: bool) -> Vec<bool> {
    items
        .iter()
        .map(|item| config || item.kind != ItemKind::Config)
        .collect()
}

/// Ask each `(label, default)` question in turn on `prompt`, reading the answers from
/// `input`: an empty reply takes the default, `y`/`yes` and `n`/`no` in any case answer
/// it, and anything else asks again. The end of input answers no for that question and
/// every one after it.
fn choose(
    questions: &[(&str, bool)],
    input: &mut impl BufRead,
    prompt: &mut impl Write,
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

/// The `afkd fmt` mode: rewrite `.afkd` files in the canonical style, in place — or, under
/// `--check`, only list what would change. The walk, the printer choice and the writes live in
/// `afkd-app::format_paths`; the CLI only routes here and prints.
///
/// Each changed path goes to stdout, one per line; a syntax error prints its §18.1 diagnostics
/// and any other fault one `afkd fmt: <path>: <reason>` line, both to stderr. Exit 1 when any
/// file faulted, or when `--check` found one to change; 0 otherwise.
///
/// A lone `-` is stdin, read as a package file: the formatted text goes to stdout whether or
/// not it changed, so an editor can always replace its buffer with it. Under `--check` no text
/// is written, and `<stdin>` is listed when it would change.
fn fmt_mode(paths: Vec<String>, check: bool) -> Result<Outcome> {
    use afkd_app::{FmtFault, FmtOutcome, STDIN_NAME};
    if paths == ["-"] {
        let src = match io::read_to_string(io::stdin()) {
            Ok(src) => src,
            Err(err) => {
                render::fmt_fault(STDIN_NAME, &FmtFault::Io(err.to_string()));
                return Ok(Outcome::Failure);
            }
        };
        return match afkd_app::format_text(STDIN_NAME, false, &src) {
            Ok(out) if check => match out == src {
                true => Ok(Outcome::Success),
                false => {
                    render::fmt_changed(STDIN_NAME);
                    Ok(Outcome::Failure)
                }
            },
            Ok(out) => {
                print!("{out}");
                Ok(Outcome::Success)
            }
            Err(fault) => {
                render::fmt_fault(STDIN_NAME, &fault);
                Ok(Outcome::Failure)
            }
        };
    }
    let report = afkd_app::format_paths(&paths, check);
    for file in &report.files {
        match &file.outcome {
            FmtOutcome::Unchanged => {}
            FmtOutcome::Changed => render::fmt_changed(&file.path),
            FmtOutcome::Faulted(fault) => render::fmt_fault(&file.path, fault),
        }
    }
    match report.faulted() || (check && report.changed()) {
        true => Ok(Outcome::Failure),
        false => Ok(Outcome::Success),
    }
}

/// All the resolve/read/render logic lives in `afkd-app::query_runs`; the CLI only routes here
/// and prints.
///
/// No usage refusal to make: the service is optional, and omitting it lists every service that
/// has runs. Exit 0 when there was a listing to print, 1 when there was a reason instead — an
/// unlistable corpus, or a daemon that could not be reached. Like `status_mode` there is no
/// HOME-unset `?`: neither arm needs the socket path, and a home that does not resolve is one
/// of the reasons.
fn runs_mode(service: Option<String>, target: Option<String>) -> Result<Outcome> {
    match afkd_app::query_runs(service, target) {
        afkd_app::RunsAnswer::Report(report) => {
            render::runs_report(&report);
            Ok(Outcome::Success)
        }
        // No listing at all: the corpus's own reason, or a statement about the daemon that
        // would not answer — on stderr, and exit 1 rather than an empty table.
        afkd_app::RunsAnswer::Unanswered(message) => {
            render::runs_error(&message);
            Ok(Outcome::Failure)
        }
    }
}

/// The one-shot control modes (ADR-0079 §2a): `afkd start|stop|restart|run <service>` and
/// `afkd stop --abandon <service>`, each sending one operator verb to a running daemon over the same control wire
/// `afkd top` attaches to. All the resolve/attach/send/report logic lives in
/// `afkd-app::run_control`; the CLI only routes here.
///
/// A missing service name is a usage refusal (exit 2), like `trace`: a control verb needs to
/// be told *which* service. Given one, the outcome line and the exit code are the app's
/// (0 when the daemon did what was asked — or had already done it — 1 otherwise).
fn control_mode(
    verb: afkd_app::ControlVerb,
    service: Option<String>,
    target: Option<String>,
) -> Result<Outcome> {
    let Some(service) = service else {
        render::control_usage(verb);
        return Ok(Outcome::Usage);
    };
    // `run_control`'s only fallible pre-flight is resolving the socket path (HOME-unset);
    // its `DefaultConfigPathError` propagates through this `?` to `main`'s config banner
    // (exit 1), exactly as `top_mode`'s does.
    Ok(afkd_app::run_control(verb, &service, target)?)
}

/// The one-shot reload mode (ADR-0079 §2a amendment): `afkd reload`, asking a running daemon
/// to re-read **its own** config and reporting — with an exit code — whether the new config
/// went live. All the resolve/attach/send/report logic lives in `afkd-app::run_reload`; the
/// CLI only routes here.
///
/// No usage refusal to make: unlike the five service verbs there is nothing to name, since
/// the wire's reload is global. Exit 0 when the config is live, 1 when it is not — the bit
/// `SIGHUP` could never carry, since `kill -HUP` returns before the reload is even built.
fn reload_mode(target: Option<String>) -> Result<Outcome> {
    // `run_reload`'s only fallible pre-flight is resolving the socket path (HOME-unset); its
    // `DefaultConfigPathError` propagates through this `?` to `main`'s config banner
    // (exit 1), exactly as `control_mode`'s does.
    Ok(afkd_app::run_reload(target)?)
}

/// The queue-lane mode (ADR-0079 §2e): `afkd queue [NAME] [WIDTH]`, reading a running daemon's
/// lanes off its attach snapshot or setting one lane's width over the control wire — the
/// scripted counterpart of the dashboard's `+`/`-`. All the resolve/attach/send/report logic
/// lives in `afkd-app::run_queue`; the CLI only routes here and owns the one refusal below.
///
/// The width arrives **as typed** (the parser is a pure classifier, ADR-0003), so this is
/// where it becomes a number. One that is not a whole number in `0..=MAX_QUEUE_PARALLELISM` is
/// a usage refusal (exit 2) printed *before* anything dials: the daemon would clamp it and
/// answer with a width the operator never asked for.
fn queue_mode(
    queue: Option<String>,
    parallelism: Option<String>,
    target: Option<String>,
) -> Result<Outcome> {
    let parallelism = match parallelism {
        Some(word) => {
            let max = afkd_app::afkd_lang::MAX_QUEUE_PARALLELISM as u32;
            match word.parse::<u32>() {
                Ok(width) if (0..=max).contains(&width) => Some(width),
                _ => {
                    render::queue_usage();
                    return Ok(Outcome::Usage);
                }
            }
        }
        None => None,
    };
    // `run_queue`'s only fallible pre-flight is resolving the socket path (HOME-unset); its
    // `DefaultConfigPathError` propagates through this `?` to `main`'s config banner (exit 1),
    // exactly as `reload_mode`'s does.
    Ok(afkd_app::run_queue(queue, parallelism, target)?)
}

/// The `afkd trace` mode (ADR-0068 decision 5): render a completed run's tree from its
/// persisted `trace.jsonl`, **offline** — no daemon, no socket. All the resolve/read/fold/
/// render logic lives in `afkd-app::render_run_tree`; the CLI only routes here and prints.
///
/// A missing positional is a usage refusal (exit 2): `trace` needs to be told *which* run.
/// Given one, a well-formed (or gracefully-degraded) trace prints its tree to stdout and
/// exits 0; an unresolvable/unreadable target renders the error to stderr and exits 1.
fn trace_mode(arg: Option<String>) -> Result<Outcome> {
    let Some(arg) = arg else {
        render::trace_usage();
        return Ok(Outcome::Usage);
    };
    match afkd_app::render_run_tree(&arg, afkd_app::TRACE_RENDER_WIDTH) {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            Ok(Outcome::Success)
        }
        Err(err) => {
            render::trace_error(&err);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afkd unpack-skills` mode (ADR-0062 amendment): bulk-unpack every bundled skill
/// into `~/.config/afkd/skills`. All the extraction + git-clone-semantics logic lives in
/// `afkd-app::unpack_skills`; the CLI only routes here and renders the outcome. A
/// successful unpack prints one confirmation line (count + dest) and exits 0; a refusal
/// (non-empty tier / HOME-unset) or I/O fault renders to stderr and exits 1.
fn unpack_skills_mode() -> Result<Outcome> {
    match afkd_app::unpack_skills() {
        Ok(report) => {
            render::unpack_skills_success(&report);
            Ok(Outcome::Success)
        }
        Err(err) => {
            render::unpack_skills_error(&err);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afkd plugins` mode (ADR-0082): list the plugins installed under this host's config
/// directory — name, version, shape, the kinds each provides, and where it came from.
///
/// Discovery and composition live in `afkd-app::installed_plugins`; the CLI only routes
/// here and prints. Nothing is fetched and nothing is spawned: the manifests are read.
///
/// Rows go to stdout and each broken manifest to stderr, and **any** fault is exit 1 — a
/// manifest afkd could not believe is never a silently ignored directory. With nothing
/// installed (including no `plugins` root at all) it prints one line and exits 0.
fn plugins_mode() -> Result<Outcome> {
    let report = afkd_app::installed_plugins();
    render::plugins_report(&report);
    for fault in &report.faults {
        render::plugins_fault(fault);
    }
    match report.faults.is_empty() {
        true => Ok(Outcome::Success),
        false => Ok(Outcome::Failure),
    }
}

/// The `afkd install` mode (ADR-0082 §10): fetch a plugin from a source and place it under
/// this host's plugins root. The fetch/validate/build/place logic lives wholly in
/// `afkd-app::install_plugin`; the CLI only routes here and renders.
///
/// A missing source is a usage refusal (exit 2), like `trace`: `install` needs to be told
/// *what* to install, and there is no default. Every named fault — an unresolvable source,
/// a manifest afkd cannot believe, a build that failed, a plugin already installed — is
/// stderr and exit 1.
///
/// On a terminal each step is drawn live on stderr ([`Progress`]); off one nothing is, so a
/// pipe reads exactly the report or the fault. The progress is finished before either
/// renders, so both start on a clean line.
fn install_mode(source: Option<String>) -> Result<Outcome> {
    let Some(source) = source else {
        render::install_usage();
        return Ok(Outcome::Usage);
    };
    let mut progress = io::stderr().is_terminal().then(Progress::stderr);
    let result = afkd_app::install_plugin(&source, &|event| {
        if let Some(progress) = &progress {
            progress.install(event);
        }
    });
    if let Some(progress) = &mut progress {
        progress.finish();
    }
    match result {
        Ok(report) => {
            render::install_report(&report);
            Ok(Outcome::Success)
        }
        Err(err) => {
            render::plugin_verb_error("install", &err);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afkd update` mode (ADR-0082 §10): re-resolve installed plugins' recorded sources
/// and advance them — one named plugin, or every one of them.
///
/// **No usage refusal to make.** The name is optional and omitting it sweeps the lot, which
/// is what makes a bare `afkd update` mean *update your plugins* — never afkd itself, whose
/// own update is a git pull and a rebuild (`docs/cli.md` says so where a reader will look).
///
/// Exit 0 only when every plugin advanced or was already current; a sweep in which any
/// plugin was refused or failed is exit 1, however much else moved, so a script gating on
/// this verb cannot read a partial run as success.
///
/// Progress is drawn as `install_mode`'s is, each header prefixed with its plugin.
fn update_mode(name: Option<String>) -> Result<Outcome> {
    let mut progress = io::stderr().is_terminal().then(Progress::stderr);
    let result = afkd_app::update_plugins(name.as_deref(), &|plugin, event| {
        if let Some(progress) = &progress {
            progress.update(plugin, event);
        }
    });
    if let Some(progress) = &mut progress {
        progress.finish();
    }
    match result {
        Ok(report) => {
            render::update_report(&report);
            match report.ok() {
                true => Ok(Outcome::Success),
                false => Ok(Outcome::Failure),
            }
        }
        Err(err) => {
            render::plugin_verb_error("update", &err);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afkd uninstall` mode (ADR-0082 §10): remove an installed plugin — its directory
/// under the plugins root, which is all afkd ever placed.
///
/// A missing name is a usage refusal (exit 2), `install`'s twin. A refusal because a
/// service still names one of the plugin's kinds is a *fault* — stderr, exit 1 — naming
/// that service.
fn uninstall_mode(name: Option<String>) -> Result<Outcome> {
    let Some(name) = name else {
        render::uninstall_usage();
        return Ok(Outcome::Usage);
    };
    match afkd_app::uninstall_plugin(&name) {
        Ok(report) => {
            render::uninstall_report(&report);
            Ok(Outcome::Success)
        }
        Err(err) => {
            render::plugin_verb_error("uninstall", &err);
            Ok(Outcome::Failure)
        }
    }
}

/// The `afkd top` client mode (ADR-0060 §1/§7): attach the live dashboard to a running
/// daemon — the local control socket by default, or the TCP endpoint the invocation's
/// `@host[:port]` target names (ADR-0079; else the client `top { endpoint }` default) —
/// drive it as a pure observer, and return its exit intent. All the wire/attach/TUI
/// orchestration lives in `afkd-app`; the CLI only routes here (no socket or dashboard
/// knowledge). A missing/unreachable daemon prints a start-a-daemon pointer and exits 1; a
/// clean detach exits 0.
fn top_mode(target: Option<String>) -> Result<Outcome> {
    // `run_top`'s only fallible pre-flight is resolving the socket path (HOME-unset);
    // its `DefaultConfigPathError` propagates through this `?` to `main`'s config banner
    // (exit 1), the same downcast every other mode's HOME-unset fault takes.
    Ok(afkd_app::run_top(target)?)
}

/// The status mode (ADR-0059, ADR-0079 §2b): report a daemon's liveness and per-service
/// state — the local per-home snapshot plus the run-lock, or, when the invocation names a
/// daemon, the status document that daemon serves over its control wire. All the
/// resolve/read/render logic lives in `afkd-app::query_status`; the CLI only routes here and
/// prints, which is what keeps the local report's bytes exactly what they were.
///
/// Exit 0 when a daemon answered (locally: is running), 1 when none did — so a scripted
/// `afkd status && …` gates on liveness, aimed at this host or another. Unlike the other
/// daemon-facing modes there is no HOME-unset `?` here: neither arm needs the socket path,
/// and a home that does not resolve degrades the local read to its "not running" report.
fn status_mode(target: Option<String>) -> Result<Outcome> {
    match afkd_app::query_status(target) {
        afkd_app::StatusAnswer::Report(report) => {
            render::status_report(&report);
            if report.running {
                Ok(Outcome::Success)
            } else {
                Ok(Outcome::Failure)
            }
        }
        // No report at all: an unreachable, refusing or silent daemon is a diagnostic about
        // the invocation, on stderr, and exit 1.
        afkd_app::StatusAnswer::Unanswered(message) => {
            render::status_error(&message);
            Ok(Outcome::Failure)
        }
    }
}

/// The offline validation mode (ADR-0010): load + construct the config through
/// both layers, discard the built runtime, and confirm. Like `run` (and unlike
/// help/version), it loads config, so a config fault here is the *expected* output:
/// this mode renders it itself on the aligned findings card → exit 1, and the only
/// thing that escapes to `main`'s banner is HOME-unset from `resolve_config_path`'s
/// `?`. A clean config prints the `✓ valid` verdict, plus any warning notices and the
/// include-closure listing, and exits 0. The supervisor is never started, so this
/// returns immediately (no polling/working mode).
///
/// A `target` sends the whole question to that daemon instead (ADR-0079 §2g): it re-reads
/// **its own** config off its own disk and serves the findings card, which the same
/// `render::validate_card` prints under the same 0/1 gate. The remote arm resolves no config
/// path and reads no local file — the local arm below is untouched, which is what keeps a bare
/// `afkd validate`'s bytes exactly what they were.
fn validate_mode(path: Option<String>, target: Option<String>, json: bool) -> Result<Outcome> {
    if let Some(host) = target {
        return remote_validate_mode(host, json);
    }
    // `validate PATH` validates the named file; omitted ⇒ the same default
    // `~/.config/afkd/daemon.afkd` (ADR-0020 §2) `run`/`doctor` use. The validation logic
    // lives wholly in `afkd-app`; the CLI only routes and renders (no
    // provider/keyword knowledge, and — via `resolve_config_path` — no `$HOME` or
    // afkd-directory knowledge here).
    //
    // `validate_report` is infallible w.r.t. the config: a missing/broken main file is
    // a *finding* rendered in the aligned card (not the run-path banner). HOME-unset
    // still surfaces through `resolve_config_path`'s `?` (the banner, exit 1). Exit 1
    // on any error, 0 otherwise (AC A/B/I).
    let path = resolve_config_path(path)?;
    // Discover the installed-plugin tier (ADR-0082), accumulating: a broken manifest is a
    // located finding on this very card, spliced **ahead** of the config's own errors,
    // because the environment is broken before the config is read. The registry it hands
    // back is what the wiring pass resolves kinds through, so a config naming an installed
    // plugin's kind validates.
    let (report, _providers) = afkd_app::validate_report_installed(&path);
    render::validate_report(&path.display().to_string(), &report, json);
    if report.errors.is_empty() {
        Ok(Outcome::Success)
    } else {
        Ok(Outcome::Failure)
    }
}

/// The **remote** validation mode (ADR-0079 §2g): `afkd @orion validate` asks the daemon at
/// `host` to re-read the config on its own disk and prints the findings card it composed
/// through the same `render::validate_card` the local arm just used — so the card is
/// byte-identical, and the endpoint is named only when there is no card to print.
///
/// Nothing is applied: this is the dry run a reload is not. The verdict gate is the local one,
/// unchanged: clean ⇒ 0, any error ⇒ 1. A daemon that could not be reached, refused the query,
/// never answered, or served a card this build cannot read is also exit **1**, with its reason
/// on stderr and **nothing** on stdout — so a script can never read "could not ask" as
/// "invalid". Like `status_mode` there is no HOME-unset `?`: this arm resolves no config path
/// and reads the client's config only best-effort, inside `afkd-app`, for a gated endpoint's
/// stored password.
fn remote_validate_mode(host: String, json: bool) -> Result<Outcome> {
    match afkd_app::query_validate(host) {
        afkd_app::ValidateAnswer::Card(card) => {
            render::validate_card(&card, json);
            if card.n_errors == 0 {
                Ok(Outcome::Success)
            } else {
                Ok(Outcome::Failure)
            }
        }
        afkd_app::ValidateAnswer::Unanswered(message) => {
            render::validate_error(&message);
            Ok(Outcome::Failure)
        }
    }
}

/// The host-readiness mode (ADR-0014): `validate` plus a readiness pass. It drives
/// the SAME load + construct front-half as `validate` (an invalid config renders the
/// aligned findings card — byte-for-byte identical to `afkd validate` — and exits 1,
/// the host never probed), then asks whether this host can run the config and gates the
/// exit code on the verdict (ADR-0014 §6/§8): a ready host exits 0; a host with ≥1
/// failed or indeterminate probe exits 3.
///
/// Routing and rendering only — all readiness orchestration (gathering the
/// constructs' declarations and driving the system-side probes) lives in
/// `afkd-app`; the CLI carries no probe logic, no vendor name, and no keyword
/// list (ADR-0014 §7). The supervisor is never started, so this returns promptly.
///
/// A `target` sends the whole question to that daemon instead (ADR-0079 §2f): it runs the
/// pass on **its** host against **its own** config and serves the report, which the same
/// `render::report` prints under the same 0/3 gate. The remote arm resolves no config path,
/// validates nothing and reads no local file — the local arm below is untouched, which is
/// what keeps a bare `afkd doctor`'s bytes exactly what they were.
fn doctor_mode(path: Option<String>, target: Option<String>, json: bool) -> Result<Outcome> {
    if let Some(host) = target {
        return remote_doctor_mode(host);
    }
    let path = resolve_config_path(path)?;
    // Same up-front gate as the run path: a load/construct fault renders through the SAME
    // aligned findings card `validate` produces (byte-for-byte, all findings source-
    // ordered, exit 1), never the old single-error banner.
    let (report, providers) = afkd_app::validate_report_installed(&path);
    if !report.errors.is_empty() {
        render::validate_report(&path.display().to_string(), &report, json);
        return Ok(Outcome::Failure);
    }
    // Validation section, always FIRST and only when it has content: print ALL validation
    // warnings (config-layer + worker) as one plain-stderr block before any host output.
    // `doctor()` no longer emits its own config-layer warnings, so this single source is
    // the whole union with no double-print — and every validation line precedes every host
    // row (stderr is unbuffered and written here, strictly before `render::report` issues
    // any stdout write, so a combined `2>&1` capture sees the warnings above the host rows).
    for line in render::warning_lines(&report.warnings, json) {
        eprintln!("{line}");
    }
    // Clean report ⇒ run the readiness pass. A `doctor` load/construct fault here is the
    // same rare collecting-vs-strict gap the run path guards — a fault the collecting
    // pass recovered from that the strict load raises: render it through the same card,
    // never the generic unexpected-error banner.
    let readiness = match afkd_app::doctor(&path, &providers) {
        Ok(readiness) => readiness,
        Err(err) => {
            render::config_fault(&path, err, json);
            return Ok(Outcome::Failure);
        }
    };
    // One renderer for both verdicts (ADR-0014 §12): it derives the ready/not-ready
    // prose and per-row markers from the findings. The CLI still owns the exit-code
    // gate — `is_ready()` maps to 0 / 3 — but the wording lives wholly in `render`.
    render::report(&readiness);
    if readiness.is_ready() {
        Ok(Outcome::Success)
    } else {
        // Config valid but host not ready (ADR-0014 §8): every gap is listed, exit 3.
        Ok(Outcome::NotReady)
    }
}

/// The **remote** readiness mode (ADR-0079 §2f): `afkd @orion doctor` asks the daemon at
/// `host` to run the pass on its own machine, against the config it loaded, and prints the
/// answer through the same `render::report` the local arm just used — so the report is
/// byte-identical in shape, and the endpoint is named only when there is no report to print.
///
/// The verdict gate is the local one, unchanged: ready ⇒ 0, not ready ⇒ 3. A daemon that
/// could not be reached, refused the query, or never answered is exit **1** with its reason
/// on stderr and nothing on stdout — "could not ask" and "not ready" are different answers,
/// and only the second may be a 3. Like `status_mode` there is no HOME-unset `?`: this arm
/// resolves no config path and reads the client's config only best-effort, inside
/// `afkd-app`, for a gated endpoint's stored password.
fn remote_doctor_mode(host: String) -> Result<Outcome> {
    match afkd_app::query_doctor(host) {
        afkd_app::DoctorAnswer::Report(readiness) => {
            render::report(&readiness);
            if readiness.is_ready() {
                Ok(Outcome::Success)
            } else {
                Ok(Outcome::NotReady)
            }
        }
        afkd_app::DoctorAnswer::Unanswered(message) => {
            render::doctor_error(&message);
            Ok(Outcome::Failure)
        }
    }
}

/// The working mode: the only path that loads and validates configuration.
///
/// A bare `afkd` supervises headlessly on the console — the server/daemon path
/// (ADR-0060); the live dashboard is the separate `afkd top` client, not a backend
/// selected here. `afkd [PATH]` runs the named file; omitted ⇒ the same
/// `~/.config/afkd/daemon.afkd` (ADR-0020 §2) that `validate`/`doctor` default to
/// (ADR-0018). The path only changes *which* file is loaded; everything
/// downstream — planning and supervising — is otherwise identical.
fn run_mode(path: Option<String>, format: afkd_app::LogFormat, managed: bool) -> Result<Outcome> {
    // Take the single-instance lock FIRST, before any filesystem mutation: a start
    // refused because another afkd already runs on this state directory must be a no-op
    // on the config directory (it must not seed the config template or the skills tier
    // the running daemon owns — ADR-0062). `acquire_instance_lock` creates only afkd's
    // state dir to place the `lock` file, then flocks it; the held lock is threaded into
    // `run_headless` and kept for the whole run. A would-be second instance never
    // validates, loads, or bootstraps — the running daemon owns these directories.
    let lock = match afkd_app::acquire_instance_lock() {
        Ok(lock) => lock,
        Err(afkd_app::InstanceLockError::HomeUnset) => {
            // No anchor to place the lock == no config directory to seed either. Raise
            // the identical pre-config setup fault `bootstrap_home` would, so `main`'s
            // config banner renders unchanged; `state_dir()` resolved to `None` before
            // touching disk, so nothing was written.
            return Err(afkd_app::BootstrapError::HomeUnset.into());
        }
        Err(err) => {
            // Another afkd holds the state dir (or an I/O fault): print the one-line
            // reason and exit 1. The refusal precedes bootstrap, so the config directory
            // is untouched.
            eprintln!("afkd: {err}");
            return Ok(Outcome::Failure);
        }
    };
    // ADR-0020 §3 / ADR-0062 §3: seed `~/.config/afkd/` (the config template) under the
    // lock, BEFORE resolving/loading — the run only (validate/doctor are read-only
    // diagnostics and do NOT bootstrap). It runs unconditionally, even when an explicit
    // `[PATH]` is given: the bootstrap fills the config directory regardless of which
    // file the run then loads. A bootstrap I/O failure is a structured `BootstrapError`
    // rendered by `main` through the config banner (exit 1); the CLI keeps zero
    // `$HOME`/asset knowledge (ADR-0020 §7).
    afkd_app::bootstrap_home()?;
    let path = resolve_config_path(path)?;
    // Validate + construct the whole config UP FRONT, before the supervisor starts, and
    // render any fault through the SAME aligned findings card `afkd validate` produces —
    // byte-for-byte identical, all findings source-ordered, exit 1. `validate_report` is
    // the accumulating pass, and it runs the wiring stage too, so it also catches a bad
    // vendor/trigger setting here (surfaced up front) rather than after the run has
    // begun. A missing/unreadable main file is a *finding* on this same card, not the
    // pre-config banner (only the two pre-config faults above keep that banner).
    let json = matches!(format, afkd_app::LogFormat::Json);
    let (report, providers) = afkd_app::validate_report_installed(&path);
    if !report.errors.is_empty() {
        render::validate_report(&path.display().to_string(), &report, json);
        return Ok(Outcome::Failure);
    }
    // The wiring-seam warnings — an unrecognized `model` and an unbundled `skills` name —
    // ride the clean report: emit them plainly to stderr before supervising. The
    // config-layer warnings are emitted once by the `load()` below on the clean path, so
    // this filtered emit does not double-print.
    for line in render::worker_warning_lines(&report.warnings) {
        eprintln!("{line}");
    }
    // A clean report almost always implies a clean `load`, but the collecting pass is not
    // a *provable* superset of the strict one: where it recovers, `load` may still reject.
    // Render THAT fault through the same card too (a single finding) so a config fault is
    // never the generic unexpected-error banner. `load` also emits the config warnings
    // once on the clean path.
    let config = match afkd_app::load(&path, &providers) {
        Ok(config) => config,
        Err(err) => {
            render::config_fault(&path, err, json);
            return Ok(Outcome::Failure);
        }
    };
    match plan_run(&config) {
        RunPlan::NoService => {
            render::no_service();
            Ok(Outcome::Failure)
        }
        RunPlan::Describe(services) => {
            // A bad vendor setting has already faulted through the aligned findings
            // card above (the up-front `validate_report` gate) before the supervisor
            // starts. The single-instance `lock` was taken at the very top of `run_mode`
            // (before bootstrap) and is handed to `run_headless`, which keeps it for the
            // whole run.
            //
            // The headless (console or JSON) supervisor — the server/daemon path. The
            // plain-console form prints the `[name]`-prefixed service plan first; JSON
            // suppresses it (the stream must be pure JSON). Then hand off: a first
            // SIGINT/SIGTERM drains gracefully -> Success; a second forces -> exit 130;
            // a SIGHUP reloads the config; `afkd_quit` drains and exits 0.
            if matches!(format, afkd_app::LogFormat::Console) {
                render::service_plan(&services);
            }
            Ok(afkd_app::run_headless(
                config, &path, format, lock, managed,
            )?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUESTIONS: [(&str, bool); 7] = [
        ("run worktrees and afkd/run/ branches in /srv/ノート", true),
        ("run history, logs and daemon state", true),
        ("installed plugins", true),
        ("the systemd user unit afkd.service, which runs afkd", false),
        (
            "runtime files: the run lock, the control socket and temp scratch",
            true,
        ),
        ("the afkd binary /home/ゆき/.local/bin/afkd", true),
        ("your configuration in /home/ゆき/.config/afkd", false),
    ];

    fn answers(questions: &[(&str, bool)], typed: &str) -> (Vec<bool>, String) {
        let mut prompt = Vec::new();
        let got = choose(questions, &mut io::Cursor::new(typed), &mut prompt);
        (got, String::from_utf8(prompt).expect("utf-8 prompt"))
    }

    #[test]
    fn an_empty_reply_takes_each_questions_default() {
        let (got, prompt) = answers(&QUESTIONS, "\n\n\n\n\n\n\n");
        assert_eq!(got, [true, true, true, false, true, true, false]);
        assert!(prompt
            .starts_with("Remove run worktrees and afkd/run/ branches in /srv/ノート? [Y/n] "));
        assert!(
            prompt.contains("Remove the systemd user unit afkd.service, which runs afkd? [y/N] ")
        );
        assert!(prompt.ends_with("Remove your configuration in /home/ゆき/.config/afkd? [y/N] "));
    }

    #[test]
    fn answers_are_case_blind_and_anything_else_asks_again() {
        let (got, prompt) = answers(&QUESTIONS[..4], "yes\nN\nmaybe\n  \t\nY\n");
        // `maybe` re-asks the third; the blank (whitespace) reply then takes its default.
        assert_eq!(got, [true, false, true, true]);
        assert_eq!(
            prompt.matches("Remove installed plugins? [Y/n] ").count(),
            2,
            "{prompt}"
        );
    }

    #[test]
    fn the_end_of_input_answers_no_for_the_rest() {
        let (got, prompt) = answers(&QUESTIONS, "y\n");
        assert_eq!(got, [true, false, false, false, false, false, false]);
        // Asked once more, then never again.
        assert_eq!(prompt.matches("Remove ").count(), 2, "{prompt}");
        let (got, _) = answers(&QUESTIONS[..2], "");
        assert_eq!(got, [false, false]);
    }
}
