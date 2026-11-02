//! The checker's half of an agent's reply type (lang-v2 §9.3): the `-> T` of
//! `agent(kind) -> T` names JSON data, on a kind whose CLI takes a schema, and its shape
//! is what the IR hands the engine to decode a reply with. The `-> T` of a written agent,
//! session or reply type, `claude.Agent -> T`, is judged here too.

use super::{key, Checker};
use crate::ast::{self, Definition, QName};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::reply::{ReplyShape, ReplyStruct, Shape};
use crate::types::{with_article as a, AgentKind, Type};

/// Why a reply type has no shape.
enum Misfit {
    /// Part of it is not JSON data: the struct field it sits in, as `Bad_File.when`,
    /// and that field's type, or none at the top.
    Data(Option<(String, Type)>),
    /// Part of it is already reported.
    Unknown,
}

impl<'a> Checker<'a> {
    /// The type the replies of agent definition `def` of `decl` have: its `-> T`, or
    /// `string` without one (§9.3).
    pub(super) fn agent_reply_type(&self, decl: &'a ast::Decl, def: &Definition) -> Type {
        let Some(ret) = &def.ret else {
            return Type::String;
        };
        self.sites
            .get(&key(decl))
            .map_or(Type::Unknown, |site| self.written_type(site.file, ret))
    }

    /// Checks the `-> T` of agent definition `def` of `decl`, in `file` (§9.3), and keeps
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
        if ty == Type::String || ty == Type::Unknown {
            return;
        }
        if matches!(kind, AgentKind::Plugin { .. }) {
            self.push(
                file,
                Diagnostic::error(
                    ret.span,
                    "only a claude or codex agent declares its reply type",
                )
                .note(
                    "an agent of a plugin's worker kind replies with text, which reply.value holds",
                )
                .hint("drop the -> and its type"),
            );
            return;
        }
        let mut structs = Vec::new();
        match self.shape(&ty, &mut structs) {
            Ok(root) => {
                let shape = ReplyShape {
                    shown: ty.to_string(),
                    root,
                    structs: structs.into_iter().map(|(_, s)| s).collect(),
                };
                self.agent_replies.insert((file, decl.name.span), shape);
            }
            Err(Misfit::Data(at)) => self.push(file, not_data(ret.span, at, &ty)),
            Err(Misfit::Unknown) => {}
        }
    }

    /// Checks each `-> T` written in type `ty`, in `file` (§9.3): only a claude or codex
    /// agent, session or reply type has a reply type, and it is JSON data.
    pub(super) fn reply_types(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            ast::TypeKind::List(item)
            | ast::TypeKind::Map(item)
            | ast::TypeKind::Optional(item) => self.reply_types(file, item),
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
                    self.push(file, not_data(reply.span, at, &ty));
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
        self.push(file, diag.hint("drop the -> and its type"));
    }

    /// The shape of reply type `ty`, each struct it names added to `structs` once, a
    /// recursive one included.
    fn shape(&self, ty: &Type, structs: &mut Vec<(Type, ReplyStruct)>) -> Result<Shape, Misfit> {
        Ok(match ty {
            Type::String => Shape::String,
            Type::Int => Shape::Int,
            Type::Float => Shape::Float,
            Type::Bool => Shape::Bool,
            Type::Enum(e) => Shape::Enum(e.members.clone()),
            Type::List(item) => Shape::List(Box::new(self.shape(item, structs)?)),
            Type::Map(item) => Shape::Map(Box::new(self.shape(item, structs)?)),
            Type::Optional(inner) => Shape::Optional(Box::new(self.shape(inner, structs)?)),
            Type::Struct { .. } => {
                if let Some(i) = structs.iter().position(|(seen, _)| seen == ty) {
                    return Ok(Shape::Struct(i));
                }
                let fields = self.struct_fields(ty).ok_or(Misfit::Unknown)?;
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
                };
                structs.push((ty.clone(), placed));
                let mut shaped = Vec::with_capacity(fields.len());
                for (field, field_ty, ..) in fields.iter() {
                    let shape = self
                        .shape(field_ty, structs)
                        .map_err(|misfit| match misfit {
                            Misfit::Data(None) => Misfit::Data(Some((
                                format!("{}.{field}", structs[i].1.name),
                                field_ty.clone(),
                            ))),
                            misfit => misfit,
                        })?;
                    shaped.push(((*field).to_owned(), shape));
                }
                structs[i].1.fields = shaped;
                Shape::Struct(i)
            }
            Type::Unknown => return Err(Misfit::Unknown),
            _ => return Err(Misfit::Data(None)),
        })
    }
}

/// The error for reply type `ty`, at `span`, that is not JSON data: the struct field `at`
/// names and its type, or the whole type.
fn not_data(span: Span, at: Option<(String, Type)>, ty: &Type) -> Diagnostic {
    let message = match at {
        Some((at, ty)) => format!("a reply is JSON data, and {at} is {}", a(&ty)),
        None => format!("a reply is JSON data, not {}", a(ty)),
    };
    Diagnostic::error(span, message).hint(
        "declare it as string, int, float, bool, an enum, a struct, or a list, map or optional of them",
    )
}
