//! One proc built per list of types (reference §6.7). A proc that takes type parameters is
//! checked once, with each `T` a type it knows nothing of, and built once for each list of
//! types its uses give it: an instance, named `first[str]` (§6.5). The walk records each call
//! or value that gives a generic proc its types and each `json.decode[T]` whose type holds a
//! type parameter; [`Checker::instantiate`] then makes an instance for each use outside every
//! generic proc, and from each instance the instances its own body gives, shaping its decodes
//! on the way. A value read at load reaches the IR builder whole, with no place in the source,
//! so each one that names a generic proc is rewritten to name the instance its type gives.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::ptr;
use std::rc::Rc;
use std::sync::Arc;

use super::reply::{not_data_message, Misfit, JSON_DATA};
use super::{and_list, key, Checker, FieldKind};
use crate::ast::{self, DeclValue, SettingValue};
use crate::consts::{BoundProc, Composed, Entries, ProcRef, Value};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::parser::OK_MEMBER;
use crate::reply::ReplyShape;
use crate::types::{unify, ParamTy, ProcParam, ProcSig, Type};

/// How deep a type a proc's type parameters are built for (§8.7), each list, map, optional,
/// result, proc type and reply one level: deep enough for any type a config writes, and a
/// proc that calls itself with a type that grows each time reaches it in 32 instances, not
/// in an endless chain.
pub(super) const MAX_TYPE_DEPTH: usize = 32;

/// How many types one type of an instance is made of (§8.7), itself and each type it holds
/// counted once: more than any type a config writes, and a proc that calls itself with a type
/// that holds its `T` twice, `proc(y: T) -> T`, doubles it each time while it nests only one
/// level deeper, so it reaches this in 8 instances, before any such type is too big to build.
pub(super) const MAX_TYPE_PARTS: usize = 256;

/// How many instances one load builds (§8.7). A proc that calls itself with its value in a
/// list and in a map doubles its instances at each level while its types stay shallow, so
/// the depth alone does not end it; no config comes near this many.
const MAX_INSTANCES: usize = 1024;

/// What a load's procs with type parameters are built as (§8.7): what the IR builder reads
/// to build one proc per instance and to name the instance each call, value and decode in it
/// is of.
#[derive(Debug, Default)]
pub(crate) struct ProcInstances {
    /// The identity of each proc that takes type parameters, which no built proc has.
    pub(crate) generic: HashSet<String>,
    /// Each instance, in the order made.
    pub(crate) built: Vec<ProcInstance>,
    /// The instance each call of a generic proc (by its whole callee, brackets included) or
    /// value naming one (by the expression naming it) is of, by the instance whose body it is
    /// in, `None` outside every generic proc, and its file and span.
    pub(crate) uses: HashMap<(Option<usize>, FileId, Span), usize>,
    /// The shape each `json.decode` in an instance's body reads its text as, by the instance
    /// and the callee's file and span.
    pub(crate) decodes: HashMap<(usize, FileId, Span), ReplyShape>,
    /// Each constant's and schema instance's value that holds a generic proc, by its file and
    /// the start of its name, with each such proc named by its instance.
    pub(crate) values: HashMap<(FileId, usize), Value>,
    /// The same for the value of each call run at load that holds one, by the instance of the
    /// generic proc whose default the call is in (`None` for any other call), and the call's
    /// file and span.
    pub(crate) load_calls: HashMap<(Option<usize>, FileId, Span), Value>,
}

/// One instance of a proc that takes type parameters.
#[derive(Debug)]
pub(crate) struct ProcInstance {
    /// The proc's file and the start of its name.
    pub(crate) proc: (FileId, usize),
    /// Its identity: the proc's, then its types in brackets, `shared.first[list[int]]`, and
    /// `#2` after one whose types are written alike as another's.
    pub(crate) identity: String,
}

/// A call or value that gives a proc that takes type parameters its types, as the walk read
/// them: concrete outside every generic proc, and holding that proc's own type parameters
/// inside one.
pub(super) struct GenericUse<'a> {
    decl: &'a ast::Decl,
    types: Vec<Type>,
    file: FileId,
    span: Span,
    /// It is in a test body or a test file (§3.8), which add no instance to the program.
    test: bool,
}

/// A `json.decode` whose type holds a type parameter: its file and whole callee, the type,
/// and the callee as the file writes it.
pub(super) struct GenericDecode {
    file: FileId,
    whole: Span,
    ty: Type,
    shown: String,
}

/// What the walk records for [`Checker::instantiate`].
#[derive(Default)]
pub(super) struct GenericSites<'a> {
    uses: Vec<GenericUse<'a>>,
    /// Each use's index by its file and span, so a place typed twice is recorded once.
    at: HashMap<(FileId, Span), usize>,
    decodes: Vec<GenericDecode>,
    /// The type of each call in a setting or a default, which a call run at load gives the IR
    /// builder whole, by its file and span.
    load_call_types: HashMap<(FileId, Span), Type>,
}

/// The use that first led to an instance from outside every generic proc: where it is, the
/// proc it names, and the generic procs between that one and the instance's.
#[derive(Clone)]
struct FirstUse {
    file: FileId,
    span: Span,
    proc: String,
    through: Vec<String>,
}

/// A call run at load that a proc's default holds: its file and span, and its type, which
/// holds the proc's own type parameters.
type LoadCall = (FileId, Span, Type);

/// An instance being made: its proc and types, and its first use.
struct Making<'a> {
    decl: &'a ast::Decl,
    types: Vec<Type>,
    first: FirstUse,
    /// Its identity before any `#n`, which two of one proc may share.
    written: String,
}

/// The state of one [`Checker::instantiate`].
#[derive(Default)]
struct Worklist<'a> {
    /// Each proc that takes type parameters, by its identity (§3.6).
    generic: HashMap<String, &'a ast::Decl>,
    making: Vec<Making<'a>>,
    queue: VecDeque<usize>,
    /// The uses whose new instance was refused, by file and start, each reported once.
    refused: HashSet<(FileId, usize)>,
    /// Whether the count bound was reported.
    full: bool,
    /// The first uses whose decode misfit was reported, by file and start.
    misfits: HashSet<(FileId, usize)>,
}

/// Whether `value` holds a proc that `named` takes, as itself, a bound proc, a composition's
/// or an instance's slot.
pub(crate) fn names_proc(value: &Value, named: &dyn Fn(&str) -> bool) -> bool {
    match value {
        Value::Proc(ProcRef::Named(identity)) => named(identity),
        Value::Bound(bound) => {
            matches!(&bound.proc, ProcRef::Named(identity) if named(identity))
                || bound.values.values().any(|value| names_proc(value, named))
        }
        Value::Composed(composed) => {
            names_proc(&composed.first, named) || names_proc(&composed.then, named)
        }
        Value::List(items) => items.iter().any(|item| names_proc(item, named)),
        Value::Map(entries)
        | Value::Struct {
            fields: entries, ..
        } => entries.values().any(|value| names_proc(value, named)),
        Value::Member { values, .. } => values.iter().any(|value| names_proc(value, named)),
        Value::Instance(instance) => {
            instance.slots.values().any(|identity| named(identity))
                || instance
                    .fields
                    .values()
                    .any(|value| names_proc(value, named))
        }
        _ => false,
    }
}

impl<'a> Checker<'a> {
    /// Records that the call or value at `span` of `file` gives proc `decl`, which takes type
    /// parameters, the types `types` (§8.7). A list with a type not read, or one part of which
    /// is reported already, records nothing.
    pub(super) fn record_generic_use(
        &mut self,
        file: FileId,
        span: Span,
        decl: &'a ast::Decl,
        types: &[Option<Type>],
    ) {
        let Some(types) = types
            .iter()
            .map(|ty| ty.clone().filter(|ty| !ty.names_unknown()))
            .collect::<Option<Vec<Type>>>()
        else {
            return;
        };
        let in_test_body = self.test_span.is_some_and(|(at, test)| {
            at == file && test.start <= span.start && span.end <= test.end
        });
        let found = GenericUse {
            decl,
            types,
            file,
            span,
            test: in_test_body || self.test_files.contains(&file),
        };
        let sites = &mut self.generic_sites;
        if let Some(&index) = sites.at.get(&(file, span)) {
            sites.uses[index] = found;
        } else {
            sites.at.insert((file, span), sites.uses.len());
            sites.uses.push(found);
        }
    }

    /// Records the `json.decode` written `shown`, its whole callee at `whole` of `file`, whose
    /// type `ty` holds a type parameter: it is shaped once per instance of that parameter's
    /// proc (§8.7).
    pub(super) fn record_generic_decode(
        &mut self,
        file: FileId,
        whole: Span,
        ty: Type,
        shown: &str,
    ) {
        self.generic_sites.decodes.push(GenericDecode {
            file,
            whole,
            ty,
            shown: shown.to_owned(),
        });
    }

    /// Records `ty`, the type of the call at `span` of `file` in a setting or a default, for
    /// the value the call gives at load.
    pub(super) fn record_load_call(&mut self, file: FileId, span: Span, ty: Type) {
        self.generic_sites.load_call_types.insert((file, span), ty);
    }

    /// Builds each proc that takes type parameters once per list of types its uses give it
    /// (§8.7): an instance for each use outside every generic proc, then for each use in an
    /// instance's body with its types read through the instance's, each decode in it shaped
    /// as the instance's types make its type. Each value read at load that holds a generic
    /// proc is then rewritten to name its instance, which may make more.
    pub(super) fn instantiate(&mut self) {
        let sites = std::mem::take(&mut self.generic_sites);
        let mut uses: HashMap<(FileId, usize), Vec<&GenericUse<'a>>> = HashMap::new();
        let mut roots = Vec::new();
        for found in &sites.uses {
            match found.types.iter().find_map(Type::var_owner) {
                Some(proc) => uses.entry(proc).or_default().push(found),
                // A use in a test builds no instance of its own (§3.8).
                None if found.test => {}
                None => roots.push(found),
            }
        }
        let mut decodes: HashMap<(FileId, usize), Vec<&GenericDecode>> = HashMap::new();
        for decode in &sites.decodes {
            if let Some(proc) = decode.ty.var_owner() {
                decodes.entry(proc).or_default().push(decode);
            }
        }
        let mut work = Worklist {
            generic: self.generic_identities(),
            ..Worklist::default()
        };
        let named = |identity: &str| work.generic.contains_key(identity);
        let mut calls: Vec<(FileId, Span)> = self
            .resolved
            .load_calls
            .iter()
            .filter(|(_, value)| names_proc(value, &named))
            .map(|(&at, _)| at)
            .collect();
        calls.sort_by_key(|(file, span)| (*file, span.start, span.end));
        let mut defaults: HashMap<(FileId, usize), Vec<LoadCall>> = HashMap::new();
        let mut concrete_calls = Vec::new();
        for (file, span) in calls {
            let Some(ty) = sites.load_call_types.get(&(file, span)) else {
                continue;
            };
            match ty.var_owner() {
                Some(proc) => defaults
                    .entry(proc)
                    .or_default()
                    .push((file, span, ty.clone())),
                None => concrete_calls.push((file, span, ty.clone())),
            }
        }
        for found in roots {
            let first = FirstUse {
                file: found.file,
                span: found.span,
                proc: found.decl.name.name.clone(),
                through: Vec::new(),
            };
            let at = (found.file, found.span);
            if let Some(made) = self.make(&mut work, found.decl, found.types.clone(), first, at) {
                self.proc_instances
                    .uses
                    .insert((None, found.file, found.span), made);
            }
        }
        let held = Held {
            uses: &uses,
            decodes: &decodes,
            calls: &defaults,
        };
        self.drain(&mut work, &held);
        self.name_load_values(&mut work, &concrete_calls);
        self.drain(&mut work, &held);
        self.proc_instances.generic = work.generic.keys().cloned().collect();
        self.proc_instances.built = work
            .making
            .iter()
            .enumerate()
            .map(|(index, making)| ProcInstance {
                proc: self.decl_at(making.decl),
                identity: work.identity(index),
            })
            .collect();
    }

    /// The file and the start of the name of top-level declaration `decl`.
    fn decl_at(&self, decl: &ast::Decl) -> (FileId, usize) {
        (self.sites[&key(decl)].file, decl.name.span.start)
    }

    /// Each proc that takes type parameters, by its identity (§3.6).
    fn generic_identities(&self) -> HashMap<String, &'a ast::Decl> {
        self.resolved
            .packages
            .values()
            .flat_map(|package| package.names.values())
            .filter(|declared| {
                matches!(declared.decl.value, DeclValue::Proc(_))
                    && !declared.decl.type_params().is_empty()
            })
            .map(|declared| (declared.identity.clone(), declared.decl))
            .collect()
    }

    /// The identity of top-level proc `decl` (§3.6).
    fn proc_identity_of(&self, decl: &ast::Decl) -> String {
        let site = &self.sites[&key(decl)];
        self.resolved
            .packages
            .get(site.pkg)
            .and_then(|package| package.names.get(&decl.name.name))
            .map_or_else(
                || decl.name.name.clone(),
                |declared| declared.identity.clone(),
            )
    }

    /// The instance of proc `decl` for `types`, made if it is new and queued to be built,
    /// first led to by `first` through the use at `at`; `None` where a type nests past
    /// [`MAX_TYPE_DEPTH`] or is made of more than [`MAX_TYPE_PARTS`] types, or the load has
    /// made [`MAX_INSTANCES`], each reported once at `at`.
    fn make(
        &mut self,
        work: &mut Worklist<'a>,
        decl: &'a ast::Decl,
        types: Vec<Type>,
        first: FirstUse,
        at: (FileId, Span),
    ) -> Option<usize> {
        if let Some(found) = work
            .making
            .iter()
            .position(|making| ptr::eq(making.decl, decl) && making.types == types)
        {
            return Some(found);
        }
        let name = decl.name.name.as_str();
        let grown = if types.iter().any(|ty| ty.holds_deeper_than(MAX_TYPE_DEPTH)) {
            Some(format!("nests deeper than {MAX_TYPE_DEPTH} levels"))
        } else if types.iter().any(|ty| ty.holds_more_than(MAX_TYPE_PARTS)) {
            Some(format!("is made of more than {MAX_TYPE_PARTS} types"))
        } else {
            None
        };
        if let Some(grown) = grown {
            if work.refused.insert((at.0, at.1.start)) {
                let inner = !first.through.is_empty();
                self.push(at.0, too_big(at.1, name, &grown, inner));
            }
            return None;
        }
        let shown: Vec<String> = types.iter().map(ToString::to_string).collect();
        let written = format!("{}[{}]", self.proc_identity_of(decl), shown.join(", "));
        if work.making.len() == MAX_INSTANCES {
            if !work.full {
                work.full = true;
                self.push(at.0, too_many(at.1, &written));
            }
            return None;
        }
        work.making.push(Making {
            decl,
            types,
            first,
            written,
        });
        let index = work.making.len() - 1;
        work.queue.push_back(index);
        Some(index)
    }

    /// Builds each queued instance: its decodes shaped, the instances its uses give made, and
    /// the calls run at load in its defaults named.
    fn drain(&mut self, work: &mut Worklist<'a>, held: &Held<'_, 'a>) {
        while let Some(index) = work.queue.pop_front() {
            let decl = work.making[index].decl;
            let owner = self.decl_at(decl);
            let types: Vec<Option<Type>> =
                work.making[index].types.iter().cloned().map(Some).collect();
            let first = work.making[index].first.clone();
            for decode in held.decodes.get(&owner).into_iter().flatten() {
                let ty = decode.ty.subst(owner, &types);
                self.instance_decode(work, index, decode, &ty, owner);
            }
            let mut through = first.through.clone();
            through.push(decl.name.name.clone());
            for found in held.uses.get(&owner).into_iter().flatten() {
                let inner: Vec<Type> = found
                    .types
                    .iter()
                    .map(|ty| ty.subst(owner, &types))
                    .collect();
                let led = FirstUse {
                    through: through.clone(),
                    ..first.clone()
                };
                let at = (found.file, found.span);
                if let Some(made) = self.make(work, found.decl, inner, led, at) {
                    self.proc_instances
                        .uses
                        .insert((Some(index), found.file, found.span), made);
                }
            }
            let resolved = self.resolved;
            for (file, span, ty) in held.calls.get(&owner).into_iter().flatten() {
                let ty = ty.subst(owner, &types);
                let value = &resolved.load_calls[&(*file, *span)];
                let at = (first.file, first.span);
                if let Some(named) = self.named_value(work, value, &ty, at) {
                    self.proc_instances
                        .load_calls
                        .insert((Some(index), *file, *span), named);
                }
            }
        }
    }

    /// Shapes `decode`, of instance `index`'s body, whose type the instance's types make
    /// `ty`; a type that is not JSON data is reported at the instance's first use, once there,
    /// naming what each type parameter of `owner` the decode reads is.
    fn instance_decode(
        &mut self,
        work: &mut Worklist<'a>,
        index: usize,
        decode: &GenericDecode,
        ty: &Type,
        owner: (FileId, usize),
    ) {
        let misfit = match self.decode_shape(ty) {
            Ok(shape) => {
                self.proc_instances
                    .decodes
                    .insert((index, decode.file, decode.whole), shape);
                return;
            }
            Err(Misfit::Data(misfit)) => misfit,
            Err(Misfit::Unknown) => return,
        };
        let making = &work.making[index];
        let first = making.first.clone();
        if !work.misfits.insert((first.file, first.span.start)) {
            return;
        }
        let proc = making.decl.name.name.as_str();
        let params = making.decl.type_params();
        let read: Vec<String> = params
            .iter()
            .enumerate()
            .filter(|(at, _)| decode.ty.has_var_of(owner, *at))
            .map(|(at, param)| format!("{} of {proc} is {}", param.name, making.types[at]))
            .collect();
        let read: Vec<&str> = read.iter().map(String::as_str).collect();
        let mut note = format!("here {}", and_list(&read));
        if !first.through.is_empty() {
            let through: Vec<&str> = first.through.iter().map(String::as_str).collect();
            let _ = write!(note, ", through {}", and_list(&through));
        }
        let lead = format!("{} in {proc} reads", decode.shown);
        let diag = Diagnostic::error(first.span, not_data_message(&lead, misfit, ty))
            .note(note)
            .hint(format!("give {} a type that is {JSON_DATA}", first.proc));
        self.push(first.file, diag);
    }

    /// Rewrites each constant's and schema instance's value, and each call's run at load in
    /// no generic proc's default, that holds a proc with type parameters, to name its instance
    /// (§8.7); a schema instance's slot written as such a proc's name takes the instance its
    /// setting was read as.
    fn name_load_values(&mut self, work: &mut Worklist<'a>, calls: &[LoadCall]) {
        let resolved = self.resolved;
        let mut values: Vec<(FileId, &'a ast::Decl, &Value)> = resolved
            .packages
            .values()
            .flat_map(|package| package.names.values())
            .filter_map(|declared| Some((declared.file, declared.decl, declared.value.as_ref()?)))
            .collect();
        let mut locals: Vec<_> = resolved
            .locals
            .defs
            .values()
            .filter_map(|local| Some((local.file, local.decl, local.value.as_ref()?)))
            .collect();
        locals.sort_by_key(|(file, decl, _)| (*file, decl.name.span.start));
        values.extend(locals);
        for (file, decl, value) in values {
            if !names_proc(value, &|identity| work.generic.contains_key(identity)) {
                continue;
            }
            let at = (file, decl.name.span);
            let renamed = match &decl.value {
                DeclValue::Const(_) => {
                    let ty = self
                        .consts
                        .get(&key(decl))
                        .cloned()
                        .unwrap_or(Type::Unknown);
                    self.named_value(work, value, &ty, at)
                }
                DeclValue::Instance(instance) => {
                    let ty = self.instance_type(decl, instance);
                    let fields = self.named_value(work, value, &ty, at);
                    self.named_slots(work, file, instance, fields.as_ref().unwrap_or(value))
                        .or(fields)
                }
                _ => None,
            };
            if let Some(renamed) = renamed {
                self.proc_instances
                    .values
                    .insert((file, decl.name.span.start), renamed);
            }
        }
        for &(file, span, ref ty) in calls {
            let value = &resolved.load_calls[&(file, span)];
            if let Some(renamed) = self.named_value(work, value, ty, (file, span)) {
                self.proc_instances
                    .load_calls
                    .insert((None, file, span), renamed);
            }
        }
    }

    /// `value`, schema instance `instance`'s of `file`, with each slot written as the name of
    /// a proc with type parameters named by the instance its setting was read as; `None` when
    /// it writes none.
    fn named_slots(
        &self,
        work: &Worklist<'a>,
        file: FileId,
        instance: &ast::InstanceDecl,
        value: &Value,
    ) -> Option<Value> {
        let Value::Instance(given) = value else {
            return None;
        };
        let mut renamed = None;
        for setting in &instance.body.settings {
            let SettingValue::Expr(expr) = &setting.value else {
                continue;
            };
            let Some(&made) = self.proc_instances.uses.get(&(None, file, expr.span)) else {
                continue;
            };
            if given.slots.contains_key(&setting.key.name) {
                let held = renamed.get_or_insert_with(|| given.clone());
                held.slots
                    .insert(setting.key.name.clone(), work.identity(made));
            }
        }
        renamed.map(Value::Instance)
    }

    /// `value`, of type `ty`, with each proc with type parameters it holds named by the
    /// instance the proc type it stands at gives (§8.7), made if new as first used at `at`;
    /// `None` when nothing in it changes. A proc whose position's type gives it not every type,
    /// or one still holding a type parameter, is named by none.
    fn named_value(
        &mut self,
        work: &mut Worklist<'a>,
        value: &Value,
        ty: &Type,
        at: (FileId, Span),
    ) -> Option<Value> {
        match (value, ty) {
            (Value::Nil, _) => None,
            (_, Type::Optional(inner)) => self.named_value(work, value, inner, at),
            (Value::Proc(ProcRef::Named(identity)), Type::Proc(want)) => {
                let decl = *work.generic.get(identity)?;
                let made = self.instance_fitting(work, decl, want, at)?;
                Some(Value::Proc(ProcRef::Named(made)))
            }
            (Value::List(items), Type::List(item)) => self
                .named_items(work, items, |_| Some((**item).clone()), at)
                .map(Value::List),
            (Value::Map(entries), Type::Map(_, item)) => self
                .named_entries(work, entries, |_| Some((**item).clone()), at)
                .map(Value::Map),
            (Value::Struct { name, fields }, Type::Struct { .. }) => {
                let types = self.struct_fields(ty)?;
                let type_of = |field: &str| {
                    types
                        .iter()
                        .find(|(name, ..)| *name == field)
                        .map(|(_, ty, ..)| ty.clone())
                };
                let fields = self.named_entries(work, fields, type_of, at)?;
                Some(Value::Struct {
                    name: name.clone(),
                    fields,
                })
            }
            // A result a proc builds at load is the member `.Ok(value)` or `.Err(error)`.
            (Value::Member { name, values }, Type::Result(ok, err)) => {
                let held = if name == OK_MEMBER { &**ok } else { &**err };
                let values = self.named_items(work, values, |_| Some(held.clone()), at)?;
                Some(Value::Member {
                    name: name.clone(),
                    values,
                })
            }
            (Value::Member { name, values }, Type::Enum(e)) => {
                let members = self.enum_members(e)?;
                let (_, types) = members
                    .iter()
                    .find(|(member, _)| *member == name.as_str())?;
                let types = Rc::clone(types);
                let values =
                    self.named_items(work, values, |place| types.get(place).cloned(), at)?;
                Some(Value::Member {
                    name: name.clone(),
                    values,
                })
            }
            (Value::Instance(instance), Type::Schema { .. }) => {
                let fields = self.schema_fields(ty)?;
                let type_of = |name: &str| {
                    fields.iter().find_map(|field| match &field.kind {
                        FieldKind::Value(ty) if field.field.name.name == name => Some(ty.clone()),
                        _ => None,
                    })
                };
                let renamed = self.named_entries(work, &instance.fields, type_of, at)?;
                let mut instance = instance.clone();
                instance.fields = renamed;
                Some(Value::Instance(instance))
            }
            (Value::Bound(bound), _) => {
                let params = self.bound_params(&bound.proc)?;
                let type_of = |name: &str| {
                    params
                        .iter()
                        .find(|param| param.name == name)
                        .map(|param| param.ty.clone())
                };
                let values = self.named_entries(work, &bound.values, type_of, at)?;
                Some(Value::Bound(Box::new(BoundProc {
                    proc: bound.proc.clone(),
                    values,
                })))
            }
            // The proc a composition runs second takes what the first returns.
            (Value::Composed(composed), Type::Proc(made)) => {
                let runs_first = self.proc_value_type(&composed.first);
                let then_takes = runs_first
                    .as_ref()
                    .and_then(|sig| sig.rets.first().cloned())
                    .unwrap_or(Type::Unknown);
                let then_ty = Type::Proc(Arc::new(ProcSig {
                    params: vec![ProcParam {
                        name: "y".to_owned(),
                        ty: then_takes,
                        mutable: false,
                        named_only: false,
                        optional: false,
                    }],
                    rets: made.rets.clone(),
                }));
                let first_ty = runs_first.map_or(Type::Unknown, Type::Proc);
                let first = self.named_value(work, &composed.first, &first_ty, at);
                let then = self.named_value(work, &composed.then, &then_ty, at);
                if first.is_none() && then.is_none() {
                    return None;
                }
                Some(Value::Composed(Box::new(Composed {
                    first: first.unwrap_or_else(|| composed.first.clone()),
                    then: then.unwrap_or_else(|| composed.then.clone()),
                })))
            }
            _ => None,
        }
    }

    /// `items` with each one whose type `type_of` gives by its place renamed by
    /// [`named_value`](Self::named_value); `None` when none changes.
    fn named_items(
        &mut self,
        work: &mut Worklist<'a>,
        items: &[Value],
        type_of: impl Fn(usize) -> Option<Type>,
        at: (FileId, Span),
    ) -> Option<Vec<Value>> {
        let mut changed = false;
        let renamed = items
            .iter()
            .enumerate()
            .map(|(place, item)| {
                let new = type_of(place).and_then(|ty| self.named_value(work, item, &ty, at));
                changed |= new.is_some();
                new.unwrap_or_else(|| item.clone())
            })
            .collect();
        changed.then_some(renamed)
    }

    /// `entries` with each value whose type `type_of` gives by its key renamed by
    /// [`named_value`](Self::named_value); `None` when none changes.
    fn named_entries(
        &mut self,
        work: &mut Worklist<'a>,
        entries: &Entries,
        type_of: impl Fn(&str) -> Option<Type>,
        at: (FileId, Span),
    ) -> Option<Entries> {
        let mut changed = false;
        let renamed: Entries = entries
            .iter()
            .map(|(key, value)| {
                let new = type_of(key).and_then(|ty| self.named_value(work, value, &ty, at));
                changed |= new.is_some();
                (key.clone(), new.unwrap_or_else(|| value.clone()))
            })
            .collect();
        changed.then_some(renamed)
    }

    /// The identity of the instance of proc `decl`, which takes type parameters, whose own
    /// type reads its types off `want`, made if new as first used at `at`; `None` when `want`
    /// gives not every type, or one still holding a type parameter.
    fn instance_fitting(
        &mut self,
        work: &mut Worklist<'a>,
        decl: &'a ast::Decl,
        want: &Arc<ProcSig>,
        at: (FileId, Span),
    ) -> Option<String> {
        let sig = self.proc_sig(decl);
        let owner = sig.vars.first()?.owner;
        let own = Type::Proc(self.proc_type(decl));
        let mut types = vec![None; sig.vars.len()];
        unify(&own, &Type::Proc(Arc::clone(want)), owner, &mut types);
        let types: Vec<Type> = types
            .into_iter()
            .map(|ty| ty.filter(|ty| ty.var_owner().is_none() && !ty.names_unknown()))
            .collect::<Option<_>>()?;
        let first = FirstUse {
            file: at.0,
            span: at.1,
            proc: decl.name.name.clone(),
            through: Vec::new(),
        };
        let made = self.make(work, decl, types, first, at)?;
        Some(work.identity(made))
    }

    /// The parameters of the proc a bound proc binds (§8.6): a top-level one by its identity,
    /// a local one by where its name starts; `None` for any other.
    fn bound_params(&mut self, proc: &ProcRef) -> Option<Vec<ProcParam>> {
        let decl = match proc {
            ProcRef::Named(identity) => self.proc_by_identity(identity)?,
            ProcRef::Local(file, at) => self.resolved.locals.defs.get(&(*file, *at))?.decl,
        };
        let sig = self.proc_sig(decl);
        Some(
            sig.params
                .iter()
                .filter_map(|param| match &param.ty {
                    ParamTy::Is(ty) => Some(ProcParam {
                        name: param.name.clone(),
                        ty: ty.clone(),
                        mutable: false,
                        named_only: param.named_only,
                        optional: false,
                    }),
                    _ => None,
                })
                .collect(),
        )
    }

    /// The type of `value` as a proc a composition runs first: a top-level or local proc's
    /// own; `None` for anything else.
    fn proc_value_type(&mut self, value: &Value) -> Option<Arc<ProcSig>> {
        let decl = match value {
            Value::Proc(ProcRef::Named(identity)) => self.proc_by_identity(identity)?,
            Value::Proc(ProcRef::Local(file, at)) => {
                self.resolved.locals.defs.get(&(*file, *at))?.decl
            }
            _ => return None,
        };
        if !decl.type_params().is_empty() {
            return None;
        }
        Some(self.proc_type(decl))
    }

    /// The top-level proc of identity `identity`.
    fn proc_by_identity(&self, identity: &str) -> Option<&'a ast::Decl> {
        self.resolved
            .packages
            .values()
            .flat_map(|package| package.names.values())
            .find(|declared| {
                declared.identity == identity && matches!(declared.decl.value, DeclValue::Proc(_))
            })
            .map(|declared| declared.decl)
    }
}

/// The uses, decodes and calls run at load each generic proc's body and defaults hold, by the
/// proc's file and the start of its name.
struct Held<'s, 'a> {
    uses: &'s HashMap<(FileId, usize), Vec<&'s GenericUse<'a>>>,
    decodes: &'s HashMap<(FileId, usize), Vec<&'s GenericDecode>>,
    calls: &'s HashMap<(FileId, usize), Vec<LoadCall>>,
}

impl Worklist<'_> {
    /// The identity of instance `index`: its written one, then `#2`, `#3`… after each made
    /// later than another of the same written identity.
    fn identity(&self, index: usize) -> String {
        let written = &self.making[index].written;
        let before = self.making[..index]
            .iter()
            .filter(|making| making.written == *written)
            .count();
        match before {
            0 => written.clone(),
            n => format!("{written}#{}", n + 1),
        }
    }
}

/// `deep is given a type that nests deeper than 32 levels`, or that `grown` says it is past
/// otherwise, at `span`, the use of proc `name` that would build it; `inner` when the use is
/// in an instance's body.
fn too_big(span: Span, name: &str, grown: &str, inner: bool) -> Diagnostic {
    let diag = Diagnostic::error(span, format!("{name} is given a type that {grown}"));
    if inner {
        diag.note(format!(
            "each call of {name} from here is given a type that holds the one before"
        ))
        .hint(format!(
            "pass {name} a value of a type that does not grow with each call"
        ))
    } else {
        diag.hint(format!(
            "give {name} a type that nests {MAX_TYPE_DEPTH} levels deep and is made of \
             {MAX_TYPE_PARTS} types at most"
        ))
    }
}

/// The error for the use at `span` that would build instance `written` past
/// [`MAX_INSTANCES`].
fn too_many(span: Span, written: &str) -> Diagnostic {
    Diagnostic::error(
        span,
        format!(
            "building {written} would make more than {MAX_INSTANCES} procs from type parameters"
        ),
    )
    .hint("call procs with type parameters with fewer types, or write a proc out for the types that need one")
}
