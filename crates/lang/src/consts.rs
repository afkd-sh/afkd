//! Load-time values (lang-v2 §4.1, §4.4, §5.7, §6, §19.2): the constant evaluator and
//! template expansion, which [`resolve`](crate::resolve()) drives.
//!
//! A constant evaluates to a [`Value`], known whole at load: run data reaches only
//! code, as a slot's parameters (§14.7, §19.2). Expansion of a top-level `for` computes its keys, and the
//! values of the templated constants it declares, lazily and memoized together with
//! the constants, so a template may iterate a constant that reads another template's
//! expansion, and a cycle through either is one error naming the chain.
//!
//! Decisions the spec leaves to the evaluator:
//! - **Type errors are the checker's.** An operand of the wrong type (`"a" + 1`) makes
//!   the constant fail without a message here, so one mistake is not reported twice.
//!   Failures of the value itself are reported: overflow, division by zero, a missing
//!   literal key of a constant map (`SITES.shop`, `SITES["shop"]`), a list index out of
//!   range, an unset `env.NAME` that is not the left side of `??`.
//! - **Every other missing value is `nil`** (§5.7): a key read through a computed key or
//!   off a value that is not a constant (`SITES[name]`, `(SITES).shop`), and an unset
//!   `env[name]`. The checker types those reads `T?`.
//! - **No cascades.** A failed constant has no value, and whatever reads it fails
//!   silently.
//! - **`run` and `self` are not load-time names.** An unbound `run` is an unknown name
//!   whose hint says a constant is read before any run, and `self` is valid only in a
//!   service's own slots (§12.6).
//! - **Both operands of `&&` and `||` are evaluated.** A constant has no effects, so
//!   short-circuiting would only hide a wrong name on the right.
//! - **A template key** is a string, or an int written in decimal; keys differing only
//!   in case collide, since identities must stay distinct on case-insensitive
//!   filesystems (§3.6). Maps iterate in byte-wise key order (§7.5).
//! - **A struct literal's fields are the checker's.** One with a field missing, unknown
//!   or set twice has no value, silently, so its error is reported once, by the checker.
//! - **An enum value is its member's name** (§5.2): `.staging` and `Target.staging` are
//!   the string `staging`. Whether the member belongs to its enum is the checker's, so a
//!   missing one has no value, silently.
//! - **A local constant** (§4.5) is evaluated in its own block's scope, whichever
//!   constant forces it, once per expansion of the declaration whose code holds it, with
//!   that expansion's bindings; a top-level constant never sees a local definition. An
//!   unknown name in one is the code walk's to report, which says what it cannot read.
//! - **Expansion is bounded.** A top-level `for` iterates at most [`MAX_ITEMS`] items,
//!   its nested `for`s' included, counted before a range is built; past that it is an
//!   error and expands nothing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::{ControlFlow, Range};

use crate::ast::{
    self, BinaryOp, DeclValue, Expr, ExprKind, FieldInit, ForHead, ForIter, Item, Member, QName,
    StrLit, StrPart, TemplateFor, UnaryOp,
};
use crate::collection;
use crate::diag::{Diagnostic, Span};
use crate::float::Float;
use crate::lexer::is_identifier;
use crate::package::FileId;
use crate::resolve::{
    bind_spans, flatten, identity, member_key, member_span, self_outside, type_not_value,
    unknown_run, Declared, Resolver, Target, Top, TopFor, TopKind, TypeUse,
};
use crate::suggest::nearest;

/// A value known at load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// An `int`.
    Int(i64),
    /// A `float`.
    Float(Float),
    /// A `bool`.
    Bool(bool),
    /// A `string`.
    Str(String),
    /// A `duration`, in milliseconds.
    Duration(i64),
    /// A `list`.
    List(Vec<Value>),
    /// A `map`, in byte-wise key order.
    Map(BTreeMap<String, Value>),
    /// A struct (§5.8): every field of its type, in byte-wise name order.
    Struct {
        /// The struct type's qualified identity (§3.6): `Repo`, `shared.Repo`.
        name: String,
        /// The fields.
        fields: BTreeMap<String, Value>,
    },
    /// `nil`: a `T?` that holds nothing (§5.7).
    Nil,
}

impl Value {
    /// The text `#{…}` inserts for this value (§2.6): a string as is, an int in
    /// decimal, a float as its shortest round-trip decimal with a `.`, a bool as `true` or `false`, a duration in at most its two largest units.
    /// `None` for a value that does not interpolate.
    pub fn interp_text(&self) -> Option<String> {
        match self {
            Value::Str(text) => Some(text.clone()),
            Value::Int(value) => Some(value.to_string()),
            Value::Float(value) => Some(value.to_string()),
            Value::Bool(value) => Some(value.to_string()),
            Value::Duration(ms) => Some(interp_duration(*ms)),
            Value::List(_) | Value::Map(_) | Value::Struct { .. } | Value::Nil => None,
        }
    }

    /// How a note names the value's kind.
    fn describe(&self) -> &'static str {
        match self {
            Value::Int(_) => "an int",
            Value::Float(_) => "a float",
            Value::Bool(_) => "a bool",
            Value::Str(_) => "a string",
            Value::Duration(_) => "a duration",
            Value::List(_) => "a list",
            Value::Map(_) => "a map",
            Value::Struct { .. } => "a struct",
            Value::Nil => "nil",
        }
    }
}

/// `ms` as its source form, the largest of `h`, `m`, `s` and `ms` that divides it:
/// `90m`, `1500ms`, `0s`, `-5m`.
fn duration_text(ms: i64) -> String {
    if ms == 0 {
        return "0s".into();
    }
    let (per, unit) = [(3_600_000, "h"), (60_000, "m"), (1_000, "s")]
        .into_iter()
        .find(|(per, _)| ms % per == 0)
        .unwrap_or((1, "ms"));
    format!("{}{unit}", ms / per)
}

/// `ms` as `#{…}` writes it: at most its two largest units, the second left out when
/// it is zero, rounded half up to the smaller one: `1d14h`, `1m30s`, `30s`, `150ms`.
/// Days and hours from a day up, hours and minutes from an hour, minutes and seconds
/// from a minute, whole seconds from a second, whole milliseconds below that. A value
/// that rounds up to the next band's floor is written by that band: `59.5s` is `1m`.
fn interp_duration(ms: i64) -> String {
    const SEC: u64 = 1_000;
    const MIN: u64 = 60 * SEC;
    const HOUR: u64 = 60 * MIN;
    const UNITS: [(u64, &str); 4] = [(24 * HOUR, "d"), (HOUR, "h"), (MIN, "m"), (SEC, "s")];
    let sign = if ms < 0 { "-" } else { "" };
    let size = ms.unsigned_abs();
    if size < SEC {
        return format!("{sign}{size}ms");
    }
    // The band of a size of at least a second: the index of its larger unit.
    let band = |size: u64| UNITS.iter().position(|&(per, _)| size >= per).unwrap_or(3);
    // `size` is at most 2^63 and half a step at most 30m, so the sum fits a u64.
    let step = UNITS.get(band(size) + 1).map_or(SEC, |&(per, _)| per);
    let rounded = (size + step / 2) / step * step;
    // A carry lands exactly on the next band's floor, so `rounded` needs no second
    // rounding in its own band.
    let large = band(rounded);
    let (per, unit) = UNITS[large];
    match UNITS
        .get(large + 1)
        .map(|&(small, unit)| (rounded % per / small, unit))
    {
        Some((rest, small)) if rest > 0 => format!("{sign}{}{unit}{rest}{small}", rounded / per),
        _ => format!("{sign}{}{unit}", rounded / per),
    }
}

/// `text` as the inside of a `"…"` string: `"`, `\`, newline and tab escaped, `#{`
/// written `##{`.
fn escape(text: &str, out: &mut fmt::Formatter<'_>) -> fmt::Result {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.write_str("\\\"")?,
            '\\' => out.write_str("\\\\")?,
            '\n' => out.write_str("\\n")?,
            '\t' => out.write_str("\\t")?,
            '#' if chars.peek() == Some(&'{') => out.write_str("##")?,
            c => write!(out, "{c}")?,
        }
    }
    Ok(())
}

/// The v2 source form: `"a\"b"`, `0.92`, `90m`, `[ 1, 2 ]`, `{ blog: 1, "web-ui": 2 }`,
/// `Repo{ branch: "main", path: "/srv" }`.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(value) => write!(f, "{value}"),
            Value::Float(value) => write!(f, "{value}"),
            Value::Bool(value) => write!(f, "{value}"),
            Value::Str(text) => {
                f.write_str("\"")?;
                escape(text, f)?;
                f.write_str("\"")
            }
            Value::Duration(ms) => f.write_str(&duration_text(*ms)),
            Value::List(items) if items.is_empty() => f.write_str("[ ]"),
            Value::List(items) => {
                f.write_str("[ ")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{item}")?;
                }
                f.write_str(" ]")
            }
            Value::Map(entries) if entries.is_empty() => f.write_str("{ }"),
            Value::Map(entries) => entries_text(entries, f),
            Value::Struct { name, fields } => {
                f.write_str(name)?;
                entries_text(fields, f)
            }
            Value::Nil => f.write_str("nil"),
        }
    }
}

/// A non-empty map's or a struct's entries in braces: `{ blog: 1, "web-ui": 2 }`.
fn entries_text(entries: &BTreeMap<String, Value>, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("{ ")?;
    for (i, (key, value)) in entries.iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        if is_identifier(key) {
            f.write_str(key)?;
        } else {
            f.write_str("\"")?;
            escape(key, f)?;
            f.write_str("\"")?;
        }
        write!(f, ": {value}")?;
    }
    f.write_str(" }")
}

// --- The evaluator's state ----------------------------------------------------------

/// A loop variable of a template expansion.
#[derive(Debug, Clone)]
pub(crate) struct Bind<'p> {
    pub(crate) name: &'p str,
    pub(crate) span: Span,
    pub(crate) value: Value,
}

/// One expansion of an indexed declaration.
struct Expansion<'p> {
    pkg: &'p str,
    base: &'p str,
    key: String,
    file: FileId,
    decl: &'p ast::Decl,
    binds: Vec<Bind<'p>>,
}

/// The most items a top-level template `for` iterates, its nested `for`s' included,
/// so that `0..<9223372036854775807` is an error rather than an allocation.
pub(crate) const MAX_ITEMS: usize = 10_000;

/// A top-level `for` being expanded.
struct Expanding<'p> {
    out: Vec<Expansion<'p>>,
    /// An expansion failed, so a key missing may not be truly missing.
    failed: bool,
    /// How many more items the `for` may iterate, [`MAX_ITEMS`] at first.
    left: usize,
}

/// A top-level `for`, expanded: its expansions, and whether any failed.
struct Expanded {
    range: Range<usize>,
    failed: bool,
}

/// A templated name's expansions, merged across the `for`s that feed it.
struct Group {
    /// Each key's expansion, an index into [`Memo::expansions`].
    keys: BTreeMap<String, usize>,
    /// Every feeding `for` expanded without error, so a key missing is truly missing.
    complete: bool,
}

/// What a memoized evaluation is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Node<'p> {
    /// A plain constant, by package and name.
    Const(&'p str, &'p str),
    /// A top-level `for`, by index into [`Resolver::fors`].
    For(usize),
    /// A templated constant's value, by index into [`Memo::expansions`].
    Tpl(usize),
    /// A local constant (§4.5), by index into [`Resolver::locals`], for the expansion
    /// of its owner, an index into [`Memo::expansions`], when that is templated.
    Local(usize, Option<usize>),
}

/// The evaluator's memo, and the stack cycles are found on.
#[derive(Default)]
pub(crate) struct Memo<'p> {
    values: HashMap<Node<'p>, Option<Value>>,
    stack: Vec<Node<'p>>,
    /// Nodes on a cycle: they end with no value, whatever they computed.
    poisoned: HashSet<Node<'p>>,
    fors: HashMap<usize, Expanded>,
    expansions: Vec<Expansion<'p>>,
    groups: HashMap<(&'p str, &'p str), Group>,
}

impl<'p> Memo<'p> {
    /// The value of constant `name` of `pkg`, if it evaluated.
    pub(crate) fn const_value(&self, pkg: &'p str, name: &'p str) -> Option<Value> {
        self.values.get(&Node::Const(pkg, name)).cloned().flatten()
    }

    /// The values local constant `id` evaluated to, by the identity of its owner's
    /// expansion, `owner` for an owner that is not templated.
    pub(crate) fn local_values(&self, id: usize, owner: &str) -> BTreeMap<String, Value> {
        self.values
            .iter()
            .filter_map(|(node, value)| match *node {
                Node::Local(local, expansion) if local == id => {
                    let identity = match expansion {
                        Some(index) => self.expansion_identity(index),
                        None => owner.to_string(),
                    };
                    Some((identity, value.clone()?))
                }
                _ => None,
            })
            .collect()
    }

    /// The qualified identity of expansion `index`: `hooks.blog`.
    fn expansion_identity(&self, index: usize) -> String {
        let expansion = &self.expansions[index];
        identity(
            expansion.pkg,
            &format!("{}.{}", expansion.base, expansion.key),
        )
    }

    /// The expansions of templated name `base` of `pkg`, by key.
    pub(crate) fn expansions_of(
        &self,
        pkg: &'p str,
        base: &'p str,
    ) -> BTreeMap<String, Declared<'p>> {
        let Some(group) = self.groups.get(&(pkg, base)) else {
            return BTreeMap::new();
        };
        group
            .keys
            .iter()
            .map(|(key, &index)| {
                let expansion = &self.expansions[index];
                let declared = Declared {
                    identity: self.expansion_identity(index),
                    file: expansion.file,
                    decl: expansion.decl,
                    bindings: expansion
                        .binds
                        .iter()
                        .map(|b| (b.name.to_string(), b.value.clone()))
                        .collect(),
                    value: self.values.get(&Node::Tpl(index)).cloned().flatten(),
                };
                (key.clone(), declared)
            })
            .collect()
    }
}

/// What iterating a template `for`'s value gives.
enum Iterated<'p> {
    /// The bindings of each iteration.
    Rows(Vec<Vec<Bind<'p>>>),
    /// The value cannot be iterated at load, reported or the checker's.
    Failed,
    /// It has more items than the bound leaves, reported.
    TooMany,
}

/// An expansion looked up by key.
enum KeyLookup {
    /// The expansion, an index into [`Memo::expansions`].
    Found(usize),
    /// No such key; these are the keys there are.
    Missing(Vec<String>),
    /// Not known: an expansion failed, or is in progress on a cycle.
    Unknown,
}

/// What an evaluation is for, which decides how a value not known at load reads.
#[derive(Clone, Copy)]
enum Site<'b> {
    /// A constant.
    Const,
    /// A template `for`'s iterated value.
    Iter,
    /// The index of a templated name, `base[…]`.
    Key(&'b str),
}

/// Where an expression is evaluated: its file, the template bindings in scope, what
/// for, and whether it is a local constant's value.
#[derive(Clone, Copy)]
struct Cx<'b, 'p> {
    file: FileId,
    binds: &'b [Bind<'p>],
    site: Site<'b>,
    /// For a local constant (§4.5), its owner's expansion, when that is templated.
    local: Option<Option<usize>>,
}

const CONST_HINT: &str = "a constant holds literals, other constants, env.*, operators, \
     interpolation, lists, maps and struct literals";

// --- Forcing ------------------------------------------------------------------------

impl<'p> Resolver<'p, '_> {
    /// Evaluates every constant and expands every template `for`, in package, file and
    /// source order.
    pub(crate) fn evaluate_all(&mut self) {
        let program = self.program;
        for (pkg, package) in &program.packages {
            for file in &package.files {
                for item in &file.ast.items {
                    let Item::Decl(decl) = item else {
                        continue;
                    };
                    let name = decl.name.ident.name.as_str();
                    let registered = matches!(
                        self.tables[pkg.as_str()].get(name),
                        Some(Top { kind: TopKind::Decl(d), .. }) if std::ptr::eq(*d, decl)
                    );
                    if registered && matches!(decl.value, DeclValue::Const(_)) {
                        self.force_const(pkg, name);
                    }
                }
            }
        }
        for id in 0..self.fors.len() {
            self.force_for(id);
        }
        let mut groups: Vec<(&'p str, &'p str)> = self
            .tables
            .iter()
            .flat_map(|(&pkg, table)| {
                table
                    .iter()
                    .filter(|(_, top)| matches!(top.kind, TopKind::Group(_)))
                    .map(move |(&base, _)| (pkg, base))
            })
            .collect();
        groups.sort_unstable();
        for (pkg, base) in groups {
            self.merge(pkg, base);
            let Some(group) = self.memo.groups.get(&(pkg, base)) else {
                continue;
            };
            let indexes: Vec<usize> = group.keys.values().copied().collect();
            for index in indexes {
                self.force_tpl(index);
            }
        }
    }

    /// The value of plain constant `name` of `pkg`.
    fn force_const(&mut self, pkg: &'p str, name: &'p str) -> Option<Value> {
        let node = Node::Const(pkg, name);
        if let Some(value) = self.memo.values.get(&node) {
            return value.clone();
        }
        if self.cycle(node) {
            return None;
        }
        let top = &self.tables[pkg][name];
        let (TopKind::Decl(decl), file) = (&top.kind, top.file) else {
            return None;
        };
        let DeclValue::Const(expr) = &decl.value else {
            return None;
        };
        self.memo.stack.push(node);
        let cx = Cx {
            file,
            binds: &[],
            site: Site::Const,
            local: None,
        };
        let value = self.at_top(|this| this.eval(cx, expr));
        self.done(node, value)
    }

    /// The value of templated constant expansion `index`.
    fn force_tpl(&mut self, index: usize) -> Option<Value> {
        let node = Node::Tpl(index);
        if let Some(value) = self.memo.values.get(&node) {
            return value.clone();
        }
        if self.cycle(node) {
            return None;
        }
        let expansion = &self.memo.expansions[index];
        let DeclValue::Const(expr) = &expansion.decl.value else {
            return None;
        };
        let (file, binds) = (expansion.file, expansion.binds.clone());
        self.memo.stack.push(node);
        let cx = Cx {
            file,
            binds: &binds,
            site: Site::Const,
            local: None,
        };
        let value = self.at_top(|this| this.eval(cx, expr));
        self.done(node, value)
    }

    /// Runs `f` outside every block, where no local definition is in scope: a top-level
    /// constant or template, forced from a local constant, never sees one.
    fn at_top<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let scope = self.scope.take();
        let out = f(self);
        self.scope = scope;
        out
    }

    /// Evaluates local constant `id` (§4.5), once per expansion of its owner, or once
    /// when that is not templated. A templated owner with no expansion evaluates it never.
    pub(crate) fn evaluate_local(&mut self, id: usize) {
        let site = &self.locals[id];
        let (pkg, owner) = (site.pkg, site.owner);
        let expansions: Vec<Option<usize>> = match owner.filter(|o| o.name.index.is_some()) {
            None => vec![None],
            Some(owner) => {
                let base = owner.name.ident.name.as_str();
                self.merge(pkg, base);
                self.memo
                    .groups
                    .get(&(pkg, base))
                    .into_iter()
                    .flat_map(|group| group.keys.values())
                    .copied()
                    .filter(|&index| std::ptr::eq(self.memo.expansions[index].decl, owner))
                    .map(Some)
                    .collect()
            }
        };
        for expansion in expansions {
            self.force_local(id, expansion);
        }
    }

    /// The value of local constant `id` for `expansion` of its owner, evaluated in its
    /// own block's scope with that expansion's bindings.
    fn force_local(&mut self, id: usize, expansion: Option<usize>) -> Option<Value> {
        let node = Node::Local(id, expansion);
        if let Some(value) = self.memo.values.get(&node) {
            return value.clone();
        }
        if self.cycle(node) {
            return None;
        }
        let site = &self.locals[id];
        let DeclValue::Const(expr) = &site.decl.value else {
            return None;
        };
        let (file, scope) = (site.file, site.scope);
        let binds =
            expansion.map_or_else(Vec::new, |index| self.memo.expansions[index].binds.clone());
        self.memo.stack.push(node);
        let cx = Cx {
            file,
            binds: &binds,
            site: Site::Const,
            local: Some(expansion),
        };
        let outer = self.scope.replace(scope);
        let value = self.eval(cx, expr);
        self.scope = outer;
        self.done(node, value)
    }

    /// Ends `node`'s evaluation with `value`, or with none when it is on a cycle.
    fn done(&mut self, node: Node<'p>, value: Option<Value>) -> Option<Value> {
        self.memo.stack.pop();
        let value = value.filter(|_| !self.memo.poisoned.contains(&node));
        self.memo.values.insert(node, value.clone());
        value
    }

    /// Whether `node` is being evaluated already: a cycle, reported once at `node` and
    /// ended with no value for every node on it.
    fn cycle(&mut self, node: Node<'p>) -> bool {
        let Some(start) = self.memo.stack.iter().position(|n| *n == node) else {
            return false;
        };
        let chain: Vec<Node<'p>> = self.memo.stack[start..].to_vec();
        let names: Vec<String> = chain
            .iter()
            .chain([&node])
            .map(|n| self.node_name(*n))
            .collect();
        self.memo.poisoned.extend(chain);
        let (file, span) = self.node_site(node);
        self.push(
            file,
            Diagnostic::error(span, format!("constant cycle: {}", names.join(" -> ")))
                .hint("a constant cannot depend on itself"),
        );
        true
    }

    /// How a cycle's chain names `node`: an identity, or a `for` with its location.
    fn node_name(&self, node: Node<'p>) -> String {
        match node {
            Node::Const(pkg, name) => identity(pkg, name),
            Node::For(id) => {
                let TopFor { file, tfor, .. } = self.fors[id];
                let binds: Vec<&str> = tfor.head.binds.iter().map(|b| b.name.as_str()).collect();
                format!("for {} {}", binds.join(", "), self.at(file, tfor.head.span))
            }
            Node::Tpl(index) => self.memo.expansion_identity(index),
            Node::Local(id, _) => self.locals[id].decl.name.ident.name.clone(),
        }
    }

    /// Where `node` is declared: its name, or a `for`'s head.
    fn node_site(&self, node: Node<'p>) -> (FileId, Span) {
        match node {
            Node::Const(pkg, name) => {
                let top = &self.tables[pkg][name];
                (top.file, top.span)
            }
            Node::For(id) => (self.fors[id].file, self.fors[id].tfor.head.span),
            Node::Tpl(index) => {
                let expansion = &self.memo.expansions[index];
                (expansion.file, expansion.decl.name.span)
            }
            Node::Local(id, _) => {
                let site = &self.locals[id];
                (site.file, site.decl.name.ident.span)
            }
        }
    }

    // --- Template expansion (§4.4) ------------------------------------------------------

    /// Expands top-level `for` `id`, once.
    fn force_for(&mut self, id: usize) {
        let node = Node::For(id);
        if self.memo.fors.contains_key(&id) || self.cycle(node) {
            return;
        }
        self.memo.stack.push(node);
        let TopFor { file, pkg, tfor } = self.fors[id];
        let mut acc = Expanding {
            out: Vec::new(),
            failed: false,
            left: MAX_ITEMS,
        };
        let bounded = self.at_top(|this| this.expand(file, pkg, tfor, &[], &mut acc));
        self.memo.stack.pop();
        // Past the bound, or on a cycle, the `for` expands nothing.
        if bounded.is_break() || self.memo.poisoned.contains(&node) {
            acc.out.clear();
            acc.failed = true;
        }
        let start = self.memo.expansions.len();
        self.memo.expansions.extend(acc.out);
        let range = start..self.memo.expansions.len();
        let failed = acc.failed;
        self.memo.fors.insert(id, Expanded { range, failed });
    }

    /// Expands `tfor` under the bindings `outer` into `acc`, nested `for`s included.
    /// Breaks when the `for` would iterate more than [`MAX_ITEMS`], reported.
    fn expand(
        &mut self,
        file: FileId,
        pkg: &'p str,
        tfor: &'p TemplateFor,
        outer: &[Bind<'p>],
        acc: &mut Expanding<'p>,
    ) -> ControlFlow<()> {
        let rows = match self.iterate(file, &tfor.head, outer, acc.left) {
            Iterated::Rows(rows) => rows,
            Iterated::Failed => {
                acc.failed = true;
                return ControlFlow::Continue(());
            }
            Iterated::TooMany => return ControlFlow::Break(()),
        };
        acc.left -= rows.len();
        for row in rows {
            let mut binds = outer.to_vec();
            binds.extend(row);
            for item in &tfor.items {
                match item {
                    Item::For(inner) => self.expand(file, pkg, inner, &binds, acc)?,
                    Item::Decl(decl) => {
                        let Some(index) = &decl.name.index else {
                            continue;
                        };
                        let base = decl.name.ident.name.as_str();
                        let cx = Cx {
                            file,
                            binds: &binds,
                            site: Site::Key(base),
                            local: None,
                        };
                        let key = match self.eval(cx, index) {
                            Some(Value::Str(key)) => key,
                            Some(Value::Int(key)) => key.to_string(),
                            Some(other) => {
                                self.push(
                                    file,
                                    Diagnostic::error(
                                        index.span,
                                        format!(
                                            "the index of {base}[…] must be a string or an int"
                                        ),
                                    )
                                    .note(format!("it is {other}"))
                                    .hint("index it with a string or an int, such as the for's variable"),
                                );
                                acc.failed = true;
                                continue;
                            }
                            None => {
                                acc.failed = true;
                                continue;
                            }
                        };
                        acc.out.push(Expansion {
                            pkg,
                            base,
                            key,
                            file,
                            decl,
                            binds: binds.clone(),
                        });
                    }
                    Item::Daemon(_) => {}
                }
            }
        }
        ControlFlow::Continue(())
    }

    /// The bindings of each iteration of a template `for` with `head`, which may
    /// iterate at most `left` items.
    fn iterate(
        &mut self,
        file: FileId,
        head: &'p ForHead,
        outer: &[Bind<'p>],
        left: usize,
    ) -> Iterated<'p> {
        let cx = Cx {
            file,
            binds: outer,
            site: Site::Iter,
            local: None,
        };
        let span = head.iter.span();
        let pairs: Vec<(Value, Value)> = match &head.iter {
            ForIter::Range { lo, hi } => {
                if let Some(second) = head.binds.get(1) {
                    let first = &head.binds[0].name;
                    self.push(
                        file,
                        Diagnostic::error(second.span, "a range binds one name")
                            .hint(format!("bind one name: for {first} in …")),
                    );
                    return Iterated::Failed;
                }
                let (lo, hi) = (self.eval(cx, lo), self.eval(cx, hi));
                let (Some(lo), Some(hi)) = (lo, hi) else {
                    return Iterated::Failed;
                };
                // Bounds of another type are the checker's.
                let (Value::Int(lo), Value::Int(hi)) = (lo, hi) else {
                    return Iterated::Failed;
                };
                // Counted before it is collected: a range may be far past the bound.
                let count = (i128::from(hi) - i128::from(lo)).max(0);
                if count > left as i128 {
                    self.too_many(file, span, "range", count, left);
                    return Iterated::TooMany;
                }
                (lo..hi).map(|i| (Value::Int(i), Value::Int(i))).collect()
            }
            ForIter::Expr(expr) => {
                let Some(value) = self.eval(cx, expr) else {
                    return Iterated::Failed;
                };
                let (what, pairs): (_, Vec<_>) = match value {
                    Value::List(items) => (
                        "list",
                        items
                            .into_iter()
                            .zip(0..)
                            .map(|(item, i)| (Value::Int(i), item))
                            .collect(),
                    ),
                    Value::Map(entries) => (
                        "map",
                        entries
                            .into_iter()
                            .map(|(key, value)| (Value::Str(key), value))
                            .collect(),
                    ),
                    other => {
                        self.not_iterable(file, expr.span, other.describe());
                        return Iterated::Failed;
                    }
                };
                if pairs.len() > left {
                    self.too_many(file, span, what, pairs.len() as i128, left);
                    return Iterated::TooMany;
                }
                pairs
            }
        };
        let rows = pairs
            .into_iter()
            .map(|(key, value)| {
                let values = match head.binds.len() {
                    1 => vec![value],
                    _ => vec![key, value],
                };
                head.binds
                    .iter()
                    .zip(values)
                    .filter(|(ident, _)| ident.name != "_")
                    .map(|(ident, value)| Bind {
                        name: &ident.name,
                        span: ident.span,
                        value,
                    })
                    .collect()
            })
            .collect();
        Iterated::Rows(rows)
    }

    /// Reports a template `for` over the `what` at `span`, of `count` items, iterating
    /// more than the `left` its top-level `for` has.
    fn too_many(&mut self, file: FileId, span: Span, what: &str, count: i128, left: usize) {
        let noun = if count == 1 { "item" } else { "items" };
        let mut diag = Diagnostic::error(
            span,
            format!("a template for iterates at most {MAX_ITEMS} items"),
        )
        .note(format!("this {what} has {count} {noun}"));
        if left < MAX_ITEMS {
            diag = diag.note(format!(
                "the for around it has iterated {} items already",
                MAX_ITEMS - left
            ));
        }
        let diag = diag.hint("split it into several fors, or iterate fewer items");
        self.push(file, diag);
    }

    fn not_iterable(&mut self, file: FileId, span: Span, what: &str) {
        self.push(
            file,
            Diagnostic::error(span, "a template for iterates a value known at load")
                .note(format!("this is {what}"))
                .hint("iterate a constant list, map or range"),
        );
    }

    /// Merges the expansions of templated name `base` of `pkg`, once every `for` that
    /// feeds it is expanded, reporting colliding keys.
    fn merge(&mut self, pkg: &'p str, base: &'p str) {
        if self.memo.groups.contains_key(&(pkg, base)) {
            return;
        }
        let Some(Top {
            kind: TopKind::Group(fors),
            ..
        }) = self.tables[pkg].get(base)
        else {
            return;
        };
        let fors = fors.clone();
        for &id in &fors {
            self.force_for(id);
        }
        // A `for` still expanding is on a cycle, reported already.
        let Some(expanded): Option<Vec<(Range<usize>, bool)>> = fors
            .iter()
            .map(|id| self.memo.fors.get(id).map(|e| (e.range.clone(), e.failed)))
            .collect()
        else {
            return;
        };
        let mut group = Group {
            keys: BTreeMap::new(),
            complete: true,
        };
        let mut folded: HashMap<String, usize> = HashMap::new();
        let mut clashes = Vec::new();
        for (range, failed) in expanded {
            group.complete &= !failed;
            for index in range {
                let expansion = &self.memo.expansions[index];
                if expansion.base != base {
                    continue;
                }
                let key = &expansion.key;
                if let Some(&first) = group.keys.get(key) {
                    clashes.push((first, index, false));
                } else if let Some(&first) = folded.get(&key.to_ascii_lowercase()) {
                    clashes.push((first, index, true));
                } else {
                    folded.insert(key.to_ascii_lowercase(), index);
                    group.keys.insert(key.clone(), index);
                }
            }
        }
        self.memo.groups.insert((pkg, base), group);
        for (first, again, case_only) in clashes {
            self.collision(first, again, case_only);
        }
    }

    /// Reports expansion `again` colliding with expansion `first` (§4.4).
    fn collision(&mut self, first: usize, again: usize, case_only: bool) {
        let (first_id, again_id) = (
            self.node_name(Node::Tpl(first)),
            self.node_name(Node::Tpl(again)),
        );
        let (first, again) = (&self.memo.expansions[first], &self.memo.expansions[again]);
        let message = if case_only {
            format!("{again_id} and {first_id} differ only in case")
        } else {
            format!("{again_id} is declared twice")
        };
        let at = self.at(first.file, first.decl.name.span);
        let note = match binds_text(&first.binds) {
            Some(binds) => format!("first when {binds} {at}"),
            None => format!("first declared here {at}"),
        };
        let mut diag = Diagnostic::error(again.decl.name.span, message).note(note);
        if let Some(binds) = binds_text(&again.binds) {
            diag = diag.note(format!("again when {binds}"));
        }
        let diag = diag.hint(if case_only {
            "make the indexes differ by more than case"
        } else {
            "make each expansion's index distinct"
        });
        let file = again.file;
        self.push(file, diag);
    }

    /// Expansion `key` of templated name `base` of `pkg`.
    fn expansion(&mut self, pkg: &'p str, base: &'p str, key: &str) -> KeyLookup {
        self.merge(pkg, base);
        let Some(group) = self.memo.groups.get(&(pkg, base)) else {
            return KeyLookup::Unknown;
        };
        match group.keys.get(key) {
            Some(&index) => KeyLookup::Found(index),
            None if group.complete => KeyLookup::Missing(group.keys.keys().cloned().collect()),
            None => KeyLookup::Unknown,
        }
    }

    /// For the code walk: the keys of templated name `base` of `pkg` when `key` is
    /// surely not one of them.
    pub(crate) fn missing_expansion(
        &mut self,
        pkg: &'p str,
        base: &'p str,
        key: &str,
    ) -> Option<Vec<String>> {
        match self.expansion(pkg, base, key) {
            KeyLookup::Missing(keys) => Some(keys),
            KeyLookup::Found(_) | KeyLookup::Unknown => None,
        }
    }

    // --- Evaluation (§4.1, §6) ----------------------------------------------------------

    /// Evaluates `expr`; `None` is an error, reported already or the checker's.
    fn eval(&mut self, cx: Cx<'_, 'p>, expr: &'p Expr) -> Option<Value> {
        self.eval_nil_ok(cx, expr, false)
    }

    /// Evaluates `expr`, the direct left side of `??` (§6.4) when `nil_ok`: there an
    /// unset `env.NAME` is `nil` rather than an error, and so is a missing literal key,
    /// whose `??` the checker reports as never nil.
    fn eval_nil_ok(&mut self, cx: Cx<'_, 'p>, expr: &'p Expr, nil_ok: bool) -> Option<Value> {
        match &expr.kind {
            ExprKind::Paren(inner) => self.eval_nil_ok(cx, inner, nil_ok),
            ExprKind::Field { .. } => self.eval_chain(cx, expr, nil_ok),
            ExprKind::Index { base, index } => self.eval_index(cx, expr.span, base, index, nil_ok),
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => {
                // Both sides are evaluated, so every name in them resolves.
                let left = self.eval_nil_ok(cx, lhs, true);
                let right = self.eval_nil_ok(cx, rhs, nil_ok);
                match (left?, right?) {
                    (Value::Nil, right) => Some(right),
                    (left, _) => Some(left),
                }
            }
            _ => self.eval_value(cx, expr),
        }
    }

    fn eval_value(&mut self, cx: Cx<'_, 'p>, expr: &'p Expr) -> Option<Value> {
        let span = expr.span;
        match &expr.kind {
            ExprKind::Int(value) => Some(Value::Int(*value)),
            ExprKind::Float(value) => Some(Value::Float(*value)),
            ExprKind::Duration { value, unit } => {
                let ms = value
                    .checked_mul(unit.millis())
                    .and_then(|ms| i64::try_from(ms).ok());
                if ms.is_none() {
                    self.push(cx.file, Diagnostic::error(span, "duration overflow"));
                }
                ms.map(Value::Duration)
            }
            ExprKind::Str(lit) => self.interpolate(cx, lit),
            ExprKind::Bool(value) => Some(Value::Bool(*value)),
            ExprKind::Nil => Some(Value::Nil),
            ExprKind::SelfRef => {
                self.push(cx.file, self_outside(span, false));
                None
            }
            ExprKind::Name(name) => self.eval_name(cx, name, span),
            ExprKind::EnumValue(member) => Some(Value::Str(member.name.clone())),
            ExprKind::List(items) => {
                let items: Vec<Option<Value>> =
                    items.iter().map(|item| self.eval(cx, item)).collect();
                items
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .map(Value::List)
            }
            ExprKind::Map(entries) => {
                let mut map = BTreeMap::new();
                let mut ok = true;
                for entry in entries {
                    match self.eval(cx, &entry.value) {
                        Some(value) => {
                            map.entry(entry.key.name.clone()).or_insert(value);
                        }
                        None => ok = false,
                    }
                }
                ok.then_some(Value::Map(map))
            }
            ExprKind::StructLit { name, fields } => self.eval_struct(cx, name, fields),
            ExprKind::Unary { op, operand } => {
                let value = self.eval(cx, operand)?;
                self.unary(cx, span, *op, value)
            }
            ExprKind::Binary { op, lhs, rhs, .. } => {
                let (lhs, rhs) = (self.eval(cx, lhs), self.eval(cx, rhs));
                self.binary(cx, span, *op, lhs?, rhs?)
            }
            ExprKind::Paren(_) | ExprKind::Field { .. } | ExprKind::Index { .. } => {
                self.eval_nil_ok(cx, expr, false)
            }
            ExprKind::Call { .. } => self.not_load_time(cx, span, "a call"),
            ExprKind::Send { .. } => self.not_load_time(cx, span, "an agent send"),
            ExprKind::Shell(_) => self.not_load_time(cx, span, "a `$` command"),
            ExprKind::Error => None,
        }
    }

    /// A struct literal `name{ fields }` (§5.8). A constant's value is walked only here,
    /// so its name is checked here too, deduplicated with the code walk's.
    fn eval_struct(
        &mut self,
        cx: Cx<'_, 'p>,
        name: &QName,
        fields: &'p [FieldInit],
    ) -> Option<Value> {
        self.check_type_name(cx.file, name, TypeUse::Literal);
        let values: Vec<Option<Value>> = fields.iter().map(|f| self.eval(cx, &f.value)).collect();
        let (pkg, decl) = self.struct_named(cx.file, name)?;
        let DeclValue::Struct(declared) = &decl.value else {
            return None;
        };
        let mut out = BTreeMap::new();
        for (field, value) in fields.iter().zip(values) {
            let known = declared
                .fields
                .iter()
                .any(|d| d.name.name == field.name.name);
            if !known || out.insert(field.name.name.clone(), value?).is_some() {
                return None;
            }
        }
        (out.len() == declared.fields.len()).then(|| Value::Struct {
            name: identity(pkg, &decl.name.ident.name),
            fields: out,
        })
    }

    /// Reports `what`, at `span`, as not known at load, in the words of `cx`'s site.
    fn not_load_time(&mut self, cx: Cx<'_, 'p>, span: Span, what: &str) -> Option<Value> {
        let diag = match cx.site {
            Site::Const => Diagnostic::error(
                span,
                format!("a constant must be known at load: {what} is not"),
            )
            .hint(CONST_HINT),
            Site::Iter => {
                self.not_iterable(cx.file, span, what);
                return None;
            }
            Site::Key(base) => Diagnostic::error(
                span,
                format!("the index of {base}[…] must be known at load"),
            )
            .note(format!("this is {what}"))
            .hint("index it with a constant or the for's variable"),
        };
        self.push(cx.file, diag);
        None
    }

    fn eval_name(&mut self, cx: Cx<'_, 'p>, name: &str, span: Span) -> Option<Value> {
        if name == "_" {
            self.discard_read(cx.file, span);
            return None;
        }
        if let Some(bind) = cx.binds.iter().rev().find(|b| b.name == name) {
            return Some(bind.value.clone());
        }
        match self.lookup_at(cx.file, name, span) {
            // The code walk reports it, saying what a local definition cannot read.
            None if cx.local.is_some() => None,
            None if name == "run" => {
                self.push(cx.file, unknown_run(span, false));
                None
            }
            None => {
                let locals = bind_spans(cx.binds);
                self.undefined(cx.file, span, name, None, &locals);
                None
            }
            Some(Target::Decl { pkg, decl }) => self.decl_value(cx, span, pkg, decl),
            Some(Target::Group { .. }) => self.not_load_time(cx, span, &format!("template {name}")),
            Some(Target::Prelude(p)) => {
                self.not_load_time(cx, span, &format!("prelude function \"{p}\""))
            }
            Some(target @ (Target::Package(_) | Target::Plugin | Target::Std(_))) => {
                self.not_a_value(cx.file, span, target, name);
                None
            }
            Some(Target::Unknown) => None,
        }
    }

    /// The value of `decl` of `pkg`, read as the text at `span`: a constant's value;
    /// anything else is not known at load.
    fn decl_value(
        &mut self,
        cx: Cx<'_, 'p>,
        span: Span,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> Option<Value> {
        let written = self.text(cx.file, span);
        let local = self
            .local_ids
            .get(&(cx.file, decl.name.ident.span.start))
            .copied()
            .filter(|&id| std::ptr::eq(self.locals[id].decl, decl));
        match &decl.value {
            DeclValue::Const(_) => match local {
                Some(id) => self.force_local(id, cx.local.flatten()),
                None => self.force_const(pkg, &decl.name.ident.name),
            },
            DeclValue::Def(def) => {
                self.not_load_time(cx, span, &format!("{} \"{written}\"", def.kind.as_str()))
            }
            DeclValue::Proc(_) => self.not_load_time(cx, span, &format!("proc \"{written}\"")),
            DeclValue::Struct(_) | DeclValue::Enum(_) => {
                self.push(cx.file, type_not_value(span, written, &decl.value));
                None
            }
        }
    }

    /// The value of expansion `index`, read as the text at `span`.
    fn expansion_value(&mut self, cx: Cx<'_, 'p>, span: Span, index: usize) -> Option<Value> {
        let written = self.text(cx.file, span);
        match &self.memo.expansions[index].decl.value {
            DeclValue::Const(_) => self.force_tpl(index),
            DeclValue::Def(def) => {
                self.not_load_time(cx, span, &format!("{} \"{written}\"", def.kind.as_str()))
            }
            DeclValue::Proc(_) => self.not_load_time(cx, span, &format!("proc \"{written}\"")),
            // Reported, and not declared.
            DeclValue::Struct(_) | DeclValue::Enum(_) => None,
        }
    }

    /// `base.key` of templated name `base` of `pkg`, `member` read at `span`, off
    /// `base_span`.
    fn member_expansion(
        &mut self,
        cx: Cx<'_, 'p>,
        pkg: &'p str,
        base: &'p str,
        member: &'p Member,
        base_span: Span,
    ) -> Option<Value> {
        let key = member_key(member);
        let span = Span::new(base_span.start, member_span(member).end);
        match self.expansion(pkg, base, &key) {
            KeyLookup::Found(index) => self.expansion_value(cx, span, index),
            KeyLookup::Missing(keys) => {
                let shown = self.text(cx.file, base_span);
                self.unknown_expansion(cx.file, member_span(member), shown, &key, &keys);
                None
            }
            KeyLookup::Unknown => None,
        }
    }

    /// A field chain, `a.b.c` (§6.5): a package's or template's member, `env.NAME`, or a
    /// constant map's key.
    fn eval_chain(&mut self, cx: Cx<'_, 'p>, expr: &'p Expr, nil_ok: bool) -> Option<Value> {
        let (root, members) = flatten(expr);
        let (member, base_span) = members[0];
        let through = |m: &Member| Span::new(root.span.start, member_span(m).end);
        let (value, used) = match &root.kind {
            ExprKind::Name(name) if name != "_" && !cx.binds.iter().any(|b| b.name == name) => {
                match self.lookup_at(cx.file, name, root.span) {
                    Some(Target::Package(pkg)) => {
                        let key = member_key(member);
                        let Some((&base, top)) = self.tables[pkg].get_key_value(key.as_str())
                        else {
                            self.unknown_member(cx.file, member_span(member), pkg, &key);
                            return None;
                        };
                        match top.kind {
                            TopKind::Decl(
                                decl @ ast::Decl {
                                    value: DeclValue::Enum(_),
                                    ..
                                },
                            ) if members.len() > 1 => (enum_member(decl, members[1].0)?, 2),
                            TopKind::Decl(decl) => {
                                let value = self.decl_value(cx, through(member), pkg, decl)?;
                                (value, 1)
                            }
                            TopKind::Group(_) => {
                                let Some(&(next, next_base)) = members.get(1) else {
                                    let what =
                                        format!("template {}", self.text(cx.file, through(member)));
                                    return self.not_load_time(cx, through(member), &what);
                                };
                                let value = self.member_expansion(cx, pkg, base, next, next_base);
                                let value = value?;
                                (value, 2)
                            }
                        }
                    }
                    Some(Target::Group { pkg, base }) => {
                        let value = self.member_expansion(cx, pkg, base, member, base_span)?;
                        (value, 1)
                    }
                    Some(Target::Std("env")) => {
                        let Member::Name(var) = member else {
                            return None;
                        };
                        let nil_ok = nil_ok && members.len() == 1;
                        match self.read_env(cx.file, through(member), &var.name, nil_ok) {
                            Some(Some(value)) => (Value::Str(value), 1),
                            Some(None) => return Some(Value::Nil),
                            None => return None,
                        }
                    }
                    Some(Target::Std(ns)) => {
                        let key = member_key(member);
                        let at = member_span(member);
                        if let Some(diagnostic) =
                            collection::no_value(through(member), at, ns, name, &key)
                        {
                            self.push(cx.file, diagnostic);
                            return None;
                        }
                        let what = format!("{name}.{key}");
                        return self.not_load_time(cx, through(member), &what);
                    }
                    Some(Target::Plugin) => {
                        let what = format!("plugin value {name}.{}", member_key(member));
                        return self.not_load_time(cx, through(member), &what);
                    }
                    Some(Target::Unknown) => return None,
                    Some(Target::Decl {
                        decl:
                            decl @ ast::Decl {
                                value: DeclValue::Enum(_),
                                ..
                            },
                        ..
                    }) => (enum_member(decl, member)?, 1),
                    Some(Target::Decl { .. } | Target::Prelude(_)) | None => {
                        let value = self.eval(cx, root)?;
                        (value, 0)
                    }
                }
            }
            _ => {
                let value = self.eval(cx, root)?;
                (value, 0)
            }
        };
        let constant = root.literal_path_root().is_some();
        let mut value = value;
        for (i, &(member, base_span)) in members.iter().enumerate().skip(used) {
            let last = i + 1 == members.len();
            let mut entries = match value {
                Value::Map(entries) => entries,
                // A struct's missing field is the checker's.
                Value::Struct { mut fields, .. } => {
                    value = fields.remove(&member_key(member))?;
                    continue;
                }
                // A field of anything else is the checker's.
                _ => return None,
            };
            let key = member_key(member);
            value = match entries.remove(&key) {
                Some(value) => value,
                // Off a value that is not a constant the key is the checker's `V?`.
                None if !constant || (nil_ok && last) => return Some(Value::Nil),
                None => {
                    let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                    self.missing_key(cx, base_span, member_span(member), &key, &keys);
                    return None;
                }
            };
        }
        Some(value)
    }

    /// `base[index]` (§6.5, §14.6): an `env` variable by computed name, a templated
    /// name's expansion, a list item or a map entry.
    fn eval_index(
        &mut self,
        cx: Cx<'_, 'p>,
        span: Span,
        base: &'p Expr,
        index: &'p Expr,
        nil_ok: bool,
    ) -> Option<Value> {
        if let ExprKind::Name(name) = &base.kind {
            let local = name == "_" || cx.binds.iter().any(|b| b.name == *name);
            let target = if local {
                None
            } else {
                self.lookup_at(cx.file, name, base.span)
            };
            match target {
                Some(Target::Std("env")) => {
                    // A computed name that is not a string is the checker's.
                    let Some(Value::Str(var)) = self.eval(cx, index) else {
                        return None;
                    };
                    // A computed name is read as a `string?`: unset is `nil`.
                    let value = self.read_env(cx.file, span, &var, true)?;
                    return Some(value.map_or(Value::Nil, Value::Str));
                }
                Some(Target::Group { pkg, base: group }) => {
                    let key = match self.eval(cx, index) {
                        Some(Value::Str(key)) => key,
                        Some(Value::Int(key)) => key.to_string(),
                        _ => return None,
                    };
                    return match self.expansion(pkg, group, &key) {
                        KeyLookup::Found(found) => self.expansion_value(cx, span, found),
                        KeyLookup::Missing(keys) => {
                            let shown = self.text(cx.file, base.span);
                            self.unknown_expansion(cx.file, index.span, shown, &key, &keys);
                            None
                        }
                        KeyLookup::Unknown => None,
                    };
                }
                Some(target @ (Target::Package(_) | Target::Plugin)) => {
                    self.not_a_value(cx.file, base.span, target, name);
                    return None;
                }
                _ => {}
            }
        }
        let (list, at) = (self.eval(cx, base), self.eval(cx, index));
        match (list, at) {
            (Some(Value::List(items)), Some(Value::Int(at))) => {
                match usize::try_from(at).ok().and_then(|i| items.get(i)) {
                    Some(item) => Some(item.clone()),
                    None => {
                        let noun = if items.len() == 1 { "item" } else { "items" };
                        let hint = match items.len() {
                            0 => "the list is empty".to_string(),
                            n => format!("its indexes are 0 to {}", n - 1),
                        };
                        self.push(
                            cx.file,
                            Diagnostic::error(
                                span,
                                format!(
                                    "index {at} is out of range for a list of {} {noun}",
                                    items.len()
                                ),
                            )
                            .hint(hint),
                        );
                        None
                    }
                }
            }
            (Some(Value::Map(mut entries)), Some(Value::Str(key))) => match entries.remove(&key) {
                Some(value) => Some(value),
                // A computed key, or one off a value that is not a constant, is the
                // checker's `V?`.
                None if nil_ok || base.literal_path_root().is_none() || !plain(index) => {
                    Some(Value::Nil)
                }
                None => {
                    let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                    self.missing_key(cx, base.span, index.span, &key, &keys);
                    None
                }
            },
            // Another pairing is the checker's.
            _ => None,
        }
    }

    /// Reports `key`, a literal key, missing from the constant map at `base_span`, whose
    /// keys are `keys` (§6.5).
    fn missing_key(
        &mut self,
        cx: Cx<'_, 'p>,
        base_span: Span,
        span: Span,
        key: &str,
        keys: &[&str],
    ) {
        let shown = self.text(cx.file, base_span);
        let diag = missing_key(shown, span, key, keys);
        self.push(cx.file, diag);
    }

    /// A string's interpolations, folded into its text (§2.6).
    fn interpolate(&mut self, cx: Cx<'_, 'p>, lit: &'p StrLit) -> Option<Value> {
        let mut text = String::new();
        let mut ok = true;
        for part in &lit.parts {
            match part {
                StrPart::Text(part) => text.push_str(part),
                // A value that does not interpolate is the checker's.
                StrPart::Interp(expr) => match self.eval(cx, expr).and_then(|v| v.interp_text()) {
                    Some(part) => text.push_str(&part),
                    None => ok = false,
                },
            }
        }
        ok.then_some(Value::Str(text))
    }

    fn unary(&mut self, cx: Cx<'_, 'p>, span: Span, op: UnaryOp, value: Value) -> Option<Value> {
        let result = apply_unary(op, value);
        self.op_result(cx, span, result)
    }

    fn binary(
        &mut self,
        cx: Cx<'_, 'p>,
        span: Span,
        op: BinaryOp,
        lhs: Value,
        rhs: Value,
    ) -> Option<Value> {
        let result = apply_binary(op, lhs, rhs);
        self.op_result(cx, span, result)
    }

    /// An operator's result, its fault reported at `span`.
    fn op_result(
        &mut self,
        cx: Cx<'_, 'p>,
        span: Span,
        result: Result<Option<Value>, OpFault>,
    ) -> Option<Value> {
        result.unwrap_or_else(|fault| {
            self.push(cx.file, Diagnostic::error(span, fault.message()));
            None
        })
    }
}

/// Why an operator over values known at load has no value. The engine's evaluator
/// shares it, so a fault reads the same at load and at run time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpFault {
    /// The result does not fit: `integer overflow`, `duration overflow`, or `float
    /// overflow` for a float result that would be infinite.
    Overflow(&'static str),
    /// An int or a float divided by zero.
    DivZero,
}

impl OpFault {
    /// The error's message.
    pub fn message(self) -> &'static str {
        match self {
            OpFault::Overflow(what) => what,
            OpFault::DivZero => "division by zero",
        }
    }
}

/// `op value` (§6.2). `Ok(None)` is an operand of the wrong type, which is the
/// checker's. The engine's evaluator applies the same function at run time, so the two
/// cannot disagree.
pub fn apply_unary(op: UnaryOp, value: Value) -> Result<Option<Value>, OpFault> {
    match (op, value) {
        (UnaryOp::Neg, Value::Int(v)) => checked(v.checked_neg(), Value::Int),
        (UnaryOp::Neg, Value::Duration(v)) => checked(v.checked_neg(), Value::Duration),
        (UnaryOp::Neg, Value::Float(v)) => float_op(-v.get()),
        (UnaryOp::Not, Value::Bool(v)) => Ok(Some(Value::Bool(!v))),
        // Another operand is the checker's.
        _ => Ok(None),
    }
}

/// `lhs op rhs` (§6.1-§6.3), `??` aside. `Ok(None)` is a pairing of the wrong types,
/// which is the checker's. The engine's evaluator applies the same function at run
/// time, so the two cannot disagree.
pub fn apply_binary(op: BinaryOp, lhs: Value, rhs: Value) -> Result<Option<Value>, OpFault> {
    use Value::{Bool, Duration, Float, Int, List, Map, Str};
    let value = match (op, lhs, rhs) {
        (BinaryOp::Add, Int(a), Int(b)) => return checked(a.checked_add(b), Int),
        (BinaryOp::Sub, Int(a), Int(b)) => return checked(a.checked_sub(b), Int),
        (BinaryOp::Mul, Int(a), Int(b)) => return checked(a.checked_mul(b), Int),
        (BinaryOp::Div, Int(_), Int(0)) => return Err(OpFault::DivZero),
        (BinaryOp::Div, Int(a), Int(b)) => return checked(a.checked_div(b), Int),
        (BinaryOp::Add, Duration(a), Duration(b)) => return checked(a.checked_add(b), Duration),
        (BinaryOp::Sub, Duration(a), Duration(b)) => return checked(a.checked_sub(b), Duration),
        (BinaryOp::Add, Float(a), Float(b)) => return float_op(a.get() + b.get()),
        (BinaryOp::Sub, Float(a), Float(b)) => return float_op(a.get() - b.get()),
        (BinaryOp::Mul, Float(a), Float(b)) => return float_op(a.get() * b.get()),
        // `0.0 / 0.0` too: a float is never NaN.
        (BinaryOp::Div, Float(_), Float(b)) if b.get() == 0.0 => return Err(OpFault::DivZero),
        (BinaryOp::Div, Float(a), Float(b)) => return float_op(a.get() / b.get()),
        (BinaryOp::Add, List(mut a), List(b)) => {
            a.extend(b);
            List(a)
        }
        // `nil` equals only `nil` (§6.3); no other operator takes it.
        (BinaryOp::Eq | BinaryOp::Ne, a, b) if a == Value::Nil || b == Value::Nil => {
            Bool((a == b) == (op == BinaryOp::Eq))
        }
        (BinaryOp::Eq | BinaryOp::Ne, a, b)
            if std::mem::discriminant(&a) == std::mem::discriminant(&b) =>
        {
            Bool((a == b) == (op == BinaryOp::Eq))
        }
        (BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge, a, b) => {
            let ordering = match (a, b) {
                (Int(a), Int(b)) | (Duration(a), Duration(b)) => a.cmp(&b),
                (Float(a), Float(b)) => a.cmp(&b),
                (Str(a), Str(b)) => a.cmp(&b),
                _ => return Ok(None),
            };
            Bool(match op {
                BinaryOp::Lt => ordering.is_lt(),
                BinaryOp::Le => ordering.is_le(),
                BinaryOp::Gt => ordering.is_gt(),
                _ => ordering.is_ge(),
            })
        }
        (BinaryOp::In, item, List(items)) => Bool(items.contains(&item)),
        (BinaryOp::In, Str(key), Map(entries)) => Bool(entries.contains_key(&key)),
        (BinaryOp::And, Bool(a), Bool(b)) => Bool(a && b),
        (BinaryOp::Or, Bool(a), Bool(b)) => Bool(a || b),
        // Another pairing is the checker's.
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// "constant map {shown} has no key …" at `span`, a literal key missing from a map whose
/// keys are `keys`, with the nearest key or, failing one, all of them. The IR builder
/// reports a read in code with the same text.
pub(crate) fn missing_key(shown: &str, span: Span, key: &str, keys: &[&str]) -> Diagnostic {
    let diag = Diagnostic::error(span, format!("constant map {shown} has no key \"{key}\""));
    match nearest(key, keys) {
        Some(near) => diag.hint(format!("did you mean \"{near}\"?")),
        None if keys.is_empty() => diag.hint("the map is empty"),
        None => diag.hint(format!("its keys are {}", keys.join(", "))),
    }
}

/// Whether `index` is a plain string literal, a key known without evaluating anything.
fn plain(index: &Expr) -> bool {
    matches!(&index.kind, ExprKind::Str(lit) if lit.plain().is_some())
}

/// The value of `member` of enum `decl`, its name; `None` when the enum lacks it, which
/// the checker reports.
fn enum_member(decl: &ast::Decl, member: &Member) -> Option<Value> {
    let DeclValue::Enum(e) = &decl.value else {
        return None;
    };
    let key = member_key(member);
    e.members
        .iter()
        .any(|m| m.name.name == key)
        .then_some(Value::Str(key))
}

fn checked(result: Option<i64>, wrap: fn(i64) -> Value) -> Result<Option<Value>, OpFault> {
    match result {
        Some(value) => Ok(Some(wrap(value))),
        None if matches!(wrap(0), Value::Duration(_)) => {
            Err(OpFault::Overflow("duration overflow"))
        }
        None => Err(OpFault::Overflow("integer overflow")),
    }
}

/// A float operator's result, or a `float overflow` when it is not finite.
fn float_op(result: f64) -> Result<Option<Value>, OpFault> {
    Float::new(result)
        .map(|value| Some(Value::Float(value)))
        .ok_or(OpFault::Overflow("float overflow"))
}

/// `repo = "blog", hook = "h1"`, or `None` for no bindings.
fn binds_text(binds: &[Bind<'_>]) -> Option<String> {
    (!binds.is_empty()).then(|| {
        binds
            .iter()
            .map(|b| format!("{} = {}", b.name, b.value))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Value {
        Value::Str(value.into())
    }

    #[test]
    fn durations_print_in_their_largest_whole_unit() {
        assert_eq!(duration_text(90 * 60_000), "90m");
        assert_eq!(duration_text(4 * 3_600_000), "4h");
        assert_eq!(duration_text(1_500), "1500ms");
        assert_eq!(duration_text(30_000), "30s");
        assert_eq!(duration_text(0), "0s");
        assert_eq!(duration_text(-5 * 60_000), "-5m");
    }

    #[test]
    fn durations_interpolate_as_their_two_largest_units() {
        const S: i64 = 1_000;
        const M: i64 = 60 * S;
        const H: i64 = 60 * M;
        const D: i64 = 24 * H;
        let rows = [
            (D + 14 * H + 22 * M, "1d14h"),
            (2 * D + 5 * M, "2d"),
            (3 * H + 5 * M + 40 * S, "3h6m"),
            (M + 30_900, "1m31s"),
            (59_600, "1m"),
            (H + 59 * M + 31 * S, "2h"),
            (30_400, "30s"),
            (150, "150ms"),
            (0, "0ms"),
            // Below a second nothing rounds; a second on is whole seconds.
            (999, "999ms"),
            (S, "1s"),
            (S + 499, "1s"),
            (S + 500, "2s"),
            // The band edges: a carry is written by the band it lands in.
            (59_400, "59s"),
            (59_500, "1m"),
            (M, "1m"),
            (59 * M + 29 * S, "59m29s"),
            (59 * M + 30 * S, "59m30s"),
            (59 * M + 59_400, "59m59s"),
            (59 * M + 59_500, "1h"),
            (H, "1h"),
            (H + 29_999, "1h"),
            (H + 30 * S, "1h1m"),
            (23 * H + 59 * M + 29 * S, "23h59m"),
            (23 * H + 59 * M + 30 * S, "1d"),
            (D, "1d"),
            (D + 29 * M + 59 * S, "1d"),
            (D + 30 * M, "1d1h"),
            (400 * D + 23 * H, "400d23h"),
            // A negative is its size's text after a `-`.
            (-(M + 30 * S), "-1m30s"),
            (-150, "-150ms"),
            (-59_500, "-1m"),
            (-D, "-1d"),
        ];
        for (ms, text) in rows {
            assert_eq!(interp_duration(ms), text, "{ms}ms");
        }
        // The extremes neither overflow nor lose their sign.
        assert_eq!(interp_duration(i64::MAX), "106751991167d7h");
        assert_eq!(interp_duration(i64::MIN), "-106751991167d7h");
    }

    #[test]
    fn values_print_as_source() {
        let map = Value::Map(BTreeMap::from([
            ("blog".into(), Value::Int(1)),
            ("web-ui".into(), Value::List(vec![])),
            ("x".into(), Value::Map(BTreeMap::new())),
        ]));
        assert_eq!(map.to_string(), r#"{ blog: 1, "web-ui": [ ], x: { } }"#);
        assert_eq!(
            text("say \"hi\"\\\n\tliteral #{x} # {").to_string(),
            r#""say \"hi\"\\\n\tliteral ##{x} # {""#
        );
        let list = Value::List(vec![text("日本"), Value::Bool(true), Value::Duration(500)]);
        assert_eq!(list.to_string(), r#"[ "日本", true, 500ms ]"#);
    }

    #[test]
    fn structs_print_as_literals() {
        let repo = Value::Struct {
            name: "shared.Repo".into(),
            fields: BTreeMap::from([
                ("path".into(), text("/srv/日本/afkd")),
                ("checks".into(), Value::List(vec![text("cargo test")])),
            ]),
        };
        assert_eq!(
            repo.to_string(),
            r#"shared.Repo{ checks: [ "cargo test" ], path: "/srv/日本/afkd" }"#
        );
        assert_eq!(repo.interp_text(), None);
    }

    #[test]
    fn interpolation_text() {
        assert_eq!(
            Value::Duration(90 * 60_000).interp_text().as_deref(),
            Some("1h30m")
        );
        assert_eq!(Value::Duration(90 * 60_000).to_string(), "90m");
        assert_eq!(Value::Int(-3).interp_text().as_deref(), Some("-3"));
        let two = Value::Float(Float::new(2.0).unwrap());
        assert_eq!(two.interp_text().as_deref(), Some("2.0"));
        assert_eq!(two.to_string(), "2.0");
        assert_eq!(Value::Bool(false).interp_text().as_deref(), Some("false"));
        assert_eq!(text("a\"b").interp_text().as_deref(), Some("a\"b"));
        assert_eq!(Value::List(vec![]).interp_text(), None);
    }
}
