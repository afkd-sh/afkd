//! Load-time values (reference §5.2, §2.6, §3, §17.1): the constant evaluator, which
//! [`resolve`](crate::resolve()) drives. A constant evaluates to a [`Value`] known whole
//! at load, lazily and memoized, so one may read another declared after it; a cycle is
//! one error naming the chain. Type errors are left to the checker and a failed constant
//! has no value, so nothing is reported twice. A value is bounded in depth and size, and
//! a load's reads in total, each read counted before it is copied, so no constant can
//! blow up memory; the other decisions the spec leaves here are pinned by its tests.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::ops::RangeInclusive;
use std::rc::Rc;

use serde::{Deserialize, Serialize};

use crate::agent::AgentDecl;
use crate::ast::{
    self, Arg, BinaryOp, DeclValue, Expr, ExprKind, FieldInit, InstanceDecl, Item, Member, QName,
    SchemaField, SettingValue, StrLit, StrPart, TypeKind, UnaryOp,
};
use crate::check;
use crate::collection;
use crate::diag::{Diagnostic, Span};
use crate::float::Float;
use crate::lexer::is_identifier;
use crate::package::FileId;
use crate::parser::{result_member, MAX_DEPTH};
use crate::resolve::{
    flatten, identity, member_key, member_span, not_declared, reads, self_outside,
    short_field_hint, slot_identity, type_not_value, unknown_run, BodyHeader, Resolver, Target,
};
use crate::stdlib;
use crate::suggest::nearest;
use crate::types::Type;

pub use entries::Entries;
pub use library::{
    call_at_load, call_with_procs_at_load, json_decode_at_load, json_encode_at_load, CallProc,
    LoadHost, Zone,
};
pub(crate) use run::LoadSite;

mod decode;
mod entries;
mod library;
mod run;

/// The whole seconds since the epoch a `time.Time` can hold, about the years -9999 to 9999:
/// the range a run's calendar reads.
pub const UNIX_SECONDS: RangeInclusive<i64> = -377_705_023_201..=253_402_207_200;

/// A value known at load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Value {
    /// An `int`.
    Int(i64),
    /// A `float`.
    Float(Float),
    /// A `bool`.
    Bool(bool),
    /// A `str`.
    Str(String),
    /// A `duration`, in milliseconds.
    Duration(i64),
    /// A `time.Time`: a plugin sent it (§16.3), or a `time` calculator made it at load
    /// (§14.8). No clock is read at load, so no other time is known.
    Time {
        /// The whole seconds since the epoch, within [`UNIX_SECONDS`].
        unix: i64,
        /// Its RFC 3339 reading in the load's zone, which `#{…}` writes. `None` for a time a
        /// plugin sent, and for one made at a load that has no zone.
        text: Option<String>,
    },
    /// A `list`.
    List(Vec<Self>),
    /// A `map`, in byte-wise key order.
    Map(Entries),
    /// A struct (§5.8): every field of its type, in byte-wise name order.
    Struct {
        /// The struct type's qualified identity (§3.6): `Repo`, `shared.Repo`.
        name: String,
        /// The fields.
        fields: Entries,
    },
    /// A member of an enum that carries values (§5.2), `Failed("red", 101)`: a member
    /// that carries none is its name, a [`Str`](Self::Str). A result a proc builds at load
    /// (§5.4) is the member `Ok(value)` or `Err(error)`, which no enum declares with a
    /// value.
    Member {
        /// The member's name.
        name: String,
        /// The values it carries, in order.
        values: Vec<Self>,
    },
    /// A std error a call at load gave (§5.4), `re.match`'s `re.Error`: its fields by name,
    /// `message` always, and `line` and `column` (ints) for a `csv.Error`.
    Error(Entries),
    /// An instance of a schema (§5.11), known whole at load.
    Instance(Box<Instance>),
    /// A proc (§8.1): code, not data.
    Proc(ProcRef),
    /// A proc with some of its parameters set (§8.6), `fn.partial(comment, text="hi")`: code,
    /// and the values it was bound to.
    Bound(Box<BoundProc>),
    /// Two procs run one after the other (§14.21), `fn.compose(title, shout)`: code, and
    /// nothing else.
    Composed(Box<Composed>),
    /// `nil`: a `T?` that holds nothing (§5.7).
    Nil,
}

/// The proc a [`Value::Proc`] is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcRef {
    /// By its qualified identity (§3.6): `lint`, `deploy.ship`, or a local proc's hidden
    /// one, `go::helper` (§4.4).
    Named(String),
    /// A local proc a local constant holds, by its file and where its name starts. The
    /// IR builder names it, so a built program never holds one.
    Local(FileId, usize),
}

/// What a [`Value::Bound`] is: the proc, and each parameter `fn.partial` set, by name, to a
/// copy of its value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundProc {
    /// The proc.
    pub proc: ProcRef,
    /// The parameters set, in byte-wise name order.
    pub values: Entries,
}

/// What a [`Value::Composed`] is: the proc a call through it runs first, and the one it then
/// runs on what the first returned, each a proc value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Composed {
    /// `f`, run on the call's argument.
    pub first: Value,
    /// `g`, run on what `first` returned.
    pub then: Value,
}

/// The identity a [`ProcRef::Named`] holds for the std function `name` of namespace `ns`
/// read as a value (§8.1, §14.9): `std:int.to_str`. No proc's identity starts with `std:`,
/// so it names no proc of the program.
#[must_use]
pub fn std_proc_identity(ns: &str, name: &str) -> String {
    format!("std:{ns}.{name}")
}

/// The namespace and name of the std function `identity` is, as [`std_proc_identity`]
/// writes it; `None` for a proc's identity, `deploy.ship` or `go::helper`.
#[must_use]
pub fn std_proc(identity: &str) -> Option<(&str, &str)> {
    let (ns, name) = identity.strip_prefix("std:")?.split_once('.')?;
    let word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (word(ns) && word(name)).then_some((ns, name))
}

/// An instance of a schema (§5.11): every value field of its schema, and the procs its
/// written slots are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Instance {
    /// The schema's qualified identity (§3.6): `Target`, `deploy.Target`.
    pub schema: String,
    /// The instance's qualified identity: `staging`, `deploy.staging`.
    pub identity: String,
    /// Each value field, written or defaulted, a `T?` left out as `nil`, in byte-wise
    /// name order.
    pub fields: Entries,
    /// Each written slot, by name, to the identity of the proc it is: `staging::on_done`,
    /// or `first_host` for a slot written as that proc's name. A slot left out is not
    /// here: calling it does nothing.
    pub slots: BTreeMap<String, String>,
}

impl Value {
    /// The text `#{…}` inserts for this value (§2.6): a string as is, an int in
    /// decimal, a float as its shortest round-trip decimal with a `.`, a bool as `true` or `false`,
    /// a duration in at most its two largest units, a time as its RFC 3339 text when its load
    /// had a zone. `None` for a value that does not interpolate.
    #[must_use]
    pub fn interp_text(&self) -> Option<String> {
        match self {
            Self::Str(text) => Some(text.clone()),
            Self::Int(value) => Some(value.to_string()),
            Self::Float(value) => Some(value.to_string()),
            Self::Bool(value) => Some(value.to_string()),
            Self::Duration(ms) => Some(interp_duration(*ms)),
            // A time's text is in the daemon's zone: it has none where no zone is read.
            Self::Time { text, .. } => text.clone(),
            Self::List(_)
            | Self::Map(_)
            | Self::Struct { .. }
            | Self::Member { .. }
            | Self::Error(_)
            | Self::Instance(_)
            | Self::Proc(_)
            | Self::Bound(_)
            | Self::Composed(_)
            | Self::Nil => None,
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
/// `Repo{ branch: "main", path: "/srv" }`, `Failed("red", 101)`, a std error as a struct of
/// its fields, `Error{ message: "not a number" }`, an instance by its name, `staging`, a proc
/// by its identity, `lint`, and a bound one as its `fn.partial`,
/// `fn.partial(comment, text="hi")`.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Str(text) => {
                f.write_str("\"")?;
                escape(text, f)?;
                f.write_str("\"")
            }
            Self::Duration(ms) => f.write_str(&duration_text(*ms)),
            Self::Time { unix, .. } => write!(f, "time.from_unix({unix})"),
            Self::List(items) if items.is_empty() => f.write_str("[ ]"),
            Self::List(items) => {
                f.write_str("[ ")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{item}")?;
                }
                f.write_str(" ]")
            }
            Self::Map(entries) if entries.is_empty() => f.write_str("{ }"),
            Self::Map(entries) => entries_text(entries, f),
            Self::Struct { name, fields } => {
                f.write_str(name)?;
                entries_text(fields, f)
            }
            Self::Error(fields) => {
                f.write_str("Error")?;
                entries_text(fields, f)
            }
            Self::Member { name, values } => {
                write!(f, "{name}(")?;
                for (i, value) in values.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{value}")?;
                }
                f.write_str(")")
            }
            Self::Instance(instance) => f.write_str(&instance.identity),
            Self::Proc(proc) => proc_text(proc, f),
            Self::Bound(bound) => {
                f.write_str("fn.partial(")?;
                proc_text(&bound.proc, f)?;
                for (name, value) in &bound.values {
                    write!(f, ", {name}={value}")?;
                }
                f.write_str(")")
            }
            Self::Composed(composed) => {
                write!(f, "fn.compose({}, {})", composed.first, composed.then)
            }
            Self::Nil => f.write_str("nil"),
        }
    }
}

/// A proc by its identity, `lint`.
fn proc_text(proc: &ProcRef, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match proc {
        ProcRef::Named(identity) => f.write_str(identity),
        ProcRef::Local(..) => f.write_str("<local proc>"),
    }
}

/// A non-empty map's or a struct's entries in braces: `{ blog: 1, "web-ui": 2 }`.
fn entries_text(entries: &Entries, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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

/// What a memoized evaluation is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Node<'p> {
    /// A top-level constant, by package and name.
    Const(&'p str, &'p str),
    /// A local constant (§4.4), by index into [`Resolver::locals`].
    Local(usize),
    /// A schema field's default (§5.11), by package, schema and field index.
    Default(&'p str, &'p str, usize),
    /// A top-level struct field's default (§2.5), by package, struct and field index.
    FieldDefault(&'p str, &'p str, usize),
    /// A local struct's field's default (§4.4), by index into [`Resolver::locals`] and
    /// field index.
    LocalFieldDefault(usize, usize),
}

/// A node on the memo's stack, and the procs the node under it reads it through.
struct Stacked<'p> {
    node: Node<'p>,
    /// The procs running at load the node under it on the stack reads it through, the
    /// called one first: none when its value reads it directly.
    via: Vec<run::ProcAt<'p>>,
}

/// Where a node's evaluation is.
enum State {
    /// Under way: the node is on the memo's stack.
    Forcing,
    /// Done, with a value and its size, or without one.
    Done(Option<(Value, Size)>),
}

/// The types written for the type parameters of the type alias a type is read through
/// (§5.12): each by the alias's name for it, with the file it is written in and what was
/// given where it is written, so `Outer[U] :: Many[U]` written `Outer[float]` reads `Many`'s
/// `T` as `float`. None outside an alias.
#[derive(Debug, Clone, Default)]
struct Given<'p>(Rc<Vec<(&'p str, FileId, &'p ast::Type, Self)>>);

impl<'p> Given<'p> {
    /// What is given for `ty` when it names one of the type parameters held here: the type
    /// written for it, its file and what was given there.
    fn get(&self, ty: &ast::Type) -> Option<(FileId, &'p ast::Type, Self)> {
        let TypeKind::Named(name) = &ty.kind else {
            return None;
        };
        let [word] = name.segments.as_slice() else {
            return None;
        };
        let (_, file, written, outer) = self.0.iter().find(|(param, ..)| *param == word.name)?;
        Some((*file, *written, outer.clone()))
    }

    /// What an alias that takes `params` is given when it is written in `file` with the
    /// types `args`, here, in place of them in order; nothing where it takes none.
    fn taken(&self, params: &'p [ast::Ident], args: &'p [ast::Type], file: FileId) -> Self {
        let given = params
            .iter()
            .zip(args)
            .map(|(param, arg)| (param.name.as_str(), file, arg, self.clone()))
            .collect();
        Self(Rc::new(given))
    }
}

/// What the evaluator needs to know of a value's type to take a setting as that type
/// takes it (§4.3): an enum, which takes a bare word beside every value code writes of it,
/// a list, which takes a lone item, a map, and an optional. A struct or an instance is
/// there only so a read of one of its fields finds the field's. A part is shared, so a
/// constant's shape costs one node over the shape of the constant it wraps.
#[derive(Debug, Clone)]
enum Shape<'p> {
    Enum,
    List(Rc<Self>),
    Map(Rc<Self>),
    Optional(Rc<Self>),
    /// A struct, by the file it is declared in.
    Struct(FileId, &'p ast::StructDecl),
    /// An instance, by its schema's package and name.
    Instance(&'p str, &'p str),
    Other,
}

impl Shape<'_> {
    /// `wrap` of `inner`, a list, map or optional of it: [`Shape::Other`] where that
    /// nests deeper than [`MAX_DEPTH`], as no value does (§4.1), so a chain of constants
    /// that each wrap the last holds no deeper shape.
    fn wrapping(inner: Self, wrap: fn(Rc<Self>) -> Self) -> Self {
        let mut depth = 0;
        let mut part = &inner;
        while let Self::List(next) | Self::Map(next) | Self::Optional(next) = part {
            depth += 1;
            part = next;
        }
        if depth >= MAX_DEPTH {
            Self::Other
        } else {
            wrap(Rc::new(inner))
        }
    }

    /// Whether a field of this shape holds a map, or nothing.
    fn takes_map(&self) -> bool {
        match self {
            Self::Map(_) => true,
            Self::Optional(inner) => inner.takes_map(),
            _ => false,
        }
    }
}

/// The most values a constant's value holds (§4.1).
const MAX_VALUES: usize = 100_000;

/// The most text a constant's value holds (§4.1), in UTF-8 bytes: 4 MiB, as much as one
/// file holds.
const MAX_TEXT: usize = 4 << 20;

/// The most values a load's constants read in all (§4.1), in constants' values, code and
/// settings: four values at the bound.
const MAX_READ_VALUES: usize = 4 * MAX_VALUES;

/// The most text a load's constants read in all (§4.1), in constants' values, code and
/// settings, in UTF-8 bytes: 16 MiB.
const MAX_READ_TEXT: usize = 4 * MAX_TEXT;

/// The most type aliases a setting's shape is read through (§5.12): past it, the aliases
/// are in a cycle, which the resolver reports.
const ALIAS_DEPTH: usize = 64;

/// How large a value is (§4.1): each value counts one, a list, map, struct or instance
/// besides what it holds, and its text is every string it owns, in UTF-8 bytes: a
/// string's, a map's keys, a struct's name and field names, an instance's schema,
/// identity, field and slot names and slot identities, and a named proc's identity.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Size {
    values: usize,
    text: usize,
}

/// Which bound a value is past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Over {
    Values,
    Text,
}

impl Size {
    fn plus(self, other: Self) -> Self {
        Self {
            values: self.values.saturating_add(other.values),
            text: self.text.saturating_add(other.text),
        }
    }

    /// The bound on one value `self` is past, if any.
    fn over(self) -> Option<Over> {
        self.past(MAX_VALUES, MAX_TEXT)
    }

    /// The bound on a load's reads `self` is past, if any.
    fn over_reads(self) -> Option<Over> {
        self.past(MAX_READ_VALUES, MAX_READ_TEXT)
    }

    /// The bound of `values` values and `text` bytes of text `self` is past, if any.
    fn past(self, values: usize, text: usize) -> Option<Over> {
        if self.values > values {
            Some(Over::Values)
        } else if self.text > text {
            Some(Over::Text)
        } else {
            None
        }
    }
}

/// What a load has read out of its constants in all (§4.1): the evaluator's reads, then
/// those of code and settings, which the checker counts.
#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct ReadBudget {
    spent: Size,
}

/// What one read did to a load's [`ReadBudget`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Charged {
    /// It is under the bound.
    Fits,
    /// It took the load past the bound from under it: the one read reported.
    Crossed(Over),
    /// The load was past the bound before it: it fails without a message.
    Past,
}

impl ReadBudget {
    /// Adds a read of a value of `size`.
    pub(crate) fn charge(&mut self, size: Size) -> Charged {
        let was = self.spent;
        self.spent = was.plus(size);
        match (self.spent.over_reads(), was.over_reads()) {
            (None, _) => Charged::Fits,
            (Some(over), None) => Charged::Crossed(over),
            (Some(_), Some(_)) => Charged::Past,
        }
    }

    /// Whether the load's reads are past the bound.
    pub(crate) fn is_past(self) -> bool {
        self.spent.over_reads().is_some()
    }
}

/// Which bound a diagnostic reports (§4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bound {
    /// One constant's value.
    Value,
    /// What a load's constants read in all.
    Reads,
}

/// What the node being evaluated has read out of the memo (§4.1).
#[derive(Clone, Copy, Default)]
struct Charge {
    /// Every value it read, counted against the bound on its own value.
    copied: Size,
    /// The bound on a load's reads its read crossed, if one did.
    crossed: Option<Over>,
}

/// The evaluator's memo, and the stack cycles are found on.
#[derive(Default)]
pub(crate) struct Memo<'p> {
    /// Each node forced, so one being forced already, a cycle, is found in one lookup.
    states: HashMap<Node<'p>, State>,
    stack: Vec<Stacked<'p>>,
    /// Nodes on a cycle: they end with no value, whatever they computed.
    poisoned: HashSet<Node<'p>>,
    /// Each node forced, by the shape of its value, where that is not [`Shape::Other`]:
    /// a `name := default` field takes settings as its default's shape.
    shapes: HashMap<Node<'p>, Shape<'p>>,
    /// What the node being evaluated has read out of the memo so far (§4.1).
    charge: Charge,
    /// What every read of the load has copied (§4.1).
    reads: ReadBudget,
    /// The steps the procs the load calls have run in all (§5.2).
    steps: usize,
    /// How deep the procs running at load nest their calls, statements and expressions.
    nesting: usize,
    /// The file and span of the innermost statement a test's failure left, as it ran (§3.8).
    failed_at: Option<(FileId, Span)>,
    /// What the scan of each top-level proc a constant calls, or a proc it calls, found,
    /// by the proc's file and where its name starts.
    procs: HashMap<(FileId, usize), run::Scanned<'p>>,
    /// What each `json.decode` call at load reads its text as, by the file and the span of
    /// its whole callee, brackets and all: built once, so a call in a loop does not build
    /// its shape again. `None` for a type that has no shape.
    decodes: HashMap<(FileId, Span), Option<Rc<decode::Decoding>>>,
}

impl<'p> Memo<'p> {
    /// The shape each call of `json.decode` that ran at load read its text as, by the file and
    /// the span of its whole callee.
    #[cfg(test)]
    pub(crate) fn decode_shapes(&self) -> HashMap<(FileId, Span), crate::reply::ReplyShape> {
        self.decodes
            .iter()
            .filter_map(|(key, decoding)| Some((*key, decoding.as_ref()?.shape.clone())))
            .collect()
    }

    /// The qualified identity of each struct of each shape [`decode_shapes`] gives, by index.
    ///
    /// [`decode_shapes`]: Self::decode_shapes
    #[cfg(test)]
    pub(crate) fn decode_identities(&self) -> HashMap<(FileId, Span), Vec<String>> {
        self.decodes
            .iter()
            .filter_map(|(key, decoding)| Some((*key, decoding.as_ref()?.identities.clone())))
            .collect()
    }

    /// The value of constant `name` of `pkg` and its size, if it evaluated, moved out of
    /// the memo.
    pub(crate) fn take_const(&mut self, pkg: &'p str, name: &'p str) -> Option<(Value, Size)> {
        self.take(Node::Const(pkg, name))
    }

    /// The value of local constant `id` and its size, if it evaluated, moved out of the
    /// memo.
    pub(crate) fn take_local(&mut self, id: usize) -> Option<(Value, Size)> {
        self.take(Node::Local(id))
    }

    /// The value field `index` of struct `name` of `pkg` has as its default, if it
    /// evaluated, moved out of the memo.
    pub(crate) fn take_field_default(
        &mut self,
        pkg: &'p str,
        name: &'p str,
        index: usize,
    ) -> Option<Value> {
        self.take(Node::FieldDefault(pkg, name, index))
            .map(|(value, _)| value)
    }

    /// The value field `index` of local struct `id` has as its default, if it evaluated,
    /// moved out of the memo.
    pub(crate) fn take_local_field_default(&mut self, id: usize, index: usize) -> Option<Value> {
        self.take(Node::LocalFieldDefault(id, index))
            .map(|(value, _)| value)
    }

    /// The value `node` evaluated to and its size, if it did, moved out of the memo.
    fn take(&mut self, node: Node<'p>) -> Option<(Value, Size)> {
        match self.states.remove(&node) {
            Some(State::Done(done)) => done,
            Some(State::Forcing) | None => None,
        }
    }

    /// What the load's constants have read in all, which code and settings read on from.
    pub(crate) fn reads(&self) -> ReadBudget {
        self.reads
    }
}

/// Where an expression is evaluated: its file, whether the code walk reports its names,
/// what it may call, and whether it is a setting's.
#[derive(Clone, Copy)]
struct Cx {
    file: FileId,
    /// A local constant's (§4.4), or a setting's, whose unknown names the code walk
    /// reports.
    local: bool,
    /// What it may call at load (§5.2).
    calls: Calls,
    /// A setting's or a parameter default's call's argument (§5.3, §6.2): what is not
    /// known at load in it is the checker's or the IR builder's to report, as it is in the
    /// rest of the setting or the default.
    setting: bool,
}

/// What a value evaluated at load may call (§5.2).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Calls {
    /// Nothing but `env.get(…)`: a field default's value, an instance's field and a constant
    /// agent's setting or argument.
    Nothing,
    /// A top-level proc and a std function that runs at load too: a parameter default's
    /// call. The default stands in only for an argument a call leaves out, so a `fail(…)`
    /// on the right of `??` in it fails no load.
    Procs,
    /// Those, and a `fail(…)` as the right side of `??`, which fails the load when the left
    /// side gives no value: a constant's own value, top-level or local, and a setting's call.
    ProcsAndFallbacks,
}

/// What a constant's value holds, top-level or local, where it is refused something.
const CONST_HINT: &str = "a constant holds literals, other constants, env.get(…), operators, \
     interpolation, lists, maps and struct literals, and calls of top-level procs and of the std \
     functions that run at load";

/// What every other load-time value holds, which calls nothing but `env.get(…)`: a field
/// default's, an instance's field and a constant agent's setting or argument.
const LOCAL_CONST_HINT: &str = "a constant holds literals, other constants, env.get(…), \
     operators, interpolation, lists, maps and struct literals";

/// What `left ?? right` gives (§6.4): `right` for `nil`, and `left` itself otherwise, as a
/// run's `??` gives.
pub(crate) fn coalesced(left: Value, right: Value) -> Value {
    coalesce_left(left).unwrap_or(right)
}

/// What `left ?? …` keeps of its left side (§6.4): `left` itself; `None` for `nil`, where the
/// right side stands in.
pub(crate) fn coalesce_left(left: Value) -> Option<Value> {
    match left {
        Value::Nil => None,
        left => Some(left),
    }
}

/// "failed at load: `reason`" at `span`, a `fail(…)` on the right of `??` in a constant, a
/// setting or a plugin's config file, run because the left side gave no value (§5.2). The
/// constant evaluator, the IR builder and a settings file's check report it alike.
pub(crate) fn fallback_failed(span: Span, reason: &str) -> Diagnostic {
    Diagnostic::error(span, format!("failed at load: {reason}")).hint(
        "the fail(…) after ?? runs when the left side is nil at load; set what the left side \
         reads, or give ?? a value to fall back on",
    )
}

/// "a constant must be known at load: a call is not" at `span`, a `fail(…)` in a constant's
/// value that is not the right side of `??`: evaluated with the rest of the value, it would
/// always fail the load (§5.2).
fn fail_outside_a_fallback(span: Span) -> Diagnostic {
    Diagnostic::error(span, "a constant must be known at load: a call is not").hint(
        "in a constant's value, fail(…) runs only as the right side of ??, when the left side \
         is nil: env.get(\"TOKEN\") ?? fail(\"TOKEN is unset\")",
    )
}

/// What an `if`, `match` or `with` value is called where a constant is refused it: code,
/// which runs only in a proc or slot.
fn code_word(kind: &ExprKind) -> &'static str {
    match kind {
        ExprKind::If(_) => "an `if`",
        ExprKind::Match(_) => "a `match`",
        ExprKind::Proc(_) => "a proc written inline",
        ExprKind::Jailed(_) => "a jailed block",
        ExprKind::Parallel(_) => "a `parallel`",
        _ => "a `with`",
    }
}

impl<'p> Resolver<'p, '_> {
    /// Evaluates every constant, in package, file and source order.
    pub(crate) fn evaluate_all(&mut self) {
        let program = self.program;
        for (pkg, package) in &program.packages {
            for file in &package.files {
                for item in &file.ast.items {
                    let Item::Decl(decl) = item else {
                        continue;
                    };
                    let name = decl.name.name.as_str();
                    let registered = self.tables[pkg.as_str()]
                        .get(name)
                        .is_some_and(|top| std::ptr::eq(top.decl, decl));
                    if !registered {
                        continue;
                    }
                    match &decl.value {
                        DeclValue::Const(_) | DeclValue::Instance(_) => {
                            self.force(Node::Const(pkg, name));
                        }
                        DeclValue::Schema(schema) => {
                            for (i, field) in schema.fields.iter().enumerate() {
                                if field.default.is_some() {
                                    self.force(Node::Default(pkg, name, i));
                                }
                            }
                        }
                        DeclValue::Struct(of) => {
                            for (i, field) in of.fields.iter().enumerate() {
                                if field.default.is_some() {
                                    self.force(Node::FieldDefault(pkg, name, i));
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Evaluates local constant `id` (§4.4), in its own block's scope.
    pub(crate) fn force_local(&mut self, id: usize) {
        self.force(Node::Local(id));
    }

    /// Evaluates each default of local struct `id` (§4.4), in its own block's scope.
    pub(crate) fn force_local_defaults(&mut self, id: usize) {
        let DeclValue::Struct(of) = &self.locals[id].decl.value else {
            return;
        };
        for (i, field) in of.fields.iter().enumerate() {
            if field.default.is_some() {
                self.force(Node::LocalFieldDefault(id, i));
            }
        }
    }

    /// The value field `index` of struct `decl`, of package `pkg`, holds where a literal
    /// read in `file` leaves it out (§2.5): its default, read from the memo, or `nil` for a
    /// `T?`. `None` for a field that may not be left out, and for one whose default has no
    /// value, which is reported where it is declared.
    fn left_out(
        &mut self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
        index: usize,
    ) -> Option<Value> {
        let DeclValue::Struct(of) = &decl.value else {
            return None;
        };
        let field = of.fields.get(index)?;
        if field.default.is_none() {
            return field.may_be_left_out().then_some(Value::Nil);
        }
        let node = match self.local_id(file, decl) {
            Some(id) => Node::LocalFieldDefault(id, index),
            None => Node::FieldDefault(pkg, &decl.name.name, index),
        };
        self.read(node)
    }

    /// The file, field and block scope of struct-field-default `node`; `None` for any
    /// other node, and for one that names no field.
    fn struct_field(&self, node: Node<'p>) -> Option<(FileId, &'p ast::FieldDecl, Option<usize>)> {
        let (file, decl, index, scope) = match node {
            Node::FieldDefault(pkg, name, index) => {
                let top = &self.tables[pkg][name];
                (top.file, top.decl, index, None)
            }
            Node::LocalFieldDefault(id, index) => {
                let site = &self.locals[id];
                (site.file, site.decl, index, Some(site.scope))
            }
            _ => return None,
        };
        match &decl.value {
            DeclValue::Struct(of) => Some((file, of.fields.get(index)?, scope)),
            _ => None,
        }
    }

    /// The value of `node`, read by the node being evaluated, which pays its whole size
    /// before it is copied, against its own value's bound and then the load's (§4.1): a
    /// read past either copies nothing and fails silently. The reader reports its own
    /// value's bound, and the load's only when this read crossed it from under it.
    fn read(&mut self, node: Node<'p>) -> Option<Value> {
        self.force(node);
        let Some(State::Done(Some((value, size)))) = self.memo.states.get(&node) else {
            return None;
        };
        let charge = &mut self.memo.charge;
        charge.copied = charge.copied.plus(*size);
        if charge.copied.over().is_some() {
            return None;
        }
        match self.memo.reads.charge(*size) {
            Charged::Fits => Some(value.clone()),
            Charged::Crossed(over) => {
                charge.crossed = Some(over);
                None
            }
            Charged::Past => None,
        }
    }

    /// Evaluates `root`, memoized. What it reads is forced first, depth first, on a work
    /// stack rather than one native frame per link, so a chain of any length evaluates
    /// in constant stack. Every node being forced is on the memo's stack, as it would be
    /// under native recursion, so a cycle is found where it would be.
    fn force(&mut self, root: Node<'p>) {
        match self.memo.states.get(&root) {
            Some(State::Done(_)) => return,
            Some(State::Forcing) => {
                self.cycle(root, &[]);
                return;
            }
            None => {}
        }
        self.enter(root, Vec::new());
        let mut frames = vec![(root, self.deps(root), 0)];
        while let Some((node, deps, next)) = frames.last_mut() {
            if let Some((dep, via)) = deps.get_mut(*next) {
                *next += 1;
                let (dep, via) = (*dep, std::mem::take(via));
                match self.memo.states.get(&dep) {
                    None => {
                        self.enter(dep, via);
                        frames.push((dep, self.deps(dep), 0));
                    }
                    // A dep a proc reads being forced is a cycle, reported here, as the proc
                    // may read it in a branch that does not run (§5.2). Any other is a cycle
                    // evaluating the reader reports.
                    Some(State::Forcing) if !via.is_empty() => self.cycle(dep, &via),
                    Some(_) => {}
                }
                continue;
            }
            let node = *node;
            frames.pop();
            // A dep forced lazily inside counts its own reads, not this node's.
            let outer = std::mem::take(&mut self.memo.charge);
            let (value, shape) = self.eval_node(node);
            let charge = std::mem::replace(&mut self.memo.charge, outer);
            let value = self.bounded(node, value, charge);
            if !matches!(shape, Shape::Other) {
                self.memo.shapes.insert(node, shape);
            }
            self.done(node, value);
        }
    }

    /// `node`'s value, which read `charge` out of the memo, with its size: none, reported
    /// at `node`, when it or what it read is past a bound, or its read crossed the load's
    /// (§4.1). The depth is checked before the size is walked, so the walk recurses at
    /// most [`MAX_DEPTH`] deep.
    fn bounded(
        &mut self,
        node: Node<'p>,
        value: Option<Value>,
        charge: Charge,
    ) -> Option<(Value, Size)> {
        let (file, span) = self.node_site(node);
        let fault = if let Some(over) = charge.copied.over() {
            value_too_large(span, over, Bound::Value)
        } else if let Some(over) = charge.crossed {
            value_too_large(span, over, Bound::Reads)
        } else {
            let value = value?;
            if nests_deeper(&value, MAX_DEPTH) {
                value_too_deep(span)
            } else {
                let mut size = Size::default();
                match measure(&value, &mut size) {
                    Ok(()) => return Some((value, size)),
                    Err(over) => value_too_large(span, over, Bound::Value),
                }
            }
        };
        self.push(file, fault);
        None
    }

    /// Starts `node`'s evaluation, read through the procs `via`.
    fn enter(&mut self, node: Node<'p>, via: Vec<run::ProcAt<'p>>) {
        self.memo.stack.push(Stacked { node, via });
        self.memo.states.insert(node, State::Forcing);
    }

    /// The nodes `node`'s value reads, in the order evaluating it reads them, looked up
    /// where it is evaluated without recording a use: evaluating it records them. Then, for
    /// a top-level constant, what the procs it calls read, each with the procs it is read
    /// through.
    fn deps(&mut self, node: Node<'p>) -> Vec<(Node<'p>, Vec<run::ProcAt<'p>>)> {
        let (file, exprs, scope): (_, Vec<&'p Expr>, _) = match node {
            Node::Const(pkg, name) => {
                let top = &self.tables[pkg][name];
                match &top.decl.value {
                    DeclValue::Const(expr) => (top.file, vec![expr], None),
                    // A struct's body is read as a constant's value is, each value written.
                    DeclValue::Instance(instance)
                        if self.struct_body(top.file, instance) == BodyHeader::Constant =>
                    {
                        let values = instance.body.settings.iter();
                        let values = values.filter_map(|setting| match &setting.value {
                            SettingValue::Expr(expr) => Some(expr),
                            _ => None,
                        });
                        (top.file, values.collect(), None)
                    }
                    // A schema's instance's fields are evaluated as its schema takes them.
                    _ => return Vec::new(),
                }
            }
            Node::Default(pkg, name, index) => {
                let file = self.tables[pkg][name].file;
                let field = self.schema_field(pkg, name, index);
                match field.and_then(|f| f.default.as_ref()) {
                    Some(expr) => (file, vec![expr], None),
                    None => return Vec::new(),
                }
            }
            Node::Local(id) => {
                let site = &self.locals[id];
                match &site.decl.value {
                    DeclValue::Const(expr) => (site.file, vec![expr], Some(site.scope)),
                    _ => return Vec::new(),
                }
            }
            Node::FieldDefault(..) | Node::LocalFieldDefault(..) => match self.struct_field(node) {
                Some((file, field, scope)) => match &field.default {
                    Some(expr) => (file, vec![expr], scope),
                    None => return Vec::new(),
                },
                None => return Vec::new(),
            },
        };
        let mut found = Vec::new();
        for expr in &exprs {
            reads(expr, &mut found);
        }
        let outer = std::mem::replace(&mut self.scope, scope);
        let mut deps: Vec<_> = found
            .iter()
            .filter(|read| read.name != "_")
            .filter_map(|read| match self.lookup(file, read.name)? {
                Target::Decl { pkg, decl } => self.const_node(file, pkg, decl),
                Target::Package(pkg) => {
                    let key = member_key(read.member?);
                    let top = self.member_top(file, pkg, &key)?;
                    self.const_node(file, pkg, top.decl)
                }
                _ => None,
            })
            .map(|dep| (dep, Vec::new()))
            .collect();
        // What a local constant's call reads is top-level, done before the walk forces it.
        if let Node::Const(..) = node {
            for expr in exprs {
                deps.extend(self.call_deps(file, expr));
            }
        }
        self.scope = outer;
        deps
    }

    /// `node`'s value and its shape, evaluated where it is declared. Every node it reads
    /// is forced already, so the shape reads theirs off the memo. A check that only types
    /// gives it no value.
    fn eval_node(&mut self, node: Node<'p>) -> (Option<Value>, Shape<'p>) {
        let (value, shape) = self.eval_node_walk(node);
        (value.filter(|_| self.opts.evaluation.computes()), shape)
    }

    /// [`eval_node`](Self::eval_node), its value given whether or not values are computed.
    fn eval_node_walk(&mut self, node: Node<'p>) -> (Option<Value>, Shape<'p>) {
        match node {
            Node::Const(pkg, name) => {
                let top = &self.tables[pkg][name];
                let (decl, file) = (top.decl, top.file);
                let cx = Cx {
                    file,
                    local: false,
                    calls: Calls::Nothing,
                    setting: false,
                };
                match &decl.value {
                    DeclValue::Const(expr) => {
                        let cx = Cx {
                            calls: Calls::ProcsAndFallbacks,
                            ..cx
                        };
                        self.at_top(|this| (this.eval(cx, expr), this.expr_shape(cx, expr)))
                    }
                    // A struct's body is a constant's value, read under its load rules; a
                    // header whose types a body cannot give is the resolver's to report.
                    DeclValue::Instance(instance) => {
                        let header = self.struct_body(file, instance);
                        if header == BodyHeader::Refused {
                            return (None, Shape::Other);
                        }
                        let identity = identity(pkg, name);
                        let cx = Cx {
                            calls: if header == BodyHeader::Constant {
                                Calls::ProcsAndFallbacks
                            } else {
                                cx.calls
                            },
                            ..cx
                        };
                        self.at_top(|this| {
                            let value = if header == BodyHeader::Constant {
                                this.eval_body(cx, instance, &identity)
                            } else {
                                this.eval_instance(cx, instance, identity)
                            };
                            let shape = this
                                .decl_named(file, &instance.schema)
                                .map_or(Shape::Other, |(pkg, decl)| {
                                    this.named_shape(file, pkg, decl, ALIAS_DEPTH)
                                });
                            (value, shape)
                        })
                    }
                    _ => (None, Shape::Other),
                }
            }
            Node::Default(pkg, name, index) => {
                let file = self.tables[pkg][name].file;
                let Some(field) = self.schema_field(pkg, name, index) else {
                    return (None, Shape::Other);
                };
                let Some(expr) = &field.default else {
                    return (None, Shape::Other);
                };
                let cx = Cx {
                    file,
                    local: false,
                    calls: Calls::Nothing,
                    setting: false,
                };
                self.at_top(|this| {
                    let value = this.eval(cx, expr);
                    let shape = match &field.ty {
                        Some(ty) => this.type_shape(file, ty),
                        None => this.expr_shape(cx, expr),
                    };
                    (value, shape)
                })
            }
            Node::Local(id) => {
                let site = &self.locals[id];
                let DeclValue::Const(expr) = &site.decl.value else {
                    return (None, Shape::Other);
                };
                let (file, scope) = (site.file, site.scope);
                let cx = Cx {
                    file,
                    local: true,
                    calls: Calls::ProcsAndFallbacks,
                    setting: false,
                };
                let outer = self.scope.replace(scope);
                let value = self.eval(cx, expr);
                let shape = self.expr_shape(cx, expr);
                self.scope = outer;
                (value, shape)
            }
            // A struct field's default, as a schema's is: no call runs in it. A local
            // struct's is evaluated in its block's scope, a top-level one's outside every
            // block.
            Node::FieldDefault(..) | Node::LocalFieldDefault(..) => {
                let Some((file, field, scope)) = self.struct_field(node) else {
                    return (None, Shape::Other);
                };
                let Some(expr) = &field.default else {
                    return (None, Shape::Other);
                };
                let cx = Cx {
                    file,
                    local: scope.is_some(),
                    calls: Calls::Nothing,
                    setting: false,
                };
                // Nothing reads its shape: a member of a struct takes its written type's.
                let evaluate = |this: &mut Self| (this.eval(cx, expr), Shape::Other);
                match scope {
                    Some(scope) => {
                        let outer = self.scope.replace(scope);
                        let out = evaluate(self);
                        self.scope = outer;
                        out
                    }
                    None => self.at_top(evaluate),
                }
            }
        }
    }

    /// The shape of `node`'s value, which reads it first if it is not read yet, as
    /// [`read`](Self::read) does, and copies nothing. A node being forced is on a cycle,
    /// which its value reports, and is [`Shape::Other`].
    fn peek_shape(&mut self, node: Node<'p>) -> Shape<'p> {
        match self.memo.states.get(&node) {
            Some(State::Forcing) => return Shape::Other,
            Some(State::Done(_)) => {}
            None => self.force(node),
        }
        self.memo.shapes.get(&node).cloned().unwrap_or(Shape::Other)
    }

    /// The shape of `expr`'s value, read as evaluating it reads it, reporting nothing:
    /// what it does not show, a scalar, an operator, a call, is [`Shape::Other`].
    fn expr_shape(&mut self, cx: Cx, expr: &'p Expr) -> Shape<'p> {
        match &expr.kind {
            ExprKind::Paren(inner) => self.expr_shape(cx, inner),
            ExprKind::List(items) => {
                let item = items.first();
                let item = item.map_or(Shape::Other, |item| self.expr_shape(cx, item));
                Shape::wrapping(item, Shape::List)
            }
            ExprKind::Map(entries) => {
                let entry = entries.first();
                let item = entry.map_or(Shape::Other, |entry| self.expr_shape(cx, &entry.value));
                Shape::wrapping(item, Shape::Map)
            }
            ExprKind::StructLit { name, .. } => self
                .decl_named(cx.file, name)
                .map_or(Shape::Other, |(pkg, decl)| {
                    self.named_shape(cx.file, pkg, decl, ALIAS_DEPTH)
                }),
            // A member's word, which no value of its spelling is in scope to be (§5.2).
            ExprKind::Name(name) if name != "_" && self.unbound_member_word(cx.file, name) => {
                Shape::Enum
            }
            ExprKind::Name(name) if name != "_" => match self.lookup(cx.file, name) {
                Some(Target::Decl { pkg, decl }) => self.decl_shape(cx.file, pkg, decl),
                _ => Shape::Other,
            },
            ExprKind::Field { .. } => self.chain_shape(cx, expr),
            ExprKind::Index { base, .. } => match self.expr_shape(cx, base) {
                Shape::List(item) | Shape::Map(item) => Rc::unwrap_or_clone(item),
                _ => Shape::Other,
            },
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => match self.expr_shape(cx, lhs) {
                Shape::Optional(inner) if !matches!(*inner, Shape::Other) => {
                    Rc::unwrap_or_clone(inner)
                }
                Shape::Optional(_) | Shape::Other => self.expr_shape(cx, rhs),
                left => left,
            },
            _ => Shape::Other,
        }
    }

    /// The shape of field chain `expr`'s value, its root and members looked up as
    /// [`eval_chain`](Self::eval_chain) looks them up: `E.m`, `pkg.E.m` and a plugin's
    /// `leaf.E.m` are an enum's, and `pkg.NAME` is that constant's.
    fn chain_shape(&mut self, cx: Cx, expr: &'p Expr) -> Shape<'p> {
        let (root, members) = flatten(expr);
        let member = members[0].0;
        // An alias of an enum names its members as the enum does (§5.12), a plugin's too.
        let is_enum = |pkg, decl| {
            matches!(self.enum_of(cx.file, pkg, decl).1.value, DeclValue::Enum(_))
                || self.plugin_enum_alias(cx.file, pkg, decl).is_some()
        };
        let (mut shape, used) = match &root.kind {
            ExprKind::Name(name) if name != "_" => match self.lookup(cx.file, name) {
                Some(Target::Package(pkg)) => {
                    let Some(top) = self.member_top(cx.file, pkg, &member_key(member)) else {
                        return Shape::Other;
                    };
                    match top.decl {
                        decl if members.len() > 1 && is_enum(pkg, decl) => (Shape::Enum, 2),
                        decl => (self.decl_shape(cx.file, pkg, decl), 1),
                    }
                }
                Some(Target::Decl { pkg, decl }) if is_enum(pkg, decl) => (Shape::Enum, 1),
                Some(Target::Decl { pkg, decl }) => (self.decl_shape(cx.file, pkg, decl), 0),
                Some(Target::Plugin)
                    if members.len() > 1
                        && self.plugin_declares_enum(cx.file, name, &member_key(member)) =>
                {
                    (Shape::Enum, 2)
                }
                _ => return Shape::Other,
            },
            _ => (self.expr_shape(cx, root), 0),
        };
        for &(member, _) in members.iter().skip(used) {
            shape = self.member_shape(shape, &member_key(member));
        }
        shape
    }

    /// The shape of member `key` of a value of `shape`.
    fn member_shape(&mut self, shape: Shape<'p>, key: &str) -> Shape<'p> {
        match shape {
            Shape::Optional(inner) => self.member_shape(Rc::unwrap_or_clone(inner), key),
            Shape::Map(item) => Rc::unwrap_or_clone(item),
            Shape::Struct(file, decl) => decl
                .fields
                .iter()
                .find(|field| field.name.name == key)
                .and_then(|field| field.ty.as_ref())
                .map_or(Shape::Other, |ty| self.type_shape(file, ty)),
            Shape::Instance(pkg, name) => {
                let DeclValue::Schema(schema) = &self.tables[pkg][name].decl.value else {
                    return Shape::Other;
                };
                schema
                    .fields
                    .iter()
                    .position(|field| field.name.name == key)
                    .and_then(|index| self.field_shape(pkg, name, index))
                    .unwrap_or(Shape::Other)
            }
            Shape::Enum | Shape::List(_) | Shape::Other => Shape::Other,
        }
    }

    /// The shape of the value `decl` of `pkg`, read in `file`: a constant's or an
    /// instance's.
    fn decl_shape(&mut self, file: FileId, pkg: &'p str, decl: &'p ast::Decl) -> Shape<'p> {
        self.const_node(file, pkg, decl)
            .map_or(Shape::Other, |node| self.peek_shape(node))
    }

    /// The shape a field of declared type `ty`, written in `file`, takes a setting in.
    fn type_shape(&self, file: FileId, ty: &'p ast::Type) -> Shape<'p> {
        self.typed_shape(file, ty, ALIAS_DEPTH, &Given::default())
    }

    /// [`type_shape`](Self::type_shape), through at most `aliases` more type aliases, where
    /// `given` holds the types written for the type parameters `ty` may name: an alias
    /// written with its types is the shape of its type with them in place (§5.12), and a
    /// struct written with its types a struct's (§5.8).
    fn typed_shape(
        &self,
        file: FileId,
        ty: &'p ast::Type,
        aliases: usize,
        given: &Given<'p>,
    ) -> Shape<'p> {
        if let Some((at, written, outer)) = given.get(ty) {
            return self.typed_shape(at, written, aliases, &outer);
        }
        match &ty.kind {
            TypeKind::List(item) => {
                Shape::wrapping(self.typed_shape(file, item, aliases, given), Shape::List)
            }
            // A key is written as a name whatever its type, so only the value has a shape.
            TypeKind::Map(_, value) => {
                Shape::wrapping(self.typed_shape(file, value, aliases, given), Shape::Map)
            }
            TypeKind::Optional(inner) => Shape::wrapping(
                self.typed_shape(file, inner, aliases, given),
                Shape::Optional,
            ),
            TypeKind::Named(name) => match self.decl_named(file, name) {
                Some((pkg, decl)) => self.named_shape(file, pkg, decl, aliases),
                // A plugin's enum, `leaf.Enum`, takes its members bare as afkd's own does (§16.3).
                None => match name.segments.as_slice() {
                    [leaf, ty] if self.plugin_declares_enum(file, &leaf.name, &ty.name) => {
                        Shape::Enum
                    }
                    _ => Shape::Other,
                },
            },
            TypeKind::Applied { name, args } => match self.decl_named(file, name) {
                Some((
                    pkg,
                    decl @ ast::Decl {
                        value: DeclValue::Alias(alias),
                        ..
                    },
                )) if !alias.type_params.is_empty() => match aliases.checked_sub(1) {
                    // A local alias is declared in the file that names it.
                    Some(left) => {
                        let at = self.top_file(pkg, decl).unwrap_or(file);
                        let inner = given.taken(&alias.type_params, args, file);
                        self.typed_shape(at, &alias.ty, left, &inner)
                    }
                    None => Shape::Other,
                },
                Some((pkg, decl)) => self.named_shape(file, pkg, decl, aliases),
                None => Shape::Other,
            },
            _ => Shape::Other,
        }
    }

    /// The shape of a value of `decl` of `pkg`, a type named in `file`: an enum, a
    /// struct, a schema's instance, or the shape of the type an alias names, through at
    /// most `aliases` more aliases, so a cycle, which the resolver reports, ends.
    fn named_shape(
        &self,
        file: FileId,
        pkg: &'p str,
        decl: &'p ast::Decl,
        aliases: usize,
    ) -> Shape<'p> {
        let name = decl.name.name.as_str();
        match &decl.value {
            DeclValue::Alias(alias) => match aliases.checked_sub(1) {
                // A local alias is declared in the file that names it.
                Some(left) => {
                    let at = self.top_file(pkg, decl).unwrap_or(file);
                    self.typed_shape(at, &alias.ty, left, &Given::default())
                }
                None => Shape::Other,
            },
            DeclValue::Enum(_) => Shape::Enum,
            DeclValue::Struct(fields) => {
                // A local struct is declared in the file that names it.
                let at = match self.local_id(file, decl) {
                    Some(_) => file,
                    None => self.tables[pkg].get(name).map_or(file, |top| top.file),
                };
                Shape::Struct(at, fields)
            }
            DeclValue::Schema(_) => Shape::Instance(pkg, name),
            _ => Shape::Other,
        }
    }

    /// Whether the provider plugin `file` imports as `leaf` declares an enum `name` (§16.3),
    /// whose members a setting takes bare as it takes afkd's own.
    fn plugin_declares_enum(&self, file: FileId, leaf: &str, name: &str) -> bool {
        self.plugin_schema(file, leaf)
            .is_some_and(|schema| schema.enums.contains_key(name))
    }

    /// The shape field `index` of schema `name` of `pkg` takes a setting in: its type's,
    /// or its default's when it is written `name := default` (§5.11). `None` for a field
    /// with neither, which the parser reports.
    fn field_shape(&mut self, pkg: &'p str, name: &'p str, index: usize) -> Option<Shape<'p>> {
        let file = self.tables[pkg][name].file;
        let field = self.schema_field(pkg, name, index)?;
        match (&field.ty, &field.default) {
            (Some(ty), _) => Some(self.type_shape(file, ty)),
            (None, Some(_)) => Some(self.peek_shape(Node::Default(pkg, name, index))),
            (None, None) => None,
        }
    }

    /// Runs `f` outside every block, where no local definition is in scope: a top-level
    /// constant, forced from a local constant, never sees one.
    fn at_top<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let scope = self.scope.take();
        let out = f(self);
        self.scope = scope;
        out
    }

    /// Ends `node`'s evaluation with `value`, or with none when it is on a cycle.
    fn done(&mut self, node: Node<'p>, value: Option<(Value, Size)>) {
        self.memo.stack.pop();
        let value = value.filter(|_| !self.memo.poisoned.contains(&node));
        self.memo.states.insert(node, State::Done(value));
    }

    /// Reports `node`, being evaluated already and read again through the procs `through`,
    /// as a cycle, once at `node`, and ends every node on it with no value. The chain names
    /// each node on it and each proc a read goes through.
    fn cycle(&mut self, node: Node<'p>, through: &[run::ProcAt<'p>]) {
        let start = self.memo.stack.iter().position(|s| s.node == node);
        let start = start.expect("a node being forced is on the stack");
        let mut names = vec![self.node_name(node)];
        for stacked in &self.memo.stack[start + 1..] {
            names.extend(stacked.via.iter().map(|&proc| self.proc_identity(proc)));
            names.push(self.node_name(stacked.node));
        }
        names.extend(through.iter().map(|&proc| self.proc_identity(proc)));
        names.push(self.node_name(node));
        let chain: Vec<Node<'p>> = self.memo.stack[start..].iter().map(|s| s.node).collect();
        self.memo.poisoned.extend(chain);
        let (file, span) = self.node_site(node);
        self.push(
            file,
            Diagnostic::error(span, format!("constant cycle: {}", names.join(" -> ")))
                .hint("a constant cannot depend on itself"),
        );
    }

    /// How a cycle's chain names `node`: a top-level constant's identity, or a local
    /// constant's name.
    fn node_name(&self, node: Node<'p>) -> String {
        match node {
            Node::Const(pkg, name) => identity(pkg, name),
            Node::Local(id) => self.locals[id].decl.name.name.clone(),
            Node::Default(pkg, name, index) => {
                let field = self.schema_field(pkg, name, index);
                let field = field.map_or("", |f| f.name.name.as_str());
                format!("{}.{field}", identity(pkg, name))
            }
            Node::FieldDefault(pkg, name, _) => {
                let field = self.struct_field(node).map_or("", |(_, f, _)| &f.name.name);
                format!("{}.{field}", identity(pkg, name))
            }
            Node::LocalFieldDefault(id, _) => {
                let field = self.struct_field(node).map_or("", |(_, f, _)| &f.name.name);
                format!("{}.{field}", self.locals[id].decl.name.name)
            }
        }
    }

    /// Field `index` of schema `name` of `pkg`.
    fn schema_field(&self, pkg: &'p str, name: &'p str, index: usize) -> Option<&'p SchemaField> {
        match &self.tables[pkg][name].decl.value {
            DeclValue::Schema(schema) => schema.fields.get(index),
            _ => None,
        }
    }

    /// Where `node` is declared: its name.
    fn node_site(&self, node: Node<'p>) -> (FileId, Span) {
        match node {
            Node::Const(pkg, name) => {
                let top = &self.tables[pkg][name];
                (top.file, top.span)
            }
            Node::Local(id) => {
                let site = &self.locals[id];
                (site.file, site.decl.name.span)
            }
            Node::Default(pkg, name, index) => {
                let top = &self.tables[pkg][name];
                let span = self
                    .schema_field(pkg, name, index)
                    .map_or(top.span, |f| f.name.span);
                (top.file, span)
            }
            Node::FieldDefault(pkg, name, _) => {
                let top = &self.tables[pkg][name];
                let span = self
                    .struct_field(node)
                    .map_or(top.span, |(_, f, _)| f.name.span);
                (top.file, span)
            }
            Node::LocalFieldDefault(id, _) => {
                let site = &self.locals[id];
                let span = self
                    .struct_field(node)
                    .map_or(site.decl.name.span, |(_, f, _)| f.name.span);
                (site.file, span)
            }
        }
    }

    /// Evaluates `expr`; `None` is an error, reported already or the checker's. A check that
    /// only types walks it all the same, so every name in it resolves and every refusal is
    /// reported, but gives no value, so nothing that needs one is: no index or key missed,
    /// no fallback tripped.
    fn eval(&mut self, cx: Cx, expr: &'p Expr) -> Option<Value> {
        let value = self.eval_walk(cx, expr);
        value.filter(|_| self.opts.evaluation.computes())
    }

    /// [`eval`](Self::eval), its value given whether or not values are computed.
    fn eval_walk(&mut self, cx: Cx, expr: &'p Expr) -> Option<Value> {
        match &expr.kind {
            ExprKind::Paren(inner) => self.eval(cx, inner),
            ExprKind::Field { .. } => self.eval_chain(cx, expr),
            ExprKind::Index { base, index } => self.eval_index(cx, expr.span, base, index),
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => {
                let left = self.eval(cx, lhs);
                let Some((at, args)) = self
                    .fallback_fail(cx.file, rhs)
                    .filter(|_| cx.calls == Calls::ProcsAndFallbacks)
                else {
                    // Both sides are evaluated, so every name in them resolves.
                    let right = self.eval(cx, rhs);
                    return Some(coalesced(left?, right?));
                };
                // A `fail(…)` runs only when the left side gives no value, and fails the load
                // there (§5.2). Its reason is evaluated whatever the left side gives, so every
                // name in it resolves.
                let reasons: Vec<Option<Value>> =
                    args.iter().map(|arg| self.eval(cx, &arg.value)).collect();
                let kept = coalesce_left(left?);
                if kept.is_none() {
                    let reason = match (args, reasons.as_slice()) {
                        ([], _) => Some("failed"),
                        ([arg], [Some(Value::Str(text))]) if arg.name.is_none() => {
                            Some(text.as_str())
                        }
                        // A reason that is not a string, a named one or a second one is the
                        // checker's.
                        _ => None,
                    };
                    if let Some(reason) = reason {
                        self.push(cx.file, fallback_failed(at, reason));
                    }
                }
                kept
            }
            _ => self.eval_value(cx, expr),
        }
    }

    fn eval_value(&mut self, cx: Cx, expr: &'p Expr) -> Option<Value> {
        let span = expr.span;
        match &expr.kind {
            ExprKind::Int(value) => Some(Value::Int(*value)),
            ExprKind::Float(value) => Some(Value::Float(*value)),
            ExprKind::Duration { value, unit } => {
                Some(Value::Duration(unit.literal_millis(*value)))
            }
            ExprKind::Str(lit) => self.interpolate(cx, lit),
            ExprKind::Bool(value) => Some(Value::Bool(*value)),
            ExprKind::Nil => Some(Value::Nil),
            ExprKind::SelfRef => {
                self.push(cx.file, self_outside(span, false));
                None
            }
            ExprKind::Name(name) => self.eval_name(cx, name, span),
            ExprKind::List(items) => {
                let items: Vec<Option<Value>> =
                    items.iter().map(|item| self.eval(cx, item)).collect();
                items
                    .into_iter()
                    .collect::<Option<Vec<_>>>()
                    .map(Value::List)
            }
            ExprKind::Map(entries) => {
                let mut map = Vec::with_capacity(entries.len());
                let mut ok = true;
                for entry in entries {
                    match self.eval(cx, &entry.value) {
                        Some(value) => map.push((entry.key.name.clone(), value)),
                        None => ok = false,
                    }
                }
                ok.then(|| Value::Map(Entries::first_wins(map)))
            }
            ExprKind::StructLit { name, fields, .. } => self.eval_struct(cx, name, fields),
            ExprKind::Unary { op, operand } => {
                let value = self.eval(cx, operand)?;
                self.op_result(cx, span, apply_unary(*op, value))
            }
            ExprKind::Binary { op, lhs, rhs, .. } => {
                let (lhs, rhs) = (self.eval(cx, lhs), self.eval(cx, rhs));
                self.op_result(cx, span, apply_binary(*op, lhs?, rhs?))
            }
            ExprKind::Paren(_) | ExprKind::Field { .. } | ExprKind::Index { .. } => {
                self.eval(cx, expr)
            }
            ExprKind::Call { callee, args } if self.is_std(cx, callee, "env", "get") => {
                self.env_get(cx, args)
            }
            // A word that names a value and a member is neither, reported (§5.2).
            ExprKind::Call { callee, .. }
                if matches!(&callee.kind, ExprKind::Name(name)
                    if self.names_value_and_member(cx.file, callee.span, name)) =>
            {
                None
            }
            ExprKind::Call { callee, args } => match self.member_call(cx, callee) {
                // Every value is evaluated, so every name in them resolves.
                Some(name) => {
                    let values: Vec<Option<Value>> =
                        args.iter().map(|arg| self.eval(cx, &arg.value)).collect();
                    let values = values.into_iter().collect::<Option<Vec<_>>>()?;
                    Some(Value::Member { name, values })
                }
                None if cx.calls != Calls::Nothing => self.load_call(cx, span, callee, args, None),
                // The checker's: `inspect` is only for tests.
                None if self.is_inspect(cx, callee) => None,
                None => self.not_load_time(cx, span, "a call"),
            },
            // An agent is asked while a run goes on, never at load: the call is not known.
            ExprKind::Ask(_) => self.not_load_time(cx, span, "a call"),
            ExprKind::Shell(_) => self.not_load_time(cx, span, "a `$` command"),
            ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_)
            | ExprKind::Proc(_) => self.not_load_time(cx, span, code_word(&expr.kind)),
            // The checker reports a type where a value goes.
            ExprKind::Type(_) | ExprKind::Types(_) | ExprKind::Error => None,
        }
    }

    /// A struct literal `name{ fields }` (§5.8). A constant's value is walked only here,
    /// so its name is checked here too, deduplicated with the code walk's.
    fn eval_struct(&mut self, cx: Cx, name: &QName, fields: &'p [FieldInit]) -> Option<Value> {
        let found = self.literal_struct(cx.file, name);
        // Every field is evaluated, so every name in them resolves.
        let mut written = Vec::with_capacity(fields.len());
        let mut whole = true;
        for field in fields {
            let value = match &field.value.kind {
                // A field alone names something declared, as it does in code (§5.8).
                ExprKind::Name(name)
                    if field.short && !cx.local && !self.declared(cx.file, name) =>
                {
                    let diag = not_declared(field.value.span, name, short_field_hint);
                    self.push(cx.file, diag);
                    None
                }
                _ => self.eval(cx, &field.value),
            };
            match value {
                Some(value) => written.push((field.name.name.clone(), value)),
                None => whole = false,
            }
        }
        // A literal of a plugin's struct takes the default of each field it leaves out (§16.3).
        if let Some(of) = self.plugin_struct(cx.file, name) {
            let count = written.len();
            let written = Entries::first_wins(written);
            return (whole && written.len() == count)
                .then(|| of.filled(written))
                .flatten();
        }
        let (pkg, decl) = found?;
        let DeclValue::Struct(declared) = &decl.value else {
            return None;
        };
        let known = |field: &FieldInit| {
            declared
                .fields
                .iter()
                .any(|d| d.name.name == field.name.name)
        };
        if !whole || !fields.iter().all(known) {
            return None;
        }
        // A field left out holds its default, or `nil` for a `T?`; one that may not be left
        // out leaves the literal with no value, as the checker reports.
        for (index, field) in declared.fields.iter().enumerate() {
            if written.iter().any(|(name, _)| *name == field.name.name) {
                continue;
            }
            let value = self.left_out(cx.file, pkg, decl, index)?;
            written.push((field.name.name.clone(), value));
        }
        // A field set twice is one entry fewer than were written.
        let count = written.len();
        let out = Entries::first_wins(written);
        (out.len() == count && out.len() == declared.fields.len()).then(|| Value::Struct {
            name: identity(pkg, &decl.name.name),
            fields: out,
        })
    }

    /// Instance `instance` (§5.11), of identity `identity`: each written value field
    /// evaluated as its type takes it, each slot written in place the proc
    /// [`slot_identity`] names and each one written as a proc's name that proc, and each
    /// field left out its default, `nil` for a `T?`, or nothing for a slot. Whatever the
    /// settings check reports, an unknown key, a key set twice, a value where a slot
    /// belongs or the reverse, or a required field left out, leaves it with no value,
    /// silently.
    fn eval_instance(
        &mut self,
        cx: Cx,
        instance: &'p InstanceDecl,
        identity: String,
    ) -> Option<Value> {
        let (pkg, decl) = self.decl_named(cx.file, &instance.schema)?;
        let DeclValue::Schema(schema) = &decl.value else {
            return None;
        };
        let name = decl.name.name.as_str();
        let mut fields = BTreeMap::new();
        let mut slots = BTreeMap::new();
        let mut ok = true;
        for setting in &instance.body.settings {
            let key = setting.key.name.as_str();
            let index = schema.fields.iter().position(|f| f.name.name == key);
            let Some(index) =
                index.filter(|_| !fields.contains_key(key) && !slots.contains_key(key))
            else {
                ok = false;
                continue;
            };
            match (&setting.value, schema.fields[index].slot()) {
                (SettingValue::Slot(_), Some(_)) => {
                    slots.insert(key.to_owned(), slot_identity(&identity, key));
                }
                (SettingValue::Expr(expr), Some(_)) => match self.named_proc(cx, expr) {
                    Some(proc) => {
                        slots.insert(key.to_owned(), proc);
                    }
                    None => ok = false,
                },
                (SettingValue::Expr(expr), None) => {
                    let value = self
                        .field_shape(pkg, name, index)
                        .and_then(|shape| self.eval_field(cx, expr, &shape));
                    match value {
                        Some(value) => {
                            fields.insert(key.to_owned(), value);
                        }
                        None => ok = false,
                    }
                }
                // `{ }` is an empty map where a map is wanted, as in any settings body.
                (SettingValue::Block(block), None)
                    if block.stmts.is_empty()
                        && self
                            .field_shape(pkg, name, index)
                            .is_some_and(|shape| shape.takes_map()) =>
                {
                    fields.insert(key.to_owned(), Value::Map(Entries::new()));
                }
                _ => ok = false,
            }
        }
        for (i, field) in schema.fields.iter().enumerate() {
            let key = field.name.name.as_str();
            if field.slot().is_some() || fields.contains_key(key) {
                continue;
            }
            let value = match &field.ty {
                _ if field.default.is_some() => self.read(Node::Default(pkg, name, i)),
                Some(ast::Type {
                    kind: TypeKind::Optional(_),
                    ..
                }) => Some(Value::Nil),
                _ => None,
            };
            match value {
                Some(value) => {
                    fields.insert(key.to_owned(), value);
                }
                None => ok = false,
            }
        }
        ok.then(|| {
            Value::Instance(Box::new(Instance {
                schema: crate::resolve::identity(pkg, name),
                identity,
                fields: fields.into_iter().collect(),
                slots,
            }))
        })
    }

    /// The struct a settings body's header `name`, written in `file`, fills in (§5.3), followed
    /// through its type aliases: its package, declaration and file, with what is given for its
    /// type parameters, each alias's types and the struct's own by what is written for them,
    /// as [`typed_shape`](Self::typed_shape) reads them. `None` for a header that names no
    /// struct, and for an alias in a cycle, which the resolver reports.
    fn body_struct(
        &self,
        file: FileId,
        name: &QName,
    ) -> Option<(&'p str, &'p ast::Decl, FileId, Given<'p>)> {
        let (mut pkg, mut decl) = self.decl_named(file, name)?;
        let mut at = file;
        // The types written for the declaration reached next, where and under what they are
        // written.
        let mut written: Option<(&'p [ast::Type], FileId, Given<'p>)> = None;
        for _ in 0..ALIAS_DEPTH {
            let declared = self.top_file(pkg, decl).unwrap_or(at);
            let (params, ty) = match &decl.value {
                DeclValue::Struct(of) => (of.type_params.as_slice(), None),
                DeclValue::Alias(alias) => (alias.type_params.as_slice(), Some(&alias.ty)),
                _ => return None,
            };
            let given = match &written {
                Some((args, from, outer)) => outer.taken(params, args, *from),
                None => Given::default(),
            };
            let Some(ty) = ty else {
                return Some((pkg, decl, declared, given));
            };
            let (next, args) = match &ty.kind {
                TypeKind::Named(next) => (next, None),
                TypeKind::Applied { name, args } => (&**name, Some(args.as_slice())),
                _ => return None,
            };
            (pkg, decl) = self.decl_named(declared, next)?;
            written = args.map(|args| (args, declared, given));
            at = declared;
        }
        None
    }

    /// Struct body `instance` (§5.3), the value of a constant: a `Value::Struct` as the
    /// literal of the same fields builds. Each written value field is evaluated as its
    /// written type takes it, the types an alias gives it put in, a proc written in place is
    /// the proc [`slot_identity`] of `constant` names, and a field left out holds its default,
    /// or `nil` for a `T?`. Whatever the settings check reports, an unknown key, a key set
    /// twice or a required field left out, leaves it with no value, silently.
    fn eval_body(&mut self, cx: Cx, instance: &'p InstanceDecl, constant: &str) -> Option<Value> {
        let (pkg, decl, at, given) = self.body_struct(cx.file, &instance.schema)?;
        let DeclValue::Struct(declared) = &decl.value else {
            return None;
        };
        let mut written: Vec<(String, Value)> = Vec::new();
        let mut ok = true;
        for setting in &instance.body.settings {
            let key = setting.key.name.as_str();
            let field = declared.fields.iter().find(|f| f.name.name == key);
            let field = field.filter(|_| !written.iter().any(|(name, _)| name == key));
            let Some(field) = field else {
                ok = false;
                continue;
            };
            let shape = match (&field.ty, &field.default) {
                (Some(ty), _) => self.typed_shape(at, ty, ALIAS_DEPTH, &given),
                (None, Some(default)) => {
                    let in_struct = Cx { file: at, ..cx };
                    self.expr_shape(in_struct, default)
                }
                (None, None) => Shape::Other,
            };
            let value = match &setting.value {
                SettingValue::Slot(_) => {
                    Some(Value::Proc(ProcRef::Named(slot_identity(constant, key))))
                }
                SettingValue::Expr(expr) => self.eval_field(cx, expr, &shape),
                // `{ }` is an empty map where a map is wanted, as in any settings body.
                SettingValue::Block(block) if block.stmts.is_empty() && shape.takes_map() => {
                    Some(Value::Map(Entries::new()))
                }
                _ => None,
            };
            match value {
                Some(value) => written.push((key.to_owned(), value)),
                None => ok = false,
            }
        }
        if !ok {
            return None;
        }
        // A field left out holds its default, or `nil` for a `T?`; one that may not be left
        // out leaves the body with no value, as the checker reports.
        for (index, field) in declared.fields.iter().enumerate() {
            if written.iter().any(|(name, _)| *name == field.name.name) {
                continue;
            }
            let value = self.left_out(cx.file, pkg, decl, index)?;
            written.push((field.name.name.clone(), value));
        }
        Some(Value::Struct {
            name: identity(pkg, &decl.name.name),
            fields: Entries::first_wins(written),
        })
    }

    /// The identity of the top-level proc `expr` names, bare or through its package, as
    /// the slot it is written for is that proc (§5.11): `first_host`, `deploy.pick`.
    /// `None` for anything else, which the settings check reports.
    fn named_proc(&mut self, cx: Cx, expr: &'p Expr) -> Option<String> {
        let (root, members) = flatten(expr);
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        let (pkg, decl) = match (
            self.lookup_at(cx.file, name, root.span)?,
            members.as_slice(),
        ) {
            (Target::Decl { pkg, decl }, []) => (pkg, decl),
            (Target::Package(pkg), [(member, _)]) => {
                (pkg, self.tables[pkg].get(member_key(member).as_str())?.decl)
            }
            _ => return None,
        };
        if !matches!(decl.value, DeclValue::Proc(_)) {
            return None;
        }
        match self.decl_value(cx, expr.span, pkg, decl)? {
            Value::Proc(ProcRef::Named(identity)) => Some(identity),
            _ => None,
        }
    }

    /// `expr`, the value an instance writes for a field of shape `shape`, as a settings
    /// body takes it (§4.3): a bare word of an enum field is that member, and any other
    /// value of it, a constant's name included, is evaluated as code reads it (§5.2); a
    /// bare word that names nothing is the settings check's to report, a lone value of a
    /// list field is the list of it, a value that already is a list is that list, a map
    /// field's entry values are each as its item takes them, and `nil` for a `list[T]?`
    /// field is `nil`.
    fn eval_field(&mut self, cx: Cx, expr: &'p Expr, shape: &Shape<'p>) -> Option<Value> {
        let (shape, optional) = match shape {
            Shape::Optional(inner) => (&**inner, true),
            _ => (shape, false),
        };
        match (shape, &expr.kind) {
            (Shape::List(item), ExprKind::List(items)) => {
                let items: Vec<Option<Value>> = items
                    .iter()
                    .map(|value| self.eval_field(cx, value, item))
                    .collect();
                items.into_iter().collect::<Option<_>>().map(Value::List)
            }
            // A lone item is the list of it; a value that already is a list is that list,
            // at every level, as the settings check takes it (schema.rs).
            (Shape::List(item), _) => match self.eval_field(cx, expr, item)? {
                list @ Value::List(_) => Some(list),
                Value::Nil if optional => Some(Value::Nil),
                one => Some(Value::List(vec![one])),
            },
            (Shape::Map(item), ExprKind::Map(entries)) => {
                let mut map = Vec::with_capacity(entries.len());
                let mut ok = true;
                for entry in entries {
                    match self.eval_field(cx, &entry.value, item) {
                        Some(value) => map.push((entry.key.name.clone(), value)),
                        None => ok = false,
                    }
                }
                ok.then(|| Value::Map(Entries::first_wins(map)))
            }
            // A word that names a value and a member is neither, reported (§5.2).
            (Shape::Enum, ExprKind::Name(word))
                if self.names_value_and_member(cx.file, expr.span, word) =>
            {
                None
            }
            // The checker reports a word that is not one of the enum's members.
            (Shape::Enum, ExprKind::Name(word)) if !self.names_constant(cx.file, word) => {
                Some(Value::Str(word.clone()))
            }
            // A member's word of an enum a std package or a plugin declares, which no shape
            // names (§5.2); the checker judges its enum.
            (_, ExprKind::Name(word)) if word != "_" && self.unbound_member_word(cx.file, word) => {
                Some(Value::Str(word.clone()))
            }
            (_, ExprKind::Name(word)) if word != "_" && self.lookup(cx.file, word).is_none() => {
                None
            }
            _ => self.eval(cx, expr),
        }
    }

    /// Whether bare `name`, read from `file`, names a constant: a member is `Ada_Case` and
    /// a constant `UPPER_SNAKE` (§1.5), so a name that is a member never is, and a member
    /// sharing another definition's name, such as an instance's, stays the member.
    fn names_constant(&self, file: FileId, name: &str) -> bool {
        matches!(
            self.lookup(file, name),
            Some(Target::Decl { decl, .. }) if matches!(decl.value, DeclValue::Const(_))
        )
    }

    /// Whether `name`, read in `file`, names nothing, or only a type, and is spelled as a
    /// member some enum the file sees has, or as a result's `Ok` or `Err` (§5.2): the word a
    /// bare member is at load, whose enum the checker alone judges.
    pub(crate) fn unbound_member_word(&self, file: FileId, name: &str) -> bool {
        let unbound = match self.lookup(file, name) {
            None => true,
            Some(Target::Decl { decl, .. }) => matches!(
                decl.value,
                DeclValue::Struct(_)
                    | DeclValue::Enum(_)
                    | DeclValue::Schema(_)
                    | DeclValue::Alias(_)
            ),
            Some(_) => false,
        };
        unbound && self.member_word(file, name)
    }

    /// Reports `name`, read at `span` in `file`, when it names a value, a constant, instance,
    /// proc or definition, and is also spelled as a member of an enum the file sees: a word
    /// at load is not guessed to be either (§5.2). Whether it was reported.
    fn names_value_and_member(&mut self, file: FileId, span: Span, name: &str) -> bool {
        // Every member is cased as a type (§1.5), so no value spelled otherwise is one's word.
        if !crate::naming::is_type_cased(name) {
            return false;
        }
        let Some(Target::Decl { pkg, decl }) = self.lookup(file, name) else {
            return false;
        };
        let noun = match &decl.value {
            DeclValue::Const(_) => "constant",
            // A struct's body is a constant, as its literal makes; a schema's an instance.
            DeclValue::Instance(instance) => {
                let body = self
                    .top_file(pkg, decl)
                    .is_some_and(|top| self.struct_body(top, instance) != BodyHeader::Instance);
                if body {
                    "constant"
                } else {
                    "instance"
                }
            }
            DeclValue::Proc(_) => "proc",
            DeclValue::Def(def) => def.kind.as_str(),
            _ => return false,
        };
        let Some(ty) = self.enums_with_member(file, name).into_iter().next() else {
            return false;
        };
        self.push(
            file,
            Diagnostic::error(
                span,
                format!("\"{name}\" could be the {noun} {name} or the member {ty}.{name}"),
            )
            .hint(format!(
                "write {ty}.{name} for the member, or rename the {noun}"
            )),
        );
        true
    }

    /// The member `callee` names when the call it is the callee of builds an enum's member
    /// (§5.2): a bare `Member`, `Enum.Member` or `pkg.Enum.Member`. Whether the enum has it,
    /// and whether it carries values, is the checker's. `Ok(…)` and `Err(…)` build a result,
    /// which no constant holds.
    fn member_call(&self, cx: Cx, callee: &Expr) -> Option<String> {
        let (root, members) = flatten(callee);
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        if members.is_empty() {
            return (result_member(name).is_none() && self.unbound_member_word(cx.file, name))
                .then(|| name.clone());
        }
        let is_enum = |decl: &ast::Decl| matches!(decl.value, DeclValue::Enum(_));
        // An alias of an enum builds its members as the enum does (§5.12).
        let target = self.enum_target(cx.file, self.lookup(cx.file, name));
        match (target?, members.as_slice()) {
            (Target::Decl { decl, .. }, [(member, _)]) if is_enum(decl) => Some(member_key(member)),
            (Target::Package(pkg), [(ty, _), (member, _)]) => {
                let top = self.tables[pkg].get(member_key(ty).as_str())?;
                is_enum(self.enum_of(cx.file, pkg, top.decl).1).then(|| member_key(member))
            }
            _ => None,
        }
    }

    /// Whether `callee` is function `name` of std package `ns`, `env.get` or `fn.partial`,
    /// through whatever name the file binds the package as.
    fn is_std(&mut self, cx: Cx, callee: &Expr, ns: &str, name: &str) -> bool {
        let ExprKind::Field {
            base,
            member: Member::Name(member),
        } = &callee.kind
        else {
            return false;
        };
        match &base.kind {
            ExprKind::Name(root) if root != "_" && member.name == name => matches!(
                self.lookup_at(cx.file, root, base.span),
                Some(Target::Std(found)) if found == ns
            ),
            _ => false,
        }
    }

    /// Whether `callee` is the prelude's `inspect`, which only a test may call (§3.8).
    fn is_inspect(&mut self, cx: Cx, callee: &Expr) -> bool {
        matches!(
            &callee.kind,
            ExprKind::Name(name) if name == "inspect"
                && matches!(
                    self.lookup_at(cx.file, name, callee.span),
                    Some(Target::Prelude("inspect"))
                )
        )
    }

    /// `env.get(name)` (§14.6): the variable, read as it is evaluated, which in a
    /// constant is at load; `nil` when it is unset. A check that only types reads none.
    fn env_get(&mut self, cx: Cx, args: &'p [Arg]) -> Option<Value> {
        // Arguments that do not bind are the checker's.
        let [arg] = args else {
            return None;
        };
        if arg.name.as_ref().is_some_and(|name| name.name != "name") {
            return None;
        }
        // So is a name that is not a string.
        let Value::Str(var) = self.eval(cx, &arg.value)? else {
            return None;
        };
        if !self.opts.evaluation.computes() {
            return None;
        }
        Some((self.opts.env)(&var).map_or(Value::Nil, Value::Str))
    }

    /// Reports each part of `expr` that is not known at load: a call other than
    /// `env.get(…)`, or a `$` command. `expr` is an argument of the call that makes an agent
    /// declared with `::` in `file`, a constant (§4.1, §9.1), in a block when `local`; its
    /// names are the code walk's, and its value the checker's.
    pub(crate) fn agent_arg(&mut self, file: FileId, local: bool, expr: &'p Expr) {
        let cx = Cx {
            file,
            local,
            calls: Calls::Nothing,
            setting: false,
        };
        match &expr.kind {
            // An `fn.partial` of load-time values is one too (§8.6), which a `~tools` takes
            // (§9.8).
            ExprKind::Call { callee, args }
                if self.is_std(cx, callee, "env", "get")
                    || self.is_std(cx, callee, "fn", "partial") =>
            {
                for arg in args {
                    self.agent_arg(file, local, &arg.value);
                }
            }
            // The checker's: `inspect` is only for tests.
            ExprKind::Call { callee, .. } if self.is_inspect(cx, callee) => {}
            ExprKind::Call { .. } | ExprKind::Ask(_) => {
                self.not_load_time(cx, expr.span, "a call");
            }
            ExprKind::Shell(_) => {
                self.not_load_time(cx, expr.span, "a `$` command");
            }
            ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_)
            | ExprKind::Proc(_) => {
                self.not_load_time(cx, expr.span, code_word(&expr.kind));
            }
            ExprKind::Paren(inner)
            | ExprKind::Unary { operand: inner, .. }
            | ExprKind::Field { base: inner, .. } => self.agent_arg(file, local, inner),
            ExprKind::Binary { lhs, rhs, .. }
            | ExprKind::Index {
                base: lhs,
                index: rhs,
            } => {
                self.agent_arg(file, local, lhs);
                self.agent_arg(file, local, rhs);
            }
            ExprKind::List(items) => {
                for item in items {
                    self.agent_arg(file, local, item);
                }
            }
            ExprKind::Map(entries) => {
                for entry in entries {
                    self.agent_arg(file, local, &entry.value);
                }
            }
            ExprKind::StructLit { fields, .. } => {
                for field in fields {
                    self.agent_arg(file, local, &field.value);
                }
            }
            ExprKind::Str(lit) => {
                for part in &lit.parts {
                    if let StrPart::Interp(inner) = part {
                        self.agent_arg(file, local, inner);
                    }
                }
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Bool(_)
            | ExprKind::Nil
            | ExprKind::SelfRef
            | ExprKind::Name(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => {}
        }
    }

    /// Reports `what`, at `span`, as not known at load.
    fn not_load_time(&mut self, cx: Cx, span: Span, what: &str) -> Option<Value> {
        if cx.setting {
            return None;
        }
        self.push(
            cx.file,
            Diagnostic::error(
                span,
                format!("a constant must be known at load: {what} is not"),
            )
            .hint(if cx.calls == Calls::Nothing {
                LOCAL_CONST_HINT
            } else {
                CONST_HINT
            }),
        );
        None
    }

    fn eval_name(&mut self, cx: Cx, name: &str, span: Span) -> Option<Value> {
        if name == "_" {
            self.discard_read(cx.file, span);
            return None;
        }
        let found = self.lookup_at(cx.file, name, span);
        // A word that names nothing, or only a type, and is spelled as a member is that
        // member's word; the checker alone judges its place (§5.2).
        let unbound = match &found {
            None => true,
            Some(Target::Decl { decl, .. }) => matches!(
                decl.value,
                DeclValue::Struct(_)
                    | DeclValue::Enum(_)
                    | DeclValue::Schema(_)
                    | DeclValue::Alias(_)
            ),
            Some(_) => false,
        };
        if unbound && self.member_word(cx.file, name) {
            return Some(Value::Str(name.to_owned()));
        }
        match found {
            Some(Target::Decl { .. }) if self.names_value_and_member(cx.file, span, name) => None,
            // The code walk reports it, saying what a local definition cannot read.
            None if cx.local => None,
            None if name == "run" => {
                self.push(cx.file, unknown_run(span, false));
                None
            }
            None => {
                self.undefined(cx.file, span, name, None, &[]);
                None
            }
            Some(Target::Decl { pkg, decl }) => self.decl_value(cx, span, pkg, decl),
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

    /// The value of `decl` of `pkg`, read as the text at `span`: a constant's, an
    /// instance's or a proc's value; anything else is not known at load.
    fn decl_value(
        &mut self,
        cx: Cx,
        span: Span,
        pkg: &'p str,
        decl: &'p ast::Decl,
    ) -> Option<Value> {
        let written = self.text(cx.file, span);
        match &decl.value {
            DeclValue::Const(_) | DeclValue::Instance(_) => {
                let node = self.const_node(cx.file, pkg, decl)?;
                self.read(node)
            }
            DeclValue::Def(def) => {
                self.not_load_time(cx, span, &format!("{} \"{written}\"", def.kind.as_str()))
            }
            DeclValue::Proc(_) => Some(Value::Proc(self.proc_ref(cx.file, pkg, decl))),
            DeclValue::Struct(_)
            | DeclValue::Enum(_)
            | DeclValue::Schema(_)
            | DeclValue::Alias(_) => {
                self.push(cx.file, type_not_value(span, written, &decl.value));
                None
            }
        }
    }

    /// Proc `decl` of `pkg`, read in `file`, as a value holds it: a local one by where it
    /// is, which the IR builder names.
    fn proc_ref(&self, file: FileId, pkg: &str, decl: &'p ast::Decl) -> ProcRef {
        match self.local_id(file, decl) {
            Some(_) => ProcRef::Local(file, decl.name.span.start),
            None => ProcRef::Named(
                self.main_identity(decl)
                    .unwrap_or_else(|| identity(pkg, &decl.name.name)),
            ),
        }
    }

    /// `fn.partial(p, name=value, …)` in `cx` (§8.6): proc `p`, which the call names
    /// directly, with each value evaluated as a constant's is. `None` for a call the checker
    /// reports.
    fn load_partial(&mut self, cx: Cx, args: &'p [Arg]) -> Option<Value> {
        let (first, rest) = args.split_first()?;
        let proc = self.partial_proc(cx, &first.value);
        // Every value is evaluated, so every name in them resolves.
        let values: Vec<Option<(Option<&str>, Value)>> = rest
            .iter()
            .map(|arg| {
                let value = self.eval(cx, &arg.value);
                Some((Some(arg.name.as_ref()?.name.as_str()), value?))
            })
            .collect();
        // A check that only types calls nothing.
        if first.name.is_some() || !self.opts.evaluation.computes() {
            return None;
        }
        let mut passed = vec![(None, Value::Proc(proc?))];
        passed.extend(values.into_iter().collect::<Option<Vec<_>>>()?);
        call_at_load(Some("fn"), "partial", passed, &self.load_host())?.ok()
    }

    /// The proc `expr`, `fn.partial`'s first argument, names: a proc of the file's package,
    /// local or top-level, or another package's. Anything else is evaluated, so its names
    /// resolve, and is `None`, which the checker reports.
    fn partial_proc(&mut self, cx: Cx, expr: &'p Expr) -> Option<ProcRef> {
        let (root, members) = flatten(expr.unparen());
        let found = match (&root.kind, members.as_slice()) {
            (ExprKind::Name(name), []) => match self.lookup_at(cx.file, name, root.span) {
                Some(Target::Decl { pkg, decl }) => Some((pkg, decl)),
                _ => None,
            },
            (ExprKind::Name(name), [(member, _)]) => {
                match self.lookup_at(cx.file, name, root.span) {
                    Some(Target::Package(pkg)) => self.tables[pkg]
                        .get(member_key(member).as_str())
                        .map(|top| (pkg, top.decl)),
                    _ => None,
                }
            }
            _ => None,
        };
        match found {
            Some((pkg, decl)) if matches!(decl.value, DeclValue::Proc(_)) => {
                Some(self.proc_ref(cx.file, pkg, decl))
            }
            _ => {
                self.eval(cx, expr);
                None
            }
        }
    }

    /// The local definition `decl` is, read in `file`, if it is one.
    fn local_id(&self, file: FileId, decl: &'p ast::Decl) -> Option<usize> {
        self.local_ids
            .get(&(file, decl.name.span.start))
            .copied()
            .filter(|&id| std::ptr::eq(self.locals[id].decl, decl))
    }

    /// The node `decl` of `pkg`, read in `file`, is evaluated as: a local constant's, a
    /// top-level constant's or an instance's. `None` for any other declaration.
    fn const_node(&self, file: FileId, pkg: &'p str, decl: &'p ast::Decl) -> Option<Node<'p>> {
        match &decl.value {
            DeclValue::Const(_) => Some(match self.local_id(file, decl) {
                Some(id) => Node::Local(id),
                None => Node::Const(pkg, &decl.name.name),
            }),
            DeclValue::Instance(_) => Some(Node::Const(pkg, &decl.name.name)),
            _ => None,
        }
    }

    /// A field chain, `a.b.c` (§6.5): a package's member or a constant map's key.
    fn eval_chain(&mut self, cx: Cx, expr: &'p Expr) -> Option<Value> {
        let (root, members) = flatten(expr);
        let member = members[0].0;
        let through = |m: &Member| Span::new(root.span.start, member_span(m).end);
        let (value, used) = match &root.kind {
            ExprKind::Name(name) if name != "_" => {
                // An alias of an enum names its members as the enum does (§5.12).
                let target = self.lookup_root_at(cx.file, name, root.span);
                match self.enum_target(cx.file, target) {
                    Some(Target::Package(pkg)) => {
                        let key = member_key(member);
                        let Some(top) = self.member_top(cx.file, pkg, &key) else {
                            self.unknown_member(cx.file, member_span(member), pkg, &key);
                            return None;
                        };
                        match self.enum_of(cx.file, pkg, top.decl).1 {
                            decl @ ast::Decl {
                                value: DeclValue::Enum(_),
                                ..
                            } if members.len() > 1 => (enum_member(decl, members[1].0)?, 2),
                            // An alias of a plugin's enum, `shared.Prio.Urgent` (§16.3).
                            _ if members.len() > 1
                                && self.plugin_enum_alias(cx.file, pkg, top.decl).is_some() =>
                            {
                                let read =
                                    self.plugin_alias_member(cx.file, pkg, top.decl, members[1].0);
                                (read?, 2)
                            }
                            _ => {
                                let value = self.decl_value(cx, through(member), pkg, top.decl)?;
                                (value, 1)
                            }
                        }
                    }
                    // `env.get` and `env.vars` are functions, not load-time values.
                    Some(Target::Std("env")) if !matches!(member, Member::Name(m) if stdlib::lookup(Some("env"), &m.name).is_some()) =>
                    {
                        // `env.NAME` is the checker's to report (§14.6).
                        return None;
                    }
                    Some(Target::Std(ns))
                        if members.len() > 1
                            && collection::std_enum(
                                ns,
                                &member_key(member),
                                self.program.agents,
                            )
                            .is_some() =>
                    {
                        // A member of an enum the package declares, `claude.Effort.High`, whose
                        // value is its name (§5.2); one it has not is the checker's.
                        let agents = self.program.agents;
                        (std_enum_member(ns, member, members[1].0, agents)?, 2)
                    }
                    Some(Target::Std(ns)) => {
                        let key = member_key(member);
                        let at = member_span(member);
                        let agents = self.program.agents;
                        if let Some(diagnostic) =
                            collection::no_value(through(member), at, ns, name, &key, agents)
                        {
                            self.push(cx.file, diagnostic);
                            return None;
                        }
                        let what = format!("{name}.{key}");
                        return self.not_load_time(cx, through(member), &what);
                    }
                    Some(Target::Plugin) => {
                        let key = member_key(member);
                        let schema = self.plugin_schema(cx.file, name);
                        // A member of an enum the plugin declares, `tracker.Priority.Urgent`,
                        // whose value is its name (§16.3); one it has not is the checker's.
                        if let (Some(e), Some(&(next, _))) =
                            (schema.and_then(|s| s.enums.get(&key)), members.get(1))
                        {
                            let value = member_key(next);
                            if !e.has(&value) {
                                return None;
                            }
                            (Value::Str(value), 2)
                        } else {
                            // One of its enums or structs is a type, which the fault says how
                            // to use.
                            let diagnostic = schema
                                .and_then(|schema| {
                                    check::plugin_type_value(through(member), name, &key, schema)
                                })
                                .unwrap_or_else(|| {
                                    check::no_plugin_value(through(member), name, &key, None)
                                });
                            self.push(cx.file, diagnostic);
                            return None;
                        }
                    }
                    Some(Target::Unknown) => return None,
                    None if self.gone_read(cx.file, name, member, through(member)) => return None,
                    // As the code walk reports it, with the member read off it.
                    None if !cx.local && name != "run" => {
                        let called = match member {
                            Member::Name(called) => Some(called.name.as_str()),
                            Member::Copy { .. } => None,
                        };
                        self.undefined(cx.file, root.span, name, called, &[]);
                        return None;
                    }
                    Some(Target::Decl {
                        decl:
                            decl @ ast::Decl {
                                value: DeclValue::Enum(_),
                                ..
                            },
                        ..
                    }) => (enum_member(decl, member)?, 1),
                    // An alias of a plugin's enum, `Prio.Urgent` (§16.3); a member it has not
                    // is the checker's.
                    Some(Target::Decl { pkg, decl })
                        if self.plugin_enum_alias(cx.file, pkg, decl).is_some() =>
                    {
                        (self.plugin_alias_member(cx.file, pkg, decl, member)?, 1)
                    }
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
            let mut entries = match value {
                Value::Map(entries) => entries,
                // A struct's missing field is the checker's, and a std error's (§5.4).
                Value::Struct { mut fields, .. } | Value::Error(mut fields) => {
                    value = fields.remove(&member_key(member))?;
                    continue;
                }
                // So is an instance's, and a slot read as a value.
                Value::Instance(instance) => {
                    value = instance.fields.get(&member_key(member))?.clone();
                    continue;
                }
                // A field of anything else is the checker's.
                _ => return None,
            };
            let key = member_key(member);
            value = match entries.remove(&key) {
                Some(value) => value,
                // Off a value that is not a constant the key is read as in a run.
                None if !constant => return Some(Value::Nil),
                None => {
                    let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                    // The root is shown without the parentheses around it, as a part
                    // further along is.
                    let base_span = if i == 0 {
                        root.unparen().span
                    } else {
                        base_span
                    };
                    self.missing_key(cx, base_span, member_span(member), &key, &keys);
                    return None;
                }
            };
        }
        Some(value)
    }

    /// `base[index]` (§6.5): a list item or a map entry.
    fn eval_index(&mut self, cx: Cx, span: Span, base: &'p Expr, index: &'p Expr) -> Option<Value> {
        if let ExprKind::Name(name) = &base.kind {
            let target = if name == "_" {
                None
            } else {
                self.lookup_at(cx.file, name, base.span)
            };
            match target {
                // `env[…]` is the checker's to report: a variable is read with
                // `env.get(…)` (§14.6).
                Some(Target::Std("env")) => {
                    self.eval(cx, index);
                    return None;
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
                if let Some(item) = usize::try_from(at).ok().and_then(|i| items.get(i)) {
                    Some(item.clone())
                } else {
                    let noun = if items.len() == 1 { "item" } else { "items" };
                    let hint = match items.len() {
                        0 => "the list is empty".to_owned(),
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
            (Some(Value::Map(mut entries)), Some(Value::Str(key))) => match entries.remove(&key) {
                Some(value) => Some(value),
                // A computed key, or one off a value that is not a constant, reads `nil`,
                // as in a run.
                None if base.literal_path_root().is_none() || index.literal_key().is_none() => {
                    Some(Value::Nil)
                }
                None => {
                    let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                    let (base, index) = (base.unparen(), index.unparen());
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
    fn missing_key(&mut self, cx: Cx, base_span: Span, span: Span, key: &str, keys: &[&str]) {
        let shown = self.text(cx.file, base_span);
        let diag = missing_key(shown, span, key, keys);
        self.push(cx.file, diag);
    }

    /// A string's interpolations, folded into its text (§2.6).
    fn interpolate(&mut self, cx: Cx, lit: &'p StrLit) -> Option<Value> {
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

    /// An operator's result, its fault reported at `span`.
    fn op_result(
        &mut self,
        cx: Cx,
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
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Overflow(what) => what,
            Self::DivZero => "division by zero",
        }
    }
}

impl fmt::Display for OpFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for OpFault {}

/// `op value` (§6.2). `Ok(None)` is an operand of the wrong type, which is the
/// checker's. The engine's evaluator applies the same function at run time, so the two
/// cannot disagree.
///
/// # Errors
///
/// Returns [`OpFault::Overflow`] when the result does not fit.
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
/// which is the checker's, two lists and two strings included (§3.2): a string is built
/// with `#{…}`, never with `+`. The engine's evaluator applies the
/// same function to data at run time, so the two cannot disagree.
///
/// # Errors
///
/// Returns [`OpFault::DivZero`] for a division by zero, and [`OpFault::Overflow`] when the result
/// does not fit.
pub fn apply_binary(op: BinaryOp, lhs: Value, rhs: Value) -> Result<Option<Value>, OpFault> {
    use Value::{Bool, Duration, Float, Int, Str};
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
        // `nil` equals only `nil` (§6.3); no other operator takes it.
        (BinaryOp::Eq | BinaryOp::Ne, a, b) if a == Value::Nil || b == Value::Nil => {
            Bool((a == b) == (op == BinaryOp::Eq))
        }
        // A member that carries nothing is its name, and never equals one that carries
        // values (§5.2), of the one enum the checker sees both are.
        (BinaryOp::Eq | BinaryOp::Ne, Str(_), Value::Member { .. })
        | (BinaryOp::Eq | BinaryOp::Ne, Value::Member { .. }, Str(_)) => Bool(op == BinaryOp::Ne),
        // Two times compare by their second alone, in all six comparisons: the text a
        // time carries is a reading of it, so a time with text equals one without.
        (
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge,
            Value::Time { unix: a, .. },
            Value::Time { unix: b, .. },
        ) => Bool(match op {
            BinaryOp::Eq => a == b,
            BinaryOp::Ne => a != b,
            BinaryOp::Lt => a < b,
            BinaryOp::Le => a <= b,
            BinaryOp::Gt => a > b,
            _ => a >= b,
        }),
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
        (BinaryOp::And, Bool(a), Bool(b)) => Bool(a && b),
        (BinaryOp::Or, Bool(a), Bool(b)) => Bool(a || b),
        // Another pairing is the checker's.
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// `expr`'s value at load when it is built from literals: a literal, a negated one, an
/// interpolated string, a list or map of them, parentheses, and a `??` whose left side is
/// known, which gives what the evaluator and the IR builder load (§6.4): a result's `Ok`
/// value, the right side for `nil` and a result's `Err`, and the left side otherwise.
/// Every other expression is `leaf`'s to value. The settings check and a settings-only file
/// read values this way; neither reports what has no value.
pub(crate) fn load_time_value(expr: &Expr, leaf: &dyn Fn(&Expr) -> Option<Value>) -> Option<Value> {
    let value = |expr: &Expr| load_time_value(expr, leaf);
    Some(match &expr.kind {
        ExprKind::Int(n) => Value::Int(*n),
        ExprKind::Float(n) => Value::Float(*n),
        ExprKind::Duration { value, unit } => {
            Value::Duration(i64::try_from(value.checked_mul(unit.millis())?).ok()?)
        }
        ExprKind::Bool(b) => Value::Bool(*b),
        ExprKind::Str(lit) => {
            let mut text = String::new();
            for part in &lit.parts {
                match part {
                    StrPart::Text(part) => text.push_str(part),
                    StrPart::Interp(inner) => text.push_str(&value(inner)?.interp_text()?),
                }
            }
            Value::Str(text)
        }
        ExprKind::Paren(inner) => value(inner)?,
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => match value(operand)? {
            Value::Int(n) => Value::Int(n.checked_neg()?),
            Value::Float(n) => Value::Float(Float::new(-n.get())?),
            Value::Duration(ms) => Value::Duration(ms.checked_neg()?),
            _ => return None,
        },
        ExprKind::List(items) => Value::List(items.iter().map(value).collect::<Option<_>>()?),
        ExprKind::Map(entries) => Value::Map(
            entries
                .iter()
                .map(|e| Some((e.key.name.clone(), value(&e.value)?)))
                .collect::<Option<_>>()?,
        ),
        // The right side is read only when the left gives no value, so a `fail(…)` there,
        // which has none, does not hide a left side that has one.
        ExprKind::Binary {
            op: BinaryOp::Coalesce,
            lhs,
            rhs,
            ..
        } => match coalesce_left(value(lhs)?) {
            Some(left) => left,
            None => value(rhs)?,
        },
        _ => return leaf(expr),
    })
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

/// "nesting deeper than [`MAX_DEPTH`]" at `span`, a constant whose value or type nests
/// past the bound; the checker reports a type that crosses it alone with the same error.
pub(crate) fn value_too_deep(span: Span) -> Diagnostic {
    Diagnostic::error(span, format!("nesting deeper than {MAX_DEPTH}")).hint(format!(
        "lists, maps, structs and instances nest at most {MAX_DEPTH} deep in a constant's \
         value and in its type"
    ))
}

/// "constants read more than …" at `span`, a read in code or a setting that took the
/// load's reads past [`MAX_READ_VALUES`] values or [`MAX_READ_TEXT`] bytes of text.
pub(crate) fn reads_too_large(span: Span, over: Over) -> Diagnostic {
    value_too_large(span, over, Bound::Reads)
}

/// "value larger than …" at `span`, a constant whose value, or what it reads, is past
/// [`MAX_VALUES`] values or [`MAX_TEXT`] bytes of text; or, for [`Bound::Reads`],
/// "constants read more than …", the constant whose read took the load's reads past
/// [`MAX_READ_VALUES`] values or [`MAX_READ_TEXT`] bytes of text.
fn value_too_large(span: Span, over: Over, bound: Bound) -> Diagnostic {
    let message = match (bound, over) {
        (Bound::Value, Over::Values) => format!("value larger than {MAX_VALUES} values"),
        (Bound::Value, Over::Text) => format!("value larger than {} MiB of text", MAX_TEXT >> 20),
        (Bound::Reads, Over::Values) => {
            format!("constants read more than {MAX_READ_VALUES} values in all")
        }
        (Bound::Reads, Over::Text) => {
            format!(
                "constants read more than {} MiB of text in all",
                MAX_READ_TEXT >> 20
            )
        }
    };
    let hint = match bound {
        Bound::Value => format!(
            "a constant's value holds at most {MAX_VALUES} values and {} MiB of text, and \
             each constant it reads counts whole",
            MAX_TEXT >> 20
        ),
        Bound::Reads => format!(
            "the constants of a load read at most {MAX_READ_VALUES} values and {} MiB of \
             text in all, and each read counts the constant it reads whole",
            MAX_READ_TEXT >> 20
        ),
    };
    Diagnostic::error(span, message).hint(hint)
}

/// Adds `value`'s size to `size`, stopping at the first bound it passes. Recurses as
/// deep as `value` nests, so a value is measured once its depth is known to be bounded.
fn measure(value: &Value, size: &mut Size) -> Result<(), Over> {
    size.values += 1;
    size.text += match value {
        Value::Str(text) => text.len(),
        Value::Time { text, .. } => text.as_ref().map_or(0, String::len),
        Value::Struct { name, .. } | Value::Member { name, .. } => name.len(),
        Value::Instance(instance) => {
            let slots = instance.slots.iter();
            instance.schema.len()
                + instance.identity.len()
                + slots
                    .map(|(name, proc)| name.len() + proc.len())
                    .sum::<usize>()
        }
        Value::Proc(ProcRef::Named(identity)) => identity.len(),
        Value::Bound(bound) => match &bound.proc {
            ProcRef::Named(identity) => identity.len(),
            ProcRef::Local(..) => 0,
        },
        _ => 0,
    };
    if let Some(over) = size.over() {
        return Err(over);
    }
    let entries = match value {
        Value::List(items) | Value::Member { values: items, .. } => {
            return items.iter().try_for_each(|item| measure(item, size));
        }
        Value::Map(entries)
        | Value::Error(entries)
        | Value::Struct {
            fields: entries, ..
        } => entries,
        Value::Instance(instance) => &instance.fields,
        Value::Bound(bound) => &bound.values,
        Value::Composed(composed) => {
            measure(&composed.first, size)?;
            return measure(&composed.then, size);
        }
        _ => return Ok(()),
    };
    entries.iter().try_for_each(|(key, item)| {
        size.text += key.len();
        measure(item, size)
    })
}

/// Whether `value` nests deeper than `levels`, a value that holds no other being one
/// level and each list, map, struct, std error, instance, bound proc or composed one more
/// than its deepest item. Looks at most `levels + 1` deep, however deep `value` is.
fn nests_deeper(value: &Value, levels: usize) -> bool {
    let Some(inner) = levels.checked_sub(1) else {
        return true;
    };
    let deeper = |item: &Value| nests_deeper(item, inner);
    match value {
        Value::List(items) | Value::Member { values: items, .. } => items.iter().any(deeper),
        Value::Map(entries)
        | Value::Error(entries)
        | Value::Struct {
            fields: entries, ..
        } => entries.values().any(deeper),
        Value::Instance(instance) => instance.fields.values().any(deeper),
        Value::Bound(bound) => bound.values.values().any(deeper),
        Value::Composed(composed) => deeper(&composed.first) || deeper(&composed.then),
        _ => false,
    }
}

/// The value of `member` of the enum `ty` that the std package bound as `ns` declares,
/// `claude.Effort.High`, `agents` declaring the agent packages: its name; `None` when there
/// is no such enum or member, which the checker reports.
pub(crate) fn std_enum_member(
    ns: &str,
    ty: &Member,
    member: &Member,
    agents: &'static [AgentDecl],
) -> Option<Value> {
    let Some(Type::Enum(e)) = collection::std_enum(ns, &member_key(ty), agents) else {
        return None;
    };
    let name = member_key(member);
    e.has(&name).then_some(Value::Str(name))
}

/// The value of `member` of enum `decl`, its name; `None` when the enum lacks it, which
/// the checker reports.
pub(crate) fn enum_member(decl: &ast::Decl, member: &Member) -> Option<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_round_trips_through_serde_json() {
        let instance = Instance {
            schema: "deploy.Target".to_owned(),
            identity: "deploy.staging".to_owned(),
            fields: Entries::first_wins(vec![
                ("host".to_owned(), Value::Str("a.example".to_owned())),
                ("port".to_owned(), Value::Int(22)),
            ]),
            slots: BTreeMap::from([("on_done".to_owned(), "staging::on_done".to_owned())]),
        };
        let bound = BoundProc {
            proc: ProcRef::Local(FileId::at(0), 12),
            values: Entries::first_wins(vec![("text".to_owned(), Value::Str("hi".to_owned()))]),
        };
        let value = Value::Map(Entries::first_wins(vec![
            (
                "struct".to_owned(),
                Value::Struct {
                    name: "Repo".to_owned(),
                    fields: Entries::first_wins(vec![
                        ("ratio".to_owned(), Value::Float(Float::new(0.25).unwrap())),
                        (
                            "tags".to_owned(),
                            Value::List(vec![Value::Nil, Value::Bool(true)]),
                        ),
                    ]),
                },
            ),
            (
                "member".to_owned(),
                Value::Member {
                    name: "Failed".to_owned(),
                    values: vec![Value::Str("red".to_owned()), Value::Int(101)],
                },
            ),
            ("instance".to_owned(), Value::Instance(Box::new(instance))),
            ("bound".to_owned(), Value::Bound(Box::new(bound))),
            (
                "time".to_owned(),
                Value::Time {
                    unix: 1_700_000_000,
                    text: Some("2023-11-14T22:13:20Z".to_owned()),
                },
            ),
            (
                "proc".to_owned(),
                Value::Proc(ProcRef::Named("lint".to_owned())),
            ),
            (
                "composed".to_owned(),
                Value::Composed(Box::new(Composed {
                    first: Value::Proc(ProcRef::Named("a".to_owned())),
                    then: Value::Proc(ProcRef::Named("b".to_owned())),
                })),
            ),
            (
                "error".to_owned(),
                Value::Error(Entries::first_wins(vec![(
                    "message".to_owned(),
                    Value::Str("bad".to_owned()),
                )])),
            ),
            ("duration".to_owned(), Value::Duration(1500)),
        ]));
        let text = serde_json::to_string(&value).unwrap();
        let read: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(read, value);
    }

    #[test]
    fn an_op_fault_displays_its_message() {
        fn is_error<E: std::error::Error + Send + Sync + 'static>() {}
        let overflow = apply_binary(BinaryOp::Mul, Value::Int(i64::MAX), Value::Int(2));
        let div_zero = apply_binary(BinaryOp::Div, Value::Int(1), Value::Int(0));
        for fault in [overflow, div_zero].map(|r| r.expect_err("faults")) {
            assert_eq!(fault.to_string(), fault.message());
        }
        assert_eq!(
            OpFault::Overflow("float overflow").to_string(),
            "float overflow"
        );
        assert_eq!(OpFault::DivZero.to_string(), "division by zero");
        is_error::<OpFault>();
    }

    #[test]
    fn a_std_proc_identity_names_its_function_and_no_proc() {
        for (ns, name) in [("int", "to_str"), ("float", "to_str")] {
            let identity = std_proc_identity(ns, name);
            assert_eq!(
                std_proc(&identity),
                Some((ns, name)),
                "{identity} round-trips"
            );
        }
        assert_eq!(std_proc_identity("int", "to_str"), "std:int.to_str");
        for proc in [
            "lint",
            "deploy.ship",
            "go::helper",
            "std::helper",
            "std::a.b",
            "main#2",
            "std:int",
            "std:.to_str",
            "std:int.",
            "std:日本.to_str",
        ] {
            assert_eq!(std_proc(proc), None, "{proc} is no std function");
        }
    }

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
            // Each row in whole milliseconds.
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
        let map = Value::Map(Entries::from([
            ("blog".into(), Value::Int(1)),
            ("web-ui".into(), Value::List(vec![])),
            ("x".into(), Value::Map(Entries::new())),
        ]));
        assert_eq!(map.to_string(), r#"{ blog: 1, "web-ui": [ ], x: { } }"#);
        assert_eq!(
            text("say \"hi\"\\\n\tliteral #{x} # {").to_string(),
            r#""say \"hi\"\\\n\tliteral ##{x} # {""#
        );
        let list = Value::List(vec![text("日本"), Value::Bool(true), Value::Duration(500)]);
        assert_eq!(list.to_string(), r#"[ "日本", true, 500ms ]"#);
    }

    fn time(unix: i64, text: Option<&str>) -> Value {
        Value::Time {
            unix,
            text: text.map(str::to_owned),
        }
    }

    #[test]
    fn a_time_interpolates_as_its_text_when_it_has_one() {
        let read = time(0, Some("1970-01-01T05:30:00+05:30"));
        assert_eq!(
            read.interp_text().as_deref(),
            Some("1970-01-01T05:30:00+05:30")
        );
        assert_eq!(time(0, None).interp_text(), None, "a time no zone read");
        // It prints as the call that makes it, whatever its text.
        assert_eq!(read.to_string(), "time.from_unix(0)");
        assert_eq!(time(-86_400, None).to_string(), "time.from_unix(-86400)");
    }

    #[test]
    fn two_times_compare_by_their_second_and_not_their_text() {
        let (with, without) = (time(60, Some("1970-01-01T05:31:00+05:30")), time(60, None));
        let later = time(61, Some("1970-01-01T05:31:01+05:30"));
        let apply = |op, a: &Value, b: &Value| apply_binary(op, a.clone(), b.clone());
        // The same second is equal, however each reads, though the values differ.
        assert_ne!(with, without);
        assert_eq!(
            apply(BinaryOp::Eq, &with, &without),
            Ok(Some(Value::Bool(true)))
        );
        assert_eq!(
            apply(BinaryOp::Ne, &with, &without),
            Ok(Some(Value::Bool(false)))
        );
        for (op, want) in [
            (BinaryOp::Lt, false),
            (BinaryOp::Le, true),
            (BinaryOp::Gt, false),
            (BinaryOp::Ge, true),
        ] {
            assert_eq!(
                apply(op, &with, &without),
                Ok(Some(Value::Bool(want))),
                "{op:?}"
            );
        }
        for (op, want) in [
            (BinaryOp::Lt, true),
            (BinaryOp::Le, true),
            (BinaryOp::Gt, false),
            (BinaryOp::Ge, false),
            (BinaryOp::Eq, false),
            (BinaryOp::Ne, true),
        ] {
            assert_eq!(
                apply(op, &without, &later),
                Ok(Some(Value::Bool(want))),
                "{op:?}"
            );
        }
        // A time is no number: another pairing is the checker's.
        assert_eq!(apply(BinaryOp::Lt, &with, &Value::Int(1)), Ok(None));
    }

    #[test]
    fn a_times_text_counts_in_a_values_size() {
        let mut size = Size::default();
        measure(&time(0, Some("1970-01-01T05:30:00+05:30")), &mut size).expect("it fits");
        assert_eq!((size.values, size.text), (1, 25));
        let mut size = Size::default();
        measure(&time(0, None), &mut size).expect("it fits");
        assert_eq!((size.values, size.text), (1, 0));
    }

    #[test]
    fn structs_print_as_literals() {
        let repo = Value::Struct {
            name: "shared.Repo".into(),
            fields: Entries::from([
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
        let partial = Value::Bound(Box::new(BoundProc {
            proc: ProcRef::Named("comment".to_owned()),
            values: Entries::from([("card".into(), text("c-1 — 日本"))]),
        }));
        assert_eq!(
            partial.to_string(),
            r#"fn.partial(comment, card="c-1 — 日本")"#
        );
        assert_eq!(Value::Bool(false).interp_text().as_deref(), Some("false"));
        assert_eq!(text("a\"b").interp_text().as_deref(), Some("a\"b"));
        assert_eq!(Value::List(vec![]).interp_text(), None);
    }

    #[test]
    fn value_depth_counts_each_container_and_the_innermost_value() {
        let list = |item| Value::List(vec![item]);
        let map = |item| Value::Map(Entries::from([("k".into(), item)]));
        let repo = |item| Value::Struct {
            name: "Repo".into(),
            fields: Entries::from([("next".into(), item), ("日本".into(), Value::Nil)]),
        };
        let target = |item| {
            Value::Instance(Box::new(Instance {
                schema: "Target".into(),
                identity: "staging".into(),
                fields: Entries::from([("data".into(), item)]),
                slots: BTreeMap::from([("on_done".into(), "staging::on_done".into())]),
            }))
        };
        // The depth of each value, and the value.
        let rows = [
            (1, Value::Int(1)),
            (1, text("")),
            (1, Value::Nil),
            (1, Value::Proc(ProcRef::Named("lint".into()))),
            (1, Value::List(vec![])),
            (1, Value::Map(Entries::new())),
            (2, list(Value::Int(1))),
            (3, list(list(Value::Int(1)))),
            // The deepest item counts, wherever it is.
            (
                3,
                Value::List(vec![Value::Int(1), list(text("a")), Value::List(vec![])]),
            ),
            (3, map(map(Value::Nil))),
            (3, repo(repo(Value::Nil))),
            (3, target(target(Value::Int(1)))),
            (5, list(map(repo(target(Value::Int(1)))))),
        ];
        for (depth, value) in rows {
            assert!(!nests_deeper(&value, depth), "{value} is {depth} deep");
            assert!(nests_deeper(&value, depth - 1), "{value} is {depth} deep");
        }
        let deep = (1..=MAX_DEPTH).fold(Value::Int(1), |value, _| list(value));
        assert!(nests_deeper(&deep, MAX_DEPTH));
        let Value::List(items) = deep else {
            unreachable!()
        };
        assert!(!nests_deeper(&items[0], MAX_DEPTH));
    }

    #[test]
    fn value_size_counts_each_value_and_every_string_it_owns() {
        let size = |values, text| Size { values, text };
        let target = Value::Instance(Box::new(Instance {
            schema: "deploy.Target".into(),
            identity: "staging".into(),
            fields: Entries::from([("hosts".into(), Value::List(vec![text("日本")]))]),
            slots: BTreeMap::from([("on_done".into(), "staging::on_done".into())]),
        }));
        // The size of each value, and the value.
        let rows = [
            (size(1, 0), Value::Int(1)),
            (size(1, 0), Value::Nil),
            (size(1, 0), text("")),
            (size(1, 6), text("日本")),
            (size(1, 0), Value::List(vec![])),
            (size(3, 0), Value::List(vec![Value::Int(1), Value::Int(2)])),
            (
                size(2, 10),
                Value::Map(Entries::from([("日本 ✓".into(), Value::Int(1))])),
            ),
            (
                size(3, 14),
                Value::Struct {
                    name: "Repo".into(),
                    fields: Entries::from([
                        ("next".into(), Value::Nil),
                        ("日本".into(), Value::Nil),
                    ]),
                },
            ),
            // The schema, the identity, a field's name and value, and a slot's name and
            // the proc it is.
            (size(3, 13 + 7 + 5 + 6 + 7 + 16), target),
            (
                size(1, 11),
                Value::Proc(ProcRef::Named("deploy.ship".into())),
            ),
        ];
        for (want, value) in rows {
            let mut got = Size::default();
            assert_eq!(measure(&value, &mut got), Ok(()), "{value}");
            assert_eq!(got, want, "{value}");
        }

        // The walk stops at the first bound it passes, and says which.
        let at = Value::List(vec![Value::Nil; MAX_VALUES - 1]);
        let mut got = Size::default();
        assert_eq!(measure(&at, &mut got), Ok(()));
        assert_eq!(got.over(), None);
        let mut got = Size {
            values: 10,
            text: 0,
        };
        assert_eq!(measure(&at, &mut got), Err(Over::Values));
        assert_eq!(got.values, MAX_VALUES + 1, "it stopped where it crossed");
        let long = Value::List(vec![text(&"✓".repeat(MAX_TEXT / 3)), text("ab")]);
        let mut got = Size::default();
        assert_eq!(measure(&long, &mut got), Err(Over::Text));
        assert_eq!(got.text, MAX_TEXT + 1);
    }

    #[test]
    fn no_operator_takes_strings() {
        let refused = [
            (BinaryOp::Add, text("/srv/日本"), text("/api 🦀\n")),
            (BinaryOp::Add, text(""), text("")),
            (BinaryOp::Sub, text("ab"), text("b")),
            (BinaryOp::Mul, text("ab"), text("b")),
            (BinaryOp::Div, text("ab"), text("b")),
            (BinaryOp::Add, text("n="), Value::Int(3)),
            (BinaryOp::Add, Value::Int(3), text("x")),
            (BinaryOp::Add, Value::List(vec![text("a")]), text("b")),
            (
                BinaryOp::Add,
                Value::List(vec![text("a")]),
                Value::List(vec![text("b")]),
            ),
            (BinaryOp::Add, text("a"), Value::Nil),
        ];
        for (op, lhs, rhs) in refused {
            let shown = format!("{lhs} {} {rhs}", op.as_str());
            assert_eq!(apply_binary(op, lhs, rhs), Ok(None), "{shown}");
        }
    }

    /// The value of `src`'s one setting, a settings file's line whose value is a `??`, and the
    /// span of that `??`'s left side.
    fn coalesce_setting(src: &str) -> (Expr, Span) {
        let parsed = crate::parser::parse_settings(src, crate::agent::fixture());
        assert_eq!(parsed.diagnostics, [], "{src} parses clean");
        let Some(SettingValue::Expr(expr)) =
            parsed.body.settings.into_iter().next().map(|s| s.value)
        else {
            panic!("{src} holds one setting whose value is an expression");
        };
        let ExprKind::Binary {
            op: BinaryOp::Coalesce,
            lhs,
            ..
        } = &expr.kind
        else {
            panic!("{src}'s value is a ??");
        };
        let left = lhs.span;
        (expr, left)
    }

    #[test]
    fn a_coalesce_at_load_gives_what_the_ir_builder_loads() {
        // A setting's `??` over a call the resolver ran at load, read with that call's value
        // as its left side's value, gives what the IR builder folds the same `??` to: an `ok`
        // of an `Err` gives `nil`, which the fallback takes.
        let read = |(expr, at): &(Expr, Span), left: &Value| {
            load_time_value(expr, &|leaf| (leaf.span == *at).then(|| left.clone()))
        };

        let fallback = coalesce_setting(
            "capacity ok(int.from_str(env.get(\"AFKD_HAND_LANES\") ?? \"99\")) ?? 1 // 夜間 ✓\n",
        );
        for (left, loads) in [(&Value::Int(99), 99), (&Value::Nil, 1), (&Value::Int(5), 5)] {
            let got = read(&fallback, left);
            assert_eq!(
                got,
                Some(coalesced(left.clone(), Value::Int(1))),
                "{left} ?? 1 reads as the IR builder folds it"
            );
            assert_eq!(got, Some(Value::Int(loads)), "{left} ?? 1");
        }

        // The right side is read only when the left gives no value: a `fail(…)` there has none,
        // so a value is still read past it, and `nil` gives nothing, which the IR builder
        // reports as the load failing.
        let required = coalesce_setting(
            "capacity ok(int.from_str(env.get(\"AFKD_HAND_LANES\") ?? \"\")) \
             ?? fail(\"AFKD_HAND_LANES is no number — 日本\")\n",
        );
        for (left, loads) in [(&Value::Int(99), Some(Value::Int(99))), (&Value::Nil, None)] {
            assert_eq!(read(&required, left), loads, "{left} ?? fail(…)");
        }
    }
}
