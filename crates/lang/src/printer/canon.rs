//! What `afk fmt` settles in the tree before it prints: the import order, in sections
//! (std with `afkd` first, plugins, the config's own packages), and the
//! spellings the reference leaves to it (§6.2, §1.7, §4.10, §5.3, §4.8). A default drops a type
//! its value already gives, an identifier map key loses its quotes, an `sh("…")` assigned
//! whole becomes the `$` value that runs the same command, where no local or parameter of
//! its proc or slot is named `sh` (§12.6), a setting's list of one
//! becomes its item, a struct field `x: x` becomes `x`, and a `return` that ends a proc's
//! body becomes the value it returns, each only where the result reads back the same. That
//! `return` is the one of a proc that writes its one `-> T`, a value, or the bare one of a
//! declared proc, `name :: proc`, that returns nothing, which goes with its comments kept;
//! it ends the body, or a block, `match` arm or branch that ends it.
//! A call on its own type's value becomes a `|>` step (§3.8): `str.trim(s)` is `s |> str.trim`
//! and `ok(r)` is `r |> ok`. That is a call into a std package named after a type, `str`,
//! `int`, `float`, `bool`, `duration`, `list`, `map`, `result` or `time`, whose declared first
//! parameter is the package's type, or is a `str` and whose return is the package's type, a
//! `result` of it or an optional of it, which makes the `str` parsers, `int.from_str`,
//! `float.from_str`, `bool.from_str`, `bool.parse_str` and `time.parse`, steps as well
//! (`stdlib::pipes_first` reads that off the signature, with no type check). The package is
//! the one a `std:<pkg>` import binds under the name the call writes, or its own name where
//! no import binds that name. A call stays as written whose first argument is `mut`, named,
//! or has a comment, whose own `|>` the author wrote, that sits directly under `ask`, which
//! reads only up to its first call, or whose first argument would not read back at the head
//! of a chain: a map literal, a `$` value, an `if`, `match`, `with`, `jailed`, `parallel`,
//! inline proc or `ask` value, or the name `match`. A first argument joined by `||`, `&&`, a
//! comparison, `in` or `??` goes in parentheses, and so does a chain that is the operand of
//! `!` or `-`, a side of `+ - * /`, a field or index base or a callee, since `|>` binds
//! between `??` and `+ -`.
//! A top-level constant whose whole value is a struct literal, `NAME :: Team{ … }`, becomes a
//! settings body, `NAME :: Team { … }` with a `field value` setting for each `field: value`
//! (§5.3), where the declarations the caller can see say a body may name the struct: the
//! caller's `body_may_name` answers for the name, as the resolver reads a header, so a
//! literal is rewritten only where the load reads the body back as the same constant. A
//! literal with types in brackets, one `body_may_name` refuses or cannot place, one written
//! in code or inside an expression, and one [`literal_reads_as_body`] refuses, with a
//! `// fmt: off` or `// fmt: on` inside it or a field value that is code, stays as written,
//! and so does every constant of a test file, a `_test.afk` file, which may hold no settings
//! body (§3.8).
//! Nothing between a `// fmt: off` and its `// fmt: on` is touched: it prints as written.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem;

use super::shape;
use super::verbatim::{self, own_line, Markers};
use crate::ast::{
    Arg, AssignOp, BinaryOp, Block, Body, Comment, Decl, DeclValue, Else, Expr, ExprKind, File,
    ForIter, ForStmt, Ident, IfStmt, Import, ImportKind, Item, MapKey, MatchStmt, Member,
    ParallelBody, Param, Proc, QName, Setting, SettingValue, ShellLine, Slot, Stmt, StmtKind,
    StrKind, StrLit, StrPart, StructBody, Trivia, Type, TypeKind, UnaryOp,
};
use crate::collection;
use crate::diag::Span;
use crate::lexer::{is_identifier, reads_back_as_a_dollar_line, Keyword};
use crate::parser::{type_like, MATCH};
use crate::stdlib;

/// The section an import of `kind` is laid out in: the std packages, then the plugins, then
/// the config's own packages.
pub(super) fn import_section(kind: ImportKind) -> u8 {
    match kind {
        ImportKind::Std => 0,
        ImportKind::Plugin => 1,
        ImportKind::Package => 2,
    }
}

/// Sorts the imports into their sections, std packages, plugins, then the config's own
/// packages, each by path with `import "afkd"` first among the std ones, and settles every
/// spelling in a package file `src` outside the lines `markers` keep. A test file, when
/// `test`, keeps its constants as written. A top-level constant's struct literal becomes a
/// settings body when `body_may_name` says its struct's name may head one. Returns where
/// each `return` it dropped was written.
pub(super) fn apply(
    file: &mut File,
    src: &str,
    markers: &Markers,
    test: bool,
    body_may_name: &dyn Fn(&QName) -> bool,
) -> Vec<Span> {
    fn key(import: &Import) -> (u8, bool, &str) {
        (
            import_section(import.kind),
            import.path != collection::RUNTIME,
            &import.path,
        )
    }
    file.imports.sort_by(|a, b| key(a).cmp(&key(b)));
    let consts: HashMap<String, Expr> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Decl(decl) => match &decl.value {
                DeclValue::Const(value) => Some((decl.name.name.clone(), value.clone())),
                _ => None,
            },
            Item::Daemon(_) | Item::Test(_) => None,
        })
        .collect();
    let imports = Imports::new(&file.imports);
    // A top-level declaration or an import named `ok` is the one a call of `ok` means.
    let ok_bound = imports.binds(OK)
        || file
            .items
            .iter()
            .any(|item| matches!(item, Item::Decl(decl) if decl.name.name == OK));
    let canon = Canon {
        consts,
        body_may_name,
        src,
        markers,
        test,
        dropped: RefCell::default(),
        imports,
        bound: Cell::new(Bound {
            sh: false,
            ok: ok_bound,
        }),
    };
    let kept = canon.kept(&file.items, &file.end, item_trivia);
    for (item, _) in file.items.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
        canon.item(item);
    }
    canon.dropped.into_inner()
}

/// Settles the map keys and `sh` calls of a settings file, which has no parameters,
/// outside the lines `markers` keep.
pub(super) fn apply_settings(body: &mut Body, markers: &Markers) {
    let canon = Canon {
        consts: HashMap::new(),
        body_may_name: &|_| false,
        src: "",
        markers,
        test: false,
        dropped: RefCell::default(),
        // A settings file has no imports, so a type package's name is its own.
        imports: Imports::default(),
        bound: Cell::new(Bound::default()),
    };
    canon.body(body);
}

/// Whether `value`, a top-level constant's whole value, is a struct literal that reads back
/// as the settings body of its fields (§5.3): none of its field values is code, an `if`,
/// `match`, `with`, `jailed`, `parallel`, inline proc or `$` expression, or an empty map that
/// holds a comment, which a settings body cannot hold as a setting's value, and no
/// `// fmt: off` or `// fmt: on` of `markers` is inside it. Which struct it names is
/// another question.
pub(super) fn literal_reads_as_body(value: &Expr, markers: &Markers) -> bool {
    let ExprKind::StructLit { fields, .. } = &value.kind else {
        return false;
    };
    let inside = |at: usize| value.span.start <= at && at < value.span.end;
    let code = |field: &crate::ast::FieldInit| match &field.value.kind {
        ExprKind::If(_)
        | ExprKind::Match(_)
        | ExprKind::With(_)
        | ExprKind::Jailed(_)
        | ExprKind::Parallel(_)
        | ExprKind::Proc(_)
        | ExprKind::Shell(_) => true,
        // An empty map with a comment in it cannot be an empty block, which holds none.
        ExprKind::Map(entries) => entries.is_empty() && !field.value.trivia.is_empty(),
        _ => false,
    };
    !markers.iter().any(|(at, _)| inside(at)) && !fields.iter().any(code)
}

/// Whether each top-level item of `file` lies between a `// fmt: off` of `markers` and its
/// `// fmt: on`, which leaves it as written, as [`apply`] reads them.
pub(super) fn kept_items(file: &File, markers: &Markers) -> Vec<bool> {
    let slots: Vec<&[Comment]> = file
        .items
        .iter()
        .map(|item| item_trivia(item).leading())
        .chain([file.end.leading()])
        .collect();
    let scan = markers.scan(&slots);
    (0..file.items.len()).map(|item| scan.kept(item)).collect()
}

/// What the `return` that ends a proc's body gives up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// A proc of one return type: `return value` is the value alone.
    Value,
    /// A declared proc that returns nothing: a `return` with no value goes.
    Bare,
}

struct Canon<'m> {
    /// The file's top-level constants, by name.
    consts: HashMap<String, Expr>,
    /// Whether the declarations the caller can see say a settings body may name the struct
    /// a literal's name stands for (§5.3).
    body_may_name: &'m dyn Fn(&QName) -> bool,
    /// The file's text, which the comments' places are read from; empty for a settings file.
    src: &'m str,
    /// The file's `// fmt: off` and `// fmt: on` comments.
    markers: &'m Markers,
    /// Whether the file is a test file, whose constants stay as written.
    test: bool,
    /// Where each `return` dropped so far was written.
    dropped: RefCell<Vec<Span>>,
    /// The type packages the file's imports bind, and under what names.
    imports: Imports,
    /// Whether the proc or slot being settled binds `sh` or `ok`, as a local or a parameter
    /// anywhere in it, which may shadow the prelude's: its `sh("…")` and `ok(…)` calls then
    /// stay calls.
    bound: Cell<Bound>,
}

/// Which of the prelude functions fmt rewrites a call of a proc or slot binds the name of.
#[derive(Debug, Clone, Copy, Default)]
struct Bound {
    /// `sh`, which [`dollar`] rewrites.
    sh: bool,
    /// `ok`, which [`Canon::pipe_call`] rewrites.
    ok: bool,
}

/// What a file's imports bind, as far as the type packages are concerned (§12.4).
#[derive(Debug, Default)]
struct Imports {
    /// The type package a `std:<pkg>` import binds each name to, the `as` name or its own.
    packages: HashMap<String, &'static str>,
    /// Every name an import binds, of any kind, as its `as` name or the last part of its path.
    names: HashSet<String>,
    /// The type packages some `std:<pkg>` import brings in, under whatever name.
    imported: HashSet<&'static str>,
}

impl Imports {
    fn new(imports: &[Import]) -> Self {
        let mut this = Self::default();
        for import in imports {
            let leaf = import
                .path
                .rsplit([':', '/'])
                .next()
                .unwrap_or(&import.path);
            let name = import
                .alias
                .as_ref()
                .map_or(leaf, |alias| alias.name.as_str());
            this.names.insert(name.to_owned());
            let package = (import.kind == ImportKind::Std)
                .then(|| import.path.strip_prefix("std:"))
                .flatten()
                .and_then(|pkg| {
                    stdlib::TYPE_PACKAGES
                        .iter()
                        .find(|&&type_pkg| type_pkg == pkg)
                });
            if let Some(&package) = package {
                this.packages.insert(name.to_owned(), package);
                this.imported.insert(package);
            }
        }
        this
    }

    /// Whether some import binds `name`.
    fn binds(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// The type package a call's `name.` means: the one a `std:<pkg>` import binds `name` to,
    /// or `name` itself when it is a type package and no import binds it or brings the
    /// package in under another name, as in a doc fence or a settings file.
    fn package(&self, name: &str) -> Option<&'static str> {
        if let Some(&package) = self.packages.get(name) {
            return Some(package);
        }
        let &package = stdlib::TYPE_PACKAGES.iter().find(|&&pkg| pkg == name)?;
        (!self.binds(name) && !self.imported.contains(package)).then_some(package)
    }
}

impl Canon<'_> {
    /// Whether each of a container's `nodes` lies between a `// fmt: off` and its
    /// `// fmt: on`, which leaves it as it is written; `end` is the container's.
    fn kept<T>(&self, nodes: &[T], end: &Trivia, trivia: impl Fn(&T) -> &Trivia) -> Vec<bool> {
        let slots: Vec<&[Comment]> = nodes
            .iter()
            .map(|node| trivia(node).leading())
            .chain([end.leading()])
            .collect();
        self.kept_in(&slots, nodes.len())
    }

    /// [`Self::kept`] for a list's items or a map's entries, whose closer has no `end`:
    /// the comments after the last one are its own.
    fn kept_listed<T>(&self, nodes: &[T], trivia: impl Fn(&T) -> &Trivia) -> Vec<bool> {
        self.kept_in(&verbatim::list_slots(nodes, trivia), nodes.len())
    }

    /// Whether each of a container's first `nodes` nodes is kept, its `slots` read.
    fn kept_in(&self, slots: &[&[Comment]], nodes: usize) -> Vec<bool> {
        let scan = self.markers.scan(slots);
        (0..nodes).map(|node| scan.kept(node)).collect()
    }

    fn item(&self, item: &mut Item) {
        match item {
            Item::Decl(decl) => {
                if !self.test {
                    self.as_body(decl);
                }
                self.decl(decl);
            }
            Item::Daemon(daemon) => self.body(&mut daemon.body),
            Item::Test(test) => {
                let outer = self.bind(|name| block_binds(&test.body, name));
                self.block(&mut test.body);
                self.bound.set(outer);
            }
        }
    }

    /// Rewrites top-level constant `decl`, whose whole value is a struct literal that
    /// [`literal_reads_as_body`] passes and whose struct [`Self::body_may_name`] says a
    /// settings body may name, as the settings body of the same fields (§5.3): each
    /// `field: value` is a `field value` setting, with its comments.
    fn as_body(&self, decl: &mut Decl) {
        let DeclValue::Const(value) = &decl.value else {
            return;
        };
        let ExprKind::StructLit { name, types, .. } = &value.kind else {
            return;
        };
        // Types in brackets are the literal's own, which a body cannot give.
        if !types.is_empty()
            || !literal_reads_as_body(value, self.markers)
            || !(self.body_may_name)(name)
        {
            return;
        }
        let Expr {
            kind: ExprKind::StructLit { name, fields, .. },
            span,
            mut trivia,
        } = value.clone()
        else {
            return;
        };
        let mut settings: Vec<Setting> = fields
            .into_iter()
            .map(|field| {
                let empty_map = matches!(&field.value.kind, ExprKind::Map(e) if e.is_empty());
                let value = if empty_map {
                    SettingValue::Block(Block {
                        stmts: Vec::new(),
                        span: field.value.span,
                        closed: true,
                        end: Trivia::NONE,
                    })
                } else {
                    SettingValue::Expr(field.value)
                };
                Setting {
                    key: field.name,
                    value,
                    span: field.span,
                    trivia: field.trivia,
                }
            })
            .collect();
        // A comment on a line of its own before the literal's `}` trails its last field, and
        // leads the body's end.
        let mut end = Trivia::NONE;
        if let Some(last) = settings.last_mut() {
            let (own, rest): (Vec<Comment>, Vec<Comment>) = last
                .trivia
                .take_trailing()
                .into_iter()
                .partition(|comment| own_line(self.src, comment.span));
            last.trivia.extend_trailing(rest.into_iter());
            end.extend_leading(own.into_iter());
        }
        // What the literal holds of its own: inside an empty one, its comments are the end's.
        let mut rest = trivia.take_leading();
        rest.extend(trivia.take_trailing());
        if settings.is_empty() {
            end.extend_leading(rest.into_iter());
        } else {
            decl.trivia.extend_trailing(rest.into_iter());
        }
        let (header_start, header_end) = (name.span.start, name.span.end);
        decl.value = DeclValue::StructBody(StructBody {
            header: *name,
            body: Body {
                settings,
                span: Span::new(header_end, span.end),
                end,
            },
            span: Span::new(header_start, span.end),
        });
    }

    /// A declaration, top-level or local (§4.4). A local constant is not in
    /// [`Self::consts`], so a default naming one keeps its annotation.
    fn decl(&self, decl: &mut Decl) {
        match &mut decl.value {
            DeclValue::Const(value) => self.expr(value),
            DeclValue::Def(def) => {
                if let Some(call) = &mut def.call {
                    self.expr(call);
                }
                if let Some(body) = &mut def.body {
                    self.body(body);
                }
            }
            DeclValue::Proc(proc) => self.proc(proc, true),
            DeclValue::Struct(decl) => {
                let kept = self.kept(&decl.fields, &decl.end, |field| &field.trivia);
                for (field, kept) in decl.fields.iter_mut().zip(kept) {
                    if let (Some(default), false) = (&mut field.default, kept) {
                        self.expr(default);
                    }
                }
            }
            DeclValue::StructBody(decl) => self.body(&mut decl.body),
            DeclValue::Enum(_) | DeclValue::Alias(_) => {}
        }
    }

    /// A proc, `declared` as `name :: proc` or written inline (§6.4).
    fn proc(&self, proc: &mut Proc, declared: bool) {
        let outer = self.bind(|name| proc_binds(proc, name));
        for param in &mut proc.params {
            self.param(param);
        }
        self.block(&mut proc.body);
        // A proc of one return type returns its last expression; one of several
        // ends on `return a, b`. One that writes none, an inline proc whose type the type it
        // fits gives, keeps its `return`; a declared one returns nothing, and its bare
        // `return` ends no more than its body does.
        let tail = match proc.rets.len() {
            1 => Some(Tail::Value),
            0 if declared => Some(Tail::Bare),
            _ => None,
        };
        if let Some(tail) = tail {
            self.drop_return(&mut proc.body, tail);
        }
        self.bound.set(outer);
    }

    /// Drops the `return` that ends `block`, the body of a proc of one return type or a
    /// block whose value that body returns, unless that statement is kept as written.
    fn drop_return(&self, block: &mut Block, tail: Tail) {
        let kept = self.kept(&block.stmts, &block.end, |stmt| &stmt.trivia);
        let (Some(last), Some(false)) = (block.stmts.last(), kept.last()) else {
            return;
        };
        let bare = matches!(&last.kind, StmtKind::Return(values) if values.is_empty());
        if tail == Tail::Bare && bare {
            // The statement goes; the comments it held stay, ahead of the block's own.
            if let Some(mut stmt) = block.stmts.pop() {
                self.dropped.borrow_mut().push(stmt.span);
                stmt.trivia.lead_trailing();
                block.end.prepend_leading(stmt.trivia.take_leading());
            }
        } else if let Some(stmt) = block.stmts.last_mut() {
            self.drop_tail(stmt, tail);
        }
    }

    /// Drops `stmt`'s `return`, `stmt` being the last statement of a block whose value a
    /// proc returns: a `return value` is left as the value, and an `if`/`else` chain, a
    /// `match` or a `with` has the `return` that ends each of its blocks dropped. In
    /// [`Tail::Bare`] a `match` arm's `return` with no value becomes an empty block that
    /// holds its comments.
    fn drop_tail(&self, stmt: &mut Stmt, tail: Tail) {
        match &mut stmt.kind {
            StmtKind::Return(values) if tail == Tail::Bare => {
                if !values.is_empty() {
                    return;
                }
                let mut end = Trivia::NONE;
                let mut trivia = mem::take(&mut stmt.trivia);
                trivia.lead_trailing();
                end.prepend_leading(trivia.take_leading());
                stmt.kind = StmtKind::Block(Block {
                    stmts: Vec::new(),
                    span: stmt.span,
                    closed: true,
                    end,
                });
                self.dropped.borrow_mut().push(stmt.span);
            }
            StmtKind::Return(values) => {
                let [value] = values.as_mut_slice() else {
                    return;
                };
                if !reads_back_alone(value) {
                    return;
                }
                let value = mem::replace(value, Expr::new(ExprKind::Error, Span::default()));
                stmt.kind = match value.kind {
                    ExprKind::If(stmt) => StmtKind::If(*stmt),
                    ExprKind::Match(stmt) => StmtKind::Match(*stmt),
                    ExprKind::With(with) => StmtKind::With {
                        scope: with.scope,
                        body: with.body,
                    },
                    ExprKind::Jailed(jailed) => StmtKind::Jailed {
                        jail: jailed.jail,
                        body: jailed.body,
                    },
                    kind => StmtKind::Expr(Expr { kind, ..value }),
                };
                self.dropped.borrow_mut().push(stmt.span);
            }
            StmtKind::If(first) if first.ends_in_else() => {
                let mut at = first;
                loop {
                    self.drop_return(&mut at.then, tail);
                    match &mut at.else_ {
                        Some(Else::If(next)) => at = next,
                        Some(Else::Block(block)) => break self.drop_return(block, tail),
                        None => break,
                    }
                }
            }
            StmtKind::Match(stmt) => {
                let kept = self.kept(&stmt.arms, &stmt.end, |arm| &arm.trivia);
                for (arm, _) in stmt.arms.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
                    match &mut arm.body.kind {
                        StmtKind::Block(block) => self.drop_return(block, tail),
                        _ => self.drop_tail(&mut arm.body, tail),
                    }
                }
            }
            StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } => {
                self.drop_return(body, tail);
            }
            _ => {}
        }
    }

    fn param(&self, param: &mut Param) {
        let Some(default) = &mut param.default else {
            return;
        };
        self.expr(default);
        if let Some(ty) = &param.ty {
            let given = self.infer(default, &mut Vec::new());
            if given.is_some_and(|kind| shape::same_type(&synthesized(kind), ty)) {
                param.ty = None;
            }
        }
    }

    fn body(&self, body: &mut Body) {
        let kept = self.kept(&body.settings, &body.end, |setting| &setting.trivia);
        for (setting, _) in body.settings.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
            match &mut setting.value {
                SettingValue::Expr(value) => {
                    unwrap_one(value);
                    self.expr(value);
                }
                SettingValue::Jitter { lo, hi, .. } => {
                    self.expr(lo);
                    self.expr(hi);
                }
                SettingValue::Block(block) => {
                    let outer = self.bind(|name| block_binds(block, name));
                    self.block(block);
                    self.bound.set(outer);
                }
                SettingValue::Slot(slot) => {
                    let outer = self.bind(|name| slot_binds(slot, name));
                    self.block(&mut slot.body);
                    self.bound.set(outer);
                }
                SettingValue::Body(body) => self.body(body),
            }
        }
    }

    /// Marks `sh` and `ok` bound for the proc or slot about to be settled when `binds` says
    /// it binds the name, or when the one around it is marked already. Returns the marks
    /// before, for the caller to restore once it is settled.
    fn bind(&self, binds: impl Fn(&str) -> bool) -> Bound {
        let outer = self.bound.get();
        self.bound.set(Bound {
            sh: outer.sh || binds(SH),
            ok: outer.ok || binds(OK),
        });
        outer
    }

    fn block(&self, block: &mut Block) {
        let kept = self.kept(&block.stmts, &block.end, |stmt| &stmt.trivia);
        for (stmt, _) in block.stmts.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
            self.stmt(stmt);
        }
    }

    fn stmt(&self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Let { value, .. }
            | StmtKind::LetMany { value, .. }
            | StmtKind::Expr(value) => self.expr(value),
            StmtKind::Assign { target, value, .. } => {
                self.expr(target);
                self.expr(value);
            }
            StmtKind::AssignMany { targets, value } => {
                for target in targets {
                    self.expr(target);
                }
                self.expr(value);
            }
            StmtKind::If(stmt) => self.if_stmt(stmt),
            StmtKind::Match(stmt) => self.match_stmt(stmt),
            StmtKind::For(stmt) => self.for_stmt(stmt),
            StmtKind::Parallel { max, body } => self.parallel(max.as_mut(), body),
            StmtKind::With { scope, body } => {
                self.expr(scope);
                self.block(body);
            }
            StmtKind::Jailed { jail, body } => {
                self.expr(jail);
                self.block(body);
            }
            StmtKind::Return(values) => {
                for value in values {
                    self.expr(value);
                }
            }
            StmtKind::Block(block) => self.block(block),
            StmtKind::Decl(decl) => self.decl(decl),
            StmtKind::Break | StmtKind::Continue | StmtKind::Shell(_) => {}
        }
        if !self.bound.get().sh {
            dollar(stmt);
        }
    }

    fn if_stmt(&self, stmt: &mut IfStmt) {
        let mut at = stmt;
        loop {
            self.expr(&mut at.cond);
            self.block(&mut at.then);
            match &mut at.else_ {
                Some(Else::If(next)) => at = next,
                Some(Else::Block(block)) => break self.block(block),
                None => break,
            }
        }
    }

    fn match_stmt(&self, stmt: &mut MatchStmt) {
        self.expr(&mut stmt.value);
        let kept = self.kept(&stmt.arms, &stmt.end, |arm| &arm.trivia);
        for (arm, _) in stmt.arms.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
            if let Some(guard) = &mut arm.guard {
                self.expr(guard);
            }
            self.stmt(&mut arm.body);
        }
    }

    /// A `parallel`, a statement or a value: `max`, then the branches or the loop.
    fn parallel(&self, max: Option<&mut Expr>, body: &mut ParallelBody) {
        if let Some(max) = max {
            self.expr(max);
        }
        match body {
            ParallelBody::Block(block) => self.block(block),
            ParallelBody::For(stmt) => self.for_stmt(stmt),
        }
    }

    fn for_stmt(&self, stmt: &mut ForStmt) {
        match &mut stmt.head.iter {
            ForIter::Expr(value) => self.expr(value),
            ForIter::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
        self.block(&mut stmt.body);
    }

    fn expr(&self, expr: &mut Expr) {
        match &mut expr.kind {
            ExprKind::List(items) => {
                let kept = self.kept_listed(items, |item| &item.trivia);
                for (item, _) in items.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
                    self.expr(item);
                }
            }
            ExprKind::Map(entries) => {
                let kept = self.kept_listed(entries, |entry| &entry.trivia);
                for (entry, _) in entries.iter_mut().zip(kept).filter(|(_, kept)| !kept) {
                    unquote(&mut entry.key);
                    self.expr(&mut entry.value);
                }
            }
            ExprKind::StructLit { name, fields, .. } => {
                // A `{` after a name that is not type-like opens a literal only on a written
                // first field, so that one keeps its value.
                let alone_first = name
                    .segments
                    .last()
                    .is_some_and(|last| type_like(&last.name));
                for (i, field) in fields.iter_mut().enumerate() {
                    self.expr(&mut field.value);
                    // `x: x` fills the field from the name in scope, which `x` alone says.
                    field.short = (i > 0 || alone_first)
                        && field.value.trivia.is_empty()
                        && matches!(&field.value.kind, ExprKind::Name(value) if *value == field.name.name);
                }
            }
            ExprKind::Paren(inner) => self.expr(inner),
            // `ask` reads only up to its first call, so that call stays as written.
            ExprKind::Ask(inner) => match &mut inner.kind {
                ExprKind::Call { callee, args } => self.call_parts(callee, args),
                _ => self.expr(inner),
            },
            ExprKind::Unary { operand, .. } => {
                self.expr(operand);
                parenthesize_piped(operand);
            }
            ExprKind::Binary { op, lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
                // A `|>` ends before `+ - * /`, so a chain on either side is its own.
                if matches!(
                    op,
                    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
                ) {
                    parenthesize_piped(lhs);
                    parenthesize_piped(rhs);
                }
            }
            ExprKind::Field { base, .. } => {
                self.expr(base);
                parenthesize_piped(base);
            }
            ExprKind::Index { base, index } => {
                self.expr(base);
                parenthesize_piped(base);
                self.expr(index);
            }
            ExprKind::Call { callee, args } => {
                self.call_parts(callee, args);
                parenthesize_piped(callee);
                self.pipe_call(callee, args);
            }
            ExprKind::If(stmt) => self.if_stmt(stmt),
            ExprKind::Match(stmt) => self.match_stmt(stmt),
            ExprKind::With(with) => {
                self.expr(&mut with.scope);
                self.block(&mut with.body);
            }
            ExprKind::Jailed(jailed) => {
                self.expr(&mut jailed.jail);
                self.block(&mut jailed.body);
            }
            ExprKind::Parallel(parallel) => {
                self.parallel(parallel.max.as_mut(), &mut parallel.body);
            }
            ExprKind::Proc(proc) => self.proc(proc, false),
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Str(_)
            | ExprKind::Shell(_)
            | ExprKind::Bool(_)
            | ExprKind::Nil
            | ExprKind::SelfRef
            | ExprKind::Name(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => {}
        }
    }

    /// Settles a call's `callee` and the values of its `args`, whatever the call is.
    fn call_parts(&self, callee: &mut Expr, args: &mut [Arg]) {
        self.expr(callee);
        for arg in args {
            self.expr(&mut arg.value);
        }
    }

    /// Writes the call of `callee` with `args`, whose parts are settled, as a `|>` step when
    /// it is a call on its own type's value (§3.8): `pipes_first` says so of the std function
    /// it calls, a `<pkg>.<f>` of a type package the imports bind or an `ok` no proc
    /// binds, and nothing makes it read differently as a step. The first argument is then
    /// the one the `|>` hands in, and the printer lays the chain out. A first argument that
    /// binds looser than `|>`, one joined by `||`, `&&`, a comparison, `in` or `??`, goes in
    /// parentheses; one that would not read back at the head of a chain stays a call.
    fn pipe_call(&self, callee: &Expr, args: &mut [Arg]) {
        let calls_own_type = match &callee.kind {
            ExprKind::Name(name) => {
                name == OK && !self.bound.get().ok && stdlib::pipes_first(None, OK)
            }
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => match &base.kind {
                ExprKind::Name(name) if base.trivia.is_empty() => self
                    .imports
                    .package(name)
                    .is_some_and(|package| stdlib::pipes_first(Some(package), &member.name)),
                _ => false,
            },
            _ => false,
        };
        let Some(first) = args.first_mut() else {
            return;
        };
        if !calls_own_type
            || first.pipe.is_some()
            || first.name.is_some()
            || first.mutable.is_some()
            || !callee.trivia.is_empty()
            || !first.trivia.is_empty()
            || !first.value.trivia.is_empty()
        {
            return;
        }
        let value = &mut first.value;
        if joins_looser_than_a_pipe(value) {
            let span = value.span;
            let inner = mem::replace(value, Expr::new(ExprKind::Error, span));
            *value = Expr::new(ExprKind::Paren(Box::new(inner)), span);
        } else if !heads_a_chain(value) {
            return;
        }
        // A `|>` the source did not write, so it has no span.
        first.pipe = Some(Span::default());
    }

    /// The type `expr` has by its syntax alone, or through a constant of this file;
    /// `seen` holds the constants being inferred, so a cycle infers nothing.
    fn infer(&self, expr: &Expr, seen: &mut Vec<String>) -> Option<TypeKind> {
        Some(match &expr.kind {
            ExprKind::Int(_) => TypeKind::Int,
            ExprKind::Float(_) => TypeKind::Float,
            ExprKind::Duration { .. } => TypeKind::Duration,
            ExprKind::Str(_) => TypeKind::String,
            ExprKind::Bool(_)
            | ExprKind::Unary {
                op: UnaryOp::Not, ..
            } => TypeKind::Bool,
            ExprKind::Paren(inner) => self.infer(inner, seen)?,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => self.infer(operand, seen)?,
            ExprKind::StructLit { name, .. } => TypeKind::Named(QName {
                segments: name
                    .segments
                    .iter()
                    .map(|segment| Ident {
                        name: segment.name.clone(),
                        span: Span::default(),
                    })
                    .collect(),
                span: Span::default(),
            }),
            ExprKind::List(items) => {
                TypeKind::List(Box::new(synthesized(self.one_type(items.iter(), seen)?)))
            }
            // A literal's keys are names, so it is keyed by `str` (§5.1).
            ExprKind::Map(entries) => TypeKind::Map(
                Box::new(synthesized(TypeKind::String)),
                Box::new(synthesized(
                    self.one_type(entries.iter().map(|e| &e.value), seen)?,
                )),
            ),
            ExprKind::Binary { op, lhs, rhs, .. } => match op {
                BinaryOp::Or | BinaryOp::And => TypeKind::Bool,
                op if op.is_comparison() => TypeKind::Bool,
                // The left side is a `T?`, which no syntax alone gives; the right side's
                // `T` is the result's.
                BinaryOp::Coalesce => self.infer(rhs, seen)?,
                _ => self.one_type([&**lhs, &**rhs].into_iter(), seen)?,
            },
            ExprKind::Name(name) => {
                let value = self.consts.get(name)?;
                if seen.contains(name) {
                    return None;
                }
                seen.push(name.clone());
                let ty = self.infer(value, seen);
                seen.pop();
                ty?
            }
            _ => return None,
        })
    }

    /// The one type every expression infers to; none for no expressions, two types, or
    /// only `fail(…)`s, which take the others' type.
    fn one_type<'e>(
        &self,
        exprs: impl Iterator<Item = &'e Expr>,
        seen: &mut Vec<String>,
    ) -> Option<TypeKind> {
        let mut exprs = exprs.filter(|expr| expr.fail_call().is_none());
        let first = self.infer(exprs.next()?, seen)?;
        for expr in exprs {
            if self.infer(expr, seen)? != first {
                return None;
            }
        }
        Some(first)
    }
}

fn item_trivia(item: &Item) -> &Trivia {
    match item {
        Item::Decl(decl) => &decl.trivia,
        Item::Daemon(daemon) => &daemon.trivia,
        Item::Test(test) => &test.trivia,
    }
}

/// The prelude function [`dollar`] rewrites a call of.
const SH: &str = "sh";

/// The prelude function [`Canon::pipe_call`] rewrites a call of.
const OK: &str = "ok";

/// Whether `proc` binds `name`: a parameter, or a local, loop variable or match binding in
/// a default or anywhere in its body, the blocks of an `if`, `match` or `with` value and
/// its local definitions included.
fn proc_binds(proc: &Proc, name: &str) -> bool {
    proc.params.iter().any(|param| {
        param.name.name == name || param.default.as_ref().is_some_and(|d| expr_binds(d, name))
    }) || block_binds(&proc.body, name)
}

/// Whether `slot` binds `name`, as [`proc_binds`] reads a proc.
fn slot_binds(slot: &Slot, name: &str) -> bool {
    slot.params.iter().any(|param| param.name.name == name) || block_binds(&slot.body, name)
}

/// Whether any statement of `block` binds `name`, as [`proc_binds`] reads a proc's body.
fn block_binds(block: &Block, name: &str) -> bool {
    block.stmts.iter().any(|stmt| stmt_binds(stmt, name))
}

/// Whether `stmt` binds `name`, itself or in its blocks, its expressions or the local
/// definition it declares.
fn stmt_binds(stmt: &Stmt, name: &str) -> bool {
    let own = match &stmt.kind {
        StmtKind::Let { name: bound, .. } => bound.name == name,
        StmtKind::LetMany { names, .. } => names.iter().any(|bound| bound.name.name == name),
        StmtKind::If(stmt) => if_binds(stmt, name),
        StmtKind::Match(stmt) => match_binds(stmt, name),
        StmtKind::For(stmt) => for_binds(stmt, name),
        StmtKind::Parallel { body, .. } => parallel_binds(body, name),
        StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } | StmtKind::Block(body) => {
            block_binds(body, name)
        }
        StmtKind::Decl(decl) => decl_binds(decl, name),
        StmtKind::Assign { .. }
        | StmtKind::AssignMany { .. }
        | StmtKind::Return(_)
        | StmtKind::Break
        | StmtKind::Continue
        | StmtKind::Shell(_)
        | StmtKind::Expr(_) => false,
    };
    own || stmt.exprs().into_iter().any(|expr| expr_binds(expr, name))
}

/// Whether `value` joins its operands by an operator that binds looser than `|>` (§6.1):
/// `||`, `&&`, a comparison, `in` or `??`, so `a ?? b |> f` is `a ?? (b |> f)`.
fn joins_looser_than_a_pipe(value: &Expr) -> bool {
    matches!(
        &value.kind,
        ExprKind::Binary { op, .. }
            if matches!(op, BinaryOp::Or | BinaryOp::And | BinaryOp::Coalesce)
                || op.is_comparison()
    )
}

/// Whether `value` reads back at the head of a `|>` chain, where the statement it starts
/// would read some words as another statement. It is not a map literal, a `$` value, an
/// `if`, `match`, `with`, `jailed`, `parallel`, inline proc or `ask` value, nor the name
/// `match`; and none of those starts it, as the left side of an operator, the base of a
/// field or an index, a callee, or the head of a chain of its own.
fn heads_a_chain(value: &Expr) -> bool {
    let mut first = value;
    loop {
        first = match &first.kind {
            ExprKind::Call { args, .. } if first.is_piped_call() => &args[0].value,
            ExprKind::Binary { lhs: inner, .. }
            | ExprKind::Field { base: inner, .. }
            | ExprKind::Index { base: inner, .. }
            | ExprKind::Call { callee: inner, .. } => inner,
            ExprKind::Map(_)
            | ExprKind::Shell(_)
            | ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_)
            | ExprKind::Proc(_)
            | ExprKind::Ask(_) => return false,
            ExprKind::Name(name) => return name != MATCH,
            _ => return true,
        };
    }
}

/// Puts `child`, an operand [`Canon::expr`] settled, in parentheses when it came back a
/// piped call: a chain reads on past a `+ - * /`, a `.`, a `[` or a `(` after it, and a
/// `!` or `-` before it takes only the head. Its comments move to the parentheses.
fn parenthesize_piped(child: &mut Expr) {
    if !child.is_piped_call() {
        return;
    }
    let trivia = mem::take(&mut child.trivia);
    let span = child.span;
    let inner = mem::replace(child, Expr::new(ExprKind::Error, span));
    *child = Expr::new(ExprKind::Paren(Box::new(inner)), span);
    child.trivia = trivia;
}

/// Whether `expr` binds `name` in the blocks of an `if`, `match` or `with` value in it.
fn expr_binds(expr: &Expr, name: &str) -> bool {
    let own = match &expr.kind {
        ExprKind::If(stmt) => if_binds(stmt, name),
        ExprKind::Match(stmt) => match_binds(stmt, name),
        ExprKind::With(with) => block_binds(&with.body, name),
        ExprKind::Jailed(jailed) => block_binds(&jailed.body, name),
        ExprKind::Parallel(parallel) => parallel_binds(&parallel.body, name),
        ExprKind::Proc(proc) => proc_binds(proc, name),
        _ => false,
    };
    own || expr
        .subexprs()
        .into_iter()
        .any(|inner| expr_binds(inner, name))
}

/// Whether the branches of a `parallel`, a statement or a value, bind `name`.
fn parallel_binds(body: &ParallelBody, name: &str) -> bool {
    match body {
        ParallelBody::Block(block) => block_binds(block, name),
        ParallelBody::For(stmt) => for_binds(stmt, name),
    }
}

/// Whether a block of an `if` chain binds `name`, or a head pattern does; its conditions
/// are its statement's or value's expressions.
fn if_binds(stmt: &IfStmt, name: &str) -> bool {
    let mut at = stmt;
    loop {
        if at.bindings().iter().any(|bound| bound.name == name) || block_binds(&at.then, name) {
            return true;
        }
        match &at.else_ {
            Some(Else::If(next)) => at = next,
            Some(Else::Block(block)) => return block_binds(block, name),
            None => return false,
        }
    }
}

/// Whether an arm of a `match` binds `name`, by its pattern or its statement.
fn match_binds(stmt: &MatchStmt, name: &str) -> bool {
    stmt.arms.iter().enumerate().any(|(index, arm)| {
        stmt.may_bind(index).iter().any(|bound| bound.name == name)
            || arm
                .guard
                .as_ref()
                .is_some_and(|guard| expr_binds(guard, name))
            || stmt_binds(&arm.body, name)
    })
}

/// Whether a `for` binds `name`, as a loop variable or in its body.
fn for_binds(stmt: &ForStmt, name: &str) -> bool {
    stmt.head.binds.iter().any(|bound| bound.name == name) || block_binds(&stmt.body, name)
}

/// Whether local definition `decl` binds `name` in what [`Canon::decl`] settles of it.
fn decl_binds(decl: &Decl, name: &str) -> bool {
    match &decl.value {
        DeclValue::Const(value) => expr_binds(value, name),
        DeclValue::Def(def) => {
            def.call
                .as_deref()
                .is_some_and(|call| expr_binds(call, name))
                || def.body.as_ref().is_some_and(|body| body_binds(body, name))
        }
        DeclValue::Proc(proc) => proc_binds(proc, name),
        DeclValue::Struct(decl) => decl
            .fields
            .iter()
            .filter_map(|field| field.default.as_ref())
            .any(|default| expr_binds(default, name)),
        DeclValue::StructBody(decl) => body_binds(&decl.body, name),
        DeclValue::Enum(_) | DeclValue::Alias(_) => false,
    }
}

/// Whether a setting of `body` binds `name`, in a value, a slot or a nested body.
fn body_binds(body: &Body, name: &str) -> bool {
    body.settings.iter().any(|setting| match &setting.value {
        SettingValue::Expr(value) => expr_binds(value, name),
        SettingValue::Jitter { lo, hi, .. } => expr_binds(lo, name) || expr_binds(hi, name),
        SettingValue::Block(block) => block_binds(block, name),
        SettingValue::Slot(slot) => slot_binds(slot, name),
        SettingValue::Body(body) => body_binds(body, name),
    })
}

/// A type the source did not write, so it has no span.
fn synthesized(kind: TypeKind) -> Type {
    Type {
        kind,
        span: Span::default(),
    }
}

/// Rewrites an `sh("…")` call that is the whole right side of a `:=`, `=` or `return`
/// into the `$` command that runs the same. A bare statement stays a call, since a `$`
/// line fails the run where the call does not (§7.9).
fn dollar(stmt: &mut Stmt) {
    let value = match &mut stmt.kind {
        StmtKind::Let { value, .. }
        | StmtKind::Assign {
            op: AssignOp::Set,
            value,
            ..
        } => value,
        StmtKind::Return(values) if values.len() == 1 => &mut values[0],
        _ => return,
    };
    let Some(command) = command(value) else {
        return;
    };
    // The command holds no `#{…}`, so there is no quote to keep.
    let line = ShellLine {
        command,
        quotes: Vec::new(),
    };
    *value = Expr::new(ExprKind::Shell(line), value.span);
    stmt.trivia.lead_trailing();
}

/// The `$` command an `sh("…")` call runs as written: one positional plain `"…"`
/// argument, not piped in, no comment anywhere in the call, and text a `$` line spells
/// the same.
fn command(expr: &Expr) -> Option<StrLit> {
    let ExprKind::Call { callee, args } = &expr.kind else {
        return None;
    };
    let [arg] = args.as_slice() else {
        return None;
    };
    if arg.pipe.is_some() {
        return None;
    }
    let ExprKind::Str(lit) = &arg.value.kind else {
        return None;
    };
    let quiet = [&expr.trivia, &callee.trivia, &arg.trivia, &arg.value.trivia]
        .into_iter()
        .all(Trivia::is_empty);
    if !quiet
        || !matches!(&callee.kind, ExprKind::Name(name) if name == "sh")
        || arg.name.is_some()
        || lit.kind != StrKind::Quoted
    {
        return None;
    }
    let text = lit.plain().filter(|text| fits_a_dollar_line(text))?;
    // A `$` line the source did not write, so it has no span.
    Some(StrLit {
        kind: StrKind::Shell,
        parts: vec![StrPart::Text(text)],
        span: Span::default(),
    })
}

/// Whether a `$` line written as `$ {text}` reads back as exactly `text`.
fn fits_a_dollar_line(text: &str) -> bool {
    reads_back_as_a_dollar_line(text)
        // A `$` line interpolates `#{`; the call keeps a literal one as it is written.
        && !text.contains("#{")
}

/// Whether `value`, returned by a `return` that ends a proc's body, reads back as the
/// same value written alone as the statement: not a `$` command, which as a statement
/// fails the run (§7.11), not one with a comment of its own, and not one whose first
/// word starts another statement: a map's `{` a block, an `if`, `match`, `with` or
/// `parallel` that is only its left side that statement, and a name `match` a match. A
/// `parallel` alone is not dropped either, for as a statement it gives no value. A piped
/// call's first
/// word is its piped value's.
fn reads_back_alone(value: &Expr) -> bool {
    // A `parallel` that starts a line is a statement that gives nothing (§4.11).
    if !value.trivia.is_empty() || matches!(value.kind, ExprKind::Shell(_) | ExprKind::Parallel(_))
    {
        return false;
    }
    if matches!(
        value.kind,
        ExprKind::If(_) | ExprKind::Match(_) | ExprKind::With(_) | ExprKind::Jailed(_)
    ) {
        return true;
    }
    let mut first = value;
    loop {
        first = match &first.kind {
            ExprKind::Call { args, .. } if first.is_piped_call() => &args[0].value,
            ExprKind::Binary { lhs: inner, .. }
            | ExprKind::Field { base: inner, .. }
            | ExprKind::Index { base: inner, .. }
            | ExprKind::Call { callee: inner, .. } => inner,
            ExprKind::Map(_)
            | ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_) => {
                return false;
            }
            ExprKind::Name(name) => return name != MATCH,
            _ => return true,
        };
    }
}

/// Unquotes a quoted key that a bare identifier spells the same.
fn unquote(key: &mut MapKey) {
    if key.quoted && is_identifier(&key.name) && Keyword::from_word(&key.name).is_none() {
        key.quoted = false;
    }
}

/// A setting's list of one item, `value`, as the item, unless the item is a list or a
/// map or a comment is on either.
fn unwrap_one(value: &mut Expr) {
    let ExprKind::List(items) = &mut value.kind else {
        return;
    };
    let [item] = items.as_mut_slice() else {
        return;
    };
    if value.trivia.is_empty()
        && item.trivia.is_empty()
        && !matches!(item.kind, ExprKind::List(_) | ExprKind::Map(_))
    {
        *value = items.pop().expect("the list holds one item");
    }
}
