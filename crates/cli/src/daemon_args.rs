//! The daemon's argument parsing with `lexopt` (ADR-0029): `afkd` is the daemon alone, so its
//! words classify into one [`DaemonRoute`]: help, the version, the run (a bare `afkd` or
//! `afkd PATH`, with `--managed` and `--log-format`) or `tool-proxy`. Every word and flag that
//! is afk's is refused with exit 2 and the hint `afk <word>`: a refusal, not an alias
//! (ADR-0069). The helper modes the daemon re-executes into, `jail-net`, `jail-connect` and
//! `jail-eval`, are taken before any parse and never reach it.

use std::ffi::OsString;

use anyhow::Result;
use lexopt::prelude::*;

use crate::args::{bare, is_command_word, log_format_is_json};

/// The invocation of the daemon, decided entirely from the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DaemonRoute {
    /// Prints the daemon's banner, usage and the pointer to afk.
    Help,
    /// Prints the version string, with the commit on a nightly release binary.
    Version,
    /// The working mode, reached by a bare `afkd [PATH]`: load and validate config, then
    /// supervise headlessly.
    Run {
        path: Option<String>,
        /// Whether `--log-format=json` was given.
        json: bool,
        /// Whether `--managed` was given: the daemon is under a process manager and may sweep
        /// its own cgroup empty as its last act. Never inherited, so a transient `afkd` never
        /// sweeps.
        managed: bool,
    },
    /// The bridge an agent's CLI starts to reach the procs it was given as tools, over the
    /// tool server's socket; `None` is a usage refusal.
    ToolProxy(Option<String>),
    /// Words or flags the daemon does not take, refused with the offenders.
    Unrecognized {
        words: Vec<String>,
        /// What to type instead, the `→` line under the refusal; `None` for a plain refusal.
        hint: Option<String>,
    },
}

/// Parses the process arguments `words`, the program name left off, into a [`DaemonRoute`].
pub(crate) fn parse(words: Vec<OsString>) -> Result<DaemonRoute> {
    parse_from(lexopt::Parser::from_args(words))
}

/// The words after a refused afk command word are the call's own, so they are not offenders of
/// their own: `afkd stop web` is refused as `stop`, whose hint is `afk stop`.
fn parse_from(mut parser: lexopt::Parser) -> Result<DaemonRoute> {
    let mut help = false;
    let mut version = false;
    let mut json = false;
    let mut managed = false;
    // `--log-format` seen and valid, for the refusal beside `tool-proxy`, which has no log.
    let mut log_format_seen = false;
    // The first bare value: `tool-proxy`, or the config PATH.
    let mut first: Option<String> = None;
    let mut tool_proxy = false;
    // The socket `tool-proxy` is given.
    let mut socket: Option<String> = None;
    // An afk command word was named: whatever follows it is that command's own.
    let mut afk_command = false;
    let mut unrecognized: Vec<String> = Vec::new();
    // The first `→` line a refusal has; the first offender is the one a person fixes first.
    let mut hint: Option<String> = None;
    // `-v` or `--verbose`, which belongs to a script.
    let mut verbose = false;

    loop {
        let arg = match parser.next() {
            Ok(Some(arg)) => arg,
            Ok(None) => break,
            // Only a short option reaches here, as in `-h=x`: its word as typed replaces the
            // bare entry the unknown short just made.
            Err(lexopt::Error::UnexpectedValue { option, value }) => {
                if unrecognized.last() == Some(&option) {
                    unrecognized.pop();
                }
                unrecognized.push(format!("{option}={}", value.to_string_lossy()));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        match arg {
            Short('h') => help = true,
            Long("help") => help |= bare(&mut parser, "--help", &mut unrecognized),
            Short('V') => version = true,
            Long("version") => version |= bare(&mut parser, "--version", &mut unrecognized),
            Long("managed") => managed |= bare(&mut parser, "--managed", &mut unrecognized),
            Long("log-format") => {
                // A bad or missing value is refused by the token as typed, with no `?` on the
                // error: lexopt's would become the unexpected-error banner (exit 1), not a
                // usage refusal (exit 2).
                if let Ok(value) = parser.value() {
                    let value = value.to_string_lossy();
                    if let Some(is_json) = log_format_is_json(&value) {
                        json = is_json;
                        log_format_seen = true;
                    } else {
                        unrecognized.push(format!("--log-format={value}"));
                    }
                } else {
                    unrecognized.push("--log-format".to_owned());
                }
            }
            // A script's option, which belongs to afk.
            Short('v') => {
                unrecognized.push("-v".to_owned());
                verbose = true;
            }
            Long("verbose") => {
                if bare(&mut parser, "--verbose", &mut unrecognized) {
                    unrecognized.push("--verbose".to_owned());
                }
                verbose = true;
            }
            // Every other flag of afk's, by name. The two that take a value take it, so the
            // value is not read as a path.
            Long(name @ ("install" | "key")) => {
                let flag = format!("--{name}");
                let installing = name == "install";
                let _ = parser.value();
                hint.get_or_insert_with(|| {
                    if installing {
                        "--install belongs to afk: afk --install FILE".to_owned()
                    } else {
                        "--key belongs to afk: afk cloud join --key KEY".to_owned()
                    }
                });
                unrecognized.push(flag);
            }
            Long(
                name @ ("abandon" | "check" | "yes" | "config" | "dry-run" | "nightly" | "stable"
                | "update"),
            ) => {
                let flag = format!("--{name}");
                if bare(&mut parser, &flag, &mut unrecognized) {
                    unrecognized.push(flag.clone());
                }
                hint.get_or_insert_with(|| format!("{flag} belongs to an afk command: afk --help"));
            }
            Value(val) => {
                let word = val.to_string_lossy().into_owned();
                // The same rule as afk's: an address or a DNS name never holds a `/`, while
                // `@scope/leaf` is an ordinary word.
                let selector = word.strip_prefix('@').filter(|_| !word.contains('/'));
                if selector.is_some() {
                    hint.get_or_insert_with(|| {
                        "name a daemon with afk: afk @host COMMAND".to_owned()
                    });
                    unrecognized.push(word);
                } else if afk_command {
                    // The refused command's own word.
                } else if first.is_none() && !tool_proxy {
                    if is_command_word(&word) {
                        afk_command = true;
                        hint.get_or_insert_with(|| format!("afk {word}"));
                        unrecognized.push(word);
                    } else if word == "tool-proxy" {
                        tool_proxy = true;
                    } else {
                        first = Some(word);
                    }
                } else if tool_proxy && socket.is_none() {
                    socket = Some(word);
                } else {
                    // A second path past the one, or a word past the socket.
                    unrecognized.push(word);
                }
            }
            Short(c) => unrecognized.push(format!("-{c}")),
            Long(name) => {
                let flag = format!("--{name}");
                if bare(&mut parser, &flag, &mut unrecognized) {
                    unrecognized.push(flag);
                }
            }
        }
    }

    // `tool-proxy` bridges bytes and has no config to run and no log to format.
    if tool_proxy {
        if managed {
            unrecognized.push("--managed".to_owned());
        }
        if log_format_seen {
            unrecognized.push("--log-format".to_owned());
        }
    }
    if verbose {
        hint = Some("-v belongs to a script: afk -v FILE [ARGS...]".to_owned());
    }
    if !unrecognized.is_empty() {
        return Ok(DaemonRoute::Unrecognized {
            words: unrecognized,
            hint,
        });
    }
    if help {
        return Ok(DaemonRoute::Help);
    }
    if version {
        return Ok(DaemonRoute::Version);
    }
    Ok(if tool_proxy {
        DaemonRoute::ToolProxy(socket)
    } else {
        DaemonRoute::Run {
            path: first,
            json,
            managed,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(args: &[&str]) -> DaemonRoute {
        let parser = lexopt::Parser::from_iter(std::iter::once("afkd").chain(args.iter().copied()));
        parse_from(parser).unwrap()
    }

    fn run(path: Option<&str>, json: bool, managed: bool) -> DaemonRoute {
        DaemonRoute::Run {
            path: path.map(str::to_owned),
            json,
            managed,
        }
    }

    fn refused(words: &[&str]) -> DaemonRoute {
        DaemonRoute::Unrecognized {
            words: words.iter().map(ToString::to_string).collect(),
            hint: None,
        }
    }

    fn hinted(words: &[&str], hint: &str) -> DaemonRoute {
        DaemonRoute::Unrecognized {
            words: words.iter().map(ToString::to_string).collect(),
            hint: Some(hint.to_owned()),
        }
    }

    #[test]
    fn every_accepted_argv_routes_where_the_manual_says() {
        // The run (ADR-0029): a lone non-reserved value is its PATH — a typo faults on load
        // rather than refusing, and `help` is no word — and only the BARE afk command word is
        // refused, so `./run` and `./@thing` name files. A `/`-bearing `@` word is a plugin
        // scope, never a target (ADR-0079 §2i), so it is a PATH too, as are the retired
        // `fire` and `force` (ADR-0069).
        let rows: Vec<(&[&str], DaemonRoute)> = vec![
            (&[], run(None, false, false)),
            (&["other.conf"], run(Some("other.conf"), false, false)),
            (&["frobnicate"], run(Some("frobnicate"), false, false)),
            (&["help"], run(Some("help"), false, false)),
            (&["./validate"], run(Some("./validate"), false, false)),
            (&["./run"], run(Some("./run"), false, false)),
            (&["./@thing"], run(Some("./@thing"), false, false)),
            (&["@a/b"], run(Some("@a/b"), false, false)),
            (&["fire"], run(Some("fire"), false, false)),
            // `--log-format` in both spellings (ADR-0059) and `--managed` (ADR-0058) compose
            // with each other and with a PATH.
            (
                &["--log-format", "json", "other.conf"],
                run(Some("other.conf"), true, false),
            ),
            (&["--log-format=console"], run(None, false, false)),
            (
                &["x.afk", "--managed", "--log-format=json"],
                run(Some("x.afk"), true, true),
            ),
            (
                &["--managed", "--log-format=json", "other.conf"],
                run(Some("other.conf"), true, true),
            ),
            (&["-h"], DaemonRoute::Help),
            (&["--help"], DaemonRoute::Help),
            (&["-V"], DaemonRoute::Version),
            (&["--version"], DaemonRoute::Version),
            // The bridge afkd starts for an agent's tools takes the socket it reaches.
            (&["tool-proxy"], DaemonRoute::ToolProxy(None)),
            (
                &["tool-proxy", "/tmp/afkd-tools-x 日本/s"],
                DaemonRoute::ToolProxy(Some("/tmp/afkd-tools-x 日本/s".to_owned())),
            ),
            (&["tool-proxy", "S", "-h"], DaemonRoute::Help),
        ];
        for (argv, want) in rows {
            assert_eq!(route(argv), want, "{argv:?}");
        }
    }

    #[test]
    fn every_refused_argv_names_its_offenders() {
        const SCRIPT: &str = "-v belongs to a script: afk -v FILE [ARGS...]";
        let rows: Vec<(&[&str], DaemonRoute)> = vec![
            // Every command word of afk's is refused by the word, with the afk call to type;
            // what follows it is that call's own.
            (&["validate"], hinted(&["validate"], "afk validate")),
            (&["stop", "web"], hinted(&["stop"], "afk stop")),
            (&["top"], hinted(&["top"], "afk top")),
            (&["fmt", "a.afk", "b.afk"], hinted(&["fmt"], "afk fmt")),
            (
                &["self-update"],
                hinted(&["self-update"], "afk self-update"),
            ),
            (&["cloud", "leave"], hinted(&["cloud"], "afk cloud")),
            (&["--managed", "doctor"], hinted(&["doctor"], "afk doctor")),
            // A target is afk's.
            (
                &["@orion"],
                hinted(&["@orion"], "name a daemon with afk: afk @host COMMAND"),
            ),
            (
                &["@orion", "status"],
                hinted(
                    &["@orion", "status"],
                    "name a daemon with afk: afk @host COMMAND",
                ),
            ),
            (
                &["@orion", "--help"],
                hinted(&["@orion"], "name a daemon with afk: afk @host COMMAND"),
            ),
            // Every verb flag, by name, `--install` and `--key` with the value they take.
            (
                &["--install", "a.afk"],
                hinted(
                    &["--install"],
                    "--install belongs to afk: afk --install FILE",
                ),
            ),
            (
                &["--key", "k"],
                hinted(&["--key"], "--key belongs to afk: afk cloud join --key KEY"),
            ),
            (
                &["--check"],
                hinted(
                    &["--check"],
                    "--check belongs to an afk command: afk --help",
                ),
            ),
            (
                &["x.afk", "--update"],
                hinted(
                    &["--update"],
                    "--update belongs to an afk command: afk --help",
                ),
            ),
            (
                &["--yes=1"],
                hinted(&["--yes=1"], "--yes belongs to an afk command: afk --help"),
            ),
            // `-v` belongs to a script, with the call to type.
            (&["-v"], hinted(&["-v"], SCRIPT)),
            (&["--verbose", "s.afk"], hinted(&["--verbose"], SCRIPT)),
            (&["-v", "stop"], hinted(&["-v", "stop"], SCRIPT)),
            // Switches the daemon does not know and a second path refuse plainly.
            (&["-i"], refused(&["-i"])),
            (&["--bogus"], refused(&["--bogus"])),
            (&["--bogus=1"], refused(&["--bogus=1"])),
            (&["--managed=1"], refused(&["--managed=1"])),
            (&["--help=x"], refused(&["--help=x"])),
            (&["-h=x"], refused(&["-h=x"])),
            (&["-V=1"], refused(&["-V=1"])),
            (&["-hz=1"], refused(&["-z=1"])),
            (&["a.conf", "b.conf"], refused(&["b.conf"])),
            (&["--log-format=xml"], refused(&["--log-format=xml"])),
            (&["--log-format"], refused(&["--log-format"])),
            // `tool-proxy` takes a socket and nothing else.
            (&["tool-proxy", "a", "b"], refused(&["b"])),
            (&["tool-proxy", "--managed"], refused(&["--managed"])),
            (
                &["tool-proxy", "--log-format=json", "S"],
                refused(&["--log-format"]),
            ),
            (&["x.afk", "tool-proxy"], refused(&["tool-proxy"])),
        ];
        for (argv, want) in rows {
            assert_eq!(route(argv), want, "{argv:?}");
        }
    }
}
