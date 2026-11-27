//! `std:fs`'s listing, copying and linking calls (reference §14.3), over the file seam. The
//! reads, `list_dir`, `glob` and `stat`, return a result, `Ok` of their value or `Err` of an
//! `fs.Error`, and open no node. The writes, `copy`, `move`, `append_file` and `symlink`,
//! each open one `Fs` node labelled `fs.<verb>(args)`, as the call is written, and hand
//! back `nil` or an `fs.Error`. An `fs.Error`'s `message` is the bare reason, and its `path`
//! the path, as given, that the failure concerns.

use std::io;
use std::path::{Path, PathBuf};

use afkd_lang::ir::Arg;

use super::frame::Frame;
use super::stdlib::{read_reason, string, write_reason};
use super::value::{done, outcome, record, CallError, Val};
use super::{Evaluator, Fault};
use crate::context::RunContext;
use crate::filesystem::{EntryKind, FileStat, FileSystem, TransferError};
use crate::trace::{NodeKind, NodeStatus};
use crate::wallclock::UNIX_SECONDS;

/// `fs.glob`'s `message` for an empty pattern.
const EMPTY_PATTERN: &str = "the pattern is empty";

/// `fs.glob`'s `message` for a `**` that shares its name with other text.
const GLOBSTAR_ALONE: &str = "** must be a whole name between separators, as in \"docs/**/*.md\"";

impl Evaluator<'_, '_> {
    /// `fs.list_dir(path)`'s result (§14.2): `Ok` of every name in the directory but `.` and
    /// `..`, sorted byte-wise; or `Err` of the `fs.Error` of why it could not be read. A name
    /// that is not UTF-8 is an error, since the list promises every name. A fault is an
    /// argument the checker rules out.
    pub(super) fn fs_list_dir(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [path] = self.bind(frame, args, ["path"], ctx)?;
        let given = string(frame, path, "fs.list_dir's path")?;
        let listed = match self.seams.fs.read_dir(&ctx.resolve_path(&given)) {
            Ok(entries) => entries
                .into_iter()
                .map(|entry| entry.name.into_string())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "a name in it is not UTF-8".to_owned()),
            Err(err) => Err(dir_reason(&err)),
        };
        Ok(outcome(match listed {
            Ok(mut names) => {
                names.sort();
                Ok(Val::List(names.into_iter().map(Val::Str).collect()))
            }
            Err(reason) => Err(CallError::new(reason).with("path", given)),
        }))
    }

    /// `fs.glob(pattern)`'s result (§14.2): `Ok` of the paths the pattern matches, sorted
    /// byte-wise without repeats, `[]` when none does; or `Err` of the `fs.Error` of why the
    /// pattern is wrong, whose `path` is the pattern. A fault is an argument the checker rules
    /// out.
    pub(super) fn fs_glob(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [pattern] = self.bind(frame, args, ["pattern"], ctx)?;
        let given = string(frame, pattern, "fs.glob's pattern")?;
        Ok(outcome(match Pattern::parse(&given) {
            Ok(pattern) => {
                let paths = pattern.paths(self.seams.fs, &ctx.working_dir);
                Ok(Val::List(paths.into_iter().map(Val::Str).collect()))
            }
            Err(reason) => Err(CallError::new(reason.to_owned()).with("path", given)),
        }))
    }

    /// `fs.stat(path)`'s result (§14.2): `Ok` of the `fs.Stat` of the entry itself, a link not
    /// followed; or `Err` of the `fs.Error` of why it could not be read. A fault is an argument
    /// the checker rules out.
    pub(super) fn fs_stat(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let [path] = self.bind(frame, args, ["path"], ctx)?;
        let given = string(frame, path, "fs.stat's path")?;
        Ok(outcome(
            match self.seams.fs.stat(&ctx.resolve_path(&given)) {
                Ok(stat) => Ok(self.stat_record(stat)),
                Err(err) => Err(CallError::new(read_reason(&err)).with("path", given)),
            },
        ))
    }

    /// An `fs.Stat` (§14.2): a map of its size, modified and changed times and kind, as a
    /// struct is at run time. A time outside what a `time.Time` holds is clamped to it.
    fn stat_record(&self, stat: FileStat) -> Val {
        let modified = stat
            .modified
            .clamp(*UNIX_SECONDS.start(), *UNIX_SECONDS.end());
        let changed = stat
            .changed
            .clamp(*UNIX_SECONDS.start(), *UNIX_SECONDS.end());
        record([
            (
                "size",
                Val::Int(i64::try_from(stat.size).unwrap_or(i64::MAX)),
            ),
            ("modified", self.wall_time(None, modified)),
            ("changed", self.wall_time(None, changed)),
            ("is_file", Val::Bool(stat.kind == EntryKind::File)),
            ("is_dir", Val::Bool(stat.kind == EntryKind::Dir)),
            ("is_link", Val::Bool(stat.kind == EntryKind::Link)),
        ])
    }

    /// `fs.copy(from, to)` or `fs.move(from, to)` (§14.2), `verb` naming which, as its own
    /// node: `Ok(nil)`, or `Err` of the `fs.Error` of the side that failed.
    pub(super) fn fs_transfer(
        &self,
        frame: &mut Frame,
        verb: &str,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let ([from, to], written) = self.bind_written(frame, args, ["from", "to"], ctx)?;
        let from = string(frame, from, &format!("fs.{verb}'s from"))?;
        let to = string(frame, to, &format!("fs.{verb}'s to"))?;
        let (source, dest) = (ctx.resolve_path(&from), ctx.resolve_path(&to));
        let fs = self.seams.fs;
        let reason = |err: &TransferError| match err {
            TransferError::From(err) => read_reason(err),
            TransferError::To(err) => onto_reason(err),
            TransferError::IntoItself => format!("cannot {verb} a directory into itself"),
            TransferError::SameFile => "from and to are the same file".to_owned(),
        };
        let moved = self.fs_node(
            format!("fs.{verb}({written})"),
            ctx,
            || {
                if verb == "copy" {
                    fs.copy_path(&source, &dest)
                } else {
                    fs.move_path(&source, &dest)
                }
            },
            reason,
        );
        Ok(done(moved.err().map(|err| {
            // The side the failure concerns is the error's `path`.
            let path = match err {
                TransferError::From(_) => from,
                _ => to,
            };
            fs_error(reason(&err), path)
        })))
    }

    /// `fs.append_file(path, text)` (§14.2) as its own node: `Ok(nil)`, or `Err` of the
    /// `fs.Error` of why `text` could not be added.
    pub(super) fn fs_append_file(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let ([path, text], written) = self.bind_written(frame, args, ["path", "text"], ctx)?;
        let given = string(frame, path, "fs.append_file's path")?;
        let text = string(frame, text, "fs.append_file's text")?;
        let path = ctx.resolve_path(&given);
        let label = format!("fs.append_file({written})");
        let added = self.fs_node(
            label,
            ctx,
            || self.seams.fs.append(&path, &text),
            write_reason,
        );
        Ok(done(
            added.err().map(|err| fs_error(write_reason(&err), given)),
        ))
    }

    /// `fs.symlink(target, link)` (§14.2) as its own node: `Ok(nil)`, or `Err` of the
    /// `fs.Error` of why the link could not be made, whose `path` is the link. The target is
    /// written as given.
    pub(super) fn fs_symlink(
        &self,
        frame: &mut Frame,
        args: &[Arg],
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let ([target, link], written) = self.bind_written(frame, args, ["target", "link"], ctx)?;
        let target = string(frame, target, "fs.symlink's target")?;
        let given = string(frame, link, "fs.symlink's link")?;
        let link = ctx.resolve_path(&given);
        let label = format!("fs.symlink({written})");
        let linked = self.fs_node(
            label,
            ctx,
            || self.seams.fs.symlink(Path::new(&target), &link),
            onto_reason,
        );
        Ok(done(
            linked.err().map(|err| fs_error(onto_reason(&err), given)),
        ))
    }

    /// Runs `write` as one `Fs` node labelled `label`, closed ok or failed by its outcome; a
    /// failure is the node's `Failed`, worded as `reason` words it.
    pub(super) fn fs_node<E>(
        &self,
        label: String,
        ctx: &RunContext,
        write: impl FnOnce() -> Result<(), E>,
        reason: impl FnOnce(&E) -> String,
    ) -> Result<(), E> {
        let id = ctx
            .trace
            .opened(ctx.trace_node, NodeKind::Fs, label, String::new());
        let started = self.seams.clock.now();
        let written = write();
        let elapsed = self.seams.clock.now().saturating_duration_since(started);
        let status = match &written {
            Ok(()) => NodeStatus::Ok,
            Err(err) => {
                ctx.trace.failed(Some(id), reason(err));
                NodeStatus::Failed
            }
        };
        ctx.trace
            .closed(id, status, super::millis(elapsed), None, None, None, None);
        written
    }
}

/// An `fs.Error` whose `message` is `reason` and whose `path` is `path` as the call gave it.
fn fs_error(reason: String, path: String) -> CallError {
    CallError::new(reason).with("path", path)
}

/// Why a directory could not be listed, in the language's words: `no such directory`, `not a
/// directory`, `permission denied`, else the host's own text.
fn dir_reason(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::NotFound => "no such directory".to_owned(),
        io::ErrorKind::NotADirectory => "not a directory".to_owned(),
        io::ErrorKind::PermissionDenied => "permission denied".to_owned(),
        _ => err.to_string(),
    }
}

/// Why a destination could not be written, in the language's words: `already exists`, else
/// as [`write_reason`] words it.
fn onto_reason(err: &io::Error) -> String {
    match err.kind() {
        io::ErrorKind::AlreadyExists => "already exists".to_owned(),
        _ => write_reason(err),
    }
}

/// One name of an `fs.glob` pattern, between separators.
#[derive(Debug, PartialEq, Eq)]
enum Component {
    /// A name without `*` or `?`, matched as written.
    Literal(String),
    /// A name with `*` or `?`, matched against each entry of a directory.
    Wild(String),
    /// `**`: zero or more directories, or every entry beneath when it is the last name.
    Globstar,
}

/// An `fs.glob` pattern, read.
#[derive(Debug, PartialEq, Eq)]
struct Pattern {
    /// Whether it starts at the root.
    absolute: bool,
    /// Its names, empty ones dropped.
    components: Vec<Component>,
}

/// A path a pattern reached: as `fs.glob` shows it, and where it is.
#[derive(Debug, Clone)]
struct Reached {
    shown: String,
    at: PathBuf,
}

impl Reached {
    /// The entry `name` inside this one.
    fn child(&self, name: &str) -> Self {
        let shown = if self.shown.is_empty() {
            name.to_owned()
        } else if self.shown.ends_with('/') {
            format!("{}{name}", self.shown)
        } else {
            format!("{}/{name}", self.shown)
        };
        Self {
            shown,
            at: self.at.join(name),
        }
    }
}

impl Pattern {
    /// Reads `pattern`, split on `/`, or says why it is wrong.
    fn parse(pattern: &str) -> Result<Self, &'static str> {
        if pattern.is_empty() {
            return Err(EMPTY_PATTERN);
        }
        let components = pattern
            .split('/')
            .filter(|name| !name.is_empty())
            .map(|name| match name {
                "**" => Ok(Component::Globstar),
                name if name.contains("**") => Err(GLOBSTAR_ALONE),
                name if name.contains(['*', '?']) => Ok(Component::Wild(name.to_owned())),
                name => Ok(Component::Literal(name.to_owned())),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            absolute: pattern.starts_with('/'),
            components,
        })
    }

    /// The paths this pattern matches from `working_dir`, sorted byte-wise without repeats.
    /// Each is the pattern's literal names as written and the matched names, joined by `/`.
    fn paths(&self, fs: &dyn FileSystem, working_dir: &Path) -> Vec<String> {
        let start = if self.absolute {
            Reached {
                shown: "/".to_owned(),
                at: PathBuf::from("/"),
            }
        } else {
            Reached {
                shown: String::new(),
                at: working_dir.to_path_buf(),
            }
        };
        let mut reached = vec![start];
        let last = self.components.len().saturating_sub(1);
        for (index, component) in self.components.iter().enumerate() {
            reached = reached
                .iter()
                .flat_map(|from| step(fs, from, component, index == last))
                .collect();
        }
        let mut shown: Vec<String> = reached.into_iter().map(|reached| reached.shown).collect();
        shown.sort();
        shown.dedup();
        shown
    }
}

/// What `component` reaches from `from`, `last` when it is the pattern's last name.
fn step(fs: &dyn FileSystem, from: &Reached, component: &Component, last: bool) -> Vec<Reached> {
    match component {
        Component::Literal(name) => {
            let child = from.child(name);
            if fs.stat(&child.at).is_ok() {
                vec![child]
            } else {
                Vec::new()
            }
        }
        Component::Wild(pattern) => entries(fs, &from.at)
            .into_iter()
            .filter(|(name, _)| name_matches(pattern, name))
            .map(|(name, _)| from.child(&name))
            .collect(),
        Component::Globstar => {
            let mut reached = Vec::new();
            if !last {
                reached.push(from.clone());
            }
            beneath(fs, from, last, &mut reached);
            reached
        }
    }
}

/// Pushes onto `reached` the directories beneath `from`, or with `every` every entry, never a
/// name that starts with `.` nor anything under one, and never entering a link.
fn beneath(fs: &dyn FileSystem, from: &Reached, every: bool, reached: &mut Vec<Reached>) {
    for (name, kind) in entries(fs, &from.at) {
        if name.starts_with('.') {
            continue;
        }
        let child = from.child(&name);
        if kind == EntryKind::Dir {
            reached.push(child.clone());
            beneath(fs, &child, every, reached);
        } else if every {
            reached.push(child);
        }
    }
}

/// The UTF-8 names in the directory `at` and what each is; none when it cannot be read, as
/// a shell skips a directory it cannot read.
fn entries(fs: &dyn FileSystem, at: &Path) -> Vec<(String, EntryKind)> {
    fs.read_dir(at)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|entry| Some((entry.name.into_string().ok()?, entry.kind)))
        .collect()
}

/// Whether `name` matches `pattern`, whose `*` matches any run of characters and `?` one. A
/// name that starts with `.` matches only a pattern that does too.
fn name_matches(pattern: &str, name: &str) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    // The last `*` seen and the name position it matches up to, to widen on a miss.
    let mut star = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((star_p, star_n)) => {
                    p = star_p + 1;
                    n = star_n + 1;
                    star = Some((star_p, star_n + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::MockFs;

    #[test]
    fn a_pattern_reads_its_names_and_refuses_a_part_globstar() {
        let pattern = Pattern::parse("/docs//**/rapport ?.md/").unwrap();
        assert_eq!(
            pattern,
            Pattern {
                absolute: true,
                components: vec![
                    Component::Literal("docs".into()),
                    Component::Globstar,
                    Component::Wild("rapport ?.md".into()),
                ],
            }
        );
        assert_eq!(
            Pattern::parse("[a].md").unwrap().components,
            [Component::Literal("[a].md".into())],
            "a bracket is literal"
        );
        assert_eq!(Pattern::parse(""), Err(EMPTY_PATTERN));
        for wrong in ["a**", "**b/c", "x/***", "logs/日本**"] {
            assert_eq!(Pattern::parse(wrong), Err(GLOBSTAR_ALONE), "{wrong}");
        }
    }

    #[test]
    fn a_name_matches_stars_and_one_character_per_question_mark() {
        for (pattern, name, matches) in [
            ("*.md", "rapport — 日本.md", true),
            ("*.md", "notes.txt", false),
            ("?.md", "日.md", true),
            ("??.md", "日.md", false),
            ("a*b*c", "a-x-b-y-c", true),
            ("a*b*c", "a-x-c-y-b", false),
            ("*", "", true),
            ("**x", "yyx", true),
            ("*", ".git", false),
            (".*", ".git", true),
            ("?git", ".git", false),
            ("plain", "plain", true),
        ] {
            assert_eq!(
                name_matches(pattern, name),
                matches,
                "{pattern} on {name:?}"
            );
        }
    }

    /// A tree with unicode and spaced names, a hidden directory, a link to a directory, an
    /// unreadable directory and a name that is not UTF-8.
    fn tree() -> MockFs {
        use std::os::unix::ffi::OsStrExt as _;

        let fs = MockFs::new();
        for dir in [
            "/work",
            "/work/docs",
            "/work/docs/日本",
            "/work/docs/日本/深い",
            "/work/.git",
            "/work/secret",
            "/elsewhere",
        ] {
            fs.mkdir(dir);
        }
        for file in [
            "/work/docs/a.md",
            "/work/docs/rapport — 1.md",
            "/work/docs/日本/b.md",
            "/work/docs/日本/深い/c.md",
            "/work/docs/.hidden.md",
            "/work/.git/HEAD.md",
            "/work/secret/s.md",
            "/work/top.md",
            "/elsewhere/far.md",
        ] {
            fs.put(file, "x");
        }
        fs.link("/work/docs/far", "/elsewhere");
        fs.forbid("/work/secret");
        fs.put(
            Path::new("/work/docs").join(std::ffi::OsStr::from_bytes(b"bad\xff.md")),
            "x",
        );
        fs
    }

    fn glob(fs: &MockFs, pattern: &str) -> Vec<String> {
        Pattern::parse(pattern)
            .unwrap()
            .paths(fs, Path::new("/work"))
    }

    #[test]
    fn a_glob_walks_stars_and_globstars_sorted_without_repeats() {
        let fs = tree();
        assert_eq!(
            glob(&fs, "docs/*.md"),
            ["docs/a.md", "docs/rapport — 1.md"],
            "no hidden name, no name that is not UTF-8"
        );
        assert_eq!(
            glob(&fs, "**/*.md"),
            [
                "docs/a.md",
                "docs/rapport — 1.md",
                "docs/日本/b.md",
                "docs/日本/深い/c.md",
                "top.md"
            ],
            "** matches zero directories too, skips .git, an unreadable dir and a link"
        );
        assert_eq!(
            glob(&fs, "docs/**"),
            [
                "docs/a.md",
                "docs/far",
                "docs/rapport — 1.md",
                "docs/日本",
                "docs/日本/b.md",
                "docs/日本/深い",
                "docs/日本/深い/c.md"
            ],
            "a last ** is every entry beneath, the link itself but nothing through it"
        );
        assert_eq!(
            glob(&fs, "**/**/c.md"),
            ["docs/日本/深い/c.md"],
            "two globstars reach one path once"
        );
        assert_eq!(glob(&fs, "./docs/日本/?.md"), ["./docs/日本/b.md"]);
        assert_eq!(
            glob(&fs, "docs/far/*.md"),
            ["docs/far/far.md"],
            "* follows a link"
        );
        assert_eq!(glob(&fs, "/work/*.md"), ["/work/top.md"]);
        assert_eq!(glob(&fs, ".git/*"), [".git/HEAD.md"]);
        assert_eq!(glob(&fs, "docs/gone/*.md"), Vec::<String>::new());
        assert_eq!(glob(&fs, "top.md/*"), Vec::<String>::new());
    }
}
