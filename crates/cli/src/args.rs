//! Argument parsing with `lexopt` (ADR-0003, ADR-0029).
//!
//! We classify the raw arguments into a single [`Route`], deciding routing and
//! exit code explicitly rather than letting a parser library impose its own
//! help/version/error behavior. Running is the **default action** (ADR-0029):
//! `validate`, `doctor`, `status`, `top`, `unpack-skills`, `plugins`, `install`, `update`,
//! `uninstall`, `trace`, `reload`, `runs`, `fmt`, `self-uninstall`,
//! `queue` and the four service control verbs (`start`, `stop`, `restart`, `run`) are the
//! **nineteen** public command words, and the bare invocation is the only way to start the
//! daemon. The fifth service control verb is not a word but a flag: `stop --abandon`
//! (ADR-0083 §1.4), position-free like every flag and refused beside any other command. Help is
//! the idiomatic `-h`/`--help` flag, not a command. The **first** bare value is
//! reserved-word-or-positional-`PATH`: a word we do not recognize is the config
//! `PATH` for the implicit run, **not** a refusal (so `afkd srvices` runs
//! `./srvices` and faults on load, and `./validate` names a file). The implicit run,
//! `validate`, `doctor` and `trace` each accept one optional positional `PATH`, and `runs`
//! one optional positional *service*;
//! `status`, `top`, `unpack-skills`, `plugins`, `reload` and `self-uninstall` accept none; each *service* control verb
//! takes one **required** positional, the service name — `reload` is the asymmetric sixth,
//! global like the wire command it sends, so it refuses a positional the way `status` does.
//! The three plugin verbs (ADR-0082 §10) take one positional each, and are the only
//! commands whose positional is neither a config file nor a daemon's service: `install`
//! takes a **required** *source* — a plugin name, a path or a URL, which `afkd-app`
//! resolves in that order through the published index (ADR-0082 §11) — `uninstall` a
//! **required** plugin *name*, and `update` an **optional** one — omitting it sweeps every
//! installed plugin.
//! Every command takes **at most one** positional but two exceptions. `queue`, the seventh
//! verb (ADR-0079 §2e), takes an optional lane *and* an optional capacity, and the
//! second slot is only ever fillable once its own command word has been read — so no other
//! command's surplus refusal changes. `fmt` (ADR-0029's 2026-10-02 amendment) takes **any
//! number** of paths, collected the same way: only once its word has been read. Its one flag,
//! `--check`, is position-free like every flag and refused beside any other command, and so are
//! `self-uninstall`'s three, `--yes`, `--config` and `--dry-run`. A surplus positional — or any positional at all to a
//! command that takes none — is unrecognized input, and so are unknown **switches**. The
//! seven verbs join the reserved set like every command word before them, so a config file
//! named `stop` is now spelled `./stop` (ADR-0029's escape hatch, unchanged).
//!
//! One argument belongs to the **invocation** rather than to a command: a value spelled
//! `@host[:port]` is the **target**, the daemon to aim at (ADR-0079). It is decided
//! before the first-bare-value rule runs, so it is position-free (`afkd @orion top` and
//! `afkd top @orion` are the same invocation) and never consumes the `PATH` slot. The
//! daemon-facing commands may name a daemon — `top`, `status`, `reload`, `runs`, `queue` and
//! the five service control verbs (ADR-0079 §2a/§2b/§2d/§2e); anywhere else the selector is
//! unrecognized input, refused by the token as typed. The sigil is reserved like a command
//! word, so a config file literally named `@thing` is spelled `./@thing`, exactly as
//! `./validate` is. One `@…` word is **not** a target: one holding a `/` is a scoped plugin
//! name (`@scope/leaf`, ADR-0082 §9), which a target can never be, so it falls through to
//! the ordinary classification and reaches the plugin verb that takes it (ADR-0079 §2i) —
//! and, unlike a target, it is therefore not position-free.

use afkd_app::ControlVerb;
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
    /// `daemon.afkd`). The live dashboard is a separate client (`afkd top`, ADR-0060),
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
        /// explicit, non-inherited guard that keeps the sweep from ever running for a
        /// transient `afkd`.
        managed: bool,
    },
    /// Offline validation (ADR-0010, ADR-0079 §2g): load + construct a config and report,
    /// without starting the supervisor. `doctor`'s two-transport shape, and for the same
    /// reason it is the other command that keeps a local positional: with **no** target it
    /// validates a file on *this* host, and with one it asks the named daemon to re-read
    /// **its own** config — the dry run a reload is not — so a positional beside a target is
    /// a refusal, not a file that crosses.
    Validate {
        /// The optional positional config path, local arm only. `None` ⇒ the default
        /// `daemon.afkd`.
        path: Option<String>,
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ the local validation. A
        /// configured `top { endpoint }` deliberately does **not** fill this (see
        /// `afkd_app::query_validate`): silently reporting on another machine's config when
        /// the operator named a local file would make the command a lie.
        target: Option<String>,
        /// Whether `--log-format=json` was given: each diagnostic is written as one §18.1
        /// JSON object per line in place of the card's rows (lang-v2 §18.1).
        json: bool,
    },
    /// Host-readiness diagnosis (ADR-0014, ADR-0079 §2f): `validate` plus a readiness
    /// pass — load + construct a config, then ask whether a host can run it. Two
    /// transports, and one of the two target-consuming commands that keep a local positional
    /// ([`Validate`](Route::Validate) is the other):
    /// with **no** target it takes `validate`'s optional `PATH` and probes *this* host,
    /// and with one it asks the named daemon to probe **its** host against **its own**
    /// config — so a positional beside a target is a refusal, not a file that crosses.
    Doctor {
        /// The optional positional config path, local arm only. `None` ⇒ the default
        /// `daemon.afkd`.
        path: Option<String>,
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ the local pass. A
        /// configured `top { endpoint }` deliberately does **not** fill this (see
        /// `afkd_app::query_doctor`): silently aiming `afkd doctor ./my.conf` at another
        /// machine would make the command a lie.
        target: Option<String>,
        /// Whether `--log-format=json` was given, as for [`Validate`](Route::Validate).
        json: bool,
    },
    /// Query a daemon's status (ADR-0059, ADR-0079 §2b): the local per-home snapshot plus
    /// the run-lock, or — when the invocation names a daemon — the status document that
    /// daemon serves over its control wire. Takes no positional (the snapshot is per-home,
    /// not per-config); the daemon to ask is the invocation's `@host[:port]` target.
    Status {
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ the local snapshot
        /// (or the client `top { endpoint }` default).
        target: Option<String>,
    },
    /// Attach the live dashboard to a running daemon (ADR-0060 §1/§7): the `afkd top`
    /// client. Takes **no** positional — the daemon to attach to is named by the
    /// invocation's `@host[:port]` target (ADR-0079), whose port defaults to 8788;
    /// `None` ⇒ the local UDS (or the client `top { endpoint }` default). Takes no
    /// `--log-format` and refuses any positional, pointing at the selector.
    Top {
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ local UDS /
        /// configured default.
        target: Option<String>,
    },
    /// Bulk-unpack every compiled-in bundled skill into `~/.config/afkd/skills` (ADR-0062
    /// amendment). A flat single-word command like `status`: takes no positional and
    /// no `--log-format`; a surplus positional or unknown flag refuses.
    UnpackSkills,
    /// List the plugins installed under this host's config directory (ADR-0082). A flat
    /// single-word command like `unpack-skills`: it reads *this* host's `plugins` root, so
    /// it takes no positional, no `--log-format` and no `@host` target.
    Plugins,
    /// Fetch a plugin from a source and place it under this host's plugins root (ADR-0082
    /// §10/§11). Takes **one required** positional — a local path, a git URL or a `.tar.gz`
    /// URL; `None` is a usage line + exit 2, like a control verb's missing service. Reads
    /// and writes *this* host's directories, so it takes no `@host` target and no
    /// `--log-format`.
    Install(Option<String>),
    /// Re-resolve installed plugins' recorded sources and advance them (ADR-0082 §10).
    /// Takes **one optional** positional, the plugin to advance; `None` sweeps every
    /// installed plugin. Local like `install`: no target, no `--log-format`.
    Update(Option<String>),
    /// Remove an installed plugin — its directory under the plugins root (ADR-0082 §10). Takes
    /// **one required** positional, the plugin name; `None` is a usage line + exit 2. Local
    /// like its two siblings.
    Uninstall(Option<String>),
    /// Remove everything afkd left on this machine (`afkd self-uninstall`), asking per item
    /// on a terminal. Takes no positional, no `--log-format` and no `@host` target: it
    /// removes *this* host's afkd.
    SelfUninstall {
        /// Whether `--yes` was given: remove items 1 to 6 without asking.
        yes: bool,
        /// Whether `--config` was given: the operator's configuration goes too.
        config: bool,
        /// Whether `--dry-run` was given: list, and change nothing.
        dry_run: bool,
    },
    /// Render a completed run's tree from its persisted `trace.jsonl`, **offline** (no
    /// daemon, no socket; ADR-0068 decision 5). Takes **one optional** positional — a
    /// `trace.jsonl` path, a run directory, or a `<service>/<run>` under
    /// `~/.local/state/afkd/runs`; `None` prints a usage line and exits 2. Takes no
    /// `--log-format` and refuses a surplus second positional, like
    /// `validate`.
    Trace(Option<String>),
    /// Send one operator verb to a running daemon over its control wire and report what it
    /// did (ADR-0079 §2a) — the scripted counterpart of the dashboard's `s`/`x`/`r`/`t` keys,
    /// with no TUI. Takes **one required** positional (the service, qualified as the daemon
    /// knows it): `None` is a usage line + exit 2, and a second value is a surplus refusal.
    /// Carries the invocation's `@host[:port]` target like `top` does; `None` ⇒ the local
    /// control socket (or the client `top { endpoint }` default). Takes no `--log-format`.
    Control {
        /// Which of the five verbs was typed — `stop --abandon` arrives as
        /// [`ControlVerb::Abandon`].
        verb: ControlVerb,
        /// The service to act on, or `None` when none was given (a usage refusal).
        service: Option<String>,
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ local UDS /
        /// configured default.
        target: Option<String>,
    },
    /// Ask a running daemon to re-read **its own** config and apply it, then report whether
    /// it went live (ADR-0079 §2a amendment) — the scripted counterpart of the dashboard's
    /// `Ctrl+R` and of `SIGHUP`, which alone could never report anything. The sixth operator
    /// verb, and the asymmetric one: the wire's `Command::Reload` names no service, so this
    /// takes **no** positional and refuses one like `status` does. Carries the invocation's
    /// `@host[:port]` target; `None` ⇒ the local control socket (or the client
    /// `top { endpoint }` default). Takes no `--log-format`.
    Reload {
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ local UDS /
        /// configured default.
        target: Option<String>,
    },
    /// Takes **one optional** positional, a service to narrow to (`trace`'s grammar, not
    /// `status`'s); omitting it lists every service that has runs, and a second value is a
    /// surplus refusal. Carries the invocation's `@host[:port]` target; `None` ⇒ this host's
    /// disk (or the client `top { endpoint }` default). Takes no `--log-format`.
    Runs {
        /// The service to narrow to, spelled as the daemon knows it; `None` ⇒ every service.
        service: Option<String>,
        target: Option<String>,
    },
    /// Read or set a **queue lane's** capacity on a running daemon (ADR-0079 §2e) — the
    /// scripted counterpart of the dashboard's `+`/`-`. The seventh verb, and the only one
    /// with **two** positionals: the lane (spelled as the daemon spells it) and the capacity to
    /// set it to. `None`/`None` ⇒ list every lane the daemon's services name; `Some`/`None` ⇒
    /// print that one lane's current capacity; `Some`/`Some` ⇒ set it, absolutely (the wire
    /// carries a target, never a delta). Carries the invocation's `@host[:port]` target;
    /// `None` ⇒ the local control socket (or the client `top { endpoint }` default). Takes no
    /// `--log-format`.
    Queue {
        /// The lane to read or set, as the daemon spells it; `None` ⇒ list every lane.
        queue: Option<String>,
        /// The capacity to set, carried **as typed**: the parser stays a pure classifier
        /// (ADR-0003), so `main` is what parses it to a number and refuses one outside
        /// `0..=MAX_QUEUE_CAPACITY`. `None` ⇒ a read, not a set.
        capacity: Option<String>,
        /// The `@host[:port]` target with its sigil stripped; `None` ⇒ local UDS /
        /// configured default.
        target: Option<String>,
    },
    /// Format `.afkd` files in place with the canonical printer (`afkd fmt`, ADR-0029's
    /// 2026-10-02 amendment). Takes **any number** of positionals — files, directories to walk,
    /// or a lone `-` for stdin — and none means the current directory. Reads and writes files
    /// only: no config is loaded, and no target or `--log-format` is taken.
    Fmt {
        /// The paths as typed, in order; empty ⇒ the current directory, `["-"]` ⇒ stdin. A `-`
        /// beside anything else was refused here, so it only ever arrives alone.
        paths: Vec<String>,
        /// Whether `--check` was given: change nothing, list what would change, and fail if
        /// anything would.
        check: bool,
    },
    /// One or more switches (or a surplus positional) we do not recognize; refuse
    /// with the offenders, and — where the refusal has a spelling to point at — a
    /// one-line hint.
    Unrecognized {
        /// The offending tokens, as typed.
        words: Vec<String>,
        /// What to type instead, rendered as the `→` line under the refusal (ADR-0074's
        /// shape). `None` for the ordinary refusal, which is one line and nothing else.
        hint: Option<String>,
    },
}

impl Route {
    /// The plain refusal: unrecognized input with no `→` line — the sites with no
    /// spelling to point at.
    pub(crate) fn unrecognized(words: Vec<String>) -> Self {
        Route::Unrecognized { words, hint: None }
    }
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
    /// List the installed plugins (`plugins`, ADR-0082).
    Plugins,
    /// Fetch and place a plugin (`install`, ADR-0082 §10).
    Install,
    /// Advance installed plugins (`update`, ADR-0082 §10).
    Update,
    /// Remove an installed plugin (`uninstall`, ADR-0082 §10).
    Uninstall,
    /// Remove afkd itself from this machine (`self-uninstall`).
    SelfUninstall,
    /// Render a past run's tree from its `trace.jsonl` offline (`trace`, ADR-0068).
    Trace,
    /// One of the five one-shot control verbs (`start`/`stop`/`restart`/`run`, and
    /// `stop --abandon`; ADR-0079 §2a, ADR-0083 §1.4), carrying which verb was typed.
    Control(ControlVerb),
    /// The one-shot config reload (`reload`, ADR-0079 §2a amendment). Not a
    /// [`ControlVerb`]: that enum is service-shaped (its `command(service)` and settle edge
    /// both name one), and a reload is global.
    Reload,
    /// The run-corpus listing (`runs`, ADR-0079 §2d).
    Runs,
    /// The queue-lane read/set (`queue`, ADR-0079 §2e). Like [`Reload`](Command::Reload) it is
    /// not a [`ControlVerb`]: it names a lane, not a service.
    Queue,
    /// The formatter (`fmt`, ADR-0029's 2026-10-02 amendment).
    Fmt,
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
    // / `doctor` / `trace` take it as their `PATH`, and `status` / `top` /
    // `unpack-skills` take none, so a value there is a surplus refusal.
    let mut positional: Option<String> = None;
    // The **second** positional, which only `queue` has (ADR-0079 §2e): the capacity to set the
    // lane named by the first to. Filled only once `Command::Queue` is the chosen command
    // word, so every other command's second value stays the surplus refusal it always was.
    let mut second: Option<String> = None;
    // Every value after `fmt`, which alone takes any number of them. Filled only once
    // `Command::Fmt` is the chosen command word, as `second` is for `queue`.
    let mut fmt_paths: Vec<String> = Vec::new();
    // The invocation's `@host[:port]` target (ADR-0079), sigil stripped, and the token as
    // typed — the sigil-included spelling a misuse refusal prints. Filled from anywhere in
    // the argv; only `top` may consume it.
    let mut target: Option<String> = None;
    let mut target_token: Option<String> = None;
    // The `--log-format` flag (ADR-0059): `console` (default) or `json`, for the run and for
    // the two diagnostics commands `validate` and `doctor` (lang-v2 §18.1).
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
    // The `--abandon` flag (ADR-0083 §1.4): `stop`'s one modifier, turning it into the
    // abandon verb. Recorded here and resolved once the command word is known, so it is
    // position-free like every other flag.
    let mut abandon_seen = false;
    // The `--check` flag: `fmt`'s one modifier, resolved once the command word is known like
    // `--abandon`, so it is position-free.
    let mut check_seen = false;
    // `self-uninstall`'s three flags, resolved like `--check` once the command word is known.
    let mut yes_seen = false;
    let mut config_seen = false;
    let mut dry_run_seen = false;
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
            Long("abandon") => abandon_seen = true,
            Long("check") => check_seen = true,
            Long("yes") => yes_seen = true,
            Long("config") => config_seen = true,
            Long("dry-run") => dry_run_seen = true,
            Value(val) => {
                let word = val.to_string_lossy().into_owned();
                // A `/` in the word is what tells a plugin scope from a daemon (ADR-0079
                // §2i): a target is an address or a DNS name and can never hold one, while
                // `@scope/leaf` is a plugin name (ADR-0082 §9) and has to reach the verb
                // that takes it. Decided from the token alone, with no lookahead at the
                // command word, so the selector stays position-free and the parser stays a
                // pure classifier (ADR-0003) — a `/`-bearing `@` word simply falls through
                // to the ordinary first-bare-value classification below.
                let selector = word.strip_prefix('@').filter(|_| !word.contains('/'));
                if let Some(host) = selector {
                    // The invocation's target (ADR-0079), decided BEFORE the
                    // first-bare-value rule: the sigil can be neither a command word nor a
                    // bare `PATH`, so classifying it here is what makes it position-free.
                    // This arm touches neither `first_value_seen` nor `positional`, so
                    // `afkd @orion top` still reads `top` as the command word and
                    // `afkd top @orion` still leaves the positional slot empty.
                    if host.is_empty() || target.is_some() {
                        // A bare `@` names no host, and a second `@…` names a second
                        // daemon: both are unrecognized input, refused by the token as
                        // typed. The bare sigil leaves the slot free, so a real target
                        // alongside it still fills it and is not itself an offender.
                        unrecognized.push(word);
                    } else {
                        target = Some(host.to_string());
                        target_token = Some(word);
                    }
                } else if !first_value_seen {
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
                        // The installed-plugin listing (ADR-0082): reserved on the same
                        // terms as its neighbours, so a config file named `plugins` is
                        // spelled `./plugins`, and positional-free — it reads a per-home
                        // tree, not a config file.
                        "plugins" => command = Some(Command::Plugins),
                        // The three plugin verbs (ADR-0082 §10), reserved on the same
                        // terms as `plugins` beside them — so a config file named
                        // `update` is spelled `./update` — and each taking the one
                        // positional as a *source* or a plugin *name*, never a config
                        // file.
                        "install" => command = Some(Command::Install),
                        "update" => command = Some(Command::Update),
                        "uninstall" => command = Some(Command::Uninstall),
                        "trace" => command = Some(Command::Trace),
                        // The four control verb words (ADR-0079 §2a) are ordinary command
                        // words: reserved here, so `./stop` is how a config file of that name
                        // is named, and each takes the one positional as its *service*. `run`
                        // is reserved again by ADR-0029's ADR-0083 amendment, so a config
                        // file named `run` is `./run`.
                        "start" => command = Some(Command::Control(ControlVerb::Start)),
                        "stop" => command = Some(Command::Control(ControlVerb::Stop)),
                        "restart" => command = Some(Command::Control(ControlVerb::Restart)),
                        "run" => command = Some(Command::Control(ControlVerb::Run)),
                        // The sixth verb (ADR-0079 §2a amendment), reserved on the same
                        // terms — so `./reload` is how a config file of that name is
                        // spelled — but positional-free, since the reload it sends is
                        // global.
                        "reload" => command = Some(Command::Reload),
                        // The run listing (ADR-0079 §2d): reserved on the same terms — so a
                        // config file named `runs` is spelled `./runs` — and taking the one
                        // positional as its optional *service*, `trace`'s grammar.
                        "runs" => command = Some(Command::Runs),
                        // The seventh verb (ADR-0079 §2e), reserved on the same terms — so a
                        // config file named `queue` is spelled `./queue` — and the only one
                        // taking a second positional, its lane's capacity.
                        "queue" => command = Some(Command::Queue),
                        // The formatter, reserved by ADR-0029's 2026-10-02 amendment — so a
                        // config file named `fmt` is spelled `./fmt` — and the one command
                        // taking any number of positionals: the paths to format.
                        "fmt" => command = Some(Command::Fmt),
                        // Reserved on the same terms — a config file named `self-uninstall` is
                        // spelled `./self-uninstall` — and taking no positional. Not the plain
                        // `uninstall`, which is the plugin verb's.
                        "self-uninstall" => command = Some(Command::SelfUninstall),
                        _ => positional = Some(word),
                    }
                } else if matches!(command, Some(Command::Fmt)) {
                    // `fmt` takes every later value as a path, so its surplus never arises.
                    fmt_paths.push(word);
                } else if positional.is_none() {
                    // A later value fills the one PATH slot if still empty …
                    positional = Some(word);
                } else if second.is_none() && matches!(command, Some(Command::Queue)) {
                    // … `queue` alone has somewhere to put a second one — its capacity. The
                    // command word is already known by the time any second value arrives, so
                    // this slot cannot open for anything else.
                    second = Some(word);
                } else {
                    // … otherwise it is a surplus positional ⇒ unrecognized. A third value to
                    // `queue` lands here too.
                    unrecognized.push(word);
                }
            }
            Short(c) => unrecognized.push(format!("-{c}")),
            Long(name) => unrecognized.push(format!("--{name}")),
        }
    }

    // `--abandon` belongs to `stop` alone: there it makes the verb `abandon`, and beside any
    // other command — or none — it is unrecognized input, refused by the flag name. Resolved
    // ahead of the blocks below, so their precedence is unchanged.
    if abandon_seen {
        if command == Some(Command::Control(ControlVerb::Stop)) {
            command = Some(Command::Control(ControlVerb::Abandon));
        } else {
            unrecognized.push("--abandon".to_string());
        }
    }
    // `--check` belongs to `fmt` alone, refused by the flag name anywhere else.
    let check = check_seen && command == Some(Command::Fmt);
    if check_seen && !check {
        unrecognized.push("--check".to_string());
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
            unrecognized.push(flag.to_string());
        }
    }
    // `fmt -` writes the formatted text to stdout, so it formats stdin alone: beside a path —
    // or a second `-` — the text and the changed-path list would share one stream. Every value
    // but the one `-` is refused, with the spelling that works.
    let mut stdin_alone = None;
    if fmt_paths.len() > 1 {
        if let Some(at) = fmt_paths.iter().position(|path| path == "-") {
            let mut others = fmt_paths.clone();
            others.remove(at);
            unrecognized.extend(others);
            stdin_alone = Some("stdin is formatted alone: afkd fmt -");
        }
    }
    // `--log-format` is valid for the implicit run (no command word, ADR-0059/0029) and for
    // `validate` and `doctor`, whose diagnostics it formats (lang-v2 §18.1); with any other
    // command word it is unrecognized input, refused with the flag name.
    let diagnostics = matches!(command, Some(Command::Validate | Command::Doctor));
    if diagnostics
        || matches!(
            command,
            Some(
                Command::Status
                    | Command::Top
                    | Command::UnpackSkills
                    | Command::Plugins
                    | Command::Install
                    | Command::Update
                    | Command::Uninstall
                    | Command::Trace
                    | Command::Control(_)
                    | Command::Reload
                    | Command::Runs
                    | Command::Queue
                    | Command::Fmt
                    | Command::SelfUninstall
            )
        )
    {
        // The offender **this block** names is the canonical flag name, never the value
        // form the operator typed: `validate --log-format=json` refuses with
        // `--log-format`. (An unknown value adds its own `--log-format=<value>` token
        // in-loop; that is the second of the two faults, not this one.)
        if let Some(flag) = log_format_seen.filter(|_| !diagnostics) {
            unrecognized.push(flag);
        }
        // `--managed` is likewise run-only (it governs the daemon's exit-time cgroup
        // sweep): with any command word it is unrecognized input.
        if managed_seen {
            unrecognized.push("--managed".to_string());
        }
    }
    // A target names a daemon, so only the daemon-facing commands may consume it: `top`, `status`,
    // `reload`, `runs`, `queue`, `doctor`, `validate` and the five service control verbs (ADR-0079
    // §2a/§2b/§2d/§2e/§2f/§2g). Anywhere else — including the implicit run — the selector is
    // unrecognized input, refused by the token as typed, sigil included. Placed before the refusal
    // check below, so `afkd @orion` and `afkd @orion --help` refuse rather than running or printing
    // help: that precedence is the existing one, inherited, not re-implemented.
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
            // Tied to the push, not to `command`: no target consumed ⇒ no hint, which is
            // what keeps `afkd @a/b install` (a `/`-bearing value, ADR-0079 §2i) mute.
            host_local = host_local_hint(command);
        }
    }
    // `status`, `top`, `unpack-skills`, `plugins` and `reload` take no positional (they act on the
    // per-home tree or on the daemon the target names, not on a config file): a value after
    // any of them is a surplus refusal. `reload` in particular acts on the config the
    // *daemon* holds, so naming one here would be a promise afkd cannot keep.
    //
    // `doctor` and `validate` join them **conditionally** (ADR-0079 §2f/§2g): they are the two
    // target-consuming commands that keep a local `[PATH]`, and a remote pass or dry run
    // answers for the config the *daemon* loaded — the client cannot read a file on that host,
    // and naming one here would be the same promise afkd cannot keep. So the positional is
    // theirs only while the invocation names no daemon.
    if matches!(
        command,
        Some(
            Command::Status
                | Command::Top
                | Command::UnpackSkills
                | Command::Plugins
                | Command::Reload
                | Command::SelfUninstall
        )
    ) || (matches!(command, Some(Command::Doctor | Command::Validate)) && target.is_some())
    {
        if let Some(surplus) = positional.take() {
            // The file-naming pair's surplus is the second refusal with a spelling to point
            // at: a path that works locally is refused beside a target, and a bare
            // "unrecognized input" would not say why. The hint interpolates the operator's own
            // target and their own verb, so it names the invocation they meant.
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
            // `top`'s surplus is the one refusal with a spelling to point at: its
            // `<ip:port>` positional was retired for the position-free `@host[:port]`
            // target (ADR-0079/ADR-0069), so the invocation that used to work is told what
            // to type instead. Returned here rather than carried in a local — this is the
            // last offender any path can add, so the refusal below would return the same
            // words.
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

    // Unrecognized input refuses, regardless of any valid words alongside it — carrying the
    // host-local hint when the target block recorded one, whatever else joined the offenders
    // since (a run-only flag before it, a surplus positional after it).
    if !unrecognized.is_empty() {
        return Ok(match host_local.or(stdin_alone) {
            Some(hint) => Route::Unrecognized {
                words: unrecognized,
                hint: Some(hint.to_string()),
            },
            None => Route::unrecognized(unrecognized),
        });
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
        // `validate` keeps its optional PATH on the **local** arm and carries the invocation's
        // target for the remote one (ADR-0079 §2g) — the two never arrive together, since the
        // block above refuses a positional beside a target.
        Some(Command::Validate) => Ok(Route::Validate {
            path: positional,
            target,
            json,
        }),
        // `doctor` mirrors `validate`'s optional-PATH handling on the **local** arm, and
        // carries the invocation's target for the remote one (ADR-0079 §2f) — the two never
        // arrive together, since the block above refuses a positional beside a target.
        Some(Command::Doctor) => Ok(Route::Doctor {
            path: positional,
            target,
            json,
        }),
        // `status` carries the invocation's `@host[:port]` target (ADR-0079 §2b) — `None`
        // for the local snapshot — and no positional (surplus already refused above).
        Some(Command::Status) => Ok(Route::Status { target }),
        // `top` carries the invocation's `@host[:port]` target (ADR-0079) — sigil already
        // stripped — or `None` for the local UDS / configured default. It takes no
        // positional; one was refused above with the selector hint.
        Some(Command::Top) => Ok(Route::Top { target }),
        // `unpack-skills` carries no positional (surplus already refused above).
        Some(Command::UnpackSkills) => Ok(Route::UnpackSkills),
        Some(Command::Plugins) => Ok(Route::Plugins),
        // The three plugin verbs each take the one positional, carried as typed: `main`
        // renders the usage line for a missing required one, so the parser stays a pure
        // classifier (ADR-0003), exactly as a control verb's service does. A surplus second
        // value was already refused above through the ordinary surplus arm, and a flat
        // `@host` target is still unrecognized input here — the plugins root is this
        // host's. A `/`-bearing `@` word was never claimed as a target (ADR-0079 §2i), so
        // `afkd install @testplugs/webui` arrives as the ordinary positional.
        Some(Command::Install) => Ok(Route::Install(positional)),
        Some(Command::Update) => Ok(Route::Update(positional)),
        Some(Command::Uninstall) => Ok(Route::Uninstall(positional)),
        // `trace` takes one optional positional (a `trace.jsonl` path / run dir /
        // `<service>/<run>`), like `validate`; a surplus second positional refused above.
        Some(Command::Trace) => Ok(Route::Trace(positional)),
        // A control verb takes the positional as its **service** and the invocation's
        // target as its daemon (ADR-0079 §2a). A missing service is `None` here and a usage
        // line in `main` — the parser stays a pure classifier (ADR-0003) — and a second
        // value already refused above through the ordinary surplus arm.
        Some(Command::Control(verb)) => Ok(Route::Control {
            verb,
            service: positional,
            target,
        }),
        // `reload` carries the target and no positional (surplus already refused above) —
        // the sixth verb's asymmetry, and the reason it is not a `ControlVerb`.
        Some(Command::Reload) => Ok(Route::Reload { target }),
        // `runs` takes one **optional** positional — the service to narrow to — like `trace`,
        // and the invocation's target as the daemon whose disk to read. A surplus second
        // value was already refused above through the ordinary surplus arm.
        Some(Command::Runs) => Ok(Route::Runs {
            service: positional,
            target,
        }),
        // `queue` takes both positionals — the lane and the capacity to set it to, each optional
        // and each carried **as typed** — plus the target (ADR-0079 §2e). A third value was
        // already refused above through the ordinary surplus arm.
        Some(Command::Queue) => Ok(Route::Queue {
            queue: positional,
            capacity: second,
            target,
        }),
        // `fmt` carries its paths and `--check`; a target was refused above, and every value
        // after the word landed in `fmt_paths` rather than `positional`.
        Some(Command::Fmt) => Ok(Route::Fmt {
            paths: fmt_paths,
            check,
        }),
        // `self-uninstall` carries its three flags; a positional and a target were refused
        // above.
        Some(Command::SelfUninstall) => Ok(Route::SelfUninstall {
            yes: yes_seen,
            config: config_seen,
            dry_run: dry_run_seen,
        }),
    }
}

/// The command word to name in the surplus-positional hint, for the two commands that read a
/// **config file** locally and answer for the *daemon's* config remotely (ADR-0079 §2f/§2g);
/// `None` for every other command, whose surplus refuses without a spelling to point at.
///
/// One function rather than two hint strings: the sentence is identical bar the verb, and the
/// operator's own word is what they need to see echoed back.
fn remote_config_word(command: Option<Command>) -> Option<&'static str> {
    match command {
        Some(Command::Doctor) => Some("doctor"),
        Some(Command::Validate) => Some("validate"),
        _ => None,
    }
}

/// The `→` line for a target given to a **host-local** command (ADR-0079 §2j): the five
/// verbs that read and write the plugins and skills trees of the machine they run on, and
/// that no wire command carries — and `self-uninstall`, which removes afkd from it. `None` for every other command — `trace` included, whose
/// remote form is its own change, and the bare run, which has no verb to name.
///
/// Five literal sentences rather than one interpolated one: `plugins` *lists* where the
/// others *write*, and `unpack-skills` names a skills tree rather than the plugins root, so
/// a shared sentence would need more exceptions than it saves.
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
        Some(Command::UnpackSkills) => {
            Some("unpack-skills writes this host's own skills tree: run it on that host instead")
        }
        Some(Command::SelfUninstall) => {
            Some("self-uninstall removes this host's own afkd: run it on that host instead")
        }
        _ => None,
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
    fn run_is_a_command_word_again() {
        // ADR-0029's ADR-0083 amendment: `run` is the service verb, so the bare word is a
        // control verb missing its service (a usage line in `main`), and a config file named
        // `run` is spelled `./run`, exactly as `./validate` is.
        assert_eq!(
            route(&["run"]),
            Route::Control {
                verb: ControlVerb::Run,
                service: None,
                target: None,
            }
        );
        assert_eq!(
            route(&["./run"]),
            Route::Run {
                path: Some("./run".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn a_path_qualified_sigil_is_a_config_path() {
        // ADR-0079 extends ADR-0029's escape hatch to the sigil: only a value that STARTS
        // with `@` is the target, so a config file literally named `@thing` is spelled
        // `./@thing` — exactly as `./validate` names a file called `validate`. The bare
        // `@thing` is not a path at all; it is a target given to the implicit run, which
        // has no daemon to name.
        assert_eq!(
            route(&["./@thing"]),
            Route::Run {
                path: Some("./@thing".into()),
                json: false,
                managed: false
            }
        );
        assert_eq!(
            route(&["@thing"]),
            Route::unrecognized(vec!["@thing".into()])
        );
    }

    #[test]
    fn dash_i_is_now_an_unrecognized_switch() {
        // ADR-0060 [D3] hard removal: `-i`/`--interactive` no longer selects a TUI
        // backend — the live dashboard is the separate `afkd top` client. The flag
        // falls through to the generic unknown-switch arm and refuses (exit 2 via
        // `main`), even with the implicit run.
        assert_eq!(route(&["-i"]), Route::unrecognized(vec!["-i".into()]));
        assert_eq!(
            route(&["--interactive"]),
            Route::unrecognized(vec!["--interactive".into()])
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
            Route::unrecognized(vec!["--log-format=xml".into()])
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
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["validate", "--log-format"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
    }

    #[test]
    fn log_format_formats_the_diagnostics_of_validate_and_doctor() {
        // lang-v2 §18.1: the two diagnostics commands take `--log-format`, in both spellings,
        // beside a path or a target, and route with `json` set; `console` is the default.
        assert_eq!(
            route(&["validate", "--log-format", "json"]),
            Route::Validate {
                path: None,
                target: None,
                json: true
            }
        );
        assert_eq!(
            route(&["doctor", "--log-format=json", "other.conf"]),
            Route::Doctor {
                path: Some("other.conf".into()),
                target: None,
                json: true
            }
        );
        assert_eq!(
            route(&["@orion", "validate", "--log-format", "json"]),
            Route::Validate {
                path: None,
                target: Some("orion".into()),
                json: true
            }
        );
        assert_eq!(
            route(&["doctor", "--log-format=console"]),
            Route::Doctor {
                path: None,
                target: None,
                json: false
            }
        );
        // An unknown value still refuses by the token typed, and the flag is still refused
        // by every other command word.
        assert_eq!(
            route(&["validate", "--log-format=xml"]),
            Route::unrecognized(vec!["--log-format=xml".into()])
        );
        assert_eq!(
            route(&["status", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        // `--managed` stays run-only.
        assert_eq!(
            route(&["validate", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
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
        // `--managed` is run-only: with a subcommand it is
        // unrecognized input, refused with the flag name.
        assert_eq!(
            route(&["validate", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        assert_eq!(
            route(&["top", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
    }

    #[test]
    fn validate_word_with_no_path_defaults() {
        assert_eq!(
            route(&["validate"]),
            Route::Validate {
                path: None,
                target: None,
                json: false
            }
        );
    }

    #[test]
    fn validate_word_with_path_carries_it() {
        assert_eq!(
            route(&["validate", "other.conf"]),
            Route::Validate {
                path: Some("other.conf".into()),
                target: None,
                json: false
            }
        );
    }

    #[test]
    fn a_target_reaches_validate_from_either_position() {
        // The selector belongs to the invocation, so the two orders are the SAME invocation —
        // asserted as a parity check between the two parses rather than two hand-written
        // expectations, over the address shapes that break a parser.
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            let before = route(&[&token, "validate"]);
            let after = route(&["validate", &token]);
            assert_eq!(before, after, "the two orders differ for `{token}`");
            assert_eq!(
                before,
                Route::Validate {
                    path: None,
                    target: Some(host.into()),
                    json: false
                }
            );
        }
    }

    #[test]
    fn a_targeted_validate_refuses_a_positional() {
        // A remote validate answers for the config the *daemon* loaded — the client
        // cannot read a file on that host — so a path beside a target is a usage refusal,
        // hinted so the operator learns why a path that works locally does not here. Every
        // order, since the selector is position-free and the refusal must not depend on where
        // it was typed.
        for args in [
            vec!["@orion", "validate", "some.conf"],
            vec!["validate", "some.conf", "@orion"],
            vec!["validate", "@orion", "some.conf"],
        ] {
            assert_eq!(
                route(&args),
                Route::Unrecognized {
                    words: vec!["some.conf".into()],
                    hint: Some(
                        "a remote validate answers for the daemon's own config: \
                         afkd @orion validate"
                            .into()
                    ),
                },
                "`afkd {}`",
                args.join(" ")
            );
        }
        // The hint names the operator's **own** target, not a canned one — and the verb is
        // theirs too, so the shared hint cannot tell a `validate` user to run `doctor`.
        assert_eq!(
            route(&["@münchen.example:9000", "validate", "x.conf"]),
            Route::Unrecognized {
                words: vec!["x.conf".into()],
                hint: Some(
                    "a remote validate answers for the daemon's own config: \
                     afkd @münchen.example:9000 validate"
                        .into()
                ),
            }
        );
    }

    #[test]
    fn validate_with_a_path_and_no_target_is_untouched() {
        // With no daemon named, `validate PATH` is what it always was — including for a path
        // that looks like a command word.
        for path in ["some.conf", "doctor", "./@thing"] {
            assert_eq!(
                route(&["validate", path]),
                Route::Validate {
                    path: Some(path.into()),
                    target: None,
                    json: false
                },
                "`afkd validate {path}`"
            );
        }
    }

    #[test]
    fn status_word_routes_to_status() {
        // ADR-0059: `status` queries a running daemon; it takes no positional, and with no
        // target it reads the local snapshot.
        assert_eq!(route(&["status"]), Route::Status { target: None });
    }

    #[test]
    fn status_carries_the_target_in_either_position() {
        // ADR-0079 §2b: `status` joins the daemon-facing set, so the selector belongs to the
        // invocation here too — the two orders are the SAME invocation, asserted as a parity
        // check between the parses rather than two hand-written expectations. The fixtures
        // are the shapes that break an address parser.
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            let before = route(&[&token, "status"]);
            let after = route(&["status", &token]);
            assert_eq!(before, after, "the two orders differ for `{token}`");
            assert_eq!(
                before,
                Route::Status {
                    target: Some(host.into())
                },
                "`{token}` did not carry `{host}`"
            );
        }
    }

    #[test]
    fn a_targeted_status_still_takes_no_positional() {
        // The target is not a positional: naming a daemon does not open the PATH slot the
        // snapshot never had. `afkd @orion status x.conf` is still a surplus refusal.
        assert_eq!(
            route(&["@orion", "status", "x.conf"]),
            Route::unrecognized(vec!["x.conf".into()])
        );
    }

    #[test]
    fn status_with_a_positional_is_unrecognized() {
        // The status snapshot is per-home, not per-config — a value after `status` is a
        // surplus refusal.
        assert_eq!(
            route(&["status", "x.conf"]),
            Route::unrecognized(vec!["x.conf".into()])
        );
    }

    #[test]
    fn top_word_routes_to_top() {
        // ADR-0060: `top` attaches the live dashboard to a running daemon; with no target
        // it attaches over the local UDS (or the configured `top { endpoint }`).
        assert_eq!(route(&["top"]), Route::Top { target: None });
    }

    #[test]
    fn the_target_is_position_free() {
        // ADR-0079: `@host[:port]` belongs to the invocation, not to `top`'s argument
        // grammar, so the two orders are the SAME invocation. Asserted as a parity table
        // over one fixture set — both orders against each other and against the route
        // they must produce — rather than two hand-written expectations per case.
        //
        // The fixtures are the shapes that break an address parser: a portless and a
        // ported host, a bare and a bracketed IPv6 (with and without a port), a long DNS
        // name, a non-ASCII host, and a token whose post-sigil text looks like a switch
        // (proof that `@` is what lexopt classified as a value, not the tail).
        for host in [
            "orion",
            "orion:9000",
            "127.0.0.1",
            "127.0.0.1:8787",
            "::1",
            "[::1]",
            "[::1]:9000",
            "a-very-long-host-name.internal.example.com",
            "münchen.example",
            "--weird-but-a-value",
        ] {
            let token = format!("@{host}");
            let before = route(&[&token, "top"]);
            let after = route(&["top", &token]);
            assert_eq!(before, after, "the two orders differ for `{token}`");
            assert_eq!(
                before,
                Route::Top {
                    target: Some(host.into())
                },
                "`{token}` did not carry `{host}`"
            );
        }
    }

    #[test]
    fn the_sigil_is_stripped_before_the_app_sees_it() {
        // The route carries exactly what `top`'s positional used to carry — the value
        // `afkd-app` hands to `with_default_port` — so the sigil is CLI grammar and
        // stops here.
        assert_eq!(
            route(&["@orion:9000", "top"]),
            Route::Top {
                target: Some("orion:9000".into())
            }
        );
    }

    #[test]
    fn a_bare_host_after_top_refuses_with_the_selector_hint() {
        // ADR-0069/ADR-0079: `top`'s `<ip:port>` positional is retired, not aliased. The
        // one invocation that used to work refuses — with a `→` line naming the operator's
        // own word in the new spelling, rather than dying as a generic surplus.
        assert_eq!(
            route(&["top", "orion"]),
            Route::Unrecognized {
                words: vec!["orion".into()],
                hint: Some("name the daemon with a target: afkd @orion top".into()),
            }
        );
    }

    #[test]
    fn a_bare_sigil_is_unrecognized() {
        // `@` names no host: it is unrecognized input, refused by the token typed. It does
        // NOT occupy the target slot, so a real target alongside it still fills it and the
        // refusal names the one token that is actually wrong.
        assert_eq!(route(&["@", "top"]), Route::unrecognized(vec!["@".into()]));
        assert_eq!(
            route(&["@", "@orion", "top"]),
            Route::unrecognized(vec!["@".into()])
        );
    }

    #[test]
    fn a_second_target_is_unrecognized() {
        // One invocation names one daemon: the LATER `@…` is the offender, printed with
        // its sigil (the token as typed).
        assert_eq!(
            route(&["@a", "@b", "top"]),
            Route::unrecognized(vec!["@b".into()])
        );
    }

    #[test]
    fn a_scoped_plugin_name_is_a_positional_not_a_target() {
        // ADR-0079 §2i: a `/` in a `@…` word means a plugin scope (ADR-0082 §9), not a
        // daemon — so the name reaches the verb that takes it, as the ordinary positional,
        // with nothing consumed from the target slot.
        assert_eq!(
            route(&["install", "@testplugs/webui"]),
            Route::Install(Some("@testplugs/webui".into()))
        );
        assert_eq!(
            route(&["update", "@testplugs/webui"]),
            Route::Update(Some("@testplugs/webui".into()))
        );
        assert_eq!(
            route(&["uninstall", "@テスト/媒体"]),
            Route::Uninstall(Some("@テスト/媒体".into()))
        );
        // The widening is exactly the `/` and nothing more: a flat `@…` word is still the
        // invocation's target, and still unrecognized input at a verb that names no daemon —
        // now saying why (ADR-0079 §2j).
        assert_eq!(
            route(&["install", "@orion"]),
            Route::Unrecognized {
                words: vec!["@orion".into()],
                hint: Some(
                    "install writes this host's own plugins root: run it on that host instead"
                        .into()
                ),
            }
        );
    }

    #[test]
    fn a_target_never_holds_a_slash() {
        // The flat targets are untouched — an address, a port, a bracketed IPv6 — which is
        // what makes the discriminator free: ADR-0079 §2 admits no spelling with a `/` in
        // it.
        assert_eq!(
            route(&["@orion", "top"]),
            Route::Top {
                target: Some("orion".into())
            }
        );
        assert_eq!(
            route(&["top", "@orion:9000"]),
            Route::Top {
                target: Some("orion:9000".into())
            }
        );
        assert_eq!(
            route(&["@[::1]:8788", "status"]),
            Route::Status {
                target: Some("[::1]:8788".into())
            }
        );

        // And the four shapes that move, pinned by name rather than left to be discovered
        // (ADR-0079 §2i). A `/`-bearing `@` word is now an ordinary value, so it fills the
        // `PATH` slot or is a surplus beside a command word — never a selector misuse.
        assert_eq!(
            route(&["@a/b", "top"]),
            Route::unrecognized(vec!["top".into()])
        );
        // The one an operator types by analogy with `@orion`: unlike a target, a plugin
        // name is NOT position-free, so this does not reach `install`.
        assert_eq!(
            route(&["@a/b", "install"]),
            Route::unrecognized(vec!["install".into()])
        );
        assert_eq!(
            route(&["@a/b"]),
            Route::Run {
                path: Some("@a/b".into()),
                json: false,
                managed: false
            }
        );
        // ADR-0079 §4's own UDS path selector — the one `/`-bearing `@` word that record
        // names by hand (written with the socket's current leaf; ADR-0075 retired the one
        // §4 spells). It stays a non-goal; it merely earns a different fault than the dial
        // it used to die at.
        assert_eq!(
            route(&["@/run/afkd/sock", "top"]),
            Route::unrecognized(vec!["top".into()])
        );
    }

    #[test]
    fn a_target_on_a_command_that_takes_none_is_unrecognized() {
        // `top`, `status`, `reload`, `runs`, `queue`, `doctor`, `validate` and the five control
        // verbs are the commands with a daemon to name. Everywhere else — the implicit run
        // included — the selector is unrecognized input, refused by the `@…` token itself,
        // sigil included. `doctor` left this set with ADR-0079 §2f and `validate` with §2g.
        //
        // These two are the refusals that stay **mute**: a remote `trace` is a live card, so
        // "run it on that host instead" would be a promise this repo is in the middle of
        // breaking, and the bare run has no verb to name its rule with (ADR-0079 §2/§2j). The
        // five host-local verbs moved to the sibling test below, which asserts their hint.
        for command in [&[][..], &["trace"], &["trace", "x"]] {
            let mut args = vec!["@orion"];
            args.extend_from_slice(command);
            assert_eq!(
                route(&args),
                Route::unrecognized(vec!["@orion".into()]),
                "a target survived `afkd @orion {}`",
                command.join(" ")
            );
        }
    }

    #[test]
    fn a_target_on_a_host_local_command_names_the_rule() {
        // ADR-0079 §2j: the five verbs that read and write *this* host's plugins and skills
        // trees refuse the selector as before — same offender, same exit — and say why, so an
        // operator can tell the decision from a gap. The selector is position-free, so each
        // reads the same whichever end it is typed at.
        let cases: [(&[&str], &str); 5] = [
            (
                &["install", "linear"],
                "install writes this host's own plugins root: run it on that host instead",
            ),
            (
                &["update", "linear"],
                "update writes this host's own plugins root: run it on that host instead",
            ),
            (
                &["uninstall", "linear"],
                "uninstall writes this host's own plugins root: run it on that host instead",
            ),
            (
                &["plugins"],
                "plugins lists this host's own plugins root: run it on that host instead",
            ),
            (
                &["unpack-skills"],
                "unpack-skills writes this host's own skills tree: run it on that host instead",
            ),
        ];
        for (command, hint) in cases {
            let expected = Route::Unrecognized {
                words: vec!["@orion".into()],
                hint: Some(hint.into()),
            };
            let mut leading = vec!["@orion"];
            leading.extend_from_slice(command);
            assert_eq!(
                route(&leading),
                expected,
                "`afkd @orion {}` refused without naming the rule",
                command.join(" ")
            );
            let mut trailing = command.to_vec();
            trailing.push("@orion");
            assert_eq!(
                route(&trailing),
                expected,
                "`afkd {} @orion` refused without naming the rule",
                command.join(" ")
            );
        }
    }

    #[test]
    fn the_host_local_hint_is_the_verbs_and_not_the_targets_spelling() {
        // The offender is echoed as typed — an IDN host, a bracketed IPv6 address, a
        // non-ASCII name — while the sentence under it is the *verb's*, so nothing about how
        // the target is spelled can change the rule being stated.
        for token in ["@münchen.example:9000", "@[::1]:8788", "@テスト"] {
            assert_eq!(
                route(&[token, "install", "linear"]),
                Route::Unrecognized {
                    words: vec![token.into()],
                    hint: Some(
                        "install writes this host's own plugins root: run it on that host instead"
                            .into()
                    ),
                },
                "`afkd {token} install linear`"
            );
        }
        // A bare sigil is the one `@` word that keeps the mute refusal here: it is refused as
        // a malformed selector before one is ever formed, so no target reaches `install` and
        // the host-local rule is not the fault to state (`@a @b install` is the same shape —
        // the surplus is refused where it is seen, and only the accepted one carries a rule).
        assert_eq!(
            route(&["@", "install"]),
            Route::unrecognized(vec!["@".into()])
        );
    }

    #[test]
    fn a_target_and_a_surplus_on_a_host_local_command_refuse_under_one_hint() {
        // The hint rides under whatever the offender list ends up being: it is recorded where
        // the target is consumed, and the blocks around it still add their own faults. Two
        // words, one hint — the target is the fault worth explaining.
        assert_eq!(
            route(&["@orion", "plugins", "extra"]),
            Route::Unrecognized {
                words: vec!["@orion".into(), "extra".into()],
                hint: Some(
                    "plugins lists this host's own plugins root: run it on that host instead"
                        .into()
                ),
            }
        );
        // And the composition from the other side: the run-only-flag block decides first, so
        // `--log-format` leads the list and the target keeps its place under the same hint.
        assert_eq!(
            route(&["@orion", "install", "--log-format=json"]),
            Route::Unrecognized {
                words: vec!["--log-format".into(), "@orion".into()],
                hint: Some(
                    "install writes this host's own plugins root: run it on that host instead"
                        .into()
                ),
            }
        );
        // A second `@…` mints no second hint: the surplus selector keeps its own place in the
        // offender list — refused where it is seen, before the first reaches the verb — and
        // the one rule stated is still the verb's (ADR-0079 §2j is not a hint *for* a stray
        // target).
        assert_eq!(
            route(&["@a", "@b", "uninstall"]),
            Route::Unrecognized {
                words: vec!["@b".into(), "@a".into()],
                hint: Some(
                    "uninstall writes this host's own plugins root: run it on that host instead"
                        .into()
                ),
            }
        );
    }

    #[test]
    fn a_target_refuses_before_help_and_version() {
        // The refusal check precedes the help/version arms, and the target misuse block is
        // placed before it: a misused selector refuses (exit 2) rather than quietly
        // printing help or the version.
        assert_eq!(
            route(&["@orion"]),
            Route::unrecognized(vec!["@orion".into()])
        );
        assert_eq!(
            route(&["@orion", "--help"]),
            Route::unrecognized(vec!["@orion".into()])
        );
        assert_eq!(
            route(&["@orion", "-V"]),
            Route::unrecognized(vec!["@orion".into()])
        );
    }

    #[test]
    fn a_target_and_a_run_only_flag_both_refuse() {
        // The new block composes with the run-only-flag block rather than short-circuiting
        // it: two faults, two offenders, in the order the parser decides them. Aimed at
        // `trace` — a command word that still refuses a target — since `validate` left the
        // refusing set with ADR-0079 §2g and would now contribute only the one fault.
        assert_eq!(
            route(&["@orion", "trace", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into(), "@orion".into()])
        );
    }

    #[test]
    fn top_with_a_target_and_a_positional_refuses_the_positional() {
        // The target fills no positional slot, so a value beside it is still a surplus —
        // and the hint names that value, since it is the one meant as an address.
        assert_eq!(
            route(&["@orion", "top", "extra"]),
            Route::Unrecognized {
                words: vec!["extra".into()],
                hint: Some("name the daemon with a target: afkd @extra top".into()),
            }
        );
    }

    #[test]
    fn top_rejects_the_run_only_flags() {
        // `-i` and `--log-format` are not `top`'s; with the `top` client they are
        // unrecognized — `-i` refused by the spelling typed, `--log-format` by its
        // canonical flag name (so the `=json` form refuses as bare `--log-format`).
        assert_eq!(
            route(&["top", "-i"]),
            Route::unrecognized(vec!["-i".into()])
        );
        assert_eq!(
            route(&["top", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
    }

    #[test]
    fn plugins_word_routes_to_plugins() {
        // ADR-0082: a flat single-word command like `unpack-skills`, and reserved on the
        // same terms — so `./plugins` is still how a config file of that name is named.
        assert_eq!(route(&["plugins"]), Route::Plugins);
        assert_eq!(
            route(&["./plugins"]),
            Route::Run {
                path: Some("./plugins".into()),
                json: false,
                managed: false,
            }
        );
    }

    #[test]
    fn plugins_with_a_positional_is_unrecognized() {
        // `plugins` reads the per-home plugins root, not a config file: a value after it
        // is a surplus refusal, with no hint to offer (there is no other spelling).
        assert_eq!(
            route(&["plugins", "x.conf"]),
            Route::unrecognized(vec!["x.conf".into()])
        );
    }

    #[test]
    fn plugins_rejects_the_run_only_flags_and_a_target() {
        // `--log-format`/`--managed` are not this command's, and a target names a *daemon* — while
        // `plugins` answers for the config directory of the machine it runs on, which no
        // daemon could serve. All three are unrecognized input, each by its own spelling.
        assert_eq!(
            route(&["plugins", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["plugins", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        assert_eq!(
            route(&["@orion", "plugins"]),
            Route::Unrecognized {
                words: vec!["@orion".into()],
                hint: Some(
                    "plugins lists this host's own plugins root: run it on that host instead"
                        .into()
                ),
            }
        );
        assert_eq!(
            route(&["plugins", "--bogus"]),
            Route::unrecognized(vec!["--bogus".into()])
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
            Route::unrecognized(vec!["x.conf".into()])
        );
    }

    #[test]
    fn unpack_skills_rejects_the_run_only_flags() {
        // `--log-format` is not this command's; with `unpack-skills` it is unrecognized.
        assert_eq!(
            route(&["unpack-skills", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["unpack-skills", "--bogus"]),
            Route::unrecognized(vec!["--bogus".into()])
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
            Route::unrecognized(vec!["b".into()])
        );
    }

    #[test]
    fn trace_rejects_the_run_only_log_format_flag() {
        // `--log-format` is not this command's; with `trace` it is unrecognized input.
        assert_eq!(
            route(&["trace", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
    }

    /// The five control verbs and the argv each is typed as — the table the cases below
    /// sweep, so a verb added to `Command` without a parse arm has nowhere to hide. Four are
    /// one word; `abandon` is `stop` with its flag (ADR-0083 §1.4).
    const CONTROL_VERBS: [(&[&str], ControlVerb); 5] = [
        (&["start"], ControlVerb::Start),
        (&["stop"], ControlVerb::Stop),
        (&["restart"], ControlVerb::Restart),
        (&["run"], ControlVerb::Run),
        (&["stop", "--abandon"], ControlVerb::Abandon),
    ];

    /// `prefix` followed by `rest`, as one argv.
    fn argv<'a>(prefix: &[&'a str], rest: &[&'a str]) -> Vec<&'a str> {
        prefix.iter().chain(rest).copied().collect()
    }

    #[test]
    fn every_control_verb_carries_its_service_and_no_target() {
        // ADR-0079 §2a: each verb takes the one positional as its **service** — the name
        // qualified as the daemon knows it, which is the shape that must survive the parse
        // untouched — and no target means the local daemon.
        for (typed, verb) in CONTROL_VERBS {
            assert_eq!(
                route(&argv(typed, &["lunchbox.develop"])),
                Route::Control {
                    verb,
                    service: Some("lunchbox.develop".into()),
                    target: None,
                },
                "`afkd {typed:?} lunchbox.develop`"
            );
        }
    }

    #[test]
    fn a_control_verb_with_no_service_carries_none() {
        // A pure classifier (ADR-0003) cannot render, so the missing positional crosses as
        // `None` and `main` prints the usage line (exit 2) — the `trace` precedent.
        for (typed, verb) in CONTROL_VERBS {
            assert_eq!(
                route(typed),
                Route::Control {
                    verb,
                    service: None,
                    target: None,
                },
                "`afkd {typed:?}`"
            );
        }
    }

    #[test]
    fn a_control_verbs_target_is_position_free() {
        // The selector belongs to the invocation, so the two orders are the SAME
        // invocation — asserted as a parity check between the two parses rather than two
        // hand-written expectations. The fixtures are the shapes that break an address
        // parser, and the service name is packaged (its `.` must not be read as a host).
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            for (typed, verb) in CONTROL_VERBS {
                let before = route(&argv(&[&token], &argv(typed, &["lunchbox.develop"])));
                let after = route(&argv(typed, &["lunchbox.develop", &token]));
                assert_eq!(
                    before, after,
                    "the two orders differ for `{typed:?}` `{token}`"
                );
                assert_eq!(
                    before,
                    Route::Control {
                        verb,
                        service: Some("lunchbox.develop".into()),
                        target: Some(host.into()),
                    }
                );
            }
        }
    }

    #[test]
    fn a_control_verb_with_two_positionals_refuses_the_surplus() {
        // The first positional is the service; a second is an ordinary surplus refusal,
        // naming the offender. Deliberately NOT hinted: `top`'s surplus is the one refusal
        // with a retired spelling to point at, and this must not inherit its `→` line.
        assert_eq!(
            route(&["stop", "a", "b"]),
            Route::Unrecognized {
                words: vec!["b".into()],
                hint: None,
            }
        );
    }

    #[test]
    fn a_control_verb_rejects_the_run_only_flags() {
        // `--log-format` and `--managed` are not this verb's: behind a control verb they are
        // unrecognized input, refused by the canonical flag name like every other command
        // word.
        assert_eq!(
            route(&["stop", "--log-format=json", "svc"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["restart", "--managed", "svc"]),
            Route::unrecognized(vec!["--managed".into()])
        );
    }

    #[test]
    fn the_abandon_flag_is_position_free_within_stop() {
        // `--abandon` is a flag, so like every lexopt flag it may sit anywhere in the argv:
        // the three orders are the SAME invocation, asserted as a parity check between the
        // parses. Over the qualified, non-ASCII name the daemon really knows a service by.
        let service = "ops.媒体-nightly";
        let orders = [
            route(&["stop", "--abandon", service]),
            route(&["stop", service, "--abandon"]),
            route(&["--abandon", "stop", service]),
        ];
        for order in &orders {
            assert_eq!(order, &orders[0]);
        }
        assert_eq!(
            orders[0],
            Route::Control {
                verb: ControlVerb::Abandon,
                service: Some(service.into()),
                target: None,
            }
        );
    }

    #[test]
    fn abandon_rides_a_target() {
        assert_eq!(
            route(&["@orion", "stop", "--abandon", "lunchbox.develop"]),
            Route::Control {
                verb: ControlVerb::Abandon,
                service: Some("lunchbox.develop".into()),
                target: Some("orion".into()),
            }
        );
    }

    #[test]
    fn abandon_outside_stop_is_unrecognized() {
        // The flag modifies `stop` alone: beside any other command — or none, the implicit
        // run — it is unrecognized input, refused plainly by the flag name.
        for args in [
            &["start", "--abandon", "svc"][..],
            &["restart", "svc", "--abandon"],
            &["run", "--abandon", "svc"],
            &["status", "--abandon"],
            &["--abandon"],
        ] {
            assert_eq!(
                route(args),
                Route::unrecognized(vec!["--abandon".into()]),
                "{args:?}"
            );
        }
    }

    #[test]
    fn the_retired_fire_and_force_words_are_not_commands() {
        // ADR-0083 §1.4 renamed `fire` to `run` and folded `force` into `stop --abandon`,
        // and ADR-0069 remembers no removed word: each is now an ordinary first value — the
        // implicit run's PATH — so the service after it is a surplus positional.
        for retired in ["fire", "force"] {
            assert_eq!(
                route(&[retired, "lunchbox.develop"]),
                Route::Unrecognized {
                    words: vec!["lunchbox.develop".into()],
                    hint: None,
                },
                "{retired}"
            );
            assert_eq!(
                route(&[retired]),
                Route::Run {
                    path: Some(retired.into()),
                    json: false,
                    managed: false
                },
                "{retired}"
            );
        }
    }

    #[test]
    fn a_path_qualified_control_verb_is_a_config_path() {
        // ADR-0029's escape hatch, unchanged by the four reserved verb words: only the BARE
        // word is the verb, so a config file named `stop` is spelled `./stop` — exactly as
        // `./validate` names a file called `validate` (ADR-0069: no alias, no compat).
        for (typed, _) in CONTROL_VERBS {
            let [word] = typed else {
                continue;
            };
            assert_eq!(
                route(&[&format!("./{word}")]),
                Route::Run {
                    path: Some(format!("./{word}")),
                    json: false,
                    managed: false
                },
                "./{word}"
            );
        }
    }

    #[test]
    fn reload_is_a_command_word_that_takes_no_service() {
        // ADR-0079 §2a amendment: the sixth verb is global on the wire, so — unlike its five
        // siblings — a bare `afkd reload` is complete, and a positional is a surplus refusal
        // rather than the service it has nowhere to put. Refused plainly: `top`'s surplus is
        // the one with a retired spelling to point at, and this must not inherit its `→` line.
        assert_eq!(route(&["reload"]), Route::Reload { target: None });
        assert_eq!(
            route(&["reload", "extra"]),
            Route::Unrecognized {
                words: vec!["extra".into()],
                hint: None,
            }
        );
        // Including a config path, which is the plausible mistake: the daemon reloads the
        // config *it* holds, so naming one here promises something afkd cannot do.
        assert_eq!(
            route(&["@orion", "reload", "other.conf"]),
            Route::unrecognized(vec!["other.conf".into()])
        );
    }

    #[test]
    fn reloads_target_is_position_free() {
        // The selector belongs to the invocation, so the two orders are the SAME invocation
        // — asserted as a parity check between the two parses, over the address shapes that
        // break a parser.
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            let before = route(&[&token, "reload"]);
            let after = route(&["reload", &token]);
            assert_eq!(before, after, "the two orders differ for `{token}`");
            assert_eq!(
                before,
                Route::Reload {
                    target: Some(host.into())
                }
            );
        }
    }

    #[test]
    fn reload_rejects_the_run_only_flags_and_keeps_the_escape_hatch() {
        // `--log-format` and `--managed` are not this verb's: behind `reload` they are unrecognized
        // input, refused by the canonical flag name like every other command word.
        assert_eq!(
            route(&["reload", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["reload", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        // ADR-0029's escape hatch, extended to the sixth reserved word: only the BARE word
        // is the verb, so a config file named `reload` is spelled `./reload`.
        assert_eq!(
            route(&["./reload"]),
            Route::Run {
                path: Some("./reload".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn runs_target_is_position_free() {
        // The selector belongs to the invocation, so the two orders are the SAME
        // invocation — asserted as a parity check between the two parses, over the address
        // shapes that break a parser — and the same holds with a service alongside.
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            let before = route(&[&token, "runs"]);
            let after = route(&["runs", &token]);
            assert_eq!(before, after, "the two orders differ for `{token}`");
            assert_eq!(
                before,
                Route::Runs {
                    service: None,
                    target: Some(host.into())
                }
            );
            // …and the target never consumes the service slot, from either side of it.
            assert_eq!(
                route(&[&token, "runs", "lunchbox.develop"]),
                route(&["runs", "lunchbox.develop", &token]),
            );
            assert_eq!(
                route(&["runs", &token, "lunchbox.develop"]),
                Route::Runs {
                    service: Some("lunchbox.develop".into()),
                    target: Some(host.into())
                }
            );
        }
    }

    #[test]
    fn runs_is_a_command_word_taking_an_optional_service() {
        // `runs` takes `trace`'s grammar, not `status`'s: bare it lists every service, given a
        // name it narrows, and a second value is a surplus refusal.
        assert_eq!(
            route(&["runs"]),
            Route::Runs {
                service: None,
                target: None
            }
        );
        assert_eq!(
            route(&["runs", "lunchbox.develop"]),
            Route::Runs {
                service: Some("lunchbox.develop".into()),
                target: None
            }
        );
        assert_eq!(
            route(&["runs", "web", "extra"]),
            Route::unrecognized(vec!["extra".into()])
        );
    }

    #[test]
    fn runs_rejects_the_run_only_flags_and_keeps_the_escape_hatch() {
        // `--log-format` and `--managed` are not this verb's: behind `runs` they are unrecognized
        // input, refused by the canonical flag name like every other command word.
        assert_eq!(
            route(&["runs", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["runs", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        // ADR-0029's escape hatch, extended to the seventh reserved word: only the BARE word
        // is the command, so a config file named `runs` is spelled `./runs`.
        assert_eq!(
            route(&["./runs"]),
            Route::Run {
                path: Some("./runs".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn queue_parses_its_three_forms() {
        // ADR-0079 §2e: the verb has three grammars in one word — list every lane, read one
        // lane, set one lane — and the parser stays a pure classifier (ADR-0003), so the
        // capacity crosses **as typed** and `main` is what turns it into a number.
        assert_eq!(
            route(&["queue"]),
            Route::Queue {
                queue: None,
                capacity: None,
                target: None
            }
        );
        assert_eq!(
            route(&["queue", "ops.heavy"]),
            Route::Queue {
                queue: Some("ops.heavy".into()),
                capacity: None,
                target: None
            }
        );
        assert_eq!(
            route(&["queue", "ops.heavy", "3"]),
            Route::Queue {
                queue: Some("ops.heavy".into()),
                capacity: Some("3".into()),
                target: None
            }
        );
        // A capacity the parser has no opinion about still reaches `main`, which is what refuses
        // it (exit 2) — classifying it here would be the parser deciding policy.
        assert_eq!(
            route(&["queue", "ops.heavy", "three"]),
            Route::Queue {
                queue: Some("ops.heavy".into()),
                capacity: Some("three".into()),
                target: None
            }
        );
    }

    #[test]
    fn queues_target_is_position_free_in_every_slot() {
        // The selector belongs to the invocation, so all four orders are the SAME invocation
        // — asserted as a parity check between the parses rather than four hand-written
        // expectations, over the address shapes that break a parser. `queue` is the first
        // command with two positionals, so there are two interior slots to check, not one.
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            let want = Route::Queue {
                queue: Some("ops.heavy".into()),
                capacity: Some("3".into()),
                target: Some(host.into()),
            };
            for args in [
                vec![token.as_str(), "queue", "ops.heavy", "3"],
                vec!["queue", token.as_str(), "ops.heavy", "3"],
                vec!["queue", "ops.heavy", token.as_str(), "3"],
                vec!["queue", "ops.heavy", "3", token.as_str()],
            ] {
                assert_eq!(route(&args), want, "`afkd {}`", args.join(" "));
            }
        }
    }

    #[test]
    fn queue_refuses_a_third_positional() {
        // The second slot opens for `queue` alone; a third value is the ordinary surplus
        // refusal, naming the offender with no `→` hint (that belongs to `top`'s retired
        // positional).
        assert_eq!(
            route(&["queue", "ops.heavy", "3", "extra"]),
            Route::Unrecognized {
                words: vec!["extra".into()],
                hint: None,
            }
        );
    }

    #[test]
    fn the_second_positional_slot_opens_for_queue_alone() {
        // The whole risk of widening the positional chain: `queue`'s second slot must not
        // leak into any other command's surplus refusal. Swept over every command word that
        // takes a positional at all — each must still refuse its second value exactly as it
        // did before the slot existed.
        for word in ["stop", "runs", "validate", "doctor", "trace"] {
            assert_eq!(
                route(&[word, "a", "b"]),
                Route::unrecognized(vec!["b".into()]),
                "`afkd {word} a b` no longer refuses its surplus"
            );
        }
        // …and the implicit run, whose first value is a PATH rather than a command word.
        assert_eq!(
            route(&["other.conf", "b"]),
            Route::unrecognized(vec!["b".into()])
        );
    }

    #[test]
    fn queue_rejects_the_run_only_flags_and_keeps_the_escape_hatch() {
        // `--log-format` and `--managed` are not this verb's: behind `queue` they are unrecognized
        // input, refused by the canonical flag name like every other command word.
        assert_eq!(
            route(&["queue", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["queue", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        // ADR-0029's escape hatch, extended to the eighth reserved word: only the BARE word
        // is the command, so a config file named `queue` is spelled `./queue`.
        assert_eq!(
            route(&["./queue"]),
            Route::Run {
                path: Some("./queue".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn fmt_takes_any_number_of_paths_in_order() {
        // ADR-0029's 2026-10-02 amendment: `fmt` alone takes any number of positionals, kept
        // as typed and in order — none means the current directory, and a lone `-` is stdin.
        let fmt = |paths: &[&str], check| Route::Fmt {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            check,
        };
        assert_eq!(route(&["fmt"]), fmt(&[], false));
        assert_eq!(
            route(&["fmt", "bosse.afkd", "my dir", "媒体/夜間.afkd"]),
            fmt(&["bosse.afkd", "my dir", "媒体/夜間.afkd"], false)
        );
        assert_eq!(route(&["fmt", "-"]), fmt(&["-"], false));
        // A command word after `fmt` is a path, as it is after any other command word.
        assert_eq!(route(&["fmt", "validate"]), fmt(&["validate"], false));
        // `--check` is position-free: before the word, between paths, or last.
        for args in [
            &["--check", "fmt", "a.afkd", "b"][..],
            &["fmt", "a.afkd", "--check", "b"],
            &["fmt", "a.afkd", "b", "--check"],
        ] {
            assert_eq!(route(args), fmt(&["a.afkd", "b"], true), "{args:?}");
        }
        assert_eq!(route(&["fmt", "--check", "-"]), fmt(&["-"], true));
    }

    #[test]
    fn fmt_is_a_path_after_a_first_value_and_dot_slash_names_a_file() {
        // Only the first bare value is a command word: after a PATH, `fmt` is the implicit
        // run's surplus, so the many-paths slot never opens for anything but `fmt` itself.
        assert_eq!(
            route(&["x.afkd", "fmt"]),
            Route::unrecognized(vec!["fmt".into()])
        );
        // ADR-0029's escape hatch, extended to the new word.
        assert_eq!(
            route(&["./fmt"]),
            Route::Run {
                path: Some("./fmt".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn fmt_refuses_what_is_not_its_own() {
        // `--check` is `fmt`'s alone, refused by name beside any other command or none.
        for args in [
            &["status", "--check"][..],
            &["--check"],
            &["validate", "--check"],
        ] {
            assert_eq!(
                route(args),
                Route::unrecognized(vec!["--check".into()]),
                "{args:?}"
            );
        }
        // The run-only flags and a target are refused behind `fmt`, the target with no
        // host-local hint: there is no daemon a formatter could be aimed at.
        assert_eq!(
            route(&["fmt", "--log-format", "json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["fmt", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        assert_eq!(
            route(&["fmt", "@orion", "a.afkd"]),
            Route::unrecognized(vec!["@orion".into()])
        );
    }

    #[test]
    fn fmt_formats_stdin_alone() {
        // `fmt -` writes the text to stdout, so a path beside it — or a second `-` — would
        // share that stream with the changed-path list: every value but the one `-` is refused,
        // with the spelling that works.
        let alone = |words: &[&str]| Route::Unrecognized {
            words: words.iter().map(|w| w.to_string()).collect(),
            hint: Some("stdin is formatted alone: afkd fmt -".into()),
        };
        assert_eq!(route(&["fmt", "-", "a.afkd"]), alone(&["a.afkd"]));
        assert_eq!(route(&["fmt", "a.afkd", "-", "b"]), alone(&["a.afkd", "b"]));
        assert_eq!(route(&["fmt", "-", "-"]), alone(&["-"]));
        assert_eq!(route(&["fmt", "--check", "-", "d"]), alone(&["d"]));
    }

    #[test]
    fn doctor_word_with_no_path_defaults() {
        assert_eq!(
            route(&["doctor"]),
            Route::Doctor {
                path: None,
                target: None,
                json: false
            }
        );
    }

    #[test]
    fn doctor_word_with_path_carries_it() {
        // The local `[PATH]` is untouched by the target selector's arrival: with no daemon
        // named, `doctor` is still `validate`'s optional-positional grammar.
        assert_eq!(
            route(&["doctor", "other.conf"]),
            Route::Doctor {
                path: Some("other.conf".into()),
                target: None,
                json: false
            }
        );
    }

    #[test]
    fn doctors_target_is_position_free() {
        // ADR-0079 §2f. The selector belongs to the invocation, so the two orders are the
        // SAME invocation — asserted as a parity check between the two parses rather than two
        // hand-written expectations, over the address shapes that break a parser.
        for host in ["orion", "orion:9000", "[::1]:9000", "münchen.example"] {
            let token = format!("@{host}");
            let before = route(&[&token, "doctor"]);
            let after = route(&["doctor", &token]);
            assert_eq!(before, after, "the two orders differ for `{token}`");
            assert_eq!(
                before,
                Route::Doctor {
                    path: None,
                    target: Some(host.into()),
                    json: false
                }
            );
        }
    }

    #[test]
    fn a_targeted_doctor_refuses_a_positional() {
        // A remote pass answers for the config the *daemon* loaded — the client cannot
        // read a file on that host — so a path beside a target is a usage refusal, hinted so
        // the operator learns why a path that works locally does not here. Both orders, since
        // the selector is position-free and the refusal must not depend on where it was typed.
        for args in [
            vec!["@orion", "doctor", "some.conf"],
            vec!["doctor", "some.conf", "@orion"],
            vec!["doctor", "@orion", "some.conf"],
        ] {
            assert_eq!(
                route(&args),
                Route::Unrecognized {
                    words: vec!["some.conf".into()],
                    hint: Some(
                        "a remote doctor answers for the daemon's own config: \
                         afkd @orion doctor"
                            .into()
                    ),
                },
                "`afkd {}`",
                args.join(" ")
            );
        }
        // The hint names the operator's **own** target, not a canned one.
        assert_eq!(
            route(&["@münchen.example:9000", "doctor", "x.conf"]),
            Route::Unrecognized {
                words: vec!["x.conf".into()],
                hint: Some(
                    "a remote doctor answers for the daemon's own config: \
                     afkd @münchen.example:9000 doctor"
                        .into()
                ),
            }
        );
    }

    #[test]
    fn doctor_with_two_paths_is_unrecognized() {
        // Like `validate`: at most one positional PATH; a surplus refuses.
        assert_eq!(
            route(&["doctor", "a.conf", "b.conf"]),
            Route::unrecognized(vec!["b.conf".into()])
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
            Route::Validate {
                path: Some("doctor".into()),
                target: None,
                json: false
            }
        );
        // And a known command word given as the second positional past the PATH
        // refuses outright.
        assert_eq!(
            route(&["validate", "a.conf", "doctor"]),
            Route::unrecognized(vec!["doctor".into()])
        );
    }

    #[test]
    fn validate_with_two_paths_is_unrecognized() {
        // At most one positional PATH; a surplus is a usage refusal.
        assert_eq!(
            route(&["validate", "a.conf", "b.conf"]),
            Route::unrecognized(vec!["b.conf".into()])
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
            Route::unrecognized(vec!["b.conf".into()])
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
            Route::unrecognized(vec!["--bogus".into()])
        );
        assert_eq!(route(&["-z"]), Route::unrecognized(vec!["-z".into()]));
    }

    #[test]
    fn unrecognized_wins_over_valid_words() {
        // A refusal takes precedence even when a valid PATH word is also present. Here
        // `my.conf` is an ordinary positional PATH (ADR-0029), so the unknown *switch* is
        // the sole offender and refuses.
        assert_eq!(
            route(&["my.conf", "--bogus"]),
            Route::unrecognized(vec!["--bogus".into()])
        );
    }

    #[test]
    fn self_uninstall_routes_with_its_flags_anywhere() {
        let route_of = |yes, config, dry_run| Route::SelfUninstall {
            yes,
            config,
            dry_run,
        };
        assert_eq!(route(&["self-uninstall"]), route_of(false, false, false));
        for args in [
            &["self-uninstall", "--yes", "--config"][..],
            &["--config", "self-uninstall", "--yes"],
            &["--yes", "--config", "self-uninstall"],
        ] {
            assert_eq!(route(args), route_of(true, true, false), "{args:?}");
        }
        assert_eq!(
            route(&["self-uninstall", "--dry-run"]),
            route_of(false, false, true)
        );
        assert_eq!(
            route(&["--dry-run", "self-uninstall", "--yes"]),
            route_of(true, false, true)
        );
        // Only the bare word is the command: a config file of that name is `./self-uninstall`.
        assert_eq!(
            route(&["./self-uninstall"]),
            Route::Run {
                path: Some("./self-uninstall".into()),
                json: false,
                managed: false
            }
        );
    }

    #[test]
    fn self_uninstall_refuses_what_is_not_its_own() {
        // Its three flags are its alone, refused by name beside any other command or none.
        for flag in ["--yes", "--config", "--dry-run"] {
            for args in [
                &["fmt", flag][..],
                &["status", flag],
                &[flag],
                &["uninstall", "x", flag],
            ] {
                assert_eq!(
                    route(args),
                    Route::unrecognized(vec![flag.into()]),
                    "{args:?}"
                );
            }
        }
        // No positional: it removes this host's afkd, not a config file's.
        assert_eq!(
            route(&["self-uninstall", "daemon.afkd"]),
            Route::unrecognized(vec!["daemon.afkd".into()])
        );
        assert_eq!(
            route(&["self-uninstall", "--log-format=json"]),
            Route::unrecognized(vec!["--log-format".into()])
        );
        assert_eq!(
            route(&["self-uninstall", "--managed"]),
            Route::unrecognized(vec!["--managed".into()])
        );
        // A target is refused with the host-local rule, whichever end it is typed at.
        let hint = "self-uninstall removes this host's own afkd: run it on that host instead";
        for args in [
            &["@orion", "self-uninstall"][..],
            &["self-uninstall", "--yes", "@orion"],
        ] {
            assert_eq!(
                route(args),
                Route::Unrecognized {
                    words: vec!["@orion".into()],
                    hint: Some(hint.into()),
                },
                "{args:?}"
            );
        }
    }
}
