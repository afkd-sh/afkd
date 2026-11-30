//! A proc's or slot's frame: its locals, scope by scope, and where in its file it is
//! running, which every fault it raises names (§5.6, §7.1-§7.3).

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::value::Val;
use super::Fault;

/// The fault of reading slot parameter `name`, which the run did not pass: a trigger
/// that stamped no payload its kind names (reference §10.3).
pub(crate) fn not_passed(name: &str) -> String {
    format!("slot parameter {name} is not passed to this run")
}

/// One step from a local into the collection it holds, its index or key already
/// evaluated. The evaluator's own, not the IR's: it is what a target's `Field` and
/// `Index` chain comes to once run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Serialize, Deserialize)]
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

impl fmt::Debug for Frame {
    /// Prints where the frame runs and how many scopes it holds, never the locals, which may
    /// hold a secret.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("file", &self.file)
            .field("line", &self.line)
            .field("scopes", &self.scopes.len())
            .field("unpassed", &self.unpassed)
            .finish_non_exhaustive()
    }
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

    /// Sets the place `root` then `path` to `value` (§4.4), adding a missing map key.
    pub(crate) fn assign(
        &mut self,
        root: &str,
        path: &[PathStep],
        value: Val,
    ) -> Result<(), Fault> {
        *self.place(root, path, true)? = value;
        Ok(())
    }

    /// Adds `item` at the end of the list at `root` then `path` (§14.24): a missing key and
    /// an index out of range fault as a read of them does, and so does a place that holds
    /// no list.
    pub(crate) fn push_item(
        &mut self,
        root: &str,
        path: &[PathStep],
        item: Val,
    ) -> Result<(), Fault> {
        let (file, line) = (self.file.clone(), self.line);
        match self.place(root, path, false)? {
            Val::List(items) => {
                items.push(item);
                Ok(())
            }
            other => Err(located(
                &file,
                line,
                format!("list.push takes a list, not {}", other.describe()),
            )),
        }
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
                format!("map.delete takes a map, not {}", other.describe()),
            )),
        }
    }

    /// The value at `root` then `path`, to be written. With `insert`, a missing map
    /// key at the last step is added, for [`assign`](Self::assign) to fill.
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
        stopped_waiting: false,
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

    /// A frame with nested scopes, an unpassed slot parameter and unicode in its file, its
    /// locals and its path steps comes back from its JSON as the same frame. `Frame` has no
    /// `PartialEq`, so the two are compared as `serde_json` values, and as what they read.
    #[test]
    fn a_frame_round_trips_through_serde_json() {
        let mut frame = Frame::slot(
            PathBuf::from("デーモン/daemon.afk"),
            9,
            &[Some("título".to_owned()), Some("mía".to_owned())],
            vec![Val::Str("Größe ✓".into())],
        );
        frame.push();
        frame.declare(
            "résumé",
            Val::Map(BTreeMap::from([(
                "日本 ✓".into(),
                Val::List(vec![Val::Int(1), Val::Str("ünï".into())]),
            )])),
        );
        frame.push();
        frame.declare("n", Val::Int(-3));
        let text = serde_json::to_string(&frame).unwrap();
        let back: Frame = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&frame).unwrap()
        );
        assert_eq!(back.file, frame.file);
        assert_eq!(back.line, 9);
        assert!(back.is_unpassed("mía"));
        assert!(!back.is_unpassed("título"));
        assert_eq!(back.get("título"), Some(&Val::Str("Größe ✓".into())));
        assert_eq!(back.get("n"), Some(&Val::Int(-3)));
        let steps = vec![
            PathStep::Field("日本".into()),
            PathStep::Key("clé".into()),
            PathStep::Index(-1),
        ];
        let text = serde_json::to_string(&steps).unwrap();
        assert_eq!(serde_json::from_str::<Vec<PathStep>>(&text).unwrap(), steps);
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

    /// An assignment inserts a missing last key, but a missing middle key and a negative or
    /// past-the-end index each fault, located.
    #[test]
    fn a_path_write_faults_where_it_cannot_land() {
        type Row = (Val, Vec<PathStep>, Result<Val, &'static str>);
        let map = || Val::Map(BTreeMap::new());
        let rows: Vec<Row> = vec![
            (
                map(),
                vec![PathStep::Key("web-ui — 画面".into())],
                Ok(Val::Map(BTreeMap::from([(
                    "web-ui — 画面".into(),
                    Val::Int(1),
                )]))),
            ),
            (
                map(),
                vec![PathStep::Field("a".into()), PathStep::Field("b".into())],
                Err("daemon.afk:4: no key \"a\""),
            ),
            (
                Val::List(vec![Val::Int(1)]),
                vec![PathStep::Index(-1)],
                Err("daemon.afk:4: index -1 is out of range for a list of 1 item"),
            ),
            (
                Val::List(vec![Val::Int(1)]),
                vec![PathStep::Index(1)],
                Err("daemon.afk:4: index 1 is out of range for a list of 1 item"),
            ),
        ];
        for (value, path, expected) in rows {
            let mut frame = frame_with("v", value);
            let got = frame
                .assign("v", &path, Val::Int(1))
                .map(|()| frame.get("v").cloned().unwrap())
                .map_err(|fault| fault.reason);
            assert_eq!(got, expected.map_err(str::to_owned), "{path:?}");
        }
    }

    /// A push adds to the end of a list, but faults, located, at a missing key, an index
    /// out of range and a place that holds no list: it never inserts the key.
    #[test]
    fn a_push_faults_where_there_is_no_list() {
        let mut frame = frame_with(
            "m",
            Val::Map(BTreeMap::from([(
                "日本".into(),
                Val::List(vec![Val::Int(1)]),
            )])),
        );
        let list = [PathStep::Key("日本".into())];
        frame.push_item("m", &list, Val::Int(2)).unwrap();
        assert_eq!(
            frame.read("m", &list).unwrap(),
            Val::List(vec![Val::Int(1), Val::Int(2)])
        );
        let rows: [(Vec<PathStep>, &str); 3] = [
            (
                vec![PathStep::Field("n".into())],
                "daemon.afk:4: no key \"n\"",
            ),
            (
                [list.to_vec(), vec![PathStep::Index(2)]].concat(),
                "daemon.afk:4: index 2 is out of range for a list of 2 items",
            ),
            (
                [list.to_vec(), vec![PathStep::Index(0)]].concat(),
                "daemon.afk:4: list.push takes a list, not an int",
            ),
        ];
        for (path, expected) in rows {
            let got = frame
                .push_item("m", &path, Val::Int(3))
                .map_err(|fault| fault.reason);
            assert_eq!(got, Err(expected.to_owned()), "{path:?}");
        }
        assert_eq!(frame.stored("m", &[PathStep::Field("n".into())]), None);
    }
}
