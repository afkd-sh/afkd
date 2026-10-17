//! The command seam: running a shell command line in a run's context.
//!
//! The trait here is a boundary the pure engine calls but never satisfies
//! itself: real process work lives in the effectful adapter crate. Keeping the
//! definition here (and the implementation there) makes the dependency arrow
//! physically prevent effectful code from leaking into the interpreter.

use std::path::PathBuf;
use std::time::Duration;

use afkd_config::SettingsTree;

use crate::context::RunContext;
use crate::trace::OutSize;

/// The result of running a shell command through a [`CommandRunner`].
///
/// A plain value (rather than [`std::process::ExitStatus`]) so the interpreter's
/// command and conditional branches are testable with no real process: a fake
/// runner constructs the status it wants the step to observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandStatus {
    /// The exit code, or `None` when the process was terminated by a signal
    /// with no status.
    code: Option<i32>,
    /// Whether the signal was the call's own timeout stopping its group.
    timed_out: bool,
}

impl CommandStatus {
    /// A clean exit (code 0).
    pub fn ok() -> Self {
        Self::code(0)
    }

    /// An exit carrying `code`.
    pub fn code(code: i32) -> Self {
        Self {
            code: Some(code),
            timed_out: false,
        }
    }

    /// Termination by a signal, with no exit status.
    pub fn signalled() -> Self {
        Self {
            code: None,
            timed_out: false,
        }
    }

    /// The call's timeout expired and its group was stopped: signalled, with no exit
    /// status.
    pub fn timed_out() -> Self {
        Self {
            code: None,
            timed_out: true,
        }
    }

    /// Whether the command succeeded (exit code 0).
    pub fn succeeded(&self) -> bool {
        self.code == Some(0)
    }

    /// Whether the process was terminated by a signal (no exit code). Lets the
    /// interpreter close a signalled `run_cmd` node as
    /// [`NodeStatus::Killed`](crate::trace::NodeStatus::Killed) rather than a plain
    /// `Failed`, without exposing the private `code` — a purely additive read that
    /// leaves [`succeeded`](CommandStatus::succeeded) (and so `Guard::Cmd`
    /// truthiness) untouched.
    pub(crate) fn was_signalled(&self) -> bool {
        self.code.is_none()
    }

    /// Whether the call's own timeout stopped it, so a `$` line's fault can say so rather
    /// than `killed by a signal`.
    pub fn was_timed_out(&self) -> bool {
        self.timed_out
    }

    /// The exit code, or `None` when the process was terminated by a signal — so a v2
    /// `$` line's fault can name the status it exited with.
    pub(crate) fn exit_code(&self) -> Option<i32> {
        self.code
    }
}

/// The full result of an **awaited** `run_cmd`: the terminal [`CommandStatus`], the
/// engine-adapter-measured wall span, and the stdout+stderr line count of its output.
/// Nests [`CommandStatus`] unchanged, so `ok()`/`code()`/`succeeded()` keep working
/// and `Guard::Cmd` truthiness is untouched.
///
/// A detached spawn produces none of these — it is never awaited, its pipes are never
/// drained — so it goes through [`CommandRunner::spawn_detached`] (a bare `bool`)
/// instead.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommandOutcome {
    /// The command's terminal status (exit code / signalled).
    pub status: CommandStatus,
    /// The wall span the adapter measured across the awaited run — the same value
    /// its `(exit 0, <dur>)` narration line reports.
    pub elapsed: Duration,
    /// The command's output size: the stdout + stderr line count the drain threads
    /// already saw (see [`OutSize::Lines`]).
    pub out: OutSize,
}

impl CommandOutcome {
    /// A clean, instant, silent outcome — the mock/inline-double default and the
    /// neutral value for the paths that measure nothing (timeout/disconnect).
    pub fn ok() -> Self {
        Self {
            status: CommandStatus::ok(),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(0),
        }
    }
}

/// An `sh(...)` call's command (lang-v2 §14.1), which `/bin/sh` runs either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCommand {
    /// A command line, run by `/bin/sh -c` as written.
    Line(String),
    /// A program and its arguments, run as `/bin/sh -c '"$@"'` with the items as its
    /// positional arguments, never joined into the command string: each item is one
    /// argument, byte for byte, and nothing in it is shell syntax.
    Argv(Vec<String>),
}

impl ShellCommand {
    /// The script `/bin/sh -c` runs: the line, or `"$@"` for a program and its arguments.
    pub fn script(&self) -> &str {
        match self {
            ShellCommand::Line(line) => line,
            ShellCommand::Argv(_) => "\"$@\"",
        }
    }

    /// The positional arguments the script is given; none for a line.
    pub fn items(&self) -> &[String] {
        match self {
            ShellCommand::Line(_) => &[],
            ShellCommand::Argv(items) => items,
        }
    }

    /// The command as the run tree and run log show it: a line as written, a program
    /// and its arguments as the command line they are, each item that needs it
    /// [shell-quoted](shell_quote): `docker stop 'my box'`.
    pub fn label(&self) -> String {
        match self {
            ShellCommand::Line(line) => line.clone(),
            ShellCommand::Argv(items) => items
                .iter()
                .enumerate()
                .map(|(i, item)| match is_bare_word(item, i == 0) {
                    true => item.clone(),
                    false => shell_quote(item),
                })
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

impl From<String> for ShellCommand {
    fn from(line: String) -> Self {
        ShellCommand::Line(line)
    }
}

impl From<&str> for ShellCommand {
    fn from(line: &str) -> Self {
        ShellCommand::Line(line.to_string())
    }
}

/// Whether `item` reads as itself, unquoted, in a shown command line: no character the
/// shell treats as syntax, and, as the program, no `=` that would read as an assignment.
fn is_bare_word(item: &str, program: bool) -> bool {
    !item.is_empty()
        && item
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:@%+,-".contains(c) || (c == '=' && !program))
}

/// `text` as exactly one `/bin/sh` word: single-quoted, each `'` written `'\''`
/// (§7.11). The empty string is `''`, still one word.
pub fn shell_quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('\'');
    for c in text.chars() {
        if c == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// What a v2 `sh(...)` call asks the runner to do (lang-v2 §14.1). The call's `env`
/// is not here: the evaluator overlays it on the [`RunContext`] it passes, as `in_env`
/// does, so it reaches the spawn exactly as every other environment layer does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRequest {
    /// The command: a line, or a program and its arguments.
    pub cmd: ShellCommand,
    /// Where the child starts when not the run's working dir. The adapter changes into
    /// it inside the shell, so it is never granted to a sandbox the way the working dir
    /// is.
    pub cwd: Option<PathBuf>,
    /// How long the call may run before its group gets SIGTERM, then SIGKILL.
    pub timeout: Option<Duration>,
    /// Whether stdout and stderr are kept on the outcome as well as streamed to the
    /// run log.
    pub capture: bool,
    /// Whether the call returns once the child is spawned, without waiting for it.
    pub detached: bool,
}

/// How an `sh(...)` call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellEnd {
    /// The child exited with this status.
    Exited(i32),
    /// The child was terminated by this signal.
    Signalled(i32),
    /// The call's timeout expired and its group was stopped.
    TimedOut,
    /// A detached child was spawned.
    Launched,
    /// The host, not the command, failed (the shell could not be launched or reaped),
    /// with the OS's text.
    HostFailure(String),
}

/// The result of a [`CommandRunner::run_shell`] call.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellOutcome {
    /// How the call ended.
    pub end: ShellEnd,
    /// The wall span the adapter measured.
    pub elapsed: Duration,
    /// The stdout + stderr line count, as for [`CommandOutcome::out`].
    pub out: OutSize,
    /// The child's standard output, decoded lossily; empty unless captured.
    pub stdout: String,
    /// The child's standard error, decoded lossily; empty unless captured.
    pub stderr: String,
}

impl ShellOutcome {
    /// A clean, instant, silent exit — the mock default.
    pub fn ok() -> Self {
        Self {
            end: ShellEnd::Exited(0),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

/// Runs a shell command line in the run's context.
///
/// The interpreter runs the command line verbatim and supplies the [`RunContext`]
/// (working directory + `extra_env`); the adapter runs the line through a shell.
pub trait CommandRunner {
    /// Run `cmd` in `ctx`, returning its terminal status, measured duration, and
    /// output line count as a [`CommandOutcome`]. With a `timeout`, the adapter stops
    /// the call's own group once it expires (SIGTERM, then SIGKILL) and reports
    /// [`CommandStatus::timed_out`].
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome;

    /// Spawn `cmd` as a detached background child through the same tracked spawn
    /// chokepoint and return immediately, without waiting for it (ADR-0040). The
    /// child is registered under the run token like every spawn (so `kill_all`
    /// can reap it) but is never joined here. Returns `true` iff the spawn itself
    /// succeeded; the adapter owns the one-line `[BG]`/`[ERR]` narration.
    ///
    /// A `bool` (not [`CommandStatus`]) because there is no exit code to observe —
    /// the only fact is "did it launch?" (ADR-0040 OQ4).
    fn spawn_detached(&self, cmd: &str, ctx: &RunContext) -> bool;

    /// Run a v2 `sh(...)` call (lang-v2 §14.1) in `ctx`: through `/bin/sh` in its
    /// own tracked group, streaming its output to the run log and, when asked,
    /// capturing it; bounded by the request's timeout; or launched detached.
    ///
    /// Required rather than defaulted to [`run`](Self::run): a fallback would silently
    /// drop the capture and the timeout.
    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome;
}

/// The result of dispatching one `run_plugin` command (ADR-0082, amending §3).
///
/// Two states, not three: a plugin's own refusal (`{"ok":false,"reason":"…"}`) and a
/// transport failure (a crashed child, a malformed reply, a missed deadline) differ
/// only in the **sentence** they carry, which is the only thing an operator observes —
/// the contract [`WorkerError::Unavailable`](crate::worker::WorkerError::Unavailable)
/// already states. As a guard leaf every non-`Proceed` signal collapses to `false`
/// anyway, so a third variant could change nothing there either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginCommandOutcome {
    /// The plugin ran the verb and reported success.
    Ok,
    /// The step faulted, carrying the whole operator-facing sentence (composed by
    /// the wiring layer, which knows the plugin, the verb and what went wrong).
    Fault(String),
}

/// Dispatches one command verb to an installed plugin — the `run_plugin` seam
/// (ADR-0082, amending §3).
///
/// A sibling of [`CommandRunner`] and, like it, a boundary the pure engine calls but
/// never satisfies: resolving a plugin name against the plugins root, spawning its
/// `exec`, and speaking the newline-delimited JSON protocol all live in the app crate,
/// exactly as [`Worker`](crate::worker::Worker) is implemented there. The engine
/// carries no serde and never learns the wire.
pub trait PluginCommandRunner {
    /// Dispatch `verb` to plugin `name` with `props` as its arguments, in `ctx`.
    ///
    /// `props` arrives already late-bound, so a `@{run:name}` a bag value carried is
    /// this run's value by the time the adapter lowers it.
    fn run(
        &self,
        name: &str,
        verb: &str,
        props: &SettingsTree,
        ctx: &RunContext,
    ) -> PluginCommandOutcome;
}

/// The default [`PluginCommandRunner`]: every dispatch faults, naming the plugin.
///
/// The seam is only wired in the app, so a service built without it (a unit test, a
/// headless embedding) must not silently *succeed* a `run_plugin` — an unavailable
/// seam is a fault, the shape
/// [`ManualTrigger`](crate::trigger::ManualTrigger)/[`NoopReporter`](crate::report::NoopReporter)
/// take for their own "nothing is wired here" defaults.
pub struct NoopPluginCommands;

impl PluginCommandRunner for NoopPluginCommands {
    fn run(
        &self,
        name: &str,
        verb: &str,
        _props: &SettingsTree,
        _ctx: &RunContext,
    ) -> PluginCommandOutcome {
        PluginCommandOutcome::Fault(format!(
            "plugin commands are not available: cannot run `{verb}` on plugin `{name}`"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_status_success_only_on_zero() {
        assert!(CommandStatus::ok().succeeded());
        assert!(!CommandStatus::code(1).succeeded());
        assert!(!CommandStatus::signalled().succeeded());
    }

    #[test]
    fn was_signalled_only_for_a_signalled_status() {
        assert!(CommandStatus::signalled().was_signalled());
        assert!(!CommandStatus::ok().was_signalled());
        assert!(!CommandStatus::code(1).was_signalled());
    }

    #[test]
    fn a_timed_out_status_is_signalled_and_says_so() {
        let status = CommandStatus::timed_out();
        assert!(status.was_timed_out());
        assert!(status.was_signalled());
        assert!(!status.succeeded());
        assert_eq!(status.exit_code(), None);
        assert!(!CommandStatus::signalled().was_timed_out());
        assert!(!CommandStatus::code(1).was_timed_out());
    }

    #[test]
    fn shell_quote_makes_one_word() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b;c"), "'a b;c'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$HOME `id` \\ 日本"), "'$HOME `id` \\ 日本'");
    }

    #[test]
    fn shell_command_labels_quote_only_what_needs_it() {
        let label = |items: &[&str]| {
            ShellCommand::Argv(items.iter().map(|item| item.to_string()).collect()).label()
        };
        assert_eq!(label(&["docker", "stop", "my box"]), "docker stop 'my box'");
        assert_eq!(
            label(&["printf", "[%s]\n", "a b", "$HOME", ";ls"]),
            "printf '[%s]\n' 'a b' '$HOME' ';ls'"
        );
        assert_eq!(label(&["touch", ""]), "touch ''");
        // An argument's `=` reads as itself; the program's would read as an assignment.
        assert_eq!(label(&["env", "A=b", "--x=1"]), "env A=b --x=1");
        assert_eq!(label(&["FOO=bar", "x"]), "'FOO=bar' x");
        assert_eq!(label(&["echo", "it's"]), "echo 'it'\\''s'");
        assert_eq!(
            label(&["mkdir", "-p", "日本/キャッシュ"]),
            "mkdir -p '日本/キャッシュ'"
        );
        assert_eq!(
            label(&["git", "commit", "-m", "one\ntwo"]),
            "git commit -m 'one\ntwo'"
        );
        assert_eq!(
            label(&["rsync", "-a", "/srv/a@b:c,d+e%f/", "host:/x"]),
            "rsync -a /srv/a@b:c,d+e%f/ host:/x"
        );
        assert_eq!(ShellCommand::from("ls | wc -l").label(), "ls | wc -l");
    }

    #[test]
    fn a_line_runs_as_written_and_a_list_as_its_positional_arguments() {
        let line = ShellCommand::from("echo #{x} $HOME");
        assert_eq!((line.script(), line.items()), ("echo #{x} $HOME", &[][..]));
        let items = vec!["printf".to_string(), "%s".to_string(), "a b".to_string()];
        let argv = ShellCommand::Argv(items.clone());
        assert_eq!((argv.script(), argv.items()), ("\"$@\"", &items[..]));
    }

    #[test]
    fn exit_code_is_none_only_for_a_signalled_status() {
        assert_eq!(CommandStatus::code(2).exit_code(), Some(2));
        assert_eq!(CommandStatus::ok().exit_code(), Some(0));
        assert_eq!(CommandStatus::signalled().exit_code(), None);
    }

    #[test]
    fn outcome_nests_the_status_unchanged() {
        // The widened seam wraps `CommandStatus` verbatim: `succeeded()` /
        // `was_signalled()` read through the nested status exactly as before, so
        // `Guard::Cmd` truthiness is untouched.
        let failed = CommandOutcome {
            status: CommandStatus::code(1),
            ..CommandOutcome::ok()
        };
        assert!(!failed.status.succeeded());
        assert!(!failed.status.was_signalled());
        assert!(CommandOutcome::ok().status.succeeded());
    }
}
