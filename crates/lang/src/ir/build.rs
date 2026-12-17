//! The IR builder: [`build`] walks a program the resolver and the checker found no error
//! in, in the checker's order, and gives it back as an owned
//! [`ir::Program`](super::Program). Each setting is shaped by the schema the checker
//! checked it against and evaluated at load, a literal key path off a constant folded and
//! a call of a proc read off what the resolver ran (§5.3); code is built with the checker's
//! name resolution and never evaluated. Local definitions are hoisted under the hidden
//! identity `<owner>::<name>`. A proc that takes type parameters is built once for each
//! instance the checker made of it (§8.7), its calls, values and decodes named by that
//! instance. A fault the checker should have caught is an error, never a panic.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::ptr;

use super::{
    Agent, Arg, Block, Callee, Code, Daemon, DefRef, Else, Expr, For, If, Iter, MadeAgent, MadeArg,
    MatchArm, Origin, ParallelBody, Param, Part, Pattern, Place, PluginConfig, Proc, Program,
    Queue, Sandbox, SendReply, Service, Setting, SettingValue, Settings, ShellLine, ShellPart,
    Stmt, StmtKind, ToolItem, ToolItems, ToolList,
};
use crate::ast::{
    self, AssignOp, BinaryOp, DeclValue, DefKind, ExprKind, FieldInit, Item, Member, QName, StrLit,
    StrPart,
};
use crate::check::{
    find_kind, names_proc, strip_parens, CheckOptions, Checked, FoundKind, ProcInstances,
    ToolsGiven,
};
use crate::consts::{
    self, apply_binary, apply_unary, coalesce_left, coalesced, BoundProc, Composed, Entries,
    OpFault, ProcRef, Value,
};
use crate::diag::{Diagnostic, Severity, Span};
use crate::float::Float;
use crate::model::{Copies, Instances, MachinePattern};
use crate::package::{self, FileDiagnostic, FileId, LoadedFile, PluginShape};
use crate::parser::{self, result_member};
use crate::reply::ReplyShape;
use crate::resolve::{
    enums, flatten, identity, member_key, provider_schema, provider_type, slot_identity, structs,
    written_owner, Declared, LocalDef, Resolved, Target, UNCONFINED,
};
use crate::schema::{
    self, listed_scratch, InstancesForm, PluginSchema, Schema, StructSchema, Timing, ValueType,
};
use crate::stdlib;
use crate::tool::{by_name_fault, std_function_fault, two_tools_fault, ProcTool, Tool};
use crate::types::EFFORT;

/// Builds the IR of `program`, which `resolved` resolved and `checked` checked with
/// `opts`.
///
/// # Errors
///
/// `Err` holds every error: the load's, the resolver's and the checker's when there are any, else
/// those of evaluating the settings.
pub fn build<'p>(
    program: &'p package::Program,
    resolved: &Resolved<'p>,
    checked: &Checked,
    opts: &CheckOptions<'_>,
) -> Result<Program, Vec<FileDiagnostic>> {
    let errors: Vec<FileDiagnostic> = program
        .diagnostics
        .iter()
        .chain(&resolved.diagnostics)
        .chain(&checked.diagnostics)
        .filter(|d| d.diagnostic.severity == Severity::Error)
        .cloned()
        .collect();
    if !errors.is_empty() {
        return Err(errors);
    }
    // A test file's declarations (§3.8) are no part of the program, so they take no identity.
    let test_files: HashSet<FileId> = program
        .loaded_files()
        .filter(|file| file.test)
        .map(|file| file.id)
        .collect();
    let mut taken: HashSet<String> = resolved
        .packages
        .values()
        .flat_map(|package| package.names.values())
        .chain(resolved.mains.values())
        .filter(|declared| !test_files.contains(&declared.file))
        .map(|declared| declared.identity.clone())
        .collect();
    let instances = &checked.proc_instances;
    let mut generic: HashMap<(FileId, usize), Vec<usize>> = HashMap::new();
    for (index, instance) in instances.built.iter().enumerate() {
        generic.entry(instance.proc).or_default().push(index);
        taken.insert(instance.identity.clone());
    }
    let mut builder = Builder {
        program,
        resolved,
        opts,
        value_calls: &checked.value_calls,
        agent_calls: &checked.agent_calls,
        float_sums: &checked.float_sums,
        call_replies: &checked.call_replies,
        made_agents: &checked.made_agents,
        decode_shapes: &checked.decode_shapes,
        encode_shapes: &checked.encode_shapes,
        member_calls: &checked.member_calls,
        member_words: &checked.member_words,
        result_calls: &checked.result_calls,
        secret_places: &checked.secret_places,
        inline_returns: &checked.inline_returns,
        proc_tools: &checked.proc_tools,
        tool_lists: &checked.tool_lists,
        instances,
        generic,
        built_locals: HashMap::new(),
        diags: Vec::new(),
        out: Program {
            script: program.script,
            ..Program::default()
        },
        taken,
        local_sites: HashMap::new(),
        hoisted: Hoisted::default(),
        named: Vec::new(),
        declared: Vec::new(),
    };
    for (pkg, package) in &program.packages {
        for file in package.files.iter().filter(|file| !file.test) {
            for item in &file.ast.items {
                builder.item(pkg, file, item);
            }
        }
    }
    builder.named_slots();
    builder.declared_tools();
    builder.plugin_configs();
    if builder.diags.is_empty() {
        Ok(builder.out)
    } else {
        builder
            .diags
            .sort_by_key(|d| (d.file, d.diagnostic.span.start));
        Err(builder.diags)
    }
}

struct Builder<'a> {
    program: &'a package::Program,
    resolved: &'a Resolved<'a>,
    opts: &'a CheckOptions<'a>,
    /// The callee of each call through a value of a proc type, by file and span.
    value_calls: &'a HashSet<(FileId, Span)>,
    /// The callee of each call of an agent or a session, by file and span.
    agent_calls: &'a HashSet<(FileId, Span)>,
    /// The callee of each `math.sum` over a `list[float]`, by file and span.
    float_sums: &'a HashSet<(FileId, Span)>,
    /// The reply type each asked call names, `ask critic[T](prompt)`, by the whole callee's
    /// file and span: its shape, or `None` for text.
    call_replies: &'a HashMap<(FileId, Span), Option<ReplyShape>>,
    /// Each local a call makes an agent for, by its file and name, with the block that declares
    /// it with `::` (the builder reads only the key).
    made_agents: &'a HashMap<(FileId, Span), String>,
    /// The shape of the type each `json.decode` call names, by the callee's file and span.
    decode_shapes: &'a HashMap<(FileId, Span), ReplyShape>,
    /// The shape of the value each `json.encode` call writes, by the callee's file and span.
    encode_shapes: &'a HashMap<(FileId, Span), ReplyShape>,
    /// The callee of each member build, by file and span, with the member's name.
    member_calls: &'a HashMap<(FileId, Span), String>,
    /// Each bare word typed as a member of the enum its place expects, by file and span, with
    /// the member's name.
    member_words: &'a HashMap<(FileId, Span), String>,
    /// The callee of each `Ok(…)` or `Err(…)` that builds a result, by file and span: `true`
    /// for `Ok`.
    result_calls: &'a HashMap<(FileId, Span), bool>,
    /// Each assignment target that ends in a plugin struct's `secret` field, by file and span.
    secret_places: &'a HashSet<(FileId, Span)>,
    /// How many values each proc written inline returns, by file and its span.
    inline_returns: &'a HashMap<(FileId, Span), usize>,
    /// What each proc is as an agent's tool, by its file and name's span.
    proc_tools: &'a HashMap<(FileId, Span), Vec<ProcTool>>,
    /// Each `~tools` argument taken as an agent's procs, by its file and name's span.
    tool_lists: &'a HashMap<(FileId, Span), ToolsGiven>,
    /// The instances of each proc that takes type parameters, and what names each.
    instances: &'a ProcInstances,
    /// The instances of each proc that takes type parameters, by its file and the start of
    /// its name, in the order made.
    generic: HashMap<(FileId, usize), Vec<usize>>,
    /// The hidden identity of each local definition and made agent in a proc that takes type
    /// parameters, by file and where its name starts: built with the first instance, and
    /// named by every later one.
    built_locals: HashMap<(FileId, usize), String>,
    diags: Vec<FileDiagnostic>,
    out: Program,
    /// Every identity given out: the top level's, each hoisted one's (§4.4) and each inline
    /// proc's.
    taken: HashSet<String>,
    /// Where each local definition's or made agent's name was first given, by its identity, to
    /// cite when a second of the name is given under the same parent.
    local_sites: HashMap<String, (FileId, Span)>,
    /// The local definitions hoisted where the builder is.
    hoisted: Hoisted,
    /// Each service slot written as a proc's name, whose code is copied from the proc once
    /// every proc is built.
    named: Vec<NamedSlot>,
    /// The `~tools` of each agent declared with `::`, whose items are resolved once every
    /// proc is built.
    declared: Vec<DeclaredTools>,
}

/// The `~tools` of an agent declared with `::` (§9.8), as folded at load.
struct GivenTools {
    /// Where the `tools` value is written.
    span: Span,
    /// Each proc value, with the type of its item as a message writes it.
    items: Vec<(Value, String)>,
}

/// An agent declared with `::` whose tools wait for every proc to be built.
struct DeclaredTools {
    /// The agent's identity.
    agent: String,
    /// The file it is declared in.
    file: FileId,
    /// Its tools, as folded at load.
    tools: GivenTools,
}

/// A service's slot written as a proc's name (§12.6): its code is the proc's, which may
/// be declared later in the file or in a package built after the service's.
struct NamedSlot {
    /// The service's identity.
    service: String,
    key: String,
    /// The proc's identity.
    proc: String,
    /// Whether the slot's kind passes it the run first.
    passed_run: bool,
    /// Where the name is written.
    file: FileId,
    span: Span,
}

/// The hidden identity of each local agent, sandbox and proc in scope (§4.4), by file
/// and where its name starts, innermost last. A block hoists its own as it is entered
/// and drops them as it is left, so the code of a definition hoisted out of it sees
/// those of every block it is in.
#[derive(Default)]
struct Hoisted(HashMap<(FileId, usize), Vec<String>>);

impl Hoisted {
    fn push(&mut self, file: FileId, at: usize, identity: String) {
        self.0.entry((file, at)).or_default().push(identity);
    }

    fn pop(&mut self, file: FileId, at: usize) {
        if let Some(identities) = self.0.get_mut(&(file, at)) {
            identities.pop();
            if identities.is_empty() {
                self.0.remove(&(file, at));
            }
        }
    }

    /// The hidden identity of the local definition whose name starts at `at` of
    /// `file`, when it is hoisted.
    fn get(&self, file: FileId, at: usize) -> Option<&str> {
        self.0.get(&(file, at))?.last().map(String::as_str)
    }
}

/// The locals, parameters and loop variables in scope, in the order bound, with how
/// many times each name is bound among them.
#[derive(Default)]
struct Locals {
    order: Vec<String>,
    bound: HashMap<String, usize>,
}

impl Locals {
    fn len(&self) -> usize {
        self.order.len()
    }

    fn push(&mut self, name: String) {
        *self.bound.entry(name.clone()).or_default() += 1;
        self.order.push(name);
    }

    fn extend(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            self.push(name);
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.bound.contains_key(name)
    }

    /// Drops the names bound after the first `mark`.
    fn truncate(&mut self, mark: usize) {
        for name in self.order.drain(mark..) {
            if let Some(count) = self.bound.get_mut(&name) {
                *count -= 1;
                if *count == 0 {
                    self.bound.remove(&name);
                }
            }
        }
    }
}

/// Where the builder is: the file and its package, and the locals, parameters and loop
/// variables in scope. A local, a parameter or a loop variable takes no name the package, an
/// import or the prelude holds (§12.6), so a name is read as a local's or as the package's,
/// never both.
struct Cx<'b> {
    file: FileId,
    /// The file's path, as the loader read it.
    path: &'b Path,
    pkg: &'b str,
    locals: Locals,
    /// What a local definition's hidden identity starts with (§4.4): the owner's, a
    /// service's `<service>::<slot>` in one of its slots, or a hoisted local proc's. A proc
    /// written inline keeps its enclosing one's.
    parent: String,
    /// The instance of a proc that takes type parameters whose body this is (§8.7).
    instance: Option<usize>,
    /// What a proc written inline here is named under (§6.4): the identity of the proc or
    /// slot whose code this is, `<service>::<slot>` for a service's slot, the instance's for
    /// an instance of a proc that takes type parameters, and the hidden proc's own for one
    /// written inline.
    holder: String,
}

impl Cx<'_> {
    /// Whether `name` is a local, a parameter or a loop variable here.
    fn is_local(&self, name: &str) -> bool {
        self.locals.contains(name)
    }

    /// Whether `name` is looked up in the package, its imports and std: not `_` or a
    /// local. The `is_local` guard stays because a local may still take the default name of a
    /// std package its file does not import, which the lookup would otherwise read as that
    /// package.
    fn is_top(&self, name: &str) -> bool {
        name != "_" && !self.is_local(name)
    }

    /// Ends the scope that began when `mark` locals were in scope.
    fn leave(&mut self, mark: usize) {
        self.locals.truncate(mark);
    }

    /// A context for a local definition hoisted out of this one's code: no locals, and
    /// `parent` for its own.
    fn hoist(&self, parent: String) -> Cx<'_> {
        Cx {
            file: self.file,
            path: self.path,
            pkg: self.pkg,
            locals: Locals::default(),
            holder: parent.clone(),
            parent,
            instance: None,
        }
    }

    /// A context for the hidden proc a proc written inline here is lifted to, named
    /// `identity` (§6.4): no locals but the ones the caller adds, its own identity for the
    /// procs written inline in it, this one's `parent` for the local definitions it holds, so
    /// they are named by the owner and slot and not by the proc's line (§4.4), and this one's
    /// instance of a proc that takes type parameters.
    fn inline(&self, identity: String) -> Cx<'_> {
        Cx {
            file: self.file,
            path: self.path,
            pkg: self.pkg,
            locals: Locals::default(),
            holder: identity,
            parent: self.parent.clone(),
            instance: self.instance,
        }
    }
}

/// How a block's last statement is lowered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// As a statement, as every other.
    None,
    /// As the block's value (§7.1), which an `if`, `match` or `with` used as a value
    /// gives.
    Value,
    /// As the value a proc of one return type returns (§7.6): a `return` of it.
    Return,
}

/// What a value is after a fault, which is reported: the build then returns its
/// errors, so this never reaches a program.
fn poisoned() -> Value {
    Value::List(Vec::new())
}

/// `value`, a local constant's (§4.4), with each local proc it holds by place named by
/// its hidden identity; `None` when one is not in `hoisted` for `file`, which the
/// checker should have kept from happening.
fn name_local_procs(hoisted: &Hoisted, file: FileId, value: Value) -> Option<Value> {
    Some(match value {
        Value::Proc(ProcRef::Local(_, at)) => {
            Value::Proc(ProcRef::Named(hoisted.get(file, at)?.to_owned()))
        }
        Value::Bound(bound) => {
            let BoundProc { proc, values } = *bound;
            let proc = match proc {
                ProcRef::Local(_, at) => ProcRef::Named(hoisted.get(file, at)?.to_owned()),
                named @ ProcRef::Named(_) => named,
            };
            Value::Bound(Box::new(BoundProc {
                proc,
                values: name_entries(hoisted, file, values)?,
            }))
        }
        Value::List(items) => Value::List(
            items
                .into_iter()
                .map(|item| name_local_procs(hoisted, file, item))
                .collect::<Option<_>>()?,
        ),
        Value::Map(entries) => Value::Map(name_entries(hoisted, file, entries)?),
        Value::Struct { name, fields } => Value::Struct {
            name,
            fields: name_entries(hoisted, file, fields)?,
        },
        Value::Member { name, values } => Value::Member {
            name,
            values: values
                .into_iter()
                .map(|value| name_local_procs(hoisted, file, value))
                .collect::<Option<_>>()?,
        },
        Value::Composed(composed) => {
            let Composed { first, then } = *composed;
            Value::Composed(Box::new(Composed {
                first: name_local_procs(hoisted, file, first)?,
                then: name_local_procs(hoisted, file, then)?,
            }))
        }
        value => value,
    })
}

/// [`name_local_procs`] over a map's or a struct's entries.
fn name_entries(hoisted: &Hoisted, file: FileId, entries: Entries) -> Option<Entries> {
    entries
        .into_iter()
        .map(|(key, value)| Some((key, name_local_procs(hoisted, file, value)?)))
        .collect()
}

/// Whether an item of type `ty`, a list's or a map's, takes words (§5.2): afkd's, a plugin's
/// enum, or a key's value-or-words.
fn takes_words(ty: &ValueType) -> bool {
    matches!(
        ty,
        ValueType::Enum(_) | ValueType::DeclaredEnum(_) | ValueType::Or(..)
    )
}

impl<'a> Builder<'a> {
    fn fault(&mut self, file: FileId, span: Span, message: impl Into<String>) {
        self.diags.push(FileDiagnostic {
            file,
            diagnostic: Diagnostic::error(span, message),
        });
    }

    /// A value that the checker should have rejected, at `span`.
    fn not_known(&mut self, file: FileId, span: Span) {
        let text = self.text(file, span);
        self.fault(file, span, format!("{text} cannot be evaluated at load"));
    }

    fn line(&self, file: FileId, span: Span) -> usize {
        self.program.source(file).position(span.start).line
    }

    /// `(<path>:<line>)` of `span` in `file`, as a note cites where a name was first given.
    fn at(&self, file: FileId, span: Span) -> String {
        let source = self.program.source(file);
        format!("({}:{})", source.path(), source.position(span.start).line)
    }

    fn text(&self, file: FileId, span: Span) -> &'a str {
        &self.program.source(file).text()[span.start..span.end]
    }

    /// What `name`, written at `span` of `file`, names, locals aside (§3.5).
    fn lookup(&self, file: FileId, name: &str, span: Span) -> Option<Target<'a>> {
        self.resolved.lookup(self.program, file, name, span)
    }

    fn item(&mut self, pkg: &str, file: &LoadedFile, item: &Item) {
        match item {
            Item::Decl(decl) => {
                let resolved = self.resolved;
                match resolved.declared(file.id, pkg, &decl.name.name) {
                    Some(declared) if ptr::eq(declared.decl, decl) => {
                        self.decl(pkg, file, decl, declared);
                    }
                    _ => {}
                }
            }
            Item::Daemon(daemon) => {
                let mut cx = Cx {
                    file: file.id,
                    path: &file.path,
                    pkg,
                    locals: Locals::default(),
                    parent: String::new(),
                    holder: String::new(),
                    instance: None,
                };
                let settings = self.settings(&mut cx, Some(&daemon.body), &schema::daemon());
                self.out.daemon = Some(Daemon {
                    file: file.path.clone(),
                    line: self.line(file.id, daemon.span),
                    settings,
                });
            }
            // A test is run by `afk test`, and is no part of the program (§3.8).
            Item::Test(_) => {}
        }
    }

    /// Every installed companion (§16.1) and every installed provider whose manifest
    /// declares a config schema, by install name, with what its config file sets when
    /// there is a schema to read it against (§16.4).
    fn plugin_configs(&mut self) {
        let mut installed: Vec<_> = self.opts.installed.iter().collect();
        installed.sort_by(|a, b| a.name.cmp(&b.name));
        for plugin in installed {
            let schema = self
                .opts
                .schemas
                .plugin(&plugin.name)
                .and_then(|p| p.config.as_ref());
            let settings = match (self.program.plugin_configs.get(&plugin.name), schema) {
                (Some(file), Some(schema)) => {
                    match schema::file_settings(file, schema, self.opts.env) {
                        Ok(settings) => settings,
                        Err(diagnostic) => {
                            if let Some(id) = file.file {
                                self.diags.push(FileDiagnostic {
                                    file: id,
                                    diagnostic,
                                });
                            }
                            Settings::default()
                        }
                    }
                }
                _ => Settings::default(),
            };
            let config = PluginConfig {
                install: plugin.name.clone(),
                settings,
            };
            match (plugin.shape, schema) {
                (PluginShape::Companion, _) => self.out.companions.push(config),
                (PluginShape::Provider, Some(_)) => self.out.provider_configs.push(config),
                _ => {}
            }
        }
    }

    fn decl(&mut self, pkg: &str, file: &LoadedFile, decl: &ast::Decl, declared: &Declared<'_>) {
        let mut cx = Cx {
            file: file.id,
            path: &file.path,
            pkg,
            locals: Locals::default(),
            parent: declared.identity.clone(),
            holder: declared.identity.clone(),
            instance: None,
        };
        let origin = Origin {
            identity: declared.identity.clone(),
            package: pkg.to_owned(),
            file: file.path.clone(),
            line: self.line(file.id, decl.name.span),
        };
        match &decl.value {
            DeclValue::Const(_)
            | DeclValue::Struct(_)
            | DeclValue::Enum(_)
            | DeclValue::Alias(_) => {}
            DeclValue::Proc(proc) if !decl.type_params().is_empty() => {
                self.instances_of(file, decl, proc, &origin);
            }
            DeclValue::Proc(proc) => {
                let code = self.proc_code(&mut cx, proc, &origin.identity, origin.line);
                let tools = self.cards(file.id, decl);
                self.out.procs.push(Proc {
                    origin,
                    code,
                    tools,
                });
            }
            DeclValue::Def(def) => self.definition(&mut cx, decl, def, origin),
            DeclValue::StructBody(body) => self.struct_body_slots(&cx, body, &origin),
        }
    }

    /// Proc `decl`, which takes type parameters, declared as `origin` in `file`: one proc for
    /// each instance the checker made of it, under the instance's identity, its local
    /// definitions hoisted under the proc's own (§8.7). One with no instance builds none.
    fn instances_of(
        &mut self,
        file: &LoadedFile,
        decl: &ast::Decl,
        proc: &ast::Proc,
        origin: &Origin,
    ) {
        let made = self
            .generic
            .get(&(file.id, decl.name.span.start))
            .cloned()
            .unwrap_or_default();
        for index in made {
            let mut cx = Cx {
                file: file.id,
                path: &file.path,
                pkg: &origin.package,
                locals: Locals::default(),
                parent: origin.identity.clone(),
                holder: self.instances.built[index].identity.clone(),
                instance: Some(index),
            };
            let identity = self.instances.built[index].identity.clone();
            let code = self.proc_code(&mut cx, proc, &identity, origin.line);
            let origin = Origin {
                identity,
                ..origin.clone()
            };
            let tools = self.cards(file.id, decl);
            self.out.procs.push(Proc {
                origin,
                code,
                tools,
            });
        }
    }

    /// What proc `decl` of `file` is as an agent's tool, once for each set of parameters an
    /// `fn.partial` of it sets, as the checker found it (§9.8).
    fn cards(&self, file: FileId, decl: &ast::Decl) -> Vec<ProcTool> {
        self.proc_tools
            .get(&(file, decl.name.span))
            .cloned()
            .unwrap_or_default()
    }

    /// The procs the proc fields written in place in struct body `body`, declared as
    /// `origin`, are (§5.3): each under its [`slot_identity`], at its key's line.
    fn struct_body_slots(&mut self, cx: &Cx<'_>, body: &ast::StructBody, origin: &Origin) {
        for setting in &body.body.settings {
            let ast::SettingValue::Slot(slot) = &setting.value else {
                continue;
            };
            let identity = slot_identity(&origin.identity, &setting.key.name);
            self.taken.insert(identity.clone());
            let line = self.line(cx.file, setting.key.span);
            let mut inner = cx.hoist(identity.clone());
            let code = self.slot_code(&mut inner, slot, &setting.key.name, line);
            let origin = Origin {
                identity,
                line,
                ..origin.clone()
            };
            self.out.procs.push(Proc {
                origin,
                code,
                tools: Vec::new(),
            });
        }
    }

    /// A struct body's proc field's code, as a proc's (§5.3): its parameters positional, a
    /// `_` kept so the arguments after it keep their places.
    fn slot_code(&mut self, cx: &mut Cx<'_>, slot: &ast::Slot, key: &str, line: usize) -> Code {
        let params = slot
            .params
            .iter()
            .map(|param| Param {
                name: param.name.name.clone(),
                mutable: false,
                named_only: false,
                default: None,
            })
            .collect();
        cx.locals.extend(
            slot.params
                .iter()
                .filter(|param| param.name.name != "_")
                .map(|param| param.name.name.clone()),
        );
        let body = self.block(cx, &slot.body);
        Code {
            file: cx.path.to_path_buf(),
            name: key.to_owned(),
            line,
            params,
            slot_params: Vec::new(),
            passed_run: false,
            body,
        }
    }

    /// Definition `def` of `decl`, as `origin`.
    fn definition(
        &mut self,
        cx: &mut Cx<'_>,
        decl: &ast::Decl,
        def: &ast::Definition,
        origin: Origin,
    ) {
        let file = cx.file;
        let body = def.body.as_ref();
        match def.kind {
            DefKind::Queue => {
                let settings = self.settings(cx, body, &schema::queue());
                self.out.queues.push(Queue { origin, settings });
            }
            DefKind::Sandbox => {
                let settings = self.sandbox_settings(cx, body);
                self.out.sandboxes.push(Sandbox { origin, settings });
            }
            DefKind::Agent => {
                let Some(FoundKind { kind, schema }) = self.kind(file, decl, def) else {
                    return;
                };
                let (settings, tools) = self.agent_body(cx, body, &schema.settings);
                // Its tools are resolved once every proc is built.
                if let Some(tools) = tools {
                    self.declared.push(DeclaredTools {
                        agent: origin.identity.clone(),
                        file,
                        tools,
                    });
                }
                self.out.agents.push(Agent {
                    origin,
                    kind,
                    settings,
                    // An agent takes no reply type: each send names its own.
                    reply: None,
                    tools: Vec::new(),
                });
            }
            DefKind::Service => {
                let Some(FoundKind { kind, schema }) = self.kind(file, decl, def) else {
                    return;
                };
                let schema = schema::service(&schema);
                let settings = self.settings(cx, body, &schema);
                self.out.services.push(Service {
                    origin,
                    kind,
                    settings,
                });
            }
        }
    }

    /// The kind of agent or service `def`, which the checker found.
    fn kind(&mut self, file: FileId, decl: &ast::Decl, def: &ast::Definition) -> Option<FoundKind> {
        let found = def.arg.as_ref().and_then(|kind| {
            find_kind(self.resolved, self.opts.schemas, file, def.kind, kind).ok()
        });
        if found.is_none() {
            let what = def.kind.as_str();
            self.fault(
                file,
                decl.name.span,
                format!("{what} has no kind afkd knows"),
            );
        }
        found
    }

    /// A proc's code, named by its `identity`.
    fn proc_code(
        &mut self,
        cx: &mut Cx<'_>,
        proc: &ast::Proc,
        identity: &str,
        line: usize,
    ) -> Code {
        self.lowered(cx, proc, identity, line, proc.rets.len(), &[])
    }

    /// `proc`'s code, named by its `identity`, which returns `returns` values: the proc
    /// itself, or the one a proc written inline is lifted to (§6.4), whose return types may be
    /// read off the type it fits, and so are counted by the checker. Each of `copies` is a
    /// local of the code around the proc it reads, which the code takes as a named-only
    /// parameter after its own, and which it reads as a local.
    fn lowered(
        &mut self,
        cx: &mut Cx<'_>,
        proc: &ast::Proc,
        identity: &str,
        line: usize,
        returns: usize,
        copies: &[String],
    ) -> Code {
        let mut params: Vec<Param> = proc
            .params
            .iter()
            .map(|param| Param {
                name: param.name.name.clone(),
                mutable: param.mutable.is_some(),
                named_only: param.named_only.is_some(),
                default: param.default.as_ref().map(|default| self.fold(cx, default)),
            })
            .collect();
        params.extend(copies.iter().map(|name| Param {
            name: name.clone(),
            mutable: false,
            named_only: true,
            default: None,
        }));
        cx.locals.extend(copies.iter().cloned());
        cx.locals
            .extend(proc.params.iter().map(|param| param.name.name.clone()));
        let tail = match returns {
            1 => Tail::Return,
            _ => Tail::None,
        };
        let body = self.block_as(cx, &proc.body, tail);
        Code {
            file: cx.path.to_path_buf(),
            name: identity.to_owned(),
            line,
            params,
            slot_params: Vec::new(),
            passed_run: false,
            body,
        }
    }

    /// `body`'s settings, each shaped by its key in `schema`.
    fn settings(&mut self, cx: &mut Cx<'_>, body: Option<&ast::Body>, schema: &Schema) -> Settings {
        let entries = body
            .iter()
            .flat_map(|body| &body.settings)
            .filter_map(|setting| self.setting(cx, setting, schema))
            .collect();
        Settings { entries }
    }

    /// The settings an agent's block `body` gives it (§9.1), each shaped by its key in
    /// `schema`, and the tools its `tools` gives.
    fn agent_body(
        &mut self,
        cx: &mut Cx<'_>,
        body: Option<&ast::Body>,
        schema: &Schema,
    ) -> (Settings, Option<GivenTools>) {
        let mut entries = Vec::new();
        let mut tools = None;
        for setting in body.iter().flat_map(|body| &body.settings) {
            match &setting.value {
                ast::SettingValue::Expr(value) => {
                    if let Some(given) = self.tool_lists.get(&(cx.file, setting.key.span)) {
                        tools = Some(self.agent_tools(cx, value, given));
                    } else {
                        entries.extend(self.setting(cx, setting, schema));
                    }
                }
                _ => entries.extend(self.setting(cx, setting, schema)),
            }
        }
        (Settings { entries }, tools)
    }

    /// The tools of `value`, the `~tools` of an agent declared with `::` (§9.8), each proc
    /// folded at load to the one it names, with the type of its item: a list written in
    /// place, a block's lone item, or the items of a list given as a value. They are
    /// resolved by [`declared_tools`](Self::declared_tools) once every proc is built.
    fn agent_tools(
        &mut self,
        cx: &mut Cx<'_>,
        value: &ast::Expr,
        given: &ToolsGiven,
    ) -> GivenTools {
        let mut items = Vec::new();
        match given {
            ToolsGiven::Written(types) => {
                let written = match &value.unparen().kind {
                    ExprKind::List(written) => written.as_slice(),
                    _ => std::slice::from_ref(value),
                };
                for (item, ty) in written.iter().zip(types) {
                    let folded = self.fold(cx, item);
                    match name_local_procs(&self.hoisted, cx.file, folded) {
                        Some(proc) => items.push((proc, ty.clone())),
                        None => self.not_known(cx.file, item.span),
                    }
                }
            }
            ToolsGiven::Listed(ty) => {
                let folded = self.fold(cx, value);
                match name_local_procs(&self.hoisted, cx.file, folded) {
                    Some(Value::List(procs)) => {
                        items.extend(procs.into_iter().map(|proc| (proc, ty.clone())));
                    }
                    _ => self.not_known(cx.file, value.span),
                }
            }
        }
        GivenTools {
            span: value.span,
            items,
        }
    }

    /// The tools of the agents declared with `::`, once every proc is built (§9.8): each
    /// proc value is resolved against the cards of the proc it names, as the run resolves
    /// the tools of a call. A proc that is no tool, a std function, a composed value or two
    /// of one name is a load error with the words the run's fault has.
    fn declared_tools(&mut self) {
        for declared in std::mem::take(&mut self.declared) {
            let mut tools: Vec<Tool> = Vec::with_capacity(declared.tools.items.len());
            for (proc, ty) in &declared.tools.items {
                match self.declared_tool(proc, ty) {
                    Ok(tool) if tools.iter().any(|held| held.def.name == tool.def.name) => {
                        let message = two_tools_fault(&tool.def.name);
                        self.fault(declared.file, declared.tools.span, message);
                    }
                    Ok(tool) => tools.push(tool),
                    Err(message) => self.fault(declared.file, declared.tools.span, message),
                }
            }
            if let Some(agent) = self
                .out
                .agents
                .iter_mut()
                .find(|agent| agent.origin.identity == declared.agent)
            {
                agent.tools = tools;
            }
        }
    }

    /// The tool `proc`, an item of type `ty` of an agent's `~tools`, is; the text of what
    /// it falls short of otherwise.
    fn declared_tool(&self, proc: &Value, ty: &str) -> Result<Tool, String> {
        let (identity, bound) = match proc {
            Value::Proc(ProcRef::Named(identity)) => (identity, Vec::new()),
            Value::Bound(bound) => match &bound.proc {
                ProcRef::Named(identity) => {
                    let names = bound.values.iter().map(|(name, _)| name.clone());
                    (identity, names.collect())
                }
                ProcRef::Local(..) => return Err(by_name_fault(&proc.to_string(), ty)),
            },
            Value::Composed(_) => return Err(by_name_fault(&proc.to_string(), ty)),
            other => return Err(format!("tools takes procs, and {other} is no proc")),
        };
        if let Some((ns, name)) = consts::std_proc(identity) {
            return Err(std_function_fault(&format!("{ns}.{name}")));
        }
        let card = self
            .out
            .procs
            .iter()
            .find(|candidate| candidate.origin.identity == *identity)
            .and_then(|found| ProcTool::find(&found.tools, &bound));
        match card {
            Some(ProcTool { tool: Ok(def), .. }) => Ok(Tool {
                def: def.clone(),
                proc: proc.clone(),
            }),
            Some(ProcTool {
                tool: Err(text), ..
            }) => Err(text.clone()),
            None => Err(by_name_fault(&proc.to_string(), ty)),
        }
    }

    /// The tools of `value`, the `~tools` of a local's call that makes an agent or of a
    /// call to one, each proc evaluated as the call runs (§9.8), after the `at` arguments
    /// before it that are evaluated then too.
    fn made_tools(
        &mut self,
        cx: &mut Cx<'_>,
        value: &ast::Expr,
        at: usize,
        given: &ToolsGiven,
    ) -> ToolList {
        let items = match given {
            ToolsGiven::Written(types) => {
                let written = match &value.unparen().kind {
                    ExprKind::List(written) => written.as_slice(),
                    _ => &[],
                };
                let items = written.iter().zip(types).map(|(item, ty)| ToolItem {
                    proc: self.expr(cx, item),
                    ty: ty.clone(),
                });
                ToolItems::Written(items.collect())
            }
            ToolsGiven::Listed(ty) => ToolItems::Listed {
                list: Box::new(self.expr(cx, value)),
                ty: ty.clone(),
            },
        };
        ToolList { at, items }
    }

    /// `setting`, shaped by its key in `schema`; `None` for a key it has not, reported.
    fn setting(
        &mut self,
        cx: &mut Cx<'_>,
        setting: &ast::Setting,
        schema: &Schema,
    ) -> Option<Setting> {
        let line = self.line(cx.file, setting.key.span);
        let Some(key) = schema.key(&setting.key.name) else {
            let name = &setting.key.name;
            self.fault(
                cx.file,
                setting.key.span,
                format!("unknown setting \"{name}\""),
            );
            return None;
        };
        let value = match (&key.ty, &setting.value) {
            (ValueType::Slot(sig), ast::SettingValue::Expr(expr)) => {
                let passed_run = matches!(sig.timing, Timing::Run | Timing::PostRun);
                self.named_slot(cx, &setting.key.name, passed_run, expr)
            }
            (ty, value) => self.setting_value(cx, &setting.key.name, ty, value, line),
        };
        Some(Setting {
            key: setting.key.name.clone(),
            value,
            line,
        })
    }

    /// Slot `key` of the service `cx` is in, written as the name of a proc `expr`
    /// (§12.6): recorded for [`named_slots`](Self::named_slots), which fills in the
    /// code this leaves empty.
    fn named_slot(
        &mut self,
        cx: &mut Cx<'_>,
        key: &str,
        passed_run: bool,
        expr: &ast::Expr,
    ) -> SettingValue {
        if let Value::Proc(ProcRef::Named(proc)) = self.fold(cx, expr) {
            self.named.push(NamedSlot {
                service: cx.parent.clone(),
                key: key.to_owned(),
                proc,
                passed_run,
                file: cx.file,
                span: expr.span,
            });
        } else {
            let text = self.text(cx.file, expr.span);
            self.fault(cx.file, expr.span, format!("{text} names no proc"));
        }
        SettingValue::Code(Code {
            file: cx.path.to_path_buf(),
            name: key.to_owned(),
            line: self.line(cx.file, expr.span),
            params: Vec::new(),
            slot_params: Vec::new(),
            passed_run,
            body: Block::default(),
        })
    }

    /// Gives each service slot written as a proc's name that proc's code, run as a slot
    /// written in place with its body (§12.6): the proc's parameters are the slot's, in
    /// the order its kind passes them.
    fn named_slots(&mut self) {
        for named in std::mem::take(&mut self.named) {
            let code = self
                .out
                .procs
                .iter()
                .find(|proc| proc.origin.identity == named.proc)
                .map(|proc| Code {
                    file: proc.code.file.clone(),
                    name: named.key.clone(),
                    line: proc.code.line,
                    params: Vec::new(),
                    slot_params: proc
                        .code
                        .params
                        .iter()
                        .map(|param| (param.name != "_").then(|| param.name.clone()))
                        .collect(),
                    passed_run: named.passed_run,
                    body: proc.code.body.clone(),
                });
            let entry = self
                .out
                .services
                .iter_mut()
                .find(|service| service.origin.identity == named.service)
                .and_then(|service| {
                    service
                        .settings
                        .entries
                        .iter_mut()
                        .find(|setting| setting.key == named.key)
                });
            if let (Some(code), Some(entry)) = (code, entry) {
                entry.value = SettingValue::Code(code);
                continue;
            }
            let text = self.text(named.file, named.span);
            self.fault(named.file, named.span, format!("proc {text} was not built"));
        }
    }

    /// A sandbox's settings (§10.1), a listed `run.scratch_dir` dropped from its binds:
    /// every sandbox binds the scratch dir.
    fn sandbox_settings(&mut self, cx: &mut Cx<'_>, body: Option<&ast::Body>) -> Settings {
        let schema = schema::sandbox();
        let mut entries = Vec::new();
        for setting in body.iter().flat_map(|body| &body.settings) {
            let binds = match (setting.key.name.as_str(), &setting.value) {
                (
                    "read_write" | "read_only",
                    ast::SettingValue::Expr(ast::Expr {
                        kind: ExprKind::List(items),
                        ..
                    }),
                ) => items.as_slice(),
                // A lone scratch dir binds nothing more; any other lone path is the
                // list of it, as `typed` shapes it.
                ("read_write" | "read_only", ast::SettingValue::Expr(value))
                    if listed_scratch(value) =>
                {
                    std::slice::from_ref(value)
                }
                _ => {
                    entries.extend(self.setting(cx, setting, &schema));
                    continue;
                }
            };
            let paths = binds
                .iter()
                .filter(|item| !listed_scratch(item))
                .map(|item| self.fold(cx, item))
                .collect();
            entries.push(Setting {
                key: setting.key.name.clone(),
                value: SettingValue::Value(Value::List(paths)),
                line: self.line(cx.file, setting.key.span),
            });
        }
        Settings { entries }
    }

    fn setting_value(
        &mut self,
        cx: &mut Cx<'_>,
        key: &str,
        ty: &ValueType,
        value: &ast::SettingValue,
        line: usize,
    ) -> SettingValue {
        match (ty, value) {
            (ValueType::Slot(sig) | ValueType::Proc(sig, _), ast::SettingValue::Slot(slot)) => {
                let slot_params: Vec<Option<String>> = slot
                    .params
                    .iter()
                    .map(|param| (param.name.name != "_").then(|| param.name.name.clone()))
                    .collect();
                let mark = cx.locals.len();
                cx.locals.extend(slot_params.iter().flatten().cloned());
                // A proc written inline in it is named for the slot (§6.4), and so is each local
                // definition it holds (§4.4).
                let identity = slot_identity(&cx.parent, key);
                let holder = std::mem::replace(&mut cx.holder, identity.clone());
                let parent = std::mem::replace(&mut cx.parent, identity);
                let body = self.block(cx, &slot.body);
                cx.parent = parent;
                cx.holder = holder;
                cx.leave(mark);
                SettingValue::Code(Code {
                    file: cx.path.to_path_buf(),
                    name: key.to_owned(),
                    line,
                    params: Vec::new(),
                    slot_params,
                    passed_run: matches!(sig.timing, Timing::Run | Timing::PostRun),
                    body,
                })
            }
            (ValueType::Map(..), ast::SettingValue::Block(block)) if block.stmts.is_empty() => {
                SettingValue::Value(Value::Map(Entries::new()))
            }
            (_, ast::SettingValue::Jitter { lo, hi, .. }) => {
                SettingValue::Jitter(self.fold(cx, lo), self.fold(cx, hi))
            }
            (ty, ast::SettingValue::Expr(expr)) => self.typed(cx, ty, expr),
            (_, value) => {
                self.not_known(cx.file, value.span());
                SettingValue::Value(poisoned())
            }
        }
    }

    /// `expr`, a setting's value or an item of one, as a key of type `ty` takes it: a
    /// bare word stays a word where `ty` takes one (§5.2, §17.1), an
    /// optional key's value is read as the type it holds, a map literal of words holds each
    /// word as its name, any other value of an enum is folded to the member it is, a sandbox
    /// or queue is a reference, an `instances` form is its form, and anything else is
    /// evaluated.
    fn typed(&mut self, cx: &mut Cx<'_>, ty: &ValueType, expr: &ast::Expr) -> SettingValue {
        // A bare word is a word. A key that takes a value or words, such as a
        // monthly `day`, reads only a written one so: a quoted word, a constant holding it or
        // an `env.get(…)` reading it is a string (§13.4).
        if let Some(word) = schema::setting_word(ty, expr) {
            return SettingValue::Word(word.to_owned());
        }
        match (ty, &expr.kind) {
            // Read only as written, as a word is: a quoted "n(3)", a constant holding one or
            // an `env.get(…)` reading one is no form, though each count in a form may be a
            // constant (§12.5).
            (ValueType::Instances, _) => self.instances(cx, expr),
            (ValueType::Optional(inner, _), _) => self.typed(cx, inner, expr),
            (ValueType::List(item), ExprKind::List(items)) if takes_words(item) => {
                SettingValue::List(items.iter().map(|i| self.typed(cx, item, i)).collect())
            }
            // A lone item is a list of one; a value that already is a list is that list.
            (ValueType::List(item), kind) if !matches!(kind, ExprKind::List(_)) => {
                match schema::setting_word(item, expr) {
                    Some(word) => SettingValue::List(vec![SettingValue::Word(word.to_owned())]),
                    None => schema::lone_value(item, self.fold(cx, expr)),
                }
            }
            (ValueType::Map(item, _), ExprKind::Map(entries)) if takes_words(item) => {
                // Fold every entry, so each fault in the map is reported.
                let mut map = Vec::with_capacity(entries.len());
                let mut ok = true;
                for entry in entries {
                    let value = match schema::setting_word(item, &entry.value) {
                        Some(word) => Some(Value::Str(word.to_owned())),
                        None => self.fold_value(cx, &entry.value),
                    };
                    match value {
                        Some(value) => map.push((entry.key.name.clone(), value)),
                        None => ok = false,
                    }
                }
                SettingValue::Value(if ok {
                    Value::Map(Entries::first_wins(map))
                } else {
                    poisoned()
                })
            }
            // A member in full, a constant or a call at load: the member's word.
            (ValueType::Enum(_) | ValueType::DeclaredEnum(_), _) => {
                schema::shaped(ty, self.fold(cx, expr))
            }
            (ValueType::Queue, ExprKind::Call { callee, args }) => {
                let Expr::Def(lane) = self.expr(cx, callee) else {
                    self.not_known(cx.file, callee.span);
                    return SettingValue::Value(poisoned());
                };
                // A clean check leaves only named arguments.
                let place = args
                    .iter()
                    .filter_map(|arg| {
                        let name = arg.name.as_ref()?.name.clone();
                        Some((name, self.fold(cx, &arg.value)))
                    })
                    .collect();
                SettingValue::Place(lane, place)
            }
            (ValueType::Sandbox | ValueType::Queue, _) => {
                if let Expr::Def(def) = self.expr(cx, expr) {
                    SettingValue::Ref(def)
                } else {
                    self.not_known(cx.file, expr.span);
                    SettingValue::Value(poisoned())
                }
            }
            _ => SettingValue::Value(self.fold(cx, expr)),
        }
    }

    /// `expr`, a service's `instances` value, as the form it is written in, its count or
    /// list folded at load (§12.5); nothing is built where one does not fold, which is
    /// reported.
    fn instances(&mut self, cx: &mut Cx<'_>, expr: &ast::Expr) -> SettingValue {
        let instances = match schema::instances_form(expr) {
            Some(InstancesForm::On(entries)) => entries
                .iter()
                .map(|entry| {
                    let copies = self.copies(cx, &schema::on_entry(&entry.value)?)?;
                    Some(MachinePattern {
                        pattern: entry.key.name.clone(),
                        copies,
                    })
                })
                .collect::<Option<Vec<_>>>()
                .map(Instances::On),
            Some(form) => self.copies(cx, &form).map(Instances::Copies),
            None => {
                self.not_known(cx.file, expr.span);
                None
            }
        };
        instances.map_or_else(|| SettingValue::Value(poisoned()), SettingValue::Instances)
    }

    /// The copies `form`, `n(N)` or `each(LIST)`, asks for, folded at load; `None` for any
    /// other form and where it does not fold, which is reported.
    fn copies(&mut self, cx: &mut Cx<'_>, form: &InstancesForm<'_>) -> Option<Copies> {
        match *form {
            InstancesForm::N(count) => self.pool_count(cx, count).map(Copies::N),
            InstancesForm::Each(list) => {
                let Value::List(items) = self.fold_value(cx, list)? else {
                    self.not_known(cx.file, list.span);
                    return None;
                };
                let strings = items
                    .into_iter()
                    .map(|item| match item {
                        Value::Str(text) => Some(text),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>();
                if strings.is_none() {
                    self.not_known(cx.file, list.span);
                }
                strings.map(Copies::Each)
            }
            InstancesForm::On(_) => None,
        }
    }

    /// `count`, the count of a pool, folded at load; `None` where it does not fold, which is
    /// reported.
    fn pool_count(&mut self, cx: &mut Cx<'_>, count: &ast::Expr) -> Option<usize> {
        let value = self.fold_value(cx, count)?;
        let copies = match value {
            Value::Int(n) => usize::try_from(n).ok(),
            _ => None,
        };
        if copies.is_none() {
            self.not_known(cx.file, count.span);
        }
        copies
    }

    /// `expr`'s value at load, a fault reported.
    fn fold(&mut self, cx: &mut Cx<'_>, expr: &ast::Expr) -> Value {
        self.fold_value(cx, expr).unwrap_or_else(poisoned)
    }

    /// `expr`'s value at load; `None` for a fault, which is reported. Each plugin struct's
    /// secret field it holds is one every run masks (§16.3).
    fn fold_value(&mut self, cx: &mut Cx<'_>, expr: &ast::Expr) -> Option<Value> {
        let value = self.fold_unmasked(cx, expr)?;
        schema::secrets_in(&value, self.opts.schemas, &mut self.out.secrets);
        Some(value)
    }

    /// [`fold_value`](Self::fold_value), the secrets it holds left to the caller.
    fn fold_unmasked(&mut self, cx: &mut Cx<'_>, expr: &ast::Expr) -> Option<Value> {
        let file = cx.file;
        let value = match &expr.kind {
            ExprKind::Int(value) => Value::Int(*value),
            ExprKind::Float(value) => Value::Float(*value),
            ExprKind::Duration { value, unit } => Value::Duration(unit.literal_millis(*value)),
            ExprKind::Bool(value) => Value::Bool(*value),
            ExprKind::Nil => Value::Nil,
            // A bare word the checker typed as a member of the enum its place expects.
            ExprKind::Name(_) if self.member_words.contains_key(&(file, expr.span)) => {
                Value::Str(self.member_words[&(file, expr.span)].clone())
            }
            ExprKind::Str(lit) => self.fold_str(cx, lit)?,
            ExprKind::List(items) => {
                let items: Vec<Option<Value>> =
                    items.iter().map(|item| self.fold_value(cx, item)).collect();
                Value::List(items.into_iter().collect::<Option<_>>()?)
            }
            ExprKind::Map(entries) => {
                let mut map = Vec::with_capacity(entries.len());
                let mut ok = true;
                for entry in entries {
                    match self.fold_value(cx, &entry.value) {
                        Some(value) => map.push((entry.key.name.clone(), value)),
                        None => ok = false,
                    }
                }
                ok.then(|| Value::Map(Entries::first_wins(map)))?
            }
            ExprKind::StructLit { name, fields, .. } => {
                self.fold_struct(cx, expr.span, name, fields)?
            }
            ExprKind::Paren(inner) => return self.fold_value(cx, inner),
            ExprKind::Unary { op, operand } => {
                let value = self.fold_value(cx, operand)?;
                self.applied(file, expr.span, apply_unary(*op, value))?
            }
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => {
                let left = self.fold_value(cx, lhs);
                let Some(reason) = rhs.fail_call() else {
                    // Both sides are evaluated, as a constant's are.
                    let right = self.fold_value(cx, rhs);
                    return Some(coalesced(left?, right?));
                };
                // A `fail(…)` runs only when the left side gives no value, and fails the load
                // there (§5.2). Its reason is evaluated whatever the left side gives, as a
                // constant's is.
                let folded = reason.map(|reason| self.fold_value(cx, reason));
                let kept = coalesce_left(left?);
                let reason = match &folded {
                    None => Some("failed"),
                    Some(Some(Value::Str(text))) => Some(text.as_str()),
                    // A reason that did not fold was reported.
                    Some(_) => None,
                };
                if let (None, Some(reason)) = (&kept, reason) {
                    let diagnostic = consts::fallback_failed(strip_parens(rhs).span, reason);
                    self.diags.push(FileDiagnostic { file, diagnostic });
                }
                kept?
            }
            ExprKind::Binary { op, lhs, rhs, .. } => {
                let (lhs, rhs) = (self.fold_value(cx, lhs), self.fold_value(cx, rhs));
                self.applied(file, expr.span, apply_binary(*op, lhs?, rhs?))?
            }
            ExprKind::Name(_) | ExprKind::Field { .. } | ExprKind::Index { .. } => {
                let built = self.expr(cx, expr);
                self.settle(file, expr.span, built)?
            }
            // `env.get(…)` reads when it is evaluated, which in a setting is at load.
            ExprKind::Call { callee, args } if self.is_std(cx, callee, "env", "get") => {
                let built = self.call(cx, callee, args);
                self.settle(file, expr.span, built)?
            }
            // A call the resolver ran at load gave this.
            ExprKind::Call { .. } if self.resolved.load_calls.contains_key(&(file, expr.span)) => {
                self.load_call(cx, expr.span)?
            }
            // An `fn.partial` of load-time values is one (§8.6), as an agent's `~tools`
            // holds it.
            ExprKind::Call { callee, args } if self.is_std(cx, callee, "fn", "partial") => {
                let (first, rest) = args.split_first()?;
                let Value::Proc(proc) = self.fold_value(cx, &first.value)? else {
                    self.not_known(file, first.value.span);
                    return None;
                };
                let values: Vec<Option<(String, Value)>> = rest
                    .iter()
                    .map(|arg| {
                        let value = self.fold_value(cx, &arg.value);
                        Some((arg.name.as_ref()?.name.clone(), value?))
                    })
                    .collect();
                Value::Bound(Box::new(BoundProc {
                    proc,
                    values: Entries::first_wins(values.into_iter().collect::<Option<_>>()?),
                }))
            }
            ExprKind::Call { callee, args }
                if self.member_calls.contains_key(&(file, callee.span)) =>
            {
                let name = self.member_calls[&(file, callee.span)].clone();
                let values: Vec<Option<Value>> = args
                    .iter()
                    .map(|arg| self.fold_value(cx, &arg.value))
                    .collect();
                Value::Member {
                    name,
                    values: values.into_iter().collect::<Option<_>>()?,
                }
            }
            ExprKind::SelfRef
            | ExprKind::Call { .. }
            | ExprKind::Ask(_)
            | ExprKind::Shell(_)
            | ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_)
            | ExprKind::Proc(_)
            | ExprKind::Type(_)
            | ExprKind::Types(_)
            | ExprKind::Error => {
                self.not_known(file, expr.span);
                return None;
            }
        };
        Some(value)
    }

    /// A struct literal's value at load: its fields, under the struct's identity, and for a
    /// plugin's struct each field it leaves out its default (§16.3).
    fn fold_struct(
        &mut self,
        cx: &mut Cx<'_>,
        span: Span,
        name: &QName,
        fields: &[FieldInit],
    ) -> Option<Value> {
        if let Some(of) = self.plugin_struct(cx.file, name) {
            let mut written = Vec::with_capacity(fields.len());
            for field in fields {
                written.push((field.name.name.clone(), self.fold_value(cx, &field.value)?));
            }
            let filled = of.filled(written.into_iter().collect());
            if filled.is_none() {
                self.not_known(cx.file, span);
            }
            return filled;
        }
        let resolved = self.resolved;
        let struct_decl = resolved
            .decl_named(self.program, cx.file, name)
            .filter(|(_, decl)| matches!(decl.value, DeclValue::Struct(_)));
        let Some((pkg, decl)) = struct_decl else {
            self.not_known(cx.file, span);
            return None;
        };
        let mut values = Vec::with_capacity(fields.len());
        let mut ok = true;
        for field in fields {
            match self.fold_value(cx, &field.value) {
                Some(value) => values.push((field.name.name.clone(), value)),
                None => ok = false,
            }
        }
        values.extend(self.left_out(cx.file, span, name, fields));
        ok.then(|| Value::Struct {
            name: identity(pkg, &decl.name.name),
            fields: values.into_iter().collect(),
        })
    }

    /// A config's own struct literal in code: a map of its fields, each one it leaves out
    /// holding its default, or `nil` for a `T?` (§2.5).
    fn struct_lit(
        &mut self,
        cx: &mut Cx<'_>,
        span: Span,
        name: &QName,
        fields: &[FieldInit],
    ) -> Expr {
        let mut entries: Vec<(String, Expr)> = fields
            .iter()
            .map(|field| (field.name.name.clone(), self.expr(cx, &field.value)))
            .collect();
        let left_out = self.left_out(cx.file, span, name, fields);
        entries.extend(
            left_out
                .into_iter()
                .map(|(name, value)| (name, Expr::Value(value))),
        );
        Expr::Map(entries)
    }

    /// The fields a struct literal of `name`, written in `file` with `written`, leaves
    /// out, each with the value it holds (§2.5): its default, or `nil` for a `T?`. A
    /// default that has no value is [`poisoned`]: it was reported where it is declared. A
    /// local struct's default names each local proc it holds by its hidden identity, as a
    /// local constant's value does; one that cannot be named, or a proc with type
    /// parameters built for no type, is reported at the literal at `span`.
    fn left_out(
        &mut self,
        file: FileId,
        span: Span,
        name: &QName,
        written: &[FieldInit],
    ) -> Vec<(String, Value)> {
        let resolved = self.resolved;
        let Some((pkg, decl)) = resolved.decl_named(self.program, file, name) else {
            return Vec::new();
        };
        let DeclValue::Struct(of) = &decl.value else {
            return Vec::new();
        };
        let declared_in = resolved.local(file, decl).map_or(file, |local| local.file);
        let mut left_out = Vec::new();
        for (index, field) in of.fields.iter().enumerate() {
            if !field.may_be_left_out() || written.iter().any(|w| w.name.name == field.name.name) {
                continue;
            }
            let value = if field.default.is_some() {
                match resolved.struct_default(file, pkg, decl, index) {
                    Some(default) if !self.unbuilt(file, span, default) => {
                        let named = name_local_procs(&self.hoisted, declared_in, default.clone());
                        named.unwrap_or_else(|| {
                            self.not_known(file, span);
                            poisoned()
                        })
                    }
                    _ => poisoned(),
                }
            } else {
                Value::Nil
            };
            left_out.push((field.name.name.clone(), value));
        }
        left_out
    }

    /// An operator's result at `span`, a fault reported.
    fn applied(
        &mut self,
        file: FileId,
        span: Span,
        result: Result<Option<Value>, OpFault>,
    ) -> Option<Value> {
        match result {
            Ok(Some(value)) => Some(value),
            // Operands of the wrong types, which the checker reports.
            Ok(None) => {
                self.not_known(file, span);
                None
            }
            Err(fault) => {
                self.fault(file, span, fault.message());
                None
            }
        }
    }

    /// A string's value: its interpolations folded into its text (§2.6).
    fn fold_str(&mut self, cx: &mut Cx<'_>, lit: &StrLit) -> Option<Value> {
        let mut text = String::new();
        let mut ok = true;
        for part in &lit.parts {
            match part {
                StrPart::Text(part) => text.push_str(part),
                StrPart::Interp(inner) => match self.fold_value(cx, inner) {
                    Some(value) => {
                        if let Some(part) = value.interp_text() {
                            text.push_str(&part);
                        } else {
                            self.not_known(cx.file, inner.span);
                            ok = false;
                        }
                    }
                    None => ok = false,
                },
            }
        }
        ok.then_some(Value::Str(text))
    }

    /// What a name, a field chain or an index at `span`, built as `built`, is at load
    /// (§6.5). A literal path off a constant is folded already, so a key or index missing
    /// here is one read at run time: `nil`.
    fn settle(&mut self, file: FileId, span: Span, built: Expr) -> Option<Value> {
        let value = match built {
            Expr::Value(value) => value,
            Expr::Field { base, name } => match self.settle(file, span, *base)? {
                Value::Map(mut entries) => entries.remove(&name).unwrap_or(Value::Nil),
                // A struct has every field, which the checker saw to.
                Value::Struct { mut fields, .. } => {
                    if let Some(value) = fields.remove(&name) {
                        value
                    } else {
                        self.not_known(file, span);
                        return None;
                    }
                }
                _ => {
                    self.not_known(file, span);
                    return None;
                }
            },
            Expr::Index { base, index } => {
                let base = self.settle(file, span, *base)?;
                let index = self.settle(file, span, *index)?;
                match (base, index) {
                    // A literal index off a constant was folded already, so an index out
                    // of range here is one read at run time: `nil`.
                    (Value::List(items), Value::Int(at)) => usize::try_from(at)
                        .ok()
                        .and_then(|i| items.get(i))
                        .map_or(Value::Nil, Clone::clone),
                    (Value::Map(mut entries), Value::Str(key)) => {
                        entries.remove(&key).unwrap_or(Value::Nil)
                    }
                    _ => {
                        self.not_known(file, span);
                        return None;
                    }
                }
            }
            // `env.get(name)` is a `str?`: unset is `nil`.
            Expr::EnvGet(name) => {
                if let Value::Str(name) = self.settle(file, span, *name)? {
                    (self.opts.env)(&name).map_or(Value::Nil, Value::Str)
                } else {
                    self.not_known(file, span);
                    return None;
                }
            }
            _ => {
                self.not_known(file, span);
                return None;
            }
        };
        Some(value)
    }

    /// Reports `key`, a literal key, missing from the constant map read as the text at
    /// `base`, whose keys are `keys`, in the constant evaluator's words.
    fn missing_key(&mut self, file: FileId, base: Span, span: Span, key: &str, keys: &[&str]) {
        let shown = self.text(file, base);
        self.diags.push(FileDiagnostic {
            file,
            diagnostic: consts::missing_key(shown, span, key, keys),
        });
    }

    fn block(&mut self, cx: &mut Cx<'_>, block: &ast::Block) -> Block {
        self.block_as(cx, block, Tail::None)
    }

    /// A block, its last statement lowered as `tail` says.
    fn block_as(&mut self, cx: &mut Cx<'_>, block: &ast::Block, tail: Tail) -> Block {
        let mark = cx.locals.len();
        let hoisted = self.hoist(cx, block);
        let last = block.stmts.len().saturating_sub(1);
        let stmts = block
            .stmts
            .iter()
            .enumerate()
            .filter_map(|(i, stmt)| match tail {
                Tail::Value if i == last => self.tail(cx, stmt),
                Tail::Return if i == last => self.tail(cx, stmt).map(|stmt| match stmt.kind {
                    StmtKind::Expr(value) => Stmt {
                        kind: StmtKind::Return(vec![value]),
                        line: stmt.line,
                    },
                    _ => stmt,
                }),
                _ => self.stmt(cx, stmt),
            })
            .collect();
        cx.leave(mark);
        for at in hoisted {
            self.hoisted.pop(cx.file, at);
        }
        Block { stmts }
    }

    /// Hoists `block`'s local agents, sandboxes and procs (§4.4): each is named first,
    /// so any of them may name another, then built as a top-level one is. Returns where
    /// each one's name starts, for the block to drop them as it is left.
    fn hoist(&mut self, cx: &Cx<'_>, block: &ast::Block) -> Vec<usize> {
        let resolved = self.resolved;
        let decls: Vec<&ast::Decl> = block
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                ast::StmtKind::Decl(decl) => Some(&**decl),
                _ => None,
            })
            .filter(|decl| resolved.local(cx.file, decl).is_some())
            .filter(|decl| matches!(decl.value, DeclValue::Def(_) | DeclValue::Proc(_)))
            .collect();
        // In a later instance of a proc that takes type parameters, each was built with the
        // first under the same identity (§8.7), and is only named here.
        let mut fresh = Vec::with_capacity(decls.len());
        for &decl in &decls {
            let at = (cx.file, decl.name.span.start);
            if let Some(identity) = self.built_locals.get(&at) {
                self.hoisted.push(cx.file, at.1, identity.clone());
                continue;
            }
            let identity = self.local_identity(cx, &decl.name);
            if cx.instance.is_some() {
                self.built_locals.insert(at, identity.clone());
            }
            self.hoisted.push(cx.file, at.1, identity);
            fresh.push(decl);
        }
        for decl in fresh {
            let identity = self.hoisted(cx, decl).unwrap_or_default().to_owned();
            let origin = Origin {
                identity: identity.clone(),
                package: cx.pkg.to_owned(),
                file: cx.path.to_path_buf(),
                line: self.line(cx.file, decl.name.span),
            };
            let mut inner = cx.hoist(identity);
            match &decl.value {
                DeclValue::Proc(proc) => {
                    let code = self.proc_code(&mut inner, proc, &origin.identity, origin.line);
                    let tools = self.cards(cx.file, decl);
                    self.out.procs.push(Proc {
                        origin,
                        code,
                        tools,
                    });
                }
                DeclValue::Def(def) => self.definition(&mut inner, decl, def, origin),
                // A settings body is never local, which the resolver reports.
                DeclValue::Const(_)
                | DeclValue::Struct(_)
                | DeclValue::Enum(_)
                | DeclValue::StructBody(_)
                | DeclValue::Alias(_) => {}
            }
        }
        decls.iter().map(|decl| decl.name.span.start).collect()
    }

    /// The call `value` that makes local agent `name` (§9.1): its agent, under a hidden
    /// identity named as a local definition's is, by its owner and slot (§4.4), with the
    /// arguments known at load as its settings, kept for the router to build its kind's
    /// worker by. A definition when every argument is known at load; else the call, which
    /// sets the others over that agent each time it runs.
    fn made_agent(&mut self, cx: &mut Cx<'_>, name: &ast::Ident, value: &ast::Expr) -> Expr {
        let file = cx.file;
        let made = ast::agent_callee(value.unparen());
        let found = made.as_ref().and_then(|made| {
            find_kind(
                self.resolved,
                self.opts.schemas,
                file,
                DefKind::Agent,
                &made.kind_name(),
            )
            .ok()
        });
        let (Some(made), Some(FoundKind { kind, schema })) = (made, found) else {
            self.fault(file, name.span, "agent has no kind afkd knows");
            return Expr::Value(Value::Nil);
        };
        // A later instance of a proc that takes type parameters makes the agent the first
        // made, under its identity (§8.7).
        let at = (file, name.span.start);
        let built = self.built_locals.get(&at).cloned();
        let identity = if let Some(identity) = &built {
            identity.clone()
        } else {
            let identity = self.local_identity(cx, name);
            if cx.instance.is_some() {
                self.built_locals.insert(at, identity.clone());
            }
            identity
        };
        let mut entries = Vec::new();
        let mut args = Vec::new();
        let mut tools = None;
        for arg in made.args {
            let Some(key_name) = &arg.name else {
                self.fault(file, arg.span, "an agent's settings are passed by name");
                continue;
            };
            if let Some(given) = self.tool_lists.get(&(file, key_name.span)) {
                tools = Some(self.made_tools(cx, &arg.value, args.len(), given));
                continue;
            }
            let line = self.line(file, key_name.span);
            let Some(key) = schema.settings.key(&key_name.name) else {
                let shown = &key_name.name;
                self.fault(file, key_name.span, format!("unknown setting \"{shown}\""));
                continue;
            };
            match self.expr(cx, &arg.value) {
                Expr::Value(value) => entries.push(Setting {
                    key: key_name.name.clone(),
                    value: schema::shaped(&key.ty, value),
                    line,
                }),
                value => args.push(MadeArg {
                    key: key_name.name.clone(),
                    line,
                    value,
                    word: matches!(key.ty, ValueType::Enum(_) | ValueType::DeclaredEnum(_)),
                }),
            }
        }
        let agent = Agent {
            origin: Origin {
                identity: identity.clone(),
                package: cx.pkg.to_owned(),
                file: cx.path.to_path_buf(),
                line: self.line(file, name.span),
            },
            kind,
            settings: Settings { entries },
            reply: None,
            tools: Vec::new(),
        };
        if built.is_none() {
            self.out.agents.push(agent.clone());
        }
        if args.is_empty() && tools.is_none() {
            Expr::Def(DefRef {
                kind: DefKind::Agent,
                identity,
            })
        } else {
            Expr::Agent(Box::new(MadeAgent {
                base: agent,
                args,
                tools,
            }))
        }
    }

    /// The hidden identity of local definition `name` where `cx` is (§4.4):
    /// `<parent>::<name>`, named by the owner and slot whose code holds it and by no number.
    /// A second of the same name under one parent is an error at its name, which cites where
    /// the first was given.
    fn local_identity(&mut self, cx: &Cx<'_>, name: &ast::Ident) -> String {
        let identity = format!("{}::{}", cx.parent, name.name);
        if let Some(&(first_file, first_span)) = self.local_sites.get(&identity) {
            let note = format!("first declared here {}", self.at(first_file, first_span));
            self.diags.push(FileDiagnostic {
                file: cx.file,
                diagnostic: Diagnostic::error(
                    name.span,
                    format!(
                        "\"{}\" is declared twice in {}",
                        name.name,
                        written_owner(&cx.parent)
                    ),
                )
                .note(note)
                .hint("rename one of them, or delete one"),
            });
        } else {
            self.local_sites
                .insert(identity.clone(), (cx.file, name.span));
        }
        self.taken.insert(identity.clone());
        identity
    }

    /// A proc written inline (§6.4), lifted to a hidden proc of the program named
    /// `<holder>::proc@<line>`, then `#2`, `#3`… for a second on one line, which takes each
    /// local it copies as a named-only parameter after its own. The value is the proc, bound
    /// to the copies' values when it is evaluated, if it has any.
    fn inline_proc(&mut self, cx: &Cx<'_>, proc: &ast::Proc) -> Expr {
        let line = self.line(cx.file, proc.span);
        let identity = self.numbered(&format!("{}::proc@{line}", cx.holder));
        let key = (cx.file, proc.span);
        let copies = self.resolved.copies.get(&key).cloned().unwrap_or_default();
        let returns = self.inline_returns.get(&key).copied().unwrap_or_default();
        let mut inner = cx.inline(identity.clone());
        let code = self.lowered(&mut inner, proc, &identity, line, returns, &copies);
        let origin = Origin {
            identity: identity.clone(),
            package: cx.pkg.to_owned(),
            file: cx.path.to_path_buf(),
            line,
        };
        self.out.procs.push(Proc {
            origin,
            code,
            tools: Vec::new(),
        });
        Expr::Inline {
            proc: identity,
            copies,
        }
    }

    /// `base`, then `base#2`, `base#3`… after one already given out, as a new identity: a
    /// proc written inline is named by its line, which a second on one line shares.
    fn numbered(&mut self, base: &str) -> String {
        let mut identity = base.to_owned();
        let mut n = 1;
        while self.taken.contains(&identity) {
            n += 1;
            identity = format!("{base}#{n}");
        }
        self.taken.insert(identity.clone());
        identity
    }

    /// The hidden identity of local definition `decl`, when it is hoisted where `cx` is.
    fn hoisted(&self, cx: &Cx<'_>, decl: &ast::Decl) -> Option<&str> {
        self.hoisted.get(cx.file, decl.name.span.start)
    }

    /// A statement; `None` for a local definition, which builds none.
    fn stmt(&mut self, cx: &mut Cx<'_>, stmt: &ast::Stmt) -> Option<Stmt> {
        let kind = match &stmt.kind {
            ast::StmtKind::Let { name, value, .. } => {
                let value = if self.made_agents.contains_key(&(cx.file, name.span)) {
                    self.made_agent(cx, name, value)
                } else {
                    self.expr(cx, value)
                };
                cx.locals.push(name.name.clone());
                StmtKind::Let {
                    name: name.name.clone(),
                    value,
                }
            }
            ast::StmtKind::LetMany { names, value } => {
                let value = self.expr(cx, value);
                let names = names
                    .iter()
                    .map(|bound| (bound.name.name != "_").then(|| bound.name.name.clone()))
                    .collect::<Vec<_>>();
                cx.locals.extend(names.iter().flatten().cloned());
                StmtKind::LetMany { names, value }
            }
            ast::StmtKind::Assign {
                target,
                op: AssignOp::Set,
                value,
            } if target.is_discard() => StmtKind::Discard(self.expr(cx, value)),
            ast::StmtKind::Assign { target, value, .. } => StmtKind::Assign {
                target: self.expr(cx, target),
                value: self.expr(cx, value),
                secret: self.secret_places.contains(&(cx.file, target.span)),
            },
            ast::StmtKind::AssignMany { targets, value } => StmtKind::AssignMany {
                targets: targets
                    .iter()
                    .map(|target| (!target.is_discard()).then(|| self.expr(cx, target)))
                    .collect(),
                value: self.expr(cx, value),
                secret: targets
                    .iter()
                    .map(|target| self.secret_places.contains(&(cx.file, target.span)))
                    .collect(),
            },
            ast::StmtKind::If(stmt) => match &stmt.pattern {
                Some(pattern) => {
                    let (value, arms) = self.pattern_if(cx, stmt, pattern, Tail::None);
                    StmtKind::Match { value, arms }
                }
                None => StmtKind::If(self.if_stmt(cx, stmt, Tail::None)),
            },
            ast::StmtKind::Match(stmt) => StmtKind::Match {
                value: self.expr(cx, &stmt.value),
                arms: stmt
                    .arms
                    .iter()
                    .map(|arm| self.arm(cx, arm, Tail::None))
                    .collect(),
            },
            ast::StmtKind::For(stmt) => StmtKind::For(self.for_stmt(cx, stmt)),
            ast::StmtKind::Parallel { max, body } => StmtKind::Parallel {
                max: max.as_ref().map(|max| self.expr(cx, max)),
                body: match body {
                    ast::ParallelBody::Block(block) => ParallelBody::Block(self.block(cx, block)),
                    ast::ParallelBody::For(stmt) => {
                        ParallelBody::For(Box::new(self.for_stmt(cx, stmt)))
                    }
                },
            },
            ast::StmtKind::With { scope, body } => StmtKind::With {
                scope: self.expr(cx, scope),
                body: self.block(cx, body),
            },
            ast::StmtKind::Jailed { jail, body } => {
                let jail = self.jail_ref(cx, jail)?;
                StmtKind::Jailed {
                    jail,
                    body: self.block(cx, body),
                }
            }
            ast::StmtKind::Return(values) => {
                StmtKind::Return(values.iter().map(|value| self.expr(cx, value)).collect())
            }
            ast::StmtKind::Break => StmtKind::Break,
            ast::StmtKind::Continue => StmtKind::Continue,
            ast::StmtKind::Block(block) => StmtKind::Block(self.block(cx, block)),
            ast::StmtKind::Expr(value) => match value.fail_call() {
                Some(reason) => StmtKind::Fail(reason.map(|reason| self.expr(cx, reason))),
                None => StmtKind::Expr(self.expr(cx, value)),
            },
            ast::StmtKind::Shell(line) => StmtKind::Shell(self.shell_line(cx, line)),
            ast::StmtKind::Decl(_) => return None,
        };
        Some(Stmt {
            kind,
            line: self.line(cx.file, stmt.span),
        })
    }

    /// The last statement of a block whose value is used (§7.1): an expression statement
    /// is the value, and an `if` with an `else`, a `match` or a `with` gives the value of
    /// its own blocks. Any other statement gives none, so it lowers as itself.
    fn tail(&mut self, cx: &mut Cx<'_>, stmt: &ast::Stmt) -> Option<Stmt> {
        let value = match &stmt.kind {
            ast::StmtKind::If(stmt) if stmt.ends_in_else() => self.if_value(cx, stmt),
            ast::StmtKind::Match(stmt) => self.match_value(cx, stmt),
            ast::StmtKind::With { scope, body } => self.with_value(cx, scope, body),
            ast::StmtKind::Jailed { jail, body } => self.jailed_value(cx, jail, body),
            _ => return self.stmt(cx, stmt),
        };
        Some(Stmt {
            kind: StmtKind::Expr(value),
            line: self.line(cx.file, stmt.span),
        })
    }

    /// A plain `if` chain. An `else if` that tests a pattern lowers to a block holding that
    /// statement.
    fn if_stmt(&mut self, cx: &mut Cx<'_>, stmt: &ast::IfStmt, tail: Tail) -> If {
        If {
            cond: self.expr(cx, &stmt.cond),
            then: self.block_as(cx, &stmt.then, tail),
            else_: stmt.else_.as_ref().map(|else_| match else_ {
                ast::Else::If(next) if next.pattern.is_some() => Else::Block(Block {
                    stmts: vec![self.chained(cx, next, tail)],
                }),
                ast::Else::If(next) => Else::If(Box::new(self.if_stmt(cx, next, tail))),
                ast::Else::Block(block) => Else::Block(self.block_as(cx, block, tail)),
            }),
        }
    }

    /// An `if` chain where a value stands: the `If`, or the `Match` of a pattern `if`.
    fn if_value(&mut self, cx: &mut Cx<'_>, stmt: &ast::IfStmt) -> Expr {
        match &stmt.pattern {
            Some(pattern) => {
                let (value, arms) = self.pattern_if(cx, stmt, pattern, Tail::Value);
                Expr::Match {
                    value: Box::new(value),
                    arms,
                }
            }
            None => Expr::If(Box::new(self.if_stmt(cx, stmt, Tail::Value))),
        }
    }

    /// The `if` `stmt`, the rest of a chain, as the one statement of a block: a statement
    /// when `tail` is `None`, else the value of the chain.
    fn chained(&mut self, cx: &mut Cx<'_>, stmt: &ast::IfStmt, tail: Tail) -> Stmt {
        let kind = match (&stmt.pattern, tail) {
            (Some(pattern), Tail::None) => {
                let (value, arms) = self.pattern_if(cx, stmt, pattern, tail);
                StmtKind::Match { value, arms }
            }
            (None, Tail::None) => StmtKind::If(self.if_stmt(cx, stmt, tail)),
            (_, Tail::Value | Tail::Return) => StmtKind::Expr(self.if_value(cx, stmt)),
        };
        Stmt {
            kind,
            line: self.line(cx.file, stmt.span),
        }
    }

    /// A pattern `if` (§4.5) as a `Match` of two arms: its pattern, which runs `then` with
    /// the names it binds in scope, and `_`, which runs the rest of the chain: its `else`,
    /// its `else if`, or nothing. Returns the value matched and the arms.
    fn pattern_if(
        &mut self,
        cx: &mut Cx<'_>,
        stmt: &ast::IfStmt,
        pattern: &ast::Pattern,
        tail: Tail,
    ) -> (Expr, Vec<MatchArm>) {
        let value = self.expr(cx, &stmt.cond);
        let head = self.pattern(cx, pattern);
        let mark = cx.locals.len();
        cx.locals
            .extend(stmt.bindings().into_iter().map(|name| name.name.clone()));
        let then = self.block_as(cx, &stmt.then, tail);
        cx.leave(mark);
        let rest = match &stmt.else_ {
            None => Block { stmts: Vec::new() },
            Some(ast::Else::Block(block)) => self.block_as(cx, block, tail),
            Some(ast::Else::If(next)) => Block {
                stmts: vec![self.chained(cx, next, tail)],
            },
        };
        let arms = vec![
            MatchArm {
                pattern: head,
                guard: None,
                body: then,
            },
            MatchArm {
                pattern: Pattern::Any,
                guard: None,
                body: rest,
            },
        ];
        (value, arms)
    }

    /// A `match` where a value stands (§7.12).
    fn match_value(&mut self, cx: &mut Cx<'_>, stmt: &ast::MatchStmt) -> Expr {
        Expr::Match {
            value: Box::new(self.expr(cx, &stmt.value)),
            arms: stmt
                .arms
                .iter()
                .map(|arm| self.arm(cx, arm, Tail::Value))
                .collect(),
        }
    }

    /// A `with` where a value stands (§7.8).
    fn with_value(&mut self, cx: &mut Cx<'_>, scope: &ast::Expr, body: &ast::Block) -> Expr {
        Expr::With {
            scope: Box::new(self.expr(cx, scope)),
            body: self.block_as(cx, body, Tail::Value),
        }
    }

    /// A `jailed` where a value stands (§8.2).
    fn jailed_value(&mut self, cx: &mut Cx<'_>, jail: &ast::Expr, body: &ast::Block) -> Expr {
        let Some(jail) = self.jail_ref(cx, jail) else {
            return Expr::Value(poisoned());
        };
        Expr::Jailed {
            jail,
            body: self.block_as(cx, body, Tail::Value),
        }
    }

    /// A `parallel` where a value stands (§4.11): each branch of a block lowered as the
    /// block's last statement is, a bare block's own last statement as its value, and a
    /// `for`'s body as a value.
    fn parallel_value(
        &mut self,
        cx: &mut Cx<'_>,
        max: Option<&ast::Expr>,
        body: &ast::ParallelBody,
    ) -> Expr {
        let max = max.map(|max| Box::new(self.expr(cx, max)));
        let body = match body {
            ast::ParallelBody::Block(block) => {
                let mark = cx.locals.len();
                let hoisted = self.hoist(cx, block);
                let stmts = block
                    .stmts
                    .iter()
                    .filter_map(|stmt| match &stmt.kind {
                        ast::StmtKind::Block(inner) => Some(Stmt {
                            kind: StmtKind::Block(self.block_as(cx, inner, Tail::Value)),
                            line: self.line(cx.file, stmt.span),
                        }),
                        _ => self.tail(cx, stmt),
                    })
                    .collect();
                cx.leave(mark);
                for at in hoisted {
                    self.hoisted.pop(cx.file, at);
                }
                ParallelBody::Block(Block { stmts })
            }
            ast::ParallelBody::For(stmt) => {
                ParallelBody::For(Box::new(self.for_stmt_as(cx, stmt, Tail::Value)))
            }
        };
        Expr::Parallel {
            max,
            body: Box::new(body),
        }
    }

    /// The jail `jailed` names, by identity: the definition its name lowers to. A name that
    /// lowers to anything else is a checker error.
    fn jail_ref(&mut self, cx: &mut Cx<'_>, jail: &ast::Expr) -> Option<DefRef> {
        if let Expr::Def(def) = self.expr(cx, jail) {
            return Some(def);
        }
        self.not_known(cx.file, jail.span);
        None
    }

    /// One place of a member pattern: a literal is folded to its value at load.
    fn place(&mut self, cx: &mut Cx<'_>, place: &ast::PatternPlace) -> Place {
        match &place.kind {
            ast::PlaceKind::Bind(name) => Place::Bind(name.name.clone()),
            ast::PlaceKind::Skip => Place::Skip,
            ast::PlaceKind::Literal(value) => Place::Literal(self.fold(cx, value)),
        }
    }

    /// A pattern as the engine takes it: a match arm's, or an `if` head's.
    fn pattern(&mut self, cx: &mut Cx<'_>, pattern: &ast::Pattern) -> Pattern {
        match &pattern.kind {
            // The last arm's bare word that names no member binds the whole value.
            ast::PatternKind::Member { name, places: None }
                if self.resolved.bound_words.contains(&(cx.file, pattern.span)) =>
            {
                Pattern::Bind(name.name.clone())
            }
            ast::PatternKind::Bind(place) => match place.name() {
                Some(name) => Pattern::Bind(name.name.clone()),
                None => Pattern::Any,
            },
            // No enum's `Ok` or `Err` member carries values, so places make it a result's.
            // `Ok()`, the pattern of a result that gives nothing, has no place: it skips.
            ast::PatternKind::Member {
                name,
                places: Some(places),
            } if result_member(&name.name).is_some() => {
                let place = places
                    .first()
                    .map_or(Place::Skip, |place| self.place(cx, place));
                if name.name == parser::OK_MEMBER {
                    Pattern::Ok(place)
                } else {
                    Pattern::Err(place)
                }
            }
            ast::PatternKind::Member { name, places } => Pattern::Member {
                name: name.name.clone(),
                places: places
                    .iter()
                    .flatten()
                    .map(|place| self.place(cx, place))
                    .collect(),
            },
            // A broken arm is reported, so the program never lowers.
            ast::PatternKind::Any | ast::PatternKind::Error => Pattern::Any,
        }
    }

    /// A match arm, its body built with the names its pattern binds in scope, its last
    /// statement as `tail` says.
    fn arm(&mut self, cx: &mut Cx<'_>, arm: &ast::MatchArm, tail: Tail) -> MatchArm {
        let pattern = self.pattern(cx, &arm.pattern);
        let mark = cx.locals.len();
        cx.locals.extend(
            arm.pattern
                .bindings()
                .into_iter()
                .map(|name| name.name.clone()),
        );
        if let Pattern::Bind(name) = &pattern {
            if arm.pattern.bare_word().is_some() {
                cx.locals.push(name.clone());
            }
        }
        let guard = arm.guard.as_ref().map(|guard| self.expr(cx, guard));
        let body = match (&arm.body.kind, tail) {
            (ast::StmtKind::Block(block), _) => self.block_as(cx, block, tail),
            (_, Tail::None) => Block {
                stmts: self.stmt(cx, &arm.body).into_iter().collect(),
            },
            (_, Tail::Value | Tail::Return) => Block {
                stmts: self.tail(cx, &arm.body).into_iter().collect(),
            },
        };
        cx.leave(mark);
        MatchArm {
            pattern,
            guard,
            body,
        }
    }

    fn for_stmt(&mut self, cx: &mut Cx<'_>, stmt: &ast::ForStmt) -> For {
        self.for_stmt_as(cx, stmt, Tail::None)
    }

    /// A `for`, the last statement of its body lowered as `tail` says: a `parallel for`
    /// that gives a list lowers its body as a value.
    fn for_stmt_as(&mut self, cx: &mut Cx<'_>, stmt: &ast::ForStmt, tail: Tail) -> For {
        // The iterated value is in the scope around the `for`.
        let iter = match &stmt.head.iter {
            ast::ForIter::Expr(iter) => Iter::Expr(self.expr(cx, iter)),
            ast::ForIter::Range { lo, hi } => Iter::Range {
                lo: self.expr(cx, lo),
                hi: self.expr(cx, hi),
            },
        };
        let binds: Vec<Option<String>> = stmt
            .head
            .binds
            .iter()
            .map(|bind| (bind.name != "_").then(|| bind.name.clone()))
            .collect();
        let mark = cx.locals.len();
        cx.locals.extend(binds.iter().flatten().cloned());
        let body = self.block_as(cx, &stmt.body, tail);
        cx.leave(mark);
        For { binds, iter, body }
    }

    fn expr(&mut self, cx: &mut Cx<'_>, expr: &ast::Expr) -> Expr {
        match &expr.kind {
            ExprKind::Int(value) => Expr::Value(Value::Int(*value)),
            ExprKind::Float(value) => Expr::Value(Value::Float(*value)),
            ExprKind::Duration { value, unit } => {
                Expr::Value(Value::Duration(unit.literal_millis(*value)))
            }
            ExprKind::Str(lit) => self.string(cx, lit),
            ExprKind::Bool(value) => Expr::Value(Value::Bool(*value)),
            ExprKind::Nil => Expr::Value(Value::Nil),
            ExprKind::SelfRef => Expr::SelfRef,
            // A bare word the checker typed as a member of the enum its place expects is that
            // member's word, whatever else is in scope with its spelling.
            ExprKind::Name(_) if self.member_words.contains_key(&(cx.file, expr.span)) => {
                Expr::Value(Value::Str(self.member_words[&(cx.file, expr.span)].clone()))
            }
            ExprKind::Name(name) => self.name(cx, name, expr.span),
            ExprKind::List(items) => {
                Expr::List(items.iter().map(|item| self.expr(cx, item)).collect())
            }
            ExprKind::Map(entries) => Expr::Map(
                entries
                    .iter()
                    .map(|entry| (entry.key.name.clone(), self.expr(cx, &entry.value)))
                    .collect(),
            ),
            // A struct is a map at run time, a plugin's one of every field (§16.3).
            ExprKind::StructLit { name, fields, .. } => match self.plugin_struct(cx.file, name) {
                Some(of) => self.plugin_struct_lit(cx, of, fields),
                None => self.struct_lit(cx, expr.span, name, fields),
            },
            ExprKind::Paren(inner) => self.expr(cx, inner),
            // `ask` marks where an agent runs: the operand's `Send` is what runs it.
            ExprKind::Ask(call) => self.expr(cx, call),
            ExprKind::Unary { op, operand } => Expr::Unary {
                op: *op,
                operand: Box::new(self.expr(cx, operand)),
            },
            ExprKind::Binary { op, lhs, rhs, .. } => Expr::Binary {
                op: *op,
                lhs: Box::new(self.expr(cx, lhs)),
                rhs: Box::new(self.expr(cx, rhs)),
            },
            ExprKind::Field { .. } => self.chain(cx, expr),
            ExprKind::Index { base, index } => self.index(cx, expr.span, base, index),
            // A setting's call the resolver ran at load; code's calls are never among them.
            ExprKind::Call { .. }
                if self.resolved.load_calls.contains_key(&(cx.file, expr.span)) =>
            {
                Expr::Value(self.load_call(cx, expr.span).unwrap_or_else(poisoned))
            }
            ExprKind::Call { callee, args } => match (
                expr.fail_call(),
                self.result_calls.get(&(cx.file, callee.span)).copied(),
            ) {
                (Some(reason), _) => {
                    Expr::Fail(reason.map(|reason| Box::new(self.expr(cx, reason))))
                }
                // `Ok()` builds a result that gives nothing: it carries `nil`.
                (None, Some(true)) if args.is_empty() => {
                    Expr::Ok(Box::new(Expr::Value(Value::Nil)))
                }
                (None, Some(ok)) if args.len() == 1 => {
                    let value = Box::new(self.expr(cx, &args[0].value));
                    if ok {
                        Expr::Ok(value)
                    } else {
                        Expr::Err(value)
                    }
                }
                (None, _) => match self.member_calls.get(&(cx.file, callee.span)) {
                    Some(name) => Expr::Member {
                        name: name.clone(),
                        values: args.iter().map(|arg| self.expr(cx, &arg.value)).collect(),
                    },
                    None => self.call(cx, callee, args),
                },
            },
            ExprKind::Shell(line) => Expr::Shell(self.shell_line(cx, line)),
            ExprKind::If(stmt) => self.if_value(cx, stmt),
            ExprKind::Match(stmt) => self.match_value(cx, stmt),
            ExprKind::With(with) => self.with_value(cx, &with.scope, &with.body),
            ExprKind::Jailed(jailed) => self.jailed_value(cx, &jailed.jail, &jailed.body),
            ExprKind::Parallel(parallel) => {
                self.parallel_value(cx, parallel.max.as_ref(), &parallel.body)
            }
            ExprKind::Proc(proc) => self.inline_proc(cx, proc),
            // A type outside the brackets of json.decode or a generic proc's call is a
            // checker error.
            ExprKind::Type(_) | ExprKind::Types(_) | ExprKind::Error => {
                self.not_known(cx.file, expr.span);
                Expr::Value(poisoned())
            }
        }
    }

    /// A string literal: its text when nothing in it interpolates, else its parts.
    fn string(&mut self, cx: &mut Cx<'_>, lit: &StrLit) -> Expr {
        match lit.plain() {
            Some(text) => Expr::Value(Value::Str(text)),
            None => Expr::Str(self.parts(cx, lit)),
        }
    }

    /// A `$` line: its command's parts, each `#{…}` with the quote the parser read it in.
    fn shell_line(&mut self, cx: &mut Cx<'_>, line: &ast::ShellLine) -> ShellLine {
        let mut quotes = line.quotes.iter();
        let parts = line
            .command
            .parts
            .iter()
            .map(|part| match part {
                StrPart::Text(text) => ShellPart::Text(text.clone()),
                StrPart::Interp(inner) => {
                    let Some(Some(quote)) = quotes.next().copied() else {
                        unreachable!(
                            "the parser reports a `#{{…}}` it cannot place as an error, and \
                             nothing is lowered past one"
                        )
                    };
                    ShellPart::Interp {
                        value: self.expr(cx, inner),
                        quote,
                    }
                }
            })
            .collect();
        ShellLine { parts }
    }

    fn parts(&mut self, cx: &mut Cx<'_>, lit: &StrLit) -> Vec<Part> {
        lit.parts
            .iter()
            .map(|part| match part {
                StrPart::Text(text) => Part::Text(text.clone()),
                StrPart::Interp(inner) => Part::Interp(self.expr(cx, inner)),
            })
            .collect()
    }

    /// Bare `name` at `span` (§3.5).
    fn name(&mut self, cx: &Cx<'_>, name: &str, span: Span) -> Expr {
        if cx.is_local(name) {
            return Expr::Local(name.to_owned());
        }
        let resolved = self.resolved;
        match self.lookup(cx.file, name, span) {
            Some(Target::Decl { decl, .. }) if resolved.local(cx.file, decl).is_some() => {
                let local = resolved.local(cx.file, decl).expect("checked above");
                self.local(cx, span, local)
            }
            Some(Target::Decl { pkg, .. }) => match resolved.declared(cx.file, pkg, name) {
                Some(declared) => self.declared(cx, span, declared),
                None => self.not_a_value(cx.file, span),
            },
            // The built-in jail (§8.3) is a definition by name, which no program declares.
            Some(Target::BuiltinJail) => Expr::Def(DefRef {
                kind: DefKind::Sandbox,
                identity: UNCONFINED.to_owned(),
            }),
            _ => self.not_a_value(cx.file, span),
        }
    }

    /// The manifest of the provider plugin `file` imports as `name`, if it has one.
    fn plugin_schema(&self, file: FileId, name: &str) -> Option<&'a PluginSchema> {
        provider_schema(&self.resolved.files, self.opts.schemas, file, name)
    }

    /// The plugin struct a literal's `name`, written in `file`, builds (§16.3): as the
    /// resolver's `plugin_struct` finds it, through any aliases (§5.12).
    fn plugin_struct(&self, file: FileId, name: &QName) -> Option<&'a StructSchema> {
        let (files, schemas) = (&self.resolved.files, self.opts.schemas);
        if let Some(of) = provider_type(files, schemas, file, name, structs) {
            return Some(of);
        }
        let (pkg, decl) = self.resolved.decl_written(self.program, file, name)?;
        let (at, written) = self.resolved.plugin_alias(self.program, file, pkg, decl)?;
        provider_type(files, schemas, at, written, structs)
    }

    /// A literal of plugin struct `of`, named or through an alias, written with `fields`: a
    /// map of every field, those written run in the order written as a config's struct's are,
    /// then each one the literal leaves out holding its default; the value of a secret one is
    /// masked from then on (§16.3).
    fn plugin_struct_lit(
        &mut self,
        cx: &mut Cx<'_>,
        of: &StructSchema,
        fields: &[FieldInit],
    ) -> Expr {
        let secret = |name: &str, value: Expr| {
            if of.field(name).is_some_and(|declared| declared.secret) {
                Expr::Secret(Box::new(value))
            } else {
                value
            }
        };
        let mut entries: Vec<(String, Expr)> = fields
            .iter()
            .map(|field| {
                let value = self.expr(cx, &field.value);
                (field.name.name.clone(), secret(&field.name.name, value))
            })
            .collect();
        for declared in &of.fields {
            if !fields.iter().any(|field| field.name.name == declared.name) {
                let value = Expr::Value(declared.default.clone().unwrap_or_else(poisoned));
                entries.push((declared.name.clone(), secret(&declared.name, value)));
            }
        }
        Expr::Map(entries)
    }

    /// Member `member` read off `decl` of `pkg`, found from `file`, when it is an alias of a
    /// plugin's enum (§5.12, §16.3): the member's name, or the fault of a member it has not;
    /// `None` for any other declaration.
    fn plugin_alias_member(
        &mut self,
        file: FileId,
        span: Span,
        (pkg, decl): (&'a str, &'a ast::Decl),
        member: &Member,
    ) -> Option<Expr> {
        let (at, written) = self.resolved.plugin_alias(self.program, file, pkg, decl)?;
        let (files, schemas) = (&self.resolved.files, self.opts.schemas);
        let value = member_key(member);
        let known = provider_type(files, schemas, at, written, enums)?.has(&value);
        Some(if known {
            Expr::Value(Value::Str(value))
        } else {
            self.not_a_value(file, span)
        })
    }

    fn not_a_value(&mut self, file: FileId, span: Span) -> Expr {
        let text = self.text(file, span);
        self.fault(file, span, format!("{text} is not a value"));
        Expr::Value(poisoned())
    }

    /// What `declared`, read as the text at `span` where `cx` is, is as a value: a
    /// constant's or a struct constant's value, its procs with type parameters named by their
    /// instances, or a definition or proc by identity, one with type parameters by the
    /// instance the checker read there (§8.7). A value is copied whole, a read the checker
    /// counted against the load's read bound (§4.1), and each plugin struct's secret field
    /// it holds is one every run masks (§16.3).
    fn declared(&mut self, cx: &Cx<'_>, span: Span, declared: &Declared<'_>) -> Expr {
        let file = cx.file;
        match &declared.decl.value {
            DeclValue::Const(_) | DeclValue::StructBody(_) => {
                let instances = self.instances;
                let at = (declared.file, declared.decl.name.span.start);
                match instances.values.get(&at).or(declared.value.as_ref()) {
                    Some(value) if !self.unbuilt(file, span, value) => {
                        schema::secrets_in(value, self.opts.schemas, &mut self.out.secrets);
                        Expr::Value(value.clone())
                    }
                    Some(_) => Expr::Value(poisoned()),
                    None => {
                        self.not_known(file, span);
                        Expr::Value(poisoned())
                    }
                }
            }
            DeclValue::Def(def) => Expr::Def(DefRef {
                kind: def.kind,
                identity: declared.identity.clone(),
            }),
            DeclValue::Proc(_) if !declared.decl.type_params().is_empty() => {
                if let Some(identity) = self.instance_at(cx, span) {
                    Expr::Value(Value::Proc(ProcRef::Named(identity)))
                } else {
                    self.no_instance(file, span);
                    Expr::Value(poisoned())
                }
            }
            DeclValue::Proc(_) => {
                Expr::Value(Value::Proc(ProcRef::Named(declared.identity.clone())))
            }
            DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_) => {
                self.not_a_value(file, span)
            }
        }
    }

    /// The identity of the instance the checker read at `span` where `cx` is (§8.7): in the
    /// body of the instance `cx` builds, else outside every one.
    fn instance_at(&self, cx: &Cx<'_>, span: Span) -> Option<String> {
        let uses = &self.instances.uses;
        let found = cx
            .instance
            .and_then(|instance| uses.get(&(Some(instance), cx.file, span)))
            .or_else(|| uses.get(&(None, cx.file, span)))?;
        Some(self.instances.built[*found].identity.clone())
    }

    /// Reports the proc with type parameters named at `span` of `file` as built for no type
    /// there, which the checker should have kept from happening.
    fn no_instance(&mut self, file: FileId, span: Span) {
        let text = self.text(file, span);
        self.fault(file, span, format!("{text} is built for no type here"));
    }

    /// Whether `value`, read as the text at `span` of `file`, still names a proc with type
    /// parameters by its own identity, which no built proc has; reported when it does.
    fn unbuilt(&mut self, file: FileId, span: Span, value: &Value) -> bool {
        let generic = &self.instances.generic;
        if !names_proc(value, &|identity| generic.contains(identity)) {
            return false;
        }
        let text = self.text(file, span);
        self.fault(
            file,
            span,
            format!("{text} holds a proc with type parameters built for no type it is read as"),
        );
        true
    }

    /// The value the call at `span` where `cx` is gave at load, its procs with type
    /// parameters named by their instances (§8.7); `None` for one that still names such a
    /// proc by its own identity, reported.
    fn load_call(&mut self, cx: &Cx<'_>, span: Span) -> Option<Value> {
        let (instances, resolved) = (self.instances, self.resolved);
        let value = cx
            .instance
            .and_then(|instance| instances.load_calls.get(&(Some(instance), cx.file, span)))
            .or_else(|| instances.load_calls.get(&(None, cx.file, span)))
            .or_else(|| resolved.load_calls.get(&(cx.file, span)))?;
        (!self.unbuilt(cx.file, span, value)).then(|| value.clone())
    }

    /// What local definition `local` (§4.4), read as the text at `span`, is as a value:
    /// a constant's value, its local procs named, or a hoisted definition or proc. A
    /// value is copied whole, a read the checker counted against the load's read bound
    /// (§4.1).
    fn local(&mut self, cx: &Cx<'_>, span: Span, local: &LocalDef<'_>) -> Expr {
        let decl = local.decl;
        match &decl.value {
            DeclValue::Const(_) => {
                let instances = self.instances;
                let held = instances
                    .values
                    .get(&(local.file, decl.name.span.start))
                    .or(local.value.as_ref());
                let named = held
                    .filter(|value| !self.unbuilt(cx.file, span, value))
                    .and_then(|value| name_local_procs(&self.hoisted, cx.file, value.clone()));
                if let Some(value) = named {
                    Expr::Value(value)
                } else {
                    self.not_known(cx.file, span);
                    Expr::Value(poisoned())
                }
            }
            DeclValue::Def(def) => match self.hoisted(cx, decl) {
                Some(identity) => Expr::Def(DefRef {
                    kind: def.kind,
                    identity: identity.to_owned(),
                }),
                None => self.not_a_value(cx.file, span),
            },
            DeclValue::Proc(_) => match self.hoisted(cx, decl) {
                Some(identity) => Expr::Value(Value::Proc(ProcRef::Named(identity.to_owned()))),
                None => self.not_a_value(cx.file, span),
            },
            DeclValue::Struct(_)
            | DeclValue::Enum(_)
            | DeclValue::StructBody(_)
            | DeclValue::Alias(_) => self.not_a_value(cx.file, span),
        }
    }

    /// The install name of plugin `name` as `file` imports it.
    fn install(&self, file: FileId, name: &str) -> String {
        self.resolved.files[&file].plugins[name].install.clone()
    }

    /// A field chain, `a.b.c` (§6.5): its static part, a package's member or a plugin's
    /// member, then each field of the value, folded while the chain is a literal key path
    /// off a constant.
    fn chain(&mut self, cx: &mut Cx<'_>, expr: &ast::Expr) -> Expr {
        let (root, members) = flatten(expr);
        let (file, span) = (cx.file, expr.span);
        let resolved = self.resolved;
        let first = members[0].0;
        // An alias of an enum names its members as the enum does (§5.12).
        let enum_of = |pkg, decl| resolved.enum_of(self.program, file, pkg, decl).1;
        let (mut value, used) = match &root.kind {
            ExprKind::Name(name) if cx.is_top(name) => match self.lookup(file, name, root.span) {
                Some(Target::Package(pkg)) => {
                    let key = member_key(first);
                    match resolved.packages[pkg].names.get(&key) {
                        Some(declared) if members.len() > 1 => {
                            let decl = enum_of(pkg, declared.decl);
                            let alias = (pkg, declared.decl);
                            match consts::enum_member(decl, members[1].0).map(Expr::Value) {
                                Some(member) => (member, 2),
                                None => {
                                    match self.plugin_alias_member(file, span, alias, members[1].0)
                                    {
                                        Some(member) => (member, 2),
                                        None => (self.declared(cx, span, declared), 1),
                                    }
                                }
                            }
                        }
                        Some(declared) => (self.declared(cx, span, declared), 1),
                        None => (self.not_a_value(file, span), members.len()),
                    }
                }
                Some(Target::Decl { pkg, decl })
                    if matches!(enum_of(pkg, decl).value, DeclValue::Enum(_)) =>
                {
                    match consts::enum_member(enum_of(pkg, decl), first).map(Expr::Value) {
                        Some(member) => (member, 1),
                        None => (self.not_a_value(file, span), members.len()),
                    }
                }
                Some(Target::Decl { pkg, decl }) => {
                    match self.plugin_alias_member(file, span, (pkg, decl), first) {
                        Some(member) => (member, 1),
                        None => (self.expr(cx, root), 0),
                    }
                }
                Some(Target::Prelude(_) | Target::BuiltinJail) => (self.expr(cx, root), 0),
                Some(Target::Std(ns)) if members.len() > 1 => {
                    let agents = self.program.agents;
                    match consts::std_enum_member(ns, first, members[1].0, agents).map(Expr::Value)
                    {
                        Some(member) => (member, 2),
                        None => (self.not_a_value(file, span), members.len()),
                    }
                }
                // A member of an enum the plugin declares, whose value is its name (§16.3).
                Some(Target::Plugin) if members.len() > 1 => {
                    let member = member_key(members[1].0);
                    let declared = self
                        .plugin_schema(file, name)
                        .and_then(|schema| schema.enums.get(&member_key(first)))
                        .is_some_and(|e| e.has(&member));
                    if declared {
                        (Expr::Value(Value::Str(member)), 2)
                    } else {
                        (self.not_a_value(file, span), members.len())
                    }
                }
                // A std function that is also a value, `int.to_str` (§8.1, §14.9).
                Some(Target::Std(ns)) => {
                    match stdlib::find(Some(ns), &member_key(first), self.program.agents) {
                        Some(function) if function.value => {
                            let identity = consts::std_proc_identity(ns, function.name);
                            (Expr::Value(Value::Proc(ProcRef::Named(identity))), 1)
                        }
                        _ => (self.not_a_value(file, span), members.len()),
                    }
                }
                _ => (self.not_a_value(file, span), members.len()),
            },
            _ => (self.expr(cx, root), 0),
        };
        let constant = Self::constant_path(cx, root);
        for (i, &(member, base_span)) in members.iter().enumerate().skip(used) {
            value = match (member, value) {
                (Member::Name(name), Expr::Value(Value::Map(mut entries))) if constant => {
                    let Some(item) = entries.remove(&name.name) else {
                        let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                        // The root is shown without the parentheses around it.
                        let base_span = if i == 0 {
                            root.unparen().span
                        } else {
                            base_span
                        };
                        self.missing_key(file, base_span, name.span, &name.name, &keys);
                        return Expr::Value(poisoned());
                    };
                    Expr::Value(item)
                }
                (Member::Name(name), Expr::Value(Value::Struct { mut fields, .. }))
                    if constant && fields.contains_key(&name.name) =>
                {
                    Expr::Value(fields.remove(&name.name).unwrap_or_else(poisoned))
                }
                (Member::Name(name), base) => Expr::Field {
                    base: Box::new(base),
                    name: name.name.clone(),
                },
                // A service's instance copy (§12.5).
                (
                    Member::Copy { index, .. },
                    Expr::Def(DefRef {
                        kind: DefKind::Service,
                        identity,
                    }),
                ) => Expr::Def(DefRef {
                    kind: DefKind::Service,
                    identity: format!("{identity}.{index}"),
                }),
                (Member::Copy { index, .. }, base) => Expr::Index {
                    base: Box::new(base),
                    index: Box::new(Expr::Value(Value::Int(*index))),
                },
            };
        }
        value
    }

    /// Whether `root`, the base of a chain or an index, is a literal key path off a
    /// constant (§5.7), whose reads are folded here, so a key the constant does not have is
    /// a load error.
    fn constant_path(cx: &Cx<'_>, root: &ast::Expr) -> bool {
        root.literal_path_root()
            .is_some_and(|(_, name)| name != "_" && !cx.is_local(name))
    }

    /// `base[index]` (§6.5), the read at `span`: a list's, map's or service's item. A
    /// plain literal key or literal index off a constant path is folded.
    fn index(&mut self, cx: &mut Cx<'_>, span: Span, base: &ast::Expr, index: &ast::Expr) -> Expr {
        let built = self.expr(cx, base);
        let constant = Self::constant_path(cx, base);
        let key = index.literal_key().filter(|_| constant);
        let at = index.literal_index().filter(|_| constant);
        match (built, key, at) {
            (Expr::Value(Value::List(mut items)), _, Some(at)) => {
                if let Some(i) = usize::try_from(at).ok().filter(|&i| i < items.len()) {
                    Expr::Value(items.swap_remove(i))
                } else {
                    self.diags.push(FileDiagnostic {
                        file: cx.file,
                        diagnostic: consts::out_of_range(span, at, items.len()),
                    });
                    Expr::Value(poisoned())
                }
            }
            (Expr::Value(Value::Map(mut entries)), Some(key), _) => {
                if let Some(item) = entries.remove(&key) {
                    Expr::Value(item)
                } else {
                    let keys: Vec<&str> = entries.keys().map(String::as_str).collect();
                    let (base, index) = (base.unparen(), index.unparen());
                    self.missing_key(cx.file, base.span, index.span, &key, &keys);
                    Expr::Value(poisoned())
                }
            }
            (built, _, _) => Expr::Index {
                base: Box::new(built),
                index: Box::new(self.expr(cx, index)),
            },
        }
    }

    fn call(&mut self, cx: &mut Cx<'_>, callee: &ast::Expr, args: &[ast::Arg]) -> Expr {
        // The reply type the call names, `critic[T]`: the agent is the callee's base, and the
        // bracket's type is never lowered as a value.
        let named = self.call_replies.get(&(cx.file, callee.span));
        let head = match (&callee.kind, named) {
            (ExprKind::Index { base, .. }, Some(_)) => &**base,
            _ => callee,
        };
        // Before a static callee, which would read `agents.bot` as a slot's.
        if self.agent_calls.contains(&(cx.file, head.span)) {
            // The prompt is the one positional argument; each named one is a setting the
            // call sets for itself (§9.3).
            if let Some(prompt) = args.iter().find(|arg| arg.name.is_none()) {
                let agent = Box::new(self.expr(cx, head));
                let prompt = Box::new(self.expr(cx, &prompt.value));
                let mut settings = Vec::new();
                let mut tools = None;
                for arg in args {
                    let Some(name) = &arg.name else {
                        continue;
                    };
                    if let Some(given) = self.tool_lists.get(&(cx.file, name.span)) {
                        tools = Some(self.made_tools(cx, &arg.value, settings.len(), given));
                        continue;
                    }
                    settings.push(MadeArg {
                        key: name.name.clone(),
                        line: self.line(cx.file, name.span),
                        value: self.expr(cx, &arg.value),
                        word: name.name == EFFORT,
                    });
                }
                return Expr::Send {
                    agent,
                    prompt,
                    settings,
                    tools,
                    // A call without brackets replies with text.
                    reply: match named {
                        None | Some(None) => SendReply::Text,
                        Some(Some(shape)) => SendReply::Typed(Box::new(shape.clone())),
                    },
                };
            }
        }
        if self.is_std(cx, callee, "env", "get") {
            if let [arg] = args {
                return Expr::EnvGet(Box::new(self.expr(cx, &arg.value)));
            }
        }
        let (instances, decode_shapes) = (self.instances, self.decode_shapes);
        let shape = cx
            .instance
            .and_then(|instance| instances.decodes.get(&(instance, cx.file, callee.span)))
            .or_else(|| decode_shapes.get(&(cx.file, callee.span)));
        if let Some(shape) = shape {
            // The type in the brackets is in the shape; the text is the call's one argument.
            if let Some(text) = args.iter().find(|arg| arg.name.is_none()) {
                return Expr::JsonDecode {
                    text: Box::new(self.expr(cx, &text.value)),
                    shape: Box::new(shape.clone()),
                };
            }
        } else if self.is_decode(cx, callee) {
            let text = self.text(cx.file, callee.span);
            self.fault(
                cx.file,
                callee.span,
                format!("{text} has no type to read here"),
            );
            return Expr::Value(poisoned());
        }
        if let Some(shape) = self.encode_shapes.get(&(cx.file, callee.span)) {
            // The value is the one positional argument; `indent` is passed by name.
            if let Some(value) = args.iter().find(|arg| arg.name.is_none()) {
                let indent = args
                    .iter()
                    .find(|arg| arg.name.as_ref().is_some_and(|name| name.name == "indent"));
                return Expr::JsonEncode {
                    value: Box::new(self.expr(cx, &value.value)),
                    indent: indent.map(|arg| Box::new(self.expr(cx, &arg.value))),
                    shape: Box::new(shape.clone()),
                };
            }
        }
        let float_sum = self.float_sums.contains(&(cx.file, callee.span));
        let callee = self.callee(cx, callee);
        let mut args: Vec<Arg> = args
            .iter()
            .map(|arg| Arg {
                name: arg.name.as_ref().map(|name| name.name.clone()),
                mutable: arg.mutable.is_some(),
                value: self.expr(cx, &arg.value),
            })
            .collect();
        // An empty list's sum is its item type's zero, which the list does not carry.
        if let Callee::Std {
            ns: Some("math"),
            name: "sum",
        } = callee
        {
            let zero = if float_sum {
                Value::Float(Float::from_int(0))
            } else {
                Value::Int(0)
            };
            args.push(Arg {
                name: Some("zero".to_owned()),
                mutable: false,
                value: Expr::Value(zero),
            });
        }
        Expr::Call { callee, args }
    }

    /// Whether `callee` is `json.decode`, with its brackets or without (§14.10).
    fn is_decode(&self, cx: &Cx<'_>, callee: &ast::Expr) -> bool {
        let base = match &callee.kind {
            ExprKind::Index { base, .. } => base,
            _ => callee,
        };
        self.is_std(cx, base, "json", "decode")
    }

    /// Whether `callee` is function `name` of std package `ns`, `env.get` or `fn.partial`,
    /// through whatever name the file binds the package as.
    fn is_std(&self, cx: &Cx<'_>, callee: &ast::Expr, ns: &str, name: &str) -> bool {
        let ExprKind::Field {
            base,
            member: Member::Name(member),
        } = &callee.kind
        else {
            return false;
        };
        match &base.kind {
            ExprKind::Name(root) if cx.is_top(root) && member.name == name => matches!(
                self.lookup(cx.file, root, base.span),
                Some(Target::Std(found)) if found == ns
            ),
            _ => false,
        }
    }

    /// What a call calls, by the checker's rules (§6.6, §8.2, §14, §16.3).
    fn callee(&mut self, cx: &mut Cx<'_>, callee: &ast::Expr) -> Callee {
        if self.value_calls.contains(&(cx.file, callee.span)) {
            return Callee::Value(Box::new(self.expr(cx, callee)));
        }
        // A proc that takes type parameters is called as the instance the checker read its
        // types for (§8.7), whether its brackets hold them or not.
        if let Some(identity) = self.instance_at(cx, callee.span) {
            return Callee::Proc(identity);
        }
        let named = match &callee.kind {
            ExprKind::Index { base, .. } => base,
            _ => callee,
        };
        if self.names_generic(cx, named) {
            self.no_instance(cx.file, callee.span);
            return Callee::Value(Box::new(Expr::Value(poisoned())));
        }
        let (root, members) = flatten(callee);
        if let ExprKind::Name(name) = &root.kind {
            if cx.is_top(name) {
                if let Some(found) = self.static_callee(cx, name, root.span, &members) {
                    return found;
                }
            }
        }
        Callee::Value(Box::new(self.expr(cx, callee)))
    }

    /// Whether `callee` names a proc that takes type parameters, by its name or through its
    /// package (§8.7).
    fn names_generic(&self, cx: &Cx<'_>, callee: &ast::Expr) -> bool {
        let (root, members) = flatten(callee);
        let ExprKind::Name(name) = &root.kind else {
            return false;
        };
        if !cx.is_top(name) {
            return false;
        }
        let resolved = self.resolved;
        let declared = match (self.lookup(cx.file, name, root.span), members.as_slice()) {
            (Some(Target::Decl { pkg, .. }), []) => resolved.declared(cx.file, pkg, name),
            (Some(Target::Package(pkg)), [(member, _)]) => {
                resolved.packages[pkg].names.get(&member_key(member))
            }
            _ => None,
        };
        declared.is_some_and(|declared| {
            matches!(declared.decl.value, DeclValue::Proc(_))
                && !declared.decl.type_params().is_empty()
        })
    }

    /// A callee named outright at `span`: a proc, a local one by its hidden identity
    /// (§4.4), a prelude or std function, a plugin's action.
    fn static_callee(
        &self,
        cx: &Cx<'_>,
        name: &str,
        span: Span,
        members: &[(&Member, Span)],
    ) -> Option<Callee> {
        let (resolved, file) = (self.resolved, cx.file);
        let proc = |declared: &Declared<'_>| match declared.decl.value {
            DeclValue::Proc(_) => Some(Callee::Proc(declared.identity.clone())),
            _ => None,
        };
        match (self.lookup(file, name, span)?, members) {
            (Target::Decl { decl, .. }, []) if resolved.local(file, decl).is_some() => {
                match decl.value {
                    DeclValue::Proc(_) => Some(Callee::Proc(self.hoisted(cx, decl)?.to_owned())),
                    _ => None,
                }
            }
            (Target::Prelude(p), []) => {
                let f = stdlib::lookup(None, p)?;
                Some(Callee::Std {
                    ns: f.ns,
                    name: f.name,
                })
            }
            (Target::Decl { pkg, .. }, []) => proc(resolved.declared(file, pkg, name)?),
            (Target::Package(pkg), [(member, _)]) => {
                proc(resolved.packages[pkg].names.get(&member_key(member))?)
            }
            (Target::Std(ns), [(Member::Name(member), _)]) => {
                let f = stdlib::find(Some(ns), &member.name, self.program.agents)?;
                Some(Callee::Std {
                    ns: f.ns,
                    name: f.name,
                })
            }
            (Target::Plugin, [_, ..]) => {
                let action: Vec<String> = members.iter().map(|(m, _)| member_key(m)).collect();
                Some(Callee::Plugin {
                    install: self.install(file, name),
                    action: action.join("."),
                })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::consts::{ProcRef, Value};
    use crate::diag::Severity;
    use crate::ir::Program;
    use crate::reply::Shape;
    use crate::schema::PluginSchema;
    use crate::{
        check, load, resolve, CheckOptions, Checked, LoadOptions, ResolveOptions, Schemas,
    };

    /// No plugin is installed.
    struct NoPlugins;

    impl Schemas for NoPlugins {
        fn plugin(&self, _: &str) -> Option<&PluginSchema> {
            None
        }

        fn has_skill(&self, _: &str) -> bool {
            false
        }

        fn agents(&self) -> &'static [crate::AgentDecl] {
            crate::agent::fixture()
        }
    }

    /// The tree `files`, each a path under a temporary directory and its text, its entry
    /// `daemon.afk`, checked and built with no plugin installed.
    fn checked_and_built(files: &[(&str, &str)]) -> (Checked, Program) {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let program = load(
            &dir.path().join("daemon.afk"),
            &LoadOptions {
                installed: &[],
                by_hand: false,
                agents: crate::agent::fixture(),
                tests: crate::Tests::Skip,
            },
        );
        let env = |_: &str| None;
        let resolved = resolve(
            &program,
            &ResolveOptions {
                installed: &[],
                schemas: &NoPlugins,
                env: &env,
                hostname: &|| "build-01".to_owned(),
                zone: None,
                evaluation: crate::Evaluation::Load,
                tests: crate::Tests::Skip,
            },
        );
        let opts = CheckOptions {
            installed: &[],
            schemas: &NoPlugins,
            env: &env,
            evaluation: crate::Evaluation::Load,
        };
        let checked = check(&program, &resolved, &opts);
        let errors: Vec<_> = checked
            .diagnostics
            .iter()
            .filter(|d| d.diagnostic.severity == Severity::Error)
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
        let built = super::build(&program, &resolved, &checked, &opts).expect("it builds");
        (checked, built)
    }

    /// The identities of `built`'s procs, in order.
    fn proc_identities(built: &Program) -> Vec<&str> {
        built
            .procs
            .iter()
            .map(|proc| proc.origin.identity.as_str())
            .collect()
    }

    #[test]
    fn a_generic_proc_is_built_once_per_type_list() {
        // reference §6.7, §6.5: one proc for each list of types the uses give a proc that takes
        // type parameters, named by its types, a package's by its package, two whose types
        // print alike told apart by `#2`; none under the proc's own name, none for a proc no
        // use names, and one for a call of itself with the same types.
        let daemon = r##"import "shared"; import "std:int"; import "std:json"

first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  nil
}

swap[A, B] :: proc(a: A, b: B) -> B, A {
  return b, a
}

parse[T] :: proc(text: str) -> result[T, json.Error] {
  json.decode[T](text)
}

unused[T] :: proc(x: T) -> T {
  x
}

spin[T] :: proc(x: T, n: int) -> T {
  if n > 0 {
    return spin(x, n - 1)
  }
  x
}

one :: proc() -> str {
  Row :: struct { name: str }
  row := first([ Row{ name: "夜間" } ]) ?? Row{ name: "-" }
  row.name
}

two :: proc() -> int {
  Row :: struct { seats: int }
  row := first([ Row{ seats: 1 } ]) ?? Row{ seats: 0 }
  row.seats
}

report :: proc() -> str {
  a := first([ "Zoë 🦀" ]) ?? ""
  b := first[int]([ 1 ]) ?? 0
  c := shared.first([ 2 ]) ?? 0
  d: list[int] = ok(parse("[1]")) ?? [ ]
  e, f := swap[str, int]("x", 1)
  g := spin(3, 2)
  "#{a} #{int.to_str(b)} #{int.to_str(c)} #{int.to_str(len(d))} #{int.to_str(e)} #{f}#{int.to_str(g)}"
}
"##;
        let shared =
            "first[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  nil\n}\n";
        let (_, built) =
            checked_and_built(&[("daemon.afk", daemon), ("shared/shared.afk", shared)]);
        let procs = proc_identities(&built);
        for want in [
            "first[Row]",
            "first[Row]#2",
            "first[str]",
            "first[int]",
            "shared.first[int]",
            "parse[list[int]]",
            "swap[str, int]",
            "spin[int]",
        ] {
            assert_eq!(
                procs.iter().filter(|&&identity| identity == want).count(),
                1,
                "{want} in {procs:?}"
            );
        }
        for bare in ["first", "shared.first", "swap", "parse", "spin"] {
            assert!(!procs.contains(&bare), "{bare} in {procs:?}");
        }
        assert!(
            !procs.iter().any(|identity| identity.starts_with("unused")),
            "{procs:?}"
        );
        assert_eq!(procs.iter().filter(|p| p.starts_with("spin")).count(), 1);
        // Every call names an instance, so no call names the proc it was built from.
        let lowered = format!("{built:?}");
        assert!(lowered.contains("callee: Proc(\"spin[int]\")"), "{lowered}");
        assert!(!lowered.contains("callee: Proc(\"first\")"), "{lowered}");
    }

    #[test]
    fn a_generic_procs_local_definitions_are_built_once() {
        // reference §6.7, §5.4: a proc that takes type parameters, built for two types, builds
        // its local proc, its local agent and the agent a local makes once, under its own
        // identity, so no `#2` copy is made.
        let daemon = r##"import "ai:claude"; import "std:json"

parse[T] :: proc(text: str) -> result[T, json.Error] {
  helper :: proc(s: str) -> str {
    s
  }
  writer :: agent(claude) { model "haiku" }
  made := claude.agent(model="haiku")
  said := ok(ask writer("read — 日本")) ?? ""
  again := ok(ask made(said)) ?? ""
  json.decode[T](helper("#{text}#{again}"))
}

report :: proc() -> int {
  a: list[int] = ok(parse("[1]")) ?? [ ]
  b: list[str] = ok(parse("[\"x\"]")) ?? [ ]
  len(a) + len(b)
}
"##;
        let (_, built) = checked_and_built(&[("daemon.afk", daemon)]);
        let procs = proc_identities(&built);
        assert!(procs.contains(&"parse[list[int]]"), "{procs:?}");
        assert!(procs.contains(&"parse[list[str]]"), "{procs:?}");
        assert_eq!(
            procs
                .iter()
                .filter(|p| p.starts_with("parse::"))
                .collect::<Vec<_>>(),
            [&"parse::helper"]
        );
        let agents: Vec<&str> = built
            .agents
            .iter()
            .map(|agent| agent.origin.identity.as_str())
            .collect();
        assert_eq!(agents, ["parse::writer", "parse::made"]);
    }

    #[test]
    fn a_generic_structs_reply_shape_writes_its_types() {
        // reference §2.5, §7.4: a call that replies with a struct that takes type parameters
        // gets the struct's shape with its types written in, under a `$defs` key of plain
        // word characters.
        use crate::ir::{Expr, SendReply, StmtKind};

        let daemon = r#"import "ai:claude"

Box[T] :: struct { value: T, seen: list[T] }

judge :: agent(claude) { model "haiku" }

go :: proc() {
  _ = ask judge[Box[int?]]("rate it")
}
"#;
        let (checked, built) = checked_and_built(&[("daemon.afk", daemon)]);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        assert_eq!(built.agents[0].reply, None, "an agent takes no reply type");
        let go = built
            .procs
            .iter()
            .find(|proc| proc.origin.identity == "go")
            .expect("the proc");
        let reply = go
            .code
            .body
            .stmts
            .iter()
            .find_map(|stmt| match &stmt.kind {
                StmtKind::Discard(Expr::Send {
                    reply: SendReply::Typed(shape),
                    ..
                }) => Some(shape),
                _ => None,
            })
            .expect("a send that names its reply shape");
        let [boxed] = reply.structs.as_slice() else {
            panic!("one struct, not {:?}", reply.structs);
        };
        assert_eq!(
            (boxed.name.as_str(), boxed.def.as_str()),
            ("Box[int?]", "Box_int")
        );
        let maybe = Shape::Optional(Box::new(Shape::Int));
        let fields: Vec<(&str, &Shape)> = boxed
            .fields
            .iter()
            .map(|field| (field.name.as_str(), &field.shape))
            .collect();
        assert_eq!(
            fields,
            [
                ("value", &maybe),
                ("seen", &Shape::List(Box::new(maybe.clone())))
            ]
        );
    }

    #[test]
    fn a_generic_procs_default_names_its_instance_per_enclosing_instance() {
        // reference §6.7: a default whose proc type names the enclosing proc's own type
        // parameter names the instance that type gives in each instance of the enclosing
        // proc, a proc named there and one a call gives at load alike.
        let daemon = r##"import "std:int"

first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  nil
}

pick[U] :: proc() -> proc(xs: list[U]) -> U? {
  first
}

apply[T] :: proc(
  xs: list[T],
  by: proc(xs: list[T]) -> T? = first,
  made: proc(xs: list[T]) -> T? = pick[T](),
) -> T? {
  by(xs) ?? made(xs)
}

report :: proc() -> str {
  n := apply([ 1 ]) ?? 0
  s := apply([ "夜" ]) ?? ""
  "#{int.to_str(n)} #{s}"
}
"##;
        let (_, built) = checked_and_built(&[("daemon.afk", daemon)]);
        for (instance, want) in [("apply[int]", "first[int]"), ("apply[str]", "first[str]")] {
            let proc = built
                .procs
                .iter()
                .find(|proc| proc.origin.identity == instance)
                .unwrap_or_else(|| panic!("{instance} in {:?}", proc_identities(&built)));
            let defaults: Vec<&Option<Value>> = proc
                .code
                .params
                .iter()
                .skip(1)
                .map(|param| &param.default)
                .collect();
            let named = Some(Value::Proc(ProcRef::Named(want.to_owned())));
            assert_eq!(defaults, [&named, &named], "{instance}");
        }
    }

    /// The line, from 1, of the first line of `src` that holds `marker`.
    fn line_of(src: &str, marker: &str) -> usize {
        src.lines()
            .position(|line| line.contains(marker))
            .unwrap_or_else(|| panic!("{marker} in {src}"))
            + 1
    }

    /// The proc of `built` with identity `identity`.
    fn proc_named<'p>(built: &'p Program, identity: &str) -> &'p crate::ir::Proc {
        built
            .procs
            .iter()
            .find(|proc| proc.origin.identity == identity)
            .unwrap_or_else(|| panic!("{identity} in {:?}", proc_identities(built)))
    }

    /// The names of `proc`'s parameters, `~` before a named-only one.
    fn param_names(proc: &crate::ir::Proc) -> Vec<String> {
        proc.code
            .params
            .iter()
            .map(|param| {
                let tilde = if param.named_only { "~" } else { "" };
                format!("{tilde}{}", param.name)
            })
            .collect()
    }

    #[test]
    fn a_proc_written_inline_is_a_hidden_proc_named_for_what_holds_it_and_its_line() {
        // reference §6.4: `<holder>::proc@<line>`, the holder the proc, the service's slot or
        // the instance of a proc that takes type parameters whose code writes it, and `#2` for
        // a second on a line.
        let src = r#"import "afkd"; import "svc:manual"; import "std:list"

review :: proc(words: list[str]) -> list[str] {
  list.filter(words, proc(n: str) -> bool { len(n) > 2 }) // in a proc
}

twice :: proc(words: list[str]) -> list[int] {
  list.map(list.filter(words, proc(n) { len(n) > 1 }), proc(n) { len(n) }) // two on a line
}

keep[T] :: proc(xs: list[T]) -> list[T] {
  list.filter(xs, proc(x: T) -> bool { true }) // in an instance
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = list.filter([ "日本" ], proc(n: str) -> bool { len(n) > 1 }) // in a slot
    _ = keep([ 1 ])
  }
}
"#;
        let (_, built) = checked_and_built(&[("daemon.afk", src)]);
        let at = |marker| line_of(src, marker);
        let want = [
            format!("review::proc@{}", at("in a proc")),
            format!("twice::proc@{}", at("two on a line")),
            format!("twice::proc@{}#2", at("two on a line")),
            format!("keep[int]::proc@{}", at("in an instance")),
            format!("site::on_run::proc@{}", at("in a slot")),
        ];
        let procs = proc_identities(&built);
        for identity in &want {
            assert_eq!(
                procs.iter().filter(|p| *p == identity).count(),
                1,
                "{identity} in {procs:?}"
            );
        }
        // No other proc is named for a line, and none is an agent's tool.
        assert_eq!(
            procs.iter().filter(|p| p.contains("::proc@")).count(),
            want.len()
        );
        assert_eq!(proc_named(&built, &want[0]).tools.len(), 0);
        // The value is the hidden proc by identity, with nothing copied.
        let lowered = format!("{built:?}");
        assert!(
            lowered.contains(&format!("Inline {{ proc: \"{}\", copies: [] }}", want[0])),
            "{lowered}"
        );
        // Written for a line, each is named the same by the run tree.
        assert_eq!(crate::written_name(&want[2]), want[1]);
        assert_eq!(
            crate::written_name(&want[4]),
            format!("on_run::proc@{}", at("in a slot"))
        );
    }

    #[test]
    fn a_proc_written_inline_takes_the_locals_it_reads_as_named_only_parameters() {
        // reference §6.4: its copies are the locals and parameters of the code around it that it
        // reads, in the order it first reads them, and a proc written inside it that reads one
        // makes the outer one copy it too.
        let src = r##"import "std:int"

nest :: proc(min: int, tag: str) -> proc(n: str) -> proc(m: str) -> str {
  proc(n: str) -> proc(m: str) -> str {
    proc(m: str) -> str { "#{n}#{m}#{tag}#{int.to_str(min)}" }
  }
}
"##;
        let (_, built) = checked_and_built(&[("daemon.afk", src)]);
        let outer = format!("nest::proc@{}", line_of(src, "  proc(n: str)"));
        let inner = format!("{outer}::proc@{}", line_of(src, "    proc(m: str)"));
        assert_eq!(
            param_names(proc_named(&built, &outer)),
            ["n", "~tag", "~min"]
        );
        assert_eq!(
            param_names(proc_named(&built, &inner)),
            ["m", "~n", "~tag", "~min"]
        );
        let lowered = format!("{built:?}");
        for want in [
            format!("Inline {{ proc: \"{outer}\", copies: [\"tag\", \"min\"] }}"),
            format!("Inline {{ proc: \"{inner}\", copies: [\"n\", \"tag\", \"min\"] }}"),
        ] {
            assert!(lowered.contains(&want), "{want} in {lowered}");
        }
    }

    #[test]
    fn a_local_proc_inside_a_proc_written_inline_reads_its_own_parameter_and_copies_nothing() {
        // reference §5.4, §6.4: the local `::` proc is hoisted under the owner around the inline
        // proc, as `go::helper`, not under the inline proc's line. The inline proc reads nothing
        // of the code around it for it: no copy, and the helper's `x` is its own local.
        let src = r"go :: proc(words: list[str]) -> list[str] {
  list.map(words, proc(w: str) -> str {
    helper :: proc(x: str) -> str { x }
    helper(w)
  })
}
";
        let src = format!("import \"std:list\"\n\n{src}");
        let (_, built) = checked_and_built(&[("daemon.afk", &src)]);
        let inline = format!("go::proc@{}", line_of(&src, "proc(w: str)"));
        assert_eq!(param_names(proc_named(&built, &inline)), ["w"]);
        let helper = proc_named(&built, "go::helper");
        assert_eq!(param_names(helper), ["x"]);
        assert_eq!(
            helper.code.body.stmts[0].kind,
            crate::ir::StmtKind::Return(vec![crate::ir::Expr::Local("x".to_owned())])
        );
        let lowered = format!("{built:?}");
        assert!(
            lowered.contains(&format!("Inline {{ proc: \"{inline}\", copies: [] }}")),
            "{lowered}"
        );
    }

    #[test]
    fn value_calls_are_exactly_the_value_callees() {
        // The checker marks each call through a value of a proc type; the builder, which
        // has no types, lowers exactly those to `Callee::Value`, and nothing else is a
        // call through a value.
        for src in [
            include_str!("../../tests/fixtures/proc_values/checks.afk"),
            include_str!("../../tests/fixtures/proc_values/positions.afk"),
        ] {
            let (checked, built) = checked_and_built(&[("daemon.afk", src)]);
            // The IR keeps no spans, so its callees are counted through its debug form.
            let lowered = format!("{built:?}");
            assert!(!checked.value_calls.is_empty());
            assert_eq!(
                lowered.matches("callee: Value(").count(),
                checked.value_calls.len()
            );
            assert_eq!(lowered.matches("callee: Slot").count(), 0);
        }
    }

    #[test]
    fn agent_calls_are_exactly_the_sends() {
        // The checker marks each call of an agent or a session; the builder lowers exactly
        // those to a send, and a proc's call or a call through a proc value beside them
        // stays a call.
        let src = r##"import "afkd"; import "svc:manual"; import "ai:claude"; import "ai:codex"

coder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

Crew :: struct { critic: claude.Agent }

consult :: proc(a: claude.Agent, chat: claude.Session) -> str {
  first := ask a("from a parameter — 日本")
  again := ask chat("and now?")
  return "#{ok(first) ?? ""} #{ok(again) ?? ""}"
}

label :: proc(n: str) -> str {
  return "#{n} ✓"
}

site :: service(manual) {
  jail unconfined
  on_run proc(run: afkd.Run) {
    n := ok(ask coder("count ✓")) ?? ""
    local :: agent(claude) { model "haiku" }
    l := ask local(`
      Read the plan.
      `
    )
    held := reviewer
    h := ask held("again")
    for each in [coder] {
      _ = ask each("once more")
    }
    crew := Crew{ critic: coder }
    c := ask crew.critic("from a field")
    chat := claude.session(coder)
    said := consult(coder, chat)
    deep := ask coder("go deep — 日本", model="claude-opus-5", effort=High)
    show := label
    $ echo "#{show(n)} #{ok(l) ?? ""} #{ok(h) ?? ""} #{ok(c) ?? ""} #{said} #{ok(deep) ?? ""}"
  }
}
"##;
        let (checked, built) = checked_and_built(&[("daemon.afk", src)]);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        // The IR keeps no spans, so its sends are counted through its debug form.
        let lowered = format!("{built:?}");
        assert_eq!(checked.agent_calls.len(), 8);
        assert_eq!(lowered.matches("Send {").count(), checked.agent_calls.len());
        // The one call that sets its own settings carries them, its effort as a word.
        assert!(
            lowered.contains(
                "settings: [MadeArg { key: \"model\", line: 36, \
                 value: Value(Str(\"claude-opus-5\")), word: false }, \
                 MadeArg { key: \"effort\", line: 36, value: Value(Str(\"High\")), word: true }]"
            ),
            "{lowered}"
        );
        assert_eq!(lowered.matches("MadeArg {").count(), 2);
        assert_eq!(
            lowered.matches("callee: Value(").count(),
            checked.value_calls.len()
        );
        assert_eq!(lowered.matches("callee: Slot").count(), 0);
    }

    #[test]
    fn a_call_that_names_its_reply_type_sends_with_it() {
        // `ask agent[T](p)` lowers to a send to the agent itself, never to an index read, with
        // the reply the call names: `[str]` text, any other `[T]` its shape, and a call with no
        // brackets text too, an agent taking no reply type of its own.
        use crate::ir::{Expr, SendReply, StmtKind};

        let src = r##"import "afkd"; import "svc:manual"; import "ai:claude"; import "std:int"; import "std:str"

Level :: enum { Low, High }

plain :: agent(claude) { model "sonnet" }
finder :: agent(claude) { model "sonnet" }

asks :: proc(chat: claude.Session) {
  a := ask plain[int]("1+1 — 日本")
  b := ask finder[str]("find")
  c := ask finder[Level]("how bad?")
  d := ask chat[list[str]]("and now?")
  e := ask plain("as before")
  $ echo "#{int.to_str(ok(a) ?? 0)} #{ok(b) ?? ""} #{str.from_enum(ok(c) ?? Low)} #{int.to_str(len(ok(d) ?? []))} #{ok(e) ?? ""}"
}

site :: service(manual) {
  jail unconfined
  on_run proc(_run: afkd.Run) {
    asks(claude.session(plain))
  }
}
"##;
        let (checked, built) = checked_and_built(&[("daemon.afk", src)]);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let asks = built
            .procs
            .iter()
            .find(|proc| proc.origin.identity == "asks")
            .expect("the proc");
        let sends: Vec<(&Expr, &SendReply)> = asks
            .code
            .body
            .stmts
            .iter()
            .filter_map(|stmt| match &stmt.kind {
                StmtKind::Let {
                    value: Expr::Send { agent, reply, .. },
                    ..
                } => Some((&**agent, reply)),
                _ => None,
            })
            .collect();
        assert_eq!(sends.len(), 5, "{sends:?}");
        for (agent, _) in &sends {
            assert!(matches!(agent, Expr::Def(_) | Expr::Local(_)), "{agent:?}");
        }
        let typed = |reply: &SendReply| match reply {
            SendReply::Typed(shape) => Some(shape.shown.clone()),
            SendReply::Text => None,
        };
        assert_eq!(typed(sends[0].1).as_deref(), Some("int"));
        assert_eq!(sends[1].1, &SendReply::Text);
        assert_eq!(typed(sends[2].1).as_deref(), Some("Level"));
        assert_eq!(typed(sends[3].1).as_deref(), Some("list[str]"));
        assert_eq!(sends[4].1, &SendReply::Text);
    }
}
