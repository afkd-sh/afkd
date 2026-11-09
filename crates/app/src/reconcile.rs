//! The reload reconcile model: what a reloaded config means for the services already
//! running. [`reconcile`] sorts the service ids into `added`, `replaced`, `orphaned`,
//! `dropped` and `adopted`, and answers which `changed` and which running ones went `stale`.
//! [`effective_def`] is what those compare: the service block, every shared definition it
//! reaches, and the global `runs_dir`, span-stripped, so drift means semantic drift and a
//! reflowed comment costs no restart. The `reconcile_matrix` child is the specification.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use afkd_engine::sync::lock;
use afkd_lang::ast::DefKind;
use afkd_lang::consts::{BoundProc, Instance, ProcRef};
use afkd_lang::ir;
use afkd_lang::{
    Agent, Config, RunsDirSetting, Sandbox, Service, SettingsSchema, StripSpans, Value, Workflow,
};

// The reload-staleness spec, the Axis 1–6 matrix over `reconcile` and `effective_def`, in a
// file of its own since it is long.
#[cfg(test)]
mod reconcile_matrix;

/// The config-of-record: the last-good [`Config`] and the shared orphan stash, swapped on a
/// successful reload.
#[derive(Default)]
pub(crate) struct ConfigOfRecord {
    /// The last-good config, the reconcile baseline.
    pub config: Config,
    /// The orphan stash, shared with the host's reporter so the reload path and an orphan's
    /// stop edge mutate one map. Only ever installed into, never swapped.
    pub orphan_defs: Arc<OrphanStash>,
}

/// The [`EffectiveDef`] of every orphaned service still running, the baseline a re-adopt
/// compares against, so one pasted back verbatim reports the drift it really has. A name is
/// here iff it is absent from the config and still running; it also leaves the moment its
/// instance stops ([`release`](Self::release)). Shared across threads, its lock
/// poison-tolerant so one panicking holder cannot wedge the reload path.
#[derive(Default)]
pub(crate) struct OrphanStash(std::sync::Mutex<HashMap<String, EffectiveDef>>);

impl OrphanStash {
    /// A stash pre-filled with `defs`, for the tests.
    #[cfg(test)]
    pub(crate) fn new(defs: HashMap<String, EffectiveDef>) -> Self {
        Self(std::sync::Mutex::new(defs))
    }

    /// A clone of the stash, so a reader does not hold the lock across its work.
    pub(crate) fn snapshot(&self) -> HashMap<String, EffectiveDef> {
        lock(&self.0).clone()
    }

    /// Installs a freshly reconciled stash. A [`release`](Self::release) during that reconcile
    /// is overwritten, so one entry can outlive its stop edge; harmless, since the card is
    /// gone and the next reload prunes it.
    pub(crate) fn install(&self, next: HashMap<String, EffectiveDef>) {
        *lock(&self.0) = next;
    }

    /// Releases `name`'s entry, reporting whether it was a live orphan: the host drops the
    /// card iff this is `true`.
    pub(crate) fn release(&self, name: &str) -> bool {
        lock(&self.0).remove(name).is_some()
    }
}

/// A service's effective definition: its block, the agents, sandboxes and procs it reaches,
/// and the global `runs_dir` its runs are written under, so an edit to any of them is drift.
/// Stored span-stripped, so `PartialEq` is semantic identity and a comment added above a
/// service costs no restart. Also stashed for an orphan, so a re-adopt is a comparison, not a
/// presumption. A provider-declared setting compares by value, `every "60s"` equal to
/// `every "1m"`; an undeclared one keeps its spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveDef {
    service: Service,
    /// The reachable procs, sorted by name, so a shared proc's edit drifts every caller.
    workflows: Vec<Workflow>,
    /// The referenced agents, sorted by name.
    agents: Vec<Agent>,
    /// The referenced sandboxes, sorted by name.
    sandboxes: Vec<Sandbox>,
    /// The global run base, which no service block reaches but which decides where every
    /// next run is written: its edit drifts every service, running ones `stale` too.
    runs_dir: Option<RunsDirSetting>,
}

impl EffectiveDef {
    /// This definition with `autostart` erased, a running instance's view of its config:
    /// `autostart` is read only at boot. A clone-and-erase projection, so `stale ⊆ changed`
    /// holds by construction and a new field is compared by default.
    fn autostart_blind(&self) -> Self {
        let mut blind = self.clone();
        blind.service.autostart = false;
        blind
    }
}

/// The distinct shared-resource names a service reaches.
#[derive(Default)]
pub(crate) struct ReachableRefs {
    workflows: Vec<String>,
    /// Each agent named, a compiled-in kind's `session` agent too.
    pub(crate) agents: Vec<String>,
    /// Each agent named other than as a compiled-in kind's `session` agent: the uses
    /// its `session` setting governs, since a send to a session continues that session
    /// (§7.5).
    pub(crate) used_agents: Vec<String>,
    pub(crate) sandboxes: Vec<String>,
}

/// Computes a service's [`EffectiveDef`] against `config`: walks its code and the procs it
/// reaches, once each, and snapshots what they reference, plus the global `runs_dir`. Pure.
pub(crate) fn effective_def(config: &Config, service: &Service) -> EffectiveDef {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    // The whole-service `sandbox NAME` wraps every slot later, so the code never names it,
    // but an edit to that policy still changes the service and must drift.
    if let Some(name) = &service.sandbox {
        push_unique(&mut refs.sandboxes, name);
    }
    for body in service.bodies() {
        collect_reachable_refs(body, config, &mut refs, &mut seen_workflows);
    }
    EffectiveDef {
        service: service.clone().stripped(),
        workflows: resolve_sorted(&refs.workflows, &config.workflows, |w| &w.name).stripped(),
        agents: resolve_sorted(&refs.agents, &config.agents, |a| &a.name).stripped(),
        sandboxes: resolve_sorted(&refs.sandboxes, &config.sandboxes, |s| &s.name).stripped(),
        // Stripped like the rest, for the callers that pass a non-canonical config.
        runs_dir: config.runs_dir.clone().stripped(),
    }
}

/// Resolves `names` in `defs`, dropping the gone ones, sorted so comparison is structural.
fn resolve_sorted<T: Clone>(names: &[String], defs: &[T], name_of: impl Fn(&T) -> &str) -> Vec<T> {
    let mut out: Vec<T> = names
        .iter()
        .filter_map(|n| defs.iter().find(|d| name_of(d) == n.as_str()).cloned())
        .collect();
    out.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    out
}

/// Reaches the proc `name` once: records it and walks its code; a seen name is skipped, which
/// terminates a reference cycle.
fn reach_workflow<'a>(
    name: &'a str,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    if !seen_workflows.contains(&name) {
        push_unique(&mut refs.workflows, name);
        seen_workflows.push(name);
        if let Some(wf) = config.workflows.iter().find(|w| w.name == name) {
            collect_reachable_refs(&wf.code, config, refs, seen_workflows);
        }
    }
}

/// Walks a code body for the shared resources it names: agents and sandboxes by identity, and
/// each proc it calls or holds, in turn. Syntactic: a reference in a branch that never runs
/// still counts. Deliberately exhaustive, no `_ =>` and no `..`: staleness must have no
/// false negatives, so a new IR form does not build until it is classified.
#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
pub(crate) fn collect_reachable_refs<'a>(
    code: &'a ir::Code,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    let ir::Code {
        file: _,
        line: _,
        params,
        slot_params: _,
        passed_run: _,
        body,
    } = code;
    for ir::Param {
        name: _,
        named_only: _,
        default,
    } in params
    {
        if let Some(value) = default {
            value_refs(value, config, refs, seen_workflows);
        }
    }
    block_refs(body, config, refs, seen_workflows);
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn block_refs<'a>(
    block: &'a ir::Block,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    let ir::Block { stmts } = block;
    for ir::Stmt { kind, line: _ } in stmts {
        stmt_refs(kind, config, refs, seen_workflows);
    }
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn stmt_refs<'a>(
    stmt: &'a ir::StmtKind,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match stmt {
        ir::StmtKind::Let { name: _, value }
        | ir::StmtKind::LetMany { names: _, value }
        | ir::StmtKind::Discard(value)
        | ir::StmtKind::Expr(value) => expr_refs(value, config, refs, seen_workflows),
        ir::StmtKind::Assign {
            target,
            op: _,
            value,
        } => {
            expr_refs(target, config, refs, seen_workflows);
            expr_refs(value, config, refs, seen_workflows);
        }
        ir::StmtKind::AssignMany { targets, value } => {
            for target in targets.iter().flatten() {
                expr_refs(target, config, refs, seen_workflows);
            }
            expr_refs(value, config, refs, seen_workflows);
        }
        ir::StmtKind::If(stmt) => if_refs(stmt, config, refs, seen_workflows),
        ir::StmtKind::Match { value, arms } => {
            expr_refs(value, config, refs, seen_workflows);
            for ir::MatchArm { pattern: _, body } in arms {
                block_refs(body, config, refs, seen_workflows);
            }
        }
        ir::StmtKind::For(stmt) => for_refs(stmt, config, refs, seen_workflows),
        ir::StmtKind::Parallel { max, body } => {
            if let Some(max) = max {
                expr_refs(max, config, refs, seen_workflows);
            }
            match body {
                ir::ParallelBody::Block(block) => block_refs(block, config, refs, seen_workflows),
                ir::ParallelBody::For(stmt) => for_refs(stmt, config, refs, seen_workflows),
            }
        }
        ir::StmtKind::With { scope, body } => {
            expr_refs(scope, config, refs, seen_workflows);
            block_refs(body, config, refs, seen_workflows);
        }
        ir::StmtKind::Return(values) => {
            for value in values {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        ir::StmtKind::Fail(reason) => {
            if let Some(reason) = reason {
                expr_refs(reason, config, refs, seen_workflows);
            }
        }
        ir::StmtKind::Block(body) => block_refs(body, config, refs, seen_workflows),
        ir::StmtKind::Shell(parts) => part_refs(parts, config, refs, seen_workflows),
        ir::StmtKind::Break => {}
    }
}

fn if_refs<'a>(
    stmt: &'a ir::If,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    let ir::If { cond, then, else_ } = stmt;
    expr_refs(cond, config, refs, seen_workflows);
    block_refs(then, config, refs, seen_workflows);
    match else_ {
        Some(ir::Else::If(stmt)) => if_refs(stmt, config, refs, seen_workflows),
        Some(ir::Else::Block(block)) => block_refs(block, config, refs, seen_workflows),
        None => {}
    }
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn for_refs<'a>(
    stmt: &'a ir::For,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    let ir::For {
        binds: _,
        iter,
        body,
    } = stmt;
    match iter {
        ir::Iter::Expr(value) => expr_refs(value, config, refs, seen_workflows),
        ir::Iter::Range { lo, hi } => {
            expr_refs(lo, config, refs, seen_workflows);
            expr_refs(hi, config, refs, seen_workflows);
        }
    }
    block_refs(body, config, refs, seen_workflows);
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn expr_refs<'a>(
    expr: &'a ir::Expr,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match expr {
        ir::Expr::Value(value) => value_refs(value, config, refs, seen_workflows),
        ir::Expr::Def(def) => def_ref(def, config, refs, seen_workflows),
        // A local's agent, made as its code runs, is reached as a declared one is.
        ir::Expr::Agent(made) => {
            let ir::MadeAgent { base, args, tools } = &**made;
            tool_item_refs(tools.as_ref(), config, refs, seen_workflows);
            push_unique(&mut refs.agents, &base.origin.identity);
            push_unique(&mut refs.used_agents, &base.origin.identity);
            for ir::MadeArg {
                key: _,
                line: _,
                value,
                word: _,
            } in args
            {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        // A local's binding site is walked.
        ir::Expr::Local(_) | ir::Expr::SelfRef => {}
        ir::Expr::EnvGet(inner)
        | ir::Expr::Ok(inner)
        | ir::Expr::Err(inner)
        | ir::Expr::JsonDecode {
            text: inner,
            shape: _,
        }
        | ir::Expr::Field {
            base: inner,
            name: _,
        }
        | ir::Expr::Unary {
            op: _,
            operand: inner,
        } => expr_refs(inner, config, refs, seen_workflows),
        ir::Expr::List(items)
        | ir::Expr::Member {
            name: _,
            values: items,
        } => {
            for item in items {
                expr_refs(item, config, refs, seen_workflows);
            }
        }
        ir::Expr::Map(entries) => {
            for (_, value) in entries {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        ir::Expr::Str(parts) | ir::Expr::Shell(parts) => {
            part_refs(parts, config, refs, seen_workflows);
        }
        ir::Expr::Binary { op: _, lhs, rhs }
        | ir::Expr::UnwrapOr {
            result: lhs,
            fallback: rhs,
        } => {
            expr_refs(lhs, config, refs, seen_workflows);
            expr_refs(rhs, config, refs, seen_workflows);
        }
        ir::Expr::Index { base, index } => {
            expr_refs(base, config, refs, seen_workflows);
            expr_refs(index, config, refs, seen_workflows);
        }
        ir::Expr::Call { callee, args } => {
            callee_refs(callee, config, refs, seen_workflows);
            let rest = match opened_agent(callee, args) {
                Some(identity) => {
                    push_unique(&mut refs.agents, identity);
                    agent_tool_refs(identity, config, refs, seen_workflows);
                    &args[1..]
                }
                None => args,
            };
            for ir::Arg { name: _, value } in rest {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        ir::Expr::Send {
            agent,
            prompt,
            settings,
            tools,
        } => {
            tool_item_refs(tools.as_ref(), config, refs, seen_workflows);
            expr_refs(agent, config, refs, seen_workflows);
            expr_refs(prompt, config, refs, seen_workflows);
            for ir::MadeArg {
                key: _,
                line: _,
                value,
                word: _,
            } in settings
            {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        ir::Expr::JsonEncode {
            value,
            indent,
            shape: _,
        } => {
            expr_refs(value, config, refs, seen_workflows);
            if let Some(indent) = indent {
                expr_refs(indent, config, refs, seen_workflows);
            }
        }
        ir::Expr::Fail(reason) => {
            if let Some(reason) = reason {
                expr_refs(reason, config, refs, seen_workflows);
            }
        }
        ir::Expr::If(stmt) => if_refs(stmt, config, refs, seen_workflows),
        ir::Expr::Match { value, arms } => {
            expr_refs(value, config, refs, seen_workflows);
            for ir::MatchArm { pattern: _, body } in arms {
                block_refs(body, config, refs, seen_workflows);
            }
        }
        ir::Expr::With { scope, body } => {
            expr_refs(scope, config, refs, seen_workflows);
            block_refs(body, config, refs, seen_workflows);
        }
    }
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn callee_refs<'a>(
    callee: &'a ir::Callee,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match callee {
        ir::Callee::Proc(identity) => reach_workflow(identity, config, refs, seen_workflows),
        ir::Callee::Slot { instance, slot: _ } => expr_refs(instance, config, refs, seen_workflows),
        ir::Callee::Value(value) => expr_refs(value, config, refs, seen_workflows),
        // A std function or a plugin action names no config definition.
        ir::Callee::Std { ns: _, name: _ }
        | ir::Callee::Plugin {
            install: _,
            action: _,
        } => {}
    }
}

fn part_refs<'a>(
    parts: &'a [ir::Part],
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    for part in parts {
        match part {
            ir::Part::Text(_) => {}
            ir::Part::Interp(value) => expr_refs(value, config, refs, seen_workflows),
        }
    }
}

/// Walks a value known at load for the procs it holds, in a list, map, struct, enum member,
/// instance or bound proc.
#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn value_refs<'a>(
    value: &'a Value,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match value {
        Value::Proc(ProcRef::Named(identity)) => {
            reach_workflow(identity, config, refs, seen_workflows);
        }
        Value::List(items)
        | Value::Member {
            name: _,
            values: items,
        } => {
            for item in items {
                value_refs(item, config, refs, seen_workflows);
            }
        }
        Value::Map(entries)
        | Value::Struct {
            name: _,
            fields: entries,
        } => {
            for item in entries.values() {
                value_refs(item, config, refs, seen_workflows);
            }
        }
        Value::Instance(instance) => {
            let Instance {
                schema: _,
                identity: _,
                fields,
                slots,
            } = &**instance;
            for item in fields.values() {
                value_refs(item, config, refs, seen_workflows);
            }
            for identity in slots.values() {
                reach_workflow(identity, config, refs, seen_workflows);
            }
        }
        Value::Bound(bound) => {
            let BoundProc { proc, values } = &**bound;
            if let ProcRef::Named(identity) = proc {
                reach_workflow(identity, config, refs, seen_workflows);
            }
            for item in values.values() {
                value_refs(item, config, refs, seen_workflows);
            }
        }
        // A scalar names nothing, nor does a std error's text, and the IR builder names every
        // local proc, so a built program holds none.
        Value::Proc(ProcRef::Local(_, _))
        | Value::Error(_)
        | Value::Int(_)
        | Value::Float(_)
        | Value::Bool(_)
        | Value::Str(_)
        | Value::Duration(_)
        | Value::Nil => {}
    }
}

/// The agent a compiled-in kind's `session` makes a session with, when its first
/// argument, the positional `agent`, is the agent's own name: a value that only holds the
/// agent, such as a local or a proc's return, is walked as any other.
fn opened_agent<'a>(callee: &ir::Callee, args: &'a [ir::Arg]) -> Option<&'a str> {
    let ir::Callee::Std {
        ns: Some("claude" | "codex"),
        name: "session",
    } = callee
    else {
        return None;
    };
    match args.first().map(|a| &a.value) {
        Some(ir::Expr::Def(ir::DefRef {
            kind: DefKind::Agent,
            identity,
        })) => Some(identity),
        _ => None,
    }
}

/// Records a definition named in code, and an agent's tools reach their procs (§9.8). A queue
/// or service reference is daemon control, which no effective def closes over.
fn def_ref<'a>(
    def: &ir::DefRef,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    let ir::DefRef { kind, identity } = def;
    match kind {
        DefKind::Agent => {
            push_unique(&mut refs.agents, identity);
            push_unique(&mut refs.used_agents, identity);
            agent_tool_refs(identity, config, refs, seen_workflows);
        }
        DefKind::Sandbox => push_unique(&mut refs.sandboxes, identity),
        DefKind::Queue | DefKind::Service => {}
    }
}

/// Walks the procs agent `identity` calls as tools (§9.8), each with the values a `bind` set.
fn agent_tool_refs<'a>(
    identity: &str,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    let tools = config.agents.iter().filter(|agent| agent.name == identity);
    for tool in tools.flat_map(|agent| &agent.tools) {
        value_refs(&tool.proc, config, refs, seen_workflows);
    }
}

/// Walks the procs of `tools`, a `~tools` written in code (§9.8).
fn tool_item_refs<'a>(
    tools: Option<&'a ir::ToolList>,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    // A tool's definition names nothing: only its proc reaches code.
    for item in tools.into_iter().flat_map(|tools| &tools.items) {
        expr_refs(&item.proc, config, refs, seen_workflows);
    }
}

/// Pushes `name` onto `out` unless present.
fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_owned());
    }
}

/// The result of reconciling a reloaded config against the running set:
/// - `added`: a new id, inserted as Stopped;
/// - `replaced`: an id in both, its recipe replaced;
/// - `orphaned`: a removed id still running, kept and flagged;
/// - `dropped`: a removed id not running, its card dropped;
/// - `adopted`: a returning id whose orphan still runs, re-bound, compared against the stash;
/// - `stale`: the running ids of `replaced ∪ adopted` whose instance would behave
///   differently, by the autostart-blind def: the 🕸️ marker;
/// - `changed`: the ids of `replaced ∪ adopted` whose definition differs at all, whatever
///   their run state: the reload summary's count;
/// - `orphan_defs`: the stash for the next config-of-record.
pub(crate) struct Reconcile {
    pub added: Vec<String>,
    /// Ids present in both configs. The reload needs no per-id action for them, since the
    /// config-of-record is swapped whole.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "read only by this module's tests and its `reconcile_matrix` child"
        )
    )]
    pub replaced: Vec<String>,
    pub orphaned: Vec<String>,
    /// A removed id that is not running, its card dropped on apply.
    pub dropped: Vec<String>,
    /// A returning orphan re-adopted this reload, broadcast so its card comes back.
    pub adopted: Vec<String>,
    pub stale: Vec<String>,
    /// Every id whose definition drifted, running or not. The def is stripped, so a purely
    /// cosmetic edit is invisible here; the reload's wire-metadata diff carries it, and the
    /// summary's count is the union of the two.
    pub changed: Vec<String>,
    /// The stash for the next config-of-record: the surviving entries plus the newly
    /// orphaned ids, snapshotted against the old config, the only one defining them.
    /// Returned, so `reconcile` stays pure.
    pub orphan_defs: HashMap<String, EffectiveDef>,
}

/// What a config means: span-stripped, every provider-declared duration canonicalized. The
/// one definition both comparisons below read, so they cannot answer differently. Only ever
/// compared, never rendered or handed to a provider.
fn canonical(config: &Config, schema: &dyn SettingsSchema) -> Config {
    let mut out = config.clone().stripped();
    afkd_lang::canonicalize_durations(&mut out, schema);
    out
}

/// Whether `a` behaves the same as `b`: the reload's "Config unchanged" fast path, which a
/// formatting-only rewrite must hit.
pub(crate) fn behaves_the_same(a: &Config, b: &Config, schema: &dyn SettingsSchema) -> bool {
    canonical(a, schema) == canonical(b, schema)
}

/// Reconciles a reloaded `new` config against the config-of-record `old` and the `running`
/// set: the cases by membership, `stale` by autostart-blind drift on the running subset,
/// every comparison over the [`canonical`] forms. `schema` is static data, which keeps this
/// pure.
pub(crate) fn reconcile(
    old: &ConfigOfRecord,
    new: &Config,
    running: &HashSet<String>,
    schema: &dyn SettingsSchema,
) -> Reconcile {
    // Both sides reduced to what they mean, so the stash is canonical too.
    let old_config = canonical(&old.config, schema);
    let new = &canonical(new, schema);
    // Read once, so a concurrent `release` cannot change the verdicts mid-computation.
    let stashed = old.orphan_defs.snapshot();

    let old_names: HashSet<&str> = old_config
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    let new_names: HashSet<&str> = new.services.iter().map(|s| s.name.as_str()).collect();

    let mut added = Vec::new();
    let mut replaced = Vec::new();
    let mut adopted = Vec::new();
    for svc in &new.services {
        let name = &svc.name;
        if old_names.contains(name.as_str()) {
            replaced.push(name.clone());
        } else if running.contains(name) {
            adopted.push(name.clone());
        } else {
            added.push(name.clone());
        }
    }

    // A removed id splits on whether it is still running.
    let mut orphaned = Vec::new();
    let mut dropped = Vec::new();
    for svc in &old_config.services {
        let name = &svc.name;
        if !new_names.contains(name.as_str()) {
            if running.contains(name) {
                orphaned.push(name.clone());
            } else {
                dropped.push(name.clone());
            }
        }
    }

    // `changed` is every replaced id whose def differs; `stale` the running ones whose
    // autostart-blind projection differs.
    let mut changed = Vec::new();
    let mut stale = Vec::new();
    for name in &replaced {
        let old_svc = old_config.services.iter().find(|s| &s.name == name);
        let new_svc = new.services.iter().find(|s| &s.name == name);
        if let (Some(o), Some(n)) = (old_svc, new_svc) {
            let (old_def, new_def) = (effective_def(&old_config, o), effective_def(new, n));
            if old_def != new_def {
                changed.push(name.clone());
                if running.contains(name) && old_def.autostart_blind() != new_def.autostart_blind()
                {
                    stale.push(name.clone());
                }
            }
        }
    }
    // An adopted id compares against its stashed def, read before the prune below, so an
    // orphan pasted back verbatim drifted nothing. A missing entry is unreachable through the
    // reload wiring; fail safe by presuming drift.
    for name in &adopted {
        let Some(n) = new.services.iter().find(|s| &s.name == name) else {
            continue;
        };
        let new_def = effective_def(new, n);
        match stashed.get(name) {
            Some(old_def) if *old_def == new_def => {} // Re-added verbatim: neither.
            Some(old_def) => {
                changed.push(name.clone());
                if old_def.autostart_blind() != new_def.autostart_blind() {
                    stale.push(name.clone());
                }
            }
            None => {
                changed.push(name.clone());
                stale.push(name.clone());
            }
        }
    }

    // The filter is the whole pruning story: a returned id leaves, a dead orphan leaves (a
    // crash emits no stop edge), a persistent orphan stays. New orphans are snapshotted
    // against the old config.
    let mut orphan_defs: HashMap<String, EffectiveDef> = stashed
        .iter()
        .filter(|(name, _)| !new_names.contains(name.as_str()) && running.contains(*name))
        .map(|(name, def)| (name.clone(), def.clone()))
        .collect();
    for name in &orphaned {
        if let Some(svc) = old_config.services.iter().find(|s| &s.name == name) {
            orphan_defs.insert(name.clone(), effective_def(&old_config, svc));
        }
    }

    Reconcile {
        added,
        replaced,
        orphaned,
        dropped,
        adopted,
        stale,
        changed,
        orphan_defs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testconfig::load_src;

    /// A `service(interval)` named `name` whose `on_run` runs `cmd`, with `every 1s` and
    /// `settings` (each line ending in a newline).
    fn service(name: &str, settings: &str, cmd: &str) -> String {
        format!("{name} :: service(interval) {{\n  every 1s\n{settings}  on_run proc(run: afkd.Run) {{\n    $ {cmd}\n  }}\n}}\n")
    }

    /// The one-file program holding `services`, with the std imports they use.
    fn program(services: &[String]) -> String {
        let imports = crate::testconfig::kind_imports("interval");
        format!("{imports}\n\n{}", services.join("\n"))
    }

    /// The one-file program of plain services, each a `(name, command)`.
    fn services(defs: &[(&str, &str)]) -> String {
        let defs: Vec<String> = defs
            .iter()
            .map(|(name, cmd)| service(name, "", cmd))
            .collect();
        program(&defs)
    }

    /// §7.5: an agent named only as a compiled-in kind's `session` agent is reached, so
    /// the drift snapshot still closes over its definition, but is no use its `session`
    /// setting governs. A plain send is one, and so is the agent
    /// passed to a proc, beside the session or inside its argument.
    #[test]
    fn an_agent_only_opened_a_session_with_is_reached_but_not_used() {
        let config = load_src(&format!(
            "{}; import \"agent:claude\"\n\n\
             opened :: claude.agent(~model=\"haiku\")\n\
             sent :: claude.agent(~model=\"haiku\")\n\
             passed :: claude.agent(~model=\"haiku\")\n\
             picked :: claude.agent(~model=\"haiku\")\n\n\
             relay :: proc(a: claude.Agent) {{\n  _ = a(\"relay «this» — 日本\")\n}}\n\n\
             pick :: proc(a: claude.Agent) -> claude.Agent {{\n  return a\n}}\n\n\
             nightly :: service(interval) {{\n  every 1h\n  \
             on_run proc(run: afkd.Run) {{\n    \
             o := claude.session(opened)\n    _ = o(\"hi\")\n    \
             k := claude.session(opened, ~key=\"board ✓\")\n    _ = k(\"hi\")\n    \
             s := claude.session(sent)\n    _ = s(\"in the session\")\n    \
             _ = sent(\"then plainly\")\n    \
             relay(passed)\n    \
             p := claude.session(pick(picked))\n    _ = p(\"picked\")\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let mut refs = ReachableRefs::default();
        let mut seen_workflows: Vec<&str> = Vec::new();
        for body in service.bodies() {
            collect_reachable_refs(body, &config, &mut refs, &mut seen_workflows);
        }
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        assert_eq!(sorted(refs.agents), ["opened", "passed", "picked", "sent"]);
        assert_eq!(sorted(refs.used_agents), ["passed", "picked", "sent"]);
        let def = effective_def(&config, service);
        let agents: Vec<&str> = def.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(agents, ["opened", "passed", "picked", "sent"]);
    }

    /// §9.1: a local made by a call is reached and used as a declared agent is, under
    /// its identity, whether its code makes it with a value it picked or with values
    /// known at load, and the drift snapshot closes over its agent.
    #[test]
    fn a_local_agent_is_reached_and_used_under_its_identity() {
        let config = load_src(&format!(
            "{}; import \"agent:claude\"\n\n\
             nightly :: service(interval) {{\n  every 1h\n  \
             on_run proc(run: afkd.Run) {{\n    \
             model := \"claude-sonnet-5 — 日本\"\n    \
             writer := claude.agent(~model=model)\n    \
             plain := claude.agent(~model=\"haiku\")\n    \
             _ = writer(\"one line\")\n    _ = plain(\"another\")\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let mut refs = ReachableRefs::default();
        let mut seen_workflows: Vec<&str> = Vec::new();
        for body in service.bodies() {
            collect_reachable_refs(body, &config, &mut refs, &mut seen_workflows);
        }
        let sorted = |mut names: Vec<String>| {
            names.sort();
            names
        };
        let both = ["nightly::plain", "nightly::writer"];
        assert_eq!(sorted(refs.agents), both);
        assert_eq!(sorted(refs.used_agents), both);
        let def = effective_def(&config, service);
        let agents: Vec<&str> = def.agents.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(agents, both);
    }

    /// §9.8: a proc an agent may call as a tool is reached, so the drift snapshot closes
    /// over it: a declared agent's, a local agent's and a call's, a bound one's included,
    /// and the procs a tool proc calls in turn.
    #[test]
    fn a_proc_an_agent_calls_as_a_tool_is_reached() {
        let config = load_src(&format!(
            "{}; import \"agent:claude\"; import \"std:io\"\n\n\
             /// Lints.\n/// @return Whether it passed.\n\
             lint :: proc() -> bool {{\n  return deep()\n}}\n\n\
             deep :: proc() -> bool {{\n  return true\n}}\n\n\
             /// Tests one target — 日本.\n/// @param name The target.\n\
             /// @return Whether it passed.\n\
             test :: proc(name: str) -> bool {{\n  return name == \"all\"\n}}\n\n\
             /// Says a word.\n/// @param word The word.\n\
             say :: proc(card: str, word: str) {{\n  io.println(card + word)\n}}\n\n\
             unused :: proc() {{\n  io.println(\"never\")\n}}\n\n\
             coder :: claude.agent(~tools=[ lint ])\n\n\
             nightly :: service(interval) {{\n  every 1h\n  \
             on_run proc(run: afkd.Run) {{\n    \
             _ = coder(\"one line\")\n    \
             local := claude.agent(~tools=[ test ])\n    \
             _ = local(\"another\", ~tools=[ bind(say, ~card=\"c-1\") ])\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let def = effective_def(&config, service);
        let procs: Vec<&str> = def.workflows.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(procs, ["deep", "lint", "say", "test"]);
    }

    /// §9.3: a proc called only for a setting a call to an agent sets for itself is
    /// reached, so the drift snapshot closes over it.
    #[test]
    fn a_proc_a_call_sets_a_setting_with_is_reached() {
        let config = load_src(&format!(
            "{}; import \"agent:claude\"\n\n\
             coder :: claude.agent(~model=\"haiku\")\n\n\
             pick :: proc() -> str {{\n  return \"claude-sonnet-5 — 日本\"\n}}\n\n\
             slow :: proc() -> duration {{\n  return 2h\n}}\n\n\
             nightly :: service(interval) {{\n  every 1h\n  \
             on_run proc(run: afkd.Run) {{\n    \
             _ = coder(\"one line\", ~model=pick(), ~timeout=slow())\n  }}\n}}\n",
            crate::testconfig::kind_imports("interval")
        ));
        let service = &config.services[0];
        let mut refs = ReachableRefs::default();
        let mut seen_workflows: Vec<&str> = Vec::new();
        for body in service.bodies() {
            collect_reachable_refs(body, &config, &mut refs, &mut seen_workflows);
        }
        refs.workflows.sort();
        assert_eq!(refs.workflows, ["pick", "slow"]);
        assert_eq!(refs.used_agents, ["coder"]);
    }

    // --- ADR-0028 cold reload: pure reconcile + effective-def drift ------------

    /// Builds a config-of-record from `src` (empty recipe map — `reconcile` reads only
    /// the config + the running set).
    fn cor(src: &str) -> ConfigOfRecord {
        ConfigOfRecord {
            config: load_src(src),
            ..Default::default()
        }
    }

    /// A running set from the given names.
    fn running(names: &[&str]) -> HashSet<String> {
        names.iter().map(ToString::to_string).collect()
    }

    /// [`super::reconcile`] under the **production** schema — the one the run backend passes.
    /// Shadows the glob import, so the rows below stay about reconcile rather than about the
    /// declaration seam (`reconcile_matrix` carries the tests that are).
    fn reconcile(old: &ConfigOfRecord, new: &Config, running: &HashSet<String>) -> Reconcile {
        super::reconcile(old, new, running, &crate::factories::BuiltinSchema)
    }

    #[test]
    fn reconcile_puts_each_id_in_its_bucket() {
        // ADR-0028's four cases by membership — in old, in new, running — plus the drift
        // verdicts. A brand-new id is `added` (inserted as Stopped); one present in both is
        // `replaced`. A removed id splits on whether it runs: running (a Starting/Stopping
        // badge included, by membership) is `orphaned` and kept running, not running is
        // `dropped` — the two are the mutually-exclusive split of "removed". A returning id
        // still running as an orphan is `adopted`, never `added`, so no duplicate is
        // inserted. An edit to a service's body is `changed` whatever its run state, and
        // `stale` only while it runs. ADR-0047: a changed `instances` count is plain
        // add/remove of the suffixed copies — no reconcile code knows `instances` — and the
        // copies it keeps are `changed`, since each one's instance count is part of its
        // definition; `1→2` is the one count change that renames (lang-v2 §12.5). ADR-0043:
        // `autostart` is initial-state-only, so flipping it on a running service is a
        // `changed` replace that is not stale and issues no stop.
        let count = |n: usize| program(&[service("bosse", &format!("  instances {n}\n"), "x")]);
        let autostart = |on: bool| program(&[service("web", &format!("  autostart {on}\n"), "x")]);
        let copies = |range: std::ops::Range<usize>| -> Vec<String> {
            range.map(|k| format!("bosse.{k}")).collect()
        };
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(ToString::to_string).collect() };
        // Every bucket, sorted, so a row states the whole verdict and an id that strays into
        // a second bucket reds.
        let buckets = |r: Reconcile| {
            let mut all = [
                ("added", r.added),
                ("replaced", r.replaced),
                ("orphaned", r.orphaned),
                ("dropped", r.dropped),
                ("adopted", r.adopted),
                ("changed", r.changed),
                ("stale", r.stale),
            ];
            for (_, names) in &mut all {
                names.sort();
            }
            all
        };
        let want = |set: Vec<(&'static str, Vec<String>)>| {
            let mut all: [(&str, Vec<String>); 7] = [
                ("added", vec![]),
                ("replaced", vec![]),
                ("orphaned", vec![]),
                ("dropped", vec![]),
                ("adopted", vec![]),
                ("changed", vec![]),
                ("stale", vec![]),
            ];
            for (bucket, names) in set {
                all.iter_mut()
                    .find(|(b, _)| *b == bucket)
                    .expect("a bucket")
                    .1 = names;
            }
            all
        };
        let ab = services(&[("a", "x"), ("b", "y")]);
        let a = services(&[("a", "x")]);
        for (label, old, new, live, expected) in [
            (
                "a new id",
                a.clone(),
                ab.clone(),
                &["a"][..],
                want(vec![("added", names(&["b"])), ("replaced", names(&["a"]))]),
            ),
            (
                "an unchanged running id",
                a.clone(),
                a.clone(),
                &["a"],
                want(vec![("replaced", names(&["a"]))]),
            ),
            (
                "an edited running id",
                a.clone(),
                services(&[("a", "EDITED")]),
                &["a"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("changed", names(&["a"])),
                    ("stale", names(&["a"])),
                ]),
            ),
            (
                "an edited stopped id",
                a.clone(),
                services(&[("a", "EDITED")]),
                &[],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("changed", names(&["a"])),
                ]),
            ),
            (
                "a removed running id",
                ab.clone(),
                a.clone(),
                &["a", "b"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("orphaned", names(&["b"])),
                ]),
            ),
            (
                "a removed stopped id",
                ab.clone(),
                a.clone(),
                &["a"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("dropped", names(&["b"])),
                ]),
            ),
            (
                "a removed id mid-transition",
                a.clone(),
                services(&[("z", "y")]),
                &["a"],
                want(vec![("added", names(&["z"])), ("orphaned", names(&["a"]))]),
            ),
            // With no stashed baseline the running instance is presumed to predate the
            // re-added definition, so the adopt is changed and stale too.
            (
                "a returning running id",
                a.clone(),
                ab.clone(),
                &["a", "b"],
                want(vec![
                    ("replaced", names(&["a"])),
                    ("adopted", names(&["b"])),
                    ("changed", names(&["b"])),
                    ("stale", names(&["b"])),
                ]),
            ),
            (
                "instances 4 → 6",
                count(4),
                count(6),
                &[],
                want(vec![
                    ("added", copies(4..6)),
                    ("replaced", copies(0..4)),
                    ("changed", copies(0..4)),
                ]),
            ),
            (
                "instances 6 → 3",
                count(6),
                count(3),
                &[],
                want(vec![
                    ("replaced", copies(0..3)),
                    ("dropped", copies(3..6)),
                    ("changed", copies(0..3)),
                ]),
            ),
            (
                "instances 1 → 2",
                count(1),
                count(2),
                &[],
                want(vec![
                    ("added", copies(0..2)),
                    ("dropped", names(&["bosse"])),
                ]),
            ),
            (
                "autostart flipped on a running service",
                autostart(true),
                autostart(false),
                &["web"],
                want(vec![
                    ("replaced", names(&["web"])),
                    ("changed", names(&["web"])),
                ]),
            ),
        ] {
            let r = reconcile(&cor(&old), &load_src(&new), &running(live));
            assert_eq!(buckets(r), expected, "{label}");
        }
    }

    #[test]
    fn a_live_auto_ephemeral_lands_in_no_bucket_but_a_configured_one_is_adopted() {
        // ADR-0047 `auto`: a pool's grown copy runs under a name **no config mentions**,
        // and every reconcile bucket is iterated over config names — so an unrelated
        // reload can never report it as added, changed, orphaned or dropped. That is why
        // the reload needs no running-set subtraction: there is nothing to subtract.
        //
        // The companion fact, in the same test, is what makes that non-vacuous: put the
        // same name **in** the new config (the `auto → instances 2` edit) and it does land
        // — as `adopted` + `changed` + `stale`, restaged and marked 🕸️, never as `added`.
        // A subtraction would convert that honest verdict into a bogus `added`, which then
        // narrates "added service `bosse.1` (parked; start to arm)" about a running one.
        let auto = service("bosse", "  instances auto\n", "x");
        let old = cor(&program(std::slice::from_ref(&auto)));
        let live = running(&["bosse.0", "bosse.1"]);

        let unrelated = load_src(&program(&[auto.clone(), service("other", "", "y")]));
        let r = reconcile(&old, &unrelated, &live);
        for (bucket, names) in [
            ("added", &r.added),
            ("orphaned", &r.orphaned),
            ("dropped", &r.dropped),
            ("adopted", &r.adopted),
            ("stale", &r.stale),
            ("changed", &r.changed),
            ("replaced", &r.replaced),
        ] {
            assert!(
                !names.iter().any(|n| n == "bosse.1"),
                "a live ephemeral must be in no bucket, found it in `{bucket}`: {names:?}",
            );
        }

        // The companion: the same running name, now configured.
        let fixed = cor(&program(&[auto]));
        let two = load_src(&program(&[service("bosse", "  instances 2\n", "x")]));
        let r = reconcile(&fixed, &two, &live);
        assert!(r.adopted.contains(&"bosse.1".to_owned()), "{:?}", r.adopted);
        assert!(r.stale.contains(&"bosse.1".to_owned()), "{:?}", r.stale);
        assert!(r.changed.contains(&"bosse.1".to_owned()), "{:?}", r.changed);
        assert!(
            !r.added.contains(&"bosse.1".to_owned()),
            "a running copy is never `added`: {:?}",
            r.added,
        );
    }

    /// The config-of-record a successful reload installs: the new config plus the stash
    /// `reconcile` handed back. Models the caller's wholesale swap (`reload_now`), which is
    /// what makes the stash lifecycle observable across a sequence of reloads.
    fn swap(new: Config, result: Reconcile) -> ConfigOfRecord {
        ConfigOfRecord {
            config: new,
            orphan_defs: Arc::new(OrphanStash::new(result.orphan_defs)),
        }
    }

    /// `a` alone, and `a` beside `b` — the two configs the stash tests reload between,
    /// orphaning `b` and (maybe) re-adopting it.
    fn only_a() -> String {
        services(&[("a", "x")])
    }

    fn a_and_b() -> String {
        services(&[("a", "x"), ("b", "y")])
    }

    /// The reload that orphans a still-running `b`, and the cor it installs: the stash now
    /// holds `b`'s effective def, snapshotted against the config that still defined it.
    fn orphan_b() -> ConfigOfRecord {
        let old = cor(&a_and_b());
        let r = reconcile(&old, &load_src(&only_a()), &running(&["a", "b"]));
        assert_eq!(r.orphaned, vec!["b"]);
        // The stash is canonical by design, so it is read against the canonical OLD config.
        let old_config = canonical(&old.config, &crate::factories::BuiltinSchema);
        let b = old_config
            .services
            .iter()
            .find(|s| s.name == "b")
            .expect("the fixture defines `b`");
        assert_eq!(
            r.orphan_defs.get("b"),
            Some(&effective_def(&old_config, b)),
            "orphaning stashes the def from the OLD config, before the swap"
        );
        swap(load_src(&only_a()), r)
    }

    #[test]
    fn reconcile_drops_the_stashed_def_when_the_id_is_adopted() {
        // The stash answers one question, once: the adopt that reads it consumes it, so a
        // later orphan/adopt cycle starts from a fresh baseline rather than a stale one.
        let mid = orphan_b();
        let r = reconcile(&mid, &load_src(&a_and_b()), &running(&["a", "b"]));
        assert_eq!(r.adopted, vec!["b"]);
        assert!(
            r.orphan_defs.is_empty(),
            "an adopted id's stashed def is dropped: {:?}",
            r.orphan_defs.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn reconcile_drops_a_dead_orphans_stashed_def() {
        // The orphan's instance died (a stop, or a crash — which emits no stop edge, so the
        // next reload is the only place it can be noticed): its entry goes, and no number of
        // further reloads brings it back. The "no unbounded growth" half of the invariant.
        let mut current = orphan_b();
        for _ in 0..3 {
            let r = reconcile(&current, &load_src(&only_a()), &running(&["a"]));
            assert!(
                r.orphan_defs.is_empty(),
                "a dead orphan's stashed def must not survive a reload"
            );
            current = swap(load_src(&only_a()), r);
        }

        // A *persistent* orphan — absent from both configs, still running — is not a leak:
        // it keeps exactly its one entry, the baseline a later adopt still has to compare
        // against. Reloading the same config repeatedly never accretes a second.
        let mut current = orphan_b();
        for _ in 0..3 {
            let r = reconcile(&current, &load_src(&only_a()), &running(&["a", "b"]));
            assert_eq!(
                r.orphan_defs.keys().collect::<Vec<_>>(),
                vec!["b"],
                "a still-running orphan keeps exactly its stashed def"
            );
            current = swap(load_src(&only_a()), r);
        }
    }

    #[test]
    fn a_reload_after_a_stop_edge_drop_is_a_no_op_for_that_name() {
        // The host releases a stopped orphan's stash entry on its stop edge (its
        // half is asserted in `host.rs`), so a reload that comes later has nothing left to
        // prune — and, being in neither config and in no running set, the name lands in no
        // bucket at all: no double-drop, no resurrection.
        let mid = orphan_b();
        assert!(
            mid.orphan_defs.release("b"),
            "the stop edge releases the live orphan's entry"
        );
        assert!(
            !mid.orphan_defs.release("b"),
            "a second stop edge for the same name releases nothing"
        );

        let r = reconcile(&mid, &load_src(&only_a()), &running(&["a"]));
        for (bucket, names) in [
            ("added", &r.added),
            ("replaced", &r.replaced),
            ("orphaned", &r.orphaned),
            ("dropped", &r.dropped),
            ("adopted", &r.adopted),
            ("stale", &r.stale),
            ("changed", &r.changed),
        ] {
            assert!(
                !names.iter().any(|n| n == "b"),
                "the dropped orphan must not reappear in `{bucket}`: {names:?}"
            );
        }
        assert!(
            r.orphan_defs.is_empty(),
            "the released entry is not re-added by the reload: {:?}",
            r.orphan_defs.keys().collect::<Vec<_>>()
        );

        // And a config that names it again re-adds it **fresh** — never adopting the dead
        // instance, since the name is no longer running.
        let after = swap(load_src(&only_a()), r);
        let back = reconcile(&after, &load_src(&a_and_b()), &running(&["a"]));
        assert_eq!(
            back.added,
            vec!["b"],
            "a returning id is added, not adopted"
        );
        assert!(
            back.adopted.is_empty(),
            "there is no live orphan left to adopt"
        );
    }
}
