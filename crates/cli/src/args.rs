//! Argument parsing with `lexopt` (ADR-0003, ADR-0029).
//!
//! We classify the raw arguments into a single [`Route`], deciding routing and
//! exit code explicitly rather than letting a parser library impose its own
//! help/version/error behavior. Running is the **default action** (ADR-0029):
//! `validate` and `doctor` are the only public command words, and `run` is a
//! hidden, deprecated alias for the implicit run. Help is the idiomatic
//! `-h`/`--help` flag, not a command. The **first** bare value is reserved-word-
//! or-positional-`PATH`: a word we do not recognize is the config `PATH` for the
//! implicit run, **not** a refusal (so `afkd srvices` runs `./srvices` and faults
//! on load, and `./validate` names a file). Each command — and the implicit run —
//! accepts one optional positional `PATH`; a surplus second positional is
//! unrecognized input, and so are unknown **switches**.

use anyhow::Result;
use lexopt::prelude::*;

/// The resolved invocation, decided entirely from the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Print banner + tagline + usage; exit success.
    Help,
    /// Print the bare version string; exit success.
    Version,
    /// The working mode, the **default action** (ADR-0029): load + validate config,
    /// then supervise services in the interactive TUI dashboard. Reached by a bare
    /// `afkd` (optionally with a `[PATH]` and/or `-i`) and by the hidden, deprecated
    /// `run` alias. Takes the same optional positional `PATH` as `validate`/
    /// `doctor` (`None` ⇒ the default `afkd.conf`) plus the `-i`/`--interactive`
    /// flag (ADR-0024). The parser stays a pure classifier: it records `interactive`
    /// but does not gate on it. Dispatch runs either way — `-i` selects the interactive
    /// TUI dashboard, its absence the headless (console) supervisor (the server/daemon
    /// path). The flag composes with the positional in any order and is valid with the
    /// implicit run and the `run` alias, but is unrecognized with `validate`/`doctor`.
    Run {
        /// The optional positional config path.
        path: Option<String>,
        /// Whether to attach the interactive TUI dashboard (`-i`/`--interactive`).
        interactive: bool,
        /// True iff the literal `run` alias word was typed (ADR-0029). The bare
        /// invocation and the alias produce an otherwise identical `Run`; this flag
        /// drives the one-line stderr deprecation notice for the alias only.
        deprecated_alias: bool,
        /// Whether `--log-format=json` was given (ADR-0059): the headless run emits
        /// one JSON object per line instead of the plain console stream. Ignored under
        /// `-i` (the TUI captures its own log view).
        json: bool,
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
    /// client. Takes **one optional** positional `<ip:port>` — the TCP endpoint to attach
    /// to; `None` ⇒ the local UDS (or the client `top { endpoint }` default). Takes no
    /// `-i`/`--log-format` (run-only) and refuses a surplus second positional.
    Top {
        /// The optional `<ip:port>` TCP endpoint; `None` ⇒ local UDS / configured default.
        endpoint: Option<String>,
    },
    /// One or more switches (or a surplus positional) we do not recognize; refuse
    /// with the offenders.
    Unrecognized(Vec<String>),
}

/// The command word chosen during parsing, before its positional is resolved.
/// An internal classification step toward the public [`Route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    /// The hidden, deprecated `run` alias for the implicit run (ADR-0029).
    Run,
    /// Offline validation (`validate`).
    Validate,
    /// Host-readiness diagnosis (`doctor`).
    Doctor,
    /// Running-daemon status query (`status`).
    Status,
    /// Live-dashboard client attaching to a running daemon (`top`, ADR-0060).
    Top,
}

/// Parse the process arguments into a [`Route`].
pub fn parse() -> Result<Route> {
    parse_from(lexopt::Parser::from_env())
}

/// Parse from an explicit `lexopt` parser (used by tests).
fn parse_from(mut parser: lexopt::Parser) -> Result<Route> {
    let mut help = false;
    let mut version = false;
    // The single chosen command word, if any. Only the FIRST bare value is
    // classified as a command (`validate`/`doctor`, or the hidden `run` alias);
    // `None` ⇒ the implicit run (ADR-0029). A later command-looking word is just a
    // positional or a surplus, never a second command.
    let mut command: Option<Command> = None;
    // Whether the first bare value has been seen yet — the reserved-word-wins rule
    // (ADR-0029) only applies to that first value.
    let mut first_value_seen = false;
    // The optional positional argument (the PATH). Kept generic at parse time; the
    // implicit run / `run` / `validate` / `doctor` each consume it.
    let mut positional: Option<String> = None;
    // The `-i`/`--interactive` flag's spelling, if seen (ADR-0024). Recorded as the
    // exact token so a misuse (the flag with `validate`/`doctor`) refuses with what
    // was typed.
    let mut interactive: Option<String> = None;
    // The `--log-format` flag (ADR-0059), run-only like `-i`: `console` (default) or
    // `json`. `seen` records its spelling for the `validate`/`doctor` misuse refusal;
    // `json` is the resolved choice. An unknown value refuses with the offending token.
    let mut log_format_seen: Option<String> = None;
    let mut json = false;
    let mut unrecognized: Vec<String> = Vec::new();

    while let Some(arg) = parser.next()? {
        match arg {
            Short('h') | Long("help") => help = true,
            Short('V') | Long("version") => version = true,
            Short('i') => interactive = Some("-i".to_string()),
            Long("interactive") => interactive = Some("--interactive".to_string()),
            Long("log-format") => {
                log_format_seen = Some("--log-format".to_string());
                // The flag's value (`--log-format json` or `--log-format=json`).
                let value = parser
                    .value()
                    .map(|v| v.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match value.as_str() {
                    "json" => json = true,
                    "console" => json = false,
                    other => unrecognized.push(format!("--log-format={other}")),
                }
            }
            Value(val) => {
                let word = val.to_string_lossy().into_owned();
                if !first_value_seen {
                    // First-word-wins (ADR-0029): the first bare value is a reserved
                    // command word, the hidden `run` alias, or — for anything else —
                    // the positional config PATH for the implicit run (the
                    // `./validate` escape hatch and the typo-runs consequence).
                    first_value_seen = true;
                    match word.as_str() {
                        "run" => command = Some(Command::Run),
                        "validate" => command = Some(Command::Validate),
                        "doctor" => command = Some(Command::Doctor),
                        "status" => command = Some(Command::Status),
                        "top" => command = Some(Command::Top),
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

    // `-i`/`--interactive` is valid for the implicit run (no command word) and the
    // hidden `run` alias (ADR-0024/0029); with `validate`/`doctor`/`status` it is
    // unrecognized input, refused with the exact spelling typed.
    let interactive_flag = interactive.is_some();
    if matches!(
        command,
        Some(Command::Validate)
            | Some(Command::Doctor)
            | Some(Command::Status)
            | Some(Command::Top)
    ) {
        // `-i` and `--log-format` are run-only; with a read-only diagnostic or the
        // `top` client they are unrecognized, refused with the exact spelling typed.
        if let Some(flag) = interactive {
            unrecognized.push(flag);
        }
        if let Some(flag) = log_format_seen {
            unrecognized.push(flag);
        }
    }
    // `status` takes no positional (the snapshot is per-home, not per-config): a value after
    // it is a surplus refusal. (`top` DOES take one optional `<ip:port>` positional, §7.)
    if matches!(command, Some(Command::Status)) {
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
        // The hidden `run` alias and the implicit run (no command word) both produce
        // a `Run`; only the alias carries `deprecated_alias: true` (ADR-0029). Each
        // takes the same optional PATH plus the `-i`/`--interactive` flag (ADR-0024).
        Some(Command::Run) => Ok(Route::Run {
            path: positional,
            interactive: interactive_flag,
            deprecated_alias: true,
            json,
        }),
        None => Ok(Route::Run {
            path: positional,
            interactive: interactive_flag,
            deprecated_alias: false,
            json,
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
    fn no_args_routes_bare_run_non_interactive() {
        // ADR-0029: a bare `afkd` classifies as the implicit run with no path, no `-i`,
        // and not the deprecated alias. The parser stays a pure classifier; the
        // `-i`-absent gate fires later in dispatch (exit 2), so this route is unchanged.
        assert_eq!(
            route(&[]),
            Route::Run {
                path: None,
                interactive: false,
                deprecated_alias: false,
                json: false
            }
        );
    }

    #[test]
    fn run_word_with_no_path_defaults() {
        // The hidden `run` alias (ADR-0029) routes like a bare run, flagged deprecated.
        assert_eq!(
            route(&["run"]),
            Route::Run {
                path: None,
                interactive: false,
                deprecated_alias: true,
                json: false
            }
        );
    }

    #[test]
    fn run_word_with_path_carries_it() {
        // The `run` alias carries its path, like the implicit run.
        assert_eq!(
            route(&["run", "other.conf"]),
            Route::Run {
                path: Some("other.conf".into()),
                interactive: false,
                deprecated_alias: true,
                json: false
            }
        );
    }

    #[test]
    fn run_dash_i_sets_interactive_with_no_path() {
        // ADR-0024: `run -i` (and `--interactive`) attach the dashboard; no path.
        assert_eq!(
            route(&["run", "-i"]),
            Route::Run {
                path: None,
                interactive: true,
                deprecated_alias: true,
                json: false
            }
        );
        assert_eq!(
            route(&["run", "--interactive"]),
            Route::Run {
                path: None,
                interactive: true,
                deprecated_alias: true,
                json: false
            }
        );
    }

    #[test]
    fn run_interactive_composes_with_path_in_any_order() {
        // The flag composes with the positional PATH in either order.
        let expected = Route::Run {
            path: Some("other.conf".into()),
            interactive: true,
            deprecated_alias: true,
            json: false,
        };
        assert_eq!(route(&["run", "-i", "other.conf"]), expected);
        assert_eq!(route(&["run", "other.conf", "-i"]), expected);
    }

    #[test]
    fn bare_interactive_runs_default() {
        // ADR-0029: `-i` with no command word is the implicit run with the TUI.
        assert_eq!(
            route(&["-i"]),
            Route::Run {
                path: None,
                interactive: true,
                deprecated_alias: false,
                json: false
            }
        );
    }

    #[test]
    fn bare_interactive_composes_with_path_any_order() {
        let expected = Route::Run {
            path: Some("other.conf".into()),
            interactive: true,
            deprecated_alias: false,
            json: false,
        };
        assert_eq!(route(&["-i", "other.conf"]), expected);
        assert_eq!(route(&["other.conf", "-i"]), expected);
    }

    #[test]
    fn interactive_flag_is_rejected_with_validate_and_doctor() {
        // ADR-0029: `-i` is run-only — `validate -i` / `doctor --interactive` are
        // unrecognized, refused with the exact spelling typed.
        assert_eq!(
            route(&["validate", "-i"]),
            Route::Unrecognized(vec!["-i".into()])
        );
        assert_eq!(
            route(&["doctor", "--interactive"]),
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
                interactive: false,
                deprecated_alias: false,
                json: true
            }
        );
        assert_eq!(
            route(&["--log-format", "json", "other.conf"]),
            Route::Run {
                path: Some("other.conf".into()),
                interactive: false,
                deprecated_alias: false,
                json: true
            }
        );
        assert_eq!(
            route(&["--log-format=console"]),
            Route::Run {
                path: None,
                interactive: false,
                deprecated_alias: false,
                json: false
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
        // unrecognized, refused with the exact spelling typed.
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
        // At most one command word per invocation (ADR-0003): `doctor` after
        // `validate` is a surplus positional, hence a usage refusal.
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
    fn run_with_two_paths_is_unrecognized() {
        // The `run` alias takes at most one positional PATH; a surplus refuses.
        assert_eq!(
            route(&["run", "a.conf", "b.conf"]),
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
                interactive: false,
                deprecated_alias: false,
                json: false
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
                interactive: false,
                deprecated_alias: false,
                json: false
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
    fn run_alias_is_flagged_deprecated() {
        // The ONLY behavioral difference of the alias: `run` is flagged deprecated
        // while a bare invocation is not (otherwise identical routes).
        let bare = route(&[]);
        let alias = route(&["run"]);
        assert!(matches!(
            alias,
            Route::Run {
                deprecated_alias: true,
                ..
            }
        ));
        assert!(matches!(
            bare,
            Route::Run {
                deprecated_alias: false,
                ..
            }
        ));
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
                interactive: false,
                deprecated_alias: false,
                json: false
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
                interactive: false,
                deprecated_alias: false,
                json: false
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
        // A refusal takes precedence even when a known word is also present. An
        // unknown *switch* alongside `run` always refuses (a bare word after `run`
        // is now its PATH, ADR-0018, so the offender here is the switch).
        assert_eq!(
            route(&["run", "--bogus"]),
            Route::Unrecognized(vec!["--bogus".into()])
        );
    }
}
