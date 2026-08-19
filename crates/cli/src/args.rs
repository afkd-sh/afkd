//! Argument parsing with `lexopt` (ADR-0003, ADR-0029).
//!
//! We classify the raw arguments into a single [`Route`], deciding routing and
//! exit code explicitly rather than letting a parser library impose its own
//! help/version/error behavior. Running is the **default action** (ADR-0029):
//! `validate`, `doctor`, `status`, `top`, `unpack-skills` and `trace` are the
//! public command words, and the bare invocation is the only way to run. Help is
//! the idiomatic `-h`/`--help` flag, not a command. The **first** bare value is
//! reserved-word-or-positional-`PATH`: a word we do not recognize is the config
//! `PATH` for the implicit run, **not** a refusal (so `afkd srvices` runs
//! `./srvices` and faults on load, and `./validate` names a file). The implicit run,
//! `validate`, `doctor` and `trace` each accept one optional positional `PATH`; `top`
//! accepts an optional `<ip:port>` endpoint instead; `status` and `unpack-skills`
//! accept none. A surplus positional — or any positional at all to a command that takes
//! none — is unrecognized input, and so are unknown **switches**.

use anyhow::Result;
use lexopt::prelude::*;

/// The resolved invocation, decided entirely from the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// Print banner + tagline + usage; exit success.
    Help,
    /// Print the bare version string; exit success.
    Version,
    /// The working mode, the **default action** (ADR-0029): load + validate config,
    /// then supervise services **headlessly** (the server/daemon path). Reached by a
    /// bare `afkd` (optionally with a `[PATH]`) — the only way to run. Takes the same
    /// optional positional `PATH` as `validate`/`doctor` (`None` ⇒ the default
    /// `afkd.conf`). The live dashboard is a separate client (`afkd top`, ADR-0060),
    /// not a flag on the run.
    Run {
        /// The optional positional config path.
        path: Option<String>,
        /// Whether `--log-format=json` was given (ADR-0059): the headless run emits
        /// one JSON object per line instead of the plain console stream.
        json: bool,
        /// Whether `--managed` was given (ADR-0058): the daemon is under a process
        /// manager (the systemd unit sets it in `ExecStart`), so it may sweep its own
        /// cgroup empty as its last act. Off for every dev / test / manual run — the
        /// explicit, non-inherited guard that keeps the sweep from ever firing for a
        /// transient `afkd`.
        managed: bool,
    },
    /// Offline validation (ADR-0010): load + construct the config and report,
    /// without starting the supervisor. `None` ⇒ the default `afkd.conf`;
    /// `Some(path)` ⇒ validate the config at `path`.
    Validate(Option<String>),
    /// Host-readiness diagnosis (ADR-0014): `validate` plus a readiness pass —
    /// load + construct the config, then ask whether this host can run it. Takes
    /// the same optional positional `PATH` as `validate`. `None` ⇒ the default
    /// `afkd.conf`; `Some(path)` ⇒ the config at `path`.
    Doctor(Option<String>),
    /// Query a running daemon's status (ADR-0059): read the per-home status snapshot
    /// and the run-lock, and report liveness + per-service state. Takes no positional
    /// (the snapshot is per-home, not per-config).
    Status,
    /// Attach the live dashboard to a running daemon (ADR-0060 §1/§7): the `afkd top`
    /// client. Takes **one optional** positional `<host[:port]>` — the TCP endpoint to attach
    /// to, its port defaulting to 8788; `None` ⇒ the local UDS (or the client
    /// `top { endpoint }` default). Takes no `--log-format` (run-only) and refuses a
    /// surplus second positional.
    Top {
        /// The optional `<host[:port]>` TCP endpoint; `None` ⇒ local UDS / configured default.
        endpoint: Option<String>,
    },
    /// Bulk-unpack every compiled-in bundled skill into `~/.config/afkd/skills` (ADR-0062
    /// amendment). A flat single-word command like `status`: takes no positional and
    /// no `--log-format`; a surplus positional or unknown flag refuses.
    UnpackSkills,
    /// Render a completed run's tree from its persisted `trace.jsonl`, **offline** (no
    /// daemon, no socket; ADR-0068 decision 5). Takes **one optional** positional — a
    /// `trace.jsonl` path, a run directory, or a `<service>/<run>` under
    /// `~/.local/share/afkd/runs`;
    /// `None` prints a usage line and exits 2. Takes no `--log-format` (run-only) and
    /// refuses a surplus second positional, like `validate`.
    Trace(Option<String>),
    /// One or more switches (or a surplus positional) we do not recognize; refuse
    /// with the offenders.
    Unrecognized(Vec<String>),
}

/// The command word chosen during parsing, before its positional is resolved.
/// An internal classification step toward the public [`Route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// Offline validation (`validate`).
    Validate,
    /// Host-readiness diagnosis (`doctor`).
    Doctor,
    /// Running-daemon status query (`status`).
    Status,
    /// Live-dashboard client attaching to a running daemon (`top`, ADR-0060).
    Top,
    /// Bulk-unpack the bundled skills into `~/.config/afkd/skills` (`unpack-skills`, ADR-0062
    /// amendment).
    UnpackSkills,
    /// Render a past run's tree from its `trace.jsonl` offline (`trace`, ADR-0068).
    Trace,
}

/// Parse the process arguments into a [`Route`].
pub(crate) fn parse() -> Result<Route> {
    parse_from(lexopt::Parser::from_env())
}

/// Parse from an explicit `lexopt` parser (used by tests).
fn parse_from(mut parser: lexopt::Parser) -> Result<Route> {
    let mut help = false;
    let mut version = false;
    // The single chosen command word, if any. Only the FIRST bare value is
    // classified as a command (`validate`/`doctor`/`status`/`top`/`unpack-skills`/
    // `trace`); `None` ⇒ the implicit run (ADR-0029). A later command-looking word is
    // just a positional or a surplus, never a second command.
    let mut command: Option<Command> = None;
    // Whether the first bare value has been seen yet — the reserved-word-wins rule
    // (ADR-0029) only applies to that first value.
    let mut first_value_seen = false;
    // The one optional positional argument. Kept generic at parse time — who may consume
    // it is decided below, once the command word is known: the implicit run / `validate`
    // / `doctor` / `trace` take it as their `PATH`, `top` as its `<ip:port>` endpoint,
    // and `status` / `unpack-skills` take none, so a value there is a surplus refusal.
    let mut positional: Option<String> = None;
    // The `--log-format` flag (ADR-0059), run-only: `console` (default) or `json`.
    // `seen` records that the flag was given, by its canonical `--log-format` name —
    // which is what the command-word misuse refusal prints, whichever form was typed;
    // `json` is the resolved choice. A missing value refuses with that same canonical
    // name; an unknown value refuses with the offending `--log-format=<value>` token.
    let mut log_format_seen: Option<String> = None;
    let mut json = false;
    // The `--managed` flag (ADR-0058), run-only: this daemon is under a process
    // manager and may sweep its own cgroup empty at exit. `seen` records it for the
    // subcommand misuse refusal; `managed` is the resolved choice.
    let mut managed_seen = false;
    let mut managed = false;
    let mut unrecognized: Vec<String> = Vec::new();

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => help = true,
            Short('V') | Long("version") => version = true,
            Long("log-format") => {
                log_format_seen = Some("--log-format".to_string());
                // The flag's value (`--log-format json` or `--log-format=json`). A
                // missing value is the flag's own misuse: refuse by the flag name, never
                // the half-formed `--log-format=` token the operator never typed. The
                // flag is already an offender here, so clear `seen` — a command word must
                // not name it a second time. (An unknown *value* still names both: the
                // value token and the run-only misuse are two different faults.) The `Err`
                // arm must not use `?`: propagating lexopt's error would turn a usage
                // refusal (exit 2) into the generic unexpected-error banner (exit 1).
                match parser.value() {
                    Ok(value) => match value.to_string_lossy().as_ref() {
                        "json" => json = true,
                        "console" => json = false,
                        other => unrecognized.push(format!("--log-format={other}")),
                    },
                    Err(_) => {
                        unrecognized.push("--log-format".to_string());
                        log_format_seen = None;
                    }
                }
            }
            Long("managed") => {
                managed_seen = true;
                managed = true;
            }
            Value(val) => {
                let word = val.to_string_lossy().into_owned();
                if !first_value_seen {
                    // First-word-wins (ADR-0029): the first bare value is a reserved
                    // command word, or — for anything else — the positional config
                    // PATH for the implicit run (the `./validate` escape hatch and the
                    // typo-runs consequence).
                    first_value_seen = true;
                    match word.as_str() {
                        "validate" => command = Some(Command::Validate),
                        "doctor" => command = Some(Command::Doctor),
                        "status" => command = Some(Command::Status),
                        "top" => command = Some(Command::Top),
                        "unpack-skills" => command = Some(Command::UnpackSkills),
                        "trace" => command = Some(Command::Trace),
                        _ => positional = Some(word),
                    }
                } else if positional.is_none() {
                    // A later value fills the one PATH slot if still empty …
                    positional = Some(word);
                } else {
                    // … otherwise it is a surplus second positional ⇒ unrecognized.
                    unrecognized.push(word);
                }
            }
            Short(c) => unrecognized.push(format!("-{c}")),
            Long(name) => unrecognized.push(format!("--{name}")),
        }
    }

    // `--log-format` is valid for the implicit run (no command word, ADR-0059/0029);
    // with **any** command word it is unrecognized input, refused with the flag name.
    if matches!(
        command,
        Some(
            Command::Validate
                | Command::Doctor
                | Command::Status
                | Command::Top
                | Command::UnpackSkills
                | Command::Trace
        )
    ) {
        // The offender **this block** names is the canonical flag name, never the value
        // form the operator typed: `validate --log-format=json` refuses with
        // `--log-format`. (An unknown value adds its own `--log-format=<value>` token
        // in-loop; that is the second of the two faults, not this one.)
        if let Some(flag) = log_format_seen {
            unrecognized.push(flag);
        }
        // `--managed` is likewise run-only (it governs the daemon's exit-time cgroup
        // sweep): with any command word it is unrecognized input.
        if managed_seen {
            unrecognized.push("--managed".to_string());
        }
    }
    // `status` and `unpack-skills` take no positional (both act on the per-home tree, not
    // a config file): a value after either is a surplus refusal. (`top` DOES take one
    // optional `<ip:port>` positional, §7.)
    if matches!(command, Some(Command::Status | Command::UnpackSkills)) {
        if let Some(surplus) = positional.take() {
            unrecognized.push(surplus);
        }
    }

    // Unrecognized input refuses, regardless of any valid words alongside it.
    if !unrecognized.is_empty() {
        return Ok(Route::Unrecognized(unrecognized));
    }
    if help {
        return Ok(Route::Help);
    }
    if version {
        return Ok(Route::Version);
    }
    match command {
        // No command word ⇒ the implicit run (ADR-0029), carrying its optional PATH.
        None => Ok(Route::Run {
            path: positional,
            json,
            managed,
        }),
        Some(Command::Validate) => Ok(Route::Validate(positional)),
        // `doctor` mirrors `validate`'s optional-PATH handling exactly.
        Some(Command::Doctor) => Ok(Route::Doctor(positional)),
        // `status` carries no positional (surplus already refused above).
        Some(Command::Status) => Ok(Route::Status),
        // `top` takes one optional `<ip:port>` positional (§7): the TCP endpoint, or `None`
        // for the local UDS / configured default. A surplus second positional refused above.
        Some(Command::Top) => Ok(Route::Top {
            endpoint: positional,
        }),
        // `unpack-skills` carries no positional (surplus already refused above).
        Some(Command::UnpackSkills) => Ok(Route::UnpackSkills),
        // `trace` takes one optional positional (a `trace.jsonl` path / run dir /
        // `<service>/<run>`), like `validate`; a surplus second positional refused above.
        Some(Command::Trace) => Ok(Route::Trace(positional)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(args: &[&str]) -> Route {
        let parser = lexopt::Parser::from_iter(std::iter::once("afkd").chain(args.iter().copied()));
        parse_from(parser).unwrap()
    }

    #[test]
    fn no_args_routes_bare_run() {
        // ADR-0029: a bare `afkd` classifies as the implicit run with no path. The
        // parser stays a pure classifier.
        assert_eq!(
            route(&[]),
            Route::Run {
                path: None,
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn run_word_is_now_a_positional_path() {
        // ADR-0029/ADR-0069: `run` is no longer a reserved word (the deprecated alias
        // was removed), so the bare word `run` falls to the implicit run's config PATH
        // — afkd will try to load a file named `run` and fault on load.
        assert_eq!(
            route(&["run"]),
            Route::Run {
                path: Some("run".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn dash_i_is_now_an_unrecognized_switch() {
        // ADR-0060 [D3] hard removal: `-i`/`--interactive` no longer selects a TUI
        // backend — the live dashboard is the separate `afkd top` client. The flag
        // falls through to the generic unknown-switch arm and refuses (exit 2 via
        // `main`), even with the implicit run.
        assert_eq!(route(&["-i"]), Route::Unrecognized(vec!["-i".into()]));
        assert_eq!(
            route(&["--interactive"]),
            Route::Unrecognized(vec!["--interactive".into()])
        );
    }

    #[test]
    fn log_format_json_sets_the_json_flag() {
        // `--log-format=json` (and the space form) route the implicit run with `json:
        // true`; `console` (or absence) is `json: false`. Composes with a PATH.
        assert_eq!(
            route(&["--log-format=json"]),
            Route::Run {
                path: None,
                json: true,
                managed: false
            }
        );
        assert_eq!(
            route(&["--log-format", "json", "other.conf"]),
            Route::Run {
                path: Some("other.conf".into()),
                json: true,
                managed: false
            }
        );
        assert_eq!(
            route(&["--log-format=console"]),
            Route::Run {
                path: None,
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn unknown_log_format_value_refuses() {
        // An unrecognized `--log-format` value refuses with the offending token.
        assert_eq!(
            route(&["--log-format=xml"]),
            Route::Unrecognized(vec!["--log-format=xml".into()])
        );
    }

    #[test]
    fn a_log_format_with_no_value_refuses_by_the_flag_name() {
        // A trailing `--log-format` has no value at all. The refusal names the flag the
        // operator actually typed — never the half-formed `--log-format=` token — and
        // names it exactly once, even behind a command word that would otherwise add
        // its own run-only misuse for the same flag.
        assert_eq!(
            route(&["--log-format"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["validate", "--log-format"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
    }

    #[test]
    fn log_format_is_rejected_with_validate_and_doctor() {
        // `--log-format` is run-only, like `-i`: with a read-only diagnostic it is
        // unrecognized, refused with the flag name.
        assert_eq!(
            route(&["validate", "--log-format=json"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["doctor", "--log-format=console"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
    }

    #[test]
    fn managed_flag_sets_the_managed_bool_on_the_run() {
        // ADR-0058: `--managed` marks the daemon as process-manager-supervised, so it
        // may sweep its own cgroup at exit. It is run-only and composes with a PATH and
        // `--log-format`; a bare `afkd` is `managed: false`.
        assert_eq!(
            route(&["--managed"]),
            Route::Run {
                path: None,
                json: false,
                managed: true
            }
        );
        assert_eq!(
            route(&["--managed", "--log-format=json", "other.conf"]),
            Route::Run {
                path: Some("other.conf".into()),
                json: true,
                managed: true
            }
        );
    }

    #[test]
    fn managed_is_rejected_with_a_command_word() {
        // `--managed` is run-only, like `--log-format`: with a subcommand it is
        // unrecognized input, refused with the flag name.
        assert_eq!(
            route(&["validate", "--managed"]),
            Route::Unrecognized(vec!["--managed".into()])
        );
        assert_eq!(
            route(&["top", "--managed"]),
            Route::Unrecognized(vec!["--managed".into()])
        );
    }

    #[test]
    fn validate_word_with_no_path_defaults() {
        assert_eq!(route(&["validate"]), Route::Validate(None));
    }

    #[test]
    fn validate_word_with_path_carries_it() {
        assert_eq!(
            route(&["validate", "other.conf"]),
            Route::Validate(Some("other.conf".into()))
        );
    }

    #[test]
    fn status_word_routes_to_status() {
        // ADR-0059: `status` queries a running daemon; it takes no positional.
        assert_eq!(route(&["status"]), Route::Status);
    }

    #[test]
    fn status_with_a_positional_is_unrecognized() {
        // The status snapshot is per-home, not per-config — a value after `status` is a
        // surplus refusal.
        assert_eq!(
            route(&["status", "x.conf"]),
            Route::Unrecognized(vec!["x.conf".into()])
        );
    }

    #[test]
    fn top_word_routes_to_top() {
        // ADR-0060: `top` attaches the live dashboard to a running daemon; with no positional
        // it targets the local UDS (or the configured `top { endpoint }`).
        assert_eq!(route(&["top"]), Route::Top { endpoint: None });
    }

    #[test]
    fn top_takes_an_optional_endpoint_positional() {
        // The §7 `<ip:port>` is the optional TCP endpoint: it fills `endpoint`.
        assert_eq!(
            route(&["top", "1.2.3.4:9999"]),
            Route::Top {
                endpoint: Some("1.2.3.4:9999".into())
            }
        );
    }

    #[test]
    fn top_with_two_positionals_is_unrecognized() {
        // At most one positional `<ip:port>`; a surplus second value refuses, like `validate`.
        assert_eq!(
            route(&["top", "1.2.3.4:9999", "extra"]),
            Route::Unrecognized(vec!["extra".into()])
        );
    }

    #[test]
    fn top_rejects_the_run_only_flags() {
        // `-i` and `--log-format` are run-only; with the `top` client they are
        // unrecognized — `-i` refused by the spelling typed, `--log-format` by its
        // canonical flag name (so the `=json` form refuses as bare `--log-format`).
        assert_eq!(
            route(&["top", "-i"]),
            Route::Unrecognized(vec!["-i".into()])
        );
        assert_eq!(
            route(&["top", "--log-format=json"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
    }

    #[test]
    fn unpack_skills_word_routes_to_unpack_skills() {
        // ADR-0062 amendment: a flat single-word command like `status`.
        assert_eq!(route(&["unpack-skills"]), Route::UnpackSkills);
    }

    #[test]
    fn unpack_skills_with_a_positional_is_unrecognized() {
        // `unpack-skills` acts on the per-home skills tree, not a config file — a value
        // after it is a surplus refusal (like `status`).
        assert_eq!(
            route(&["unpack-skills", "x.conf"]),
            Route::Unrecognized(vec!["x.conf".into()])
        );
    }

    #[test]
    fn unpack_skills_rejects_the_run_only_flags() {
        // `--log-format` is run-only; with `unpack-skills` it is unrecognized.
        assert_eq!(
            route(&["unpack-skills", "--log-format=json"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["unpack-skills", "--bogus"]),
            Route::Unrecognized(vec!["--bogus".into()])
        );
    }

    #[test]
    fn trace_word_with_a_path_carries_it() {
        // ADR-0068: `afkd trace <path>` renders a past run's tree offline from its
        // `trace.jsonl` — one optional positional, like `validate`.
        assert_eq!(
            route(&["trace", "run/trace.jsonl"]),
            Route::Trace(Some("run/trace.jsonl".into()))
        );
    }

    #[test]
    fn trace_word_with_no_path_is_none() {
        // A bare `afkd trace` carries no positional; `main` prints a usage line (exit 2).
        assert_eq!(route(&["trace"]), Route::Trace(None));
    }

    #[test]
    fn trace_with_two_positionals_is_unrecognized() {
        // At most one positional; a surplus refuses, like `validate`.
        assert_eq!(
            route(&["trace", "a", "b"]),
            Route::Unrecognized(vec!["b".into()])
        );
    }

    #[test]
    fn trace_rejects_the_run_only_log_format_flag() {
        // `--log-format` is run-only; with `trace` it is unrecognized input.
        assert_eq!(
            route(&["trace", "--log-format=json"]),
            Route::Unrecognized(vec!["--log-format".into()])
        );
    }

    #[test]
    fn doctor_word_with_no_path_defaults() {
        assert_eq!(route(&["doctor"]), Route::Doctor(None));
    }

    #[test]
    fn doctor_word_with_path_carries_it() {
        assert_eq!(
            route(&["doctor", "other.conf"]),
            Route::Doctor(Some("other.conf".into()))
        );
    }

    #[test]
    fn doctor_with_two_paths_is_unrecognized() {
        // Like `validate`: at most one positional PATH; a surplus refuses.
        assert_eq!(
            route(&["doctor", "a.conf", "b.conf"]),
            Route::Unrecognized(vec!["b.conf".into()])
        );
    }

    #[test]
    fn a_second_command_word_is_unrecognized() {
        // At most one command word per invocation (ADR-0003): a second command word is
        // never a second command. As the first free positional it *is* the PATH —
        // `validate doctor` validates a file named `doctor` — and only past a filled
        // PATH slot does it refuse (the second assertion).
        assert_eq!(
            route(&["validate", "doctor"]),
            Route::Validate(Some("doctor".into()))
        );
        // And a known command word given as the second positional past the PATH
        // refuses outright.
        assert_eq!(
            route(&["validate", "a.conf", "doctor"]),
            Route::Unrecognized(vec!["doctor".into()])
        );
    }

    #[test]
    fn validate_with_two_paths_is_unrecognized() {
        // At most one positional PATH; a surplus is a usage refusal.
        assert_eq!(
            route(&["validate", "a.conf", "b.conf"]),
            Route::Unrecognized(vec!["b.conf".into()])
        );
    }

    #[test]
    fn bare_path_runs_that_config() {
        // ADR-0029: a lone non-reserved value is the implicit run's config PATH.
        assert_eq!(
            route(&["other.conf"]),
            Route::Run {
                path: Some("other.conf".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn path_qualifier_runs_a_file_named_validate() {
        // ADR-0029 escape hatch: only the BARE word `validate` is reserved, so a
        // path-qualified `./validate` is an ordinary config PATH for the run.
        assert_eq!(
            route(&["./validate"]),
            Route::Run {
                path: Some("./validate".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn two_bare_positionals_refuse() {
        // ADR-0029: at most one PATH for the implicit run; a surplus refuses.
        assert_eq!(
            route(&["a.conf", "b.conf"]),
            Route::Unrecognized(vec!["b.conf".into()])
        );
    }

    #[test]
    fn help_flags_are_help() {
        assert_eq!(route(&["--help"]), Route::Help);
        assert_eq!(route(&["-h"]), Route::Help);
    }

    #[test]
    fn help_word_is_treated_as_a_path() {
        // ADR-0029: `help` is not a reserved word — only `-h`/`--help` ask for help,
        // so a bare `help` is the implicit run's config PATH.
        assert_eq!(
            route(&["help"]),
            Route::Run {
                path: Some("help".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn version_flags_are_version() {
        assert_eq!(route(&["--version"]), Route::Version);
        assert_eq!(route(&["-V"]), Route::Version);
    }

    #[test]
    fn unknown_word_is_treated_as_a_path() {
        // ADR-0029: a non-reserved typo is the implicit run's config PATH (it will
        // fault on load), NOT a usage refusal.
        assert_eq!(
            route(&["frobnicate"]),
            Route::Run {
                path: Some("frobnicate".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn unknown_switch_is_unrecognized() {
        assert_eq!(
            route(&["--bogus"]),
            Route::Unrecognized(vec!["--bogus".into()])
        );
        assert_eq!(route(&["-z"]), Route::Unrecognized(vec!["-z".into()]));
    }

    #[test]
    fn unrecognized_wins_over_valid_words() {
        // A refusal takes precedence even when a valid PATH word is also present. Here
        // `run` is an ordinary positional PATH (ADR-0029), so the unknown *switch* is
        // the sole offender and refuses.
        assert_eq!(
            route(&["run", "--bogus"]),
            Route::Unrecognized(vec!["--bogus".into()])
        );
    }
}
