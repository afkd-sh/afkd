//! The tree to text: each node as a [`Doc`], and the block printer that lays out the
//! line-level items of a file, a settings body, a code block, a
//! struct's fields or an enum's members.
//!
//! The block printer owns what sits between the line-level items: blank lines, at most
//! one in a row, one between top-level declarations of different kinds and one around
//! each code slot in a settings body; the
//! comments on their own lines before an item or a closing `}`; and alignment runs,
//! consecutive one-line items with no blank line or own-line comment between them,
//! which align the values of settings, the `::` of constants and trailing comments.
//! Each item's code is rendered at the block's indent before it is padded, so alignment
//! never changes how a line wraps.
//!
//! Inside an item, a comment prints where it was attached: one leading a node before
//! it, one trailing a node after it (a list item's after its comma), on its own line if
//! it was written alone on one. Any comment breaks the comma lists around it, and a line
//! comment the parentheses around it too. A comment trailing a node that ends where its
//! item ends is the item's own, so it aligns with the run's.
//!
//! Literals the tree resolves, numbers, `"…"` strings, `$` lines and backtick strings,
//! are copied from the source, so their spelling and value never change; a `$` line
//! the formatter wrote in place of an `sh("…")` call has no source, and prints from its
//! text.

use std::mem;

use unicode_width::UnicodeWidthStr;

use super::doc::{render, Doc, Fence, Shift, INDENT};
use crate::ast::{
    Arg, Block, Body, Comment, Decl, DeclValue, DefKind, Else, EnumDecl, Expr, ExprKind, FieldDecl,
    File, ForHead, ForIter, ForStmt, IfStmt, Import, Item, MapEntry, Member, ParallelBody, Param,
    QName, SchemaDecl, SchemaField, Setting, SettingValue, SlotParam, Stmt, StmtKind, StrKind,
    StrLit, StructDecl, Trivia, Type, TypeKind,
};
use crate::diag::Span;
use crate::lexer::lex;

/// A package file's canonical text.
pub(super) fn file(file: &File, src: &str) -> String {
    let mut printer = Printer::new(src);
    let mut sections = Vec::new();
    let (header, imports) = printer.imports(&file.imports);
    sections.extend([header, imports]);
    let items = printer.items(&file.items, 0);
    sections.push(printer.lines(items, &file.end, 0));
    finish(src, sections)
}

/// A settings file's canonical text.
pub(super) fn settings(body: &Body, src: &str) -> String {
    let mut printer = Printer::new(src);
    let settings = printer.settings(&body.settings, 0);
    let text = printer.lines(settings, &body.end, 0);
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
            DeclValue::Const(_) => ItemKind::Const,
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

    // --- Blocks of lines ----------------------------------------------------------

    /// Lays out `entries` at `indent`, then the comments of `end`, as lines joined by
    /// line breaks, each indented, with no break after the last.
    fn lines(&self, mut entries: Vec<Entry<'_>>, end: &Trivia, indent: usize) -> String {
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

    /// Entries for the items of a file at `indent`.
    fn items<'t>(&mut self, items: &'t [Item], indent: usize) -> Vec<Entry<'t>> {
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
            entries.push(self.item(item, blank, indent));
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
    fn braces(&self, inner: String) -> Doc {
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

    // --- Imports -----------------------------------------------------------------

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
        let header = self.lines(Vec::new(), &header_trivia(&comments[..split]), 0);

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
        (header, self.lines(entries, &Trivia::NONE, 0))
    }

    // --- Items -------------------------------------------------------------------

    fn item<'t>(&mut self, item: &'t Item, blank: u32, indent: usize) -> Entry<'t> {
        match item {
            Item::Decl(decl) => {
                self.entry(indent, decl.span, &decl.trivia, blank, |p| p.decl(decl))
            }
            Item::Daemon(daemon) => self.entry(indent, daemon.span, &daemon.trivia, blank, |p| {
                Code::new(Doc::Concat(vec![
                    Doc::text("daemon "),
                    p.body(&daemon.body),
                ]))
            }),
        }
    }

    fn decl(&mut self, decl: &Decl) -> Code {
        let name = Doc::text(&decl.name.name);
        match &decl.value {
            DeclValue::Const(value) => {
                let key = render(&name, self.indent);
                let doc = Doc::Concat(vec![name, Doc::text(" :: "), self.expr(value)]);
                Code {
                    doc,
                    key: (!key.contains('\n')).then_some(key),
                    joins: true,
                }
            }
            DeclValue::Def(def) => {
                let mut docs = vec![name, Doc::text(" :: "), Doc::text(def.kind.as_str())];
                if let Some(arg) = &def.arg {
                    docs.push(Doc::text(format!("({})", qname(arg))));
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
                match proc.rets.as_slice() {
                    [] => {}
                    // `-> (T)` is `-> T`.
                    [ret] => docs.push(Doc::text(format!(" -> {}", self.ty(ret)))),
                    rets => {
                        let rets: Vec<_> = rets.iter().map(|ret| self.ty(ret)).collect();
                        docs.push(Doc::text(format!(" -> ({})", rets.join(", "))));
                    }
                }
                docs.extend([Doc::text(" "), self.block(&proc.body)]);
                Code::new(Doc::Concat(docs))
            }
            DeclValue::Struct(decl) => Code::new(Doc::Concat(vec![
                name,
                Doc::text(" :: struct "),
                self.struct_decl(decl),
            ])),
            DeclValue::Enum(decl) => Code::new(Doc::Concat(vec![
                name,
                Doc::text(" :: enum "),
                self.enum_decl(decl),
            ])),
            DeclValue::Schema(decl) => Code::new(Doc::Concat(vec![
                name,
                Doc::text(" :: schema "),
                self.schema_decl(decl),
            ])),
            DeclValue::Instance(decl) => Code::new(Doc::Concat(vec![
                name,
                Doc::text(format!(" :: {} ", qname(&decl.schema))),
                self.body(&decl.body),
            ])),
        }
    }

    /// A schema's fields: on one line when it was written on a quiet line, else one
    /// `field: type,` per line, as a struct's are, each with its `= default`.
    fn schema_decl(&mut self, decl: &SchemaDecl) -> Doc {
        if self.quiet_line(decl.span) {
            let fields = decl
                .fields
                .iter()
                .map(|field| ListItem {
                    doc: self.schema_field(field),
                    trailing: Vec::new(),
                })
                .collect();
            return comma_group("{", "}", "{ }", fields, true);
        }
        let indent = self.indent + INDENT;
        let entries = decl
            .fields
            .iter()
            .enumerate()
            .map(|(i, field)| {
                let blank = if i == 0 { 0 } else { first_gap(&field.trivia) };
                self.entry(indent, field.span, &field.trivia, blank, |p| {
                    let doc = p.schema_field(field);
                    Code::new(Doc::Concat(vec![doc, Doc::text(",")]))
                })
            })
            .collect();
        self.braces(self.lines(entries, &decl.end, indent))
    }

    fn schema_field(&mut self, field: &SchemaField) -> Doc {
        let mut docs = vec![Doc::text(&field.name.name)];
        if let Some(ty) = &field.ty {
            docs.push(Doc::text(format!(": {}", self.ty(ty))));
        }
        if let Some(default) = &field.default {
            let sign = if field.ty.is_some() { " = " } else { " := " };
            docs.extend([Doc::text(sign), self.expr(default)]);
        }
        Doc::Concat(docs)
    }

    fn struct_decl(&mut self, decl: &StructDecl) -> Doc {
        if self.quiet_line(decl.span) {
            let fields = decl
                .fields
                .iter()
                .map(|field| ListItem {
                    doc: Doc::text(self.field_decl(field)),
                    trailing: Vec::new(),
                })
                .collect();
            return comma_group("{", "}", "{ }", fields, true);
        }
        let indent = self.indent + INDENT;
        let entries = decl
            .fields
            .iter()
            .enumerate()
            .map(|(i, field)| {
                let blank = if i == 0 { 0 } else { first_gap(&field.trivia) };
                self.entry(indent, field.span, &field.trivia, blank, |p| {
                    Code::new(Doc::text(format!("{},", p.field_decl(field))))
                })
            })
            .collect();
        self.braces(self.lines(entries, &decl.end, indent))
    }

    /// An enum's members: on one line when it was written on a quiet line, else one
    /// `member,` per line, as a struct's fields are.
    fn enum_decl(&mut self, decl: &EnumDecl) -> Doc {
        if self.quiet_line(decl.span) {
            let members = decl
                .members
                .iter()
                .map(|member| ListItem {
                    doc: Doc::text(&member.name.name),
                    trailing: Vec::new(),
                })
                .collect();
            return comma_group("{", "}", "{ }", members, true);
        }
        let indent = self.indent + INDENT;
        let entries = decl
            .members
            .iter()
            .enumerate()
            .map(|(i, member)| {
                let blank = if i == 0 { 0 } else { first_gap(&member.trivia) };
                self.entry(indent, member.name.span, &member.trivia, blank, |_| {
                    Code::new(Doc::text(format!("{},", member.name.name)))
                })
            })
            .collect();
        self.braces(self.lines(entries, &decl.end, indent))
    }

    fn field_decl(&self, field: &FieldDecl) -> String {
        match &field.ty {
            Some(ty) => format!("{}: {}", field.name.name, self.ty(ty)),
            None => field.name.name.clone(),
        }
    }

    // --- Settings ----------------------------------------------------------------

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
        self.braces(self.lines(entries, &body.end, indent))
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
                    Doc::text(key),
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

    // --- Statements --------------------------------------------------------------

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
        self.braces(self.lines(entries, &block.end, indent))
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
            StmtKind::With { scope, body } => Doc::Concat(vec![
                Doc::text("with "),
                self.expr(scope),
                Doc::text(" "),
                self.block(body),
            ]),
            StmtKind::Return(values) => {
                let mut docs = vec![Doc::text("return")];
                for (i, value) in values.iter().enumerate() {
                    docs.push(Doc::text(if i == 0 { " " } else { ", " }));
                    docs.push(self.expr(value));
                }
                Doc::Concat(docs)
            }
            StmtKind::Break => Doc::text("break"),
            StmtKind::Block(block) => self.block(block),
            StmtKind::Expr(value) => self.expr(value),
            StmtKind::Shell(command) => self.string(command),
            StmtKind::Decl(decl) => self.decl(decl).doc,
        }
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

    // --- Short braces ------------------------------------------------------------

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

    /// Whether every block directly inside `stmt` takes the one-line form.
    fn short_inside(&self, stmt: &Stmt) -> bool {
        match &stmt.kind {
            StmtKind::If(stmt) => self.short_if(stmt),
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

    fn short_if(&self, stmt: &IfStmt) -> bool {
        self.short_block(&stmt.then)
            && match &stmt.else_ {
                Some(Else::If(next)) => self.short_if(next),
                Some(Else::Block(block)) => self.short_block(block),
                None => true,
            }
    }

    // --- Signatures --------------------------------------------------------------

    fn param(&mut self, param: &Param) -> ListItem {
        let mut text = String::new();
        if param.named_only.is_some() {
            text.push('~');
        }
        text.push_str(&param.name.name);
        let mut docs = Vec::new();
        match (&param.ty, &param.default) {
            (Some(ty), Some(default)) => {
                text.push_str(&format!(": {} = ", self.ty(ty)));
                docs.extend([Doc::text(text), self.expr(default)]);
            }
            (Some(ty), None) => {
                text.push_str(&format!(": {}", self.ty(ty)));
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

    fn slot_param(&mut self, param: &SlotParam) -> ListItem {
        let text = match &param.ty {
            Some(ty) => format!("{}: {}", param.name.name, self.ty(ty)),
            None => param.name.name.clone(),
        };
        self.list_item(&param.trivia, Doc::text(text))
    }

    /// A type, printed from its structure: a default's type may have been filled in.
    fn ty(&self, ty: &Type) -> String {
        match &ty.kind {
            TypeKind::Int => "int".into(),
            TypeKind::Float => "float".into(),
            TypeKind::Bool => "bool".into(),
            TypeKind::String => "string".into(),
            TypeKind::Duration => "duration".into(),
            TypeKind::List(item) => format!("list[{}]", self.ty(item)),
            TypeKind::Map(item) => format!("map[{}]", self.ty(item)),
            // `?` binds to the nearest type, so an optional proc that returns something
            // keeps its parentheses; every other pair is dropped.
            TypeKind::Optional(inner) => match &inner.kind {
                TypeKind::Proc(sig) if !sig.rets.is_empty() => format!("({})?", self.ty(inner)),
                _ => format!("{}?", self.ty(inner)),
            },
            TypeKind::Named(name) => qname(name),
            TypeKind::Proc(slot) => {
                let params: Vec<String> = slot
                    .params
                    .iter()
                    .map(|param| match &param.ty {
                        Some(ty) => format!("{}: {}", param.name.name, self.ty(ty)),
                        None => param.name.name.clone(),
                    })
                    .collect();
                let rets: Vec<String> = slot.rets.iter().map(|ret| self.ty(ret)).collect();
                let rets = match rets.as_slice() {
                    [] => String::new(),
                    [ret] => format!(" -> {ret}"),
                    rets => format!(" -> ({})", rets.join(", ")),
                };
                format!("proc({}){rets}", params.join(", "))
            }
            TypeKind::Error => self.slice(ty.span).to_string(),
        }
    }

    // --- Expressions -------------------------------------------------------------

    fn expr(&mut self, expr: &Expr) -> Doc {
        let doc = self.expr_kind(expr);
        self.with_trivia(expr.span, &expr.trivia, doc)
    }

    fn expr_kind(&mut self, expr: &Expr) -> Doc {
        match &expr.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Duration { .. } | ExprKind::Error => {
                Doc::text(self.slice(expr.span))
            }
            ExprKind::Str(lit) | ExprKind::Shell(lit) => self.string(lit),
            ExprKind::Bool(value) => Doc::text(value.to_string()),
            ExprKind::Nil => Doc::text("nil"),
            ExprKind::SelfRef => Doc::text("self"),
            ExprKind::Name(name) => Doc::text(name),
            ExprKind::EnumValue(member) => Doc::text(format!(".{}", member.name)),
            ExprKind::List(items) => {
                let items = items
                    .iter()
                    .map(|item| {
                        let doc = self.expr_kind(item);
                        self.list_item(&item.trivia, doc)
                    })
                    .collect();
                comma_group("[", "]", "[ ]", items, true)
            }
            ExprKind::Map(entries) => {
                let entries = entries.iter().map(|e| self.map_entry(e)).collect();
                comma_group("{", "}", "{ }", entries, true)
            }
            ExprKind::StructLit { name, fields } => {
                let fields = fields
                    .iter()
                    .map(|field| {
                        let doc = Doc::Concat(vec![
                            Doc::text(format!("{}: ", field.name.name)),
                            self.expr(&field.value),
                        ]);
                        self.list_item(&field.trivia, doc)
                    })
                    .collect();
                Doc::Concat(vec![
                    Doc::text(qname(name)),
                    comma_group("{", "}", "{}", fields, true),
                ])
            }
            ExprKind::Paren(inner) => tight("(", self.expr(inner), ")"),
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
                Doc::Concat(vec![self.expr(base), tight("[", self.expr(index), "]")])
            }
            ExprKind::Call { callee, args } => {
                let args = args.iter().map(|a| self.arg(a)).collect();
                Doc::Concat(vec![
                    self.expr(callee),
                    comma_group("(", ")", "()", args, false),
                ])
            }
            ExprKind::Send { agent, prompt } => {
                Doc::Concat(vec![self.expr(agent), Doc::text(" <- "), self.expr(prompt)])
            }
        }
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
        let key = match entry.key.quoted {
            true => self.slice(entry.key.span),
            false => entry.key.name.as_str(),
        };
        let doc = Doc::Concat(vec![Doc::text(format!("{key}: ")), self.expr(&entry.value)]);
        self.list_item(&entry.trivia, doc)
    }

    /// A string-like literal, copied from the source: a `"…"` string as written, a
    /// backtick string to re-indent with its line, a `$` line as written. A `$` line
    /// `canon` wrote for an `sh("…")` call has an empty span, as no lexed one does
    /// (its span holds the `$`), and prints from its text.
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
        let lines = match body < close_line {
            true => text[body..close_line - 1]
                .split('\n')
                .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
                .collect(),
            false => Vec::new(),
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
            close: close.to_string(),
            shift,
        }
    }

    // --- Comments ----------------------------------------------------------------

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
            docs.push(match own_line {
                true => Doc::HardLine,
                false => Doc::text(" "),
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
        inner.push(match i == last {
            true => Doc::IfBreak(","),
            false => Doc::text(","),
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
    let doc = match text.contains('\n') {
        true => Doc::Raw(text),
        false => Doc::Text(text),
    };
    Doc::Concat(vec![doc, Doc::BreakParent])
}
