//! The checker's half of the settings checks (lang-v2 §9-§13, §16.3, §16.4, §17.1,
//! §18.2, §18.3): which schema each body is checked against, and the rules that need
//! the rest of the program.
//!
//! [`schema::check_body`] runs every body-local rule through [`CheckerCx`], which types
//! values with the checker, evaluates them with [`Checker::load_value`] and walks code
//! slots as code, with the parameters their signatures give (§12.6). What is left here
//! needs more than one body: a plugin's kinds, looked up through the file's imports
//! (§16.3); a service's lane and sandbox; which service reaches which proc and agent, for
//! `session per_claim` (§9.4); and the companions' config files (§16.4).
//!
//! Decisions the spec leaves to the checker:
//! - **Load-time values** for value checks are literals, negated literals, interpolated
//!   strings, constants, `pkg.NAME`, `env.get(…)`, and a `??` whose left side is known.
//!   Anything else is unknown, and its value checks are skipped.
//! - **An agent used by a service** is one named anywhere in code the service's slots
//!   reach. `session per_claim` on it under a service whose trigger claims nothing is an
//!   error at the word, once.
//! - **Plugin kinds** (§16.3): `K(leaf)` is the plugin's main kind of the role, and
//!   `K(leaf.kind)` any other. A provider whose manifest has no schema (a proto 1 one)
//!   is an error at each import of it, and has no kinds.
//! - **An invalid agent `timeout`** is one that is not a duration, or is not above `0s`.
//! - **Monthly warnings follow v1**: days 29 to 31, and `fifth_<mon…sun>`, but not
//!   `fifth_weekday` or any `last` token (ADR-0078).
//! - **A weak webhook `secret`** is a known one shorter than
//!   [`MIN_SECRET_LEN`](schema::MIN_SECRET_LEN) characters (ADR-0055).
//! - **`instances auto`** warns under a trigger that claims nothing, and on a lane of one
//!   slot; a paused lane has its own warning only.
//! - **A sandboxed `work_dir`** is judged only when it and every bind are known, a listed
//!   `run.scratch_dir` aside (it is bound anyway): a path covers itself and what is under
//!   it.
//! - **An unresolved skill** is a known name no bundled or installed plugin skill has;
//!   `afkd doctor` still looks in the project's and the config directory's skills.

use std::collections::{HashMap, HashSet};

use super::{
    and_list, key, param_local, terminates, Checker, Code, FieldKind, Local, Node, Owner,
    SchemaFieldOf, Scope, Site, Slot, Why, VALUE,
};
use crate::ast::{
    self, BinaryOp, Block, Body, DefKind, Definition, Expr, ExprKind, Member, QName, Setting,
    SettingValue, StrPart, Trivia, UnaryOp,
};
use crate::collection;
use crate::consts::{Size, Value};
use crate::diag::{Diagnostic, Span};
use crate::float::Float;
use crate::ir;
use crate::package::{FileDiagnostic, FileId, PluginShape};
use crate::resolve::{flatten, member_key, Resolved, Target};
use crate::schema::{
    self, check_body, check_file, listed_scratch, BodySite, Key, KindSchema, MapKeys, Schema,
    Schemas, SettingsCx, SlotParam, SlotSig, Timing, ValueType, MAX_DESCRIPTION_LEN,
    MAX_ICON_WIDTH, MIN_SECRET_LEN,
};
use crate::suggest::nearest;
use crate::types::{kind_text, show_types, ParamTy, Type};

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

/// [`SettingsCx`] for a definition's, an instance's or the `daemon` block's body.
struct CheckerCx<'c, 'a> {
    checker: &'c mut Checker<'a>,
    sc: &'c mut Scope<'a>,
    service: Option<Service<'a>>,
    /// The instance whose body it is (§5.11), whose slots are code of their own.
    instance: Option<&'a ast::Decl>,
}

impl<'a> SettingsCx<'a> for CheckerCx<'_, 'a> {
    fn ty(&mut self, expr: &'a Expr, expected: Option<&Type>) -> Type {
        // An instance's fields are its value, whose reads the evaluator counted (§4.1).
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
        self.push(collection::not_a_value(span, ns, name));
        true
    }

    fn mismatch(&mut self, expr: &'a Expr, key: &Key, want: &Type, found: &Type) {
        let takes = key.ty.ty().unwrap_or_else(|| want.clone());
        let why = Why::Setting {
            key: &key.name,
            takes: &takes,
        };
        self.checker.mismatch(self.sc, expr, want, found, why);
    }

    fn near(&self, name: &str, ty: &ValueType) -> Option<String> {
        let kind = match ty {
            ValueType::Sandbox => DefKind::Sandbox,
            ValueType::Queue => DefKind::Queue,
            _ => return self.checker.near_name(self.sc, name),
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
        let kind = self.service.map(|s| kind_text(s.kind));
        let params = match written {
            Some(written) => {
                self.checker
                    .slot_params(self.sc.file, key, sig, written, kind.as_deref())
            }
            // Reported as a slot missing its parentheses; its unknown names are Unknown.
            None => Vec::new(),
        };
        let code = Code::Slot {
            service: self.service.map(|s| s.decl),
            slot,
            runless: matches!(sig.timing, Timing::Base | Timing::PreRun),
            no_parens: written.is_none(),
        };
        self.checker.in_code(self.sc, Site::Code, code, |this, sc| {
            sc.frames.push(params);
            this.block(sc, block);
            sc.frames.pop();
        });
    }

    fn untyped(&mut self, value: &'a SettingValue) {
        let running = self.service.map(|s| s.decl);
        self.checker.untyped(self.sc, value, running);
    }

    fn at(&self, span: Span) -> String {
        self.checker.at(self.sc.file, span)
    }

    fn text(&self, span: Span) -> String {
        self.checker.text(self.sc.file, span).to_string()
    }

    fn push(&mut self, diagnostic: Diagnostic) {
        self.checker.push(self.sc.file, diagnostic);
    }
}

impl<'a> CheckerCx<'_, 'a> {
    /// Schema slot `key` of `instance`, its statements `block`, written as `written`, or
    /// without its parentheses, which is reported (§5.11): walked as a proc's body is,
    /// with the parameters its schema gives, and when it returns a value, on every path.
    fn called(
        &mut self,
        instance: &'a ast::Decl,
        key: &Key,
        sig: &SlotSig,
        written: Option<&'a ast::Slot>,
        block: &'a Block,
    ) {
        let ast::DeclValue::Instance(decl) = &instance.value else {
            return;
        };
        let index = decl
            .body
            .settings
            .iter()
            .position(|setting| match &setting.value {
                SettingValue::Slot(slot) => std::ptr::eq(&slot.body, block),
                SettingValue::Block(body) => std::ptr::eq(body, block),
                _ => false,
            });
        let Some(index) = index else {
            return;
        };
        let params = match written {
            Some(written) => self
                .checker
                .slot_params(self.sc.file, key, sig, written, None),
            // Reported as a slot missing its parentheses; its unknown names are Unknown.
            None => Vec::new(),
        };
        let code = Code::Called {
            instance,
            slot: index,
            rets: sig.rets.clone(),
        };
        self.checker.in_code(self.sc, Site::Code, code, |this, sc| {
            sc.frames.push(params);
            this.block(sc, block);
            sc.frames.pop();
        });
        // An unknown return type is the resolver's.
        let rets = &sig.rets;
        // An unclosed slot has no end to point at, and is the parser's error.
        let reaches_end = block.closed && !terminates(block);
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

/// `setting`'s value, when it is an expression.
fn expr_of<'a>(set: &HashMap<&'a str, &'a Setting>, key: &str) -> Option<&'a Expr> {
    match &set.get(key)?.value {
        SettingValue::Expr(expr) => Some(expr),
        _ => None,
    }
}

/// The settings schema an instance of a schema with `fields` is checked against
/// (§5.11): a value field required when it has no default and is not a `T?`, a slot
/// required when it returns a value, and a field whose type did not read neither
/// required nor typed (§18.1). Defaults are the evaluator's, not the check's.
fn user_schema(fields: &[SchemaFieldOf<'_>]) -> Schema {
    let keys = fields
        .iter()
        .map(|f| {
            let (ty, required) = match &f.kind {
                FieldKind::Slot(sig) => {
                    let params = sig
                        .params
                        .iter()
                        .map(|p| match &p.ty {
                            ParamTy::Is(ty) => SlotParam::new(&p.name, ty.clone()),
                            _ => SlotParam::new(&p.name, Type::Unknown),
                        })
                        .collect();
                    let required = !sig.rets.is_empty();
                    let sig = SlotSig::new(Timing::Called, params).returning(sig.rets.clone());
                    (ValueType::Slot(sig), required)
                }
                FieldKind::Value(_) if unread(f.field) => (ValueType::Unread, false),
                FieldKind::Value(ty) => (
                    field_value_type(ty),
                    f.field.default.is_none() && !ty.is_optional(),
                ),
            };
            Key {
                name: f.field.name.name.clone(),
                ty,
                required,
                jitter: false,
                default: None,
            }
        })
        .collect();
    Schema::new(keys)
}

/// Whether schema field `field`'s written type, or its `T?`'s `T`, did not read
/// (§18.1): what an instance sets it to, or leaves out, is already explained.
fn unread(field: &ast::SchemaField) -> bool {
    let Some(ty) = &field.ty else {
        return false;
    };
    match &ty.kind {
        ast::TypeKind::Optional(inner) => inner.kind == ast::TypeKind::Error,
        kind => *kind == ast::TypeKind::Error,
    }
}

/// What a schema field of type `ty` takes in an instance's body: a list's items as
/// their type takes them, a user enum's members as bare words (§4.3, §5.2), a
/// `list[T]?`, `map[T]?` or enum `E?` as nil or what the non-optional type takes
/// (§5.11), anything else as a value of the type.
fn field_value_type(ty: &Type) -> ValueType {
    match ty {
        Type::List(item) => ValueType::list(field_value_type(item)),
        Type::Map(item) => ValueType::Map(Box::new(field_value_type(item)), MapKeys::Any),
        Type::Enum(e) if e.name.is_some() => ValueType::Enum(e.members.clone()),
        Type::Optional(inner) => match field_value_type(inner) {
            ValueType::Typed(_) => ValueType::Typed(ty.clone()),
            shaped => ValueType::Optional(Box::new(shaped), ty.clone()),
        },
        ty => ValueType::Typed(ty.clone()),
    }
}

/// Whether `expr` is bare word `word`.
fn is_word(expr: &Expr, word: &str) -> bool {
    matches!(&expr.kind, ExprKind::Name(name) if name == word)
}

impl<'a> Checker<'a> {
    // --- Bodies -----------------------------------------------------------------------

    /// Checks `body` against `schema` through [`CheckerCx`].
    fn body(
        &mut self,
        sc: &mut Scope<'a>,
        body: &'a Body,
        schema: &Schema,
        site: &BodySite<'_>,
        service: Option<Service<'a>>,
    ) -> HashMap<&'a str, &'a Setting> {
        let mut cx = CheckerCx {
            checker: self,
            sc,
            service,
            instance: None,
        };
        check_body(&mut cx, body, schema, site)
    }

    /// An instance's body against its schema (§5.11): a value field as its type takes
    /// it, a slot as code, and every rule of a settings body.
    pub(super) fn instance_settings(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        instance: &'a ast::InstanceDecl,
    ) {
        let ty = self.instance_type(decl, instance);
        let (Some(fields), Type::Schema { pkg, name }) = (self.schema_fields(&ty), &ty) else {
            // A header naming no schema, which the resolver reports.
            return self.untyped_body(sc, &instance.body, None);
        };
        self.instances
            .entry((pkg.clone(), name.clone()))
            .or_default()
            .push(key(decl));
        let schema = user_schema(&fields);
        let site = BodySite {
            what: format!("instance of {}", kind_text(&instance.schema)),
            span: decl.name.span,
            other: None,
        };
        let mut cx = CheckerCx {
            checker: self,
            sc,
            service: None,
            instance: Some(decl),
        };
        check_body(&mut cx, &instance.body, &schema, &site);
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
            DefKind::Agent => self.agent(sc, decl, def, body),
            DefKind::Service => self.service(sc, decl, def, body),
        }
    }

    fn queue(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let site = BodySite {
            what: "queue".into(),
            span: decl.name.span,
            other: None,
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
                    capacity.span,
                    format!("queue \"{name}\" is paused at capacity 0"),
                )
                .note("every run on it waits until the lane gets capacity")
                .hint("give it capacity, or open it at run time with daemon.set_capacity"),
            );
        }
    }

    fn sandbox(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let name = &decl.name;
        let site = BodySite {
            what: "sandbox".into(),
            span: name.span,
            other: None,
        };
        let set = self.body(sc, body, &schema::sandbox(), &site, None);
        let binds = ["read_only", "read_write"].map(|k| set.contains_key(k));
        if !set.contains_key("network") && binds == [false, false] {
            self.push(
                sc.file,
                Diagnostic::error(
                    name.span,
                    format!(
                        "sandbox \"{}\" sets none of network, read_only and read_write",
                        name.name
                    ),
                )
                .hint("set at least one of them"),
            );
        }
    }

    fn agent(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        def: &'a Definition,
        body: &'a Body,
    ) {
        let Some(kind) = &def.arg else {
            return self.untyped_body(sc, body, None);
        };
        let Some(FoundKind {
            kind: found_kind,
            schema: found,
        }) = self.kind_schema(sc.file, DefKind::Agent, kind)
        else {
            return self.untyped_body(sc, body, None);
        };
        let written = kind_text(kind);
        // A compiled-in kind, under whatever name the file imports it as, notes a key the
        // other compiled-in kind has.
        let other = match &found_kind {
            ir::Kind::Builtin(k) if k == "claude" => Some("codex"),
            ir::Kind::Builtin(k) if k == "codex" => Some("claude"),
            _ => None,
        }
        .and_then(|k| Some((k, schema::agent(k)?)));
        let site = BodySite {
            what: format!("agent({written})"),
            span: decl.name.span,
            other: other.as_ref().map(|(k, s)| (*k, s)),
        };
        let set = self.body(sc, body, &found.settings, &site, None);
        if let Some(timeout) = expr_of(&set, "timeout") {
            if let Some(Value::Duration(ms)) = self.load_value(sc, timeout) {
                if ms <= 0 {
                    self.push(
                        sc.file,
                        Diagnostic::error(timeout.span, "timeout must be longer than 0s")
                            .hint("write a duration above 0s, such as 30m"),
                    );
                }
            }
        }
        if let Some(skills) = expr_of(&set, "skills") {
            self.skills(sc, skills);
        }
        if let Some(session) = expr_of(&set, "session").filter(|e| is_word(e, "per_claim")) {
            self.agent_per_claim
                .insert(key(decl), (sc.file, session.span));
        }
    }

    /// §9.6, §18.3: a skill no bundled or installed plugin skill has.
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
                    span,
                    format!("skill \"{name}\" is not bundled or provided by an installed plugin"),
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
        }) = self.kind_schema(sc.file, DefKind::Service, kind)
        else {
            return self.untyped_body(sc, body, Some(decl));
        };
        let written = kind_text(kind);
        // What the kind is, whatever the file imports its package as.
        let builtin = match found_kind {
            ir::Kind::Builtin(kind) => kind,
            ir::Kind::Plugin { .. } => String::new(),
        };
        let schema = schema::service(&found);
        let site = BodySite {
            what: format!("service({written})"),
            span: decl.name.span,
            other: None,
        };
        let service = Service {
            decl,
            kind,
            claims: found.claims,
        };
        let set = self.body(sc, body, &schema, &site, Some(service));

        if let (Some(priority), false) = (set.get("priority"), set.contains_key("queue")) {
            self.push(
                sc.file,
                Diagnostic::error(priority.key.span, "priority needs a queue")
                    .hint("add queue <lane>: priority orders the runs waiting on a lane"),
            );
        }
        if let Some(description) = expr_of(&set, "description") {
            if let Some(Value::Str(text)) = self.load_value(sc, description) {
                self.description(sc, description.span, &text);
            }
        }
        if let Some(icon) = expr_of(&set, "icon") {
            if let Some(Value::Str(text)) = self.load_value(sc, icon) {
                self.icon(sc, icon.span, &text);
            }
        }
        if let Some(instances) = expr_of(&set, "instances").filter(|e| is_word(e, "auto")) {
            self.auto_instances(
                sc,
                instances,
                &written,
                found.claims,
                expr_of(&set, "queue"),
            );
        }
        match builtin.as_str() {
            "webhook" => {
                if let Some(secret) = expr_of(&set, "secret") {
                    if let Some(Value::Str(text)) = self.load_value(sc, secret) {
                        if text.chars().count() < MIN_SECRET_LEN {
                            self.push(
                                sc.file,
                                Diagnostic::warning(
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
        if let (Some(work_dir), Some(sandbox)) =
            (expr_of(&set, "work_dir"), expr_of(&set, "sandbox"))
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

    /// §12.1: 1 to 8 display cells, none of them a control character.
    fn icon(&mut self, sc: &Scope<'a>, span: Span, text: &str) {
        use unicode_width::UnicodeWidthStr;
        let diag = if text.is_empty() {
            Diagnostic::error(span, "icon is empty")
                .hint("write an emoji or a short word, or drop the setting")
        } else if let Some(c) = text.chars().find(|c| c.is_control()) {
            Diagnostic::error(
                span,
                format!("icon holds the control character {}", c.escape_debug()),
            )
        } else if text.width() > MAX_ICON_WIDTH {
            Diagnostic::error(
                span,
                format!(
                    "icon is {} cells wide, over the {MAX_ICON_WIDTH} allowed",
                    text.width()
                ),
            )
        } else {
            return;
        };
        self.push(sc.file, diag);
    }

    /// §12.5, §18.3: `instances auto` grows with claimed work, one copy per free slot.
    fn auto_instances(
        &mut self,
        sc: &Scope<'a>,
        instances: &'a Expr,
        kind: &str,
        claims: bool,
        queue: Option<&'a Expr>,
    ) {
        if !claims {
            self.push(
                sc.file,
                Diagnostic::warning(
                    instances.span,
                    format!("instances auto behind service({kind}) adds runs, not capacity"),
                )
                .note(format!(
                    "an auto pool grows with claimed work, and service({kind}) claims nothing"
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
                    instances.span,
                    "instances auto on a lane of capacity 1 never grows",
                )
                .note(note)
                .hint("give the lane more capacity, or drop instances auto"),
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
        if ms <= 0 {
            self.push(
                sc.file,
                Diagnostic::error(gap.span, "every must be longer than 0s")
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
            None => "write an IANA zone name such as \"Europe/Oslo\", or drop the setting to use the system's zone".to_string(),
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

    /// §13.4, §18.3: a day some months skip.
    fn monthly_day(&mut self, sc: &Scope<'a>, day: &'a Expr) {
        const WEEKDAYS: [(&str, &str); 7] = [
            ("mon", "Mondays"),
            ("tue", "Tuesdays"),
            ("wed", "Wednesdays"),
            ("thu", "Thursdays"),
            ("fri", "Fridays"),
            ("sat", "Saturdays"),
            ("sun", "Sundays"),
        ];
        let message = match &day.kind {
            ExprKind::Name(word) => {
                let Some((_, days)) = word
                    .strip_prefix("fifth_")
                    .and_then(|d| WEEKDAYS.iter().find(|(w, _)| *w == d))
                else {
                    return;
                };
                format!("{word} never runs in a month with only four {days}")
            }
            _ => match self.load_value(sc, day) {
                Some(Value::Int(n @ 29..=31)) => {
                    format!("day {n} never runs in a month shorter than {n} days")
                }
                _ => return,
            },
        };
        self.push(
            sc.file,
            Diagnostic::warning(day.span, message)
                .note("such a month is skipped, not shifted to its last day")
                .hint("use last or a last_<weekday> token for the end of every month"),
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
            "sandbox \"{}\" is declared here {}",
            jail.name.name,
            self.at(jail_file, jail.name.span)
        );
        self.push(
            sc.file,
            Diagnostic::warning(
                work_dir.span,
                format!("work_dir \"{dir}\" is not under a path the sandbox binds"),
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
                        binds.insert(path.trim_end_matches('/').to_string());
                    }
                }
            }
        }
        Some(binds)
    }

    /// The definition a setting's value names: `lane`, `pkg.lane`.
    fn def_ref(&self, sc: &Scope<'a>, expr: &Expr) -> Option<&'a ast::Decl> {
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
            other: None,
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
                    password.span,
                    "password nil binds the TCP endpoint unauthenticated",
                )
                .note("anyone who reaches the listen address controls afkd")
                .hint("restrict listen to a trusted address, or set a password"),
            );
        }
    }

    // --- Kinds (§4.2, §9.2, §13, §16.3) -----------------------------------------------

    /// Kind `kind` of an `agent(…)` or `service(…)` in `file`, with its schema: a
    /// std package's kind, or a kind of a provider plugin the file imports. `None` when the
    /// kind is not one, which is reported here or already by the resolver.
    pub(super) fn kind_schema(
        &mut self,
        file: FileId,
        role: DefKind,
        kind: &QName,
    ) -> Option<FoundKind> {
        let fault = match find_kind(self.resolved, self.opts.schemas, file, role, kind) {
            Ok(found) => return Some(found),
            Err(KindFault::Reported) => return None,
            Err(fault) => fault,
        };
        let first = kind.segments[0].name.as_str();
        let what = role.as_str();
        let written = kind_text(kind);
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
                        .map(|k| format!("{what}({first}.{k})"))
                        .collect();
                    diag.hint(format!("name one of its kinds: {}", named.join(", ")))
                }
            }
            KindFault::Main => Diagnostic::error(
                kind.span,
                format!("{written} is the main kind of plugin {first}"),
            )
            .hint(format!("write {what}({first})")),
            KindFault::OtherRole => {
                let other_what = if role == DefKind::Agent {
                    "service"
                } else {
                    "agent"
                };
                Diagnostic::error(
                    kind.span,
                    format!(
                        "{written} is {} kind, not {} kind",
                        article(other_what),
                        article(what)
                    ),
                )
                .hint(format!(
                    "declare {} of it: {other_what}({written})",
                    article(other_what)
                ))
            }
            KindFault::Unknown { install, names } => {
                unknown_plugin_kind(kind.span, &written, &names, &install, what)
            }
        };
        self.push(file, diag);
        None
    }

    /// The locals slot `key` declares for its `written` parameters against `sig`, the
    /// signature trigger kind `kind` gives it (§12.6): each typed by the kind. The slot
    /// must write the whole signature, every parameter in order with the kind's type; the
    /// first fault is reported, with the signature to write. A run written into a slot run
    /// before the run is that fault, and takes no place in the signature, so the rest of
    /// the head still lines up.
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
                self.plugin_types(file, ty);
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
                        // A schema's slot takes what its callers pass (§5.11).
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
            match (&param.ty, found) {
                (Some(ty), Some(found)) => {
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
                _ => {
                    fault.get_or_insert_with(|| {
                        let message = format!(
                            "parameter \"{}\" of {name}{under} has no type",
                            param.name.name
                        );
                        Diagnostic::error(param.span, message)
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

    // --- Values -------------------------------------------------------------------------

    /// `expr`'s value, when known at load: literals, negated literals, interpolated
    /// strings, constants, `pkg.NAME`, `env.get(…)`, `nil` when it is unset, and a `??`
    /// whose left side is known.
    pub(super) fn load_value(&self, sc: &Scope<'a>, expr: &Expr) -> Option<Value> {
        let expr = super::strip_parens(expr);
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
                        StrPart::Interp(inner) => {
                            text.push_str(&self.load_value(sc, inner)?.interp_text()?);
                        }
                    }
                }
                Value::Str(text)
            }
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => match self.load_value(sc, operand)? {
                Value::Int(n) => Value::Int(n.checked_neg()?),
                Value::Float(n) => Value::Float(Float::new(-n.get())?),
                Value::Duration(ms) => Value::Duration(ms.checked_neg()?),
                _ => return None,
            },
            ExprKind::List(items) => Value::List(
                items
                    .iter()
                    .map(|item| self.load_value(sc, item))
                    .collect::<Option<_>>()?,
            ),
            ExprKind::Map(entries) => Value::Map(
                entries
                    .iter()
                    .map(|e| Some((e.key.name.clone(), self.load_value(sc, &e.value)?)))
                    .collect::<Option<_>>()?,
            ),
            ExprKind::Call { callee, args } if self.is_env_get(sc, callee) => {
                let [arg] = args.as_slice() else {
                    return None;
                };
                let Value::Str(name) = self.load_value(sc, &arg.value)? else {
                    return None;
                };
                (self.opts.env)(&name).map_or(Value::Nil, Value::Str)
            }
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => match self.load_value(sc, lhs)? {
                Value::Nil => self.load_value(sc, rhs)?,
                value => value,
            },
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
        let resolved: &'a crate::resolve::Resolved<'a> = self.resolved;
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

    // --- After the walk -----------------------------------------------------------------

    /// §9.4, §13.8: an agent whose `session` is `per_claim`, used by code a slot of a
    /// service whose trigger claims nothing reaches, directly or through other procs.
    /// Each is reported once, noting the first such service.
    pub(super) fn reach(&mut self) {
        let mut graph: HashMap<Owner, Vec<Node>> = HashMap::new();
        for (from, to) in &self.calls {
            let targets = self.targets(to);
            graph.entry(*from).or_default().extend(targets);
        }
        let mut reported: HashSet<(FileId, usize)> = HashSet::new();
        let mut diags = Vec::new();
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.claims {
                continue;
            }
            let mut owners: HashSet<Owner> = HashSet::from([Owner::Slot(i)]);
            let mut queue = vec![Owner::Slot(i)];
            while let Some(owner) = queue.pop() {
                for &to in graph.get(&owner).into_iter().flatten() {
                    if owners.insert(Owner::Code(to)) {
                        queue.push(Owner::Code(to));
                    }
                }
            }
            let service = &slot.service.name;
            for (owner, agent) in &self.agent_refs {
                if !owners.contains(owner) {
                    continue;
                }
                let Some(&(file, span)) = self.agent_per_claim.get(agent) else {
                    continue;
                };
                if !reported.insert((file, span.start)) {
                    continue;
                }
                let agent_name = &self.sites[agent].decl.name.name;
                let diag = Diagnostic::error(span, "session per_claim needs a trigger that claims work")
                    .note(format!(
                        "agent \"{agent_name}\" is used by service \"{}\" {}, and service({}) claims nothing",
                        service.name,
                        self.at(slot.file, service.span),
                        slot.kind
                    ))
                    .hint("drop session per_claim, or use the agent only under a claiming trigger");
                diags.push((file, diag));
            }
        }
        for (file, diag) in diags {
            self.push(file, diag);
        }
    }

    /// §16.1, §16.3: each import of a provider plugin whose manifest has no schema, a
    /// proto 1 one, so the file can use none of it. An import the resolver refused binds
    /// nothing, and is not reported again.
    pub(super) fn plugin_imports(&mut self) {
        let program = self.program;
        let files = program.packages.values().flat_map(|p| &p.files);
        for (file, import) in files.flat_map(|f| f.imports.plugins.iter().map(|i| (f.id, i))) {
            let name = &import.name;
            let bound = self
                .resolved
                .files
                .get(&file)
                .is_some_and(|scope| scope.plugins.values().any(|p| &p.install == name));
            if !bound {
                continue;
            }
            let provider = self
                .opts
                .installed
                .iter()
                .any(|p| &p.name == name && p.shape == PluginShape::Provider);
            if provider && self.opts.schemas.plugin(name).is_none() {
                self.push(
                    file,
                    Diagnostic::error(
                        import.span,
                        format!("plugin \"{name}\" has no proto 2 manifest"),
                    )
                    .note(
                        "a v2 config reads a plugin's kinds and actions from its proto 2 manifest",
                    )
                    .hint(format!("`afkd update {name}` once its author ships one")),
                );
            }
        }
    }

    /// §16.4: each installed companion's config file against its manifest's schema. A
    /// file that does not parse is not read, and is not judged again.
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
            .filter(|p| p.shape == PluginShape::Companion)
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
                        other: None,
                    };
                    for diagnostic in check_file(file, schema, &site, self.opts.env) {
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
                    let path = plugin.config_path().map(|p| {
                        p.strip_prefix(&program.root)
                            .unwrap_or(&p)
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
    /// No such kind; `names` are the role's kinds as written.
    Unknown { install: String, names: Vec<String> },
}

/// Kind `kind` of an `agent(…)` (`role` [`DefKind::Agent`]) or `service(…)` in `file`: an
/// agent kind of a `vendor` package or a service kind of a `core` one (§9.2, §13), by its
/// canonical name whatever the file imports the package as, or a kind of a provider
/// plugin the file imports (§16.3), with its schema. The checker reports a fault; the IR
/// builder only runs on a program with none.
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
        DefKind::Agent => scope.std.agent_kind(first, plugin),
        _ => scope.std.service_kind(first, plugin),
    }
    .map(|(kind, _)| kind);
    if let Some(builtin) = builtin {
        // A compiled-in kind with more segments is the resolver's.
        if kind.segments.len() > 1 {
            return Err(KindFault::Reported);
        }
        let schema = match role {
            DefKind::Agent => schema::agent(builtin).map(|settings| KindSchema {
                settings,
                ..KindSchema::default()
            }),
            _ => schema::trigger(builtin),
        };
        return schema
            .map(|schema| FoundKind {
                kind: ir::Kind::Builtin(builtin.to_string()),
                schema,
            })
            .ok_or(KindFault::Reported);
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
            kind: name.to_string(),
        },
        schema: schema::plugin_kind(&kinds[name], worker),
    };
    let spelled = || -> Vec<String> {
        kinds
            .keys()
            .map(|k| {
                if Some(k.as_str()) == main {
                    first.to_string()
                } else {
                    format!("{first}.{k}")
                }
            })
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
                    names: spelled(),
                })
            }
        }
        _ => Err(KindFault::Unknown {
            install: install.clone(),
            names: spelled(),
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

/// `a` or `an` before `word`.
fn article(word: &str) -> String {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        format!("an {word}")
    } else {
        format!("a {word}")
    }
}
