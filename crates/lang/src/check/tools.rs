//! An agent's `~tools` (lang-v2 §9.8): a list written in place of the procs the agent calls,
//! each named directly or set by an `fn.partial`, so its name, description and parameters come from
//! its declaration. Each is a described proc of JSON data, and its tool is kept for the IR by
//! the item's place. Naming a proc there is no call of it and no use of it as a value (§8.2):
//! the agent decides whether to call it, bounded by its own timeout.

use std::collections::HashMap;

use super::{key, Checker, Scope, VALUE};
use crate::ast::{self, Arg, Expr, ExprKind};
use crate::diag::{Diagnostic, Span};
use crate::doc::ProcDoc;
use crate::resolve::{flatten, Target};
use crate::schema::TOOLS_GO_IN_ALLOW;
use crate::tool::ToolDef;
use crate::types::{show_types, with_article as a, Presence, SigParam, Type};

/// The hint of an item of `tools` that is no proc.
const NAME_A_PROC: &str = "name a proc, as in tools=[ run_check ], or fn.partial(…) one";

/// What an item of `tools` is.
enum Item<'a> {
    /// A proc named directly or set by an `fn.partial`.
    Proc(Named<'a>),
    /// An `fn.partial` that is reported.
    Reported,
    /// Neither.
    Other,
}

/// A proc an item of `~tools` names: its declaration, the parameters the agent sets, and
/// what it returns.
struct Named<'a> {
    decl: &'a ast::Decl,
    params: Vec<SigParam>,
    rets: Vec<Type>,
}

impl<'a> Checker<'a> {
    /// Checks `arg`, the `~tools` of an agent or of a call to one (§9.8), whose call takes
    /// `~allow` when `allow`: a list written in place, empty or of procs, each a tool of its
    /// own name. A list of strings is the agent's own tools, which go in `~allow` (§9.1).
    pub(super) fn tool_items(&mut self, sc: &mut Scope<'a>, arg: &'a Arg, allow: bool) {
        let value = &arg.value;
        let at = arg.name.as_ref().map_or(arg.span, |name| name.span);
        self.tool_lists.insert((sc.file, at));
        let ExprKind::List(items) = &value.unparen().kind else {
            let ty = self.expr(sc, value, None, VALUE);
            let strings = Type::List(Box::new(Type::String));
            let diag = if allow && ty == strings {
                let text = self.text(sc.file, value.span);
                Diagnostic::error(at, TOOLS_GO_IN_ALLOW).hint(format!("write allow={text}"))
            } else if matches!(ty, Type::Unknown | Type::Never) {
                return;
            } else {
                Diagnostic::error(value.span, "tools is a list of procs written in place")
                    .hint("write tools=[ run_check, … ]")
            };
            self.push(sc.file, diag);
            return;
        };
        // An empty list gives no tools, and a call's takes the agent's away for that call.
        if items.is_empty() {
            return;
        }
        let mut named = Vec::with_capacity(items.len());
        // The items that are no proc, with their types.
        let mut others: Vec<(&'a Expr, Type)> = Vec::new();
        for item in items {
            match self.tool_proc(sc, item) {
                Item::Proc(proc) => named.push((item, proc)),
                Item::Reported => {}
                Item::Other => {
                    let ty = self.expr(sc, item, None, VALUE);
                    others.push((item, ty));
                }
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
            let written = if text.contains('\n') { "[ … ]" } else { text };
            self.push(
                sc.file,
                Diagnostic::error(at, TOOLS_GO_IN_ALLOW).hint(format!("write allow={written}")),
            );
            return;
        }
        let strings = format!("[ {} ]", strings.join(", "));
        for (item, ty) in others {
            self.not_a_tool(sc, item, &ty, allow.then_some(strings.as_str()));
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

    /// The proc item `item` of `~tools` names directly, or sets by an `fn.partial`, with the
    /// parameters it leaves the agent.
    fn tool_proc(&mut self, sc: &mut Scope<'a>, item: &'a Expr) -> Item<'a> {
        // A tool's parameters are a schema the model fills in, so each has one type (§8.7).
        if let Some(decl) = self.generic_proc(sc, item) {
            let shown = self.text(sc.file, item.span);
            self.takes_types(
                sc,
                decl,
                item.span,
                "a tool's proc takes no type parameters",
                format!("declare a proc with its types written out that calls {shown}"),
            );
            return Item::Reported;
        }
        if let Some(decl) = self.named_proc(sc, item) {
            let sig = self.proc_sig(decl);
            return Item::Proc(Named {
                decl,
                params: sig.params.clone(),
                rets: sig.rets.clone(),
            });
        }
        match &item.unparen().kind {
            ExprKind::Call { callee, args } if self.is_partial(sc, callee) => {
                match self.partial_of(sc, item, args) {
                    Some(of) => Item::Proc(Named {
                        decl: of.decl,
                        params: of.unset,
                        rets: of.rets,
                    }),
                    None => Item::Reported,
                }
            }
            _ => Item::Other,
        }
    }

    /// Reports `item` of `~tools`, of type `ty`, which is no proc named directly: a proc
    /// value, whose declaration it does not name, or anything else. A string is the agent's
    /// own tool where its call takes `~allow`, `strings` the list of them to write there.
    fn not_a_tool(&mut self, sc: &Scope<'a>, item: &Expr, ty: &Type, strings: Option<&str>) {
        let shown = self.text(sc.file, item.span);
        let diag = match (ty, strings) {
            (Type::Unknown | Type::Never, _) => return,
            (Type::String, Some(strings)) => Diagnostic::error(item.span, TOOLS_GO_IN_ALLOW)
                .hint(format!("write allow={strings}")),
            (Type::Proc(_), _) if self.is_std_function(sc, item) => Diagnostic::error(
                item.span,
                format!("tools takes procs, and {shown} is a std function"),
            )
            .hint(NAME_A_PROC),
            (Type::Proc(_), _) => Diagnostic::error(
                item.span,
                format!("tools takes procs by name, and {shown} is a {ty} value"),
            )
            .hint(
                "name the proc in the list, or fn.partial(…) it there: a tool's name and \
                 description come from its declaration",
            ),
            _ => Diagnostic::error(
                item.span,
                format!("tools takes procs, and {shown} is {}", a(ty)),
            )
            .hint(NAME_A_PROC),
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
    /// and each of them is JSON data. `None` for a proc that falls short, which is reported.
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
