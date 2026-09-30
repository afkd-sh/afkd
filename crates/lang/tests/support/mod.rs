//! Shared helpers for the golden tests: a token dump, a syntax tree dump and the
//! rendered diagnostics, all over the path every fixture is "read from", and config
//! trees in a temp dir for the resolver's.

// Each test binary compiles this module and uses only part of it.
#![allow(dead_code)]

use afkd_lang::ast::{
    Arg, Block, Body, Decl, DeclValue, Else, Expr, ExprKind, File, ForHead, ForIter, ForStmt,
    IfStmt, Item, Member, ParallelBody, Param, QName, Setting, SettingValue, SlotParam, Stmt,
    StmtKind, StrKind, StrLit, StrPart, Type, TypeKind,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use afkd_lang::schema::{
    self, CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType, PluginSchema, Schema,
    Schemas, SlotSig, Timing, ValueType,
};
use afkd_lang::types;
use afkd_lang::{
    lex, load, parse, resolve, CheckOptions, InstalledPlugin, LoadOptions, PluginShape, Program,
    ResolveOptions, Resolved, Segment, SourceFile, Token, TokenKind, TopName,
};
use tempfile::TempDir;

/// The path fixtures render their diagnostics against.
pub(crate) const PATH: &str = "kanban/kanban.afkd";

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
    parse(src)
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
    dump_file(&parse(src).file, &mut out);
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
        TokenKind::Str(segments) => ("Str".to_string(), Some(segments)),
        TokenKind::Fenced(segments) => ("Fenced".to_string(), Some(segments)),
        TokenKind::Shell(segments) => ("Shell".to_string(), Some(segments)),
        TokenKind::Ident(name) => (format!("Ident({name})"), None),
        TokenKind::Kw(kw) => (format!("Kw({})", kw.as_str()), None),
        TokenKind::Int(value) => (format!("Int({value})"), None),
        TokenKind::Duration { value, unit } => {
            (format!("Duration({value}{})", unit.as_str()), None)
        }
        other => (format!("{other:?}"), None),
    };
    out.push_str(&format!("{pad}{}:{} {name} {lexeme:?}\n", at.line, at.col));
    for segment in segments.into_iter().flatten() {
        match segment {
            Segment::Text(text) => out.push_str(&format!("{pad}  text {text:?}\n")),
            Segment::Interp(interp) => {
                let span = &file.text()[interp.span.start..interp.span.end];
                out.push_str(&format!("{pad}  interp {span:?}\n"));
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

fn dump_file(file: &File, out: &mut String) {
    if let Some(package) = &file.package {
        line(out, 0, &format!("package {}", package.name.name));
    }
    for import in &file.imports {
        let alias = import
            .alias
            .as_ref()
            .map(|a| format!(" as {}", a.name))
            .unwrap_or_default();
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
        Item::For(tfor) => {
            line(out, depth, &head(&tfor.head));
            for item in &tfor.items {
                dump_item(item, depth + 1, out);
            }
        }
        Item::Daemon(daemon) => {
            line(out, depth, "daemon");
            dump_settings(&daemon.body, depth + 1, out);
        }
    }
}

fn dump_decl(decl: &Decl, depth: usize, out: &mut String) {
    let name = match &decl.name.index {
        Some(index) => format!("{}[{}]", decl.name.ident.name, expr(index)),
        None => decl.name.ident.name.clone(),
    };
    match &decl.value {
        DeclValue::Const(value) => line(out, depth, &format!("{name} :: {}", expr(value))),
        DeclValue::Def(def) => {
            let arg = def
                .arg
                .as_ref()
                .map(|q| format!("({})", qname(q)))
                .unwrap_or_default();
            line(out, depth, &format!("{name} :: {}{arg}", def.kind.as_str()));
            if let Some(body) = &def.body {
                dump_settings(body, depth + 1, out);
            }
        }
        DeclValue::Proc(proc) => {
            let params: Vec<String> = proc.params.iter().map(param).collect();
            let ret = proc
                .ret
                .as_ref()
                .map(|t| format!(" -> {}", ty(t)))
                .unwrap_or_default();
            line(
                out,
                depth,
                &format!("{name} :: proc({}){ret}", params.join(", ")),
            );
            dump_stmts(&proc.body, depth + 1, out);
        }
        DeclValue::Struct(decl) => {
            let fields: Vec<String> = decl
                .fields
                .iter()
                .map(|field| {
                    let t = field.ty.as_ref().map_or_else(|| "<none>".into(), ty);
                    format!("{}: {t}", field.name.name)
                })
                .collect();
            line(
                out,
                depth,
                &format!("{name} :: struct {{ {} }}", fields.join(", ")),
            );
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
            line(out, depth, &format!("{key} {} to {}", expr(lo), expr(hi)));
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
        StmtKind::Let { name, value } => {
            line(out, depth, &format!("{} := {}", name.name, expr(value)));
        }
        StmtKind::Assign { target, op, value } => line(
            out,
            depth,
            &format!("{} {} {}", expr(target), op.as_str(), expr(value)),
        ),
        StmtKind::If(stmt) => dump_if(stmt, "if", depth, out),
        StmtKind::For(stmt) => dump_for(stmt, "", depth, out),
        StmtKind::Parallel { max, body } => {
            let max = max
                .as_ref()
                .map(|m| format!("(max={})", expr(m)))
                .unwrap_or_default();
            match body {
                ParallelBody::Block(block) => {
                    line(out, depth, &format!("parallel{max}"));
                    dump_stmts(block, depth + 1, out);
                }
                ParallelBody::For(stmt) => dump_for(stmt, &format!("parallel{max} "), depth, out),
            }
        }
        StmtKind::With { scope, body } => {
            line(out, depth, &format!("with {}", expr(scope)));
            dump_stmts(body, depth + 1, out);
        }
        StmtKind::Return(None) => line(out, depth, "return"),
        StmtKind::Return(Some(value)) => line(out, depth, &format!("return {}", expr(value))),
        StmtKind::Break => line(out, depth, "break"),
        StmtKind::Fail(None) => line(out, depth, "fail"),
        StmtKind::Fail(Some(reason)) => line(out, depth, &format!("fail {}", string(reason))),
        StmtKind::Block(block) => {
            line(out, depth, "{block}");
            dump_stmts(block, depth + 1, out);
        }
        StmtKind::Expr(value) => line(out, depth, &expr(value)),
        StmtKind::Shell(command) => line(out, depth, &string(command)),
    }
}

fn dump_if(stmt: &IfStmt, word: &str, depth: usize, out: &mut String) {
    line(out, depth, &format!("{word} {}", expr(&stmt.cond)));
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

fn param(param: &Param) -> String {
    let mut out = String::new();
    if param.named_only.is_some() {
        out.push('~');
    }
    out.push_str(&param.name.name);
    match (&param.ty, &param.default) {
        (Some(t), Some(d)) => out.push_str(&format!(": {} = {}", ty(t), expr(d))),
        (Some(t), None) => out.push_str(&format!(": {}", ty(t))),
        (None, Some(d)) => out.push_str(&format!(" := {}", expr(d))),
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

fn ty(ty: &Type) -> String {
    match &ty.kind {
        TypeKind::Int => "int".into(),
        TypeKind::Bool => "bool".into(),
        TypeKind::String => "string".into(),
        TypeKind::Duration => "duration".into(),
        TypeKind::List(item) => format!("list[{}]", self::ty(item)),
        TypeKind::Map(item) => format!("map[{}]", self::ty(item)),
        TypeKind::Choice(choices) => choices
            .iter()
            .map(|c| format!("{:?}", c.value))
            .collect::<Vec<_>>()
            .join(" | "),
        TypeKind::Named(name) => qname(name),
    }
}

fn qname(name: &QName) -> String {
    let segments: Vec<&str> = name.segments.iter().map(|s| s.name.as_str()).collect();
    segments.join(".")
}

fn expr(e: &Expr) -> String {
    match &e.kind {
        ExprKind::Int(value) => value.to_string(),
        ExprKind::Duration { value, unit } => format!("{value}{}", unit.as_str()),
        ExprKind::Str(lit) => string(lit),
        ExprKind::Bool(value) => value.to_string(),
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
        ExprKind::StructLit { name, fields } => {
            let fields: Vec<String> = fields
                .iter()
                .map(|field| format!("{}: {}", field.name.name, expr(&field.value)))
                .collect();
            format!("{}{{{}}}", qname(name), fields.join(", "))
        }
        ExprKind::Paren(inner) => format!("({})", expr(inner)),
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
        ExprKind::Send { agent, prompt } => format!("({} <- {})", expr(agent), expr(prompt)),
        ExprKind::Error => "<error>".into(),
    }
}

fn arg(arg: &Arg) -> String {
    match &arg.name {
        Some(name) => format!("{}={}", name.name, expr(&arg.value)),
        None => expr(&arg.value),
    }
}

/// A string-like literal on one line: `"…"`, `` `…` `` or `$ …`, its text escaped the
/// way `{:?}` escapes it and each interpolation printed as `#{expr}`.
fn string(lit: &StrLit) -> String {
    let (open, close) = match lit.kind {
        StrKind::Quoted => ("\"", "\""),
        StrKind::Fenced => ("`", "`"),
        StrKind::Shell => ("$ ", ""),
    };
    let mut out = open.to_string();
    for part in &lit.parts {
        match part {
            StrPart::Text(text) => {
                let quoted = format!("{text:?}");
                out.push_str(&quoted[1..quoted.len() - 1]);
            }
            StrPart::Interp(value) => out.push_str(&format!("#{{{}}}", expr(value))),
        }
    }
    out.push_str(close);
    out
}

/// A config directory holding `files`, each a `/`-separated path and its text.
pub(crate) fn config_dir(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().expect("a temp dir");
    for (path, text) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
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

/// Loads `dir`'s `daemon.afkd`.
pub(crate) fn load_dir(dir: &Path, installed: &[InstalledPlugin]) -> Program {
    let opts = LoadOptions {
        installed,
        runs_dir: None,
    };
    load(&dir.join("daemon.afkd"), &opts)
}

/// Options that read `env` in place of the process environment.
pub(crate) fn with_env<'a>(
    installed: &'a [InstalledPlugin],
    env: &'a dyn Fn(&str) -> Option<String>,
) -> ResolveOptions<'a> {
    ResolveOptions { installed, env }
}

/// An environment of exactly `vars`.
pub(crate) fn env_of(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let vars: BTreeMap<String, String> = vars
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |name| vars.get(name).cloned()
}

/// The loader's diagnostics for `dir`'s `daemon.afkd`, then the resolver's, in the
/// §18.1 text form, under the environment `vars`.
pub(crate) fn check(dir: &Path, installed: &[InstalledPlugin], vars: &[(&str, &str)]) -> String {
    let program = load_dir(dir, installed);
    let env = env_of(vars);
    let resolved = resolve(&program, &with_env(installed, &env));
    program.render_diagnostics() + &resolved.render_diagnostics(&program)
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
///   a `kanban.Pull_Request` (`number`), a worker kind `fast`, and the skill
///   `@test/kanban/kanban`. Each run slot takes the run and the item, and each post-run
///   hook the outcome too, written out as a manifest would. Its actions each take a
///   `kanban.Card` first: `add_member(card, member)`, `move_to(card, list, ~at)` with `at`
///   `top` or `bottom`, defaulting to `top`, and `comment(card, text)`;
/// - `@test/plain`, a provider that marks no main kind, whose `check` passes the run;
/// - `@examples/web_ui`, a companion with a config schema, and `@local/quiet`, one
///   without.
pub(crate) struct TestSchemas {
    plugins: BTreeMap<String, PluginSchema>,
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
                Key::new("discuss_with", ValueType::words(&["owner", "anyone"])),
                Key::new("on_claim", slot(Timing::PreRun, vec![run(), card()])),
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
                ValueType::words(&["small", "large"]),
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
            default: Some(afkd_lang::Value::Str("top".into())),
            ..action_param("at", ParamType::Value(ValueType::words(&["top", "bottom"])))
        };
        let action = |params: Vec<ParamSchema>| CallSchema { params };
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
                    "add_member".into(),
                    action(vec![card_param(), text_param("member")]),
                ),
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
                ("Pull_Request".into(), fields(&[("number", int)])),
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
        let web_ui = PluginSchema {
            config: Some(Schema::new(vec![
                Key::new(
                    "port",
                    ValueType::Int {
                        min: 1,
                        max: 65_535,
                    },
                ),
                Key::new("theme", ValueType::words(&["light", "dark"])),
                Key::new("token", string()).required(),
            ])),
            ..PluginSchema::default()
        };
        let plugins = BTreeMap::from([
            ("@test/kanban".into(), kanban),
            ("@test/plain".into(), plain),
            ("@examples/web_ui".into(), web_ui),
            ("@local/quiet".into(), PluginSchema::default()),
        ]);
        Self { plugins }
    }
}

impl Schemas for TestSchemas {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        self.plugins.get(install)
    }

    fn has_skill(&self, name: &str) -> bool {
        name == "@test/kanban/kanban"
    }
}

/// The loader's diagnostics for `dir`'s `daemon.afkd`, then the resolver's, then the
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
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    program.render_diagnostics()
        + &resolved.render_diagnostics(&program)
        + &checked.render_diagnostics(&program)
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
    assert_eq!(actual, expected);
}

/// Each top-level name of package `pkg` with its identity and value, one per line:
/// `NAME [identity] = value`, an expansion as `name[key] [identity] = value` with its
/// bindings, and `-` for no value.
pub(crate) fn values(resolved: &Resolved, pkg: &str) -> String {
    let show = |value: &Option<afkd_lang::Value>| {
        value
            .as_ref()
            .map_or_else(|| "-".to_string(), ToString::to_string)
    };
    let mut out = String::new();
    for (name, top) in &resolved.packages[pkg].names {
        match top {
            TopName::Decl(decl) => {
                out += &format!("{name} [{}] = {}\n", decl.identity, show(&decl.value));
            }
            TopName::Group(expansions) => {
                for (key, decl) in expansions {
                    let binds: Vec<String> = decl
                        .bindings
                        .iter()
                        .map(|(bind, value)| format!("{bind} = {value}"))
                        .collect();
                    out += &format!(
                        "{name}[{key}] [{}] ({}) = {}\n",
                        decl.identity,
                        binds.join(", "),
                        show(&decl.value)
                    );
                }
            }
        }
    }
    out
}
