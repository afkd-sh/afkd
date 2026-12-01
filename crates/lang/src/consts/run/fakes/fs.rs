//! A test's in-memory file system (§19.6): a tree rooted at `/`, which is its current directory,
//! that every `fs` call of a faked test but the withables, and `path.abs` and `path.home`, read
//! and write instead of the disk. Each call has a twin here that gives the value the engine's
//! call gives: the same `Ok` values, and the same `fs.Error` `message` and `path`, with the
//! host's own text where the engine passes it through, worded as Linux words it.
//!
//! The tree is a map from the normalised absolute path of each entry to the entry, a file's
//! text, a directory, or a link's target, with the second it was last modified and last changed.
//! A logical clock stamps each write: it starts at 2000-01-01T00:00:00Z and moves one second
//! after each call that changes the tree, and a call stamps the entries it makes or changes, a
//! move only the `changed` of the entry it moves, and never a parent directory. A fresh tree
//! holds `/`, `/home` and `/home/test`, the home `path.home` gives, stamped at the clock's
//! start.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::Path;

use crate::consts::library::{bind, outcome};
use crate::consts::{Entries, Over, Value, Zone, MAX_READ_TEXT, MAX_READ_VALUES, MAX_TEXT};
use crate::stdcore::glob::{name_matches, Component, Pattern};
use crate::stdcore::{hash, path};

/// The second the clock starts at: 2000-01-01T00:00:00Z.
const CLOCK_START: i64 = 946_684_800;

/// The tree's root, which is also its current directory.
const ROOT: &str = "/";

/// The home directory `path.home` gives, which the tree starts with.
const HOME: &str = "/home/test";

/// The most links one path may follow, as Linux counts them, before it is a loop.
const MAX_HOPS: usize = 40;

/// Why a call of the file system gives no answer.
#[derive(Debug)]
pub(super) enum Refused {
    /// An argument the checker rules out.
    Stuck,
    /// The tree, or a file in it, grew past what a value holds.
    TooLarge(Over),
    /// A failure of the test itself, worded for it.
    Failed(String),
}

/// What a call of the host's file system fails with, as far as the tree can fail, worded as
/// Linux words the `io::Error` of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Errno {
    /// `ENOENT`.
    NotFound,
    /// `ENOTDIR`.
    NotADirectory,
    /// `EISDIR`.
    IsADirectory,
    /// `EEXIST`.
    AlreadyExists,
    /// `ENOTEMPTY`.
    NotEmpty,
    /// `ELOOP`.
    Loop,
    /// `EBUSY`, for the root.
    Busy,
}

impl fmt::Display for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "No such file or directory (os error 2)",
            Self::NotADirectory => "Not a directory (os error 20)",
            Self::IsADirectory => "Is a directory (os error 21)",
            Self::AlreadyExists => "File exists (os error 17)",
            Self::NotEmpty => "Directory not empty (os error 39)",
            Self::Loop => "Too many levels of symbolic links (os error 40)",
            Self::Busy => "Device or resource busy (os error 16)",
        })
    }
}

/// Why a copy or a move failed: the engine's `TransferError`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transfer {
    /// The source could not be read or removed.
    From(Errno),
    /// The destination could not be written.
    To(Errno),
    /// The destination is inside the source directory.
    IntoItself,
    /// The source and the destination are one file.
    SameFile,
}

/// Why a file could not be read, in the language's words: `no such file`, `is a directory`,
/// else the host's text.
fn read_reason(err: Errno) -> String {
    match err {
        Errno::NotFound => "no such file".to_owned(),
        Errno::IsADirectory => "is a directory".to_owned(),
        _ => err.to_string(),
    }
}

/// Why a file could not be written, in the language's words: `no such directory`,
/// `is a directory`, else the host's text.
fn write_reason(err: Errno) -> String {
    match err {
        Errno::NotFound => "no such directory".to_owned(),
        Errno::IsADirectory => "is a directory".to_owned(),
        _ => err.to_string(),
    }
}

/// Why a directory could not be listed, in the language's words: `no such directory`,
/// `not a directory`, else the host's text.
fn dir_reason(err: Errno) -> String {
    match err {
        Errno::NotFound => "no such directory".to_owned(),
        Errno::NotADirectory => "not a directory".to_owned(),
        _ => err.to_string(),
    }
}

/// Why a destination could not be written, in the language's words: `already exists`, else as
/// [`write_reason`] words it.
fn onto_reason(err: Errno) -> String {
    match err {
        Errno::AlreadyExists => "already exists".to_owned(),
        _ => write_reason(err),
    }
}

/// What an entry is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// A file, with its text.
    File(String),
    /// A directory.
    Dir,
    /// A symbolic link, with its target as written.
    Link(String),
}

/// One entry of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    kind: Kind,
    /// The second it was last modified.
    modified: i64,
    /// The second it last changed.
    changed: i64,
}

impl Node {
    /// A new entry of `kind`, made at second `at`.
    const fn new(kind: Kind, at: i64) -> Self {
        Self {
            kind,
            modified: at,
            changed: at,
        }
    }

    /// Its size in bytes: a file's text, a link's target, and 0 for a directory.
    fn size(&self) -> usize {
        match &self.kind {
            Kind::File(text) | Kind::Link(text) => text.len(),
            Kind::Dir => 0,
        }
    }

    /// Whether it is a directory.
    const fn is_dir(&self) -> bool {
        matches!(self.kind, Kind::Dir)
    }

    /// Whether it is a link.
    const fn is_link(&self) -> bool {
        matches!(self.kind, Kind::Link(_))
    }
}

/// Where a path leads: the path of the entry it names, which need not exist, and the
/// directories that were missing on the way, which a walk that makes them found.
struct Walked {
    path: String,
    made: Vec<String>,
}

/// A path a glob pattern reached: as `fs.glob` shows it, and where it is.
#[derive(Clone)]
struct Reached {
    shown: String,
    at: String,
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
            at: join(&self.at, name),
        }
    }
}

/// A test's file system.
#[derive(Debug)]
pub(super) struct FakeFs {
    /// Each entry by its normalised absolute path, in byte-wise order, so a directory comes
    /// before everything in it.
    nodes: BTreeMap<String, Node>,
    /// The second the next write is stamped with.
    clock: i64,
    /// The bytes of text the files and links hold.
    bytes: usize,
}

impl Default for FakeFs {
    fn default() -> Self {
        let mut fs = Self {
            nodes: BTreeMap::new(),
            clock: CLOCK_START,
            bytes: 0,
        };
        for dir in ["/", "/home", HOME] {
            fs.put(dir.to_owned(), Node::new(Kind::Dir, CLOCK_START));
        }
        fs
    }
}

impl FakeFs {
    /// Writes each of `files` into the tree, in the byte-wise order of its keys, with the
    /// directories missing above it. A key that cannot be written fails the test.
    pub(super) fn seed(&mut self, files: &Entries) -> Result<(), Refused> {
        for (given, text) in files {
            let Value::Str(text) = text else {
                return Err(Refused::Stuck);
            };
            if let Err(err) = self.write(given, text, true) {
                return Err(Refused::Failed(format!(
                    "test.fake_fs could not write {given}: {}",
                    write_reason(err)
                )));
            }
            self.room(None)?;
        }
        Ok(())
    }

    /// What the `fs` or `path` function `name` answers for `passed`, as the engine's call
    /// answers it, the times of an `fs.Stat` written in `zone`.
    pub(super) fn call(
        &mut self,
        name: &str,
        passed: Vec<(Option<&str>, Value)>,
        zone: Option<&dyn Zone>,
    ) -> Result<Value, Refused> {
        let value = match name {
            "read_file" | "sha256" => {
                let [given] = bound(passed, ["path"])?;
                let given = text(given)?;
                let read = self.read(&given).map(|content| {
                    if name == "sha256" {
                        hash::sha256_text(content)
                    } else {
                        content.to_owned()
                    }
                });
                match read {
                    Ok(content) => ok(Value::Str(content)),
                    Err(err) => failed(read_reason(err), given),
                }
            }
            "write_file" => {
                let [given, content] = bound(passed, ["path", "text"])?;
                let (given, content) = (text(given)?, text(content)?);
                let written = self.write(&given, &content, false);
                done(written.err().map(write_reason), given)
            }
            "is_file" | "is_dir" | "exists" => {
                let [given] = bound(passed, ["path"])?;
                let given = text(given)?;
                let node = self.lookup(&given, true).ok().and_then(|(_, node)| node);
                Value::Bool(node.is_some_and(|node| match name {
                    "is_file" => matches!(node.kind, Kind::File(_)),
                    "is_dir" => node.is_dir(),
                    _ => true,
                }))
            }
            "list_dir" => {
                let [given] = bound(passed, ["path"])?;
                let given = text(given)?;
                match self.list(&given) {
                    Ok(names) => ok(Value::List(names.into_iter().map(Value::Str).collect())),
                    Err(err) => failed(dir_reason(err), given),
                }
            }
            "glob" => {
                let [pattern] = bound(passed, ["pattern"])?;
                let given = text(pattern)?;
                match Pattern::parse(&given) {
                    Ok(pattern) => {
                        let paths = self.glob(&pattern);
                        ok(Value::List(paths.into_iter().map(Value::Str).collect()))
                    }
                    Err(reason) => failed(reason.to_owned(), given),
                }
            }
            "stat" => {
                let [given] = bound(passed, ["path"])?;
                let given = text(given)?;
                match self.lookup(&given, false) {
                    Ok((_, Some(node))) => ok(stat_record(node, zone)),
                    Ok((_, None)) => failed(read_reason(Errno::NotFound), given),
                    Err(err) => failed(read_reason(err), given),
                }
            }
            "append_file" => {
                let [given, content] = bound(passed, ["path", "text"])?;
                let (given, content) = (text(given)?, text(content)?);
                let added = self.append(&given, &content)?;
                done(added.err().map(write_reason), given)
            }
            "symlink" => {
                let [target, link] = bound(passed, ["target", "link"])?;
                let (target, given) = (text(target)?, text(link)?);
                let linked = self.link(&target, &given);
                done(linked.err().map(onto_reason), given)
            }
            "abs" => {
                let [given] = bound(passed, ["p"])?;
                Value::Str(path::abs(&text(given)?, Path::new("/")))
            }
            "home" => {
                bound(passed, [])?;
                Value::Str(HOME.to_owned())
            }
            _ => self.call_more(name, passed)?,
        };
        self.room(None)?;
        Ok(value)
    }

    /// What `make_dir`, `copy`, `move`, `remove_file` and `remove_dir`, the calls that make
    /// and drop whole entries, answer for `passed`, as [`call`](Self::call) does.
    fn call_more(
        &mut self,
        name: &str,
        passed: Vec<(Option<&str>, Value)>,
    ) -> Result<Value, Refused> {
        let value = match name {
            "make_dir" => {
                let [given, parents] = bound(passed, ["path", "parents"])?;
                let (given, parents) = (text(given)?, flag(parents.as_ref())?);
                let fault = self.create_dir(&given, parents);
                done(fault, given)
            }
            "copy" | "move" => {
                let [from, to] = bound(passed, ["from", "to"])?;
                let (from, to) = (text(from)?, text(to)?);
                let moved = if name == "copy" {
                    self.copy(&from, &to)
                } else {
                    self.rename(&from, &to)
                };
                match moved {
                    Ok(()) => ok(Value::Nil),
                    Err(err) => {
                        let reason = match err {
                            Transfer::From(err) => read_reason(err),
                            Transfer::To(err) => onto_reason(err),
                            Transfer::IntoItself => {
                                format!("cannot {name} a directory into itself")
                            }
                            Transfer::SameFile => "from and to are the same file".to_owned(),
                        };
                        // The side the failure concerns is the error's `path`.
                        let side = if matches!(err, Transfer::From(_)) {
                            from
                        } else {
                            to
                        };
                        failed(reason, side)
                    }
                }
            }
            "remove_file" => {
                let [given, force] = bound(passed, ["path", "force"])?;
                let (given, force) = (text(given)?, flag(force.as_ref())?);
                let fault = self.delete_file(&given, force);
                done(fault, given)
            }
            "remove_dir" => {
                let [given, recursive, force] = bound(passed, ["path", "recursive", "force"])?;
                let given = text(given)?;
                let (recursive, force) = (flag(recursive.as_ref())?, flag(force.as_ref())?);
                let fault = self.delete_dir(&given, recursive, force);
                done(fault, given)
            }
            _ => return Err(Refused::Stuck),
        };
        Ok(value)
    }

    /// Whether the tree has grown past what a load's reads hold, or a file `grown` past what
    /// one value holds.
    fn room(&self, grown: Option<usize>) -> Result<(), Refused> {
        if grown.is_some_and(|len| len > MAX_TEXT) {
            return Err(Refused::TooLarge(Over::Text));
        }
        if self.nodes.len() > MAX_READ_VALUES {
            return Err(Refused::TooLarge(Over::Values));
        }
        if self.bytes > MAX_READ_TEXT {
            return Err(Refused::TooLarge(Over::Text));
        }
        Ok(())
    }

    /// The second a write is stamped with, which the clock moves one past.
    fn tick(&mut self) -> i64 {
        let at = self.clock;
        self.clock += 1;
        at
    }

    /// Puts `node` at `path`, replacing what was there.
    fn put(&mut self, path: String, node: Node) {
        self.bytes += node.size();
        if let Some(old) = self.nodes.insert(path, node) {
            self.bytes -= old.size();
        }
    }

    /// Takes the entry at `path` out.
    fn take(&mut self, path: &str) -> Option<Node> {
        let node = self.nodes.remove(path)?;
        self.bytes -= node.size();
        Some(node)
    }

    /// Where `given` leads, a relative path read from `/`, each link on the way followed, and
    /// the last one too when `follow_last`; `..` goes to the resolved parent. Every name but
    /// the last must exist and be a directory, unless `create`, which finds the missing ones to
    /// be made instead.
    fn walk(&self, given: &str, follow_last: bool, create: bool) -> Result<Walked, Errno> {
        let dir_only = given.ends_with('/');
        let mut queue: VecDeque<String> = given
            .split('/')
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect();
        let mut at = ROOT.to_owned();
        let (mut made, mut hops) = (Vec::new(), 0);
        while let Some(name) = queue.pop_front() {
            match name.as_str() {
                "." => continue,
                ".." => {
                    at = parent(&at).to_owned();
                    continue;
                }
                _ => {}
            }
            let here = join(&at, &name);
            let last = queue.is_empty();
            match self.nodes.get(&here).map(|node| &node.kind) {
                Some(Kind::Dir) => at = here,
                Some(Kind::File(_)) if last && !dir_only => {
                    return Ok(Walked { path: here, made });
                }
                Some(Kind::File(_)) => return Err(Errno::NotADirectory),
                Some(Kind::Link(_)) if last && !follow_last && !dir_only => {
                    return Ok(Walked { path: here, made });
                }
                Some(Kind::Link(target)) => {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return Err(Errno::Loop);
                    }
                    if target.is_empty() {
                        return Err(Errno::NotFound);
                    }
                    if target.starts_with('/') {
                        ROOT.clone_into(&mut at);
                    }
                    for part in target.split('/').rev().filter(|part| !part.is_empty()) {
                        queue.push_front(part.to_owned());
                    }
                }
                None if last => return Ok(Walked { path: here, made }),
                None if create => {
                    made.push(here.clone());
                    at = here;
                }
                None => return Err(Errno::NotFound),
            }
        }
        Ok(Walked { path: at, made })
    }

    /// Where `given` leads and what is there, a link followed when `follow` says.
    fn lookup(&self, given: &str, follow: bool) -> Result<(String, Option<&Node>), Errno> {
        let walked = self.walk(given, follow, false)?;
        let node = self.nodes.get(&walked.path);
        Ok((walked.path, node))
    }

    /// Whether `given` names a directory, a link followed.
    fn is_dir(&self, given: &str) -> bool {
        matches!(self.lookup(given, true), Ok((_, Some(node))) if node.is_dir())
    }

    /// The text of the file `given` names, a link followed.
    fn read(&self, given: &str) -> Result<&str, Errno> {
        match self.lookup(given, true)?.1.map(|node| &node.kind) {
            Some(Kind::File(text)) => Ok(text),
            Some(Kind::Dir) => Err(Errno::IsADirectory),
            Some(Kind::Link(_)) | None => Err(Errno::NotFound),
        }
    }

    /// Replaces the content of the file `given` names with `content`, creating it, and the
    /// directories above it when `make`. A link that resolves is written through, and one that
    /// does not is replaced.
    fn write(&mut self, given: &str, content: &str, make: bool) -> Result<(), Errno> {
        let walked = self.walk(given, false, make)?;
        let mut target = walked.path;
        if self.nodes.get(&target).is_some_and(Node::is_link) {
            if let Ok((resolved, Some(_))) = self.lookup(given, true) {
                target = resolved;
            }
        }
        if self.nodes.get(&target).is_some_and(Node::is_dir) {
            return Err(Errno::IsADirectory);
        }
        let at = self.tick();
        for dir in walked.made {
            self.put(dir, Node::new(Kind::Dir, at));
        }
        self.put(target, Node::new(Kind::File(content.to_owned()), at));
        Ok(())
    }

    /// Adds `content` at the end of the file `given` names, creating it; a file that grows
    /// past what a value holds is the test's to stop.
    fn append(&mut self, given: &str, content: &str) -> Result<Result<(), Errno>, Refused> {
        let walked = match self.walk(given, true, false) {
            Ok(walked) => walked,
            Err(err) => return Ok(Err(err)),
        };
        let target = walked.path;
        match self.nodes.get(&target).map(|node| &node.kind) {
            Some(Kind::Dir) => return Ok(Err(Errno::IsADirectory)),
            Some(Kind::File(held)) => self.room(Some(held.len().saturating_add(content.len())))?,
            _ => {}
        }
        let at = self.tick();
        match self.nodes.get_mut(&target) {
            Some(Node {
                kind: Kind::File(held),
                modified,
                changed,
            }) => {
                held.push_str(content);
                (*modified, *changed) = (at, at);
                self.bytes += content.len();
            }
            _ => self.put(target, Node::new(Kind::File(content.to_owned()), at)),
        }
        Ok(Ok(()))
    }

    /// `fs.make_dir`: bare, a strict `mkdir` that fails on a missing parent or an existing
    /// path; `parents` is `mkdir -p`, which still fails on an existing file. The fault, or
    /// `None`.
    fn create_dir(&mut self, given: &str, parents: bool) -> Option<String> {
        let fault = |err: Errno| Some(format!("could not create {given}: {err}"));
        let walked = match self.walk(given, false, parents) {
            Ok(walked) => walked,
            Err(err) => return fault(err),
        };
        match self.nodes.get(&walked.path).map(|node| &node.kind) {
            None => {}
            Some(Kind::Dir) if parents => return None,
            Some(Kind::Link(_)) if parents && self.is_dir(given) => return None,
            Some(_) => return fault(Errno::AlreadyExists),
        }
        let at = self.tick();
        for dir in walked.made.into_iter().chain([walked.path]) {
            self.put(dir, Node::new(Kind::Dir, at));
        }
        None
    }

    /// `fs.remove_file`: fails when the target is absent, not a file, or removal fails; `force`
    /// makes only a missing target a no-op. The fault, or `None`.
    fn delete_file(&mut self, given: &str, force: bool) -> Option<String> {
        if self.is_dir(given) {
            return Some(format!("not a file: {given}"));
        }
        match self.unlink(given) {
            Ok(()) => None,
            Err(Errno::NotFound) if force => None,
            Err(Errno::NotFound) => Some(format!("file not found: {given}")),
            Err(err) => Some(format!("could not delete {given}: {err}")),
        }
    }

    /// Drops the file or link `given` names from the tree, a link not followed.
    fn unlink(&mut self, given: &str) -> Result<(), Errno> {
        let (path, node) = self.lookup(given, false)?;
        match node.map(|node| &node.kind) {
            None => Err(Errno::NotFound),
            Some(Kind::Dir) => Err(Errno::IsADirectory),
            Some(Kind::File(_) | Kind::Link(_)) => {
                self.tick();
                self.take(&path);
                Ok(())
            }
        }
    }

    /// `fs.remove_dir`: a strict `rmdir`; `recursive` removes a non-empty tree and `force`
    /// makes only a missing target a no-op. The fault, or `None`.
    fn delete_dir(&mut self, given: &str, recursive: bool, force: bool) -> Option<String> {
        if !matches!(self.lookup(given, true), Ok((_, Some(_)))) {
            return if force {
                None
            } else {
                Some(format!("directory not found: {given}"))
            };
        }
        if !self.is_dir(given) {
            return Some(format!("not a directory: {given}"));
        }
        match self.rmdir(given, recursive) {
            Ok(()) => None,
            Err(err) => Some(format!("could not delete {given}: {err}")),
        }
    }

    /// Drops the directory `given` names from the tree: an empty one, or with `recursive` a
    /// whole tree. A link to a directory is dropped by `recursive` alone, as the link. The
    /// root is busy, as a mount point is.
    fn rmdir(&mut self, given: &str, recursive: bool) -> Result<(), Errno> {
        let (path, node) = self.lookup(given, false)?;
        match node.map(|node| &node.kind) {
            None => Err(Errno::NotFound),
            Some(Kind::File(_)) => Err(Errno::NotADirectory),
            Some(Kind::Link(_)) if !recursive => Err(Errno::NotADirectory),
            Some(Kind::Link(_)) => {
                self.tick();
                self.take(&path);
                Ok(())
            }
            Some(Kind::Dir) if path == ROOT => Err(Errno::Busy),
            Some(Kind::Dir) => {
                let below = self.below(&path);
                if !recursive && !below.is_empty() {
                    return Err(Errno::NotEmpty);
                }
                self.tick();
                for gone in below.iter().chain([&path]) {
                    self.take(gone);
                }
                Ok(())
            }
        }
    }

    /// The paths of everything beneath the directory `dir`, in byte-wise order.
    fn below(&self, dir: &str) -> Vec<String> {
        let prefix = dir_prefix(dir);
        self.nodes
            .range(prefix.clone()..)
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(&prefix))
            .filter(|path| path.len() > prefix.len())
            .cloned()
            .collect()
    }

    /// The entries in the directory `dir`, without following one, by name in byte-wise order.
    fn children(&self, dir: &str) -> Vec<(&str, &Node)> {
        let prefix = dir_prefix(dir);
        let mut children: Vec<(&str, &Node)> = self
            .nodes
            .range(prefix.clone()..)
            .take_while(|(path, _)| path.starts_with(&prefix))
            .map(|(path, node)| (&path[prefix.len()..], node))
            .filter(|(name, _)| !name.is_empty() && !name.contains('/'))
            .collect();
        children.sort_by_key(|(name, _)| *name);
        children
    }

    /// Every name in the directory `given` names, a link followed, sorted byte-wise.
    fn list(&self, given: &str) -> Result<Vec<String>, Errno> {
        match self.lookup(given, true)? {
            (path, Some(node)) if node.is_dir() => Ok(self
                .children(&path)
                .into_iter()
                .map(|(name, _)| name.to_owned())
                .collect()),
            (_, Some(_)) => Err(Errno::NotADirectory),
            (_, None) => Err(Errno::NotFound),
        }
    }

    /// The paths `pattern` matches, sorted byte-wise without repeats. Each is the pattern's
    /// literal names as written and the matched names, joined by `/`.
    fn glob(&self, pattern: &Pattern) -> Vec<String> {
        let start = Reached {
            shown: if pattern.absolute { ROOT } else { "" }.to_owned(),
            at: ROOT.to_owned(),
        };
        let mut reached = vec![start];
        let last = pattern.components.len().saturating_sub(1);
        for (index, component) in pattern.components.iter().enumerate() {
            reached = reached
                .iter()
                .flat_map(|from| self.step(from, component, index == last))
                .collect();
        }
        let mut shown: Vec<String> = reached.into_iter().map(|reached| reached.shown).collect();
        shown.sort();
        shown.dedup();
        shown
    }

    /// What `component` reaches from `from`, `last` when it is the pattern's last name.
    fn step(&self, from: &Reached, component: &Component, last: bool) -> Vec<Reached> {
        match component {
            Component::Literal(name) => {
                let child = from.child(name);
                if matches!(self.lookup(&child.at, false), Ok((_, Some(_)))) {
                    vec![child]
                } else {
                    Vec::new()
                }
            }
            Component::Wild(pattern) => self
                .entries(&from.at)
                .into_iter()
                .filter(|(name, _)| name_matches(pattern, name))
                .map(|(name, _)| from.child(&name))
                .collect(),
            Component::Globstar => {
                let mut reached = Vec::new();
                if !last {
                    reached.push(from.clone());
                }
                self.beneath(from, last, &mut reached);
                reached
            }
        }
    }

    /// Pushes onto `reached` the directories beneath `from`, or with `every` every entry, never
    /// a name that starts with `.` nor anything under one, and never entering a link.
    fn beneath(&self, from: &Reached, every: bool, reached: &mut Vec<Reached>) {
        for (name, is_dir) in self.entries(&from.at) {
            if name.starts_with('.') {
                continue;
            }
            let child = from.child(&name);
            if is_dir {
                reached.push(child.clone());
                self.beneath(&child, every, reached);
            } else if every {
                reached.push(child);
            }
        }
    }

    /// The names in the directory `at`, a link to it followed, and whether each is a directory
    /// itself; none when it cannot be read, as a shell skips a directory it cannot read.
    fn entries(&self, at: &str) -> Vec<(String, bool)> {
        let Ok((path, Some(node))) = self.lookup(at, true) else {
            return Vec::new();
        };
        if !node.is_dir() {
            return Vec::new();
        }
        self.children(&path)
            .into_iter()
            .map(|(name, node)| (name.to_owned(), node.is_dir()))
            .collect()
    }

    /// Makes `given` a link to `target`, written as given, replacing a link already there; any
    /// other entry there is [`Errno::AlreadyExists`].
    fn link(&mut self, target: &str, given: &str) -> Result<(), Errno> {
        if target.is_empty() {
            return Err(Errno::NotFound);
        }
        let walked = self.walk(given, false, false)?;
        if self
            .nodes
            .get(&walked.path)
            .is_some_and(|node| !node.is_link())
        {
            return Err(Errno::AlreadyExists);
        }
        let at = self.tick();
        self.put(walked.path, Node::new(Kind::Link(target.to_owned()), at));
        Ok(())
    }

    /// `fs.copy`: the file `from` names, a link followed, to `to`, replacing a file there; or
    /// the directory whole to `to`, which must not exist, its links copied as links.
    fn copy(&mut self, from: &str, to: &str) -> Result<(), Transfer> {
        let (source, node) = self.lookup(from, true).map_err(Transfer::From)?;
        let node = node.ok_or(Transfer::From(Errno::NotFound))?.clone();
        match node.kind {
            Kind::Dir => {
                self.refuse_onto_or_into(&source, to)?;
                let dest = self.walk(to, false, false).map_err(Transfer::To)?.path;
                let prefix = dir_prefix(&source);
                let tree: Vec<(String, Kind)> = self
                    .below(&source)
                    .into_iter()
                    .filter_map(|path| {
                        let kind = self.nodes.get(&path)?.kind.clone();
                        Some((path[prefix.len()..].to_owned(), kind))
                    })
                    .collect();
                let at = self.tick();
                self.put(dest.clone(), Node::new(Kind::Dir, at));
                for (rel, kind) in tree {
                    self.put(join(&dest, &rel), Node::new(kind, at));
                }
                Ok(())
            }
            Kind::File(content) => {
                let (dest, held) = self.lookup(to, true).map_err(Transfer::To)?;
                // One file is one path here, so a destination that resolves to the source is it.
                if held.is_some() && dest == source {
                    return Err(Transfer::SameFile);
                }
                if held.is_some_and(Node::is_dir) {
                    return Err(Transfer::To(Errno::IsADirectory));
                }
                let at = self.tick();
                self.put(dest, Node::new(Kind::File(content), at));
                Ok(())
            }
            Kind::Link(_) => Err(Transfer::From(Errno::NotFound)),
        }
    }

    /// `fs.move`: the entry `from` names, a link as the link, to `to`, replacing a file there
    /// but never a directory.
    fn rename(&mut self, from: &str, to: &str) -> Result<(), Transfer> {
        let (source, node) = self.lookup(from, false).map_err(Transfer::From)?;
        let node = node.ok_or(Transfer::From(Errno::NotFound))?;
        if node.is_dir() {
            self.refuse_onto_or_into(&source, to)?;
        } else if self.is_dir(to)
            && !matches!(self.lookup(to, false), Ok((_, Some(held))) if held.is_link())
        {
            return Err(Transfer::To(Errno::IsADirectory));
        }
        let dest = self.walk(to, false, false).map_err(Transfer::To)?.path;
        if dest == source {
            return Ok(());
        }
        if source == ROOT {
            return Err(Transfer::From(Errno::Busy));
        }
        let at = self.tick();
        let mut moving = self.below(&source);
        moving.insert(0, source.clone());
        for old in moving {
            if let Some(mut node) = self.take(&old) {
                if old == source {
                    node.changed = at;
                }
                // What was at `dest` is replaced.
                self.put(format!("{dest}{}", &old[source.len()..]), node);
            }
        }
        Ok(())
    }

    /// Refuses to put the directory at `source`, resolved, at `to` when anything is there
    /// already, or when `to` is inside it.
    fn refuse_onto_or_into(&self, source: &str, to: &str) -> Result<(), Transfer> {
        if matches!(self.lookup(to, false), Ok((_, Some(_)))) {
            return Err(Transfer::To(Errno::AlreadyExists));
        }
        let inside = match self.lookup(given_parent(to), true) {
            Ok((dir, Some(_))) => dir == source || dir.starts_with(&dir_prefix(source)),
            _ => false,
        };
        if inside {
            return Err(Transfer::IntoItself);
        }
        Ok(())
    }
}

/// `args` bound to the parameters `names`, as the engine binds them.
fn bound<const N: usize>(
    args: Vec<(Option<&str>, Value)>,
    names: [&str; N],
) -> Result<[Option<Value>; N], Refused> {
    bind(args, names).ok_or(Refused::Stuck)
}

/// A `str` argument.
fn text(value: Option<Value>) -> Result<String, Refused> {
    match value {
        Some(Value::Str(text)) => Ok(text),
        _ => Err(Refused::Stuck),
    }
}

/// A `bool` flag, which is `false` when the call leaves it out.
fn flag(value: Option<&Value>) -> Result<bool, Refused> {
    match value {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(Refused::Stuck),
    }
}

/// An `Ok` of `value`.
fn ok(value: Value) -> Value {
    outcome(Ok(value))
}

/// An `Err` of the `fs.Error` whose `message` is `reason` and whose `path` is `path` as the call
/// gave it.
fn failed(reason: String, path: String) -> Value {
    outcome(Err(Entries::from([
        ("message".to_owned(), Value::Str(reason)),
        ("path".to_owned(), Value::Str(path)),
    ])))
}

/// What an `fs` call on `path` gives when it gives nothing: `Ok()`, or `Err` of the `fs.Error`
/// of why not.
fn done(reason: Option<String>, path: String) -> Value {
    reason.map_or_else(|| ok(Value::Nil), |reason| failed(reason, path))
}

/// An `fs.Stat`: a map of the entry's size, modified and changed times and kind, as a struct is
/// at run time. A time is written in `zone`, when there is one.
fn stat_record(node: &Node, zone: Option<&dyn Zone>) -> Value {
    let time = |unix: i64| Value::Time {
        unix,
        text: zone.map(|zone| zone.rfc3339(unix)),
    };
    Value::Map(Entries::from([
        (
            "size".to_owned(),
            Value::Int(i64::try_from(node.size()).unwrap_or(i64::MAX)),
        ),
        ("modified".to_owned(), time(node.modified)),
        ("changed".to_owned(), time(node.changed)),
        (
            "is_file".to_owned(),
            Value::Bool(matches!(node.kind, Kind::File(_))),
        ),
        ("is_dir".to_owned(), Value::Bool(node.is_dir())),
        ("is_link".to_owned(), Value::Bool(node.is_link())),
    ]))
}

/// The entry `name` inside the directory `dir`, both normalised.
fn join(dir: &str, name: &str) -> String {
    if dir == ROOT {
        format!("{ROOT}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// The directory of the normalised `path`: the root for the root's own.
fn parent(path: &str) -> &str {
    match path.rfind('/') {
        None | Some(0) => ROOT,
        Some(at) => &path[..at],
    }
}

/// What every path beneath the normalised directory `dir` starts with.
fn dir_prefix(dir: &str) -> String {
    if dir == ROOT {
        ROOT.to_owned()
    } else {
        format!("{dir}/")
    }
}

/// The directory `given` is in, as `Path::parent` reads it: `.` when it has none.
fn given_parent(given: &str) -> &str {
    let trimmed = given.trim_end_matches('/');
    match trimmed.rfind('/') {
        None => ".",
        Some(at) => match trimmed[..at].trim_end_matches('/') {
            "" => ROOT,
            dir => dir,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zone that writes a second as `@<seconds>`.
    struct At;

    impl Zone for At {
        fn rfc3339(&self, seconds: i64) -> String {
            format!("@{seconds}")
        }

        fn format(&self, seconds: i64, layout: &str) -> String {
            format!("{layout}@{seconds}")
        }

        fn parse(&self, _: &str, _: &str) -> Result<i64, String> {
            Err("no".to_owned())
        }

        fn weekday(&self, _: i64) -> u8 {
            0
        }
    }

    fn s(text: &str) -> Value {
        Value::Str(text.to_owned())
    }

    /// `name` called with `args`, each positional, in a zone.
    fn call(fs: &mut FakeFs, name: &str, args: &[Value]) -> Value {
        let passed = args.iter().cloned().map(|arg| (None, arg)).collect();
        match fs.call(name, passed, Some(&At)) {
            Ok(value) => value,
            Err(refused) => panic!("{name} was refused: {refused:?}"),
        }
    }

    /// `Ok(value)`.
    fn good(value: Value) -> Value {
        ok(value)
    }

    /// `Ok()`.
    fn nothing() -> Value {
        ok(Value::Nil)
    }

    /// `Err(fs.Error{ message, path })`.
    fn bad(message: &str, path: &str) -> Value {
        failed(message.to_owned(), path.to_owned())
    }

    /// A `list[str]`.
    fn strs(items: &[&str]) -> Value {
        Value::List(items.iter().map(|item| s(item)).collect())
    }

    /// A tree seeded with `files`.
    fn seeded(files: &[(&str, &str)]) -> FakeFs {
        let mut fs = FakeFs::default();
        let entries: Entries = files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), s(text)))
            .collect();
        assert!(fs.seed(&entries).is_ok());
        fs
    }

    /// The `fs.Stat` map of `path`.
    fn stat(fs: &mut FakeFs, path: &str) -> Entries {
        match call(fs, "stat", &[s(path)]) {
            Value::Member { mut values, .. } => match values.pop() {
                Some(Value::Map(stat)) => stat,
                other => panic!("not a stat: {other:?}"),
            },
            other => panic!("not a result: {other:?}"),
        }
    }

    /// The second of the time field `field` of a stat.
    fn unix(stat: &Entries, field: &str) -> i64 {
        match stat.get(field) {
            Some(Value::Time { unix, .. }) => *unix,
            other => panic!("not a time: {other:?}"),
        }
    }

    #[test]
    fn a_fresh_tree_holds_the_root_and_the_home() {
        let mut fs = FakeFs::default();
        assert_eq!(call(&mut fs, "list_dir", &[s(ROOT)]), good(strs(&["home"])));
        assert_eq!(
            call(&mut fs, "list_dir", &[s("/home")]),
            good(strs(&["test"]))
        );
        assert_eq!(
            call(&mut fs, "is_dir", &[s("/home/test")]),
            Value::Bool(true)
        );
        assert_eq!(call(&mut fs, "home", &[]), s("/home/test"));
        assert_eq!(call(&mut fs, "abs", &[s("a/b")]), s("/a/b"));
        assert_eq!(call(&mut fs, "abs", &[s("/etc")]), s("/etc"));
    }

    #[test]
    fn a_file_is_written_read_appended_and_hashed() {
        let mut fs = FakeFs::default();
        let missing = call(&mut fs, "write_file", &[s("日本/ひ.txt"), s("x")]);
        assert_eq!(missing, bad("no such directory", "日本/ひ.txt"));
        assert_eq!(call(&mut fs, "make_dir", &[s("日本")]), nothing());
        let wrote = call(&mut fs, "write_file", &[s("日本/ひ.txt"), s("héllo ✓")]);
        assert_eq!(wrote, nothing());
        let read = call(&mut fs, "read_file", &[s("/日本/ひ.txt")]);
        assert_eq!(read, good(s("héllo ✓")));
        let added = call(&mut fs, "append_file", &[s("日本/ひ.txt"), s("!")]);
        assert_eq!(added, nothing());
        let read = call(&mut fs, "read_file", &[s("日本/ひ.txt")]);
        assert_eq!(read, good(s("héllo ✓!")));
        assert_eq!(call(&mut fs, "append_file", &[s("new"), s("a")]), nothing());
        assert_eq!(call(&mut fs, "read_file", &[s("new")]), good(s("a")));
        let digest = "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb";
        assert_eq!(call(&mut fs, "sha256", &[s("new")]), good(s(digest)));
        // An empty file is a file.
        assert_eq!(call(&mut fs, "write_file", &[s("new"), s("")]), nothing());
        assert_eq!(call(&mut fs, "read_file", &[s("new")]), good(s("")));
        let stat = stat(&mut fs, "new");
        assert_eq!(stat.get("size"), Some(&Value::Int(0)));
        assert_eq!(stat.get("is_file"), Some(&Value::Bool(true)));
    }

    #[test]
    fn a_read_names_why_it_failed() {
        let mut fs = seeded(&[("/d/f", "x"), ("/z", "")]);
        for (name, path, message) in [
            ("read_file", "missing", "no such file"),
            ("read_file", "/d", "is a directory"),
            ("read_file", "/d/f/x", "Not a directory (os error 20)"),
            ("read_file", "/missing/x", "no such file"),
            ("sha256", "missing", "no such file"),
            ("sha256", "/d", "is a directory"),
            ("stat", "missing", "no such file"),
            ("stat", "/d/f/x", "Not a directory (os error 20)"),
            ("list_dir", "missing", "no such directory"),
            ("list_dir", "/d/f", "not a directory"),
        ] {
            let got = call(&mut fs, name, &[s(path)]);
            assert_eq!(got, bad(message, path), "{name} {path}");
        }
    }

    #[test]
    fn a_write_names_why_it_failed() {
        let mut fs = seeded(&[("/d/f", "x")]);
        for (name, path, message) in [
            ("write_file", "/d", "is a directory"),
            ("write_file", "/missing/f", "no such directory"),
            ("write_file", "/d/f/x", "Not a directory (os error 20)"),
            ("append_file", "/d", "is a directory"),
            ("append_file", "/missing/f", "no such directory"),
        ] {
            let got = call(&mut fs, name, &[s(path), s("t")]);
            assert_eq!(got, bad(message, path), "{name} {path}");
        }
    }

    #[test]
    fn a_listing_is_sorted_byte_wise_with_hidden_names_too() {
        let mut fs = seeded(&[
            ("/w/b", ""),
            ("/w/a/x", ""),
            ("/w/.h", ""),
            ("/w/日本", ""),
            ("/w/B", ""),
        ]);
        let listed = call(&mut fs, "list_dir", &[s("w")]);
        assert_eq!(listed, good(strs(&[".h", "B", "a", "b", "日本"])));
        let through = call(&mut fs, "list_dir", &[s("/w/a/..")]);
        assert_eq!(call(&mut fs, "list_dir", &[s("w/")]), through);
    }

    #[test]
    fn predicates_follow_links_and_say_false_for_a_missing_path() {
        let mut fs = seeded(&[("/d/f", "x")]);
        assert_eq!(call(&mut fs, "symlink", &[s("f"), s("/d/l")]), nothing());
        assert_eq!(call(&mut fs, "symlink", &[s("/d"), s("/dl")]), nothing());
        let dangling = call(&mut fs, "symlink", &[s("gone"), s("/d/dangling")]);
        assert_eq!(dangling, nothing());
        for (name, path, want) in [
            ("is_file", "/d/f", true),
            ("is_file", "/d/l", true),
            ("is_file", "/d", false),
            ("is_file", "/dl", false),
            ("is_dir", "/d", true),
            ("is_dir", "/dl", true),
            ("is_dir", "/d/f", false),
            ("exists", "/d/dangling", false),
            ("exists", "/d/l", true),
            ("exists", "/nope", false),
            ("exists", "/d/f/x", false),
            ("exists", ROOT, true),
        ] {
            let got = call(&mut fs, name, &[s(path)]);
            assert_eq!(got, Value::Bool(want), "{name} {path}");
        }
        assert_eq!(call(&mut fs, "read_file", &[s("/dl/l")]), good(s("x")));
        let gone = call(&mut fs, "read_file", &[s("/d/dangling")]);
        assert_eq!(gone, bad("no such file", "/d/dangling"));
    }

    #[test]
    fn stat_reads_a_link_itself_and_a_directory_has_no_size() {
        let mut fs = seeded(&[("/d/f", "héllo")]);
        assert_eq!(call(&mut fs, "symlink", &[s("f"), s("/d/l")]), nothing());
        let file = stat(&mut fs, "/d/f");
        assert_eq!(file.get("size"), Some(&Value::Int(6)));
        let link = stat(&mut fs, "/d/l");
        assert_eq!(link.get("is_link"), Some(&Value::Bool(true)));
        assert_eq!(link.get("is_file"), Some(&Value::Bool(false)));
        assert_eq!(link.get("size"), Some(&Value::Int(1)));
        let dir = stat(&mut fs, "/d");
        assert_eq!(dir.get("size"), Some(&Value::Int(0)));
        assert_eq!(dir.get("is_dir"), Some(&Value::Bool(true)));
        assert_eq!(dir.get("is_link"), Some(&Value::Bool(false)));
        let keys: Vec<_> = dir.keys().map(String::as_str).collect();
        let want = [
            "changed", "is_dir", "is_file", "is_link", "modified", "size",
        ];
        assert_eq!(keys, want);
        match dir.get("modified") {
            Some(Value::Time { text, .. }) => assert!(text.is_some()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_clock_stamps_each_write_one_second_after_the_last() {
        let mut fs = FakeFs::default();
        let start = CLOCK_START;
        assert_eq!(unix(&stat(&mut fs, "/home/test"), "modified"), start);
        assert_eq!(call(&mut fs, "write_file", &[s("a"), s("1")]), nothing());
        assert_eq!(call(&mut fs, "write_file", &[s("b"), s("2")]), nothing());
        // A read, and a write that fails, leave the clock where it was.
        call(&mut fs, "read_file", &[s("a")]);
        call(&mut fs, "write_file", &[s("/nope/c"), s("3")]);
        assert_eq!(call(&mut fs, "append_file", &[s("a"), s("!")]), nothing());
        let (a, b) = (stat(&mut fs, "a"), stat(&mut fs, "b"));
        assert_eq!(unix(&b, "modified"), start + 1);
        assert_eq!(unix(&a, "modified"), start + 2);
        assert_eq!(unix(&a, "changed"), start + 2);
        let made = call(&mut fs, "make_dir", &[s("x/y/z"), Value::Bool(true)]);
        assert_eq!(made, nothing());
        for dir in ["x", "x/y", "x/y/z"] {
            assert_eq!(unix(&stat(&mut fs, dir), "modified"), start + 3, "{dir}");
        }
        // A parent is not stamped by what is made in it.
        assert_eq!(unix(&stat(&mut fs, ROOT), "modified"), start);
        assert_eq!(call(&mut fs, "copy", &[s("a"), s("a2")]), nothing());
        assert_eq!(unix(&stat(&mut fs, "a2"), "changed"), start + 4);
        assert_eq!(call(&mut fs, "move", &[s("a2"), s("a3")]), nothing());
        let moved = stat(&mut fs, "a3");
        assert_eq!(unix(&moved, "modified"), start + 4);
        assert_eq!(unix(&moved, "changed"), start + 5);
        assert_eq!(call(&mut fs, "symlink", &[s("a"), s("l")]), nothing());
        assert_eq!(unix(&stat(&mut fs, "l"), "modified"), start + 6);
        assert_eq!(call(&mut fs, "remove_file", &[s("l")]), nothing());
        assert_eq!(call(&mut fs, "write_file", &[s("c"), s("")]), nothing());
        assert_eq!(unix(&stat(&mut fs, "c"), "modified"), start + 8);
    }

    #[test]
    fn a_stat_without_a_zone_has_times_without_text() {
        let mut fs = FakeFs::default();
        let Ok(Value::Member { values, .. }) = fs.call("stat", vec![(None, s(ROOT))], None) else {
            panic!("no stat");
        };
        let Some(Value::Map(stat)) = values.first() else {
            panic!("no map");
        };
        let time = Value::Time {
            unix: CLOCK_START,
            text: None,
        };
        assert_eq!(stat.get("modified"), Some(&time));
    }

    #[test]
    fn seeding_writes_in_byte_order_and_makes_the_parents() {
        let mut fs = seeded(&[("/b/2", "b"), ("/a/1", "a"), ("/B", "")]);
        assert_eq!(call(&mut fs, "is_dir", &[s("/a")]), Value::Bool(true));
        // `B` sorts before `a` and `b`, so it was written first, and `/a/1` before `/b/2`.
        let first = unix(&stat(&mut fs, "/B"), "modified");
        let a = unix(&stat(&mut fs, "/a/1"), "modified");
        let b = unix(&stat(&mut fs, "/b/2"), "modified");
        assert_eq!(
            (first, a, b),
            (CLOCK_START, CLOCK_START + 1, CLOCK_START + 2)
        );
        assert_eq!(unix(&stat(&mut fs, "/a"), "modified"), a);
    }

    #[test]
    fn seeding_a_key_that_cannot_be_written_fails_with_its_message() {
        for (files, message) in [
            (
                vec![("/d", "x"), ("/d/f", "y")],
                "test.fake_fs could not write /d/f: Not a directory (os error 20)",
            ),
            (
                vec![("/home", "x")],
                "test.fake_fs could not write /home: is a directory",
            ),
            (
                vec![("", "x")],
                "test.fake_fs could not write : is a directory",
            ),
        ] {
            let entries: Entries = files
                .iter()
                .map(|(path, text)| ((*path).to_owned(), s(text)))
                .collect();
            let Err(Refused::Failed(got)) = FakeFs::default().seed(&entries) else {
                panic!("{files:?} seeded");
            };
            assert_eq!(got, message);
        }
    }

    #[test]
    fn make_dir_follows_mkdir_and_mkdir_p() {
        let mut fs = seeded(&[("/d/f", "x")]);
        for (path, parents, message) in [
            (
                "/d",
                false,
                Some("could not create /d: File exists (os error 17)"),
            ),
            (
                "/d/f",
                true,
                Some("could not create /d/f: File exists (os error 17)"),
            ),
            (
                "/d/f/x",
                true,
                Some("could not create /d/f/x: Not a directory (os error 20)"),
            ),
            (
                "/a/b",
                false,
                Some("could not create /a/b: No such file or directory (os error 2)"),
            ),
            ("/d", true, None),
            ("/a/b", true, None),
            ("/e", false, None),
            ("/a/b/", true, None),
        ] {
            let want = message.map_or_else(nothing, |message| bad(message, path));
            let got = call(&mut fs, "make_dir", &[s(path), Value::Bool(parents)]);
            assert_eq!(got, want, "{path} {parents}");
        }
        assert_eq!(call(&mut fs, "is_dir", &[s("/a/b")]), Value::Bool(true));
        assert_eq!(call(&mut fs, "symlink", &[s("/d"), s("/l")]), nothing());
        let again = call(&mut fs, "make_dir", &[s("/l"), Value::Bool(true)]);
        assert_eq!(again, nothing());
        let strict = call(&mut fs, "make_dir", &[s("/l")]);
        let message = "could not create /l: File exists (os error 17)";
        assert_eq!(strict, bad(message, "/l"));
    }

    #[test]
    fn the_removals_name_what_stopped_them() {
        let mut fs = seeded(&[("/d/f", "x"), ("/d/e/g", "y")]);
        let args = |path: &str, flags: &[bool]| {
            let mut args = vec![s(path)];
            args.extend(flags.iter().map(|flag| Value::Bool(*flag)));
            args
        };
        let not_a_dir = "could not delete /d/f/x: Not a directory (os error 20)";
        for (name, path, flags, message) in [
            ("remove_file", "/d", &[][..], Some("not a file: /d")),
            ("remove_file", "/nope", &[], Some("file not found: /nope")),
            ("remove_file", "/d/f/x", &[], Some(not_a_dir)),
            ("remove_file", "/d/f/x", &[true], Some(not_a_dir)),
            ("remove_file", "/nope", &[true], None),
            (
                "remove_dir",
                "/nope",
                &[],
                Some("directory not found: /nope"),
            ),
            ("remove_dir", "/d/f", &[], Some("not a directory: /d/f")),
            (
                "remove_dir",
                "/d",
                &[],
                Some("could not delete /d: Directory not empty (os error 39)"),
            ),
            ("remove_dir", "/nope", &[false, true], None),
            ("remove_file", "/d/f", &[], None),
            ("remove_dir", "/d/e", &[true], None),
            ("remove_dir", "/d", &[], None),
        ] {
            let want = message.map_or_else(nothing, |message| bad(message, path));
            let got = call(&mut fs, name, &args(path, flags));
            assert_eq!(got, want, "{name} {path} {flags:?}");
        }
        assert_eq!(call(&mut fs, "exists", &[s("/d")]), Value::Bool(false));
        // The root is never dropped.
        let root = call(&mut fs, "remove_dir", &[s(ROOT), Value::Bool(true)]);
        let busy = "could not delete /: Device or resource busy (os error 16)";
        assert_eq!(root, bad(busy, ROOT));
        assert_eq!(
            call(&mut fs, "is_dir", &[s("/home/test")]),
            Value::Bool(true)
        );
    }

    #[test]
    fn a_link_is_written_through_when_it_resolves_and_replaced_when_it_dangles() {
        let mut fs = seeded(&[("/d/f", "x")]);
        assert_eq!(call(&mut fs, "symlink", &[s("f"), s("/d/l")]), nothing());
        assert_eq!(
            call(&mut fs, "symlink", &[s("../d/f"), s("/d/m")]),
            nothing()
        );
        assert_eq!(call(&mut fs, "read_file", &[s("/d/m")]), good(s("x")));
        assert_eq!(call(&mut fs, "write_file", &[s("/d/l"), s("y")]), nothing());
        assert_eq!(call(&mut fs, "read_file", &[s("/d/f")]), good(s("y")));
        assert_eq!(
            stat(&mut fs, "/d/l").get("is_link"),
            Some(&Value::Bool(true))
        );
        // A link made again is re-pointed, which leaves it dangling; any other entry there is
        // `already exists`.
        assert_eq!(call(&mut fs, "symlink", &[s("g"), s("/d/l")]), nothing());
        let onto_file = call(&mut fs, "symlink", &[s("g"), s("/d/f")]);
        assert_eq!(onto_file, bad("already exists", "/d/f"));
        let onto_dir = call(&mut fs, "symlink", &[s("g"), s("/d")]);
        assert_eq!(onto_dir, bad("already exists", "/d"));
        let no_parent = call(&mut fs, "symlink", &[s("g"), s("/no/l")]);
        assert_eq!(no_parent, bad("no such directory", "/no/l"));
        // A write to a link that dangles replaces the link, and an append creates its target.
        assert_eq!(call(&mut fs, "write_file", &[s("/d/l"), s("z")]), nothing());
        assert_eq!(
            stat(&mut fs, "/d/l").get("is_file"),
            Some(&Value::Bool(true))
        );
        assert_eq!(call(&mut fs, "symlink", &[s("made"), s("/d/n")]), nothing());
        assert_eq!(
            call(&mut fs, "append_file", &[s("/d/n"), s("t")]),
            nothing()
        );
        assert_eq!(call(&mut fs, "read_file", &[s("/d/made")]), good(s("t")));
    }

    #[test]
    fn a_loop_of_links_stops_after_forty_hops() {
        let mut fs = FakeFs::default();
        assert_eq!(call(&mut fs, "symlink", &[s("b"), s("a")]), nothing());
        assert_eq!(call(&mut fs, "symlink", &[s("a"), s("b")]), nothing());
        let loops = "Too many levels of symbolic links (os error 40)";
        assert_eq!(call(&mut fs, "read_file", &[s("a")]), bad(loops, "a"));
        assert_eq!(call(&mut fs, "exists", &[s("a")]), Value::Bool(false));
        // A chain of forty links resolves, and one of forty-one does not.
        let mut fs = seeded(&[("/t", "end")]);
        for n in 0..41 {
            let target = if n == 0 {
                "/t".to_owned()
            } else {
                format!("/l{}", n - 1)
            };
            let made = call(&mut fs, "symlink", &[s(&target), s(&format!("/l{n}"))]);
            assert_eq!(made, nothing());
        }
        assert_eq!(call(&mut fs, "read_file", &[s("/l39")]), good(s("end")));
        assert_eq!(call(&mut fs, "read_file", &[s("/l40")]), bad(loops, "/l40"));
    }

    #[test]
    fn dot_dot_goes_to_the_resolved_parent() {
        let mut fs = seeded(&[("/a/b/f", "x"), ("/c", "")]);
        assert_eq!(call(&mut fs, "symlink", &[s("/a/b"), s("/l")]), nothing());
        let by_link = call(&mut fs, "read_file", &[s("/l/../b/f")]);
        assert_eq!(by_link, good(s("x")));
        // The root is its own parent.
        let past_root = call(&mut fs, "read_file", &[s("../../.././c")]);
        assert_eq!(past_root, good(s("")));
        // `/l` is `/a/b`, so two `..` after it reach the root, which holds `c`.
        let beside = call(&mut fs, "read_file", &[s("/l/../../c")]);
        assert_eq!(beside, good(s("")));
        let short = call(&mut fs, "read_file", &[s("/l/../c")]);
        assert_eq!(short, bad("no such file", "/l/../c"));
    }

    #[test]
    fn copy_makes_a_file_or_a_whole_directory_and_names_the_side_that_failed() {
        let mut fs = seeded(&[("/s/a", "A"), ("/s/d/b", "B"), ("/f", "F")]);
        assert_eq!(call(&mut fs, "symlink", &[s("a"), s("/s/l")]), nothing());
        assert_eq!(call(&mut fs, "copy", &[s("/f"), s("/g")]), nothing());
        assert_eq!(call(&mut fs, "read_file", &[s("/g")]), good(s("F")));
        assert_eq!(call(&mut fs, "copy", &[s("/s/l"), s("/h")]), nothing());
        assert_eq!(stat(&mut fs, "/h").get("is_file"), Some(&Value::Bool(true)));
        assert_eq!(call(&mut fs, "copy", &[s("/f"), s("/g")]), nothing());
        assert_eq!(call(&mut fs, "copy", &[s("/s"), s("/t")]), nothing());
        let listed = call(&mut fs, "list_dir", &[s("/t")]);
        assert_eq!(listed, good(strs(&["a", "d", "l"])));
        assert_eq!(call(&mut fs, "read_file", &[s("/t/d/b")]), good(s("B")));
        assert_eq!(
            stat(&mut fs, "/t/l").get("is_link"),
            Some(&Value::Bool(true))
        );
        for (from, to, message, path) in [
            ("/nope", "/x", "no such file", "/nope"),
            ("/f", "/nope/x", "no such directory", "/nope/x"),
            ("/f", "/f", "from and to are the same file", "/f"),
            ("/s/l", "/s/a", "from and to are the same file", "/s/a"),
            ("/f", "/s", "is a directory", "/s"),
            ("/s", "/t", "already exists", "/t"),
            (
                "/s",
                "/s/inside",
                "cannot copy a directory into itself",
                "/s/inside",
            ),
            (
                "/s",
                "/s/d/deeper",
                "cannot copy a directory into itself",
                "/s/d/deeper",
            ),
            ("/s", "/nope/x", "no such directory", "/nope/x"),
            ("/f/x", "/y", "Not a directory (os error 20)", "/f/x"),
        ] {
            let got = call(&mut fs, "copy", &[s(from), s(to)]);
            assert_eq!(got, bad(message, path), "{from} {to}");
        }
    }

    #[test]
    fn move_renames_and_replaces_a_file_but_never_a_directory() {
        let mut fs = seeded(&[("/s/a", "A"), ("/s/d/b", "B"), ("/f", "F"), ("/g", "G")]);
        assert_eq!(call(&mut fs, "move", &[s("/f"), s("/g")]), nothing());
        assert_eq!(call(&mut fs, "read_file", &[s("/g")]), good(s("F")));
        assert_eq!(call(&mut fs, "exists", &[s("/f")]), Value::Bool(false));
        assert_eq!(call(&mut fs, "move", &[s("/s"), s("/t")]), nothing());
        assert_eq!(call(&mut fs, "read_file", &[s("/t/d/b")]), good(s("B")));
        assert_eq!(call(&mut fs, "exists", &[s("/s")]), Value::Bool(false));
        assert_eq!(call(&mut fs, "move", &[s("/g"), s("/g")]), nothing());
        for (from, to, message, path) in [
            ("/nope", "/x", "no such file", "/nope"),
            ("/g", "/nope/x", "no such directory", "/nope/x"),
            ("/g", "/t", "is a directory", "/t"),
            ("/t", "/g", "already exists", "/g"),
            (
                "/t",
                "/t/d/in",
                "cannot move a directory into itself",
                "/t/d/in",
            ),
            ("/t", "/nope/x", "no such directory", "/nope/x"),
        ] {
            let got = call(&mut fs, "move", &[s(from), s(to)]);
            assert_eq!(got, bad(message, path), "{from} {to}");
        }
    }

    #[test]
    fn move_carries_a_link_as_the_link() {
        let mut fs = seeded(&[("/f", "F")]);
        assert_eq!(call(&mut fs, "symlink", &[s("f"), s("/l")]), nothing());
        assert_eq!(call(&mut fs, "make_dir", &[s("/d")]), nothing());
        assert_eq!(call(&mut fs, "symlink", &[s("/d"), s("/dl")]), nothing());
        // A link to a directory is a link, and a link is replaced, not entered.
        assert_eq!(call(&mut fs, "move", &[s("/l"), s("/dl")]), nothing());
        assert_eq!(
            stat(&mut fs, "/dl").get("is_link"),
            Some(&Value::Bool(true))
        );
        assert_eq!(call(&mut fs, "list_dir", &[s("/d")]), good(strs(&[])));
        let read = call(&mut fs, "read_file", &[s("/dl")]);
        assert_eq!(read, good(s("F")));
    }

    #[test]
    fn glob_matches_what_the_engine_matches() {
        let mut fs = seeded(&[
            ("/work/docs/a.md", "x"),
            ("/work/docs/rapport — 1.md", "x"),
            ("/work/docs/日本/b.md", "x"),
            ("/work/docs/日本/深い/c.md", "x"),
            ("/work/docs/.hidden.md", "x"),
            ("/work/.git/HEAD.md", "x"),
            ("/work/top.md", "x"),
            ("/elsewhere/far.md", "x"),
        ]);
        let linked = call(&mut fs, "symlink", &[s("/elsewhere"), s("/work/docs/far")]);
        assert_eq!(linked, nothing());
        let rows: [(&str, &[&str]); 14] = [
            (
                "/work/docs/*.md",
                &["/work/docs/a.md", "/work/docs/rapport — 1.md"],
            ),
            (
                "/work/**/*.md",
                &[
                    "/work/docs/a.md",
                    "/work/docs/rapport — 1.md",
                    "/work/docs/日本/b.md",
                    "/work/docs/日本/深い/c.md",
                    "/work/top.md",
                ],
            ),
            (
                "/work/docs/**",
                &[
                    "/work/docs/a.md",
                    "/work/docs/far",
                    "/work/docs/rapport — 1.md",
                    "/work/docs/日本",
                    "/work/docs/日本/b.md",
                    "/work/docs/日本/深い",
                    "/work/docs/日本/深い/c.md",
                ],
            ),
            ("/work/docs/日本/?.md", &["/work/docs/日本/b.md"]),
            ("/work/docs/far/*.md", &["/work/docs/far/far.md"]),
            ("/work/.git/*", &["/work/.git/HEAD.md"]),
            ("/work/docs/gone/*.md", &[]),
            ("/work/top.md/*", &[]),
            ("/", &["/"]),
            ("/*", &["/elsewhere", "/home", "/work"]),
            ("/work/top.md", &["/work/top.md"]),
            ("/work/./docs/../top.md", &["/work/./docs/../top.md"]),
            ("**/b.md", &["work/docs/日本/b.md"]),
            ("work/*.md", &["work/top.md"]),
        ];
        for (pattern, want) in rows {
            let got = call(&mut fs, "glob", &[s(pattern)]);
            assert_eq!(got, good(strs(want)), "{pattern}");
        }
        assert_eq!(
            call(&mut fs, "glob", &[s("")]),
            bad("the pattern is empty", "")
        );
        let globstar = "** must be a whole name between separators, as in \"docs/**/*.md\"";
        assert_eq!(call(&mut fs, "glob", &[s("a**")]), bad(globstar, "a**"));
    }

    #[test]
    fn arguments_bind_by_name_or_position_and_flags_default_to_false() {
        let mut fs = FakeFs::default();
        let made = fs.call(
            "make_dir",
            vec![(Some("parents"), Value::Bool(true)), (None, s("a/b"))],
            None,
        );
        assert!(made.is_ok());
        assert!(fs.is_dir("a/b"));
        let read = fs.call("read_file", vec![(Some("path"), s("nope"))], None);
        assert_eq!(read.ok(), Some(bad("no such file", "nope")));
        for refused in [
            fs.call("read_file", vec![], None),
            fs.call("read_file", vec![(None, Value::Int(1))], None),
            fs.call("read_file", vec![(Some("file"), s("a"))], None),
            fs.call("read_file", vec![(None, s("a")), (None, s("b"))], None),
            fs.call("make_dir", vec![(None, s("a")), (None, s("true"))], None),
            fs.call("nope", vec![], None),
        ] {
            assert!(matches!(refused, Err(Refused::Stuck)), "{refused:?}");
        }
    }

    #[test]
    fn a_file_grown_past_a_value_by_append_is_too_large() {
        let mut fs = FakeFs::default();
        let big = "x".repeat(MAX_TEXT);
        assert_eq!(call(&mut fs, "write_file", &[s("f"), s(&big)]), nothing());
        let grown = fs.call("append_file", vec![(None, s("f")), (None, s("y"))], None);
        assert!(
            matches!(grown, Err(Refused::TooLarge(Over::Text))),
            "{grown:?}"
        );
    }

    #[test]
    fn a_tree_grown_past_what_a_load_reads_is_too_large() {
        let mut fs = FakeFs::default();
        let big = "x".repeat(MAX_TEXT);
        let mut refused = None;
        for n in 0..=4 {
            let passed = vec![(None, s(&format!("f{n}"))), (None, s(&big))];
            refused = fs.call("write_file", passed, None).err();
        }
        assert!(
            matches!(refused, Some(Refused::TooLarge(Over::Text))),
            "{refused:?}"
        );
    }
}
