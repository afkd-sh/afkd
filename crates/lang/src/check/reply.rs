//! The checker's half of an agent's reply type (lang-v2 §9.3): the `[T]` of
//! `claude.agent[T](…)` names JSON data, on a kind whose CLI takes a schema, and its shape
//! is what the IR hands the engine to decode a reply with. The `[T]` of a written agent,
//! session or reply type, `claude.Agent[T]`, is judged here too, and so are the type
//! `json.decode(text, T)` reads its text as and the type of the value `json.encode(value)`
//! writes (§14.10), whose shapes are a reply's.

use super::{key, worker_types, Checker, PluginOf, Scope, VALUE};
use crate::ast::{self, AgentCallee, Arg, Definition, Expr, QName};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::parser::reply_not_a_type;
use crate::reply::{ReplyShape, ReplyStruct, Shape, ShapeField};
use crate::resolve::TypeArg;
use crate::types::{with_article as a, AgentKind, Type};

/// How a reply's error names what must be JSON data.
const REPLY_LEAD: &str = "a reply is";

/// Why a reply type has no shape.
enum Misfit {
    /// Part of it is not JSON data: the struct field it sits in, as `Bad_File.when`,
    /// and that field's type, or none at the top.
    Data(Option<(String, Type)>),
    /// Part of it is already reported.
    Unknown,
}

impl<'a> Checker<'a> {
    /// The type the replies of agent definition `def` of `decl` have: its `[T]`, or
    /// `string` without one (§9.3).
    pub(super) fn agent_reply_type(&self, decl: &'a ast::Decl, def: &Definition) -> Type {
        let Some(ret) = &def.ret else {
            return Type::String;
        };
        self.sites
            .get(&key(decl))
            .map_or(Type::Unknown, |site| self.written_type(site.file, ret))
    }

    /// Checks the `[T]` of agent definition `def` of `decl`, in `file` (§9.3), and keeps
    /// the shape of a reply that is not text for the IR, by the agent's name.
    pub(super) fn agent_reply(&mut self, file: FileId, decl: &'a ast::Decl, def: &Definition) {
        let Some(ret) = &def.ret else {
            return;
        };
        // A fault inside the reply type is the one to fix first, so the whole type is
        // judged only once nothing in it is reported.
        let before = self.diags.len();
        self.reply_types(file, ret);
        if self.diags.len() > before {
            return;
        }
        let ty = self.agent_reply_type(decl, def);
        let Some(kind) = self.agent_kind(decl, def) else {
            return;
        };
        let callee = def.arg.as_ref().map_or(ret.span, |kind| kind.span);
        self.reply_shape(file, ret.span, &ty, &kind, callee, decl.name.span);
    }

    /// The type local agent `name` replies with, made by `made` of kind `kind` in `file`
    /// (§9.1, §9.3): its `[T]`, as the resolver read it, or `string` without one; checked
    /// as a definition's, and its shape kept for the IR by the local's name. Brackets that
    /// hold no type are reported, and the agent replies with a type already explained.
    pub(super) fn made_reply(
        &mut self,
        file: FileId,
        name: Span,
        made: &AgentCallee<'_>,
        kind: Option<&AgentKind>,
    ) -> Type {
        let Some(reply) = made.reply else {
            return Type::String;
        };
        let resolved = self.resolved;
        let Some(TypeArg::Type(ret)) = resolved.type_args.get(&(file, reply.span)) else {
            if !matches!(reply.kind, ast::ExprKind::Error) {
                let shown = self.text(file, made.callee);
                self.push(file, reply_not_a_type(reply.span, shown));
            }
            return Type::Unknown;
        };
        let before = self.diags.len();
        self.written_type_faults(file, ret);
        self.reply_types(file, ret);
        if self.diags.len() > before {
            return Type::Unknown;
        }
        let ty = self.written_type(file, ret);
        if let Some(kind) = kind {
            self.reply_shape(file, ret.span, &ty, kind, made.callee, name);
        }
        ty
    }

    /// Judges `ty`, the reply type an agent of kind `kind` writes at `at` in `file` with
    /// the callee at `callee` (§9.3): only a claude or codex agent declares one, and it is
    /// JSON data, whose shape is kept for the IR under `name`, the agent's name.
    fn reply_shape(
        &mut self,
        file: FileId,
        at: Span,
        ty: &Type,
        kind: &AgentKind,
        callee: Span,
        name: Span,
    ) {
        if *ty == Type::String || *ty == Type::Unknown {
            return;
        }
        if matches!(kind, AgentKind::Plugin { .. }) {
            self.push(
                file,
                Diagnostic::error(at, "only a claude or codex agent declares its reply type")
                    .note(
                        "an agent of a plugin's worker kind replies with text, which reply.value holds",
                    )
                    .hint(format!("drop the brackets: {}(…)", self.text(file, callee))),
            );
            return;
        }
        let mut structs = Vec::new();
        match self.shape(ty, &mut structs) {
            Ok(root) => {
                let shape = ReplyShape {
                    shown: ty.to_string(),
                    root,
                    structs: structs.into_iter().map(|(_, s)| s).collect(),
                };
                self.agent_replies.insert((file, name), shape);
            }
            Err(Misfit::Data(misfit)) => self.push(file, not_data(REPLY_LEAD, at, misfit, ty)),
            Err(Misfit::Unknown) => {}
        }
    }

    /// The type `arg`, passed for a type parameter of the call written `shown` (§3.7),
    /// names, as the resolver read it; `Unknown` for a value, which is reported, and for a
    /// failed import, which is reported already.
    pub(super) fn type_argument(&mut self, sc: &mut Scope<'a>, arg: &'a Arg, shown: &str) -> Type {
        let read = self.resolved.type_args.get(&(sc.file, arg.value.span));
        match read {
            Some(TypeArg::Type(ty)) if !self.plugin_member_value(sc.file, ty) => {
                // A fault inside the type is the one to fix first, so the whole type is
                // judged only once nothing in it is reported.
                let before = self.diags.len();
                self.written_type_faults(sc.file, ty);
                if self.diags.len() > before {
                    return Type::Unknown;
                }
                return self.written_type(sc.file, ty);
            }
            Some(_) => {
                self.expr(sc, &arg.value, None, VALUE);
                self.push(
                    sc.file,
                    Diagnostic::error(
                        arg.value.span,
                        format!(
                            "{shown}'s second argument is a type, as in {shown}(text, list[Row])"
                        ),
                    )
                    .hint(
                        "write a type, as a parameter's is written: string, Row, list[Row], \
                         map[int] or Row?",
                    ),
                );
            }
            None => {
                self.expr(sc, &arg.value, None, VALUE);
            }
        }
        Type::Unknown
    }

    /// Whether `ty`, written in `file`, is a member of a provider plugin that its manifest
    /// declares as an action, withable, trigger kind or worker kind, and not as a type: a
    /// value, which the resolver cannot tell without the manifest.
    fn plugin_member_value(&self, file: FileId, ty: &ast::Type) -> bool {
        let ast::TypeKind::Named(QName { segments, .. }) = &ty.kind else {
            return false;
        };
        let [plugin, member] = segments.as_slice() else {
            return false;
        };
        let Some(PluginOf {
            install, schema, ..
        }) = self.plugin_of(file, &plugin.name)
        else {
            return false;
        };
        let name = &member.name;
        let typed = name == "Error"
            || schema.handles.contains_key(name)
            || worker_types(install, schema).iter().any(|(n, _)| n == name);
        let valued = schema.actions.contains_key(name)
            || schema.withables.contains_key(name)
            || schema.triggers.contains_key(name)
            || schema.workers.contains_key(name);
        valued && !typed
    }

    /// Checks `ty`, the type the call written `shown`, its callee at `callee` of `file`,
    /// decodes into (§14.10): JSON data, as a reply's type is, whose shape is kept for the
    /// IR by the callee. A misfit is reported at `arg`, the type's argument.
    pub(super) fn decode_target(
        &mut self,
        file: FileId,
        callee: Span,
        arg: &Expr,
        shown: &str,
        ty: &Type,
    ) {
        let mut structs = Vec::new();
        match self.shape(ty, &mut structs) {
            Ok(root) => {
                let shape = ReplyShape {
                    shown: ty.to_string(),
                    root,
                    structs: structs.into_iter().map(|(_, s)| s).collect(),
                };
                self.decode_shapes.insert((file, callee), shape);
            }
            Err(Misfit::Data(at)) => {
                let lead = format!("{shown} reads");
                self.push(file, not_data(&lead, arg.span, at, ty));
            }
            Err(Misfit::Unknown) => {}
        }
    }

    /// Checks `ty`, the type of `arg`, the value the call written `shown`, its callee at
    /// `callee`, writes as JSON text (§14.10): JSON data, as a reply's type is, whose shape is
    /// kept for the IR by the callee. A misfit is reported at `arg`.
    pub(super) fn encode_source(
        &mut self,
        sc: &Scope<'a>,
        callee: Span,
        arg: &Expr,
        shown: &str,
        ty: &Type,
    ) {
        if *ty == Type::Never {
            self.never_bound(sc, arg);
            return;
        }
        let mut structs = Vec::new();
        match self.shape(ty, &mut structs) {
            Ok(root) => {
                let shape = ReplyShape {
                    shown: ty.to_string(),
                    root,
                    structs: structs.into_iter().map(|(_, s)| s).collect(),
                };
                self.encode_shapes.insert((sc.file, callee), shape);
            }
            Err(Misfit::Data(at)) => {
                let lead = format!("{shown} writes");
                self.push(sc.file, not_data(&lead, arg.span, at, ty));
            }
            Err(Misfit::Unknown) => {}
        }
    }

    /// Checks each `[T]` written in type `ty`, in `file` (§9.3): only a claude or codex
    /// agent, session or reply type has a reply type, and it is JSON data.
    pub(super) fn reply_types(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            ast::TypeKind::List(item)
            | ast::TypeKind::Map(item)
            | ast::TypeKind::Optional(item) => self.reply_types(file, item),
            ast::TypeKind::Result(value, error) => {
                self.reply_types(file, value);
                self.reply_types(file, error);
            }
            ast::TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.reply_types(file, ty);
                }
            }
            ast::TypeKind::Replying { name, reply } => {
                self.written_reply(file, ty.span, name, reply);
            }
            _ => {}
        }
    }

    /// Checks the reply type `reply` written after type `name`, in `file`, the whole type
    /// at `span`. A fault inside `reply` is reported first and alone.
    fn written_reply(&mut self, file: FileId, span: Span, name: &QName, reply: &ast::Type) {
        let before = self.diags.len();
        self.reply_types(file, reply);
        if self.diags.len() > before {
            return;
        }
        let plugin = match self.named_type(file, name) {
            // The resolver reported the name.
            Type::Unknown => return,
            Type::Agent(AgentKind::Vendor(_), _)
            | Type::Session(AgentKind::Vendor(_), _)
            | Type::Reply(AgentKind::Vendor(_), _) => {
                let ty = self.written_type(file, reply);
                if ty == Type::String || ty == Type::Unknown {
                    return;
                }
                if let Err(Misfit::Data(at)) = self.shape(&ty, &mut Vec::new()) {
                    self.push(file, not_data(REPLY_LEAD, reply.span, at, &ty));
                }
                return;
            }
            Type::Agent(AgentKind::Plugin { .. }, _) | Type::Reply(AgentKind::Plugin { .. }, _) => {
                true
            }
            _ => false,
        };
        let mut diag = Diagnostic::error(
            span,
            "only a claude or codex agent, session or reply type has a reply type",
        );
        if plugin {
            diag = diag.note(
                "an agent of a plugin's worker kind replies with text, which reply.value holds",
            );
        }
        self.push(file, diag.hint("drop the brackets and their type"));
    }

    /// The shape of reply type `ty`, each struct it names added to `structs` once, a
    /// recursive one included.
    fn shape(&self, ty: &Type, structs: &mut Vec<(Type, ReplyStruct)>) -> Result<Shape, Misfit> {
        Ok(match ty {
            Type::String => Shape::String,
            Type::Int => Shape::Int,
            Type::Float => Shape::Float,
            Type::Bool => Shape::Bool,
            Type::Enum(e) => Shape::Enum {
                members: e.members.clone(),
                description: self.enum_description(e),
            },
            Type::List(item) => Shape::List(Box::new(self.shape(item, structs)?)),
            Type::Map(item) => Shape::Map(Box::new(self.shape(item, structs)?)),
            Type::Optional(inner) => Shape::Optional(Box::new(self.shape(inner, structs)?)),
            Type::Struct { .. } => {
                if let Some(i) = structs.iter().position(|(seen, _)| seen == ty) {
                    return Ok(Shape::Struct(i));
                }
                let fields = self.struct_fields(ty).ok_or(Misfit::Unknown)?;
                let decl = self.struct_decl(ty).ok_or(Misfit::Unknown)?;
                let name = ty.to_string();
                let same = structs.iter().filter(|(_, s)| s.name == name).count();
                let def = match same {
                    0 => name.clone(),
                    n => format!("{name}_{}", n + 1),
                };
                let i = structs.len();
                // Placed before its fields, so a field of its own type finds it.
                let placed = ReplyStruct {
                    name,
                    def,
                    fields: Vec::new(),
                    description: decl.description.clone(),
                };
                structs.push((ty.clone(), placed));
                let mut shaped = Vec::with_capacity(fields.len());
                // The fields are typed from the declaration's, one for one and in order.
                for ((field, field_ty, ..), declared) in fields.iter().zip(&decl.fields) {
                    let shape = self
                        .shape(field_ty, structs)
                        .map_err(|misfit| match misfit {
                            Misfit::Data(None) => Misfit::Data(Some((
                                format!("{}.{field}", structs[i].1.name),
                                field_ty.clone(),
                            ))),
                            misfit => misfit,
                        })?;
                    shaped.push(ShapeField {
                        name: (*field).to_owned(),
                        shape,
                        description: declared.description.clone(),
                    });
                }
                structs[i].1.fields = shaped;
                Shape::Struct(i)
            }
            Type::Unknown => return Err(Misfit::Unknown),
            _ => return Err(Misfit::Data(None)),
        })
    }
}

/// The error for type `ty`, at `span`, that is not JSON data where `lead` says it must be,
/// `a reply is`, `json.decode reads` or `json.encode writes`: the struct field `at` names
/// and its type, or the whole type.
fn not_data(lead: &str, span: Span, at: Option<(String, Type)>, ty: &Type) -> Diagnostic {
    let message = match at {
        Some((at, ty)) => format!("{lead} JSON data, and {at} is {}", a(&ty)),
        None => format!("{lead} JSON data, not {}", a(ty)),
    };
    Diagnostic::error(span, message).hint(
        "declare it as string, int, float, bool, an enum, a struct, or a list, map or optional of them",
    )
}
