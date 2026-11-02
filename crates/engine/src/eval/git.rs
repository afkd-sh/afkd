//! `core:git`'s calls but the withable `git.worktree` (lang-v2 §14.5). Each runs one git
//! command line through `/bin/sh` in the current directory, as `$ git` does: captured, bounded
//! at 10m, as one `Cmd` node labelled with the line. Every argument is one quoted word. In
//! every call but `fetch` and `is_merged`, a revision, ref, remote or url follows
//! `--end-of-options`, and a path follows `--`, so a value that starts with `-` never reaches
//! git as a flag.
//!
//! - `git.fetch` hands back its `core.Process_Result`.
//! - The reads, `is_merged`, `rev_parse`, `current_branch`, `is_clean` and `changed_files`,
//!   hand back their value and `nil`, or a zero value and a `git.Error`.
//! - The writes, `checkout`, `reset`, `rebase`, `add`, `commit`, `push` and `clone`, hand
//!   back `nil` or a `git.Error`. A rebase that stops is aborted, so the branch and the tree
//!   are as the call found them; one already in progress is left as it is, and git's refusal
//!   to start another is the error.
//!
//! A `git.Error`'s `message` is how git ended and what it said ([`error`]).

use std::collections::BTreeMap;

use afkd_lang::ir::Arg;

use super::frame::Frame;
use super::stdlib::{cannot_run_yet, captured, flag, string, strings};
use super::value::{CallError, CallResult, Val};
use super::{Evaluator, Fault};
use crate::command::shell_quote;
use crate::context::RunContext;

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
        // Each call's command line, and what its end reads as.
        let (line, answer): (String, fn(CallResult) -> Val) = match name {
            "fetch" => {
                let [remote, reference] = self.bind(frame, args, ["remote", "ref"], ctx)?;
                let remote = word(frame, remote, "the remote")?;
                let reference = word(frame, reference, "the ref")?;
                let line = format!("git fetch {remote} {reference}");
                (line, |result| Val::Result(Box::new(result)))
            }
            "is_merged" => {
                let [commit, into] = self.bind(frame, args, ["commit", "into"], ctx)?;
                let commit = word(frame, commit, "the commit")?;
                let into = word(frame, into, "into")?;
                let line = format!("git merge-base --is-ancestor {commit} {into}");
                (line, |result| is_merged(&result))
            }
            "rev_parse" => {
                let [rev] = self.bind(frame, args, ["rev"], ctx)?;
                let rev = word(frame, rev, "git.rev_parse's rev")?;
                let line = format!("git rev-parse --verify --end-of-options {rev}");
                (line, |result| rev_parse(&result))
            }
            "current_branch" => {
                self.bind(frame, args, [], ctx)?;
                let line = "git symbolic-ref --quiet HEAD".to_owned();
                (line, |result| current_branch(&result))
            }
            "is_clean" => {
                self.bind(frame, args, [], ctx)?;
                let line = "git status --porcelain --untracked-files=normal".to_owned();
                (line, |result| is_clean(&result))
            }
            "changed_files" => {
                let [from, to] = self.bind(frame, args, ["from", "to"], ctx)?;
                let from = word(frame, from, "git.changed_files's from")?;
                let to = match to {
                    None => shell_quote("HEAD"),
                    to => word(frame, to, "git.changed_files's to")?,
                };
                // One path a line, unicode as it is, so the log stays text a line at a time.
                let line = format!(
                    "git -c core.quotePath=false diff --name-only --no-renames \
                     --end-of-options {from} {to} --"
                );
                (line, |result| changed_files(&result))
            }
            "checkout" => {
                let [rev] = self.bind(frame, args, ["rev"], ctx)?;
                let rev = word(frame, rev, "git.checkout's rev")?;
                (
                    format!("git checkout --end-of-options {rev} --"),
                    |result| written(&result),
                )
            }
            "reset" => {
                let [rev, hard] = self.bind(frame, args, ["rev", "hard"], ctx)?;
                let rev = word(frame, rev, "git.reset's rev")?;
                let hard = if flag(frame, hard, "git.reset's hard")? {
                    " --hard"
                } else {
                    ""
                };
                (
                    format!("git reset{hard} --end-of-options {rev} --"),
                    |result| written(&result),
                )
            }
            "rebase" => {
                let [onto] = self.bind(frame, args, ["onto"], ctx)?;
                let onto = word(frame, onto, "git.rebase's onto")?;
                (rebase_line(&onto), |result| written(&result))
            }
            "add" => {
                let [paths] = self.bind(frame, args, ["paths"], ctx)?;
                let mut line = "git add --".to_owned();
                for path in strings(frame, paths, "git.add's paths")? {
                    line.push(' ');
                    line.push_str(&shell_quote(&path));
                }
                (line, |result| written(&result))
            }
            "commit" => {
                let [message] = self.bind(frame, args, ["message"], ctx)?;
                let message = word(frame, message, "git.commit's message")?;
                (format!("git commit -m {message}"), |result| {
                    written(&result)
                })
            }
            "push" => {
                let [remote, reference, force] =
                    self.bind(frame, args, ["remote", "ref", "force"], ctx)?;
                let remote = word(frame, remote, "git.push's remote")?;
                let reference = word(frame, reference, "git.push's ref")?;
                let force = if flag(frame, force, "git.push's force")? {
                    " --force"
                } else {
                    ""
                };
                let line = format!("git push{force} --end-of-options {remote} {reference}");
                (line, |result| written(&result))
            }
            "clone" => {
                let [url, dir] = self.bind(frame, args, ["url", "dir"], ctx)?;
                let url = word(frame, url, "git.clone's url")?;
                let dir = word(frame, dir, "git.clone's dir")?;
                (
                    format!("git clone --end-of-options {url} {dir}"),
                    |result| written(&result),
                )
            }
            _ => return Err(cannot_run_yet(frame, Some("git"), name)),
        };
        Ok(answer(self.shell(&captured(line), &BTreeMap::new(), ctx)))
    }
}

/// `git rebase`'s line onto the quoted word `onto`. `git rev-parse` first reads where a rebase
/// in progress keeps its state, `rebase-merge` and `rebase-apply`: relative to the current
/// directory, or absolute in a linked worktree. A rebase found there is git's to refuse, and is
/// left as it is, whatever was resolved in it included. A rebase the line starts that stops is
/// aborted, and the line ends with the rebase's own status, so the branch and the tree are as
/// it found them. Aborting a rebase that failed before it began (a bad upstream, a dirty tree,
/// outside a repository) is harmless, and its output and `rev-parse`'s stderr are dropped. The
/// line starts with `git`, so its output is tagged as every git call's is.
fn rebase_line(onto: &str) -> String {
    format!(
        "git rev-parse --git-path rebase-merge --git-path rebase-apply 2>/dev/null | {{ \
         IFS= read -r merge; IFS= read -r apply; started=; \
         test -e \"$merge\" || test -e \"$apply\" || started=1; \
         git rebase --end-of-options {onto} || \
         {{ s=$?; test -n \"$started\" && git rebase --abort >/dev/null 2>&1; exit $s; }}; }}"
    )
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

/// A write's end: `nil`, or the `git.Error` of why git failed.
fn written(result: &CallResult) -> Val {
    error(result).map_or(Val::Nil, |error| Val::Error(Box::new(error)))
}

/// A read's two values: what `value` makes of git's stdout and `nil`, or `zero` and the
/// `git.Error` of why git failed.
fn read(result: &CallResult, zero: Val, value: impl FnOnce(&str) -> Val) -> Val {
    Val::Values(match error(result) {
        None => vec![value(&result.stdout), Val::Nil],
        Some(error) => vec![zero, Val::Error(Box::new(error))],
    })
}

/// `git.is_merged`'s two values from its `merge-base --is-ancestor`: `true` or `false` and
/// `nil` for exit 0 or 1, else `false` and a `git.Error`.
fn is_merged(result: &CallResult) -> Val {
    if result.code == 1 {
        return Val::Values(vec![Val::Bool(false), Val::Nil]);
    }
    read(result, Val::Bool(false), |_| Val::Bool(true))
}

/// `git.rev_parse`'s two values from its `rev-parse --verify`: the hash and `nil`, else `""`
/// and a `git.Error`.
fn rev_parse(result: &CallResult) -> Val {
    read(result, Val::Str(String::new()), |out| {
        Val::Str(out.trim().to_owned())
    })
}

/// `git.current_branch`'s two values from its `symbolic-ref --quiet HEAD`: the branch, its
/// `refs/heads/` dropped, and `nil`; `nil` and `nil` for exit 1, a detached head; else `nil`
/// and a `git.Error`. A `HEAD` that points outside `refs/heads/` keeps its whole ref.
fn current_branch(result: &CallResult) -> Val {
    if result.code == 1 {
        return Val::Values(vec![Val::Nil, Val::Nil]);
    }
    read(result, Val::Nil, |out| {
        let reference = out.trim();
        let branch = reference.strip_prefix("refs/heads/").unwrap_or(reference);
        Val::Str(branch.to_owned())
    })
}

/// `git.is_clean`'s two values from its `status --porcelain`: whether it listed nothing, and
/// `nil`, else `false` and a `git.Error`.
fn is_clean(result: &CallResult) -> Val {
    read(result, Val::Bool(false), |out| Val::Bool(out.is_empty()))
}

/// `git.changed_files`' two values from its `diff --name-only`: each path git wrote a line
/// of, unquoted, and `nil`, else `[]` and a `git.Error`.
fn changed_files(result: &CallResult) -> Val {
    read(result, Val::List(Vec::new()), |out| {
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
