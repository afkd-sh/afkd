//! The checker's half of the settings checks (reference §7-§11, §13.3, §13.9, §15.1,
//! §16.3, §16.4): which schema each body is checked against, and the rules that need more
//! than one body: a plugin's kinds through the file's imports, a service's lane and
//! sandbox, which service or script reaches which agent for `session Per_Item`, and the
//! plugins' config files. Value checks judge only values known at load and skip the rest.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{
    and_list, key, lane_of, mismatch_hint, param_local, takes_no_tools, AgentSend, Checker, Code,
    Edge, Local, Node, Owner, PerItem, Scope, Site, Slot, StructField, To, Why, Words,
    AGENT_TOOLS_MOVED, VALUE,
};
use crate::agent::{self, AgentDecl};
use crate::ast::{
    self, kind_spelled, kind_written, AgentCallee, Block, Body, DefKind, Definition, Expr,
    ExprKind, KindForm, Member, QName, Setting, SettingValue, Trivia, AGENT_CALL,
    AGENT_CALL_SUFFIX,
};
use crate::collection;
use crate::consts::{self, Size, Value};
use crate::diag::{Diagnostic, Lint, Span};
use crate::error::ConfigError;
use crate::ir;
use crate::lower::atoms_value;
use crate::model::{QueuePriority, MAX_INSTANCES};
use crate::package::{FileDiagnostic, FileId, PluginShape};
use crate::resolve::{flatten, member_key, Resolved, Target};
use crate::schema::{
    self, check_body, check_file, listed_scratch, BodySite, Key, KindSchema, MapKeys, Schema,
    Schemas, SettingsCx, SlotParam, SlotSig, Timing, UnknownSetting, ValueType,
    MAX_DESCRIPTION_LEN, MIN_SECRET_LEN,
};
use crate::settings::{SettingsEntry, SettingsTree};
use crate::stdlib;
use crate::suggest::nearest;
use crate::tool::TOOLS;
use crate::triggers::{self, WEEKDAY_TOKENS};
use crate::types::{
    article, kind_text, show_types, AgentKind, EnumType, OtherKind, ParamTy, Presence, ProcParam,
    ProcSig, SigParam, Signature, Type, EFFORT,
};

/// How the error for an agent's block written as a local's value, `x := agent(kind) { … }`,
/// opens, which [`writes_a_retired_agent_spelling`](crate::writes_a_retired_agent_spelling)
/// reads.
pub(crate) const LOCAL_AGENT_BLOCK: &str = "a local agent is made by a call";

/// How the error for a constant agent written as the call, `name :: claude.agent(…)`, at
/// the top level or in a block, opens, which
/// [`writes_a_retired_agent_spelling`](crate::writes_a_retired_agent_spelling) reads.
pub(crate) const CONSTANT_AGENT_CALL: &str = "an agent declared with :: is a block";

/// The body of a definition written without one: `name :: queue`.
static EMPTY: Body = Body {
    settings: Vec::new(),
    span: Span { start: 0, end: 0 },
    end: Trivia::NONE,
};

/// The service a body belongs to, for its code slots.
#[derive(Clone, Copy)]
struct Service<'a> {
    /// The service, which is also the running one (§14.3).
    decl: &'a ast::Decl,
    /// Its trigger kind as written.
    kind: &'a QName,
    claims: bool,
}

/// Where a reach starts: code that runs with no claimed item, where a `session Per_Item`
/// agent has no conversation to key (§7.5), or with no jail of its own (§8.2).
#[derive(Clone, Copy)]
enum Root<'s> {
    /// A script's `main`, declared in the entry file.
    Main { file: FileId, decl: &'s ast::Decl },
    /// A service's code slot.
    Slot(&'s Slot<'s>),
}

/// The agent whose block a body is (§9.1), for the settings its kind's schema has no key for.
#[derive(Clone, Copy)]
struct AgentBlock<'c> {
    /// Its kind.
    found: &'c FoundKind,
    /// How a message names it: `agent(claude)`.
    shown: &'c str,
}

/// [`SettingsCx`] for a definition's, a struct constant's or the `daemon` block's body.
struct CheckerCx<'c, 'a> {
    checker: &'c mut Checker<'a>,
    sc: &'c mut Scope<'a>,
    service: Option<Service<'a>>,
    /// The struct constant whose body it is (§5.3), whose proc fields written in place are
    /// code of their own.
    instance: Option<&'a ast::Decl>,
    /// The agent whose block it is.
    agent: Option<AgentBlock<'c>>,
}

impl<'a> SettingsCx<'a> for CheckerCx<'_, 'a> {
    fn ty(&mut self, expr: &'a Expr, expected: Option<&Type>) -> Type {
        // A struct constant's fields are its value, whose reads the evaluator counted (§4.1).
        let fields = std::mem::replace(&mut self.checker.instance_fields, self.instance.is_some());
        let ty = self
            .checker
            .in_code(self.sc, Site::Setting, Code::None, |this, sc| {
                this.expr(sc, expr, expected, VALUE)
            });
        self.checker.instance_fields = fields;
        ty
    }

    fn value(&mut self, expr: &'a Expr) -> Option<Value> {
        self.checker.load_value(self.sc, expr)
    }

    fn env_read(&mut self, expr: &'a Expr) -> Option<String> {
        let ExprKind::Call { callee, args } = &super::strip_parens(expr).kind else {
            return None;
        };
        let [arg] = args.as_slice() else {
            return None;
        };
        if !self.checker.is_env_get(self.sc, callee) {
            return None;
        }
        match self.checker.load_value(self.sc, &arg.value)? {
            Value::Str(name) => Some(name),
            _ => None,
        }
    }

    fn resolves(&self, name: &str, span: Span) -> bool {
        self.sc.local(name).is_some() || self.checker.lookup(self.sc.file, name, span).is_some()
    }

    fn std_package(&mut self, name: &str, span: Span) -> bool {
        if self.sc.local(name).is_some() {
            return false;
        }
        let Some(Target::Std(ns)) = self.checker.lookup(self.sc.file, name, span) else {
            return false;
        };
        let agents = self.checker.program.agents;
        self.push(collection::not_a_value(span, ns, name, agents));
        true
    }

    fn mismatch(&mut self, expr: &'a Expr, key: &Key, want: &Type, found: &Type) {
        let takes = key.ty.ty().unwrap_or_else(|| want.clone());
        let why = Why::Setting {
            key: &key.name,
            takes: &takes,
        };
        // A declared enum's value of another type is pointed at its members, as a setting
        // writes them, where the two types call for no hint of their own.
        let shown = self.checker.text(self.sc.file, expr.span);
        let checker = &*self.checker;
        let places = |e: &EnumType, member: &str| checker.member_values(e, member).len();
        let hint = match schema::carrying_hint(expr, want, found, &places) {
            Some(hint) => Some(hint),
            None => match mismatch_hint(shown, expr, want, found, false, true) {
                Some(_) => None,
                None => schema::members_hint(want),
            },
        };
        self.checker
            .mismatch_hinted(self.sc, expr, want, found, &why, hint);
    }

    fn near(&self, name: &str, ty: &ValueType) -> Option<String> {
        let kind = match ty {
            ValueType::Sandbox => DefKind::Sandbox,
            ValueType::Queue => DefKind::Queue,
            _ => return self.checker.near_name(self.sc, name, true),
        };
        let checker = &*self.checker;
        let pkg = checker.file_pkg(self.sc.file)?;
        let defs: Vec<(&str, FileId, Span)> = checker.resolved.packages[pkg]
            .names
            .iter()
            .filter_map(|(n, d)| match &d.decl.value {
                ast::DeclValue::Def(def) if def.kind == kind => {
                    Some((n.as_str(), d.file, d.decl.name.span))
                }
                _ => None,
            })
            .collect();
        let spellings: Vec<&str> = defs.iter().map(|(n, ..)| *n).collect();
        let near = nearest(name, &spellings)?;
        let (_, file, span) = defs.iter().find(|(n, ..)| *n == near)?;
        Some(format!(
            "did you mean \"{near}\" {}?",
            checker.at(*file, *span)
        ))
    }

    fn code(&mut self, key: &Key, sig: &SlotSig, written: Option<&'a ast::Slot>, block: &'a Block) {
        if let Some(instance) = self.instance {
            return self.called(instance, key, sig, written, block);
        }
        let kind = self.service.map(|s| kind_text(s.kind));
        let code = self.slot_code(key, sig, written.is_none());
        self.walk_slot(key, sig, written, kind.as_deref(), code, block);
    }

    fn named(&mut self, key: &Key, sig: &SlotSig, expr: &'a Expr) -> bool {
        let Some(decl) = self.proc_named(expr) else {
            return false;
        };
        let (code, kind) = match self.instance {
            Some(instance) => {
                let Some(index) = setting_index(
                    instance,
                    |value| matches!(value, SettingValue::Expr(named) if std::ptr::eq(named, expr)),
                ) else {
                    return true;
                };
                let code = Code::Called {
                    instance,
                    slot: index,
                    rets: sig.rets.clone(),
                };
                (code, None)
            }
            None => (
                self.slot_code(key, sig, false),
                self.service.map(|s| kind_text(s.kind)),
            ),
        };
        let file = self.sc.file;
        self.checker.in_code(self.sc, Site::Code, code, |this, sc| {
            this.called(sc, To::Node(Node::Proc(super::key(decl))));
            if let Code::Slot {
                slot: Some(slot),
                runless: true,
                ..
            } = sc.code
            {
                let built = this.proc_sig(decl);
                if built
                    .params
                    .iter()
                    .any(|p| matches!(p.ty, ParamTy::Is(Type::Run)))
                {
                    this.run_outside_a_run(sc, expr, slot);
                    return;
                }
            }
            this.named_slot(file, key, sig, kind.as_deref(), decl, expr);
        });
        true
    }

    fn untyped(&mut self, value: &'a SettingValue) {
        let running = self.service.map(|s| s.decl);
        self.checker.untyped(self.sc, value, running);
    }

    fn place(&mut self, lane: &'a Expr, args: &'a [ast::Arg], span: Span) {
        let sig = stdlib::queue_place();
        let shown = self.text(lane.span);
        let bound = self
            .checker
            .in_code(self.sc, Site::Setting, Code::None, |this, sc| {
                this.bind(sc, span, &sig, args, &shown, Words::Resolver)
            });
        if let Some(weight) = bound_arg(&sig, &bound.args, "weight") {
            self.checker.queue_weight(self.sc, weight);
        }
    }

    fn unknown_setting(&mut self, setting: &'a Setting) -> UnknownSetting {
        let plain = UnknownSetting::Error {
            note: None,
            hint: None,
        };
        if let ("priority", Some(service)) = (setting.key.name.as_str(), self.service) {
            let error = self.retired_priority(service, setting);
            self.push(error);
            return UnknownSetting::Reported;
        }
        let Some(AgentBlock { found, shown }) = self.agent else {
            return plain;
        };
        let name = setting.key.name.as_str();
        let declared = match &found.kind {
            ir::Kind::Agent(decl) => Some(*decl),
            ir::Kind::Builtin(_) | ir::Kind::Plugin { .. } => None,
        };
        let takes_allow = found.schema.settings.key("allow").is_some();
        // `tools` is no schema key: a kind declared with tools calls procs as tools (§9.8),
        // and any other takes none.
        if let (TOOLS, SettingValue::Expr(value)) = (name, &setting.value) {
            if declared.is_some_and(|decl| decl.tools) {
                // Typed as a call's arguments are, so a std function is told apart.
                let at = setting.key.span;
                self.checker
                    .in_code(self.sc, Site::Setting, Code::None, |this, sc| {
                        this.tool_items(sc, at, value, takes_allow, KindForm::Definition);
                    });
            } else if takes_allow && strings_written(&setting.value) {
                // A plugin kind that takes `allow` is given its own tools there (§9.1).
                let text = self.text(value.span);
                let written = if text.contains('\n') { "…" } else { &text };
                let error = Diagnostic::error(setting.key.span, schema::TOOLS_GO_IN_ALLOW)
                    .hint(format!("write allow {written}"));
                self.push(error);
            } else {
                self.untyped(&setting.value);
                let agents = self.checker.program.agents;
                let error = takes_no_tools(shown, setting.key.span, agents, KindForm::Definition);
                self.push(error);
            }
            return UnknownSetting::Reported;
        }
        // An agent's own tools under a name its kind does not take (§9.1).
        if let Some(&(_, to)) = AGENT_TOOLS_MOVED
            .iter()
            .find(|(from, to)| *from == name && found.schema.settings.key(to).is_some())
        {
            let value = setting.value.span();
            let text = self.text(value);
            let written = if text.contains('\n') { "…" } else { &text };
            return UnknownSetting::Error {
                note: None,
                hint: Some(format!("write {to} {written}")),
            };
        }
        // A setting of the other declared kind.
        let other = declared.and_then(|decl| {
            let agents = self.checker.program.agents;
            agents
                .iter()
                .find(|other| other.kind != decl.kind && other.schema().key(name).is_some())
        });
        match other {
            Some(other) => UnknownSetting::Error {
                note: Some(format!(
                    "{name} is a setting of {}({})",
                    DefKind::Agent.as_str(),
                    other.kind
                )),
                hint: None,
            },
            None => plain,
        }
    }

    fn at(&self, span: Span) -> String {
        self.checker.at(self.sc.file, span)
    }

    fn text(&self, span: Span) -> String {
        self.checker.text(self.sc.file, span).to_owned()
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        self.checker.push(self.sc.file, diagnostic);
    }
}

impl<'a> CheckerCx<'_, 'a> {
    /// The error for `priority` written as a setting of `service`: a level is an argument of
    /// the queue it takes (§9.2). The hint writes the service's own `queue` call with the
    /// level added, `<lane>` for a service on none, and the level written bare, or `…` for a
    /// value that is no level.
    fn retired_priority(&self, service: Service<'a>, setting: &'a Setting) -> Diagnostic {
        let level = match &setting.value {
            // A level is a retired setting's word, however it was written.
            SettingValue::Expr(value) => schema::written_word(value)
                .and_then(QueuePriority::from_word)
                .map(|level| level.word().to_owned()),
            _ => None,
        };
        let mut args = Vec::new();
        let lane = match setting_of(service.decl, "queue").map(|s| &s.value) {
            Some(SettingValue::Expr(queue)) => match &queue.kind {
                ExprKind::Call { callee, args: own } => {
                    let others = own
                        .iter()
                        .filter(|arg| arg.name.as_ref().is_none_or(|n| n.name != "priority"));
                    args.extend(others.map(|arg| self.text(arg.span)));
                    self.text(callee.span)
                }
                _ => self.text(queue.span),
            },
            _ => "<lane>".to_owned(),
        };
        args.push(format!("priority={}", level.as_deref().unwrap_or("…")));
        Diagnostic::error(
            setting.key.span,
            "priority is an argument of the queue, not a service setting",
        )
        .hint(format!("write queue {lane}({})", args.join(", ")))
    }

    /// The code of slot `key` of the service the body belongs to, if any, recorded among
    /// [`Checker::slots`], written without its parentheses when `no_parens`.
    fn slot_code(&mut self, key: &Key, sig: &SlotSig, no_parens: bool) -> Code<'a> {
        let slot = self.service.map(|service| {
            self.checker.slots.push(Slot {
                service: service.decl,
                file: self.sc.file,
                key: key.name.clone(),
                kind: kind_text(service.kind),
                claims: service.claims,
            });
            self.checker.slots.len() - 1
        });
        Code::Slot {
            service: self.service.map(|s| s.decl),
            slot,
            runless: matches!(sig.timing, Timing::Base | Timing::PreRun),
            no_parens,
        }
    }

    /// The top-level proc `expr` names, its package's own or an imported one: `build`,
    /// `deploy.build`.
    fn proc_named(&self, expr: &Expr) -> Option<&'a ast::Decl> {
        let (root, members) = flatten(expr);
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        if name == "_" || self.sc.local(name).is_some() {
            return None;
        }
        let decl = match (
            self.checker.lookup(self.sc.file, name, root.span)?,
            members.as_slice(),
        ) {
            (Target::Decl { decl, .. }, []) => decl,
            (Target::Package(pkg), [(member, _)]) => {
                self.checker
                    .resolved
                    .packages
                    .get(pkg)?
                    .names
                    .get(&member_key(member))?
                    .decl
            }
            _ => return None,
        };
        matches!(decl.value, ast::DeclValue::Proc(_)).then_some(decl)
    }

    /// Slot `key`'s statements `block`, of a service of trigger `kind` or a struct constant,
    /// walked as `code` with the parameters `written` names, or none when it is missing
    /// its parentheses, which is reported.
    fn walk_slot(
        &mut self,
        key: &Key,
        sig: &SlotSig,
        written: Option<&'a ast::Slot>,
        kind: Option<&str>,
        code: Code<'a>,
        block: &'a Block,
    ) {
        let params = match written {
            Some(written) => self
                .checker
                .slot_params(self.sc.file, key, sig, written, kind),
            // Reported as a slot missing its parentheses; its unknown names are Unknown.
            None => Vec::new(),
        };
        self.checker.in_code(self.sc, Site::Code, code, |this, sc| {
            sc.frames.push(params);
            this.block(sc, block);
            sc.frames.pop();
        });
    }

    /// Proc field `key` of struct constant `instance`, its statements `block`, written as
    /// `written`, or without its parentheses, which is reported (§5.3): walked as a proc's
    /// body is, with the parameters its field's type gives, and when it returns a value, on
    /// every path.
    fn called(
        &mut self,
        instance: &'a ast::Decl,
        key: &Key,
        sig: &SlotSig,
        written: Option<&'a ast::Slot>,
        block: &'a Block,
    ) {
        let index = setting_index(instance, |value| match value {
            SettingValue::Slot(slot) => std::ptr::eq(&raw const slot.body, block),
            SettingValue::Block(body) => std::ptr::eq(body, block),
            _ => false,
        });
        let Some(index) = index else {
            return;
        };
        let code = Code::Called {
            instance,
            slot: index,
            rets: sig.rets.clone(),
        };
        // A struct constant's proc field written in place is reached by a call through a
        // value of its type (§5.3).
        let field = key.ty.ty().filter(|_| key.ty.proc_slot().is_some());
        if let Some(Type::Proc(of)) = field.as_ref().map(Type::non_nil) {
            self.checker
                .field_procs
                .push((super::key(instance), index, Arc::clone(of)));
        }
        self.walk_slot(key, sig, written, None, code, block);
        // An unknown return type is the resolver's.
        let rets = &sig.rets;
        // An unclosed slot has no end to point at, and is the parser's error.
        let reaches_end = block.closed && !self.checker.terminates(self.sc.file, block);
        if !rets.is_empty() && !rets.contains(&Type::Unknown) && reaches_end {
            let end = block.span.end;
            self.checker.push(
                self.sc.file,
                Diagnostic::error(
                    Span::new(end.saturating_sub(1), end),
                    format!(
                        "slot \"{}\" of \"{}\" can reach its end without returning {}",
                        key.name,
                        instance.name.name,
                        show_types(rets)
                    ),
                )
                .hint("end every path with return or fail(…)"),
            );
        }
    }
}

/// The index, in struct constant `decl`'s body, of the setting whose value `holds`.
fn setting_index(decl: &ast::Decl, holds: impl Fn(&SettingValue) -> bool) -> Option<usize> {
    let ast::DeclValue::StructBody(body) = &decl.value else {
        return None;
    };
    body.body
        .settings
        .iter()
        .position(|setting| holds(&setting.value))
}

/// The value of parameter `name` of `sig`, of the arguments `args` bound to its parameters.
fn bound_arg<'a>(sig: &Signature, args: &[Option<&'a ast::Arg>], name: &str) -> Option<&'a Expr> {
    let at = sig.params.iter().position(|param| param.name == name)?;
    args[at].map(|arg| &arg.value)
}

/// The first setting `key` of definition `decl`'s body.
pub(super) fn setting_of<'a>(decl: &'a ast::Decl, key: &str) -> Option<&'a Setting> {
    let ast::DeclValue::Def(def) = &decl.value else {
        return None;
    };
    def.body
        .iter()
        .flat_map(|body| &body.settings)
        .find(|setting| setting.key.name == key)
}

/// `setting`'s value, when it is an expression.
fn expr_of<'a>(set: &HashMap<&'a str, &'a Setting>, key: &str) -> Option<&'a Expr> {
    match &set.get(key)?.value {
        SettingValue::Expr(expr) => Some(expr),
        _ => None,
    }
}

/// The settings schema a struct constant's body is checked against (§5.3): one key for each
/// of the struct's `fields`, typed as `declared` writes them, the types an alias gives
/// already put in. A key is required when the field has no default and is not a `T?`, and
/// a field whose type did not read is neither required nor typed (§18.1); a
/// `proc(…)` field, or a `proc(…)?`, takes a proc written in place or a value of its type.
pub(super) fn struct_schema(fields: &[StructField<'_>], declared: &ast::StructDecl) -> Schema {
    let proc_key = |ty: &Type| match ty {
        Type::Proc(sig) => Some(ValueType::Proc(slot_sig(sig), ty.clone())),
        _ => None,
    };
    let keys = fields
        .iter()
        .zip(&declared.fields)
        .map(|((name, ty, _, _), field)| {
            let value = match ty {
                Type::Optional(inner) => match proc_key(inner) {
                    Some(proc) => ValueType::Optional(Box::new(proc), ty.clone()),
                    None => field_value_type(ty),
                },
                ty => proc_key(ty).unwrap_or_else(|| field_value_type(ty)),
            };
            let not_read = unread(field.ty.as_ref());
            Key {
                name: (*name).to_owned(),
                ty: if not_read { ValueType::Unread } else { value },
                required: !not_read && !field.may_be_left_out(),
                jitter: false,
                default: None,
            }
        })
        .collect();
    Schema::new(keys)
}

/// The signature of the code a proc field of type `sig` is written as: its parameters by
/// name, run when called, returning what the type returns.
fn slot_sig(sig: &ProcSig) -> SlotSig {
    let params = sig
        .params
        .iter()
        .map(|param| SlotParam::new(&param.name, param.ty.clone()))
        .collect();
    SlotSig {
        timing: Timing::Called,
        params,
        rets: sig.rets.clone(),
    }
}

/// Whether a field's written type `ty`, or its `T?`'s `T`, did not read (§18.1): what a
/// body sets it to, or leaves out, is already explained.
fn unread(ty: Option<&ast::Type>) -> bool {
    let Some(ty) = ty else {
        return false;
    };
    match &ty.kind {
        ast::TypeKind::Optional(inner) => inner.kind == ast::TypeKind::Error,
        kind => *kind == ast::TypeKind::Error,
    }
}

/// What a struct field of type `ty` takes in a struct constant's body: a list's items as
/// their type takes them, an enum's members as bare words when none carries values, the
/// enum keeping its type so the member in full or a constant of it is typed as code types
/// it, and a carrying enum is typed as code types it too, so `stage Running(2)` and
/// `state Queued` are written bare (§4.3, §5.2, §5.3), a map keyed by such an enum its
/// members as keys, a `list[T]?`, `map[K, T]?` or enum `E?` as nil or what the non-optional
/// type takes (§5.3), anything else as a value of the type.
fn field_value_type(ty: &Type) -> ValueType {
    match ty {
        Type::List(item) => ValueType::list(field_value_type(item)),
        Type::Map(key, value) => {
            ValueType::Map(Box::new(field_value_type(value)), MapKeys::of(key))
        }
        Type::Enum(e) if e.name.is_some() && !e.carries => ValueType::DeclaredEnum(Arc::clone(e)),
        Type::Optional(inner) => match field_value_type(inner) {
            ValueType::Typed(_) => ValueType::Typed(ty.clone()),
            shaped => ValueType::Optional(Box::new(shaped), ty.clone()),
        },
        ty => ValueType::Typed(ty.clone()),
    }
}

/// The settings schema an agent's block of `found` is checked against (§9.1, §9.2): its
/// kind's, a declared kind's `effort` typed as that kind's enum, so a member in full or a
/// constant of it is taken as the call takes it.
fn block_schema(found: &FoundKind) -> Schema {
    let mut schema = found.schema.settings.clone();
    let ir::Kind::Agent(decl) = &found.kind else {
        return schema;
    };
    if let (Some(Type::Enum(effort)), Some(key)) = (
        Type::effort(decl),
        schema.keys.iter_mut().find(|key| key.name == EFFORT),
    ) {
        key.ty = ValueType::DeclaredEnum(effort);
    }
    schema
}

/// Whether setting `value` is a string literal or a list of them: an agent's own tools.
fn strings_written(value: &SettingValue) -> bool {
    let SettingValue::Expr(expr) = value else {
        return false;
    };
    let string = |expr: &Expr| matches!(expr.unparen().kind, ExprKind::Str(_));
    match &expr.unparen().kind {
        ExprKind::List(items) => items.iter().all(string),
        _ => string(expr),
    }
}

/// Whether `expr` is word `word` as a setting writes it, bare (§5.2, §5.3).
fn is_word(expr: &Expr, word: &str) -> bool {
    schema::written_word(expr) == Some(word)
}

/// Whether `expr` is the enum member `member` written bare (§5.2), parentheses stripped.
fn is_member(expr: &Expr, member: &str) -> bool {
    matches!(&expr.unparen().kind, ExprKind::Name(m) if m == member)
}

/// Two list arguments written `a` and `b` as one, their items in order, or `…` when either
/// is not written inline.
fn joined_lists(a: &str, b: &str) -> String {
    let items = |list: &str| {
        list.strip_prefix('[')
            .and_then(|list| list.strip_suffix(']'))
            .map(|items| items.trim().to_owned())
    };
    match (items(a), items(b)) {
        (Some(a), Some(b)) => {
            let both: Vec<String> = [a, b].into_iter().filter(|i| !i.is_empty()).collect();
            if both.is_empty() {
                "[ ]".to_owned()
            } else {
                format!("[ {} ]", both.join(", "))
            }
        }
        _ => "…".to_owned(),
    }
}

/// The parameters of the call that makes an agent of `found` (§9.2), of a load that
/// declares agent kinds `agents`: each of the kind's settings, named-only, in its schema's
/// order, with the type its key takes, required when the key is. A declared kind's `effort`
/// takes the kind's `Effort`, any other enum key an enum of its words, and a kind declared
/// with tools takes `tools` last (§9.8). The one place an agent's arguments are built, so a
/// call to one that overrides a setting takes the same names and types.
pub(super) fn agent_params(found: &FoundKind, agents: &[AgentDecl]) -> Signature {
    let declared = match &found.kind {
        ir::Kind::Agent(decl) => Some(*decl),
        ir::Kind::Builtin(_) | ir::Kind::Plugin { .. } => None,
    };
    let params = found
        .schema
        .settings
        .keys
        .iter()
        .map(|key| {
            let ty = match (declared, key.name.as_str()) {
                (Some(decl), EFFORT) => Type::effort(decl),
                _ => None,
            }
            .unwrap_or_else(|| param_type(&key.ty));
            let presence = if key.required {
                Presence::Required
            } else if key.default.is_some() {
                Presence::Default
            } else {
                Presence::Optional
            };
            SigParam {
                name: key.name.clone(),
                ty: ParamTy::Is(ty),
                mutable: false,
                named_only: true,
                presence,
                at: None,
                ty_at: None,
            }
        })
        .collect::<Vec<_>>();
    // A kind declared with tools calls procs as tools (§9.8): no setting, as a proc is not
    // data.
    let tools = declared.filter(|decl| decl.tools).map(|_| SigParam {
        name: TOOLS.to_owned(),
        ty: ParamTy::Tools,
        mutable: false,
        named_only: true,
        presence: Presence::Default,
        at: None,
        ty_at: None,
    });
    let params = params.into_iter().chain(tools).collect();
    // A declared kind notes the parameters the first other one has.
    let other = declared
        .and_then(|decl| agents.iter().find(|other| other.kind != decl.kind))
        .map(|other| {
            let kind = other.kind.as_str();
            OtherKind {
                params: other
                    .schema()
                    .names()
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                whose: format!("a parameter of {kind}.{AGENT_CALL}"),
                hint: Some(format!("remove it, or call {kind}.{AGENT_CALL}(…)")),
            }
        });
    Signature {
        params,
        rets: Vec::new(),
        at: None,
        other,
        vars: Vec::new(),
        written: None,
    }
}

/// The settings a call to an agent of a declared kind sets for itself, over the agent's,
/// for that call alone (§9.3), and the tools it calls in that call (§9.8).
const CALL_SETTINGS: [&str; 4] = ["timeout", "model", EFFORT, TOOLS];

/// The settings a call to an agent of a plugin's kind sets for itself (§9.3).
const PLUGIN_CALL_SETTINGS: [&str; 1] = ["timeout"];

/// The signature a call to an agent or a session of `found` that replies with `reply`
/// binds against (§9.3): its prompt, a positional and required string, then the settings
/// the call sets for itself, of [`agent_params`], so each takes the name and type the call
/// that makes the agent does. For a plugin kind, the signature notes `effort` as a setting of
/// the kinds of `agents` that have it. With no kind, one whose manifest is gone, it is the
/// prompt alone.
pub(super) fn call_sig(found: Option<&FoundKind>, reply: Type, agents: &[AgentDecl]) -> Signature {
    let prompt = SigParam {
        name: "prompt".to_owned(),
        ty: ParamTy::Is(Type::String),
        mutable: false,
        named_only: false,
        presence: Presence::Required,
        at: None,
        ty_at: None,
    };
    let Some(found) = found else {
        return Signature {
            params: vec![prompt],
            rets: vec![reply],
            at: None,
            other: None,
            vars: Vec::new(),
            written: None,
        };
    };
    let declared = matches!(found.kind, ir::Kind::Agent(_));
    let own: &[&str] = if declared {
        &CALL_SETTINGS
    } else {
        &PLUGIN_CALL_SETTINGS
    };
    let settings = agent_params(found, agents)
        .params
        .into_iter()
        .filter(|param| own.contains(&param.name.as_str()))
        .map(|param| SigParam {
            presence: Presence::Default,
            ..param
        });
    let effort = agent::and_kinds(agents, |decl| decl.has_setting(EFFORT));
    let other = (!declared && !effort.is_empty()).then(|| OtherKind {
        params: vec![EFFORT.to_owned()],
        whose: format!("a setting of {effort}"),
        hint: None,
    });
    Signature {
        params: std::iter::once(prompt).chain(settings).collect(),
        rets: vec![reply],
        at: None,
        other,
        vars: Vec::new(),
        written: None,
    }
}

/// The type an argument for a setting of type `ty` has: an enum of its words for bare
/// words, each item's for a list or a map.
fn param_type(ty: &ValueType) -> Type {
    match ty {
        ValueType::Enum(words) => Type::Enum(Arc::new(EnumType {
            name: None,
            local: None,
            members: words.clone(),
            carries: false,
        })),
        ValueType::List(item) => Type::List(Box::new(param_type(item))),
        ValueType::Map(item, keys) => {
            Type::Map(Box::new(keys.key_type()), Box::new(param_type(item)))
        }
        ty => ty.ty().unwrap_or(Type::Unknown),
    }
}

impl<'a> Checker<'a> {
    /// Checks `body` against `schema` through [`CheckerCx`].
    fn body(
        &mut self,
        sc: &mut Scope<'a>,
        body: &'a Body,
        schema: &Schema,
        site: &BodySite,
        service: Option<Service<'a>>,
    ) -> HashMap<&'a str, &'a Setting> {
        let mut cx = CheckerCx {
            checker: self,
            sc,
            service,
            instance: None,
            agent: None,
        };
        check_body(&mut cx, body, schema, site)
    }

    /// A struct constant's settings body (§5.3), checked against the struct's fields: a
    /// value field as its type takes it, a proc field as code, and every rule of a settings
    /// body. Its calls run at load as a constant's do.
    pub(super) fn struct_body_settings(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        body: &'a ast::StructBody,
    ) {
        let ty = self.struct_body_type(decl, body);
        let (Some(fields), Some((_, declared))) = (self.struct_fields(&ty), self.struct_decl(&ty))
        else {
            // A header naming no struct, which the resolver reports.
            return self.untyped_body(sc, &body.body, None);
        };
        let schema = struct_schema(&fields, declared);
        let site = BodySite {
            what: kind_text(&body.header),
            span: decl.name.span,
        };
        let load_calls = std::mem::replace(&mut sc.load_calls, true);
        let mut cx = CheckerCx {
            checker: self,
            sc: &mut *sc,
            service: None,
            instance: Some(decl),
            agent: None,
        };
        check_body(&mut cx, &body.body, &schema, &site);
        sc.load_calls = load_calls;
    }

    /// Types every setting of `body` for its own consistency only: its schema is not
    /// known, which is already reported.
    fn untyped_body(&mut self, sc: &mut Scope<'a>, body: &'a Body, service: Option<&'a ast::Decl>) {
        for setting in &body.settings {
            self.untyped(sc, &setting.value, service);
        }
    }

    /// A definition's body against its schema, then the rules of its kind.
    pub(super) fn def_settings(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
    ) {
        let body = def.body.as_ref().unwrap_or(&EMPTY);
        match def.kind {
            DefKind::Queue => self.queue(sc, decl, body),
            DefKind::Sandbox => self.sandbox(sc, decl, body),
            DefKind::Agent => self.agent(sc, decl, def),
            DefKind::Service => self.service(sc, decl, def, body),
        }
    }

    fn queue(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let site = BodySite {
            what: "queue".into(),
            span: decl.name.span,
        };
        let set = self.body(sc, body, &schema::queue(), &site, None);
        let Some(capacity) = expr_of(&set, "capacity") else {
            return;
        };
        if self.load_value(sc, capacity) == Some(Value::Int(0)) {
            let name = &decl.name.name;
            self.push(
                sc.file,
                Diagnostic::warning(
                    Lint::PausedQueue,
                    capacity.span,
                    format!("queue \"{name}\" is paused at capacity 0"),
                )
                .note("every run on it waits until the lane gets capacity")
                .hint("give it capacity, or open it at run time with afkd.set_capacity"),
            );
        }
    }

    fn sandbox(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let name = &decl.name;
        let site = BodySite {
            what: "jail".into(),
            span: name.span,
        };
        let set = self.body(sc, body, &schema::sandbox(), &site, None);
        let binds = ["read_only", "read_write"].map(|k| set.contains_key(k));
        if !set.contains_key("network") && binds == [false, false] {
            self.push(
                sc.file,
                Diagnostic::error(
                    name.span,
                    format!(
                        "jail \"{}\" sets none of network, read_only and read_write",
                        name.name
                    ),
                )
                .hint("set at least one of them"),
            );
        }
    }

    /// Agent `decl` (§9.1, §9.2): its block, or the call that makes it, its arguments, the
    /// agent's settings, bound against its kind's parameters, then the rules of each value
    /// known at load. A block written as a local's value is refused with the call to write
    /// in its place, and nothing in it is checked more. A call declared with `::`, at the top
    /// level or in a block, is refused with the block to write, once its kind is found, and
    /// still bound and checked.
    fn agent(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, def: &'a Definition) {
        let Some(kind) = &def.arg else {
            return;
        };
        if def.colon_eq {
            return self.local_agent_block(sc, decl, def, kind);
        }
        if def.call.is_none() {
            return self.agent_block(sc, decl, def, kind);
        }
        let Some(found) = self.kind_schema(sc.file, DefKind::Agent, KindForm::Call, kind) else {
            // Typed for their own consistency only: no setting's type is known, which is
            // reported, so a member word is not reported again.
            for arg in def.args() {
                self.in_code(sc, Site::Setting, Code::None, |this, sc| {
                    this.expr(sc, &arg.value, Some(&Type::Unknown), VALUE)
                });
            }
            return;
        };
        // A kind its file does not import is that error alone, as one not found is.
        if !self.agent_kind_unimported(sc.file, kind) {
            self.constant_agent_call(sc.file, decl, def, kind);
        }
        let shown = self.text(sc.file, kind.span);
        let sig = agent_params(&found, self.program.agents);
        let bound = self.in_code(sc, Site::Setting, Code::None, |this, sc| {
            this.bind(sc, def.span, &sig, def.args(), shown, Words::Agent)
        });
        let arg = |name: &str| bound_arg(&sig, &bound.args, name);
        self.agent_tools(sc, shown, &found, arg, KindForm::Call);
        for (param, arg) in sig.params.iter().zip(&bound.args) {
            let Some(arg) = arg else {
                continue;
            };
            let value = &arg.value;
            self.agent_arg_rules(sc, &found, &param.name, value);
            if param.name == "session" && is_member(value, "Per_Item") {
                self.record_per_item(sc.file, decl, kind, &found, value.span);
            }
        }
    }

    /// Agent `decl` declared as a block, `agent(kind) -> T { … }` (§9.1): its settings checked
    /// as any body's against its kind's, each hint written as a block writes it, then held to
    /// the rules its call's arguments are, by the same checks.
    fn agent_block(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
        kind: &'a QName,
    ) {
        let body = def.body.as_ref().unwrap_or(&EMPTY);
        let Some(found) = self.kind_schema(sc.file, DefKind::Agent, KindForm::Definition, kind)
        else {
            return self.untyped_body(sc, body, None);
        };
        let shown = format!("{}({})", DefKind::Agent.as_str(), kind_text(kind));
        let site = BodySite {
            what: shown.clone(),
            span: decl.name.span,
        };
        let schema = block_schema(&found);
        let mut cx = CheckerCx {
            checker: self,
            sc,
            service: None,
            instance: None,
            agent: Some(AgentBlock {
                found: &found,
                shown: &shown,
            }),
        };
        let set = check_body(&mut cx, body, &schema, &site);
        for name in ["timeout", "skills"] {
            if let Some(value) = expr_of(&set, name) {
                self.agent_value_rules(sc, name, value);
            }
        }
        self.agent_tools(
            sc,
            &shown,
            &found,
            |name| expr_of(&set, name),
            KindForm::Definition,
        );
        if let Some(session) = expr_of(&set, "session").filter(|e| is_word(e, "Per_Item")) {
            self.record_per_item(sc.file, decl, kind, &found, session.span);
        }
    }

    /// Records agent `decl`, of `found` named `kind` in `file`, as keeping a conversation per
    /// item, set at `at` (§7.5). A plugin worker kind has no sessions to open, nor has a kind
    /// declared without them.
    fn record_per_item(
        &mut self,
        file: FileId,
        decl: &'a ast::Decl,
        kind: &QName,
        found: &FoundKind,
        at: Span,
    ) {
        let call = matches!(found.kind, ir::Kind::Agent(decl) if decl.session)
            .then(|| format!("{}.{}", kind.segments[0].name, stdlib::SESSION));
        self.agent_per_item.insert(
            key(decl),
            PerItem {
                file,
                span: at,
                session: call,
            },
        );
    }

    /// The kind of an agent of type `kind`, with its schema; `None` for a plugin kind whose
    /// manifest is gone, which only a kind already reported is.
    pub(super) fn agent_kind_found(&self, kind: &AgentKind) -> Option<FoundKind> {
        match kind {
            AgentKind::Declared(decl) => Some(FoundKind {
                kind: ir::Kind::Agent(decl),
                schema: KindSchema {
                    settings: decl.schema(),
                    ..KindSchema::default()
                },
            }),
            AgentKind::Plugin { install, kind, .. } => {
                let worker = self.opts.schemas.plugin(install)?.workers.get(kind)?;
                Some(FoundKind {
                    kind: ir::Kind::Plugin {
                        install: install.clone(),
                        kind: kind.clone(),
                    },
                    schema: schema::plugin_kind(worker, true),
                })
            }
        }
    }

    /// The rules of argument `value` for setting `name` of an agent of `found` (§9.2): one
    /// known at load as its key's rules take it, then
    /// [`agent_value_rules`](Self::agent_value_rules).
    pub(super) fn agent_arg_rules(
        &mut self,
        sc: &mut Scope<'a>,
        found: &FoundKind,
        name: &str,
        value: &'a Expr,
    ) {
        if let (Some(key), Some(known)) =
            (found.schema.settings.key(name), self.load_value(sc, value))
        {
            let mut cx = CheckerCx {
                checker: self,
                sc,
                service: None,
                instance: None,
                agent: None,
            };
            schema::value_rules(&mut cx, key, value.span, &known, &key.ty, &[]);
        }
        self.agent_value_rules(sc, name, value);
    }

    /// The rules of an agent's setting `name`, set to `value`, that its kind's schema does not
    /// hold, whether its block or its call sets it (§9.1, §9.6): a timeout known at load is
    /// longer than 0s, and a skill is one an installed plugin has.
    fn agent_value_rules(&mut self, sc: &Scope<'a>, name: &str, value: &'a Expr) {
        match name {
            "timeout" => {
                if let Some(Value::Duration(ms)) = self.load_value(sc, value) {
                    self.positive(sc, "timeout", value.span, ms);
                }
            }
            "skills" => self.skills(sc, value),
            _ => {}
        }
    }

    /// The refusals of the own tools an agent of `found`, written `shown`, is given in `allow`
    /// and taken in `deny` (§9.1), `set` giving the value of each of its settings, its block's
    /// or its call's as form `form` says: each item known at load is judged at its place.
    fn agent_tools(
        &mut self,
        sc: &Scope<'a>,
        shown: &str,
        found: &FoundKind,
        set: impl Fn(&str) -> Option<&'a Expr>,
        form: KindForm,
    ) {
        let items = |list: &str| -> Vec<(Span, String)> {
            let Some(value) = set(list) else {
                return Vec::new();
            };
            let known = |value: Option<Value>| match value {
                Some(Value::Str(item)) => Some(item),
                _ => None,
            };
            match &value.unparen().kind {
                ExprKind::List(items) => items
                    .iter()
                    .filter_map(|item| Some((item.span, known(self.load_value(sc, item))?)))
                    .collect(),
                // A constant that holds the list, judged at its name, or a block's lone item.
                _ => match self.load_value(sc, value) {
                    Some(Value::List(items)) => items
                        .into_iter()
                        .filter_map(|item| Some((value.span, known(Some(item))?)))
                        .collect(),
                    Some(Value::Str(item)) if form == KindForm::Definition => {
                        vec![(value.span, item)]
                    }
                    _ => Vec::new(),
                },
            }
        };
        let (allow, deny) = (items("allow"), items("deny"));
        if allow.is_empty() && deny.is_empty() {
            return;
        }
        let decl = match &found.kind {
            ir::Kind::Agent(decl) => Some(*decl),
            ir::Kind::Builtin(_) | ir::Kind::Plugin { .. } => None,
        };
        let rules = decl.is_some_and(|decl| decl.rules);
        let bypass = decl.and_then(|decl| decl.bypass.as_ref()).filter(|bypass| {
            set(&bypass.setting).is_some_and(|value| {
                let word = match form {
                    KindForm::Call => is_member(value, &bypass.word),
                    KindForm::Definition => is_word(value, &bypass.word),
                };
                word || self.load_value(sc, value) == Some(Value::Str(bypass.word.clone()))
            })
        });
        for fault in schema::tool_faults(shown, rules, &allow, &deny, bypass, form) {
            self.push(
                sc.file,
                Diagnostic::error(fault.at, fault.message).hint(fault.hint),
            );
        }
    }

    /// The parts of `value`, through parentheses, when it is a call that makes an agent
    /// (§9.1): its leaf, not a local, binds an agent package, or a provider plugin that
    /// declares no action of the member's name, or names an agent package the file does not
    /// import, which the resolver reports.
    pub(super) fn made_agent(&self, sc: &Scope<'a>, value: &'a Expr) -> Option<AgentCallee<'a>> {
        let made = ast::agent_callee(super::strip_parens(value))?;
        if made.leaf == "_" || sc.local(made.leaf).is_some() {
            return None;
        }
        let binds = match self.lookup(sc.file, made.leaf, made.leaf_span) {
            Some(Target::Std(ns)) => agent::find(self.program.agents, ns).is_some(),
            Some(Target::Plugin) => self.plugin_of(sc.file, made.leaf).is_some_and(|plugin| {
                let member = self.text(sc.file, made.member);
                !plugin.schema.actions.contains_key(member)
                    && !plugin.schema.withables.contains_key(member)
            }),
            None => {
                made.kind.is_none()
                    && self
                        .resolved
                        .files
                        .get(&sc.file)
                        .is_some_and(|scope| scope.std.agent_kind(made.leaf, false).is_some())
            }
            _ => false,
        };
        binds.then_some(made)
    }

    /// The call `call` that makes local agent `name`, `writer := claude.agent(…)` (§9.1):
    /// its arguments bound against its kind's parameters as code's are, so any value of a
    /// parameter's type is taken, then the rules of each value known at load. A local
    /// keeps no conversation, so a `session` other than `Fresh` is refused. Its type is
    /// the agent's; `Unknown` when its kind is not known, which is reported.
    pub(super) fn agent_local(
        &mut self,
        sc: &mut Scope<'a>,
        name: &'a ast::Ident,
        call: &'a Expr,
        made: AgentCallee<'a>,
    ) -> Type {
        let kind = made.kind_name();
        let Some(found) = self.kind_schema(sc.file, DefKind::Agent, KindForm::Call, &kind) else {
            // Typed for their own consistency only, as a definition's are.
            for arg in made.args {
                self.expr(sc, &arg.value, Some(&Type::Unknown), VALUE);
            }
            return Type::Unknown;
        };
        let block = self.agent_as_block(sc.file, &name.name, &kind, &made);
        let kind = self.found_agent_kind(found.kind.clone());
        let reply = self.made_reply(sc.file, name.span, &made, kind.as_ref());
        let shown = self.text(sc.file, made.callee);
        let sig = agent_params(&found, self.program.agents);
        let bound = self.bind(sc, call.span, &sig, made.args, shown, Words::Agent);
        let arg = |name: &str| bound_arg(&sig, &bound.args, name);
        self.agent_tools(sc, shown, &found, arg, KindForm::Call);
        for (param, arg) in sig.params.iter().zip(&bound.args) {
            let Some(arg) = arg else {
                continue;
            };
            self.agent_arg_rules(sc, &found, &param.name, &arg.value);
            if param.name == "session" && !is_member(&arg.value, "Fresh") {
                self.keeps_no_conversation(sc.file, arg.value.span, &block);
            }
        }
        self.made_agents.insert((sc.file, name.span), block);
        kind.map_or(Type::Unknown, |kind| Type::Agent(kind, Box::new(reply)))
    }

    /// Reports `call`, a call that makes an agent where no `:=` local takes it (§9.1): an
    /// agent is known by its name. Its arguments are typed for their own
    /// consistency only, and it is `Unknown`, so nothing more is reported.
    pub(super) fn misplaced_agent(
        &mut self,
        sc: &mut Scope<'a>,
        call: &'a Expr,
        made: AgentCallee<'a>,
    ) -> Vec<Type> {
        let shown = self.text(sc.file, made.callee);
        self.push(
            sc.file,
            Diagnostic::error(
                call.span,
                format!("{shown}(…) makes an agent only as the value of a := local"),
            )
            .hint(format!("make it on a line of its own: a := {shown}(…)")),
        );
        for arg in made.args {
            self.expr(sc, &arg.value, Some(&Type::Unknown), VALUE);
        }
        vec![Type::Unknown]
    }

    /// Reports the conversation a local agent is asked to keep at `at` in `file`: a `session`
    /// other than `Fresh`, or a session key (§9.5). A conversation is kept under a declared
    /// agent's name, so the hint writes `block`, the block that declares the local's settings.
    pub(super) fn keeps_no_conversation(&mut self, file: FileId, at: Span, block: &str) {
        self.push(
            file,
            Diagnostic::error(at, "a local agent cannot keep a conversation")
                .hint(format!("declare it with ::, as in {block}")),
        );
    }

    /// Refuses agent `decl`'s block written as a local's value, `x := agent(kind) -> T { … }`,
    /// with the call that makes a local agent in its place: its kind's callee, its reply type
    /// in brackets and each setting as a named argument (§9.1). Its settings are not checked:
    /// the agent still declares its kind and reply type, so nothing that uses it is reported.
    fn local_agent_block(
        &mut self,
        sc: &Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
        kind: &'a QName,
    ) {
        let file = sc.file;
        let found = find_kind(self.resolved, self.opts.schemas, file, DefKind::Agent, kind).ok();
        let main = found.as_ref().and_then(|found| match &found.kind {
            ir::Kind::Plugin { install, kind } => self
                .opts
                .schemas
                .plugin(install)
                .filter(|schema| schema.main.as_deref() == Some(kind.as_str()))
                .map(|_| ()),
            ir::Kind::Agent(_) | ir::Kind::Builtin(_) => Some(()),
        });
        let callee = match kind.segments.as_slice() {
            [leaf, other] if main.is_none() => {
                format!("{}.{}{AGENT_CALL_SUFFIX}", leaf.name, other.name)
            }
            [leaf, ..] => format!("{}.{AGENT_CALL}", leaf.name),
            [] => return,
        };
        // The form ends at its kind's `)`, or at its reply type.
        let src = self.program.source(file).text();
        let close = src[kind.span.end..]
            .find(')')
            .map_or(kind.span.end, |at| kind.span.end + at + 1);
        let end = def.ret.as_ref().map_or(close, |ret| ret.span.end);
        let reply = def
            .ret
            .as_ref()
            .map_or_default(|ret| format!("[{}]", self.text(file, ret.span)));
        let settings = found.as_ref().map(|found| &found.schema.settings);
        // A body's `tools` is a kind's own tools, which its call gives in `allow`.
        let takes_allow = settings.is_some_and(|schema| schema.key("allow").is_some());
        let mut written: Vec<(&str, String)> = Vec::new();
        for setting in def.body.iter().flat_map(|body| &body.settings) {
            // A `tools` of strings is the kind's own tools; one of procs stays `tools`.
            let (key, tools) = match setting.key.name.as_str() {
                TOOLS if takes_allow && strings_written(&setting.value) => ("allow", true),
                key => (key, false),
            };
            let ty = settings
                .and_then(|schema| schema.key(key))
                .map(|key| &key.ty);
            let value = self.setting_as_arg(file, &setting.value, ty);
            match written
                .iter_mut()
                .find(|(k, _)| *k == key && key == "allow")
            {
                // One `~allow` holds both lists, the tools first.
                Some((_, first)) if tools => *first = joined_lists(&value, first),
                Some((_, first)) => *first = joined_lists(first, &value),
                None => written.push((key, value)),
            }
        }
        let args: Vec<String> = written
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        self.push(
            file,
            Diagnostic::error(
                Span::new(def.kind_span.start, end),
                format!("{LOCAL_AGENT_BLOCK}: {callee}(…)"),
            )
            .hint(format!(
                "write {} := {callee}{reply}({})",
                decl.name.name,
                args.join(", ")
            )),
        );
    }

    /// Whether `kind` is a compiled-in or declared agent kind `file` does not import, which
    /// the import check reports.
    fn agent_kind_unimported(&self, file: FileId, kind: &QName) -> bool {
        let first = kind.segments[0].name.as_str();
        self.resolved.files.get(&file).is_some_and(|scope| {
            let plugin = scope.plugins.contains_key(first);
            matches!(scope.std.agent_kind(first, plugin), Some((_, Some(_))))
        })
    }

    /// Refuses agent `decl` declared with `::` and made by its call, of a kind named `kind`,
    /// at the top level or in a block, with the block that declares it in its place (§9.1).
    /// The error sits on the callee and its brackets, the call's first line.
    fn constant_agent_call(
        &mut self,
        file: FileId,
        decl: &'a ast::Decl,
        def: &'a Definition,
        kind: &QName,
    ) {
        let Some(callee) = def.call.as_deref().and_then(ast::agent_callee) else {
            return;
        };
        let src = self.program.source(file).text();
        let end = callee.reply.map_or(callee.callee.end, |reply| {
            src[reply.span.end..]
                .find(']')
                .map_or(reply.span.end, |at| reply.span.end + at + 1)
        });
        let block = format!("{}({})", DefKind::Agent.as_str(), kind_text(kind));
        let written = self.agent_as_block(file, &decl.name.name, kind, &callee);
        self.push(
            file,
            Diagnostic::error(
                Span::new(callee.callee.start, end),
                format!("{CONSTANT_AGENT_CALL}: {block} {{ … }}"),
            )
            .hint(format!("write {written}")),
        );
    }

    /// The block that declares agent `name` with the settings of `callee`, a call of `found`
    /// named `kind`: `name :: agent(kind) -> T { k v; … }`, its reply type after `->` and each
    /// named argument as a setting, one line with the settings apart by `;`. A call with no
    /// named argument gives a block with no braces.
    fn agent_as_block(
        &self,
        file: FileId,
        name: &str,
        kind: &QName,
        callee: &AgentCallee<'_>,
    ) -> String {
        let block = format!("{}({})", DefKind::Agent.as_str(), kind_text(kind));
        let reply = callee
            .reply
            .map_or_default(|reply| format!(" -> {}", self.text(file, reply.span)));
        let settings: Vec<String> = callee
            .args
            .iter()
            .filter_map(|arg| {
                let key = arg.name.as_ref()?;
                Some(format!(
                    "{} {}",
                    key.name,
                    self.arg_as_setting(file, &arg.value)
                ))
            })
            .collect();
        let body = if settings.is_empty() {
            String::new()
        } else {
            format!(" {{ {} }}", settings.join("; "))
        };
        format!("{name} :: {block}{reply}{body}")
    }

    /// The setting an agent call's argument `value` is written as, for a key of type `ty`
    /// (§9.2), the reverse of [`Self::setting_as_arg`]: a list literal as its items apart by
    /// `,` and an empty one as `[ ]`, anything over more than one line as `…`, and the rest as
    /// written, an enum's member bare as the setting writes it too.
    fn arg_as_setting(&self, file: FileId, value: &Expr) -> String {
        let item = |expr: &Expr| -> String {
            let text = self.text(file, expr.span);
            if text.contains('\n') {
                "…".to_owned()
            } else {
                text.to_owned()
            }
        };
        match &value.kind {
            ExprKind::List(items) if items.is_empty() => "[ ]".to_owned(),
            ExprKind::List(items) => {
                let items: Vec<String> = items.iter().map(item).collect();
                items.join(", ")
            }
            _ => item(value),
        }
    }

    /// The argument an agent block's setting `value` is written as, for a key of type
    /// `ty` (§9.2): a bare comma list or a lone item of a list as a list literal, anything
    /// over more than one line or not a value as `…`, and the rest as written, an enum's
    /// member bare as the call writes it too.
    fn setting_as_arg(&self, file: FileId, value: &SettingValue, ty: Option<&ValueType>) -> String {
        let SettingValue::Expr(expr) = value else {
            return "…".to_owned();
        };
        let text = self.text(file, expr.span);
        if text.contains('\n') {
            return "…".to_owned();
        }
        let item = |expr: &Expr| -> String { self.text(file, expr.span).to_owned() };
        match (ty, &expr.kind) {
            (Some(ValueType::List(_)), ExprKind::List(items)) if !text.starts_with('[') => {
                let items: Vec<String> = items.iter().map(item).collect();
                format!("[ {} ]", items.join(", "))
            }
            // A constant that holds the list is the list.
            (Some(ValueType::List(_)), ExprKind::Name(name))
                if crate::naming::Case::Upper.fits(name) =>
            {
                text.to_owned()
            }
            (Some(ValueType::List(_)), kind) if !matches!(kind, ExprKind::List(_)) => {
                format!("[ {} ]", item(expr))
            }
            _ => item(expr),
        }
    }

    /// §9.6, §18.3: a skill no installed plugin supplies.
    fn skills(&mut self, sc: &Scope<'a>, skills: &'a Expr) {
        let items: Vec<(Span, Option<Value>)> = match &skills.kind {
            ExprKind::List(items) => items
                .iter()
                .map(|item| (item.span, self.load_value(sc, item)))
                .collect(),
            // A constant list, or one skill alone.
            _ => match self.load_value(sc, skills) {
                Some(Value::List(values)) => {
                    values.into_iter().map(|v| (skills.span, Some(v))).collect()
                }
                value => vec![(skills.span, value)],
            },
        };
        for (span, value) in items {
            let Some(Value::Str(name)) = value else {
                continue;
            };
            if self.opts.schemas.has_skill(&name) {
                continue;
            }
            self.push(
                sc.file,
                Diagnostic::warning(
                    Lint::UnknownSkill,
                    span,
                    format!("skill \"{name}\" is not provided by an installed plugin"),
                )
                .note("afkd doctor also looks in <work_dir>/.afkd/skills/ and the config directory's skills/"),
            );
        }
    }

    fn service(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
        body: &'a Body,
    ) {
        let Some(kind) = &def.arg else {
            return self.untyped_body(sc, body, Some(decl));
        };
        let Some(FoundKind {
            kind: found_kind,
            schema: found,
        }) = self.kind_schema(sc.file, DefKind::Service, KindForm::Definition, kind)
        else {
            return self.untyped_body(sc, body, Some(decl));
        };
        let written = kind_text(kind);
        // What the kind is, whatever the file imports its package as.
        let builtin = match found_kind {
            ir::Kind::Builtin(kind) => kind,
            ir::Kind::Agent(_) | ir::Kind::Plugin { .. } => String::new(),
        };
        let schema = schema::service(&found);
        let site = BodySite {
            what: format!("service({written})"),
            span: decl.name.span,
        };
        let service = Service {
            decl,
            kind,
            claims: found.claims,
        };
        let set = self.body(sc, body, &schema, &site, Some(service));

        if let Some(description) = expr_of(&set, "description") {
            if let Some(Value::Str(text)) = self.load_value(sc, description) {
                self.description(sc, description.span, &text);
            }
        }
        if let Some((instances, ceiling)) =
            expr_of(&set, "instances").and_then(|e| Some((e, self.pool_ceiling(sc, e)?)))
        {
            self.pool_instances(
                sc,
                instances,
                ceiling,
                &written,
                found.claims,
                expr_of(&set, "queue").map(lane_of),
            );
        }
        match builtin.as_str() {
            "webhook" => {
                if let Some(secret) = expr_of(&set, "secret") {
                    if let Some(Value::Str(text)) = self.load_value(sc, secret) {
                        if text.is_empty() {
                            // Word it as the trigger's own fault, which a checked config
                            // never reaches.
                            let fault = triggers::empty_webhook_secret(0);
                            let message = ConfigError::InvalidSetting {
                                kind: builtin.clone(),
                                key: fault.key,
                                line: fault.line,
                                problem: fault.problem,
                            }
                            .card_message();
                            self.push(
                                sc.file,
                                Diagnostic::error(secret.span, message).hint(format!(
                                    "set a random secret of at least {MIN_SECRET_LEN} characters"
                                )),
                            );
                        } else if text.chars().count() < MIN_SECRET_LEN {
                            self.push(
                                sc.file,
                                Diagnostic::warning(
                                    Lint::ShortWebhookSecret,
                                    secret.span,
                                    format!(
                                        "webhook secret is shorter than {MIN_SECRET_LEN} characters"
                                    ),
                                )
                                .note("the secret is the only credential the trigger has"),
                            );
                        }
                    }
                }
            }
            "interval" => {
                if let Some(every) = set.get("every") {
                    self.every(sc, &every.value);
                }
            }
            "monthly" => {
                // A list of days, or one day alone.
                let days: Vec<&Expr> = match expr_of(&set, "day") {
                    Some(Expr {
                        kind: ExprKind::List(days),
                        ..
                    }) => days.iter().collect(),
                    day => day.into_iter().collect(),
                };
                for day in days {
                    self.monthly_day(sc, day);
                }
            }
            _ => {}
        }
        if matches!(builtin.as_str(), "daily" | "hourly" | "monthly") {
            if let Some(timezone) = expr_of(&set, "timezone") {
                self.timezone(sc, timezone);
            }
        }
        if !builtin.is_empty() {
            self.trigger_formats(sc, &builtin, &set);
        }
        if let (Some(work_dir), Some(sandbox)) = (expr_of(&set, "work_dir"), expr_of(&set, "jail"))
        {
            self.work_dir_bound(sc, work_dir, sandbox);
        }
    }

    /// §12.1: 1 to 200 characters, none of them a control character.
    fn description(&mut self, sc: &Scope<'a>, span: Span, text: &str) {
        let n = text.chars().count();
        let diag = if n == 0 {
            Diagnostic::error(span, "description is empty")
                .hint("describe the service, or drop the setting")
        } else if n > MAX_DESCRIPTION_LEN {
            Diagnostic::error(
                span,
                format!(
                    "description is {n} characters long, over the {MAX_DESCRIPTION_LEN} allowed"
                ),
            )
        } else if let Some(c) = text.chars().find(|c| c.is_control()) {
            Diagnostic::error(
                span,
                format!(
                    "description holds the control character {}",
                    c.escape_debug()
                ),
            )
            .hint("remove it: a description is one line of text")
        } else {
            return;
        };
        self.push(sc.file, diag);
    }

    /// The ceiling of the pool `expr`, an `instances` value, asks for: the N of `n(N)` above
    /// 1, or the largest `n` count above 1 of an `on`. `None` for a value that is no pool,
    /// such as `n(1)` and an `each(LIST)`, which is a fixed copy per string, and for a count
    /// not known at load or out of range, which is an error of its own (§12.5).
    fn pool_ceiling(&self, sc: &Scope<'a>, expr: &Expr) -> Option<usize> {
        let above_one = |count: &Expr| match self.load_value(sc, count)? {
            Value::Int(n) => usize::try_from(n)
                .ok()
                .filter(|n| (2..=MAX_INSTANCES).contains(n)),
            _ => None,
        };
        match schema::instances_form(expr)? {
            schema::InstancesForm::N(count) => above_one(count),
            schema::InstancesForm::Each(_) => None,
            schema::InstancesForm::On(entries) => entries
                .iter()
                .filter_map(|entry| match schema::on_entry(&entry.value)? {
                    schema::InstancesForm::N(count) => above_one(count),
                    _ => None,
                })
                .max(),
        }
    }

    /// §12.5, §18.3: a pool of up to `ceiling` copies grows with claimed work, one copy per
    /// free slot.
    fn pool_instances(
        &mut self,
        sc: &Scope<'a>,
        instances: &'a Expr,
        ceiling: usize,
        kind: &str,
        claims: bool,
        queue: Option<&'a Expr>,
    ) {
        if !claims {
            self.push(
                sc.file,
                Diagnostic::warning(
                    Lint::InstancesPool,
                    instances.span,
                    format!(
                        "a pool of up to {ceiling} copies behind service({kind}) adds runs, \
                         not capacity"
                    ),
                )
                .note(format!(
                    "a pool grows with claimed work, and service({kind}) claims nothing"
                )),
            );
            return;
        }
        let Some(lane) = queue.and_then(|q| self.def_ref(sc, q)) else {
            return;
        };
        let (lane_file, lane_capacity) = self.lane_capacity(lane);
        if lane_capacity == Some(1) {
            let note = format!(
                "queue \"{}\" {} admits one run at a time",
                lane.name.name,
                self.at(lane_file, lane.name.span)
            );
            self.push(
                sc.file,
                Diagnostic::warning(
                    Lint::InstancesPool,
                    instances.span,
                    format!("a pool of up to {ceiling} copies on a lane of capacity 1 never grows"),
                )
                .note(note)
                .hint("give the lane more capacity, or write instances n(1)"),
            );
        }
    }

    /// Lane `lane`'s file and declared capacity, when known.
    fn lane_capacity(&self, lane: &'a ast::Decl) -> (FileId, Option<i64>) {
        let file = self.sites[&key(lane)].file;
        let ast::DeclValue::Def(def) = &lane.value else {
            return (file, None);
        };
        let capacity = def
            .body
            .iter()
            .flat_map(|b| &b.settings)
            .find(|s| s.key.name == "capacity");
        let Some(capacity) = capacity else {
            return (file, Some(1));
        };
        let SettingValue::Expr(value) = &capacity.value else {
            return (file, None);
        };
        let sc = Scope::new(file, Site::Setting);
        match self.load_value(&sc, value) {
            Some(Value::Int(n)) => (file, Some(n)),
            _ => (file, None),
        }
    }

    /// §13.1: a gap of 0s runs the service back to back. A range is judged by its low end,
    /// once the schema has found it well formed.
    fn every(&mut self, sc: &Scope<'a>, every: &'a SettingValue) {
        let (gap, ms) = match every {
            SettingValue::Expr(expr) => match self.load_value(sc, expr) {
                Some(Value::Duration(ms)) => (expr, ms),
                _ => return,
            },
            SettingValue::Jitter { lo, hi, .. } => {
                match (self.load_value(sc, lo), self.load_value(sc, hi)) {
                    (Some(Value::Duration(low)), Some(Value::Duration(high))) if low < high => {
                        (lo, low)
                    }
                    _ => return,
                }
            }
            _ => return,
        };
        self.positive(sc, "every", gap.span, ms);
    }

    /// §9.1, §13.1: `key`, a duration of `ms` written at `span`, is longer than 0s.
    fn positive(&mut self, sc: &Scope<'a>, key: &str, span: Span, ms: i64) {
        if ms <= 0 {
            self.push(
                sc.file,
                Diagnostic::error(span, format!("{key} must be longer than 0s"))
                    .hint("write a duration above 0s, such as 30m"),
            );
        }
    }

    /// §13.2-§13.4: a zone the host's database does not know would run the schedule in
    /// the system's zone. Names match ignoring ASCII case, as the runtime resolves them.
    fn timezone(&mut self, sc: &Scope<'a>, timezone: &'a Expr) {
        let Some(zones) = self.opts.schemas.time_zones() else {
            return;
        };
        let Some(Value::Str(name)) = self.load_value(sc, timezone) else {
            return;
        };
        if zones.iter().any(|zone| zone.eq_ignore_ascii_case(&name)) {
            return;
        }
        let names: Vec<&str> = zones.iter().map(String::as_str).collect();
        let hint = match nearest(&name, &names) {
            Some(zone) => format!("did you mean \"{zone}\"?"),
            None => "write an IANA zone name such as \"Europe/Oslo\", or drop the setting to use the system's zone".to_owned(),
        };
        self.push(
            sc.file,
            Diagnostic::error(
                timezone.span,
                format!("unknown timezone \"{}\"", name.escape_debug()),
            )
            .hint(hint),
        );
    }

    /// §13.2-§13.4, §13.6: the first bad time, minute, window or address of a `kind`
    /// trigger, in the words and order of the reader `afkd validate` builds it with. It
    /// judges a service only when each of those settings it writes is text known at load.
    fn trigger_formats(&mut self, sc: &Scope<'a>, kind: &str, set: &HashMap<&'a str, &'a Setting>) {
        let mut entries = Vec::new();
        for key in ["at", "between", "listen"] {
            let Some(expr) = expr_of(set, key) else {
                continue;
            };
            let atoms = match self.load_value(sc, expr) {
                Some(Value::Str(text)) => vec![text],
                Some(Value::List(items)) => {
                    let texts = items.into_iter().map(|item| match item {
                        Value::Str(text) => Some(text),
                        _ => None,
                    });
                    match texts.collect::<Option<Vec<_>>>() {
                        Some(texts) => texts,
                        None => return,
                    }
                }
                _ => return,
            };
            entries.push(SettingsEntry {
                key: key.to_owned(),
                line: 0,
                value: Some(atoms_value(atoms)),
                block: None,
            });
        }
        let Err(err) = triggers::check_formats(kind, &SettingsTree::from_entries(entries)) else {
            return;
        };
        let Some(setting) = set.get(err.key.as_str()) else {
            return;
        };
        let message = ConfigError::InvalidSetting {
            kind: kind.to_owned(),
            key: err.key,
            line: err.line,
            problem: err.problem,
        }
        .card_message();
        self.push(sc.file, Diagnostic::error(setting.value.span(), message));
    }

    /// §13.4, §18.3: a day some months skip.
    fn monthly_day(&mut self, sc: &Scope<'a>, day: &'a Expr) {
        // The plural of each of `WEEKDAY_TOKENS`, in its order.
        const PLURALS: [&str; 7] = [
            "Mondays",
            "Tuesdays",
            "Wednesdays",
            "Thursdays",
            "Fridays",
            "Saturdays",
            "Sundays",
        ];
        let message = match schema::written_word(day) {
            Some(word) => {
                let Some((_, days)) = word
                    .strip_prefix("Fifth_")
                    .and_then(|d| WEEKDAY_TOKENS.iter().zip(PLURALS).find(|(w, _)| **w == d))
                else {
                    return;
                };
                format!("{word} never runs in a month with only four {days}")
            }
            None => match self.load_value(sc, day) {
                Some(Value::Int(n @ 29..=31)) => {
                    format!("day {n} never runs in a month shorter than {n} days")
                }
                _ => return,
            },
        };
        self.push(
            sc.file,
            Diagnostic::warning(Lint::MonthlyDay, day.span, message)
                .note("such a month is skipped, not shifted to its last day")
                .hint("use Last or a Last_<Weekday> token for the end of every month"),
        );
    }

    /// §10.1, §18.3: a sandboxed service's `work_dir` under none of its sandbox's binds.
    fn work_dir_bound(&mut self, sc: &Scope<'a>, work_dir: &'a Expr, sandbox: &'a Expr) {
        let Some(Value::Str(dir)) = self.load_value(sc, work_dir) else {
            return;
        };
        let Some(jail) = self.def_ref(sc, sandbox) else {
            return;
        };
        let ast::DeclValue::Def(def) = &jail.value else {
            return;
        };
        let jail_file = self.sites[&key(jail)].file;
        // Past the load's read bound a constant read is refused, so binds loaded before then
        // are loaded again, once.
        if self.reads.is_past() && !self.binds_past {
            self.binds.clear();
            self.binds_past = true;
        }
        if !self.binds.contains_key(&key(jail)) {
            let binds = self.sandbox_binds(jail_file, def);
            self.binds.insert(key(jail), binds);
        }
        let Some(binds) = &self.binds[&key(jail)] else {
            return;
        };
        let trimmed = dir.trim_end_matches('/');
        let covered = binds.contains(trimmed)
            || trimmed
                .match_indices('/')
                .any(|(i, _)| binds.contains(&trimmed[..i]));
        if covered {
            return;
        }
        let note = format!(
            "jail \"{}\" is declared here {}",
            jail.name.name,
            self.at(jail_file, jail.name.span)
        );
        self.push(
            sc.file,
            Diagnostic::warning(
                Lint::WorkDirUnbound,
                work_dir.span,
                format!("work_dir \"{dir}\" is not under a path the jail binds"),
            )
            .note(note)
            .hint("bind work_dir in read_write or read_only, or move it under a bound path"),
        );
    }

    /// The paths sandbox `def`'s `read_only` and `read_write` bind, each without a trailing
    /// `/`, or `None` when one is not known at load (§10.1).
    fn sandbox_binds(&self, jail_file: FileId, def: &'a Definition) -> Option<HashSet<String>> {
        let jail_sc = Scope::new(jail_file, Site::Setting);
        let mut binds = HashSet::new();
        for setting in def.body.iter().flat_map(|b| &b.settings) {
            if !matches!(setting.key.name.as_str(), "read_only" | "read_write") {
                continue;
            }
            let SettingValue::Expr(value) = &setting.value else {
                return None;
            };
            // A listed scratch dir, which is bound per run anyway, never covers; a
            // constant list, or one path alone.
            let (items, spread) = match &value.kind {
                ExprKind::List(items) => (items.as_slice(), false),
                _ => (std::slice::from_ref(value), true),
            };
            for item in items.iter().filter(|item| !listed_scratch(item)) {
                let paths = match self.load_value(&jail_sc, item)? {
                    Value::List(paths) if spread => paths,
                    path => vec![path],
                };
                for path in paths {
                    if let Value::Str(path) = path {
                        binds.insert(path.trim_end_matches('/').to_owned());
                    }
                }
            }
        }
        Some(binds)
    }

    /// The definition a setting's value names: `lane`, `pkg.lane`.
    pub(super) fn def_ref(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
        match &expr.kind {
            ExprKind::Name(name) if sc.local(name).is_none() => {
                match self.lookup(sc.file, name, expr.span)? {
                    Target::Decl { decl, .. } => Some(decl),
                    _ => None,
                }
            }
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => match &base.kind {
                ExprKind::Name(name) if sc.local(name).is_none() => {
                    let Target::Package(pkg) = self.lookup(sc.file, name, base.span)? else {
                        return None;
                    };
                    let declared = self.resolved.packages.get(pkg)?.names.get(&member.name)?;
                    Some(declared.decl)
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The `daemon` block (§17.1).
    pub(super) fn daemon_settings(&mut self, sc: &mut Scope<'a>, daemon: &'a ast::Daemon) {
        let site = BodySite {
            what: "daemon".into(),
            span: Span::new(daemon.span.start, daemon.span.start + "daemon".len()),
        };
        let set = self.body(sc, &daemon.body, &schema::daemon(), &site, None);
        if let (Some(listen), false) = (set.get("listen"), set.contains_key("password")) {
            self.push(
                sc.file,
                Diagnostic::error(listen.key.span, "listen needs a password")
                    .hint("set password, or password nil to bind unauthenticated"),
            );
        }
        if let Some(password) = expr_of(&set, "password").filter(|e| super::is_nil(e)) {
            self.push(
                sc.file,
                Diagnostic::warning(
                    Lint::PasswordNil,
                    password.span,
                    "password nil binds the TCP endpoint unauthenticated",
                )
                .note("anyone who reaches the listen address controls afkd")
                .hint("restrict listen to a trusted address, or set a password"),
            );
        }
    }

    /// Kind `kind` of an `agent(…)`, an agent's call or a `service(…)` in `file`, named in form
    /// `form`, with its schema: a std package's kind, or a kind of a provider plugin the file
    /// imports. `None` when the kind is not one, which is reported here, each kind written as
    /// `form` writes it, or already by the resolver.
    pub(super) fn kind_schema(
        &mut self,
        file: FileId,
        role: DefKind,
        form: KindForm,
        kind: &QName,
    ) -> Option<FoundKind> {
        let fault = match find_kind(self.resolved, self.opts.schemas, file, role, kind) {
            Ok(found) => return Some(found),
            Err(fault) => fault,
        };
        let first = kind.segments[0].name.as_str();
        let what = role.as_str();
        // An agent's call's kind is written as its callee (§9.1).
        let written = match form {
            KindForm::Call => self.text(file, kind.span).to_owned(),
            KindForm::Definition => kind_text(kind),
        };
        let diag = match fault {
            KindFault::Reported => return None,
            KindFault::NoMain { install, kinds } => {
                let diag = Diagnostic::error(
                    kind.span,
                    format!("plugin {first} marks no main {what} kind"),
                );
                if kinds.is_empty() {
                    diag.note(format!("{install} provides no {what} kinds"))
                        .hint(format!(
                            "import a plugin that provides {} kind",
                            article(what)
                        ))
                } else {
                    let named: Vec<String> = kinds
                        .iter()
                        .map(|k| kind_written(role, form, first, Some(k)))
                        .collect();
                    diag.hint(format!("name one of its kinds: {}", named.join(", ")))
                }
            }
            KindFault::Main => Diagnostic::error(
                kind.span,
                format!("{written} is the main kind of plugin {first}"),
            )
            .hint(format!("write {}", kind_written(role, form, first, None))),
            KindFault::OtherRole => {
                let (other, verb) = match (role, form) {
                    (DefKind::Agent, _) => (DefKind::Service, "declare"),
                    (_, KindForm::Call) => (DefKind::Agent, "make"),
                    (_, KindForm::Definition) => (DefKind::Agent, "declare"),
                };
                let other_kind = kind.segments.get(1).map(|k| k.name.as_str());
                Diagnostic::error(
                    kind.span,
                    format!(
                        "{written} is {} kind, not {} kind",
                        article(other.as_str()),
                        article(what)
                    ),
                )
                .hint(format!(
                    "{verb} {} of it: {}",
                    article(other.as_str()),
                    kind_written(other, form, first, other_kind)
                ))
            }
            KindFault::Unknown { install, kinds } => {
                let names: Vec<String> = kinds
                    .iter()
                    .map(|k| kind_spelled(role, form, first, k.as_deref()))
                    .collect();
                unknown_plugin_kind(kind.span, &written, &names, &install, what)
            }
        };
        self.push(file, diag);
        None
    }

    /// The locals slot `key` declares for its `written` parameters against `sig`, the
    /// signature trigger kind `kind` gives it (§12.6): each typed by the kind. The slot
    /// names every parameter in order; one may leave out its type, which is then the
    /// kind's, and one that writes a type must write the kind's. The first fault is
    /// reported, with the head to write. A run written into a slot run before the run is
    /// that fault, and takes no place in the signature, so the rest of the head still lines
    /// up.
    pub(super) fn slot_params(
        &mut self,
        file: FileId,
        key: &Key,
        sig: &SlotSig,
        written: &'a ast::Slot,
        kind: Option<&str>,
    ) -> Vec<Local<'a>> {
        let name = key.name.as_str();
        let under = kind.map_or_else(String::new, |kind| format!(" under service({kind})"));
        let mut locals = Vec::new();
        let mut fault = None;
        let mut given_params = sig.params.iter();
        for param in &written.params {
            let found = param.ty.as_ref().map(|ty| {
                self.written_type_faults(file, ty);
                self.written_type(file, ty)
            });
            if sig.timing == Timing::PreRun && found == Some(Type::Run) {
                fault.get_or_insert_with(|| {
                    Diagnostic::error(
                        param.span,
                        format!("{name}{under} takes no run: it runs before any run exists"),
                    )
                });
                if param.name.name != "_" {
                    locals.push(param_local(&param.name, Type::Unknown));
                }
                continue;
            }
            let Some(given) = given_params.next() else {
                fault.get_or_insert_with(|| {
                    if sig.timing == Timing::Base {
                        Diagnostic::error(
                            param.span,
                            format!("too many parameters: {name} gives none"),
                        )
                        .note("on_start and on_stop are not part of a run")
                    } else {
                        // A struct's proc field takes what its callers pass (§5.3).
                        let verb = match sig.timing {
                            Timing::Called => "takes",
                            _ => "gives",
                        };
                        Diagnostic::error(
                            param.span,
                            format!("too many parameters: {name}{under} {verb} {}", sig.shown()),
                        )
                    }
                });
                break;
            };
            // Judge only a written type: one left out is the kind's.
            if let (Some(ty), Some(found)) = (&param.ty, found) {
                let unknown = found == Type::Unknown || given.ty == Type::Unknown;
                if !unknown && found != given.ty {
                    fault.get_or_insert_with(|| {
                        let message = format!(
                            "parameter \"{}\" of {name} is {}{under}, not {found}",
                            param.name.name, given.ty
                        );
                        Diagnostic::error(ty.span, message)
                    });
                }
            }
            if param.name.name != "_" {
                locals.push(param_local(&param.name, given.ty.clone()));
            }
        }
        let missing = given_params.as_slice();
        if !missing.is_empty() {
            fault.get_or_insert_with(|| {
                let names: Vec<String> =
                    missing.iter().map(|p| format!("\"{}\"", p.name)).collect();
                let names: Vec<&str> = names.iter().map(String::as_str).collect();
                let noun = if names.len() == 1 {
                    "parameter"
                } else {
                    "parameters"
                };
                Diagnostic::error(
                    written.params_span,
                    format!("{name}{under} is missing {noun} {}", and_list(&names)),
                )
            });
        }
        if let Some(diag) = fault {
            self.push(file, diag.hint(format!("write {}", sig.head(name))));
        }
        locals
    }

    /// Proc `decl`, named at `expr` of `file` as the code of slot `key`, against `sig`, the
    /// signature trigger kind `kind` or a struct constant's field type gives it (§12.6, §5.3):
    /// its type must fit the slot's, the same parameter types in order, none named-only, and
    /// the same returns, the names free.
    pub(super) fn named_slot(
        &mut self,
        file: FileId,
        key: &Key,
        sig: &SlotSig,
        kind: Option<&str>,
        decl: &'a ast::Decl,
        expr: &Expr,
    ) {
        let want = Arc::new(ProcSig {
            params: sig
                .params
                .iter()
                .map(|p| ProcParam {
                    name: p.name.clone(),
                    ty: p.ty.clone(),
                    mutable: false,
                    named_only: false,
                    optional: false,
                })
                .collect(),
            rets: sig.rets.clone(),
        });
        let found = self.proc_type(decl);
        let name = key.name.as_str();
        // A proc with type parameters reads them off the slot's signature (§8.7).
        let (instance, missing) = if decl.type_params().is_empty() {
            (Arc::clone(&found), Vec::new())
        } else {
            self.generic_slot(file, expr, decl, &want)
        };
        if instance.fits(&want) {
            if !missing.is_empty() {
                self.unread_in_slot(file, expr, name, &missing);
            }
            return;
        }
        let under = kind.map_or_else(String::new, |kind| format!(" under service({kind})"));
        let site = &self.sites[&super::key(decl)];
        let note = format!(
            "{} is declared here {}",
            self.text(file, expr.span),
            self.at(site.file, decl.name.span)
        );
        self.push(
            file,
            Diagnostic::error(expr.span, format!("{name}{under} is {want}, found {found}"))
                .note(note)
                .hint(format!("write {}", sig.head(name))),
        );
    }

    /// `expr`'s value, when known at load: literals, negated literals, interpolated
    /// strings, constants, `pkg.NAME`, `env.get(…)`, `nil` when it is unset, a call a
    /// setting makes at load (§5.3), and a `??` whose left side is known.
    pub(super) fn load_value(&self, sc: &Scope<'a>, expr: &Expr) -> Option<Value> {
        consts::load_time_value(expr, &|expr| self.load_leaf(sc, expr))
    }

    /// The value of `expr` that is not built from literals: `env.get(…)`, a constant,
    /// `pkg.NAME`, or what a call the resolver ran at load gave. A check that only types
    /// reads no variable, and finds no constant's value nor any call's.
    fn load_leaf(&self, sc: &Scope<'a>, expr: &Expr) -> Option<Value> {
        Some(match &expr.kind {
            ExprKind::Call { .. }
                if self.resolved.load_calls.contains_key(&(sc.file, expr.span)) =>
            {
                self.resolved.load_calls[&(sc.file, expr.span)].clone()
            }
            ExprKind::Call { callee, args } if self.is_env_get(sc, callee) => {
                let [arg] = args.as_slice() else {
                    return None;
                };
                if !self.opts.evaluation.computes() {
                    return None;
                }
                let Value::Str(name) = self.load_value(sc, &arg.value)? else {
                    return None;
                };
                (self.opts.env)(&name).map_or(Value::Nil, Value::Str)
            }
            ExprKind::Name(name) if sc.local(name).is_none() => {
                match self.lookup(sc.file, name, expr.span)? {
                    // A load past its read bound copies no more (§4.1).
                    Target::Decl { .. } if self.reads.is_past() => return None,
                    Target::Decl { decl, .. } => self.const_value(decl)?.clone(),
                    _ => return None,
                }
            }
            ExprKind::Field { .. } => {
                let (root, members) = flatten(expr);
                let ExprKind::Name(name) = &root.kind else {
                    return None;
                };
                let ([(member, _)], None) = (members.as_slice(), sc.local(name)) else {
                    return None;
                };
                match self.lookup(sc.file, name, root.span)? {
                    Target::Package(_) if self.reads.is_past() => return None,
                    Target::Package(pkg) => {
                        let names = &self.resolved.packages.get(pkg)?.names;
                        names.get(&member_key(member))?.value.clone()?
                    }
                    _ => return None,
                }
            }
            _ => return None,
        })
    }

    /// Constant `decl`'s value, when it evaluated.
    pub(super) fn const_value(&self, decl: &ast::Decl) -> Option<&'a Value> {
        self.const_entry(decl).map(|(value, _)| value)
    }

    /// Constant or instance `decl`'s value, when it evaluated, and its size (§4.1).
    pub(super) fn const_entry(&self, decl: &ast::Decl) -> Option<(&'a Value, Size)> {
        let site = self.sites.get(&key(decl))?;
        let resolved: &'a Resolved<'a> = self.resolved;
        // A local one's (§4.4).
        if let Some(local) = resolved.local(site.file, decl) {
            return Some((local.value.as_ref()?, local.size));
        }
        let declared = resolved
            .packages
            .get(site.pkg)?
            .names
            .get(&decl.name.name)
            .filter(|declared| std::ptr::eq(declared.decl, decl))?;
        Some((declared.value.as_ref()?, declared.size))
    }

    /// The package `file` belongs to.
    pub(super) fn file_pkg(&self, file: FileId) -> Option<&'a str> {
        self.program
            .packages
            .iter()
            .find(|(_, p)| p.files.iter().any(|f| f.id == file))
            .map(|(name, _)| name.as_str())
    }

    /// §9.4, §13.8, §18.1: an agent whose `session` is `Per_Item`, used by code a
    /// script's `main` or a slot of a service whose trigger claims nothing reaches,
    /// directly or through other procs. A name passed as a compiled-in kind's
    /// `session` agent is no use (§7.5). Each is reported once, noting the script's
    /// `main` first, then the first such service.
    pub(super) fn reach(&mut self) {
        let mut graph: HashMap<Owner, Vec<Node>> = HashMap::new();
        for Edge { from, to, .. } in &self.calls {
            let targets = self.targets(to);
            graph.entry(*from).or_default().extend(targets);
        }
        let main = self
            .entry_main()
            .filter(|_| self.program.script)
            .map(|(entry, decl)| {
                let root = Owner::Code(Node::Proc(key(decl)));
                (
                    root,
                    Root::Main {
                        file: entry.id,
                        decl,
                    },
                )
            });
        let slots = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| !slot.claims)
            .map(|(i, slot)| (Owner::Slot(i), Root::Slot(slot)));
        let mut reported: HashSet<(FileId, usize)> = HashSet::new();
        let mut diags = Vec::new();
        for (root, claimless) in main.into_iter().chain(slots) {
            let mut owners: HashSet<Owner> = HashSet::from([root]);
            let mut queue = vec![root];
            while let Some(owner) = queue.pop() {
                for &to in graph.get(&owner).into_iter().flatten() {
                    if owners.insert(Owner::Code(to)) {
                        queue.push(Owner::Code(to));
                    }
                }
            }
            for (owner, agent, _) in &self.agent_refs {
                if !owners.contains(owner) {
                    continue;
                }
                let Some(per_item) = self.agent_per_item.get(agent) else {
                    continue;
                };
                if !reported.insert((per_item.file, per_item.span.start)) {
                    continue;
                }
                let agent_name = &self.sites[agent].decl.name.name;
                let (note, hint) = match claimless {
                    Root::Main { file, decl } => (
                        format!(
                            "agent \"{agent_name}\" is used by the script's main {}, and a script claims nothing",
                            self.at(file, decl.name.span)
                        ),
                        match &per_item.session {
                            Some(session) => {
                                format!("write session=Shared, or make a session with {session}(…)")
                            }
                            None => "write session=Shared".to_owned(),
                        },
                    ),
                    Root::Slot(slot) => (
                        format!(
                            "agent \"{agent_name}\" is used by service \"{}\" {}, and service({}) claims nothing",
                            slot.service.name.name,
                            self.at(slot.file, slot.service.name.span),
                            slot.kind
                        ),
                        "drop session=Per_Item, or use the agent only under a claiming trigger"
                            .to_owned(),
                    ),
                };
                let diag = Diagnostic::error(
                    per_item.span,
                    "session=Per_Item needs a trigger that claims work",
                )
                .note(note)
                .hint(hint);
                diags.push((per_item.file, diag));
            }
        }
        for (file, diag) in diags {
            self.push(file, diag);
        }
    }

    /// §8.2: an agent or session call that a slot of a service with no `jail`, or a script's
    /// `main`, reaches with no jail in force, directly or through procs, is refused: an agent
    /// runs unconfined only when the config says so (`jail unconfined`, `jailed unconfined`).
    /// Only the calls of a proc by name are followed, and only those made outside a `jailed`
    /// block. Not judged at load: an inline proc's body, which may run inside a `jailed`
    /// through a proc value; a call through a proc value, which is not followed; and a
    /// struct constant's proc field, which only a proc value reaches. Each call is reported
    /// once, noting the script's `main` first, then the first slot that reaches it.
    pub(super) fn unconfined_agents(&mut self) {
        let mut graph: HashMap<Owner, Vec<Node>> = HashMap::new();
        for Edge { from, to, jailed } in &self.calls {
            if let (false, To::Node(node)) = (jailed, to) {
                graph.entry(*from).or_default().push(*node);
            }
        }
        let main = self
            .entry_main()
            .filter(|_| self.program.script)
            .map(|(entry, decl)| {
                let root = Owner::Code(Node::Proc(key(decl)));
                (
                    root,
                    Root::Main {
                        file: entry.id,
                        decl,
                    },
                )
            });
        let slots = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| setting_of(slot.service, "jail").is_none())
            .map(|(i, slot)| (Owner::Slot(i), Root::Slot(slot)));
        let mut reported: HashSet<(FileId, usize)> = HashSet::new();
        let mut diags = Vec::new();
        for (root, from) in main.into_iter().chain(slots) {
            let mut owners: HashSet<Owner> = HashSet::from([root]);
            let mut queue = vec![root];
            while let Some(owner) = queue.pop() {
                for &to in graph.get(&owner).into_iter().flatten() {
                    if owners.insert(Owner::Code(to)) {
                        queue.push(Owner::Code(to));
                    }
                }
            }
            let sends = self
                .agent_sends
                .iter()
                .filter(|send| !send.jailed && owners.contains(&send.owner));
            for AgentSend { file, span, .. } in sends {
                if !reported.insert((*file, span.start)) {
                    continue;
                }
                let (note, hint) = match from {
                    Root::Main { file, decl } => (
                        format!(
                            "reached from the script's main {}",
                            self.at(file, decl.name.span)
                        ),
                        "put `jailed unconfined { … }`, or another jail, around the call",
                    ),
                    Root::Slot(slot) => (
                        format!(
                            "reached from slot \"{}\" of service \"{}\" {}",
                            slot.key,
                            slot.service.name.name,
                            self.at(slot.file, slot.service.name.span)
                        ),
                        "`jail unconfined`, or `jailed …` around the call",
                    ),
                };
                let diag = Diagnostic::error(
                    *span,
                    "an agent runs unconfined only when the config says so",
                )
                .note(note)
                .hint(hint);
                diags.push((*file, diag));
            }
        }
        for (file, diag) in diags {
            self.push(file, diag);
        }
    }

    /// §16.4: each installed companion's and provider's config file against its manifest's
    /// schema. A file that does not parse is not read, and is not judged again.
    pub(super) fn plugin_configs(&mut self) {
        let program = self.program;
        let entry = program
            .packages
            .get("main")
            .and_then(|p| p.files.first())
            .map(|f| f.id);
        for plugin in self
            .opts
            .installed
            .iter()
            .filter(|p| matches!(p.shape, PluginShape::Companion | PluginShape::Provider))
        {
            let name = &plugin.name;
            let schema = self
                .opts
                .schemas
                .plugin(name)
                .and_then(|p| p.config.as_ref());
            let config = program.plugin_configs.get(name);
            let unparsed = config.is_some_and(|file| {
                file.diagnostics
                    .iter()
                    .any(|d| d.severity == crate::diag::Severity::Error)
            });
            if unparsed {
                continue;
            }
            match (config, schema) {
                (Some(file), None) => {
                    if let Some(id) = file.file {
                        self.push(
                            id,
                            Diagnostic::warning(
                                Lint::UnreadFile,
                                Span::default(),
                                format!("plugin {name} has no config schema, so this file is ignored"),
                            )
                            .hint("delete the file, or check the plugin's docs for where its settings go"),
                        );
                    }
                }
                (Some(file), Some(schema)) => {
                    let Some(id) = file.file else {
                        continue;
                    };
                    let site = BodySite {
                        what: format!("plugin {name}"),
                        span: Span::default(),
                    };
                    // A check that only types reads no variable.
                    let env = self.opts.evaluation.computes().then_some(self.opts.env);
                    for diagnostic in check_file(file, schema, &site, env) {
                        self.diags.push(FileDiagnostic {
                            file: id,
                            diagnostic,
                        });
                    }
                }
                (None, Some(schema)) => {
                    let Some(entry) = entry else {
                        continue;
                    };
                    let path = program.plugin_config_paths.get(name).map(|p| {
                        p.strip_prefix(&program.root)
                            .unwrap_or(p)
                            .display()
                            .to_string()
                    });
                    for key in schema.keys.iter().filter(|k| k.required) {
                        let mut diag = Diagnostic::error(
                            Span::default(),
                            format!(
                                "missing required setting \"{}\" for plugin {name}, which has no config file",
                                key.name
                            ),
                        );
                        if let Some(path) = &path {
                            diag = diag.hint(format!("create {path} and set {} there", key.name));
                        }
                        self.push(entry, diag);
                    }
                }
                (None, None) => {}
            }
        }
    }
}

/// A kind [`find_kind`] found: what the IR calls it, and its schema.
pub(crate) struct FoundKind {
    pub(crate) kind: ir::Kind,
    pub(crate) schema: KindSchema,
}

/// Why [`find_kind`] found no kind.
pub(crate) enum KindFault {
    /// The resolver, the loader or the import check reported it: a compiled-in kind with
    /// more segments, or a plugin not imported, not installed, not a provider or without
    /// a proto 2 manifest.
    Reported,
    /// `K(leaf)` of a plugin that marks no main kind of the role; `kinds` are its kinds.
    NoMain { install: String, kinds: Vec<String> },
    /// `K(leaf.main)`, the main kind spelled out.
    Main,
    /// A kind of the other role: `service(leaf.worker)`.
    OtherRole,
    /// No such kind; `kinds` are the role's kinds, `None` for the main one.
    Unknown {
        install: String,
        kinds: Vec<Option<String>>,
    },
}

/// Kind `kind` of a call that makes an agent (`role` [`DefKind::Agent`]) or a `service(…)` in
/// `file`: an agent kind of an `ai` package or a service kind of a `svc` one (§9.2,
/// §13), by its canonical name whatever the file imports the package as, or a kind of a
/// provider plugin the file imports (§16.3), with its schema. The checker reports a fault; the
/// IR builder only runs on a program with none.
pub(crate) fn find_kind(
    resolved: &Resolved<'_>,
    schemas: &dyn Schemas,
    file: FileId,
    role: DefKind,
    kind: &QName,
) -> Result<FoundKind, KindFault> {
    let first = kind.segments[0].name.as_str();
    let scope = resolved.files.get(&file).ok_or(KindFault::Reported)?;
    let plugin = scope.plugins.contains_key(first);
    let builtin = match role {
        DefKind::Agent => scope.std.agent_kind(first, plugin).map(|(decl, _)| {
            Some(FoundKind {
                kind: ir::Kind::Agent(decl),
                schema: KindSchema {
                    settings: decl.schema(),
                    ..KindSchema::default()
                },
            })
        }),
        _ => scope.std.service_kind(first, plugin).map(|(builtin, _)| {
            schema::trigger(builtin).map(|schema| FoundKind {
                kind: ir::Kind::Builtin(builtin.to_owned()),
                schema,
            })
        }),
    };
    if let Some(found) = builtin {
        // A compiled-in or declared kind with more segments is the resolver's.
        if kind.segments.len() > 1 {
            return Err(KindFault::Reported);
        }
        return found.ok_or(KindFault::Reported);
    }
    // Not imported, not installed, or not a provider: the resolver's or the loader's.
    // No schema: the import check's.
    let plugin = scope
        .plugins
        .get(first)
        .filter(|plugin| plugin.shape == Some(PluginShape::Provider))
        .ok_or(KindFault::Reported)?;
    let install = plugin.install.clone();
    let manifest = schemas.plugin(&install).ok_or(KindFault::Reported)?;
    let worker = role == DefKind::Agent;
    let (kinds, others) = if worker {
        (&manifest.workers, &manifest.triggers)
    } else {
        (&manifest.triggers, &manifest.workers)
    };
    let main = manifest.main.as_deref().filter(|m| kinds.contains_key(*m));
    let found = |name: &str| FoundKind {
        kind: ir::Kind::Plugin {
            install: install.clone(),
            kind: name.to_owned(),
        },
        schema: schema::plugin_kind(&kinds[name], worker),
    };
    let named = || -> Vec<Option<String>> {
        kinds
            .keys()
            .map(|k| (Some(k.as_str()) != main).then(|| k.clone()))
            .collect()
    };
    match kind.segments.as_slice() {
        [_] => match main {
            Some(main) => Ok(found(main)),
            None => Err(KindFault::NoMain {
                install: install.clone(),
                kinds: kinds.keys().cloned().collect(),
            }),
        },
        [_, second] => {
            let k = second.name.as_str();
            if Some(k) == main {
                Err(KindFault::Main)
            } else if kinds.contains_key(k) {
                Ok(found(k))
            } else if others.contains_key(k) {
                Err(KindFault::OtherRole)
            } else {
                Err(KindFault::Unknown {
                    install: install.clone(),
                    kinds: named(),
                })
            }
        }
        _ => Err(KindFault::Unknown {
            install: install.clone(),
            kinds: named(),
        }),
    }
}

/// `unknown K kind "written"`, with the nearest of the plugin's kinds `names`, each as
/// it is written.
fn unknown_plugin_kind(
    span: Span,
    written: &str,
    names: &[String],
    install: &str,
    what: &str,
) -> Diagnostic {
    let diag = Diagnostic::error(span, format!("unknown {what} kind \"{written}\""));
    if names.is_empty() {
        return diag
            .note(format!("plugin {install} provides no {what} kinds"))
            .hint(format!(
                "import a plugin that provides {} kind",
                article(what)
            ));
    }
    let spellings: Vec<&str> = names.iter().map(String::as_str).collect();
    match nearest(written, &spellings) {
        Some(near) => diag.hint(format!("did you mean \"{near}\"?")),
        None => diag.hint(format!("write one of {}", schema::or_list(names))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each parameter of `sig` as `(name, type, named only, presence)`.
    fn shown(sig: &Signature) -> Vec<(String, String, bool, Presence)> {
        sig.params
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    p.ty.ty().to_string(),
                    p.named_only,
                    p.presence,
                )
            })
            .collect()
    }

    fn builtin(kind: &str) -> FoundKind {
        let decl = agent::find(agent::fixture(), kind).expect("a fixture agent kind");
        FoundKind {
            kind: ir::Kind::Agent(decl),
            schema: KindSchema {
                settings: decl.schema(),
                ..KindSchema::default()
            },
        }
    }

    #[test]
    fn an_agents_arguments_are_its_kinds_settings_by_name() {
        use Presence::{Default, Optional, Required};
        let strings = "list[str]".to_owned();
        let claude = agent_params(&builtin("claude"), agent::fixture());
        assert_eq!(
            shown(&claude),
            [
                ("timeout", "duration".to_owned(), true, Default),
                ("skills", strings.clone(), true, Default),
                (
                    "session",
                    "enum { Fresh, Per_Item, Shared }".to_owned(),
                    true,
                    Default
                ),
                ("model", "str".to_owned(), true, Optional),
                ("effort", "claude.Effort".to_owned(), true, Optional),
                (
                    "permission_mode",
                    "enum { Accept_Edits, Auto, Bypass_Permissions, Dont_Ask, Manual, Plan }"
                        .to_owned(),
                    true,
                    Optional
                ),
                ("allow", strings.clone(), true, Optional),
                ("deny", strings.clone(), true, Optional),
                ("tools", Type::Unknown.to_string(), true, Default),
            ]
            .map(|(name, ty, named, presence)| (name.to_owned(), ty, named, presence)),
            "claude.agent's arguments, in its schema's order, then the procs it calls"
        );
        assert!(
            matches!(claude.params.last().map(|p| &p.ty), Some(ParamTy::Tools)),
            "claude.agent takes procs as tools"
        );
        let other = claude.other.expect("claude notes codex's parameters");
        assert_eq!(other.whose, "a parameter of codex.agent");
        assert_eq!(
            other.params,
            ["timeout", "skills", "session", "model", "effort"]
        );

        let codex = agent_params(&builtin("codex"), agent::fixture());
        let effort = codex.params.iter().find(|p| p.name == "effort");
        assert_eq!(
            effort.map(|p| p.ty.ty().to_string()).as_deref(),
            Some("codex.Effort"),
            "codex's effort is its own enum"
        );
        assert!(
            matches!(codex.params.last().map(|p| &p.ty), Some(ParamTy::Tools)),
            "codex.agent takes procs as tools"
        );
        assert_eq!(
            codex.other.map(|o| o.whose).as_deref(),
            Some("a parameter of claude.agent")
        );

        // A plugin's worker kind: afkd's three settings, then its manifest's, a required one
        // required; no effort enum of a compiled-in kind and no other kind to note.
        let manifest = KindSchema {
            settings: Schema::new(vec![
                Key::new("tier", ValueType::words(&["Small", "Large"])),
                Key::new("budget", ValueType::Int { min: 1, max: 100 }).required(),
                Key::new("effort", ValueType::words(&["Quick", "Deep"])),
            ]),
            ..KindSchema::default()
        };
        let plugin = agent_params(
            &FoundKind {
                kind: ir::Kind::Plugin {
                    install: "@test/scribe".to_owned(),
                    kind: "deep".to_owned(),
                },
                schema: schema::plugin_kind(&manifest, true),
            },
            agent::fixture(),
        );
        assert_eq!(
            shown(&plugin)[3..],
            [
                ("tier", "enum { Small, Large }", true, Optional),
                ("budget", "int", true, Required),
                ("effort", "enum { Quick, Deep }", true, Optional),
            ]
            .map(|(name, ty, named, presence)| (
                name.to_owned(),
                ty.to_owned(),
                named,
                presence
            )),
            "a plugin kind's arguments follow afkd's three"
        );
        assert!(plugin.other.is_none(), "a plugin kind has no other kind");
    }
}
