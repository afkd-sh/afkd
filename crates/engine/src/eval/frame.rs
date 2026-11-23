//! A proc's or slot's frame: its locals, scope by scope, and where in its file it is
//! running, which every fault it raises names (§5.6, §7.1-§7.3).

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use afkd_lang::ast::{AssignOp, BinaryOp};

use super::value::{binary, Val};
use super::Fault;

/// The fault of reading slot parameter `name`, which the run did not pass: a trigger
/// that stamped no payload its kind names (reference §10.3).
pub(crate) fn not_passed(name: &str) -> String {
    format!("slot parameter {name} is not passed to this run")
}

/// One step from a local into the collection it holds, its index or key already
/// evaluated. The evaluator's own, not the IR's: it is what a target's `Field` and
/// `Index` chain comes to once run.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PathStep {
    /// `.name`, a literal map key.
    Field(String),
    /// `[key]` with a string, a computed map key.
    Key(String),
    /// `[i]`, a list index.
    Index(i64),
}

/// The locals of one proc call or slot run. `Clone` copies every local, as a
/// `parallel` branch starts from a copy of its statement's (§7.7).
#[derive(Clone)]
pub(crate) struct Frame {
    /// The file the code is written in.
    pub(crate) file: PathBuf,
    /// The line of the statement running.
    pub(crate) line: usize,
    /// The scopes, innermost last.
    scopes: Vec<BTreeMap<String, Val>>,
    /// The slot parameters the run did not pass (reference §10.3): a slot names them,
    /// and reading one fails the run.
    unpassed: Vec<String>,
}

impl Frame {
    /// A frame for code in `file`, starting at `line`, with one empty scope.
    pub(crate) fn new(file: PathBuf, line: usize) -> Self {
        Self {
            file,
            line,
            scopes: vec![BTreeMap::new()],
            unpassed: Vec::new(),
        }
    }

    /// A frame for a slot's code, which names the parameters `params`, `None` for `_`,
    /// each bound to the argument `args` holds at its position. One named past the end
    /// of `args` is not passed, and reading it fails the run.
    pub(crate) fn slot(
        file: PathBuf,
        line: usize,
        params: &[Option<String>],
        args: Vec<Val>,
    ) -> Self {
        let mut frame = Self::new(file, line);
        let mut args = args.into_iter();
        for param in params {
            match (param, args.next()) {
                (Some(name), Some(arg)) => frame.declare(name, arg),
                (Some(name), None) => frame.unpassed.push(name.clone()),
                (None, _) => {}
            }
        }
        frame
    }

    /// Whether `name` is a slot parameter the run did not pass.
    pub(crate) fn is_unpassed(&self, name: &str) -> bool {
        self.unpassed.iter().any(|param| param == name)
    }

    /// A fault at the statement running: `<file>:<line>: <message>`.
    pub(crate) fn fault(&self, message: impl fmt::Display) -> Fault {
        located(&self.file, self.line, message)
    }

    /// Opens a block's scope.
    pub(crate) fn push(&mut self) {
        self.scopes.push(BTreeMap::new());
    }

    /// Closes the innermost scope, dropping its locals.
    pub(crate) fn pop(&mut self) {
        self.scopes.pop();
    }

    /// Declares `name` in the innermost scope.
    pub(crate) fn declare(&mut self, name: &str, value: Val) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_owned(), value);
        }
    }

    /// The local `name`, innermost first.
    pub(crate) fn get(&self, name: &str) -> Option<&Val> {
        self.scopes.iter().rev().find_map(|scope| scope.get(name))
    }

    /// Applies `op value` to the place `root` then `path` (§7.3): `=` replaces, and
    /// sets a missing map key; `+=` adds an int, float or duration, or appends a list
    /// or a string; `-=` subtracts.
    pub(crate) fn assign(
        &mut self,
        root: &str,
        path: &[PathStep],
        op: AssignOp,
        value: Val,
    ) -> Result<(), Fault> {
        let (file, line) = (self.file.clone(), self.line);
        let slot = self.place(root, path, op == AssignOp::Set)?;
        let result = match (op, slot, value) {
            (AssignOp::Set, slot, value) => {
                *slot = value;
                Ok(())
            }
            (AssignOp::Add, Val::List(items), Val::List(more)) => {
                items.extend(more);
                Ok(())
            }
            (op, slot, value) => {
                let op = match op {
                    AssignOp::Sub => BinaryOp::Sub,
                    _ => BinaryOp::Add,
                };
                binary(op, slot, &value).map(|sum| *slot = sum)
            }
        };
        result.map_err(|message| located(&file, line, message))
    }

    /// A copy of the value at `root` then `path`, which a call's `mut` argument passes in
    /// (§6.6): a missing key and an index out of range fault as a write to them does.
    pub(crate) fn read(&mut self, root: &str, path: &[PathStep]) -> Result<Val, Fault> {
        self.place(root, path, false).map(|slot| slot.clone())
    }

    /// The value at `root` then `path` as it stands, as [`assign`](Self::assign) left it;
    /// `None` where nothing is.
    pub(crate) fn stored(&self, root: &str, path: &[PathStep]) -> Option<&Val> {
        let mut value = self.get(root)?;
        for step in path {
            value = match (step, value) {
                (PathStep::Field(key) | PathStep::Key(key), Val::Map(entries)) => {
                    entries.get(key)?
                }
                (PathStep::Index(at), Val::List(items)) => items.get(usize::try_from(*at).ok()?)?,
                _ => return None,
            };
        }
        Some(value)
    }

    /// Removes `key` from the map at `root` then `path`; a missing key is a no-op
    /// (§6.7).
    pub(crate) fn delete_key(
        &mut self,
        root: &str,
        path: &[PathStep],
        key: &str,
    ) -> Result<(), Fault> {
        let (file, line) = (self.file.clone(), self.line);
        match self.place(root, path, false)? {
            Val::Map(entries) => {
                entries.remove(key);
                Ok(())
            }
            other => Err(located(
                &file,
                line,
                format!("delete_key takes a map, not {}", other.describe()),
            )),
        }
    }

    /// The value at `root` then `path`, to be written. With `insert`, a missing map
    /// key at the last step is added, for `=` to fill.
    fn place(&mut self, root: &str, path: &[PathStep], insert: bool) -> Result<&mut Val, Fault> {
        let Self {
            file,
            line,
            scopes,
            unpassed,
        } = self;
        let fault = |message: String| located(file, *line, message);
        let mut slot = scopes
            .iter_mut()
            .rev()
            .find_map(|scope| scope.get_mut(root))
            .ok_or_else(|| {
                fault(if unpassed.iter().any(|param| param == root) {
                    not_passed(root)
                } else {
                    format!("unknown local {root}")
                })
            })?;
        for (i, step) in path.iter().enumerate() {
            let last = i + 1 == path.len();
            slot = match (step, slot) {
                (PathStep::Field(key) | PathStep::Key(key), Val::Map(entries)) => {
                    if insert && last {
                        entries.entry(key.clone()).or_insert(Val::Unit)
                    } else {
                        entries
                            .get_mut(key)
                            .ok_or_else(|| fault(missing_key(key)))?
                    }
                }
                (PathStep::Index(at), Val::List(items)) => {
                    let len = items.len();
                    usize::try_from(*at)
                        .ok()
                        .and_then(|i| items.get_mut(i))
                        .ok_or_else(|| fault(out_of_range(*at, len)))?
                }
                (step, other) => {
                    let by = match step {
                        PathStep::Field(_) => "a field",
                        PathStep::Key(_) => "a key",
                        PathStep::Index(_) => "an index",
                    };
                    return Err(fault(format!(
                        "{} cannot be indexed by {by}",
                        other.describe()
                    )));
                }
            };
        }
        Ok(slot)
    }
}

/// `<file>:<line>: <message>`, the shape every evaluator fault takes.
pub(crate) fn located(file: &std::path::Path, line: usize, message: impl fmt::Display) -> Fault {
    Fault {
        reason: format!("{}:{line}: {message}", file.display()),
        traced: false,
        ends_quietly: false,
        unwinds: None,
    }
}

/// A list index out of range, worded as the constant evaluator words it.
pub(crate) fn out_of_range(at: i64, len: usize) -> String {
    let noun = if len == 1 { "item" } else { "items" };
    format!("index {at} is out of range for a list of {len} {noun}")
}

/// A missing map key read without `??`, the key in the language's string form.
pub(crate) fn missing_key(key: &str) -> String {
    format!("no key {}", afkd_lang::Value::Str(key.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame_with(name: &str, value: Val) -> Frame {
        let mut frame = Frame::new(PathBuf::from("daemon.afk"), 4);
        frame.declare(name, value);
        frame
    }

    /// A read gives a copy of what is at the place, and faults where a write cannot land: a key
    /// the map lacks, even the last one, and an index out of range.
    #[test]
    fn a_read_copies_the_place_and_faults_where_nothing_is() {
        let mut frame = frame_with(
            "m",
            Val::Map(BTreeMap::from([(
                "日本 ✓".into(),
                Val::List(vec![Val::Int(1), Val::Int(2)]),
            )])),
        );
        let list = vec![PathStep::Key("日本 ✓".into())];
        assert_eq!(
            frame.read("m", &list).unwrap(),
            Val::List(vec![Val::Int(1), Val::Int(2)])
        );
        let item = [list.clone(), vec![PathStep::Index(1)]].concat();
        assert_eq!(frame.read("m", &item).unwrap(), Val::Int(2));
        let rows: [(&str, Vec<PathStep>, &str); 4] = [
            (
                "m",
                vec![PathStep::Key("gone".into())],
                "daemon.afk:4: no key \"gone\"",
            ),
            (
                "m",
                [list.clone(), vec![PathStep::Index(2)]].concat(),
                "daemon.afk:4: index 2 is out of range for a list of 2 items",
            ),
            (
                "m",
                [list, vec![PathStep::Index(-1)]].concat(),
                "daemon.afk:4: index -1 is out of range for a list of 2 items",
            ),
            ("nope", Vec::new(), "daemon.afk:4: unknown local nope"),
        ];
        for (root, path, expected) in rows {
            let got = frame.read(root, &path).map_err(|fault| fault.reason);
            assert_eq!(got, Err(expected.to_owned()), "{path:?}");
        }
    }

    /// A `Set` inserts a missing last key, but a missing middle key, a negative or
    /// past-the-end index, and an `Add` to a missing key each fault, located.
    #[test]
    fn a_path_write_faults_where_it_cannot_land() {
        type Row = (Val, Vec<PathStep>, AssignOp, Result<Val, &'static str>);
        let map = || Val::Map(BTreeMap::new());
        let rows: Vec<Row> = vec![
            (
                map(),
                vec![PathStep::Key("web-ui — 画面".into())],
                AssignOp::Set,
                Ok(Val::Map(BTreeMap::from([(
                    "web-ui — 画面".into(),
                    Val::Int(1),
                )]))),
            ),
            (
                map(),
                vec![PathStep::Field("a".into()), PathStep::Field("b".into())],
                AssignOp::Set,
                Err("daemon.afk:4: no key \"a\""),
            ),
            (
                map(),
                vec![PathStep::Field("n".into())],
                AssignOp::Add,
                Err("daemon.afk:4: no key \"n\""),
            ),
            (
                Val::List(vec![Val::Int(1)]),
                vec![PathStep::Index(-1)],
                AssignOp::Set,
                Err("daemon.afk:4: index -1 is out of range for a list of 1 item"),
            ),
            (
                Val::List(vec![Val::Int(1)]),
                vec![PathStep::Index(1)],
                AssignOp::Set,
                Err("daemon.afk:4: index 1 is out of range for a list of 1 item"),
            ),
        ];
        for (value, path, op, expected) in rows {
            let mut frame = frame_with("v", value);
            let got = frame
                .assign("v", &path, op, Val::Int(1))
                .map(|()| frame.get("v").cloned().unwrap())
                .map_err(|fault| fault.reason);
            assert_eq!(got, expected.map_err(str::to_owned), "{path:?}");
        }
    }
}
