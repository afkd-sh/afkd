//! Whether two trees are the same but for where they were written: equal once every
//! [`Span`] is zeroed and every [`Trivia`] emptied, by the tree's own `==`.

use crate::ast::{
    Arg, Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, ForHead, ForIter, ForStmt,
    Ident, IfStmt, Item, MatchStmt, Member, ParallelBody, PatternKind, PlaceKind, Proc, QName,
    SettingValue, ShellLine, Stmt, StmtKind, StrLit, StrPart, Trivia, Type, TypeKind,
};
use crate::diag::Span;

/// Whether package files `a` and `b` hold the same tree, comments, blank lines and
/// positions aside.
pub(super) fn same(a: &File, b: &File) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    file(&mut a);
    file(&mut b);
    a == b
}

/// Whether settings bodies `a` and `b` hold the same settings, comments, blank lines
/// and positions aside.
pub(super) fn same_body(a: &Body, b: &Body) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    body(&mut a);
    body(&mut b);
    a == b
}

/// Whether types `a` and `b` are the same type, positions aside.
pub(super) fn same_type(a: &Type, b: &Type) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    ty(&mut a);
    ty(&mut b);
    a == b
}

fn clear(span: &mut Span) {
    *span = Span::default();
}

/// [`clear`] for a span that may not be written, as a `mut`'s: whether it is stays.
fn clear_opt(span: &mut Option<Span>) {
    if let Some(span) = span {
        clear(span);
    }
}

fn file(file: &mut File) {
    clear(&mut file.span);
    file.end = Trivia::NONE;
    for import in &mut file.imports {
        clear(&mut import.path_span);
        clear(&mut import.span);
        import.trivia = Trivia::NONE;
        if let Some(alias) = &mut import.alias {
            ident(alias);
        }
    }
    file.items.iter_mut().for_each(item);
}

fn item(it: &mut Item) {
    match it {
        Item::Decl(d) => decl(d),
        Item::Daemon(daemon) => {
            body(&mut daemon.body);
            clear(&mut daemon.span);
            daemon.trivia = Trivia::NONE;
        }
        Item::Test(test) => {
            clear(&mut test.name_span);
            block(&mut test.body);
            clear(&mut test.span);
            test.trivia = Trivia::NONE;
        }
    }
}

fn decl(decl: &mut Decl) {
    clear(&mut decl.span);
    decl.trivia = Trivia::NONE;
    ident(&mut decl.name);
    match &mut decl.value {
        DeclValue::Const(value) => expr(value),
        DeclValue::Def(def) => {
            clear(&mut def.kind_span);
            clear(&mut def.span);
            if let Some(arg) = &mut def.arg {
                qname(arg);
            }
            if let Some(t) = &mut def.ret {
                ty(t);
            }
            if let Some(b) = &mut def.body {
                body(b);
            }
            if let Some(call) = &mut def.call {
                expr(call);
            }
        }
        DeclValue::Proc(value) => proc(value),
        DeclValue::Struct(decl) => {
            clear(&mut decl.span);
            decl.type_params.iter_mut().for_each(ident);
            decl.end = Trivia::NONE;
            for field in &mut decl.fields {
                ident(&mut field.name);
                clear(&mut field.span);
                field.trivia = Trivia::NONE;
                if let Some(t) = &mut field.ty {
                    ty(t);
                }
                if let Some(default) = &mut field.default {
                    expr(default);
                }
            }
        }
        DeclValue::Enum(decl) => {
            clear(&mut decl.span);
            decl.end = Trivia::NONE;
            for member in &mut decl.members {
                ident(&mut member.name);
                clear(&mut member.span);
                member.trivia = Trivia::NONE;
                for value in &mut member.values {
                    ty(&mut value.ty);
                    value.trivia = Trivia::NONE;
                }
            }
        }
        DeclValue::Schema(decl) => {
            clear(&mut decl.span);
            decl.end = Trivia::NONE;
            for field in &mut decl.fields {
                ident(&mut field.name);
                clear(&mut field.span);
                field.trivia = Trivia::NONE;
                if let Some(t) = &mut field.ty {
                    ty(t);
                }
                if let Some(default) = &mut field.default {
                    expr(default);
                }
            }
        }
        DeclValue::Instance(decl) => {
            clear(&mut decl.span);
            qname(&mut decl.schema);
            body(&mut decl.body);
        }
        DeclValue::Alias(decl) => {
            decl.type_params.iter_mut().for_each(ident);
            ty(&mut decl.ty);
        }
    }
}

fn proc(proc: &mut Proc) {
    clear(&mut proc.span);
    proc.type_params.iter_mut().for_each(ident);
    for param in &mut proc.params {
        clear_opt(&mut param.mutable);
        if let Some(tilde) = &mut param.named_only {
            clear(tilde);
        }
        ident(&mut param.name);
        clear(&mut param.span);
        param.trivia = Trivia::NONE;
        if let Some(t) = &mut param.ty {
            ty(t);
        }
        if let Some(default) = &mut param.default {
            expr(default);
        }
    }
    proc.rets.iter_mut().for_each(ty);
    block(&mut proc.body);
}

fn body(body: &mut Body) {
    clear(&mut body.span);
    body.end = Trivia::NONE;
    for setting in &mut body.settings {
        ident(&mut setting.key);
        clear(&mut setting.span);
        setting.trivia = Trivia::NONE;
        match &mut setting.value {
            SettingValue::Expr(value) => expr(value),
            SettingValue::Jitter { lo, hi, span } => {
                expr(lo);
                expr(hi);
                clear(span);
            }
            SettingValue::Block(b) => block(b),
            SettingValue::Slot(slot) => {
                for param in &mut slot.params {
                    ident(&mut param.name);
                    clear(&mut param.span);
                    param.trivia = Trivia::NONE;
                    if let Some(t) = &mut param.ty {
                        ty(t);
                    }
                }
                clear(&mut slot.params_span);
                clear(&mut slot.span);
                block(&mut slot.body);
            }
            SettingValue::Body(b) => self::body(b),
        }
    }
}

fn block(block: &mut Block) {
    clear(&mut block.span);
    block.end = Trivia::NONE;
    block.stmts.iter_mut().for_each(stmt);
}

fn stmt(stmt: &mut Stmt) {
    clear(&mut stmt.span);
    stmt.trivia = Trivia::NONE;
    match &mut stmt.kind {
        StmtKind::Let {
            mutable,
            name,
            ty: written,
            value,
        } => {
            clear_opt(mutable);
            ident(name);
            if let Some(written) = written {
                ty(written);
            }
            expr(value);
        }
        StmtKind::LetMany { names, value } => {
            for bound in names.iter_mut() {
                clear_opt(&mut bound.mutable);
                ident(&mut bound.name);
            }
            expr(value);
        }
        StmtKind::Assign { target, value, .. } => {
            expr(target);
            expr(value);
        }
        StmtKind::AssignMany { targets, value } => {
            targets.iter_mut().for_each(expr);
            expr(value);
        }
        StmtKind::If(stmt) => if_stmt(stmt),
        StmtKind::Match(stmt) => match_stmt(stmt),
        StmtKind::For(stmt) => for_stmt(stmt),
        StmtKind::Parallel { max, body } => parallel(max.as_mut(), body),
        StmtKind::With { scope, body } => {
            expr(scope);
            block(body);
        }
        StmtKind::Jailed { jail, body } => {
            expr(jail);
            block(body);
        }
        StmtKind::Return(values) => values.iter_mut().for_each(expr),
        StmtKind::Expr(value) => expr(value),
        StmtKind::Shell(line) => shell(line),
        StmtKind::Block(b) => block(b),
        StmtKind::Decl(d) => decl(d),
        StmtKind::Break | StmtKind::Continue => {}
    }
}

/// A `parallel`, a statement or a value.
fn parallel(max: Option<&mut Expr>, body: &mut ParallelBody) {
    if let Some(max) = max {
        expr(max);
    }
    match body {
        ParallelBody::Block(b) => block(b),
        ParallelBody::For(stmt) => for_stmt(stmt),
    }
}

fn if_stmt(stmt: &mut IfStmt) {
    clear(&mut stmt.span);
    expr(&mut stmt.cond);
    block(&mut stmt.then);
    match &mut stmt.else_ {
        Some(Else::If(next)) => if_stmt(next),
        Some(Else::Block(b)) => block(b),
        None => {}
    }
}

fn match_stmt(stmt: &mut MatchStmt) {
    clear(&mut stmt.span);
    stmt.end = Trivia::NONE;
    expr(&mut stmt.value);
    for arm in &mut stmt.arms {
        clear(&mut arm.span);
        arm.trivia = Trivia::NONE;
        clear(&mut arm.pattern.span);
        match &mut arm.pattern.kind {
            PatternKind::Member { name, places } => {
                ident(name);
                for place in places.iter_mut().flatten() {
                    clear(&mut place.span);
                    clear_opt(&mut place.mutable);
                    place.trivia = Trivia::NONE;
                    match &mut place.kind {
                        PlaceKind::Bind(name) => ident(name),
                        PlaceKind::Skip => {}
                        PlaceKind::Literal(value) => expr(value),
                    }
                }
            }
            PatternKind::Bind(place) => {
                clear(&mut place.span);
                clear_opt(&mut place.mutable);
                place.trivia = Trivia::NONE;
                if let PlaceKind::Bind(name) = &mut place.kind {
                    ident(name);
                }
            }
            PatternKind::Any | PatternKind::Error => {}
        }
        if let Some(guard) = &mut arm.guard {
            expr(guard);
        }
        self::stmt(&mut arm.body);
    }
}

fn for_stmt(stmt: &mut ForStmt) {
    clear(&mut stmt.span);
    head(&mut stmt.head);
    block(&mut stmt.body);
}

fn head(head: &mut ForHead) {
    clear(&mut head.span);
    head.binds.iter_mut().for_each(ident);
    match &mut head.iter {
        ForIter::Expr(value) => expr(value),
        ForIter::Range { lo, hi } => {
            expr(lo);
            expr(hi);
        }
    }
}

fn expr(e: &mut Expr) {
    clear(&mut e.span);
    e.trivia = Trivia::NONE;
    match &mut e.kind {
        ExprKind::Str(lit) => string(lit),
        ExprKind::Shell(line) => shell(line),
        ExprKind::List(items) => items.iter_mut().for_each(expr),
        ExprKind::Map(entries) => {
            for entry in entries {
                clear(&mut entry.key.span);
                clear(&mut entry.span);
                entry.trivia = Trivia::NONE;
                expr(&mut entry.value);
            }
        }
        ExprKind::StructLit {
            name,
            types,
            fields,
        } => {
            qname(name);
            types.iter_mut().for_each(ty);
            for field in fields {
                ident(&mut field.name);
                clear(&mut field.span);
                field.trivia = Trivia::NONE;
                expr(&mut field.value);
            }
        }
        ExprKind::Paren(inner) | ExprKind::Ask(inner) => expr(inner),
        ExprKind::Unary { operand, .. } => expr(operand),
        ExprKind::Binary {
            op_span, lhs, rhs, ..
        } => {
            clear(op_span);
            expr(lhs);
            expr(rhs);
        }
        ExprKind::Field { base, member } => {
            expr(base);
            match member {
                Member::Name(name) => ident(name),
                Member::Copy { span, .. } => clear(span),
            }
        }
        ExprKind::Index { base, index } => {
            expr(base);
            expr(index);
        }
        ExprKind::Call { callee, args } => {
            expr(callee);
            for arg in args {
                call_arg(arg);
            }
        }
        ExprKind::Type(t) => ty(t),
        ExprKind::Types(types) => types.iter_mut().for_each(ty),
        ExprKind::If(stmt) => if_stmt(stmt),
        ExprKind::Match(stmt) => match_stmt(stmt),
        ExprKind::With(with) => {
            expr(&mut with.scope);
            block(&mut with.body);
        }
        ExprKind::Jailed(jailed) => {
            expr(&mut jailed.jail);
            block(&mut jailed.body);
        }
        ExprKind::Parallel(value) => parallel(value.max.as_mut(), &mut value.body),
        ExprKind::Proc(value) => proc(value),
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Duration { .. }
        | ExprKind::Bool(_)
        | ExprKind::Nil
        | ExprKind::SelfRef
        | ExprKind::Name(_)
        | ExprKind::Error => {}
    }
}

fn shell(line: &mut ShellLine) {
    line.opts.iter_mut().for_each(call_arg);
    string(&mut line.command);
}

fn call_arg(arg: &mut Arg) {
    if let Some(name) = &mut arg.name {
        ident(name);
    }
    clear(&mut arg.span);
    clear_opt(&mut arg.mutable);
    // Still `Some`, so a print that wrote a piped call out changes the shape.
    if let Some(pipe) = &mut arg.pipe {
        clear(pipe);
    }
    arg.trivia = Trivia::NONE;
    expr(&mut arg.value);
}

fn string(lit: &mut StrLit) {
    clear(&mut lit.span);
    for part in &mut lit.parts {
        if let StrPart::Interp(value) = part {
            expr(value);
        }
    }
}

fn ty(t: &mut Type) {
    clear(&mut t.span);
    match &mut t.kind {
        TypeKind::List(item) | TypeKind::Optional(item) => ty(item),
        TypeKind::Map(one, other) | TypeKind::Result(one, other) => {
            ty(one);
            ty(other);
        }
        TypeKind::Named(name) => qname(name),
        TypeKind::Applied { name, args } => {
            qname(name);
            args.iter_mut().for_each(ty);
        }
        TypeKind::Proc(slot) => {
            for param in &mut slot.params {
                ident(&mut param.name);
                clear(&mut param.span);
                clear_opt(&mut param.mutable);
                if let Some(span) = &mut param.named_only {
                    clear(span);
                }
                if let Some(span) = &mut param.default {
                    clear(span);
                }
                param.trivia = Trivia::NONE;
                if let Some(t) = &mut param.ty {
                    ty(t);
                }
            }
            slot.rets.iter_mut().for_each(ty);
        }
        TypeKind::Error
        | TypeKind::Int
        | TypeKind::Float
        | TypeKind::Bool
        | TypeKind::String
        | TypeKind::Duration
        | TypeKind::Never
        | TypeKind::Nil
        | TypeKind::Discard => {}
    }
}

fn qname(name: &mut QName) {
    clear(&mut name.span);
    name.segments.iter_mut().for_each(ident);
}

fn ident(ident: &mut Ident) {
    clear(&mut ident.span);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    fn same_src(a: &str, b: &str) -> bool {
        let (a, b) = (parse(a, &[]), parse(b, &[]));
        assert!(a.diagnostics.is_empty() && b.diagnostics.is_empty());
        same(&a.file, &b.file)
    }

    #[test]
    fn spacing_comments_and_blank_lines_are_not_the_shape() {
        let a = "X :: [1,2]\n\n\nf :: proc(a: int) {\n  g(a) // why\n}\n";
        let b = "// top\nX :: [ 1, 2 ]\nf :: proc(\n  a: int,\n) { g(a) }\n";
        assert!(same_src(a, b));
    }

    #[test]
    fn a_literal_a_key_quoting_or_a_statement_is() {
        let base = "X :: { a: \"1\" }\nf :: proc() {\n  g()\n  h()\n}\n";
        assert!(same_src(base, base));
        assert!(!same_src(base, &base.replace("\"1\"", "\"2\"")));
        assert!(!same_src(base, &base.replace("{ a:", "{ \"a\":")));
        assert!(!same_src(base, &base.replace("  h()\n", "")));
    }
}
