//! The command seam: running a shell command line in a run's context. The pure engine
//! calls it but never satisfies it; real process work lives in the adapter crate.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use afkd_lang::ir::Quote;

use crate::context::RunContext;
use crate::log::LogStream;
use crate::trace::OutSize;

/// The result of running a shell command, a plain value so a fake runner can construct
/// whatever status it wants the step to observe.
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
    #[must_use]
    pub fn ok() -> Self {
        Self::code(0)
    }

    /// An exit carrying `code`.
    #[must_use]
    pub fn code(code: i32) -> Self {
        Self {
            code: Some(code),
            timed_out: false,
        }
    }

    /// Termination by a signal, with no exit status.
    #[must_use]
    pub fn signalled() -> Self {
        Self {
            code: None,
            timed_out: false,
        }
    }

    /// The call's timeout expired and its group was stopped: signalled, with no exit
    /// status.
    #[must_use]
    pub fn timed_out() -> Self {
        Self {
            code: None,
            timed_out: true,
        }
    }

    /// Whether the command succeeded (exit code 0).
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.code == Some(0)
    }

    /// Whether the process was terminated by a signal, so a `$` line's node closes
    /// [`Killed`](crate::trace::NodeStatus::Killed) rather than `Failed`.
    pub(crate) fn was_signalled(&self) -> bool {
        self.code.is_none()
    }

    /// Whether the call's own timeout stopped it, so a `$` line's fault can say so rather
    /// than `killed by a signal`.
    #[must_use]
    pub fn was_timed_out(&self) -> bool {
        self.timed_out
    }

    /// The exit code, or `None` when the process was terminated by a signal.
    pub(crate) fn exit_code(&self) -> Option<i32> {
        self.code
    }
}

/// The full result of an awaited `$` line: its status, the adapter-measured wall span,
/// and its output line count. A detached launch has none of these, so it goes through
/// [`CommandRunner::run_shell`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    /// The command's terminal status (exit code / signalled).
    pub status: CommandStatus,
    /// The wall span the adapter measured across the awaited run.
    pub elapsed: Duration,
    /// The stdout + stderr line count the drain threads already saw.
    pub out: OutSize,
    /// Why it failed, when only the adapter knows: the signal that ended it, the memory limit
    /// that killed it, or what kept it from starting. `None` leaves the status to say, as
    /// `exit status 2` does.
    pub error: Option<String>,
}

impl CommandOutcome {
    /// A clean, instant, silent outcome: the mock default and the neutral value for paths
    /// that measure nothing.
    #[must_use]
    pub fn ok() -> Self {
        Self {
            status: CommandStatus::ok(),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(0),
            error: None,
        }
    }
}

/// An `sh(...)` or `exec(...)` call's command (reference §14.2), which `/bin/sh` runs either
/// way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellCommand {
    /// A command line, run by `/bin/sh -c` as written.
    Line(String),
    /// An `exec` program and its arguments, run as `/bin/sh -c '"$@"'` with the items as its
    /// positional arguments, never joined into the command string: each item is one
    /// argument, byte for byte, and nothing in it is shell syntax.
    Argv(Vec<String>),
}

impl ShellCommand {
    /// The script `/bin/sh -c` runs: the line, or `"$@"` for a program and its arguments.
    #[must_use]
    pub fn script(&self) -> &str {
        match self {
            Self::Line(line) => line,
            Self::Argv(_) => "\"$@\"",
        }
    }

    /// The positional arguments the script is given; none for a line.
    #[must_use]
    pub fn items(&self) -> &[String] {
        match self {
            Self::Line(_) => &[],
            Self::Argv(items) => items,
        }
    }

    /// The command as the run tree and run log show it: a line as written, a program
    /// and its arguments as the command line they are, each item that needs it
    /// [shell-quoted](shell_quote): `docker stop 'my box'`.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Line(line) => line.clone(),
            Self::Argv(items) => items
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    if is_bare_word(item, i == 0) {
                        item.clone()
                    } else {
                        shell_quote(item)
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        }
    }
}

impl From<String> for ShellCommand {
    fn from(line: String) -> Self {
        Self::Line(line)
    }
}

impl From<&str> for ShellCommand {
    fn from(line: &str) -> Self {
        Self::Line(line.to_owned())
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
#[must_use]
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

/// `text` written for the quote a `$` line's `#{…}` stands in (§7.11), so the shell reads it
/// back as exactly that text. Outside quotes it is one word, as [`shell_quote`] writes it.
/// Inside the author's `"…"` it takes a `\` before each `$`, backtick, `"` and `\`, and inside
/// their `'…'` each `'` is written `'\''`; the author's own quotes surround either.
#[must_use]
pub fn shell_quote_in(text: &str, quote: Quote) -> String {
    match quote {
        Quote::Bare => shell_quote(text),
        Quote::Double => {
            let mut quoted = String::with_capacity(text.len());
            for c in text.chars() {
                if matches!(c, '$' | '`' | '"' | '\\') {
                    quoted.push('\\');
                }
                quoted.push(c);
            }
            quoted
        }
        Quote::Single => text.replace('\'', "'\\''"),
    }
}

/// What a v2 `sh(...)` call asks the runner to do. Its `env` is overlaid on the
/// [`RunContext`] instead, so it reaches the spawn as every other environment layer does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRequest {
    /// The command: a line, or a program and its arguments.
    pub cmd: ShellCommand,
    /// Where the child starts when not the run's working dir. The adapter changes into it
    /// inside the shell, so it is never granted to a sandbox as the working dir is.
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Why it ended as it did, when only the adapter knows and `end` alone would not say:
    /// the memory limit that killed it, which `end` reads as a plain `SIGKILL`. `None` leaves
    /// `end` to say, as `killed by SIGTERM` does.
    pub error: Option<String>,
}

impl ShellOutcome {
    /// A clean, instant, silent exit — the mock default.
    #[must_use]
    pub fn ok() -> Self {
        Self {
            end: ShellEnd::Exited(0),
            elapsed: Duration::ZERO,
            out: OutSize::Lines(0),
            stdout: String::new(),
            stderr: String::new(),
            error: None,
        }
    }
}

/// Runs a shell command line in the run's context.
pub trait CommandRunner {
    /// Runs `cmd` in `ctx`. With a `timeout`, the adapter stops the call's own group once it
    /// expires and reports [`CommandStatus::timed_out`].
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome;

    /// Runs a v2 `sh(...)` call in `ctx`, in its own tracked group, or launched detached:
    /// registered under the run token so `kill_all` can reap it, but never joined. Required
    /// rather than defaulted to `run`, which would silently drop the capture and timeout.
    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome;

    /// Writes `text`, from `io.print`, `io.println` or `io.eprintln` (§14.11), on `stream`
    /// where this runner's commands' output goes. Required rather than defaulted, which
    /// would silently drop the output.
    ///
    /// # Errors
    ///
    /// `Err` only when that destination is a terminal whose stream is gone.
    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each status reads (succeeded, `was_signalled`, `was_timed_out`, `exit_code`): success is
    /// zero only, a timeout is a signal that says so, and a signal has no exit code.
    #[test]
    fn a_command_status_reads_how_it_ended() {
        let rows = [
            ("ok", CommandStatus::ok(), (true, false, false, Some(0))),
            (
                "code 1",
                CommandStatus::code(1),
                (false, false, false, Some(1)),
            ),
            (
                "code 2",
                CommandStatus::code(2),
                (false, false, false, Some(2)),
            ),
            (
                "signalled",
                CommandStatus::signalled(),
                (false, true, false, None),
            ),
            (
                "timed out",
                CommandStatus::timed_out(),
                (false, true, true, None),
            ),
        ];
        for (label, status, expected) in rows {
            let read = (
                status.succeeded(),
                status.was_signalled(),
                status.was_timed_out(),
                status.exit_code(),
            );
            assert_eq!(read, expected, "{label}");
        }
    }

    #[test]
    fn shell_command_labels_quote_only_what_needs_it() {
        let label = |items: &[&str]| {
            ShellCommand::Argv(items.iter().map(ToString::to_string).collect()).label()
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
            label(&["echo", "$HOME `id` \\ 日本"]),
            "echo '$HOME `id` \\ 日本'"
        );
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
        let items = vec!["printf".to_owned(), "%s".to_owned(), "a b".to_owned()];
        let argv = ShellCommand::Argv(items.clone());
        assert_eq!((argv.script(), argv.items()), ("\"$@\"", &items[..]));
    }
}
