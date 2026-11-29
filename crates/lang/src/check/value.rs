//! The values blocks give (reference §4.1): an `if` with an `else`, a `match`, a `with` and
//! a `jailed` give the value of the block that runs where a value is used, a block's value
//! its last statement when that is an expression (§4.5, §4.12, §4.14, §8.2). A branch that ends
//! its path with `return`, `break`, `continue` or a statement that is a call typed `!`,
//! `fail(…)` or a call of a proc that returns `!`, gives `!`, which fits beside any value.
//! With no type from the context, blocks that give one type `X` and `nil`, or `X` and `X?`,
//! in any order and any number, give an `X?`; blocks of two other types are an error, and a
//! typed local, a parameter or a return type gives each block its type.

use super::{bind_locals, strip_parens, Checker, Declared, Scope, Site, Why, DEFAULT_HINT, VALUE};
use crate::ast::{
    self, Block, Else, Expr, ExprKind, Ident, IfStmt, ParallelBody, PatternKind, Stmt, StmtKind,
};
use crate::diag::{Diagnostic, Span};
use crate::suggest::snippet;
use crate::types::{with_article as a, Type};

/// The type a context expects of a value, and why.
pub(super) type Expected<'w> = (&'w Type, &'w Why<'w>);

/// The hint for a `parallel` that gives a number of values its place does not take.
const DESTRUCTURE_HINT: &str = "destructure them first, one name per value: a, b := parallel { … }";

/// The hint for a `parallel` branch, or a `for`'s body, that gives no value.
const NOTHING_HINT: &str =
    "end the branch on the value it gives, or use the parallel as a statement";

/// The name a head pattern `mut e` binds the whole value to.
fn bound_whole(pattern: &ast::Pattern) -> Option<&Ident> {
    match &pattern.kind {
        PatternKind::Bind(place) => place.name(),
        _ => None,
    }
}

/// The `parallel` keyword that starts `expr`.
fn parallel_keyword(expr: &Expr) -> Span {
    Span::new(expr.span.start, expr.span.start + "parallel".len())
}

/// What a block is walked for.
#[derive(Clone, Copy)]
pub(super) enum Want<'w> {
    /// Its statements, as every block's.
    Nothing,
    /// Its value too, with the type the context expects of it, if it expects one.
    Value(Option<Expected<'w>>),
}

/// What a block whose value is used gives.
pub(super) enum Gives<'a> {
    /// A value of this type, `!` when every path through it ends; with the expression
    /// that gives it, when its last statement is one.
    Value(Type, Option<&'a Expr>),
    /// No value.
    Nothing,
}

/// The statements that give a value from blocks.
#[derive(Clone, Copy)]
enum Construct {
    If,
    Match,
    With,
    Jailed,
}

impl Construct {
    /// What one of its blocks is called in a note.
    fn branch(self) -> &'static str {
        match self {
            Self::If => "branch",
            Self::Match => "arm",
            Self::With | Self::Jailed => "block",
        }
    }

    /// The error for a block of it that gives no value.
    fn gives_nothing(self) -> &'static str {
        match self {
            Self::If => "the if is used as a value, but this branch's last line gives nothing",
            Self::Match => "the match is used as a value, but this arm gives nothing",
            Self::With => "the with is used as a value, but its last line gives nothing",
            Self::Jailed => "the jailed block is used as a value, but its last line gives nothing",
        }
    }
}

/// One block of a construct: a block, or a match arm's single statement.
#[derive(Clone, Copy)]
enum Branch<'a> {
    Block(&'a Block),
    Stmt(&'a Stmt),
}

impl<'a> Branch<'a> {
    fn last(self) -> Option<&'a Stmt> {
        match self {
            Self::Block(block) => block.stmts.last(),
            Self::Stmt(stmt) => Some(stmt),
        }
    }

    /// Where a branch that gives nothing is reported: its last statement, or the empty
    /// block.
    fn last_span(self) -> Span {
        match self {
            Self::Block(block) => block.stmts.last().map_or(block.span, |stmt| stmt.span),
            Self::Stmt(stmt) => stmt.span,
        }
    }

    /// Whether its last statement is a bare `nil`.
    fn ends_in_nil(self) -> bool {
        self.last()
            .is_some_and(|stmt| matches!(&stmt.kind, StmtKind::Expr(value) if super::is_nil(value)))
    }

    /// Whether its last statement is a value that takes its type from the context:
    /// `nil`, an empty literal, a member's word.
    fn takes_context(self, checker: &Checker<'a>, sc: &Scope<'a>) -> bool {
        self.last().is_some_and(
            |stmt| matches!(&stmt.kind, StmtKind::Expr(value) if checker.takes_context(sc, value)),
        )
    }
}

/// The values of one construct's blocks, joined as each is walked. With no type from the
/// context, blocks that give one type `X` and `nil`, in any order, give an `X?` (§4.5, §4.14):
/// a `nil` after a block that gave `X` is checked as an `X?`, and one before any is kept
/// in `nils` until a block gives a type.
pub(super) struct Joined {
    construct: Construct,
    /// The type the blocks give so far, and where the first that gave it gives it.
    common: Option<(Type, Span)>,
    /// Whether a block gave a value that is not `!`.
    gave: bool,
    /// Whether a block gave no value, or one of another type.
    broken: bool,
    /// Where each block that gave no value ends, reported once every block is walked.
    nothing: Vec<Span>,
    /// Where each `nil` a block gave stands, while no block had yet given a type. The
    /// blocks give an `X?` when one does later; each is reported as having no type when
    /// none does.
    nils: Vec<Span>,
}

impl Joined {
    fn new(construct: Construct) -> Self {
        Self {
            construct,
            common: None,
            gave: false,
            broken: false,
            nothing: Vec::new(),
            nils: Vec::new(),
        }
    }

    /// A match's, whose blocks are its arms.
    pub(super) fn arms() -> Self {
        Self::new(Construct::Match)
    }

    fn gives<'a>(&self, expected: Option<Expected<'_>>) -> Gives<'a> {
        let ty = match (expected, &self.common) {
            _ if !self.gave && !self.broken => Type::Never,
            (Some((ty, _)), _) => ty.clone(),
            (None, Some((ty, _))) if !self.broken && !self.nils.is_empty() => {
                Type::optional(ty.clone())
            }
            (None, Some((ty, _))) if !self.broken => ty.clone(),
            (None, _) => Type::Unknown,
        };
        Gives::Value(ty, None)
    }
}

impl<'a> Checker<'a> {
    /// The last statement of a block whose value is used: what it gives, checked against
    /// `expected` when the context expects a type. Any statement but an expression, an
    /// `if`, a `match` and a `with` gives none, unless it ends the path.
    pub(super) fn tail(
        &mut self,
        sc: &mut Scope<'a>,
        stmt: &'a Stmt,
        expected: Option<Expected<'_>>,
    ) -> Gives<'a> {
        let want = Want::Value(expected);
        match &stmt.kind {
            StmtKind::Expr(value) => self.tail_value(sc, value, expected),
            StmtKind::If(first) => self.if_value(sc, first, want, false),
            StmtKind::Match(stmt) => self.match_stmt(sc, stmt, want, false),
            StmtKind::With { scope, body } => self.with_value(sc, scope, body, want, false),
            StmtKind::Jailed { jail, body } => self.jailed_value(sc, jail, body, want, false),
            _ => {
                self.stmt(sc, stmt);
                match self.ends(sc.file, stmt, true) {
                    Some(_) => Gives::Value(Type::Never, None),
                    None => Gives::Nothing,
                }
            }
        }
    }

    /// An expression as a block's last statement: any value stands there, a call that
    /// returns nothing gives none, and a call typed `!` gives `!`. A member or a result built
    /// is checked as a value, against the type the context expects.
    fn tail_value(
        &mut self,
        sc: &mut Scope<'a>,
        value: &'a Expr,
        expected: Option<Expected<'_>>,
    ) -> Gives<'a> {
        let inner = strip_parens(value);
        let ty = match &inner.kind {
            ExprKind::Call { callee, args }
                if Self::result_callee(callee, expected.map(|(ty, _)| ty)).is_none()
                    && self
                        .member_callee(sc, callee, expected.map(|(ty, _)| ty.non_nil()))
                        .is_none() =>
            {
                let want = expected.map(|(ty, _)| ty);
                let rets = self.unpathed(sc, |this, sc| {
                    this.call(sc, inner, callee, args, VALUE, want)
                });
                if rets.is_empty() {
                    return Gives::Nothing;
                }
                let ty = self.one_value(sc, inner, callee, &rets);
                if let Some((expected, why)) = expected {
                    if !ty.fits(expected) {
                        self.mismatch(sc, value, expected, &ty, why);
                    }
                }
                ty
            }
            ExprKind::Error => Type::Unknown,
            _ => match expected {
                Some((expected, why)) => self.expect(sc, value, expected, VALUE, why.clone()),
                None => self.expr(sc, value, None, VALUE),
            },
        };
        Gives::Value(ty, Some(value))
    }

    /// An `if`, `match` or `with` where a value stands: the value its blocks give in
    /// code, checked against `expected` when the context expects a type. A parameter's
    /// default is refused it; a constant and a setting report it as not known at load.
    pub(super) fn code_value(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        expected: Option<Expected<'_>>,
    ) -> Type {
        match sc.site {
            Site::Code => {}
            Site::Default => {
                self.not_default(sc, expr.span, DEFAULT_HINT);
                return Type::Unknown;
            }
            Site::LoadTime | Site::Setting => return Type::Unknown,
        }
        let want = Want::Value(expected);
        let gives = match &expr.kind {
            ExprKind::If(stmt) => self.if_value(sc, stmt, want, true),
            ExprKind::Match(stmt) => self.match_stmt(sc, stmt, want, true),
            ExprKind::With(with) => self.with_value(sc, &with.scope, &with.body, want, true),
            ExprKind::Jailed(jailed) => {
                self.jailed_value(sc, &jailed.jail, &jailed.body, want, true)
            }
            // One branch, or a `for`, is one value; several are for a destructuring.
            ExprKind::Parallel(parallel) => {
                let types =
                    self.parallel_value(sc, parallel.max.as_ref(), &parallel.body, expected);
                return match <[Type; 1]>::try_from(types) {
                    Ok([ty]) => ty,
                    Err(types) => {
                        self.parallel_one(sc, expr, types.len());
                        Type::Unknown
                    }
                };
            }
            _ => return self.expr(sc, expr, None, VALUE),
        };
        match gives {
            Gives::Value(ty, _) => ty,
            Gives::Nothing => Type::Unknown,
        }
    }

    /// A `parallel` where a value stands (§4.11): the type each branch gives, in written
    /// order, or one `list[T]` for a `parallel for`. `expected` is the type the context
    /// expects of the one value, so it reaches a lone branch, or a `for`'s body as the
    /// list's item; several branches are read without it. A branch that gives nothing is
    /// reported, and gives an unknown type.
    pub(super) fn parallel_value(
        &mut self,
        sc: &mut Scope<'a>,
        max: Option<&'a Expr>,
        body: &'a ParallelBody,
        expected: Option<Expected<'_>>,
    ) -> Vec<Type> {
        self.parallel_max(sc, max);
        match body {
            ParallelBody::Block(block) => {
                let single = block.stmts.len() == 1;
                let expected = expected.filter(|_| single);
                let mut types = Vec::new();
                sc.frames.push(Vec::new());
                for (i, stmt) in block.stmts.iter().enumerate() {
                    let mut gives = Gives::Nothing;
                    self.branch(sc, |this, sc| {
                        gives = match &stmt.kind {
                            StmtKind::Block(block) => {
                                this.block_as(sc, block, Want::Value(expected))
                            }
                            _ => this.tail(sc, stmt, expected),
                        };
                    });
                    types.push(match gives {
                        Gives::Value(Type::Never, _) if single => Type::Never,
                        Gives::Value(Type::Never, _) => Type::Unknown,
                        // The branch is checked against what the context expects, so what
                        // it gives fits it.
                        Gives::Value(ty, _) => expected.map_or(ty, |(ty, _)| ty.clone()),
                        Gives::Nothing => {
                            let last = match &stmt.kind {
                                StmtKind::Block(block) => Branch::Block(block),
                                _ => Branch::Stmt(stmt),
                            };
                            self.push(
                                sc.file,
                                Diagnostic::error(
                                    last.last_span(),
                                    format!("branch {} of this parallel gives no value", i + 1),
                                )
                                .hint(NOTHING_HINT),
                            );
                            Type::Unknown
                        }
                    });
                    sc.declared_before(stmt, &block.stmts[i + 1..]);
                }
                sc.frames.pop();
                types
            }
            ParallelBody::For(stmt) => {
                // The `for` is the branch: its body cannot break it.
                Self::loop_kills(sc, &stmt.body);
                let (heads, _) = self.for_types(sc, &stmt.head);
                let item = match expected {
                    Some((Type::List(item), why)) => Some((&**item, why)),
                    _ => None,
                };
                let mut gives = Gives::Nothing;
                self.branch(sc, |this, sc| {
                    sc.frames.push(bind_locals(&stmt.head, heads, sc.branch));
                    gives = this.block_as(sc, &stmt.body, Want::Value(item));
                    sc.frames.pop();
                });
                let item = match gives {
                    Gives::Value(Type::Never, _) => Type::Unknown,
                    Gives::Value(ty, _) => ty,
                    Gives::Nothing => {
                        self.push(
                            sc.file,
                            Diagnostic::error(
                                Branch::Block(&stmt.body).last_span(),
                                "the body of this parallel for gives no value",
                            )
                            .hint(NOTHING_HINT),
                        );
                        Type::Unknown
                    }
                };
                vec![match expected {
                    Some((ty @ Type::List(_), _)) if item != Type::Unknown => ty.clone(),
                    _ => Type::List(Box::new(item)),
                }]
            }
        }
    }

    /// Reports `parallel`, a value that is several, where `names` names take `values` of
    /// them: at its keyword.
    pub(super) fn parallel_count(
        &mut self,
        sc: &Scope<'a>,
        expr: &Expr,
        values: usize,
        names: usize,
    ) {
        let s = if values == 1 { "" } else { "s" };
        self.push(
            sc.file,
            Diagnostic::error(
                parallel_keyword(expr),
                format!("parallel gives {values} value{s}, where {names} names take them"),
            )
            .hint(DESTRUCTURE_HINT),
        );
    }

    /// Reports `parallel`, which gives `values` values, where one value is expected: at its
    /// keyword.
    fn parallel_one(&mut self, sc: &Scope<'a>, expr: &Expr, values: usize) {
        self.push(
            sc.file,
            Diagnostic::error(
                parallel_keyword(expr),
                format!("parallel gives {values} values, where one value is expected"),
            )
            .hint(DESTRUCTURE_HINT),
        );
    }

    /// An `if` chain (§7.4): each condition checked, and each block walked, under what the
    /// conditions before it being false say; each block under its own being true. Its
    /// value, when `want` asks for one, is the block's that runs, so it needs an `else`:
    /// always where an expression stands (`expr`), and as a block's last statement when a
    /// block of it ends on a value.
    pub(super) fn if_value(
        &mut self,
        sc: &mut Scope<'a>,
        first: &'a IfStmt,
        want: Want<'_>,
        expr: bool,
    ) -> Gives<'a> {
        let has_else = first.ends_in_else();
        if expr && !has_else {
            self.needs_else(sc, first);
        }
        let mut joined = Joined::new(Construct::If);
        let mark = sc.narrowed.len();
        let mut next = Some(first);
        while let Some(stmt) = next {
            if let Some(pattern) = &stmt.pattern {
                self.pattern_head(sc, &mut joined, stmt, pattern, want);
            } else {
                self.condition(sc, &stmt.cond);
                let (then, otherwise) = Self::nil_facts(sc, &stmt.cond);
                let before = sc.narrowed.len();
                sc.narrowed.extend(then);
                self.branch_value(sc, &mut joined, Branch::Block(&stmt.then), want);
                sc.narrowed.truncate(before);
                sc.narrowed.extend(otherwise);
            }
            next = match &stmt.else_ {
                Some(Else::If(stmt)) => Some(stmt),
                Some(Else::Block(block)) => {
                    self.branch_value(sc, &mut joined, Branch::Block(block), want);
                    None
                }
                None => None,
            };
        }
        sc.narrowed.truncate(mark);
        let Want::Value(expected) = want else {
            return Gives::Nothing;
        };
        match (has_else, expr) {
            (true, _) => self.joined(sc, &joined, expected, expr),
            (false, true) => Gives::Value(Type::Unknown, None),
            // A last `if` with no `else` whose blocks give nothing is a statement: the
            // block around it gives nothing.
            (false, false) if !joined.gave => Gives::Nothing,
            (false, false) => {
                self.needs_else(sc, first);
                Gives::Value(Type::Unknown, None)
            }
        }
    }

    /// One link of an `if` chain whose head is `pattern := value` (§4.5): the value typed
    /// and judged as a `match`'s is, the pattern against its cases, and `stmt`'s block
    /// walked, as a branch of `joined`, with the names the pattern binds in a frame of its
    /// own. It covers nothing, so no case is required, and it says nothing of nil.
    fn pattern_head(
        &mut self,
        sc: &mut Scope<'a>,
        joined: &mut Joined,
        stmt: &'a IfStmt,
        pattern: &'a ast::Pattern,
        want: Want<'_>,
    ) {
        let ty = self.expr(sc, &stmt.cond, None, VALUE);
        let cases = self.match_cases(sc, &stmt.cond, &ty);
        let places = self
            .judge_pattern(sc, &cases, &ty, pattern)
            .map_or_default(|judged| judged.places);
        sc.frames.push(Vec::new());
        Self::declare_places(sc, pattern, &places);
        // A head `mut e` is reported by the parser; its name still reads as the value.
        if let Some(name) = bound_whole(pattern) {
            Self::declare(sc, name, ty, Declared::Matched);
        }
        self.branch_value(sc, joined, Branch::Block(&stmt.then), want);
        sc.frames.pop();
    }

    /// Reports `stmt`, an `if` with no `else`, used as a value.
    fn needs_else(&mut self, sc: &Scope<'a>, stmt: &IfStmt) {
        let head = snippet(self.text(sc.file, stmt.cond.span));
        let head = match &stmt.pattern {
            Some(pattern) => format!("{} := {head}", snippet(self.text(sc.file, pattern.span))),
            None => head,
        };
        let at = Span::new(stmt.span.start, stmt.span.start + "if".len());
        self.push(
            sc.file,
            Diagnostic::error(at, "an if used as a value needs an else").hint(format!(
                "add an else that gives a value: if {head} {{ … }} else {{ … }}"
            )),
        );
    }

    /// A match arm's body: walked as a statement, or as the arm's value when `want` asks
    /// for one, joined into the match's `joined`. An arm whose pattern the parser could
    /// not read is reported, and gives no value of its own.
    pub(super) fn arm_value(
        &mut self,
        sc: &mut Scope<'a>,
        joined: &mut Joined,
        body: &'a Stmt,
        want: Want<'_>,
        broken: bool,
    ) {
        let branch = match &body.kind {
            StmtKind::Block(block) => Branch::Block(block),
            _ => Branch::Stmt(body),
        };
        let want = if broken { Want::Nothing } else { want };
        self.branch_value(sc, joined, branch, want);
    }

    /// A `with` (§7.8): its scope checked, and its block walked, as its value when `want`
    /// asks for one; `expr` when it stands where an expression does.
    pub(super) fn with_value(
        &mut self,
        sc: &mut Scope<'a>,
        scope: &'a Expr,
        body: &'a Block,
        want: Want<'_>,
        expr: bool,
    ) -> Gives<'a> {
        self.with_scope(sc, scope);
        let mut joined = Joined::new(Construct::With);
        self.branch_value(sc, &mut joined, Branch::Block(body), want);
        self.give(sc, &joined, want, expr)
    }

    /// A `jailed` block (§8.2): its jail's name checked, and its block walked inside the jail
    /// as a barrier `return`, `break` and `continue` may not cross, as its value when `want`
    /// asks for one; `expr` when it stands where an expression does.
    pub(super) fn jailed_value(
        &mut self,
        sc: &mut Scope<'a>,
        jail: &'a Expr,
        body: &'a Block,
        want: Want<'_>,
        expr: bool,
    ) -> Gives<'a> {
        self.jail_name(sc, jail);
        let mut joined = Joined::new(Construct::Jailed);
        self.jailed_block(sc, |this, sc| {
            this.branch_value(sc, &mut joined, Branch::Block(body), want);
        });
        self.give(sc, &joined, want, expr)
    }

    /// The name after `jailed`: a declared jail, so a local or a parameter, or a field read
    /// off one, is refused, and anything else must be an `afkd.Jail`.
    fn jail_name(&mut self, sc: &mut Scope<'a>, jail: &'a Expr) {
        if let ExprKind::Name(name) = &crate::resolve::flatten(jail).0.kind {
            if let Some(local) = sc.local(name) {
                let noun = match local.declared {
                    Declared::Param => "parameter",
                    _ => "local",
                };
                self.push(
                    sc.file,
                    Diagnostic::error(
                        jail.span,
                        format!("jailed takes a declared jail, not the {noun} {name}"),
                    )
                    .hint("name the jail, as in jailed work_jail { … }"),
                );
                return;
            }
        }
        self.expect(sc, jail, &Type::Sandbox, VALUE, Why::Jailed);
    }

    /// What a construct whose blocks are `joined` gives, if `want` asks for its value.
    pub(super) fn give(
        &mut self,
        sc: &Scope<'a>,
        joined: &Joined,
        want: Want<'_>,
        expr: bool,
    ) -> Gives<'a> {
        match want {
            Want::Value(expected) => self.joined(sc, joined, expected, expr),
            Want::Nothing => Gives::Nothing,
        }
    }

    /// What a construct whose blocks are `joined` gives as a value. Each block that gives
    /// none is reported where the construct stands as an expression (`expr`), or where
    /// another of its blocks gives a value. A block's last statement whose blocks give no
    /// value at all is a statement: the block around it gives nothing.
    fn joined(
        &mut self,
        sc: &Scope<'a>,
        joined: &Joined,
        expected: Option<Expected<'_>>,
        expr: bool,
    ) -> Gives<'a> {
        if !expr && !joined.gave && !joined.nothing.is_empty() {
            return Gives::Nothing;
        }
        for &at in &joined.nothing {
            self.push(
                sc.file,
                Diagnostic::error(at, joined.construct.gives_nothing())
                    .hint("end it on the value it gives, or on return, break, continue or fail(…)"),
            );
        }
        if expected.is_none() && joined.common.is_none() {
            for &at in &joined.nils {
                self.nil_has_no_type(sc, at);
            }
        }
        joined.gives(expected)
    }

    /// Walks `branch`, one block of a construct, and joins what it gives into `joined`
    /// when `want` asks for its value. Without a type from the context, a value that
    /// takes one takes the type the blocks before it gave, and a `nil` takes that type's
    /// optional, so blocks of an `X` and a `nil` give an `X?` (§4.5, §4.14). A `nil` before
    /// any block gave a type is walked with none and kept in `joined`, to be reported
    /// there when none ever does.
    fn branch_value(
        &mut self,
        sc: &mut Scope<'a>,
        joined: &mut Joined,
        branch: Branch<'a>,
        want: Want<'_>,
    ) {
        let Want::Value(expected) = want else {
            match branch {
                Branch::Block(block) => self.block(sc, block),
                Branch::Stmt(stmt) => self.stmt(sc, stmt),
            }
            return;
        };
        let shared = match (&joined.common, expected) {
            // A `nil` fits the `X?` the blocks give with an `X`; before any block gave a
            // type it is walked with none, and kept for when one does.
            (Some((ty, at)), None) if branch.ends_in_nil() => Some((
                Type::optional(ty.clone()),
                Why::Branch {
                    what: joined.construct.branch(),
                    at: *at,
                },
            )),
            (None, None) if branch.ends_in_nil() => Some((Type::Unknown, Why::Plain)),
            (Some((ty, at)), None) if branch.takes_context(self, sc) => Some((
                ty.clone(),
                Why::Branch {
                    what: joined.construct.branch(),
                    at: *at,
                },
            )),
            _ => None,
        };
        let context = expected.or(shared.as_ref().map(|(ty, why)| (ty, why)));
        let gives = match branch {
            Branch::Block(block) => self.block_as(sc, block, Want::Value(context)),
            Branch::Stmt(stmt) => self.tail(sc, stmt, context),
        };
        match gives {
            Gives::Value(Type::Never, _) => {}
            Gives::Value(ty, value) => {
                joined.gave = true;
                if expected.is_some() {
                    return;
                }
                let at = value.map_or_else(|| branch.last_span(), |value| value.span);
                if joined.common.is_none() && value.is_some_and(super::is_nil) {
                    joined.nils.push(at);
                    return;
                }
                let Some((common, first)) = joined.common.take() else {
                    joined.common = Some((ty, at));
                    return;
                };
                if let Some(both) = common.join(&ty) {
                    joined.common = Some((both, first));
                    return;
                }
                joined.broken = true;
                let why = Why::Branch {
                    what: joined.construct.branch(),
                    at: first,
                };
                if let Some(value) = value {
                    self.mismatch(sc, value, &common, &ty, &why);
                } else {
                    // The block ends on an `if`, `match` or `with` of its own.
                    let mut diag = Diagnostic::error(at, format!("expected {common}, found {ty}"));
                    if let Some(note) = self.why_note(sc, &common, &why) {
                        diag = diag.note(note);
                    }
                    let what = joined.construct.branch();
                    diag = diag.hint(format!(
                        "end it on {}, as the first {what} does",
                        a(&common)
                    ));
                    self.push(sc.file, diag);
                }
                joined.common = Some((common, first));
            }
            Gives::Nothing => {
                joined.broken = true;
                joined.nothing.push(branch.last_span());
            }
        }
    }
}
