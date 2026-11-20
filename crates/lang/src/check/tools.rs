//! An agent's `~tools` (reference §7.6): a list written in place of the procs the agent calls,
//! each named directly, set by an `fn.partial`, or held by a name known at load, a constant or
//! a local never assigned again after its `:=`, followed to the proc it holds. So its name,
//! description and parameters come from its declaration. Each is a described proc of JSON
//! data, and its tool is kept for the IR by the item's place. Naming a proc there is no call
//! of it and no use of it as a value (§6.4): the agent decides whether to call it, bounded by
//! its own timeout.

use std::collections::{HashMap, HashSet};

use super::{assignment, key, strip_parens, Checker, Declared, Scope, Site, VALUE};
use crate::ast::{self, DeclValue, Expr, ExprKind, KindForm, Member};
use crate::diag::{Diagnostic, Label, LabelKind, Span};
use crate::doc::ProcDoc;
use crate::package::FileId;
use crate::resolve::{flatten, Target};
use crate::schema::TOOLS_GO_IN_ALLOW;
use crate::tool::ToolDef;
use crate::types::{show_types, with_article as a, Presence, SigParam, Type};

/// The hint of an item of `tools` that is no proc, written as a call or a block writes it.
fn name_a_proc(form: KindForm) -> &'static str {
    match form {
        KindForm::Call => "name a proc, as in tools=[ run_check ], or fn.partial(…) one",
        KindForm::Definition => "name a proc, as in tools run_check, or fn.partial(…) one",
    }
}

/// The hint of an item of `tools` that is a proc value whose declaration the load does not
/// know.
const NAME_IT_THERE: &str = "name the proc in the list, or fn.partial(…) it there: a tool's \
                             name and description come from its declaration";

/// What an item of `tools` is.
enum Item<'a> {
    /// A proc named directly, set by an `fn.partial`, or held by a name known at load.
    Proc(Named<'a>),
    /// An item that is reported.
    Reported,
    /// Neither, of its type.
    Other(Type),
}

/// A proc an item of `~tools` gives: its declaration, the parameters the agent sets, and
/// what it returns.
struct Named<'a> {
    decl: &'a ast::Decl,
    params: Vec<SigParam>,
    rets: Vec<Type>,
    /// The note each fault of the tool carries when the item is a name that holds the proc,
    /// at the proc's declaration; `None` for a proc written in place.
    held: Option<String>,
}

/// What a value of a proc type in `tools` holds (§9.8), as [`Checker::holds`] follows it.
enum Holds<'a> {
    /// A proc known at load, as the tool it is.
    Proc(Named<'a>),
    /// A proc read from a place the run fills, so known only as the run goes, with a note at
    /// that place where there is one.
    Running(Option<String>),
    /// A std function: the one a name holds, written as the chain ends at it, or `None` for
    /// one written in place.
    Std(Option<String>),
    /// Anything else: a value no one declaration gives, such as a call's result.
    Other,
}

impl<'a> Checker<'a> {
    /// Checks `value`, the `~tools` of an agent or of a call to one, its name at `at` (§9.8),
    /// written in form `form`, where the agent takes `~allow` when `allow`: a list written in
    /// place, empty or of procs, each a tool of its own name; in a block a lone item is a list
    /// of one. A list of strings is the agent's own tools, which go in `~allow` (§9.1).
    pub(super) fn tool_items(
        &mut self,
        sc: &mut Scope<'a>,
        at: Span,
        value: &'a Expr,
        allow: bool,
        form: KindForm,
    ) {
        self.tool_lists.insert((sc.file, at));
        // How a hint writes `allow` given `list`.
        let allow_written = |list: &str| match form {
            KindForm::Call => format!("write allow={list}"),
            KindForm::Definition => format!("write allow {list}"),
        };
        let items = match (&value.unparen().kind, form) {
            (ExprKind::List(items), _) => items.as_slice(),
            // A name that holds a list of strings is the kind's own tools, as a call's is.
            (ExprKind::Name(_), KindForm::Definition)
                if allow
                    && self.generic_proc(sc, value).is_none()
                    && self.named_proc(sc, value).is_none()
                    && self.expr(sc, value, None, VALUE) == Type::List(Box::new(Type::String)) =>
            {
                let text = self.text(sc.file, value.span);
                let diag = Diagnostic::error(at, TOOLS_GO_IN_ALLOW).hint(allow_written(text));
                self.push(sc.file, diag);
                return;
            }
            (_, KindForm::Definition) => std::slice::from_ref(value),
            (_, KindForm::Call) => {
                let ty = self.expr(sc, value, None, VALUE);
                let strings = Type::List(Box::new(Type::String));
                let diag = if allow && ty == strings {
                    let text = self.text(sc.file, value.span);
                    Diagnostic::error(at, TOOLS_GO_IN_ALLOW).hint(allow_written(text))
                } else if matches!(ty, Type::Unknown | Type::Never) {
                    return;
                } else {
                    Diagnostic::error(value.span, "tools is a list of procs written in place")
                        .hint("write tools=[ run_check, … ]")
                };
                self.push(sc.file, diag);
                return;
            }
        };
        // An empty list gives no tools, and a call's takes the agent's away for that call.
        if items.is_empty() {
            return;
        }
        let mut named = Vec::with_capacity(items.len());
        // The items that are no proc, with their types.
        let mut others: Vec<(&'a Expr, Type)> = Vec::new();
        for item in items {
            match self.tool_proc(sc, item, form) {
                Item::Proc(proc) => named.push((item, proc)),
                Item::Reported => {}
                Item::Other(ty) => others.push((item, ty)),
            }
        }
        let strings: Vec<&str> = others
            .iter()
            .filter(|(_, ty)| *ty == Type::String)
            .map(|(item, _)| self.text(sc.file, item.span))
            .collect();
        if allow && named.is_empty() && strings.len() == items.len() {
            // A list of the agent's own tools, reported once.
            let text = self.text(sc.file, value.span);
            let written = match form {
                _ if !text.contains('\n') => text,
                KindForm::Call => "[ … ]",
                KindForm::Definition => "…",
            };
            self.push(
                sc.file,
                Diagnostic::error(at, TOOLS_GO_IN_ALLOW).hint(allow_written(written)),
            );
            return;
        }
        let strings = match form {
            KindForm::Call => format!("[ {} ]", strings.join(", ")),
            KindForm::Definition => strings.join(", "),
        };
        let strings = allow_written(&strings);
        for (item, ty) in others {
            self.not_a_tool(sc, item, &ty, allow.then_some(strings.as_str()), form);
        }
        let mut seen: HashMap<&str, Span> = HashMap::new();
        for (item, proc) in named {
            let name = proc.decl.name.name.as_str();
            if seen.insert(name, item.span).is_some() {
                self.push(
                    sc.file,
                    Diagnostic::error(item.span, format!("tools holds two tools named {name}"))
                        .hint("a tool is known by its proc's name: keep one"),
                );
                continue;
            }
            if let Some(def) = self.tool_def(sc, item.span, &proc) {
                self.tools.insert((sc.file, item.span), def);
            }
        }
    }

    /// The proc item `item` of `~tools` names directly, sets by an `fn.partial` or holds as a
    /// name known at load, with the parameters it leaves the agent; any other item with its
    /// type. A hint writes the list in form `form`.
    fn tool_proc(&mut self, sc: &mut Scope<'a>, item: &'a Expr, form: KindForm) -> Item<'a> {
        if let Some(decl) = self.generic_proc(sc, item) {
            let shown = self.text(sc.file, item.span);
            self.generic_tool(sc, decl, item.span, shown);
            return Item::Reported;
        }
        if let Some(decl) = self.named_proc(sc, item) {
            return Item::Proc(self.whole_proc(decl, None));
        }
        if let ExprKind::Call { callee, args } = &item.unparen().kind {
            if self.is_partial(sc, callee) {
                return match self.partial_of(sc, item, args) {
                    Some(of) => Item::Proc(Named {
                        decl: of.decl,
                        params: of.unset,
                        rets: of.rets,
                        held: None,
                    }),
                    None => Item::Reported,
                };
            }
        }
        let ty = self.expr(sc, item, None, VALUE);
        // A map read in code is a `T?` (§6.5), so a map of procs is read as an optional one.
        let proc_value = match &ty {
            Type::Proc(_) => true,
            Type::Optional(inner) => {
                matches!(**inner, Type::Proc(_))
                    && matches!(item.unparen().kind, ExprKind::Index { .. })
            }
            _ => false,
        };
        if !proc_value {
            return Item::Other(ty);
        }
        match self.holds(sc, item) {
            Holds::Proc(held) if !held.decl.type_params().is_empty() => {
                self.generic_tool(sc, held.decl, item.span, &held.decl.name.name);
                Item::Reported
            }
            Holds::Proc(held) => Item::Proc(held),
            Holds::Running(note) => {
                self.known_as_it_runs(sc, item, note);
                Item::Reported
            }
            Holds::Std(std) => {
                let shown = self.text(sc.file, item.span);
                self.push(sc.file, std_function(item, shown, std.as_deref(), form));
                Item::Reported
            }
            // Report it as the proc it holds, the nil of a map read aside.
            Holds::Other => Item::Other(ty.non_nil().clone()),
        }
    }

    /// Reports proc `decl`, given at `at` of `tools`, which takes type parameters: a tool's
    /// parameters are a schema the model fills in, so each has one type (§8.7). The hint
    /// writes a proc that calls `calls`.
    fn generic_tool(&mut self, sc: &Scope<'a>, decl: &ast::Decl, at: Span, calls: &str) {
        self.takes_types(
            sc,
            decl,
            at,
            "a tool's proc takes no type parameters",
            format!("declare a proc with its types written out that calls {calls}"),
        );
    }

    /// The tool proc `decl` is with every parameter its own, `held` the note of a name that
    /// holds it.
    fn whole_proc(&mut self, decl: &'a ast::Decl, held: Option<String>) -> Named<'a> {
        let sig = self.proc_sig(decl);
        Named {
            decl,
            params: sig.params.clone(),
            rets: sig.rets.clone(),
            held,
        }
    }

    /// What `item` of `tools`, a value of a proc type, holds (§9.8). It is followed through
    /// each local declared with `:=` that no later statement of its block assigns again, and
    /// through each constant, to the proc or the `fn.partial` the chain ends at, which is
    /// known at load. A parameter, a loop variable, a name a `match` arm binds, a local
    /// assigned again, and a field or item read in code off a local or a call, are places the
    /// run fills. Any other value, a call's result among them, gives no one declaration.
    fn holds(&mut self, sc: &Scope<'a>, item: &'a Expr) -> Holds<'a> {
        // The constant the chain has reached, whose value no local of the code reaches into.
        let mut site: Option<Scope<'a>> = None;
        // Each local and constant followed, by its file and name, so a cycle ends.
        let mut seen: HashSet<(FileId, Span)> = HashSet::new();
        let mut expr = item;
        loop {
            let here = site.as_ref().unwrap_or(sc);
            let e = strip_parens(expr);
            let local = match &e.kind {
                ExprKind::Name(name) if site.is_none() => sc.local(name),
                _ => None,
            };
            if let Some(local) = local {
                if !seen.insert((sc.file, local.span)) {
                    return Holds::Other;
                }
                let name = local.name;
                let note = match local.declared {
                    Declared::Let { value, rest } if matches!(local.ty, Type::Proc(_)) => {
                        if let Some(again) = assignment(rest, name) {
                            let again = self.at(sc.file, again);
                            return Holds::Running(Some(format!(
                                "{name} is assigned again here {again}"
                            )));
                        }
                        expr = value;
                        continue;
                    }
                    // A local of an optional proc type, narrowed, or one a call's result is
                    // destructured into.
                    Declared::Let { .. } | Declared::Destructured => return Holds::Other,
                    Declared::Param => format!("parameter {name} is declared here"),
                    Declared::Loop | Declared::Matched => format!("{name} is declared here"),
                };
                let declared = self.at(sc.file, local.span);
                return Holds::Running(Some(format!("{note} {declared}")));
            }
            if let ExprKind::Call { callee, .. } = &e.kind {
                if !self.is_partial(here, callee) {
                    return Holds::Other;
                }
                let Some(of) = self.partials.get(&(here.file, e.span)).cloned() else {
                    return Holds::Other;
                };
                return Holds::Proc(Named {
                    held: self.held_note(sc, item, of.decl),
                    decl: of.decl,
                    params: of.unset,
                    rets: of.rets,
                });
            }
            if let Some(decl) = self.named_decl(here, e) {
                let value = match &decl.value {
                    DeclValue::Proc(_) => {
                        let held = self.held_note(sc, item, decl);
                        return Holds::Proc(self.whole_proc(decl, held));
                    }
                    DeclValue::Const(value) => value,
                    _ => return Holds::Other,
                };
                let Some(file) = self.sites.get(&key(decl)).map(|site| site.file) else {
                    return Holds::Other;
                };
                if !seen.insert((file, decl.name.span)) {
                    return Holds::Other;
                }
                // Type the constant first, so the `fn.partial` its value is has been recorded.
                self.const_type(decl);
                site = Some(Scope::new(file, Site::LoadTime));
                expr = value;
                continue;
            }
            if self.is_std_function(here, e) {
                let held = !std::ptr::eq(expr, item);
                return Holds::Std(held.then(|| self.text(here.file, e.span).to_owned()));
            }
            return match &e.kind {
                ExprKind::Field { .. } | ExprKind::Index { .. } if site.is_none() => {
                    self.read_off(sc, e)
                }
                _ => Holds::Other,
            };
        }
    }

    /// What `read`, a field or an item read in code, holds (§9.8): a proc the run fills when
    /// its path is rooted in a local or a call's result, with a note at the field's
    /// declaration where the load can name it; one known at load otherwise, read off a
    /// constant or a package's member, which no one declaration gives.
    fn read_off(&self, sc: &Scope<'a>, read: &Expr) -> Holds<'a> {
        let mut root = read;
        while let ExprKind::Field { base, .. } | ExprKind::Index { base, .. } = &root.kind {
            root = strip_parens(base);
        }
        let filled = match &root.kind {
            ExprKind::Name(name) => sc.local(name).is_some(),
            ExprKind::Call { .. } => true,
            _ => false,
        };
        if !filled {
            return Holds::Other;
        }
        Holds::Running(match &read.kind {
            ExprKind::Field { .. } => self.field_note(sc, read),
            _ => None,
        })
    }

    /// The note of `read`, a field read off a local of the code through fields of structs:
    /// where the field it ends at is declared, in the struct that has it. `None` for a path
    /// through anything else.
    fn field_note(&self, sc: &Scope<'a>, read: &Expr) -> Option<String> {
        let (root, members) = flatten(read);
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        let mut ty = sc.local_read(name)?;
        let mut note = None;
        for (member, _) in members {
            let Member::Name(field) = member else {
                return None;
            };
            let fields = self.struct_fields(&ty)?;
            let (_, field_ty, file, at) = fields.iter().find(|(name, ..)| *name == field.name)?;
            note = Some(format!(
                "field {} of {ty} is declared here {}",
                field.name,
                self.at(*file, *at)
            ));
            ty = field_ty.clone();
        }
        note
    }

    /// The note of each fault of the tool `item` of `tools` gives by holding proc `decl`:
    /// where the proc is declared.
    fn held_note(&self, sc: &Scope<'a>, item: &Expr, decl: &ast::Decl) -> Option<String> {
        let site = self.sites.get(&key(decl))?;
        let shown = self.text(sc.file, item.span);
        Some(format!(
            "{shown} holds {}, declared here {}",
            decl.name.name,
            self.at(site.file, decl.name.span)
        ))
    }

    /// Reports `item` of `tools`, which holds a proc known only as the run goes (§9.8), with
    /// `note` at the place the run fills, where there is one.
    fn known_as_it_runs(&mut self, sc: &Scope<'a>, item: &Expr, note: Option<String>) {
        let shown = self.text(sc.file, item.span);
        let mut diag = Diagnostic::error(
            item.span,
            format!(
                "tools takes procs known at load, and which proc {shown} holds is known only as \
                 the run goes"
            ),
        );
        if let Some(note) = note {
            diag = diag.note(note);
        }
        self.push(sc.file, diag.hint(NAME_IT_THERE));
    }

    /// Reports `item` of `~tools`, of type `ty`, which is no proc named directly: a proc
    /// value, whose declaration it does not name, or anything else, its hint written in form
    /// `form`. A string is the agent's own tool where it takes `~allow`, `allow` the hint that
    /// writes the strings there.
    fn not_a_tool(
        &mut self,
        sc: &Scope<'a>,
        item: &Expr,
        ty: &Type,
        allow: Option<&str>,
        form: KindForm,
    ) {
        let shown = self.text(sc.file, item.span);
        let diag = match (ty, allow) {
            (Type::Unknown | Type::Never, _) => return,
            (Type::String, Some(allow)) => {
                Diagnostic::error(item.span, TOOLS_GO_IN_ALLOW).hint(allow)
            }
            (Type::Proc(_), _) if self.is_std_function(sc, item) => {
                std_function(item, shown, None, form)
            }
            (Type::Proc(_), _) => Diagnostic::error(
                item.span,
                format!("tools takes procs by name, and {shown} is a {ty} value"),
            )
            .hint(NAME_IT_THERE),
            _ => Diagnostic::error(
                item.span,
                format!("tools takes procs, and {shown} is {}", a(ty)),
            )
            .hint(name_a_proc(form)),
        };
        self.push(sc.file, diag);
    }

    /// Whether `item` names a std or prelude function, `str.trim` or `len`.
    fn is_std_function(&self, sc: &Scope<'a>, item: &Expr) -> bool {
        let (root, _) = flatten(item.unparen());
        let ExprKind::Name(name) = &root.kind else {
            return false;
        };
        sc.local(name).is_none()
            && matches!(
                self.lookup(sc.file, name, root.span),
                Some(Target::Std(_) | Target::Prelude(_))
            )
    }

    /// The tool proc `proc` is, named at `at` in `~tools` (§9.8): it has a description, an
    /// `@param` for each parameter the agent sets and an `@return` when it returns a value,
    /// and each of them is JSON data. `None` for a proc that falls short, which is reported,
    /// each fault with the note of a name that holds the proc first.
    fn tool_def(&mut self, sc: &Scope<'a>, at: Span, proc: &Named<'a>) -> Option<ToolDef> {
        let name = proc.decl.name.name.as_str();
        let doc = self
            .sites
            .get(&key(proc.decl))
            .map(|site| ProcDoc::read(site.trivia, name))
            .unwrap_or_default();
        let mut faults = Vec::new();
        if doc.description.is_none() {
            faults.push(
                Diagnostic::error(at, format!("tool {name} has no /// description")).hint(format!(
                    "describe it in /// lines directly above {name} :: proc(…)"
                )),
            );
        }
        let mut params = Vec::with_capacity(proc.params.len());
        for param in &proc.params {
            let text = doc
                .params
                .iter()
                .find(|tag| tag.name == param.name)
                .map(|tag| tag.tag.text.clone());
            if text.is_none() {
                faults.push(
                    Diagnostic::error(at, format!("tool {name} has no @param for {}", param.name))
                        .hint(format!(
                            "add /// @param {} <what it is> above {name}",
                            param.name
                        )),
                );
            }
            params.push((param.name.as_str(), param.ty.ty(), text));
        }
        let returns = doc.returns.first().map(|tag| tag.text.as_str());
        if returns.is_none() && !proc.rets.is_empty() {
            let rets = show_types(&proc.rets);
            faults.push(
                Diagnostic::error(at, format!("tool {name} returns {rets} and has no @return"))
                    .hint(format!("add /// @return <what it gives> above {name}")),
            );
        }
        let shapes = self.tool_shapes(at, name, &params, &proc.rets);
        if let Err(misfits) = &shapes {
            faults.extend(misfits.iter().cloned());
        }
        let ok = faults.is_empty();
        for fault in faults {
            let fault = match &proc.held {
                Some(note) => noted(fault, note),
                None => fault,
            };
            self.push(sc.file, fault);
        }
        let (input, returned) = shapes.ok().filter(|_| ok)?;
        let mut description = doc.description.unwrap_or_default();
        if let (Some(text), false) = (returns, proc.rets.is_empty()) {
            description.push_str("\n\nReturns: ");
            description.push_str(text);
        }
        Some(ToolDef {
            name: name.to_owned(),
            description,
            input,
            required: proc
                .params
                .iter()
                .map(|param| !param.named_only || param.presence == Presence::Required)
                .collect(),
            returns: returned,
        })
    }
}

/// The error of `item` of `tools`, written `shown`: a std function, or a name that holds
/// `held`, one written as the chain ends at it.
fn std_function(item: &Expr, shown: &str, held: Option<&str>, form: KindForm) -> Diagnostic {
    let what = match held {
        Some(std) => format!("{shown} holds {std}, a std function"),
        None => format!("{shown} is a std function"),
    };
    Diagnostic::error(item.span, format!("tools takes procs, and {what}")).hint(name_a_proc(form))
}

/// `fault` with `note` as its first label, so the note reads above the fault's hint, as a
/// note does everywhere.
fn noted(mut fault: Diagnostic, note: &str) -> Diagnostic {
    fault.labels.insert(
        0,
        Label {
            kind: LabelKind::Note,
            message: note.to_owned(),
            at: None,
        },
    );
    fault
}
