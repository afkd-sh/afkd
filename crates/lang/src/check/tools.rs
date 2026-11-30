//! An agent's `~tools` (reference §7.6): the procs the agent calls, any expression of a list of
//! procs. A list written in place has each item checked here as far as the load knows its
//! proc: a proc named directly, set by an `fn.partial`, or held by a name known at load, a
//! constant or a local never assigned again after its `:=`, followed to the proc it holds. So
//! its name, description and parameters come from its declaration, and each is a described
//! proc of JSON data. Every other item of a proc type, and every list given as a value, is
//! checked by its type alone, a list of procs whose parameters and returns are JSON data: a
//! proc value carries its declaration's tool, and the run finds it by the value
//! ([`ProcTool`]). Naming a proc there is no call of it and no use of it as a value (§6.4):
//! the agent decides whether to call it, bounded by its own timeout.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::generic::takes_types_message;
use super::{assignment, key, strip_parens, Checker, Declared, Scope, Site, VALUE};
use crate::ast::{self, DeclValue, Expr, ExprKind, KindForm};
use crate::diag::{Diagnostic, Label, LabelKind, Span};
use crate::doc::ProcDoc;
use crate::package::FileId;
use crate::resolve::{and_list, flatten, Target};
use crate::schema::TOOLS_GO_IN_ALLOW;
use crate::tool::{by_name_fault, std_function_fault, two_tools_fault, ProcTool, ToolDef};
use crate::types::{show_types, with_article as a, Presence, ProcSig, SigParam, Type};

/// What a `~tools` argument takes (§9.8), as the IR builder needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolsGiven {
    /// A list written in place: the proc type of each item, as a message writes it.
    Written(Vec<String>),
    /// A list given as a value: the type of its items, as a message writes it.
    Listed(String),
}

/// What an error says of a tool whose proc takes type parameters.
const GENERIC_TOOL: &str = "a tool's proc takes no type parameters";

/// The hint of an item of `tools` that is no proc, written as a call or a block writes it.
fn name_a_proc(form: KindForm) -> &'static str {
    match form {
        KindForm::Call => "name a proc, as in tools=[ run_check ], or fn.partial(…) one",
        KindForm::Definition => "name a proc, as in tools run_check, or fn.partial(…) one",
    }
}

/// The hint of an item of `tools` that is a composed proc value, which no declaration gives.
const NAME_IT_THERE: &str = "name the proc in the list, or fn.partial(…) it there: a tool's \
                             name and description come from its declaration";

/// What an item of `tools` is.
enum Item<'a> {
    /// A proc named directly, set by an `fn.partial`, or held by a name known at load.
    Proc(Named<'a>),
    /// A proc value the load does not know, of this proc type: resolved as the run goes.
    Run(Type),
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

impl Named<'_> {
    /// The proc type the item has: the parameters the agent sets, and what it returns.
    fn ty(&self) -> Type {
        Type::Proc(Arc::new(ProcSig {
            params: self.params.iter().map(SigParam::proc_param).collect(),
            rets: self.rets.clone(),
        }))
    }
}

/// What a value of a proc type in `tools` holds (§9.8), as [`Checker::holds`] follows it.
enum Holds<'a> {
    /// A proc known at load, as the tool it is.
    Proc(Named<'a>),
    /// A std function: the one a name holds, written as the chain ends at it, or `None` for
    /// one written in place.
    Std(Option<String>),
    /// A proc the chain ends at an `fn.compose` call of, which no one declaration gives.
    Composed,
    /// Any other value: a parameter, a field, a loop variable or a call's result, a proc the
    /// run finds.
    Run,
}

impl<'a> Checker<'a> {
    /// Checks `value`, the `~tools` of an agent or of a call to one, its name at `at` (§9.8),
    /// written in form `form`, where the agent takes `~allow` when `allow`: any expression of
    /// a list of procs. A list written in place, empty or of procs, has each item checked as
    /// far as the load knows its proc, each a tool of its own name; in a block a lone item is
    /// a list of one. Any other expression is checked by its type. A list of strings is the
    /// agent's own tools, which go in `~allow` (§9.1).
    pub(super) fn tool_items(
        &mut self,
        sc: &mut Scope<'a>,
        at: Span,
        value: &'a Expr,
        allow: bool,
        form: KindForm,
    ) {
        self.tool_lists
            .insert((sc.file, at), ToolsGiven::Written(Vec::new()));
        // How a hint writes `allow` given `list`.
        let allow_written = |list: &str| match form {
            KindForm::Call => format!("write allow={list}"),
            KindForm::Definition => format!("write allow {list}"),
        };
        let items = match &value.unparen().kind {
            ExprKind::List(items) => items.as_slice(),
            // A proc named directly or set by an `fn.partial` is a block's lone item.
            _ if form == KindForm::Definition && self.names_a_proc(sc, value) => {
                std::slice::from_ref(value)
            }
            _ => {
                let ty = self.expr(sc, value, None, VALUE);
                let strings = Type::List(Box::new(Type::String));
                if matches!(ty, Type::Unknown | Type::Never) {
                    return;
                }
                if allow && ty == strings {
                    let text = self.text(sc.file, value.span);
                    let diag = Diagnostic::error(at, TOOLS_GO_IN_ALLOW).hint(allow_written(text));
                    self.push(sc.file, diag);
                    return;
                }
                if let Type::List(item) = &ty {
                    if let Type::Proc(sig) = &**item {
                        let shown = self.text(sc.file, value.span);
                        self.tool_type(sc.file, value.span, shown, sig);
                        self.tool_lists
                            .insert((sc.file, at), ToolsGiven::Listed(item.to_string()));
                        return;
                    }
                    if matches!(**item, Type::Unknown | Type::Never) {
                        return;
                    }
                }
                // A block's lone item is a list of one; a call's value is a list.
                if form == KindForm::Definition {
                    std::slice::from_ref(value)
                } else {
                    let shown = self.text(sc.file, value.span);
                    let hint = match ty {
                        Type::Proc(_) => format!("write tools=[ {shown} ]"),
                        _ => "write tools=[ run_check, … ]".to_owned(),
                    };
                    let diag = Diagnostic::error(
                        value.span,
                        format!("tools is a list of procs, and {shown} is {}", a(&ty)),
                    )
                    .hint(hint);
                    self.push(sc.file, diag);
                    return;
                }
            }
        };
        // An empty list gives no tools, and a call's takes the agent's away for that call.
        if items.is_empty() {
            return;
        }
        let mut named = Vec::with_capacity(items.len());
        // The proc type of each item, as a message writes it, in order.
        let mut types = Vec::with_capacity(items.len());
        // The items that are no proc, with their types.
        let mut others: Vec<(&'a Expr, Type)> = Vec::new();
        for item in items {
            match self.tool_proc(sc, item, form) {
                Item::Proc(proc) => {
                    types.push(proc.ty().to_string());
                    named.push((item, proc));
                }
                Item::Run(ty) => {
                    types.push(ty.to_string());
                    if let Type::Proc(sig) = &ty {
                        let shown = self.text(sc.file, item.span);
                        self.tool_type(sc.file, item.span, shown, sig);
                    }
                }
                Item::Reported => types.push(String::new()),
                Item::Other(ty) => {
                    types.push(String::new());
                    others.push((item, ty));
                }
            }
        }
        self.tool_lists
            .insert((sc.file, at), ToolsGiven::Written(types));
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
                    Diagnostic::error(item.span, two_tools_fault(name))
                        .hint("a tool is known by its proc's name: keep one"),
                );
                continue;
            }
            self.tool_def(sc, item.span, &proc);
        }
    }

    /// Whether `expr` names a proc directly or sets one by an `fn.partial`: an item of
    /// `tools` that is no list.
    fn names_a_proc(&self, sc: &Scope<'a>, expr: &Expr) -> bool {
        if self.named_proc(sc, expr).is_some() {
            return true;
        }
        match &expr.unparen().kind {
            ExprKind::Call { callee, .. } => self.is_partial(sc, callee),
            _ => false,
        }
    }

    /// The proc item `item` of `~tools` names directly, sets by an `fn.partial` or holds as a
    /// name known at load, with the parameters it leaves the agent; a proc value the load
    /// does not know, with its type; any other item with its type. A hint writes the list in
    /// form `form`.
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
        // A map or list read in code is a `T?` (§3.6, §6.5), so a map or list of procs is
        // read as an optional one.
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
            Holds::Std(std) => {
                let shown = self.text(sc.file, item.span);
                self.push(sc.file, std_function(item, shown, std.as_deref(), form));
                Item::Reported
            }
            // Report it as the proc it holds, the nil of a map or list read aside.
            Holds::Composed => Item::Other(ty.non_nil().clone()),
            Holds::Run => Item::Run(ty.non_nil().clone()),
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
            GENERIC_TOOL,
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
    /// known at load, or to an `fn.compose`, which no one declaration gives. A parameter, a
    /// loop variable, a name a `match` arm binds, a local assigned again, a field or item
    /// read, and a call's result are procs the run finds.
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
                    return Holds::Run;
                }
                let name = local.name;
                match local.declared {
                    Declared::Let { value, rest } if matches!(local.ty, Type::Proc(_)) => {
                        if assignment(rest, name).is_some() {
                            return Holds::Run;
                        }
                        expr = value;
                        continue;
                    }
                    // A local of an optional proc type, narrowed, one a call's result is
                    // destructured into, a parameter, a loop variable or a name a match arm
                    // binds.
                    _ => return Holds::Run,
                }
            }
            if let ExprKind::Call { callee, .. } = &e.kind {
                if self.is_partial(here, callee) {
                    let Some(of) = self.partials.get(&(here.file, e.span)).cloned() else {
                        return Holds::Run;
                    };
                    return Holds::Proc(Named {
                        held: self.held_note(sc, item, of.decl),
                        decl: of.decl,
                        params: of.unset,
                        rets: of.rets,
                    });
                }
                let composes = self
                    .std_callee(here, callee)
                    .is_some_and(|f| f.composes_procs());
                return if composes {
                    Holds::Composed
                } else {
                    Holds::Run
                };
            }
            if let Some(decl) = self.named_decl(here, e) {
                let value = match &decl.value {
                    DeclValue::Proc(_) => {
                        let held = self.held_note(sc, item, decl);
                        return Holds::Proc(self.whole_proc(decl, held));
                    }
                    DeclValue::Const(value) => value,
                    _ => return Holds::Run,
                };
                let Some(file) = self.sites.get(&key(decl)).map(|site| site.file) else {
                    return Holds::Run;
                };
                if !seen.insert((file, decl.name.span)) {
                    return Holds::Run;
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
            return Holds::Run;
        }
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

    /// Reports `item` of `~tools`, of type `ty`, which is no proc the load knows: a composed
    /// proc value, whose declaration no one gives, or anything else, its hint written in form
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
            (Type::Proc(_), _) => {
                Diagnostic::error(item.span, by_name_fault(shown, &ty.to_string()))
                    .hint(NAME_IT_THERE)
            }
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

    /// Records that proc `decl` is used as a value, or as an item of `~tools`, that leaves
    /// the parameters `unset` to whoever calls it, so the proc's tool is carried for it.
    pub(super) fn tool_used(&mut self, decl: &'a ast::Decl, unset: Vec<String>) {
        let known = self
            .tool_uses
            .iter()
            .any(|(used, names)| std::ptr::eq(*used, decl) && *names == unset);
        if !known {
            self.tool_uses.push((decl, unset));
        }
    }

    /// The cards of every use [`tool_used`](Self::tool_used) recorded, one for each proc and
    /// set of parameters bound: the tool it is, or the load's messages for why it is none,
    /// joined by `; `. A proc that takes type parameters is no tool.
    pub(super) fn proc_cards(&mut self) {
        for (decl, unset) in std::mem::take(&mut self.tool_uses) {
            let Some(file) = self.sites.get(&key(decl)).map(|site| site.file) else {
                continue;
            };
            let sig = self.proc_sig(decl);
            let mut bound: Vec<String> = sig
                .params
                .iter()
                .filter(|param| !unset.contains(&param.name))
                .map(|param| param.name.clone())
                .collect();
            bound.sort();
            let cards = self.proc_tools.entry((file, decl.name.span)).or_default();
            if cards.iter().any(|card| card.bound == bound) {
                continue;
            }
            let tool = if decl.type_params().is_empty() {
                let params: Vec<SigParam> = sig
                    .params
                    .iter()
                    .filter(|param| unset.contains(&param.name))
                    .cloned()
                    .collect();
                self.tool_of(decl.name.span, decl, &params, &sig.rets)
                    .map_err(|faults| {
                        let messages: Vec<String> =
                            faults.into_iter().map(|fault| fault.message).collect();
                        messages.join("; ")
                    })
            } else {
                Err(takes_types_message(GENERIC_TOOL, decl))
            };
            self.proc_tools
                .entry((file, decl.name.span))
                .or_default()
                .push(ProcTool { bound, tool });
        }
    }

    /// Checks the tool `proc` is, named at `at` in `~tools` (§9.8), and keeps its use for the
    /// card the run finds it by. Each fault is reported with the note of a name that holds the
    /// proc first.
    fn tool_def(&mut self, sc: &Scope<'a>, at: Span, proc: &Named<'a>) {
        let unset = proc.params.iter().map(|param| param.name.clone()).collect();
        self.tool_used(proc.decl, unset);
        let Err(faults) = self.tool_of(at, proc.decl, &proc.params, &proc.rets) else {
            return;
        };
        for fault in faults {
            let fault = match &proc.held {
                Some(note) => noted(fault, note),
                None => fault,
            };
            self.push(sc.file, fault);
        }
    }

    /// The tool proc `decl` is with the parameters `params` left for the agent, returning
    /// `rets`, named at `at` (§9.8): it has a summary, an item of its `Parameters:` block for
    /// each parameter the agent sets and a `Returns` paragraph when it returns a value, and
    /// each of them is JSON data. The faults of a proc that falls short, in the order the load
    /// reports them.
    fn tool_of(
        &self,
        at: Span,
        decl: &ast::Decl,
        params: &[SigParam],
        rets: &[Type],
    ) -> Result<ToolDef, Vec<Diagnostic>> {
        let name = decl.name.name.as_str();
        let doc = self
            .sites
            .get(&key(decl))
            .map_or_default(|site| ProcDoc::read(site.trivia));
        let mut faults = Vec::new();
        // The agent calls it with values, and no variable of its own to change.
        let by_reference: Vec<&str> = params
            .iter()
            .filter(|param| param.mutable)
            .map(|param| param.name.as_str())
            .collect();
        if !by_reference.is_empty() {
            faults.push(
                Diagnostic::error(
                    at,
                    format!(
                        "a tool's proc takes no mut parameter, and {name} has {}",
                        and_list(&by_reference)
                    ),
                )
                .hint("drop the mut, and return what the proc changes"),
            );
        }
        if doc.summary.is_none() {
            faults.push(
                Diagnostic::error(at, format!("tool {name} has no /// description")).hint(format!(
                    "describe it in /// lines directly above {name} :: proc(…)"
                )),
            );
        }
        let mut documented = Vec::with_capacity(params.len());
        for param in params {
            let text = doc
                .params
                .iter()
                .find(|item| item.name == param.name)
                .map(|item| item.text.clone());
            if text.is_none() {
                faults.push(
                    Diagnostic::error(
                        at,
                        format!("tool {name} has no Parameters item for {}", param.name),
                    )
                    .hint(format!(
                        "add ///   {} : <what it is> under /// Parameters: above {name}",
                        param.name
                    )),
                );
            }
            documented.push((param.name.as_str(), param.ty.ty(), text));
        }
        let returns = doc
            .returns
            .as_ref()
            .map(|paragraph| paragraph.text.as_str());
        if returns.is_none() && !rets.is_empty() {
            let rets = show_types(rets);
            faults.push(
                Diagnostic::error(
                    at,
                    format!("tool {name} returns {rets} and has no Returns paragraph"),
                )
                .hint(format!(
                    "end the /// lines above {name} with /// Returns <what it gives>."
                )),
            );
        }
        let shapes = self.tool_shapes(at, name, &documented, rets);
        if let Err(misfits) = &shapes {
            faults.extend(misfits.iter().cloned());
        }
        let (input, returned) = match shapes {
            Ok(shapes) if faults.is_empty() => shapes,
            _ => return Err(faults),
        };
        let mut description = doc.summary.unwrap_or_default();
        if let (Some(text), false) = (returns, rets.is_empty()) {
            description.push_str("\n\n");
            description.push_str(text);
        }
        Ok(ToolDef {
            name: name.to_owned(),
            description,
            input,
            required: params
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
    let message = match held {
        Some(std) => format!("tools takes procs, and {shown} holds {std}, a std function"),
        None => std_function_fault(shown),
    };
    Diagnostic::error(item.span, message).hint(name_a_proc(form))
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
