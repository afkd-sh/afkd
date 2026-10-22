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
    // manager and may sweep its own cgroup empty at exit.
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
            Long("managed") => managed = true,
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
                    // This arm touches neither `command` nor `positional`, so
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
                } else if command.is_none() && positional.is_none() {
                    // First-word-wins (ADR-0029): the first bare value — the one that fills
                    // neither slot yet — is a reserved command word, or — for anything else —
                    // the positional config PATH for the implicit run (the `./validate`
                    // escape hatch and the typo-runs consequence).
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
    if command.is_some() {
        // The offender **this block** names is the canonical flag name, never the value
        // form the operator typed: `validate --log-format=json` refuses with
        // `--log-format`. (An unknown value adds its own `--log-format=<value>` token
        // in-loop; that is the second of the two faults, not this one.)
        if let Some(flag) = log_format_seen.filter(|_| !diagnostics) {
            unrecognized.push(flag);
        }
        // `--managed` is likewise run-only (it governs the daemon's exit-time cgroup
        // sweep): with any command word it is unrecognized input.
        if managed {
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

    fn owned(word: Option<&str>) -> Option<String> {
        word.map(str::to_string)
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
            paths: paths.iter().map(|p| p.to_string()).collect(),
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

    /// The plain refusal of `words`, with no `→` line.
    fn refused(words: &[&str]) -> Route {
        Route::unrecognized(words.iter().map(|w| w.to_string()).collect())
    }

    /// The refusal of `words` under `hint`.
    fn hinted(words: &[&str], hint: &str) -> Route {
        Route::Unrecognized {
            words: words.iter().map(|w| w.to_string()).collect(),
            hint: Some(hint.to_string()),
        }
    }

    #[test]
    fn every_accepted_argv_routes_where_the_manual_says() {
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
            // that PATH — `--log-format` for their diagnostics (lang-v2 §18.1), and a target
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
            (&["unpack-skills"], Route::UnpackSkills),
            (&["plugins"], Route::Plugins),
            (&["trace"], Route::Trace(None)),
            (
                &["trace", "run/trace.jsonl"],
                Route::Trace(owned(Some("run/trace.jsonl"))),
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
                &["fmt", "bosse.afkd", "my dir", "媒体/夜間.afkd"],
                fmt(&["bosse.afkd", "my dir", "媒体/夜間.afkd"], false),
            ),
            (&["fmt", "validate"], fmt(&["validate"], false)),
            (&["fmt", "-"], fmt(&["-"], false)),
            (
                &["--check", "fmt", "a.afkd", "b"],
                fmt(&["a.afkd", "b"], true),
            ),
            (
                &["fmt", "a.afkd", "--check", "b"],
                fmt(&["a.afkd", "b"], true),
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
            // The plugin verbs (ADR-0082 §10) take their one positional as typed — a scoped
            // `@scope/leaf` included, which is a name and not a target (ADR-0079 §2i) — and a
            // missing one crosses as `None`.
            (&["install"], Route::Install(None)),
            (
                &["install", "@testplugs/webui"],
                Route::Install(owned(Some("@testplugs/webui"))),
            ),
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
        let rows: Vec<(&[&str], Route)> = vec![
            // Unknown switches — `-i` among them since ADR-0060 removed it — and a surplus
            // value refuse, even beside valid words. Only the first bare value is a command
            // word, so one past a PATH is a surplus too.
            (&["-i"], refused(&["-i"])),
            (&["--interactive"], refused(&["--interactive"])),
            (&["-z"], refused(&["-z"])),
            (&["my.conf", "--bogus"], refused(&["--bogus"])),
            (&["a.conf", "b.conf"], refused(&["b.conf"])),
            (&["x.afkd", "fmt"], refused(&["fmt"])),
            (&["validate", "a.conf", "doctor"], refused(&["doctor"])),
            (&["fire", "lunchbox.develop"], refused(&["lunchbox.develop"])),
            // `--log-format`: an unknown value by its token, a missing one by the flag name and
            // only once, and with a non-diagnostics word by the canonical name.
            (&["--log-format=xml"], refused(&["--log-format=xml"])),
            (&["validate", "--log-format=xml"], refused(&["--log-format=xml"])),
            (&["--log-format"], refused(&["--log-format"])),
            (&["validate", "--log-format"], refused(&["--log-format"])),
            (&["status", "--log-format=json"], refused(&["--log-format"])),
            // The run-only flags behind a command word: one generic block, so a row per verb
            // whose positionals are collected differently.
            (&["validate", "--managed"], refused(&["--managed"])),
            (&["top", "--managed"], refused(&["--managed"])),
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
            (&["fmt", "@orion", "a.afkd"], refused(&["@orion"])),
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
                &["@orion", "unpack-skills"],
                hinted(&["@orion"], "unpack-skills writes this host's own skills tree: run it on that host instead"),
            ),
            (
                &["self-uninstall", "--yes", "@orion"],
                hinted(&["@orion"], "self-uninstall removes this host's own afkd: run it on that host instead"),
            ),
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
            (&["unpack-skills", "x.conf"], refused(&["x.conf"])),
            (&["plugins", "x.conf"], refused(&["x.conf"])),
            (&["@orion", "reload", "other.conf"], refused(&["other.conf"])),
            (&["self-uninstall", "daemon.afkd"], refused(&["daemon.afkd"])),
            (&["stop", "a", "b"], refused(&["b"])),
            (&["trace", "a", "b"], refused(&["b"])),
            (&["queue", "ops.heavy", "3", "extra"], refused(&["extra"])),
            // Each command's own flags are refused beside any other command, or none.
            (&["start", "--abandon", "svc"], refused(&["--abandon"])),
            (&["--abandon"], refused(&["--abandon"])),
            (&["--check"], refused(&["--check"])),
            (&["status", "--check"], refused(&["--check"])),
            (&["--yes"], refused(&["--yes"])),
            (&["fmt", "--config"], refused(&["--config"])),
            (&["uninstall", "x", "--dry-run"], refused(&["--dry-run"])),
            // `fmt -` formats stdin alone: every other value is refused, with the spelling.
            (&["fmt", "-", "a.afkd"], hinted(&["a.afkd"], STDIN)),
            (&["fmt", "a.afkd", "-", "b"], hinted(&["a.afkd", "b"], STDIN)),
            (&["fmt", "-", "-"], hinted(&["-"], STDIN)),
        ];
        for (argv, want) in rows {
            assert_eq!(route(argv), want, "{argv:?}");
        }
    }
}
