//! The tree to text: each node as a [`Doc`], and the block printer that lays out the
//! line-level items of a file or body and owns what sits between them: blank lines,
//! own-line comments and alignment runs. Each item is rendered before it is padded, so
//! alignment never changes how a line wraps, and literals are copied from the source so
//! their spelling and value never change. The items between a `// fmt: off` and its
//! `// fmt: on` are not rendered: their lines are copied as written.

use std::borrow::Cow;
use std::mem;

use unicode_width::UnicodeWidthStr;

use super::canon;
use super::doc::{render, Doc, Fence, Shift, INDENT};
use super::verbatim::{self, own_line, Markers, Reading};
use crate::ast::{
    Arg, Block, Body, Comment, Decl, DeclValue, DefKind, Else, EnumMember, Expr, ExprKind,
    FieldDecl, File, ForHead, ForIter, ForStmt, Ident, IfStmt, Import, Item, MapEntry, MatchArm,
    MatchStmt, Member, ParallelBody, Param, Pattern, PatternKind, PlaceKind, QName, Setting,
    SettingValue, SlotParam, Stmt, StmtKind, StrKind, StrLit, Trivia, Type, TypeKind,
};
use crate::diag::Span;
use crate::lexer::{gap_lines, lex};

/// A package file's canonical text.
pub(super) fn file(file: &File, src: &str) -> String {
    Printer::new(src).file(file)
}

/// The canonical text of `stmt`, a statement written in `src` at column `indent` of a block,
/// as its lines print there: its first line indented too.
pub(super) fn statement(stmt: &Stmt, src: &str, indent: usize) -> String {
    let mut printer = Printer::new(src);
    printer.indent = indent;
    printer.item_end = stmt.span.end;
    let doc = printer.stmt(stmt);
    format!("{}{}", " ".repeat(indent), render(&doc, indent))
}

/// How printing package file `file`, read from `src`, reads its markers.
pub(super) fn reading(file: &File, src: &str) -> Reading {
    let mut printer = Printer::new(src);
    printer.file(file);
    printer.reading
}

/// A settings file's canonical text.
pub(super) fn settings(body: &Body, src: &str) -> String {
    let mut printer = Printer::new(src);
    let (settings, end) = printer.settings(&body.settings, &body.end, 0, src.len());
    let text = Printer::lines(settings, end, 0);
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
    StructBody,
    Proc,
    Def(DefKind),
    Daemon,
    Test,
}

fn item_kind(item: &Item) -> ItemKind {
    match item {
        Item::Decl(decl) => match &decl.value {
            // An alias lines up with the constants beside it.
            DeclValue::Const(_) | DeclValue::Alias(_) => ItemKind::Const,
            DeclValue::Struct(_) => ItemKind::Struct,
            DeclValue::Enum(_) => ItemKind::Enum,
            DeclValue::StructBody(_) => ItemKind::StructBody,
            DeclValue::Proc(_) => ItemKind::Proc,
            DeclValue::Def(def) => ItemKind::Def(def.kind),
        },
        Item::Daemon(_) => ItemKind::Daemon,
        Item::Test(_) => ItemKind::Test,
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
    /// Whether `code` is lines kept as written, each ending in its line break but a last
    /// one that ends at its container's closer.
    verbatim: bool,
}

impl<'t> Entry<'t> {
    /// The lines `text` a `// fmt: off` keeps, after `leading`, the comments up to it.
    fn verbatim(leading: &'t [Comment], blank: u32, text: String) -> Self {
        Self {
            leading,
            blank,
            gap: 0,
            code: text,
            key: None,
            joins: false,
            trailing: Vec::new(),
            verbatim: true,
        }
    }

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
    /// Whether a `,` follows it: not after lines a `// fmt: off` keeps, which carry
    /// their own.
    comma: bool,
}

/// Where the items of a list or the entries of a map end in the source.
#[derive(Debug, Clone, Copy)]
enum End {
    /// At its closer, `]` or `}`, which starts here.
    Closer(usize),
    /// Here, at the end of its last item: a setting's bare list, which has no `]`.
    Bare(usize),
}

struct Printer<'s> {
    src: &'s str,
    /// Every comment's span, in source order.
    comments: Vec<Span>,
    /// The `// fmt: off` and `// fmt: on` comments among them.
    markers: Markers,
    /// How it read them.
    reading: Reading,
    /// The indent of the line-level item being built.
    indent: usize,
    /// Where that item ends.
    item_end: usize,
    /// The comments trailing a node inside that item which ends where it ends.
    hoisted: Vec<Comment>,
}

impl<'s> Printer<'s> {
    fn new(src: &'s str) -> Self {
        let comments = lex(src).comments;
        Self {
            src,
            markers: Markers::from_spans(src, &comments),
            reading: Reading::default(),
            comments,
            indent: 0,
            item_end: 0,
            hoisted: Vec::new(),
        }
    }

    /// A package file's canonical text.
    fn file(&mut self, file: &File) -> String {
        let mut sections = Vec::new();
        let (header, imports) = self.imports(&file.imports);
        sections.extend([header, imports]);
        let (items, end) = self.items(&file.items, &file.end);
        sections.push(Self::lines(items, end, 0));
        finish(self.src, sections)
    }

    fn slice(&self, span: Span) -> &'s str {
        &self.src[span.start..span.end]
    }

    /// Lays out `entries` at `indent`, then the comments `end`, as lines joined by line
    /// breaks, each indented but kept lines, with no break after the last.
    fn lines(mut entries: Vec<Entry<'_>>, end: &[Comment], indent: usize) -> String {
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
            if entry.verbatim {
                if !entry.code.is_empty() {
                    let kept = &entry.code;
                    lines.push(kept.strip_suffix('\n').unwrap_or(kept).to_owned());
                }
                continue;
            }
            if !entry.leading.is_empty() {
                lines.extend((0..entry.gap).map(|_| String::new()));
            }
            lines.push(format!("{pad}{}", entry.code));
        }
        // The `// fmt: on` after kept lines takes no blank line: those before it are kept.
        let after_kept = entries.last().is_none_or(|entry| entry.verbatim);
        for (i, c) in end.iter().enumerate() {
            let blank = if i == 0 && after_kept {
                0
            } else {
                c.blank_lines
            };
            comment(&mut lines, blank, c);
        }
        lines.join("\n")
    }

    /// Entries for the items of a file, whose comments at its end are `end`, and the
    /// comments of those still to print.
    fn items<'t>(&mut self, items: &'t [Item], end: &'t Trivia) -> (Vec<Entry<'t>>, &'t [Comment]) {
        let blank = |i: usize| {
            let kind = item_kind(&items[i]);
            match i.checked_sub(1).map(|prev| item_kind(&items[prev])) {
                None => 0,
                Some(prev) if prev != kind => 1,
                Some(_) => first_gap(item_trivia(&items[i])),
            }
        };
        self.line_level(
            items,
            end,
            self.src.len(),
            item_trivia,
            blank,
            |p, i, blank| p.item(&items[i], blank),
        )
    }

    /// Entries for settings at `indent`, in a body whose comments before its closer, `}`
    /// at `closer` or the end of the file, are `end`, and the comments of those still to
    /// print.
    fn settings<'t>(
        &mut self,
        settings: &'t [Setting],
        end: &'t Trivia,
        indent: usize,
        closer: usize,
    ) -> (Vec<Entry<'t>>, &'t [Comment]) {
        let blank = |i: usize| {
            if i == 0 {
                0
            } else if is_slot(&settings[i]) || is_slot(&settings[i - 1]) {
                1
            } else {
                first_gap(&settings[i].trivia)
            }
        };
        self.line_level(
            settings,
            end,
            closer,
            |setting| &setting.trivia,
            blank,
            |p, i, blank| {
                let setting = &settings[i];
                p.entry(indent, setting.span, &setting.trivia, blank, |p| {
                    p.setting(setting)
                })
            },
        )
    }

    /// Entries for the line-level `nodes` of a container, whose comments before its
    /// closer, `}` at `closer` or the end of the file, are `end`, and the comments of
    /// those still to print. `blank` gives the blank lines before node `i`, and `build`
    /// its entry with that many.
    ///
    /// A node between a `// fmt: off` and its `// fmt: on` is not built. Each such
    /// stretch is one entry of the lines it keeps, led by the comments before it up to
    /// its `// fmt: off`, with the blank lines its first node would have. The node its
    /// `// fmt: on` leads keeps the comments from that one on, and no blank line.
    fn line_level<'t, T>(
        &mut self,
        nodes: &'t [T],
        end: &'t Trivia,
        closer: usize,
        trivia: impl Fn(&'t T) -> &'t Trivia,
        blank: impl Fn(usize) -> u32,
        mut build: impl FnMut(&mut Self, usize, u32) -> Entry<'t>,
    ) -> (Vec<Entry<'t>>, &'t [Comment]) {
        let slots: Vec<&'t [Comment]> = nodes
            .iter()
            .map(|node| trivia(node).leading())
            .chain([end.leading()])
            .collect();
        let scan = self.markers.scan(&slots);
        self.reading.record(self.src, &scan, closer);
        let mut stretches = scan.stretches.iter().peekable();
        let mut entries = Vec::with_capacity(nodes.len());
        // The first comment still to print, as its slot and its index there, none once a
        // stretch runs to the closer; and whether it is the `// fmt: on` closing one.
        let mut from = Some((0, 0));
        let mut after_on = false;
        for (slot, comments) in slots.iter().enumerate() {
            let Some((_, mut index)) = from.filter(|&(at, _)| at == slot) else {
                // A stretch holds this node.
                continue;
            };
            while let Some(stretch) = stretches.next_if(|s| s.off.slot == slot) {
                let blank = if after_on {
                    0
                } else if slot < nodes.len() {
                    blank(slot)
                } else if entries.is_empty() {
                    0
                } else {
                    comments[index].blank_lines.min(1)
                };
                let text = verbatim::kept_text(self.src, stretch.kept(self.src, closer));
                let leading = &comments[index..=stretch.off.index];
                entries.push(Entry::verbatim(leading, blank, text));
                from = stretch.on.map(|on| (on.slot, on.index));
                after_on = true;
                match from {
                    Some((on, on_index)) if on == slot => index = on_index,
                    _ => break,
                }
            }
            if slot == nodes.len() || from.is_none_or(|(at, _)| at != slot) {
                continue;
            }
            let mut entry = build(self, slot, if after_on { 0 } else { blank(slot) });
            entry.leading = &entry.leading[index..];
            entries.push(entry);
            from = Some((slot + 1, 0));
            after_on = false;
        }
        let end = from.map_or(&[][..], |(_, index)| &slots[nodes.len()][index..]);
        (entries, end)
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
            verbatim: false,
        }
    }

    /// The braces of a block laid out over lines: `inner` is its lines at one indent
    /// deeper than the item's.
    fn braces(&self, inner: &str) -> Doc {
        if inner.is_empty() {
            return Doc::text("{}");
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

    /// The file's header comments, and its imports, in order, in sections: one blank line
    /// where the section changes and none inside one, so a blank line between an import's
    /// comments, or before its code, goes too. The leading comments of the import written
    /// first, up to their last blank line, are the file's header and stay at the top; any
    /// others travel with their import, the section's blank line above them.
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
        let header = Self::lines(Vec::new(), &comments[..split], 0);

        // Each import's own comments, with no blank line between them.
        let leading: Vec<Vec<Comment>> = imports
            .iter()
            .map(|import| {
                let own = if std::ptr::eq(import, first) {
                    &comments[split..]
                } else {
                    import.trivia.leading()
                };
                own.iter()
                    .map(|c| Comment {
                        blank_lines: 0,
                        ..c.clone()
                    })
                    .collect()
            })
            .collect();

        let entries = imports
            .iter()
            .enumerate()
            .map(|(i, import)| {
                let section = canon::import_section(import.kind);
                let blank = match i.checked_sub(1) {
                    Some(prev) if canon::import_section(imports[prev].kind) != section => 1,
                    _ => 0,
                };
                let mut entry = self.entry(0, import.span, &import.trivia, blank, |p| {
                    let mut text = format!("import {}", p.slice(import.path_span));
                    if let Some(alias) = &import.alias {
                        text.push_str(" as ");
                        text.push_str(&alias.name);
                    }
                    Code::new(Doc::text(text))
                });
                entry.leading = &leading[i];
                entry.gap = 0;
                entry
            })
            .collect();
        (header, Self::lines(entries, &[], 0))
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
            Item::Test(test) => self.entry(0, test.span, &test.trivia, blank, |p| {
                Code::new(Doc::Concat(vec![
                    Doc::text(format!("test {} ", p.slice(test.name_span))),
                    p.block(&test.body),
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
        let decl_name = &decl.name.name;
        let name = Doc::text(decl_name);
        match &decl.value {
            DeclValue::Const(value) => self.constant(name, value),
            // An agent made by a call prints as that call (§9.1).
            DeclValue::Def(def) if def.call.is_some() => {
                self.constant(name, def.call.as_deref().expect("matched above"))
            }
            DeclValue::Def(def) => {
                // A block written as a local's value keeps its `:=`, which the checker refuses.
                let colon = if def.colon_eq { " := " } else { " :: " };
                let mut docs = vec![name, Doc::text(colon), Doc::text(def.kind.as_str())];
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
                let mut docs = vec![name];
                if !proc.type_params.is_empty() {
                    let names: Vec<&str> =
                        proc.type_params.iter().map(|p| p.name.as_str()).collect();
                    docs.push(Doc::text(format!("[{}]", names.join(", "))));
                }
                docs.extend([
                    Doc::text(" :: proc"),
                    comma_group("(", ")", "()", params, false),
                ]);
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
                    Self::struct_field,
                );
                let mut docs = vec![name];
                if !decl.type_params.is_empty() {
                    let names: Vec<&str> =
                        decl.type_params.iter().map(|p| p.name.as_str()).collect();
                    docs.push(Doc::text(format!("[{}]", names.join(", "))));
                }
                docs.extend([Doc::text(" :: struct "), fields]);
                Code::new(Doc::Concat(docs))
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
            DeclValue::StructBody(decl) => Code::new(Doc::Concat(vec![
                name,
                Doc::text(format!(" :: {} ", qname(&decl.header))),
                self.body(&decl.body),
            ])),
            // A type is one line, however long (§5.12).
            DeclValue::Alias(decl) => {
                let name = if decl.type_params.is_empty() {
                    name
                } else {
                    let names: Vec<&str> =
                        decl.type_params.iter().map(|p| p.name.as_str()).collect();
                    Doc::text(format!("{}[{}]", decl_name, names.join(", ")))
                };
                Self::aligned(name, Doc::text(self.ty(&decl.ty)), self.indent)
            }
        }
    }

    /// A struct's fields or an enum's members: on one line when written on a
    /// quiet line, otherwise one `item,` per line, at the item's own trivia.
    fn decl_items<'t, T>(
        &mut self,
        span: Span,
        end: &'t Trivia,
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
                    comma: true,
                })
                .collect();
            return comma_group("{", "}", "{}", items, true);
        }
        let indent = self.indent + INDENT;
        let (entries, end) = self.line_level(
            items,
            end,
            closer(span),
            |item| at(item).1,
            |i| later_gap(i, at(&items[i]).1),
            |p, i, blank| {
                let item = &items[i];
                let (span, trivia) = at(item);
                p.entry(indent, span, trivia, blank, |p| {
                    Code::new(Doc::Concat(vec![doc(p, item), Doc::text(",")]))
                })
            },
        );
        self.braces(&Self::lines(entries, end, indent))
    }

    fn struct_field(&mut self, field: &FieldDecl) -> Doc {
        // A proc type too long for its line breaks its parameters (reference §2.7).
        let mut docs = vec![self.typed_doc(&field.name, field.ty.as_ref())];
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
                None => Doc::text("{}"),
                Some(setting) => short_braces(self.setting(setting).doc),
            };
        }
        let indent = self.indent + INDENT;
        let (entries, end) = self.settings(&body.settings, &body.end, indent, closer(body.span));
        self.braces(&Self::lines(entries, end, indent))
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
    /// before the `,`, or a `// fmt: off` or `// fmt: on` is read among them: kept lines
    /// have no line of their own in the bare form, and the list in brackets reads the
    /// markers. The empty list prints `[]` and a list of one is its item (`canon`).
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
            && self
                .markers
                .scan(&verbatim::list_slots(items, |item| &item.trivia))
                .is_empty()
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
            let trivia = outside(item);
            if i == last {
                docs.extend(self.leading(trivia.leading()));
                docs.push(doc);
                self.hoisted.extend(trivia.trailing().iter().cloned());
            } else {
                let item = self.list_item(&trivia, doc);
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
                None => Doc::text("{}"),
                Some(stmt) => short_braces(self.stmt(stmt)),
            };
        }
        let indent = self.indent + INDENT;
        let stmts = &block.stmts;
        let (entries, end) = self.line_level(
            stmts,
            &block.end,
            closer(block.span),
            |stmt| &stmt.trivia,
            |i| later_gap(i, &stmts[i].trivia),
            |p, i, blank| {
                let stmt = &stmts[i];
                p.entry(indent, stmt.span, &stmt.trivia, blank, |p| {
                    match &stmt.kind {
                        // A local constant aligns its `::` as a top-level one does.
                        StmtKind::Decl(decl) => p.decl(decl),
                        _ => Code::new(p.stmt(stmt)),
                    }
                })
            },
        );
        self.braces(&Self::lines(entries, end, indent))
    }

    fn stmt(&mut self, stmt: &Stmt) -> Doc {
        match &stmt.kind {
            StmtKind::Let {
                mutable,
                name,
                ty: None,
                value,
            } => Doc::Concat(vec![
                Doc::text(format!("{}{} := ", mut_word(*mutable), name.name)),
                self.expr(value),
            ]),
            StmtKind::Let {
                mutable,
                name,
                ty: Some(ty),
                value,
            } => Doc::Concat(vec![
                Doc::text(format!("{}{}: ", mut_word(*mutable), name.name)),
                // A proc type too long for its line breaks its parameters (reference §2.7).
                self.type_doc(ty),
                Doc::text(" = "),
                self.expr(value),
            ]),
            StmtKind::LetMany { names, value } => {
                let names: Vec<_> = names
                    .iter()
                    .map(|bound| format!("{}{}", mut_word(bound.mutable), bound.name.name))
                    .collect();
                Doc::Concat(vec![
                    Doc::text(format!("{} := ", names.join(", "))),
                    self.expr(value),
                ])
            }
            StmtKind::Assign { target, op, value } => Doc::Concat(vec![
                self.expr(target),
                Doc::text(format!(" {op} ")),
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
            StmtKind::Parallel { max, body } => self.parallel(max.as_ref(), body),
            StmtKind::With { scope, body } => self.with(scope, body),
            StmtKind::Jailed { jail, body } => self.jailed(jail, body),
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

    /// `parallel [(max=N)] {}` or `parallel [(max=N)] for …`, a statement or a value.
    fn parallel(&mut self, max: Option<&Expr>, body: &ParallelBody) -> Doc {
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

    fn with(&mut self, scope: &Expr, body: &Block) -> Doc {
        self.scoped("with ", scope, body)
    }

    fn jailed(&mut self, jail: &Expr, body: &Block) -> Doc {
        self.scoped("jailed ", jail, body)
    }

    /// `with scope {}` or `jailed NAME {}`: the keyword and its space, the head, the block.
    fn scoped(&mut self, keyword: &'static str, scope: &Expr, body: &Block) -> Doc {
        Doc::Concat(vec![
            Doc::text(keyword),
            self.expr(scope),
            Doc::text(" "),
            self.block(body),
        ])
    }

    fn if_stmt(&mut self, stmt: &IfStmt) -> Doc {
        let mut docs = vec![Doc::text("if ")];
        if let Some(pattern) = &stmt.pattern {
            docs.extend([self.pattern(pattern), Doc::text(" := ")]);
        }
        docs.extend([
            self.expr(&stmt.cond),
            Doc::text(" "),
            self.block(&stmt.then),
        ]);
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
        let arms = &stmt.arms;
        let (entries, end) = self.line_level(
            arms,
            &stmt.end,
            closer(stmt.span),
            |arm| &arm.trivia,
            |i| later_gap(i, &arms[i].trivia),
            |p, i, blank| {
                let arm = &arms[i];
                p.entry(indent, arm.span, &arm.trivia, blank, |p| {
                    Code::new(p.arm(arm))
                })
            },
        );
        Doc::Concat(vec![
            Doc::text("match "),
            self.expr(&stmt.value),
            Doc::text(" "),
            self.braces(&Self::lines(entries, end, indent)),
        ])
    }

    /// A pattern, a match arm's or an `if` head's.
    fn pattern(&mut self, pattern: &Pattern) -> Doc {
        match &pattern.kind {
            PatternKind::Member { name, places: None } => Doc::text(&name.name),
            PatternKind::Member {
                name,
                places: Some(places),
            } => {
                let places = places
                    .iter()
                    .map(|place| {
                        let doc = match &place.kind {
                            PlaceKind::Literal(value) => self.expr(value),
                            PlaceKind::Bind(_) | PlaceKind::Skip => Doc::text(format!(
                                "{}{}",
                                mut_word(place.mutable),
                                bound_name(place.name())
                            )),
                        };
                        self.list_item(&place.trivia, doc)
                    })
                    .collect();
                Doc::Concat(vec![
                    Doc::text(&name.name),
                    comma_group("(", ")", "()", places, false),
                ])
            }
            PatternKind::Any => Doc::text("_"),
            PatternKind::Bind(place) => Doc::text(format!(
                "{}{}",
                mut_word(place.mutable),
                bound_name(place.name())
            )),
            // A file that does not parse is never printed.
            PatternKind::Error => Doc::text(self.slice(pattern.span)),
        }
    }

    /// `pattern => statement`.
    fn arm(&mut self, arm: &MatchArm) -> Doc {
        let pattern = self.pattern(&arm.pattern);
        // A value the author broke onto the line after the `=>` stays there, one step
        // past the pattern, and is not joined to the `=>` (reference §4.14). The parser
        // refuses a comment line between, so the comments leading the value are the
        // ones that ended the `=>`'s own line, and any `/* */` on the value's own line. A
        // line break inside a `/* */` is none, but a `/* */` that spans lines ends its
        // line, as the parser reads it.
        let mut from = arm.pattern.span.end;
        let pattern = match &arm.guard {
            Some(guard) => {
                from = guard.span.end;
                Doc::Concat(vec![pattern, Doc::text(" if "), self.expr(guard)])
            }
            None => pattern,
        };
        let broke = gap_lines(self.slice(Span::new(from, arm.body.span.start))).len() > 1;
        if !broke {
            let body = self.stmt(&arm.body);
            return Doc::Concat(vec![
                pattern,
                Doc::text(" => "),
                self.with_trivia(arm.body.span, &arm.body.trivia, body),
            ]);
        }
        let mut docs = vec![pattern, Doc::text(" =>")];
        // The comments that began on the `=>`'s line stay on it; the rest began on the
        // value's line, after a line break, so they lead the value there.
        let (on_arrow, on_value): (Vec<&Comment>, Vec<&Comment>) = arm
            .body
            .trivia
            .leading()
            .iter()
            .partition(|c| gap_lines(self.slice(Span::new(from, c.span.start))).len() == 1);
        for comment in on_arrow {
            docs.push(Doc::text(" "));
            docs.push(comment_doc(comment));
        }
        let value = self.deeper(|p| {
            let mut value = vec![Doc::HardLine];
            for comment in on_value {
                value.push(comment_doc(comment));
                value.push(Doc::text(" "));
            }
            value.push(p.stmt(&arm.body));
            let trailing = arm.body.trivia.trailing();
            if arm.body.span.end == p.item_end {
                p.hoisted.extend(trailing.iter().cloned());
            } else {
                value.extend(p.trailing(trailing));
            }
            Doc::Concat(value)
        });
        docs.push(Doc::indent(value));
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
            StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } | StmtKind::Block(body) => {
                self.short_block(body)
            }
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
            // A match lays its arms out one per line, and so does a parallel its branches.
            ExprKind::Match(_) | ExprKind::Parallel(_) => false,
            ExprKind::With(with) => self.short_block(&with.body),
            ExprKind::Jailed(jailed) => self.short_block(&jailed.body),
            ExprKind::Proc(proc) => self.short_block(&proc.body),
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
        let mut text = mut_word(param.mutable).to_owned();
        if param.named_only.is_some() {
            text.push('~');
        }
        text.push_str(&param.name.name);
        let mut docs = Vec::new();
        // A proc type too long for its line breaks its parameters (reference §2.7).
        match (&param.ty, &param.default) {
            (Some(ty), Some(default)) => {
                text.push_str(": ");
                docs.extend([
                    Doc::text(text),
                    self.type_doc(ty),
                    Doc::text(" = "),
                    self.expr(default),
                ]);
            }
            (Some(ty), None) => {
                text.push_str(": ");
                docs.extend([Doc::text(text), self.type_doc(ty)]);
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
        // A proc type too long for its line breaks its parameters (reference §2.7).
        let doc = self.typed_doc(&param.name, param.ty.as_ref());
        self.list_item(&param.trivia, doc)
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

    /// [`Self::typed`] as a [`Doc`], so a proc type in it may break its parameters.
    fn typed_doc(&self, name: &Ident, ty: Option<&Type>) -> Doc {
        match ty {
            Some(ty) => Doc::Concat(vec![
                Doc::text(format!("{}: ", name.name)),
                self.type_doc(ty),
            ]),
            None => Doc::text(&name.name),
        }
    }

    /// A signature's return types: nothing, ` -> T` or ` -> A, B`. `-> (T)` is `-> T`.
    fn rets(&self, rets: &[Type]) -> String {
        let rets: Vec<String> = rets.iter().map(|ret| self.ty(ret)).collect();
        if rets.is_empty() {
            String::new()
        } else {
            format!(" -> {}", rets.join(", "))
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
            TypeKind::List(item) => format!("list[{}]", self.ty(item)),
            TypeKind::Map(key, value) => format!("map[{}, {}]", self.ty(key), self.ty(value)),
            TypeKind::Result(value, error) => {
                format!("result[{}, {}]", self.ty(value), self.ty(error))
            }
            // `?` binds to the nearest type, so an optional proc that returns something
            // keeps its parentheses; every other pair is dropped.
            TypeKind::Optional(inner) => match &inner.kind {
                TypeKind::Proc(sig) if !sig.rets.is_empty() => format!("({})?", self.ty(inner)),
                _ => format!("{}?", self.ty(inner)),
            },
            TypeKind::Named(name) => qname(name),
            TypeKind::Applied { name, args } => {
                let args: Vec<String> = args.iter().map(|arg| self.ty(arg)).collect();
                format!("{}[{}]", qname(name), args.join(", "))
            }
            TypeKind::Proc(slot) => {
                let params: Vec<String> = slot
                    .params
                    .iter()
                    .map(|param| {
                        let mutable = mut_word(param.mutable);
                        let tilde = if param.named_only.is_some() { "~" } else { "" };
                        let mark = if param.default.is_some() { " = _" } else { "" };
                        format!(
                            "{mutable}{tilde}{}{mark}",
                            self.typed(&param.name, param.ty.as_ref())
                        )
                    })
                    .collect();
                format!("proc({}){}", params.join(", "), self.rets(&slot.rets))
            }
            TypeKind::Never => "!".into(),
            TypeKind::Nil => "nil".into(),
            TypeKind::Discard => "_".into(),
            TypeKind::Error => self.slice(ty.span).to_owned(),
        }
    }

    /// [`Self::ty`] as a [`Doc`]: a proc type's parameters are a [`comma_group`], as a proc
    /// declaration's are, so they break to one a line, each ending in `,`, when the type
    /// does not fit on its line (reference §2.7). Everything else prints as `ty` does.
    fn type_doc(&self, ty: &Type) -> Doc {
        match &ty.kind {
            TypeKind::List(item) => Doc::Concat(vec![
                Doc::text("list["),
                self.type_doc(item),
                Doc::text("]"),
            ]),
            TypeKind::Map(key, value) => Doc::Concat(vec![
                Doc::text("map["),
                self.type_doc(key),
                Doc::text(", "),
                self.type_doc(value),
                Doc::text("]"),
            ]),
            TypeKind::Result(value, error) => Doc::Concat(vec![
                Doc::text("result["),
                self.type_doc(value),
                Doc::text(", "),
                self.type_doc(error),
                Doc::text("]"),
            ]),
            TypeKind::Optional(inner) => match &inner.kind {
                TypeKind::Proc(sig) if !sig.rets.is_empty() => {
                    Doc::Concat(vec![Doc::text("("), self.type_doc(inner), Doc::text(")?")])
                }
                _ => Doc::Concat(vec![self.type_doc(inner), Doc::text("?")]),
            },
            TypeKind::Applied { name, args } => {
                let mut docs = vec![Doc::text(format!("{}[", qname(name)))];
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        docs.push(Doc::text(", "));
                    }
                    docs.push(self.type_doc(arg));
                }
                docs.push(Doc::text("]"));
                Doc::Concat(docs)
            }
            TypeKind::Proc(slot) => {
                let items = slot
                    .params
                    .iter()
                    .map(|param| {
                        let mutable = mut_word(param.mutable);
                        let tilde = if param.named_only.is_some() { "~" } else { "" };
                        let mark = if param.default.is_some() { " = _" } else { "" };
                        let doc = Doc::Concat(vec![
                            Doc::text(mutable),
                            Doc::text(tilde),
                            self.typed_doc(&param.name, param.ty.as_ref()),
                            Doc::text(mark),
                        ]);
                        ListItem {
                            doc,
                            trailing: Vec::new(),
                            comma: true,
                        }
                    })
                    .collect();
                Doc::Concat(vec![
                    Doc::text("proc"),
                    comma_group("(", ")", "()", items, false),
                    Doc::text(self.rets(&slot.rets)),
                ])
            }
            _ => Doc::text(self.ty(ty)),
        }
    }

    fn expr(&mut self, expr: &Expr) -> Doc {
        let doc = self.expr_kind(expr);
        self.with_trivia(expr.span, &outside(expr), doc)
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
            ExprKind::List(items) => {
                let end = match items.last() {
                    Some(last) if last.span.end == expr.span.end => End::Bare(expr.span.end),
                    _ => End::Closer(closer(expr.span)),
                };
                let items: Vec<_> = items.iter().map(|item| (item, outside(item))).collect();
                let items = self.deeper(|p| {
                    p.listed(
                        &items,
                        end,
                        |(_, trivia)| trivia,
                        |p, (item, _)| p.expr_kind(item),
                    )
                });
                container("[", "]", "[]", items, held(expr), false)
            }
            ExprKind::Map(entries) => {
                let end = End::Closer(closer(expr.span));
                let entries =
                    self.deeper(|p| p.listed(entries, end, |entry| &entry.trivia, Self::map_entry));
                container("{", "}", "{}", entries, held(expr), true)
            }
            ExprKind::StructLit {
                name,
                types,
                fields,
            } => {
                let head = if types.is_empty() {
                    qname(name)
                } else {
                    let types: Vec<String> = types.iter().map(|ty| self.ty(ty)).collect();
                    format!("{}[{}]", qname(name), types.join(", "))
                };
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
                    Doc::text(head),
                    container("{", "}", "{}", fields, held(expr), true),
                ])
            }
            ExprKind::Paren(inner) => {
                let inner = self.deeper(|p| p.expr(inner));
                tight("(", inner, ")")
            }
            ExprKind::Unary { op, operand } => {
                Doc::Concat(vec![Doc::text(op.as_str()), self.expr(operand)])
            }
            ExprKind::Ask(call) => Doc::Concat(vec![Doc::text("ask "), self.expr(call)]),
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
            ExprKind::Call { .. } if expr.is_piped_call() => self.pipe_chain(expr),
            ExprKind::Call { callee, args } => {
                let args = self.deeper(|p| args.iter().map(|a| p.arg(a)).collect());
                Doc::Concat(vec![
                    self.expr(callee),
                    container("(", ")", "()", args, held(expr), false),
                ])
            }
            ExprKind::Type(ty) => Doc::text(self.ty(ty)),
            ExprKind::Types(types) => {
                let types: Vec<String> = types.iter().map(|ty| self.ty(ty)).collect();
                Doc::text(types.join(", "))
            }
            ExprKind::If(stmt) => self.if_stmt(stmt),
            ExprKind::Match(stmt) => self.match_stmt(stmt),
            ExprKind::With(with) => self.with(&with.scope, &with.body),
            ExprKind::Jailed(jailed) => self.jailed(&jailed.jail, &jailed.body),
            ExprKind::Parallel(parallel) => self.parallel(parallel.max.as_ref(), &parallel.body),
            ExprKind::Proc(proc) => {
                let params = proc.params.iter().map(|p| self.param(p)).collect();
                let mut docs = vec![
                    Doc::text("proc"),
                    comma_group("(", ")", "()", params, false),
                ];
                let rets = self.rets(&proc.rets);
                if !rets.is_empty() {
                    docs.push(Doc::text(rets));
                }
                docs.extend([Doc::text(" "), self.block(&proc.body)]);
                Doc::Concat(docs)
            }
        }
    }

    /// A call whose first argument a `|>` hands in (§6.8), with the piped calls that
    /// argument holds: the value the chain starts from, then each call after `|> `, its
    /// other arguments in parentheses when it has any or its callee is no name path. On
    /// one line when it fits, else broken before every `|>`, each step on a line of its own
    /// one level in. The comments on a piped argument, and on the step's call it holds,
    /// which no other node prints, lead the chain or trail the step they follow.
    fn pipe_chain(&mut self, expr: &Expr) -> Doc {
        // Each step's piped argument, callee and other arguments, the outermost first,
        // down to the value the chain starts from.
        let mut steps = Vec::new();
        let mut head = expr;
        while let ExprKind::Call { callee, args } = &head.kind {
            match args.split_first() {
                Some((piped, rest)) if piped.pipe.is_some() => {
                    steps.push((piped, &**callee, rest));
                    head = &piped.value;
                }
                _ => break,
            }
        }
        steps.reverse();
        let mut leading = Vec::new();
        let mut trailing = Vec::with_capacity(steps.len());
        for (i, (piped, _, _)) in steps.iter().enumerate() {
            leading.extend_from_slice(piped.trivia.leading());
            let mut after = piped.trivia.trailing().to_vec();
            // The value the first step takes prints its own.
            if i > 0 {
                let value = outside(&piped.value);
                leading.extend_from_slice(value.leading());
                after.extend_from_slice(value.trailing());
            }
            after.sort_by_key(|comment| comment.span.start);
            trailing.push(after);
        }
        leading.sort_by_key(|comment| comment.span.start);
        let head = self.expr(head);
        let steps = self.deeper(|p| {
            let mut docs = Vec::new();
            for ((_, callee, rest), after) in steps.iter().zip(&trailing) {
                docs.extend(p.trailing(after));
                docs.extend([Doc::Line, Doc::text("|> "), p.expr(callee)]);
                // Only a name path is called with no parentheses: `|> json.decode[T]()`
                // keeps them.
                if !rest.is_empty() || !crate::parser::name_path(callee) {
                    let args = p.deeper(|p| rest.iter().map(|arg| p.arg(arg)).collect());
                    docs.push(comma_group("(", ")", "()", args, false));
                }
            }
            docs
        });
        let chain = Doc::Concat(vec![head, Doc::indent(Doc::Concat(steps))]);
        let mut docs = self.leading(&leading);
        docs.push(Doc::group(chain));
        Doc::Concat(docs)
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
        let value = match arg.mutable {
            Some(_) => Doc::Concat(vec![Doc::text("mut "), value]),
            None => value,
        };
        let doc = match &arg.name {
            Some(name) => Doc::Concat(vec![Doc::text(format!("{}=", name.name)), value]),
            None => value,
        };
        self.list_item(&arg.trivia, doc)
    }

    /// A map entry, its comments aside.
    fn map_entry(&mut self, entry: &MapEntry) -> Doc {
        let key = if entry.key.quoted {
            self.slice(entry.key.span)
        } else {
            entry.key.name.as_str()
        };
        Doc::Concat(vec![Doc::text(format!("{key}: ")), self.expr(&entry.value)])
    }

    /// The items of a list or the entries of a map, which end at `end`: each one's
    /// document by `build` and its comments by `trivia`.
    ///
    /// A node between a `// fmt: off` and its `// fmt: on` is not built. Each such
    /// stretch is one item of the lines it keeps, with no `,` after it, led by the
    /// comments before it up to its `// fmt: off`. The node its `// fmt: on` leads keeps
    /// the comments from that one on. After the last node, the comments before a
    /// `// fmt: off` trail the item before it, and those from a `// fmt: on` the stretch
    /// it closes.
    ///
    /// A bare list prints in brackets when a stretch keeps some of it. A stretch that
    /// runs to its end keeps its lines up to the end of its last item, which has no `,`
    /// to keep, so the `,` a list in brackets over lines ends its last item with follows
    /// them.
    fn listed<T>(
        &mut self,
        nodes: &[T],
        end: End,
        trivia: impl Fn(&T) -> &Trivia,
        mut build: impl FnMut(&mut Self, &T) -> Doc,
    ) -> Vec<ListItem> {
        let slots = verbatim::list_slots(nodes, &trivia);
        let scan = self.markers.scan(&slots);
        let (End::Closer(closer) | End::Bare(closer)) = end;
        self.reading.record(self.src, &scan, closer);
        let mut stretches = scan.stretches.iter().peekable();
        let mut items: Vec<ListItem> = Vec::with_capacity(nodes.len());
        // Comments after the last node trail the item printed before them.
        let trail = |items: &mut Vec<ListItem>, docs: Vec<Doc>| {
            if let Some(item) = items.last_mut() {
                item.trailing.extend(docs);
            }
        };
        // The first comment still to print, as its slot and its index there, none once a
        // stretch runs to the closer.
        let mut from = Some((0, 0));
        for (slot, comments) in slots.iter().enumerate() {
            let Some((_, mut index)) = from.filter(|&(at, _)| at == slot) else {
                // A stretch holds this node.
                continue;
            };
            let after_last = slot == nodes.len();
            while let Some(stretch) = stretches.next_if(|s| s.off.slot == slot) {
                let off = stretch.off.index;
                let mut docs = if after_last {
                    trail(&mut items, self.trailing(&comments[index..off]));
                    self.leading(&comments[off..=off])
                } else {
                    self.leading(&comments[index..=off])
                };
                let text = verbatim::kept_text(self.src, stretch.kept(self.src, closer));
                docs.push(Doc::Verbatim(text));
                items.push(ListItem {
                    doc: Doc::Concat(docs),
                    trailing: Vec::new(),
                    comma: matches!(end, End::Bare(_)) && stretch.on.is_none(),
                });
                from = stretch.on.map(|on| (on.slot, on.index));
                match from {
                    Some((on, on_index)) if on == slot => index = on_index,
                    _ => break,
                }
            }
            if from.is_none_or(|(at, _)| at != slot) {
                continue;
            }
            if after_last {
                trail(&mut items, self.trailing(&comments[index..]));
                continue;
            }
            let node = &nodes[slot];
            let doc = build(self, node);
            // The last node's trailing comments are the slot after it.
            let trailing = if slot + 1 < nodes.len() {
                trivia(node).trailing()
            } else {
                &[]
            };
            items.push(self.list_item_parts(&comments[index..], doc, trailing));
            from = Some((slot + 1, 0));
        }
        items
    }

    /// A string-like literal, copied from the source: a `"…"` string as written, a
    /// backtick string to re-indent with its line, a `$` line as written. A `$` line
    /// `canon` wrote for an `sh("…")` call has an empty span, as no lexed one does (its
    /// span holds the `$`), and prints from its text.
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
        self.list_item_parts(trivia.leading(), doc, trivia.trailing())
    }

    /// [`Self::list_item`] with its `leading` and `trailing` comments apart.
    fn list_item_parts(&self, leading: &[Comment], doc: Doc, trailing: &[Comment]) -> ListItem {
        if leading.is_empty() && trailing.is_empty() {
            return ListItem {
                doc,
                trailing: Vec::new(),
                comma: true,
            };
        }
        let mut docs = self.leading(leading);
        docs.push(doc);
        ListItem {
            doc: Doc::Concat(docs),
            trailing: self.trailing(trailing),
            comma: true,
        }
    }

    fn leading(&self, comments: &[Comment]) -> Vec<Doc> {
        let mut docs = Vec::new();
        for comment in comments {
            let own_line = own_line(self.src, comment.span);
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
            let own_line = own_line(self.src, comment.span);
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
/// a space inside the brackets of the one-line form: maps and struct literals are spaced,
/// lists, argument lists, parameter lists and parentheses are not. `empty` is the form
/// with no item.
fn comma_group(open: &str, close: &str, empty: &str, items: Vec<ListItem>, spaced: bool) -> Doc {
    if items.is_empty() {
        return Doc::text(empty);
    }
    let line = || if spaced { Doc::Line } else { Doc::SoftLine };
    let last = items.len() - 1;
    let mut inner = vec![line()];
    for (i, item) in items.into_iter().enumerate() {
        inner.push(item.doc);
        if item.comma {
            inner.push(if i == last {
                Doc::IfBreak(",")
            } else {
                Doc::text(",")
            });
        }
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

/// [`comma_group`], or for a container with no item that holds comments, `open`, the
/// `held` comments one per line one indent in, and `close` on a line of its own.
fn container(
    open: &str,
    close: &str,
    empty: &str,
    items: Vec<ListItem>,
    held: &[Comment],
    spaced: bool,
) -> Doc {
    if !items.is_empty() || held.is_empty() {
        return comma_group(open, close, empty, items, spaced);
    }
    let lines = held
        .iter()
        .flat_map(|comment| [Doc::HardLine, comment_doc(comment)])
        .collect();
    Doc::Concat(vec![
        Doc::text(open),
        Doc::indent(Doc::Concat(lines)),
        Doc::HardLine,
        Doc::text(close),
    ])
}

/// The comments written inside `expr`'s brackets when it is an empty list, map, struct
/// literal or argument list. With no item to lead or trail, they trail `expr` itself
/// (see [`Trivia`]), so they are the run of its trailing comments that starts before its
/// closer ends. Anything else holds none.
fn held(expr: &Expr) -> &[Comment] {
    let empty = match &expr.kind {
        ExprKind::List(items) => items.is_empty(),
        ExprKind::Map(entries) => entries.is_empty(),
        ExprKind::StructLit { fields, .. } => fields.is_empty(),
        ExprKind::Call { args, .. } => args.is_empty(),
        _ => false,
    };
    if !empty {
        return &[];
    }
    let trailing = expr.trivia.trailing();
    let inside = trailing.partition_point(|comment| comment.span.start < expr.span.end);
    &trailing[..inside]
}

/// `expr`'s comments outside its brackets: its trivia without the comments it
/// [`held`], which its brackets print.
fn outside(expr: &Expr) -> Cow<'_, Trivia> {
    let held = held(expr).len();
    if held == 0 {
        return Cow::Borrowed(&expr.trivia);
    }
    let mut trivia = Trivia::NONE;
    let leading = expr.trivia.leading();
    if !leading.is_empty() {
        trivia.extend_leading(leading.iter().cloned());
    }
    trivia.set_blank_lines(expr.trivia.blank_lines());
    let after = &expr.trivia.trailing()[held..];
    if !after.is_empty() {
        trivia.extend_trailing(after.iter().cloned());
    }
    Cow::Owned(trivia)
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

/// The blank lines before the line-level node at `i` in a block, a body or a declaration's
/// braces, whose trivia is `trivia`: none before the first, else [`first_gap`].
fn later_gap(i: usize, trivia: &Trivia) -> u32 {
    if i == 0 {
        0
    } else {
        first_gap(trivia)
    }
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

/// The `mut ` that stands before a name written with one, and nothing before another.
fn mut_word(mutable: Option<Span>) -> &'static str {
    if mutable.is_some() {
        "mut "
    } else {
        ""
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
        Item::Test(test) => &test.trivia,
    }
}

/// Where the `}` closing a container spanning `span` starts.
fn closer(span: Span) -> usize {
    span.end - 1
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
