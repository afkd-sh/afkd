//! The tree to text: each node as a [`Doc`], and the block printer that lays out the
//! line-level items of a file or body and owns what sits between them: blank lines,
//! own-line comments and alignment runs. Each item is rendered before it is padded, so
//! alignment never changes how a line wraps, and literals are copied from the source so
//! their spelling and value never change.

use std::fmt::Write as _;
use std::mem;

use unicode_width::UnicodeWidthStr;

use super::doc::{render, Doc, Fence, Shift, INDENT};
use crate::ast::{
    Arg, Block, Body, Comment, Decl, DeclValue, DefKind, Else, EnumMember, Expr, ExprKind, File,
    ForHead, ForIter, ForStmt, Ident, IfStmt, Import, Item, MapEntry, MatchArm, MatchStmt, Member,
    ParallelBody, Param, PatternKind, QName, SchemaField, Setting, SettingValue, SlotParam, Stmt,
    StmtKind, StrKind, StrLit, Trivia, Type, TypeKind,
};
use crate::diag::Span;
use crate::lexer::lex;

/// A package file's canonical text.
pub(super) fn file(file: &File, src: &str) -> String {
    let mut printer = Printer::new(src);
    let mut sections = Vec::new();
    let (header, imports) = printer.imports(&file.imports);
    sections.extend([header, imports]);
    let items = printer.items(&file.items);
    sections.push(Printer::lines(items, &file.end, 0));
    finish(src, sections)
}

/// A settings file's canonical text.
pub(super) fn settings(body: &Body, src: &str) -> String {
    let mut printer = Printer::new(src);
    let settings = printer.settings(&body.settings, 0);
    let text = Printer::lines(settings, &body.end, 0);
    finish(src, vec![text])
}

/// The file's `#!` line, then its non-empty sections a blank line apart, ending in one
/// line break.
fn finish(src: &str, sections: Vec<String>) -> String {
    let mut out = String::new();
    if src.starts_with("#!") {
        let line = src.lines().next().unwrap_or_default();
        out.push_str(line.trim_end_matches('\r'));
        out.push('\n');
    }
    let body: Vec<String> = sections.into_iter().filter(|s| !s.is_empty()).collect();
    if !body.is_empty() {
        out.push_str(&body.join("\n\n"));
        out.push('\n');
    }
    out
}

/// The kinds of top-level declaration, between which a blank line always sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Const,
    Struct,
    Enum,
    Schema,
    Instance,
    Proc,
    Def(DefKind),
    Daemon,
}

fn item_kind(item: &Item) -> ItemKind {
    match item {
        Item::Decl(decl) => match &decl.value {
            // An alias lines up with the constants beside it.
            DeclValue::Const(_) | DeclValue::Alias(_) => ItemKind::Const,
            DeclValue::Struct(_) => ItemKind::Struct,
            DeclValue::Enum(_) => ItemKind::Enum,
            DeclValue::Schema(_) => ItemKind::Schema,
            DeclValue::Instance(_) => ItemKind::Instance,
            DeclValue::Proc(_) => ItemKind::Proc,
            DeclValue::Def(def) => ItemKind::Def(def.kind),
        },
        Item::Daemon(_) => ItemKind::Daemon,
    }
}

/// One line-level item, rendered, for the block printer.
struct Entry<'t> {
    /// The comments on the lines before it.
    leading: &'t [Comment],
    /// The blank lines before its first line, at most one.
    blank: u32,
    /// The blank lines between its last leading comment and its code, at most one.
    gap: u32,
    /// The code, rendered at the block's indent: its first line without the indent.
    code: String,
    /// The text the code starts with that an alignment run pads: a setting's key or a
    /// constant's name.
    key: Option<String>,
    /// Whether, on one line, it may join an alignment run.
    joins: bool,
    /// The comments after its code, on its last line.
    trailing: Vec<Comment>,
}

impl Entry<'_> {
    fn one_line(&self) -> bool {
        self.joins && !self.code.contains('\n')
    }
}

/// What an item's builder gives the block printer.
struct Code {
    doc: Doc,
    key: Option<String>,
    joins: bool,
}

impl Code {
    fn new(doc: Doc) -> Self {
        Self {
            doc,
            key: None,
            joins: true,
        }
    }

    /// Code that never joins an alignment run: a setting whose value is a block, a
    /// slot or a nested body.
    fn alone(doc: Doc) -> Self {
        Self {
            doc,
            key: None,
            joins: false,
        }
    }
}

/// One item of a comma list: its document, leading comments included, and the
/// documents of its trailing comments, which print after its comma.
struct ListItem {
    doc: Doc,
    trailing: Vec<Doc>,
}

struct Printer<'s> {
    src: &'s str,
    /// Every comment's span, in source order.
    comments: Vec<Span>,
    /// The indent of the line-level item being built.
    indent: usize,
    /// Where that item ends.
    item_end: usize,
    /// The comments trailing a node inside that item which ends where it ends.
    hoisted: Vec<Comment>,
}

impl<'s> Printer<'s> {
    fn new(src: &'s str) -> Self {
        Self {
            src,
            comments: lex(src).comments,
            indent: 0,
            item_end: 0,
            hoisted: Vec::new(),
        }
    }

    fn slice(&self, span: Span) -> &'s str {
        &self.src[span.start..span.end]
    }

    /// Lays out `entries` at `indent`, then the comments of `end`, as lines joined by
    /// line breaks, each indented, with no break after the last.
    fn lines(mut entries: Vec<Entry<'_>>, end: &Trivia, indent: usize) -> String {
        let mut start = 0;
        for i in 1..=entries.len() {
            let breaks = i == entries.len()
                || entries[i].blank > 0
                || !entries[i].leading.is_empty()
                || !entries[i - 1].one_line()
                || !entries[i].one_line();
            if breaks {
                align(&mut entries[start..i]);
                start = i;
            }
        }

        let pad = " ".repeat(indent);
        let mut lines: Vec<String> = Vec::new();
        let comment = |lines: &mut Vec<String>, blank: u32, comment: &Comment| {
            lines.extend((0..blank.min(1)).map(|_| String::new()));
            lines.push(format!("{pad}{}", comment_text(comment)));
        };
        for entry in &entries {
            lines.extend((0..entry.blank).map(|_| String::new()));
            for (i, c) in entry.leading.iter().enumerate() {
                comment(&mut lines, if i == 0 { 0 } else { c.blank_lines }, c);
            }
            if !entry.leading.is_empty() {
                lines.extend((0..entry.gap).map(|_| String::new()));
            }
            lines.push(format!("{pad}{}", entry.code));
        }
        for (i, c) in end.leading().iter().enumerate() {
            let blank = if i == 0 && entries.is_empty() {
                0
            } else {
                c.blank_lines
            };
            comment(&mut lines, blank, c);
        }
        lines.join("\n")
    }

    /// Entries for the items of a file.
    fn items<'t>(&mut self, items: &'t [Item]) -> Vec<Entry<'t>> {
        let mut entries = Vec::with_capacity(items.len());
        let mut prev = None;
        for item in items {
            let kind = item_kind(item);
            let blank = match prev {
                None => 0,
                Some(prev) if prev != kind => 1,
                Some(_) => first_gap(item_trivia(item)),
            };
            prev = Some(kind);
            entries.push(self.item(item, blank));
        }
        entries
    }

    /// Entries for settings at `indent`.
    fn settings<'t>(&mut self, settings: &'t [Setting], indent: usize) -> Vec<Entry<'t>> {
        settings
            .iter()
            .enumerate()
            .map(|(i, setting)| {
                let blank = if i == 0 {
                    0
                } else if is_slot(setting) || is_slot(&settings[i - 1]) {
                    1
                } else {
                    first_gap(&setting.trivia)
                };
                self.entry(indent, setting.span, &setting.trivia, blank, |p| {
                    p.setting(setting)
                })
            })
            .collect()
    }

    /// One line-level item: its code built at `indent`, ending at `span`'s end.
    fn entry<'t>(
        &mut self,
        indent: usize,
        span: Span,
        trivia: &'t Trivia,
        blank: u32,
        build: impl FnOnce(&mut Self) -> Code,
    ) -> Entry<'t> {
        // The item may sit inside another's block: keep that one's state.
        let outer_indent = mem::replace(&mut self.indent, indent);
        let outer_end = mem::replace(&mut self.item_end, span.end);
        let outer_hoisted = mem::take(&mut self.hoisted);
        let code = build(self);
        let mut trailing = trivia.trailing().to_vec();
        trailing.append(&mut self.hoisted);
        trailing.sort_by_key(|c| c.span.start);
        self.indent = outer_indent;
        self.item_end = outer_end;
        self.hoisted = outer_hoisted;
        Entry {
            leading: trivia.leading(),
            blank,
            gap: trivia.blank_lines().min(1),
            code: render(&code.doc, indent),
            key: code.key,
            joins: code.joins,
            trailing,
        }
    }

    /// The braces of a block laid out over lines: `inner` is its lines at one indent
    /// deeper than the item's.
    fn braces(&self, inner: &str) -> Doc {
        if inner.is_empty() {
            return Doc::text("{ }");
        }
        let pad = " ".repeat(self.indent);
        Doc::Raw(format!("{{\n{inner}\n{pad}}}"))
    }

    /// Whether braces spanning `span` were written on one line with no comment.
    fn quiet_line(&self, span: Span) -> bool {
        !self.slice(span).contains('\n') && !self.has_comment(span)
    }

    fn has_comment(&self, span: Span) -> bool {
        let at = self.comments.partition_point(|c| c.start < span.start);
        self.comments.get(at).is_some_and(|c| c.start < span.end)
    }

    /// The file's header comments, and its imports, in order. The leading comments of
    /// the import written first, up to their last blank line, are the file's header and
    /// stay at the top; any others travel with their import.
    fn imports(&mut self, imports: &[Import]) -> (String, String) {
        let Some(first) = imports.iter().min_by_key(|import| import.span.start) else {
            return (String::new(), String::new());
        };
        let comments = first.trivia.leading();
        let split = if first.trivia.blank_lines() > 0 {
            comments.len()
        } else {
            (1..comments.len())
                .rev()
                .find(|&i| comments[i].blank_lines > 0)
                .unwrap_or(0)
        };
        let header = Self::lines(Vec::new(), &header_trivia(&comments[..split]), 0);

        let entries = imports
            .iter()
            .map(|import| {
                let mut entry = self.entry(0, import.span, &import.trivia, 0, |p| {
                    let mut text = format!("import {}", p.slice(import.path_span));
                    if let Some(alias) = &import.alias {
                        text.push_str(" as ");
                        text.push_str(&alias.name);
                    }
                    Code::new(Doc::text(text))
                });
                if std::ptr::eq(import, first) {
                    entry.leading = &comments[split..];
                }
                entry
            })
            .collect();
        (header, Self::lines(entries, &Trivia::NONE, 0))
    }

    fn item<'t>(&mut self, item: &'t Item, blank: u32) -> Entry<'t> {
        match item {
            Item::Decl(decl) => self.entry(0, decl.span, &decl.trivia, blank, |p| p.decl(decl)),
            Item::Daemon(daemon) => self.entry(0, daemon.span, &daemon.trivia, blank, |p| {
                Code::new(Doc::Concat(vec![
                    Doc::text("daemon "),
                    p.body(&daemon.body),
                ]))
            }),
        }
    }

    /// `name :: value`, a constant or the call that makes an agent.
    fn constant(&mut self, name: Doc, value: &Expr) -> Code {
        let value = self.expr(value);
        Self::aligned(name, value, self.indent)
    }

    /// `name :: value` at `indent`, whose name joins an alignment run when on one line.
    fn aligned(name: Doc, value: Doc, indent: usize) -> Code {
        let key = render(&name, indent);
        let doc = Doc::Concat(vec![name, Doc::text(" :: "), value]);
        Code {
            doc,
            key: (!key.contains('\n')).then_some(key),
            joins: true,
        }
    }

    fn decl(&mut self, decl: &Decl) -> Code {
        let name = Doc::text(&decl.name.name);
        match &decl.value {
            DeclValue::Const(value) => self.constant(name, value),
            // An agent prints as the call that makes it (§9.1).
            DeclValue::Def(def) if def.call.is_some() => {
                self.constant(name, def.call.as_deref().expect("matched above"))
            }
            DeclValue::Def(def) => {
                let mut docs = vec![name, Doc::text(" :: "), Doc::text(def.kind.as_str())];
                if let Some(arg) = &def.arg {
                    docs.push(Doc::text(format!("({})", qname(arg))));
                }
                if let Some(ret) = &def.ret {
                    docs.push(Doc::text(self.rets(std::slice::from_ref(ret))));
                }
                if let Some(body) = &def.body {
                    docs.extend([Doc::text(" "), self.body(body)]);
                }
                Code::new(Doc::Concat(docs))
            }
            DeclValue::Proc(proc) => {
                let params = proc.params.iter().map(|p| self.param(p)).collect();
                let mut docs = vec![
                    name,
                    Doc::text(" :: proc"),
                    comma_group("(", ")", "()", params, false),
                ];
                let rets = self.rets(&proc.rets);
                if !rets.is_empty() {
                    docs.push(Doc::text(rets));
                }
                docs.extend([Doc::text(" "), self.block(&proc.body)]);
                Code::new(Doc::Concat(docs))
            }
            DeclValue::Struct(decl) => {
                let fields = self.decl_items(
                    decl.span,
                    &decl.end,
                    &decl.fields,
                    |field| (field.span, &field.trivia),
                    |p, field| Doc::text(p.typed(&field.name, field.ty.as_ref())),
                );
                Code::new(Doc::Concat(vec![name, Doc::text(" :: struct "), fields]))
            }
            DeclValue::Enum(decl) => {
                let members = self.decl_items(
                    decl.span,
                    &decl.end,
                    &decl.members,
                    |member| (member.span, &member.trivia),
                    Self::member,
                );
                Code::new(Doc::Concat(vec![name, Doc::text(" :: enum "), members]))
            }
            DeclValue::Schema(decl) => {
                let fields = self.decl_items(
                    decl.span,
                    &decl.end,
                    &decl.fields,
                    |field| (field.span, &field.trivia),
                    Self::schema_field,
                );
                Code::new(Doc::Concat(vec![name, Doc::text(" :: schema "), fields]))
            }
            DeclValue::Instance(decl) => Code::new(Doc::Concat(vec![
                name,
                Doc::text(format!(" :: {} ", qname(&decl.schema))),
                self.body(&decl.body),
            ])),
            // A type is one line, however long (§5.12).
            DeclValue::Alias(decl) => {
                Self::aligned(name, Doc::text(self.ty(&decl.ty)), self.indent)
            }
        }
    }

    /// A struct's or schema's fields or an enum's members: on one line when written on a
    /// quiet line, otherwise one `item,` per line, at the item's own trivia.
    fn decl_items<'t, T>(
        &mut self,
        span: Span,
        end: &Trivia,
        items: &'t [T],
        at: impl Fn(&'t T) -> (Span, &'t Trivia),
        doc: impl Fn(&mut Self, &T) -> Doc,
    ) -> Doc {
        if self.quiet_line(span) {
            let items = items
                .iter()
                .map(|item| ListItem {
                    doc: doc(self, item),
                    trailing: Vec::new(),
                })
                .collect();
            return comma_group("{", "}", "{ }", items, true);
        }
        let indent = self.indent + INDENT;
        let entries = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let (span, trivia) = at(item);
                let blank = if i == 0 { 0 } else { first_gap(trivia) };
                self.entry(indent, span, trivia, blank, |p| {
                    Code::new(Doc::Concat(vec![doc(p, item), Doc::text(",")]))
                })
            })
            .collect();
        self.braces(&Self::lines(entries, end, indent))
    }

    fn schema_field(&mut self, field: &SchemaField) -> Doc {
        let mut docs = vec![Doc::text(self.typed(&field.name, field.ty.as_ref()))];
        if let Some(default) = &field.default {
            let sign = if field.ty.is_some() { " = " } else { " := " };
            docs.extend([Doc::text(sign), self.expr(default)]);
        }
        Doc::Concat(docs)
    }

    /// A settings body: on one line when the author wrote it on one, it holds one
    /// setting and no comment, and it fits; otherwise one setting per line.
    fn body(&mut self, body: &Body) -> Doc {
        if self.short_body(body) {
            return match body.settings.first() {
                None => Doc::text("{ }"),
                Some(setting) => short_braces(self.setting(setting).doc),
            };
        }
        let indent = self.indent + INDENT;
        let entries = self.settings(&body.settings, indent);
        self.braces(&Self::lines(entries, &body.end, indent))
    }

    fn setting(&mut self, setting: &Setting) -> Code {
        let key = setting.key.name.clone();
        let keyed = |doc: Doc, key: String| Code {
            doc,
            key: Some(key),
            joins: true,
        };
        match &setting.value {
            SettingValue::Expr(value) => {
                let value = match &value.kind {
                    ExprKind::List(items) if self.bare(items) => {
                        let list = self.bare_list(items, key.width() + 1);
                        self.with_trivia(value.span, &value.trivia, list)
                    }
                    _ => self.expr(value),
                };
                keyed(Doc::Concat(vec![Doc::text(format!("{key} ")), value]), key)
            }
            SettingValue::Jitter { lo, hi, .. } => {
                let doc = Doc::Concat(vec![
                    Doc::text(format!("{key} ")),
                    self.expr(lo),
                    Doc::text("~"),
                    self.expr(hi),
                ]);
                keyed(doc, key)
            }
            SettingValue::Block(block) => Code::alone(Doc::Concat(vec![
                Doc::text(format!("{key} ")),
                self.block(block),
            ])),
            SettingValue::Slot(slot) => {
                let params = slot.params.iter().map(|p| self.slot_param(p)).collect();
                Code::alone(Doc::Concat(vec![
                    Doc::text(format!("{key} proc")),
                    comma_group("(", ")", "()", params, false),
                    Doc::text(" "),
                    self.block(&slot.body),
                ]))
            }
            SettingValue::Body(body) => Code::alone(Doc::Concat(vec![
                Doc::text(format!("{key} ")),
                self.body(body),
            ])),
        }
    }

    /// Whether a setting's list of `items` prints bare, `a, b` (§4.3): two items or more,
    /// unless the first is a map, which `key {` reads as a body or a block, or has a
    /// comment before it, which cannot sit between the key and its value, or an item
    /// before the last ends in a backtick string, whose closing fence ends its line
    /// before the `,`. The empty list prints `[ ]` and a list of one is its item
    /// (`canon`).
    fn bare(&self, items: &[Expr]) -> bool {
        let [first, rest @ ..] = items else {
            return false;
        };
        !rest.is_empty()
            && !matches!(first.kind, ExprKind::Map(_))
            && first.trivia.leading().is_empty()
            && !items[..items.len() - 1]
                .iter()
                .any(|item| self.slice(item.span).ends_with('`'))
    }

    /// A setting's bare list, starting `column` columns into its line: on that line when
    /// it fits and holds no comment, otherwise one item per line under the first, each
    /// but the last ending in `,`. The last item's trailing comments are the setting's,
    /// as they read back, so they align with the run's.
    fn bare_list(&mut self, items: &[Expr], column: usize) -> Doc {
        let last = items.len() - 1;
        let mut docs = Vec::new();
        for (i, item) in items.iter().enumerate() {
            let doc = self.expr_kind(item);
            if i == last {
                docs.extend(self.leading(item.trivia.leading()));
                docs.push(doc);
                self.hoisted.extend(item.trivia.trailing().iter().cloned());
            } else {
                let item = self.list_item(&item.trivia, doc);
                docs.extend([item.doc, Doc::text(",")]);
                docs.extend(item.trailing);
                docs.push(Doc::Line);
            }
        }
        Doc::Align(column, Box::new(Doc::group(Doc::Concat(docs))))
    }

    /// A code block: on one line when the author wrote it on one, it holds one
    /// statement and no comment, and it fits; otherwise one statement per line.
    fn block(&mut self, block: &Block) -> Doc {
        if self.short_block(block) {
            return match block.stmts.first() {
                None => Doc::text("{ }"),
                Some(stmt) => short_braces(self.stmt(stmt)),
            };
        }
        let indent = self.indent + INDENT;
        let entries = block
            .stmts
            .iter()
            .enumerate()
            .map(|(i, stmt)| {
                let blank = if i == 0 { 0 } else { first_gap(&stmt.trivia) };
                self.entry(indent, stmt.span, &stmt.trivia, blank, |p| {
                    match &stmt.kind {
                        // A local constant aligns its `::` as a top-level one does.
                        StmtKind::Decl(decl) => p.decl(decl),
                        _ => Code::new(p.stmt(stmt)),
                    }
                })
            })
            .collect();
        self.braces(&Self::lines(entries, &block.end, indent))
    }

    fn stmt(&mut self, stmt: &Stmt) -> Doc {
        match &stmt.kind {
            StmtKind::Let {
                name,
                ty: None,
                value,
            } => Doc::Concat(vec![
                Doc::text(format!("{} := ", name.name)),
                self.expr(value),
            ]),
            StmtKind::Let {
                name,
                ty: Some(ty),
                value,
            } => Doc::Concat(vec![
                Doc::text(format!("{}: {} = ", name.name, self.ty(ty))),
                self.expr(value),
            ]),
            StmtKind::LetMany { names, value } => {
                let names: Vec<_> = names.iter().map(|name| name.name.as_str()).collect();
                Doc::Concat(vec![
                    Doc::text(format!("{} := ", names.join(", "))),
                    self.expr(value),
                ])
            }
            StmtKind::Assign { target, op, value } => Doc::Concat(vec![
                self.expr(target),
                Doc::text(format!(" {} ", op.as_str())),
                self.expr(value),
            ]),
            StmtKind::AssignMany { targets, value } => {
                let mut docs = Vec::new();
                for (i, target) in targets.iter().enumerate() {
                    if i > 0 {
                        docs.push(Doc::text(", "));
                    }
                    docs.push(self.expr(target));
                }
                docs.extend([Doc::text(" = "), self.expr(value)]);
                Doc::Concat(docs)
            }
            StmtKind::If(stmt) => self.if_stmt(stmt),
            StmtKind::Match(stmt) => self.match_stmt(stmt),
            StmtKind::For(stmt) => self.for_stmt(stmt),
            StmtKind::Parallel { max, body } => {
                let mut docs = vec![Doc::text("parallel")];
                if let Some(max) = max {
                    docs.extend([Doc::text("(max="), self.expr(max), Doc::text(")")]);
                }
                docs.push(Doc::text(" "));
                docs.push(match body {
                    ParallelBody::Block(block) => self.block(block),
                    ParallelBody::For(stmt) => self.for_stmt(stmt),
                });
                Doc::Concat(docs)
            }
            StmtKind::With { scope, body } => self.with(scope, body),
            StmtKind::Return(values) => {
                let mut docs = vec![Doc::text("return")];
                for (i, value) in values.iter().enumerate() {
                    docs.push(Doc::text(if i == 0 { " " } else { ", " }));
                    docs.push(self.expr(value));
                }
                Doc::Concat(docs)
            }
            StmtKind::Break => Doc::text("break"),
            StmtKind::Continue => Doc::text("continue"),
            StmtKind::Block(block) => self.block(block),
            StmtKind::Expr(value) => self.expr(value),
            StmtKind::Shell(line) => self.string(&line.command),
            StmtKind::Decl(decl) => self.decl(decl).doc,
        }
    }

    fn with(&mut self, scope: &Expr, body: &Block) -> Doc {
        Doc::Concat(vec![
            Doc::text("with "),
            self.expr(scope),
            Doc::text(" "),
            self.block(body),
        ])
    }

    fn if_stmt(&mut self, stmt: &IfStmt) -> Doc {
        let mut docs = vec![
            Doc::text("if "),
            self.expr(&stmt.cond),
            Doc::text(" "),
            self.block(&stmt.then),
        ];
        match &stmt.else_ {
            Some(Else::If(next)) => docs.extend([Doc::text(" else "), self.if_stmt(next)]),
            Some(Else::Block(block)) => docs.extend([Doc::text(" else "), self.block(block)]),
            None => {}
        }
        Doc::Concat(docs)
    }

    /// A match, one arm per line however its arms were written.
    fn match_stmt(&mut self, stmt: &MatchStmt) -> Doc {
        let indent = self.indent + INDENT;
        let entries = stmt
            .arms
            .iter()
            .enumerate()
            .map(|(i, arm)| {
                let blank = if i == 0 { 0 } else { first_gap(&arm.trivia) };
                self.entry(indent, arm.span, &arm.trivia, blank, |p| {
                    Code::new(p.arm(arm))
                })
            })
            .collect();
        Doc::Concat(vec![
            Doc::text("match "),
            self.expr(&stmt.value),
            Doc::text(" "),
            self.braces(&Self::lines(entries, &stmt.end, indent)),
        ])
    }

    /// `pattern => statement`.
    fn arm(&mut self, arm: &MatchArm) -> Doc {
        let pattern = match &arm.pattern.kind {
            PatternKind::Member { name, places: None } => Doc::text(format!(".{}", name.name)),
            PatternKind::Member {
                name,
                places: Some(places),
            } => {
                let places = places
                    .iter()
                    .map(|place| {
                        let name = Doc::text(bound_name(place.name.as_ref()));
                        self.list_item(&place.trivia, name)
                    })
                    .collect();
                Doc::Concat(vec![
                    Doc::text(format!(".{}", name.name)),
                    comma_group("(", ")", "()", places, false),
                ])
            }
            PatternKind::Any => Doc::text("_"),
            // A file that does not parse is never printed.
            PatternKind::Error => Doc::text(self.slice(arm.pattern.span)),
        };
        let body = self.stmt(&arm.body);
        Doc::Concat(vec![
            pattern,
            Doc::text(" => "),
            self.with_trivia(arm.body.span, &arm.body.trivia, body),
        ])
    }

    fn for_stmt(&mut self, stmt: &ForStmt) -> Doc {
        Doc::Concat(vec![
            self.for_head(&stmt.head),
            Doc::text(" "),
            self.block(&stmt.body),
        ])
    }

    fn for_head(&mut self, head: &ForHead) -> Doc {
        let binds: Vec<&str> = head.binds.iter().map(|b| b.name.as_str()).collect();
        let mut docs = vec![Doc::text(format!("for {} in ", binds.join(", ")))];
        match &head.iter {
            ForIter::Expr(value) => docs.push(self.expr(value)),
            ForIter::Range { lo, hi } => {
                docs.extend([self.expr(lo), Doc::text("..<"), self.expr(hi)]);
            }
        }
        Doc::Concat(docs)
    }

    /// Whether a code block takes the one-line form: written on one line with no
    /// comment, at most one statement, which is not a `$` command, and every block
    /// inside it the same. A block laid out over lines inside one that could break would
    /// not know its indent.
    fn short_block(&self, block: &Block) -> bool {
        match block.stmts.as_slice() {
            [] => !self.has_comment(block.span),
            [stmt] => {
                !runs_to_line_end(stmt) && self.quiet_line(block.span) && self.short_inside(stmt)
            }
            _ => false,
        }
    }

    fn short_body(&self, body: &Body) -> bool {
        match body.settings.as_slice() {
            [] => !self.has_comment(body.span),
            [setting] => {
                self.quiet_line(body.span)
                    && match &setting.value {
                        SettingValue::Expr(_) | SettingValue::Jitter { .. } => true,
                        SettingValue::Block(block) => self.short_block(block),
                        SettingValue::Slot(slot) => self.short_block(&slot.body),
                        SettingValue::Body(body) => self.short_body(body),
                    }
            }
            _ => false,
        }
    }

    /// Whether every block directly inside `stmt`, an `if`, `match` or `with` value's
    /// among them, takes the one-line form.
    fn short_inside(&self, stmt: &Stmt) -> bool {
        if !stmt
            .exprs()
            .into_iter()
            .all(|value| self.short_value(value))
        {
            return false;
        }
        match &stmt.kind {
            StmtKind::If(stmt) => self.short_if(stmt),
            // A match lays its arms out one per line.
            StmtKind::Match(_) => false,
            StmtKind::For(stmt) => self.short_block(&stmt.body),
            StmtKind::Parallel { body, .. } => match body {
                ParallelBody::Block(block) => self.short_block(block),
                ParallelBody::For(stmt) => self.short_block(&stmt.body),
            },
            StmtKind::With { body, .. } | StmtKind::Block(body) => self.short_block(body),
            // A local definition with a body never shares its block's line.
            StmtKind::Decl(decl) => matches!(decl.value, DeclValue::Const(_)),
            _ => true,
        }
    }

    /// Whether every block of the `if`, `match` and `with` values in `expr` takes the
    /// one-line form.
    fn short_value(&self, expr: &Expr) -> bool {
        let here = match &expr.kind {
            ExprKind::If(stmt) => self.short_if(stmt),
            // A match lays its arms out one per line.
            ExprKind::Match(_) => false,
            ExprKind::With(with) => self.short_block(&with.body),
            _ => true,
        };
        here && expr
            .subexprs()
            .into_iter()
            .all(|inner| self.short_value(inner))
    }

    fn short_if(&self, stmt: &IfStmt) -> bool {
        self.short_block(&stmt.then)
            && match &stmt.else_ {
                Some(Else::If(next)) => self.short_if(next),
                Some(Else::Block(block)) => self.short_block(block),
                None => true,
            }
    }

    fn param(&mut self, param: &Param) -> ListItem {
        let mut text = String::new();
        if param.named_only.is_some() {
            text.push('~');
        }
        text.push_str(&param.name.name);
        let mut docs = Vec::new();
        match (&param.ty, &param.default) {
            (Some(ty), Some(default)) => {
                let _ = write!(text, ": {} = ", self.ty(ty));
                docs.extend([Doc::text(text), self.expr(default)]);
            }
            (Some(ty), None) => {
                let _ = write!(text, ": {}", self.ty(ty));
                docs.push(Doc::text(text));
            }
            (None, Some(default)) => {
                text.push_str(" := ");
                docs.extend([Doc::text(text), self.expr(default)]);
            }
            (None, None) => docs.push(Doc::text(text)),
        }
        self.list_item(&param.trivia, Doc::Concat(docs))
    }

    fn slot_param(&self, param: &SlotParam) -> ListItem {
        let text = self.typed(&param.name, param.ty.as_ref());
        self.list_item(&param.trivia, Doc::text(text))
    }

    /// An enum's member: `queued`, or `failed(str, int)`.
    fn member(&mut self, member: &EnumMember) -> Doc {
        let name = Doc::text(&member.name.name);
        if member.values.is_empty() {
            return name;
        }
        let values = member
            .values
            .iter()
            .map(|value| self.list_item(&value.trivia, Doc::text(self.ty(&value.ty))))
            .collect();
        Doc::Concat(vec![name, comma_group("(", ")", "()", values, false)])
    }

    /// `name: type`, or the bare name when it has no type.
    fn typed(&self, name: &Ident, ty: Option<&Type>) -> String {
        match ty {
            Some(ty) => format!("{}: {}", name.name, self.ty(ty)),
            None => name.name.clone(),
        }
    }

    /// A signature's return types: nothing, ` -> T` or ` -> (A, B)`. `-> (T)` is `-> T`.
    fn rets(&self, rets: &[Type]) -> String {
        let rets: Vec<String> = rets.iter().map(|ret| self.ty(ret)).collect();
        match rets.as_slice() {
            [] => String::new(),
            [ret] => format!(" -> {ret}"),
            rets => format!(" -> ({})", rets.join(", ")),
        }
    }

    /// A type, printed from its structure: a default's type may have been filled in.
    fn ty(&self, ty: &Type) -> String {
        match &ty.kind {
            TypeKind::Int => "int".into(),
            TypeKind::Float => "float".into(),
            TypeKind::Bool => "bool".into(),
            TypeKind::String => "str".into(),
            TypeKind::Duration => "duration".into(),
            TypeKind::List(item) => format!("List[{}]", self.ty(item)),
            TypeKind::Map(item) => format!("Map[{}]", self.ty(item)),
            TypeKind::Result(value, error) => {
                format!("Result[{}, {}]", self.ty(value), self.ty(error))
            }
            // `?` binds to the nearest type, so an optional proc that returns something
            // keeps its parentheses; every other pair is dropped.
            TypeKind::Optional(inner) => match &inner.kind {
                TypeKind::Proc(sig) if !sig.rets.is_empty() => format!("({})?", self.ty(inner)),
                _ => format!("{}?", self.ty(inner)),
            },
            TypeKind::Named(name) => qname(name),
            TypeKind::Replying { name, reply } => format!("{}[{}]", qname(name), self.ty(reply)),
            TypeKind::Proc(slot) => {
                let params: Vec<String> = slot
                    .params
                    .iter()
                    .map(|param| {
                        let tilde = if param.named_only.is_some() { "~" } else { "" };
                        let mark = if param.default.is_some() { " = _" } else { "" };
                        format!(
                            "{tilde}{}{mark}",
                            self.typed(&param.name, param.ty.as_ref())
                        )
                    })
                    .collect();
                format!("proc({}){}", params.join(", "), self.rets(&slot.rets))
            }
            TypeKind::Never => "!".into(),
            TypeKind::Nil => "nil".into(),
            TypeKind::Error => self.slice(ty.span).to_owned(),
        }
    }

    fn expr(&mut self, expr: &Expr) -> Doc {
        let doc = self.expr_kind(expr);
        self.with_trivia(expr.span, &expr.trivia, doc)
    }

    fn expr_kind(&mut self, expr: &Expr) -> Doc {
        match &expr.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Duration { .. } | ExprKind::Error => {
                Doc::text(self.slice(expr.span))
            }
            ExprKind::Str(lit) => self.string(lit),
            ExprKind::Shell(line) => self.string(&line.command),
            ExprKind::Bool(value) => Doc::text(value.to_string()),
            ExprKind::Nil => Doc::text("nil"),
            ExprKind::SelfRef => Doc::text("self"),
            ExprKind::Name(name) => Doc::text(name),
            ExprKind::EnumValue(member) => Doc::text(format!(".{}", member.name)),
            ExprKind::List(items) => {
                let items = self.deeper(|p| {
                    items
                        .iter()
                        .map(|item| {
                            let doc = p.expr_kind(item);
                            p.list_item(&item.trivia, doc)
                        })
                        .collect()
                });
                comma_group("[", "]", "[ ]", items, true)
            }
            ExprKind::Map(entries) => {
                let entries = self.deeper(|p| entries.iter().map(|e| p.map_entry(e)).collect());
                comma_group("{", "}", "{ }", entries, true)
            }
            ExprKind::StructLit { name, fields } => {
                let fields = self.deeper(|p| {
                    fields
                        .iter()
                        .map(|field| {
                            let doc = if field.short {
                                Doc::text(field.name.name.clone())
                            } else {
                                Doc::Concat(vec![
                                    Doc::text(format!("{}: ", field.name.name)),
                                    p.expr(&field.value),
                                ])
                            };
                            p.list_item(&field.trivia, doc)
                        })
                        .collect()
                });
                Doc::Concat(vec![
                    Doc::text(qname(name)),
                    comma_group("{", "}", "{}", fields, true),
                ])
            }
            ExprKind::Paren(inner) => {
                let inner = self.deeper(|p| p.expr(inner));
                tight("(", inner, ")")
            }
            ExprKind::Unary { op, operand } => {
                Doc::Concat(vec![Doc::text(op.as_str()), self.expr(operand)])
            }
            ExprKind::Binary { op, lhs, rhs, .. } => Doc::Concat(vec![
                self.expr(lhs),
                Doc::text(format!(" {} ", op.as_str())),
                self.expr(rhs),
            ]),
            ExprKind::Field { base, member } => {
                let member = match member {
                    Member::Name(name) => name.name.as_str(),
                    Member::Copy { span, .. } => self.slice(*span),
                };
                Doc::Concat(vec![self.expr(base), Doc::text(format!(".{member}"))])
            }
            ExprKind::Index { base, index } => {
                let base = self.expr(base);
                let index = self.deeper(|p| p.expr(index));
                Doc::Concat(vec![base, tight("[", index, "]")])
            }
            ExprKind::Call { callee, args } => {
                let args = self.deeper(|p| args.iter().map(|a| p.arg(a)).collect());
                Doc::Concat(vec![
                    self.expr(callee),
                    comma_group("(", ")", "()", args, false),
                ])
            }
            ExprKind::Type(ty) => Doc::text(self.ty(ty)),
            ExprKind::If(stmt) => self.if_stmt(stmt),
            ExprKind::Match(stmt) => self.match_stmt(stmt),
            ExprKind::With(with) => self.with(&with.scope, &with.body),
        }
    }

    /// What `build` makes one indent deeper: the items of a group that breaks, each on a
    /// line of its own one indent in, so a block laid out over lines inside one, an `if`
    /// value's, lines up under it. A block that does so breaks the group around it.
    fn deeper<T>(&mut self, build: impl FnOnce(&mut Self) -> T) -> T {
        self.indent += INDENT;
        let out = build(self);
        self.indent -= INDENT;
        out
    }

    fn arg(&mut self, arg: &Arg) -> ListItem {
        let value = self.expr(&arg.value);
        let doc = match &arg.name {
            Some(name) => Doc::Concat(vec![Doc::text(format!("{}=", name.name)), value]),
            None => value,
        };
        self.list_item(&arg.trivia, doc)
    }

    fn map_entry(&mut self, entry: &MapEntry) -> ListItem {
        let key = if entry.key.quoted {
            self.slice(entry.key.span)
        } else {
            entry.key.name.as_str()
        };
        let doc = Doc::Concat(vec![Doc::text(format!("{key}: ")), self.expr(&entry.value)]);
        self.list_item(&entry.trivia, doc)
    }

    /// A string-like literal, copied from the source: a `"…"` string as written, a
    /// backtick string to re-indent with its line, a `$` line as written, its options
    /// included. A `$` line `canon` wrote for an `sh("…")` call has an empty span, as no
    /// lexed one does (its span holds the `$`), and prints from its text.
    fn string(&self, lit: &StrLit) -> Doc {
        if lit.kind == StrKind::Shell && lit.span.start == lit.span.end {
            let text = lit.plain().expect("canon writes a `$` line as plain text");
            return Doc::Raw(format!("$ {text}"));
        }
        let text = self.slice(lit.span);
        match lit.kind {
            StrKind::Quoted => Doc::text(text),
            StrKind::Shell => Doc::Raw(text.replace("\r\n", "\n")),
            StrKind::Fenced => Doc::Fenced(Box::new(self.fence(lit.span))),
        }
    }

    /// The backtick string spanning `span`: the opening fence, the lines between the
    /// opener's line and the closing fence's, and the closing fence's line.
    fn fence(&self, span: Span) -> Fence {
        let text = self.slice(span);
        let ticks = text.bytes().take_while(|&b| b == b'`').count();
        let body = text.find('\n').map_or(text.len(), |i| i + 1);
        let close_line = text.rfind('\n').map_or(0, |i| i + 1);
        let lines = if body < close_line {
            text[body..close_line - 1]
                .split('\n')
                .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
                .collect()
        } else {
            Vec::new()
        };
        let close = &text[close_line..];
        let fence_indent = &close[..close.len() - ticks];
        let line_start = self.src[..span.start].rfind('\n').map_or(0, |i| i + 1);
        let line = &self.src[line_start..span.start];
        let opener_indent = &line[..line.len() - line.trim_start_matches([' ', '\t']).len()];
        let spaces = |s: &str| s.bytes().all(|b| b == b' ');
        let shift = (spaces(opener_indent) && spaces(fence_indent)).then_some(Shift {
            opener_line: opener_indent.len(),
            fence: fence_indent.len(),
        });
        Fence {
            open: text[..ticks].to_string(),
            lines,
            close: close.to_owned(),
            shift,
        }
    }

    /// `doc` with the comments of the node spanning `span` around it.
    fn with_trivia(&mut self, span: Span, trivia: &Trivia, doc: Doc) -> Doc {
        if trivia.is_empty() {
            return doc;
        }
        let mut docs = self.leading(trivia.leading());
        docs.push(doc);
        if span.end == self.item_end {
            self.hoisted.extend(trivia.trailing().iter().cloned());
        } else {
            docs.extend(self.trailing(trivia.trailing()));
        }
        Doc::Concat(docs)
    }

    /// A comma list's item: its leading comments and `doc`, and its trailing comments
    /// apart.
    fn list_item(&self, trivia: &Trivia, doc: Doc) -> ListItem {
        if trivia.is_empty() {
            return ListItem {
                doc,
                trailing: Vec::new(),
            };
        }
        let mut docs = self.leading(trivia.leading());
        docs.push(doc);
        ListItem {
            doc: Doc::Concat(docs),
            trailing: self.trailing(trivia.trailing()),
        }
    }

    fn leading(&self, comments: &[Comment]) -> Vec<Doc> {
        let mut docs = Vec::new();
        for comment in comments {
            let own_line = self.own_line(comment.span);
            if own_line {
                docs.push(Doc::HardLine);
            }
            docs.push(comment_doc(comment));
            if own_line || is_line_comment(comment) {
                docs.push(Doc::HardLine);
            } else {
                docs.push(Doc::text(" "));
            }
        }
        docs
    }

    fn trailing(&self, comments: &[Comment]) -> Vec<Doc> {
        let mut docs = Vec::new();
        for comment in comments {
            let own_line = self.own_line(comment.span);
            docs.push(if own_line {
                Doc::HardLine
            } else {
                Doc::text(" ")
            });
            docs.push(comment_doc(comment));
            if own_line || is_line_comment(comment) {
                docs.push(Doc::HardLine);
            }
        }
        docs
    }

    /// Whether the comment at `span` was written alone on its lines.
    fn own_line(&self, span: Span) -> bool {
        let blank = |text: &str| text.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r'));
        let line_start = self.src[..span.start].rfind('\n').map_or(0, |i| i + 1);
        let line_end = self.src[span.end..]
            .find('\n')
            .map_or(self.src.len(), |i| span.end + i);
        blank(&self.src[line_start..span.start]) && blank(&self.src[span.end..line_end])
    }
}

/// Pads the keys of an alignment run to one width, then starts its trailing comments
/// in one column: the widest commented line's, plus one space.
fn align(run: &mut [Entry<'_>]) {
    if let Some(width) = run
        .iter()
        .filter_map(|e| e.key.as_ref())
        .map(|k| k.width())
        .max()
    {
        for entry in run.iter_mut() {
            if let Some(key) = &entry.key {
                let pad = " ".repeat(width - key.width());
                entry.code.insert_str(key.len(), &pad);
            }
        }
    }
    let commented = run.iter().filter(|e| !e.trailing.is_empty());
    let column = commented.map(|e| last_line(&e.code).width()).max();
    for entry in run.iter_mut().filter(|e| !e.trailing.is_empty()) {
        let width = last_line(&entry.code).width();
        let comments: Vec<String> = entry.trailing.iter().map(comment_text).collect();
        let pad = " ".repeat(column.unwrap_or(width) - width + 1);
        entry.code.push_str(&pad);
        entry.code.push_str(&comments.join(" "));
    }
}

fn last_line(text: &str) -> &str {
    text.rsplit('\n').next().unwrap_or(text)
}

/// The braces of a one-statement block or one-setting body that stays on one line
/// when it fits.
fn short_braces(doc: Doc) -> Doc {
    Doc::group(Doc::Concat(vec![
        Doc::text("{"),
        Doc::indent(Doc::Concat(vec![Doc::Line, doc])),
        Doc::Line,
        Doc::text("}"),
    ]))
}

/// A list, map, argument list, parameter list or struct literal: on one line when it
/// fits and holds no comment, else one item per line, each ending in `,`. `spaced` puts
/// a space inside the brackets of the one-line form; `empty` is the form with no item.
fn comma_group(open: &str, close: &str, empty: &str, items: Vec<ListItem>, spaced: bool) -> Doc {
    if items.is_empty() {
        return Doc::text(empty);
    }
    let line = || if spaced { Doc::Line } else { Doc::SoftLine };
    let last = items.len() - 1;
    let mut inner = vec![line()];
    for (i, item) in items.into_iter().enumerate() {
        inner.push(item.doc);
        inner.push(if i == last {
            Doc::IfBreak(",")
        } else {
            Doc::text(",")
        });
        inner.extend(item.trailing);
        if i != last {
            inner.push(Doc::Line);
        }
    }
    Doc::group(Doc::Concat(vec![
        Doc::text(open),
        Doc::indent(Doc::Concat(inner)),
        line(),
        Doc::text(close),
    ]))
}

/// Parentheses or index brackets: tight around `inner`, and broken around it only
/// when a line comment in it ends a line.
fn tight(open: &str, inner: Doc, close: &str) -> Doc {
    if !inner.breaks_line() {
        return Doc::Concat(vec![Doc::text(open), inner, Doc::text(close)]);
    }
    Doc::group(Doc::Concat(vec![
        Doc::text(open),
        Doc::indent(Doc::Concat(vec![Doc::SoftLine, inner])),
        Doc::SoftLine,
        Doc::text(close),
    ]))
}

fn qname(name: &QName) -> String {
    let segments: Vec<&str> = name.segments.iter().map(|s| s.name.as_str()).collect();
    segments.join(".")
}

/// The blank lines before a line-level node's first line: before its first leading
/// comment if it has one, else before it; at most one.
fn first_gap(trivia: &Trivia) -> u32 {
    trivia
        .leading()
        .first()
        .map_or(trivia.blank_lines(), |c| c.blank_lines)
        .min(1)
}

/// Whether `stmt` is a `$` command, which runs to the end of its line, so a block
/// holding one never takes the one-line form. Only a `$` line `canon` wrote can be in
/// a block written on one line: the lexer reads a lexed one's `}` as shell text.
fn runs_to_line_end(stmt: &Stmt) -> bool {
    match &stmt.kind {
        StmtKind::Shell(_) => true,
        StmtKind::Let { value, .. } | StmtKind::Assign { value, .. } => {
            matches!(value.kind, ExprKind::Shell(_))
        }
        StmtKind::Return(values) => values
            .iter()
            .any(|value| matches!(value.kind, ExprKind::Shell(_))),
        _ => false,
    }
}

/// The name a match pattern binds, `_` for none.
fn bound_name(name: Option<&Ident>) -> &str {
    name.map_or("_", |name| name.name.as_str())
}

/// Whether a setting holds a code slot, which a settings body sets apart with blank
/// lines.
fn is_slot(setting: &Setting) -> bool {
    matches!(setting.value, SettingValue::Slot(_))
}

fn item_trivia(item: &Item) -> &Trivia {
    match item {
        Item::Decl(decl) => &decl.trivia,
        Item::Daemon(daemon) => &daemon.trivia,
    }
}

/// An `end` holding just `comments`, for the header the block printer lays out alone.
fn header_trivia(comments: &[Comment]) -> Trivia {
    let mut trivia = Trivia::NONE;
    trivia.extend_leading(comments.iter().cloned());
    trivia
}

fn is_line_comment(comment: &Comment) -> bool {
    comment.text.starts_with("//")
}

fn comment_text(comment: &Comment) -> String {
    comment.text.replace("\r\n", "\n")
}

/// A comment as a document, breaking every group around it.
fn comment_doc(comment: &Comment) -> Doc {
    let text = comment_text(comment);
    let doc = if text.contains('\n') {
        Doc::Raw(text)
    } else {
        Doc::Text(text)
    };
    Doc::Concat(vec![doc, Doc::BreakParent])
}
