//! The type checker (reference §2-§11, §13-§15): the §16.3 "Types", "Procs", "Calls" and
//! "Statements" checks, and, against the [`schema`](crate::schema)s, the settings, services,
//! agents, daemon and plugin checks and the §16.4 warnings. It runs after
//! [`resolve`](crate::resolve()) and gives each expression a [`Type`]. Where the resolver
//! or the constant evaluator already reported, it gives [`Type::Unknown`], which fits
//! everything, so one mistake is one error; the decisions the spec leaves to the checker
//! are pinned by its tests.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::Arc;

use crate::agent::{self, AgentDecl};
use crate::ast::{
    self, kind_written, Arg, BinaryOp, Block, Body, DeclValue, DefKind, Definition, Else, Expr,
    ExprKind, FieldInit, ForHead, ForIter, ForStmt, Ident, IfStmt, Item, KindForm, MapEntry,
    MatchStmt, Member, ParallelBody, PatternKind, Proc, QName, SettingValue, ShellLine, SlotParam,
    Stmt, StmtKind, StrLit, StrPart, UnaryOp,
};
use crate::collection::{self, StdType};
use crate::consts::{self, Value};
use crate::csv;
use crate::diag::{Diagnostic, Lint, Severity, Span};
use crate::doc::ProcDoc;
use crate::endpoint::daemon_endpoint;
use crate::frames::{Frames, Named};
use crate::inspected::Inspected;
use crate::ir;
use crate::lexer::{self, is_identifier, Keyword, TokenKind};
use crate::model::MAX_QUEUE_WEIGHT;
use crate::namespace::fold_name;
use crate::package::{
    is_main, settle, FileDiagnostic, FileId, InstalledPlugin, LoadedFile, PluginShape, Program,
    MAIN,
};
use crate::parser::{self, MAX_DEPTH};
use crate::pkgdoc;
use crate::re::{self, PatternErrorKind, SyntaxFault};
use crate::reply::ReplyShape;
use crate::resolve::{
    and_list, flatten, identity, member_key, member_span, named_in, reads, std_member_hint,
    str_twin_hint, type_not_value, BodyHeader, Evaluation, Origin, Resolved, Target, LITERALS,
    PRELUDE,
};
use crate::schema::{
    or_list, CallSchema, ParamType, PluginSchema, Schemas, StructSchema, ValueType, HANDLE_CORE,
    TOOLS_GO_IN_ALLOW,
};
use crate::stdlib::{self, StdFn};
use crate::suggest::{habit_hint, nearest, snippet};
use crate::tool::{ProcTool, TOOLS};
use crate::types::{
    agent_field, agent_fields, article, builtin_field, failure_field, kind_text, same_type,
    show_types, type_vars, with_article as a, worker_type, AgentKind, EnumType, ErrorOf, ParamTy,
    Presence, ProcParam, ProcSig, SigParam, Signature, Type, AGENT_TYPES, ERROR_FIELDS,
    HTTP_RESPONSE_FIELDS, INTERPOLATES_HINT, SERVICE_FIELDS,
};

use generic::{type_param_hint, Reading};
use instance::GenericSites;
pub(crate) use instance::{names_proc, ProcInstances};
use settings::call_sig;
pub(crate) use settings::{find_kind, FoundKind, CONSTANT_AGENT_CALL, LOCAL_AGENT_BLOCK};
use shown::ShownTypes;
pub(crate) use tools::ToolsGiven;
use value::{Gives, Joined, Want};

mod bound;
mod generic;
mod generic_struct;
mod higher;
mod instance;
mod members;
mod push_loop;
mod rebuilt_arm;
mod reply;
mod settings;
mod sh_interp;
mod shown;
mod tools;
mod value;

/// What [`check`] returns: the type errors of the program.
#[derive(Debug)]
pub struct Checked {
    /// Every error, ordered by file, then by where it starts.
    pub diagnostics: Vec<FileDiagnostic>,
    /// The callee of each call through a value of a proc type (§8.1), by file and span:
    /// what tells the IR builder, which has no types, `c.run()` from a field's call.
    pub(crate) value_calls: HashSet<(FileId, Span)>,
    /// The callee of each call of an agent or a session with its prompt (§9.3), by file and
    /// span: what tells the IR builder, which has no types, `ask critic(p)` from a proc's call.
    pub(crate) agent_calls: HashSet<(FileId, Span)>,
    /// The callee of each `math.sum` over a `list[float]` (§14.15), by file and span: an
    /// empty list sums to `0.0` there, not `0`.
    pub(crate) float_sums: HashSet<(FileId, Span)>,
    /// The shape of each agent's reply that is not text (§9.3), by the agent's file and
    /// name: what the IR builder hands the engine to decode a reply with.
    pub(crate) agent_replies: HashMap<(FileId, Span), ReplyShape>,
    /// The reply type each asked call names, `ask critic[T](prompt)` (§9.3), by the whole
    /// callee's file and span, `critic[T]`: its shape, or `None` for text, `[str]`. A call that
    /// names none is not in it.
    pub(crate) call_replies: HashMap<(FileId, Span), Option<ReplyShape>>,
    /// Each local that a call makes an agent for, `writer := claude.agent(…)` (§9.1), by
    /// its file and name, with the block that declares its settings: what tells the IR
    /// builder, which has no types, the call from a proc's, and what a hint writes.
    pub(crate) made_agents: HashMap<(FileId, Span), String>,
    /// The shape of the type each `json.decode` call names (§14.10), by the callee's file
    /// and span: what the IR builder hands the engine to decode the text with.
    pub(crate) decode_shapes: HashMap<(FileId, Span), ReplyShape>,
    /// The shape of the value each `json.encode` call writes (§14.10), by the callee's file
    /// and span: what the IR builder hands the engine to write the text with.
    pub(crate) encode_shapes: HashMap<(FileId, Span), ReplyShape>,
    /// The callee of each call that builds an enum's member (§5.2), by file and span, with
    /// the member's name: what tells the IR builder, which has no types, `Build.Failed(…)`
    /// from a call of a package's proc.
    pub(crate) member_calls: HashMap<(FileId, Span), String>,
    /// Each bare word that is an enum's member where its enum is expected (§5.2), by file and
    /// span, with the member's name: what tells the IR builder, which has no types, `High`
    /// from a local or a constant of that spelling.
    pub(crate) member_words: HashMap<(FileId, Span), String>,
    /// The callee of each `Ok(…)` or `Err(…)` that builds a result where one is expected
    /// (§5.4), by file and span: `true` for `Ok`.
    pub(crate) result_calls: HashMap<(FileId, Span), bool>,
    /// What each proc is as an agent's tool (§9.8), once for each set of parameters an
    /// `fn.partial` of it sets, by the proc's file and name's span: the cards the IR builder
    /// hands the engine to find a proc value's tool by.
    pub(crate) proc_tools: HashMap<(FileId, Span), Vec<ProcTool>>,
    /// Each `~tools` argument taken as an agent's procs (§9.8), by its file and name's span,
    /// with the types of its items: what tells the IR builder, which has no kinds, `~tools`
    /// from a plugin kind's own setting `tools`.
    pub(crate) tool_lists: HashMap<(FileId, Span), ToolsGiven>,
    /// Each proc that takes type parameters as the IR builder builds it, once per list of
    /// types its uses give it (§8.7), with what names each instance.
    pub(crate) proc_instances: ProcInstances,
    /// Each assignment target that ends in a plugin struct's `secret` field (§16.3), by file
    /// and span: `ws.api_key = …`, a `+=` and a destructuring's target alike. What tells the
    /// IR builder, which has no types, to mask what the statement stores there.
    pub(crate) secret_places: HashSet<(FileId, Span)>,
    /// How many values each proc written inline returns (§6.4), by file and the proc's span:
    /// what tells the IR builder, which has no types, whether its body's last expression is
    /// returned, as the types it reads from the type it fits leave it no `->` to count.
    pub(crate) inline_returns: HashMap<(FileId, Span), usize>,
    /// The shape of the type each `inspect` of a test is passed (§3.8), by file and the call's
    /// span: what tells the writer a `str` that is a member from one that is not.
    pub(crate) inspected: Inspected,
    /// The type of each top-level constant, by its package and name: what `afkd doc` shows
    /// beside the value the resolver read. Empty unless [`check_with_const_types`] checked:
    /// a load that runs a config has no use for them, and a config of thousands of deep
    /// constants would hold a second copy of their types.
    pub const_types: BTreeMap<(String, String), Type>,
}

/// What [`check`] needs besides the program.
pub struct CheckOptions<'a> {
    /// The installed plugins, the list [`LoadOptions`](crate::LoadOptions) had.
    pub installed: &'a [InstalledPlugin],
    /// The installed plugins' schemas, from their manifests.
    pub schemas: &'a dyn Schemas,
    /// The daemon's environment, which `env.get(name)` reads at load (§14.6): the one
    /// [`ResolveOptions`](crate::ResolveOptions) had.
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// Whether the settings and the plugins' config files read values, as a machine's load
    /// reads them, or are only typed: the one [`ResolveOptions`](crate::ResolveOptions) had.
    pub evaluation: Evaluation,
}

impl<'a> CheckOptions<'a> {
    /// Options that read the process environment, a value that is not UTF-8 lossily.
    pub fn new(installed: &'a [InstalledPlugin], schemas: &'a dyn Schemas) -> Self {
        Self {
            installed,
            schemas,
            env: &crate::resolve::process_env,
            evaluation: Evaluation::Load,
        }
    }
}

impl std::fmt::Debug for CheckOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckOptions")
            .field("installed", &self.installed)
            .field("evaluation", &self.evaluation)
            .finish_non_exhaustive()
    }
}

/// Type-checks `program`, which `resolved` resolved, and checks its settings, its
/// `daemon` block and its companions' and providers' config files against their schemas.
#[must_use]
pub fn check<'p>(
    program: &'p Program,
    resolved: &Resolved<'p>,
    opts: &CheckOptions<'_>,
) -> Checked {
    check_stages(program, resolved, opts, false)
}

/// [`check`], which also fills [`Checked::const_types`]: what `afkd doc` asks for.
#[must_use]
pub fn check_with_const_types<'p>(
    program: &'p Program,
    resolved: &Resolved<'p>,
    opts: &CheckOptions<'_>,
) -> Checked {
    check_stages(program, resolved, opts, true)
}

fn check_stages<'p>(
    program: &'p Program,
    resolved: &Resolved<'p>,
    opts: &CheckOptions<'_>,
    const_types: bool,
) -> Checked {
    let mut checker = Checker::new(program, resolved, opts);
    checker.walk_all();
    checker.instantiate();
    checker.script_rules();
    checker.reach();
    checker.unconfined_agents();
    checker.plugin_configs();
    checker.finish(const_types)
}

/// What is wrong with a script's `main` signature (§3.7), with the form its hint writes.
enum MainFault {
    /// A parameter is an `afkd.Run`, which a script's `main` is never passed.
    TakesRun(&'static str),
    /// Any other signature than `()` or `(list[str])`.
    Other(&'static str),
}

/// A script's `main` that takes no arguments, as a hint writes it.
const MAIN_NO_ARGS: &str = "main :: proc()";
/// A script's `main` that takes its arguments, as a hint writes it.
const MAIN_WITH_ARGS: &str = "main :: proc(args: list[str])";

/// What is wrong with `sig` as a script's `main` (§3.7), or `None` when it is one of the
/// two signatures: `()` or `(list[str])`, the parameter positional and required,
/// returning nothing. A parameter type already reported fits, and is not a run.
fn script_main_fault(sig: &Signature) -> Option<MainFault> {
    let is_run = |param: &SigParam| matches!(param.ty, ParamTy::Is(Type::Run));
    if sig.params.iter().any(is_run) {
        let form = if sig.params.iter().all(is_run) {
            MAIN_NO_ARGS
        } else {
            MAIN_WITH_ARGS
        };
        return Some(MainFault::TakesRun(form));
    }
    let args = Type::List(Box::new(Type::String));
    let takes_args = |param: &SigParam| {
        matches!(&param.ty, ParamTy::Is(ty) if *ty == args || *ty == Type::Unknown)
            && !param.named_only
            && !param.mutable
            && param.presence == Presence::Required
    };
    let fits = sig.rets.is_empty()
        && match sig.params.as_slice() {
            [] => true,
            [list] => takes_args(list),
            _ => false,
        };
    if fits {
        return None;
    }
    let form = if sig.params.is_empty() {
        MAIN_NO_ARGS
    } else {
        MAIN_WITH_ARGS
    };
    Some(MainFault::Other(form))
}

/// Whether `decl` is a definition of `kind`.
fn defines(decl: &ast::Decl, kind: DefKind) -> bool {
    matches!(&decl.value, DeclValue::Def(def) if def.kind == kind)
}

/// A declaration, by address: every declaration of the program lives as long as it.
type DeclKey = *const ast::Decl;

fn key(decl: &ast::Decl) -> DeclKey {
    decl
}

/// A struct field, by address.
type StructFieldKey = *const ast::FieldDecl;

/// Where a declaration is: its file and its package.
struct DeclSite<'a> {
    decl: &'a ast::Decl,
    /// Its comments: a local one's statement's.
    trivia: &'a ast::Trivia,
    file: FileId,
    pkg: &'a str,
}

/// A service or queue of the program, which a daemon call's literal names (§14.3, §14.4).
struct DaemonName {
    /// Its qualified identity (§3.6): `develop`, `lunchbox.develop`.
    identity: String,
    /// [`DefKind::Service`] or [`DefKind::Queue`].
    kind: DefKind,
    /// Where it is declared, for the did-you-mean.
    at: (FileId, Span),
}

/// The daemon call a service or lane argument is bound in: its span, the callee as the file
/// writes it, and whether it passes more than that argument.
#[derive(Clone, Copy)]
struct DaemonCall<'s> {
    span: Span,
    callee: &'s str,
    others: bool,
}

/// A declared service or queue written by its name where a daemon call takes a string, as
/// the string it stands for.
enum WrittenName {
    /// `develop` or `lunchbox.develop`: the identity.
    Whole(String),
    /// `develop.1` or `develop[i]`: the text of the string literal naming the copy.
    Copy(String),
}

/// Code a call can reach, a node of the §8.2 call graph: a proc, or a proc field a struct
/// constant writes in place, by the constant and the setting's index in its body (§5.3).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Node {
    Proc(DeclKey),
    Slot(DeclKey, usize),
}

/// Code that runs: a service's code slot, by index into [`Checker::slots`], or a node
/// of the call graph.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Owner {
    Slot(usize),
    Code(Node),
}

/// What a call reaches: one node; or, through a value of a proc type, every proc of the type
/// the program uses as a value (§8.2).
#[derive(Clone, PartialEq, Eq)]
enum To {
    Node(Node),
    AnyProc(Arc<ProcSig>),
}

/// A call that reaches `to` from code `from`, and whether a jail is in force at the call
/// (§8.2).
struct Edge {
    from: Owner,
    to: To,
    jailed: bool,
}

/// A call of an agent or a session in code `owner`, at `span` in `file`: the callee's
/// span, and whether a jail is in force there (§8.2). An agent and a session are judged
/// alike.
struct AgentSend {
    owner: Owner,
    file: FileId,
    span: Span,
    jailed: bool,
}

/// A service's code slot, for the agents it reaches (§9.4).
struct Slot<'a> {
    service: &'a ast::Decl,
    /// The service's file.
    file: FileId,
    /// `on_run`, `on_claim`, …
    key: String,
    /// The service's trigger kind as written.
    kind: String,
    /// Whether that kind claims work.
    claims: bool,
}

/// An agent's `session Per_Item` (§7.5, §9.4): the file and span of the word, and the
/// `<package>.session` a hint can name, which only a kind declared with sessions has.
struct PerItem {
    file: FileId,
    span: Span,
    session: Option<String>,
}

struct Checker<'a> {
    program: &'a Program,
    resolved: &'a Resolved<'a>,
    opts: &'a CheckOptions<'a>,
    /// Every declaration's site.
    sites: HashMap<DeclKey, DeclSite<'a>>,
    /// Each constant's type, once typed.
    consts: HashMap<DeclKey, Type>,
    /// The constants being typed, so a cycle, which the evaluator reports, ends.
    typing: HashSet<DeclKey>,
    /// Each proc's signature, once built.
    sigs: HashMap<DeclKey, Rc<Signature>>,
    /// The procs whose signatures are being built, so a default that names its own proc
    /// as a value ends.
    sig_building: HashSet<DeclKey>,
    /// Each `name := default` struct field's type, its default's, once typed.
    struct_field_types: HashMap<StructFieldKey, Type>,
    /// The `name := default` struct fields being typed, so a cycle, which the evaluator
    /// reports, ends.
    struct_field_typing: HashSet<StructFieldKey>,
    /// Each proc used as a value anywhere (§8.1), with its type, in walk order: what a
    /// call through a value of a proc type reaches.
    proc_values: Vec<(DeclKey, Arc<ProcSig>)>,
    /// The type of each value `fn.compose` gives (§14.21), with the types of its two procs:
    /// a call through a value of that type reaches what a call through either reaches.
    composed: Vec<(Arc<ProcSig>, [Arc<ProcSig>; 2])>,
    /// The callee of each call through a value of a proc type, by file and span.
    value_calls: HashSet<(FileId, Span)>,
    /// The callee of each call of an agent or a session, by file and span.
    agent_calls: HashSet<(FileId, Span)>,
    /// Each call that stands under an `ask` (§7.3), by file and span: set by the `ask`
    /// before its operand is checked, so the call sees it.
    asked: HashSet<(FileId, Span)>,
    /// Each call typed `!`, `fail(…)` or a call of a proc that returns `!` (§8.1), by file
    /// and span, so a statement that is one ends its path.
    never_calls: HashSet<(FileId, Span)>,
    /// Each brace literal that is a fake's answer, by file and span, with the type it is typed
    /// as, not as a map (§14.28): `test.fake_sh`'s `Err(…)` is an `afkd.Process_Error`, and
    /// `test.fake_http`'s `Ok(…)` and `Err(…)` a `net.Http_Response` and a `net.Http_Error`.
    fake_literals: HashMap<(FileId, Span), Type>,
    /// The read a `mut` argument passes (§6.6), by file and span, which is the place the call
    /// writes: a list's item, typed as it is, never as a `T?` the read may be.
    mut_reads: HashSet<(FileId, Span)>,
    /// The callee of each `math.sum` over a `list[float]`, by file and span.
    float_sums: HashSet<(FileId, Span)>,
    /// The shape of the type each `inspect` is passed, by file and the call's span.
    inspected: Inspected,
    /// Each `fail(…)` on the right of `??` in a constant's own value, by file and span: it
    /// runs at load, failing the load when the left side gives no value (§5.2), so it is
    /// checked as a call where any other `fail(…)` there is the evaluator's to refuse.
    load_fallback_fails: HashSet<(FileId, Span)>,
    /// Each `+` that is an operand of another `+` (parentheses aside), by file and span:
    /// set before the operands are typed, so a join there hands its leaves up (§3.2).
    join_operands: HashSet<(FileId, Span)>,
    /// The leaves of each `+` in `join_operands` that joins strings, by file and span,
    /// each with its type: the `+` above reports one error for the whole chain.
    joins: HashMap<(FileId, Span), Vec<(&'a Expr, Type)>>,
    /// The shape of each agent's reply that is not text, by the agent's file and name.
    agent_replies: HashMap<(FileId, Span), ReplyShape>,
    /// The reply type each asked call names, by the whole callee's file and span.
    call_replies: HashMap<(FileId, Span), Option<ReplyShape>>,
    /// Each local a call makes an agent for, by its file and name, with the block that
    /// declares its settings.
    made_agents: HashMap<(FileId, Span), String>,
    /// The shape of the type each `json.decode` call names, by the callee's file and span.
    decode_shapes: HashMap<(FileId, Span), ReplyShape>,
    /// The declared type of the local each call goes to through `??` whose callee takes a
    /// type it is not given in brackets, `json.decode` (§14.10) or a proc that takes type
    /// parameters (§8.7), by the callee's file and span.
    reads_into: HashMap<(FileId, Span), Type>,
    /// The shape of the value each `json.encode` call writes, by the callee's file and span.
    encode_shapes: HashMap<(FileId, Span), ReplyShape>,
    /// The callee of each member build, by file and span, with the member's name.
    member_calls: HashMap<(FileId, Span), String>,
    /// Each bare word that is a member where its enum is expected, by file and span.
    member_words: HashMap<(FileId, Span), String>,
    /// The callee of each `Ok(…)` or `Err(…)` that builds a result, by file and span.
    result_calls: HashMap<(FileId, Span), bool>,
    /// Each assignment target that ends in a plugin struct's `secret` field, by file and span.
    secret_places: HashSet<(FileId, Span)>,
    /// How many values each proc written inline returns, by file and the proc's span.
    inline_returns: HashMap<(FileId, Span), usize>,
    /// Each proc used as a value or an item of `~tools`, with the names of the parameters
    /// its value leaves unset, in walk order: the uses [`ProcTool`] cards are built for.
    tool_uses: Vec<(&'a ast::Decl, Vec<String>)>,
    /// The cards of each proc's tools, by the proc's file and name's span.
    proc_tools: HashMap<(FileId, Span), Vec<ProcTool>>,
    /// What each `~tools` argument takes as an agent's procs, by its file and name's span.
    tool_lists: HashMap<(FileId, Span), ToolsGiven>,
    /// What each `fn.partial` typed as a value sets (§8.6), by the call's file and span: what
    /// a name that holds it in an agent's `tools` hands the agent (§9.8).
    partials: HashMap<(FileId, Span), bound::PartialOf<'a>>,
    /// Every service code slot walked.
    slots: Vec<Slot<'a>>,
    /// What each slot or proc calls.
    calls: Vec<Edge>,
    /// Each call of an agent or a session in a slot or proc, for the load rule that an
    /// agent runs unconfined only when the config says so (§8.2).
    agent_sends: Vec<AgentSend>,
    /// Each proc field a struct constant's body writes in place (§5.3): the constant, the
    /// setting's index in its body, and the proc type of the field. A call through a value
    /// of that type may reach it.
    field_procs: Vec<(DeclKey, usize, Arc<ProcSig>)>,
    /// Each plugin member read passed for an action parameter with a manifest
    /// `default`, by file and span: the parameter's name and its default as a config
    /// writes it, for the hint that a plugin exposes no values.
    defaulted_reads: HashMap<(FileId, Span), (String, String)>,
    /// Each agent a slot or proc names, and where the name is read.
    agent_refs: Vec<(Owner, DeclKey, Span)>,
    /// Each agent whose `session` is `Per_Item`: where that word is, and the
    /// `session` call its kind's package has.
    agent_per_item: HashMap<DeclKey, PerItem>,
    /// The constants, locals and parameters already reported as the wrong type for a
    /// use, by declaration file and start and the type the use expected.
    mistyped: HashSet<(FileId, usize, String)>,
    /// What the load has read out of its constants so far (§4.1): the evaluator's
    /// reads, then each read in code or a setting.
    reads: consts::ReadBudget,
    /// The reads in code and settings already counted, by file and start.
    charged: HashSet<(FileId, usize)>,
    /// A struct constant's fields are being typed, whose reads the evaluator counted.
    instance_fields: bool,
    /// Each sandbox's bound paths, once loaded (§10.1).
    binds: HashMap<DeclKey, Option<HashSet<String>>>,
    /// Whether `binds` were loaded past the load's read bound.
    binds_past: bool,
    /// Each struct's fields, once typed: [`Checker::struct_fields`].
    struct_fields: RefCell<HashMap<DeclKey, Rc<[StructField<'a>]>>>,
    /// The struct type each one-word name written in a file named, once: [`Checker::named_type`]
    /// of the name of a struct literal, which every literal of a file asks again.
    named_structs: RefCell<HashMap<FileId, HashMap<String, Type>>>,
    /// Every service and queue of the program, in declaration order.
    daemon_names: Vec<DaemonName>,
    /// Each enum's members, once typed: [`Checker::enum_members`].
    enum_members: RefCell<HashMap<DeclKey, Rc<[members::MemberOf<'a>]>>>,
    /// Each type alias's type, once typed: [`Checker::alias_type`].
    alias_types: RefCell<HashMap<DeclKey, Type>>,
    /// The type aliases being typed, so a cycle, which the resolver reports, ends.
    alias_typing: RefCell<HashSet<DeclKey>>,
    /// Each alias whose type is made of more than 256 types or names such an alias, and so
    /// is unknown (§5.12).
    alias_grown: RefCell<HashSet<DeclKey>>,
    /// Each written type, by where it is written, as a mismatch shows it when it names a
    /// type alias: [`Checker::record_shown`].
    shown: RefCell<ShownTypes>,
    /// Each struct that takes type parameters, once looked at, with where it holds itself
    /// with types that grow, if it does: [`Checker::holds_itself`].
    held_itself: RefCell<HashMap<DeclKey, Option<(Span, generic_struct::Held)>>>,
    /// Each call, value and decode that gives a proc that takes type parameters its types,
    /// for [`Checker::instantiate`].
    generic_sites: GenericSites<'a>,
    /// The files that are test files (§3.8): what they use makes no instance.
    test_files: HashSet<FileId>,
    /// The test block being walked, by its file and span: what it uses makes no instance.
    test_span: Option<(FileId, Span)>,
    /// The instances [`Checker::instantiate`] made.
    proc_instances: ProcInstances,
    /// Each code body's assignments and `:=` locals, indexed once, by its file and span: what
    /// an `sh` call that runs a local follows it through (§18.3).
    sh_bodies: HashMap<(FileId, Span), Rc<sh_interp::BodyIndex<'a>>>,
    /// What each local an `sh` call runs is given, by its file and declaration.
    sh_locals: HashMap<(FileId, Span), Rc<sh_interp::Given<'a>>>,
    /// The signature of each std function a call has bound against, by its namespace and
    /// name, built once, not at every call.
    std_sigs: HashMap<(Option<&'static str>, &'static str), Rc<Signature>>,
    diags: Vec<FileDiagnostic>,
}

/// A struct's field: its name, its type in the declaration's file, that file, and where
/// the type is written.
type StructField<'a> = (&'a str, Type, FileId, Span);

/// An enum's member: its name, and how a hint writes it built, `failed(…, …)`.
type EnumMember<'a> = (&'a str, String);

/// The members of the enum `decl`.
fn declared_members(decl: &ast::EnumDecl) -> Vec<EnumMember<'_>> {
    decl.members
        .iter()
        .map(|m| (m.name.name.as_str(), m.built()))
        .collect()
}

/// What an expression is evaluated for, which decides what may appear in it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Site {
    /// A proc body or code slot.
    Code,
    /// A setting's value, typed without its schema.
    Setting,
    /// A constant's value: what the constant evaluator reports there is not reported
    /// again.
    LoadTime,
    /// A parameter's default, which only literals, constants and calls at load may make
    /// (§6.2).
    Default,
}

/// The code an expression is in, for `return` and the running service.
#[derive(Clone)]
enum Code<'a> {
    /// Not in code.
    None,
    /// A code slot: of this service when it is one, its index into
    /// [`Checker::slots`] when it is a service's, whether no run is part of it (the base
    /// service's `on_start` or `on_stop`, or a hook run before the run, such as
    /// `on_claim`), and whether it was written without its parentheses, whose unknown
    /// names the resolver leaves to that error.
    Slot {
        service: Option<&'a ast::Decl>,
        slot: Option<usize>,
        runless: bool,
        no_parens: bool,
    },
    /// A proc's body, with its return types.
    Proc {
        decl: &'a ast::Decl,
        rets: Vec<Type>,
    },
    /// A test's body (§3.8): it returns nothing, and joins no call graph, since it adds
    /// nothing to the program.
    Test,
    /// A proc field a struct constant writes in place (§5.3): the constant, the setting's
    /// index in its body, and the return types its field's type gives.
    Called {
        instance: &'a ast::Decl,
        slot: usize,
        rets: Vec<Type>,
    },
    /// A proc written inline (§6.4), in the code `outer`: its return types, where each is
    /// written, and whether they are left open by the type it fits, so its body's last
    /// expression gives the one it returns. What it calls, the agents it reaches and the
    /// service it runs in are the code's around it.
    Inline {
        rets: Vec<Type>,
        ats: Vec<Span>,
        open: bool,
        outer: Box<Self>,
    },
}

impl Code<'_> {
    /// The innermost code that is not a proc written inline: the one the walk is in, where
    /// that is the code that holds it.
    fn around(&self) -> &Self {
        match self {
            Self::Inline { outer, .. } => outer.around(),
            code => code,
        }
    }
}

/// A local, parameter or loop variable, and its type.
struct Local<'a> {
    name: &'a str,
    ty: Type,
    /// The `parallel` branch depth it is declared at.
    branch: usize,
    span: Span,
    /// How it was declared.
    declared: Declared<'a>,
}

/// How a local was declared, which says what a read of it in an agent's `tools` holds (§9.8).
#[derive(Clone, Copy)]
enum Declared<'a> {
    /// A parameter.
    Param,
    /// A loop variable, whose assignment the resolver reports.
    Loop,
    /// `name := value` or `name: T = value`, with the statements after it in its block, which
    /// [`Scope::declared_before`] keeps once the walk has passed it, where an assignment to it
    /// is looked for.
    Let { value: &'a Expr, rest: &'a [Stmt] },
    /// One of `a, b := value`, which holds what the call it reads returns.
    Destructured,
    /// A name a `match` arm binds, part of the value it matches.
    Matched,
}

impl<'a> Named<'a> for Local<'a> {
    fn name(&self) -> &'a str {
        self.name
    }
}

/// A `T?` local known not to be `nil` (§5.7), by a condition the walk is under or an
/// `if x == nil { return }` before it; or the `error` of a local outcome, known the same
/// way, whose fields are read-only.
#[derive(Clone)]
struct Narrowed<'a> {
    name: &'a str,
    /// The local's declaration, which [`Local::span`] matches.
    at: Span,
    /// Cleared by an assignment to the local, from there on.
    live: bool,
    /// The local's field that is not `nil`, an outcome's `error`; `None` for the local
    /// itself.
    field: Option<&'a str>,
}

/// What a `return`, `break` or `continue` may not leave.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Barrier {
    /// A branch of a `parallel` (§7.9).
    Parallel,
    /// A `jailed` block (§8.2).
    Jailed,
}

/// Where the walk is: the file, the scope stack, and the context.
struct Scope<'a> {
    file: FileId,
    frames: Frames<'a, Local<'a>>,
    site: Site,
    /// Whether the walk is in a top-level or local constant's own value, which may call a
    /// proc or a std function that runs at load (§5.2).
    load_calls: bool,
    code: Code<'a>,
    /// How many `parallel` branches the walk is inside.
    branch: usize,
    /// The innermost block that `return`, `break` and `continue` may not leave: a `parallel`
    /// branch or a `jailed` block. `None` outside both, and in an inline proc's own body.
    barrier: Option<Barrier>,
    /// The enclosing `for`s, counted per barrier level, innermost last.
    loops: Vec<usize>,
    /// The locals narrowed here, innermost last; a block drops those it added.
    narrowed: Vec<Narrowed<'a>>,
    /// The map keys read with a dot along the field and index path being typed, each as
    /// the span from its base's end to the key's end, and the key as an index writes it,
    /// `"blog"` or `Staging`; `None` outside a path (§6.5).
    key_dots: Option<Vec<(Span, String)>>,
    /// The code body the walk is in: the first block it entered since [`Checker::in_code`],
    /// whose assignments an `sh` call that runs a local looks through (§18.3).
    body: Option<&'a Block>,
    /// Whether a jail is in force where the walk is: a service with a `jail` setting, or a
    /// `jailed` block (§8.2). Also set in an inline proc's body, which may run inside a
    /// `jailed` through a proc value, so the load does not judge it.
    jailed: bool,
}

impl<'a> Scope<'a> {
    fn new(file: FileId, site: Site) -> Self {
        Self {
            file,
            frames: Frames::default(),
            site,
            load_calls: false,
            code: Code::None,
            branch: 0,
            barrier: None,
            loops: vec![0],
            narrowed: Vec::new(),
            key_dots: None,
            body: None,
            jailed: false,
        }
    }

    /// Whether the walk is in a slot written without its parentheses, where an unknown
    /// name may be a parameter it lacks.
    fn no_parens(&self) -> bool {
        matches!(
            self.code.around(),
            Code::Slot {
                no_parens: true,
                ..
            }
        )
    }

    fn local(&self, name: &str) -> Option<&Local<'a>> {
        self.frames.get(name)
    }

    /// The type a read of `name` has, when it is a local: its `T` where it is narrowed,
    /// else the type it was declared with.
    fn local_read(&self, name: &str) -> Option<Type> {
        let local = self.local(name)?;
        let narrowed = self
            .narrowed
            .iter()
            .any(|n| n.live && n.name == local.name && n.at == local.span && n.field.is_none());
        Some(match &local.ty {
            Type::Optional(inner) if narrowed => (**inner).clone(),
            ty => ty.clone(),
        })
    }

    /// Whether `expr` is a field of a local that a nil check of it narrows (§5.7): the
    /// `error` of an outcome.
    fn narrows_field(&self, expr: &Expr) -> bool {
        let ExprKind::Field {
            base,
            member: Member::Name(field),
        } = &strip_parens(expr).kind
        else {
            return false;
        };
        matches!(&strip_parens(base).kind, ExprKind::Name(name)
            if self.local_read(name).is_some_and(|ty| narrowing_field(&ty, &field.name).is_some()))
    }

    /// Whether field `field` of local `name` is known not to be `nil` here.
    fn field_narrowed(&self, name: &str, field: &str) -> bool {
        self.local(name).is_some_and(|local| {
            self.narrowed.iter().any(|n| {
                n.live && n.name == local.name && n.at == local.span && n.field == Some(field)
            })
        })
    }

    /// Keeps `rest`, the statements after `stmt` in its block, with the local `stmt` declares
    /// with `:=`, if it declares one: an agent's `tools` looks there for an assignment to it
    /// (§9.8).
    fn declared_before(&mut self, stmt: &Stmt, rest: &'a [Stmt]) {
        let StmtKind::Let { name, .. } = &stmt.kind else {
            return;
        };
        if let Some(Local {
            declared: Declared::Let { rest: kept, .. },
            ..
        }) = self.frames.get_mut(&name.name)
        {
            *kept = rest;
        }
    }

    /// Ends every narrowing of local `name` from here on (§5.7): it was assigned.
    fn kill(&mut self, name: &str) {
        for n in self.narrowed.iter_mut().filter(|n| n.name == name) {
            n.live = false;
        }
    }
}

/// How an expression is used, for the few checks that depend on it.
#[derive(Clone, Copy, Default)]
struct Pos {
    /// The operand of `with`, where a scope belongs.
    with_operand: bool,
    /// For a whole argument of a call whose unresolved bare words the resolver left to
    /// this check, how it is reported; `None` where a bare word is not reported.
    bare_word: Option<Report>,
    /// Whether that argument's parameter takes a string, so a bare word is first a string
    /// missing its quotes, never a std namespace to import.
    string: bool,
}

/// How an unresolved bare word is reported where the resolver left it to the checker.
#[derive(Clone, Copy)]
enum Report {
    /// As an unknown name under this note.
    Noted(&'static str),
    /// As an unknown name with no note, for an item or a key that a member of the
    /// collection's own enum may be: the hint is the nearest member in full.
    Plain,
}

const VALUE: Pos = Pos {
    with_operand: false,
    bare_word: None,
    string: false,
};

/// Whose rules an unresolved bare word passed as a whole argument falls under.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Words {
    /// A proc's or prelude function's: the resolver reports it.
    Resolver,
    /// A std namespace function's, which takes no bare word.
    Std,
    /// A plugin action's or withable's, whose enum parameters take their words.
    Action,
    /// The call that makes an agent, whose enum settings take their words (§9.2).
    Agent,
    /// A call to an agent or a session with its prompt (§9.3), whose words the resolver
    /// reports, as a proc's.
    Send,
}

impl Words {
    /// How an unresolved bare word bound to `param`, or to no parameter, is reported;
    /// `None` where it is not reported.
    fn note(self, param: Option<&SigParam>) -> Option<Report> {
        match (self, param.map(|p| &p.ty)) {
            // An item, a key or an added item is typed as the enum of the collection it goes
            // with, so a word it misspells is reported as a proc's argument is, with the
            // nearest member.
            (Self::Std, Some(ParamTy::Item | ParamTy::Key | ParamTy::Added)) => Some(Report::Plain),
            (Self::Std, _) => Some(Report::Noted("std functions take no bare enum words")),
            // The resolver reports a proc's or prelude function's word. A plugin's is bound
            // to no parameter, which is reported already, or is an enum's word, which `bind`
            // reports.
            (Self::Resolver | Self::Send, _)
            | (Self::Action | Self::Agent, None | Some(ParamTy::Is(Type::Enum(_)))) => None,
            (Self::Action, Some(_)) => Some(Report::Noted(
                "only an enum parameter of a plugin action or withable takes a bare word",
            )),
            (Self::Agent, Some(_)) => Some(Report::Noted(
                "only an agent's enum setting takes a bare word",
            )),
        }
    }
}

/// Why a value is expected to have a type, for the note under a mismatch.
#[derive(Clone)]
enum Why<'s> {
    Plain,
    Param {
        param: &'s SigParam,
        callee: &'s str,
    },
    /// The return type of `proc`, written at `at` of the file being walked.
    Return {
        proc: &'s str,
        ty: &'s Type,
        at: Span,
    },
    /// `what`, declared with the type at `at`: a parameter, a struct's field, a local.
    Declared {
        what: String,
        at: (FileId, Span),
    },
    /// Field `name` of struct type `of`, declared with its type at `at`: a
    /// [`Declared`](Why::Declared) whose `what` is written only for a mismatch.
    Field {
        name: &'s str,
        of: &'s Type,
        at: (FileId, Span),
    },
    /// Field `name` of plugin struct type `of` (§16.3), whose type its manifest declares, or
    /// of `afkd.Scope` (§14.6).
    ListedField {
        name: &'s str,
        of: &'s Type,
    },
    /// A setting's schema: `key` takes a `takes`.
    Setting {
        key: &'s str,
        takes: &'s Type,
    },
    /// The first block of an `if`, `match` or `with` used as a value gives the type, at
    /// `at` of the file being walked: `what` is `branch`, `arm` or `block` (§7.1).
    Branch {
        what: &'static str,
        at: Span,
    },
    /// The name after `jailed`, which names a declared jail (§8.2).
    Jailed,
}

/// A provider plugin as one file imports it, with its manifest's schema.
#[derive(Clone, Copy)]
struct PluginOf<'a> {
    /// The name the file uses: the leaf, or the `as` name.
    name: &'a str,
    /// The install name, `@scope/name`.
    install: &'a str,
    schema: &'a PluginSchema,
}

/// How a plugin's member is used, for what it must be: a plugin exposes no values, so
/// read as one it is a role's, or reported.
#[derive(Clone, Copy)]
enum Use {
    Call,
    Value,
}

/// What an agent callee is, for the error of a call that is not asked (§7.3).
#[derive(Clone, Copy)]
enum Askable {
    Agent,
    Session,
}

impl Askable {
    /// The noun an error calls it by.
    fn noun(self) -> &'static str {
        match self {
            Self::Agent => "an agent",
            Self::Session => "a session",
        }
    }
}

/// What a call calls.
enum Callee<'a> {
    Proc(&'a ast::Decl),
    Std(StdFn),
    /// A plugin action or withable its manifest declares, and its manifest's parameters.
    Action(Rc<Signature>, &'a CallSchema),
    /// A value of a proc type (§8.1): every argument positional, as the type has no names
    /// that count.
    Value(Arc<ProcSig>),
    /// An agent or a session (§9.3): the signature its prompt and the settings the call
    /// sets for itself bind against, the agent's kind, and what it is.
    Agent(Rc<Signature>, Option<FoundKind>, Askable, AgentKind),
    /// A member of a plugin with no schema, or a callee already reported: its arguments
    /// are only typed.
    Open,
}

/// What [`Checker::bind`] found.
struct Bound<'a> {
    /// The argument each parameter got.
    args: Vec<Option<&'a Arg>>,
    /// The type a return follows: the reply type of the agent passed for a parameter that
    /// takes an agent of any reply type, the int or float a number parameter got (§14.15),
    /// the type a type parameter names (§3.7), or the type of a JSON data argument (§14.10).
    follows: Option<Type>,
    /// The type of the list, map or string a prelude call was passed (§14.1).
    collection: Option<Type>,
    /// The type the argument each parameter of a fixed type got is, by the parameter's index,
    /// where it was typed: what `inspect`'s `x` is.
    typed: Vec<Option<Type>>,
    /// The type each proc a `list` or `fn` call was passed got, by its parameter's index
    /// (§14.24, §14.21).
    procs: Vec<(usize, Type)>,
    /// Each proc that takes type parameters a `list` or `fn` call was passed by its name, by
    /// its parameter's index: its types are read off the shape it fits (§8.7).
    generic: Vec<(usize, &'a ast::Decl)>,
    /// Each proc written inline that leaves a type out, passed to a `list` or `fn` call, by
    /// its parameter's index: not typed yet, as the shape its parameter writes gives it the
    /// types (§6.4, §14.24).
    inline: Vec<(usize, &'a Expr)>,
    /// The type each type parameter of a proc's call was read as from its arguments, by its
    /// place (§8.7); `None` for one not read yet.
    types: Vec<Option<Type>>,
    /// Each proc that takes type parameters of its own passed by its name for a parameter
    /// whose type names the called proc's, by that parameter's index, with how it is used:
    /// checked once the call's types are read, as it takes its types from the proc type they
    /// make (§8.7).
    held: Vec<(usize, &'a Expr, Pos)>,
}

/// What the static part of a field chain names, before any value's fields.
struct Head {
    ty: Type,
    /// How many members it took.
    used: usize,
}

impl Head {
    fn value(ty: Type, used: usize) -> Self {
        Self { ty, used }
    }

    /// Nothing more to type: reported, or not typeable here.
    fn done(members: usize) -> Self {
        Self::value(Type::Unknown, members)
    }
}

/// The hint on a `??` whose left side is never nil, which the settings check of a
/// settings file shares.
pub(crate) const NEVER_NIL_HINT: &str =
    "?? gives a fallback for a T? value (env.get(name), a map read m[k], a T? local or call)";

/// The error on `nil` at `span` where `wanted`, a type that is not optional, is expected
/// (§5.7): `expected int, found nil`. The settings check of a settings file shares it.
pub(crate) fn found_nil(span: Span, wanted: &str) -> Diagnostic {
    Diagnostic::error(span, format!("expected {wanted}, found nil"))
}

/// The hint on `nil` where `wanted`, a type that is not optional, is expected, `optional`
/// spelling its `T?`: `only an int? holds nil; an int never does` (§5.7). The settings check
/// of a settings file shares it.
pub(crate) fn only_optional_holds_nil(wanted: &str, optional: &str) -> String {
    format!(
        "only {} holds nil; {} never does",
        article(optional),
        article(wanted)
    )
}

const EMPTY_HINT: &str =
    "write it where its type is known, such as an argument or an assignment to a typed local";

/// What a parameter's default holds, where it is refused something (§8.1).
const DEFAULT_HINT: &str = "a default holds literals, constants, env.get(…), a named proc, \
     and calls of top-level procs and of the std functions that run at load; compute \
     anything else in the body";

/// The hint for a default that names `what`, which is not known at load (§8.1).
fn run_time_default_hint(what: &str) -> String {
    format!("{what} is not known at load; drop the default and pass it, or name it in the body")
}

/// The hint for a member's name no enum the file sees has, which names its enum only by where
/// it stands (§5.2).
const MEMBER_IN_CONTEXT: &str = "write a member where its enum is expected: an argument, a \
                                 return, a typed local or a comparison with a value of the enum";

/// The hint for `Ok` or `Err` written where no result is expected (§5.4).
const RESULT_IN_CONTEXT: &str =
    "a result is built where one is expected: a return, a typed local or an argument";

impl<'a> Checker<'a> {
    fn new(program: &'a Program, resolved: &'a Resolved<'a>, opts: &'a CheckOptions<'a>) -> Self {
        let mut checker = Self {
            program,
            resolved,
            opts,
            sites: HashMap::new(),
            consts: HashMap::new(),
            typing: HashSet::new(),
            sigs: HashMap::new(),
            sig_building: HashSet::new(),
            struct_field_types: HashMap::new(),
            struct_field_typing: HashSet::new(),
            proc_values: Vec::new(),
            composed: Vec::new(),
            value_calls: HashSet::new(),
            agent_calls: HashSet::new(),
            asked: HashSet::new(),
            never_calls: HashSet::new(),
            fake_literals: HashMap::new(),
            mut_reads: HashSet::new(),
            float_sums: HashSet::new(),
            inspected: Inspected::default(),
            load_fallback_fails: HashSet::new(),
            join_operands: HashSet::new(),
            joins: HashMap::new(),
            agent_replies: HashMap::new(),
            call_replies: HashMap::new(),
            made_agents: HashMap::new(),
            decode_shapes: HashMap::new(),
            reads_into: HashMap::new(),
            encode_shapes: HashMap::new(),
            member_calls: HashMap::new(),
            member_words: HashMap::new(),
            result_calls: HashMap::new(),
            secret_places: HashSet::new(),
            inline_returns: HashMap::new(),
            tool_uses: Vec::new(),
            proc_tools: HashMap::new(),
            tool_lists: HashMap::new(),
            partials: HashMap::new(),
            slots: Vec::new(),
            calls: Vec::new(),
            agent_sends: Vec::new(),
            field_procs: Vec::new(),
            defaulted_reads: HashMap::new(),
            agent_refs: Vec::new(),
            agent_per_item: HashMap::new(),
            mistyped: HashSet::new(),
            reads: resolved.reads,
            charged: HashSet::new(),
            instance_fields: false,
            binds: HashMap::new(),
            binds_past: false,
            struct_fields: RefCell::default(),
            named_structs: RefCell::default(),
            daemon_names: Vec::new(),
            enum_members: RefCell::default(),
            alias_types: RefCell::default(),
            alias_typing: RefCell::default(),
            alias_grown: RefCell::default(),
            shown: RefCell::default(),
            held_itself: RefCell::default(),
            generic_sites: GenericSites::default(),
            test_files: program
                .loaded_files()
                .filter(|file| file.test)
                .map(|file| file.id)
                .collect(),
            test_span: None,
            proc_instances: ProcInstances::default(),
            sh_bodies: HashMap::new(),
            sh_locals: HashMap::new(),
            std_sigs: HashMap::new(),
            diags: Vec::new(),
        };
        for (pkg, package) in &program.packages {
            for file in &package.files {
                for item in &file.ast.items {
                    if let Item::Decl(decl) = item {
                        let site = DeclSite {
                            decl,
                            trivia: &decl.trivia,
                            file: file.id,
                            pkg: pkg.as_str(),
                        };
                        checker.sites.insert(key(decl), site);
                    }
                }
            }
        }
        for local in resolved.locals.defs.values() {
            let site = DeclSite {
                decl: local.decl,
                trivia: local.trivia,
                file: local.file,
                pkg: local.pkg,
            };
            checker.sites.insert(key(local.decl), site);
        }
        checker.daemon_names = resolved
            .packages
            .values()
            .flat_map(|package| package.names.values())
            .filter_map(|declared| {
                let kind = [DefKind::Service, DefKind::Queue]
                    .into_iter()
                    .find(|&kind| defines(declared.decl, kind))?;
                Some(DaemonName {
                    identity: declared.identity.clone(),
                    kind,
                    at: (declared.file, declared.decl.name.span),
                })
            })
            .collect();
        checker
            .daemon_names
            .sort_by_key(|name| (name.at.0, name.at.1.start));
        checker
    }

    fn push(&mut self, file: FileId, diagnostic: Diagnostic) {
        self.diags.push(FileDiagnostic { file, diagnostic });
    }

    /// `(path:line)` for `span` of `file`, to close a label's text.
    fn at(&self, file: FileId, span: Span) -> String {
        let source = self.program.source(file);
        format!("({}:{})", source.path(), source.position(span.start).line)
    }

    /// The source text `span` of `file` covers.
    fn text(&self, file: FileId, span: Span) -> &'a str {
        &self.program.source(file).text()[span.start..span.end]
    }

    /// `expected {expected}, found {found}` at `expr`, with the note `why` gives and the
    /// hint the two types call for. `expected` is written as the place `why` names wrote it
    /// when that names a type alias, with a note for each alias (§5.12). A constant, local or
    /// parameter already reported as the wrong type for `expected` is not reported again
    /// (§18.1).
    fn mismatch(
        &mut self,
        sc: &Scope<'a>,
        expr: &Expr,
        expected: &Type,
        found: &Type,
        why: &Why<'_>,
    ) {
        self.mismatch_hinted(sc, expr, expected, found, why, None);
    }

    /// [`Checker::mismatch`], with `hint` in place of the one the two types call for when it
    /// is `Some`.
    fn mismatch_hinted(
        &mut self,
        sc: &Scope<'a>,
        expr: &Expr,
        expected: &Type,
        found: &Type,
        why: &Why<'_>,
        mut hint: Option<String>,
    ) {
        let binding = self.binding(sc, expr);
        if let Some((file, at, _)) = &binding {
            if !self
                .mistyped
                .insert((*file, at.start, expected.to_string()))
            {
                return;
            }
        }
        let shown = self.shown_for(sc, why);
        let wanted = shown
            .as_ref()
            .map_or(expected.to_string(), |s| s.text.clone());
        let mut diag = Diagnostic::error(expr.span, format!("expected {wanted}, found {found}"));
        if let Some(note) = self.why_note(sc, expected, why) {
            diag = diag.note(note);
        }
        for note in shown.iter().flat_map(|s| &s.notes) {
            diag = diag.note(note);
        }
        if let Some((file, at, name)) = binding {
            diag = diag.note(format!(
                "\"{name}\" is {}, declared here {}",
                a(found),
                self.at(file, at)
            ));
        }
        if let Some((note, unmet)) = self.unmet_default(sc, expr, expected, found) {
            diag = diag.note(note);
            hint = hint.or(Some(unmet));
        }
        let shown = self.text(sc.file, expr.span);
        let hint = hint
            .or_else(|| mismatch_hint(shown, expr, expected, found, sc.narrows_field(expr), true));
        if let Some(hint) = hint {
            diag = diag.hint(hint);
        }
        self.push(sc.file, diag);
    }

    /// The note and hint under a mismatch of the proc `expr` names, of type `found`, where a
    /// value of proc type `expected` is wanted, when the proc lacks a default the type marks
    /// `= _` and is otherwise of the type (§2.7): the first such parameter, at the proc.
    fn unmet_default(
        &self,
        sc: &Scope<'a>,
        expr: &Expr,
        expected: &Type,
        found: &Type,
    ) -> Option<(String, String)> {
        let (Type::Proc(want), Type::Proc(have)) = (expected.non_nil(), found) else {
            return None;
        };
        let (param, marked) = have.unmet(want)?;
        let decl = self.named_proc(sc, expr)?;
        let DeclValue::Proc(proc) = &decl.value else {
            return None;
        };
        let at = proc.params.iter().find(|p| p.name.name == param.name)?;
        let file = self.sites.get(&key(decl))?.file;
        let shown = self.text(sc.file, strip_parens(expr).span);
        let required = ProcParam {
            optional: false,
            ..marked.clone()
        };
        Some((
            format!(
                "{shown} has no default for {} {}",
                param.name,
                self.at(file, at.name.span)
            ),
            format!(
                "give {} a default, or write {required} in the type",
                param.name
            ),
        ))
    }

    /// The note under a mismatch that says why `expected` is wanted.
    fn why_note(&self, sc: &Scope<'a>, expected: &Type, why: &Why<'_>) -> Option<String> {
        match why {
            Why::Plain => None,
            Why::Param { param, callee } => Some(match param.at {
                Some((file, at)) => format!(
                    "parameter {} of {callee} is declared here {}",
                    param.name,
                    self.at(file, at)
                ),
                None => format!("parameter {} of {callee} takes {}", param.name, a(expected)),
            }),
            Why::Return { proc, ty, at } => {
                let ty = self
                    .shown_for(sc, why)
                    .map_or_else(|| ty.to_string(), |s| s.text.clone());
                Some(format!("{proc} returns {ty} {}", self.at(sc.file, *at)))
            }
            Why::Declared {
                what,
                at: (file, at),
            } => Some(format!("{what} is declared here {}", self.at(*file, *at))),
            Why::Field {
                name,
                of,
                at: (file, at),
            } => Some(format!(
                "field {name} of {of} is declared here {}",
                self.at(*file, *at)
            )),
            Why::Setting { key, takes } => Some(format!("setting \"{key}\" takes {}", a(takes))),
            Why::ListedField { name, of } => {
                Some(format!("field {name} of {of} takes {}", a(expected)))
            }
            Why::Branch { what, at } => Some(format!(
                "the first {what} gives {expected} {}",
                self.at(sc.file, *at)
            )),
            Why::Jailed => Some("jailed takes a declared jail".to_owned()),
        }
    }

    /// The constant, local or parameter `expr` names, with its declaration's file and
    /// name: a bare name, or `pkg.NAME` of a constant.
    fn binding(&self, sc: &Scope<'a>, expr: &Expr) -> Option<(FileId, Span, String)> {
        let expr = strip_parens(expr);
        let constant = |declared: &crate::resolve::Declared<'a>, name: String| {
            matches!(declared.decl.value, DeclValue::Const(_))
                .then(|| (declared.file, declared.decl.name.span, name))
        };
        match &expr.kind {
            ExprKind::Name(name) => {
                if let Some(local) = sc.local(name) {
                    return Some((sc.file, local.span, name.clone()));
                }
                let Target::Decl { pkg, decl } = self.lookup(sc.file, name, expr.span)? else {
                    return None;
                };
                if let Some(local) = self.resolved.local(sc.file, decl) {
                    return matches!(decl.value, DeclValue::Const(_))
                        .then(|| (local.file, decl.name.span, name.clone()));
                }
                let declared = self.resolved.packages.get(pkg)?.names.get(name)?;
                if !std::ptr::eq(declared.decl, decl) {
                    return None;
                }
                constant(declared, name.clone())
            }
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => {
                let ExprKind::Name(root) = &base.kind else {
                    return None;
                };
                if sc.local(root).is_some() {
                    return None;
                }
                let Target::Package(pkg) = self.lookup(sc.file, root, base.span)? else {
                    return None;
                };
                let declared = self.resolved.packages.get(pkg)?.names.get(&member.name)?;
                constant(declared, self.text(sc.file, expr.span).to_owned())
            }
            _ => None,
        }
    }

    /// The nearest name visible in `sc` to `name`, which names nothing, as a hint: the
    /// literal `true` or `false`, a local, a name of the file's package, an import, a std
    /// namespace, with the import an unimported one needs when `unimported` offers those, or
    /// a prelude function (§18.1).
    fn near_name(&self, sc: &Scope<'a>, name: &str, unimported: bool) -> Option<String> {
        let mut candidates: Vec<(&str, Origin<'_>)> = LITERALS
            .into_iter()
            .map(|literal| (literal, Origin::Visible))
            .collect();
        candidates.extend(
            sc.frames
                .iter()
                .map(|local| (local.name, Origin::At(self.at(sc.file, local.span)))),
        );
        let resolved = self.resolved;
        if let Some(package) = self
            .file_pkg(sc.file)
            .and_then(|p| resolved.packages.get(p))
        {
            for (top, declared) in &package.names {
                let at = self.at(declared.file, declared.decl.name.span);
                candidates.push((top.as_str(), Origin::At(at)));
            }
        }
        if let Some(scope) = resolved.files.get(&sc.file) {
            let imported = scope.packages.keys().chain(scope.plugins.keys());
            candidates.extend(imported.map(|n| (n.as_str(), Origin::Visible)));
            candidates.extend(
                scope
                    .std
                    .value_names()
                    .into_iter()
                    .filter(|(_, import)| unimported || import.is_none())
                    .map(|(n, import)| (n, Origin::of_std(import))),
            );
        }
        candidates.extend(PRELUDE.iter().map(|n| (*n, Origin::Visible)));
        let spellings: Vec<&str> = candidates.iter().map(|(n, _)| *n).collect();
        let near = nearest(name, &spellings)?;
        let (_, origin) = candidates.iter().find(|(n, _)| *n == near)?;
        Some(origin.did_you_mean(near))
    }

    /// A call or a definition in a parameter's default (§8.1), with `hint`.
    fn not_default(&mut self, sc: &Scope<'a>, span: Span, hint: impl Into<String>) {
        self.push(
            sc.file,
            Diagnostic::error(
                span,
                "a default is a load-time value: literals, constants and calls of top-level \
                 procs and of the std functions that run at load",
            )
            .hint(hint),
        );
    }

    /// What `name`, written at `span` of `file`, names, locals aside (§3.5).
    fn lookup(&self, file: FileId, name: &str, span: Span) -> Option<Target<'a>> {
        self.resolved.lookup(self.program, file, name, span)
    }

    /// Types every `name := default` struct field before any item is walked, so what reads
    /// a struct's fields through `&self` (a comparison, a reply type, an `inspect`) never
    /// sees one untyped. Top-level structs come in package and name order, local ones in
    /// the order they are written, so the diagnostics come out in a fixed order.
    fn type_all_struct_defaults(&mut self) {
        let resolved = self.resolved;
        let top = resolved
            .packages
            .values()
            .flat_map(|package| package.names.values())
            .map(|declared| declared.decl);
        let mut locals: Vec<(&(FileId, usize), &'a ast::Decl)> = resolved
            .locals
            .defs
            .iter()
            .map(|(at, local)| (at, local.decl))
            .collect();
        locals.sort_by_key(|(at, _)| **at);
        let decls: Vec<&'a ast::Decl> = top.chain(locals.into_iter().map(|(_, d)| d)).collect();
        for decl in decls {
            self.type_struct_defaults(decl);
        }
    }

    fn walk_all(&mut self) {
        self.type_all_struct_defaults();
        let program = self.program;
        for package in program.packages.values() {
            for file in &package.files {
                let mut sc = Scope::new(file.id, Site::LoadTime);
                for item in &file.ast.items {
                    self.walk_item(&mut sc, item);
                }
            }
        }
    }

    /// The entry file, the main package's first, and its `main` proc, when it declares one.
    fn entry_main(&self) -> Option<(&'a LoadedFile, &'a ast::Decl)> {
        let entry = self.program.packages.get(MAIN)?.files.first()?;
        let main = entry.ast.items.iter().find_map(|item| match item {
            Item::Decl(decl) if is_main(decl) => Some(decl),
            _ => None,
        })?;
        Some((entry, main))
    }

    /// The entry file's rules as a script (§3.7): it declares no queue and no `daemon`
    /// block, each service it declares is skipped with a warning, and its `main` takes `()` or
    /// `(list[str])`, and no run. In a daemon config, `main` is a proc nobody calls.
    fn script_rules(&mut self) {
        let Some((entry, main)) = self.entry_main() else {
            return;
        };
        if !self.program.script {
            return;
        }
        for item in &entry.ast.items {
            let (span, what) = match item {
                Item::Daemon(daemon) => (
                    Span::new(daemon.span.start, daemon.span.start + "daemon".len()),
                    "a daemon block",
                ),
                Item::Decl(decl) if defines(decl, DefKind::Queue) => (decl.name.span, "a queue"),
                Item::Decl(decl) if defines(decl, DefKind::Service) => {
                    self.push(
                        entry.id,
                        Diagnostic::warning(
                            Lint::SkippedService,
                            decl.name.span,
                            format!(
                                "{} is a service and is skipped when the file runs as a script",
                                decl.name.name
                            ),
                        ),
                    );
                    continue;
                }
                Item::Decl(_) | Item::Test(_) => continue,
            };
            self.push(
                entry.id,
                Diagnostic::error(span, format!("a script cannot declare {what}")).hint(
                    "a script runs once, outside the daemon: delete it, or delete main to make this file a daemon config",
                ),
            );
        }
        if let Some(first) = main.type_params().first() {
            let last = main.type_params().last().unwrap_or(first);
            self.push(
                entry.id,
                Diagnostic::error(
                    Span::new(first.span.start, last.span.end),
                    "main takes no type parameters",
                )
                .hint("remove the brackets after main"),
            );
            return;
        }
        let diagnostic = match script_main_fault(&self.proc_sig(main)) {
            None => return,
            Some(MainFault::TakesRun(form)) => {
                Diagnostic::error(main.name.span, "a script's main takes no run")
                    .note("the run's scratch directory is $AFKD_SCRATCH_DIR in a $ line")
                    .hint(format!("write {form}"))
            }
            Some(MainFault::Other(form)) => Diagnostic::error(
                main.name.span,
                "a script's main takes () or (args: list[str])",
            )
            .hint(format!("write {form}")),
        };
        self.push(entry.id, diagnostic);
    }

    fn walk_item(&mut self, sc: &mut Scope<'a>, item: &'a Item) {
        match item {
            Item::Decl(decl) => self.decl(sc, decl),
            Item::Daemon(daemon) => self.daemon_settings(sc, daemon),
            Item::Test(test) => self.test(sc, test),
        }
    }

    /// A test's body (§3.8), checked as a proc's body with no parameters and no return
    /// type, in code of its own: its calls join no graph, and the generic procs it uses
    /// make no instance.
    fn test(&mut self, sc: &mut Scope<'a>, test: &'a ast::Test) {
        self.test_span = Some((sc.file, test.span));
        self.in_code(sc, Site::Code, Code::Test, |this, sc| {
            sc.frames.push(Vec::new());
            this.block_as(sc, &test.body, Want::Nothing);
            sc.frames.pop();
        });
        self.test_span = None;
    }

    /// Declaration `decl`, top-level or local (§4.4), in `sc` at its site.
    fn decl(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl) {
        match &decl.value {
            DeclValue::Const(_) => {
                self.const_type(decl);
            }
            DeclValue::Def(def) => {
                self.def_settings(sc, decl, def);
                // A block written as a local's value is refused with its reply type in the
                // call to write.
                if def.kind == DefKind::Agent && !def.colon_eq {
                    self.agent_reply(sc.file, decl, def);
                }
                if let (DefKind::Service, Some(body)) = (def.kind, &def.body) {
                    self.slot_wrap(sc, decl, body);
                    self.run_wrap(sc, decl, body);
                }
            }
            DeclValue::Proc(proc) => self.proc(sc, decl, proc),
            // Its field types are the resolver's, but for a plugin's handle types;
            // literals and reads type them.
            DeclValue::Struct(of) => {
                for field in &of.fields {
                    // A `name := default` was typed before the walk began.
                    let Some(ty) = &field.ty else {
                        continue;
                    };
                    self.written_type_faults(sc.file, ty);
                    if let Some(default) = &field.default {
                        let want = self.written_type(sc.file, ty);
                        let why = Why::Declared {
                            what: format!("field {}", field.name.name),
                            at: (sc.file, ty.span),
                        };
                        self.expect(sc, default, &want, VALUE, why);
                    }
                }
                self.report_held_itself(decl, sc.file);
            }
            // Its members are the resolver's, but for the types written in their values.
            DeclValue::Enum(decl) => {
                for member in &decl.members {
                    for value in &member.values {
                        self.written_type_faults(sc.file, &value.ty);
                    }
                }
            }
            DeclValue::StructBody(body) => self.struct_body_settings(sc, decl, body),
            // Its names are the resolver's, but for a plugin's handle types and reply types,
            // judged here as where the type is written out.
            DeclValue::Alias(alias) => self.alias_decl_types(sc.file, decl, alias),
        }
    }

    /// Runs `f` in `code` at `site`, outside any `parallel` branch or `for`.
    fn in_code<R>(
        &mut self,
        sc: &mut Scope<'a>,
        site: Site,
        code: Code<'a>,
        f: impl FnOnce(&mut Self, &mut Scope<'a>) -> R,
    ) -> R {
        let site = std::mem::replace(&mut sc.site, site);
        // Where a jail is in force at the start: a service with a `jail` setting, or an
        // inline proc's body, which the load does not judge.
        let jailed = match &code {
            Code::Slot {
                service: Some(service),
                ..
            } => settings::setting_of(service, "jail").is_some(),
            Code::Inline { .. } => true,
            _ => false,
        };
        let jailed = std::mem::replace(&mut sc.jailed, jailed);
        let code = std::mem::replace(&mut sc.code, code);
        let branch = std::mem::take(&mut sc.branch);
        let barrier = sc.barrier.take();
        let loops = std::mem::replace(&mut sc.loops, vec![0]);
        let narrowed = std::mem::take(&mut sc.narrowed);
        let key_dots = sc.key_dots.take();
        let body = sc.body.take();
        let out = f(self, sc);
        sc.site = site;
        sc.code = code;
        sc.jailed = jailed;
        sc.branch = branch;
        sc.barrier = barrier;
        sc.loops = loops;
        sc.narrowed = narrowed;
        sc.key_dots = key_dots;
        sc.body = body;
        out
    }

    /// A setting's value with no schema to check it against: typed for its own
    /// consistency, and code walked as a slot of no service's. Why no schema checks it is
    /// already reported, so no type is expected of it: a bare word that is a member of some
    /// enum, `Auto`, is not reported again as no member's.
    fn untyped(
        &mut self,
        sc: &mut Scope<'a>,
        value: &'a SettingValue,
        service: Option<&'a ast::Decl>,
    ) {
        match value {
            SettingValue::Expr(value) => {
                self.in_code(sc, Site::Setting, Code::None, |this, sc| {
                    this.expr(sc, value, Some(&Type::Unknown), VALUE);
                });
            }
            SettingValue::Jitter { lo, hi, .. } => {
                self.in_code(sc, Site::Setting, Code::None, |this, sc| {
                    this.expr(sc, lo, Some(&Type::Unknown), VALUE);
                    this.expr(sc, hi, Some(&Type::Unknown), VALUE);
                });
            }
            SettingValue::Block(block) => {
                let code = Code::Slot {
                    service,
                    slot: None,
                    runless: false,
                    no_parens: true,
                };
                self.in_code(sc, Site::Code, code, |this, sc| this.block(sc, block));
            }
            SettingValue::Slot(slot) => {
                let code = Code::Slot {
                    service,
                    slot: None,
                    runless: false,
                    no_parens: false,
                };
                let params = slot
                    .params
                    .iter()
                    .filter(|p| p.name.name != "_")
                    .map(|p| param_local(&p.name, Type::Unknown))
                    .collect();
                self.in_code(sc, Site::Code, code, |this, sc| {
                    sc.frames.push(params);
                    this.block(sc, &slot.body);
                    sc.frames.pop();
                });
            }
            SettingValue::Body(body) => {
                for setting in &body.settings {
                    self.untyped(sc, &setting.value, service);
                }
            }
        }
    }

    /// §15.1: every slot of a service wrapped entirely in the same `jailed` block or
    /// `env.vars(…)` belongs in the service's own setting.
    fn slot_wrap(&mut self, sc: &Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        /// What a slot is wrapped in: the jail a `jailed` names, or an `env.vars(…)` call.
        enum Wrap<'e> {
            Jail(&'e Expr),
            Env(&'e Expr),
        }
        let slots: Vec<(&Block, &[SlotParam])> = body
            .settings
            .iter()
            .filter(|s| s.key.name.starts_with("on_"))
            .filter_map(|s| match &s.value {
                SettingValue::Block(block) => Some((block, &[][..])),
                SettingValue::Slot(slot) => Some((&slot.body, slot.params.as_slice())),
                _ => None,
            })
            .collect();
        let wraps: Option<Vec<Wrap<'_>>> = slots
            .iter()
            .map(|(block, params)| match block.stmts.as_slice() {
                [Stmt {
                    kind: StmtKind::With { scope, .. },
                    ..
                }] => self.withable(sc.file, scope, params).map(Wrap::Env),
                // A slot parameter of the jail's name hides the jail, and the read is the
                // parameter's, which `jailed` refuses.
                [Stmt {
                    kind: StmtKind::Jailed { jail, .. },
                    ..
                }] if !params
                    .iter()
                    .any(|p| matches!(&flatten(jail).0.kind, ExprKind::Name(root) if *root == p.name.name)) =>
                {
                    Some(Wrap::Jail(jail))
                }
                _ => None,
            })
            .collect();
        let Some(wraps) = wraps else { return };
        let Some(first) = wraps.first() else {
            return;
        };
        let (scope, setting, shown) = match first {
            Wrap::Jail(first) => {
                let Some(first_def) = self.def_ref(sc, first) else {
                    return;
                };
                let same = wraps.iter().all(|wrap| {
                    matches!(wrap, Wrap::Jail(jail)
                        if self.def_ref(sc, jail).is_some_and(|def| std::ptr::eq(def, first_def)))
                });
                if !same {
                    return;
                }
                let jail = self.text(sc.file, first.span);
                ("jail", "jail", format!("jailed {jail}"))
            }
            Wrap::Env(first) => {
                let same = wraps.iter().all(|wrap| {
                    matches!(wrap, Wrap::Env(call) if same_args(call_args(call), call_args(first)))
                });
                if !same {
                    return;
                }
                let call = self.text(sc.file, first.span);
                ("env overlay", "env", call.to_owned())
            }
        };
        let name = &decl.name;
        self.push(
            sc.file,
            Diagnostic::error(
                name.span,
                format!(
                    "every slot of service \"{}\" runs inside the same {shown}",
                    name.name
                ),
            )
            .hint(format!(
                "use the service's {setting} setting, which applies the {scope} to every slot"
            )),
        );
    }

    /// §15.1: a service whose `on_run` is wrapped entirely in one `queue(…)` belongs on the
    /// lane through its own `queue` setting. Only `on_run` is read, since only a run takes a
    /// place on a lane; a wrap on a lane other than the service's own is the one way to hold
    /// two lanes for a whole run, and stays legal.
    fn run_wrap(&mut self, sc: &Scope<'a>, decl: &'a ast::Decl, body: &'a Body) {
        let setting = |key: &str| body.settings.iter().find(|s| s.key.name == key);
        let (block, params) = match setting("on_run").map(|s| &s.value) {
            Some(SettingValue::Block(block)) => (block, &[][..]),
            Some(SettingValue::Slot(slot)) => (&slot.body, slot.params.as_slice()),
            _ => return,
        };
        let [Stmt {
            kind: StmtKind::With { scope, .. },
            ..
        }] = block.stmts.as_slice()
        else {
            return;
        };
        let Some((call, arg, place)) = self.queue_scope(sc.file, scope) else {
            return;
        };
        // A slot parameter of the same name hides the lane, and the read is the parameter's,
        // which the checker types.
        let (root, _) = flatten(arg);
        if let ExprKind::Name(name) = &root.kind {
            if params.iter().any(|p| p.name.name == *name) {
                return;
            }
        }
        let Some(lane) = self.def_ref(sc, arg) else {
            return;
        };
        let lane_text = self.text(sc.file, arg.span);
        let hint = match setting("queue").map(|s| &s.value) {
            None => {
                // The wrap's place moves onto the setting with its lane.
                let place: Vec<&str> = place.iter().map(|a| self.text(sc.file, a.span)).collect();
                let queue = if place.is_empty() {
                    lane_text.to_owned()
                } else {
                    format!("{lane_text}({})", place.join(", "))
                };
                format!("write queue {queue} on the service, which puts every run on the lane")
            }
            Some(SettingValue::Expr(own)) => match self.def_ref(sc, lane_of(own)) {
                Some(own) if std::ptr::eq(own, lane) => format!(
                    "remove the with: the service's queue setting already puts every run on {lane_text}"
                ),
                _ => return,
            },
            Some(_) => return,
        };
        let name = &decl.name;
        let shown = self.text(sc.file, call.span);
        self.push(
            sc.file,
            Diagnostic::error(
                name.span,
                format!("every run of service \"{}\" runs inside {shown}", name.name),
            )
            .hint(hint),
        );
    }

    /// The prelude `queue(q, …)` call `expr` enters, parens stripped, its lane and the named
    /// arguments of the place it takes (§9.2).
    fn queue_scope(&self, file: FileId, expr: &'a Expr) -> Option<(&'a Expr, &'a Expr, &'a [Arg])> {
        let call = strip_parens(expr);
        let ExprKind::Call { callee, args } = &call.kind else {
            return None;
        };
        let ExprKind::Name(name) = &callee.kind else {
            return None;
        };
        let (Some(Target::Prelude("queue")), [arg, place @ ..]) =
            (self.lookup(file, name, callee.span), args.as_slice())
        else {
            return None;
        };
        if arg.name.is_some() || place.iter().any(|a| a.name.is_none()) {
            return None;
        }
        Some((call, &arg.value, place))
    }

    /// `env.vars(…)`, the scope `expr` enters, if it is one: not when its root names one of
    /// `params`, the parameters of the slot it wraps: a slot parameter named `env`, in a file
    /// that does not import `std:env`, is no `env` overlay (§12.6).
    fn withable(&self, file: FileId, expr: &'a Expr, params: &[SlotParam]) -> Option<&'a Expr> {
        let call = strip_parens(expr);
        let ExprKind::Call { callee, .. } = &call.kind else {
            return None;
        };
        let (root, members) = flatten(callee);
        let ExprKind::Name(name) = &root.kind else {
            return None;
        };
        if params.iter().any(|p| p.name.name == *name) {
            return None;
        }
        match (self.lookup(file, name, root.span), members.as_slice()) {
            (Some(Target::Std("env")), [(Member::Name(vars), _)]) if vars.name == "vars" => {
                Some(call)
            }
            _ => None,
        }
    }

    /// A scope at `decl`'s site: its file.
    fn site_scope(&self, decl: &'a ast::Decl, site: Site) -> Scope<'a> {
        Scope::new(self.sites[&key(decl)].file, site)
    }

    /// Constant `decl`'s type, from its value, typed once. The constants it reads are
    /// typed first, depth first, on a work stack rather than one native frame per link,
    /// so a chain of any length types in constant stack.
    fn const_type(&mut self, decl: &'a ast::Decl) -> Type {
        let k = key(decl);
        if let Some(ty) = self.consts.get(&k) {
            return ty.clone();
        }
        if !matches!(decl.value, DeclValue::Const(_)) {
            return Type::Unknown;
        }
        // On a cycle, which the evaluator reports.
        if !self.typing.insert(k) {
            return Type::Unknown;
        }
        let mut frames = vec![(decl, self.const_deps(decl), 0)];
        while let Some((decl, deps, next)) = frames.last_mut() {
            if let Some(&dep) = deps.get(*next) {
                *next += 1;
                // A dep being typed is a cycle, which typing the reader types `Unknown`.
                let k = key(dep);
                if !self.consts.contains_key(&k) && self.typing.insert(k) {
                    frames.push((dep, self.const_deps(dep), 0));
                }
                continue;
            }
            let decl = *decl;
            frames.pop();
            self.type_const(decl);
        }
        // Only the root's type is asked for; each constant it read below it was kept as typed.
        self.consts.get(&k).cloned().unwrap_or(Type::Unknown)
    }

    /// Types constant `decl`, being typed until now, from its value. A type that nests
    /// deeper than [`MAX_DEPTH`], as its value would (§4.1), is cut to `Unknown`, so a
    /// chain of constants that wrap one another types in linear time. The cut is
    /// reported only for a type that grew past the bound alone: a value that crossed it
    /// was reported by the evaluator and has none, and an `Unknown` inside was reported
    /// at a cut below.
    fn type_const(&mut self, decl: &'a ast::Decl) {
        let mut ty = match &decl.value {
            DeclValue::Const(value) => {
                let mut sc = self.site_scope(decl, Site::LoadTime);
                sc.load_calls = true;
                self.expr(&mut sc, value, None, VALUE)
            }
            _ => Type::Unknown,
        };
        if ty.nests_deeper_than(MAX_DEPTH) {
            if self.const_value(decl).is_some() && !ty.holds_unknown() {
                let file = self.sites[&key(decl)].file;
                self.push(file, consts::value_too_deep(decl.name.span));
            }
            ty = Type::Unknown;
        }
        let k = key(decl);
        self.typing.remove(&k);
        self.consts.insert(k, ty);
    }

    /// The constants `decl`'s value reads, in the order typing it reads them.
    fn const_deps(&self, decl: &'a ast::Decl) -> Vec<&'a ast::Decl> {
        let DeclValue::Const(value) = &decl.value else {
            return Vec::new();
        };
        let file = self.sites[&key(decl)].file;
        let mut found = Vec::new();
        reads(value, &mut found);
        found
            .iter()
            .filter(|read| read.name != "_")
            .filter_map(|read| {
                let decl = match self.lookup(file, read.name, read.span)? {
                    Target::Decl { decl, .. } => decl,
                    Target::Package(pkg) => {
                        let member = member_key(read.member?);
                        self.resolved.packages.get(pkg)?.names.get(&member)?.decl
                    }
                    _ => return None,
                };
                matches!(decl.value, DeclValue::Const(_)).then_some(decl)
            })
            .collect()
    }

    /// The code `sc` is in, when calls and agents there are recorded.
    fn owner(sc: &Scope<'a>) -> Option<Owner> {
        match (sc.site, sc.code.around()) {
            (Site::Code, Code::Slot { slot: Some(i), .. }) => Some(Owner::Slot(*i)),
            (Site::Code, _) => Self::node(sc).map(Owner::Code),
            _ => None,
        }
    }

    /// The node of the call graph `sc` is in: a proc's body or a struct constant's proc
    /// field's. A proc written inline is part of the code that holds it.
    fn node(sc: &Scope<'a>) -> Option<Node> {
        match sc.code.around() {
            Code::Proc { decl, .. } => Some(Node::Proc(key(decl))),
            Code::Called { instance, slot, .. } => Some(Node::Slot(key(instance), *slot)),
            Code::None | Code::Test | Code::Slot { .. } | Code::Inline { .. } => None,
        }
    }

    /// The nodes `to` reaches: itself, or each proc used as a value of a type that fits
    /// the one called through (§8.2), and what a call through either proc of each
    /// `fn.compose` value of such a type reaches (§14.21).
    fn targets(&self, to: &To) -> Vec<Node> {
        match to {
            To::Node(node) => vec![*node],
            To::AnyProc(sig) => {
                let mut nodes = Vec::new();
                let mut called: Vec<&Arc<ProcSig>> = vec![sig];
                let mut seen: Vec<&Arc<ProcSig>> = Vec::new();
                while let Some(sig) = called.pop() {
                    if seen.contains(&sig) {
                        continue;
                    }
                    seen.push(sig);
                    let used = self.proc_values.iter().filter(|(_, of)| of.fits(sig));
                    nodes.extend(used.map(|&(decl, _)| Node::Proc(decl)));
                    // A struct constant's proc field written in place (§5.3).
                    let fields = self.field_procs.iter().filter(|(_, _, of)| of.fits(sig));
                    nodes.extend(fields.map(|&(decl, index, _)| Node::Slot(decl, index)));
                    let made = self.composed.iter().filter(|(made, _)| made.fits(sig));
                    called.extend(made.flat_map(|(_, parts)| parts));
                }
                nodes
            }
        }
    }

    /// The type a name of `decl` has as a value, read at `span`. A script skips its
    /// services (§3.7), so code outside them that names one is an error there, which types
    /// it `Unknown`.
    fn decl_value(&mut self, sc: &Scope<'a>, decl: &'a ast::Decl, span: Span) -> Type {
        if let (Some(owner), DeclValue::Def(def)) = (Self::owner(sc), &decl.value) {
            if def.kind == DefKind::Agent {
                self.agent_refs.push((owner, key(decl), span));
            }
        }
        if self.program.script
            && sc.site == Site::Code
            && defines(decl, DefKind::Service)
            && !self.in_a_service(sc)
        {
            let name = &decl.name.name;
            self.push(
                sc.file,
                Diagnostic::error(
                    span,
                    format!("a script cannot name the service {name}, which it skips"),
                )
                .hint("name it from a service's code, or delete main to make this file a daemon config"),
            );
            return Type::Unknown;
        }
        // A constant's value and a struct constant's fields are the evaluator's to count.
        if matches!(decl.value, DeclValue::Const(_) | DeclValue::StructBody(_))
            && sc.site != Site::LoadTime
            && !self.instance_fields
        {
            self.charge_read(sc.file, span, decl);
        }
        match &decl.value {
            DeclValue::Const(_) => self.const_type(decl),
            // Not known at load, which the evaluator reports.
            DeclValue::Def(_) if sc.site == Site::LoadTime => Type::Unknown,
            // Not known at load, so no default (§8.1); typed as itself, so nothing else is
            // reported.
            DeclValue::Def(def) if sc.site == Site::Default => {
                let written = self.text(sc.file, span);
                let kind = def.kind.as_str();
                self.not_default(
                    sc,
                    span,
                    run_time_default_hint(&format!("{kind} \"{written}\"")),
                );
                self.def_type(decl, def)
            }
            DeclValue::Def(def) => self.def_type(decl, def),
            // A proc is known at load, as a definition in scope is (§4.4, §8.1).
            DeclValue::Proc(_) => self.proc_value(sc.file, span, decl),
            // A struct constant is known at load (§5.3).
            DeclValue::StructBody(body) => self.struct_body_type(decl, body),
            // Reported by the evaluator.
            DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_)
                if sc.site == Site::LoadTime =>
            {
                Type::Unknown
            }
            DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_) => {
                let shown = self.text(sc.file, span);
                self.push(sc.file, type_not_value(span, shown, &decl.value));
                Type::Unknown
            }
        }
    }

    /// Whether the code `sc` is in belongs to one of the entry file's services: a service's
    /// slot, or a proc or struct constant declared inside a service.
    fn in_a_service(&self, sc: &Scope<'a>) -> bool {
        let inner = match sc.code.around() {
            Code::Slot {
                service: Some(_), ..
            } => return true,
            Code::Proc { decl, .. } => *decl,
            Code::Called { instance, .. } => *instance,
            Code::None | Code::Test | Code::Slot { .. } | Code::Inline { .. } => return false,
        };
        let Some(entry) = self
            .program
            .packages
            .get(MAIN)
            .and_then(|p| p.files.first())
        else {
            return false;
        };
        entry.id == sc.file
            && entry.ast.items.iter().any(|item| {
                matches!(item, Item::Decl(service) if defines(service, DefKind::Service)
                    && service.span.start <= inner.span.start
                    && inner.span.end <= service.span.end)
            })
    }

    /// A read at `span` of `file` of constant or struct constant `decl` in code or a setting,
    /// which the IR builder copies whole, counted against the load's reads (§4.1): the
    /// read that takes them past the bound is reported, and every read after it is
    /// not. Each read is counted once, however often it is typed.
    fn charge_read(&mut self, file: FileId, span: Span, decl: &ast::Decl) {
        if !self.charged.insert((file, span.start)) {
            return;
        }
        // One without a value is not copied.
        let Some((_, size)) = self.const_entry(decl) else {
            return;
        };
        if let consts::Charged::Crossed(over) = self.reads.charge(size) {
            self.push(file, consts::reads_too_large(span, over));
        }
    }

    /// Proc `decl` as a value (§8.1): of its whole type (§2.7), and recorded as a target of a
    /// call through a value of that type. One read in its own defaults is `Unknown`.
    fn proc_value(&mut self, file: FileId, span: Span, decl: &'a ast::Decl) -> Type {
        if self.sig_building.contains(&key(decl)) {
            return Type::Unknown;
        }
        let sig = self.proc_type(decl);
        if !self.used_as_value(file, span, decl, &sig) {
            return Type::Unknown;
        }
        Type::Proc(sig)
    }

    /// Records proc `decl`, named at `span` of `file`, as used as a value of type `sig`
    /// (§8.1), which a call through a value of that type reaches (§8.2). A proc is used as
    /// a value of its own type, and as one of each type `fn.partial` gives of it (§8.6).
    /// A proc that returns an `afkd.Scope` is no value, which is reported: the result is
    /// whether the value stands.
    fn used_as_value(
        &mut self,
        file: FileId,
        span: Span,
        decl: &'a ast::Decl,
        sig: &Arc<ProcSig>,
    ) -> bool {
        if sig.rets == [Type::Scope] {
            let name = &decl.name.name;
            self.push(
                file,
                Diagnostic::error(span, "an afkd.Scope is valid only directly after with")
                    .hint(format!("call {name} there: with {name}(…) {{ … }}")),
            );
            return false;
        }
        let unset = sig.params.iter().map(|param| param.name.clone()).collect();
        self.tool_used(decl, unset);
        if !self
            .proc_values
            .iter()
            .any(|(k, of)| *k == key(decl) && of.same(sig))
        {
            self.proc_values.push((key(decl), Arc::clone(sig)));
        }
        true
    }

    /// Proc `decl`'s type (§2.7): its parameters as it declares them, each default marked
    /// `= _`, and its returns.
    fn proc_type(&mut self, decl: &'a ast::Decl) -> Arc<ProcSig> {
        let built = self.proc_sig(decl);
        Arc::new(ProcSig {
            params: built.params.iter().map(SigParam::proc_param).collect(),
            rets: built.rets.clone(),
        })
    }

    /// The type of struct constant `body`, declared as `decl`: the struct a settings body
    /// fills in (§5.3), read in its file, with the types an alias gives it; `Unknown` when
    /// the header names no struct, or a struct whose types the body cannot give, which the
    /// resolver reports.
    fn struct_body_type(&self, decl: &'a ast::Decl, body: &ast::StructBody) -> Type {
        let Some(site) = self.sites.get(&key(decl)) else {
            return Type::Unknown;
        };
        match self.named_type(site.file, &body.header) {
            ty @ Type::Struct { .. } => {
                let header = self.resolved.struct_body(self.program, site.file, body);
                let given = match &ty {
                    Type::Struct { args, .. } => !args.contains(&Type::Unknown),
                    _ => false,
                };
                if header == BodyHeader::Constant && given {
                    ty
                } else {
                    Type::Unknown
                }
            }
            _ => Type::Unknown,
        }
    }

    /// The type of definition `def` of `decl` (§5.1). An agent's names its kind, read in
    /// the file that declares it; one whose kind is not known, which is reported, is
    /// `Unknown`.
    fn def_type(&self, decl: &'a ast::Decl, def: &Definition) -> Type {
        match def.kind {
            DefKind::Queue => Type::Queue,
            DefKind::Sandbox => Type::Sandbox,
            DefKind::Service => Type::Service,
            DefKind::Agent => self.agent_kind(decl, def).map_or(Type::Unknown, |kind| {
                Type::Agent(kind, Box::new(self.agent_reply_type(decl, def)))
            }),
        }
    }

    /// The kind of agent definition `def` of `decl`, when it is known.
    fn agent_kind(&self, decl: &'a ast::Decl, def: &Definition) -> Option<AgentKind> {
        let file = self.sites.get(&key(decl))?.file;
        let written = def.arg.as_ref()?;
        let found = find_kind(
            self.resolved,
            self.opts.schemas,
            file,
            DefKind::Agent,
            written,
        )
        .ok()?;
        self.found_agent_kind(found.kind)
    }

    /// The agent kind worker kind `kind` is, a plugin's marked as its main or not.
    fn found_agent_kind(&self, kind: ir::Kind) -> Option<AgentKind> {
        Some(match kind {
            ir::Kind::Agent(decl) => AgentKind::Declared(decl),
            ir::Kind::Builtin(_) => return None,
            ir::Kind::Plugin { install, kind } => {
                let main = self
                    .opts
                    .schemas
                    .plugin(&install)
                    .is_some_and(|schema| schema.main.as_deref() == Some(kind.as_str()));
                AgentKind::Plugin {
                    install,
                    kind,
                    main,
                }
            }
        })
    }

    /// The types a `for` with `head` binds, in `head.binds` order, and the type of the value it
    /// iterates, `None` for a range.
    fn for_types(&mut self, sc: &mut Scope<'a>, head: &'a ForHead) -> (Vec<Type>, Option<Type>) {
        let n = head.binds.len();
        let (types, iterated) = match &head.iter {
            ForIter::Range { lo, hi } => {
                self.expect(sc, lo, &Type::Int, VALUE, Why::Plain);
                self.expect(sc, hi, &Type::Int, VALUE, Why::Plain);
                if let Some(second) = head.binds.get(1) {
                    let first = &head.binds[0].name;
                    self.push(
                        sc.file,
                        Diagnostic::error(second.span, "a range binds one name")
                            .hint(format!("bind one name: for {first} in …")),
                    );
                }
                let mut types = vec![Type::Int];
                types.resize(n, Type::Unknown);
                (types, None)
            }
            ForIter::Expr(iter) => {
                let ty = self.expr(sc, iter, None, VALUE);
                let types = bind_types(&ty, n).unwrap_or_else(|| {
                    let diag = match ty {
                        Type::Optional(_) => Diagnostic::error(
                            iter.span,
                            format!("cannot iterate {}, which may be nil", a(&ty)),
                        )
                        .hint(self.nil_use_hint(sc, iter)),
                        _ => Diagnostic::error(iter.span, format!("cannot iterate {}", a(&ty)))
                            .hint("a for iterates a list, a map or a range such as 0..<n"),
                    };
                    self.push(sc.file, diag);
                    vec![Type::Unknown; n]
                });
                (types, Some(ty))
            }
        };
        (types, iterated)
    }

    fn proc(&mut self, sc: &mut Scope<'a>, decl: &'a ast::Decl, proc: &'a Proc) {
        let (mut defaulted, mut named) = (false, false);
        for param in &proc.params {
            let name = &param.name;
            if param.named_only.is_some() {
                named = true;
                continue;
            }
            if named {
                self.push(
                    sc.file,
                    parser::positional_after_named(name.span, &name.name),
                );
            } else if param.default.is_none() && param.ty.is_some() && defaulted {
                self.push(
                    sc.file,
                    parser::required_after_default(name.span, &name.name, "give it a default"),
                );
            }
            defaulted |= param.default.is_some();
        }
        for ty in proc
            .params
            .iter()
            .filter_map(|p| p.ty.as_ref())
            .chain(&proc.rets)
        {
            self.written_type_faults(sc.file, ty);
        }
        self.doc_items(sc.file, decl, proc);
        let sig = self.proc_sig(decl);
        let code = Code::Proc {
            decl,
            rets: sig.rets.clone(),
        };
        let name = decl.name.name.as_str();
        // A proc that returns `!` never returns, so its body gives no value (§8.1).
        let never = sig.rets == [Type::Never];
        // A proc of one return type returns its body's value: its last expression (§7.6).
        let ret = match (sig.rets.as_slice(), proc.rets.as_slice()) {
            ([ty], [written]) if !never => Some(Why::Return {
                proc: name,
                ty,
                at: written.span,
            }),
            _ => None,
        };
        let want = match &ret {
            // The last expression is checked against the return type as a `return`'s value is:
            // an unknown type, the resolver's to report, takes any value quietly.
            Some(why @ Why::Return { ty, .. }) => Want::Value(Some((ty, why))),
            _ => Want::Nothing,
        };
        let mut gives = Gives::Nothing;
        self.in_code(sc, Site::Code, code, |this, sc| {
            let params = proc
                .params
                .iter()
                .zip(&sig.params)
                .filter(|(param, _)| param.name.name != "_")
                .map(|(param, sig)| param_local(&param.name, sig.ty.ty()))
                .collect();
            sc.frames.push(params);
            gives = this.block_as(sc, &proc.body, want);
            sc.frames.pop();
        });
        let what = format!("proc \"{name}\"");
        self.end_of_body(sc, &what, &proc.body, &sig.rets, ret.is_some(), &gives);
    }

    /// Reports the body of `what`, `proc "name"` or `this proc`, which returns `rets`, when it
    /// can reach its end where it must not: a proc that returns `!`, or one that returns
    /// values, whose body gave `gives`. `written` says its one return type is the body's
    /// value, so its last line may be that value.
    fn end_of_body(
        &mut self,
        sc: &Scope<'a>,
        what: &str,
        body: &'a Block,
        rets: &[Type],
        written: bool,
        gives: &Gives<'a>,
    ) {
        let never = rets == [Type::Never];
        // An unclosed body has no end to point at, and is the parser's error.
        let reaches_end =
            body.closed && !self.terminates(sc.file, body) && matches!(gives, Gives::Nothing);
        if never && reaches_end {
            let end = body.span.end;
            self.push(
                sc.file,
                Diagnostic::error(
                    Span::new(end.saturating_sub(1), end),
                    format!("{what} returns !, but can reach its end"),
                )
                .hint(NEVER_ENDS_HINT),
            );
        }
        if never || rets.is_empty() || rets.contains(&Type::Unknown) || !reaches_end {
            return;
        }
        let last = body
            .stmts
            .last()
            .filter(|stmt| matches!(stmt.kind, StmtKind::Expr(_) | StmtKind::Shell(_)) && written);
        let diag = if let Some(last) = last {
            Diagnostic::error(
                last.span,
                format!(
                    "{what} returns {}, but its last line gives nothing",
                    rets[0]
                ),
            )
            .hint(format!(
                "end the body on {}, or return one with return …",
                a(&rets[0])
            ))
        } else {
            let end = body.span.end;
            let hint = if written {
                "end the body on its value, or every path with return or fail(…)"
            } else {
                "end every path with return or fail(…)"
            };
            Diagnostic::error(
                Span::new(end.saturating_sub(1), end),
                format!(
                    "{what} can reach its end without returning {}",
                    show_types(rets)
                ),
            )
            .hint(hint)
        };
        self.push(sc.file, diag);
    }

    /// A proc written inline (§6.4), `expr`, which `expected` is the type the context expects
    /// of: its type, with each type it leaves out read off `expected`'s proc type (§14.24): a
    /// parameter's from the one in its place, the return types from it too. Where `expected`
    /// leaves them open with an `Unknown` return, `list.map`'s `U`, they are its body's last
    /// expression's. A parameter left out where no proc type is expected is reported, and a
    /// proc that leaves out its `->` there returns nothing, as a declared one does. Only code
    /// makes one: a setting or a default is reported.
    fn inline_proc(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        proc: &'a Proc,
        expected: Option<&Type>,
    ) -> Type {
        match sc.site {
            Site::Code => {}
            // A constant's is the evaluator's to report.
            Site::LoadTime => return Type::Unknown,
            Site::Setting | Site::Default => {
                self.push(
                    sc.file,
                    Diagnostic::error(
                        expr.span,
                        "a proc written inline is made when code runs, so a setting or a default cannot hold one",
                    )
                    .hint("declare it with ::, name :: proc(…) { … }, and use its name"),
                );
                return Type::Unknown;
            }
        }
        for ty in proc
            .params
            .iter()
            .filter_map(|p| p.ty.as_ref())
            .chain(&proc.rets)
        {
            self.written_type_faults(sc.file, ty);
        }
        let fits = expected.map(Type::non_nil);
        let wanted = match fits {
            Some(Type::Proc(sig)) => Some(Arc::clone(sig)),
            _ => None,
        };
        // An expected type that is not known, already reported, leaves nothing to report.
        let quiet = matches!(fits, Some(Type::Unknown));
        let mut params = Vec::with_capacity(proc.params.len());
        for (i, param) in proc.params.iter().enumerate() {
            let name = &param.name;
            let ty = match (&param.ty, wanted.as_ref().and_then(|sig| sig.params.get(i))) {
                (Some(ty), _) => self.written_type(sc.file, ty),
                (None, Some(given)) => given.ty.clone(),
                (None, None) if quiet => Type::Unknown,
                (None, None) => {
                    self.push(
                        sc.file,
                        Diagnostic::error(
                            name.span,
                            format!("cannot tell the type of {}", name.name),
                        )
                        .hint(format!(
                            "write it, proc({}: str) -> bool {{ … }}",
                            name.name
                        )),
                    );
                    Type::Unknown
                }
            };
            params.push(ProcParam {
                name: name.name.clone(),
                ty,
                mutable: param.mutable.is_some(),
                named_only: param.named_only.is_some(),
                optional: false,
            });
        }
        let (rets, ats, open) = if proc.rets.is_empty() {
            // What the type it fits returns; `Unknown` is left open, for its body to give.
            let given = wanted.as_ref().map_or(&[][..], |sig| sig.rets.as_slice());
            let open = matches!(given, [Type::Unknown]);
            let rets = if open { Vec::new() } else { given.to_vec() };
            let ats = vec![expr.span; rets.len()];
            (rets, ats, open)
        } else {
            let rets = proc
                .rets
                .iter()
                .map(|ty| self.written_type(sc.file, ty))
                .collect();
            (rets, proc.rets.iter().map(|ty| ty.span).collect(), false)
        };
        let never = rets == [Type::Never];
        // A proc of one return type returns its body's value: its last expression (§7.6).
        let ret = match rets.as_slice() {
            [ty] if !never => Some(Why::Return {
                proc: "this proc",
                ty,
                at: ats[0],
            }),
            _ => None,
        };
        let want = match &ret {
            // The last expression is checked against the return type as a `return`'s value is:
            // an unknown type, the resolver's to report, takes any value quietly. An open
            // type is the body's to give.
            Some(why @ Why::Return { ty, .. }) => Want::Value(Some((ty, why))),
            _ if open => Want::Value(None),
            _ => Want::Nothing,
        };
        let single = ret.is_some();
        let code = Code::Inline {
            rets: rets.clone(),
            ats: ats.clone(),
            open,
            outer: Box::new(sc.code.clone()),
        };
        let mut gives = Gives::Nothing;
        self.in_code(sc, Site::Code, code, |this, sc| {
            let locals = proc
                .params
                .iter()
                .zip(&params)
                .filter(|(param, _)| param.name.name != "_")
                .map(|(param, sig)| param_local(&param.name, sig.ty.clone()))
                .collect();
            sc.frames.push(locals);
            gives = this.block_as(sc, &proc.body, want);
            sc.frames.pop();
        });
        // Left open, it returns what its body's last expression gives, when it gives one. A
        // body that ends every path gives none to read, a `return` among them, which is
        // reported where it is: it returns an unknown type, which fits wherever it stands.
        let rets = match (&gives, open) {
            (Gives::Value(Type::Never, _), true) => vec![Type::Unknown],
            (Gives::Value(ty, _), true) => vec![ty.clone()],
            _ => rets,
        };
        self.end_of_body(sc, "this proc", &proc.body, &rets, single, &gives);
        self.inline_returns.insert((sc.file, proc.span), rets.len());
        Type::Proc(Arc::new(ProcSig { params, rets }))
    }

    /// The items of proc `decl`'s `///` lines (§1.2), declared in `file`: the `Parameters`
    /// block held to the parameters it declares, a `_` left out, each fault an error at its
    /// line. A described proc is also held to the lint's form: an item for each parameter and
    /// a `Returns` paragraph when it returns a value, each part missing a warning at its name.
    fn doc_items(&mut self, file: FileId, decl: &'a ast::Decl, proc: &Proc) {
        let Some(site) = self.sites.get(&key(decl)) else {
            return;
        };
        let name = &decl.name.name;
        let params: Vec<&str> = proc
            .params
            .iter()
            .map(|p| p.name.name.as_str())
            .filter(|param| *param != "_")
            .collect();
        let doc = ProcDoc::read(site.trivia);
        for fault in doc.faults(name, &params) {
            self.push(
                file,
                Diagnostic::error(fault.span, fault.message).hint(fault.hint),
            );
        }
        if !doc.described {
            return;
        }
        let sig = self.proc_sig(decl);
        let returns = match sig.rets.as_slice() {
            [] | [Type::Never] => None,
            rets => Some(show_types(rets)),
        };
        for finding in doc.findings(name, &params, returns.as_deref()) {
            self.push(
                file,
                Diagnostic::warning(Lint::ProcDescription, decl.name.span, finding.message)
                    .hint(finding.hint),
            );
        }
    }

    /// Proc `decl`'s signature, built once: each parameter's type is its annotation,
    /// else its default's, and each default is checked here.
    fn proc_sig(&mut self, decl: &'a ast::Decl) -> Rc<Signature> {
        if let Some(sig) = self.sigs.get(&key(decl)) {
            return Rc::clone(sig);
        }
        let DeclValue::Proc(proc) = &decl.value else {
            unreachable!("only a proc has a signature");
        };
        self.sig_building.insert(key(decl));
        let mut sc = self.site_scope(decl, Site::Default);
        // What a default calls is a call of the proc's, for the agents it reaches (§9.4).
        sc.code = Code::Proc {
            decl,
            rets: Vec::new(),
        };
        let params = proc
            .params
            .iter()
            .map(|param| {
                let written = param.ty.as_ref().map(|ty| self.written_type(sc.file, ty));
                let ty = match (written, &param.default) {
                    (Some(ty), Some(default)) => {
                        let why = Why::Declared {
                            what: format!("parameter {}", param.name.name),
                            at: (sc.file, param.ty.as_ref().map_or(param.span, |t| t.span)),
                        };
                        self.expect(&mut sc, default, &ty, VALUE, why);
                        ty
                    }
                    (Some(ty), None) => ty,
                    (None, Some(default)) => {
                        self.untyped_default(&mut sc, "parameter", &param.name, default)
                    }
                    // Reported by the parser.
                    (None, None) => Type::Unknown,
                };
                SigParam {
                    name: param.name.name.clone(),
                    ty: ParamTy::Is(ty),
                    mutable: param.mutable.is_some(),
                    named_only: param.named_only.is_some(),
                    presence: if param.default.is_some() {
                        Presence::Default
                    } else {
                        Presence::Required
                    },
                    at: Some((sc.file, param.name.span)),
                    ty_at: param.ty.as_ref().map(|ty| ty.span),
                }
            })
            .collect();
        let written = self.written_proc(sc.file, decl, proc);
        let sig = Rc::new(Signature {
            params,
            rets: proc
                .rets
                .iter()
                .map(|ty| self.written_type(sc.file, ty))
                .collect(),
            at: Some((sc.file, decl.name.span)),
            other: None,
            vars: type_vars(sc.file, decl),
            written,
        });
        self.sig_building.remove(&key(decl));
        self.sigs.insert(key(decl), Rc::clone(&sig));
        sig
    }

    /// Top-level proc `decl`'s signature as `afkd doc` prints it, `apps.deploy(target: str)`;
    /// `None` for a local proc and a proc of a test file, which it has no entry for.
    fn written_proc(&self, file: FileId, decl: &ast::Decl, proc: &Proc) -> Option<String> {
        if self
            .resolved
            .locals
            .defs
            .contains_key(&(file, decl.name.span.start))
        {
            return None;
        }
        let pkg = self.sites.get(&key(decl))?.pkg;
        let package = self.program.packages.get(pkg)?;
        // `afkd doc` has no entry for what a test file declares.
        if package.files.iter().any(|f| f.id == file && f.test) {
            return None;
        }
        let qualifier = pkgdoc::qualifier(pkg, package);
        let source = self.program.source(file).text();
        Some(pkgdoc::proc_signature(source, &qualifier, decl, proc))
    }

    /// The type of `name := default`, a parameter's or a struct field's: its default's,
    /// typed in `sc`. A default that does not show its type, `nil`, `[ ]` or `{ }`, bare or in
    /// parentheses, is reported with the hint to write the type, and is `Unknown`; so is a
    /// member's name, `High` or `Failed(why)`, as any member is where no enum is expected,
    /// by [`stray_member`](Self::stray_member), its `noun` the parameter or field that is
    /// `name`.
    fn untyped_default(
        &mut self,
        sc: &mut Scope<'a>,
        noun: &str,
        name: &Ident,
        default: &'a Expr,
    ) -> Type {
        let bare = strip_parens(default);
        if let Some((word, span, args)) = self.bare_member(sc, bare) {
            return self.stray_member(sc, span, word, args, None, Some((noun, name)));
        }
        let message = match &bare.kind {
            ExprKind::Nil => "nil has no type of its own".to_owned(),
            ExprKind::List(items) if items.is_empty() => {
                "cannot infer the item type of an empty list".to_owned()
            }
            ExprKind::Map(entries) if entries.is_empty() => {
                "cannot infer the value type of an empty map".to_owned()
            }
            _ => return self.expr(sc, default, None, VALUE),
        };
        self.push(
            sc.file,
            Diagnostic::error(bare.span, message)
                .hint(format!("write `{}: T = default`", name.name)),
        );
        Type::Unknown
    }

    /// The type of struct field `field` of `decl`, written `name := default`: its
    /// default's, typed once at load, in the file `decl` is in. A default of a proc type is
    /// a proc value, and is not reported. The field is `Unknown` while it is being typed,
    /// so a default that reads its own field ends.
    fn struct_field_type(&mut self, decl: &'a ast::Decl, field: &'a ast::FieldDecl) -> Type {
        let key: StructFieldKey = field;
        if let Some(ty) = self.struct_field_types.get(&key) {
            return ty.clone();
        }
        // A field with a written type is typed by `declared_fields`.
        let (None, Some(default)) = (&field.ty, &field.default) else {
            return Type::Unknown;
        };
        if !self.struct_field_typing.insert(key) {
            return Type::Unknown;
        }
        let mut sc = self.site_scope(decl, Site::LoadTime);
        let ty = self.untyped_default(&mut sc, "field", &field.name, default);
        self.struct_field_typing.remove(&key);
        self.struct_field_types.insert(key, ty.clone());
        ty
    }

    /// Types each `name := default` field of struct `decl` not yet typed, so
    /// [`Checker::declared_fields`] has every field's type. A default that builds or reads
    /// another struct types that struct's defaults first, whatever order they are asked in.
    fn type_struct_defaults(&mut self, decl: &'a ast::Decl) {
        let DeclValue::Struct(of) = &decl.value else {
            return;
        };
        for field in of.fields.iter().filter(|f| f.ty.is_none()) {
            self.struct_field_type(decl, field);
        }
    }

    /// The checked type of `ty`, written in `file`.
    fn written_type(&self, file: FileId, ty: &ast::Type) -> Type {
        self.record_shown(file, ty);
        Type::from_ast(ty, &|name, args| self.written_named(file, name, args))
    }

    /// The type `name`, written in `file` with the types `args` in brackets after it, none
    /// for a bare name: a type alias that takes type parameters as its type with them in
    /// place of those (§5.12), each `Unknown` where they are not as many as it takes or the
    /// type would grow past an instance's bounds, both of which are reported; any other
    /// name as [`named_type`](Self::named_type) gives it, its brackets applied.
    fn written_named(&self, file: FileId, name: &QName, args: Vec<Type>) -> Type {
        if let Some((decl, alias, declared_in)) = self.generic_alias(file, name) {
            return self
                .alias_applied(decl, alias, declared_in, args)
                .unwrap_or(Type::Unknown);
        }
        let named = self.named_type(file, name);
        if args.is_empty() {
            named
        } else {
            named.applied(args)
        }
    }

    /// The type `name` names in `file`: a struct, enum or type alias of the file's
    /// package or of a package it imports, an alias as the type it names; a handle or error
    /// type, or a worker kind's agent or reply type, of a provider plugin the file imports;
    /// or a std package's type, as [`StdBindings::std_type`] reads it, staged spellings
    /// included. Anything else is the resolver's, and `Unknown` here.
    ///
    /// [`StdBindings::std_type`]: crate::collection::StdBindings::std_type
    fn named_type(&self, file: FileId, name: &QName) -> Type {
        // Where the program has no type parameter and no local definition, a name of one word
        // names the same type wherever the file writes it, so the struct it names is looked up
        // once.
        let word = match name.segments.as_slice() {
            [word]
                if self.resolved.type_vars.is_empty() && self.resolved.locals.defs.is_empty() =>
            {
                Some(word.name.as_str())
            }
            _ => None,
        };
        let known =
            word.and_then(|word| self.named_structs.borrow().get(&file)?.get(word).cloned());
        if let Some(known) = known {
            return known;
        }
        if let Some(var) = self.resolved.type_vars.get(&(file, name.span)) {
            return Type::Var(Arc::clone(var));
        }
        if let Some((pkg, decl)) = self.resolved.decl_named(self.program, file, name) {
            match decl.value {
                // A struct that takes type parameters is named with an `Unknown` for each,
                // which the brackets it is written with fill in (§5.8).
                DeclValue::Struct(ref of) => {
                    let ty = Type::Struct {
                        pkg: pkg.to_owned(),
                        name: decl.name.name.clone(),
                        local: self.local_key(file, decl),
                        args: vec![Type::Unknown; of.type_params.len()],
                    };
                    if let Some(word) = word {
                        self.named_structs
                            .borrow_mut()
                            .entry(file)
                            .or_default()
                            .insert(word.to_owned(), ty.clone());
                    }
                    return ty;
                }
                DeclValue::Enum(_) => return enum_type(pkg, decl, self.local_key(file, decl)),
                // One that takes type parameters, named with none, is its type with each
                // `Unknown`, which its use reports (§5.12).
                DeclValue::Alias(ref alias) => {
                    let ty = self.alias_type(decl, alias);
                    return match self.decl_file(file, decl) {
                        Some(declared_in) if !alias.type_params.is_empty() => {
                            let owner = (declared_in, decl.name.span.start);
                            ty.subst(owner, &vec![Some(Type::Unknown); alias.type_params.len()])
                        }
                        _ => ty,
                    };
                }
                _ => {}
            }
        }
        let Some(scope) = self.resolved.files.get(&file) else {
            return Type::Unknown;
        };
        if let [first, ty] = name.segments.as_slice() {
            if scope.packages.contains_key(&first.name) {
                return Type::Unknown;
            }
            if let Some(p) = scope.plugins.get(&first.name) {
                let schema = self.opts.schemas.plugin(&p.install);
                let worker = || {
                    worker_types(&p.install, schema?)
                        .into_iter()
                        .find(|(name, _)| *name == ty.name)
                        .map(|(_, ty)| ty)
                };
                // One of the plugin's own enums or structs (§16.3).
                let declared = || {
                    let schema = schema?;
                    if let Some(members) = schema.enums.get(&ty.name) {
                        return Some(Type::Enum(Arc::clone(members)));
                    }
                    schema
                        .structs
                        .contains_key(&ty.name)
                        .then(|| Type::PluginStruct {
                            install: p.install.clone(),
                            name: ty.name.clone(),
                        })
                };
                return match p.shape {
                    Some(PluginShape::Provider) if ty.name == "Error" => {
                        Type::Error(ErrorOf::Plugin {
                            install: p.install.clone(),
                        })
                    }
                    Some(PluginShape::Provider) => {
                        declared().or_else(worker).unwrap_or_else(|| Type::Handle {
                            install: p.install.clone(),
                            name: ty.name.clone(),
                        })
                    }
                    _ => Type::Unknown,
                };
            }
        }
        let segments: Vec<&str> = name.segments.iter().map(|s| s.name.as_str()).collect();
        match scope.std.std_type(&segments) {
            StdType::Found(ty, _) => ty,
            StdType::Unknown(_) | StdType::NotStd => Type::Unknown,
        }
    }

    /// The type alias `decl` names (§5.12), typed in its own file, once. An alias met again
    /// while it is typed is in a cycle, which the resolver reports, and `Unknown`. The aliases
    /// its type names are typed before it, deepest first, so typing it reads each of theirs
    /// as typed and a chain of aliases takes no stack per alias.
    fn alias_type(&self, decl: &'a ast::Decl, alias: &'a ast::AliasDecl) -> Type {
        let key = key(decl);
        if let Some(ty) = self.alias_types.borrow().get(&key) {
            return ty.clone();
        }
        if !self.sites.contains_key(&key) || !self.alias_typing.borrow_mut().insert(key) {
            return Type::Unknown;
        }
        self.type_aliases_from(decl, alias);
        self.alias_types
            .borrow()
            .get(&key)
            .cloned()
            .unwrap_or(Type::Unknown)
    }

    /// Types alias `decl`, already marked as being typed, after each alias its type names
    /// that is not typed yet, with a stack of its own: one frame per alias being typed, with
    /// the aliases its type names and how many of them it has taken.
    fn type_aliases_from(&self, decl: &'a ast::Decl, alias: &'a ast::AliasDecl) {
        let frame = |decl: &'a ast::Decl, alias: &'a ast::AliasDecl| {
            let file = self.sites.get(&key(decl)).map(|site| site.file)?;
            Some((decl, alias, file, self.aliases_named(file, &alias.ty), 0))
        };
        let mut frames: Vec<_> = frame(decl, alias).into_iter().collect();
        while let Some((decl, alias, file, next, taken)) = frames.last_mut() {
            let Some(&(next_decl, next_alias)) = next.get(*taken) else {
                let (decl, alias, file) = (*decl, *alias, *file);
                frames.pop();
                self.type_alias(key(decl), file, alias);
                continue;
            };
            *taken += 1;
            let next_key = key(next_decl);
            if self.alias_types.borrow().contains_key(&next_key)
                || !self.sites.contains_key(&next_key)
                || !self.alias_typing.borrow_mut().insert(next_key)
            {
                continue;
            }
            frames.extend(frame(next_decl, next_alias));
        }
    }

    /// Types alias `alias`, by `key` and declared in `file`, as written, and marks it typed.
    fn type_alias(&self, key: DeclKey, file: FileId, alias: &ast::AliasDecl) {
        let ty = self.written_type(file, &alias.ty);
        // One made of more than 256 types is unknown, and so is one that names such an alias,
        // so a chain of aliases whose type doubles at each step stops where it first passes
        // that, which that declaration alone reports (§5.12).
        let grown = generic_struct::past_parts(&ty).is_some() || self.names_grown(file, &alias.ty);
        let ty = if grown {
            self.alias_grown.borrow_mut().insert(key);
            Type::Unknown
        } else {
            ty
        };
        self.alias_typing.borrow_mut().remove(&key);
        self.alias_types.borrow_mut().insert(key, ty);
    }

    /// The aliases typing type `ty`, written in `file`, reads, in the order written: each
    /// name's alias as written, whose note a mismatch shows, then the alias at its end, which
    /// the type is.
    fn aliases_named(
        &self,
        file: FileId,
        ty: &ast::Type,
    ) -> Vec<(&'a ast::Decl, &'a ast::AliasDecl)> {
        let mut names = Vec::new();
        named_in(ty, &mut names);
        let mut aliases: Vec<(&'a ast::Decl, &'a ast::AliasDecl)> = Vec::new();
        for name in names {
            if self.resolved.type_vars.contains_key(&(file, name.span)) {
                continue;
            }
            let written = self.resolved.decl_written(self.program, file, name);
            let end = self.resolved.decl_named(self.program, file, name);
            for (_, decl) in written.into_iter().chain(end) {
                if let DeclValue::Alias(alias) = &decl.value {
                    if !aliases.iter().any(|(seen, _)| std::ptr::eq(*seen, decl)) {
                        aliases.push((decl, alias));
                    }
                }
            }
        }
        aliases
    }

    /// Where `decl`, named in `file`, is declared when it is a local definition (§4.4):
    /// what tells a local struct or enum from another of its name.
    fn local_key(&self, file: FileId, decl: &ast::Decl) -> Option<(FileId, usize)> {
        let local = self.resolved.local(file, decl)?;
        Some((local.file, decl.name.span.start))
    }

    /// The name and type of each field of struct type `ty`, in declaration order; `None` when
    /// `ty` is not a struct.
    fn field_types_of(&self, ty: &Type) -> Option<Vec<(String, Type)>> {
        let fields = self.struct_fields(ty)?;
        Some(
            fields
                .iter()
                .map(|(name, ty, _, _)| ((*name).to_owned(), ty.clone()))
                .collect(),
        )
    }

    /// The fields of struct type `ty`, in declaration order, each typed in the
    /// declaration's file, with where it is declared; `None` when `ty` is not a struct.
    /// Typed once a struct, as every literal of it asks, with its type parameters, which
    /// `ty`'s types then stand in for (§5.8).
    fn struct_fields(&self, ty: &Type) -> Option<Rc<[StructField<'a>]>> {
        let Type::Struct {
            pkg,
            name,
            local,
            args,
        } = ty
        else {
            return None;
        };
        let (decl, file) = self.type_decl(pkg, name, *local)?;
        let fields = self.declared_fields(decl, file)?;
        if args.is_empty() {
            return Some(fields);
        }
        let owner = (file, decl.name.span.start);
        let types: Vec<Option<Type>> = args.iter().cloned().map(Some).collect();
        Some(
            fields
                .iter()
                .map(|(name, ty, file, at)| (*name, ty.subst(owner, &types), *file, *at))
                .collect(),
        )
    }

    /// The fields of struct `decl`, declared in `file`, typed as it writes them, its type
    /// parameters as themselves; typed once. `None` when `decl` is no struct, and every
    /// field `Unknown` for one that holds itself with other types, which is reported.
    /// A `name := default` field has its default's type, which
    /// [`Checker::type_struct_defaults`] gave it; the list is kept only once every such
    /// field has one, so an uncached list is returned only inside a cycle of defaults.
    fn declared_fields(&self, decl: &'a ast::Decl, file: FileId) -> Option<Rc<[StructField<'a>]>> {
        let key: DeclKey = decl;
        if let Some(fields) = self.struct_fields.borrow().get(&key) {
            return Some(Rc::clone(fields));
        }
        let grows = self.holds_itself(decl, file).is_some();
        let DeclValue::Struct(decl) = &decl.value else {
            return None;
        };
        let mut typed = true;
        let fields: Rc<[StructField<'a>]> = decl
            .fields
            .iter()
            .map(|field| {
                let ty = match &field.ty {
                    // One that holds itself with types that grow, which is reported, would
                    // make every walk over its fields endless.
                    Some(_) if grows => Type::Unknown,
                    Some(ty) => self.written_type(file, ty),
                    // `name := default`: the parser gives a field with no type a default.
                    None => {
                        let at: StructFieldKey = field;
                        self.struct_field_types
                            .get(&at)
                            .cloned()
                            .unwrap_or_else(|| {
                                typed = false;
                                Type::Unknown
                            })
                    }
                };
                let at = field.ty.as_ref().map_or(field.span, |ty| ty.span);
                (field.name.name.as_str(), ty, file, at)
            })
            .collect();
        if typed {
            self.struct_fields
                .borrow_mut()
                .insert(key, Rc::clone(&fields));
        }
        Some(fields)
    }

    /// The declaration of the type `name` of package `pkg`, or of the local one `local`
    /// names (§4.4), with the file it is in.
    fn type_decl(
        &self,
        pkg: &str,
        name: &str,
        local: Option<(FileId, usize)>,
    ) -> Option<(&'a ast::Decl, FileId)> {
        let resolved = self.resolved;
        if let Some(at) = local {
            let local = resolved.locals.defs.get(&at)?;
            Some((local.decl, local.file))
        } else {
            let declared = resolved.packages.get(pkg)?.names.get(name)?;
            Some((declared.decl, declared.file))
        }
    }

    /// The declaration of struct type `ty` and its struct, which holds the fields; `None`
    /// when `ty` is not a struct.
    fn struct_decl(&self, ty: &Type) -> Option<(&'a ast::Decl, &'a ast::StructDecl)> {
        let Type::Struct {
            pkg, name, local, ..
        } = ty
        else {
            return None;
        };
        let decl = self.type_decl(pkg, name, *local)?.0;
        match &decl.value {
            DeclValue::Struct(st) => Some((decl, st)),
            _ => None,
        }
    }

    /// The declaration of enum `e` and its enum, which holds the members; `None` for afkd's
    /// and a plugin's sets of words.
    fn enum_decl(&self, e: &EnumType) -> Option<(&'a ast::Decl, &'a ast::EnumDecl)> {
        let (pkg, name) = e.name.as_ref()?;
        let decl = self.type_decl(pkg, name, e.local)?.0;
        match &decl.value {
            DeclValue::Enum(en) => Some((decl, en)),
            _ => None,
        }
    }

    /// Whether `==` and `!=` take two values of `ty` (§6.3): a struct when every field's
    /// type does, recursively, and an enum when every value its members carry does.
    fn comparable(&self, ty: &Type) -> bool {
        self.comparable_in(ty, &mut Vec::new())
    }

    /// [`Checker::comparable`], `seen` holding the structs and enums already being judged,
    /// so one that holds itself ends.
    fn comparable_in(&self, ty: &Type, seen: &mut Vec<Type>) -> bool {
        match ty {
            Type::Enum(e) if e.carries => {
                if seen.contains(ty) {
                    return true;
                }
                seen.push(ty.clone());
                self.enum_members(e)
                    .unwrap_or_default()
                    .iter()
                    .flat_map(|(_, values)| values.iter())
                    .all(|value| self.comparable_in(value, seen))
            }
            Type::Struct { .. } => {
                if seen.contains(ty) {
                    return true;
                }
                seen.push(ty.clone());
                self.struct_fields(ty)
                    .unwrap_or_default()
                    .iter()
                    .all(|(_, field, ..)| self.comparable_in(field, seen))
            }
            Type::List(item) | Type::Optional(item) => self.comparable_in(item, seen),
            Type::Map(key, value) => {
                self.comparable_in(key, seen) && self.comparable_in(value, seen)
            }
            ty => ty.comparable(),
        }
    }

    fn block(&mut self, sc: &mut Scope<'a>, block: &'a Block) {
        self.block_as(sc, block, Want::Nothing);
    }

    /// `block`'s statements, in a frame of their own, and what it gives when `want` asks
    /// for its value (§7.1): its last statement is then walked as that value.
    fn block_as(&mut self, sc: &mut Scope<'a>, block: &'a Block, want: Want<'_>) -> Gives<'a> {
        // Take the first block a code walk enters as its body.
        let body = sc.body.is_none();
        if body {
            sc.body = Some(block);
        }
        sc.frames.push(Vec::new());
        let narrowed = sc.narrowed.len();
        // What ended every path, until the first statement after it is reported.
        let mut ended: Option<End> = None;
        let mut warned = false;
        let mut gives = Gives::Nothing;
        let last = block.stmts.len().checked_sub(1);
        for (i, stmt) in block.stmts.iter().enumerate() {
            if let Some(end) = ended.filter(|_| !warned) {
                self.never_runs(sc, stmt, end);
                warned = true;
            }
            match want {
                Want::Value(expected) if Some(i) == last => {
                    gives = self.tail(sc, stmt, expected);
                    // A path that ended before it never reaches it.
                    if ended.is_some() {
                        gives = Gives::Value(Type::Never, None);
                    }
                }
                _ => self.stmt(sc, stmt),
            }
            sc.declared_before(stmt, &block.stmts[i + 1..]);
            ended = ended.or_else(|| self.ends(sc.file, stmt, true));
        }
        sc.narrowed.truncate(narrowed);
        sc.frames.pop();
        if body {
            sc.body = None;
        }
        gives
    }

    fn stmt(&mut self, sc: &mut Scope<'a>, stmt: &'a Stmt) {
        match &stmt.kind {
            StmtKind::Let {
                name,
                ty: Some(ty),
                value,
                ..
            } => {
                self.written_type_faults(sc.file, ty);
                let declared = self.written_type(sc.file, ty);
                self.note_reads_into(sc, value, &declared, true);
                let why = Why::Declared {
                    what: format!("local {}", name.name),
                    at: (sc.file, ty.span),
                };
                match self.made_agent(sc, value) {
                    Some(made) => {
                        let got = self.agent_local(sc, name, strip_parens(value), made);
                        if !got.fits(&declared) {
                            self.mismatch(sc, value, &declared, &got, &why);
                        }
                    }
                    None => {
                        self.expect(sc, value, &declared, VALUE, why);
                    }
                }
                Self::declare(sc, name, declared, Declared::Let { value, rest: &[] });
            }
            StmtKind::Let { name, value, .. } if is_nil(value) => {
                self.untyped_nil(sc, name, strip_parens(value).span);
                Self::declare(sc, name, Type::Unknown, Declared::Let { value, rest: &[] });
            }
            StmtKind::Let { name, value, .. } if self.bare_member(sc, value).is_some() => {
                if let Some((word, span, args)) = self.bare_member(sc, value) {
                    self.stray_member(sc, span, word, args, None, Some(("local", name)));
                }
                Self::declare(sc, name, Type::Unknown, Declared::Let { value, rest: &[] });
            }
            StmtKind::Let { name, value, .. } => {
                let mut ty = match self.made_agent(sc, value) {
                    Some(made) => self.agent_local(sc, name, strip_parens(value), made),
                    None => self.expr(sc, value, None, VALUE),
                };
                if ty == Type::Never {
                    self.never_bound(sc, value);
                    ty = Type::Unknown;
                }
                Self::declare(sc, name, ty, Declared::Let { value, rest: &[] });
            }
            StmtKind::LetMany { names, value } => {
                let written: Vec<&str> =
                    names.iter().map(|bound| bound.name.name.as_str()).collect();
                let types = self.destructured(sc, &written, false, value);
                for (bound, ty) in names.iter().zip(types) {
                    Self::declare(sc, &bound.name, ty, Declared::Destructured);
                }
            }
            // `_ = value` drops it, all its values if it has several.
            StmtKind::Assign {
                target,
                op: ast::AssignOp::Set,
                value,
            } if target.is_discard() => {
                if self.values(sc, value) == [Type::Never] {
                    self.never_bound(sc, value);
                }
            }
            StmtKind::Assign { target, op, value } => self.assign(sc, target, *op, value),
            StmtKind::AssignMany { targets, value } => {
                let written: Vec<&str> = targets
                    .iter()
                    .map(|target| self.text(sc.file, target.span))
                    .collect();
                let types = self.destructured(sc, &written, true, value);
                for (target, ty) in targets.iter().zip(types) {
                    if !target.is_discard() {
                        self.assign_value(sc, target, value, &ty);
                    }
                }
            }
            StmtKind::If(first) => {
                self.if_value(sc, first, Want::Nothing, false);
                // `if x == nil { return }`, or `{ break }` or `{ continue }` in a loop: the
                // rest of the block runs only when the condition was false. A pattern head
                // says nothing of nil.
                if first.pattern.is_none()
                    && first.else_.is_none()
                    && self.block_ends(sc.file, &first.then, true).is_some()
                {
                    let (_, otherwise) = Self::nil_facts(sc, &first.cond);
                    sc.narrowed.extend(otherwise);
                }
            }
            StmtKind::Match(stmt) => {
                self.match_stmt(sc, stmt, Want::Nothing, false);
            }
            StmtKind::For(stmt) => self.for_stmt(sc, stmt),
            StmtKind::Parallel { max, body } => self.parallel(sc, max.as_ref(), body),
            StmtKind::With { scope, body } => {
                self.with_value(sc, scope, body, Want::Nothing, false);
            }
            StmtKind::Jailed { jail, body } => {
                self.jailed_value(sc, jail, body, Want::Nothing, false);
            }
            StmtKind::Return(values) => self.ret(sc, stmt.span, values),
            StmtKind::Break => self.loop_exit(sc, stmt.span, "break", "ends the innermost for"),
            StmtKind::Continue => self.loop_exit(
                sc,
                stmt.span,
                "continue",
                "goes on with the innermost for's next iteration",
            ),
            StmtKind::Shell(line) => self.shell_line(sc, line),
            StmtKind::Block(block) => self.block(sc, block),
            StmtKind::Expr(value) => self.expr_stmt(sc, value),
            // A local definition (§4.4), checked as a top-level one is: at its site, in
            // a scope of its own that holds none of the code's locals. One the resolver
            // did not register, having reported it, is skipped.
            StmtKind::Decl(decl) => {
                if self.sites.contains_key(&key(decl)) {
                    let mut sc = self.site_scope(decl, Site::LoadTime);
                    self.decl(&mut sc, decl);
                }
            }
        }
    }

    /// `with`'s scope, which must be an `afkd.Scope` (§7.8).
    fn with_scope(&mut self, sc: &mut Scope<'a>, scope: &'a Expr) {
        let pos = Pos {
            with_operand: true,
            ..VALUE
        };
        let ty = self.expr(sc, strip_parens(scope), None, pos);
        if !ty.fits(&Type::Scope) {
            self.push(
                sc.file,
                Diagnostic::error(scope.span, format!("with takes an afkd.Scope, found {ty}"))
                    .hint(format!("with enters a scope, such as {}", scopes())),
            );
        }
    }

    /// A `match` (§7.12): its value is a result or an enum, each arm's pattern one of its
    /// cases, and every case is taken, once. Each arm is walked in a frame of its own
    /// holding the names it binds, under the narrowing the match started with, as an
    /// `if`'s branches are, and as its value when `want` asks for the match's; `expr` when
    /// it stands where an expression does.
    fn match_stmt(
        &mut self,
        sc: &mut Scope<'a>,
        stmt: &'a MatchStmt,
        want: Want<'_>,
        expr: bool,
    ) -> Gives<'a> {
        let ty = self.expr(sc, &stmt.value, None, VALUE);
        let cases = self.match_cases(sc, &stmt.value, &ty);
        let mark = sc.narrowed.len();
        // Each case taken so far, with where.
        let mut taken: Vec<(String, Span)> = Vec::new();
        let mut any: Option<Span> = None;
        let mut joined = Joined::arms();
        for arm in &stmt.arms {
            let pattern = &arm.pattern;
            // The name a pattern binds the whole value to: `mut e`, or the last arm's bare
            // word that names no member, which the resolver found.
            let whole = match &pattern.kind {
                PatternKind::Bind(place) => place.name(),
                PatternKind::Member { name, places: None }
                    if self.resolved.bound_words.contains(&(sc.file, pattern.span)) =>
                {
                    Some(name)
                }
                _ => None,
            };
            // The type each place of a member pattern binds, in order.
            let mut places = Vec::new();
            if any.is_some() {
                self.push(
                    sc.file,
                    Diagnostic::error(
                        pattern.span,
                        "this arm never runs: _ above takes every case",
                    )
                    .hint("move _ last, or drop this arm"),
                );
            } else if whole.is_some() {
                // A guarded arm covers nothing: the guard may refuse the value.
                any = arm.guard.is_none().then_some(pattern.span);
            } else if let Some(judged) = self.judge_pattern(sc, &cases, &ty, pattern) {
                let Judged {
                    case,
                    places: types,
                    literal,
                } = judged;
                places = types;
                match taken.iter().find(|(seen, _)| *seen == case) {
                    Some((_, first)) => {
                        let note = format!("the first is here {}", self.at(sc.file, *first));
                        self.push(
                            sc.file,
                            Diagnostic::error(pattern.span, format!("{case} has two arms"))
                                .note(note)
                                .hint("merge them into one arm"),
                        );
                    }
                    None if literal || arm.guard.is_some() => {}
                    None => taken.push((case, pattern.span)),
                }
            } else if pattern.kind == PatternKind::Any {
                any = arm.guard.is_none().then_some(pattern.span);
            }
            sc.frames.push(Vec::new());
            if let Some(name) = whole {
                // The whole value, as the match's value is typed; open where the match is
                // not judged.
                let held = match cases {
                    Cases::Open => Type::Unknown,
                    _ => ty.clone(),
                };
                Self::declare(sc, name, held, Declared::Matched);
            }
            Self::declare_places(sc, pattern, &places);
            if let Some(guard) = &arm.guard {
                self.condition(sc, guard);
            }
            let broken = pattern.kind == PatternKind::Error;
            self.arm_value(sc, &mut joined, &arm.body, want, broken);
            sc.frames.pop();
            sc.narrowed.truncate(mark);
        }
        let gives = self.give(sc, &joined, want, expr);
        // Every arm's frame is popped, so the name the rule picks is judged where the match stands.
        self.rebuilt_arm(sc, stmt, &ty, &cases, &gives);
        let missing: Vec<String> = cases
            .all()
            .into_iter()
            .filter(|case| !taken.iter().any(|(seen, _)| seen == case))
            .collect();
        // An arm the parser could not read is reported, and may have been any case.
        let broken = stmt
            .arms
            .iter()
            .any(|arm| arm.pattern.kind == PatternKind::Error);
        if any.is_some() || broken || missing.is_empty() {
            return gives;
        }
        let hint = match missing.as_slice() {
            [case] => {
                let member = case.as_str();
                let arm = match (&cases, parser::result_member(member)) {
                    // A result that gives nothing is matched `Ok()`.
                    (Cases::Result(value, _), Some(true)) if **value == Type::Nil => {
                        format!("{case}()")
                    }
                    // A result of any value is matched `Ok(_)`; its value is never read.
                    (Cases::Result(value, _), Some(true)) if **value == Type::Discard => {
                        format!("{case}(_)")
                    }
                    (Cases::Result(..), Some(true)) => format!("{case}(v)"),
                    (Cases::Result(..), _) => format!("{case}(e)"),
                    (Cases::Enum(e), _) => self.member_pattern(e, member),
                    (Cases::Open, _) => case.clone(),
                };
                format!("add an arm for it: {arm} => …, or _ => … for the rest")
            }
            _ => "add an arm for each, or _ => … for the rest".to_owned(),
        };
        let missing: Vec<&str> = missing.iter().map(String::as_str).collect();
        let at = Span::new(stmt.span.start, stmt.span.start + parser::MATCH.len());
        self.push(
            sc.file,
            Diagnostic::error(at, format!("match does not cover {}", and_list(&missing)))
                .hint(hint),
        );
        gives
    }

    /// The cases a match on `value`, of type `ty`, takes: a result's `Ok` and `Err`, or an
    /// enum's members. Any other type is reported, and its arms are not judged.
    fn match_cases(&mut self, sc: &Scope<'a>, value: &Expr, ty: &Type) -> Cases {
        match ty {
            Type::Result(value, error) => Cases::Result(value.clone(), error.clone()),
            Type::Enum(e) => Cases::Enum(Arc::clone(e)),
            Type::Unknown | Type::Never => Cases::Open,
            Type::Optional(inner) if matches!(**inner, Type::Result(..) | Type::Enum(_)) => {
                let hint = self.nil_use_hint(sc, value);
                self.push(
                    sc.file,
                    Diagnostic::error(
                        value.span,
                        format!("cannot match {}, which may be nil", a(ty)),
                    )
                    .hint(hint),
                );
                Cases::Open
            }
            _ => {
                self.push(
                    sc.file,
                    Diagnostic::error(value.span, format!("cannot match {}", a(ty)))
                        .hint("match takes a result[T, E] or an enum value"),
                );
                Cases::Open
            }
        }
    }

    /// Judges `pattern`, one a `match` arm or an `if` head takes of a value of type `ty`
    /// whose cases are `cases`: the case it takes, as [`pattern_case`](Self::pattern_case)
    /// names it, the types its places bind, and whether it has a literal place, which
    /// covers nothing, as the values it names are the only ones it takes. `None` for a
    /// pattern that takes no case, which is reported when it should be. A pattern whose
    /// places were refused is the one error, and takes its case.
    fn judge_pattern(
        &mut self,
        sc: &mut Scope<'a>,
        cases: &Cases,
        ty: &Type,
        pattern: &'a ast::Pattern,
    ) -> Option<Judged> {
        let case = self.pattern_case(sc, cases, ty, pattern)?;
        let (places, refused) = self.place_types(sc, cases, pattern);
        let literal = self.literal_places(sc, pattern, &places) && !refused;
        Some(Judged {
            case,
            places,
            literal,
        })
    }

    /// Declares the names the places of `pattern` bind, `places` their types in order, as
    /// matched values.
    fn declare_places(sc: &mut Scope<'a>, pattern: &'a ast::Pattern, places: &[Type]) {
        let PatternKind::Member {
            places: Some(written),
            ..
        } = &pattern.kind
        else {
            return;
        };
        for (i, place) in written.iter().enumerate() {
            if let Some(name) = place.name() {
                let ty = places.get(i).cloned().unwrap_or(Type::Unknown);
                Self::declare(sc, name, ty, Declared::Matched);
            }
        }
    }

    /// The case `pattern` takes of `cases`, the cases of a match on a `ty`, as a message
    /// names it: `Ok`, `Err` or `Low`. A pattern of another type's cases, or an enum's
    /// member it lacks, is reported; `_`, and any pattern of a match not judged, takes
    /// none.
    fn pattern_case(
        &mut self,
        sc: &Scope<'a>,
        cases: &Cases,
        ty: &Type,
        pattern: &ast::Pattern,
    ) -> Option<String> {
        let PatternKind::Member { name: member, .. } = &pattern.kind else {
            return None;
        };
        let shown = member.name.clone();
        match cases {
            Cases::Open => None,
            // Its places are judged with the types they bind.
            Cases::Result(..) if parser::result_member(&member.name).is_some() => Some(shown),
            Cases::Result(..) => {
                let shown = format!("{shown} is not a pattern of {}", a(ty));
                self.push(
                    sc.file,
                    Diagnostic::error(pattern.span, shown)
                        .hint("its patterns are Ok(…), Err(…) and _"),
                );
                None
            }
            Cases::Enum(e) => {
                if e.has(&member.name) {
                    return Some(shown);
                }
                self.push(sc.file, no_member_of(member.span, ty, e, &member.name, ""));
                None
            }
        }
    }

    /// `Ok(value)` or `Err(error)`, `call`, whose callee is `callee`, which builds the result
    /// type `expected` is (§5.4): its value is checked against that type's `T` or `E`, and
    /// the callee is recorded for the IR builder. With no type to give the result, `expected`
    /// open or already reported, its value is typed with nothing expected of it. The `Ok` of
    /// a `result[nil, E]` carries no value, so it is built `Ok()`, and a value written there
    /// is reported.
    fn result_call(
        &mut self,
        sc: &mut Scope<'a>,
        call: &'a Expr,
        callee: &Expr,
        ok: bool,
        args: &'a [Arg],
        expected: Option<&Type>,
    ) -> Type {
        let word = if ok {
            parser::OK_MEMBER
        } else {
            parser::ERR_MEMBER
        };
        let what = if ok { "value" } else { "error" };
        // A result that gives nothing is built `Ok()`: no value is written (§5.4).
        if ok {
            match expected.map(Type::non_nil) {
                Some(want @ Type::Result(value_ty, _)) if **value_ty == Type::Nil => {
                    if args.is_empty() {
                        self.result_calls.insert((sc.file, callee.span), ok);
                    } else {
                        self.push(
                            sc.file,
                            Diagnostic::error(call.span, format!("{want}.{word} takes no values"))
                                .hint(format!("write {word}()")),
                        );
                        // A `nil` says nothing more; any other value is typed alone.
                        for arg in args.iter().filter(|arg| !is_nil(&arg.value)) {
                            self.expr(sc, &arg.value, None, VALUE);
                        }
                    }
                    return want.clone();
                }
                // Open or already reported: `Ok()` gives no type, and no error.
                Some(Type::Unknown | Type::Never) if args.is_empty() => return Type::Unknown,
                _ => {}
            }
        }
        let value = self.result_member_value(sc, call, word, what, args);
        let Some(value) = value else {
            for arg in args {
                self.expr(sc, &arg.value, None, VALUE);
            }
            return Type::Unknown;
        };
        if let Some(want @ Type::Result(value_ty, error_ty)) = expected.map(Type::non_nil) {
            let part = if ok { value_ty } else { error_ty };
            self.result_calls.insert((sc.file, callee.span), ok);
            self.expect(sc, value, part, VALUE, Why::Plain);
            want.clone()
        } else {
            // Already reported, or open, or beside a `fail(…)`.
            self.expr(sc, value, None, VALUE);
            Type::Unknown
        }
    }

    /// The one value of `call`, `Ok(…)` or `Err(…)` as `word` writes it, which carries a
    /// `what`: a value or an error. A name given to it is reported, and the value kept;
    /// values that are not one are reported, and give none.
    fn result_member_value(
        &mut self,
        sc: &Scope<'a>,
        call: &Expr,
        word: &str,
        what: &str,
        args: &'a [Arg],
    ) -> Option<&'a Expr> {
        if let Some(named) = args.iter().find_map(|arg| arg.name.as_ref()) {
            let written: Vec<String> = args
                .iter()
                .map(|arg| snippet(self.text(sc.file, arg.value.span)))
                .collect();
            self.push(
                sc.file,
                Diagnostic::error(named.span, parser::NAMELESS_VALUES)
                    .hint(format!("drop the names: {word}({})", written.join(", "))),
            );
        }
        let [arg] = args else {
            self.push(
                sc.file,
                Diagnostic::error(
                    call.span,
                    format!("{word} takes 1 value, found {}", args.len()),
                )
                .hint(format!("write {word}({what})")),
            );
            return None;
        };
        Some(&arg.value)
    }

    /// Declares local `name` of `ty`, declared as `declared` says.
    fn declare(sc: &mut Scope<'a>, name: &'a Ident, ty: Type, declared: Declared<'a>) {
        if name.name == "_" {
            return;
        }
        let local = Local {
            name: &name.name,
            ty,
            branch: sc.branch,
            span: name.span,
            declared,
        };
        sc.frames.bind(local);
    }

    /// §7.9: an expression statement is a call. A `result` it never uses is an error, and
    /// any other value it never uses is a warning (§18.3).
    fn expr_stmt(&mut self, sc: &mut Scope<'a>, value: &'a Expr) {
        let mut inner = strip_parens(value);
        // An `ask` of a call is that call, which the warning names with its `ask`.
        let mut ask = "";
        if let ExprKind::Ask(operand) = &inner.kind {
            let call = strip_parens(operand);
            if matches!(call.kind, ExprKind::Call { .. }) {
                self.asked.insert((sc.file, call.span));
                inner = call;
                ask = "ask ";
            }
        }
        let (rets, who, form) = match &inner.kind {
            ExprKind::Call { callee, args } => {
                let rets = self.call(sc, inner, callee, args, VALUE, None);
                let shown = self.text(sc.file, callee.span);
                let form = format!("{ask}{shown}(…)");
                // An agent's reply is what its call gives, so the call names it.
                // A callee with its reply type, `critic[T]`, is an agent's by its base.
                let agent = match &callee.kind {
                    ExprKind::Index { base, .. }
                        if self.call_replies.contains_key(&(sc.file, callee.span)) =>
                    {
                        base.span
                    }
                    _ => callee.span,
                };
                let who = if self.agent_calls.contains(&(sc.file, agent)) {
                    form.clone()
                } else {
                    shown.to_owned()
                };
                (rets, who, form)
            }
            // Already reported.
            ExprKind::Error => return,
            // An `ask` of no call is reported by the `ask`.
            ExprKind::Ask(_) => {
                self.expr(sc, value, None, VALUE);
                return;
            }
            _ => {
                self.expr(sc, value, None, VALUE);
                self.push(
                    sc.file,
                    Diagnostic::error(value.span, "an expression statement must be a call")
                        .hint("assign it to a local with :=, or remove it"),
                );
                return;
            }
        };
        let unread_result = matches!(rets.as_slice(), [Type::Result(..)]);
        let (message, hint) = match rets.as_slice() {
            // `fail(…)` on its own line, a call of no value, one whose type an error
            // already stands for, and a withable, which the scope error already reports.
            [] | [Type::Never | Type::Unknown | Type::Scope] => return,
            [ty] => (
                format!("{UNUSED_HEAD}{ty} that {who} returns{UNUSED_TAIL}"),
                unused_hint(ty, &form),
            ),
            rets if rets.contains(&Type::Unknown) => return,
            rets => {
                let names = names_for(rets.len());
                (
                    format!(
                        "the {} values that {who} returns are never used",
                        rets.len()
                    ),
                    format!("use them: {names} := {form}, or drop them with _ = {form}"),
                )
            }
        };
        let diagnostic = if unread_result {
            Diagnostic::error(value.span, message)
        } else {
            Diagnostic::warning(Lint::UnusedValue, value.span, message)
        };
        self.push(sc.file, diagnostic.hint(hint));
    }

    fn assign(&mut self, sc: &mut Scope<'a>, target: &'a Expr, op: ast::AssignOp, value: &'a Expr) {
        let value_text = self.text(sc.file, value.span);
        let (ty, declared) = self.assigned_place(sc, target, |shown| match op {
            ast::AssignOp::Set => format!("write {shown} = {}", snippet(value_text)),
            ast::AssignOp::Compound { op, .. } => {
                format!("write {}", written_out(&shown, op, value, value_text))
            }
        });
        let ast::AssignOp::Compound { op: binary, span } = op else {
            self.expect_assigned(sc, value, &ty, declared);
            if let ExprKind::Name(name) = &target.kind {
                // `x = v` may put `nil` back: `x` is its declared `T?` from here on.
                sc.kill(name);
            }
            return;
        };
        // §4.4: a name changes by `=` alone. A list's hint is `list.push` for one item
        // written in place and `list.concat` for the rest.
        let place = snippet(self.text(sc.file, target.span));
        let value_ty = self.expr(sc, value, None, VALUE);
        let hint = match (&ty, binary, &value.unparen().kind) {
            (Type::List(_), BinaryOp::Add, ExprKind::List(items)) if items.len() == 1 => {
                let item = snippet(self.text(sc.file, items[0].span));
                format!("write list.push(mut {place}, {item})")
            }
            (Type::List(_), BinaryOp::Add, _) => {
                format!(
                    "write {place} = list.concat({place}, {})",
                    snippet(value_text)
                )
            }
            // §3.2: a string is built with `#{…}`, never with `+`.
            (Type::String, BinaryOp::Add, _) => {
                match self.join_hint(sc.file, &[(target, ty.clone()), (value, value_ty)]) {
                    Some(joined) => format!("write {place} = {joined}"),
                    None => PLAIN_JOIN_HINT.to_owned(),
                }
            }
            _ => format!("write {}", written_out(&place, binary, value, value_text)),
        };
        self.push(
            sc.file,
            Diagnostic::error(span, format!("there is no {op}")).hint(hint),
        );
    }

    /// `value` assigned to a place of type `ty`, the local `declared` names when it is
    /// a bare local or parameter.
    fn expect_assigned(
        &mut self,
        sc: &mut Scope<'a>,
        value: &'a Expr,
        ty: &Type,
        declared: Option<(&'a str, Span)>,
    ) {
        self.expect(sc, value, ty, VALUE, assigned_why(sc.file, declared));
    }

    /// The type of the place assignment target `target` names, and the local it is when
    /// it is a bare local or parameter, which is noted where it is declared, with its
    /// type. A `parallel` branch assigning an outer local is reported, and so is each map
    /// key it writes with a dot, with `hint` of the target written with brackets.
    fn assigned_place(
        &mut self,
        sc: &mut Scope<'a>,
        target: &'a Expr,
        hint: impl FnOnce(String) -> String,
    ) -> (Type, Option<(&'a str, Span)>) {
        let declared = match &target.kind {
            ExprKind::Name(name) => sc.local(name).map(|local| (local.name, local.span)),
            _ => None,
        };
        let mut dots = Vec::new();
        let (ty, root) = self.place(sc, target, &mut dots);
        if let Some((name, span)) = root {
            self.outer_assign(sc, target, name, span);
        }
        if !dots.is_empty() {
            let shown = bracketed(self.text(sc.file, target.span), target.span.start, &dots);
            self.push(sc.file, key_dot(target.span, hint(shown)));
        }
        (ty, declared)
    }

    /// Reports `target`, rooted at `name` declared at `span` outside the `parallel`
    /// branch the assignment is in.
    fn outer_assign(&mut self, sc: &Scope<'a>, target: &Expr, name: &str, span: Span) {
        let note = format!("{name} is declared here {}", self.at(sc.file, span));
        self.push(
            sc.file,
            Diagnostic::error(
                target.span,
                format!("a parallel branch cannot assign {name}, declared outside it"),
            )
            .note(note)
            .hint("declare a local in the branch with :=, or assign after the parallel"),
        );
    }

    /// One target of `a, b = value`, assigned the value of type `ty`.
    fn assign_value(&mut self, sc: &mut Scope<'a>, target: &'a Expr, value: &'a Expr, ty: &Type) {
        let (expected, declared) =
            self.assigned_place(sc, target, |shown| format!("write {shown}"));
        if let ExprKind::Name(name) = &target.kind {
            sc.kill(name);
        }
        if !ty.fits(&expected) {
            self.mismatch(sc, value, &expected, ty, &assigned_why(sc.file, declared));
        }
    }

    /// The types of the values `value` gives where several may stand: on the right of
    /// a destructuring, `_ =` or `return`. Only a call and a `parallel { }` give several.
    fn values(&mut self, sc: &mut Scope<'a>, value: &'a Expr) -> Vec<Type> {
        let inner = strip_parens(value);
        if let ExprKind::Parallel(parallel) = &inner.kind {
            return self.parallel_value(sc, parallel.max.as_ref(), &parallel.body, None);
        }
        let ExprKind::Call { callee, args } = &inner.kind else {
            return vec![self.expr(sc, value, None, VALUE)];
        };
        if self.member_callee(sc, callee, None).is_some() {
            return vec![self.expr(sc, value, None, VALUE)];
        }
        let rets = self.call(sc, inner, callee, args, VALUE, None);
        if rets.is_empty() {
            self.returns_nothing(sc, inner, callee);
            return vec![Type::Unknown];
        }
        rets
    }

    /// The types of the values a destructuring into `names`, one value each, takes from
    /// `value`; all unknown when it gives another number, which is reported. `assigns` is
    /// whether it assigns names already declared rather than declaring them.
    fn destructured(
        &mut self,
        sc: &mut Scope<'a>,
        names: &[&str],
        assigns: bool,
        value: &'a Expr,
    ) -> Vec<Type> {
        let n = names.len();
        let types = self.values(sc, value);
        if types.len() == n {
            return types;
        }
        let inner = strip_parens(value);
        if matches!(inner.kind, ExprKind::Parallel(_)) {
            self.parallel_count(sc, inner, types.len(), n);
        } else if types == [Type::Never] {
            self.never_bound(sc, value);
        } else if let ([result @ Type::Result(..)], [ok, err, ..]) = (types.as_slice(), names) {
            // A result is one value, which a `match` reads (§5.4). An assignment's targets
            // are declared already, so its arms bind fresh names and assign them.
            fn arm<'s>(target: &'s str, fresh: &'s str, assigns: bool) -> (&'s str, String) {
                if assigns && target != "_" {
                    (fresh, format!("{target} = {fresh}"))
                } else {
                    (target, "…".to_owned())
                }
            }
            let ((ok, ok_body), (err, err_body)) = (arm(ok, "v", assigns), arm(err, "e", assigns));
            let shown = snippet(self.text(sc.file, value.span));
            // A result that gives nothing is matched `Ok()`, which binds no name.
            let ok_arm = match result {
                Type::Result(value, _) if **value == Type::Nil => {
                    format!("{}() => …", parser::OK_MEMBER)
                }
                // A `result[_, E]`'s value is never read, so no name takes it.
                Type::Result(value, _) if **value == Type::Discard => "Ok(_) => …".to_owned(),
                _ => format!("Ok({ok}) => {ok_body}"),
            };
            let arms = format!("{ok_arm}; Err({err}) => {err_body}");
            // A `$` command is the whole right side of its line, so it is named to be matched.
            let hint = if matches!(value.kind, ExprKind::Shell(_)) {
                format!("give it one name and match that: r := {shown}, then match r {{ {arms} }}")
            } else {
                format!("match it: match {shown} {{ {arms} }}")
            };
            self.push(
                sc.file,
                Diagnostic::error(
                    value.span,
                    format!("{shown} gives one {result}, not {n} values"),
                )
                .hint(hint),
            );
        } else if types != [Type::Unknown] {
            let shown = snippet(self.text(sc.file, value.span));
            let k = types.len();
            self.push(
                sc.file,
                Diagnostic::error(
                    value.span,
                    format!(
                        "{n} names, but {shown} gives {k} value{}",
                        if k == 1 { "" } else { "s" }
                    ),
                )
                .hint("give one name per value; _ drops one"),
            );
        }
        vec![Type::Unknown; n]
    }

    /// An assignment target's type, and its root local when a `parallel` branch may
    /// not assign it. A bare local is its declared type, which `nil` fits when it is a
    /// `T?`; one written through (`x.f = v`) is read, so it must be narrowed. Each map
    /// key it writes or reads with a dot goes to `dots`, as [`Scope::key_dots`] does.
    fn place(
        &mut self,
        sc: &mut Scope<'a>,
        target: &'a Expr,
        dots: &mut Vec<(Span, String)>,
    ) -> (Type, Option<(&'a str, Span)>) {
        match &target.kind {
            ExprKind::Name(name) => match sc.local(name) {
                Some(local) => {
                    let outer =
                        local.branch < sc.branch && !matches!(local.declared, Declared::Loop);
                    (local.ty.clone(), outer.then_some((local.name, local.span)))
                }
                // `_`, or not a local: the resolver's.
                None => (Type::Unknown, None),
            },
            ExprKind::Field { base, member } => {
                let (ty, root) = self.place_base(sc, base, dots);
                if let Type::Optional(_) = ty {
                    let local = match &base.kind {
                        ExprKind::Name(name) if sc.local(name).is_some() => Some(name.as_str()),
                        _ => None,
                    };
                    // An assignment target has no fallback to write.
                    self.nil_member(sc, base.span, local, &ty, member, false);
                    return (Type::Unknown, root);
                }
                if let (Type::Map(..), Member::Name(name)) = (&ty, member) {
                    let key = written_key(&ty, &name.name);
                    dots.push((Span::new(base.span.end, name.span.end), key));
                }
                // What a plugin struct's secret field is set to is masked from then on.
                if let (Some(of), Member::Name(name)) = (self.plugin_struct(&ty), member) {
                    if of.field(&name.name).is_some_and(|field| field.secret) {
                        self.secret_places.insert((sc.file, target.span));
                    }
                }
                if matches!(
                    ty,
                    Type::Map(..) | Type::Struct { .. } | Type::PluginStruct { .. } | Type::Unknown
                ) {
                    return (self.member(sc, &ty, member).0, root);
                }
                // A handle's and a built-in value's fields are read, never written.
                self.push(
                    sc.file,
                    Diagnostic::error(target.span, format!("fields of {ty} are read-only"))
                        .hint("copy the field into a local with mut name := …"),
                );
                (Type::Unknown, root)
            }
            ExprKind::Index { base, index } => {
                let (ty, root) = self.place_base(sc, base, dots);
                (self.index_value(sc, &ty, base, index), root)
            }
            _ => (Type::Unknown, None),
        }
    }

    /// [`Checker::place`] of `base`, a target's base, which a write reads: a bare local
    /// as it reads here.
    fn place_base(
        &mut self,
        sc: &mut Scope<'a>,
        base: &'a Expr,
        dots: &mut Vec<(Span, String)>,
    ) -> (Type, Option<(&'a str, Span)>) {
        let (ty, root) = self.place(sc, base, dots);
        match &base.kind {
            ExprKind::Name(name) => (sc.local_read(name).unwrap_or(ty), root),
            _ => (ty, root),
        }
    }

    /// Ends the narrowing of every local `body` assigns: the loop's next pass reads what
    /// this one assigned (§5.7).
    fn loop_kills(sc: &mut Scope<'a>, body: &Block) {
        let names: Vec<&'a str> = sc.narrowed.iter().map(|n| n.name).collect();
        for name in names {
            if assignment(&body.stmts, name).is_some() {
                sc.kill(name);
            }
        }
    }

    fn for_stmt(&mut self, sc: &mut Scope<'a>, stmt: &'a ForStmt) {
        Self::loop_kills(sc, &stmt.body);
        let (types, iterated) = self.for_types(sc, &stmt.head);
        // Before the loop's own frame, so the list's lookup finds the outer `:=`.
        self.push_loop(sc, stmt, iterated.as_ref());
        sc.frames.push(bind_locals(&stmt.head, types, sc.branch));
        *sc.loops.last_mut().expect("a loop count per branch") += 1;
        self.block(sc, &stmt.body);
        *sc.loops.last_mut().expect("a loop count per branch") -= 1;
        sc.frames.pop();
    }

    /// A `parallel`'s `(max=N)`: an int of 1 or more.
    fn parallel_max(&mut self, sc: &mut Scope<'a>, max: Option<&'a Expr>) {
        if let Some(max) = max {
            self.expect(sc, max, &Type::Int, VALUE, Why::Plain);
            if let Some(n) = self.load_int(sc, max).filter(|n| *n < 1) {
                self.push(
                    sc.file,
                    Diagnostic::error(max.span, format!("max must be at least 1, not {n}"))
                        .hint("give max 1 or more, or drop it to start every branch at once"),
                );
            }
        }
    }

    fn parallel(&mut self, sc: &mut Scope<'a>, max: Option<&'a Expr>, body: &'a ParallelBody) {
        self.parallel_max(sc, max);
        match body {
            ParallelBody::Block(block) => {
                sc.frames.push(Vec::new());
                for (i, stmt) in block.stmts.iter().enumerate() {
                    self.branch(sc, |this, sc| this.stmt(sc, stmt));
                    sc.declared_before(stmt, &block.stmts[i + 1..]);
                }
                sc.frames.pop();
            }
            ParallelBody::For(stmt) => {
                // The `for` is the branch: its body cannot break it.
                Self::loop_kills(sc, &stmt.body);
                let (types, _) = self.for_types(sc, &stmt.head);
                self.branch(sc, |this, sc| {
                    sc.frames.push(bind_locals(&stmt.head, types, sc.branch));
                    this.block(sc, &stmt.body);
                    sc.frames.pop();
                });
            }
        }
    }

    /// Runs `f` one `parallel` branch deeper, with no `for` of its own yet.
    fn branch(&mut self, sc: &mut Scope<'a>, f: impl FnOnce(&mut Self, &mut Scope<'a>)) {
        sc.branch += 1;
        let outer = sc.barrier.replace(Barrier::Parallel);
        sc.loops.push(0);
        f(self, sc);
        sc.loops.pop();
        sc.barrier = outer;
        sc.branch -= 1;
    }

    /// Runs `f` inside a `jailed` block, which `return`, `break` and `continue` may not
    /// leave, with no `for` of its own yet.
    pub(super) fn jailed_block<R>(
        &mut self,
        sc: &mut Scope<'a>,
        f: impl FnOnce(&mut Self, &mut Scope<'a>) -> R,
    ) -> R {
        let outer = sc.barrier.replace(Barrier::Jailed);
        let was_jailed = std::mem::replace(&mut sc.jailed, true);
        sc.loops.push(0);
        let out = f(self, sc);
        sc.loops.pop();
        sc.jailed = was_jailed;
        sc.barrier = outer;
        out
    }

    /// `return values` at `span` (§7.6): one value per return type of the proc.
    fn ret(&mut self, sc: &mut Scope<'a>, span: Span, values: &'a [Expr]) {
        let walk = |this: &mut Self, sc: &mut Scope<'a>| {
            for value in values {
                this.values(sc, value);
            }
        };
        // From the first value to the last.
        let spanned = || Span::new(values[0].span.start, values[values.len() - 1].span.end);
        if let Some(barrier) = sc.barrier {
            walk(self, sc);
            let diag = match barrier {
                Barrier::Parallel => {
                    Diagnostic::error(span, "return cannot leave a parallel branch")
                        .hint("return after the parallel")
                }
                Barrier::Jailed => Diagnostic::error(span, "return cannot leave a jailed block")
                    .hint(
                        "give the value as the block's last line, as in x := jailed <jail> { … }",
                    ),
            };
            self.push(sc.file, diag);
            return;
        }
        // What returns: a proc, or a struct constant's proc field (§5.3), with its return
        // types and where each is written.
        let (what, name, rets, ats) = match sc.code.clone() {
            Code::Proc { decl, rets } => {
                let written = match &decl.value {
                    DeclValue::Proc(proc) => proc.rets.as_slice(),
                    _ => &[],
                };
                let ats: Vec<Span> = (0..rets.len())
                    .map(|i| written.get(i).map_or(decl.name.span, |ret| ret.span))
                    .collect();
                let name = decl.name.name.as_str();
                (format!("proc \"{name}\""), name, rets, ats)
            }
            Code::Called {
                instance,
                slot,
                rets,
            } => {
                let Some(setting) = body_setting(instance, slot) else {
                    return walk(self, sc);
                };
                let name = setting.key.name.as_str();
                let ats = vec![setting.key.span; rets.len()];
                (format!("slot \"{name}\""), name, rets, ats)
            }
            // A proc written inline whose return type the type it fits leaves open: what it
            // returns is its body's last expression, so a `return` with a value has no type
            // to be checked against.
            Code::Inline { open: true, .. } if !values.is_empty() => {
                walk(self, sc);
                self.push(
                    sc.file,
                    Diagnostic::error(spanned(), "cannot tell the type this proc returns")
                        .hint("write it after ->, as in proc(n: str) -> int { … }"),
                );
                return;
            }
            Code::Inline { rets, ats, .. } => ("this proc".to_owned(), "this proc", rets, ats),
            Code::Slot { .. } if !values.is_empty() => {
                walk(self, sc);
                self.push(
                    sc.file,
                    Diagnostic::error(spanned(), "a slot returns no value").hint(
                        "a slot returns nothing: write `return` alone, keep the value in a local, or `fail(reason)`",
                    ),
                );
                return;
            }
            Code::Test if !values.is_empty() => {
                walk(self, sc);
                self.push(
                    sc.file,
                    Diagnostic::error(spanned(), "a test returns no value").hint(
                        "a test passes when its body ends: write `return` alone, or `fail(reason)` to fail it",
                    ),
                );
                return;
            }
            Code::None | Code::Test | Code::Slot { .. } => return,
        };
        if rets == [Type::Never] {
            walk(self, sc);
            self.push(
                sc.file,
                Diagnostic::error(span, format!("{what} returns !, so it never returns")).hint(
                    "end this path with fail(…) or a call to a proc that returns !, not return",
                ),
            );
            return;
        }
        let called = matches!(sc.code, Code::Called { .. });
        match rets {
            rets if values.len() == rets.len() && !rets.is_empty() => {
                for ((value, ty), at) in values.iter().zip(&rets).zip(ats) {
                    let why = Why::Return { proc: name, ty, at };
                    self.expect(sc, value, ty, VALUE, why);
                }
            }
            // An unknown return type is the resolver's.
            rets if values.is_empty() && rets.contains(&Type::Unknown) => {}
            rets if values.is_empty() && !rets.is_empty() => {
                let (message, hint) = match rets.as_slice() {
                    [ty] => (
                        format!("return needs a value of type {ty}"),
                        format!("return {}: return …", a(ty)),
                    ),
                    _ => (
                        format!("return needs {} values: {}", rets.len(), show_types(&rets)),
                        "return them comma-separated: return …, …".to_owned(),
                    ),
                };
                self.push(sc.file, Diagnostic::error(span, message).hint(hint));
            }
            rets if rets.is_empty() && !values.is_empty() => {
                walk(self, sc);
                let hint = match (called, values.len()) {
                    (true, _) => "declare it in the field's proc type, as in name: proc() -> T",
                    (false, 1) => "declare one with -> T after the parameters",
                    (false, _) => "declare them with -> A, B after the parameters",
                };
                self.push(
                    sc.file,
                    Diagnostic::error(
                        spanned(),
                        format!("{what} declares no return type, so return takes no value"),
                    )
                    .hint(hint),
                );
            }
            rets if !values.is_empty() => {
                // A multi-value call's values are not spread: `return g()` is one value.
                walk(self, sc);
                let k = values.len();
                self.push(
                    sc.file,
                    Diagnostic::error(
                        spanned(),
                        format!(
                            "return gives {k} value{}, but {what} returns {}",
                            if k == 1 { "" } else { "s" },
                            rets.len()
                        ),
                    )
                    .hint(format!(
                        "give one value per return type, comma-separated: {}",
                        show_types(&rets)
                    )),
                );
            }
            _ => {}
        }
    }

    /// §5.5: `if`, `&&`, `||` and `!` take a `bool`.
    fn condition(&mut self, sc: &mut Scope<'a>, cond: &'a Expr) {
        let ty = self.expr(sc, cond, None, VALUE);
        if ty.fits(&Type::Bool) {
            return;
        }
        let shown = self.text(sc.file, cond.span);
        let hint = match &ty {
            Type::Outcome => format!("test whether it failed: {shown}.error != nil"),
            Type::String => format!("compare it: {shown} != \"\""),
            Type::Int => format!("compare it: {shown} > 0"),
            Type::Float => format!("compare it: {shown} > 0.0"),
            Type::Duration => format!("compare it: {shown} > 0s"),
            Type::List(_) | Type::Map(..) => format!("test its length: len({shown}) > 0"),
            Type::Result(value, _) if **value == Type::Nil => {
                format!("match it: match {shown} {{ Ok() => …; Err(e) => … }}")
            }
            // A `result[_, E]`'s value is never read, so `ok(…)` has nothing to give.
            Type::Result(value, _) if **value == Type::Discard => {
                format!("match it: match {shown} {{ Ok(_) => …; Err(e) => … }}")
            }
            Type::Result(..) => {
                format!("read it with match, or drop the error where it shows: ok({shown}) ?? …")
            }
            Type::Optional(inner) if **inner == Type::Bool => {
                format!("{shown} may be nil: give a fallback, {shown} ?? false")
            }
            Type::Optional(_) => format!("compare it with nil: {shown} != nil"),
            _ => "write a comparison, such as a == b".to_owned(),
        };
        self.push(
            sc.file,
            Diagnostic::error(cond.span, format!("a condition is a bool, found {ty}")).hint(hint),
        );
    }

    /// `expr`'s type, given the type the context expects, if any: an empty literal and a
    /// member's name take it. A mismatch with it is the caller's to report, through
    /// [`Checker::expect`].
    fn expr(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        expected: Option<&Type>,
        pos: Pos,
    ) -> Type {
        // A field, index or parenthesized node may be part of the path being typed; any
        // other node starts its own paths (§6.5).
        if let ExprKind::Field { .. } | ExprKind::Index { .. } | ExprKind::Paren(_) = expr.kind {
            return self.expr_kind(sc, expr, expected, pos);
        }
        self.unpathed(sc, |this, sc| this.expr_kind(sc, expr, expected, pos))
    }

    /// Reports the `nil` at `span`, which has no type to take from where it stands.
    pub(super) fn nil_has_no_type(&mut self, sc: &Scope<'a>, span: Span) {
        self.push(
            sc.file,
            Diagnostic::error(span, "nil has no type here").hint(
                "nil is a value only where a T? is expected: an argument, a return, a field or an = to a T? place",
            ),
        );
    }

    /// [`Checker::expr`] by `expr`'s kind.
    fn expr_kind(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        expected: Option<&Type>,
        pos: Pos,
    ) -> Type {
        match &expr.kind {
            ExprKind::Int(_) => Type::Int,
            ExprKind::Float(_) => Type::Float,
            ExprKind::Duration { .. } => Type::Duration,
            ExprKind::Bool(_) => Type::Bool,
            ExprKind::Nil => match expected {
                // A `T?`.
                Some(ty @ (Type::Optional(_) | Type::Unknown)) => ty.clone(),
                // Beside a `fail(…)`, which gives no type.
                Some(Type::Never) => Type::Unknown,
                Some(ty) => {
                    self.nil_mismatch(sc, expr, ty, Why::Plain);
                    Type::Unknown
                }
                None => {
                    self.nil_has_no_type(sc, expr.span);
                    Type::Unknown
                }
            },
            ExprKind::Str(lit) => self.string(sc, lit),
            ExprKind::Shell(line) => {
                self.shell_line(sc, line);
                Type::process()
            }
            ExprKind::SelfRef => match (sc.site, sc.code.around()) {
                (Site::Code, Code::Slot { .. }) => Type::Service,
                // Outside a service's slots, which the resolver or the evaluator reports.
                _ => Type::Unknown,
            },
            // A proc that takes type parameters takes its types from the proc type expected of
            // it (§8.7).
            ExprKind::Name(_) | ExprKind::Field { .. } if self.generic_proc(sc, expr).is_some() => {
                let decl = self
                    .generic_proc(sc, expr)
                    .expect("matched as a generic proc");
                self.generic_value(sc, decl, expr, expected)
            }
            // Where an enum is expected, a word that is its member is that member before any
            // local, constant or type of that spelling (§5.2); where a `T?` is expected, a
            // member takes its type from the `T`.
            ExprKind::Name(name) => match self.member_word(sc, expr, name, expected) {
                Some(ty) => ty,
                None => self.name(sc, name, expr.span, pos),
            },
            ExprKind::List(items) => {
                let values = items.iter().collect();
                self.collection(sc, expr.span, values, expected.map(Type::non_nil), true)
            }
            ExprKind::Map(entries) if self.fake_literals.contains_key(&(sc.file, expr.span)) => {
                match self.fake_literals[&(sc.file, expr.span)].clone() {
                    Type::Error(ErrorOf::Process) => self.fake_error(sc, entries),
                    ty => self.fake_http_literal(sc, expr.span, entries, ty),
                }
            }
            ExprKind::Map(entries) => {
                let expected = expected.map(Type::non_nil);
                if let Some(Type::Map(key, _)) = expected {
                    self.literal_keys(sc.file, entries, key);
                }
                let values = entries.iter().map(|e| &e.value).collect();
                self.collection(sc, expr.span, values, expected, false)
            }
            ExprKind::StructLit {
                name,
                types,
                fields,
            } => self.struct_lit(sc, expr, name, types, fields, expected),
            ExprKind::Paren(inner) => self.expr(
                sc,
                inner,
                expected,
                Pos {
                    bare_word: None,
                    ..pos
                },
            ),
            // The call under it is marked before it is checked, so it knows it is asked.
            // Parentheses around the call are seen through: `ask (critic(p))` asks it.
            ExprKind::Ask(operand)
                if matches!(strip_parens(operand).kind, ExprKind::Call { .. }) =>
            {
                let call = strip_parens(operand);
                // A result or a member built is no call to an agent, and never reaches
                // `call`, so it is reported here.
                if let ExprKind::Call { callee, .. } = &call.kind {
                    if Self::result_callee(callee, expected).is_some()
                        || self
                            .member_callee(sc, callee, expected.map(Type::non_nil))
                            .is_some()
                    {
                        let shown = as_written(self.text(sc.file, call.span));
                        self.push(sc.file, ask_takes_a_call(call.span, shown));
                        return self.expr(sc, operand, expected, pos);
                    }
                }
                self.asked.insert((sc.file, call.span));
                self.expr(sc, operand, expected, pos)
            }
            ExprKind::Ask(operand) => {
                let shown = as_written(self.text(sc.file, operand.span));
                self.push(sc.file, ask_takes_a_call(operand.span, shown));
                self.expr(sc, operand, None, VALUE);
                Type::Unknown
            }
            ExprKind::Unary { op, operand } => match op {
                UnaryOp::Not => {
                    // `!(x in xs)`: one error over the whole negation, whose hint negates
                    // the call.
                    if let ExprKind::Binary {
                        op: BinaryOp::In,
                        lhs,
                        rhs,
                        ..
                    } = &strip_parens(operand).kind
                    {
                        if !is_comparison(lhs) {
                            self.membership(sc, expr, lhs, rhs, true);
                            return Type::Bool;
                        }
                    }
                    self.condition(sc, operand);
                    Type::Bool
                }
                UnaryOp::Neg => {
                    let ty = self.expr(sc, operand, None, VALUE);
                    if matches!(
                        ty,
                        Type::Int | Type::Float | Type::Duration | Type::Never | Type::Unknown
                    ) {
                        return ty;
                    }
                    let hint = match ty {
                        Type::Optional(_) => self.nil_use_hint(sc, operand),
                        _ => "- negates an int, float or duration".to_owned(),
                    };
                    self.push(
                        sc.file,
                        Diagnostic::error(expr.span, format!("cannot apply - to {ty}")).hint(hint),
                    );
                    Type::Unknown
                }
            },
            ExprKind::Binary { op, lhs, rhs, .. } => self.binary(sc, expr, *op, lhs, rhs, expected),
            ExprKind::Field { .. } => self.path(sc, expr, |this, sc| this.chain(sc, expr)),
            ExprKind::Index { base, index } => {
                self.path(sc, expr, |this, sc| this.index(sc, expr, base, index))
            }
            ExprKind::Call { callee, args }
                if self
                    .member_callee(sc, callee, expected.map(Type::non_nil))
                    .is_some() =>
            {
                let built = self
                    .member_callee(sc, callee, expected.map(Type::non_nil))
                    .expect("matched as a member build");
                self.member_build(sc, expr, callee, built, args)
            }
            ExprKind::Call { callee, args }
                if matches!(sc.site, Site::Code | Site::Setting)
                    && Self::result_callee(callee, expected).is_some() =>
            {
                let ok = Self::result_callee(callee, expected).unwrap_or_default();
                self.result_call(sc, expr, callee, ok, args, expected)
            }
            ExprKind::Call { callee, args } => {
                let rets = self.call(sc, expr, callee, args, pos, expected);
                if rets.is_empty() {
                    self.returns_nothing(sc, expr, callee);
                    return Type::Unknown;
                }
                self.one_value(sc, expr, callee, &rets)
            }
            ExprKind::If(_)
            | ExprKind::Match(_)
            | ExprKind::With(_)
            | ExprKind::Jailed(_)
            | ExprKind::Parallel(_) => self.code_value(sc, expr, None),
            ExprKind::Proc(proc) => self.inline_proc(sc, expr, proc, expected),
            ExprKind::Type(_) | ExprKind::Types(_) => {
                let hint = match &expr.kind {
                    ExprKind::Type(ty) if matches!(ty.kind, ast::TypeKind::Optional(_)) => {
                        "?? gives a fallback for nil; `T?` is an optional type, which only \
                         json.decode's brackets take"
                    }
                    _ => "only json.decode takes a type, in brackets: json.decode[list[Row]](text)",
                };
                self.push(
                    sc.file,
                    Diagnostic::error(expr.span, "a type is not a value").hint(hint),
                );
                Type::Unknown
            }
            ExprKind::Error => Type::Unknown,
        }
    }

    /// The one value call `expr` to `callee` gives, of the values `rets` it returns:
    /// several are reported where one is expected.
    fn one_value(&mut self, sc: &Scope<'a>, expr: &Expr, callee: &Expr, rets: &[Type]) -> Type {
        if let [ty] = rets {
            return ty.clone();
        }
        let shown = self.text(sc.file, callee.span);
        let n = rets.len();
        self.push(
            sc.file,
            Diagnostic::error(
                expr.span,
                format!("{shown} returns {n} values, where one value is expected"),
            )
            .hint(format!(
                "destructure them first, one name per value: {} := {shown}(…)",
                names_for(n)
            )),
        );
        Type::Unknown
    }

    /// Reports call `expr` to `callee`, which returns nothing, where a value is
    /// expected.
    fn returns_nothing(&mut self, sc: &Scope<'a>, expr: &Expr, callee: &Expr) {
        let shown = self.text(sc.file, callee.span);
        self.push(
            sc.file,
            Diagnostic::error(
                expr.span,
                format!("{shown} returns nothing, so it is a statement only"),
            )
            .hint("call it on a line of its own"),
        );
    }

    /// Reports `value`, which is `!` (§7.10), bound by `:=`, a destructuring or `_ =`: it
    /// never gives a value to bind. A call is named by its callee as written.
    fn never_bound(&mut self, sc: &Scope<'a>, value: &Expr) {
        let inner = strip_parens(value);
        let diag = match &inner.kind {
            ExprKind::Call { callee, .. } => Diagnostic::error(
                inner.span,
                format!(
                    "{} never returns, so it has no value to bind",
                    self.text(sc.file, callee.span)
                ),
            )
            .hint(format!(
                "call it on a line of its own: {}",
                snippet(self.text(sc.file, inner.span))
            )),
            _ => Diagnostic::error(
                inner.span,
                "this never gives a value, so there is none to bind",
            )
            .hint("end the path on a line of its own, as in fail(…)"),
        };
        self.push(sc.file, diag);
    }

    /// §7.5: `word`, a `break` or `continue` at `span`, which `does` what its hint says, is
    /// an error outside a `for` of the proc, slot or branch it is in.
    fn loop_exit(&mut self, sc: &Scope<'a>, span: Span, word: &str, does: &str) {
        if sc.loops.last().is_some_and(|&n| n > 0) {
            return;
        }
        // A `parallel for`'s `for` is the branch, not a loop its body leaves.
        let diag = match sc.barrier {
            Some(Barrier::Parallel) => {
                Diagnostic::error(span, format!("{word} cannot leave a parallel branch"))
                    .hint("a branch ends at the end of its block; skip the rest with if")
            }
            Some(Barrier::Jailed) => {
                Diagnostic::error(span, format!("{word} cannot leave a jailed block"))
                    .hint("the block ends at its last line; skip the rest with if")
            }
            None => Diagnostic::error(span, format!("{word} outside a for"))
                .hint(format!("remove it: {word} {does}")),
        };
        self.push(sc.file, diag);
    }

    /// §7.6: whether every path through `block`, in `file`, ends in a `return` or a
    /// statement that is a call typed `!`.
    fn terminates(&self, file: FileId, block: &Block) -> bool {
        self.block_ends(file, block, false).is_some()
    }

    /// What `stmt`, in `file`, ends every path with, if it does: a `return` or a statement
    /// that is a call typed `!`, and a `break` or `continue` when `breaks`. Asked once `stmt`
    /// is walked, so the calls in it typed `!` are noted.
    fn ends(&self, file: FileId, stmt: &Stmt, breaks: bool) -> Option<End> {
        let kind = match &stmt.kind {
            StmtKind::Return(_) => EndKind::Return,
            StmtKind::Break if breaks => EndKind::Break,
            StmtKind::Continue if breaks => EndKind::Continue,
            // Take a `fail(…)` as the prelude's only when it is typed `!`: a local named `fail`
            // is refused, but it may still be bound, and hold another proc, while the rest of
            // the file is checked.
            StmtKind::Expr(value)
                if value.fail_call().is_some()
                    && self.never_calls.contains(&(file, strip_parens(value).span)) =>
            {
                EndKind::Fail
            }
            StmtKind::Expr(value) => {
                let call = strip_parens(value);
                match &call.kind {
                    ExprKind::Call { callee, .. }
                        if self.never_calls.contains(&(file, call.span)) =>
                    {
                        EndKind::Call(callee.span)
                    }
                    _ => return None,
                }
            }
            StmtKind::If(first) if self.if_ends(file, first, breaks) => EndKind::If,
            // A match that misses a case is reported, so its arms are every path; an arm the
            // parser could not read is reported too, and says nothing of them.
            StmtKind::Match(stmt)
                if stmt
                    .arms
                    .iter()
                    .any(|arm| arm.pattern.kind != PatternKind::Error)
                    && stmt.arms.iter().all(|arm| {
                        arm.pattern.kind == PatternKind::Error
                            || self.ends(file, &arm.body, breaks).is_some()
                    }) =>
            {
                EndKind::Match
            }
            StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } | StmtKind::Block(body) => {
                return self.block_ends(file, body, breaks)
            }
            _ => return None,
        };
        Some(End {
            kind,
            span: stmt.span,
        })
    }

    fn block_ends(&self, file: FileId, block: &Block, breaks: bool) -> Option<End> {
        block
            .stmts
            .iter()
            .find_map(|stmt| self.ends(file, stmt, breaks))
    }

    fn if_ends(&self, file: FileId, stmt: &IfStmt, breaks: bool) -> bool {
        self.block_ends(file, &stmt.then, breaks).is_some()
            && match &stmt.else_ {
                Some(Else::If(next)) => self.if_ends(file, next, breaks),
                Some(Else::Block(block)) => self.block_ends(file, block, breaks).is_some(),
                None => false,
            }
    }

    /// Reports `stmt`, the first in its block after `end` ended every path (§18.3).
    fn never_runs(&mut self, sc: &Scope<'a>, stmt: &Stmt, end: End) {
        let call = |callee: Span| format!("{}(…)", self.text(sc.file, callee));
        let after = match end.kind {
            EndKind::Return => "return".to_owned(),
            EndKind::Break => "break".to_owned(),
            EndKind::Continue => "continue".to_owned(),
            EndKind::Fail => "fail(…)".to_owned(),
            EndKind::Call(callee) => call(callee),
            EndKind::If => "if/else".to_owned(),
            EndKind::Match => "match".to_owned(),
        };
        let note = match end.kind {
            EndKind::Return if matches!(sc.code, Code::Proc { .. } | Code::Inline { .. }) => {
                "return ends the proc here".to_owned()
            }
            EndKind::Return if matches!(sc.code, Code::Test) => {
                "return ends the test here".to_owned()
            }
            EndKind::Return => "return ends the slot here".to_owned(),
            EndKind::Break => "break leaves the loop here".to_owned(),
            EndKind::Continue => "continue goes on with the next iteration here".to_owned(),
            EndKind::Fail => "fail(…) ends the run here".to_owned(),
            EndKind::Call(callee) => format!("{} ends the run here", call(callee)),
            EndKind::If => {
                "each branch of this if/else returns, breaks, continues or fails".to_owned()
            }
            EndKind::Match => {
                "each arm of this match returns, breaks, continues or fails".to_owned()
            }
        };
        let note = format!("{note} {}", self.at(sc.file, end.span));
        self.push(
            sc.file,
            Diagnostic::warning(
                Lint::NeverRuns,
                stmt.span,
                format!("{NEVER_RUNS_HEAD}{after}{NEVER_RUNS_TAIL}"),
            )
            .note(note),
        );
    }

    /// `expr` checked against `expected`, reporting a mismatch with the note `why`
    /// gives.
    fn expect(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        expected: &Type,
        pos: Pos,
        why: Why<'_>,
    ) -> Type {
        if is_nil(expr) && !matches!(expected, Type::Optional(_) | Type::Nil | Type::Unknown) {
            self.nil_mismatch(sc, expr, expected, why);
            return Type::Unknown;
        }
        if matches!(expected, Type::Handle { .. }) && is_literal(expr) {
            // A handle comes only from run data or a plugin; a struct literal naming the
            // handle type is refused here too.
            self.expr(sc, expr, None, pos);
            self.push(
                sc.file,
                Diagnostic::error(
                    expr.span,
                    format!("{} cannot be built from a literal", a(expected)),
                )
                .hint("a handle comes from a slot parameter or a plugin action"),
            );
            return Type::Unknown;
        }
        // Each block of an `if`, `match`, `with` or `parallel` value is checked against
        // `expected`, so a mismatch carries `why`'s note at the value that misses.
        if let ExprKind::If(_)
        | ExprKind::Match(_)
        | ExprKind::With(_)
        | ExprKind::Jailed(_)
        | ExprKind::Parallel(_) = expr.kind
        {
            return self.code_value(sc, expr, Some((expected, &why)));
        }
        let ty = self.expr(sc, expr, Some(expected), pos);
        if !ty.fits(expected) {
            self.mismatch(sc, expr, expected, &ty, &why);
        }
        ty
    }

    /// A struct literal, `name{ fields }` (§5.8), where `expected` is wanted: each field of
    /// the type set once, to a value of its type. A struct that takes type parameters reads
    /// them from `types`, the brackets after its name, then from `expected`, then from its
    /// fields' values (§5.8).
    fn struct_lit(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        name: &'a QName,
        types: &'a [ast::Type],
        fields: &'a [FieldInit],
        expected: Option<&Type>,
    ) -> Type {
        let mut ty = self.named_type(sc.file, name);
        if ty == Type::Scope {
            return self.scope_lit(sc, expr, name, fields, expected);
        }
        // A struct that takes type parameters is checked as declared, its own type
        // parameters standing for the types they take, until those are read.
        let mut reading = None;
        if let Some((read, declared)) = self.literal_reading(sc, name, types, &ty, expected) {
            ty = declared;
            reading = Some(read);
        }
        if let Type::PluginStruct { .. } = ty {
            return self.plugin_struct_lit(sc, name, fields, ty);
        }
        // Typed on demand too: a default that builds this struct is typed in a walk that
        // may reach it first.
        let struct_decl = self.struct_decl(&ty);
        if let Some((decl, _)) = struct_decl {
            self.type_struct_defaults(decl);
        }
        let Some(declared) = self.struct_fields(&ty) else {
            let hint = match ty {
                // Unknown, which the resolver reports.
                Type::Unknown => None,
                Type::Handle { .. } => {
                    Some("a handle comes from a slot parameter or a plugin action")
                }
                Type::Enum(_) => {
                    Some("an enum value is Name.Member, or Member where its type is known")
                }
                _ => Some("built-in values come from slot parameters and calls"),
            };
            if let Some(hint) = hint {
                // A literal written through an alias names the alias, with a note on what it
                // is (§5.12).
                let shown = self.literal_shown(sc.file, name, &ty);
                let diag = Diagnostic::error(
                    expr.span,
                    format!(
                        "{} cannot be built from a literal",
                        article(&shown.to_string())
                    ),
                );
                self.push(sc.file, shown.noted(diag).hint(hint));
            }
            for field in fields {
                self.expr(sc, &field.value, None, VALUE);
            }
            return Type::Unknown;
        };
        // Where each declared field is set, by its index.
        let mut set: Vec<Option<Span>> = vec![None; declared.len()];
        // The fields a misspelt one is nearest to, which it stands for.
        let mut misspelt: HashSet<&str> = HashSet::new();
        // A struct that takes type parameters reads them from the fields whose values give a
        // type first, and checks an empty `[ ]` or `{ }` and a `nil`, which give none, against
        // them last, whatever the order the fields are written in (§5.8).
        let gives_nothing = |field: &FieldInit| {
            is_empty_literal(&field.value)
                || matches!(strip_parens(&field.value).kind, ExprKind::Nil)
        };
        // Only a struct that reads its types orders its fields, so any other literal, the
        // most common, allocates nothing here.
        let order: Option<Vec<usize>> = reading.is_some().then(|| {
            let mut order: Vec<usize> = (0..fields.len()).collect();
            order.sort_by_key(|&at| gives_nothing(&fields[at]));
            order
        });
        for at in 0..fields.len() {
            let field = &fields[order.as_ref().map_or(at, |order| order[at])];
            let field_name = field.name.name.as_str();
            let Some(index) = declared.iter().position(|(name, ..)| *name == field_name) else {
                let names: Vec<&str> = declared.iter().map(|(name, ..)| *name).collect();
                misspelt.extend(nearest(field_name, &names));
                let shown = self.literal_shown(sc.file, name, &ty);
                let diag = no_field(field.name.span, &shown, field_name, &names);
                self.push(sc.file, shown.noted(diag));
                self.expr(sc, &field.value, None, VALUE);
                continue;
            };
            let (_, field_ty, file, at) = &declared[index];
            if let Some(first) = set[index] {
                let note = format!("the first is here {}", self.at(sc.file, first));
                self.push(
                    sc.file,
                    Diagnostic::error(
                        field.name.span,
                        format!("field \"{field_name}\" is set twice"),
                    )
                    .note(note)
                    .hint("remove one of them"),
                );
                self.expr(sc, &field.value, None, VALUE);
                continue;
            }
            set[index] = Some(field.name.span);
            let why = Why::Field {
                name: field_name,
                of: &ty,
                at: (*file, *at),
            };
            match &mut reading {
                // A value that gives no type, where one its field names is still unread, is
                // left to the report on that type.
                Some(read)
                    if gives_nothing(field)
                        && field_ty
                            .subst(read.owner, &read.types)
                            .has_vars_of(read.owner) =>
                {
                    let unknowns = vec![Some(Type::Unknown); read.types.len()];
                    let open = field_ty
                        .subst(read.owner, &read.types)
                        .subst(read.owner, &unknowns);
                    self.expect(sc, &field.value, &open, VALUE, why);
                }
                Some(read) => self.generic_arg(sc, &field.value, field_ty, read, why, VALUE),
                None => {
                    self.expect(sc, &field.value, field_ty, VALUE, why);
                }
            }
        }
        // A field with a default, or written `T?`, may be left out (§2.5).
        let decls = struct_decl.map(|(_, of)| &of.fields);
        let missing: Vec<&str> = declared
            .iter()
            .zip(&set)
            .enumerate()
            .filter(|(index, ((name, ..), at))| {
                at.is_none()
                    && !misspelt.contains(name)
                    && !decls
                        .and_then(|fields| fields.get(*index))
                        .is_some_and(ast::FieldDecl::may_be_left_out)
            })
            .map(|(_, ((name, ..), _))| *name)
            .collect();
        // Named as declared, before the reading, `Box[T]` and not `Box[int]`.
        let shown = (!missing.is_empty()).then(|| self.literal_shown(sc.file, name, &ty));
        if let Some(reading) = reading {
            ty = self.literal_type(sc, name, &ty, reading);
        }
        if let Some(shown) = shown {
            let noun = if missing.len() == 1 {
                "field"
            } else {
                "fields"
            };
            let quoted: Vec<String> = missing.iter().map(|name| format!("\"{name}\"")).collect();
            let quoted: Vec<&str> = quoted.iter().map(String::as_str).collect();
            let written: Vec<String> = missing.iter().map(|name| format!("{name}: …")).collect();
            let diag = Diagnostic::error(
                name.span,
                format!("{shown} is missing {noun} {}", and_list(&quoted)),
            );
            self.push(
                sc.file,
                shown
                    .noted(diag)
                    .hint(format!("add {} to the literal", written.join(", "))),
            );
        }
        ty
    }

    /// A literal of `ty`, a plugin's struct (§16.3), named `name`: each field it writes one
    /// the manifest declares, set once, to a value of its type, and every field without a
    /// `default` written.
    fn plugin_struct_lit(
        &mut self,
        sc: &mut Scope<'a>,
        name: &'a QName,
        fields: &'a [FieldInit],
        ty: Type,
    ) -> Type {
        let Some(of) = self.plugin_struct(&ty) else {
            for field in fields {
                self.expr(sc, &field.value, None, VALUE);
            }
            return Type::Unknown;
        };
        let listed: Vec<(&str, Type, bool)> = of
            .fields
            .iter()
            .map(|field| {
                let want = field.ty.ty().unwrap_or(Type::Unknown);
                (field.name.as_str(), want, field.default.is_some())
            })
            .collect();
        self.listed_fields(sc, name, &ty, fields, &listed);
        ty
    }

    /// A literal of `afkd.Scope` (§14.6), `afkd.Scope { cleanup: proc() { … } }`, where
    /// `expected` is wanted: valid only where the type is expected, which is a proc that
    /// returns `afkd.Scope` giving its value. Anywhere else it is reported, its fields typed
    /// on their own.
    fn scope_lit(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        name: &'a QName,
        fields: &'a [FieldInit],
        expected: Option<&Type>,
    ) -> Type {
        if expected != Some(&Type::Scope) {
            self.push(
                sc.file,
                Diagnostic::error(expr.span, "an afkd.Scope is valid only directly after with")
                    .hint(
                        "give it as the value of a proc that returns afkd.Scope, and call \
                         that proc after with",
                    ),
            );
            for field in fields {
                self.expr(sc, &field.value, None, VALUE);
            }
            return Type::Unknown;
        }
        let cleanup = Type::Proc(Arc::new(ProcSig {
            params: vec![],
            rets: vec![],
        }));
        self.listed_fields(
            sc,
            name,
            &Type::Scope,
            fields,
            &[("cleanup", cleanup, false)],
        );
        Type::Scope
    }

    /// The fields `fields` of a literal of `ty`, named `name`, writes, each one of `listed`
    /// (its name, its type, and whether it may be left out), set once, to a value of its
    /// type; and each that may not be left out written.
    fn listed_fields(
        &mut self,
        sc: &mut Scope<'a>,
        name: &'a QName,
        ty: &Type,
        fields: &'a [FieldInit],
        listed: &[(&str, Type, bool)],
    ) {
        let names: Vec<&str> = listed.iter().map(|(name, ..)| *name).collect();
        // Where each declared field is set, by its index.
        let mut set: Vec<Option<Span>> = vec![None; listed.len()];
        // The fields a misspelt one is nearest to, which it stands for.
        let mut misspelt: HashSet<&str> = HashSet::new();
        for field in fields {
            let field_name = field.name.name.as_str();
            let Some(index) = names.iter().position(|name| *name == field_name) else {
                misspelt.extend(nearest(field_name, &names));
                self.push(sc.file, no_field(field.name.span, ty, field_name, &names));
                self.expr(sc, &field.value, None, VALUE);
                continue;
            };
            if let Some(first) = set[index] {
                let note = format!("the first is here {}", self.at(sc.file, first));
                self.push(
                    sc.file,
                    Diagnostic::error(
                        field.name.span,
                        format!("field \"{field_name}\" is set twice"),
                    )
                    .note(note)
                    .hint("remove one of them"),
                );
                self.expr(sc, &field.value, None, VALUE);
                continue;
            }
            set[index] = Some(field.name.span);
            let why = Why::ListedField {
                name: field_name,
                of: ty,
            };
            self.expect(sc, &field.value, &listed[index].1, VALUE, why);
        }
        let missing: Vec<&str> = listed
            .iter()
            .zip(&set)
            .filter(|((name, _, left_out), at)| {
                at.is_none() && !left_out && !misspelt.contains(name)
            })
            .map(|((name, ..), _)| *name)
            .collect();
        if !missing.is_empty() {
            let noun = if missing.len() == 1 {
                "field"
            } else {
                "fields"
            };
            let quoted: Vec<String> = missing.iter().map(|name| format!("\"{name}\"")).collect();
            let quoted: Vec<&str> = quoted.iter().map(String::as_str).collect();
            let written: Vec<String> = missing.iter().map(|name| format!("{name}: …")).collect();
            self.push(
                sc.file,
                Diagnostic::error(
                    name.span,
                    format!("{ty} is missing {noun} {}", and_list(&quoted)),
                )
                .hint(format!("add {} to the literal", written.join(", "))),
            );
        }
    }

    /// The schema of `ty` when it is a plugin's struct (§16.3).
    fn plugin_struct(&self, ty: &Type) -> Option<Arc<StructSchema>> {
        let Type::PluginStruct { install, name } = ty else {
            return None;
        };
        self.opts
            .schemas
            .plugin(install)?
            .structs
            .get(name)
            .map(Arc::clone)
    }

    /// The enum `member` names that the provider plugin `file` imports as `name` declares
    /// (§16.3), if it declares one.
    fn plugin_enum(&self, file: FileId, name: &str, member: &str) -> Option<Arc<EnumType>> {
        let plugin = self.plugin_of(file, name)?;
        plugin.schema.enums.get(member).map(Arc::clone)
    }

    /// The plugin enum `decl` of `pkg`, found from `file`, is an alias of, through any
    /// aliases (§5.12, §16.3).
    fn plugin_enum_alias(
        &self,
        file: FileId,
        pkg: &'a str,
        decl: &'a ast::Decl,
    ) -> Option<Arc<EnumType>> {
        let (at, written) = self.resolved.plugin_alias(self.program, file, pkg, decl)?;
        let [leaf, ty] = written.segments.as_slice() else {
            return None;
        };
        self.plugin_enum(at, &leaf.name, &ty.name)
    }

    /// Member `member` of plugin enum `of`, read off the alias written at `shown`: the enum,
    /// or, for a member it has not, the fault, named as written.
    fn alias_enum_member(
        &mut self,
        sc: &Scope<'a>,
        of: &Arc<EnumType>,
        shown: Span,
        member: &Member,
    ) -> Type {
        let ty = Type::Enum(Arc::clone(of));
        let value = member_key(member);
        if of.has(&value) {
            return ty;
        }
        let prefix = format!("{}.", self.text(sc.file, shown));
        let diag = no_member_of(member_span(member), &ty, of, &value, &prefix);
        self.push(sc.file, diag);
        Type::Unknown
    }

    fn name(&mut self, sc: &Scope<'a>, name: &str, span: Span, pos: Pos) -> Type {
        if name == "_" {
            // Reported by the resolver.
            return Type::Unknown;
        }
        if let Some(ty) = sc.local_read(name) {
            return ty;
        }
        match self.lookup(sc.file, name, span) {
            None => {
                // The resolver left a bare word here to the schema, which this parameter
                // does not take one from.
                if let Some(note) = pos.bare_word.filter(|_| !sc.no_parens()) {
                    // An item or a key may be a member of the collection's own enum: the
                    // nearest member is written in full, as the resolver writes it for a
                    // proc's argument.
                    let hint = habit_hint(name)
                        .or_else(|| self.near_name(sc, name, !pos.string))
                        .or_else(|| {
                            matches!(note, Report::Plain)
                                .then(|| self.member_near(sc.file, name))
                                .flatten()
                                .map(|member| format!("did you mean {member}?"))
                        })
                        .unwrap_or_else(|| format!("a string is quoted: \"{name}\""));
                    let mut diag = Diagnostic::error(span, format!("unknown name \"{name}\""));
                    if let Report::Noted(note) = note {
                        diag = diag.note(note);
                    }
                    self.push(sc.file, diag.hint(hint));
                }
                Type::Unknown
            }
            Some(Target::Decl { decl, .. }) => self.decl_value(sc, decl, span),
            Some(Target::Prelude(p)) => {
                if sc.site != Site::LoadTime {
                    self.push(
                        sc.file,
                        Diagnostic::error(span, format!("prelude function \"{p}\" is not a value"))
                            .hint(format!("call it: {p}(…)")),
                    );
                }
                Type::Unknown
            }
            // The built-in jail (§8.3) is a jail by value, at load and in code alike.
            Some(Target::BuiltinJail) => Type::Sandbox,
            // Packages, plugins and std namespaces are the resolver's; a failed import
            // the loader's.
            Some(Target::Package(_) | Target::Plugin | Target::Std(_) | Target::Unknown) => {
                Type::Unknown
            }
        }
    }

    /// A `"…"` or backtick string (§2.6).
    fn string(&mut self, sc: &mut Scope<'a>, lit: &'a StrLit) -> Type {
        self.interps(sc, lit);
        // An unterminated literal is the lexer's error; it fits wherever it stands.
        if lit.kind == ast::StrKind::Quoted
            && quoted_contents(self.text(sc.file, lit.span)).is_none()
        {
            return Type::Unknown;
        }
        Type::String
    }

    /// The word `name`, written at `expr`, as the member of the enum or result `expected` is
    /// (§5.2): that member before any local, constant or type of that spelling, recorded for
    /// the IR builder, with the type it has; `None` when it is no member's word. A member
    /// that carries values, written without them, a result's `Ok` and `Err` among them, is
    /// reported. A member's word where no enum is expected, or the expected one lacks it, is
    /// [`stray_member`](Self::stray_member)'s.
    fn member_word(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        name: &str,
        expected: Option<&Type>,
    ) -> Option<Type> {
        let expected = expected.map(Type::non_nil);
        match expected {
            Some(ty @ Type::Enum(e)) if e.has(name) => {
                self.member_words
                    .insert((sc.file, expr.span), name.to_owned());
                let named = self.shown_name(sc.file, expr.span, None, ty);
                self.member_alone(sc, expr.span, &named, e, name, name);
                Some(ty.clone())
            }
            Some(ty @ Type::Result(value, error)) if parser::result_member(name).is_some() => {
                let carried = if name == parser::OK_MEMBER {
                    value
                } else {
                    error
                };
                self.result_member_alone(sc, expr.span, ty, name, carried);
                Some(ty.clone())
            }
            _ => {
                let (word, span, args) = self.bare_member(sc, expr)?;
                Some(self.stray_member(sc, span, word, args, expected, None))
            }
        }
    }

    /// The bare word `expr` is, parentheses stripped, a name or a call of one, with the
    /// arguments it is called with, when it is a member's word that no local and no value
    /// names (§5.2): unresolved, or the name of a type, and the name of a result's `Ok` or
    /// `Err` or of a member of an enum the file sees. A word that is a member only where the
    /// enum it is expected is known is not told from any other name by this.
    fn bare_member<'e>(
        &self,
        sc: &Scope<'a>,
        expr: &'e Expr,
    ) -> Option<(&'e str, Span, Option<&'e [Arg]>)> {
        let (name, span, args) = match &strip_parens(expr).kind {
            ExprKind::Name(name) => (name, strip_parens(expr).span, None),
            ExprKind::Call { callee, args } => match &callee.kind {
                ExprKind::Name(name) => (name, callee.span, Some(&**args)),
                _ => return None,
            },
            _ => return None,
        };
        if name == "_" || sc.local(name).is_some() {
            return None;
        }
        let names_no_value = match self.lookup(sc.file, name, span) {
            None => true,
            Some(Target::Decl { decl, .. }) => matches!(
                decl.value,
                DeclValue::Struct(_) | DeclValue::Enum(_) | DeclValue::Alias(_)
            ),
            Some(_) => false,
        };
        // Only a word that names no value is looked up among the enums' members.
        let is_member = names_no_value
            && (parser::result_member(name).is_some()
                || !self.enums_with(sc.file, name).is_empty());
        is_member.then_some((name.as_str(), span, args))
    }

    /// Whether `callee`, a call's, is the `Ok` or `Err` that builds the result `expected` is
    /// (§5.4), or that is open: `Some(true)` for `Ok`.
    fn result_callee(callee: &Expr, expected: Option<&Type>) -> Option<bool> {
        let ExprKind::Name(name) = &callee.kind else {
            return None;
        };
        let ok = parser::result_member(name)?;
        matches!(
            expected.map(Type::non_nil),
            Some(Type::Result(..) | Type::Unknown | Type::Never)
        )
        .then_some(ok)
    }

    /// The member's word `name`, written at `span`, with `args` when it is called, where no
    /// enum is expected, or `expected`, the type that is, lacks the member (§5.2): an enum
    /// that lacks it is `has no member`, with its nearest, and any other place is an unknown
    /// name, with each enum the file sees that has the member, written in full, and for a
    /// result's `Ok` and `Err`, which have no form in full, the hint that types the `local` or
    /// parameter, `typed` as its noun and name. A build's values are typed, with nothing
    /// expected of them. Where `expected` is open, already reported, nothing is.
    fn stray_member(
        &mut self,
        sc: &mut Scope<'a>,
        span: Span,
        name: &str,
        args: Option<&'a [Arg]>,
        expected: Option<&Type>,
        typed: Option<(&str, &Ident)>,
    ) -> Type {
        let expected = expected.map(Type::non_nil);
        // The values' types; a result's one value gives its side of the hint.
        let given_types: Vec<Type> = args
            .unwrap_or_default()
            .iter()
            .map(|arg| {
                // A literal `nil` says its own type; the hint writes it as `Ok()`.
                if is_nil(&arg.value) {
                    Type::Nil
                } else {
                    self.expr(sc, &arg.value, None, VALUE)
                }
            })
            .collect();
        if matches!(expected, Some(Type::Unknown | Type::Never)) {
            return Type::Unknown;
        }
        // An enum is expected, and has no such member: the member it lacks, with the nearest
        // it has.
        if let Some(ty @ Type::Enum(e)) = expected {
            self.push(sc.file, no_member_of(span, ty, e, name, ""));
            return Type::Unknown;
        }
        let mut diag = Diagnostic::error(span, format!("unknown name \"{name}\""));
        if let Some(ty) = expected {
            diag = diag.note(format!("{} is expected here", a(ty)));
        }
        let hint = if let Some(ok) = parser::result_member(name) {
            // `Ok()` writes a result that gives nothing, whose value is `nil`; an `Ok(nil)`
            // written for one is hinted as the `Ok()` that is accepted.
            let gives_nothing =
                ok && args.is_some_and(|args| args.iter().all(|arg| is_nil(&arg.value)));
            let shown = match args {
                _ if gives_nothing => format!("{name}()"),
                Some(args) if !args.is_empty() => {
                    let values = Span::new(args[0].span.start, args[args.len() - 1].span.end);
                    format!("{name}({})", snippet(self.text(sc.file, values)))
                }
                _ => format!("{name}(…)"),
            };
            let given = match given_types.as_slice() {
                _ if gives_nothing => Type::Nil.to_string(),
                [Type::Unknown | Type::Never] | [] => "…".to_owned(),
                [ty] => ty.to_string(),
                _ => "…".to_owned(),
            };
            match typed {
                Some((noun, local)) if ok => Some(format!(
                    "type the {noun}: {}: result[{given}, …] = {shown}",
                    local.name
                )),
                Some((noun, local)) => Some(format!(
                    "type the {noun}: {}: result[…, {given}] = {shown}",
                    local.name
                )),
                None => None,
            }
            .unwrap_or_else(|| RESULT_IN_CONTEXT.to_owned())
        } else {
            let full: Vec<String> = self
                .enums_with(sc.file, name)
                .into_iter()
                .map(|(ty, built)| format!("{ty}.{built}"))
                .collect();
            match full.as_slice() {
                [] => MEMBER_IN_CONTEXT.to_owned(),
                [one] => format!("did you mean {one}?"),
                _ => format!("did you mean {}?", or_list(&full)),
            }
        };
        self.push(sc.file, diag.hint(hint));
        Type::Unknown
    }

    /// Each enum with `member` that `file` sees, as the file writes it, with the member as
    /// a hint writes it built, `failed(…, …)`, among those [`visit_enums`](Self::visit_enums)
    /// reads.
    fn enums_with(&self, file: FileId, member: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        self.visit_enums(file, &mut |full, members| {
            if let Some((_, built)) = members.iter().find(|(name, _)| *name == member) {
                found.push((full, built.clone()));
            }
        });
        found
    }

    /// The member `file` sees, written in full, `Target.Staging`, whose spelling is nearest
    /// `word`'s, for a hint on a word that names nothing.
    fn member_near(&self, file: FileId, word: &str) -> Option<String> {
        let mut seen: Vec<(String, String)> = Vec::new();
        self.visit_enums(file, &mut |full, members| {
            seen.extend(
                members
                    .iter()
                    .map(|(name, _)| (full.clone(), (*name).to_owned())),
            );
        });
        let spellings: Vec<&str> = seen.iter().map(|(_, member)| member.as_str()).collect();
        let near = nearest(word, &spellings)?;
        let (full, _) = seen.iter().find(|(_, member)| member == near)?;
        Some(format!("{full}.{near}"))
    }

    /// Calls `visit` with each enum `file` sees, as the file writes it, and its members, each
    /// as `(name, built)`, `built` being how a hint writes it, `failed(…, …)`: its package's,
    /// bare, those of the packages it imports, qualified, a local one's, and an imported std
    /// package's, an agent package's `Effort` (§9.2) and `time.Weekday` (§14.8), and an
    /// imported provider's (§16.3), under the name the file binds it.
    fn visit_enums(&self, file: FileId, visit: &mut dyn FnMut(String, &[EnumMember<'_>])) {
        let resolved = self.resolved;
        let mut packages: Vec<(&str, String)> = Vec::new();
        if let Some(pkg) = self.file_pkg(file) {
            packages.push((pkg, String::new()));
        }
        let scope = resolved.files.get(&file);
        if let Some(scope) = scope {
            packages.extend(
                scope
                    .packages
                    .iter()
                    .map(|(bound, pkg)| (pkg.as_str(), format!("{bound}."))),
            );
        }
        for (pkg, prefix) in packages {
            let Some(names) = resolved.packages.get(pkg) else {
                continue;
            };
            for name in &names.enums {
                let Some(top) = names.names.get(name) else {
                    continue;
                };
                if let DeclValue::Enum(decl) = &top.decl.value {
                    visit(format!("{prefix}{name}"), &declared_members(decl));
                }
            }
        }
        // A local enum, declared in a block of this file, as bare as its own package's.
        for local in resolved.locals.defs.values().filter(|l| l.file == file) {
            if let DeclValue::Enum(decl) = &local.decl.value {
                visit(local.decl.name.name.clone(), &declared_members(decl));
            }
        }
        let Some(scope) = scope else {
            return;
        };
        for bound in scope.std.names() {
            let Some(package) = scope.std.bound(bound) else {
                continue;
            };
            for ty in package.types() {
                if let Some(Type::Enum(e)) =
                    collection::std_enum(package.binds(), ty, scope.std.agents())
                {
                    let members: Vec<EnumMember<'_>> =
                        e.members.iter().map(|m| (m.as_str(), m.clone())).collect();
                    visit(format!("{bound}.{ty}"), &members);
                }
            }
        }
        for bound in scope.plugins.keys() {
            let Some(plugin) = self.plugin_of(file, bound) else {
                continue;
            };
            for (name, enum_ty) in &plugin.schema.enums {
                let members: Vec<EnumMember<'_>> = enum_ty
                    .members
                    .iter()
                    .map(|m| (m.as_str(), m.clone()))
                    .collect();
                visit(format!("{bound}.{name}"), &members);
            }
        }
    }

    /// `Name.member` of the enum `decl` of `pkg`, written `shown` (`Target`,
    /// `shared.Stage`), `member` read at its span. `written` is the declaration the code
    /// wrote at `shown`: `decl`, or an alias of it.
    fn enum_member(
        &mut self,
        sc: &Scope<'a>,
        (pkg, decl): (&str, &ast::Decl),
        written: &'a ast::Decl,
        shown: Span,
        member: &Member,
    ) -> Type {
        let ty = enum_type(pkg, decl, self.local_key(sc.file, decl));
        let Type::Enum(e) = &ty else {
            unreachable!("an enum's type is an enum");
        };
        let name = member_key(member);
        let prefix = format!("{}.", self.text(sc.file, shown));
        let named = self.shown_name(sc.file, shown, Some(written), &ty);
        if e.has(&name) {
            let span = Span::new(shown.start, member_span(member).end);
            self.member_alone(sc, span, &named, e, &name, &format!("{prefix}{name}"));
            return ty;
        }
        let diag = no_member_of(member_span(member), &named, e, &name, &prefix);
        self.push(sc.file, named.noted(diag));
        Type::Unknown
    }

    /// A `$` line (§7.11): its command's interpolations.
    fn shell_line(&mut self, sc: &mut Scope<'a>, line: &'a ShellLine) {
        self.interps(sc, &line.command);
    }

    /// Each `#{…}` of `lit`, which must be a value that interpolates.
    fn interps(&mut self, sc: &mut Scope<'a>, lit: &'a StrLit) {
        for part in &lit.parts {
            if let StrPart::Interp(value) = part {
                let ty = self.expr(sc, value, None, VALUE);
                if !ty.interpolates() {
                    let hint = if let Some(call) =
                        ty.str_conversion(&snippet(self.text(sc.file, value.span)))
                    {
                        format!("write #{{{call}}}")
                    } else {
                        match ty {
                            Type::Handle { .. }
                            | Type::Struct { .. }
                            | Type::PluginStruct { .. }
                            | Type::Error(_) => {
                                let shown = self.text(sc.file, value.span);
                                format!("interpolate one of its fields: #{{{shown}.<field>}}")
                            }
                            Type::Optional(ref inner) if matches!(**inner, Type::Error(_)) => {
                                let x = snippet(self.text(sc.file, value.span));
                                format!(
                                    "{x} may be nil: check it first, then read a field: if {x} != nil {{ … #{{{x}.message}} … }}"
                                )
                            }
                            Type::Proc(_) => {
                                "a proc value is code, not text: interpolate a name kept beside it"
                                    .to_owned()
                            }
                            Type::Result(..) => {
                                "match it first, then interpolate the value".to_owned()
                            }
                            Type::Enum(_) => {
                                "match it first, then interpolate what an arm reads".to_owned()
                            }
                            Type::Var(_) => type_param_hint(&ty).unwrap_or_default(),
                            Type::Optional(_) => {
                                let x = snippet(self.text(sc.file, value.span));
                                format!(
                                    "{x} may be nil: #{{{x} ?? \"…\"}}, or check it first: if {x} != nil {{ … }}"
                                )
                            }
                            _ => INTERPOLATES_HINT.to_owned(),
                        }
                    };
                    self.push(
                        sc.file,
                        Diagnostic::error(value.span, format!("cannot interpolate {}", a(&ty)))
                            .hint(hint),
                    );
                }
            }
        }
    }

    /// An empty `[ ]` or `{ }`, which takes its type from `expected` (§5.3).
    fn empty(&mut self, sc: &Scope<'a>, span: Span, expected: Option<&Type>, list: bool) -> Type {
        match expected {
            // Beside a `fail(…)`, which gives no type.
            Some(Type::Never) => Type::Unknown,
            Some(ty @ (Type::List(_) | Type::Unknown)) if list => ty.clone(),
            Some(ty @ (Type::Map(..) | Type::Unknown)) if !list => ty.clone(),
            // Not a collection: the mismatch is the caller's.
            Some(_) if list => Type::List(Box::new(Type::Unknown)),
            Some(_) => Type::Map(Box::new(Type::Unknown), Box::new(Type::Unknown)),
            // The setting's schema types it.
            None if sc.site == Site::Setting => Type::Unknown,
            None => {
                let message = if list {
                    "cannot infer the item type of an empty list"
                } else {
                    "cannot infer the value type of an empty map"
                };
                self.push(sc.file, Diagnostic::error(span, message).hint(EMPTY_HINT));
                Type::Unknown
            }
        }
    }

    /// Reports each key of a map literal's `entries` that is no member of `key`, the key type
    /// of the map expected of it, when that is an enum (§5.1): such a literal writes each key
    /// as a member's name, bare or quoted. An enum whose members carry values keys no map,
    /// which its written type reports.
    fn literal_keys(&mut self, file: FileId, entries: &[MapEntry], key: &Type) {
        let Type::Enum(e) = key else {
            return;
        };
        if e.carries {
            return;
        }
        for entry in entries.iter().filter(|entry| !e.has(&entry.key.name)) {
            let diag = no_member_of(entry.key.span, key, e, &entry.key.name, "");
            self.push(file, diag);
        }
    }

    /// A list literal's items, or a map literal's values when not `list`: each of the
    /// expected collection's item type, else of the one type they share. A map literal is
    /// keyed by the expected map's key type, else by `str`, its keys being names (§5.1).
    fn collection(
        &mut self,
        sc: &mut Scope<'a>,
        span: Span,
        values: Vec<&'a Expr>,
        expected: Option<&Type>,
        list: bool,
    ) -> Type {
        if values.is_empty() {
            return self.empty(sc, span, expected, list);
        }
        let item = match (expected, list) {
            (Some(Type::List(item)), true) | (Some(Type::Map(_, item)), false) => {
                for value in values {
                    self.expect(sc, value, item, VALUE, Why::Plain);
                }
                item.clone()
            }
            _ => {
                let what = if list { "list items" } else { "map values" };
                Box::new(self.common(sc, &values, what))
            }
        };
        match expected {
            _ if list => Type::List(item),
            Some(Type::Map(key, _)) => Type::Map(key.clone(), item),
            _ => Type::Map(Box::new(Type::String), item),
        }
    }

    /// An empty literal, a member's word, `High` or `Failed(why)`, or `nil`, which take their
    /// type from the items around it.
    fn takes_context(&self, sc: &Scope<'a>, expr: &Expr) -> bool {
        is_empty_literal(expr)
            || self.bare_member(sc, expr).is_some()
            || matches!(strip_parens(expr).kind, ExprKind::Nil)
    }

    /// An empty literal, a plain string literal, a member's word, `nil` or a map literal:
    /// each takes its type from the other side of an operator.
    fn contextual(&self, sc: &Scope<'a>, expr: &Expr) -> bool {
        self.takes_context(sc, expr)
            || matches!(&strip_parens(expr).kind, ExprKind::Str(lit) if lit.plain().is_some())
            || matches!(strip_parens(expr).kind, ExprKind::Map(_))
    }

    /// The one type `values` share: the first that is not an empty literal or a
    /// member's word, joined with each of the rest, which take theirs from it.
    fn common(&mut self, sc: &mut Scope<'a>, values: &[&'a Expr], what: &str) -> Type {
        let first = values
            .iter()
            .position(|v| !self.takes_context(sc, v))
            .unwrap_or(0);
        let mut common = self.expr(sc, values[first], None, VALUE);
        for (i, value) in values.iter().enumerate() {
            if i == first {
                continue;
            }
            let context = self.takes_context(sc, value).then_some(&common).cloned();
            let ty = self.expr(sc, value, context.as_ref(), VALUE);
            if let Some(joined) = common.join(&ty) {
                common = joined;
            } else {
                let shown = self.text(sc.file, value.span);
                let hint = mismatch_hint(shown, value, &common, &ty, sc.narrows_field(value), true)
                    .unwrap_or_else(|| format!("every item has the first item's type, {common}"));
                self.push(
                    sc.file,
                    Diagnostic::error(
                        value.span,
                        format!("{what} share one type: expected {common}, found {ty}"),
                    )
                    .hint(hint),
                );
            }
        }
        // Only `fail(…)`s: nothing gives the items a type.
        if common == Type::Never {
            return Type::Unknown;
        }
        common
    }

    fn binary(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        op: BinaryOp,
        lhs: &'a Expr,
        rhs: &'a Expr,
        expected: Option<&Type>,
    ) -> Type {
        use BinaryOp::{Add, And, Coalesce, Div, Eq, Ge, Gt, In, Le, Lt, Mul, Ne, Or, Sub};
        match op {
            And | Or => {
                // The right side runs only when the left is true for `&&`, false for `||`.
                self.condition(sc, lhs);
                let (then, otherwise) = Self::nil_facts(sc, lhs);
                let before = sc.narrowed.len();
                sc.narrowed.extend(if op == And { then } else { otherwise });
                self.condition(sc, rhs);
                sc.narrowed.truncate(before);
                Type::Bool
            }
            Coalesce => self.coalesce(sc, lhs, rhs, expected),
            Add | Sub | Mul | Div => {
                // §3.2: `+` takes no strings. A chain `a + "-" + b` is one error at its
                // outermost `+`, so an inner `+` hands its leaves up to the `+` above it.
                if op == Add {
                    for side in [lhs, rhs] {
                        let inner = strip_parens(side);
                        if matches!(inner.kind, ExprKind::Binary { op: Add, .. }) {
                            self.join_operands.insert((sc.file, inner.span));
                        }
                    }
                }
                let (l, r) = self.operands(sc, lhs, rhs, expected);
                if op == Add {
                    let mut leaves: Vec<(&'a Expr, Type)> = Vec::new();
                    let mut handed_up = false;
                    for (side, ty) in [(lhs, &l), (rhs, &r)] {
                        match self.joins.get(&(sc.file, strip_parens(side).span)) {
                            Some(inner) => {
                                handed_up = true;
                                leaves.extend(inner.iter().cloned());
                            }
                            None => leaves.push((side, ty.clone())),
                        }
                    }
                    let unknown = l == Type::Unknown || r == Type::Unknown;
                    if handed_up || ((l == Type::String || r == Type::String) && !unknown) {
                        if self.join_operands.contains(&(sc.file, expr.span)) {
                            self.joins.insert((sc.file, expr.span), leaves);
                            return Type::String;
                        }
                        self.join_error(sc, expr, &leaves);
                        return Type::Unknown;
                    }
                }
                let ty = match (op, &l, &r) {
                    (_, Type::Unknown, _) | (_, _, Type::Unknown) => Some(Type::Unknown),
                    (_, Type::Never, ty) | (_, ty, Type::Never) => Some(ty.clone()),
                    // §3.2: a list changes by `list.push` and `list.concat`, never by `+`.
                    (Add, Type::List(_), Type::List(_)) => {
                        let at = match &expr.kind {
                            ExprKind::Binary { op_span, .. } => *op_span,
                            _ => expr.span,
                        };
                        let hint = format!(
                            "write list.concat({}, {})",
                            snippet(self.text(sc.file, lhs.span)),
                            snippet(self.text(sc.file, rhs.span))
                        );
                        self.push(
                            sc.file,
                            Diagnostic::error(at, "+ takes no lists").hint(hint),
                        );
                        Some(Type::Unknown)
                    }
                    (_, Type::Int, Type::Int) => Some(Type::Int),
                    (_, Type::Float, Type::Float) => Some(Type::Float),
                    (Add | Sub, Type::Duration, Type::Duration) => Some(Type::Duration),
                    _ => None,
                };
                ty.unwrap_or_else(|| {
                    let maybe = [(lhs, &l), (rhs, &r)]
                        .into_iter()
                        .find(|(_, ty)| ty.is_optional());
                    let hint = if let Some(hint) = type_param_hint(&l).or(type_param_hint(&r)) {
                        hint
                    } else if let Some((side, _)) = maybe {
                        self.nil_use_hint(sc, side)
                    } else if let Some(hint) = self.mixing_hint(sc.file, expr, lhs, rhs, &l, &r) {
                        hint
                    } else {
                        let takes = match op {
                            Add | Sub => "two ints, two floats or two durations",
                            _ => "two ints or two floats",
                        };
                        format!("{} takes {takes}", op.as_str())
                    };
                    self.push(
                        sc.file,
                        Diagnostic::error(
                            expr.span,
                            format!("cannot apply {} to {l} and {r}", op.as_str()),
                        )
                        .hint(hint),
                    );
                    Type::Unknown
                })
            }
            // `a < b < c`, which the parser reports.
            Eq | Ne | Lt | Le | Gt | Ge | In if is_comparison(lhs) => {
                self.expr(sc, lhs, None, VALUE);
                self.expr(sc, rhs, None, VALUE);
                Type::Bool
            }
            Eq | Ne if is_nil(lhs) || is_nil(rhs) => {
                self.nil_comparison(sc, expr, lhs, rhs);
                Type::Bool
            }
            Eq | Ne | Lt | Le | Gt | Ge => {
                let (l, r) = self.operands(sc, lhs, rhs, None);
                match l.join(&r) {
                    None => {
                        let hint = type_param_hint(&l)
                            .or_else(|| type_param_hint(&r))
                            .or_else(|| self.mixing_hint(sc.file, expr, lhs, rhs, &l, &r))
                            .or_else(|| enum_literal_hint(lhs, &r).or(enum_literal_hint(rhs, &l)))
                            .unwrap_or_else(|| "compare values of one type".to_owned());
                        self.push(
                            sc.file,
                            Diagnostic::error(expr.span, format!("cannot compare {l} with {r}"))
                                .hint(hint),
                        );
                    }
                    Some(ty) if matches!(op, Eq | Ne) && !self.comparable(&ty) => {
                        // A hint names the value, not the `nil` it was compared with.
                        let shown = if is_nil(lhs) { rhs } else { lhs };
                        self.not_comparable(sc, expr.span, shown, &ty);
                    }
                    Some(ty) if !matches!(op, Eq | Ne) && !ty.ordered() => {
                        let side = if l.is_optional() { lhs } else { rhs };
                        let hint = match ty {
                            Type::Var(_) => type_param_hint(&ty).unwrap_or_default(),
                            Type::Enum(_) => {
                                "enum values are not ordered: compare them with == or !=".to_owned()
                            }
                            Type::Optional(_) => self.nil_use_hint(sc, side),
                            _ => "<, <=, > and >= take ints, floats, durations, strings and time.Time values".to_owned(),
                        };
                        self.push(
                            sc.file,
                            Diagnostic::error(expr.span, format!("cannot order {ty}")).hint(hint),
                        );
                    }
                    Some(_) => {}
                }
                Type::Bool
            }
            In => {
                self.membership(sc, expr, lhs, rhs, false);
                Type::Bool
            }
        }
    }

    /// Reports `at`, which is `lhs in rhs`, or `!(lhs in rhs)` when `negated`: `in` is no
    /// operator (§6.3), so the hint writes the `list` or `map` call that tests membership
    /// with the operands as written, under the names the file binds them to, and the import
    /// to add where it lacks `std:list` or `std:map`. They are still checked, with nothing
    /// expected of them, so a member word or an empty literal among them adds no second
    /// error.
    fn membership(
        &mut self,
        sc: &mut Scope<'a>,
        at: &Expr,
        lhs: &'a Expr,
        rhs: &'a Expr,
        negated: bool,
    ) {
        let container = self.expr(sc, rhs, Some(&Type::Unknown), VALUE);
        self.expr(sc, lhs, Some(&Type::Unknown), VALUE);
        let (x, xs) = (self.text(sc.file, lhs.span), self.text(sc.file, rhs.span));
        let not = if negated { "!" } else { "" };
        let std = self.resolved.files.get(&sc.file).map(|scope| &scope.std);
        let name =
            |ns: &str| std.map_or_else(|| ns.to_owned(), |s| s.namespace_name(ns).to_owned());
        let has_key = format!("{not}{}.has_key({xs}, {x})", name("map"));
        let contains = format!("{not}{}.contains({xs}, {x})", name("list"));
        let (map, list) = (
            matches!(
                (&strip_parens(rhs).kind, &container),
                (ExprKind::Map(_), _) | (_, Type::Map(..))
            ),
            matches!(
                (&strip_parens(rhs).kind, &container),
                (ExprKind::List(_), _) | (_, Type::List(_))
            ),
        );
        let (hint, packages) = match (map, list) {
            (true, _) => (format!("write {has_key}"), vec!["std:map"]),
            (_, true) => (format!("write {contains}"), vec!["std:list"]),
            _ => (
                format!("write {has_key} over a map, or {contains} over a list"),
                vec!["std:map", "std:list"],
            ),
        };
        // Each package the file lacks is an import to add, for the call to be written.
        let missing: Vec<String> = packages
            .into_iter()
            .filter(|path| std.is_some_and(|s| !s.imports(path)))
            .map(|path| format!("import \"{path}\""))
            .collect();
        let hint = if missing.is_empty() {
            hint
        } else {
            format!(
                "{hint}, and add {} at the top of the file",
                missing.join(" and ")
            )
        };
        self.push(
            sc.file,
            Diagnostic::error(
                at.span,
                "in is not an operator; test membership with a call",
            )
            .hint(hint),
        );
    }

    /// Reports the comparison at `span`, which compares `lhs` with a value of type `ty` by
    /// `==` or `!=` or looks for it with `contains`, as comparing values `ty` does not
    /// compare (§6.3).
    fn not_comparable(&mut self, sc: &Scope<'a>, span: Span, lhs: &Expr, ty: &Type) {
        let x = snippet(self.text(sc.file, lhs.span));
        self.not_comparable_as(sc, span, &x, ty);
    }

    /// [`not_comparable`](Self::not_comparable) for a value written as `x`, which a hint
    /// repeats.
    pub(super) fn not_comparable_as(&mut self, sc: &Scope<'a>, span: Span, x: &str, ty: &Type) {
        // A plain error and an optional one differ: only the optional compares with nil.
        let hint = match (ty, ty.non_nil()) {
            (Type::Error(_), _) => {
                format!("an error never compares: compare its fields, as in {x}.message")
            }
            (_, Type::Error(_)) => {
                format!("an error compares only with nil: {x} != nil")
            }
            (_, Type::Proc(_)) => {
                "a proc value is code, not data, so it never compares; a proc(…)? compares only with nil".to_owned()
            }
            (_, Type::Result(value, _)) if **value == Type::Discard => {
                format!("read a result with match: match {x} {{ Ok(_) => …; Err(e) => … }}")
            }
            (_, Type::Result(..)) => format!(
                "read a result with match, or drop the error where it shows: ok({x}) ?? …"
            ),
            (_, Type::Enum(_)) => "match them and compare what the arms read".to_owned(),
            (_, Type::Var(_)) => type_param_hint(ty).unwrap_or_default(),
            _ => "compare their fields one by one".to_owned(),
        };
        self.push(
            sc.file,
            Diagnostic::error(span, format!("{ty} values cannot be compared")).hint(hint),
        );
    }

    /// The hint for an int and a float meeting at `expr`'s operator, which never mix
    /// (§6.2): `expr` as written, its int side wrapped in `float(…)`, so the hint is
    /// always valid source. `None` unless one side is an int and the other a float.
    fn mixing_hint(
        &self,
        file: FileId,
        expr: &Expr,
        lhs: &Expr,
        rhs: &Expr,
        l: &Type,
        r: &Type,
    ) -> Option<String> {
        let int_side = match (l, r) {
            (Type::Int, Type::Float) => lhs,
            (Type::Float, Type::Int) => rhs,
            _ => return None,
        };
        let whole = self.text(file, expr.span);
        if whole.contains('\n') {
            return Some("convert the int side with `float(…)`".into());
        }
        let start = int_side.span.start - expr.span.start;
        let end = int_side.span.end - expr.span.start;
        // A call's argument is a whole expression, so the int side needs no parens.
        let int_text = self.text(file, strip_parens(int_side).span);
        Some(format!(
            "write `{}float({int_text}){}`",
            &whole[..start],
            &whole[end..]
        ))
    }

    /// `leaves`, the operands of a `+` that joins strings (§3.2), written as one
    /// interpolated string `"…"`: a quoted literal's text as written, its own `#{…}` kept,
    /// a number's, duration's or bool's as it is, a leaf of a type that interpolates as
    /// `#{…}` and any other leaf as `#{…}` of the call that writes it as a `str`
    /// ([`Type::str_conversion`]). `None` when a leaf spans lines, has no such call, or is an
    /// unterminated literal, which the lexer reports and has no text to splice.
    fn join_hint(&self, file: FileId, leaves: &[(&Expr, Type)]) -> Option<String> {
        let mut joined = String::new();
        for (leaf, ty) in leaves {
            if self.text(file, leaf.span).contains('\n') {
                return None;
            }
            let bare = strip_parens(leaf);
            let shown = self.text(file, bare.span);
            match &bare.kind {
                ExprKind::Str(lit) if lit.kind == ast::StrKind::Quoted => {
                    joined.push_str(quoted_contents(self.text(file, lit.span))?);
                }
                ExprKind::Int(_)
                | ExprKind::Float(_)
                | ExprKind::Duration { .. }
                | ExprKind::Bool(_) => joined.push_str(shown),
                _ => {
                    let inner = if ty.interpolates() {
                        shown.to_owned()
                    } else {
                        ty.str_conversion(shown)?
                    };
                    joined.push_str("#{");
                    joined.push_str(&inner);
                    joined.push('}');
                }
            }
        }
        Some(format!("\"{joined}\""))
    }

    /// The hint of the `+` at `sc`'s `expr`, which joins `leaves` into a string (§3.2).
    fn join_error(&mut self, sc: &Scope<'a>, expr: &Expr, leaves: &[(&'a Expr, Type)]) {
        let hint = leaves
            .iter()
            .find_map(|(_, ty)| type_param_hint(ty))
            .or_else(|| {
                leaves
                    .iter()
                    .find(|(_, ty)| ty.is_optional())
                    .map(|(side, _)| self.nil_use_hint(sc, side))
            })
            .or_else(|| {
                // Every leaf must interpolate or have a call that writes it as a `str`.
                if !leaves
                    .iter()
                    .all(|(_, ty)| ty.interpolates() || ty.str_conversion("").is_some())
                {
                    return None;
                }
                self.join_hint(sc.file, leaves)
                    .map(|joined| format!("write {joined}"))
            })
            .unwrap_or_else(|| PLAIN_JOIN_HINT.to_owned());
        self.push(
            sc.file,
            Diagnostic::error(expr.span, "+ takes no strings").hint(hint),
        );
    }

    /// The two sides of a binary operator. An empty literal, a plain string literal, a
    /// member's word or a map literal takes its type from the other side, which is typed
    /// first (§5.3), so a map literal's keys are the members of an enum the other side's map
    /// is keyed by. Of two such sides, an empty literal, a member's word or `nil` takes its
    /// type from a string or map literal beside it, `{ } == { a: 1 }`. Two empty literals
    /// take `expected`.
    fn operands(
        &mut self,
        sc: &mut Scope<'a>,
        lhs: &'a Expr,
        rhs: &'a Expr,
        expected: Option<&Type>,
    ) -> (Type, Type) {
        let (l_ctx, r_ctx) = (self.contextual(sc, lhs), self.contextual(sc, rhs));
        if l_ctx && (!r_ctx || (self.takes_context(sc, lhs) && !self.takes_context(sc, rhs))) {
            let r = self.expr(sc, rhs, None, VALUE);
            let l = self.expr(sc, lhs, Some(&r), VALUE);
            return (l, r);
        }
        let l = self.expr(sc, lhs, expected.filter(|_| is_empty_literal(lhs)), VALUE);
        let r = self.expr(sc, rhs, r_ctx.then_some(&l), VALUE);
        (l, r)
    }

    /// `left ?? right` (§6.4): the left side is a `T?`, and the right side gives the `T`
    /// when it is `nil`. A result is refused there, as its error is not a missing value
    /// (§3.5): it is read with `match` or dropped with `ok(…)`. The result is a `T`, or a
    /// `T?` when the right side is one too, so `a ?? b ?? c` chains.
    fn coalesce(
        &mut self,
        sc: &mut Scope<'a>,
        lhs: &'a Expr,
        rhs: &'a Expr,
        expected: Option<&Type>,
    ) -> Type {
        let l = self.expr(sc, lhs, None, VALUE);
        // A constant runs a `fail(…)` fallback at load, so it is checked as a call (§5.2).
        if sc.site == Site::LoadTime && sc.load_calls && rhs.fail_call().is_some() {
            self.load_fallback_fails
                .insert((sc.file, strip_parens(rhs).span));
        }
        let base = match l {
            // A result is no `T?` (§3.5). What follows is typed as its `Ok` type, so the
            // same mistake is not reported again; a `result[T, E]?` is a `T?` and stays.
            Type::Result(ref value, _) if **value == Type::Discard => {
                // A `result[_, E]`'s value is never read, by `??` or any other way.
                let r = snippet(self.text(sc.file, lhs.span));
                let hint = format!("write Ok(_): match {r} {{ Ok(_) => …; Err(e) => … }}");
                self.never_read(sc.file, lhs.span, &l, hint);
                Type::Unknown
            }
            Type::Result(ref value, _) => {
                let r = snippet(self.text(sc.file, lhs.span));
                self.push(
                    sc.file,
                    Diagnostic::error(lhs.span, format!("?? takes a T?, found {l}")).hint(format!(
                        "read the error with match: match {r} {{ Ok(v) => …; Err(e) => … }}, \
                             or drop it where it shows: ok({r}) ?? …"
                    )),
                );
                (**value).clone()
            }
            l => {
                if !matches!(l, Type::Optional(_) | Type::Never | Type::Unknown) {
                    self.push(
                        sc.file,
                        Diagnostic::error(lhs.span, "the left side of ?? is never nil")
                            .hint(NEVER_NIL_HINT),
                    );
                }
                l.non_nil().clone()
            }
        };
        if is_nil(rhs) {
            // `x ?? nil` is `x`: the fallback is a `T`.
            self.expect(sc, rhs, &base, VALUE, Why::Plain);
            base
        } else if base == Type::Unknown {
            // A `fail(…)` fallback still gives nothing to type what is already reported, and
            // an empty `[ ]` or `{ }` takes no type from it to report as missing.
            match self.expr(sc, rhs, expected.or(Some(&Type::Unknown)), VALUE) {
                Type::Never => Type::Unknown,
                r => r,
            }
        } else if base == Type::Never {
            self.expr(sc, rhs, expected, VALUE)
        } else {
            // A `T` is the fallback; a `T?` chains on to another `??`.
            let maybe = Type::optional(base.clone());
            let r = self.expr(sc, rhs, Some(&maybe), VALUE);
            if !r.fits(&maybe) {
                self.mismatch(sc, rhs, &base, &r, &Why::Plain);
            }
            if r == Type::Unknown {
                // A fallback already reported may be nil or not, so a `??` after it is
                // not judged either.
                Type::Unknown
            } else if r.fits(&base) {
                base
            } else {
                maybe
            }
        }
    }

    /// `left == nil` or `left != nil`, either way round (§6.3): the other side must be a
    /// `T?`.
    fn nil_comparison(&mut self, sc: &mut Scope<'a>, expr: &'a Expr, lhs: &'a Expr, rhs: &'a Expr) {
        let other = match (is_nil(lhs), is_nil(rhs)) {
            (true, true) => {
                self.push(
                    sc.file,
                    Diagnostic::error(expr.span, "nil compared with nil")
                        .hint("compare a T? value with nil: if x != nil { … }"),
                );
                return;
            }
            (true, false) => rhs,
            _ => lhs,
        };
        let ty = self.expr(sc, other, None, VALUE);
        if matches!(ty, Type::Optional(_) | Type::Never | Type::Unknown) {
            return;
        }
        if let Type::Result(..) = ty {
            self.not_comparable(sc, expr.span, other, &ty);
            return;
        }
        let shown = snippet(self.text(sc.file, other.span));
        if ty == Type::Nil {
            self.push(
                sc.file,
                Diagnostic::error(expr.span, format!("{shown} is always nil"))
                    .hint("it is what a result[nil, E] carries on Ok: match the result, Ok() => …"),
            );
            return;
        }
        self.push(
            sc.file,
            Diagnostic::error(
                expr.span,
                format!("{shown} is {}, which is never nil", a(&ty)),
            )
            .hint(format!(
                "only a T? may be nil, and {} always holds a value: drop the comparison",
                a(&ty)
            )),
        );
    }

    /// The locals `cond` proves are not `nil` when it is true, and when it is false
    /// (§5.7): `x != nil` and `x == nil` of a `T?` local or parameter, or `o.error != nil`
    /// and `o.error == nil` of a local outcome `o`, through `&&`, `||`, `!` and
    /// parentheses.
    fn nil_facts(sc: &Scope<'a>, cond: &Expr) -> (Vec<Narrowed<'a>>, Vec<Narrowed<'a>>) {
        match &strip_parens(cond).kind {
            ExprKind::Binary {
                op: op @ (BinaryOp::Eq | BinaryOp::Ne),
                lhs,
                rhs,
                ..
            } => {
                let other = match (is_nil(lhs), is_nil(rhs)) {
                    (false, true) => lhs,
                    (true, false) => rhs,
                    _ => return (Vec::new(), Vec::new()),
                };
                let facts: Vec<Narrowed<'a>> = match &strip_parens(other).kind {
                    ExprKind::Name(name) => sc
                        .local(name)
                        .filter(|local| local.ty.is_optional())
                        .map(|local| Narrowed {
                            name: local.name,
                            at: local.span,
                            live: true,
                            field: None,
                        })
                        .into_iter()
                        .collect(),
                    ExprKind::Field {
                        base,
                        member: Member::Name(field),
                    } => match &strip_parens(base).kind {
                        ExprKind::Name(name) => sc
                            .local_read(name)
                            .and_then(|ty| narrowing_field(&ty, &field.name))
                            .zip(sc.local(name))
                            .map(|(field, local)| Narrowed {
                                name: local.name,
                                at: local.span,
                                live: true,
                                field: Some(field),
                            })
                            .into_iter()
                            .collect(),
                        _ => Vec::new(),
                    },
                    _ => Vec::new(),
                };
                if *op == BinaryOp::Ne {
                    (facts, Vec::new())
                } else {
                    (Vec::new(), facts)
                }
            }
            ExprKind::Binary {
                op: BinaryOp::And,
                lhs,
                rhs,
                ..
            } => {
                let (mut then, _) = Self::nil_facts(sc, lhs);
                then.extend(Self::nil_facts(sc, rhs).0);
                (then, Vec::new())
            }
            ExprKind::Binary {
                op: BinaryOp::Or,
                lhs,
                rhs,
                ..
            } => {
                let (_, mut otherwise) = Self::nil_facts(sc, lhs);
                otherwise.extend(Self::nil_facts(sc, rhs).1);
                (Vec::new(), otherwise)
            }
            ExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } => {
                let (then, otherwise) = Self::nil_facts(sc, operand);
                (otherwise, then)
            }
            _ => (Vec::new(), Vec::new()),
        }
    }

    /// `x := nil` at `span`, for local `name`: `nil` gives a local no type (§5.7).
    fn untyped_nil(&mut self, sc: &Scope<'a>, name: &Ident, span: Span) {
        let x = &name.name;
        self.push(
            sc.file,
            Diagnostic::error(span, "nil has no type of its own").hint(format!(
                "{x} := takes its type from its value: start {x} from a T? (a T? parameter, a proc \
                 that returns T?, env.get(name), a map read m[k]), then check it with if {x} != nil {{ … }} \
                 or read it with {x} ?? …"
            )),
        );
    }

    /// `nil` where a plain `expected`, which is never nil, is wanted, with the note `why`
    /// gives (§5.7).
    fn nil_mismatch(&mut self, sc: &Scope<'a>, expr: &Expr, expected: &Type, why: Why<'_>) {
        let shown = self.shown_for(sc, &why);
        let wanted = shown
            .as_ref()
            .map_or(expected.to_string(), |s| s.text.clone());
        let mut diag = found_nil(expr.span, &wanted);
        if let Some(note) = self.why_note(sc, expected, &why) {
            diag = diag.note(note);
        }
        for note in shown.iter().flat_map(|s| &s.notes) {
            diag = diag.note(note);
        }
        // Shown through `Type::optional`, so a proc type that returns something reads
        // `(proc() -> bool)?`, not the `proc() -> bool?` that returns an optional (§5.1).
        let optional = shown.as_ref().map_or_else(
            || Type::optional(expected.clone()).to_string(),
            |s| s.optional.clone(),
        );
        let hint = match why {
            Why::Param { param, .. } if param.at.is_some() => {
                let p = &param.name;
                format!(
                    "declare {p}: {optional} to take nil, then check it with if {p} != nil {{ … }}"
                )
            }
            Why::Return { .. } => format!("declare the return type {optional} to return nil"),
            Why::Declared { what, .. } if is_identifier(&what) => format!(
                "{what} is {}: a local that may be nil starts from {} value",
                article(&wanted),
                article(&optional)
            ),
            Why::Declared { what, .. } => format!("make {what} {} to hold nil", article(&optional)),
            Why::Field { name, of, .. } => {
                format!(
                    "make field {name} of {of} {} to hold nil",
                    article(&optional)
                )
            }
            _ => only_optional_holds_nil(&wanted, &optional),
        };
        self.push(sc.file, diag.hint(hint));
    }

    /// Field `member` read off `base` at `base_span`, a `T?` of type `ty` that may be nil
    /// (§5.7); `local` is the local `base` is, or the narrowing field of one, when it is
    /// one bare. With `fallback`, the hint gives a `??` beside the check.
    fn nil_member(
        &mut self,
        sc: &Scope<'a>,
        base_span: Span,
        local: Option<&str>,
        ty: &Type,
        member: &Member,
        fallback: bool,
    ) {
        let field = member_key(member);
        let hint = if let (Some(x), true) = (local, fallback) {
            format!(
                "{x} may be nil: check it first with if {x} != nil {{ … {x}.{field} … }}, or give a fallback: ({x} ?? …).{field}"
            )
        } else if let Some(x) = local {
            format!("check it first: if {x} != nil {{ … {x}.{field} … }}")
        } else {
            let shown = snippet(self.text(sc.file, base_span));
            format!("copy it into a local and check that: x := {shown}, then if x != nil {{ … }}")
        };
        let span = Span::new(base_span.start, member_span(member).end);
        self.push(
            sc.file,
            Diagnostic::error(
                span,
                format!("cannot read .{field} of {}, which may be nil", a(ty)),
            )
            .hint(hint),
        );
    }

    /// `.ok` or `.error` read off `base` at `base_span`, a package's error `ty`, an `E` or
    /// `E?` (§5.4), which is the failure itself and has neither. `local` is the local `base`
    /// is, when it is one bare.
    fn retired_error_field(
        &mut self,
        sc: &Scope<'a>,
        base_span: Span,
        local: Option<&str>,
        ty: &Type,
        field: &Ident,
    ) {
        let hint = if let Type::Error(_) = ty {
            // An `E` is the failure itself: an `Err`'s, or one checked not nil.
            let x = snippet(self.text(sc.file, base_span));
            format!("it is the error itself: read {x}.message")
        } else {
            let (copy, x) = if let Some(x) = local {
                (String::new(), x)
            } else {
                let shown = snippet(self.text(sc.file, base_span));
                (
                    format!("copy it into a local, err := {shown}, then "),
                    "err",
                )
            };
            format!(
                "an optional error is nil or the error itself: {copy}test {x} != nil, and read \
                 {x}.message there"
            )
        };
        self.push(
            sc.file,
            Diagnostic::error(field.span, format!("{ty} has no field \"{}\"", field.name))
                .hint(hint),
        );
    }

    /// Field `field` read off `base` at `base_span`, a result `ty`, which has none
    /// (§5.4): its value is read with `match`, or with `ok(…) ??` where the error is dropped,
    /// and its error with `match`. What
    /// an agent call spent is read off the agent (§9.3).
    fn result_field(&mut self, sc: &Scope<'a>, base_span: Span, ty: &Type, field: &Ident) {
        let r = snippet(self.text(sc.file, base_span));
        // A result that gives nothing has nothing to read on `Ok`.
        let on_ok = match ty {
            Type::Result(value, _) if **value == Type::Nil => "Ok() => { }",
            // A `result[_, E]`'s value is never read, so `Ok(_)` is all it matches.
            Type::Result(value, _) if **value == Type::Discard => "Ok(_) => …",
            _ => "Ok(v) => …",
        };
        let discard = matches!(ty, Type::Result(value, _) if **value == Type::Discard);
        let arms = format!("match {r} {{ {on_ok}; Err(e) => … }}");
        let agent_call = matches!(
            ty,
            Type::Result(_, error) if matches!(
                **error,
                Type::Error(ErrorOf::Std(ns)) if agent::find(self.program.agents, ns).is_some()
            ) || matches!(**error, Type::Error(ErrorOf::Plugin { .. }))
        );
        let f = &field.name;
        let process = *ty == Type::process();
        let hint = match f.as_str() {
            // What a process gave is on both sides; why it failed, and its status, on `Err`.
            "stdout" | "stderr" | "duration" if process => format!(
                "read it off either side: match {r} {{ Ok(p) => … p.{f} …; Err(e) => … e.{f} … }}"
            ),
            "error" | "code" if process => format!(
                "the Err carries the failure: match {r} {{ Ok(p) => …; Err(e) => … e.{} … }}",
                if f == "code" { "code" } else { "message" }
            ),
            // Its value is never read, by `match` or by `ok(…)`: only its error is.
            "value" if discard => format!("read the error with match: {arms}"),
            "value" => format!(
                "read the value with match: {arms}, or drop the error where it shows: ok({r}) ?? …"
            ),
            "cost" | "turns" | "duration" if agent_call => {
                format!("read {f} off the agent, which sums its sends this run: <agent>.{f}")
            }
            _ => format!("read the error with match: {arms}"),
        };
        self.push(
            sc.file,
            Diagnostic::error(field.span, format!("{ty} has no field \"{}\"", field.name))
                .hint(hint),
        );
    }

    /// `.ok` read off `base` at `base_span`, an outcome `ty` (§13.8), whose failure is its
    /// `error`, nil when it worked.
    fn retired_ok_field(&mut self, sc: &Scope<'a>, base_span: Span, ty: &Type, field: &Ident) {
        let x = snippet(self.text(sc.file, base_span));
        self.push(
            sc.file,
            Diagnostic::error(field.span, format!("{ty} has no field \"ok\"")).hint(format!(
                "a failure is its error, nil when it worked: test {x}.error != nil, or \
                 {x}.error == nil for a success"
            )),
        );
    }

    /// `expr`, a field or index node, typed by `f`. The outermost node of a path (its
    /// run of fields, indexes and parentheses) reports the map keys read along it with
    /// a dot once, over the whole path, with a hint that writes them in brackets; the
    /// read is then of no type, so nothing after it is reported again.
    fn path(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        f: impl FnOnce(&mut Self, &mut Scope<'a>) -> Type,
    ) -> Type {
        if sc.key_dots.is_some() {
            return f(self, sc);
        }
        sc.key_dots = Some(Vec::new());
        let ty = f(self, sc);
        let dots = sc.key_dots.take().unwrap_or_default();
        if dots.is_empty() {
            return ty;
        }
        debug_assert!(
            dots.iter()
                .all(|(dot, _)| expr.span.start <= dot.start && dot.end <= expr.span.end),
            "a key read with a dot outside the path at {:?}",
            expr.span
        );
        let shown = bracketed(self.text(sc.file, expr.span), expr.span.start, &dots);
        self.push(sc.file, key_dot(expr.span, format!("write {shown}")));
        Type::Unknown
    }

    /// Runs `f` outside the path being typed, for what is not part of it: an index's
    /// key, a call's argument, an operand.
    fn unpathed<R>(
        &mut self,
        sc: &mut Scope<'a>,
        f: impl FnOnce(&mut Self, &mut Scope<'a>) -> R,
    ) -> R {
        let key_dots = sc.key_dots.take();
        let out = f(self, sc);
        sc.key_dots = key_dots;
        out
    }

    /// A field chain, `a.b.c`: its static part, a package's member or a std
    /// namespace's, then each field of the value. A map key is read with brackets, so a
    /// key read with a dot is noted for [`Checker::path`] to report.
    fn chain(&mut self, sc: &mut Scope<'a>, expr: &'a Expr) -> Type {
        let (root, members) = flatten(expr);
        let head = self.chain_head(sc, root, &members);
        // The bare local the first member is read off, for a nil check's hint.
        let local = match &root.kind {
            ExprKind::Name(name) if head.used == 0 && sc.local(name).is_some() => {
                Some(name.as_str())
            }
            _ => None,
        };
        // The base of the second member as a nil check names it, when the first reads
        // `error` off a local outcome `r`, which narrows as a local does (§5.7).
        let field_base = match (local, members.first()) {
            (Some(r), Some(&(Member::Name(m), _))) => {
                narrowing_field(&head.ty, &m.name).map(|field| format!("{r}.{field}"))
            }
            _ => None,
        };
        let bare = |i: usize| match i {
            0 => local,
            1 => field_base.as_deref(),
            _ => None,
        };
        let mut ty = head.ty;
        for (i, &(member, base)) in members.iter().enumerate().skip(head.used) {
            if let (Type::Result(..), Member::Name(name)) = (&ty, member) {
                self.result_field(sc, base, &ty, name);
                return Type::Unknown;
            }
            if let (Type::Error(_), Member::Name(name)) = (ty.non_nil(), member) {
                if matches!(name.name.as_str(), "ok" | "error") {
                    self.retired_error_field(sc, base, bare(i), &ty, name);
                    return Type::Unknown;
                }
            }
            if let (true, Member::Name(name)) = (failure_field(&ty), member) {
                if name.name == "ok" {
                    self.retired_ok_field(sc, base, &ty, name);
                    return Type::Unknown;
                }
            }
            if ty.is_optional() {
                // An error is read under its check, never in place of a fallback.
                let fallback = !matches!(ty.non_nil(), Type::Error(_));
                self.nil_member(sc, base, bare(i), &ty, member, fallback);
                return Type::Unknown;
            }
            let (mut next, key) = self.member(sc, &ty, member);
            // `o.error` under a check that it is not nil, of a local outcome `o`, whose
            // fields are read-only (§5.7).
            if let (0, Some(r), Member::Name(name)) = (i, local, member) {
                if narrowing_field(&ty, &name.name).is_some_and(|f| sc.field_narrowed(r, f)) {
                    next = next.non_nil().clone();
                }
            }
            if let (true, Member::Name(name)) = (key, member) {
                let dot = (
                    Span::new(base.end, name.span.end),
                    written_key(&ty, &name.name),
                );
                sc.key_dots
                    .as_mut()
                    .expect("a chain is typed in a path")
                    .push(dot);
                ty = next;
                continue;
            }
            ty = next;
        }
        ty
    }

    fn chain_head(
        &mut self,
        sc: &mut Scope<'a>,
        root: &'a Expr,
        members: &[(&'a Member, Span)],
    ) -> Head {
        let all = members.len();
        let ExprKind::Name(name) = &root.kind else {
            return Head::value(self.expr(sc, root, None, VALUE), 0);
        };
        if name == "_" {
            return Head::done(all);
        }
        if let Some(ty) = sc.local_read(name) {
            return Head::value(ty, 0);
        }
        // Undefined, which the resolver reports.
        let Some(target) = self.lookup(sc.file, name, root.span) else {
            return Head::done(all);
        };
        let (member, _) = members[0];
        let through = |m: &Member| Span::new(root.span.start, member_span(m).end);
        let resolved = self.resolved;
        match target {
            Target::Package(pkg) => {
                // A missing member is the resolver's.
                let Some(declared) = resolved.packages[pkg].names.get(&member_key(member)) else {
                    return Head::done(all);
                };
                // An alias of an enum names its members as the enum does (§5.12), one of a
                // plugin's enum too (§16.3).
                let (end_pkg, end) = resolved.enum_of(self.program, sc.file, pkg, declared.decl);
                match members.get(1) {
                    Some(&(next, _)) if matches!(end.value, DeclValue::Enum(_)) => {
                        let shown = through(member);
                        let ty = self.enum_member(sc, (end_pkg, end), declared.decl, shown, next);
                        Head::value(ty, 2)
                    }
                    Some(&(next, _)) => match self.plugin_enum_alias(sc.file, pkg, declared.decl) {
                        Some(of) => {
                            let ty = self.alias_enum_member(sc, &of, through(member), next);
                            Head::value(ty, 2)
                        }
                        None => Head::value(self.decl_value(sc, declared.decl, through(member)), 1),
                    },
                    None => Head::value(self.decl_value(sc, declared.decl, through(member)), 1),
                }
            }
            // `env.get` and `env.vars` are functions, read below.
            Target::Std("env") if !matches!(member, Member::Name(m) if stdlib::lookup(Some("env"), &m.name).is_some()) => {
                match member {
                    Member::Name(var) => {
                        self.push(sc.file, env_field(through(member), name, &var.name));
                        Head::done(all)
                    }
                    Member::Copy { span, .. } => {
                        let key = member_key(member);
                        self.no_member(sc, through(member), *span, "env", name, &key);
                        Head::done(all)
                    }
                }
            }
            Target::Std(ns) => {
                let key = member_key(member);
                // A member of an enum the package declares, `claude.Effort.High` (§5.2).
                if let (Some(ty), Some(&(next, _))) = (
                    collection::std_enum(ns, &key, self.program.agents),
                    members.get(1),
                ) {
                    let Type::Enum(e) = &ty else {
                        unreachable!("a std enum's type is an enum");
                    };
                    let value = member_key(next);
                    if e.has(&value) {
                        return Head::value(ty, 2);
                    }
                    let prefix = format!("{name}.{key}.");
                    let diag = no_member_of(member_span(next), &ty, e, &value, &prefix);
                    self.push(sc.file, diag);
                    return Head::value(Type::Unknown, 2);
                }
                // Not known at load, which the evaluator reports.
                if sc.site == Site::LoadTime {
                    return Head::done(all);
                }
                let function = stdlib::find(Some(ns), &key, self.program.agents);
                // `int.to_str` is also a value of a proc type (§8.1, §14.9).
                if let Some(sig) = function.as_ref().and_then(StdFn::proc_sig) {
                    // Known at run time only, so no default (§8.1); typed as itself, so nothing
                    // else is reported.
                    if sc.site == Site::Default {
                        let hint = run_time_default_hint(&format!("{name}.{key}"));
                        self.not_default(sc, through(member), hint);
                    }
                    return Head::value(Type::Proc(Arc::new(sig)), 1);
                }
                if function.is_some() {
                    self.push(
                        sc.file,
                        Diagnostic::error(through(member), format!("{name}.{key} is a function"))
                            .hint(format!("call it: {name}.{key}(…)")),
                    );
                } else {
                    self.no_member(sc, through(member), member_span(member), ns, name, &key);
                }
                Head::done(all)
            }
            Target::Plugin => {
                // A member of an enum the plugin declares, `tracker.Priority.Urgent` (§16.3),
                // at every site: its value is its name, known at load too.
                if let (Some(&(next, _)), Member::Name(first)) = (members.get(1), member) {
                    if let Some(e) = self.plugin_enum(sc.file, name, &first.name) {
                        let ty = Type::Enum(Arc::clone(&e));
                        let value = member_key(next);
                        if e.has(&value) {
                            return Head::value(ty, 2);
                        }
                        let prefix = format!("{name}.{}.", first.name);
                        let diag = no_member_of(member_span(next), &ty, &e, &value, &prefix);
                        self.push(sc.file, diag);
                        return Head::value(Type::Unknown, 2);
                    }
                }
                // Not known at load, which the evaluator reports.
                if let (Member::Name(member), false) = (member, sc.site == Site::LoadTime) {
                    self.plugin_value(sc, root, member);
                }
                Head::done(all)
            }
            Target::Unknown => Head::done(all),
            Target::Decl { pkg, decl } => {
                // An alias of an enum names its members as the enum does (§5.12), one of a
                // plugin's enum too (§16.3).
                let (end_pkg, end) = resolved.enum_of(self.program, sc.file, pkg, decl);
                if matches!(end.value, DeclValue::Enum(_)) {
                    Head::value(
                        self.enum_member(sc, (end_pkg, end), decl, root.span, member),
                        1,
                    )
                } else if let Some(of) = self.plugin_enum_alias(sc.file, pkg, decl) {
                    Head::value(self.alias_enum_member(sc, &of, root.span, member), 1)
                } else {
                    Head::value(self.expr(sc, root, None, VALUE), 0)
                }
            }
            Target::Prelude(_) | Target::BuiltinJail => {
                Head::value(self.expr(sc, root, None, VALUE), 0)
            }
        }
    }

    /// Reports `member`, read at `span` (the whole read at `whole`), as no member of
    /// the std package `ns`, which the file binds as `name`.
    fn no_member(
        &mut self,
        sc: &Scope<'a>,
        whole: Span,
        span: Span,
        ns: &str,
        name: &str,
        member: &str,
    ) {
        let agents = self.program.agents;
        let no_value = collection::no_value(whole, span, ns, name, member, agents);
        // A member the checker recognises is the error any misspelling there is, whose hint
        // writes the member it means.
        if let Some(new) = stdlib::renamed(ns, member) {
            let message = no_value.map_or_else(|| no_member_message(name, member), |d| d.message);
            return self.push(
                sc.file,
                Diagnostic::error(whole, message).hint(format!("write {name}.{new}")),
            );
        }
        if let Some(diagnostic) = no_value {
            return self.push(sc.file, diagnostic);
        }
        let members = stdlib::members(ns, agents);
        let hint = match nearest(member, &members) {
            Some(near) => format!("did you mean \"{near}\"?"),
            None if ns == "env" => format!("read a variable with {name}.get(\"NAME\")"),
            None => format!("its members are {}", and_list(&members)),
        };
        self.push(
            sc.file,
            Diagnostic::error(span, no_member_message(name, member)).hint(hint),
        );
    }

    /// Field `member` of a value of type `ty`, and whether it read a map key, which
    /// may be absent.
    fn member(&mut self, sc: &Scope<'a>, ty: &Type, member: &Member) -> (Type, bool) {
        let name = match member {
            Member::Name(name) => name,
            Member::Copy { .. } if matches!(ty, Type::Service | Type::Unknown) => {
                return (ty.clone(), false);
            }
            Member::Copy { .. } if *ty == Type::Never => return (Type::Unknown, false),
            Member::Copy { index, span } => {
                self.push(
                    sc.file,
                    Diagnostic::error(*span, format!(".{index} selects a service's instance copy"))
                        .note(format!("this is {}", a(ty)))
                        .hint(format!("drop .{index}")),
                );
                return (Type::Unknown, false);
            }
        };
        let field = name.name.as_str();
        let (found, fields): (Option<Type>, &[&str]) = match ty {
            Type::Unknown | Type::Never => return (Type::Unknown, false),
            Type::Handle {
                install,
                name: handle,
            } => {
                // An undeclared handle type is open.
                let Some(declared) = self
                    .opts
                    .schemas
                    .plugin(install)
                    .and_then(|schema| schema.handles.get(handle))
                else {
                    return (Type::Unknown, false);
                };
                if HANDLE_CORE.contains(&field) {
                    return (Type::String, false);
                }
                if let Some(found) = declared.fields.get(field) {
                    return (found.ty().unwrap_or(Type::Unknown), false);
                }
                let names: Vec<&str> = HANDLE_CORE
                    .into_iter()
                    .chain(declared.fields.keys().map(String::as_str))
                    .collect();
                self.push(sc.file, no_field(name.span, ty, field, &names));
                return (Type::Unknown, false);
            }
            Type::Map(_, value) => return ((**value).clone(), true),
            Type::Struct { .. } => {
                // A default is typed before it is read, whatever order the walk reached
                // the two structs in.
                if let Some((decl, _)) = self.struct_decl(ty) {
                    self.type_struct_defaults(decl);
                }
                let declared = self.struct_fields(ty).unwrap_or_default();
                if let Some((_, found, ..)) = declared.iter().find(|(name, ..)| *name == field) {
                    return (found.clone(), false);
                }
                let names: Vec<&str> = declared.iter().map(|(name, ..)| *name).collect();
                self.push(sc.file, no_field(name.span, ty, field, &names));
                return (Type::Unknown, false);
            }
            Type::PluginStruct { .. } => {
                // An undeclared struct is open.
                let Some(of) = self.plugin_struct(ty) else {
                    return (Type::Unknown, false);
                };
                if let Some(found) = of.field(field) {
                    return (found.ty.ty().unwrap_or(Type::Unknown), false);
                }
                let names: Vec<&str> = of.fields.iter().map(|f| f.name.as_str()).collect();
                self.push(sc.file, no_field(name.span, ty, field, &names));
                return (Type::Unknown, false);
            }
            // What worked carries no failure: that is its call's `Err` (§5.4).
            Type::ProcessResult if matches!(field, "ok" | "error" | "code" | "message") => {
                let read = if field == "code" { "code" } else { "message" };
                self.push(
                    sc.file,
                    Diagnostic::error(name.span, format!("{ty} has no field \"{field}\"")).hint(
                        format!(
                            "it is what worked: the failure is its call's Err, as in \
                             Err(e) => … e.{read} …"
                        ),
                    ),
                );
                return (Type::Unknown, false);
            }
            Type::Error(_)
            | Type::ProcessResult
            | Type::Run
            | Type::Outcome
            | Type::WebhookRequest
            | Type::HttpResponse
            | Type::FsStat => builtin_field(ty, field).unwrap_or((None, &[])),
            Type::Reply(_) if field == "value" => (Some(Type::String), &[]),
            Type::Reply(kind) => return self.plugin_reply_field(sc, ty, kind, name),
            Type::Service => ((field == "name").then_some(Type::String), &SERVICE_FIELDS),
            Type::Agent(kind, _) | Type::Session(kind, _) => {
                if let Some(found) = agent_field(kind, field) {
                    return (found, false);
                }
                self.push(
                    sc.file,
                    no_agent_field(name.span, ty, field, &agent_fields(kind)),
                );
                return (Type::Unknown, false);
            }
            _ => (None, &[]),
        };
        if let Some(found) = found {
            return (found, false);
        }
        let hint = type_param_hint(ty).unwrap_or_else(|| match nearest(field, fields) {
            Some(near) => format!("did you mean \"{near}\"?"),
            None if fields.is_empty() => {
                "a field is read off a struct, a handle, a map or an afkd value".to_owned()
            }
            None => format!("its fields are {}", and_list(fields)),
        });
        let diag =
            Diagnostic::error(name.span, format!("{ty} has no field \"{field}\"")).hint(hint);
        self.push(sc.file, diag);
        (Type::Unknown, false)
    }

    /// Field `name` of reply type `ty` of plugin worker `kind`, other than the `value` every
    /// reply has: of the type its manifest's `[[kind.reply]]` declares, or reported. A
    /// plugin with no schema is reported elsewhere, and its reply is open.
    fn plugin_reply_field(
        &mut self,
        sc: &Scope<'a>,
        ty: &Type,
        kind: &AgentKind,
        name: &Ident,
    ) -> (Type, bool) {
        let AgentKind::Plugin { install, kind, .. } = kind else {
            return (Type::Unknown, false);
        };
        let Some(declared) = self
            .opts
            .schemas
            .plugin(install)
            .and_then(|schema| schema.workers.get(kind))
        else {
            return (Type::Unknown, false);
        };
        let field = name.name.as_str();
        if let Some(found) = declared.reply.get(field) {
            return (found.ty().unwrap_or(Type::Unknown), false);
        }
        let names: Vec<&str> = ["value"]
            .into_iter()
            .chain(declared.reply.keys().map(String::as_str))
            .collect();
        self.push(sc.file, no_field(name.span, ty, field, &names));
        (Type::Unknown, false)
    }

    /// `base[index]`, read at `expr`: a map's key read is a `V?`, whatever the map is
    /// (§5.7), and so is a list's index read, a `T?` that is `nil` past either end (§3.6).
    /// A service's copy and a write's place are not reads: [`Checker::index_value`] types
    /// the plain item.
    fn index(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        base: &'a Expr,
        index: &'a Expr,
    ) -> Type {
        let root = match &base.kind {
            ExprKind::Name(name) if name != "_" && sc.local(name).is_none() => Some(name),
            _ => None,
        };
        if let Some(name) = root {
            match self.lookup(sc.file, name, base.span) {
                // Reported by the resolver or the loader.
                None | Some(Target::Package(_) | Target::Plugin | Target::Unknown) => {
                    self.unpathed(sc, |this, sc| this.expr(sc, index, None, VALUE));
                    return Type::Unknown;
                }
                // A variable is read with `env.get(name)` (§14.6): an index is the error any
                // namespace read as a value is, whose hint writes that call. The read it meant
                // is a `str?`, so nothing after it is reported again.
                Some(Target::Std("env")) => {
                    self.unpathed(sc, |this, sc| {
                        this.expect(sc, index, &Type::String, VALUE, Why::Plain)
                    });
                    let key = self.text(sc.file, index.span);
                    let agents = self.program.agents;
                    let message = collection::not_a_value(base.span, "env", name, agents).message;
                    self.push(
                        sc.file,
                        Diagnostic::error(expr.span, message)
                            .hint(format!("write {name}.get({key})")),
                    );
                    return Type::optional(Type::String);
                }
                Some(Target::Std(ns)) => {
                    let agents = self.program.agents;
                    self.push(
                        sc.file,
                        collection::not_a_value(base.span, ns, name, agents),
                    );
                    self.unpathed(sc, |this, sc| this.expr(sc, index, None, VALUE));
                    return Type::Unknown;
                }
                Some(Target::Decl { .. } | Target::Prelude(_) | Target::BuiltinJail) => {}
            }
        }
        let ty = self.expr(sc, base, None, VALUE);
        let item = self.index_value(sc, &ty, base, index);
        let written = matches!(ty, Type::List(_)) && self.mut_reads.contains(&(sc.file, expr.span));
        if matches!(ty, Type::Map(..)) || (matches!(ty, Type::List(_)) && !written) {
            return Type::optional(item);
        }
        item
    }

    /// `base[index]` on a value of type `ty`. The index is not part of the path `base`
    /// is in.
    fn index_value(
        &mut self,
        sc: &mut Scope<'a>,
        ty: &Type,
        base: &'a Expr,
        index: &'a Expr,
    ) -> Type {
        self.unpathed(sc, |this, sc| this.index_type(sc, ty, base, index))
    }

    /// [`Checker::index_value`] by `ty`.
    fn index_type(
        &mut self,
        sc: &mut Scope<'a>,
        ty: &Type,
        base: &'a Expr,
        index: &'a Expr,
    ) -> Type {
        match ty {
            Type::Unknown | Type::Never => {
                self.expr(sc, index, None, VALUE);
                Type::Unknown
            }
            Type::List(item) => {
                self.expect(sc, index, &Type::Int, VALUE, Why::Plain);
                (**item).clone()
            }
            Type::Map(key, value) => {
                self.map_key(sc, index, key, VALUE);
                (**value).clone()
            }
            Type::Service => {
                self.expect(sc, index, &Type::Int, VALUE, Why::Plain);
                Type::Service
            }
            Type::Optional(_) => {
                self.push(
                    sc.file,
                    Diagnostic::error(
                        base.span,
                        format!("cannot index {}, which may be nil", a(ty)),
                    )
                    .hint(self.nil_use_hint(sc, base)),
                );
                self.expr(sc, index, None, VALUE);
                Type::Unknown
            }
            other => {
                self.push(
                    sc.file,
                    Diagnostic::error(base.span, format!("cannot index {}", a(other)))
                        .hint("[…] indexes a list, a map or a service's copies"),
                );
                self.expr(sc, index, None, VALUE);
                Type::Unknown
            }
        }
    }

    /// A map's key, typed as `key_type`, the map's key type, so a member takes the map's
    /// enum (§5.2). A map whose key type is already reported takes any key.
    fn map_key(&mut self, sc: &mut Scope<'a>, key: &'a Expr, key_type: &Type, pos: Pos) {
        if *key_type == Type::Unknown {
            self.expr(sc, key, Some(&Type::Unknown), pos);
        } else {
            self.expect(sc, key, key_type, pos, Why::Plain);
        }
    }

    /// A call's return types: empty when it returns nothing. A member build gives its
    /// enum, with no type expected of it. A call typed `!` is noted, so a statement that is
    /// one ends its path.
    fn call(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        callee: &'a Expr,
        args: &'a [Arg],
        pos: Pos,
        expected: Option<&Type>,
    ) -> Vec<Type> {
        let rets = self.call_rets(sc, expr, callee, args, pos, expected);
        if rets == [Type::Never] {
            self.never_calls.insert((sc.file, expr.span));
        }
        rets
    }

    /// [`call`](Self::call)'s return types, checking the call.
    fn call_rets(
        &mut self,
        sc: &mut Scope<'a>,
        expr: &'a Expr,
        callee: &'a Expr,
        args: &'a [Arg],
        pos: Pos,
        expected: Option<&Type>,
    ) -> Vec<Type> {
        // The brackets of a function that takes a type, `json.decode[T](text)`, hold its type
        // (§3.7), and a proc's hold the types of its type parameters, `first[int](xs)`
        // (§8.7): the call is checked against the function or the proc, and a decode kept by
        // the whole callee, which the IR builder looks it up by.
        // The brackets of an asked call's callee, `ask critic[T](prompt)`, hold the call's
        // reply type (§9.3) when the resolver read them as one: the call is checked against
        // the agent or the session, and the bracket judged by `call_reply`.
        let whole = callee.span;
        let mut reply = None;
        let (callee, bracket) = match &callee.kind {
            ExprKind::Index { base, index }
                if self.std_callee(sc, base).is_some_and(|f| f.takes_a_type())
                    || self.named_proc(sc, base).is_some() =>
            {
                (&**base, Some(&**index))
            }
            ExprKind::Index { base, index }
                if self.asked.contains(&(sc.file, expr.span))
                    && ast::agent_callee(expr).is_none()
                    && self.resolved.type_args.contains_key(&(sc.file, index.span)) =>
            {
                reply = Some(&**index);
                (&**base, None)
            }
            _ => (callee, None),
        };
        if let Some(built) = self.member_callee(sc, callee, None) {
            self.stray_muts(sc, args);
            return vec![self.member_build(sc, expr, callee, built, args)];
        }
        // A member's name called where no enum, or none with it, is expected (§5.2).
        // A result is not built at load, which the site below reports.
        let at_load = !matches!(sc.site, Site::Code | Site::Setting);
        if let Some((word, span, margs)) = self
            .bare_member(sc, expr)
            .filter(|(word, ..)| !(at_load && parser::result_member(word).is_some()))
        {
            self.stray_muts(sc, args);
            return vec![self.stray_member(sc, span, word, margs, expected, None)];
        }
        // `inspect` writes a test's own value into its test (§3.8): anywhere else it is the one
        // error, and the load evaluator, which reports no other, stays silent.
        if self.is_inspect(sc, callee) && !matches!(sc.code, Code::Test) {
            self.push(
                sc.file,
                Diagnostic::error(callee.span, "inspect is only for tests")
                    .hint("call inspect in a test block"),
            );
            if sc.site != Site::Code {
                // Where a value goes, the one error is all there is to say.
                return vec![Type::Unknown];
            }
            self.stray_muts(sc, args);
            for arg in args {
                self.expr(sc, &arg.value, None, VALUE);
            }
            return Vec::new();
        }
        // A `test.*` call fakes what a test reaches (§19.6): anywhere but a test block it is
        // the one error, as `inspect`'s is.
        if let Some(f) = self
            .std_callee(sc, callee)
            .filter(|f| f.only_for_tests() && !matches!(sc.code, Code::Test))
        {
            self.push(
                sc.file,
                Diagnostic::error(callee.span, format!("test.{} is only for tests", f.name))
                    .hint("call it in a test block"),
            );
            // Where a value goes, the one error is all there is to say; in code the call is
            // still bound, so its arguments are typed against its parameters.
            if sc.site != Site::Code {
                return vec![Type::Unknown];
            }
        }
        match sc.site {
            // `env.get(…)` reads when it is evaluated, which in a constant or a default
            // is at load (§14.6).
            Site::LoadTime | Site::Default if self.is_env_get(sc, callee) => {}
            // A constant and a parameter's default call these at load, typed as in code, and a
            // constant a `fail(…)` fallback too.
            Site::LoadTime if sc.load_calls && self.load_callee(sc, callee) => {}
            Site::LoadTime
                if sc.load_calls && self.load_fallback_fails.contains(&(sc.file, expr.span)) => {}
            Site::Default if self.load_callee(sc, callee) => {}
            // A local proc is not bound at load, which the resolver reports.
            Site::Default if self.local_proc_callee(sc, callee) => return vec![Type::Unknown],
            // A std function that does not run at load, which the resolver reports.
            Site::Default if self.std_fn(sc, callee).is_some_and(|f| !f.at_load) => {
                return vec![Type::Unknown]
            }
            // Not known at load, which the evaluator reports; its arguments are not
            // looked at.
            Site::LoadTime => return vec![Type::Unknown],
            Site::Default => {
                self.not_default(sc, expr.span, DEFAULT_HINT);
                return vec![Type::Unknown];
            }
            Site::Code | Site::Setting => {}
        }
        if self.is_partial(sc, callee) {
            self.ask_of_no_agent(sc, expr);
            return vec![self.partial_call(sc, expr, args)];
        }
        if let Some(made) = self.made_agent(sc, expr) {
            self.ask_of_no_agent(sc, expr);
            self.stray_muts(sc, args);
            return self.misplaced_agent(sc, expr, made);
        }
        let retired = self.session_open(sc, callee, args);
        let mut agent = None;
        // A proc that takes type parameters, whose types the call gives it (§8.7).
        let mut generic = None;
        let found = self.callee(sc, callee);
        // An agent or a session runs only under an `ask`, and an `ask` stands only before
        // one (§7.3). The call is still bound and typed, so it raises the one error.
        match &found {
            Callee::Agent(_, _, what, _) if !self.asked.contains(&(sc.file, expr.span)) => {
                self.not_asked(sc, callee, args, *what);
            }
            Callee::Agent(..) | Callee::Open => {}
            _ => self.ask_of_no_agent(sc, expr),
        }
        let (sig, std, words) = match found {
            Callee::Proc(decl) => {
                self.called(sc, To::Node(Node::Proc(key(decl))));
                let mut sig = self.proc_sig(decl);
                if let Some(index) = bracket {
                    let (instance, types) = self.bracketed_sig(sc, decl, &sig, callee, index);
                    if !types.is_empty() {
                        self.record_generic_use(sc.file, whole, decl, &types);
                    }
                    sig = instance;
                }
                generic = (!decl.type_params().is_empty()).then_some(decl);
                if let Code::Slot {
                    slot: Some(slot),
                    runless: true,
                    ..
                } = *sc.code.around()
                {
                    let takes_run = sig
                        .params
                        .iter()
                        .any(|p| matches!(p.ty, ParamTy::Is(Type::Run)));
                    if takes_run {
                        self.run_outside_a_run(sc, callee, slot);
                        self.stray_muts(sc, args);
                        for arg in args {
                            self.expr(sc, &arg.value, None, VALUE);
                        }
                        return sig.rets.clone();
                    }
                }
                (sig, None, Words::Resolver)
            }
            Callee::Std(f) => {
                let words = match f.ns {
                    Some(_) => Words::Std,
                    None => Words::Resolver,
                };
                let built = Rc::clone(
                    self.std_sigs
                        .entry((f.ns, f.name))
                        .or_insert_with(|| Rc::new(f.signature())),
                );
                // The retired `session_open` took its key by position, which its error's
                // hint writes by name, so its arguments report nothing more, by position
                // or by name.
                let sig = if retired {
                    let mut sig = Signature::clone(&built);
                    let named = |name: &str| {
                        args.iter()
                            .any(|a| a.name.as_ref().is_some_and(|n| n.name == name))
                    };
                    for param in sig.params.iter_mut().filter(|p| !named(&p.name)) {
                        param.named_only = false;
                    }
                    Rc::new(sig)
                } else {
                    built
                };
                (sig, Some(f), words)
            }
            Callee::Action(sig, schema) => {
                self.defaulted_reads(sc, schema, args);
                (sig, None, Words::Action)
            }
            Callee::Value(sig) => {
                self.called(sc, To::AnyProc(Arc::clone(&sig)));
                (Rc::new(value_sig(&sig)), None, Words::Resolver)
            }
            Callee::Agent(sig, found, _, kind) => {
                self.agent_calls.insert((sc.file, callee.span));
                // The call's own reply type takes the place of the agent's, in the result.
                let shown = self.text(sc.file, callee.span);
                let named =
                    reply.and_then(|index| self.call_reply(sc.file, whole, index, &kind, shown));
                let sig = match named {
                    Some(ty) => {
                        let result =
                            Type::Result(Box::new(ty), Box::new(Type::Error(kind.error())));
                        Rc::new(call_sig(found.as_ref(), result, self.program.agents))
                    }
                    None => sig,
                };
                // A call with no `ask` is the one error already: it never runs, so it
                // is not judged for a jail.
                let asked = self.asked.contains(&(sc.file, expr.span));
                if let Some(owner) = Self::owner(sc).filter(|_| asked) {
                    self.agent_sends.push(AgentSend {
                        owner,
                        file: sc.file,
                        span: callee.span,
                        jailed: sc.jailed,
                    });
                }
                agent = found;
                (sig, None, Words::Send)
            }
            Callee::Open => {
                self.stray_muts(sc, args);
                for arg in args {
                    // An open call's member word is its plugin's to judge.
                    let open = self.bare_member(sc, &arg.value).is_some();
                    self.expr(sc, &arg.value, open.then_some(&Type::Unknown), VALUE);
                }
                return vec![Type::Unknown];
            }
        };
        // The brace literal of a fake's `Ok({ … })` or `Err({ … })` answer is the fields of
        // what it builds (§14.28).
        if let Some(f) = std.filter(StdFn::only_for_tests) {
            if let Some((ok, fields)) = Self::fake_answer_literal(args) {
                let ty = match (f.name, ok) {
                    ("fake_sh", false) => Some(Type::Error(ErrorOf::Process)),
                    ("fake_http", true) => Some(Type::HttpResponse),
                    ("fake_http", false) => Some(Type::Error(ErrorOf::Http)),
                    _ => None,
                };
                if let Some(ty) = ty {
                    self.fake_literals.insert((sc.file, fields.span), ty);
                }
            }
        }
        let shown = self.text(sc.file, callee.span);
        let bound = self.bind(sc, expr.span, &sig, args, shown, words);
        // What an `inspect` of a test is passed is typed, so the writer knows its members.
        if let Some(ty) = bound.typed.first().and_then(Option::as_ref) {
            if self.is_inspect(sc, callee) {
                let mut inspected = std::mem::take(&mut self.inspected);
                inspected.record((sc.file, expr.span), ty, &|ty| self.field_types_of(ty));
                self.inspected = inspected;
            }
        }
        // A setting a call to an agent sets for itself takes its key's rules (§9.3).
        if let Some(found) = &agent {
            for (param, arg) in sig.params.iter().zip(&bound.args).skip(1) {
                if let Some(arg) = arg {
                    self.agent_arg_rules(sc, found, &param.name, &arg.value);
                }
            }
        }
        let mut rets = sig.rets.clone();
        // A proc's type parameters are read off its arguments, or its local (§8.7).
        if !sig.vars.is_empty() {
            let types;
            (rets, types) = self.generic_rets(sc, &sig, &bound, whole, callee, expected);
            if let Some(decl) = generic {
                self.record_generic_use(sc.file, whole, decl, &types);
            }
        }
        if let Some(f) = &std {
            self.std_rules(sc, expr.span, f, &sig, &bound.args);
            // `sort`, `slice` and the rest give the type of the collection they are passed.
            if let Some(ty) = bound.collection.as_ref().and_then(|c| f.ret_from(c)) {
                rets = vec![ty];
            }
            // `ok(r)` of a `result[_, E]` reads a value that is never read.
            if let (true, Some(collection), Some(arg)) = (
                f.reads_ok_value(),
                bound.collection.as_ref(),
                bound.args.iter().flatten().next(),
            ) {
                if matches!(collection, Type::Result(value, _) if **value == Type::Discard) {
                    let r = snippet(self.text(sc.file, arg.value.span));
                    let hint = format!("write Ok(_): match {r} {{ Ok(_) => …; Err(e) => … }}");
                    self.never_read(sc.file, arg.value.span, collection, hint);
                    rets = vec![Type::Unknown];
                }
            }
            // A `list` function's procs fit the shapes its list fills in (§14.24).
            if f.higher() {
                rets = vec![self.higher_call(sc, f, &sig, &bound, shown)];
            }
        }
        // `json.decode` gives a result holding a value of the type its brackets name (§14.10).
        if std.as_ref().is_some_and(StdFn::takes_a_type) {
            let target = self.decode_type(sc.file, whole, callee.span, bracket, shown);
            if let Type::Result(value, _) = &mut rets[0] {
                **value = target;
            }
        } else if std.as_ref().is_some_and(StdFn::takes_json_data) {
            // `json.encode` writes the value it is passed in its type's shape (§14.10).
            let at = sig
                .params
                .iter()
                .position(|p| matches!(p.ty, ParamTy::JsonData));
            if let (Some(arg), Some(ty)) = (at.and_then(|i| bound.args[i]), &bound.follows) {
                self.encode_source(sc, callee.span, &arg.value, shown, ty);
            }
        } else if let [Type::Session(_, open)] = rets.as_mut_slice() {
            // A session replies with the type the agent it is opened on replies with (§9.5).
            if let Some(reply) = bound.follows {
                **open = reply;
            }
        } else if let Some(f) = std.filter(StdFn::returns_its_number) {
            // An empty `list[float]` sums to `0.0`, which the IR builder, having no types, is
            // told by the callee (§14.15).
            if f.name == "sum" && bound.follows == Some(Type::Float) {
                self.float_sums.insert((sc.file, callee.span));
            }
            rets = vec![bound.follows.unwrap_or(Type::Unknown)];
        }
        if sig.rets == [Type::Scope] && !pos.with_operand {
            self.push(
                sc.file,
                Diagnostic::error(expr.span, "an afkd.Scope is valid only directly after with")
                    .hint(format!(
                        "enter it: with {} {{ … }}",
                        self.text(sc.file, expr.span)
                    )),
            );
        }
        // A setting's or a default's call may run at load, and the IR builder takes what it
        // gives whole.
        if matches!(sc.site, Site::Setting | Site::Default) {
            let ty = rets.first().cloned().unwrap_or(Type::Unknown);
            self.record_load_call(sc.file, expr.span, ty);
        }
        rets
    }

    /// Records `declared` as the type of the local each call in `value`, the value of a local
    /// declared so, goes to, when its callee takes a type it is not given in brackets: a
    /// `json.decode` (§14.10) or a proc that takes type parameters (§8.7). Such a call is an
    /// operand of the `??` chain `value` is, the last aside, parentheses stripped, however
    /// the chain nests. `last` is whether `value` ends the chain.
    fn note_reads_into(&mut self, sc: &Scope<'a>, value: &Expr, declared: &Type, last: bool) {
        let value = strip_parens(value);
        match &value.kind {
            ExprKind::Binary {
                op: BinaryOp::Coalesce,
                lhs,
                rhs,
                ..
            } => {
                self.note_reads_into(sc, lhs, declared, false);
                self.note_reads_into(sc, rhs, declared, last);
            }
            // `ok(json.decode(text))` reads the declared type through the `ok`.
            ExprKind::Call { callee, args, .. }
                if args.len() == 1 && self.is_ok_call(sc, callee) =>
            {
                self.note_reads_into(sc, &args[0].value, declared, false);
            }
            ExprKind::Call { callee, .. }
                if !last
                    && (self
                        .std_callee(sc, callee)
                        .is_some_and(|f| f.takes_a_type())
                        || self.generic_proc(sc, callee).is_some()) =>
            {
                self.reads_into
                    .insert((sc.file, callee.span), declared.clone());
            }
            _ => {}
        }
    }

    /// Whether `callee` is `env.get`, through whatever name the file binds `std:env` as.
    fn is_env_get(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        self.std_callee(sc, callee)
            .is_some_and(|f| f.ns == Some("env") && f.name == "get")
    }

    /// The member a fake's `answer`, by position or by name, is written as, `Ok` (`true`) or
    /// `Err`, and the brace literal it is called with, parentheses stripped (§14.28).
    fn fake_answer_literal(args: &[Arg]) -> Option<(bool, &Expr)> {
        let answer = args
            .iter()
            .find(|arg| arg.name.as_ref().is_some_and(|n| n.name == "answer"))
            .or_else(|| args.iter().filter(|arg| arg.name.is_none()).nth(1))?;
        let ExprKind::Call { callee, args } = &strip_parens(&answer.value).kind else {
            return None;
        };
        let ExprKind::Name(name) = &callee.kind else {
            return None;
        };
        let [arg] = args.as_slice() else {
            return None;
        };
        let literal = strip_parens(&arg.value);
        let ok = parser::result_member(name)?;
        matches!(literal.kind, ExprKind::Map(_)).then_some((ok, literal))
    }

    /// The brace literal `entries`, at `span`, of a `test.fake_http` answer, typed as the
    /// `ty` it builds, a `net.Http_Response` or a `net.Http_Error` (§14.28): each key is one
    /// of its fields, set to a value of its type, and every field but `headers` is written.
    fn fake_http_literal(
        &mut self,
        sc: &mut Scope<'a>,
        span: Span,
        entries: &'a [MapEntry],
        ty: Type,
    ) -> Type {
        let fields: &[&str] = match ty {
            Type::HttpResponse => &HTTP_RESPONSE_FIELDS,
            _ => &ERROR_FIELDS,
        };
        // The fields a misspelt key is nearest to, which it stands for.
        let mut misspelt: HashSet<&str> = HashSet::new();
        let mut set: HashSet<&str> = HashSet::new();
        for entry in entries {
            let key = entry.key.name.as_str();
            let Some(want) = builtin_field(&ty, key).and_then(|(want, _)| want) else {
                misspelt.extend(nearest(key, fields));
                self.push(sc.file, no_field(entry.key.span, &ty, key, fields));
                self.expr(sc, &entry.value, None, VALUE);
                continue;
            };
            set.insert(key);
            self.expect(sc, &entry.value, &want, VALUE, Why::Plain);
        }
        let missing: Vec<&str> = fields
            .iter()
            .copied()
            .filter(|field| *field != "headers")
            .filter(|field| !set.contains(field) && !misspelt.contains(field))
            .collect();
        if !missing.is_empty() {
            let noun = if missing.len() == 1 {
                "field"
            } else {
                "fields"
            };
            let quoted: Vec<String> = missing.iter().map(|name| format!("\"{name}\"")).collect();
            let quoted: Vec<&str> = quoted.iter().map(String::as_str).collect();
            let written: Vec<String> = missing.iter().map(|name| format!("{name}: …")).collect();
            self.push(
                sc.file,
                Diagnostic::error(
                    span,
                    format!("{ty} is missing {noun} {}", and_list(&quoted)),
                )
                .hint(format!("add {} to the literal", written.join(", "))),
            );
        }
        ty
    }

    /// The brace literal `entries` of a fake's `Err({ … })` answer, typed as the
    /// `afkd.Process_Error` it builds (§14.28): each key is one of its fields a test sets,
    /// `code` an int and the rest text.
    fn fake_error(&mut self, sc: &mut Scope<'a>, entries: &'a [MapEntry]) -> Type {
        const FIELDS: [&str; 4] = ["code", "message", "stdout", "stderr"];
        for entry in entries {
            let ty = &Type::Error(ErrorOf::Process);
            if !FIELDS.contains(&entry.key.name.as_str()) {
                self.push(
                    sc.file,
                    no_field(entry.key.span, ty, &entry.key.name, &FIELDS),
                );
                self.expr(sc, &entry.value, None, VALUE);
                continue;
            }
            let want = if entry.key.name == "code" {
                Type::Int
            } else {
                Type::String
            };
            self.expect(sc, &entry.value, &want, VALUE, Why::Plain);
        }
        Type::Error(ErrorOf::Process)
    }

    /// Whether `callee` is the prelude's `inspect`, which a local of that name hides.
    fn is_inspect(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        let ExprKind::Name(name) = &callee.kind else {
            return false;
        };
        name == "inspect"
            && sc.local(name).is_none()
            && matches!(
                self.lookup(sc.file, name, callee.span),
                Some(Target::Prelude("inspect"))
            )
    }

    /// Whether `callee` is the prelude's `ok`, which a local of that name hides.
    fn is_ok_call(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        let ExprKind::Name(name) = &callee.kind else {
            return false;
        };
        name == "ok"
            && sc.local(name).is_none()
            && matches!(
                self.lookup(sc.file, name, callee.span),
                Some(Target::Prelude("ok"))
            )
    }

    /// Whether `callee` runs at load where a constant or a parameter's default calls it
    /// (§5.2): a top-level proc, by its name or through its package, or a std function that
    /// runs at load, `fail` excepted.
    fn load_callee(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        if let Some(f) = self.std_fn(sc, callee) {
            return f.at_load && !(f.ns.is_none() && f.name == "fail");
        }
        let (root, members) = flatten(callee);
        let ExprKind::Name(name) = &root.kind else {
            return false;
        };
        let decl = match (self.lookup(sc.file, name, root.span), members.as_slice()) {
            (Some(Target::Decl { decl, .. }), []) => decl,
            (Some(Target::Package(pkg)), [(member, _)]) => {
                let names = &self.resolved.packages[pkg].names;
                match names.get(&member_key(member)) {
                    Some(declared) => declared.decl,
                    None => return false,
                }
            }
            _ => return false,
        };
        matches!(decl.value, DeclValue::Proc(_)) && self.resolved.local(sc.file, decl).is_none()
    }

    /// Whether `callee` is a local proc, by its name: one a parameter's default cannot call,
    /// as it is not bound at load (§8.1).
    fn local_proc_callee(&self, sc: &Scope<'a>, callee: &Expr) -> bool {
        let ExprKind::Name(name) = &callee.kind else {
            return false;
        };
        let Some(Target::Decl { decl, .. }) = self.lookup(sc.file, name, callee.span) else {
            return false;
        };
        matches!(decl.value, DeclValue::Proc(_)) && self.resolved.local(sc.file, decl).is_some()
    }

    /// Reports `callee`, called with `args`, when it is a declared kind's `session_open`
    /// (§9.5), which the checker recognises as meaning `session`, and says whether it is: it
    /// is the error any value the package lacks is, its hint writes the call with `session`
    /// and `key=`, and [`callee`](Self::callee) types it as `session`.
    fn session_open(&mut self, sc: &Scope<'a>, callee: &Expr, args: &[Arg]) -> bool {
        let ExprKind::Field {
            base,
            member: Member::Name(member),
        } = &callee.kind
        else {
            return false;
        };
        let ExprKind::Name(name) = &base.kind else {
            return false;
        };
        if name == "_" || sc.local(name).is_some() {
            return false;
        }
        let Some(Target::Std(ns)) = self.lookup(sc.file, name, base.span) else {
            return false;
        };
        if stdlib::session_of(ns, &member.name, self.program.agents).is_none() {
            return false;
        }
        // A value over several lines is too long to write back in a hint.
        let text = |expr: &Expr| {
            let text = self.text(sc.file, expr.span);
            if text.contains('\n') {
                "…"
            } else {
                text
            }
        };
        let written: Vec<String> = args
            .iter()
            .enumerate()
            .map(|(i, arg)| match (&arg.name, i) {
                (Some(named), _) => format!("{}={}", named.name, text(&arg.value)),
                (None, 0) => text(&arg.value).to_owned(),
                (None, _) => format!("key={}", text(&arg.value)),
            })
            .collect();
        let bound = self.text(sc.file, base.span);
        let agents = self.program.agents;
        let message =
            collection::no_value(callee.span, member.span, ns, bound, &member.name, agents)
                .expect("an agent package declares no values, so session_open is none of them")
                .message;
        let diagnostic = Diagnostic::error(callee.span, message).hint(format!(
            "write {bound}.{}({})",
            stdlib::SESSION,
            written.join(", ")
        ));
        self.push(sc.file, diagnostic);
        true
    }

    /// The std function `callee` names, the prelude's by its name or a package's as
    /// [`std_callee`](Self::std_callee) finds it; looked at only, nothing reported. Called
    /// only at load, in a constant's or a setting's value or a parameter's default, where no
    /// local is visible (§5.2, §8.1), so a prelude word is the prelude's.
    fn std_fn(&self, sc: &Scope<'a>, callee: &Expr) -> Option<StdFn> {
        if let ExprKind::Name(name) = &callee.kind {
            return match self.lookup(sc.file, name, callee.span) {
                Some(Target::Prelude(p)) => stdlib::lookup(None, p).copied(),
                _ => None,
            };
        }
        self.std_callee(sc, callee)
    }

    /// The std function `callee` names through whatever name the file binds its package
    /// as, as [`callee`](Self::callee) finds it; looked at only, nothing reported.
    fn std_callee(&self, sc: &Scope<'a>, callee: &Expr) -> Option<StdFn> {
        let ExprKind::Field {
            base,
            member: Member::Name(member),
        } = &callee.kind
        else {
            return None;
        };
        let ExprKind::Name(name) = &base.kind else {
            return None;
        };
        if name == "_" || sc.local(name).is_some() {
            return None;
        }
        match self.lookup(sc.file, name, base.span) {
            Some(Target::Std(ns)) => stdlib::find(Some(ns), &member.name, self.program.agents),
            _ => None,
        }
    }

    /// Records a call that reaches `to`, for the agents the code it is in reaches (§9.4).
    fn called(&mut self, sc: &Scope<'a>, to: To) {
        if let Some(owner) = Self::owner(sc) {
            self.calls.push(Edge {
                from: owner,
                to,
                jailed: sc.jailed,
            });
        }
    }

    fn callee(&mut self, sc: &mut Scope<'a>, callee: &'a Expr) -> Callee<'a> {
        let (root, members) = flatten(callee);
        // A name that is not a local: what it names decides the callee.
        let target = match &root.kind {
            ExprKind::Name(name) if name != "_" && sc.local(name).is_none() => {
                Some(self.lookup(sc.file, name, root.span))
            }
            _ => None,
        };
        let resolved = self.resolved;
        if let Some(target) = target {
            match (target, members.as_slice()) {
                (Some(Target::Plugin), [(Member::Name(member), _)]) => {
                    return self.plugin_call(sc, root, member);
                }
                // Undefined, a failed import, or a package, plugin or std namespace
                // itself: the resolver's or the loader's.
                (None | Some(Target::Unknown | Target::Plugin), _)
                | (Some(Target::Package(_) | Target::Std(_)), []) => return Callee::Open,
                (Some(Target::Prelude(p)), []) => {
                    let f = stdlib::lookup(None, p).expect("every prelude function is typed");
                    return Callee::Std(*f);
                }
                // A prelude function read as a namespace, as an old `queue.set_capacity()`
                // writes it: the std function of that name is the fix.
                (Some(Target::Prelude(p)), [(Member::Name(member), _)]) => {
                    let std = resolved.files.get(&sc.file).map(|scope| &scope.std);
                    if let Some(hint) = std.and_then(|std| std_member_hint(&member.name, std)) {
                        self.push(
                            sc.file,
                            Diagnostic::error(
                                root.span,
                                format!("prelude function \"{p}\" is not a value"),
                            )
                            .hint(hint),
                        );
                        return Callee::Open;
                    }
                }
                (Some(Target::Decl { decl, .. }), []) => return self.decl_callee(sc, decl, callee),
                (Some(Target::Package(pkg)), [(member, _), rest @ ..]) if rest.len() <= 1 => {
                    let names = &resolved.packages[pkg].names;
                    match (names.get(&member_key(member)), rest) {
                        (Some(declared), []) => {
                            return self.decl_callee(sc, declared.decl, callee);
                        }
                        // A proc field of the package's struct constant, typed below (§5.3).
                        (Some(declared), [_])
                            if matches!(declared.decl.value, DeclValue::StructBody(_)) => {}
                        // Missing, which the resolver reports.
                        _ => return Callee::Open,
                    }
                }
                (Some(Target::Std(ns)), [(Member::Name(member), _)])
                    if ns != "env" || stdlib::lookup(Some(ns), &member.name).is_some() =>
                {
                    // The retired `session_open`, which `call` reports, is typed as `session`.
                    let agents = self.program.agents;
                    let name = match stdlib::session_of(ns, &member.name, agents) {
                        Some(session) => session.name,
                        None => &member.name,
                    };
                    return if let Some(f) = stdlib::find(Some(ns), name, agents) {
                        Callee::Std(f)
                    } else {
                        let name = self.text(sc.file, root.span);
                        self.no_member(sc, callee.span, member.span, ns, name, &member.name);
                        Callee::Open
                    };
                }
                _ => {}
            }
        }
        let ty = self.expr(sc, callee, None, VALUE);
        let shown = self.text(sc.file, callee.span);
        match ty {
            Type::Unknown | Type::Never => Callee::Open,
            Type::Agent(kind, reply) => self.agent_callee(&kind, *reply, Askable::Agent),
            Type::Session(kind, reply) => self.agent_callee(&kind, *reply, Askable::Session),
            Type::Proc(sig) => {
                self.value_calls.insert((sc.file, callee.span));
                Callee::Value(sig)
            }
            Type::Optional(ref inner)
                if matches!(**inner, Type::Proc(_) | Type::Agent(..) | Type::Session(..)) =>
            {
                self.push(
                    sc.file,
                    Diagnostic::error(
                        callee.span,
                        format!("cannot call {shown}, {}, which may be nil", a(&ty)),
                    )
                    .hint(self.nil_use_hint(sc, callee)),
                );
                Callee::Open
            }
            ty => {
                let what = match &callee.kind {
                    ExprKind::Name(name) if sc.local(name).is_some() => format!("local \"{name}\""),
                    _ => format!("\"{shown}\", {},", a(&ty)),
                };
                let hint = format!("remove the ( ) to read it: {shown}");
                self.not_callable(sc, callee.span, &what, hint)
            }
        }
    }

    /// The provider plugin `file` imports as `name`, when its manifest has a schema.
    fn plugin_of(&self, file: FileId, name: &str) -> Option<PluginOf<'a>> {
        let resolved = self.resolved;
        let (name, plugin) = resolved.files.get(&file)?.plugins.get_key_value(name)?;
        if plugin.shape != Some(PluginShape::Provider) {
            return None;
        }
        Some(PluginOf {
            name,
            install: &plugin.install,
            schema: self.opts.schemas.plugin(&plugin.install)?,
        })
    }

    /// What a call of member `member` of the plugin `root` names binds against (§16.3):
    /// an action or withable the manifest declares binds as declared (an action returning
    /// the `result` of the handle it names as `returns`, or `result[nil, <leaf>.Error]` when
    /// it names none, and a withable returning an `afkd.Scope`); any other member is
    /// reported. A plugin with no schema is open.
    fn plugin_call(&mut self, sc: &Scope<'a>, root: &'a Expr, member: &'a Ident) -> Callee<'a> {
        let ExprKind::Name(name) = &root.kind else {
            return Callee::Open;
        };
        let Some(plugin) = self.plugin_of(sc.file, name) else {
            return Callee::Open;
        };
        if let Some(call) = plugin.schema.actions.get(&member.name) {
            let error = Type::Error(ErrorOf::Plugin {
                install: plugin.install.to_owned(),
            });
            let made = call.returns.as_ref().map_or(Type::Nil, ParamType::ty);
            let ret = Type::Result(Box::new(made), Box::new(error));
            let leaf = pkgdoc::short_of(plugin.install);
            let written = pkgdoc::action_signature(leaf, &member.name, call);
            return Callee::Action(Rc::new(plugin_sig(call, ret, written)), call);
        }
        if let Some(call) = plugin.schema.withables.get(&member.name) {
            let leaf = pkgdoc::short_of(plugin.install);
            let written = pkgdoc::withable_signature(leaf, &member.name, call);
            return Callee::Action(Rc::new(plugin_sig(call, Type::Scope, written)), call);
        }
        if member.name == stdlib::SESSION && !plugin.schema.workers.is_empty() {
            self.no_sessions(sc, root, plugin, member);
        } else {
            self.no_plugin_member(sc, root, plugin, member, Use::Call);
        }
        Callee::Open
    }

    /// Reports `<leaf>.session(…)` on `plugin`, which declares worker kinds: no
    /// plugin worker kind supports sessions yet (§9.5).
    fn no_sessions(&mut self, sc: &Scope<'a>, root: &Expr, plugin: PluginOf<'a>, member: &Ident) {
        let name = plugin.name;
        let kinds: Vec<&str> = plugin.schema.workers.keys().map(String::as_str).collect();
        let declared = match kinds.as_slice() {
            [one] => format!("its worker kind {one} declares"),
            all => format!("its worker kinds {} declare", and_list(all)),
        };
        self.push(
            sc.file,
            Diagnostic::error(
                Span::new(root.span.start, member.span.end),
                format!("plugin {name} has no sessions"),
            )
            .note(format!("{declared} no session support"))
            .hint("call the agent itself: <agent>(prompt), which its session setting governs"),
        );
    }

    /// Notes each argument of a call of the action or withable `schema` that reads a plugin's
    /// member and fills a parameter with a manifest `default`, so its report can say to leave
    /// the argument out (§16.3). A positional argument fills the next parameter that is
    /// not named-only, a named one the parameter it names.
    fn defaulted_reads(&mut self, sc: &Scope<'a>, schema: &CallSchema, args: &[Arg]) {
        let mut positional = schema.params.iter().filter(|param| !param.named_only);
        for arg in args {
            let param = match &arg.name {
                Some(name) => schema.params.iter().find(|param| param.name == name.name),
                None => positional.next(),
            };
            let Some(param) = param else {
                continue;
            };
            let value = strip_parens(&arg.value);
            let ExprKind::Field {
                base,
                member: Member::Name(_),
            } = &value.kind
            else {
                continue;
            };
            let (ExprKind::Name(name), Some(default)) = (&base.kind, &param.default) else {
                continue;
            };
            if sc.local(name).is_some() {
                continue;
            }
            let shown = match (&param.ty, default) {
                (
                    ParamType::Value(ValueType::Enum(_) | ValueType::DeclaredEnum(_)),
                    Value::Str(word),
                ) => word.clone(),
                (_, default) => default.to_string(),
            };
            self.defaulted_reads
                .insert((sc.file, value.span), (param.name.clone(), shown));
        }
    }

    /// Member `member` of the provider plugin `root`, read as a value: a plugin exposes
    /// no values (§16.3), so it is reported, with its role when the manifest declares the
    /// name otherwise.
    fn plugin_value(&mut self, sc: &Scope<'a>, root: &'a Expr, member: &'a Ident) {
        let ExprKind::Name(name) = &root.kind else {
            return;
        };
        let resolved = self.resolved;
        let Some((name, plugin)) = resolved
            .files
            .get(&sc.file)
            .and_then(|file| file.plugins.get_key_value(name))
        else {
            return;
        };
        if plugin.shape != Some(PluginShape::Provider) {
            return;
        }
        match self.plugin_of(sc.file, name) {
            Some(plugin) => self.no_plugin_member(sc, root, plugin, member, Use::Value),
            None => self.no_value(sc, root, name, member),
        }
    }

    /// Reports `<name>.<member>`, read off `root`: no value, as a plugin exposes none.
    fn no_value(&mut self, sc: &Scope<'a>, root: &Expr, name: &str, member: &Ident) {
        let span = Span::new(root.span.start, member.span.end);
        let defaulted = self
            .defaulted_reads
            .get(&(sc.file, span))
            .map(|(param, default)| (param.as_str(), default.as_str()));
        let diag = no_plugin_value(span, name, &member.name, defaulted);
        self.push(sc.file, diag);
    }

    /// Reports member `member` of `plugin`, read off `root` and used as `used`, which its
    /// manifest declares as no such member: one of another role, or none.
    fn no_plugin_member(
        &mut self,
        sc: &Scope<'a>,
        root: &Expr,
        plugin: PluginOf<'a>,
        member: &Ident,
        used: Use,
    ) {
        let PluginOf {
            name,
            install,
            schema,
        } = plugin;
        let m = member.name.as_str();
        let wanted = match used {
            Use::Call => "an action",
            Use::Value => "a value",
        };
        let main = schema.main.as_deref() == Some(m);
        let kind = |role: DefKind| {
            format!(
                "write {}",
                kind_written(role, KindForm::Call, name, (!main).then_some(m))
            )
        };
        let role = if schema.actions.contains_key(m) {
            Some(("an action", format!("call it: {name}.{m}(…)")))
        } else if schema.withables.contains_key(m) {
            Some(("a withable", format!("call it: {name}.{m}(…)")))
        } else if schema.triggers.contains_key(m) {
            Some(("a trigger kind", kind(DefKind::Service)))
        } else if schema.workers.contains_key(m) {
            Some(("a worker kind", kind(DefKind::Agent)))
        } else if schema.handles.contains_key(m) {
            Some(("a handle type", format!("use it as a type: {name}.{m}")))
        } else {
            plugin_type_role(name, m, schema)
        };
        let diag = match role {
            Some((role, hint)) => Diagnostic::error(
                Span::new(root.span.start, member.span.end),
                format!("{name}.{m} is {role} of plugin {name}, not {wanted}"),
            )
            .hint(hint),
            None if matches!(used, Use::Value) => return self.no_value(sc, root, name, member),
            None => {
                let names: Vec<String> = schema
                    .actions
                    .keys()
                    .chain(schema.withables.keys())
                    .cloned()
                    .collect();
                let spellings: Vec<&str> = names.iter().map(String::as_str).collect();
                let hint = match nearest(m, &spellings) {
                    Some(near) => format!("did you mean \"{near}\"?"),
                    None if names.is_empty() => format!("plugin {install} declares no actions"),
                    None => format!("its actions are {}", or_list(&names)),
                };
                Diagnostic::error(member.span, format!("plugin {name} has no action \"{m}\""))
                    .hint(hint)
            }
        };
        self.push(sc.file, diag);
    }

    /// Checks what the resolver leaves to the checker in type `ty`, written in `file`: a
    /// provider's handle type its manifest lacks (§5.9, §16.4), a map's key type (§5.1) and
    /// a written reply type (§9.3).
    fn written_type_faults(&mut self, file: FileId, ty: &ast::Type) {
        self.plugin_types(file, ty);
        self.map_keys(file, ty);
        self.struct_types(file, ty);
        self.reply_types(file, ty);
    }

    /// Each handle type `ty`, written in `file`, names: a provider plugin's that its
    /// manifest does not declare is reported (§5.9, §16.4).
    fn plugin_types(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            ast::TypeKind::List(item) | ast::TypeKind::Optional(item) => {
                self.plugin_types(file, item);
            }
            ast::TypeKind::Map(one, other) | ast::TypeKind::Result(one, other) => {
                self.plugin_types(file, one);
                self.plugin_types(file, other);
            }
            ast::TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.plugin_types(file, ty);
                }
            }
            ast::TypeKind::Named(name) => self.plugin_type_name(file, name),
            ast::TypeKind::Applied { name, args } => {
                self.plugin_type_name(file, name);
                for arg in args {
                    self.plugin_types(file, arg);
                }
            }
            _ => {}
        }
    }

    /// Reports each map in type `ty`, written in `file`, keyed by a type other than `str` or
    /// an enum whose members carry no values (§5.1): a key is a name at run time, which only
    /// such an enum's value is.
    fn map_keys(&mut self, file: FileId, ty: &ast::Type) {
        match &ty.kind {
            ast::TypeKind::Map(key, value) => {
                let keyed = self.written_type(file, key);
                let keys = match &keyed {
                    Type::String | Type::Unknown => true,
                    Type::Enum(e) => !e.carries,
                    _ => false,
                };
                if !keys {
                    let written = snippet(self.text(file, value.span));
                    let diag = Diagnostic::error(key.span, format!("{keyed} cannot key a map"))
                        .hint(format!(
                            "a map is keyed by str or by an enum whose members carry no \
                             values, as in map[str, {written}]"
                        ));
                    self.push(file, diag);
                }
                self.map_keys(file, value);
            }
            ast::TypeKind::List(item) | ast::TypeKind::Optional(item) => self.map_keys(file, item),
            ast::TypeKind::Result(value, error) => {
                self.map_keys(file, value);
                self.map_keys(file, error);
            }
            ast::TypeKind::Proc(sig) => {
                let params = sig.params.iter().filter_map(|p| p.ty.as_ref());
                for ty in params.chain(&sig.rets) {
                    self.map_keys(file, ty);
                }
            }
            ast::TypeKind::Applied { args, .. } => {
                for arg in args {
                    self.map_keys(file, arg);
                }
            }
            _ => {}
        }
    }

    /// Reports handle type `name`, written in `file`, when it is a provider plugin's that
    /// its manifest does not declare (§5.9, §16.4).
    fn plugin_type_name(&mut self, file: FileId, name: &QName) {
        let [plugin, handle] = name.segments.as_slice() else {
            return;
        };
        let Some(PluginOf {
            name: leaf,
            install,
            schema,
        }) = self.plugin_of(file, &plugin.name)
        else {
            return;
        };
        // afkd provides every provider's error type (§16.3), each of its worker kinds'
        // agent type, and the reply type of one that declares reply fields (§9.3).
        let workers: Vec<String> = worker_types(install, schema)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        if handle.name == "Error"
            || schema.handles.contains_key(&handle.name)
            || schema.enums.contains_key(&handle.name)
            || schema.structs.contains_key(&handle.name)
            || workers.contains(&handle.name)
        {
            return;
        }
        let names: Vec<&str> = schema
            .handles
            .keys()
            .chain(schema.enums.keys())
            .chain(schema.structs.keys())
            .chain(&workers)
            .map(String::as_str)
            .collect();
        let written = |names: &mut dyn Iterator<Item = &String>| -> Vec<String> {
            names.map(|n| format!("{leaf}.{n}")).collect()
        };
        let handles = written(&mut schema.handles.keys());
        let agents = written(&mut workers.iter());
        // A plugin that declares types of its own lists each kind of type it declares.
        let own_types = !schema.enums.is_empty() || !schema.structs.is_empty();
        let hint = match nearest(&handle.name, &names) {
            Some(near) => format!("did you mean \"{leaf}.{near}\"?"),
            None if own_types => {
                let kinds = [
                    ("handle types", handles),
                    ("enums", written(&mut schema.enums.keys())),
                    ("structs", written(&mut schema.structs.keys())),
                    ("worker kinds' types", agents),
                ];
                let listed: Vec<String> = kinds
                    .iter()
                    .filter(|(_, names)| !names.is_empty())
                    .enumerate()
                    .map(|(i, (kind, names))| {
                        let verb = if i == 0 { " are" } else { "" };
                        format!("its {kind}{verb} {}", or_list(names))
                    })
                    .collect();
                let listed: Vec<&str> = listed.iter().map(String::as_str).collect();
                match listed.as_slice() {
                    [one] => (*one).to_owned(),
                    [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
                    [] => String::new(),
                }
            }
            None if names.is_empty() => {
                format!("plugin {install} declares no handle types")
            }
            None if agents.is_empty() => {
                format!("its handle types are {}", or_list(&handles))
            }
            None if handles.is_empty() => {
                format!("its worker kinds' types are {}", or_list(&agents))
            }
            None => format!(
                "its handle types are {}, and its worker kinds' types {}",
                or_list(&handles),
                or_list(&agents)
            ),
        };
        let what = if own_types { "type" } else { "handle type" };
        self.push(
            file,
            Diagnostic::error(
                name.span,
                format!("plugin {leaf} has no {what} \"{}\"", handle.name),
            )
            .hint(hint),
        );
    }

    /// Reports a proc taking an `afkd.Run`, called at `callee` in runless slot `slot` or named
    /// there as its code (reference §10.3).
    fn run_outside_a_run(&mut self, sc: &Scope<'a>, callee: &'a Expr, slot: usize) {
        let shown = self.text(sc.file, callee.span);
        let key = &self.slots[slot].key;
        let diag = Diagnostic::error(
            callee.span,
            format!("proc \"{shown}\" takes an afkd.Run, and {key} has no run"),
        )
        .note(
            "on_start, on_stop and a hook run before the run, such as on_claim, are not \
             part of any run (reference §10.3)",
        )
        .hint("call it from a run slot, such as on_run");
        self.push(sc.file, diag);
    }

    /// Reports a call to an agent or a session, with `callee` and `args`, that stands under no
    /// `ask` (§7.3). The hint writes the call with `ask`, each part as written and settings as
    /// `name=value`, a piped first argument in first place, and a part over several lines as
    /// `…`.
    fn not_asked(&mut self, sc: &Scope<'a>, callee: &Expr, args: &[Arg], what: Askable) {
        let shown = self.text(sc.file, callee.span);
        let kind = what.noun();
        let parts: Vec<String> = args
            .iter()
            .map(|arg| {
                let value = as_written(self.text(sc.file, arg.value.span));
                match &arg.name {
                    Some(name) => format!("{}={value}", name.name),
                    None => value.to_owned(),
                }
            })
            .collect();
        // A callee with a call in its field or index chain, `pick()("go")` or
        // `crew().critic(p)`, is parenthesised, as `ask` binds to the first argument list it
        // reads.
        let mut base = callee;
        let has_call = loop {
            match &base.kind {
                ExprKind::Call { .. } => break true,
                ExprKind::Field { base: next, .. } | ExprKind::Index { base: next, .. } => {
                    base = next;
                }
                _ => break false,
            }
        };
        let head = if has_call {
            format!("({})", as_written(shown))
        } else {
            as_written(shown).to_owned()
        };
        let hint = format!("ask {head}({})", parts.join(", "));
        self.push(
            sc.file,
            Diagnostic::error(callee.span, format!("{shown} is {kind}, call it with ask"))
                .hint(hint),
        );
    }

    /// Reports `call`, an `ask`'s operand that is a call to no agent and no session (§7.3):
    /// its hint writes the call without the `ask`. A call under no `ask` is no concern of it.
    fn ask_of_no_agent(&mut self, sc: &Scope<'a>, call: &Expr) {
        if self.asked.contains(&(sc.file, call.span)) {
            let shown = as_written(self.text(sc.file, call.span));
            self.push(sc.file, ask_takes_a_call(call.span, shown));
        }
    }

    /// The callee of a call to an agent or a session of `kind` that replies with `reply`
    /// (§9.3).
    fn agent_callee(&self, kind: &AgentKind, reply: Type, what: Askable) -> Callee<'a> {
        let found = self.agent_kind_found(kind);
        let reply = agent_result(kind, reply, found.as_ref());
        let sig = call_sig(found.as_ref(), reply, self.program.agents);
        Callee::Agent(Rc::new(sig), found, what, kind.clone())
    }

    fn decl_callee(
        &mut self,
        sc: &mut Scope<'a>,
        decl: &'a ast::Decl,
        callee: &'a Expr,
    ) -> Callee<'a> {
        let shown = self.text(sc.file, callee.span);
        match &decl.value {
            DeclValue::Proc(_) => Callee::Proc(decl),
            // Typed as the value it is, so the call counts as a use of the agent (§9.6).
            DeclValue::Def(def) if def.kind == DefKind::Agent => {
                match self.expr(sc, callee, None, VALUE) {
                    Type::Agent(kind, reply) => self.agent_callee(&kind, *reply, Askable::Agent),
                    _ => Callee::Open,
                }
            }
            DeclValue::Def(def) => self.not_callable(
                sc,
                callee.span,
                &format!("{} \"{shown}\"", def.kind.as_str()),
                format!("remove the ( ) to read it: {shown}"),
            ),
            DeclValue::Const(_) => match self.const_type(decl) {
                // A constant that holds a proc (§8.1).
                Type::Proc(sig) => {
                    self.value_calls.insert((sc.file, callee.span));
                    Callee::Value(sig)
                }
                _ => self.not_callable(
                    sc,
                    callee.span,
                    &format!("constant \"{shown}\""),
                    format!("remove the ( ) to read it: {shown}"),
                ),
            },
            DeclValue::Struct(_) => self.not_callable(
                sc,
                callee.span,
                &format!("struct \"{shown}\""),
                format!("build one with a literal: {shown}{{ … }}"),
            ),
            DeclValue::StructBody(body) => {
                // A struct's body is a constant, as its literal makes; the header is read in
                // the declaration's own file. A header that names no struct is reported by
                // the resolver, once.
                let header = self
                    .sites
                    .get(&key(decl))
                    .map(|site| self.resolved.struct_body(self.program, site.file, body));
                if header == Some(BodyHeader::NotStruct) {
                    Callee::Open
                } else {
                    self.not_callable(
                        sc,
                        callee.span,
                        &format!("constant \"{shown}\""),
                        format!("remove the ( ) to read it: {shown}"),
                    )
                }
            }
            DeclValue::Enum(decl) => {
                let first = decl
                    .members
                    .first()
                    .map_or("member", |m| m.name.name.as_str());
                self.not_callable(
                    sc,
                    callee.span,
                    &format!("enum \"{shown}\""),
                    format!("write one of its members: {shown}.{first}"),
                )
            }
            DeclValue::Alias(_) => self.not_callable(
                sc,
                callee.span,
                &format!("type alias \"{shown}\""),
                format!("declare a parameter of type {shown} and call that"),
            ),
        }
    }

    fn not_callable(&mut self, sc: &Scope<'a>, span: Span, what: &str, hint: String) -> Callee<'a> {
        self.push(sc.file, not_callable_error(span, what, hint));
        Callee::Open
    }

    /// Binds `args` to `sig`'s parameters (§6.6, §8.1) and checks each against its
    /// type.
    fn bind(
        &mut self,
        sc: &mut Scope<'a>,
        span: Span,
        sig: &Signature,
        args: &'a [Arg],
        shown: &str,
        words: Words,
    ) -> Bound<'a> {
        let params = &sig.params;
        let spellings: Vec<&str> = params.iter().map(|p| p.name.as_str()).collect();
        let mut bound: Vec<Option<&'a Arg>> = vec![None; params.len()];
        let positional: Vec<usize> = (0..params.len())
            .filter(|&i| !params[i].named_only)
            .collect();
        let (mut next, mut named) = (0, false);
        // The parameters a misspelt name is nearest to, which it stands for.
        let mut misspelt: HashSet<usize> = HashSet::new();
        // `list.contains`'s list (§6.7): its item type, which the item is typed against, or
        // the empty `[ ]` that takes its item type from the item. Only a signature with an
        // item or a second list typed from the first (`list.push`, `list.concat`) defers its
        // `[ ]`.
        let mut item: Option<Type> = None;
        // `map.has_key`'s and `map.delete`'s map (§6.7): its key type, which the key is typed
        // against, so a member key takes the map's enum.
        let mut key: Option<Type> = None;
        let mut deferred: Option<&'a Arg> = None;
        let defers_list = params
            .iter()
            .any(|p| matches!(p.ty, ParamTy::Item | ParamTy::Added | ParamTy::Joined));
        let mut follows: Option<Type> = None;
        let mut collection: Option<Type> = None;
        let mut arg_types: Vec<Option<Type>> = vec![None; params.len()];
        let mut procs: Vec<(usize, Type)> = Vec::new();
        let mut generic: Vec<(usize, &'a ast::Decl)> = Vec::new();
        let mut inline: Vec<(usize, &'a Expr)> = Vec::new();
        let mut held: Vec<(usize, &'a Expr, Pos)> = Vec::new();
        // A proc's type parameters, each read once from the first argument that gives it
        // (§8.7).
        let mut reading = sig.vars.first().map(|var| Reading {
            owner: var.owner,
            types: vec![None; sig.vars.len()],
        });
        // The arguments passed `mut` to a `mut` parameter.
        let mut places: Vec<&'a Arg> = Vec::new();
        for (at, arg) in args.iter().enumerate() {
            let slot = match &arg.name {
                None => {
                    if named {
                        let diag = Diagnostic::error(
                            arg.span,
                            "a positional argument cannot follow a named one",
                        )
                        .hint("pass positional arguments first");
                        self.push(sc.file, signed(diag, sig));
                    }
                    // Still bound where it can be, so its parameter is not reported
                    // missing as well.
                    let slot = positional
                        .get(next)
                        .copied()
                        .filter(|&i| bound[i].is_none());
                    next += 1;
                    if slot.is_none() {
                        if named {
                            self.unbound_arg(sc, arg, words);
                            continue;
                        }
                        let named_only: Vec<&SigParam> = params
                            .iter()
                            .zip(&bound)
                            .filter(|(p, b)| p.named_only && b.is_none())
                            .map(|(p, _)| p)
                            .collect();
                        // Type the value first, so the report names the parameter it fits.
                        let ty = match empty_collection(&arg.value) {
                            // Type an empty `[ ]` or `{ }` against the parameter that takes a
                            // collection of its kind, so it is not reported as untyped too.
                            Some(kind) => {
                                let takes = named_only
                                    .iter()
                                    .map(|p| p.ty.ty())
                                    .find(|t| kind.fits(t))
                                    .unwrap_or(Type::Unknown);
                                let pos = Pos {
                                    bare_word: words.note(None),
                                    ..VALUE
                                };
                                self.expr(sc, &arg.value, Some(&takes), pos);
                                kind
                            }
                            None => self.unbound_arg(sc, arg, words),
                        };
                        let value = self.text(sc.file, arg.value.span);
                        let member = self.bare_member(sc, &arg.value).map(|(word, ..)| word);
                        let diag = past_positional(
                            arg,
                            member,
                            value,
                            &ty,
                            shown,
                            &named_only,
                            positional.len(),
                        );
                        self.push(sc.file, signed(diag, sig));
                        continue;
                    }
                    slot
                }
                Some(name) => match params.iter().position(|p| p.name == name.name) {
                    None => {
                        named = true;
                        // An agent's own tools under a name the call does not take (§9.1):
                        // a list of them is written into the parameter that takes it.
                        let moved = AGENT_TOOLS_MOVED.iter().find(|(from, to)| {
                            words == Words::Agent && *from == name.name && spellings.contains(to)
                        });
                        if let Some(&(from, to)) = moved {
                            let strings = Type::List(Box::new(Type::String));
                            let empty = empty_collection(&arg.value).is_some();
                            let ty = if empty {
                                self.expr(sc, &arg.value, Some(&strings), VALUE)
                            } else {
                                self.unbound_arg(sc, arg, words)
                            };
                            // An empty `~tools` names no tool of its own (§9.8).
                            let diag = if ty == strings && !(empty && from == TOOLS) {
                                let text = self.text(sc.file, arg.value.span);
                                let value = if text.contains('\n') { "[ … ]" } else { text };
                                let message = if from == TOOLS {
                                    TOOLS_GO_IN_ALLOW.to_owned()
                                } else {
                                    format!("{shown} has no parameter \"{from}\"")
                                };
                                let diag = Diagnostic::error(name.span, message)
                                    .hint(format!("write {to}={value}"));
                                if from == TOOLS {
                                    diag
                                } else {
                                    signed(diag, sig)
                                }
                            } else if from == TOOLS {
                                takes_no_tools(
                                    shown,
                                    name.span,
                                    self.program.agents,
                                    KindForm::Call,
                                )
                            } else {
                                signed(no_parameter(sig, shown, name, None, &spellings), sig)
                            };
                            self.push(sc.file, diag);
                            continue;
                        }
                        // A plugin kind's agent calls no procs as tools (§9.8).
                        if name.name == TOOLS && matches!(words, Words::Agent | Words::Send) {
                            self.unbound_arg(sc, arg, words);
                            self.push(
                                sc.file,
                                takes_no_tools(
                                    shown,
                                    name.span,
                                    self.program.agents,
                                    KindForm::Call,
                                ),
                            );
                            continue;
                        }
                        let near = nearest(&name.name, &spellings);
                        misspelt.extend(near.and_then(|n| spellings.iter().position(|s| *s == n)));
                        let diag = signed(no_parameter(sig, shown, name, near, &spellings), sig);
                        self.push(sc.file, diag);
                        None
                    }
                    Some(i) => match bound[i] {
                        Some(first) => {
                            named = true;
                            let note =
                                format!("the first is here {}", self.at(sc.file, first.span));
                            let diag = Diagnostic::error(
                                name.span,
                                format!("{} is passed twice", name.name),
                            )
                            .note(note)
                            .hint("remove one of them");
                            self.push(sc.file, signed(diag, sig));
                            None
                        }
                        None if params[i].named_only => {
                            named = true;
                            Some(i)
                        }
                        None => {
                            // Bound as the positional argument it is, so a positional
                            // one after it is not reported as well.
                            let diag = Diagnostic::error(
                                name.span,
                                format!("{} is positional", name.name),
                            )
                            .hint("pass it in its place");
                            self.push(sc.file, signed(diag, sig));
                            if positional.get(next) == Some(&i) {
                                next += 1;
                            }
                            Some(i)
                        }
                    },
                },
            };
            let Some(i) = slot else {
                self.unbound_arg(sc, arg, words);
                continue;
            };
            bound[i] = Some(arg);
            let param = &params[i];
            let reported = self.diags.len();
            let place = self.mut_mark(sc, args, at, param, shown, sig);
            let typed = self.diags.len();
            let pos = Pos {
                bare_word: words.note(Some(param)),
                string: matches!(
                    param.ty,
                    ParamTy::Is(Type::String) | ParamTy::ServiceName | ParamTy::LaneName
                ),
                ..VALUE
            };
            match &param.ty {
                // A member of the enum is typed against it, as any argument is: only a word
                // that is no member is the bare word's to report.
                ParamTy::Is(Type::Enum(e))
                    if matches!(words, Words::Action | Words::Agent)
                        && self.is_bare_word(sc, &arg.value)
                        && !matches!(&arg.value.kind, ExprKind::Name(word) if e.has(word)) =>
                {
                    self.bare_enum_word(sc, &arg.value, e);
                }
                ParamTy::Is(ty) if reading.as_ref().is_some_and(|r| ty.has_vars_of(r.owner)) => {
                    let why = Why::Param {
                        param,
                        callee: shown,
                    };
                    if self.generic_proc(sc, &arg.value).is_some() {
                        held.push((i, &arg.value, pos));
                    } else if let Some(reading) = &mut reading {
                        self.generic_arg(sc, &arg.value, ty, reading, why, pos);
                    }
                }
                ParamTy::Is(ty) => {
                    let got = self.expect(
                        sc,
                        &arg.value,
                        ty,
                        pos,
                        Why::Param {
                            param,
                            callee: shown,
                        },
                    );
                    arg_types[i] = Some(got.clone());
                    if let (Type::Agent(_, any), Type::Agent(_, value)) = (ty, got) {
                        if **any == Type::Unknown {
                            follows = Some(*value);
                        }
                    }
                }
                ParamTy::Key => {
                    let key = key.as_ref().unwrap_or(&Type::Unknown);
                    self.map_key(sc, &arg.value, key, pos);
                }
                ParamTy::Command => self.command(sc, &arg.value, args, param, shown, pos),
                ParamTy::Argv => self.argv(sc, &arg.value, args, param, shown, pos),
                ParamTy::ServiceName | ParamTy::LaneName => {
                    let call = DaemonCall {
                        span,
                        callee: shown,
                        others: args.len() > 1,
                    };
                    self.daemon_name_arg(sc, call, arg, param, pos);
                }
                ParamTy::JsonData => follows = Some(self.expr(sc, &arg.value, None, pos)),
                ParamTy::Tools => {
                    let allow = spellings.contains(&"allow");
                    let at = arg.name.as_ref().map_or(arg.span, |name| name.span);
                    self.tool_items(sc, at, &arg.value, allow, KindForm::Call);
                }
                // Checked against its shape once the list gives `T` (§14.24); a proc that
                // takes type parameters reads them off that shape (§8.7).
                ParamTy::Higher => match self.generic_proc(sc, &arg.value) {
                    Some(decl) => {
                        generic.push((i, decl));
                        procs.push((i, Type::Proc(self.proc_type(decl))));
                    }
                    None if leaves_a_type_out(&arg.value) => inline.push((i, &arg.value)),
                    None => procs.push((i, self.expr(sc, &arg.value, None, pos))),
                },
                ParamTy::AnyList if defers_list && is_empty_literal(&arg.value) => {
                    deferred = Some(arg);
                }
                ParamTy::Added => {
                    // `x` is typed as an assignment to the list's item type, so a `str?`
                    // does not enter a `list[str]` and a member takes the list's enum.
                    if let Some(item) = item.as_ref().filter(|t| **t != Type::Unknown) {
                        self.expect(
                            sc,
                            &arg.value,
                            item,
                            pos,
                            Why::Param {
                                param,
                                callee: shown,
                            },
                        );
                    } else {
                        // A deferred `[ ]` is typed after `x`, as nothing gives it context.
                        let context = item.as_ref().unwrap_or(&Type::Unknown);
                        let ty = self.expr(sc, &arg.value, Some(context), pos);
                        if let Some(list) = deferred.take() {
                            self.expr(sc, &list.value, Some(&Type::List(Box::new(ty))), VALUE);
                        }
                    }
                }
                // `b` is typed as the list `a` is, so a member takes its enum; after an
                // empty first `[ ]` it is read below as a list of its own.
                ParamTy::Joined if deferred.is_none() => {
                    if let Some(item) = item.as_ref().filter(|t| **t != Type::Unknown) {
                        let list = Type::List(Box::new(item.clone()));
                        let why = Why::Param {
                            param,
                            callee: shown,
                        };
                        self.expect(sc, &arg.value, &list, pos, why);
                    } else {
                        self.expr(sc, &arg.value, None, pos);
                    }
                }
                ParamTy::Item => {
                    // A deferred `[ ]` is typed after the item, as nothing gives it context.
                    let context = match deferred {
                        Some(_) => None,
                        None => Some(item.as_ref().unwrap_or(&Type::Unknown)),
                    };
                    let ty = self.expr(sc, &arg.value, context, pos);
                    if let Some(list) = deferred.take() {
                        self.expr(sc, &list.value, Some(&Type::List(Box::new(ty))), VALUE);
                    } else if let Some(item) = item.as_ref().filter(|t| **t != Type::Unknown) {
                        match ty.join(item) {
                            None => self.push(
                                sc.file,
                                Diagnostic::error(span, format!("cannot compare {ty} with {item}"))
                                    .hint(format!(
                                        "the second argument of {shown} is one item of the list"
                                    )),
                            ),
                            // An item is found by `==` (§6.3).
                            Some(ty) if !self.comparable(&ty) => {
                                self.not_comparable(sc, span, &arg.value, &ty);
                            }
                            Some(_) => {}
                        }
                    }
                }
                // Any enum value, a user's, afkd's or a plugin's: `str.from_enum`'s (§14.19).
                ParamTy::Enum => {
                    let ty = self.expr(sc, &arg.value, None, pos);
                    if !matches!(ty, Type::Enum(_) | Type::Never | Type::Unknown) {
                        let hint = if ty.is_optional() {
                            self.nil_use_hint(sc, &arg.value)
                        } else {
                            let ns = match ty {
                                Type::Int => Some("int"),
                                Type::Float => Some("float"),
                                Type::Bool => Some("bool"),
                                Type::Duration => Some("duration"),
                                Type::Time => Some("time"),
                                _ => None,
                            };
                            match ns {
                                Some(ns) => {
                                    let std = self.resolved.files.get(&sc.file).map(|f| &f.std);
                                    let name = std.map_or(ns, |std| std.namespace_name(ns));
                                    format!("{name}.to_str writes {} as text", a(&ty))
                                }
                                None => "it writes the name of an enum value's member".to_owned(),
                            }
                        };
                        self.push(
                            sc.file,
                            Diagnostic::error(
                                arg.value.span,
                                format!("{shown} takes an enum value, not {}", a(&ty)),
                            )
                            .hint(hint),
                        );
                    }
                }
                ParamTy::Sized
                | ParamTy::AnyMap
                | ParamTy::AnyList
                | ParamTy::Joined
                | ParamTy::Ordered
                | ParamTy::ComparableList
                | ParamTy::Number
                | ParamTy::Numbers
                | ParamTy::AnyResult => {
                    let ty = self.expr(sc, &arg.value, None, pos);
                    // A map's item passed `mut`, `list.push(mut m[k], x)`, is read as a `V?`
                    // but is the place the call writes, a `V` (§3.7, §14.24).
                    let ty = match (&param.ty, &place) {
                        (ParamTy::AnyList, Some(written))
                            if ty.is_optional() && !written.is_optional() =>
                        {
                            written.clone()
                        }
                        _ => ty,
                    };
                    let unknown = matches!(ty, Type::Never | Type::Unknown);
                    let (fits, wanted) = match param.ty {
                        ParamTy::Sized => (
                            matches!(ty, Type::List(_) | Type::Map(..))
                                || ty.is_string()
                                || unknown,
                            "a list, map or str",
                        ),
                        ParamTy::AnyList => {
                            item = Some(match &ty {
                                Type::List(item) => (**item).clone(),
                                _ => Type::Unknown,
                            });
                            (matches!(ty, Type::List(_)) || unknown, "a list")
                        }
                        ParamTy::ComparableList | ParamTy::Joined => {
                            (matches!(ty, Type::List(_)) || unknown, "a list")
                        }
                        ParamTy::Ordered => (
                            match &ty {
                                Type::List(item) => matches!(
                                    **item,
                                    Type::String
                                        | Type::Int
                                        | Type::Float
                                        | Type::Never
                                        | Type::Unknown
                                ),
                                _ => unknown,
                            },
                            "a list of strings or numbers",
                        ),
                        ParamTy::Number => {
                            let fits = matches!(ty, Type::Int | Type::Float);
                            if fits {
                                follows = Some(ty.clone());
                            }
                            (fits || unknown, "an int or a float")
                        }
                        ParamTy::Numbers => {
                            let fits = match &ty {
                                Type::List(item) if matches!(**item, Type::Int | Type::Float) => {
                                    follows = Some((**item).clone());
                                    true
                                }
                                Type::List(item) => **item == Type::Unknown,
                                _ => unknown,
                            };
                            (fits, "a list[int] or a list[float]")
                        }
                        ParamTy::AnyResult => {
                            (matches!(ty, Type::Result(..)) || unknown, "a result")
                        }
                        _ => {
                            key = Some(match &ty {
                                Type::Map(key, _) => (**key).clone(),
                                _ => Type::Unknown,
                            });
                            (matches!(ty, Type::Map(..)) || unknown, "a map")
                        }
                    };
                    // An empty first `[ ]` of `list.concat` takes the type of the second list.
                    if let (ParamTy::Joined, Some(list)) = (&param.ty, deferred.take()) {
                        let joined = match &ty {
                            Type::List(_) => ty.clone(),
                            _ => Type::List(Box::new(Type::Unknown)),
                        };
                        self.expr(sc, &list.value, Some(&joined), VALUE);
                    }
                    if fits {
                        // `unique` finds a repeat by `==` (§6.3).
                        if let (ParamTy::ComparableList, Type::List(item)) = (&param.ty, &ty) {
                            if !self.comparable(item) {
                                self.not_comparable(sc, arg.value.span, &arg.value, item);
                            }
                        }
                        collection = Some(ty);
                    } else {
                        let mut diag = Diagnostic::error(
                            arg.value.span,
                            format!("expected {wanted}, found {ty}"),
                        );
                        if ty.is_optional() {
                            diag = diag.hint(self.nil_use_hint(sc, &arg.value));
                        } else if matches!(param.ty, ParamTy::AnyList) && ty.is_string() {
                            // Point a string given to a `list` function at its `str` twin
                            // (§14.19), by the function's own name, as the file binds `list`.
                            let std = self.resolved.files.get(&sc.file).map(|scope| &scope.std);
                            let own = std.and_then(|std| {
                                let name = shown.strip_prefix(std.namespace_name("list"))?;
                                str_twin_hint(name.strip_prefix('.')?, std)
                            });
                            if let Some(hint) = own {
                                diag = diag.hint(hint);
                            }
                        }
                        self.push(sc.file, diag);
                    }
                }
            }
            if let Some(place) = place {
                // The place was typed as a write, which reported a map key written with
                // a dot and a base that may be nil; the read of the argument reports
                // those again, and only the write's report stands.
                let mut next = typed;
                while next < self.diags.len() {
                    let read = &self.diags[next];
                    let again = self.diags[reported..typed].iter().any(|first| {
                        first.file == read.file
                            && first.diagnostic.span == read.diagnostic.span
                            && first.diagnostic.message == read.diagnostic.message
                    });
                    if again {
                        self.diags.remove(next);
                    } else {
                        next += 1;
                    }
                }
                // An argument reported already is not reported again for its type.
                if self.diags.len() == reported {
                    self.mut_type(sc, arg, param, &place, shown, reading.as_ref());
                }
                places.push(arg);
            }
        }
        self.passed_mut(sc, args, &places);
        // No item to type it from, which is reported missing.
        if let Some(list) = deferred {
            self.expr(sc, &list.value, Some(&Type::Unknown), VALUE);
        }
        let missing: Vec<&str> = params
            .iter()
            .zip(&bound)
            .enumerate()
            .filter(|(i, (p, arg))| {
                p.presence == Presence::Required && arg.is_none() && !misspelt.contains(i)
            })
            .map(|(_, (p, _))| p.name.as_str())
            .collect();
        if !missing.is_empty() {
            let noun = if missing.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            let mut diag = Diagnostic::error(
                span,
                format!("missing {noun} {} of {shown}", and_list(&missing)),
            );
            if let Some((file, at)) = sig.at {
                diag = diag.note(format!("{shown} is declared here {}", self.at(file, at)));
            }
            self.push(sc.file, signed(diag, sig));
        }
        Bound {
            args: bound,
            follows,
            collection,
            typed: arg_types,
            procs,
            generic,
            inline,
            types: reading.map_or_default(|r| r.types),
            held,
        }
    }

    /// Checks the `at`th of `args`, bound to `param` of the callee `shown`, against whether
    /// `param` is `mut` (§6.6): a `mut` parameter takes a place written with `mut`, and a
    /// parameter that is not takes none. For a `mut` argument of a `mut` parameter, the
    /// type of the place it passes, typed as an assignment's target is.
    fn mut_mark(
        &mut self,
        sc: &mut Scope<'a>,
        args: &'a [Arg],
        at: usize,
        param: &SigParam,
        shown: &str,
        sig: &Signature,
    ) -> Option<Type> {
        let arg = &args[at];
        match (arg.mutable, param.mutable) {
            (Some(mark), false) => {
                let diag = Diagnostic::error(mark, format!("{} of {shown} is not mut", param.name))
                    .hint("drop the mut");
                self.push(sc.file, signed(diag, sig));
                None
            }
            (None, true) => {
                let text = snippet(self.text(sc.file, arg.value.span));
                let name = arg
                    .name
                    .as_ref()
                    .map_or(String::new(), |n| format!("{}=", n.name));
                let before = if at > 0 { "…, " } else { "" };
                let after = if at + 1 < args.len() { ", …" } else { "" };
                let diag = Diagnostic::error(
                    arg.value.span,
                    format!("{} of {shown} is mut, so the call changes it", param.name),
                )
                .hint(format!("write {shown}({before}{name}mut {text}{after})"));
                self.push(sc.file, signed(diag, sig));
                None
            }
            (Some(_), true) => {
                let (ty, _) =
                    self.assigned_place(sc, &arg.value, |place| format!("write mut {place}"));
                // The place's own path is read as the write reads it, down to its root.
                let mut part = arg.value.unparen();
                loop {
                    self.mut_reads.insert((sc.file, part.span));
                    match &part.kind {
                        ExprKind::Index { base, .. } | ExprKind::Field { base, .. } => {
                            part = base.unparen();
                        }
                        _ => break,
                    }
                }
                Some(ty)
            }
            (None, false) => None,
        }
    }

    /// Reports the place `arg` passes with `mut` to `param` of `shown`, whose type is
    /// `place`, when it is not the type of `param`, the same one both ways (§6.6): the
    /// callee changes the variable as a whole, so it must hold what the parameter holds.
    /// `reading` is the types read for a generic callee so far; the check waits for an
    /// argument that reads them all.
    fn mut_type(
        &mut self,
        sc: &Scope<'a>,
        arg: &Arg,
        param: &SigParam,
        place: &Type,
        shown: &str,
        reading: Option<&Reading>,
    ) {
        let ParamTy::Is(wanted) = &param.ty else {
            return;
        };
        let wanted = match reading {
            Some(Reading { owner, types }) => {
                let wanted = wanted.subst(*owner, types);
                if wanted.has_vars_of(*owner) {
                    return;
                }
                wanted
            }
            None => wanted.clone(),
        };
        if same_type(&wanted, place) {
            return;
        }
        let text = snippet(self.text(sc.file, arg.value.span));
        let (wanted, found) = (article(&wanted.to_string()), article(&place.to_string()));
        self.push(
            sc.file,
            Diagnostic::error(
                arg.value.span,
                format!(
                    "mut {} of {shown} is {wanted}, and {text} is {found}",
                    param.name
                ),
            )
            .hint(format!(
                "a mut argument has its parameter's type: pass {wanted} variable"
            )),
        );
    }

    /// The end of a call's `mut` arguments (§6.6): `places`, those of its `mut` parameters,
    /// may not hold one another, and every variable the call passes with `mut` is changed,
    /// so no narrowing of it holds after the call.
    fn passed_mut(&mut self, sc: &mut Scope<'a>, args: &'a [Arg], places: &[&'a Arg]) {
        let paths: Vec<Option<(&str, Vec<Step<'_>>)>> =
            places.iter().map(|arg| mut_path(&arg.value)).collect();
        for (second, path) in paths.iter().enumerate() {
            let Some((root, steps)) = path else {
                continue;
            };
            let first = paths[..second].iter().position(|other| {
                other
                    .as_ref()
                    .is_some_and(|(other_root, other)| other_root == root && overlap(other, steps))
            });
            if let Some(first) = first {
                let note = format!("the first is here {}", self.at(sc.file, places[first].span));
                self.push(
                    sc.file,
                    Diagnostic::error(places[second].span, format!("{root} is passed mut twice"))
                        .note(note)
                        .hint("pass it once"),
                );
            }
        }
        for root in args
            .iter()
            .filter(|arg| arg.mutable.is_some())
            .filter_map(|arg| place_root(&arg.value))
        {
            sc.kill(root);
        }
    }

    /// Reports each argument of `args` written with `mut`, to a callee that takes none by
    /// reference (§6.6).
    fn stray_muts(&mut self, sc: &Scope<'a>, args: &[Arg]) {
        for mark in args.iter().filter_map(|arg| arg.mutable) {
            self.push(
                sc.file,
                Diagnostic::error(mark, "`mut` passes a variable only to a mut parameter")
                    .hint("drop the mut"),
            );
        }
    }

    /// Types argument `arg`, which binds no parameter, as `words` reads a bare word.
    fn unbound_arg(&mut self, sc: &mut Scope<'a>, arg: &'a Arg, words: Words) -> Type {
        let pos = Pos {
            bare_word: words.note(None),
            ..VALUE
        };
        // An argument bound to no parameter has no enum to read a member word against,
        // which is already reported.
        let open = self.bare_member(sc, &arg.value).is_some();
        self.expr(sc, &arg.value, open.then_some(&Type::Unknown), pos)
    }

    /// The hint for `expr`, a `T?` used where a `T` is needed (§5.7).
    fn nil_use_hint(&self, sc: &Scope<'a>, expr: &Expr) -> String {
        nil_hint(self.text(sc.file, expr.span), sc.narrows_field(expr))
    }

    /// Whether `value` is a bare word no name binds, which the resolver left to this
    /// check as a whole argument of a plugin action or withable, or of the call that makes
    /// an agent.
    fn is_bare_word(&self, sc: &Scope<'a>, value: &Expr) -> bool {
        matches!(&value.kind, ExprKind::Name(word)
            if word != "_" && sc.local(word).is_none() && self.lookup(sc.file, word, value.span).is_none())
    }

    /// Bare word `value`, no member of enum `e`, passed for a plugin action's or withable's,
    /// or an agent's, enum parameter of `e`: an enum is expected there, so the hint writes
    /// its nearest member bare (§5.2).
    fn bare_enum_word(&mut self, sc: &Scope<'a>, value: &Expr, e: &EnumType) {
        let ExprKind::Name(word) = &value.kind else {
            return;
        };
        if sc.no_parens() {
            return;
        }
        let members: Vec<&str> = e.members.iter().map(String::as_str).collect();
        let hint = if let Some(near) = nearest(word, &members) {
            format!("did you mean {near}?")
        } else {
            format!("write one of {}", or_list(&e.members))
        };
        self.push(
            sc.file,
            Diagnostic::error(value.span, format!("unknown name \"{word}\"")).hint(hint),
        );
    }

    /// The rules std functions add to their signatures (§14.1, §14.3, §14.4).
    fn std_rules(
        &mut self,
        sc: &Scope<'a>,
        call: Span,
        f: &StdFn,
        sig: &Signature,
        bound: &[Option<&'a Arg>],
    ) {
        let arg = |name: &str| {
            sig.params
                .iter()
                .position(|p| p.name == name)
                .and_then(|i| bound[i])
        };
        match (f.ns, f.name) {
            (None, callee @ ("sh" | "exec")) => {
                if let (Some(detached), Some(timeout)) = (arg("detached"), arg("timeout")) {
                    if literal_bool(&detached.value) == Some(true) {
                        self.push(
                            sc.file,
                            Diagnostic::error(timeout.span, "detached=true cannot take a timeout")
                                .hint("drop the timeout, or set detached=false"),
                        );
                    }
                }
                if let Some(argv) = arg("argv") {
                    if matches!(&strip_parens(&argv.value).kind, ExprKind::List(items) if items.is_empty())
                    {
                        self.push(
                            sc.file,
                            Diagnostic::error(argv.value.span, "the command list is empty").hint(
                                "name the program as its first item, as in exec([ \"make\", \"test\" ])",
                            ),
                        );
                    }
                }
                if let Some(cmd) = arg("cmd").or_else(|| arg("argv")) {
                    self.sh_duplicate(sc, callee, &cmd.value);
                }
                // A `$` line binds no `cmd`: its `#{…}` are quoted.
                if let Some(cmd) = arg("cmd").filter(|_| callee == "sh") {
                    self.sh_interpolation(sc, &cmd.value, sig, bound);
                }
            }
            (Some("afkd"), name @ ("start" | "stop" | "restart" | "run")) => {
                let service = arg("s");
                // A written `nil` is the omitted `daemon`, the local one (§14.6).
                let daemon = arg("daemon").filter(|d| !is_nil(&d.value));
                if let (Some(service), Some(daemon)) = (service, daemon) {
                    if matches!(strip_parens(&service.value).kind, ExprKind::SelfRef) {
                        self.self_with_a_daemon(sc, daemon);
                        return;
                    }
                }
                if daemon.is_none() {
                    self.daemon_name_literal(sc, service, DefKind::Service);
                }
                // Another daemon's service is never the running one.
                let running =
                    daemon.is_none() && service.is_some_and(|s| self.is_running(sc, &s.value));
                let wait = arg("wait");
                if let (true, "start", Some(service)) = (running, name, service) {
                    self.push(
                        sc.file,
                        Diagnostic::error(
                            service.span,
                            "a service cannot start itself: it is already running",
                        )
                        .hint("restart it with afkd.restart(self)"),
                    );
                }
                let waits = match wait.map(|w| literal_bool(&w.value)) {
                    Some(Some(waits)) => waits,
                    // Not a literal: not judged.
                    Some(None) => true,
                    None => false,
                };
                if let Some(wait) = wait.filter(|w| running && literal_bool(&w.value) == Some(true))
                {
                    self.push(
                        sc.file,
                        Diagnostic::error(wait.span, "a service cannot wait on itself")
                            .hint("drop wait=true: the call happens after this slot returns"),
                    );
                }
                if let (false, Some(timeout)) = (waits, arg("timeout")) {
                    self.push(
                        sc.file,
                        Diagnostic::error(
                            timeout.span,
                            "timeout bounds a wait, and this call does not wait",
                        )
                        .hint(if running {
                            "a call on the running service never waits: drop the timeout"
                        } else {
                            "drop the timeout, or pass wait=true"
                        }),
                    );
                }
            }
            (Some("afkd"), "get_capacity" | "reset_capacity" | "set_capacity") => {
                // Another daemon's lanes are its own to judge.
                if arg("daemon").is_none_or(|d| is_nil(&d.value)) {
                    self.daemon_name_literal(sc, arg("q"), DefKind::Queue);
                }
                if let Some(capacity) = arg("capacity") {
                    if let Some(n) = self
                        .load_int(sc, &capacity.value)
                        .filter(|n| !(0..=32).contains(n))
                    {
                        self.push(
                            sc.file,
                            Diagnostic::error(
                                capacity.value.span,
                                format!("capacity must be 0 to 32, not {n}"),
                            ),
                        );
                    }
                }
            }
            (None, "queue") => {
                if let Some(weight) = arg("weight") {
                    self.queue_weight(sc, &weight.value);
                }
            }
            (Some("afkd"), "connect") => {
                if let Some(endpoint) = arg("endpoint") {
                    self.daemon_endpoint_literal(sc, &endpoint.value);
                }
            }
            (Some(ns), stdlib::SESSION)
                if agent::find(self.program.agents, ns).is_some_and(|decl| decl.session) =>
            {
                // A call of the opened session continues that session, which the agent's
                // `session` setting does not govern (§7.5): opening it is no use of the agent.
                if let (Some(agent), Some(owner)) = (arg("agent"), Self::owner(sc)) {
                    let span = strip_parens(&agent.value).span;
                    self.agent_refs.retain(|&(o, _, s)| (o, s) != (owner, span));
                }
                // A key keeps the conversation across runs, under a declared agent's name.
                if let (Some(agent), Some(key)) = (arg("agent"), arg("key")) {
                    if let ExprKind::Name(name) = &strip_parens(&agent.value).kind {
                        let made = sc
                            .local(name)
                            .and_then(|local| self.made_agents.get(&(sc.file, local.span)))
                            .cloned();
                        if let (Some(block), false) = (made, is_nil(&key.value)) {
                            self.keeps_no_conversation(sc.file, key.span, &block);
                        }
                    }
                }
            }
            (Some("re"), _) => {
                if let Some(pattern) = arg("pattern") {
                    self.re_pattern(sc, &pattern.value);
                }
            }
            (Some("csv"), _) => {
                if let Some(sep) = arg("sep") {
                    self.csv_separator(sc, &sep.value);
                }
            }
            (Some("str"), "split") => {
                if let (Some(s), Some(sep)) = (arg("s"), arg("sep")) {
                    self.split_duplicates_lines(sc, call, &s.value, &sep.value);
                }
            }
            _ => {}
        }
    }

    /// A daemon call's service or lane (§14.3, §14.4): a string, or `self` for a service. A
    /// declared service or queue written by its name is the error that writes the string it
    /// stands for, and any other service or queue value is a mismatch whose hint makes one.
    fn daemon_name_arg(
        &mut self,
        sc: &mut Scope<'a>,
        call: DaemonCall<'_>,
        arg: &'a Arg,
        param: &SigParam,
        pos: Pos,
    ) {
        let value = &arg.value;
        let kind = match param.ty {
            ParamTy::LaneName => DefKind::Queue,
            _ => DefKind::Service,
        };
        if kind == DefKind::Service && matches!(strip_parens(value).kind, ExprKind::SelfRef) {
            self.expr(sc, value, None, pos);
            return;
        }
        let why = Why::Param {
            param,
            callee: call.callee,
        };
        if is_nil(value)
            || matches!(
                value.kind,
                ExprKind::If(_)
                    | ExprKind::Match(_)
                    | ExprKind::With(_)
                    | ExprKind::Jailed(_)
                    | ExprKind::Parallel(_)
            )
        {
            self.expect(sc, value, &Type::String, pos, why);
            return;
        }
        let ty = self.expr(sc, value, Some(&Type::String), pos);
        if ty.fits(&Type::String) {
            return;
        }
        let takes = match kind {
            DefKind::Queue => Type::Queue,
            _ => Type::Service,
        };
        if ty != takes {
            self.mismatch(sc, value, &Type::String, &ty, &why);
            return;
        }
        let Some(written) = self.written_name(sc, value, kind) else {
            let hint = match kind {
                DefKind::Queue => {
                    let example = self
                        .daemon_names
                        .iter()
                        .find(|name| name.kind == DefKind::Queue)
                        .map_or("name", |name| name.identity.as_str());
                    format!("pass the queue's name as a string, as in \"{example}\"")
                }
                _ => format!("write {}.name", snippet(self.text(sc.file, value.span))),
            };
            self.mismatch_hinted(sc, value, &Type::String, &ty, &why, Some(hint));
            return;
        };
        let hint = match written {
            WrittenName::Whole(identity) => {
                let quoted = format!("\"{identity}\"");
                let text = self.text(sc.file, call.span);
                if text.contains('\n') {
                    let others = if call.others { ", …" } else { "" };
                    format!("write {}({quoted}{others})", call.callee)
                } else {
                    let start = value.span.start - call.span.start;
                    let end = value.span.end - call.span.start;
                    format!("write {}{quoted}{}", &text[..start], &text[end..])
                }
            }
            WrittenName::Copy(literal) => format!("write \"{literal}\""),
        };
        self.push(
            sc.file,
            Diagnostic::error(
                value.span,
                format!(
                    "{} takes the {}'s name as a string",
                    call.callee,
                    kind.as_str()
                ),
            )
            .hint(hint),
        );
    }

    /// The string a declared definition of `kind` written by its name stands for, as a
    /// daemon call takes it: `develop`, `lunchbox.develop`, a copy `develop.1` or a computed
    /// copy `develop[i]`. `None` when `expr` is not one.
    fn written_name(&self, sc: &Scope<'a>, expr: &Expr, kind: DefKind) -> Option<WrittenName> {
        let expr = strip_parens(expr);
        match &expr.kind {
            ExprKind::Field {
                base,
                member: Member::Copy { index, .. },
            } => {
                let identity = self.declared_identity(sc, base, kind)?;
                Some(WrittenName::Copy(format!("{identity}.{index}")))
            }
            ExprKind::Index { base, index } => {
                let identity = self.declared_identity(sc, base, kind)?;
                let index = self.text(sc.file, index.span);
                // Write the int index through int.to_str, since #{…} takes only a str.
                Some(WrittenName::Copy(format!(
                    "{identity}.#{{int.to_str({index})}}"
                )))
            }
            _ => self
                .declared_identity(sc, expr, kind)
                .map(WrittenName::Whole),
        }
    }

    /// The identity (§3.6) of the definition of `kind` that `expr` names, `develop` or
    /// `lunchbox.develop`, or `None`.
    fn declared_identity(&self, sc: &Scope<'a>, expr: &Expr, kind: DefKind) -> Option<String> {
        let expr = strip_parens(expr);
        let (pkg, name, decl) = match &expr.kind {
            ExprKind::Name(name) if sc.local(name).is_none() => {
                match self.lookup(sc.file, name, expr.span)? {
                    Target::Decl { pkg, decl } => (pkg, name.as_str(), decl),
                    _ => return None,
                }
            }
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => {
                let ExprKind::Name(root) = &strip_parens(base).kind else {
                    return None;
                };
                if sc.local(root).is_some() {
                    return None;
                }
                let Target::Package(pkg) = self.lookup(sc.file, root, base.span)? else {
                    return None;
                };
                let declared = self.resolved.packages.get(pkg)?.names.get(&member.name)?;
                (pkg, member.name.as_str(), declared.decl)
            }
            _ => return None,
        };
        defines(decl, kind).then(|| identity(pkg, name))
    }

    /// A daemon call's service or lane written as a literal in a daemon config's code
    /// (§14.3, §14.4), checked against the program's own services or queues with the
    /// did-you-mean an unknown name gets (§16). A copy, `develop.1`, names a declared
    /// service, whose index is not judged. A script's literal is judged by the daemon it
    /// reaches, when the call runs.
    fn daemon_name_literal(&mut self, sc: &Scope<'a>, arg: Option<&Arg>, kind: DefKind) {
        if self.program.script {
            return;
        }
        let Some(arg) = arg else {
            return;
        };
        let ExprKind::Str(lit) = &strip_parens(&arg.value).kind else {
            return;
        };
        let Some(text) = lit.plain() else {
            return;
        };
        let names: Vec<&DaemonName> = self
            .daemon_names
            .iter()
            .filter(|name| name.kind == kind)
            .collect();
        // A lane is matched as `afkd queue` matches one, by its folded name.
        let declares = |written: &str| {
            names.iter().any(|name| match kind {
                DefKind::Queue => fold_name(&name.identity) == fold_name(written),
                _ => name.identity == written,
            })
        };
        let (base, copy) = match text.rsplit_once('.') {
            Some((base, index))
                if kind == DefKind::Service
                    && !index.is_empty()
                    && index.bytes().all(|b| b.is_ascii_digit()) =>
            {
                (base, Some(index))
            }
            _ => (text.as_str(), None),
        };
        if declares(&text) || (copy.is_some() && declares(base)) {
            return;
        }
        let noun = kind.as_str();
        let mut diag = Diagnostic::error(arg.value.span, format!("no {noun} is named \"{text}\""));
        let spellings: Vec<&str> = names.iter().map(|name| name.identity.as_str()).collect();
        let near = nearest(base, &spellings)
            .and_then(|near| names.iter().find(|name| name.identity == near));
        diag = match (near, names.first()) {
            (Some(near), _) => {
                let suggested = match copy {
                    Some(index) => format!("{}.{index}", near.identity),
                    None => near.identity.clone(),
                };
                let (file, span) = near.at;
                diag.hint(Origin::At(self.at(file, span)).did_you_mean(&suggested))
            }
            (None, Some(first)) => diag.hint(format!(
                "name a {noun} of this config, as in \"{}\"",
                first.identity
            )),
            (None, None) => {
                let example = if is_identifier(&text) { &text } else { "name" };
                let declaration = match kind {
                    DefKind::Queue => format!("{example} :: queue {{ capacity 1 }}"),
                    _ => format!("{example} :: service(manual) {{ … }}"),
                };
                diag.note(format!("this config declares no {noun}"))
                    .hint(format!("declare it, as in {declaration}"))
            }
        };
        self.push(sc.file, diag);
    }

    /// §14.16: a separator written as a literal, refused at load as the call would refuse
    /// it. A separator made when the run gets there is judged then, and an invalid one
    /// fails the run.
    fn csv_separator(&mut self, sc: &Scope<'a>, sep: &Expr) {
        let ExprKind::Str(lit) = &strip_parens(sep).kind else {
            return;
        };
        let Some(message) = lit.plain().and_then(|text| csv::separator(&text).err()) else {
            return;
        };
        self.push(
            sc.file,
            Diagnostic::error(sep.span, message)
                .hint("write one character, such as \";\" or \"\\t\""),
        );
    }

    /// §14.19, §18.3: a `str.split` on a line end that `str.lines` covers.
    fn split_duplicates_lines(&mut self, sc: &Scope<'a>, call: Span, s: &Expr, sep: &Expr) {
        let ExprKind::Str(lit) = &strip_parens(sep).kind else {
            return;
        };
        let shown = match lit.plain().as_deref() {
            Some("\n") => "\\n",
            Some("\r\n") => "\\r\\n",
            _ => return,
        };
        let text = snippet(self.text(sc.file, s.span));
        self.push(
            sc.file,
            Diagnostic::warning(
                Lint::SplitDuplicatesLines,
                call,
                format!("str.split(…, \"{shown}\") duplicates str.lines"),
            )
            .hint(format!(
                "str.lines({text}) splits on \\n and \\r\\n and leaves no empty last line after \
                 a final line end"
            )),
        );
    }

    /// §14.14: a pattern written as a literal, refused at load as the call would refuse it.
    /// A pattern built when the run gets there is judged then, its error the call's
    /// `re.Error`.
    fn re_pattern(&mut self, sc: &Scope<'a>, pattern: &Expr) {
        let ExprKind::Str(lit) = &strip_parens(pattern).kind else {
            return;
        };
        let Some(err) = lit.plain().and_then(|text| re::load_check(&text).err()) else {
            return;
        };
        let hint = match err.kind {
            PatternErrorKind::Syntax(fault) => syntax_hint(fault),
            PatternErrorKind::Unsupported => Some(
                "re runs in linear time and has no backreferences or look-around: match the \
                 parts separately and compare them in code",
            ),
            PatternErrorKind::TooBig => Some(
                "a counted repetition compiles to a copy per count: repeat less, or match in \
                 steps",
            ),
            PatternErrorKind::Meaning => None,
        };
        let mut diag = Diagnostic::error(pattern.span, err.message);
        if let Some(hint) = hint {
            diag = diag.hint(hint);
        }
        self.push(sc.file, diag);
    }

    /// `sh`'s command (§14.1): a `str`. A list, as a literal or a value, is `exec`'s.
    fn command(
        &mut self,
        sc: &mut Scope<'a>,
        cmd: &'a Expr,
        args: &[Arg],
        param: &SigParam,
        callee: &str,
        pos: Pos,
    ) {
        if is_nil(cmd) {
            self.expect(sc, cmd, &Type::String, pos, Why::Param { param, callee });
            return;
        }
        let ty = self.expr(sc, cmd, Some(&Type::String), pos);
        if matches!(strip_parens(cmd).kind, ExprKind::List(_)) || matches!(ty, Type::List(_)) {
            self.other_form(sc, cmd, args, callee, "a string", "exec");
            return;
        }
        if !ty.fits(&Type::String) {
            self.mismatch(sc, cmd, &Type::String, &ty, &Why::Param { param, callee });
        }
    }

    /// `exec`'s command (§14.1): a `list[str]`, whose literal is typed item by item. A string
    /// is `sh`'s.
    fn argv(
        &mut self,
        sc: &mut Scope<'a>,
        cmd: &'a Expr,
        args: &[Arg],
        param: &SigParam,
        callee: &str,
        pos: Pos,
    ) {
        let strings = Type::List(Box::new(Type::String));
        if is_nil(cmd) || matches!(strip_parens(cmd).kind, ExprKind::List(_)) {
            self.expect(sc, cmd, &strings, pos, Why::Param { param, callee });
            return;
        }
        let ty = self.expr(sc, cmd, Some(&strings), pos);
        if ty.fits(&strings) {
            return;
        }
        if ty.fits(&Type::String) {
            self.other_form(sc, cmd, args, callee, "a list[str]", "sh");
            return;
        }
        self.mismatch(sc, cmd, &strings, &ty, &Why::Param { param, callee });
    }

    /// `{callee} takes {takes}` at `cmd`, the command a call of `sh` or `exec` passes in the
    /// other's form, with the hint that writes the call's arguments as a call of `other`.
    fn other_form(
        &mut self,
        sc: &Scope<'a>,
        cmd: &Expr,
        args: &[Arg],
        callee: &str,
        takes: &str,
        other: &str,
    ) {
        let written = match (args.first(), args.last()) {
            (Some(first), Some(last)) => {
                snippet(self.text(sc.file, Span::new(first.span.start, last.span.end)))
            }
            _ => String::new(),
        };
        self.push(
            sc.file,
            Diagnostic::error(cmd.span, format!("{callee} takes {takes}"))
                .hint(format!("write {other}({written})")),
        );
    }

    /// §14.1, §18.3: an `sh` or `exec` command a std function covers.
    fn sh_duplicate(&mut self, sc: &Scope<'a>, callee: &str, cmd: &Expr) {
        let std = match &strip_parens(cmd).kind {
            ExprKind::Str(lit) if callee == "sh" => {
                // An interpolation stands for one word the shell does not see as syntax.
                let text: String = lit
                    .parts
                    .iter()
                    .map(|part| match part {
                        StrPart::Text(text) => text.as_str(),
                        StrPart::Interp(_) => "_",
                    })
                    .collect();
                if has_shell_feature(&text) {
                    return;
                }
                std_command(&text.split_whitespace().collect::<Vec<_>>())
            }
            // Every item is one argument, so nothing in it is shell syntax; one that is not
            // a plain literal stands for a word.
            ExprKind::List(items) if callee == "exec" => {
                let words: Vec<String> = items
                    .iter()
                    .map(|item| match &strip_parens(item).kind {
                        ExprKind::Str(lit) => lit.plain().unwrap_or_else(|| "_".into()),
                        _ => "_".into(),
                    })
                    .collect();
                std_command(&words.iter().map(String::as_str).collect::<Vec<_>>())
            }
            _ => return,
        };
        let Some(std) = std else {
            return;
        };
        // An `exec` call runs no shell either, so its hint does not offer to save one.
        let hint = if callee == "exec" {
            format!("call {std}(…) instead")
        } else {
            format!("call {std}(…), which needs no shell")
        };
        self.push(
            sc.file,
            Diagnostic::warning(
                Lint::ShDuplicatesStd,
                cmd.span,
                format!("this {callee} command duplicates {std}"),
            )
            .hint(hint),
        );
    }

    /// `self` passed to a daemon call with the `daemon` argument `daemon` (§14.6): `self` is
    /// a service of the daemon the code runs on, so the call names another daemon's service
    /// by its string.
    fn self_with_a_daemon(&mut self, sc: &Scope<'a>, daemon: &Arg) {
        let example = self
            .running_identity(sc)
            .unwrap_or_else(|| "develop".to_owned());
        self.push(
            sc.file,
            Diagnostic::error(
                daemon.span,
                "self is a service of this daemon, so it takes no daemon",
            )
            .hint(format!("name the service as a string, as in \"{example}\"")),
        );
    }

    /// `afkd.connect`'s endpoint written as a literal (§14.7), refused at load when it is not
    /// a `host[:port]`, as the call that dials it would refuse it.
    fn daemon_endpoint_literal(&mut self, sc: &Scope<'a>, endpoint: &Expr) {
        let ExprKind::Str(lit) = &strip_parens(endpoint).kind else {
            return;
        };
        let Some(text) = lit.plain() else {
            return;
        };
        if let Err(why) = daemon_endpoint(&text) {
            let shown = snippet(self.text(sc.file, endpoint.span));
            self.push(
                sc.file,
                Diagnostic::error(endpoint.span, format!("{shown} is not a host[:port]"))
                    .note(why)
                    .hint(
                        "write a host name or an IP address, and a port after a colon, as in \
                         \"orion:8788\"",
                    ),
            );
        }
    }

    /// The identity (§3.6) of the service whose slot `sc` is code of, if it is one.
    fn running_identity(&self, sc: &Scope<'a>) -> Option<String> {
        let Code::Slot {
            service: Some(service),
            ..
        } = sc.code.around()
        else {
            return None;
        };
        let site = self.sites.get(&key(service))?;
        Some(identity(site.pkg, &service.name.name))
    }

    /// Whether `expr` names the running service (§14.3): `self`, or a literal of its
    /// identity.
    fn is_running(&self, sc: &Scope<'a>, expr: &Expr) -> bool {
        match &strip_parens(expr).kind {
            ExprKind::SelfRef => true,
            ExprKind::Str(lit) => match (self.running_identity(sc), lit.plain()) {
                (Some(running), Some(text)) => running == text,
                _ => false,
            },
            _ => false,
        }
    }

    /// A queue place's `weight` (§9.2), when known at load: 1 to [`MAX_QUEUE_WEIGHT`].
    fn queue_weight(&mut self, sc: &Scope<'a>, weight: &Expr) {
        let range = 1..=i64::from(MAX_QUEUE_WEIGHT);
        if let Some(n) = self.load_int(sc, weight).filter(|n| !range.contains(n)) {
            self.push(
                sc.file,
                Diagnostic::error(
                    weight.span,
                    format!("weight must be 1 to {MAX_QUEUE_WEIGHT}, not {n}"),
                ),
            );
        }
    }

    /// `expr` as an int known at load: a literal, a negated one, or an int constant,
    /// local (§4.4) or top-level.
    fn load_int(&self, sc: &Scope<'a>, expr: &Expr) -> Option<i64> {
        let expr = strip_parens(expr);
        let constant =
            |pkg: &str, name: &str| match self.resolved.packages.get(pkg)?.names.get(name)?.value {
                Some(Value::Int(n)) => Some(n),
                _ => None,
            };
        match &expr.kind {
            ExprKind::Int(n) => Some(*n),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                operand,
            } => match &strip_parens(operand).kind {
                ExprKind::Int(n) => n.checked_neg(),
                _ => None,
            },
            ExprKind::Name(name) if sc.local(name).is_none() => {
                match self.lookup(sc.file, name, expr.span)? {
                    Target::Decl { decl, .. } if self.resolved.local(sc.file, decl).is_some() => {
                        match self.const_value(decl)? {
                            Value::Int(n) => Some(*n),
                            _ => None,
                        }
                    }
                    Target::Decl { pkg, .. } => constant(pkg, name),
                    _ => None,
                }
            }
            ExprKind::Field {
                base,
                member: Member::Name(member),
            } => match &base.kind {
                ExprKind::Name(name) if sc.local(name).is_none() => {
                    match self.lookup(sc.file, name, base.span)? {
                        Target::Package(pkg) => constant(pkg, &member.name),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn finish(mut self, with_const_types: bool) -> Checked {
        self.proc_cards();
        settle(&mut self.diags);
        let const_types = if with_const_types {
            self.top_level_const_types()
        } else {
            BTreeMap::new()
        };
        Checked {
            diagnostics: self.diags,
            value_calls: self.value_calls,
            agent_calls: self.agent_calls,
            float_sums: self.float_sums,
            agent_replies: self.agent_replies,
            call_replies: self.call_replies,
            made_agents: self.made_agents,
            decode_shapes: self.decode_shapes,
            encode_shapes: self.encode_shapes,
            member_calls: self.member_calls,
            member_words: self.member_words,
            result_calls: self.result_calls,
            proc_tools: self.proc_tools,
            tool_lists: self.tool_lists,
            proc_instances: self.proc_instances,
            secret_places: self.secret_places,
            inline_returns: self.inline_returns,
            inspected: self.inspected,
            const_types,
        }
    }

    /// The type of each top-level constant and struct constant, by package and name: the
    /// one the walk gave a constant, and the struct a settings body fills in.
    fn top_level_const_types(&self) -> BTreeMap<(String, String), Type> {
        let mut types = BTreeMap::new();
        for (pkg, names) in &self.resolved.packages {
            for (name, declared) in &names.names {
                let ty = match &declared.decl.value {
                    DeclValue::Const(_) => self.consts.get(&key(declared.decl)).cloned(),
                    DeclValue::StructBody(body) => Some(self.struct_body_type(declared.decl, body)),
                    _ => None,
                };
                if let Some(ty) = ty {
                    types.insert((pkg.clone(), name.clone()), ty);
                }
            }
        }
        types
    }
}

/// The setting at `index` of struct constant `decl`'s body.
fn body_setting(decl: &ast::Decl, index: usize) -> Option<&ast::Setting> {
    match &decl.value {
        DeclValue::StructBody(body) => body.body.settings.get(index),
        _ => None,
    }
}

/// The hint under `expected {expected}, found {found}` for the value written `shown` at
/// `expr`: what to write instead, when the fix is mechanical; `None` when the message
/// alone says it. `narrows` is whether a nil check of `expr` narrows it, as for a field
/// that narrows. `calls` is whether the place holds calls: a value of another type than a
/// `str` is then written through the call that gives its text (`write int.to_str(n)`). A
/// settings file holds none, so its hint writes only a literal, or a negated number, as the
/// text it is, and names no proc for anything else. The settings check of a settings file
/// shares it.
pub(crate) fn mismatch_hint(
    shown: &str,
    expr: &Expr,
    expected: &Type,
    found: &Type,
    narrows: bool,
    calls: bool,
) -> Option<String> {
    let inner = strip_parens(expr);
    // A snippet that runs over lines is not spliced into a one-line hint.
    let text = if shown.contains('\n') {
        "…"
    } else {
        &shown[inner.span.start - expr.span.start..inner.span.end - expr.span.start]
    };
    Some(match (expected, found) {
        (_, Type::Optional(item)) if item.fits(expected) => nil_hint(text, narrows),
        (Type::Enum(e), Type::String) => {
            if let Some(hint) = enum_literal_hint(inner, expected) {
                hint
            } else {
                format!("an enum value is one of {}", or_list(&e.members))
            }
        }
        (Type::Struct { .. } | Type::PluginStruct { .. }, Type::Map(..)) => {
            format!("build {} with {expected}{{ … }}", a(expected))
        }
        // A value of an enum whose members carry values is no word, so it does not interpolate.
        (Type::String, Type::Enum(e)) if e.carries => {
            "match it first, then interpolate what an arm reads".to_owned()
        }
        (Type::String, Type::Int | Type::Float | Type::Duration | Type::Bool | Type::Enum(_)) => {
            if is_literal(inner) || (!calls && is_negated_number(inner)) {
                format!("write \"{text}\"")
            } else if calls {
                format!("write {}", found.str_conversion(text)?)
            } else {
                return None;
            }
        }
        (Type::Int | Type::Float | Type::Duration | Type::Bool, Type::String) => {
            let ExprKind::Str(lit) = &inner.kind else {
                return None;
            };
            let unquoted = lit.plain().filter(|t| lexes_as(t, expected))?;
            format!("write {unquoted} without quotes")
        }
        (Type::Float, Type::Int) => match inner.kind {
            ExprKind::Int(_) => format!("write {text}.0"),
            _ => format!("write float({text})"),
        },
        (Type::Int, Type::Float) => format!("write int({text}), which drops the fraction"),
        (Type::Duration, Type::Int) => match inner.kind {
            ExprKind::Int(_) => format!("a duration has a unit: write {text}s or {text}m"),
            _ => return None,
        },
        (Type::List(item), found) if found.fits(item) => format!("write [ {text} ]"),
        _ => return None,
    })
}

/// The error at `span` for `what`, as in `struct "Repo"`, called as if it were a proc, with
/// `hint`.
pub(crate) fn not_callable_error(span: Span, what: &str, hint: String) -> Diagnostic {
    Diagnostic::error(span, format!("{what} is not callable"))
        .note(
            "only procs, agents, sessions, prelude functions, std functions and plugin actions \
             are called",
        )
        .hint(hint)
}

/// The headline of the error for `member`, a member std namespace `name` lacks.
fn no_member_message(name: &str, member: &str) -> String {
    format!("std namespace {name} has no member \"{member}\"")
}

/// The error on `env.NAME`, read at `span` through `env`, the name the file binds
/// `std:env` as (§14.6): the no-member error any member `env` lacks is, whose hint writes
/// the read with `env.get`. The note says why the rewrite may need a `??`.
pub(crate) fn env_field(span: Span, env: &str, var: &str) -> Diagnostic {
    Diagnostic::error(span, no_member_message(env, var))
        .hint(format!("write {env}.get(\"{var}\")"))
        .note("env.get(name) reads a variable when it is evaluated, and is nil when it is unset")
}

/// The hint for a `T?`, written `shown`, used where a `T` is needed (§5.7). Only a bare
/// local, or a field that narrows as `narrows` says, narrows, so anything else is copied
/// into a local first.
fn nil_hint(shown: &str, narrows: bool) -> String {
    let x = snippet(shown);
    if narrows || is_identifier(shown) {
        format!(
            "{x} may be nil: check it first with if {x} != nil {{ … }}, or give a fallback: {x} ?? …"
        )
    } else {
        format!(
            "{x} may be nil: give a fallback with {x} ?? …, or copy it into a local and check that: x := {x}, then if x != nil {{ … }}"
        )
    }
}

/// The field `field` of a local of type `ty` that a nil check narrows (§5.7): the `error`
/// of an outcome, whose fields are read-only.
fn narrowing_field(ty: &Type, field: &str) -> Option<&'static str> {
    match field {
        "error" if failure_field(ty) => Some("error"),
        _ => None,
    }
}

/// The hint for a pattern whose syntax does not parse with `fault` (§14.14), or none where the
/// message already names the fault and no one short fix holds for its every cause.
fn syntax_hint(fault: SyntaxFault) -> Option<&'static str> {
    match fault {
        SyntaxFault::Unescaped => Some(
            "escape a character the pattern reads as syntax to match it as itself: \"\\\\(\" \
             matches (",
        ),
        SyntaxFault::Flag => Some("the flags are i, m, s, x, R, U and u: \"(?i)\" ignores case"),
        SyntaxFault::GroupName => Some(
            "a group name is a letter or _, then any letters, digits, _, ., [ and ]: \
             \"(?P<x1>a)\"",
        ),
        SyntaxFault::GroupNameDuplicate => {
            Some("give each group a name of its own: \"(?P<n>a)(?P<m>b)\"")
        }
        SyntaxFault::CountRange => Some("write the smaller count first: \"x{1,2}\""),
        SyntaxFault::Escape => Some(
            "write a backslash as \"\\\\\\\\\" to match it, or use an escape the syntax knows, \
             such as \"\\\\d\" for a digit",
        ),
        SyntaxFault::Other => None,
    }
}

/// The scopes `with` enters, as a hint lists them: `queue(…), git.worktree(…) or …`.
fn scopes() -> String {
    or_list(&stdlib::withables())
}

/// Whether `text` is one literal of `ty`, as the lexer reads it: `3`, `1.5`, `30s`,
/// `true`.
fn lexes_as(text: &str, ty: &Type) -> bool {
    let lexed = lexer::lex(text);
    let [token, _eof] = lexed.tokens.as_slice() else {
        return false;
    };
    lexed.diagnostics.is_empty()
        && token.span == Span::new(0, text.len())
        && matches!(
            (&token.kind, ty),
            (TokenKind::Int(_), Type::Int)
                | (TokenKind::Float(_), Type::Float)
                | (TokenKind::Duration { .. }, Type::Duration)
                | (TokenKind::Kw(Keyword::True | Keyword::False), Type::Bool)
        )
}

/// What a call to an agent or a session of `kind` that replies with `reply` returns
/// (§9.3): a result of the reply's value and the kind's error. An agent of a kind declared
/// with a reply replies with `reply`, one declared without with text; an agent of a
/// plugin's worker kind replies with its reply type when its manifest declares reply
/// fields, else with text; `found` is `None` for a plugin with no schema, reported
/// elsewhere, whose reply is open.
fn agent_result(kind: &AgentKind, reply: Type, found: Option<&FoundKind>) -> Type {
    let value = match (kind, found) {
        (AgentKind::Declared(decl), _) if decl.reply => reply,
        (AgentKind::Plugin { .. }, Some(found)) if !found.schema.reply.is_empty() => {
            Type::reply(kind.clone())
        }
        (AgentKind::Declared(_), _) | (AgentKind::Plugin { .. }, Some(_)) => Type::String,
        (AgentKind::Plugin { .. }, None) => Type::Unknown,
    };
    let error = Type::Error(kind.error());
    Type::Result(Box::new(value), Box::new(error))
}

/// The agent types of the worker kinds of plugin `install` (§9.3), and the reply type of
/// each that declares reply fields, with the name a file writes after the plugin's name:
/// `Agent` and `Reply` for its main kind, `Fast_Agent` and `Fast_Reply` for a kind `fast`.
fn worker_types(install: &str, schema: &PluginSchema) -> Vec<(String, Type)> {
    let mut types = Vec::new();
    for (kind, worker) in &schema.workers {
        let main = schema.main.as_deref() == Some(kind.as_str());
        let agent = AgentKind::Plugin {
            install: install.to_owned(),
            kind: kind.clone(),
            main,
        };
        for suffix in AGENT_TYPES {
            let ty = match suffix {
                "Agent" => Type::agent(agent.clone()),
                _ if worker.reply.is_empty() => continue,
                _ => Type::reply(agent.clone()),
            };
            types.push((worker_type(kind, main, suffix), ty));
        }
    }
    types
}

/// The types a `for` over a value of type `ty` binds to its `n` names (§7.5), the first of
/// two a list's index or a map's key, of the map's key type, or `None` when it cannot be
/// iterated.
fn bind_types(ty: &Type, n: usize) -> Option<Vec<Type>> {
    let (key, value) = match ty {
        Type::List(item) => (Type::Int, (**item).clone()),
        Type::Map(key, value) => ((**key).clone(), (**value).clone()),
        Type::Unknown | Type::Never => (Type::Unknown, Type::Unknown),
        _ => return None,
    };
    Some(if n == 1 {
        vec![value]
    } else {
        vec![key, value]
    })
}

/// Why a value assigned to a place in `file` must fit its type: the local `declared`
/// names, when it is a bare local or parameter.
fn assigned_why<'a>(file: FileId, declared: Option<(&str, Span)>) -> Why<'a> {
    match declared {
        Some((name, span)) => Why::Declared {
            what: name.to_owned(),
            at: (file, span),
        },
        None => Why::Plain,
    }
}

/// The hint of a string join that has no one-line interpolated spelling (§3.2).
const PLAIN_JOIN_HINT: &str = "build strings with interpolation: \"#{a}#{b}\"";

/// `place = place op value`, which `place op= value` is written out as (§4.4): the value in
/// parentheses when it is itself a binary expression.
fn written_out(place: &str, op: BinaryOp, value: &Expr, value_text: &str) -> String {
    let shown = snippet(value_text);
    let shown = if matches!(value.kind, ExprKind::Binary { .. }) {
        format!("({shown})")
    } else {
        shown
    };
    format!("{place} = {place} {} {shown}", op.as_str())
}

/// Whether `value`, passed where a proc is, is a proc written inline that leaves a type out,
/// a parameter's or the return's, which the shape it fits gives it (§6.4).
fn leaves_a_type_out(value: &Expr) -> bool {
    matches!(&strip_parens(value).kind, ExprKind::Proc(proc)
        if proc.rets.is_empty() || proc.params.iter().any(|param| param.ty.is_none()))
}

/// Parameter `name` of type `ty`, outside any `parallel` branch.
fn param_local(name: &Ident, ty: Type) -> Local<'_> {
    Local {
        name: &name.name,
        ty,
        branch: 0,
        span: name.span,
        declared: Declared::Param,
    }
}

/// A `for` head's names as loop variables of `types`, at `branch`; `_` binds nothing.
fn bind_locals(head: &ForHead, types: Vec<Type>, branch: usize) -> Vec<Local<'_>> {
    head.binds
        .iter()
        .zip(types)
        .filter(|(bind, _)| bind.name != "_")
        .map(|(bind, ty)| Local {
            name: &bind.name,
            ty,
            branch,
            span: bind.span,
            declared: Declared::Loop,
        })
        .collect()
}

/// The lane a service's `queue` setting names: the callee of a place, `heavy(…)` (§9.2),
/// else the value itself.
pub(crate) fn lane_of(expr: &Expr) -> &Expr {
    match &expr.kind {
        ExprKind::Call { callee, .. } => callee,
        _ => expr,
    }
}

/// Source `text` a hint quotes back as written when it is one line, else `…`.
fn as_written(text: &str) -> &str {
    if text.contains('\n') {
        "…"
    } else {
        text
    }
}

/// `ask` in front of `shown`, which is no call to an agent or a session (§7.3), at `span`.
fn ask_takes_a_call(span: Span, shown: &str) -> Diagnostic {
    Diagnostic::error(span, "ask takes a call to an agent or a session")
        .hint(format!("drop the ask: {shown}"))
}

pub(crate) fn strip_parens(mut expr: &Expr) -> &Expr {
    while let ExprKind::Paren(inner) = &expr.kind {
        expr = inner;
    }
    expr
}

/// A quoted literal's source between its quotes, escapes as written. `None` when
/// it is unterminated: a lone `"`, or no closing quote that is not itself escaped.
fn quoted_contents(quoted: &str) -> Option<&str> {
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let escapes = inner.bytes().rev().take_while(|&b| b == b'\\').count();
    (escapes % 2 == 0).then_some(inner)
}

/// A negated int or float literal, `-5`, parentheses aside.
fn is_negated_number(expr: &Expr) -> bool {
    matches!(
        &strip_parens(expr).kind,
        ExprKind::Unary { op: UnaryOp::Neg, operand }
            if matches!(strip_parens(operand).kind, ExprKind::Int(_) | ExprKind::Float(_))
    )
}

/// A literal: an int, float, duration, bool, string, list, map or struct, parentheses
/// aside.
fn is_literal(expr: &Expr) -> bool {
    matches!(
        strip_parens(expr).kind,
        ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Duration { .. }
            | ExprKind::Bool(_)
            | ExprKind::Str(_)
            | ExprKind::List(_)
            | ExprKind::Map(_)
            | ExprKind::StructLit { .. }
    )
}

/// The signature a call through a value of proc type `sig` binds against (§3.7, §8.1): its
/// parameters as the type writes them, one it marks `= _` left out at will, declared
/// nowhere.
fn value_sig(sig: &ProcSig) -> Signature {
    Signature {
        params: sig
            .params
            .iter()
            .map(|param| SigParam {
                name: param.name.clone(),
                ty: ParamTy::Is(param.ty.clone()),
                mutable: param.mutable,
                named_only: param.named_only,
                presence: if param.optional {
                    Presence::Default
                } else {
                    Presence::Required
                },
                at: None,
                ty_at: None,
            })
            .collect(),
        rets: sig.rets.clone(),
        at: None,
        other: None,
        vars: Vec::new(),
        written: None,
    }
}

/// `diag` with a note that writes the callee's signature as `afkd doc` prints it, when it
/// has an entry there.
fn signed(diag: Diagnostic, sig: &Signature) -> Diagnostic {
    match &sig.written {
        Some(written) => diag.note(written.clone()),
        None => diag,
    }
}

/// The names an agent's own tools are not passed under, each with the parameter that takes
/// them (§9.1).
const AGENT_TOOLS_MOVED: [(&str, &str); 3] = [
    ("tools", "allow"),
    ("allowed_tools", "allow"),
    ("disallowed_tools", "deny"),
];

/// The error for `tools`, at `span`, given to an agent of a kind that calls no procs as
/// tools, or to a call to one, written `shown` (§9.8); its note and hint name the kinds of
/// `agents` that do, each as form `form` writes it.
fn takes_no_tools(shown: &str, span: Span, agents: &[AgentDecl], form: KindForm) -> Diagnostic {
    let error = Diagnostic::error(span, format!("{shown} takes no tools"));
    let makes: Vec<String> = agents
        .iter()
        .filter(|d| d.tools)
        .map(|d| kind_written(DefKind::Agent, form, &d.kind, None))
        .collect();
    if makes.is_empty() {
        return error
            .note("this agent calls no procs as tools")
            .hint("drop tools");
    }
    let kinds = agent::or_kinds(agents, |d| d.tools);
    error
        .note(format!(
            "only {} agent calls procs as tools",
            article(&kinds)
        ))
        .hint(match form {
            KindForm::Call => format!("drop tools, or make the agent with {}", or_list(&makes)),
            KindForm::Definition => {
                format!("drop tools, or declare the agent as {}", or_list(&makes))
            }
        })
}

/// `{shown} has no parameter "…"` at named argument `name` of a call to `sig`, which spells
/// its parameters `spellings`, with the one `near` it is nearest to.
fn no_parameter(
    sig: &Signature,
    shown: &str,
    name: &Ident,
    near: Option<&str>,
    spellings: &[&str],
) -> Diagnostic {
    let mut diag = Diagnostic::error(
        name.span,
        format!("{shown} has no parameter \"{}\"", name.name),
    );
    // A setting of another declared agent kind (§9.2), or one a plugin kind's agent is
    // not called with (§9.3).
    let other = sig.other.as_ref().filter(|o| o.params.contains(&name.name));
    if let Some(other) = other {
        diag = diag.note(format!("{} is {}", name.name, other.whose));
    }
    match (other.and_then(|o| o.hint.as_ref()), near) {
        (Some(hint), _) => diag.hint(hint),
        (_, Some(near)) => diag.hint(format!("did you mean \"{near}\"?")),
        _ if spellings.is_empty() => diag.hint(format!("{shown} takes no arguments")),
        _ => diag.hint(format!("its parameters are {}", and_list(spellings))),
    }
}

/// The error for positional argument `arg`, written `value` and of type `ty`, past the `n`
/// positional parameters of `shown`, whose unbound named-only ones are `named_only` (§6.6):
/// the first that takes its type, or for a member's word, `member`, the first whose enum has
/// it, is written by name, `p=value`. An empty `[ ]` or `{ }` comes typed as a list or a map
/// of unknown items, so it is the first that takes a list or a map. With none, the hint
/// lists them and writes no fix.
fn past_positional(
    arg: &Arg,
    member: Option<&str>,
    value: &str,
    ty: &Type,
    shown: &str,
    named_only: &[&SigParam],
    n: usize,
) -> Diagnostic {
    let takes = |p: &SigParam| match (member, &p.ty) {
        // `~tools` takes a list of procs (§9.8).
        (None, ParamTy::Tools) => matches!(ty, Type::List(item) if matches!(**item, Type::Proc(_))),
        (Some(m), _) => matches!(p.ty.ty().non_nil(), Type::Enum(e) if e.has(m)),
        (None, _) => ty.fits(&p.ty.ty()),
    };
    if let Some(p) = named_only.iter().find(|p| takes(p)) {
        let p = &p.name;
        return Diagnostic::error(arg.span, format!("{p} is named-only"))
            .hint(format!("pass it by name: {p}={value}"));
    }
    let noun = if n == 1 { "argument" } else { "arguments" };
    let diag = Diagnostic::error(arg.span, format!("{shown} takes {n} positional {noun}"));
    let what = member.map_or_else(|| a(ty), str::to_owned);
    match named_only {
        [] => diag.hint("remove the extra argument"),
        [p] => diag.hint(format!(
            "its named-only parameter is {}, which does not take {what}",
            p.name
        )),
        _ => {
            let names: Vec<&str> = named_only.iter().map(|p| p.name.as_str()).collect();
            diag.hint(format!(
                "its named-only parameters are {}, and none takes {what}",
                and_list(&names)
            ))
        }
    }
}

/// The report of `<leaf>.<member>`, read as a value over `span`: a plugin exposes no values
/// (§16.3). `defaulted` is the action parameter the read is passed for and its default, as
/// a config writes it, when the manifest gives it one: the argument can be left out.
/// Otherwise the config passes the data in itself. Both the checker and the constant
/// evaluator report the read through this.
pub(crate) fn no_plugin_value(
    span: Span,
    leaf: &str,
    member: &str,
    defaulted: Option<(&str, &str)>,
) -> Diagnostic {
    let diag = Diagnostic::error(
        span,
        format!("plugin {leaf} has no value \"{member}\": plugins expose no values"),
    );
    match defaulted {
        Some((param, default)) => diag.hint(format!(
            "leave the argument out: {param} defaults to {default}"
        )),
        None => diag.hint(format!(
            "pass it in yourself: a constant of your own, or env.get(\"{}_{}\")",
            leaf.to_uppercase(),
            member.to_uppercase()
        )),
    }
}

/// What `<leaf>.<member>` of a plugin whose manifest is `schema` is when the manifest declares
/// it as one of its enums or structs (§16.3), which are types: the role a fault names, and how
/// the hint writes its use.
fn plugin_type_role(
    leaf: &str,
    member: &str,
    schema: &PluginSchema,
) -> Option<(&'static str, String)> {
    if let Some(e) = schema.enums.get(member) {
        let first = e.members.first()?;
        return Some((
            "an enum",
            format!("use it as a type: {leaf}.{member}, or a member: {leaf}.{member}.{first}"),
        ));
    }
    schema
        .structs
        .contains_key(member)
        .then(|| ("a struct", format!("build it: {leaf}.{member}{{ … }}")))
}

/// `<leaf>.<member>` read as a value at `span`, where the manifest of plugin `leaf`
/// declares `member` as one of its enums or structs (§16.3): a type, reported with how to use
/// it. `None` for any other member.
pub(crate) fn plugin_type_value(
    span: Span,
    leaf: &str,
    member: &str,
    schema: &PluginSchema,
) -> Option<Diagnostic> {
    let (role, hint) = plugin_type_role(leaf, member, schema)?;
    Some(
        Diagnostic::error(
            span,
            format!("{leaf}.{member} is {role} of plugin {leaf}, not a value"),
        )
        .hint(hint),
    )
}

/// What a call of the plugin action or withable the manifest declares as `call` binds
/// against (§16.3): its parameters as declared, returning `ret`, written as `afkd doc`
/// writes it, `written`.
fn plugin_sig(call: &CallSchema, ret: Type, written: String) -> Signature {
    let params = call
        .params
        .iter()
        .map(|param| SigParam {
            name: param.name.clone(),
            ty: ParamTy::Is(match &param.ty {
                ParamType::Value(ty) => ty.checked(),
                ParamType::Handle(ty) | ParamType::Run(ty) => ty.clone(),
            }),
            mutable: false,
            named_only: param.named_only,
            presence: match (param.required, &param.default) {
                (true, _) => Presence::Required,
                (false, Some(_)) => Presence::Default,
                (false, None) => Presence::Optional,
            },
            at: None,
            ty_at: None,
        })
        .collect();
    Signature {
        params,
        rets: vec![ret],
        at: None,
        other: None,
        vars: Vec::new(),
        written: Some(written),
    }
}

/// `Repo has no field "pth"` at `span`, with the nearest of the struct's `fields`, or
/// all of them.
fn no_field(span: Span, ty: &impl std::fmt::Display, field: &str, fields: &[&str]) -> Diagnostic {
    let diag = Diagnostic::error(span, format!("{ty} has no field \"{field}\""));
    match nearest(field, fields) {
        Some(near) => diag.hint(format!("did you mean \"{near}\"?")),
        None => diag.hint(format!("its fields are {}", and_list(fields))),
    }
}

/// `codex.Agent has no field "cost"` at `span`, with the nearest of the agent's
/// `fields`, or all of them: what its sends have spent this run (§9.3).
fn no_agent_field(span: Span, ty: &Type, field: &str, fields: &[&str]) -> Diagnostic {
    let diag = Diagnostic::error(span, format!("{ty} has no field \"{field}\""));
    match (nearest(field, fields), fields) {
        (Some(near), _) => diag.hint(format!("did you mean \"{near}\"?")),
        (None, [only]) => diag.hint(format!("its only field is {only}")),
        (None, _) => diag.hint(format!("its fields are {}", and_list(fields))),
    }
}

/// A map key read or written with a dot at `span`, the whole path or target
/// (§6.5); `hint` writes it in brackets.
fn key_dot(span: Span, hint: String) -> Diagnostic {
    Diagnostic::error(span, "a map key is read with brackets").hint(hint)
}

/// `text`, the source from offset `start`, with each `.key` in `dots`, in source order,
/// written in brackets as `dots` writes the key: `SITES.blog.dir` as `SITES["blog"]["dir"]`,
/// and `counts.staging` as `counts[Staging]`. A path spread over lines inside parentheses
/// comes out on one line.
fn bracketed(text: &str, start: usize, dots: &[(Span, String)]) -> String {
    let mut out = String::with_capacity(text.len() + 4 * dots.len());
    let mut at = 0;
    for (dot, key) in dots {
        out.push_str(&text[at..dot.start - start]);
        let _ = write!(out, "[{key}]");
        at = dot.end - start;
    }
    out.push_str(&text[at..]);
    one_line(&out)
}

/// Key `name`, read with a dot off `map`, as an index of it writes the key (§6.5): a member,
/// `Staging`, for a map keyed by an enum, else a string, `"blog"`. A key read with a dot is
/// an identifier, so it needs no escape.
fn written_key(map: &Type, name: &str) -> String {
    match map {
        Type::Map(key, _) if matches!(**key, Type::Enum(_)) => name.to_owned(),
        _ => format!("\"{name}\""),
    }
}

/// `text` with each line break and the indentation around it dropped where it parts a
/// bracket or a member from what it follows, and written as one space elsewhere.
fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for piece in text
        .lines()
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
    {
        let tight =
            out.is_empty() || out.ends_with(['(', '[']) || piece.starts_with(['.', '[', ']', ')']);
        if !tight {
            out.push(' ');
        }
        out.push_str(piece);
    }
    out
}

/// A comparison, unparenthesized: the left side of a chain such as `a < b < c`.
fn is_comparison(expr: &Expr) -> bool {
    use BinaryOp::{Eq, Ge, Gt, In, Le, Lt, Ne};
    matches!(
        expr.kind,
        ExprKind::Binary {
            op: Eq | Ne | Lt | Le | Gt | Ge | In,
            ..
        }
    )
}

/// The type an empty `[ ]` or `{ }`, parentheses stripped, shows of itself: a list or a map
/// whose items it does not give. `None` for any other expression.
fn empty_collection(expr: &Expr) -> Option<Type> {
    match &strip_parens(expr).kind {
        ExprKind::List(items) if items.is_empty() => Some(Type::List(Box::new(Type::Unknown))),
        ExprKind::Map(entries) if entries.is_empty() => {
            Some(Type::Map(Box::new(Type::Unknown), Box::new(Type::Unknown)))
        }
        _ => None,
    }
}

/// `[ ]` or `{ }`.
fn is_empty_literal(expr: &Expr) -> bool {
    match &strip_parens(expr).kind {
        ExprKind::List(items) => items.is_empty(),
        ExprKind::Map(entries) => entries.is_empty(),
        _ => false,
    }
}

/// The type of enum `decl` of package `pkg`, at `local` when it is a local one (§4.4).
fn enum_type(pkg: &str, decl: &ast::Decl, local: Option<(FileId, usize)>) -> Type {
    let DeclValue::Enum(e) = &decl.value else {
        unreachable!("only an enum declaration has an enum type");
    };
    Type::Enum(Arc::new(EnumType {
        name: Some((pkg.to_owned(), decl.name.name.clone())),
        local,
        members: e.members.iter().map(|m| m.name.name.clone()).collect(),
        carries: e.members.iter().any(|m| !m.values.is_empty()),
    }))
}

/// `Target has no member "stagng"` at `span`, `ty` being enum `e` as the message names it,
/// with its nearest member or all of them, each written after `prefix`: `.` or `Target.`.
pub(crate) fn no_member_of(
    span: Span,
    ty: &impl std::fmt::Display,
    e: &EnumType,
    member: &str,
    prefix: &str,
) -> Diagnostic {
    let members: Vec<&str> = e.members.iter().map(String::as_str).collect();
    let hint = if let Some(near) = nearest(member, &members) {
        format!("did you mean {prefix}{near}?")
    } else {
        let all: Vec<String> = members.iter().map(|m| format!("{prefix}{m}")).collect();
        let all: Vec<&str> = all.iter().map(String::as_str).collect();
        format!("its members are {}", and_list(&all))
    };
    Diagnostic::error(span, format!("{ty} has no member \"{member}\"")).hint(hint)
}

/// `write Production` for a plain string literal `value` whose text is a member of
/// `other`, an enum it is used as.
fn enum_literal_hint(value: &Expr, other: &Type) -> Option<String> {
    let Type::Enum(e) = other else {
        return None;
    };
    let ExprKind::Str(lit) = &strip_parens(value).kind else {
        return None;
    };
    let text = lit.plain().filter(|text| e.has(text))?;
    Some(format!("write {text}"))
}

/// Whether `sh` command text holds shell syntax, which no std function stands for.
fn has_shell_feature(text: &str) -> bool {
    const SHELL: [&str; 9] = ["$", "*", "?", "|", "&&", ";", "<", ">", "`"];
    SHELL.iter().any(|feature| text.contains(feature))
}

/// The std function a command, as its words, duplicates (§14.1).
fn std_command(words: &[&str]) -> Option<&'static str> {
    Some(match words {
        ["git", "fetch", ..] => "git.fetch",
        ["git", "merge-base", "--is-ancestor", ..] => "git.is_merged",
        ["mkdir", ..] => "fs.make_dir",
        ["rmdir", ..] => "fs.remove_dir",
        ["rm", flags @ ..] if flags.iter().any(|w| is_recursive_flag(w)) => "fs.remove_dir",
        ["rm", ..] => "fs.remove_file",
        _ => return None,
    })
}

/// `-r`, `-R`, `--recursive`, or a short flag group holding one: `-rf`.
fn is_recursive_flag(word: &str) -> bool {
    match word.strip_prefix("--") {
        Some(long) => long == "recursive",
        None => word.starts_with('-') && word.contains(['r', 'R']),
    }
}

/// `true` or `false` as written.
fn literal_bool(expr: &Expr) -> Option<bool> {
    match strip_parens(expr).kind {
        ExprKind::Bool(value) => Some(value),
        _ => None,
    }
}

/// The hint for a call, written back as `form`, whose `ty` value is never used
/// (§7.9): a `result[T, E]` is matched, and an error is checked against `nil`.
fn unused_hint(ty: &Type, form: &str) -> String {
    let error = match ty {
        Type::Optional(inner) => matches!(**inner, Type::Error(_)),
        ty => matches!(ty, Type::Error(_)),
    };
    if let Type::Result(value, error) = ty {
        // An error type's failure reads as its message; any other `E` is the caller's.
        let on_err = if matches!(**error, Type::Error(_)) {
            "fail(e.message)"
        } else {
            "…"
        };
        // A result that gives nothing has nothing to read on `Ok`.
        let on_ok = if **value == Type::Nil {
            "Ok() => { }"
        } else if **value == Type::Discard {
            "Ok(_) => …"
        } else {
            "Ok(v) => …"
        };
        format!(
            "match it, as in match {form} {{ {on_ok}; Err(e) => {on_err} }}, or drop it with _ = {form}"
        )
    } else if error {
        format!(
            "check it, as in err := {form} then if err != nil {{ fail(err.message) }}, or drop it with _ = {form}"
        )
    } else {
        format!("use it, as in a condition or an assignment, or drop it with _ = {form}")
    }
}

/// What [`Checker::judge_pattern`] found of a pattern that takes a case.
struct Judged {
    /// The case it takes, as a message names it.
    case: String,
    /// The types its places bind, in order.
    places: Vec<Type>,
    /// Whether it has a literal place, so it takes the case only for the values it names.
    literal: bool,
}

/// The cases a `match` takes (§7.12).
enum Cases {
    /// A `result[T, E]`'s `Ok`, holding a `T`, and `Err`, holding an `E`.
    Result(Box<Type>, Box<Type>),
    /// An enum's members.
    Enum(Arc<EnumType>),
    /// A value of no type, or not a result or an enum, which is reported: its arms are not
    /// judged.
    Open,
}

impl Cases {
    /// Every case, as a match's message names it: `Ok`, `Err`, `Low`.
    fn all(&self) -> Vec<String> {
        match self {
            Self::Result(..) => [parser::OK_MEMBER, parser::ERR_MEMBER]
                .map(str::to_owned)
                .into(),
            Self::Enum(e) => e.members.clone(),
            Self::Open => Vec::new(),
        }
    }
}

/// `a, b`, one name per value of `n`, for a destructuring's hint.
fn names_for(n: usize) -> String {
    let names: Vec<_> = (b'a'..=b'z')
        .take(n)
        .map(|c| char::from(c).to_string())
        .collect();
    names.join(", ")
}

/// The places `stmt` itself passes with `mut` (§6.6): the argument of each call among
/// its expressions, however deep in them, and none inside a block of the statement.
fn mut_places(stmt: &Stmt) -> Vec<&Expr> {
    fn collect<'s>(expr: &'s Expr, out: &mut Vec<&'s Expr>) {
        if let ExprKind::Call { args, .. } = &expr.kind {
            out.extend(
                args.iter()
                    .filter(|a| a.mutable.is_some())
                    .map(|a| &a.value),
            );
        }
        for inner in expr.subexprs() {
            collect(inner, out);
        }
    }
    let mut out = Vec::new();
    for expr in stmt.exprs() {
        collect(expr, &mut out);
    }
    if let StmtKind::Match(stmt) = &stmt.kind {
        for guard in stmt.arms.iter().filter_map(|arm| arm.guard.as_ref()) {
            collect(guard, &mut out);
        }
    }
    out
}

/// The local `place` is rooted at, if it is a name followed by fields and indexes.
fn place_root(place: &Expr) -> Option<&str> {
    let mut root = place;
    while let ExprKind::Field { base, .. } | ExprKind::Index { base, .. } = &root.kind {
        root = base;
    }
    match &root.kind {
        ExprKind::Name(name) => Some(name),
        _ => None,
    }
}

/// One step of a place from its root: a field, or an item by any key or index.
#[derive(Clone, Copy)]
enum Step<'e> {
    /// A field by name; `None` for a member that is not written as one.
    Field(Option<&'e str>),
    Item,
}

/// The root of `place` and its steps from it, if it is a name followed by fields and
/// indexes.
fn mut_path(place: &Expr) -> Option<(&str, Vec<Step<'_>>)> {
    let mut steps = Vec::new();
    let mut root = place;
    loop {
        match &root.kind {
            ExprKind::Field { base, member } => {
                steps.push(Step::Field(match member {
                    Member::Name(name) => Some(name.name.as_str()),
                    Member::Copy { .. } => None,
                }));
                root = base;
            }
            ExprKind::Index { base, .. } => {
                steps.push(Step::Item);
                root = base;
            }
            ExprKind::Name(name) => {
                steps.reverse();
                return Some((name, steps));
            }
            _ => return None,
        }
    }
}

/// Whether the places with steps `a` and `b` from one root may share a value: one holds
/// the other, any two items counting as the same one.
fn overlap(a: &[Step<'_>], b: &[Step<'_>]) -> bool {
    a.iter().zip(b).all(|pair| match pair {
        (Step::Item, Step::Item) => true,
        (Step::Field(x), Step::Field(y)) => x.is_none() || y.is_none() || x == y,
        _ => false,
    })
}

/// Where `stmts` first assign local `name`, a nested block included: the target of the
/// first `=`, `+=`, `-=` or destructuring that does, or the place a call passes with `mut`
/// that is rooted at it, a statement's own before the blocks inside it.
fn assignment(stmts: &[Stmt], name: &str) -> Option<Span> {
    let target = |t: &&Expr| matches!(&t.kind, ExprKind::Name(n) if n == name);
    assignments(stmts, None, &mut |stmt, _| {
        let found = match &stmt.kind {
            StmtKind::Assign { target: t, .. } => Some(t).filter(target),
            StmtKind::AssignMany { targets, .. } => targets.iter().find(target),
            _ => None,
        };
        let found = found.map(|t| t.span).or_else(|| {
            mut_places(stmt)
                .into_iter()
                .find(|place| place_root(place) == Some(name))
                .map(|place| place.span)
        });
        found.map_or(ControlFlow::Continue(()), ControlFlow::Break)
    })
    .break_value()
}

/// Hands `visit` each `=`, `+=`, `-=`, destructuring and `:=` of `stmts`, the statements of
/// `block`, and each other statement that passes a place with `mut`, with the block it is a
/// statement of (`None` for a `match` arm's statement), in the order they are written: a
/// statement's own before the blocks inside it, the blocks of an `if`, `match` or `with`
/// value included, a local definition's not entered. Stops at the first `visit` that
/// breaks, with its value.
fn assignments<'s, B>(
    stmts: &'s [Stmt],
    block: Option<&'s Block>,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for stmt in stmts {
        stmt_assignments(stmt, block, visit)?;
    }
    ControlFlow::Continue(())
}

fn block_assignments<'s, B>(
    block: &'s Block,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    assignments(&block.stmts, Some(block), visit)
}

fn stmt_assignments<'s, B>(
    stmt: &'s Stmt,
    block: Option<&'s Block>,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if matches!(
        stmt.kind,
        StmtKind::Assign { .. } | StmtKind::AssignMany { .. } | StmtKind::Let { .. }
    ) || !mut_places(stmt).is_empty()
    {
        visit(stmt, block)?;
    }
    for value in stmt.exprs() {
        expr_assignments(value, visit)?;
    }
    match &stmt.kind {
        StmtKind::If(stmt) => if_assignments(stmt, visit),
        StmtKind::Match(stmt) => arm_assignments(stmt, visit),
        StmtKind::For(stmt) => block_assignments(&stmt.body, visit),
        StmtKind::Parallel { body, .. } => parallel_assignments(body, visit),
        StmtKind::With { body, .. } | StmtKind::Jailed { body, .. } | StmtKind::Block(body) => {
            block_assignments(body, visit)
        }
        _ => ControlFlow::Continue(()),
    }
}

/// [`assignments`] in the branches of a `parallel`, a statement or a value.
fn parallel_assignments<'s, B>(
    body: &'s ParallelBody,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match body {
        ParallelBody::Block(block) => block_assignments(block, visit),
        ParallelBody::For(stmt) => block_assignments(&stmt.body, visit),
    }
}

/// [`assignments`] in the blocks of each `if`, `match` or `with` value in `expr`.
fn expr_assignments<'s, B>(
    expr: &'s Expr,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    match &expr.kind {
        ExprKind::If(stmt) => if_assignments(stmt, visit)?,
        ExprKind::Match(stmt) => arm_assignments(stmt, visit)?,
        ExprKind::With(with) => block_assignments(&with.body, visit)?,
        ExprKind::Jailed(jailed) => block_assignments(&jailed.body, visit)?,
        ExprKind::Parallel(parallel) => parallel_assignments(&parallel.body, visit)?,
        _ => {}
    }
    for inner in expr.subexprs() {
        expr_assignments(inner, visit)?;
    }
    ControlFlow::Continue(())
}

fn if_assignments<'s, B>(
    stmt: &'s IfStmt,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    block_assignments(&stmt.then, visit)?;
    match &stmt.else_ {
        Some(Else::If(next)) => if_assignments(next, visit),
        Some(Else::Block(block)) => block_assignments(block, visit),
        None => ControlFlow::Continue(()),
    }
}

fn arm_assignments<'s, B>(
    stmt: &'s MatchStmt,
    visit: &mut impl FnMut(&'s Stmt, Option<&'s Block>) -> ControlFlow<B>,
) -> ControlFlow<B> {
    for arm in &stmt.arms {
        if let Some(guard) = &arm.guard {
            expr_assignments(guard, visit)?;
        }
        stmt_assignments(&arm.body, None, visit)?;
    }
    ControlFlow::Continue(())
}

/// Whether `expr` is `nil`, parentheses aside.
pub(crate) fn is_nil(expr: &Expr) -> bool {
    matches!(strip_parens(expr).kind, ExprKind::Nil)
}

/// What ended every path through a block, so the code after it never runs (§18.3).
#[derive(Debug, Clone, Copy)]
struct End {
    kind: EndKind,
    /// The statement that ended them: the `return`, `break`, `continue` or `fail(…)`, or the
    /// `if`.
    span: Span,
}

#[derive(Debug, Clone, Copy)]
enum EndKind {
    Return,
    Break,
    Continue,
    Fail,
    /// A call of a proc that returns `!` (§8.1), with its callee's span.
    Call(Span),
    /// An `if`/`else` each of whose branches ends.
    If,
    /// A `match` each of whose arms ends.
    Match,
}

/// How a proc that returns `!` ends each path (§8.1): the hint of the error for one that
/// can reach its end.
const NEVER_ENDS_HINT: &str = "end every path with fail(…) or a call to a proc that returns !";

/// How the message of a value a statement never uses starts and ends, which
/// [`is_unread_result`] reads.
const UNUSED_HEAD: &str = "the ";
const UNUSED_TAIL: &str = " is never used";

/// Whether `diagnostic` is the error for a `result` a statement never reads (§4.2). The
/// repo's own files, fences and examples must give none.
#[must_use]
pub fn is_unread_result(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Error
        && diagnostic
            .message
            .strip_prefix(UNUSED_HEAD)
            .is_some_and(|rest| rest.starts_with("result[") && rest.ends_with(UNUSED_TAIL))
}

/// How [`Checker::never_runs`]'s warning starts and ends, which
/// [`is_code_that_never_runs`] reads.
const NEVER_RUNS_HEAD: &str = "code after ";
const NEVER_RUNS_TAIL: &str = " never runs";

/// Whether `diagnostic` is the warning for code that never runs (§18.3). The repo's own
/// files and examples must give none.
#[must_use]
pub fn is_code_that_never_runs(diagnostic: &Diagnostic) -> bool {
    diagnostic.severity == Severity::Warning
        && diagnostic.message.starts_with(NEVER_RUNS_HEAD)
        && diagnostic.message.ends_with(NEVER_RUNS_TAIL)
}

fn call_args(call: &Expr) -> &[Arg] {
    match &call.kind {
        ExprKind::Call { args, .. } => args,
        _ => &[],
    }
}

fn same_args(a: &[Arg], b: &[Arg]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(a, b)| {
            a.name.as_ref().map(|n| &n.name) == b.name.as_ref().map(|n| &n.name)
                && same_expr(&a.value, &b.value)
        })
}

/// Whether `a` and `b` are the same expression, spans aside.
#[expect(
    clippy::many_single_char_names,
    reason = "every arm names a pair's sides `a` and `b`, and a duration's units `u` and `v`"
)]
fn same_expr(a: &Expr, b: &Expr) -> bool {
    use ExprKind as K;
    match (&a.kind, &b.kind) {
        (K::Int(a), K::Int(b)) => a == b,
        (K::Duration { value: a, unit: u }, K::Duration { value: b, unit: v }) => a == b && u == v,
        (K::Str(a), K::Str(b)) => same_str(a, b),
        (K::Bool(a), K::Bool(b)) => a == b,
        (K::SelfRef, K::SelfRef) => true,
        (K::Name(a), K::Name(b)) => a == b,
        (K::List(a), K::List(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_expr(a, b))
        }
        (K::Map(a), K::Map(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| a.key.name == b.key.name && same_expr(&a.value, &b.value))
        }
        (
            K::StructLit {
                name: m,
                types: s,
                fields: a,
            },
            K::StructLit {
                name: n,
                types: t,
                fields: b,
            },
        ) => {
            kind_text(m) == kind_text(n)
                && s == t
                && a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| a.name.name == b.name.name && same_expr(&a.value, &b.value))
        }
        (K::Paren(a), K::Paren(b)) | (K::Ask(a), K::Ask(b)) => same_expr(a, b),
        (K::Unary { op: p, operand: a }, K::Unary { op: q, operand: b }) => {
            p == q && same_expr(a, b)
        }
        (
            K::Binary {
                op: p,
                lhs: a,
                rhs: c,
                ..
            },
            K::Binary {
                op: q,
                lhs: b,
                rhs: d,
                ..
            },
        ) => p == q && same_expr(a, b) && same_expr(c, d),
        (K::Field { base: a, member: m }, K::Field { base: b, member: n }) => {
            member_key(m) == member_key(n) && same_expr(a, b)
        }
        (K::Index { base: a, index: c }, K::Index { base: b, index: d }) => {
            same_expr(a, b) && same_expr(c, d)
        }
        (K::Call { callee: a, args: c }, K::Call { callee: b, args: d }) => {
            same_expr(a, b) && same_args(c, d)
        }
        _ => false,
    }
}

fn same_str(a: &StrLit, b: &StrLit) -> bool {
    a.kind == b.kind
        && a.parts.len() == b.parts.len()
        && a.parts.iter().zip(&b.parts).all(|(a, b)| match (a, b) {
            (StrPart::Text(a), StrPart::Text(b)) => a == b,
            (StrPart::Interp(a), StrPart::Interp(b)) => same_expr(a, b),
            _ => false,
        })
}
