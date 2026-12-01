//! Which top-level declarations and imports a name reaches (`unused-declaration` and
//! `unused-import`, §16.4). The code walk records each name it resolves, with its locals in
//! scope; this module holds what it records ([`Resolver::name_top`], [`Resolver::name_import`])
//! and the sweep of what the walk skips. A constant's value and a field's default are
//! evaluated lazily, which can short-circuit, so the walk does not resolve them: the sweep
//! names every name in them by syntax, with no scope to tell a local from a top-level name.
//! No local takes a name the package or an import holds (§12.6), so a name it reads there
//! is the package's, but for a local that a refused declaration still bound.

use crate::ast::{
    self, Block, Body, DeclValue, Else, Expr, ExprKind, ForIter, ForStmt, IfStmt, MatchStmt,
    ParallelBody, PlaceKind, QName, SettingValue, ShellLine, Stmt, StmtKind, Type, TypeKind,
};
use crate::package::FileId;
use crate::parser;

use super::{flatten, member_key, BodyHeader, Resolver, Target};

impl<'p> Resolver<'p, '_> {
    /// Records that top-level declaration `name` of package `pkg` is named, unless the
    /// declaration being walked is that one: a use only inside its own body does not count.
    pub(super) fn name_top(&mut self, pkg: &'p str, name: &'p str) {
        if self.owner != Some((pkg, name)) {
            self.named.insert((pkg, name));
        }
    }

    /// Records that `file` names the import it binds as `binding`.
    pub(super) fn name_import(&mut self, file: FileId, binding: &str) {
        self.imports_named.insert((file, binding.to_owned()));
    }

    /// Records what `name`, read in `file` where it means `target`, names: a top-level
    /// declaration, or the import that binds it. A local definition names neither.
    pub(super) fn name_target(&mut self, file: FileId, name: &str, target: Target<'p>) {
        match target {
            Target::Decl { pkg, decl } => {
                if self.local_def(name).is_none() {
                    self.name_top(pkg, &decl.name.name);
                }
            }
            Target::Package(_) | Target::Plugin | Target::Std(_) => self.name_import(file, name),
            Target::Prelude(_) | Target::BuiltinJail | Target::Unknown => {}
        }
    }

    /// Records what `name`, a type or a struct literal written in `file`, names: `Repo`, or
    /// `shared.Repo` with the import of `shared`, or `afkd.Run` with the import of `afkd`.
    pub(super) fn name_written(&mut self, file: FileId, name: &QName) {
        let [first, rest @ ..] = name.segments.as_slice() else {
            return;
        };
        // A one-word name is recorded once for each file and owner, where no local definition
        // is in scope.
        let word = rest.is_empty() && self.written_memo_holds();
        if word
            && self
                .written
                .named
                .get(&file)
                .is_some_and(|named| named.contains(first.name.as_str()))
        {
            return;
        }
        let Some(target) = self.lookup(file, &first.name) else {
            return;
        };
        if word {
            self.written
                .named
                .entry(file)
                .or_default()
                .insert(first.name.clone());
        }
        self.name_target(file, &first.name, target);
        if let (Target::Package(pkg), [ty, ..]) = (target, rest) {
            self.name_member(file, pkg, &ty.name);
        }
    }

    /// Records the name `member` of package `pkg`, read in `file`, as named.
    fn name_member(&mut self, file: FileId, pkg: &'p str, member: &str) {
        if let Some(decl) = self.member_top(file, pkg, member).map(|top| top.decl) {
            self.name_top(pkg, &decl.name.name);
        }
    }

    /// Names every name in what the code walk leaves unresolved: each top-level constant's
    /// value and constant struct body, each struct's field defaults, and the same of each
    /// local definition, with the scope and owner it was declared in.
    pub(super) fn name_by_syntax(&mut self) {
        let tops: Vec<_> = self
            .tables
            .iter()
            .flat_map(|(&pkg, table)| {
                table
                    .iter()
                    .map(move |(&name, top)| (pkg, name, top.file, top.decl))
            })
            .collect();
        for (pkg, name, file, decl) in tops {
            self.owner = Some((pkg, name));
            self.name_values(file, decl);
        }
        for id in 0..self.locals.len() {
            let site = &self.locals[id];
            let (decl, file, scope, owner) = (site.decl, site.file, site.scope, site.owner);
            self.scope = Some(scope);
            self.owner = owner;
            self.name_values(file, decl);
        }
        self.owner = None;
        self.scope = None;
    }

    /// The names in the values `decl` holds that the walk skips: a constant's, a
    /// constant struct body's, and a struct's field defaults.
    fn name_values(&mut self, file: FileId, decl: &ast::Decl) {
        match &decl.value {
            DeclValue::Const(value) => self.name_expr(file, value),
            DeclValue::StructBody(body) => {
                if self.struct_body(file, body) == BodyHeader::Constant {
                    self.name_body(file, &body.body);
                }
            }
            DeclValue::Struct(of) => {
                for default in of.fields.iter().filter_map(|f| f.default.as_ref()) {
                    self.name_expr(file, default);
                }
            }
            DeclValue::Def(_) | DeclValue::Proc(_) | DeclValue::Enum(_) | DeclValue::Alias(_) => {}
        }
    }

    /// Every name in declaration `decl`, one written in a block.
    fn name_decl(&mut self, file: FileId, decl: &ast::Decl) {
        match &decl.value {
            DeclValue::Const(value) => self.name_expr(file, value),
            DeclValue::Def(def) => {
                if let Some(kind) = &def.arg {
                    self.name_written(file, kind);
                }
                if let Some(ty) = &def.ret {
                    self.name_type(file, ty);
                }
                for arg in def.args() {
                    self.name_expr(file, &arg.value);
                }
                if let Some(body) = &def.body {
                    self.name_body(file, body);
                }
            }
            DeclValue::Proc(proc) => self.name_proc(file, proc),
            DeclValue::Struct(of) => {
                for field in &of.fields {
                    if let Some(ty) = &field.ty {
                        self.name_type(file, ty);
                    }
                    if let Some(default) = &field.default {
                        self.name_expr(file, default);
                    }
                }
            }
            DeclValue::Enum(of) => {
                for member in &of.members {
                    for value in &member.values {
                        self.name_type(file, &value.ty);
                    }
                }
            }
            DeclValue::StructBody(body) => {
                self.name_written(file, &body.header);
                self.name_body(file, &body.body);
            }
            DeclValue::Alias(alias) => self.name_type(file, &alias.ty),
        }
    }

    /// Every name in a settings body.
    fn name_body(&mut self, file: FileId, body: &Body) {
        for setting in &body.settings {
            match &setting.value {
                SettingValue::Expr(value) => self.name_expr(file, value),
                SettingValue::Jitter { lo, hi, .. } => {
                    self.name_expr(file, lo);
                    self.name_expr(file, hi);
                }
                SettingValue::Block(block) => self.name_block(file, block),
                SettingValue::Slot(slot) => {
                    for ty in slot.params.iter().filter_map(|p| p.ty.as_ref()) {
                        self.name_type(file, ty);
                    }
                    self.name_block(file, &slot.body);
                }
                SettingValue::Body(body) => self.name_body(file, body),
            }
        }
    }

    /// Every name in a proc written in an expression or declared: its parameters' types and
    /// defaults, its return types and its body.
    pub(super) fn name_proc(&mut self, file: FileId, proc: &ast::Proc) {
        for param in &proc.params {
            if let Some(ty) = &param.ty {
                self.name_type(file, ty);
            }
            if let Some(default) = &param.default {
                self.name_expr(file, default);
            }
        }
        for ty in &proc.rets {
            self.name_type(file, ty);
        }
        self.name_block(file, &proc.body);
    }

    fn name_block(&mut self, file: FileId, block: &Block) {
        for stmt in &block.stmts {
            self.name_stmt(file, stmt);
        }
    }

    fn name_stmt(&mut self, file: FileId, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let { ty, value, .. } => {
                if let Some(ty) = ty {
                    self.name_type(file, ty);
                }
                self.name_expr(file, value);
            }
            StmtKind::LetMany { value, .. } | StmtKind::Expr(value) => {
                self.name_expr(file, value);
            }
            StmtKind::Assign { target, value, .. } => {
                self.name_expr(file, target);
                self.name_expr(file, value);
            }
            StmtKind::AssignMany { targets, value } => {
                for target in targets {
                    self.name_expr(file, target);
                }
                self.name_expr(file, value);
            }
            StmtKind::If(stmt) => self.name_if(file, stmt),
            StmtKind::Match(stmt) => self.name_match(file, stmt),
            StmtKind::For(stmt) => self.name_for(file, stmt),
            StmtKind::Parallel { max, body } => self.name_parallel(file, max.as_ref(), body),
            StmtKind::With { scope, body } => {
                self.name_expr(file, scope);
                self.name_block(file, body);
            }
            StmtKind::Jailed { jail, body } => {
                self.name_expr(file, jail);
                self.name_block(file, body);
            }
            StmtKind::Return(values) => {
                for value in values {
                    self.name_expr(file, value);
                }
            }
            StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Block(block) => self.name_block(file, block),
            StmtKind::Shell(line) => self.name_shell(file, line),
            StmtKind::Decl(decl) => self.name_decl(file, decl),
        }
    }

    fn name_if(&mut self, file: FileId, stmt: &IfStmt) {
        let mut next = Some(stmt);
        while let Some(stmt) = next {
            self.name_expr(file, &stmt.cond);
            if let Some(pattern) = &stmt.pattern {
                self.name_pattern(file, pattern);
            }
            self.name_block(file, &stmt.then);
            next = match &stmt.else_ {
                Some(Else::If(stmt)) => Some(stmt),
                Some(Else::Block(block)) => {
                    self.name_block(file, block);
                    None
                }
                None => None,
            };
        }
    }

    /// The names a pattern's literal places write, as a match arm's or an `if` head's.
    fn name_pattern(&mut self, file: FileId, pattern: &ast::Pattern) {
        if let ast::PatternKind::Member {
            places: Some(places),
            ..
        } = &pattern.kind
        {
            for place in places {
                if let PlaceKind::Literal(value) = &place.kind {
                    self.name_expr(file, value);
                }
            }
        }
    }

    fn name_match(&mut self, file: FileId, stmt: &MatchStmt) {
        self.name_expr(file, &stmt.value);
        for arm in &stmt.arms {
            self.name_pattern(file, &arm.pattern);
            if let Some(guard) = &arm.guard {
                self.name_expr(file, guard);
            }
            self.name_stmt(file, &arm.body);
        }
    }

    fn name_for(&mut self, file: FileId, stmt: &ForStmt) {
        match &stmt.head.iter {
            ForIter::Expr(iter) => self.name_expr(file, iter),
            ForIter::Range { lo, hi } => {
                self.name_expr(file, lo);
                self.name_expr(file, hi);
            }
        }
        self.name_block(file, &stmt.body);
    }

    fn name_parallel(&mut self, file: FileId, max: Option<&Expr>, body: &ParallelBody) {
        if let Some(max) = max {
            self.name_expr(file, max);
        }
        match body {
            ParallelBody::Block(block) => self.name_block(file, block),
            ParallelBody::For(stmt) => self.name_for(file, stmt),
        }
    }

    fn name_shell(&mut self, file: FileId, line: &ShellLine) {
        for value in line.exprs() {
            self.name_expr(file, value);
        }
    }

    /// Every name in `expr`: bare names, chain roots and the first member after a package,
    /// callees, struct literals' names and types, bracketed types, and what `#{…}`, lists,
    /// maps and operators hold.
    fn name_expr(&mut self, file: FileId, expr: &Expr) {
        match &expr.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Bool(_)
            | ExprKind::Nil
            | ExprKind::SelfRef
            | ExprKind::Error => {}
            ExprKind::Str(lit) => {
                for value in lit.interps() {
                    self.name_expr(file, value);
                }
            }
            ExprKind::Name(name) => {
                if let Some(target) = self.lookup(file, name) {
                    self.name_target(file, name, target);
                }
            }
            ExprKind::List(items) => {
                for item in items {
                    self.name_expr(file, item);
                }
            }
            ExprKind::Map(entries) => {
                for entry in entries {
                    self.name_expr(file, &entry.value);
                }
            }
            ExprKind::StructLit {
                name,
                types,
                fields,
            } => {
                self.name_written(file, name);
                for ty in types {
                    self.name_type(file, ty);
                }
                for field in fields {
                    self.name_expr(file, &field.value);
                }
            }
            ExprKind::Paren(inner) | ExprKind::Ask(inner) => self.name_expr(file, inner),
            ExprKind::Unary { operand, .. } => self.name_expr(file, operand),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.name_expr(file, lhs);
                self.name_expr(file, rhs);
            }
            ExprKind::Field { .. } => self.name_chain(file, expr),
            ExprKind::Index { base, index } => {
                self.name_expr(file, base);
                self.name_expr(file, index);
                // The brackets of `json.decode[T]` and `first[int]` hold a type.
                if let Some(ty) = parser::expr_type(index) {
                    self.name_type(file, &ty);
                }
            }
            ExprKind::Call { callee, args } => {
                self.name_expr(file, callee);
                for arg in args {
                    self.name_expr(file, &arg.value);
                }
            }
            ExprKind::Shell(line) => self.name_shell(file, line),
            ExprKind::Type(ty) => self.name_type(file, ty),
            ExprKind::Types(types) => {
                for ty in types {
                    self.name_type(file, ty);
                }
            }
            ExprKind::If(stmt) => self.name_if(file, stmt),
            ExprKind::Match(stmt) => self.name_match(file, stmt),
            ExprKind::With(with) => {
                self.name_expr(file, &with.scope);
                self.name_block(file, &with.body);
            }
            ExprKind::Jailed(jailed) => {
                self.name_expr(file, &jailed.jail);
                self.name_block(file, &jailed.body);
            }
            ExprKind::Parallel(parallel) => {
                self.name_parallel(file, parallel.max.as_ref(), &parallel.body);
            }
            ExprKind::Proc(proc) => self.name_proc(file, proc),
        }
    }

    /// A field chain `a.b.c`, `expr`: its root, and its first member when the root is a
    /// package.
    fn name_chain(&mut self, file: FileId, expr: &Expr) {
        let (root, members) = flatten(expr);
        let ExprKind::Name(name) = &root.kind else {
            return self.name_expr(file, root);
        };
        let Some(target) = self.lookup_root(file, name) else {
            return;
        };
        self.name_target(file, name, target);
        if let (Target::Package(pkg), Some((member, _))) = (target, members.first()) {
            self.name_member(file, pkg, &member_key(member));
        }
    }

    /// Every name in written type `ty`.
    fn name_type(&mut self, file: FileId, ty: &Type) {
        match &ty.kind {
            TypeKind::Int
            | TypeKind::Float
            | TypeKind::Bool
            | TypeKind::String
            | TypeKind::Duration
            | TypeKind::Never
            | TypeKind::Nil
            | TypeKind::Discard
            | TypeKind::Error => {}
            TypeKind::List(item) | TypeKind::Optional(item) => self.name_type(file, item),
            TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
                self.name_type(file, one);
                self.name_type(file, other);
            }
            TypeKind::Named(name) => self.name_written(file, name),
            TypeKind::Applied { name, args } => {
                self.name_written(file, name);
                for arg in args {
                    self.name_type(file, arg);
                }
            }
            TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.name_type(file, ty);
                }
            }
        }
    }
}
