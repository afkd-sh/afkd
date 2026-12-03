//! The checker's half of an agent's reply type (reference §7.4): the `[T]` of
//! `claude.agent[T](…)` names JSON data, on a kind whose CLI takes a schema, and its shape
//! is what the IR hands the engine to decode a reply with. The `[T]` of a written agent,
//! session or reply type, `claude.Agent[T]`, is judged here too, and so are the type
//! `json.decode[T](text)` reads its text as and the type of the value `json.encode(value)`
//! writes (§14.10), whose shapes are a reply's.

use super::{key, Checker, Scope};
use crate::agent;
use crate::ast::{self, AgentCallee, Definition, Expr, QName};
use crate::diag::{Diagnostic, Span};
use crate::package::FileId;
use crate::parser::reply_not_a_type;
use crate::reply::{
    def_word, free_def, member_lines, ReplyEnum, ReplyShape, ReplyStruct, Shape, ShapeField,
    ShapeMember,
};
use crate::types::{article, show_types, with_article as a, AgentKind, EnumType, ProcSig, Type};

/// How a reply's error names what must be JSON data.
const REPLY_LEAD: &str = "a reply is";

/// Why a reply type has no shape.
pub(super) enum Misfit {
    /// Part of it is not JSON data: the struct field it sits in, as `Bad_File.when`, or the
    /// member's value, as `Build.Running`, or `Build.Failed.1` for one of several, and that
    /// value's type, or none at the top.
    Data(Option<(String, Type)>),
    /// Part of it is already reported.
    Unknown,
}

/// The structs and enums with a member that carries values a reply type names, each once
/// with its type, as [`Checker::shape`] finds them.
#[derive(Default)]
struct Defs {
    structs: Vec<(Type, ReplyStruct)>,
    enums: Vec<(Type, ReplyEnum)>,
}

impl Defs {
    /// The `$defs` key of the next type whose word is `word`: the word, with `_2`, `_3`…
    /// after it while a struct or enum already has that key.
    fn def(&self, word: &str) -> String {
        free_def(word, |key| {
            self.structs.iter().any(|(_, s)| s.def == key)
                || self.enums.iter().any(|(_, e)| e.def == key)
        })
    }

    /// The shape of reply type `ty`, whose value is `root`, naming these.
    fn into_reply(self, ty: &Type, root: Shape) -> ReplyShape {
        ReplyShape {
            shown: ty.to_string(),
            root,
            structs: self.structs.into_iter().map(|(_, s)| s).collect(),
            enums: self.enums.into_iter().map(|(_, e)| e).collect(),
        }
    }
}

impl<'a> Checker<'a> {
    /// The type the replies of agent definition `def` of `decl` have: its `[T]`, or
    /// `str` without one (§9.3).
    pub(super) fn agent_reply_type(&self, decl: &'a ast::Decl, def: &Definition) -> Type {
        let Some(ret) = &def.ret else {
            return Type::String;
        };
        self.sites
            .get(&key(decl))
            .map_or(Type::Unknown, |site| self.written_type(site.file, ret))
    }

    /// Checks the `-> T` or `[T]` of agent definition `def` of `decl`, in `file` (§9.3), and
    /// keeps the shape of a reply that is not text for the IR, by the agent's name.
    pub(super) fn agent_reply(&mut self, file: FileId, decl: &'a ast::Decl, def: &Definition) {
        let Some(ret) = &def.ret else {
            return;
        };
        // A fault inside the reply type is the one to fix first, so the whole type is
        // judged only once nothing in it is reported.
        let before = self.diags.len();
        self.map_keys(file, ret);
        self.reply_types(file, ret);
        if self.diags.len() > before {
            return;
        }
        let ty = self.agent_reply_type(decl, def);
        let Some(kind) = self.agent_kind(decl, def) else {
            return;
        };
        let drop = match def.arg.as_ref() {
            Some(kind) if def.call.is_some() => {
                format!("drop the brackets: {}(…)", self.text(file, kind.span))
            }
            _ => "drop the -> and its type".to_owned(),
        };
        self.reply_shape(file, ret, &ty, &kind, &drop, decl.name.span);
    }

    /// The type local agent `name` replies with, made by `made` of kind `kind` in `file`
    /// (§9.1, §9.3): its `[T]`, as the resolver read it, or `str` without one; checked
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
        let Some(ret) = resolved.type_args.get(&(file, reply.span)) else {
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
            let drop = format!("drop the brackets: {}(…)", self.text(file, made.callee));
            self.reply_shape(file, ret, &ty, kind, &drop, name);
        }
        ty
    }

    /// Judges `ty`, the reply type an agent of kind `kind` writes as `written` in `file`
    /// (§9.3): only an agent of a kind declared with a reply declares one, `drop` the hint
    /// that takes it away, and it is JSON data, whose shape is kept for the IR under `name`,
    /// the agent's name.
    fn reply_shape(
        &mut self,
        file: FileId,
        written: &ast::Type,
        ty: &Type,
        kind: &AgentKind,
        drop: &str,
        name: Span,
    ) {
        if *ty == Type::String || *ty == Type::Unknown {
            return;
        }
        let at = written.span;
        if self.refuse_reply(file, at, kind, drop) {
            return;
        }
        let mut defs = Defs::default();
        match self.shape_written(ty, Some((file, written)), &mut defs) {
            Ok(root) => {
                let shape = defs.into_reply(ty, root);
                self.agent_replies.insert((file, name), shape);
            }
            Err(Misfit::Data(misfit)) => self.push(file, not_data(REPLY_LEAD, at, misfit, ty)),
            Err(Misfit::Unknown) => {}
        }
    }

    /// Reports at `at`, in `file`, a reply type written for an agent of `kind` when the kind
    /// declares none (§9.3): a plugin's worker kind, or a kind declared without a reply. `drop`
    /// is the hint that takes it away. Whether it was reported.
    fn refuse_reply(&mut self, file: FileId, at: Span, kind: &AgentKind, drop: &str) -> bool {
        if !(matches!(kind, AgentKind::Plugin { .. })
            || matches!(kind, AgentKind::Declared(decl) if !decl.reply))
        {
            return false;
        }
        let message = match agent::or_kinds(self.program.agents, |d| d.reply) {
            kinds if kinds.is_empty() => "this agent declares no reply type".to_owned(),
            kinds => format!("only {} agent declares its reply type", article(&kinds)),
        };
        self.push(
            file,
            Diagnostic::error(at, message)
                .note(kind_replies_with_text(kind))
                .hint(drop),
        );
        true
    }

    /// The reply type the call `shown` names in `index`, the brackets of the callee `critic[T]`
    /// spanning `whole`, of an agent or a session of `kind` (§9.3): `Some` of the type the
    /// call's result holds, and the shape the call replies in kept for the IR by `whole`, `None`
    /// recorded for text. A fault in the type, or a type that is not JSON data, is reported at
    /// the brackets and gives `Unknown`. A kind that declares no reply type refuses the
    /// brackets, whatever they hold, and the call keeps its agent's own reply: `None`.
    pub(super) fn call_reply(
        &mut self,
        file: FileId,
        whole: Span,
        index: &Expr,
        kind: &AgentKind,
        shown: &str,
    ) -> Option<Type> {
        let resolved = self.resolved;
        let Some(ret) = resolved.type_args.get(&(file, index.span)) else {
            return Some(Type::Unknown);
        };
        let before = self.diags.len();
        self.written_type_faults(file, ret);
        self.reply_types(file, ret);
        if self.diags.len() > before {
            return Some(Type::Unknown);
        }
        let drop = format!("drop the brackets: ask {shown}(…)");
        if self.refuse_reply(file, index.span, kind, &drop) {
            return None;
        }
        let ty = self.written_type(file, ret);
        match ty {
            Type::Unknown => {}
            Type::String => {
                self.call_replies.insert((file, whole), None);
            }
            _ => {
                let mut defs = Defs::default();
                match self.shape_written(&ty, Some((file, ret)), &mut defs) {
                    Ok(root) => {
                        let shape = defs.into_reply(&ty, root);
                        self.call_replies.insert((file, whole), Some(shape));
                    }
                    Err(Misfit::Data(misfit)) => {
                        self.push(file, not_data(REPLY_LEAD, index.span, misfit, &ty));
                        return Some(Type::Unknown);
                    }
                    Err(Misfit::Unknown) => return Some(Type::Unknown),
                }
            }
        }
        Some(ty)
    }

    /// The type the call written `shown`, its callee at `callee` and the whole of it with its
    /// brackets at `whole`, reads its text as (§14.10): the type in `bracket`, or without
    /// brackets the declared type of the local it goes to through `??`, checked and its shape
    /// kept for the IR by `whole`; with neither an error, and `Unknown`. A type that holds a
    /// type parameter is shaped once per instance of its proc (§8.7), so it is recorded for
    /// that.
    pub(super) fn decode_type(
        &mut self,
        file: FileId,
        whole: Span,
        callee: Span,
        bracket: Option<&Expr>,
        shown: &str,
    ) -> Type {
        let (ty, at) = if let Some(index) = bracket {
            (self.type_argument(file, index.span), index.span)
        } else if let Some(declared) = self.reads_into.get(&(file, whole)) {
            (declared.clone(), callee)
        } else {
            self.push(
                file,
                Diagnostic::error(callee, format!("{shown} has no type to read the text as")).hint(
                    format!(
                        "write it in brackets, {shown}[list[Row]](text), or give the local it \
                         goes to a type: rows: list[Row] = ok({shown}(text)) ?? [ ]"
                    ),
                ),
            );
            return Type::Unknown;
        };
        if ty.var_owner().is_some() {
            self.record_generic_decode(file, whole, ty.clone(), shown);
            return ty;
        }
        match self.decode_shape(&ty) {
            Ok(shape) => {
                self.decode_shapes.insert((file, whole), shape);
            }
            Err(Misfit::Data(misfit)) => {
                let lead = format!("{shown} reads");
                self.push(file, not_data(&lead, at, misfit, &ty));
            }
            Err(Misfit::Unknown) => {}
        }
        ty
    }

    /// The shape `json.decode` reads its text as for type `ty` (§14.10): a reply's, each
    /// struct and enum it names once.
    pub(super) fn decode_shape(&self, ty: &Type) -> Result<ReplyShape, Misfit> {
        let mut defs = Defs::default();
        let root = self.shape(ty, &mut defs)?;
        Ok(defs.into_reply(ty, root))
    }

    /// The type written at `span` in the brackets of a call that takes a type (§3.7), or of
    /// a proc's call (§8.7), as the resolver read it; `Unknown` for brackets that spell no
    /// type and for a failed import, each reported already, and for a type with a fault
    /// inside it, which is reported.
    pub(super) fn type_argument(&mut self, file: FileId, span: Span) -> Type {
        let Some(ty) = self.resolved.type_args.get(&(file, span)) else {
            return Type::Unknown;
        };
        // A fault inside the type is the one to fix first, so the whole type is judged only
        // once nothing in it is reported.
        let before = self.diags.len();
        self.written_type_faults(file, ty);
        if self.diags.len() > before {
            return Type::Unknown;
        }
        self.written_type(file, ty)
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
        let mut defs = Defs::default();
        match self.shape(ty, &mut defs) {
            Ok(root) => {
                let shape = defs.into_reply(ty, root);
                self.encode_shapes.insert((sc.file, callee), shape);
            }
            Err(Misfit::Data(at)) => {
                let lead = format!("{shown} writes");
                self.push(sc.file, not_data(&lead, arg.span, at, ty));
            }
            Err(Misfit::Unknown) => {}
        }
    }

    /// The input and the answer of tool `tool`, at `at` (§9.8): a struct named after it of
    /// `params`, each a parameter the agent sets with its type and its `Parameters:` item's
    /// text, and the shape of what it returns, `rets`. Each is JSON data, as a reply is
    /// (§7.4); a part that is not is an error at `at`, and a part already reported is none.
    pub(super) fn tool_shapes(
        &self,
        at: Span,
        tool: &str,
        params: &[(&str, Type, Option<String>)],
        rets: &[Type],
    ) -> Result<(ReplyShape, Option<ReplyShape>), Vec<Diagnostic>> {
        let mut faults = Vec::new();
        let mut known = true;
        let mut defs = Defs::default();
        // The struct of the parameters names no type of the program, so no type finds it.
        let def = defs.def(tool);
        defs.structs.push((
            Type::Unknown,
            ReplyStruct {
                name: tool.to_owned(),
                def,
                fields: Vec::new(),
                description: None,
            },
        ));
        let mut fields = Vec::with_capacity(params.len());
        for (name, ty, description) in params {
            match self.shape(ty, &mut defs) {
                Ok(shape) => fields.push(ShapeField {
                    name: (*name).to_owned(),
                    shape,
                    description: description.clone(),
                }),
                Err(Misfit::Data(misfit)) => {
                    let what = no_json_form(misfit, ty, false);
                    faults.push(
                        Diagnostic::error(at, format!("tool {tool} takes {name}{what}")).hint(
                            format!(
                                "a tool's parameters are {JSON_DATA}; \
                                 fn.partial({tool}, {name}={name}) sets it for the agent"
                            ),
                        ),
                    );
                }
                Err(Misfit::Unknown) => known = false,
            }
        }
        defs.structs[0].1.fields = fields;
        let input = defs.into_reply(&Type::Unknown, Shape::Struct(0));
        let returns = match rets {
            [] => None,
            [ty] => {
                let mut defs = Defs::default();
                match self.shape(ty, &mut defs) {
                    Ok(root) => Some(defs.into_reply(ty, root)),
                    Err(Misfit::Data(misfit)) => {
                        let what = no_json_form(misfit, ty, true);
                        faults.push(returns_no_data(at, tool, &what));
                        None
                    }
                    Err(Misfit::Unknown) => {
                        known = false;
                        None
                    }
                }
            }
            several => {
                let what = format!(" {}, which has no JSON form", show_types(several));
                faults.push(returns_no_data(at, tool, &what));
                None
            }
        };
        if faults.is_empty() && known {
            Ok((input, returns))
        } else {
            Err(faults)
        }
    }

    /// Checks the proc type `sig` of `shown`, at `at` of `file`, which `~tools` takes procs of
    /// (§9.8) without knowing which proc each is: each parameter and the value it returns are
    /// JSON data, as a tool's are. Each part that is not is an error; a part already
    /// reported is none.
    pub(super) fn tool_type(&mut self, file: FileId, at: Span, shown: &str, sig: &ProcSig) {
        let mut faults = Vec::new();
        for param in &sig.params {
            let mut defs = Defs::default();
            if let Err(Misfit::Data(misfit)) = self.shape(&param.ty, &mut defs) {
                let what = no_json_form(misfit, &param.ty, false);
                faults.push(
                    Diagnostic::error(at, format!("a tool of {shown} takes {}{what}", param.name))
                        .hint(format!("a tool's parameters are {JSON_DATA}")),
                );
            }
        }
        let what = match sig.rets.as_slice() {
            [] => None,
            [ty] => match self.shape(ty, &mut Defs::default()) {
                Err(Misfit::Data(misfit)) => Some(no_json_form(misfit, ty, true)),
                _ => None,
            },
            several => Some(format!(" {}, which has no JSON form", show_types(several))),
        };
        if let Some(what) = what {
            faults.push(
                Diagnostic::error(at, format!("a tool of {shown} returns{what}"))
                    .hint(format!("a tool returns {JSON_DATA}")),
            );
        }
        for fault in faults {
            self.push(file, fault);
        }
    }

    /// Checks each `[T]` written in type `ty`, in `file` (§9.3): only the agent or session
    /// type of a kind declared with a reply has a reply type, and it is JSON data.
    pub(super) fn reply_types(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            ast::TypeKind::List(item) | ast::TypeKind::Optional(item) => {
                self.reply_types(file, item);
            }
            ast::TypeKind::Map(one, other) | ast::TypeKind::Result(one, other) => {
                self.reply_types(file, one);
                self.reply_types(file, other);
            }
            ast::TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.reply_types(file, ty);
                }
            }
            // A struct's types are judged as types written anywhere are (§5.8).
            ast::TypeKind::Applied { name, args } if self.brackets_hold_types(file, name) => {
                for arg in args {
                    self.reply_types(file, arg);
                }
            }
            ast::TypeKind::Applied { name, args } => match args.as_slice() {
                [reply] => self.written_reply(file, ty.span, name, reply),
                [first, ..] => self.many_replies(file, ty.span, name, first),
                [] => {}
            },
            _ => {}
        }
    }

    /// Reports the brackets after type `name`, in `file`, the whole type at `span`, holding
    /// more than one type: an agent or session type takes one reply type, and any other
    /// type is judged by its `first`, as one reply type would be (§9.3).
    fn many_replies(&mut self, file: FileId, span: Span, name: &QName, first: &ast::Type) {
        match self.named_type(file, name) {
            Type::Agent(AgentKind::Declared(decl), _)
            | Type::Session(AgentKind::Declared(decl), _)
                if decl.reply =>
            {
                let shown = self.text(file, name.span);
                self.push(
                    file,
                    Diagnostic::error(
                        span,
                        format!("{shown} takes one reply type in its brackets"),
                    )
                    .hint(format!("write the type its replies have: {shown}[T]")),
                );
            }
            _ => self.written_reply(file, span, name, first),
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
        let named = self.named_type(file, name);
        let note = match &named {
            // The resolver reported the name.
            Type::Unknown => return,
            Type::Agent(AgentKind::Declared(decl), _)
            | Type::Session(AgentKind::Declared(decl), _)
                if decl.reply =>
            {
                let ty = self.written_type(file, reply);
                if ty == Type::String || ty == Type::Unknown {
                    return;
                }
                if let Err(Misfit::Data(at)) = self.shape(&ty, &mut Defs::default()) {
                    self.push(file, not_data(REPLY_LEAD, reply.span, at, &ty));
                }
                return;
            }
            Type::Agent(kind, _)
            | Type::Reply(kind @ AgentKind::Plugin { .. })
            | Type::Session(kind @ AgentKind::Declared(_), _) => Some(kind_replies_with_text(kind)),
            _ => None,
        };
        let message = match agent::or_kinds(self.program.agents, |d| d.reply) {
            kinds if kinds.is_empty() => "this type has no reply type".to_owned(),
            kinds => format!(
                "only {} agent or session type has a reply type",
                article(&kinds)
            ),
        };
        let mut diag = Diagnostic::error(span, message);
        if let Some(note) = note {
            diag = diag.note(note);
        }
        self.push(file, diag.hint("drop the brackets and their type"));
    }

    /// The shape of reply type `ty`, each struct and enum with a member that carries values
    /// it names added to `defs` once, a recursive one included.
    fn shape(&self, ty: &Type, defs: &mut Defs) -> Result<Shape, Misfit> {
        self.shape_written(ty, None, defs)
    }

    /// [`shape`](Self::shape), where `written` is how its place writes `ty`, with the file:
    /// each position written as a described alias carries the alias's description
    /// (§5.12), and so does a struct field's.
    fn shape_written(
        &self,
        ty: &Type,
        written: Option<(FileId, &ast::Type)>,
        defs: &mut Defs,
    ) -> Result<Shape, Misfit> {
        if *ty == Type::Unknown {
            return Err(Misfit::Unknown);
        }
        let Some((file, written)) = written else {
            return self.shape_of(ty, defs);
        };
        if let Some((alias_file, alias, description)) = self.written_alias(file, written) {
            let shape = self.shape_written(ty, Some((alias_file, alias)), defs)?;
            return Ok(match description {
                Some(text) => Shape::Described {
                    shape: Box::new(shape),
                    description: text.to_owned(),
                },
                None => shape,
            });
        }
        Ok(match (ty, &written.kind) {
            (Type::List(item), ast::TypeKind::List(w)) => Shape::List(Box::new(
                self.shape_written(item, Some((file, &**w)), defs)?,
            )),
            (Type::Map(key, value), ast::TypeKind::Map(_, w)) => Shape::Map(
                Box::new(self.key_shape(key)),
                Box::new(self.shape_written(value, Some((file, &**w)), defs)?),
            ),
            (Type::Optional(item), ast::TypeKind::Optional(w)) => Shape::Optional(Box::new(
                self.shape_written(item, Some((file, &**w)), defs)?,
            )),
            // `T?` of an optional `T` is that `T`.
            (_, ast::TypeKind::Optional(w)) => self.shape_written(ty, Some((file, &**w)), defs)?,
            _ => self.shape_of(ty, defs)?,
        })
    }

    /// The alias type `written`, in `file`, names, with the file it is declared in, the type
    /// it names and its description; `None` when it names none. One that takes type
    /// parameters is written with its types, `Slot[int]` (§5.12).
    fn written_alias(
        &self,
        file: FileId,
        written: &ast::Type,
    ) -> Option<(FileId, &'a ast::Type, Option<&'a str>)> {
        let (name, applied) = match &written.kind {
            ast::TypeKind::Named(name) => (name, false),
            ast::TypeKind::Applied { name, .. } => (&**name, true),
            _ => return None,
        };
        let (decl, alias) = self.alias_as_written(file, name)?;
        if applied == alias.type_params.is_empty() {
            return None;
        }
        let alias_file = self.sites.get(&key(decl))?.file;
        Some((alias_file, &alias.ty, decl.description.as_deref()))
    }

    /// The shape of a map's key of type `key`: its members for an enum whose members carry
    /// none, so a reply's key is one of them (§9.3), and a string for any other, `str` or a
    /// key type already reported.
    fn key_shape(&self, key: &Type) -> Shape {
        match key {
            Type::Enum(e) if !e.carries => Shape::Enum {
                members: e.members.clone(),
                description: self.plain_description(e),
            },
            _ => Shape::String,
        }
    }

    /// [`shape`](Self::shape) of `ty` at its top, its parts shaped as no place writes them.
    fn shape_of(&self, ty: &Type, defs: &mut Defs) -> Result<Shape, Misfit> {
        Ok(match ty {
            Type::String => Shape::String,
            Type::Int => Shape::Int,
            Type::Float => Shape::Float,
            Type::Bool => Shape::Bool,
            Type::Enum(e) if e.carries => self.tagged(ty, e, defs)?,
            Type::Enum(e) => Shape::Enum {
                members: e.members.clone(),
                description: self.plain_description(e),
            },
            Type::List(item) => Shape::List(Box::new(self.shape(item, defs)?)),
            Type::Map(key, value) => Shape::Map(
                Box::new(self.key_shape(key)),
                Box::new(self.shape(value, defs)?),
            ),
            Type::Optional(inner) => Shape::Optional(Box::new(self.shape(inner, defs)?)),
            Type::Struct {
                pkg,
                name: declared,
                local,
                ..
            } => {
                if let Some(i) = defs.structs.iter().position(|(seen, _)| seen == ty) {
                    return Ok(Shape::Struct(i));
                }
                let fields = self.struct_fields(ty).ok_or(Misfit::Unknown)?;
                let (decl, st) = self.struct_decl(ty).ok_or(Misfit::Unknown)?;
                let (_, file) = self
                    .type_decl(pkg, declared, *local)
                    .ok_or(Misfit::Unknown)?;
                let name = ty.to_string();
                let def = defs.def(&def_word(&name));
                let i = defs.structs.len();
                // Placed before its fields, so a field of its own type finds it.
                let placed = ReplyStruct {
                    name,
                    def,
                    fields: Vec::new(),
                    description: decl.description.clone(),
                };
                defs.structs.push((ty.clone(), placed));
                let mut shaped = Vec::with_capacity(fields.len());
                // The fields are typed from the declaration's, one for one and in order.
                for ((field, field_ty, ..), declared) in fields.iter().zip(&st.fields) {
                    let written = declared.ty.as_ref().map(|ty| (file, ty));
                    let shape = self.shape_written(field_ty, written, defs);
                    let shape = shape.map_err(|misfit| match misfit {
                        Misfit::Data(None) => Misfit::Data(Some((
                            format!("{}.{field}", defs.structs[i].1.name),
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
                defs.structs[i].1.fields = shaped;
                Shape::Struct(i)
            }
            Type::Unknown => return Err(Misfit::Unknown),
            _ => return Err(Misfit::Data(None)),
        })
    }

    /// The description of enum `e`, whose members carry nothing (reference §1.2): its own text,
    /// then a blank line and a `name: text` line for each described member, or either alone;
    /// a std enum's is its package's text (`collection::std_enum_description`), and `None`
    /// for a plugin's set of words.
    fn plain_description(&self, e: &EnumType) -> Option<String> {
        let Some((decl, en)) = self.enum_decl(e) else {
            return crate::collection::std_enum_description(e, self.program.agents);
        };
        let lines = member_lines(
            en.members
                .iter()
                .map(|member| (member.name.name.as_str(), member.description.as_deref())),
        );
        match (&decl.description, lines) {
            (Some(own), Some(lines)) => Some(format!("{own}\n\n{lines}")),
            (own, lines) => own.clone().or(lines),
        }
    }

    /// The shape of `ty`, enum `e` with a member that carries values, added to `defs` once.
    /// A value that is not JSON data is named by its member, `Build.Running`, and by its
    /// place too when the member carries several, `Build.Failed.1`.
    fn tagged(&self, ty: &Type, e: &EnumType, defs: &mut Defs) -> Result<Shape, Misfit> {
        if let Some(i) = defs.enums.iter().position(|(seen, _)| seen == ty) {
            return Ok(Shape::Tagged(i));
        }
        let members = self.enum_members(e).ok_or(Misfit::Unknown)?;
        let (decl, en) = self.enum_decl(e).ok_or(Misfit::Unknown)?;
        let name = ty.to_string();
        let def = defs.def(&name);
        let i = defs.enums.len();
        // Placed before its members, so a value of its own type finds it.
        let placed = ReplyEnum {
            name: name.clone(),
            def,
            members: Vec::new(),
            description: decl.description.clone(),
        };
        defs.enums.push((ty.clone(), placed));
        let mut shaped = Vec::with_capacity(members.len());
        // The members are typed from the declaration's, one for one and in order.
        for ((member, values), declared) in members.iter().zip(&en.members) {
            let mut carried = Vec::with_capacity(values.len());
            for (place, value_ty) in values.iter().enumerate() {
                let shape = self.shape(value_ty, defs).map_err(|misfit| match misfit {
                    Misfit::Data(None) => {
                        let at = match values.len() {
                            1 => format!("{name}.{member}"),
                            _ => format!("{name}.{member}.{}", ShapeMember::key(place)),
                        };
                        Misfit::Data(Some((at, value_ty.clone())))
                    }
                    misfit => misfit,
                })?;
                carried.push(shape);
            }
            shaped.push(ShapeMember {
                name: (*member).to_owned(),
                values: carried,
                description: declared.description.clone(),
            });
        }
        defs.enums[i].1.members = shaped;
        Ok(Shape::Tagged(i))
    }
}

/// What JSON data is, as an error's hint says it.
pub(super) const JSON_DATA: &str =
    "JSON data: str, int, float, bool, an enum, a struct, or a list, map or optional of them";

/// What a reply-type refusal notes for an agent of `kind`, whose reply is text: `an agent of
/// a plugin's worker kind replies with text`, `a stub agent replies with text`.
fn kind_replies_with_text(kind: &AgentKind) -> String {
    match kind {
        AgentKind::Plugin { .. } => {
            "an agent of a plugin's worker kind replies with text".to_owned()
        }
        AgentKind::Declared(decl) => format!("{} agent replies with text", article(&decl.kind)),
    }
}

/// How a tool's error ends where type `ty` is not JSON data, after the parameter it is, or
/// after `returns` when `returned`: `, a claude.Agent, which has no JSON form` for a
/// parameter of the whole type, ` a claude.Agent, …` for a return, and for the struct field
/// or member's value `misfit` names `, and Row.when is a duration, …` after a parameter or
/// ` Row, and Row.when is a duration, …` after `returns`.
fn no_json_form(misfit: Option<(String, Type)>, ty: &Type, returned: bool) -> String {
    match (misfit, returned) {
        (Some((at, part)), false) => format!(", and {at} is {}, which has no JSON form", a(&part)),
        (Some((at, part)), true) => {
            format!(" {ty}, and {at} is {}, which has no JSON form", a(&part))
        }
        (None, false) => format!(", {}, which has no JSON form", a(ty)),
        (None, true) => format!(" {}, which has no JSON form", a(ty)),
    }
}

/// The error for tool `tool`, at `at`, that returns what is not JSON data, `what`.
fn returns_no_data(at: Span, tool: &str, what: &str) -> Diagnostic {
    Diagnostic::error(at, format!("tool {tool} returns{what}"))
        .hint(format!("a tool returns {JSON_DATA}"))
}

/// The error for type `ty`, at `span`, that is not JSON data where `lead` says it must be,
/// `a reply is`, `json.decode reads` or `json.encode writes`: the struct field `at` names
/// and its type, or the whole type.
fn not_data(lead: &str, span: Span, at: Option<(String, Type)>, ty: &Type) -> Diagnostic {
    Diagnostic::error(span, not_data_message(lead, at, ty)).hint(
        "declare it as str, int, float, bool, an enum, a struct, or a list, map or optional of them",
    )
}

/// What [`not_data`] says of type `ty` where `lead` says it must be JSON data: `<lead> JSON
/// data, and Row.when is a duration` for the struct field or member's value `at` names, or
/// `<lead> JSON data, not an afkd.Run` for the whole type.
pub(super) fn not_data_message(lead: &str, at: Option<(String, Type)>, ty: &Type) -> String {
    match at {
        Some((at, ty)) => format!("{lead} JSON data, and {at} is {}", a(&ty)),
        None => format!("{lead} JSON data, not {}", a(ty)),
    }
}
