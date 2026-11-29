//! The parser's last pass: puts each comment the lexer recorded, and the blank lines
//! between the nodes, on the node they belong to, by the rules [`Trivia`] documents.
//!
//! The pass collects every node that carries trivia, and every closing `}` that has an
//! `end`, in one walk of the finished tree. Each comment then finds its node through the
//! tokens around it: the one before it on its line, the one after it, or the closer it
//! sits before. Attachment is total: every comment lands on exactly one node or `end`,
//! the file's own if nothing else fits, so a broken file loses none either. Last, each
//! declaration of any kind, struct field, schema field or slot, and enum member takes its
//! description from the comments leading it, and the file takes its own from the `///`
//! lines that open the comments leading its first import or declaration.

use crate::ast::{
    join_doc, Block, Body, Comment, Decl, DeclValue, Else, Expr, ExprKind, File, ForHead, ForIter,
    ForStmt, IfStmt, Item, MatchStmt, ParallelBody, PatternKind, Proc, Setting, SettingValue, Stmt,
    StmtKind, Trivia,
};
use crate::diag::Span;
use crate::doc::proc_description;
use crate::lexer::{Token, TokenKind};

/// Attaches the comments and blank lines of a `package` file to its tree. `tokens` are
/// the file's top-level tokens and `comments` the lexer's comment spans.
pub(crate) fn attach_file(file: &mut File, src: &str, tokens: &[Token], comments: &[Span]) {
    let mut tree = Tree::with_capacity(tokens.len());
    for import in &mut file.imports {
        tree.node(import.span, &mut import.trivia);
    }
    for item in &mut file.items {
        tree.item(item);
    }
    tree.attach(src, tokens, comments, &mut file.end);
    let first_import = file
        .imports
        .first()
        .map(|import| (import.span.start, &import.trivia));
    let first_item = file.items.first().map(|item| {
        let trivia = match item {
            Item::Decl(decl) => &decl.trivia,
            Item::Daemon(daemon) => &daemon.trivia,
            Item::Test(test) => &test.trivia,
        };
        (item.span().start, trivia)
    });
    let first = match (first_import, first_item) {
        (Some(import), Some(item)) => Some(if item.0 < import.0 { item } else { import }),
        (import, item) => import.or(item),
    };
    file.description = first.and_then(|(_, trivia)| join_doc(trivia.header_lines()));
}

/// Attaches the comments and blank lines of a settings file to its body, whose `end`
/// is the end of the file.
pub(crate) fn attach_settings(body: &mut Body, src: &str, tokens: &[Token], comments: &[Span]) {
    let mut tree = Tree::with_capacity(tokens.len());
    for setting in &mut body.settings {
        tree.setting(setting);
    }
    tree.attach(src, tokens, comments, &mut body.end);
}

/// A description a node's leading comments fill, and how it reads them.
enum Described<'t> {
    /// The plain text of the `///` lines, [`Trivia::description`].
    Plain(&'t mut Option<String>),
    /// The summary of a proc's `///` lines, the lines before its first blank line,
    /// [`proc_description`]: its parameters and what it returns are no part of it.
    Proc(&'t mut Option<String>),
}

impl<'t> Described<'t> {
    /// How the declaration with value `value` reads its description into `description`.
    fn of(value: &DeclValue, description: &'t mut Option<String>) -> Self {
        match value {
            DeclValue::Proc(_) => Self::Proc(description),
            _ => Self::Plain(description),
        }
    }
}

/// A node that carries trivia, and the description its leading comments fill, for a
/// declaration of any kind, a struct field, a schema field or slot, or an enum member.
struct Slot<'t> {
    span: Span,
    trivia: &'t mut Trivia,
    description: Option<Described<'t>>,
}

/// Every trivia carrier of a tree, in pre-order, and every closing `}` with an `end`.
struct Tree<'t> {
    nodes: Vec<Slot<'t>>,
    /// Each `end` by its container's span, which ends at the `}`.
    ends: Vec<(Span, &'t mut Trivia)>,
}

impl<'t> Tree<'t> {
    /// Room for about as many nodes as the file has tokens, which a tree seldom
    /// outgrows.
    fn with_capacity(tokens: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(tokens),
            ends: Vec::new(),
        }
    }

    fn node(&mut self, span: Span, trivia: &'t mut Trivia) {
        self.nodes.push(Slot {
            span,
            trivia,
            description: None,
        });
    }

    fn described(
        &mut self,
        span: Span,
        trivia: &'t mut Trivia,
        description: &'t mut Option<String>,
    ) {
        self.nodes.push(Slot {
            span,
            trivia,
            description: Some(Described::Plain(description)),
        });
    }

    fn end(&mut self, span: Span, end: &'t mut Trivia) {
        self.ends.push((span, end));
    }

    fn item(&mut self, item: &'t mut Item) {
        match item {
            Item::Decl(decl) => self.decl(decl),
            Item::Daemon(daemon) => {
                self.node(daemon.span, &mut daemon.trivia);
                self.body(&mut daemon.body);
            }
            Item::Test(test) => {
                self.node(test.span, &mut test.trivia);
                self.block(&mut test.body);
            }
        }
    }

    fn decl(&mut self, decl: &'t mut Decl) {
        let at = self.nodes.len();
        self.node(decl.span, &mut decl.trivia);
        self.nodes[at].description = Some(Described::of(&decl.value, &mut decl.description));
        self.decl_parts(&mut decl.value);
    }

    /// A proc, declared or written inline: its parameters, then its block.
    fn proc(&mut self, proc: &'t mut Proc) {
        for param in &mut proc.params {
            self.node(param.span, &mut param.trivia);
            if let Some(default) = &mut param.default {
                self.expr(default);
            }
        }
        self.block(&mut proc.body);
    }

    /// A declaration's parts, without the declaration itself: a local one's statement
    /// is the node, at the same span (reference §5.6), and takes its description.
    fn decl_parts(&mut self, value: &'t mut DeclValue) {
        match value {
            DeclValue::Const(value) => self.expr(value),
            DeclValue::Def(def) => {
                if let Some(call) = &mut def.call {
                    self.expr(call);
                }
                if let Some(body) = &mut def.body {
                    self.body(body);
                }
            }
            DeclValue::Proc(proc) => self.proc(proc),
            DeclValue::Struct(decl) => {
                for field in &mut decl.fields {
                    self.described(field.span, &mut field.trivia, &mut field.description);
                    if let Some(default) = &mut field.default {
                        self.expr(default);
                    }
                }
                self.end(decl.span, &mut decl.end);
            }
            DeclValue::Enum(decl) => {
                for member in &mut decl.members {
                    self.described(member.span, &mut member.trivia, &mut member.description);
                    for value in &mut member.values {
                        self.node(value.ty.span, &mut value.trivia);
                    }
                }
                self.end(decl.span, &mut decl.end);
            }
            DeclValue::Schema(decl) => {
                for field in &mut decl.fields {
                    self.described(field.span, &mut field.trivia, &mut field.description);
                    if let Some(default) = &mut field.default {
                        self.expr(default);
                    }
                }
                self.end(decl.span, &mut decl.end);
            }
            DeclValue::Instance(decl) => self.body(&mut decl.body),
            DeclValue::Alias(_) => {}
        }
    }

    fn body(&mut self, body: &'t mut Body) {
        for setting in &mut body.settings {
            self.setting(setting);
        }
        self.end(body.span, &mut body.end);
    }

    fn setting(&mut self, setting: &'t mut Setting) {
        self.node(setting.span, &mut setting.trivia);
        match &mut setting.value {
            SettingValue::Expr(value) => self.expr(value),
            SettingValue::Jitter { lo, hi, .. } => {
                self.expr(lo);
                self.expr(hi);
            }
            SettingValue::Block(block) => self.block(block),
            SettingValue::Slot(slot) => {
                for param in &mut slot.params {
                    self.node(param.span, &mut param.trivia);
                }
                self.block(&mut slot.body);
            }
            SettingValue::Body(body) => self.body(body),
        }
    }

    fn block(&mut self, block: &'t mut Block) {
        for stmt in &mut block.stmts {
            self.stmt(stmt);
        }
        self.end(block.span, &mut block.end);
    }

    fn stmt(&mut self, stmt: &'t mut Stmt) {
        let at = self.nodes.len();
        self.node(stmt.span, &mut stmt.trivia);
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
            StmtKind::Decl(decl) => {
                self.nodes[at].description =
                    Some(Described::of(&decl.value, &mut decl.description));
                self.decl_parts(&mut decl.value);
            }
            // A string's `#{…}`s hold no recorded comment.
            StmtKind::Break | StmtKind::Continue | StmtKind::Shell(_) => {}
        }
    }

    fn if_stmt(&mut self, stmt: &'t mut IfStmt) {
        self.expr(&mut stmt.cond);
        self.block(&mut stmt.then);
        match &mut stmt.else_ {
            Some(Else::If(next)) => self.if_stmt(next),
            Some(Else::Block(block)) => self.block(block),
            None => {}
        }
    }

    fn match_stmt(&mut self, stmt: &'t mut MatchStmt) {
        self.expr(&mut stmt.value);
        for arm in &mut stmt.arms {
            self.node(arm.span, &mut arm.trivia);
            if let PatternKind::Member {
                places: Some(places),
                ..
            } = &mut arm.pattern.kind
            {
                for place in places {
                    self.node(place.span, &mut place.trivia);
                }
            }
            if let Some(guard) = &mut arm.guard {
                self.expr(guard);
            }
            self.stmt(&mut arm.body);
        }
        self.end(stmt.span, &mut stmt.end);
    }

    /// A `parallel`, a statement or a value: `max`, then the branches or the loop.
    fn parallel(&mut self, max: Option<&'t mut Expr>, body: &'t mut ParallelBody) {
        if let Some(max) = max {
            self.expr(max);
        }
        match body {
            ParallelBody::Block(block) => self.block(block),
            ParallelBody::For(stmt) => self.for_stmt(stmt),
        }
    }

    fn for_stmt(&mut self, stmt: &'t mut ForStmt) {
        self.head(&mut stmt.head);
        self.block(&mut stmt.body);
    }

    fn head(&mut self, head: &'t mut ForHead) {
        match &mut head.iter {
            ForIter::Expr(value) => self.expr(value),
            ForIter::Range { lo, hi } => {
                self.expr(lo);
                self.expr(hi);
            }
        }
    }

    fn expr(&mut self, expr: &'t mut Expr) {
        self.node(expr.span, &mut expr.trivia);
        match &mut expr.kind {
            ExprKind::List(items) => {
                for item in items {
                    self.expr(item);
                }
            }
            ExprKind::Map(entries) => {
                for entry in entries {
                    self.node(entry.span, &mut entry.trivia);
                    self.expr(&mut entry.value);
                }
            }
            ExprKind::StructLit { fields, .. } => {
                for field in fields {
                    self.node(field.span, &mut field.trivia);
                    self.expr(&mut field.value);
                }
            }
            ExprKind::Paren(inner) | ExprKind::Ask(inner) => self.expr(inner),
            ExprKind::Unary { operand, .. } => self.expr(operand),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Field { base, .. } => self.expr(base),
            ExprKind::Index { base, index } => {
                self.expr(base);
                self.expr(index);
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
            ExprKind::Proc(proc) => self.proc(proc),
            ExprKind::Call { callee, args } => {
                // A piped first argument is written before the callee, so pre-order
                // visits it first.
                let piped = args.first().is_some_and(|arg| arg.pipe.is_some());
                let (before, after) = args.split_at_mut(usize::from(piped));
                for arg in before {
                    self.node(arg.span, &mut arg.trivia);
                    self.expr(&mut arg.value);
                }
                self.expr(callee);
                for arg in after {
                    self.node(arg.span, &mut arg.trivia);
                    self.expr(&mut arg.value);
                }
            }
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

    /// Stores the blank-line counts, then puts each comment on its node, or on `root`,
    /// the `end` of the whole file, and fills each description from them.
    fn attach(mut self, src: &str, tokens: &[Token], comments: &[Span], root: &mut Trivia) {
        // Pre-order is sorted already unless recovery built an odd span; stability
        // keeps the outermost node first among those starting at one offset.
        if !self.nodes.is_sorted_by_key(|slot| slot.span.start) {
            self.nodes.sort_by_key(|slot| slot.span.start);
        }
        let mut last = None;
        for slot in &mut self.nodes {
            if last != Some(slot.span.start) {
                last = Some(slot.span.start);
                let blank_lines = blank_lines_before(src, slot.span.start);
                slot.trivia.set_blank_lines(blank_lines);
            }
        }
        for (span, end) in &mut self.ends {
            if let Some(closer) = closer_start(src, *span) {
                end.set_blank_lines(blank_lines_before(src, closer));
            }
        }
        root.set_blank_lines(blank_lines_before(src, src.len()));
        if comments.is_empty() {
            return;
        }

        self.ends.sort_by_key(|(span, _)| span.end);
        let places = Places {
            src,
            tokens,
            nodes: &self.nodes,
            ends: &self.ends,
            by_end: Vec::new(),
            token_at: 0,
            node_at: 0,
        };
        let comment_places: Vec<Place> = places.all(comments);
        // Comments come in runs, a block of `//` lines leading one node, so each run
        // is added at once.
        let mut at = 0;
        for run in comment_places.chunk_by(|a, b| a == b) {
            let spans = &comments[at..at + run.len()];
            at += run.len();
            let run_comments = spans.iter().map(|&span| Comment {
                text: src[span.start..span.end].to_string(),
                span,
                blank_lines: blank_lines_before(src, span.start),
            });
            match run[0] {
                Place::Leading(i) => self.nodes[i].trivia.extend_leading(run_comments),
                Place::Trailing(i) => self.nodes[i].trivia.extend_trailing(run_comments),
                Place::End(i) => self.ends[i].1.extend_leading(run_comments),
                Place::Root => root.extend_leading(run_comments),
            }
        }
        for slot in &mut self.nodes {
            match &mut slot.description {
                Some(Described::Plain(description)) => **description = slot.trivia.description(),
                Some(Described::Proc(description)) => {
                    **description = proc_description(slot.trivia);
                }
                None => {}
            }
        }
    }
}

/// Where a comment goes: a node's leading or trailing comments, by its index in the
/// sorted nodes, an `end`, by its index in the sorted ends, or the file's own `end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Leading(usize),
    Trailing(usize),
    End(usize),
    Root,
}

/// The lookups that place comments, over the collected nodes sorted by start and the
/// ends sorted by their `}`.
struct Places<'a, 't> {
    src: &'a str,
    /// The file's top-level tokens, `Newline`s included, ending in `Eof`.
    tokens: &'a [Token],
    nodes: &'a [Slot<'t>],
    ends: &'a [(Span, &'t mut Trivia)],
    /// Node indexes by where each node ends, the outermost first; built on first use,
    /// since a file of own-line comments never needs it.
    by_end: Vec<usize>,
    /// The first token not ending before the last comment placed, and the first node
    /// not starting before the token after it: comments come in source order, so both
    /// only move forward.
    token_at: usize,
    node_at: usize,
}

impl Places<'_, '_> {
    fn all(mut self, comments: &[Span]) -> Vec<Place> {
        comments.iter().map(|&span| self.place(span)).collect()
    }

    /// Applies [`Trivia`]'s rules in order; the last always places.
    fn place(&mut self, comment: Span) -> Place {
        // `Eof` ends at the end of the file, after every comment.
        while self.tokens[self.token_at].span.end <= comment.start {
            self.token_at += 1;
        }
        let after = self.token_at;
        let prev = self.before(after);
        let next = (after..self.tokens.len())
            .find(|&i| self.tokens[i].kind != TokenKind::Newline)
            .expect("the tokens end in `Eof`");
        let next = &self.tokens[next];

        // After code on its line, a `,` or `;` after that code skipped.
        if let Some(prev) = prev {
            let gap = &self.src[self.tokens[prev].span.end..comment.start];
            if !gap.contains('\n') {
                let anchor = match self.tokens[prev].kind {
                    TokenKind::Comma | TokenKind::Semi => self.before(prev).unwrap_or(prev),
                    _ => prev,
                };
                if let Some(i) = self.ending_at(self.tokens[anchor].span.end) {
                    return Place::Trailing(i);
                }
            }
        }
        // Before a node: the outermost one starting there.
        while self
            .nodes
            .get(self.node_at)
            .is_some_and(|slot| slot.span.start < next.span.start)
        {
            self.node_at += 1;
        }
        if self
            .nodes
            .get(self.node_at)
            .is_some_and(|slot| slot.span.start == next.span.start)
        {
            return Place::Leading(self.node_at);
        }
        match next.kind {
            TokenKind::Eof => return Place::Root,
            TokenKind::RBrace => {
                let at = self
                    .ends
                    .partition_point(|(span, _)| span.end < next.span.end);
                if self
                    .ends
                    .get(at)
                    .is_some_and(|(span, _)| span.end == next.span.end)
                {
                    return Place::End(at);
                }
            }
            _ => {}
        }
        // Before any other closer: the last item, a `,` after it skipped. A `|>` that
        // starts its line closes the step before it, so the piped value it ends holds it.
        if matches!(
            next.kind,
            TokenKind::RBracket | TokenKind::RParen | TokenKind::RBrace | TokenKind::PipeGt
        ) {
            let last = prev.and_then(|prev| match self.tokens[prev].kind {
                TokenKind::Comma => self.before(prev),
                _ => Some(prev),
            });
            if let Some(i) = last.and_then(|last| self.ending_at(self.tokens[last].span.end)) {
                return Place::Trailing(i);
            }
        }
        match self.innermost_around(comment) {
            Some(i) => Place::Trailing(i),
            None => Place::Root,
        }
    }

    /// The index of the last token before `i` that is not a `Newline`.
    fn before(&self, i: usize) -> Option<usize> {
        (0..i)
            .rev()
            .find(|&i| self.tokens[i].kind != TokenKind::Newline)
    }

    /// The outermost node ending at `end`.
    fn ending_at(&mut self, end: usize) -> Option<usize> {
        if self.by_end.is_empty() {
            // Nodes are sorted by start, so among those ending together the outermost,
            // which starts first, comes first.
            self.by_end = (0..self.nodes.len()).collect();
            let nodes = self.nodes;
            self.by_end.sort_by_key(|&i| nodes[i].span.end);
        }
        let at = self
            .by_end
            .partition_point(|&i| self.nodes[i].span.end < end);
        self.by_end
            .get(at)
            .copied()
            .filter(|&i| self.nodes[i].span.end == end)
    }

    /// The innermost node whose span holds `comment`.
    fn innermost_around(&self, comment: Span) -> Option<usize> {
        let starts = self
            .nodes
            .partition_point(|slot| slot.span.start <= comment.start);
        (0..starts)
            .rev()
            .find(|&i| self.nodes[i].span.end >= comment.end)
    }
}

/// Where the `}` closing a container spanning `span` starts, if it closed with one.
fn closer_start(src: &str, span: Span) -> Option<usize> {
    (span.end > span.start && src.as_bytes()[span.end - 1] == b'}').then(|| span.end - 1)
}

/// The blank lines right before `pos`: the lines holding only blanks between the last
/// thing written before it and it, or every line before it at the start of the file.
fn blank_lines_before(src: &str, pos: usize) -> u32 {
    let mut newlines = 0usize;
    for &byte in src.as_bytes()[..pos].iter().rev() {
        match byte {
            b'\n' => newlines += 1,
            b' ' | b'\t' | b'\r' => {}
            // The first line break only ends the line the last thing is on.
            _ => return count(newlines.saturating_sub(1)),
        }
    }
    count(newlines)
}

fn count(lines: usize) -> u32 {
    u32::try_from(lines).unwrap_or(u32::MAX)
}
