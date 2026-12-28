//! Shared helpers for the golden tests: a token dump, a syntax tree dump and the
//! rendered diagnostics, all over the path every fixture is "read from", and config
//! trees in a temp dir for the resolver's.

use afkd_lang::ast::{
    Arg, Block, Body, Comment, Decl, DeclValue, Else, Expr, ExprKind, File, ForHead, ForIter,
    ForStmt, IfStmt, Item, MatchStmt, Member, ParallelBody, Param, Pattern, PatternKind, PlaceKind,
    QName, Setting, SettingValue, ShellLine, SlotParam, Stmt, StmtKind, StrKind, StrLit, StrPart,
    Trivia, Type, TypeKind, TypeParam,
};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use afkd_lang::schema::{
    self, CallSchema, HandleSchema, Key, KindSchema, MapKeys, ParamSchema, ParamType, PluginSchema,
    Schema, Schemas, SlotSig, Timing, ValueType,
};
use afkd_lang::types;
use afkd_lang::{
    lex, load_from, manifest, needless_return_findings, parse, parse_settings, resolve, AgentDecl,
    CheckOptions, Evaluation, FileDiagnostic, InstalledPlugin, LoadOptions, PluginShape, Program,
    ResolveOptions, Resolved, Segment, SourceFile, Span, Token, TokenKind, Tree,
};
use tempfile::TempDir;

/// claude's and codex's declarations, read from their crates' manifests: the agent kinds every
/// test load knows.
pub(crate) fn agents() -> &'static [AgentDecl] {
    static AGENTS: LazyLock<Vec<AgentDecl>> = LazyLock::new(|| {
        [
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../claude/afkd-plugin.toml"
            )),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../codex/afkd-plugin.toml"
            )),
        ]
        .into_iter()
        .map(|text| manifest::read_agent(text).expect("a crate's agent manifest reads"))
        .collect()
    });
    &AGENTS
}

/// Reads a checked program's settings body by key.
pub(crate) trait SettingsGet {
    /// The value of the setting `key`, if it was written.
    fn get(&self, key: &str) -> Option<&afkd_lang::ir::SettingValue>;
}

impl SettingsGet for afkd_lang::ir::Settings {
    fn get(&self, key: &str) -> Option<&afkd_lang::ir::SettingValue> {
        self.entries
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| &setting.value)
    }
}

/// Where `afk lint` finds a needless `return` (§16.4) in `src`, loaded as the entry file of
/// a tree held in memory: each span covers the word.
pub(crate) fn needless_returns(src: &str) -> Vec<Span> {
    let files = BTreeMap::from([("daemon.afk".to_owned(), src.to_owned())]);
    let opts = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: agents(),
        tests: afkd_lang::Tests::Check,
    };
    let program = load_from(Tree::Memory(&files), Path::new("daemon.afk"), &opts);
    needless_return_findings(&program)
        .iter()
        .map(|found| found.diagnostic.span)
        .collect()
}

/// The path fixtures render their diagnostics against.
pub(crate) const PATH: &str = "kanban/kanban.afk";

/// A service whose list settings are bracketed: the first of two spellings of one service.
pub(crate) const BRACKETED_LISTS: &str = r#"import "afkd"; import "svc:fswatch"

rebuild_docs :: service(fswatch) {
  paths    [ "docs", "README.md" ]
  events   [ Create, Modify ]
  match    [ "**/*.md" ]
  ignore   [ "**/node_modules/**", "*.tmp" ]
  debounce 500ms
  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;

/// Its second: the same settings bare, one of them wrapped over two lines.
pub(crate) const BARE_LISTS: &str = r#"import "afkd"; import "svc:fswatch"

rebuild_docs :: service(fswatch) {
  paths    "docs", "README.md"
  events   Create, Modify
  match    "**/*.md"
  ignore   "**/node_modules/**",
           "*.tmp"
  debounce 500ms
  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;

/// What `afk fmt` writes for both: every list bare, and `ignore` joined, as it fits.
pub(crate) const FORMATTED_LISTS: &str = r#"import "afkd"
import "svc:fswatch"

rebuild_docs :: service(fswatch) {
  paths    "docs", "README.md"
  events   Create, Modify
  match    "**/*.md"
  ignore   "**/node_modules/**", "*.tmp"
  debounce 500ms

  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;

/// Every diagnostic `lex` raises for `src`, in the §18.1 text form, back to back.
pub(crate) fn diagnostics(src: &str) -> String {
    let file = SourceFile::new(PATH, src);
    lex(src)
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect()
}

/// Every diagnostic `parse` raises for `src`, lexical ones included, in the §18.1
/// text form, back to back.
pub(crate) fn parse_diagnostics(src: &str) -> String {
    let file = SourceFile::new(PATH, src);
    parse(src, agents())
        .diagnostics
        .iter()
        .map(|d| d.render(&file))
        .collect()
}

/// The syntax tree `parse` builds for `src`, one node per line, children indented.
/// Expressions print on one line, every operator fully parenthesised, so a golden
/// shows precedence at a glance: `(a || (b && (c == d)))`.
pub(crate) fn tree(src: &str) -> String {
    let mut out = String::new();
    dump_file(&parse(src, agents()).file, &mut out);
    out
}

/// The settings `parse_settings` reads from `src`, dumped as [`tree`] dumps a body.
pub(crate) fn settings_tree(src: &str) -> String {
    let mut out = String::new();
    dump_settings(&parse_settings(src, agents()).body, 0, &mut out);
    out
}

/// One line per token, `line:col Kind lexeme`, where the lexeme is the token's span
/// cut out of `src`. A string's segments follow it, indented, and a `#{…}`'s tokens
/// are indented under it the same way.
pub(crate) fn dump(src: &str) -> String {
    let file = SourceFile::new(PATH, src);
    let lexed = lex(src);
    let mut out = String::new();
    for token in &lexed.tokens {
        dump_token(&file, token, 0, &mut out);
    }
    out
}

/// The tokens of `src` without their spans, `Newline` and `Eof` included.
pub(crate) fn kinds(src: &str) -> Vec<TokenKind> {
    lex(src).tokens.into_iter().map(|t| t.kind).collect()
}

/// The text of a string-like token whose segments are all text.
pub(crate) fn text(kind: &TokenKind) -> String {
    let (TokenKind::Str(segments) | TokenKind::Fenced(segments) | TokenKind::Shell(segments)) =
        kind
    else {
        panic!("not a string-like token: {kind:?}");
    };
    segments
        .iter()
        .map(|segment| match segment {
            Segment::Text(text) => text.as_str(),
            Segment::Interp(interp) => panic!("unexpected interpolation {interp:?}"),
        })
        .collect()
}

fn dump_token(file: &SourceFile, token: &Token, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth);
    let at = file.position(token.span.start);
    let lexeme = &file.text()[token.span.start..token.span.end];
    let (name, segments) = match &token.kind {
        TokenKind::Str(segments) => ("Str".to_owned(), Some(segments)),
        TokenKind::Fenced(segments) => ("Fenced".to_owned(), Some(segments)),
        TokenKind::Shell(segments) => ("Shell".to_owned(), Some(segments)),
        TokenKind::Ident(name) => (format!("Ident({name})"), None),
        TokenKind::Kw(kw) => (format!("Kw({})", kw.as_str()), None),
        TokenKind::Int(value) => (format!("Int({value})"), None),
        TokenKind::Float(value) => (format!("Float({value})"), None),
        TokenKind::Duration { value, unit } => {
            (format!("Duration({value}{})", unit.as_str()), None)
        }
        other => (format!("{other:?}"), None),
    };
    let _ = writeln!(out, "{pad}{}:{} {name} {lexeme:?}", at.line, at.col);
    for segment in segments.into_iter().flatten() {
        match segment {
            Segment::Text(text) => {
                let _ = writeln!(out, "{pad}  text {text:?}");
            }
            Segment::Interp(interp) => {
                let span = &file.text()[interp.span.start..interp.span.end];
                let _ = writeln!(out, "{pad}  interp {span:?}");
                for token in &interp.tokens {
                    dump_token(file, token, depth + 2, out);
                }
            }
        }
    }
}

fn line(out: &mut String, depth: usize, text: &str) {
    out.push_str(&"  ".repeat(depth));
    out.push_str(text);
    out.push('\n');
}

/// A declaration's, a field's or a member's description as the dump writes it after the node,
/// nothing for none.
fn described(description: Option<&str>) -> String {
    description.map_or_else(String::new, |text| format!(" /// {text:?}"))
}

fn dump_file(file: &File, out: &mut String) {
    for import in &file.imports {
        let alias = import
            .alias
            .as_ref()
            .map_or_default(|a| format!(" as {}", a.name));
        line(
            out,
            0,
            &format!("import {:?} {:?}{alias}", import.path, import.kind),
        );
    }
    for item in &file.items {
        dump_item(item, 0, out);
    }
}

fn dump_item(item: &Item, depth: usize, out: &mut String) {
    match item {
        Item::Decl(decl) => dump_decl(decl, depth, out),
        Item::Daemon(daemon) => {
            line(out, depth, "daemon");
            dump_settings(&daemon.body, depth + 1, out);
        }
        Item::Test(test) => {
            line(out, depth, &format!("test {:?}", test.name));
            dump_stmts(&test.body, depth + 1, out);
        }
    }
}

fn dump_decl(decl: &Decl, depth: usize, out: &mut String) {
    let name = &decl.name.name;
    let doc = described(decl.description.as_deref());
    match &decl.value {
        DeclValue::Const(value) => line(out, depth, &format!("{name} :: {}{doc}", expr(value))),
        DeclValue::Def(def) if def.call.is_some() => {
            let call = def.call.as_deref().expect("matched above");
            line(out, depth, &format!("{name} :: {}{doc}", expr(call)));
        }
        DeclValue::Def(def) => {
            let arg = def
                .arg
                .as_ref()
                .map_or_default(|q| format!("({})", qname(q)));
            let kind = def.kind.as_str();
            line(out, depth, &format!("{name} :: {kind}{arg}{doc}"));
            if let Some(body) = &def.body {
                dump_settings(body, depth + 1, out);
            }
        }
        DeclValue::Proc(proc) => {
            let params: Vec<String> = proc.params.iter().map(param).collect();
            let rets: Vec<String> = proc.rets.iter().map(ty).collect();
            let ret = match rets.as_slice() {
                [] => String::new(),
                _ => format!(" -> {}", rets.join(", ")),
            };
            let types: Vec<&str> = decl.type_params().iter().map(|p| p.name.as_str()).collect();
            let types = if types.is_empty() {
                String::new()
            } else {
                format!("[{}]", types.join(", "))
            };
            line(
                out,
                depth,
                &format!("{name}{types} :: proc({}){ret}{doc}", params.join(", ")),
            );
            dump_stmts(&proc.body, depth + 1, out);
        }
        DeclValue::Struct(decl) => {
            let fields: Vec<String> = decl
                .fields
                .iter()
                .map(|field| {
                    let t = field.ty.as_ref().map_or_else(|| "<none>".into(), ty);
                    let doc = described(field.description.as_deref());
                    match &field.default {
                        Some(default) => {
                            format!("{}: {t} = {}{doc}", field.name.name, expr(default))
                        }
                        None => format!("{}: {t}{doc}", field.name.name),
                    }
                })
                .collect();
            line(
                out,
                depth,
                &format!("{name} :: struct {{ {} }}{doc}", fields.join(", ")),
            );
        }
        DeclValue::Enum(decl) => {
            let members: Vec<String> = decl
                .members
                .iter()
                .map(|member| {
                    let values: Vec<String> = member.values.iter().map(|v| ty(&v.ty)).collect();
                    let values = if values.is_empty() {
                        String::new()
                    } else {
                        format!("({})", values.join(", "))
                    };
                    let doc = described(member.description.as_deref());
                    format!("{}{values}{doc}", member.name.name)
                })
                .collect();
            line(
                out,
                depth,
                &format!("{name} :: enum {{ {} }}{doc}", members.join(", ")),
            );
        }
        DeclValue::StructBody(decl) => {
            line(
                out,
                depth,
                &format!("{name} :: {}{doc}", qname(&decl.header)),
            );
            dump_settings(&decl.body, depth + 1, out);
        }
        DeclValue::Alias(decl) => {
            line(out, depth, &format!("{name} :: type {}{doc}", ty(&decl.ty)));
        }
    }
}

fn dump_settings(body: &Body, depth: usize, out: &mut String) {
    for setting in &body.settings {
        dump_setting(setting, depth, out);
    }
}

fn dump_setting(setting: &Setting, depth: usize, out: &mut String) {
    let key = &setting.key.name;
    match &setting.value {
        SettingValue::Expr(value) => line(out, depth, &format!("{key} {}", expr(value))),
        SettingValue::Jitter { lo, hi, .. } => {
            line(out, depth, &format!("{key} {}~{}", expr(lo), expr(hi)));
        }
        SettingValue::Block(block) => {
            line(out, depth, &format!("{key} {{code}}"));
            dump_stmts(block, depth + 1, out);
        }
        SettingValue::Slot(slot) => {
            let params: Vec<String> = slot.params.iter().map(slot_param).collect();
            line(out, depth, &format!("{key}({})", params.join(", ")));
            dump_stmts(&slot.body, depth + 1, out);
        }
        SettingValue::Body(body) => {
            line(out, depth, &format!("{key} {{body}}"));
            dump_settings(body, depth + 1, out);
        }
    }
}

fn dump_stmts(block: &Block, depth: usize, out: &mut String) {
    for stmt in &block.stmts {
        dump_stmt(stmt, depth, out);
    }
}

fn dump_stmt(stmt: &Stmt, depth: usize, out: &mut String) {
    match &stmt.kind {
        StmtKind::Let {
            mutable,
            name,
            ty: None,
            value,
        } => {
            let mutable = mut_word(*mutable);
            line(
                out,
                depth,
                &format!("{mutable}{} := {}", name.name, expr(value)),
            );
        }
        StmtKind::Let {
            mutable,
            name,
            ty: Some(written),
            value,
        } => {
            let mutable = mut_word(*mutable);
            let shown = format!("{mutable}{}: {} = {}", name.name, ty(written), expr(value));
            line(out, depth, &shown);
        }
        StmtKind::LetMany { names, value } => {
            let names: Vec<String> = names
                .iter()
                .map(|n| format!("{}{}", mut_word(n.mutable), n.name.name))
                .collect();
            line(
                out,
                depth,
                &format!("{} := {}", names.join(", "), expr(value)),
            );
        }
        StmtKind::Assign { target, op, value } => line(
            out,
            depth,
            &format!("{} {op} {}", expr(target), expr(value)),
        ),
        StmtKind::AssignMany { targets, value } => {
            let targets: Vec<String> = targets.iter().map(expr).collect();
            line(
                out,
                depth,
                &format!("{} = {}", targets.join(", "), expr(value)),
            );
        }
        StmtKind::If(stmt) => dump_if(stmt, "if", depth, out),
        StmtKind::Match(stmt) => dump_match(stmt, depth, out),
        StmtKind::For(stmt) => dump_for(stmt, "", depth, out),
        StmtKind::Parallel { max, body } => dump_parallel(max.as_ref(), body, depth, out),
        StmtKind::With { scope, body } => {
            line(out, depth, &format!("with {}", expr(scope)));
            dump_stmts(body, depth + 1, out);
        }
        StmtKind::Jailed { jail, body } => {
            line(out, depth, &format!("jailed {}", expr(jail)));
            dump_stmts(body, depth + 1, out);
        }
        StmtKind::Return(values) if values.is_empty() => line(out, depth, "return"),
        StmtKind::Return(values) => {
            let values: Vec<String> = values.iter().map(expr).collect();
            line(out, depth, &format!("return {}", values.join(", ")));
        }
        StmtKind::Break => line(out, depth, "break"),
        StmtKind::Continue => line(out, depth, "continue"),
        StmtKind::Block(block) => {
            line(out, depth, "{block}");
            dump_stmts(block, depth + 1, out);
        }
        StmtKind::Expr(value) => line(out, depth, &expr(value)),
        StmtKind::Shell(command) => line(out, depth, &shell(command)),
        StmtKind::Decl(decl) => dump_decl(decl, depth, out),
    }
}

/// A `parallel`, a statement or a value.
fn dump_parallel(max: Option<&Expr>, body: &ParallelBody, depth: usize, out: &mut String) {
    let max = max.map_or_default(|m| format!("(max={})", expr(m)));
    match body {
        ParallelBody::Block(block) => {
            line(out, depth, &format!("parallel{max}"));
            dump_stmts(block, depth + 1, out);
        }
        ParallelBody::For(stmt) => dump_for(stmt, &format!("parallel{max} "), depth, out),
    }
}

fn dump_if(stmt: &IfStmt, word: &str, depth: usize, out: &mut String) {
    let head = stmt
        .pattern
        .as_ref()
        .map_or_else(String::new, |head| format!("{} := ", pattern(head)));
    line(out, depth, &format!("{word} {head}{}", expr(&stmt.cond)));
    dump_stmts(&stmt.then, depth + 1, out);
    match &stmt.else_ {
        Some(Else::If(next)) => dump_if(next, "else if", depth, out),
        Some(Else::Block(block)) => {
            line(out, depth, "else");
            dump_stmts(block, depth + 1, out);
        }
        None => {}
    }
}

fn dump_match(stmt: &MatchStmt, depth: usize, out: &mut String) {
    line(out, depth, &format!("match {}", expr(&stmt.value)));
    for arm in &stmt.arms {
        let guard = arm
            .guard
            .as_ref()
            .map_or_else(String::new, |guard| format!(" if {}", expr(guard)));
        line(
            out,
            depth + 1,
            &format!("{}{guard} =>", pattern(&arm.pattern)),
        );
        dump_stmt(&arm.body, depth + 2, out);
    }
}

fn pattern(pattern: &Pattern) -> String {
    let bound = |kind: &PlaceKind| match kind {
        PlaceKind::Bind(name) => name.name.clone(),
        PlaceKind::Skip => "_".to_owned(),
        PlaceKind::Literal(value) => expr(value),
    };
    match &pattern.kind {
        PatternKind::Member { name, places: None } => name.name.clone(),
        PatternKind::Member {
            name,
            places: Some(places),
        } => {
            let places: Vec<String> = places
                .iter()
                .map(|p| format!("{}{}", mut_word(p.mutable), bound(&p.kind)))
                .collect();
            format!("{}({})", name.name, places.join(", "))
        }
        PatternKind::Any => "_".to_owned(),
        PatternKind::Bind(place) => format!("{}{}", mut_word(place.mutable), bound(&place.kind)),
        PatternKind::Error => "<error>".to_owned(),
    }
}

fn dump_for(stmt: &ForStmt, prefix: &str, depth: usize, out: &mut String) {
    line(out, depth, &format!("{prefix}{}", head(&stmt.head)));
    dump_stmts(&stmt.body, depth + 1, out);
}

fn head(head: &ForHead) -> String {
    let binds: Vec<&str> = head.binds.iter().map(|b| b.name.as_str()).collect();
    let iter = match &head.iter {
        ForIter::Expr(value) => expr(value),
        ForIter::Range { lo, hi } => format!("{}..<{}", expr(lo), expr(hi)),
    };
    format!("for {} in {iter}", binds.join(", "))
}

/// The `mut ` before a name written with one.
fn mut_word(mutable: Option<Span>) -> &'static str {
    if mutable.is_some() {
        "mut "
    } else {
        ""
    }
}

fn param(param: &Param) -> String {
    let mut out = mut_word(param.mutable).to_owned();
    if param.named_only.is_some() {
        out.push('~');
    }
    out.push_str(&param.name.name);
    match (&param.ty, &param.default) {
        (Some(t), Some(d)) => {
            let _ = write!(out, ": {} = {}", ty(t), expr(d));
        }
        (Some(t), None) => {
            let _ = write!(out, ": {}", ty(t));
        }
        (None, Some(d)) => {
            let _ = write!(out, " := {}", expr(d));
        }
        (None, None) => {}
    }
    out
}

fn slot_param(param: &SlotParam) -> String {
    match &param.ty {
        Some(t) => format!("{}: {}", param.name.name, ty(t)),
        None => param.name.name.clone(),
    }
}

fn type_param(param: &TypeParam) -> String {
    let mutable = mut_word(param.mutable);
    let tilde = if param.named_only.is_some() { "~" } else { "" };
    let mark = if param.default.is_some() { " = _" } else { "" };
    let typed = match &param.ty {
        Some(t) => format!("{}: {}", param.name.name, ty(t)),
        None => param.name.name.clone(),
    };
    format!("{mutable}{tilde}{typed}{mark}")
}

fn ty(ty: &Type) -> String {
    match &ty.kind {
        TypeKind::Int => "int".into(),
        TypeKind::Float => "float".into(),
        TypeKind::Bool => "bool".into(),
        TypeKind::String => "str".into(),
        TypeKind::Duration => "duration".into(),
        TypeKind::List(item) => format!("list[{}]", self::ty(item)),
        TypeKind::Map(key, value) => format!("map[{}, {}]", self::ty(key), self::ty(value)),
        TypeKind::Result(value, error) => {
            format!("result[{}, {}]", self::ty(value), self::ty(error))
        }
        // As `afk fmt` prints it: `?` binds to the nearest type.
        TypeKind::Optional(item) => match &item.kind {
            TypeKind::Proc(slot) if !slot.rets.is_empty() => format!("({})?", self::ty(item)),
            _ => format!("{}?", self::ty(item)),
        },
        TypeKind::Named(name) => qname(name),
        TypeKind::Applied { name, args } => {
            let args: Vec<String> = args.iter().map(self::ty).collect();
            format!("{}[{}]", qname(name), args.join(", "))
        }
        TypeKind::Proc(slot) => {
            let params: Vec<String> = slot.params.iter().map(type_param).collect();
            let rets: Vec<String> = slot.rets.iter().map(self::ty).collect();
            let ret = match rets.as_slice() {
                [] => String::new(),
                _ => format!(" -> {}", rets.join(", ")),
            };
            format!("proc({}){ret}", params.join(", "))
        }
        TypeKind::Never => "!".into(),
        TypeKind::Nil => "nil".into(),
        TypeKind::Discard => "_".into(),
        TypeKind::Error => "<error>".into(),
    }
}

fn qname(name: &QName) -> String {
    let segments: Vec<&str> = name.segments.iter().map(|s| s.name.as_str()).collect();
    segments.join(".")
}

fn expr(e: &Expr) -> String {
    match &e.kind {
        ExprKind::Int(value) => value.to_string(),
        ExprKind::Float(value) => value.to_string(),
        ExprKind::Duration { value, unit } => format!("{value}{}", unit.as_str()),
        ExprKind::Str(lit) => string(lit),
        ExprKind::Shell(command) => shell(command),
        ExprKind::Bool(value) => value.to_string(),
        ExprKind::Nil => "nil".into(),
        ExprKind::SelfRef => "self".into(),
        ExprKind::Name(name) => name.clone(),
        ExprKind::List(items) => {
            let items: Vec<String> = items.iter().map(expr).collect();
            format!("[{}]", items.join(", "))
        }
        ExprKind::Map(entries) => {
            let entries: Vec<String> = entries
                .iter()
                .map(|entry| {
                    let key = if entry.key.quoted {
                        format!("{:?}", entry.key.name)
                    } else {
                        entry.key.name.clone()
                    };
                    format!("{key}: {}", expr(&entry.value))
                })
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        ExprKind::StructLit {
            name,
            types,
            fields,
        } => {
            let fields: Vec<String> = fields
                .iter()
                .map(|field| {
                    if field.short {
                        field.name.name.clone()
                    } else {
                        format!("{}: {}", field.name.name, expr(&field.value))
                    }
                })
                .collect();
            let types: Vec<String> = types.iter().map(ty).collect();
            let head = if types.is_empty() {
                qname(name)
            } else {
                format!("{}[{}]", qname(name), types.join(", "))
            };
            format!("{head}{{{}}}", fields.join(", "))
        }
        ExprKind::Paren(inner) => format!("({})", expr(inner)),
        ExprKind::Ask(call) => format!("(ask {})", expr(call)),
        ExprKind::Unary { op, operand } => format!("({}{})", op.as_str(), expr(operand)),
        ExprKind::Binary { op, lhs, rhs, .. } => {
            format!("({} {} {})", expr(lhs), op.as_str(), expr(rhs))
        }
        ExprKind::Field { base, member } => match member {
            Member::Name(name) => format!("{}.{}", expr(base), name.name),
            Member::Copy { index, .. } => format!("{}.{index}", expr(base)),
        },
        ExprKind::Index { base, index } => format!("{}[{}]", expr(base), expr(index)),
        ExprKind::Call { callee, args } => {
            let args: Vec<String> = args.iter().map(arg).collect();
            format!("{}({})", expr(callee), args.join(", "))
        }
        ExprKind::Type(t) => format!("<type {}>", ty(t)),
        ExprKind::Types(types) => {
            let types: Vec<String> = types.iter().map(ty).collect();
            format!("<types {}>", types.join(", "))
        }
        ExprKind::If(stmt) => inline(|out| dump_if(stmt, "if", 0, out)),
        ExprKind::Match(stmt) => inline(|out| dump_match(stmt, 0, out)),
        ExprKind::With(with) => inline(|out| {
            line(out, 0, &format!("with {}", expr(&with.scope)));
            dump_stmts(&with.body, 1, out);
        }),
        ExprKind::Jailed(jailed) => inline(|out| {
            line(out, 0, &format!("jailed {}", expr(&jailed.jail)));
            dump_stmts(&jailed.body, 1, out);
        }),
        ExprKind::Parallel(parallel) => {
            inline(|out| dump_parallel(parallel.max.as_ref(), &parallel.body, 0, out))
        }
        ExprKind::Proc(proc) => {
            let params: Vec<String> = proc.params.iter().map(param).collect();
            let rets: Vec<String> = proc.rets.iter().map(ty).collect();
            let ret = match rets.as_slice() {
                [] => String::new(),
                _ => format!(" -> {}", rets.join(", ")),
            };
            inline(|out| {
                line(out, 0, &format!("proc({}){ret}", params.join(", ")));
                dump_stmts(&proc.body, 1, out);
            })
        }
        ExprKind::Error => "<error>".into(),
    }
}

/// A statement dump on one line, an `if`, `match` or `with` value's: each line's text
/// in braces after the one before it, deeper or not.
fn inline(dump: impl FnOnce(&mut String)) -> String {
    let mut out = String::new();
    dump(&mut out);
    let lines: Vec<&str> = out.lines().map(str::trim_start).collect();
    format!("<{}>", lines.join("; "))
}

fn arg(arg: &Arg) -> String {
    let value = format!("{}{}", mut_word(arg.mutable), expr(&arg.value));
    match &arg.name {
        Some(name) => format!("{}={value}", name.name),
        None => value,
    }
}

/// A `$` line on one line, as [`string`] writes it.
fn shell(line: &ShellLine) -> String {
    string(&line.command)
}

/// A string-like literal on one line: `"…"`, `` `…` `` or `$ …`, its text escaped the
/// way `{:?}` escapes it and each interpolation printed as `#{expr}`.
fn string(lit: &StrLit) -> String {
    let (open, close) = match lit.kind {
        StrKind::Quoted => ("\"", "\""),
        StrKind::Fenced => ("`", "`"),
        StrKind::Shell => ("$ ", ""),
    };
    let mut out = open.to_owned();
    for part in &lit.parts {
        match part {
            StrPart::Text(text) => {
                let quoted = format!("{text:?}");
                out.push_str(&quoted[1..quoted.len() - 1]);
            }
            StrPart::Interp(value) => {
                let _ = write!(out, "#{{{}}}", expr(value));
            }
        }
    }
    out.push_str(close);
    out
}

/// Every `.afk` package file under `dir`: not under `plugins/`, where plugin config files
/// live, `conformance/`, whose cases are the language's inputs and fail or are laid out as
/// written on purpose, build output, dependencies or a hidden directory.
pub(crate) fn afk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    const SKIPPED: [&str; 5] = ["target", "node_modules", "dist", "plugins", "conformance"];
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read dir")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path
            .file_name()
            .expect("an entry has a name")
            .to_string_lossy();
        if path.is_dir() {
            if !(name.starts_with('.') || SKIPPED.contains(&&*name)) {
                afk_files(&path, out);
            }
        } else if name.ends_with(".afk") {
            out.push(path);
        }
    }
}

/// Which trivia of its owner a [`Held`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// A node's own.
    Node,
    /// The `end` of a file, body, block or struct: its closing `}`.
    End,
}

/// One [`Trivia`] of a tree, with the span of the node, or the braces, that holds it.
pub(crate) struct Holder<'a> {
    pub(crate) owner: Span,
    pub(crate) held: Held,
    pub(crate) trivia: &'a Trivia,
}

/// Where a comment sits on its holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Place {
    Leading,
    Trailing,
    End,
}

impl Place {
    fn as_str(self) -> &'static str {
        match self {
            Self::Leading => "leading",
            Self::Trailing => "trailing",
            Self::End => "end",
        }
    }
}

/// One comment of a tree and where it is attached.
pub(crate) struct Attached<'a> {
    pub(crate) owner: Span,
    pub(crate) place: Place,
    pub(crate) comment: &'a Comment,
}

/// Every [`Trivia`] of a `package` file's tree, whether or not it holds anything, found
/// by a walk of every node that carries one; independent of the parser's own pass.
pub(crate) fn holders(file: &File) -> Vec<Holder<'_>> {
    let mut out = Vec::new();
    for import in &file.imports {
        hold(&mut out, import.span, Held::Node, &import.trivia);
    }
    for item in &file.items {
        hold_item(item, &mut out);
    }
    hold(&mut out, file.span, Held::End, &file.end);
    out
}

/// Every [`Trivia`] of a settings file's body, its `end` the end of the file.
pub(crate) fn settings_holders(body: &Body) -> Vec<Holder<'_>> {
    let mut out = Vec::new();
    hold_body(body, &mut out);
    out
}

/// Every comment the holders hold, in source order.
pub(crate) fn comments<'a>(holders: &[Holder<'a>]) -> Vec<Attached<'a>> {
    let mut out = Vec::new();
    for holder in holders {
        let (lead, trail) = match holder.held {
            Held::Node => (Place::Leading, Place::Trailing),
            Held::End => (Place::End, Place::End),
        };
        let leading = holder.trivia.leading().iter().map(|c| (lead, c));
        let trailing = holder.trivia.trailing().iter().map(|c| (trail, c));
        for (place, comment) in leading.chain(trailing) {
            out.push(Attached {
                owner: holder.owner,
                place,
                comment,
            });
        }
    }
    out.sort_by_key(|a| a.comment.span.start);
    out
}

/// Where the comments and blank lines of `package` file `src` are kept, in source
/// order: one line per comment, `{place} {owner} <- {comment} blank={n}`, and one per
/// holder with blank lines before it, `blank={n} {owner}`. A node shows as the first line
/// of its text, an `end` as `{…}` around the line its braces open on, and the file's
/// own `end` as `<file>`.
pub(crate) fn attachments(src: &str) -> String {
    let parsed = parse(src, agents());
    render_attachments(src, &holders(&parsed.file))
}

/// [`attachments`] for a settings file.
pub(crate) fn settings_attachments(src: &str) -> String {
    let parsed = parse_settings(src, agents());
    render_attachments(src, &settings_holders(&parsed.body))
}

fn render_attachments(src: &str, holders: &[Holder<'_>]) -> String {
    // A node by the first line of its text; an `end` by the line its braces open on,
    // or `<file>` for the file's own.
    let owner = |span: Span, held: Held| match held {
        Held::Node => {
            let text = &src[span.start..span.end];
            format!("{:?}", text.lines().next().unwrap_or(""))
        }
        Held::End if span == Span::new(0, src.len()) => "<file>".to_owned(),
        Held::End => {
            let start = src[..span.start].rfind('\n').map_or(0, |i| i + 1);
            let line = src[start..].lines().next().unwrap_or("");
            format!("{{{:?}}}", line.trim())
        }
    };
    let mut lines = Vec::new();
    for attached in comments(holders) {
        let held = match attached.place {
            Place::End => Held::End,
            Place::Leading | Place::Trailing => Held::Node,
        };
        let line = format!(
            "{} {} <- {:?} blank={}",
            attached.place.as_str(),
            owner(attached.owner, held),
            attached.comment.text,
            attached.comment.blank_lines,
        );
        lines.push((attached.comment.span.start, line));
    }
    for holder in holders {
        let blank = holder.trivia.blank_lines();
        if blank == 0 {
            continue;
        }
        let at = match holder.held {
            Held::Node => holder.owner.start,
            Held::End => holder.owner.end,
        };
        lines.push((
            at,
            format!("blank={blank} {}", owner(holder.owner, holder.held)),
        ));
    }
    lines.sort_by_key(|(at, _)| *at);
    lines.into_iter().map(|(_, line)| line + "\n").collect()
}

fn hold<'a>(out: &mut Vec<Holder<'a>>, owner: Span, held: Held, trivia: &'a Trivia) {
    out.push(Holder {
        owner,
        held,
        trivia,
    });
}

fn hold_item<'a>(item: &'a Item, out: &mut Vec<Holder<'a>>) {
    match item {
        Item::Decl(decl) => {
            hold(out, decl.span, Held::Node, &decl.trivia);
            hold_decl(decl, out);
        }
        Item::Daemon(daemon) => {
            hold(out, daemon.span, Held::Node, &daemon.trivia);
            hold_body(&daemon.body, out);
        }
        Item::Test(test) => {
            hold(out, test.span, Held::Node, &test.trivia);
            hold_block(&test.body, out);
        }
    }
}

/// A declaration's parts; a local one's statement holds its trivia.
fn hold_decl<'a>(decl: &'a Decl, out: &mut Vec<Holder<'a>>) {
    match &decl.value {
        DeclValue::Const(value) => hold_expr(value, out),
        DeclValue::Def(def) => {
            if let Some(call) = &def.call {
                hold_expr(call, out);
            }
            if let Some(body) = &def.body {
                hold_body(body, out);
            }
        }
        DeclValue::Proc(proc) => {
            for param in &proc.params {
                hold(out, param.span, Held::Node, &param.trivia);
                if let Some(default) = &param.default {
                    hold_expr(default, out);
                }
            }
            hold_block(&proc.body, out);
        }
        DeclValue::Struct(decl) => {
            for field in &decl.fields {
                hold(out, field.span, Held::Node, &field.trivia);
                if let Some(default) = &field.default {
                    hold_expr(default, out);
                }
            }
            hold(out, decl.span, Held::End, &decl.end);
        }
        DeclValue::Enum(decl) => {
            for member in &decl.members {
                hold(out, member.span, Held::Node, &member.trivia);
            }
            hold(out, decl.span, Held::End, &decl.end);
        }
        DeclValue::StructBody(decl) => hold_body(&decl.body, out),
        DeclValue::Alias(_) => {}
    }
}

fn hold_body<'a>(body: &'a Body, out: &mut Vec<Holder<'a>>) {
    for setting in &body.settings {
        hold(out, setting.span, Held::Node, &setting.trivia);
        match &setting.value {
            SettingValue::Expr(value) => hold_expr(value, out),
            SettingValue::Jitter { lo, hi, .. } => {
                hold_expr(lo, out);
                hold_expr(hi, out);
            }
            SettingValue::Block(block) => hold_block(block, out),
            SettingValue::Slot(slot) => {
                for param in &slot.params {
                    hold(out, param.span, Held::Node, &param.trivia);
                }
                hold_block(&slot.body, out);
            }
            SettingValue::Body(body) => hold_body(body, out),
        }
    }
    hold(out, body.span, Held::End, &body.end);
}

fn hold_block<'a>(block: &'a Block, out: &mut Vec<Holder<'a>>) {
    for stmt in &block.stmts {
        hold_stmt(stmt, out);
    }
    hold(out, block.span, Held::End, &block.end);
}

fn hold_stmt<'a>(stmt: &'a Stmt, out: &mut Vec<Holder<'a>>) {
    hold(out, stmt.span, Held::Node, &stmt.trivia);
    match &stmt.kind {
        StmtKind::Let { value, .. } | StmtKind::LetMany { value, .. } | StmtKind::Expr(value) => {
            hold_expr(value, out);
        }
        StmtKind::Return(values) => {
            for value in values {
                hold_expr(value, out);
            }
        }
        StmtKind::Assign { target, value, .. } => {
            hold_expr(target, out);
            hold_expr(value, out);
        }
        StmtKind::AssignMany { targets, value } => {
            for target in targets {
                hold_expr(target, out);
            }
            hold_expr(value, out);
        }
        StmtKind::If(stmt) => hold_if(stmt, out),
        StmtKind::Match(stmt) => hold_match(stmt, out),
        StmtKind::For(stmt) => hold_for(stmt, out),
        StmtKind::Parallel { max, body } => hold_parallel(max.as_ref(), body, out),
        StmtKind::With { scope, body } => {
            hold_expr(scope, out);
            hold_block(body, out);
        }
        StmtKind::Jailed { jail, body } => {
            hold_expr(jail, out);
            hold_block(body, out);
        }
        StmtKind::Block(block) => hold_block(block, out),
        StmtKind::Decl(decl) => hold_decl(decl, out),
        StmtKind::Break | StmtKind::Continue | StmtKind::Shell(_) => {}
    }
}

fn hold_parallel<'a>(max: Option<&'a Expr>, body: &'a ParallelBody, out: &mut Vec<Holder<'a>>) {
    if let Some(max) = max {
        hold_expr(max, out);
    }
    match body {
        ParallelBody::Block(block) => hold_block(block, out),
        ParallelBody::For(stmt) => hold_for(stmt, out),
    }
}

fn hold_if<'a>(stmt: &'a IfStmt, out: &mut Vec<Holder<'a>>) {
    hold_expr(&stmt.cond, out);
    hold_block(&stmt.then, out);
    match &stmt.else_ {
        Some(Else::If(next)) => hold_if(next, out),
        Some(Else::Block(block)) => hold_block(block, out),
        None => {}
    }
}

fn hold_match<'a>(stmt: &'a MatchStmt, out: &mut Vec<Holder<'a>>) {
    hold_expr(&stmt.value, out);
    for arm in &stmt.arms {
        hold(out, arm.span, Held::Node, &arm.trivia);
        if let Some(guard) = &arm.guard {
            hold_expr(guard, out);
        }
        hold_stmt(&arm.body, out);
    }
    hold(out, stmt.span, Held::End, &stmt.end);
}

fn hold_for<'a>(stmt: &'a ForStmt, out: &mut Vec<Holder<'a>>) {
    hold_head(&stmt.head, out);
    hold_block(&stmt.body, out);
}

fn hold_head<'a>(head: &'a ForHead, out: &mut Vec<Holder<'a>>) {
    match &head.iter {
        ForIter::Expr(value) => hold_expr(value, out),
        ForIter::Range { lo, hi } => {
            hold_expr(lo, out);
            hold_expr(hi, out);
        }
    }
}

fn hold_expr<'a>(expr: &'a Expr, out: &mut Vec<Holder<'a>>) {
    hold(out, expr.span, Held::Node, &expr.trivia);
    match &expr.kind {
        ExprKind::List(items) => items.iter().for_each(|item| hold_expr(item, out)),
        ExprKind::Map(entries) => {
            for entry in entries {
                hold(out, entry.span, Held::Node, &entry.trivia);
                hold_expr(&entry.value, out);
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for field in fields {
                hold(out, field.span, Held::Node, &field.trivia);
                hold_expr(&field.value, out);
            }
        }
        ExprKind::Paren(inner) | ExprKind::Ask(inner) | ExprKind::Unary { operand: inner, .. } => {
            hold_expr(inner, out);
        }
        ExprKind::Binary { lhs, rhs, .. }
        | ExprKind::Index {
            base: lhs,
            index: rhs,
        } => {
            hold_expr(lhs, out);
            hold_expr(rhs, out);
        }
        ExprKind::Field { base, .. } => hold_expr(base, out),
        ExprKind::Call { callee, args } => {
            hold_expr(callee, out);
            for arg in args {
                hold(out, arg.span, Held::Node, &arg.trivia);
                hold_expr(&arg.value, out);
            }
        }
        ExprKind::If(stmt) => hold_if(stmt, out),
        ExprKind::Match(stmt) => hold_match(stmt, out),
        ExprKind::With(with) => {
            hold_expr(&with.scope, out);
            hold_block(&with.body, out);
        }
        ExprKind::Jailed(jailed) => {
            hold_expr(&jailed.jail, out);
            hold_block(&jailed.body, out);
        }
        ExprKind::Parallel(parallel) => {
            hold_parallel(parallel.max.as_ref(), &parallel.body, out);
        }
        ExprKind::Proc(proc) => {
            for param in &proc.params {
                hold(out, param.span, Held::Node, &param.trivia);
            }
            hold_block(&proc.body, out);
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

/// A conformance case's source without its header, the leading run of `// ` lines that
/// say what the case expects: the text an API test loads where it shares a case's
/// source, so its lines are the ones the case's author wrote.
pub(crate) fn case_source(case: &str) -> &str {
    let mut rest = case;
    while rest.starts_with("// ") {
        rest = rest.split_once('\n').map_or("", |(_, next)| next);
    }
    rest
}

/// A config directory holding `files`, each a `/`-separated path and its text.
pub(crate) fn config_dir(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (path, text) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().expect("file has a parent")).expect("create dir");
        fs::write(path, text).expect("write file");
    }
    dir
}

/// Provider plugin `name` installed under `dir`'s `plugins/`.
pub(crate) fn provider(dir: &Path, name: &str) -> InstalledPlugin {
    InstalledPlugin {
        name: name.into(),
        dir: dir.join("plugins").join(name),
        shape: PluginShape::Provider,
    }
}

/// Companion plugin `name` installed under `dir`'s `plugins/`.
pub(crate) fn companion(dir: &Path, name: &str) -> InstalledPlugin {
    InstalledPlugin {
        name: name.into(),
        dir: dir.join("plugins").join(name),
        shape: PluginShape::Companion,
    }
}

/// Loads `dir`'s `daemon.afk`.
pub(crate) fn load_dir(dir: &Path, installed: &[InstalledPlugin]) -> Program {
    load_dir_as(dir, installed, false)
}

/// Loads `dir`'s `daemon.afk`, as a file run by hand when `by_hand` (§3.7).
pub(crate) fn load_dir_as(dir: &Path, installed: &[InstalledPlugin], by_hand: bool) -> Program {
    let opts = LoadOptions {
        installed,
        by_hand,
        agents: agents(),
        tests: afkd_lang::Tests::Skip,
    };
    load_from(Tree::Disk, &dir.join("daemon.afk"), &opts)
}

/// Options that read `env` in place of the process environment, and the manifests of
/// [`TestSchemas`].
pub(crate) fn with_env<'a>(
    installed: &'a [InstalledPlugin],
    env: &'a dyn Fn(&str) -> Option<String>,
) -> ResolveOptions<'a> {
    static SCHEMAS: LazyLock<TestSchemas> = LazyLock::new(TestSchemas::new);
    ResolveOptions {
        installed,
        schemas: &*SCHEMAS,
        env,
        hostname: &test_hostname,
        zone: None,
        evaluation: Evaluation::Load,
        tests: afkd_lang::Tests::Skip,
    }
}

/// The machine's name every test load reads.
pub(crate) fn test_hostname() -> String {
    "build-01".to_owned()
}

/// An environment of exactly `vars`.
pub(crate) fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let vars: BTreeMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| vars.get(name).cloned()
}

/// The loader's diagnostics for `dir`'s `daemon.afk`, then the resolver's, in the
/// §18.1 text form, under the environment `vars`.
pub(crate) fn check(dir: &Path, installed: &[InstalledPlugin], vars: &[(&str, &str)]) -> String {
    let program = load_dir(dir, installed);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(installed, &env));
    rendered(&program, &program.diagnostics) + &rendered(&program, &resolved.diagnostics)
}

/// Asserts that `dir`'s config, resolved under the environment `vars`, reports exactly
/// `expected`.
#[track_caller]
pub(crate) fn assert_check(
    dir: &Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
    expected: &str,
) {
    assert_text(&check(dir, installed, vars), expected);
}

/// The plugin manifests the tests install, standing in for the app's proto 2 ones
/// (§12.6, §16.3, §16.4):
/// - `@test/kanban`, a tracker whose main trigger kind `card` claims a `kanban.Card`
///   (`title` and `url` beyond `id` and `key`), with a claiming `pr` kind whose item is
///   a `kanban.Pull_Request` (`number`, and `labels`, a `map[str, str]`), a worker kind `fast`, and
///   the skill `@test/kanban/kanban`. Each run slot takes the run and the item, and each post-run
///   hook the outcome too, written out as a manifest would. Its actions each take a
///   `kanban.Card` first: `add_label(card, label)`, `add_member(card, member)` with
///   `member` defaulting to `"me"`, as the real tracker's,
///   `move_to(card, list, ~at)` with `at` `Top` or `Bottom`, defaulting to `Top`, and
///   `comment(card, text)`;
/// - `@test/plain`, a provider that marks no main kind, whose `check` passes the run;
/// - `@test/scribe`, a provider of workers only: its main kind `scribe` (a `model`
///   string), made by `scribe.agent(…)`, whose reply declares `verdict`, `score` (an int)
///   and `tags` (a `list[str]`), and `deep` (a `tier`, `Small` or `Large`, and its own
///   tools by name in `allow` and `deny`, each a `list[str]`), made by
///   `scribe.deep_agent(…)`, whose reply declares none;
/// - `@acme/kanban`, a provider that declares nothing, whose leaf clashes with
///   `@test/kanban`'s;
/// - `@examples/web_ui`, a companion with a config schema (two lists among its keys,
///   `origins` of strings and `panels` of words), and `@local/quiet`, one without.
///
/// Its zone database knows `Asia/Tokyo`, `Europe/Oslo` and `UTC`.
pub(crate) struct TestSchemas {
    plugins: BTreeMap<String, PluginSchema>,
    zones: Vec<String>,
}

impl TestSchemas {
    pub(crate) fn new() -> Self {
        let string = ValueType::string;
        let handle = |name: &str| types::Type::Handle {
            install: "@test/kanban".into(),
            name: name.into(),
        };
        let param = schema::SlotParam::new;
        let run = || param("run", types::Type::Run);
        let outcome = || param("outcome", types::Type::Outcome);
        let slot = |timing, params| ValueType::Slot(SlotSig::new(timing, params));
        let card = || param("card", handle("Card"));
        let card = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", string()).required(),
                Key::new("api_key", string()).required(),
                Key::new("token", string()).required(),
                Key::new("pick_from", string()).required(),
                Key::new("min_age", ValueType::Duration),
                Key::new("discuss_with", ValueType::words(&["Owner", "Anyone"])),
                Key::new("on_claim", slot(Timing::PreRun, vec![card()])),
                Key::new(
                    "on_done",
                    slot(Timing::PostRun, vec![run(), card(), outcome()]),
                ),
                Key::new(
                    "on_park",
                    slot(Timing::PostRun, vec![run(), card(), outcome()]),
                ),
                Key::new(
                    "on_fail",
                    slot(Timing::PostRun, vec![run(), card(), outcome()]),
                ),
            ]),
            on_run: vec![run(), card()],
            claims: true,
            ..KindSchema::default()
        };
        let pr = || param("pr", handle("Pull_Request"));
        let pr = KindSchema {
            settings: Schema::new(vec![
                Key::new("repo", string()).required(),
                Key::new(
                    "on_merged",
                    slot(Timing::PostRun, vec![run(), pr(), outcome()]),
                ),
            ]),
            on_run: vec![run(), pr()],
            claims: true,
            ..KindSchema::default()
        };
        let fast = KindSchema {
            settings: Schema::new(vec![Key::new(
                "tier",
                ValueType::words(&["Small", "Large"]),
            )]),
            claims: false,
            ..KindSchema::default()
        };
        let action_param = |name: &str, ty: ParamType| ParamSchema {
            name: name.into(),
            ty,
            named_only: false,
            required: true,
            default: None,
        };
        let card_param = || action_param("card", ParamType::Handle(handle("Card")));
        let text_param = |name: &str| action_param(name, ParamType::Value(string()));
        let at = ParamSchema {
            named_only: true,
            required: false,
            default: Some(afkd_lang::Value::Str("Top".into())),
            ..action_param("at", ParamType::Value(ValueType::words(&["Top", "Bottom"])))
        };
        let member = ParamSchema {
            required: false,
            default: Some(afkd_lang::Value::Str("me".into())),
            ..text_param("member")
        };
        let action = |params: Vec<ParamSchema>| CallSchema {
            params,
            returns: None,
        };
        let fields = |fields: &[(&str, ValueType)]| HandleSchema {
            fields: fields
                .iter()
                .map(|(name, ty)| (name.to_string(), ty.clone()))
                .collect(),
        };
        let int = ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        let kanban = PluginSchema {
            main: Some("card".into()),
            triggers: BTreeMap::from([("card".into(), card), ("pr".into(), pr)]),
            workers: BTreeMap::from([("fast".into(), fast)]),
            actions: BTreeMap::from([
                (
                    "add_label".into(),
                    action(vec![card_param(), text_param("label")]),
                ),
                ("add_member".into(), action(vec![card_param(), member])),
                (
                    "move_to".into(),
                    action(vec![card_param(), text_param("list"), at]),
                ),
                (
                    "comment".into(),
                    action(vec![card_param(), text_param("text")]),
                ),
            ]),
            handles: BTreeMap::from([
                (
                    "Card".into(),
                    fields(&[("title", string()), ("url", string())]),
                ),
                (
                    "Pull_Request".into(),
                    fields(&[
                        ("number", int.clone()),
                        ("labels", ValueType::Map(Box::new(string()), MapKeys::Any)),
                    ]),
                ),
            ]),
            ..PluginSchema::default()
        };
        let plain = PluginSchema {
            main: None,
            triggers: BTreeMap::from([(
                "check".into(),
                KindSchema {
                    settings: Schema::new(vec![Key::new("every", ValueType::Duration)]),
                    on_run: vec![run()],
                    claims: false,
                    ..KindSchema::default()
                },
            )]),
            workers: BTreeMap::new(),
            ..PluginSchema::default()
        };
        let worker = |keys: Vec<Key>| KindSchema {
            settings: Schema::new(keys),
            claims: false,
            ..KindSchema::default()
        };
        let scribe_kind = KindSchema {
            reply: BTreeMap::from([
                ("verdict".into(), string()),
                ("score".into(), int),
                ("tags".into(), ValueType::list(string())),
            ]),
            ..worker(vec![Key::new("model", string())])
        };
        let scribe = PluginSchema {
            main: Some("scribe".into()),
            workers: BTreeMap::from([
                ("scribe".into(), scribe_kind),
                (
                    "deep".into(),
                    worker(vec![
                        Key::new("tier", ValueType::words(&["Small", "Large"])),
                        Key::new("allow", ValueType::list(string())),
                        Key::new("deny", ValueType::list(string())),
                    ]),
                ),
            ]),
            ..PluginSchema::default()
        };
        let web_ui = PluginSchema {
            config: Some(Schema::new(vec![
                Key::new(
                    "port",
                    ValueType::Int {
                        min: 1,
                        max: 65_535,
                    },
                ),
                Key::new("theme", ValueType::words(&["Light", "Dark"])),
                Key::new("token", string()).required(),
                Key::new("origins", ValueType::list(string())),
                Key::new(
                    "panels",
                    ValueType::list(ValueType::words(&["Board", "Runs", "Log"])),
                ),
            ])),
            ..PluginSchema::default()
        };
        // A provider with its own settings file (§16.4), beside its one action.
        let tracker = PluginSchema {
            config: Some(Schema::new(vec![
                Key::new("token", string()).required(),
                Key::new("boards", ValueType::list(string())),
                Key::new("refresh", ValueType::Duration),
            ])),
            ..PluginSchema::default()
        };
        // The conformance cases' tracker, which declares enums and a struct of its own (§16.3),
        // read from its manifest.
        let issues = manifest::read(
            include_str!("conformance_plugins/@test/tracker/afkd-plugin.toml"),
            "@test/tracker",
            PluginShape::Provider,
        )
        .expect("the @test/tracker stand-in reads")
        .schema;
        let plugins = BTreeMap::from([
            ("@test/kanban".into(), kanban),
            ("@test/tracker".into(), issues),
            ("@local/tracker".into(), tracker),
            ("@test/plain".into(), plain),
            ("@test/scribe".into(), scribe),
            ("@acme/kanban".into(), PluginSchema::default()),
            ("@examples/web_ui".into(), web_ui),
            ("@local/quiet".into(), PluginSchema::default()),
        ]);
        let zones = ["Asia/Tokyo", "Europe/Oslo", "UTC"]
            .map(String::from)
            .into();
        Self { plugins, zones }
    }
}

impl Schemas for TestSchemas {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        self.plugins.get(install)
    }

    fn has_skill(&self, name: &str) -> bool {
        name == "@test/kanban/kanban"
    }

    fn time_zones(&self) -> Option<&[String]> {
        Some(&self.zones)
    }

    fn agents(&self) -> &'static [AgentDecl] {
        agents()
    }
}

/// The loader's diagnostics for `dir`'s `daemon.afk`, then the resolver's, then the
/// checker's, in the §18.1 text form, under the environment `vars`, with the plugin
/// schemas of [`TestSchemas`].
pub(crate) fn typecheck(
    dir: &Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
) -> String {
    let program = load_dir(dir, installed);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(installed, &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed,
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    rendered(&program, &program.diagnostics)
        + &rendered(&program, &resolved.diagnostics)
        + &rendered(&program, &checked.diagnostics)
}

/// Loads `dir`'s `daemon.afk` as `tests` says (§3.8), with no plugin installed.
pub(crate) fn load_dir_tests(dir: &Path, tests: afkd_lang::Tests<'_>) -> Program {
    let opts = LoadOptions {
        installed: &[],
        by_hand: false,
        agents: agents(),
        tests,
    };
    load_from(Tree::Disk, &dir.join("daemon.afk"), &opts)
}

/// The loader's diagnostics for `dir`'s `daemon.afk` loaded as `tests` says (§3.8), then the
/// resolver's, then the checker's, in the §18.1 text form, and how each test that ran ended:
/// `pkg name: ok`, or `pkg name: FAIL reason (file:line)`, the file as the load prints it.
pub(crate) fn typecheck_tests(dir: &Path, tests: afkd_lang::Tests<'_>) -> (String, Vec<String>) {
    let (report, ended, _) = typecheck_snapshots(dir, tests);
    (report, ended)
}

/// What an `inspect` of a test that ran wrote that its `want` did not say, as a test reads it:
/// the file as the load prints it, the call's line, the source text of its `want` value, and
/// what it wrote.
pub(crate) type Snap = (String, usize, Option<String>, String);

/// [`typecheck_tests`], and the snapshots a load that updates records (§3.8).
pub(crate) fn typecheck_snapshots(
    dir: &Path,
    tests: afkd_lang::Tests<'_>,
) -> (String, Vec<String>, Vec<Snap>) {
    let program = load_dir_tests(dir, tests);
    let env = env_of(&[]);
    let mut resolve_opts = with_env(&[], &env);
    resolve_opts.tests = tests;
    let resolved = resolve(&program, &resolve_opts);
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    let report = rendered(&program, &program.diagnostics)
        + &rendered(&program, &resolved.diagnostics)
        + &rendered(&program, &checked.diagnostics);
    let ended = resolved
        .tests
        .iter()
        .map(|ran| match &ran.failure {
            None => format!("{} {}: ok", ran.package, ran.name),
            Some(stop) => {
                let source = program.source(stop.file);
                format!(
                    "{} {}: FAIL {} ({}:{})",
                    ran.package,
                    ran.name,
                    stop.reason,
                    source.path(),
                    source.position(stop.span.start).line
                )
            }
        })
        .collect();
    let snapshots = resolved
        .snapshots
        .iter()
        .map(|snapshot| {
            let source = program.source(snapshot.file);
            let want = snapshot
                .want
                .map(|span| source.text()[span.start..span.end].to_owned());
            (
                source.path().to_owned(),
                source.position(snapshot.call.start).line,
                want,
                snapshot.text.clone(),
            )
        })
        .collect();
    (report, ended, snapshots)
}

/// The IR of `dir`'s config loaded as `tests` says (§3.8), or every error in the §18.1 text
/// form, back to back.
pub(crate) fn build_ir_tests(
    dir: &Path,
    tests: afkd_lang::Tests<'_>,
) -> Result<afkd_lang::ir::Program, String> {
    let program = load_dir_tests(dir, tests);
    let env = env_of(&[]);
    let mut resolve_opts = with_env(&[], &env);
    resolve_opts.tests = tests;
    let resolved = resolve(&program, &resolve_opts);
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    afkd_lang::build(&program, &resolved, &checked, &opts).map_err(|errors| {
        errors
            .iter()
            .map(|d| d.diagnostic.render(program.source(d.file)))
            .collect()
    })
}

/// `diagnostics`, which point into `program`'s files, in the §18.1 text form, back to
/// back.
pub(crate) fn rendered(program: &Program, diagnostics: &[FileDiagnostic]) -> String {
    diagnostics
        .iter()
        .map(|d| d.diagnostic.render(program.source(d.file)))
        .collect()
}

/// The checker's diagnostics for `dir`'s `daemon.afk`, with no plugins installed and
/// an empty environment.
pub(crate) fn check_diagnostics(dir: &Path) -> Vec<afkd_lang::Diagnostic> {
    let program = load_dir(dir, &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    checked
        .diagnostics
        .into_iter()
        .map(|d| d.diagnostic)
        .collect()
}

/// The loader's diagnostics for `dir`'s `daemon.afk`, then the resolver's, then the
/// checker's, as [`typecheck`] gathers them but not rendered, with no plugins installed
/// and an empty environment.
pub(crate) fn load_diagnostics(dir: &Path) -> Vec<afkd_lang::Diagnostic> {
    let program = load_dir(dir, &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed: &[],
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    program
        .diagnostics
        .iter()
        .chain(&resolved.diagnostics)
        .chain(&checked.diagnostics)
        .map(|d| d.diagnostic.clone())
        .collect()
}

/// The IR of `dir`'s config under the environment `vars`, with the plugin schemas of
/// [`TestSchemas`], or every error in the §18.1 text form, back to back.
pub(crate) fn build_ir(
    dir: &Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
) -> Result<afkd_lang::ir::Program, String> {
    let program = load_dir(dir, installed);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(installed, &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed,
        schemas: &schemas,
        env: &env,
        evaluation: Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    afkd_lang::build(&program, &resolved, &checked, &opts).map_err(|errors| {
        errors
            .iter()
            .map(|d| d.diagnostic.render(program.source(d.file)))
            .collect()
    })
}

/// Asserts that `dir`'s config, resolved and type-checked under the environment
/// `vars`, reports exactly `expected`.
#[track_caller]
pub(crate) fn assert_typecheck(
    dir: &Path,
    installed: &[InstalledPlugin],
    vars: &[(&str, &str)],
    expected: &str,
) {
    assert_text(&typecheck(dir, installed, vars), expected);
}

/// Asserts that `actual` is `expected`.
#[track_caller]
pub(crate) fn assert_text(actual: &str, expected: &str) {
    assert_eq!(actual, expected, "the text differs from the expected");
}

/// Each top-level name of package `pkg` with its identity and value, one per line:
/// `NAME [identity] = value`, and `-` for no value.
pub(crate) fn values(resolved: &Resolved<'_>, pkg: &str) -> String {
    let show = |value: &Option<afkd_lang::Value>| {
        value
            .as_ref()
            .map_or_else(|| "-".to_owned(), ToString::to_string)
    };
    let mut out = String::new();
    for (name, decl) in &resolved.packages[pkg].names {
        let _ = writeln!(out, "{name} [{}] = {}", decl.identity, show(&decl.value));
    }
    out
}
