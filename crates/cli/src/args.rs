//! Argument parsing with `lexopt` (ADR-0029): the raw arguments classify into one [`Route`],
//! with routing and exit codes decided here rather than by a parser library. The first bare
//! value is a command word or, failing that, the implicit run's config `PATH`, so a typo runs
//! `./srvices` and faults on load. An `@host[:port]` word is the invocation's target, decided
//! before that rule so it is position-free; one holding a `/` is a scoped plugin name instead.

use std::ffi::OsString;
use std::path::Path;

use afkd_client::CloudAction;
use afkd_wire::verb::ControlVerb;
use anyhow::Result;
use lexopt::prelude::*;

/// The resolved invocation, decided entirely from the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// Prints banner, tagline and usage.
    Help,
    /// Prints the help of `afkd test`: its usage, `--update` and the fakes a test may set.
    TestHelp,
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
    /// Offline validation of a local file, or, with a target, of that daemon's own config. A
    /// positional beside a target is refused rather than a file that crosses.
    Validate {
        /// The config path, local arm only; `None` is the default `daemon.afk`.
        path: Option<String>,
        /// The target with its sigil stripped, given only on the command line: reporting on
        /// another machine's config when a local file was named would lie.
        target: Option<String>,
        /// Whether `--log-format=json` was given: one JSON object per diagnostic.
        json: bool,
    },
    /// `validate` plus a readiness pass, on this host or, with a target, on that daemon's.
    Doctor {
        /// The config path, local arm only; `None` is the default `daemon.afk`.
        path: Option<String>,
        /// The target with its sigil stripped, given only on the command line, as for
        /// [`Validate`](Route::Validate).
        target: Option<String>,
        /// Whether `--log-format=json` was given.
        json: bool,
    },
    /// `validate` plus the style rules, over a local file only: lint reads this host's files,
    /// so a target is refused.
    Lint {
        /// The config path; `None` is the default `daemon.afk`.
        path: Option<String>,
        /// Whether `--log-format=json` was given: one JSON object per diagnostic.
        json: bool,
    },
    /// Runs the tests of the configuration at `PATH` (reference §19.4), over a local file only:
    /// it reads this host's files, so a target is refused.
    Test {
        /// The config path, the first value when it ends in `.afk`; `None` is the default
        /// `daemon.afk`.
        path: Option<String>,
        /// Every other value, each a name a selected test's name holds; empty runs every test.
        names: Vec<String>,
        /// Whether `--update` was given: write each `inspect`'s missing or changed `want` into
        /// its file.
        update: bool,
    },
    Doc {
        /// The config path, the first value when it looks like one (`.afk`, `.`, `..`, or
        /// starting `./`, `../` or `/`); `None` is the current directory's `daemon.afk`.
        path: Option<String>,
        /// The package, by its whole name or a short name only it has; `None` is a usage
        /// refusal.
        package: Option<String>,
        /// The name in the package to show in full; `None` lists the package's names.
        name: Option<String>,
    },
    /// A daemon's status: the local snapshot, or the named daemon's.
    Status {
        /// The target with its sigil stripped; `None` is local or the configured default.
        target: Option<String>,
    },
    /// Attaches the live dashboard (`afkd top`) to a running daemon.
    Top {
        /// The target with its sigil stripped; `None` is local or the configured default.
        target: Option<String>,
    },
    /// Lists the plugins installed under this host's config directory.
    Plugins,
    /// Fetches a plugin from a source and places it under the plugins root; `None` is a usage
    /// refusal.
    Install(Option<String>),
    /// Advances one installed plugin, or every one for `None`.
    Update(Option<String>),
    /// Removes an installed plugin's directory; `None` is a usage refusal.
    Uninstall(Option<String>),
    /// `afkd --install FILE`: copy a `.afk` file into the daemon's config folder, validate
    /// the config with it there, and reload a running daemon. `None` is a usage refusal.
    InstallFile(Option<String>),
    /// Removes everything afkd left on this machine, asking per item on a terminal.
    SelfUninstall {
        /// Whether `--yes` was given: remove every item but the configuration without asking.
        yes: bool,
        /// Whether `--config` was given: the operator's configuration goes too.
        config: bool,
        /// Whether `--dry-run` was given: list, and change nothing.
        dry_run: bool,
    },
    /// Replaces this afkd with the newest release binary of its channel.
    SelfUpdate {
        /// The channel `--nightly` or `--stable` moves it to; `None` keeps the binary's own.
        channel: Option<afkd_app::Channel>,
    },
    /// Renders a finished run's tree from its `trace.jsonl`, offline: a path, a run directory
    /// or a `<service>/<run>`. `None` is a usage refusal.
    Trace(Option<String>),
    /// The bridge an agent's CLI starts to reach the procs it was given as tools, over the
    /// tool server's socket; `None` is a usage refusal.
    ToolProxy(Option<String>),
    /// Sends one operator verb to a running daemon and reports what it did.
    Control {
        /// Which verb was typed; `stop --abandon` arrives as [`ControlVerb::Abandon`].
        verb: ControlVerb,
        /// The service to act on; `None` is a usage refusal.
        service: Option<String>,
        /// The target with its sigil stripped; `None` is local or the configured default.
        target: Option<String>,
    },
    /// Asks a running daemon to re-read its own config and reports whether it went live. It
    /// names no service, so it refuses a positional.
    Reload {
        /// The target with its sigil stripped; `None` is local or the configured default.
        target: Option<String>,
    },
    /// Lists a daemon's runs on disk, this host's or the named daemon's.
    Runs {
        /// The service to narrow to; `None` lists every service.
        service: Option<String>,
        /// The target with its sigil stripped; `None` is local or the configured default.
        target: Option<String>,
    },
    /// Reads or sets a queue lane's capacity: no lane lists every lane, a lane alone prints its
    /// capacity, and both set it absolutely (the wire carries a target, never a delta).
    Queue {
        /// The lane to read or set; `None` lists every lane.
        queue: Option<String>,
        /// The capacity, as typed: the parser stays a pure classifier, so `main` parses it
        /// and refuses one outside `0..=MAX_QUEUE_CAPACITY`.
        capacity: Option<String>,
        /// The target with its sigil stripped; `None` is local or the configured default.
        target: Option<String>,
    },
    /// Joins this machine to an organization on afkd's server, leaves it, or says which it is
    /// in. Host-local, so a target is refused.
    Cloud(CloudAction),
    /// Formats `.afk` files in place: files, directories to walk, or a lone `-` for stdin.
    Fmt {
        /// The paths as typed; empty is the current directory, and a `-` only arrives alone.
        paths: Vec<String>,
        /// Whether `--check` was given: change nothing, list what would change, and fail if
        /// anything would.
        check: bool,
    },
    /// Switches or surplus positionals we do not recognize, refused with the offenders.
    Unrecognized {
        words: Vec<String>,
        /// What to type instead, the `→` line under the refusal; `None` for a plain refusal.
        hint: Option<String>,
    },
}

impl Route {
    /// The plain refusal, with no `→` line.
    pub(crate) fn unrecognized(words: Vec<String>) -> Self {
        Self::Unrecognized { words, hint: None }
    }
}

/// The command word chosen during parsing, before its positional is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Validate,
    Doctor,
    Lint,
    /// Its later values gather as `fmt`'s do: a leading `.afk` one is the path, the rest names.
    Test,
    /// Its later values gather as `test`'s do: a leading path-like one is the path, then the
    /// package and the name.
    Doc,
    Status,
    Top,
    Plugins,
    Install,
    Update,
    Uninstall,
    SelfUninstall,
    SelfUpdate,
    Trace,
    ToolProxy,
    /// One of the five control verbs; `stop --abandon` is [`ControlVerb::Abandon`].
    Control(ControlVerb),
    /// Not a [`ControlVerb`]: that enum is service-shaped, and a reload is global.
    Reload,
    Runs,
    /// Not a [`ControlVerb`]: it names a lane, not a service.
    Queue,
    Fmt,
    /// Its one positional is an action word, `join` or `leave`, never a path or a service.
    Cloud,
}

/// The command a bare word names. Every command word is reserved: a config file named
/// `stop` or `plugins` is spelled `./stop`, `./plugins`.
fn command_word(word: &str) -> Option<Command> {
    Some(match word {
        "validate" => Command::Validate,
        "doctor" => Command::Doctor,
        "lint" => Command::Lint,
        "test" => Command::Test,
        "doc" => Command::Doc,
        "status" => Command::Status,
        "top" => Command::Top,
        "plugins" => Command::Plugins,
        "install" => Command::Install,
        "update" => Command::Update,
        "uninstall" => Command::Uninstall,
        "trace" => Command::Trace,
        "tool-proxy" => Command::ToolProxy,
        "start" => Command::Control(ControlVerb::Start),
        "stop" => Command::Control(ControlVerb::Stop),
        "restart" => Command::Control(ControlVerb::Restart),
        "run" => Command::Control(ControlVerb::Run),
        "reload" => Command::Reload,
        "runs" => Command::Runs,
        "queue" => Command::Queue,
        "fmt" => Command::Fmt,
        "cloud" => Command::Cloud,
        // Not the plain `uninstall`, which is the plugin verb's.
        "self-uninstall" => Command::SelfUninstall,
        "self-update" => Command::SelfUpdate,
        _ => return None,
    })
}

/// Parses the process arguments `words`, the program name left off, into a [`Route`].
pub(crate) fn parse(words: Vec<OsString>) -> Result<Route> {
    parse_from(lexopt::Parser::from_args(words))
}

/// A script run as typed: the options before its path, the path, and the script's own words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScriptCall {
    /// The script's path, as typed.
    pub(crate) path: String,
    /// Every word after the path, verbatim, flags included.
    pub(crate) args: Vec<String>,
    /// Whether `-v` or `--verbose` came before the path: every step is narrated on stderr.
    pub(crate) verbose: bool,
    /// Whether `--log-format json` came before the path: the narration is JSON records.
    pub(crate) json: bool,
}

/// The script run `words` would be, when they name a file after a script's own options
/// (ADR-0029, as amended 2026-10-23 and 2026-11-16). The options are `-v` or `--verbose`, and
/// `--log-format` with `console` or `json`, attached by `=` or as the next word, each at most
/// once and in any order. The path is the first other word, which is not a flag, an `@` word
/// or a command word, the shape a `#!` line gives, and every later word is the script's own,
/// verbatim, flags included. Any other word before the path leaves `words` to [`parse`],
/// which refuses it. Whether the file is a script is the caller's to ask.
pub(crate) fn script_candidate(words: &[OsString]) -> Option<ScriptCall> {
    let mut words = words.iter().map(|word| word.to_string_lossy().into_owned());
    let mut verbose = false;
    let mut json = None;
    let path = loop {
        let word = words.next()?;
        if matches!(word.as_str(), "-v" | "--verbose") && !verbose {
            verbose = true;
        } else if word == "--log-format" && json.is_none() {
            json = Some(log_format_is_json(&words.next()?)?);
        } else if let Some(value) = word
            .strip_prefix("--log-format=")
            .filter(|_| json.is_none())
        {
            json = Some(log_format_is_json(value)?);
        } else {
            break word;
        }
    };
    if path.starts_with(['-', '@']) || command_word(&path).is_some() {
        return None;
    }
    Some(ScriptCall {
        path,
        args: words.collect(),
        verbose,
        json: json.unwrap_or(false),
    })
}

/// Whether a `--log-format` value asks for JSON: `None` for a value that is neither format.
fn log_format_is_json(value: &str) -> Option<bool> {
    match value {
        "json" => Some(true),
        "console" => Some(false),
        _ => None,
    }
}

fn parse_from(mut parser: lexopt::Parser) -> Result<Route> {
    let mut help = false;
    let mut version = false;
    // Only the first bare value is classified as a command; `None` is the implicit run.
    let mut command: Option<Command> = None;
    // The first positional; who may consume it is decided once the command word is known.
    let mut positional: Option<String> = None;
    // The second positional, which only `queue` has: filled only once `queue` is the
    // command word, so every other command's second value stays a surplus refusal.
    let mut second: Option<String> = None;
    // Every value after `fmt`, `test` or `doc`, which alone take any number of them.
    let mut gathered: Vec<String> = Vec::new();
    // The target, sigil stripped, and the token as typed for a misuse refusal.
    let mut target: Option<String> = None;
    let mut target_token: Option<String> = None;
    // `--log-format`: `seen` holds the canonical flag name a misuse refusal prints, whichever
    // form was typed; `json` is the resolved choice.
    let mut log_format_seen: Option<String> = None;
    let mut json = false;
    let mut managed = false;
    // `--install FILE`: whether it was given, and its file, `None` when it had none.
    let mut install_seen = false;
    let mut install_file: Option<String> = None;
    // `--key KEY`: whether it was given, and its key.
    let mut key_seen = false;
    let mut key: Option<String> = None;
    // Flags resolved once the command word is known, so they are position-free.
    let mut abandon_seen = false;
    let mut check_seen = false;
    let mut yes_seen = false;
    let mut config_seen = false;
    let mut dry_run_seen = false;
    let mut nightly_seen = false;
    let mut stable_seen = false;
    let mut update_seen = false;
    // `-v` or `--verbose`, always refused here, since a script's options never reach this.
    let mut verbose_seen = false;
    let mut unrecognized: Vec<String> = Vec::new();

    loop {
        let arg = match parser.next() {
            Ok(Some(arg)) => arg,
            Ok(None) => break,
            // Only a short option reaches here, as in `-h=x`: every long arm takes its own
            // attached value. An unknown short was just refused bare, so its word as typed
            // replaces that entry.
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
            Long("log-format") => {
                log_format_seen = Some("--log-format".to_owned());
                // A bad or missing value refuses by the token as typed, and clears `seen` so
                // a command word or `--install` does not name the flag a second time. No `?`
                // on the error: lexopt's error would become the unexpected-error banner
                // (exit 1), not a usage refusal (exit 2).
                if let Ok(value) = parser.value() {
                    let value = value.to_string_lossy();
                    if let Some(is_json) = log_format_is_json(&value) {
                        json = is_json;
                    } else {
                        unrecognized.push(format!("--log-format={value}"));
                        log_format_seen = None;
                    }
                } else {
                    unrecognized.push("--log-format".to_owned());
                    log_format_seen = None;
                }
            }
            Long("managed") => managed |= bare(&mut parser, "--managed", &mut unrecognized),
            // A script's option, which [`script_candidate`] takes before its path: reaching
            // here, it stands beside no script it could belong to, so it is refused by the word
            // as typed, with a hint.
            Short('v') => {
                unrecognized.push("-v".to_owned());
                verbose_seen = true;
            }
            Long("verbose") => {
                if bare(&mut parser, "--verbose", &mut unrecognized) {
                    unrecognized.push("--verbose".to_owned());
                }
                verbose_seen = true;
            }
            Long("install") => {
                // A second `--install` is refused by name; a missing file is the usage
                // refusal [`Route::InstallFile`] carries, with no `?` for the same reason as
                // `--log-format`'s.
                if install_seen {
                    unrecognized.push("--install".to_owned());
                }
                install_seen = true;
                if let Ok(value) = parser.value() {
                    install_file = Some(value.to_string_lossy().into_owned());
                }
            }
            Long("key") => {
                // A second `--key`, or one with no key, is refused by name, with no `?` for the
                // same reason as `--log-format`'s.
                if key_seen {
                    unrecognized.push("--key".to_owned());
                }
                key_seen = true;
                match parser.value() {
                    Ok(value) => key = Some(value.to_string_lossy().into_owned()),
                    Err(_) => unrecognized.push("--key".to_owned()),
                }
            }
            Long("abandon") => abandon_seen |= bare(&mut parser, "--abandon", &mut unrecognized),
            Long("check") => check_seen |= bare(&mut parser, "--check", &mut unrecognized),
            Long("yes") => yes_seen |= bare(&mut parser, "--yes", &mut unrecognized),
            Long("config") => config_seen |= bare(&mut parser, "--config", &mut unrecognized),
            Long("dry-run") => dry_run_seen |= bare(&mut parser, "--dry-run", &mut unrecognized),
            Long("nightly") => nightly_seen |= bare(&mut parser, "--nightly", &mut unrecognized),
            Long("stable") => stable_seen |= bare(&mut parser, "--stable", &mut unrecognized),
            Long("update") => update_seen |= bare(&mut parser, "--update", &mut unrecognized),
            Value(val) => {
                let word = val.to_string_lossy().into_owned();
                // A target is an address or a DNS name and can never hold a `/`, while
                // `@scope/leaf` is a plugin name that must reach its verb. Decided from the
                // token alone, so the parser stays a pure classifier.
                let selector = word.strip_prefix('@').filter(|_| !word.contains('/'));
                if let Some(host) = selector {
                    // Decided before the first-bare-value rule, which is what makes the
                    // target position-free.
                    if host.is_empty() || target.is_some() {
                        // A bare `@` names no host and a second `@…` a second daemon. The
                        // bare sigil leaves the slot free for a real target beside it.
                        unrecognized.push(word);
                    } else {
                        target = Some(host.to_owned());
                        target_token = Some(word);
                    }
                } else if command.is_none() && positional.is_none() {
                    // The first bare value is a reserved command word, or else the implicit
                    // run's config `PATH`.
                    match command_word(&word) {
                        Some(word) => command = Some(word),
                        None => positional = Some(word),
                    }
                } else if matches!(command, Some(Command::Fmt | Command::Test | Command::Doc)) {
                    // `fmt` takes every later value as a path and `test` as a path or a name,
                    // so their surplus never arises; `doc` sorts its values below, where a
                    // third past the path is a surplus.
                    gathered.push(word);
                } else if positional.is_none() {
                    positional = Some(word);
                } else if second.is_none() && matches!(command, Some(Command::Queue)) {
                    // Only `queue` has a second slot, its capacity; the command word is
                    // known by the time a second value arrives.
                    second = Some(word);
                } else {
                    // A surplus positional, a third value to `queue` included.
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

    // `--abandon` belongs to `stop` alone, where it makes the verb `abandon`.
    if abandon_seen {
        if command == Some(Command::Control(ControlVerb::Stop)) {
            command = Some(Command::Control(ControlVerb::Abandon));
        } else {
            unrecognized.push("--abandon".to_owned());
        }
    }
    // `--check` belongs to `fmt` alone, refused by the flag name anywhere else.
    let check = check_seen && command == Some(Command::Fmt);
    if check_seen && !check {
        unrecognized.push("--check".to_owned());
    }
    // `--update` belongs to `test` alone, refused by the flag name anywhere else.
    let update = update_seen && command == Some(Command::Test);
    if update_seen && !update {
        unrecognized.push("--update".to_owned());
    }
    // `--yes`, `--config` and `--dry-run` belong to `self-uninstall` alone, refused by name
    // anywhere else.
    let self_uninstall = command == Some(Command::SelfUninstall);
    for (seen, flag) in [
        (yes_seen, "--yes"),
        (config_seen, "--config"),
        (dry_run_seen, "--dry-run"),
    ] {
        if seen && !self_uninstall {
            unrecognized.push(flag.to_owned());
        }
    }
    // `cloud` takes one action word, `join` or `leave`, and shows without one. `--key` belongs
    // to `cloud join` alone, refused by name anywhere else.
    let mut cloud_action = None;
    if command == Some(Command::Cloud)
        && positional
            .as_deref()
            .is_some_and(|word| !matches!(word, "join" | "leave"))
    {
        unrecognized.extend(positional.take());
        cloud_action = Some("afkd cloud takes join or leave: afkd cloud join");
    }
    let joining = command == Some(Command::Cloud) && positional.as_deref() == Some("join");
    if key_seen && !joining {
        unrecognized.push("--key".to_owned());
    }
    // `--nightly` and `--stable` belong to `self-update` alone, refused by name anywhere
    // else, and refused together there: each names the one channel to move to.
    let self_update = command == Some(Command::SelfUpdate);
    let mut one_channel = None;
    if !self_update || (nightly_seen && stable_seen) {
        for (seen, flag) in [(nightly_seen, "--nightly"), (stable_seen, "--stable")] {
            if seen {
                unrecognized.push(flag.to_owned());
            }
        }
        if self_update {
            one_channel = Some("self-update moves to one channel: --nightly or --stable");
        }
    }
    // `fmt -` writes the formatted text to stdout, so it formats stdin alone: beside a path
    // the text and the changed-path list would share one stream.
    let mut stdin_alone = None;
    if command == Some(Command::Fmt) && gathered.len() > 1 {
        if let Some(at) = gathered.iter().position(|path| path == "-") {
            let mut others = gathered.clone();
            others.remove(at);
            unrecognized.extend(others);
            stdin_alone = Some("stdin is formatted alone: afkd fmt -");
        }
    }
    // `doc` takes a PATH only when its first value looks like one, then the package and its
    // name; a value past those is a surplus.
    let mut doc_words = None;
    if command == Some(Command::Doc) {
        let mut values = std::mem::take(&mut gathered).into_iter().peekable();
        let path = values.next_if(|word| looks_like_path(word));
        let package = values.next();
        let name = values.next();
        unrecognized.extend(values);
        doc_words = Some((path, package, name));
    }
    // `--install FILE` stands alone: beside a command word it is refused by name, and the
    // implicit run's flags and PATH beside it are refused instead. A target is refused for
    // every command-less invocation below.
    if install_seen {
        if command.is_some() {
            unrecognized.push("--install".to_owned());
        } else {
            if managed {
                unrecognized.push("--managed".to_owned());
            }
            unrecognized.extend(log_format_seen.take());
            unrecognized.extend(positional.take());
        }
    }
    // `--log-format` is valid for the implicit run and for `validate`, `doctor` and `lint`,
    // whose diagnostics it formats.
    let diagnostics = matches!(
        command,
        Some(Command::Validate | Command::Doctor | Command::Lint)
    );
    if command.is_some() {
        // Refused by the canonical flag name, never the value form the operator typed.
        if let Some(flag) = log_format_seen.filter(|_| !diagnostics) {
            unrecognized.push(flag);
        }
        // `--managed` is run-only: it governs the daemon's exit-time cgroup sweep.
        if managed {
            unrecognized.push("--managed".to_owned());
        }
    }
    // A target names a daemon, so only the daemon-facing commands may consume it; anywhere
    // else, the implicit run included, it is refused by the token as typed. This precedes
    // the refusal check below, so `afkd @orion --help` refuses rather than printing help.
    // The host-local verbs say why in a `→` line.
    let mut host_local = None;
    if !matches!(
        command,
        Some(
            Command::Top
                | Command::Status
                | Command::Control(_)
                | Command::Reload
                | Command::Runs
                | Command::Queue
                | Command::Doctor
                | Command::Validate
        )
    ) {
        if let Some(token) = target_token {
            unrecognized.push(token);
            // Tied to the push: no target consumed means no hint, which keeps
            // `afkd @a/b install` mute.
            host_local = host_local_hint(command);
        }
    }
    // These commands take no positional: a value after one is a surplus refusal. `doctor`
    // and `validate` join them only beside a target, since a remote pass answers for the
    // config the daemon loaded and the client cannot name a file on that host.
    if matches!(
        command,
        Some(
            Command::Status
                | Command::Top
                | Command::Plugins
                | Command::Reload
                | Command::SelfUninstall
                | Command::SelfUpdate
        )
    ) || (matches!(command, Some(Command::Doctor | Command::Validate)) && target.is_some())
    {
        if let Some(surplus) = positional.take() {
            // A path that works locally is refused beside a target; the hint echoes the
            // operator's own target and verb so it says why.
            if let Some(word) = remote_config_word(command) {
                let host = target.as_deref().unwrap_or_default();
                let hint = format!(
                    "a remote {word} answers for the daemon's own config: afkd @{host} {word}"
                );
                unrecognized.push(surplus);
                return Ok(Route::Unrecognized {
                    words: unrecognized,
                    hint: Some(hint),
                });
            }
            // `top`'s old `<ip:port>` positional is now the `@host[:port]` target, so the
            // refusal says what to type. This is the last offender any path can add.
            if matches!(command, Some(Command::Top)) {
                let hint = format!("name the daemon with a target: afkd @{surplus} top");
                unrecognized.push(surplus);
                return Ok(Route::Unrecognized {
                    words: unrecognized,
                    hint: Some(hint),
                });
            }
            unrecognized.push(surplus);
        }
    }

    if !unrecognized.is_empty() {
        let script_option =
            verbose_seen.then_some("-v belongs to a script: afkd -v FILE [ARGS...]");
        let hint = host_local
            .or(stdin_alone)
            .or(cloud_action)
            .or(one_channel)
            .or(script_option);
        return Ok(match hint {
            Some(hint) => Route::Unrecognized {
                words: unrecognized,
                hint: Some(hint.to_owned()),
            },
            None => Route::unrecognized(unrecognized),
        });
    }
    if help {
        return Ok(if matches!(command, Some(Command::Test)) {
            Route::TestHelp
        } else {
            Route::Help
        });
    }
    if version {
        return Ok(Route::Version);
    }
    match command {
        None if install_seen => Ok(Route::InstallFile(install_file)),
        None => Ok(Route::Run {
            path: positional,
            json,
            managed,
        }),
        // A positional and a target never arrive together: the block above refuses that.
        Some(Command::Validate) => Ok(Route::Validate {
            path: positional,
            target,
            json,
        }),
        Some(Command::Doctor) => Ok(Route::Doctor {
            path: positional,
            target,
            json,
        }),
        Some(Command::Lint) => Ok(Route::Lint {
            path: positional,
            json,
        }),
        // Every value after `test` landed in `gathered` rather than `positional`: the first is
        // the path when it names a `.afk` file, and every other is a name.
        Some(Command::Test) => {
            let names_a_file = gathered.first().is_some_and(|word| {
                Path::new(word)
                    .extension()
                    .is_some_and(|extension| extension == "afk")
            });
            let path = names_a_file.then(|| gathered.remove(0));
            Ok(Route::Test {
                path,
                names: gathered,
                update,
            })
        }
        // A missing package is `None` here and a usage line in `main`.
        Some(Command::Doc) => {
            let (path, package, name) = doc_words.unwrap_or_default();
            Ok(Route::Doc {
                path,
                package,
                name,
            })
        }
        Some(Command::Status) => Ok(Route::Status { target }),
        Some(Command::Top) => Ok(Route::Top { target }),
        Some(Command::Plugins) => Ok(Route::Plugins),
        // A missing required positional is `None` here and a usage line in `main`, so the
        // parser stays a pure classifier.
        Some(Command::Install) => Ok(Route::Install(positional)),
        Some(Command::Update) => Ok(Route::Update(positional)),
        Some(Command::Uninstall) => Ok(Route::Uninstall(positional)),
        Some(Command::Trace) => Ok(Route::Trace(positional)),
        Some(Command::ToolProxy) => Ok(Route::ToolProxy(positional)),
        // A missing service is `None` here and a usage line in `main`.
        Some(Command::Control(verb)) => Ok(Route::Control {
            verb,
            service: positional,
            target,
        }),
        Some(Command::Reload) => Ok(Route::Reload { target }),
        Some(Command::Runs) => Ok(Route::Runs {
            service: positional,
            target,
        }),
        Some(Command::Queue) => Ok(Route::Queue {
            queue: positional,
            capacity: second,
            target,
        }),
        // Every value after `fmt` landed in `fmt_paths` rather than `positional`.
        Some(Command::Fmt) => Ok(Route::Fmt {
            paths: gathered,
            check,
        }),
        // Any other action word was refused above, so a positional here is `join` or `leave`.
        Some(Command::Cloud) => Ok(Route::Cloud(match positional.as_deref() {
            Some("join") => CloudAction::Join { key },
            Some("leave") => CloudAction::Leave,
            _ => CloudAction::Show,
        })),
        Some(Command::SelfUninstall) => Ok(Route::SelfUninstall {
            yes: yes_seen,
            config: config_seen,
            dry_run: dry_run_seen,
        }),
        Some(Command::SelfUpdate) => Ok(Route::SelfUpdate {
            channel: match (nightly_seen, stable_seen) {
                (true, _) => Some(afkd_app::Channel::Nightly),
                (_, true) => Some(afkd_app::Channel::Stable),
                _ => None,
            },
        }),
    }
}

/// Whether the first value after `doc` is a config PATH rather than a package: it ends in
/// `.afk`, is `.` or `..`, or starts with `./`, `../` or `/`. A package's import path, `list`,
/// `std:list`, `@afkd/linear` or `harbor/webapp`, never looks like one.
fn looks_like_path(word: &str) -> bool {
    Path::new(word)
        .extension()
        .is_some_and(|extension| extension == "afk")
        || matches!(word, "." | "..")
        || word.starts_with("./")
        || word.starts_with("../")
        || word.starts_with('/')
}

/// Whether long `flag` stands bare. An attached value, as in `--managed=1`, is refused by the
/// word as typed, and the flag then counts as not given. Long options only: inside a short
/// chain such as `-hV`, the parser would hand back the next option letters as the value.
fn bare(parser: &mut lexopt::Parser, flag: &str, unrecognized: &mut Vec<String>) -> bool {
    match parser.optional_value() {
        Some(value) => {
            unrecognized.push(format!("{flag}={}", value.to_string_lossy()));
            false
        }
        None => true,
    }
}

/// The command word to echo in the surplus-positional hint, for the two commands that read a
/// config file locally and answer for the daemon's config remotely.
fn remote_config_word(command: Option<Command>) -> Option<&'static str> {
    match command {
        Some(Command::Doctor) => Some("doctor"),
        Some(Command::Validate) => Some("validate"),
        _ => None,
    }
}

/// The `→` line for a target given to a host-local command: the verbs that act on this
/// machine's plugins root, `lint` and `test`, which read this machine's config files,
/// `self-uninstall` and `self-update`, which act on this machine's own afkd, and `cloud`.
fn host_local_hint(command: Option<Command>) -> Option<&'static str> {
    match command {
        Some(Command::Install) => {
            Some("install writes this host's own plugins root: run it on that host instead")
        }
        Some(Command::Update) => {
            Some("update writes this host's own plugins root: run it on that host instead")
        }
        Some(Command::Uninstall) => {
            Some("uninstall writes this host's own plugins root: run it on that host instead")
        }
        Some(Command::Plugins) => {
            Some("plugins lists this host's own plugins root: run it on that host instead")
        }
        Some(Command::Lint) => {
            Some("lint reads this host's own files: run it on that host instead")
        }
        Some(Command::Test) => {
            Some("test reads this host's own files: run it on that host instead")
        }
        Some(Command::Doc) => Some("doc reads this host's own files: run it on that host instead"),
        Some(Command::SelfUninstall) => {
            Some("self-uninstall removes this host's own afkd: run it on that host instead")
        }
        Some(Command::SelfUpdate) => {
            Some("self-update replaces this host's own afkd: run it on that host instead")
        }
        Some(Command::Cloud) => {
            Some("cloud joins this machine to an organization: run it on that host instead")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// The script call of `path` with `args`, `verbose` and `json`.
    fn call(path: &str, args: &[&str], verbose: bool, json: bool) -> ScriptCall {
        ScriptCall {
            path: path.to_owned(),
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
            verbose,
            json,
        }
    }

    #[test]
    fn script_candidate_takes_only_a_leading_path() {
        // The first word names the file, the shape a `#!` line gives; every later word is
        // the script's own, verbatim, flags, targets, its own `-v` and an empty word included.
        let tail = [
            "a",
            "--b",
            "-c",
            "@x",
            "",
            "日本 語",
            "-v",
            "--log-format=json",
        ];
        let mut typed = vec!["s.afk"];
        typed.extend(tail);
        assert_eq!(
            script_candidate(&words(&typed)),
            Some(call("s.afk", &tail, false, false))
        );
        assert_eq!(
            script_candidate(&words(&["./validate", "x"])),
            Some(call("./validate", &["x"], false, false))
        );
        // Any other word before the path, or no path, is the routes these words take as typed.
        for typed in [
            &[][..],
            &["--managed", "s.afk", "x"],
            &["@orion", "s.afk"],
            &["-", "s.afk"],
            &["--", "s.afk"],
            &["-h"],
        ] {
            assert_eq!(script_candidate(&words(typed)), None, "{typed:?}");
        }
        // A command word is never a file, so `afkd validate s.afk` validates it.
        for word in [
            "validate",
            "doctor",
            "lint",
            "test",
            "doc",
            "status",
            "top",
            "plugins",
            "install",
            "update",
            "uninstall",
            "trace",
            "tool-proxy",
            "start",
            "stop",
            "restart",
            "run",
            "reload",
            "runs",
            "queue",
            "fmt",
            "self-uninstall",
            "self-update",
            "cloud",
        ] {
            assert!(command_word(word).is_some(), "{word}");
            assert_eq!(script_candidate(&words(&[word, "s.afk"])), None, "{word}");
        }
    }

    fn route(args: &[&str]) -> Route {
        let parser = lexopt::Parser::from_iter(std::iter::once("afkd").chain(args.iter().copied()));
        parse_from(parser).unwrap()
    }

    fn owned(word: Option<&str>) -> Option<String> {
        word.map(str::to_owned)
    }

    /// The implicit run of `path`, with neither run flag.
    fn run(path: Option<&str>) -> Route {
        Route::Run {
            path: owned(path),
            json: false,
            managed: false,
        }
    }

    fn validate(path: Option<&str>, target: Option<&str>, json: bool) -> Route {
        Route::Validate {
            path: owned(path),
            target: owned(target),
            json,
        }
    }

    fn doctor(path: Option<&str>, target: Option<&str>, json: bool) -> Route {
        Route::Doctor {
            path: owned(path),
            target: owned(target),
            json,
        }
    }

    fn lint(path: Option<&str>, json: bool) -> Route {
        Route::Lint {
            path: owned(path),
            json,
        }
    }

    fn testing(path: Option<&str>, names: &[&str]) -> Route {
        Route::Test {
            path: owned(path),
            names: names.iter().map(ToString::to_string).collect(),
            update: false,
        }
    }

    fn updating(path: Option<&str>, names: &[&str]) -> Route {
        Route::Test {
            path: owned(path),
            names: names.iter().map(ToString::to_string).collect(),
            update: true,
        }
    }

    fn doc(path: Option<&str>, package: Option<&str>, name: Option<&str>) -> Route {
        Route::Doc {
            path: owned(path),
            package: owned(package),
            name: owned(name),
        }
    }

    fn control(verb: ControlVerb, service: Option<&str>, target: Option<&str>) -> Route {
        Route::Control {
            verb,
            service: owned(service),
            target: owned(target),
        }
    }

    fn queue(lane: Option<&str>, capacity: Option<&str>, target: Option<&str>) -> Route {
        Route::Queue {
            queue: owned(lane),
            capacity: owned(capacity),
            target: owned(target),
        }
    }

    fn fmt(paths: &[&str], check: bool) -> Route {
        Route::Fmt {
            paths: paths.iter().map(ToString::to_string).collect(),
            check,
        }
    }

    fn self_uninstall(yes: bool, config: bool, dry_run: bool) -> Route {
        Route::SelfUninstall {
            yes,
            config,
            dry_run,
        }
    }

    fn self_update(channel: Option<afkd_app::Channel>) -> Route {
        Route::SelfUpdate { channel }
    }

    /// The plain refusal of `words`, with no `→` line.
    fn refused(words: &[&str]) -> Route {
        Route::unrecognized(words.iter().map(ToString::to_string).collect())
    }

    /// The refusal of `words` under `hint`.
    fn hinted(words: &[&str], hint: &str) -> Route {
        Route::Unrecognized {
            words: words.iter().map(ToString::to_string).collect(),
            hint: Some(hint.to_owned()),
        }
    }

    #[test]
    fn install_takes_one_file_and_nothing_else() {
        // The file is the flag's value in both spellings, whatever it is named, and a
        // missing one is the usage refusal.
        for (argv, file) in [
            (&["--install", "a.afk"][..], Some("a.afk")),
            (&["--install=a.afk"], Some("a.afk")),
            (&["--install", "./更新 tool.afk"], Some("./更新 tool.afk")),
            (&["--install", "validate"], Some("validate")),
            (&["--install"], None),
        ] {
            assert_eq!(route(argv), Route::InstallFile(owned(file)), "{argv:?}");
        }
        // Help still wins over a well-formed `--install`.
        assert_eq!(route(&["--install", "a.afk", "--help"]), Route::Help);
    }

    #[test]
    fn cloud_takes_one_action_word_and_its_key_belongs_to_join_alone() {
        const ACTION: &str = "afkd cloud takes join or leave: afkd cloud join";
        let join = |key: Option<&str>| Route::Cloud(CloudAction::Join { key: owned(key) });
        // No action word shows, and the key is position-free in both spellings, as typed.
        for (argv, want) in [
            (&["cloud"][..], Route::Cloud(CloudAction::Show)),
            (&["cloud", "join"], join(None)),
            (&["cloud", "leave"], Route::Cloud(CloudAction::Leave)),
            (
                &["cloud", "join", "--key", "afk_join_Zm9v-Ym_Fy"],
                join(Some("afk_join_Zm9v-Ym_Fy")),
            ),
            (
                &["--key", "afk_join_k", "cloud", "join"],
                join(Some("afk_join_k")),
            ),
            (
                &["cloud", "--key=afk_join_k", "join"],
                join(Some("afk_join_k")),
            ),
            (&["cloud", "join", "--key", ""], join(Some(""))),
            (&["cloud", "join", "--help"], Route::Help),
        ] {
            assert_eq!(route(argv), want, "{argv:?}");
        }
        for (argv, want) in [
            // An action word it does not take says which it does, and a surplus refuses.
            (&["cloud", "frob"][..], hinted(&["frob"], ACTION)),
            (&["cloud", "./join"], hinted(&["./join"], ACTION)),
            (
                &["cloud", "Join", "--key", "k"],
                hinted(&["Join", "--key"], ACTION),
            ),
            (&["cloud", "join", "extra"], refused(&["extra"])),
            (&["cloud", "leave", "join"], refused(&["join"])),
            // `--key` beside anything but `cloud join`, with no key, or twice.
            (&["cloud", "leave", "--key", "k"], refused(&["--key"])),
            (&["cloud", "--key", "k"], refused(&["--key"])),
            (&["status", "--key", "k"], refused(&["--key"])),
            (&["--key", "k"], refused(&["--key"])),
            (&["cloud", "join", "--key"], refused(&["--key"])),
            (
                &["cloud", "join", "--key", "a", "--key", "b"],
                refused(&["--key"]),
            ),
            // The run-only flags, and a target: it joins the machine it runs on.
            (&["cloud", "--managed"], refused(&["--managed"])),
            (
                &["cloud", "join", "--log-format=json"],
                refused(&["--log-format"]),
            ),
            (
                &["@orion", "cloud"],
                hinted(
                    &["@orion"],
                    "cloud joins this machine to an organization: run it on that host instead",
                ),
            ),
        ] {
            assert_eq!(route(argv), want, "{argv:?}");
        }
        // A reserved word, so a file named `cloud` is spelled `./cloud`.
        assert_eq!(script_candidate(&words(&["cloud"])), None);
        assert_eq!(route(&["./cloud"]), run(Some("./cloud")));
    }

    #[test]
    fn every_accepted_argv_routes_where_the_manual_says() {
        use afkd_app::Channel;
        use ControlVerb::{Abandon, Restart, Run, Start, Stop};
        let rows: Vec<(&[&str], Route)> = vec![
            // The implicit run (ADR-0029): a lone non-reserved value is its PATH — a typo
            // faults on load rather than refusing, and `help` is no word — and only the BARE
            // reserved word is a command, so `./run` and `./@thing` name files. A `/`-bearing
            // `@` word is a plugin scope, never a target (ADR-0079 §2i), so it is a PATH too,
            // as are the retired `fire` and `force` (ADR-0069).
            (&[], run(None)),
            (&["other.conf"], run(Some("other.conf"))),
            (&["frobnicate"], run(Some("frobnicate"))),
            (&["unpack-skills"], run(Some("unpack-skills"))),
            (&["help"], run(Some("help"))),
            (&["./validate"], run(Some("./validate"))),
            (&["./run"], run(Some("./run"))),
            (&["./@thing"], run(Some("./@thing"))),
            (&["@a/b"], run(Some("@a/b"))),
            (&["fire"], run(Some("fire"))),
            // `--log-format` in both spellings (ADR-0059) and `--managed` (ADR-0058) compose
            // with each other and with a PATH.
            (
                &["--log-format", "json", "other.conf"],
                Route::Run {
                    path: owned(Some("other.conf")),
                    json: true,
                    managed: false,
                },
            ),
            (&["--log-format=console"], run(None)),
            (
                &["--managed", "--log-format=json", "other.conf"],
                Route::Run {
                    path: owned(Some("other.conf")),
                    json: true,
                    managed: true,
                },
            ),
            (&["-h"], Route::Help),
            (&["--help"], Route::Help),
            (&["-V"], Route::Version),
            (&["--version"], Route::Version),
            // `validate` and `doctor`: an optional PATH locally — a later command word is
            // that PATH — `--log-format` for their diagnostics (reference §16.2), and a target
            // for the remote arm (ADR-0079 §2f/§2g).
            (&["validate"], validate(None, None, false)),
            (
                &["validate", "doctor"],
                validate(Some("doctor"), None, false),
            ),
            (
                &["validate", "--log-format", "json"],
                validate(None, None, true),
            ),
            (
                &["@orion", "validate", "--log-format", "json"],
                validate(None, Some("orion"), true),
            ),
            (
                &["doctor", "--log-format=json", "other.conf"],
                doctor(Some("other.conf"), None, true),
            ),
            (&["doctor", "@orion"], doctor(None, Some("orion"), false)),
            // `lint`: an optional local PATH and `--log-format` for its diagnostics, and no
            // target.
            (&["lint"], lint(None, false)),
            (&["lint", "x.afk"], lint(Some("x.afk"), false)),
            (&["lint", "--log-format=json"], lint(None, true)),
            (
                &["--log-format", "json", "lint", "x.afk"],
                lint(Some("x.afk"), true),
            ),
            // `test`: the first value is the PATH only when it ends in `.afk`, every other
            // value is a NAME, and there is no target and no `--log-format`.
            (&["test"], testing(None, &[])),
            (&["test", "x.afk"], testing(Some("x.afk"), &[])),
            (
                &["test", "x.afk", "a", "b"],
                testing(Some("x.afk"), &["a", "b"]),
            ),
            (&["test", "rejects"], testing(None, &["rejects"])),
            (
                &["test", "rejects", "x.afk"],
                testing(None, &["rejects", "x.afk"]),
            ),
            (&["test", "日本 語"], testing(None, &["日本 語"])),
            // `--update` is position-free beside `test`.
            (&["test", "--update"], updating(None, &[])),
            (&["--update", "test"], updating(None, &[])),
            (
                &["test", "x.afk", "--update", "a"],
                updating(Some("x.afk"), &["a"]),
            ),
            // `test` has a screen of its own for the fakes, wherever the flag stands.
            (&["test", "-h"], Route::TestHelp),
            (&["test", "--help"], Route::TestHelp),
            (&["test", "x.afk", "-h"], Route::TestHelp),
            (&["-h", "test"], Route::TestHelp),
            (&["lint", "-h"], Route::Help),
            // The target is position-free (ADR-0079) and its sigil is stripped before the app
            // sees it, over the spellings that break an address parser: a bracketed IPv6 with
            // a port, an IDN host, a non-ASCII name, and a tail that looks like a switch.
            (&["status"], Route::Status { target: None }),
            (
                &["@orion", "status"],
                Route::Status {
                    target: owned(Some("orion")),
                },
            ),
            (
                &["status", "@orion"],
                Route::Status {
                    target: owned(Some("orion")),
                },
            ),
            (&["top"], Route::Top { target: None }),
            (
                &["top", "@[::1]:9000"],
                Route::Top {
                    target: owned(Some("[::1]:9000")),
                },
            ),
            (
                &["@münchen.example", "top"],
                Route::Top {
                    target: owned(Some("münchen.example")),
                },
            ),
            (
                &["@テスト", "top"],
                Route::Top {
                    target: owned(Some("テスト")),
                },
            ),
            (
                &["@--weird-but-a-value", "top"],
                Route::Top {
                    target: owned(Some("--weird-but-a-value")),
                },
            ),
            (&["reload"], Route::Reload { target: None }),
            (
                &["@orion", "reload"],
                Route::Reload {
                    target: owned(Some("orion")),
                },
            ),
            // `runs` takes `trace`'s optional positional, and the target never consumes it.
            (
                &["runs"],
                Route::Runs {
                    service: None,
                    target: None,
                },
            ),
            (
                &["runs", "@orion", "lunchbox.develop"],
                Route::Runs {
                    service: owned(Some("lunchbox.develop")),
                    target: owned(Some("orion")),
                },
            ),
            (&["plugins"], Route::Plugins),
            (&["trace"], Route::Trace(None)),
            (
                &["trace", "run/trace.jsonl"],
                Route::Trace(owned(Some("run/trace.jsonl"))),
            ),
            // The bridge afkd starts for an agent's tools takes the socket it reaches.
            (&["tool-proxy"], Route::ToolProxy(None)),
            (
                &["tool-proxy", "/tmp/afkd-tools-x 日本/s"],
                Route::ToolProxy(owned(Some("/tmp/afkd-tools-x 日本/s"))),
            ),
            // The control verbs (ADR-0079 §2a) take the service as their positional — a
            // missing one crosses as `None` for `main`'s usage line — and `stop --abandon` is
            // the fifth (ADR-0083 §1.4), its flag position-free like every flag.
            (
                &["start", "lunchbox.develop"],
                control(Start, Some("lunchbox.develop"), None),
            ),
            (
                &["stop", "lunchbox.develop"],
                control(Stop, Some("lunchbox.develop"), None),
            ),
            (
                &["restart", "lunchbox.develop"],
                control(Restart, Some("lunchbox.develop"), None),
            ),
            (
                &["run", "lunchbox.develop"],
                control(Run, Some("lunchbox.develop"), None),
            ),
            (&["run"], control(Run, None, None)),
            (
                &["stop", "--abandon", "ops.媒体-nightly"],
                control(Abandon, Some("ops.媒体-nightly"), None),
            ),
            (
                &["stop", "ops.媒体-nightly", "--abandon"],
                control(Abandon, Some("ops.媒体-nightly"), None),
            ),
            (
                &["--abandon", "stop", "ops.媒体-nightly"],
                control(Abandon, Some("ops.媒体-nightly"), None),
            ),
            (
                &["@[::1]:9000", "restart", "lunchbox.develop"],
                control(Restart, Some("lunchbox.develop"), Some("[::1]:9000")),
            ),
            (
                &["restart", "lunchbox.develop", "@[::1]:9000"],
                control(Restart, Some("lunchbox.develop"), Some("[::1]:9000")),
            ),
            (
                &["@orion", "stop", "--abandon", "lunchbox.develop"],
                control(Abandon, Some("lunchbox.develop"), Some("orion")),
            ),
            // `queue`'s three forms (ADR-0079 §2e), the capacity crossing as typed for `main`
            // to judge, and the target in every slot of the only two-positional command.
            (&["queue"], queue(None, None, None)),
            (
                &["queue", "ops.heavy"],
                queue(Some("ops.heavy"), None, None),
            ),
            (
                &["queue", "ops.heavy", "three"],
                queue(Some("ops.heavy"), Some("three"), None),
            ),
            (
                &["@orion", "queue", "ops.heavy", "3"],
                queue(Some("ops.heavy"), Some("3"), Some("orion")),
            ),
            (
                &["queue", "@orion", "ops.heavy", "3"],
                queue(Some("ops.heavy"), Some("3"), Some("orion")),
            ),
            (
                &["queue", "ops.heavy", "@orion", "3"],
                queue(Some("ops.heavy"), Some("3"), Some("orion")),
            ),
            (
                &["queue", "ops.heavy", "3", "@orion"],
                queue(Some("ops.heavy"), Some("3"), Some("orion")),
            ),
            // `fmt` takes any number of paths, in order and as typed — a command word among
            // them — `-` for stdin, and a position-free `--check`.
            (&["fmt"], fmt(&[], false)),
            (
                &["fmt", "bosse.afk", "my dir", "媒体/夜間.afk"],
                fmt(&["bosse.afk", "my dir", "媒体/夜間.afk"], false),
            ),
            (&["fmt", "validate"], fmt(&["validate"], false)),
            (&["fmt", "-"], fmt(&["-"], false)),
            (
                &["--check", "fmt", "a.afk", "b"],
                fmt(&["a.afk", "b"], true),
            ),
            (
                &["fmt", "a.afk", "--check", "b"],
                fmt(&["a.afk", "b"], true),
            ),
            (&["fmt", "--check", "-"], fmt(&["-"], true)),
            (&["self-uninstall"], self_uninstall(false, false, false)),
            (
                &["--config", "self-uninstall", "--yes"],
                self_uninstall(true, true, false),
            ),
            (
                &["--dry-run", "self-uninstall", "--yes"],
                self_uninstall(true, false, true),
            ),
            // `self-update` keeps the binary's own channel, and either flag, on either side
            // of the word, names the one to move to.
            (&["self-update"], self_update(None)),
            (
                &["self-update", "--nightly"],
                self_update(Some(Channel::Nightly)),
            ),
            (
                &["--nightly", "self-update"],
                self_update(Some(Channel::Nightly)),
            ),
            (
                &["self-update", "--stable"],
                self_update(Some(Channel::Stable)),
            ),
            (
                &["--stable", "self-update"],
                self_update(Some(Channel::Stable)),
            ),
            // The plugin verbs (ADR-0082 §10) take their one positional as typed — a scoped
            // `@scope/leaf` included, which is a name and not a target (ADR-0079 §2i) — and a
            // missing one crosses as `None`.
            (&["install"], Route::Install(None)),
            (
                &["install", "@testplugs/webui"],
                Route::Install(owned(Some("@testplugs/webui"))),
            ),
            // `doc`: the first value is the PATH only when it looks like one (`.afk`, `.`,
            // `..`, or starting `./`, `../` or `/`), then the package and the name. An import
            // path, `std:list`, `@afkd/linear`, `harbor/webapp`, never looks like a PATH.
            (&["doc"], doc(None, None, None)),
            (&["doc", "list"], doc(None, Some("list"), None)),
            (
                &["doc", "list", "map"],
                doc(None, Some("list"), Some("map")),
            ),
            (
                &["doc", "std:list", "map"],
                doc(None, Some("std:list"), Some("map")),
            ),
            (
                &["doc", "@afkd/linear", "issue"],
                doc(None, Some("@afkd/linear"), Some("issue")),
            ),
            (
                &["doc", "harbor/webapp", "Stage"],
                doc(None, Some("harbor/webapp"), Some("Stage")),
            ),
            (
                &["doc", "x.afk", "deploy", "Stage"],
                doc(Some("x.afk"), Some("deploy"), Some("Stage")),
            ),
            (
                &["doc", ".", "deploy"],
                doc(Some("."), Some("deploy"), None),
            ),
            (
                &["doc", "..", "deploy"],
                doc(Some(".."), Some("deploy"), None),
            ),
            (
                &["doc", "./conf", "deploy"],
                doc(Some("./conf"), Some("deploy"), None),
            ),
            (
                &["doc", "../conf", "deploy", "REPO"],
                doc(Some("../conf"), Some("deploy"), Some("REPO")),
            ),
            (
                &["doc", "/srv/afkd", "deploy"],
                doc(Some("/srv/afkd"), Some("deploy"), None),
            ),
            (&["doc", "x.afk"], doc(Some("x.afk"), None, None)),
            (&["doc", "日本", "語"], doc(None, Some("日本"), Some("語"))),
            (&["doc", "-h"], Route::Help),
            (&["doc", "test", "-h"], Route::Help),
            (&["update"], Route::Update(None)),
            (&["update", "linear"], Route::Update(owned(Some("linear")))),
            (
                &["uninstall", "@テスト/媒体"],
                Route::Uninstall(owned(Some("@テスト/媒体"))),
            ),
        ];
        for (argv, want) in rows {
            assert_eq!(route(argv), want, "{argv:?}");
        }
    }

    #[test]
    fn every_refused_argv_names_its_offenders() {
        const INSTALL: &str =
            "install writes this host's own plugins root: run it on that host instead";
        const STDIN: &str = "stdin is formatted alone: afkd fmt -";
        const LINT: &str = "lint reads this host's own files: run it on that host instead";
        const TEST: &str = "test reads this host's own files: run it on that host instead";
        const DOC: &str = "doc reads this host's own files: run it on that host instead";
        const ONE_CHANNEL: &str = "self-update moves to one channel: --nightly or --stable";
        const VERBOSE: &str = "-v belongs to a script: afkd -v FILE [ARGS...]";
        let rows: Vec<(&[&str], Route)> = vec![
            // Unknown switches — `-i` among them since ADR-0060 removed it — and a surplus
            // value refuse, even beside valid words. Only the first bare value is a command
            // word, so one past a PATH is a surplus too.
            (&["-i"], refused(&["-i"])),
            (&["--interactive"], refused(&["--interactive"])),
            (&["-z"], refused(&["-z"])),
            (&["my.conf", "--bogus"], refused(&["--bogus"])),
            (&["a.conf", "b.conf"], refused(&["b.conf"])),
            (&["x.afk", "fmt"], refused(&["fmt"])),
            (&["validate", "a.conf", "doctor"], refused(&["doctor"])),
            (&["fire", "lunchbox.develop"], refused(&["lunchbox.develop"])),
            // `--log-format`: an unknown value by its token, a missing one by the flag name and
            // only once, and with a non-diagnostics word by the canonical name.
            (&["--log-format=xml"], refused(&["--log-format=xml"])),
            (&["validate", "--log-format=xml"], refused(&["--log-format=xml"])),
            (&["--log-format"], refused(&["--log-format"])),
            (&["validate", "--log-format"], refused(&["--log-format"])),
            (&["status", "--log-format=json"], refused(&["--log-format"])),
            (&["status", "--log-format=xml"], refused(&["--log-format=xml"])),
            (&["--log-format=xml", "--install", "a.afk"], refused(&["--log-format=xml"])),
            // An option given a value it does not take is refused by the word as typed, named
            // once, and counts as not given: no help, no version, no bare-name repeat from the
            // command-word checks.
            (&["--bogus=1"], refused(&["--bogus=1"])),
            (&["--managed=1"], refused(&["--managed=1"])),
            (&["--help=x"], refused(&["--help=x"])),
            (&["-h=x"], refused(&["-h=x"])),
            (&["-V=1"], refused(&["-V=1"])),
            (&["fmt", "--check=1"], refused(&["--check=1"])),
            (&["--yes=1", "self-uninstall"], refused(&["--yes=1"])),
            (&["--abandon=1", "stop", "svc"], refused(&["--abandon=1"])),
            (&["--yes=1"], refused(&["--yes=1"])),
            (&["self-update", "--nightly=1"], refused(&["--nightly=1"])),
            (&["--stable=", "self-update"], refused(&["--stable="])),
            (&["status", "--managed=1"], refused(&["--managed=1"])),
            (&["--managed="], refused(&["--managed="])),
            (&["-z=1"], refused(&["-z=1"])),
            (&["-hz=1"], refused(&["-z=1"])),
            (&["-zh=1"], refused(&["-z", "-h=1"])),
            (&["--bogus=münchen テスト"], refused(&["--bogus=münchen テスト"])),
            // The run-only flags behind a command word: one generic block, so a row per verb
            // whose positionals are collected differently.
            (&["validate", "--managed"], refused(&["--managed"])),
            (&["top", "--managed"], refused(&["--managed"])),
            (&["--managed", "lint"], refused(&["--managed"])),
            // `test` reads this host's files and prints its own lines: no target, no format.
            (&["test", "@orion"], hinted(&["@orion"], TEST)),
            (&["@orion", "test", "x.afk", "a"], hinted(&["@orion"], TEST)),
            // `doc` reads this host's files and prints its own text: no target, no format, and
            // a value past the package and its name is a surplus.
            (&["doc", "@orion"], hinted(&["@orion"], DOC)),
            (&["@orion", "doc", "list"], hinted(&["@orion"], DOC)),
            (&["doc", "list", "map", "@orion"], hinted(&["@orion"], DOC)),
            (&["doc", "list", "map", "x"], refused(&["x"])),
            (&["doc", "x.afk", "list", "map", "x", "y"], refused(&["x", "y"])),
            (&["doc", "list", "--log-format=json"], refused(&["--log-format"])),
            (&["doc", "--managed"], refused(&["--managed"])),
            (&["doc", "--check"], refused(&["--check"])),
            (&["doc", "--update"], refused(&["--update"])),
            (&["test", "--log-format=json"], refused(&["--log-format"])),
            (&["--log-format", "json", "test"], refused(&["--log-format"])),
            (&["test", "--managed"], refused(&["--managed"])),
            (&["test", "--check"], refused(&["--check"])),
            (&["stop", "--log-format=json", "svc"], refused(&["--log-format"])),
            (&["restart", "--managed", "svc"], refused(&["--managed"])),
            (&["queue", "--log-format=json"], refused(&["--log-format"])),
            (&["fmt", "--log-format", "json"], refused(&["--log-format"])),
            (&["fmt", "--managed"], refused(&["--managed"])),
            // A misused target refuses ahead of help and version, by the token as typed. A
            // bare `@` names no host and leaves the slot free; a second `@…` is the offender;
            // a `/`-bearing `@` word is an ordinary value, so it is the PATH and the word
            // after it the surplus — and a plugin name is not position-free.
            (&["@thing"], refused(&["@thing"])),
            (&["@orion", "--help"], refused(&["@orion"])),
            (&["@orion", "-V"], refused(&["@orion"])),
            (&["@", "top"], refused(&["@"])),
            (&["@", "@orion", "top"], refused(&["@"])),
            (&["@a", "@b", "top"], refused(&["@b"])),
            (&["@a/b", "install"], refused(&["install"])),
            (&["@/run/afkd/sock", "top"], refused(&["top"])),
            // A target on a command that names no daemon refuses mute where there is no verb
            // to state a rule for — the bare run above, `trace` (its remote form is a live
            // card), `fmt` — and composes with the run-only-flag block, which decides first.
            (&["@orion", "trace", "x"], refused(&["@orion"])),
            (&["fmt", "@orion", "a.afk"], refused(&["@orion"])),
            (&["@orion", "trace", "--log-format=json"], refused(&["--log-format", "@orion"])),
            // The host-local verbs state their rule (ADR-0079 §2j), the verb's sentence and
            // not the target's spelling, under whatever the offender list grows to.
            (&["@orion", "install", "linear"], hinted(&["@orion"], INSTALL)),
            (
                &["update", "linear", "@orion"],
                hinted(&["@orion"], "update writes this host's own plugins root: run it on that host instead"),
            ),
            (
                &["@orion", "uninstall", "linear"],
                hinted(&["@orion"], "uninstall writes this host's own plugins root: run it on that host instead"),
            ),
            (
                &["plugins", "@orion"],
                hinted(&["@orion"], "plugins lists this host's own plugins root: run it on that host instead"),
            ),
            (
                &["self-uninstall", "--yes", "@orion"],
                hinted(&["@orion"], "self-uninstall removes this host's own afkd: run it on that host instead"),
            ),
            (
                &["@orion", "self-update"],
                hinted(&["@orion"], "self-update replaces this host's own afkd: run it on that host instead"),
            ),
            (&["lint", "@orion"], hinted(&["@orion"], LINT)),
            (&["@orion", "lint", "x.afk"], hinted(&["@orion"], LINT)),
            (&["@münchen.example:9000", "install", "linear"], hinted(&["@münchen.example:9000"], INSTALL)),
            (&["@[::1]:8788", "install", "linear"], hinted(&["@[::1]:8788"], INSTALL)),
            (&["@テスト", "install", "linear"], hinted(&["@テスト"], INSTALL)),
            (&["@", "install"], refused(&["@"])),
            (
                &["@orion", "plugins", "extra"],
                hinted(&["@orion", "extra"], "plugins lists this host's own plugins root: run it on that host instead"),
            ),
            (&["@orion", "install", "--log-format=json"], hinted(&["--log-format", "@orion"], INSTALL)),
            (
                &["@a", "@b", "uninstall"],
                hinted(&["@b", "@a"], "uninstall writes this host's own plugins root: run it on that host instead"),
            ),
            // A remote `validate` or `doctor` answers for the daemon's own config, so a PATH
            // beside a target refuses with the operator's own target and verb echoed back.
            (
                &["@orion", "validate", "some.conf"],
                hinted(&["some.conf"], "a remote validate answers for the daemon's own config: afkd @orion validate"),
            ),
            (
                &["doctor", "some.conf", "@münchen.example:9000"],
                hinted(
                    &["some.conf"],
                    "a remote doctor answers for the daemon's own config: afkd @münchen.example:9000 doctor",
                ),
            ),
            // `top`'s retired `<ip:port>` positional points at the target spelling (ADR-0069).
            (&["top", "orion"], hinted(&["orion"], "name the daemon with a target: afkd @orion top")),
            (&["@orion", "top", "extra"], hinted(&["extra"], "name the daemon with a target: afkd @extra top")),
            // A positional on a verb that takes none — the target opens no slot — and a
            // surplus past the one slot, or `queue`'s two, refuses plainly.
            (&["@orion", "status", "x.conf"], refused(&["x.conf"])),
            (&["plugins", "x.conf"], refused(&["x.conf"])),
            (&["@orion", "reload", "other.conf"], refused(&["other.conf"])),
            (&["self-uninstall", "daemon.afk"], refused(&["daemon.afk"])),
            (&["self-update", "extra"], refused(&["extra"])),
            (&["self-update", "--nightly", "afkd-x86_64-linux"], refused(&["afkd-x86_64-linux"])),
            (&["stop", "a", "b"], refused(&["b"])),
            (&["trace", "a", "b"], refused(&["b"])),
            (&["tool-proxy", "a", "b"], refused(&["b"])),
            (&["@orion", "tool-proxy", "a"], refused(&["@orion"])),
            (&["lint", "a", "b"], refused(&["b"])),
            (&["queue", "ops.heavy", "3", "extra"], refused(&["extra"])),
            // Each command's own flags are refused beside any other command, or none.
            (&["start", "--abandon", "svc"], refused(&["--abandon"])),
            (&["--abandon"], refused(&["--abandon"])),
            (&["--check"], refused(&["--check"])),
            (&["status", "--check"], refused(&["--check"])),
            (&["--check", "lint"], refused(&["--check"])),
            // `--update` belongs to `test`, whatever the other command or none.
            (&["fmt", "--update"], refused(&["--update"])),
            (&["--update", "fmt", "a.afk"], refused(&["--update"])),
            (&["--update"], refused(&["--update"])),
            (&["update", "--update"], refused(&["--update"])),
            (&["lint", "--update"], refused(&["--update"])),
            (&["test", "--update=1"], refused(&["--update=1"])),
            (&["--yes"], refused(&["--yes"])),
            (&["fmt", "--config"], refused(&["--config"])),
            (&["uninstall", "x", "--dry-run"], refused(&["--dry-run"])),
            (&["update", "--nightly"], refused(&["--nightly"])),
            (&["--stable"], refused(&["--stable"])),
            (&["self-uninstall", "--stable", "--nightly"], refused(&["--nightly", "--stable"])),
            // `self-update` moves to one channel, so both flags are refused, with the spelling.
            (&["self-update", "--nightly", "--stable"], hinted(&["--nightly", "--stable"], ONE_CHANNEL)),
            (&["--stable", "self-update", "--nightly"], hinted(&["--nightly", "--stable"], ONE_CHANNEL)),
            // `fmt -` formats stdin alone: every other value is refused, with the spelling.
            (&["fmt", "-", "a.afk"], hinted(&["a.afk"], STDIN)),
            (&["fmt", "a.afk", "-", "b"], hinted(&["a.afk", "b"], STDIN)),
            (&["fmt", "-", "-"], hinted(&["-"], STDIN)),
            // `--install FILE` stands alone: beside a command word it is the offender, and
            // beside it the run's flags, a PATH, a surplus or a target are.
            (&["--install", "a.afk", "extra"], refused(&["extra"])),
            (&["validate", "--install", "a.afk"], refused(&["--install"])),
            (&["--install", "a.afk", "status"], refused(&["--install"])),
            (&["--install", "a.afk", "--managed"], refused(&["--managed"])),
            (&["--log-format", "json", "--install", "a.afk"], refused(&["--log-format"])),
            (&["@h", "--install", "a.afk"], refused(&["@h"])),
            (&["--install", "a.afk", "--install", "b.afk"], refused(&["--install"])),
            // `-v` belongs to a script, which never reaches this parse: anywhere here it is
            // refused by the word as typed, with the spelling, a misused target's rule first.
            (&["-v"], hinted(&["-v"], VERBOSE)),
            (&["--verbose"], hinted(&["--verbose"], VERBOSE)),
            (&["-v", "validate", "x.afk"], hinted(&["-v"], VERBOSE)),
            (&["status", "--verbose"], hinted(&["--verbose"], VERBOSE)),
            (&["-v", "daemon.afk"], hinted(&["-v"], VERBOSE)),
            (&["-v", "--help"], hinted(&["-v"], VERBOSE)),
            (&["-v", "--verbose"], hinted(&["-v", "--verbose"], VERBOSE)),
            (&["-v=1"], hinted(&["-v=1"], VERBOSE)),
            (&["--verbose=日本"], hinted(&["--verbose=日本"], VERBOSE)),
            (&["-hv"], hinted(&["-v"], VERBOSE)),
            (&["-v", "--managed", "s.afk"], hinted(&["-v"], VERBOSE)),
            (&["@orion", "-v", "lint"], hinted(&["-v", "@orion"], LINT)),
        ];
        for (argv, want) in rows {
            assert_eq!(route(argv), want, "{argv:?}");
        }
    }

    #[test]
    fn a_scripts_options_come_before_its_path() {
        // `-v` or `--verbose`, and `--log-format` in either spelling, each once and in any
        // order, then the path; a word after the path is the script's, however it reads.
        let rows: Vec<(&[&str], ScriptCall)> = vec![
            (&["-v", "s.afk"], call("s.afk", &[], true, false)),
            (
                &["--verbose", "s.afk", "a"],
                call("s.afk", &["a"], true, false),
            ),
            (
                &["--log-format", "json", "s.afk"],
                call("s.afk", &[], false, true),
            ),
            (
                &["--log-format=json", "s.afk"],
                call("s.afk", &[], false, true),
            ),
            (
                &["--log-format", "console", "s.afk"],
                call("s.afk", &[], false, false),
            ),
            (
                &["--log-format=console", "-v", "s.afk"],
                call("s.afk", &[], true, false),
            ),
            (
                &["-v", "--log-format=json", "s.afk", "-v", "--verbose"],
                call("s.afk", &["-v", "--verbose"], true, true),
            ),
            (
                &[
                    "--log-format",
                    "json",
                    "--verbose",
                    "./日本 語.afk",
                    "",
                    "@x",
                ],
                call("./日本 語.afk", &["", "@x"], true, true),
            ),
        ];
        for (argv, want) in rows {
            assert_eq!(script_candidate(&words(argv)), Some(want), "{argv:?}");
        }
        // Any other word before the path, a repeated option or a format afkd has not got
        // leaves the words to the parse, which refuses them.
        for typed in [
            &["-v"][..],
            &["-v", "-v", "s.afk"],
            &["-v", "--verbose", "s.afk"],
            &["--log-format=json", "--log-format", "json", "s.afk"],
            &["--log-format=yaml", "s.afk"],
            &["--log-format", "s.afk"],
            &["--log-format"],
            &["-v", "--managed", "s.afk"],
            &["-v", "@orion", "s.afk"],
            &["-v", "validate", "s.afk"],
            &["-v", "--", "s.afk"],
            &["-v", "-", "s.afk"],
            &["-vh", "s.afk"],
            &["-v=1", "s.afk"],
            &["--verbose=1", "s.afk"],
            &["--log-format=json", "-x", "s.afk"],
        ] {
            assert_eq!(script_candidate(&words(typed)), None, "{typed:?}");
        }
    }
}
