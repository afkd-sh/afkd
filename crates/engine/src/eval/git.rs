//! `std:git`'s calls but the withable `git.worktree` (reference §14.4). Each runs one git
//! command line through `/bin/sh` in the current directory, as `$ git` does: captured, bounded
//! at 10m, as one `Cmd` node labelled with the line, beneath a `Call` node labelled
//! `git.<name>(args)` as the call is written. Every argument is one quoted word. In
//! every call but `fetch` and `is_merged`, a revision, ref, remote or url follows
//! `--end-of-options`, and a path follows `--`, so a value that starts with `-` never reaches
//! git as a flag. Every call but `clone` given a `repo` runs `git -C <repo>`, so git resolves
//! the checkout against the current directory, and refuses one that is none with its own
//! message.
//!
//! - `git.fetch` returns the result of the program it runs, as `sh` does:
//!   `.ok` of its `afkd.Process_Result`, or `.err` of an `afkd.Process_Error`.
//! - The reads, `is_merged`, `rev_parse`, `current_branch`, `is_clean` and `changed_files`,
//!   return a result: `.ok` of their value, or `.err` of a `git.Error`.
//! - The writes, `checkout`, `reset`, `rebase`, `add`, `commit`, `push` and `clone`, return
//!   a result too: `.ok(nil)`, or `.err` of a `git.Error`. A rebase that stops is aborted, so
//!   the branch and the tree are as the call found them; one already in progress is left as it
//!   is, and git's refusal to start another is the error.
//!
//! A `git.Error`'s `message` is how git ended and what it said ([`error`]).

use std::collections::BTreeMap;

use afkd_lang::ir::Arg;

use super::frame::Frame;
use super::stdlib::{cannot_run_yet, captured, flag, optional_string, string, strings};
use super::value::{done, outcome, process, CallError, CallResult, Val};
use super::{millis, Evaluator, Fault};
use crate::command::shell_quote;
use crate::context::RunContext;
use crate::trace::{NodeKind, NodeStatus};

impl Evaluator<'_, '_> {
    /// Calls `git.<name>`, any git function but `worktree` (§14.5). A fault is an argument the
    /// checker rules out.
    pub(super) fn git(
        &self,
        frame: &mut Frame,
        name: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        // Each call's command line, what its end reads as, and its arguments as written.
        let (line, answer, written): (String, fn(CallResult) -> Val, String) = match name {
            "fetch" => {
                let ([remote, reference, repo], written) =
                    self.bind_written(frame, args, ["remote", "ref", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let remote = word(frame, remote, "the remote")?;
                let reference = word(frame, reference, "the ref")?;
                let line = format!("{git} fetch {remote} {reference}");
                (line, process, written)
            }
            "is_merged" => {
                let ([commit, into, repo], written) =
                    self.bind_written(frame, args, ["commit", "into", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let commit = word(frame, commit, "the commit")?;
                let into = word(frame, into, "into")?;
                let line = format!("{git} merge-base --is-ancestor {commit} {into}");
                (line, |result| is_merged(&result), written)
            }
            "rev_parse" => {
                let ([rev, repo], written) =
                    self.bind_written(frame, args, ["rev", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let rev = word(frame, rev, "git.rev_parse's rev")?;
                let line = format!("{git} rev-parse --verify --end-of-options {rev}");
                (line, |result| rev_parse(&result), written)
            }
            "current_branch" => {
                let ([repo], written) = self.bind_written(frame, args, ["repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let line = format!("{git} symbolic-ref --quiet HEAD");
                (line, |result| current_branch(&result), written)
            }
            "is_clean" => {
                let ([repo], written) = self.bind_written(frame, args, ["repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let line = format!("{git} status --porcelain --untracked-files=normal");
                (line, |result| is_clean(&result), written)
            }
            "changed_files" => {
                let ([from, to, repo], written) =
                    self.bind_written(frame, args, ["from", "to", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let from = word(frame, from, "git.changed_files's from")?;
                let to = match to {
                    None => shell_quote("HEAD"),
                    to => word(frame, to, "git.changed_files's to")?,
                };
                // One path a line, unicode as it is, so the log stays text a line at a time.
                let line = format!(
                    "{git} -c core.quotePath=false diff --name-only --no-renames \
                     --end-of-options {from} {to} --"
                );
                (line, |result| changed_files(&result), written)
            }
            "checkout" => {
                let ([rev, repo], written) =
                    self.bind_written(frame, args, ["rev", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let rev = word(frame, rev, "git.checkout's rev")?;
                (
                    format!("{git} checkout --end-of-options {rev} --"),
                    |result| settled(&result),
                    written,
                )
            }
            "reset" => {
                let ([rev, hard, repo], written) =
                    self.bind_written(frame, args, ["rev", "hard", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let rev = word(frame, rev, "git.reset's rev")?;
                let hard = if flag(frame, hard, "git.reset's hard")? {
                    " --hard"
                } else {
                    ""
                };
                (
                    format!("{git} reset{hard} --end-of-options {rev} --"),
                    |result| settled(&result),
                    written,
                )
            }
            "rebase" => {
                let ([onto, repo], written) =
                    self.bind_written(frame, args, ["onto", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let onto = word(frame, onto, "git.rebase's onto")?;
                (rebase_line(&git, &onto), |result| settled(&result), written)
            }
            "add" => {
                let ([paths, repo], written) =
                    self.bind_written(frame, args, ["paths", "repo"], ctx)?;
                let mut line = format!("{} add --", git_in(frame, repo)?);
                for path in strings(frame, paths, "git.add's paths")? {
                    line.push(' ');
                    line.push_str(&shell_quote(&path));
                }
                (line, |result| settled(&result), written)
            }
            "commit" => {
                let ([message, repo], written) =
                    self.bind_written(frame, args, ["message", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let message = word(frame, message, "git.commit's message")?;
                (
                    format!("{git} commit -m {message}"),
                    |result| settled(&result),
                    written,
                )
            }
            "push" => {
                let ([remote, reference, force, repo], written) =
                    self.bind_written(frame, args, ["remote", "ref", "force", "repo"], ctx)?;
                let git = git_in(frame, repo)?;
                let remote = word(frame, remote, "git.push's remote")?;
                let reference = word(frame, reference, "git.push's ref")?;
                let force = if flag(frame, force, "git.push's force")? {
                    " --force"
                } else {
                    ""
                };
                let line = format!("{git} push{force} --end-of-options {remote} {reference}");
                (line, |result| settled(&result), written)
            }
            "clone" => {
                let ([url, dir], written) = self.bind_written(frame, args, ["url", "dir"], ctx)?;
                let url = word(frame, url, "git.clone's url")?;
                let dir = word(frame, dir, "git.clone's dir")?;
                (
                    format!("git clone --end-of-options {url} {dir}"),
                    |result| settled(&result),
                    written,
                )
            }
            _ => return Err(cannot_run_yet(frame, Some("git"), name)),
        };
        // The call is a node, and the command it runs one beneath it.
        let id = ctx.trace.opened(
            ctx.trace_node,
            NodeKind::Call,
            format!("git.{name}({written})"),
            String::new(),
        );
        let started = self.seams.clock.now();
        let result = self.shell(&captured(line), &BTreeMap::new(), &ctx.with_node(id));
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        // A git call failing is a value the program reads, never the run's fault. Why it
        // failed is the `Failed` its command's node holds, where it arose.
        let status = match result.error {
            None => NodeStatus::Ok,
            Some(_) => NodeStatus::Failed,
        };
        ctx.trace
            .closed(id, status, millis(elapsed), None, None, None, None);
        Ok(answer(result))
    }
}

/// `git rebase`'s line onto the quoted word `onto`, each git in it the command `git` names,
/// `git` or `git -C <repo>`. `git rev-parse` first reads where a rebase in progress keeps its
/// state, `rebase-merge` and `rebase-apply`, as absolute paths, so the shell tests them in the
/// checkout git runs in wherever `-C` moved it. A rebase found there is git's to refuse, and is
/// left as it is, whatever was resolved in it included. A rebase the line starts that stops is
/// aborted, and the line ends with the rebase's own status, so the branch and the tree are as
/// it found them. Aborting a rebase that failed before it began (a bad upstream, a dirty tree,
/// outside a repository) is harmless, and its output and `rev-parse`'s stderr are dropped. The
/// line starts with `git`, so its output is tagged as every git call's is.
fn rebase_line(git: &str, onto: &str) -> String {
    format!(
        "{git} rev-parse --path-format=absolute --git-path rebase-merge --git-path rebase-apply \
         2>/dev/null | {{ \
         IFS= read -r merge; IFS= read -r apply; started=; \
         test -e \"$merge\" || test -e \"$apply\" || started=1; \
         {git} rebase --end-of-options {onto} || \
         {{ s=$?; test -n \"$started\" && {git} rebase --abort >/dev/null 2>&1; exit $s; }}; }}"
    )
}

/// The command a call runs git as: `git` in the current directory for a `repo` not passed or
/// `nil`, else `git -C <repo>`, the checkout one quoted word.
fn git_in(frame: &Frame, repo: Option<Val>) -> Result<String, Fault> {
    Ok(match optional_string(frame, repo, "the repo")? {
        None => "git".to_owned(),
        Some(repo) => format!("git -C {}", shell_quote(&repo)),
    })
}

/// A string argument as one `/bin/sh` word.
fn word(frame: &Frame, value: Option<Val>, what: &str) -> Result<String, Fault> {
    string(frame, value, what).map(|text| shell_quote(&text))
}

/// The `git.Error` of a git command that failed, `None` when it worked. Its `message` is how
/// the command ended (`exit status 128`, `killed by SIGTERM`, `timed out after 10m`) and what
/// git said: its stderr, else its stdout, where `git commit` writes `nothing to commit`, each
/// trimmed; the end alone when git said nothing.
fn error(result: &CallResult) -> Option<CallError> {
    let mut message = result.error.clone()?;
    let said = [&result.stderr, &result.stdout]
        .into_iter()
        .map(|text| text.trim())
        .find(|text| !text.is_empty());
    if let Some(said) = said {
        message.push_str(": ");
        message.push_str(said);
    }
    Some(CallError::new(message))
}

/// A write's result: `.ok(nil)`, or `.err` of the `git.Error` of why git failed.
fn settled(result: &CallResult) -> Val {
    done(error(result))
}

/// A read's result: `.ok` of what `value` makes of git's stdout, or `.err` of the `git.Error` of
/// why git failed.
fn read(result: &CallResult, value: impl FnOnce(&str) -> Val) -> Val {
    outcome(match error(result) {
        None => Ok(value(&result.stdout)),
        Some(error) => Err(error),
    })
}

/// `git.is_merged`'s result from its `merge-base --is-ancestor`: `.ok(true)` or `.ok(false)` for
/// exit 0 or 1, else `.err` of a `git.Error`.
fn is_merged(result: &CallResult) -> Val {
    if result.code == 1 {
        return outcome(Ok(Val::Bool(false)));
    }
    read(result, |_| Val::Bool(true))
}

/// `git.rev_parse`'s result from its `rev-parse --verify`: `.ok` of the hash, else `.err` of a
/// `git.Error`.
fn rev_parse(result: &CallResult) -> Val {
    read(result, |out| Val::Str(out.trim().to_owned()))
}

/// `git.current_branch`'s result from its `symbolic-ref --quiet HEAD`: `.ok` of the branch, its
/// `refs/heads/` dropped; `.ok(nil)` for exit 1, a detached head; else `.err` of a `git.Error`.
/// A `HEAD` that points outside `refs/heads/` keeps its whole ref.
fn current_branch(result: &CallResult) -> Val {
    if result.code == 1 {
        return outcome(Ok(Val::Nil));
    }
    read(result, |out| {
        let reference = out.trim();
        let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        Val::Str(branch.to_owned())
    })
}

/// `git.is_clean`'s result from its `status --porcelain`: `.ok` of whether it listed nothing,
/// else `.err` of a `git.Error`.
fn is_clean(result: &CallResult) -> Val {
    read(result, |out| Val::Bool(out.is_empty()))
}

/// `git.changed_files`' result from its `diff --name-only`: `.ok` of each path git wrote a line
/// of, unquoted, else `.err` of a `git.Error`.
fn changed_files(result: &CallResult) -> Val {
    read(result, |out| {
        Val::List(out.lines().map(|line| Val::Str(unquoted(line))).collect())
    })
}

/// A path as `git diff --name-only` writes it with `core.quotePath` off: as it is, or in
/// double quotes with C escapes when it holds a `"`, a `\` or a control character, which this
/// undoes. An escape is `\` and a letter, `\"`, `\\`, or three octal digits for a byte.
fn unquoted(line: &str) -> String {
    let Some(quoted) = line
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return line.to_owned();
    };
    let mut bytes = Vec::with_capacity(quoted.len());
    let mut rest = quoted.bytes();
    while let Some(byte) = rest.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let Some(escape) = rest.next() else { break };
        bytes.push(match escape {
            b'a' => 0x07,
            b'b' => 0x08,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 0x0b,
            b'f' => 0x0c,
            b'r' => b'\r',
            b'0'..=b'7' => rest.by_ref().take(2).fold(escape - b'0', |n, digit| {
                (n << 3) | (digit.wrapping_sub(b'0') & 7)
            }),
            other => other,
        });
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
