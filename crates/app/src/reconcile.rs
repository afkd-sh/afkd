//! The reload **reconcile model** (ADR-0028): what a reloaded config means for the
//! services that are already running.
//!
//! Two pure computations plus the state the run carries between reloads. [`reconcile`]
//! sorts a reloaded config's service ids into the ADR's buckets — `added`, `replaced`,
//! `orphaned`, `dropped`, `adopted` — and answers the two drift questions (`changed`,
//! and its running-and-observable subset `stale`). [`effective_def`] computes the
//! per-service definition those answers compare: the service block plus every shared
//! definition it reaches, **plus the process-global `runs_dir`** a run reads on every
//! run (ADR-0028 amendment), span-stripped, so drift means *semantic* drift and a
//! reflowed comment costs no restart. [`ConfigOfRecord`] and its [`OrphanStash`] are the
//! last-good baseline the reload path holds in between.
//!
//! The rest of the crate reaches this concern through a small `pub(crate)` seam:
//! `headless` holds the config-of-record and calls [`reconcile`]/[`behaves_the_same`],
//! `host` shares the [`OrphanStash`] with its reporter so an orphan's stop edge and the
//! reload path mutate one map, and the crate root's keyless gate (`claim_ref_errors`,
//! ADR-0067) borrows the reachability walk [`collect_reachable_refs`] so validation and
//! drift read the same references. Nothing here is part of `afkd_app`'s public API.
//!
//! The specification of all of it is the child `reconcile_matrix` module: the Axis 1–6
//! matrix over [`reconcile`] and [`effective_def`], in a file of its own because it is
//! long — not because it is about something else.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use afkd_config::{
    Agent, Config, Guard, RunsDirSetting, Sandbox, Service, SettingsSchema, Step, StripSpans,
    Workflow,
};
use afkd_lang::ast::DefKind;
use afkd_lang::consts::{Instance, ProcRef};
use afkd_lang::ir;
use afkd_lang::Value;

/// The app-held **config-of-record** (ADR-0028): the last-good [`Config`] plus the
/// shared orphan stash. Held by [`crate::run_headless`] for the length of the run; swapped on a
/// successful reload.
#[derive(Default)]
pub(crate) struct ConfigOfRecord {
    /// The last-good loaded config (the reconcile baseline).
    pub config: Config,
    /// The orphan stash, **shared** with the host's `BroadcastReporter` so the reload path
    /// and an orphan's stop edge mutate the same map. Never swapped (only
    /// [`install`](OrphanStash::install)ed into), or the reporter would hold a detached
    /// half of the config-of-record.
    pub orphan_defs: Arc<OrphanStash>,
}

/// The [`EffectiveDef`] of every service this session **orphaned** and that is still
/// running, keyed by name: the baseline a re-adopt compares against, so a service cut
/// and pasted back verbatim reports the drift it actually has (ADR-0028 amendment).
///
/// Invariant, re-established by [`reconcile`] on every reload: a name is in here iff it
/// is (a) absent from `config` and (b) still running. An adopted id, a dead orphan, and
/// an id that returns while stopped all leave — the stash cannot grow across reloads.
/// A name also leaves the moment its instance **stops**, out of band from any reload
/// ([`release`](Self::release)): that is the edge the host turns into a live card drop
/// (ADR-0028 amendment), so a stopped orphan leaves nothing for the next reload to prune.
///
/// Shared (`Arc`) between the reload path and the host's reporter, hence the interior
/// mutability: the two write from different threads, and a stash the reporter could not
/// reach would be a second orphan-truth.
#[derive(Default)]
pub(crate) struct OrphanStash(std::sync::Mutex<HashMap<String, EffectiveDef>>);

impl OrphanStash {
    /// A stash pre-filled with `defs`. The run itself starts empty and only ever
    /// [`install`](Self::install)s, so this is the tests' way of standing a
    /// config-of-record up mid-sequence.
    #[cfg(test)]
    pub(crate) fn new(defs: HashMap<String, EffectiveDef>) -> Self {
        Self(std::sync::Mutex::new(defs))
    }

    /// A clone of the current stash, for a reader that must not hold the lock across its
    /// work — [`reconcile`] takes one at its top and computes from it.
    pub(crate) fn snapshot(&self) -> HashMap<String, EffectiveDef> {
        self.lock().clone()
    }

    /// Install a freshly reconciled stash, replacing the contents wholesale.
    ///
    /// A [`release`](Self::release) landing *during* the reconcile that produced `next` is
    /// overwritten (the reconcile's captured `running` set still held the name), so one
    /// stash entry can outlive its stop edge. Bounded and unobservable: the client's card
    /// is already gone and nothing re-adds it, and the entry is pruned at the very next
    /// reload, by then out of `running`.
    pub(crate) fn install(&self, next: HashMap<String, EffectiveDef>) {
        *self.lock() = next;
    }

    /// Release `name`'s stash entry, reporting whether it was there — i.e. whether `name`
    /// was a live orphan.
    pub(crate) fn release(&self, name: &str) -> bool {
        self.lock().remove(name).is_some()
    }

    /// Poison-tolerant lock: a panic in one holder must not wedge the reload path.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, EffectiveDef>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// A service's **effective definition** (ADR-0028): the cloned service block plus the
/// cloned definitions of every shared resource it reaches — the referenced agents,
/// sandboxes, and reachable workflows — **and** the process-global `runs_dir` every one
/// of its runs is written under (ADR-0028 amendment). Two effective defs compare
/// structurally (every config type is `Clone + Eq`), so a reload that edits a service,
/// **any shared definition it depends on, or the run base** is detectable as drift,
/// marking a running service stale.
///
/// Usually computed twice from two configs and compared on the spot. It is also the value
/// [`ConfigOfRecord::orphan_defs`] stashes when a service leaves the config while its
/// instance keeps running, so that the same comparison can be made against a definition
/// that has since been deleted — a re-adopt is a comparison, not a presumption.
///
/// Every part is stored **span-stripped** ([`StripSpans`]), so `PartialEq` *is*
/// semantic identity and no caller can forget: drift means "this service now behaves
/// differently", never "the bytes that produced it moved down a line". A comment added
/// above a service must not cost a restart.
///
/// Not every field bears on a *running* instance, though: `autostart` is
/// initial-state-only, so `stale` compares the [`EffectiveDef::autostart_blind`]
/// projection while `changed` compares the whole def (ADR-0028 amendment).
///
/// An opaque setting compares by **value** wherever its provider declared the key's type:
/// [`reconcile`] canonicalizes both configs through a [`SettingsSchema`] before computing
/// any def, so a trigger's `every "60s"` and `every "1m"` are the same trigger. A key no
/// provider declared keeps its spelling as its identity — a tracker list named `1m` is not
/// the list named `60s` — and so does the call-site `worker { … }` override tree, whose
/// bytes `variant_name` hashes (ADR-0028 amendment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EffectiveDef {
    service: Service,
    /// The reachable workflow definitions, sorted by name (a `run_workflow` target or a v2
    /// proc, transitively), so an edit to a shared workflow drifts every caller.
    workflows: Vec<Workflow>,
    /// The referenced agent definitions, sorted by name, so an edit to a shared agent
    /// drifts every referencing service.
    agents: Vec<Agent>,
    /// The referenced sandbox definitions, sorted by name, so an edit to a shared
    /// sandbox policy drifts every referencing service.
    sandboxes: Vec<Sandbox>,
    /// The **process-global** run base (`Config::runs_dir`) — the one member no service
    /// block reaches. It is here because it decides where every one of this service's runs
    /// is written on its *next run*, so relocating it changes what the service does, which
    /// is the definition of drift (ADR-0028 amendment). Consequently a `runs_dir` edit
    /// drifts **every** service, and — being read per run rather than once at boot — it
    /// survives the [`autostart_blind`](EffectiveDef::autostart_blind) projection, so a
    /// running service is `stale` as well as `changed`.
    runs_dir: Option<RunsDirSetting>,
}

impl EffectiveDef {
    /// This definition with `autostart` erased: the view a **running instance** has of
    /// its own config. `autostart` decides whether a service is armed at boot and is
    /// never read again, so two defs differing in nothing else describe the same running
    /// behaviour — restarting on that drift would accomplish nothing (ADR-0028).
    ///
    /// A projection (clone-and-erase), not a field-wise comparison: `blind(a) != blind(b)`
    /// implies `a != b`, so `stale ⊆ changed` holds by construction, and a field added to
    /// [`Service`] later keeps being compared by default — the direction that fails safe.
    fn autostart_blind(&self) -> Self {
        let mut blind = self.clone();
        blind.service.autostart = false;
        blind
    }
}

/// The distinct shared-resource names a service reaches: workflow targets and v2 procs,
/// agent names, and sandbox names, gathered across its reachable bodies.
#[derive(Default)]
pub(crate) struct ReachableRefs {
    workflows: Vec<String>,
    pub(crate) agents: Vec<String>,
    pub(crate) sandboxes: Vec<String>,
}

/// Compute a service's [`EffectiveDef`] (ADR-0028): walk its bodies, including v2 code
/// and the procs it reaches (descending into nested bodies and `run_workflow` targets
/// once), for the shared resources it references, then snapshot those definitions resolved against
/// `config`, span-stripped — plus `config`'s process-global `runs_dir`, which no walk
/// reaches and every service depends on (ADR-0028 amendment). Pure — no I/O, no host
/// read.
pub(crate) fn effective_def(config: &Config, service: &Service) -> EffectiveDef {
    let mut refs = ReachableRefs::default();
    let mut seen_workflows: Vec<&str> = Vec::new();
    // The whole-service `sandbox NAME` property is sugar over an outermost
    // `in_sandbox NAME` around every body (ADR-0015 §2), desugared later in the app
    // layer — so it leaves no `Step::InSandbox` for the walk below to find. A service
    // confined *only* via the property still depends on that policy: an edit to it
    // changes the service's confinement at the next restart, so it must drift. Fold
    // the name in as if a top-level `in_sandbox` referenced it, as `confinable_stacks`
    // does for the doctor probe.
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
        // Stripped like the other four: `reconcile` hands us a canonical config, but the
        // call sites that do not (the host's stop-edge fixture, this module's tests) must
        // not get the one member that compares by source line.
        runs_dir: config.runs_dir.clone().stripped(),
    }
}

/// Resolve `names` to their definitions in `defs` (dropping any that no longer exist)
/// and sort by name, so the comparison is order-independent and structural.
fn resolve_sorted<T: Clone>(names: &[String], defs: &[T], name_of: impl Fn(&T) -> &str) -> Vec<T> {
    let mut out: Vec<T> = names
        .iter()
        .filter_map(|n| defs.iter().find(|d| name_of(d) == n.as_str()).cloned())
        .collect();
    out.sort_by(|a, b| name_of(a).cmp(name_of(b)));
    out
}

/// Walk `steps` (and nested bodies, plus `run_workflow` targets and v2 procs once)
/// appending the distinct shared-resource names referenced. A v2 [`Step::Code`] body is
/// walked through its IR by [`collect_code_refs`]. Mirrors the existing reachability walk
/// [`crate::collect_retuning`], and is the walk [`crate::confinable_stacks`] reads its
/// sandboxes from; `seen_workflows` breaks a `run_workflow` or proc reference cycle so the
/// walk terminates.
///
/// The `match` below is **deliberately exhaustive**: no `_ =>` arm, no `..` in a
/// pattern. Reload staleness must have no false negatives, so a new ref-bearing or
/// body-bearing [`Step`] variant has to be classified here or the crate does not
/// build. Under-reporting a reference means a service silently keeps running against
/// an edited definition; that must not be reachable by forgetting to update a walker.
pub(crate) fn collect_reachable_refs<'a>(
    steps: &'a [Step],
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    for step in steps {
        match step {
            Step::RunAgent { name, over: _ } => push_unique(&mut refs.agents, name),
            Step::InSandbox { name, body } => {
                push_unique(&mut refs.sandboxes, name);
                collect_reachable_refs(body, config, refs, seen_workflows);
            }
            // `if` has two bodies, and the guard is an expression over command steps:
            // a ref in an `else` branch — or, one day, in a guard leaf — is reachable.
            Step::If {
                guard,
                body,
                else_body,
            } => {
                collect_guard_refs(guard, config, refs, seen_workflows);
                collect_reachable_refs(body, config, refs, seen_workflows);
                collect_reachable_refs(else_body, config, refs, seen_workflows);
            }
            Step::Repeat { times: _, body }
            | Step::InWorktree { rev: _, body }
            | Step::InEnv { bindings: _, body }
            | Step::InParallel { body }
            // Dead post-expansion (the loop pass leaves no `foreach` in a lowered
            // `Config`), but recurse the body so the exhaustive walk keeps reporting
            // every reachable ref even if that invariant ever regresses.
            | Step::ForEach {
                vars: _,
                map: _,
                body,
                line: _,
            } => {
                collect_reachable_refs(body, config, refs, seen_workflows);
            }
            Step::RunWorkflow { name } => reach_workflow(name, config, refs, seen_workflows),
            // Leaves that name no shared resource. Listed one by one, and destructured
            // in full, so a new field on any of them is a compile error too.
            Step::RunCmd {
                cmd: _,
                timeout: _,
                detached: _,
            }
            | Step::PathExists { path: _ }
            | Step::IsFile { path: _ }
            | Step::IsDir { path: _ }
            | Step::DeleteFile { path: _, props: _ }
            | Step::DeleteDir { path: _, props: _ }
            | Step::CreateDir { path: _, props: _ }
            // A plugin name is not a *config* definition — it names a directory under
            // the plugins root, which no reload closes over — so `run_plugin` joins
            // the leaves that reference nothing shared.
            | Step::RunPlugin {
                name: _,
                verb: _,
                props: _,
                line: _,
            }
            | Step::Break { line: _ }
            | Step::AfkdQuit { line: _ }
            | Step::AfkdReload { line: _ }
            // The lane an `afkd_queue` step names is **not** a shared definition an
            // effective def closes over: it is daemon control, like the two verbs above,
            // so a body gaining or losing the step drifts its own service and nothing
            // else — not even another service on the same lane.
            | Step::AfkdQueue {
                queue: _,
                parallelism: _,
                line: _,
            }
            | Step::AfkdLifecycle {
                action: _,
                target: _,
                wait: _,
                timeout: _,
                line: _,
            }
            | Step::Sleep { dur: _ }
            | Step::Fail {
                reason: _,
                line: _,
                file: _,
            } => {}
            // A v2 slot or proc body: walk its IR for the agents, sandboxes and procs it
            // names.
            Step::Code { code } => collect_code_refs(code, config, refs, seen_workflows),
        }
    }
}

/// Walk a [`Step::If`]'s guard expression for the shared resources its command-step
/// leaves reference, descending through `not`/`&&`/`||` (ADR-0053 §2).
///
/// Today a guard leaf can never name one: `COMMAND_KEYWORDS` forbids `run_agent`,
/// `run_workflow` and `in_sandbox` inside a guard, so this contributes nothing. It
/// exists so that widening that grammar cannot silently reintroduce a stale-marker
/// false negative.
fn collect_guard_refs<'a>(
    guard: &'a Guard,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match guard {
        Guard::Cmd(step) => {
            collect_reachable_refs(std::slice::from_ref(step), config, refs, seen_workflows)
        }
        Guard::Not(inner) => collect_guard_refs(inner, config, refs, seen_workflows),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
            collect_guard_refs(lhs, config, refs, seen_workflows);
            collect_guard_refs(rhs, config, refs, seen_workflows);
        }
    }
}

/// Reach the workflow `name` — a v1 `run_workflow` target or a v2 proc, which lowers to
/// a workflow named by its identity — once: record it and walk its steps. A name seen
/// before is skipped, which is what makes a reference cycle terminate.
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
            collect_reachable_refs(&wf.steps, config, refs, seen_workflows);
        }
    }
}

/// Walk a v2 code body (lang-v2 §7, §8) for the shared resources it names: every agent
/// and sandbox written by identity, and every proc it calls or holds as a value, each
/// walked in turn through [`reach_workflow`].
///
/// Syntactic, like the v1 walk: a reference in a branch that never runs still counts,
/// and an agent held in a local or passed as an argument counts where it is written. The
/// walk below is as **deliberately exhaustive** as [`collect_reachable_refs`]: no `_ =>`
/// arm, no `..` in a pattern, so a new IR form or field that could carry a reference
/// does not build until it is classified.
fn collect_code_refs<'a>(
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

fn expr_refs<'a>(
    expr: &'a ir::Expr,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match expr {
        ir::Expr::Value(value) => value_refs(value, config, refs, seen_workflows),
        ir::Expr::Def(def) => def_ref(def, refs),
        // A local holds what was named where it was bound, and that site is walked.
        ir::Expr::Local(_) | ir::Expr::SelfRef => {}
        ir::Expr::EnvGet(inner)
        | ir::Expr::Field {
            base: inner,
            name: _,
        }
        | ir::Expr::Unary {
            op: _,
            operand: inner,
        } => expr_refs(inner, config, refs, seen_workflows),
        ir::Expr::List(items) => {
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
            part_refs(parts, config, refs, seen_workflows)
        }
        ir::Expr::Binary { op: _, lhs, rhs } => {
            expr_refs(lhs, config, refs, seen_workflows);
            expr_refs(rhs, config, refs, seen_workflows);
        }
        ir::Expr::Index { base, index } => {
            expr_refs(base, config, refs, seen_workflows);
            expr_refs(index, config, refs, seen_workflows);
        }
        ir::Expr::Call { callee, args } => {
            callee_refs(callee, config, refs, seen_workflows);
            for ir::Arg { name: _, value } in args {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        ir::Expr::Send { agent, prompt } => {
            expr_refs(agent, config, refs, seen_workflows);
            expr_refs(prompt, config, refs, seen_workflows);
        }
        ir::Expr::Fail(reason) => {
            if let Some(reason) = reason {
                expr_refs(reason, config, refs, seen_workflows);
            }
        }
    }
}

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
        // A std function or a plugin's action names no config definition, like
        // `run_plugin`; the call's arguments are walked by the caller.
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

/// Walk a value known at load for the procs it holds: a proc value, and the procs in a
/// list, map, struct or instance — a constant `HOOKS :: [ groom ]` or an instance's
/// slots. A value never holds a definition, so this reaches procs only.
fn value_refs<'a>(
    value: &'a Value,
    config: &'a Config,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<&'a str>,
) {
    match value {
        Value::Proc(ProcRef::Named(identity)) => {
            reach_workflow(identity, config, refs, seen_workflows)
        }
        // The IR builder names every local proc, so a built program holds none.
        Value::Proc(ProcRef::Local(_, _)) => {}
        Value::List(items) => {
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
        Value::Int(_)
        | Value::Float(_)
        | Value::Bool(_)
        | Value::Str(_)
        | Value::Duration(_)
        | Value::Nil => {}
    }
}

/// Record a definition named in code. A queue or service reference is daemon control,
/// like v1's `afkd_queue` and `afkd_lifecycle`: no effective def closes over it.
fn def_ref(def: &ir::DefRef, refs: &mut ReachableRefs) {
    let ir::DefRef { kind, identity } = def;
    match kind {
        DefKind::Agent => push_unique(&mut refs.agents, identity),
        DefKind::Sandbox => push_unique(&mut refs.sandboxes, identity),
        DefKind::Queue | DefKind::Service => {}
    }
}

/// Push `name` onto `out` if it is not already present (the small de-dup the
/// reachability walks share).
fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_string());
    }
}

/// The pure result of reconciling a reloaded config against the running set
/// (ADR-0028), each a list of service names:
/// - `added` — a new id (not in the old config, not running): inserted as Stopped.
/// - `replaced` — an id present in both: its recipe is replaced.
/// - `orphaned` — a removed id that is **running**: kept running, flagged orphan.
/// - `dropped` — a removed id that is **not** running: its card is dropped from the
///   dashboard, counted toward `removed`. `orphaned` and `dropped` are the
///   mutually-exclusive split of "removed" — the running half vs. the not-running half.
/// - `adopted` — a returning id (back in the config) that is still running as an
///   orphan: re-bound to its running instance, no duplicate. Its returning definition is
///   compared against the [`ConfigOfRecord::orphan_defs`] stash, so it lands in
///   `changed`/`stale` only when it really drifted while it was away.
/// - `stale` — the subset of `replaced ∪ adopted` that is currently **running** and whose
///   running instance *would behave differently*: its [`EffectiveDef`] drifted in a field
///   the live instance can observe, i.e. its [`EffectiveDef::autostart_blind`] projection
///   drifted. Drives the 🕸️ stale marker; the cure is a restart.
/// - `changed` — the subset of `replaced ∪ adopted` whose *definition differs*: the full
///   [`EffectiveDef`] drifted, **regardless of run state** (`stale ⊆ changed`). Drives the
///   reload summary's changed count, never a marker (a stopped drift counts but earns no
///   🕸️, and so does an `autostart` flip on a running service).
/// - `orphan_defs` — the stash the caller must carry into the **next** config-of-record.
pub(crate) struct Reconcile {
    pub added: Vec<String>,
    /// Ids present in both configs. Part of the reconcile contract (and asserted by the
    /// reconcile tests), but the reload wiring needs no per-id action for them: the
    /// config-of-record (and its recipe map) is swapped wholesale, and the user-visible
    /// signal for a replaced-and-drifted running service is `stale`. Hence no non-test
    /// reader — annotated rather than dropped, to keep the contract complete.
    // Allowed because the readers are all tests (this module's own `mod tests` and its
    // `reconcile_matrix` spec child assert on it), which rustc's `dead_code` lint does
    // not count.
    #[allow(dead_code)]
    pub replaced: Vec<String>,
    pub orphaned: Vec<String>,
    /// A removed id that is **not** running: its stale card is dropped from the
    /// dashboard synchronously on the reload-apply path and counted toward `removed`.
    pub dropped: Vec<String>,
    /// A returning orphan re-adopted this reload. Read by the headless reload-apply path:
    /// broadcast to the client in the rich reload result (so the re-adopted card comes back
    /// on the dashboard) and counted into the `reload_summary` line the daemon logs and
    /// `afkd top` flashes.
    pub adopted: Vec<String>,
    pub stale: Vec<String>,
    /// Every id whose **definition** drifted (the `stale` running subset plus the
    /// stopped/adopted ones). A metadata edit on a stopped service is a `changed` drift that
    /// earns no 🕸️ marker (that is `stale`), so the reload summary reads the full set here,
    /// not the running subset.
    ///
    /// This is a *definition* verdict, and cannot be anything else: the [`EffectiveDef`] it
    /// compares is stripped, so a purely cosmetic edit — a recoloured `icon`, a cadence
    /// respelled `60s` for `1m` — is invisible to it by construction. Such an edit changes
    /// the operator's card, and the reload's own wire-metadata diff (`headless::wire_drift`)
    /// is what carries it. The summary's `changed` count is therefore this verdict **unioned
    /// with** that diff, not this verdict alone (ADR-0028 amendment).
    pub changed: Vec<String>,
    /// The orphan-def stash for the config-of-record this reload is about to install:
    /// the surviving entries of `old.orphan_defs` plus the freshly `orphaned` ids, each
    /// snapshotted against the **old** config (the only one that still defines them).
    /// Returned rather than written through `old`, so `reconcile` stays pure and the whole
    /// stash lifecycle is testable without the reload wiring.
    pub orphan_defs: HashMap<String, EffectiveDef>,
}

/// What a config **means**: span-stripped, with every provider-declared duration key
/// canonicalized to its value (ADR-0028 amendment). The one definition the reload compares
/// against, so the two comparisons below — `behaves_the_same` and every [`EffectiveDef`] —
/// cannot answer differently.
///
/// A projection, in the family of [`StripSpans`] and [`EffectiveDef::autostart_blind`]:
/// lossy, one-way, only ever compared. The canonical clone never reaches the dashboard (the
/// info view renders the trigger's raw settings) and never reaches a provider.
fn canonical(config: &Config, schema: &dyn SettingsSchema) -> Config {
    let mut out = config.clone().stripped();
    afkd_config::canonicalize_durations(&mut out, schema);
    out
}

/// Whether the reloaded config `a` **behaves** the same as `b`: [`semantically_eq`] widened
/// with the schema's declared-duration canonicalization. The reload's "Config unchanged"
/// notion — the fast path a formatting-only rewrite (a comment, a reflow, `every 1m` written
/// `every 60s`) must hit.
pub(crate) fn behaves_the_same(a: &Config, b: &Config, schema: &dyn SettingsSchema) -> bool {
    canonical(a, schema) == canonical(b, schema)
}

/// Reconcile a reloaded `new` config against the last-good config-of-record `old` and
/// the set of currently `running` service names (ADR-0028). Pure — distinguishes the
/// four ADR cases by membership (in-old / in-new / running) and computes `stale` by
/// autostart-blind [`EffectiveDef`] drift on the running subset. Also returns the
/// orphan-def stash the caller carries into the next config-of-record.
///
/// Every comparison is made over the [`canonical`] form of both configs, so a duration
/// respelled in a key its provider declared drifts nothing. `schema` is `&'static` data, not
/// the [`crate::factories::ProviderRegistry`] — which is what keeps this function pure, and
/// what lets a test inject a schema that declares nothing and observe the byte-compare
/// underneath.
pub(crate) fn reconcile(
    old: &ConfigOfRecord,
    new: &Config,
    running: &HashSet<String>,
    schema: &dyn SettingsSchema,
) -> Reconcile {
    // Both sides, reduced to what they mean. Every `effective_def` below reads these, so the
    // orphan-def stash is canonical too and a re-adopt compares like for like. Two whole-
    // `Config` clones per human keypress.
    let old_config = canonical(&old.config, schema);
    let new = &canonical(new, schema);
    // The shared stash, read once: `reconcile` stays a pure function of its inputs, and a
    // concurrent stop-edge `release` cannot change the verdicts mid-computation.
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
            // Present in both → its recipe is replaced.
            replaced.push(name.clone());
        } else if running.contains(name) {
            // A returning id whose running orphan is still live → re-bind (adopt).
            adopted.push(name.clone());
        } else {
            // Brand-new id → inserted as Stopped.
            added.push(name.clone());
        }
    }

    // A removed id splits on whether it is still running: running → orphaned (kept
    // running, flagged); not running → dropped (its stale card is removed on apply).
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

    // Changed vs stale, the two different questions: `changed` is every `replaced` id whose
    // effective def differs, regardless of run state (drives the summary's count); `stale`
    // is the running subset of that whose *running instance* would behave differently — so
    // it compares the autostart-blind projection, carving out the one initial-state-only
    // field (drives the 🕸️ marker). `effective_def` is evaluated once per replaced id; the
    // blind clones are paid only on the changed-and-running path.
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
                    stale.push(name.clone()); // stale is running-only, and autostart-blind.
                }
            }
        }
    }
    // An adopted id re-binds a running orphan, whose definition the cor stashed when it left
    // (`stashed`, read here *before* it is pruned below). So the same two questions get
    // the same two answers as on the replaced path — an orphan pasted back verbatim drifted
    // nothing — and the running-only gate is free, since an adopted id runs by construction.
    // A missing stash entry means the orphan's baseline was never recorded (unreachable via
    // the reload wiring, which always reconciles the reload that orphaned it): fail safe by
    // presuming the running instance predates the readded definition.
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

    // The stash for the next config-of-record. The filter is the whole pruning story: an
    // adopted or re-added id is in `new_names` and leaves; an orphan whose instance died
    // (however it died — a crash emits no stop edge) is out of `running` and leaves; a
    // persistent orphan, in neither config and still running, is invisible to every bucket
    // above and stays. Newly-orphaned defs are snapshotted against `old_config`, i.e.
    // *before* the caller swaps the config that defines them.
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

// The reload-staleness spec (ADR-0028 amendment): the Axis 1–6 matrix over `reconcile`
// and `effective_def`. A file of its own rather than a `mod tests` section below — it is
// long, and it is the specification of a correctness property, not of any one item here.
// A `#[path]` sibling rather than a `reconcile/` subdirectory: this crate's sources are a
// flat `src/*.rs`, and proptest derives its regression-seed path from the source path, so
// the tracked `proptest-regressions/reconcile_matrix.txt` keeps resolving.
#[cfg(test)]
#[path = "reconcile_matrix.rs"]
mod reconcile_matrix;

#[cfg(test)]
mod tests {
    use super::*;

    // The confinement walk the parity test below reads from the other side, plus the
    // sandbox-registry vocabulary it needs to call it: all three stay at the crate root.
    use crate::testconfig::{load_src, v1};
    use crate::{confinable_stacks, sandbox_registry, uses_in_sandbox};

    /// A `service(interval)` named `name` whose `on_run` runs `cmd`, with `every 1s` and
    /// `settings` (each line ending in a newline).
    fn service(name: &str, settings: &str, cmd: &str) -> String {
        format!("{name} :: service(interval) {{\n  every 1s\n{settings}  on_run(run: core.Run) {{\n    $ {cmd}\n  }}\n}}\n")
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

    // --- ADR-0028 cold reload: pure reconcile + effective-def drift ------------

    /// Build a config-of-record from `src` (empty recipe map — `reconcile` reads only
    /// the config + the running set).
    fn cor(src: &str) -> ConfigOfRecord {
        ConfigOfRecord {
            config: load_src(src),
            ..Default::default()
        }
    }

    /// A running set from the given names.
    fn running(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// [`super::reconcile`] under the **production** schema — the one the run backend passes.
    /// Shadows the glob import, so the rows below stay about reconcile rather than about the
    /// declaration seam (`reconcile_matrix` carries the tests that are).
    fn reconcile(old: &ConfigOfRecord, new: &Config, running: &HashSet<String>) -> Reconcile {
        super::reconcile(old, new, running, &crate::factories::BuiltinSchema)
    }

    #[test]
    fn reconcile_new_id_is_added() {
        // A brand-new id (not in old, not running) is `added` (inserted as Stopped).
        let old = cor(&services(&[("a", "x")]));
        let new = load_src(&services(&[("a", "x"), ("b", "y")]));
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.added, vec!["b"]);
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.orphaned.is_empty() && r.adopted.is_empty());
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
        assert!(
            r.adopted.contains(&"bosse.1".to_string()),
            "{:?}",
            r.adopted
        );
        assert!(r.stale.contains(&"bosse.1".to_string()), "{:?}", r.stale);
        assert!(
            r.changed.contains(&"bosse.1".to_string()),
            "{:?}",
            r.changed
        );
        assert!(
            !r.added.contains(&"bosse.1".to_string()),
            "a running copy is never `added`: {:?}",
            r.added,
        );
    }

    #[test]
    fn reconcile_instance_count_change_is_ordinary_add_remove() {
        // ADR-0047: a changed `instances` count maps onto reconcile as plain
        // add/remove of the suffixed copies — no reconcile code knows `instances`.
        // `4→6` adds `bosse.4`, `bosse.5`; `6→3` drops `bosse.3`, `bosse.4`, `bosse.5`.
        let svc = |n: usize| program(&[service("bosse", &format!("  instances {n}\n"), "x")]);
        let four = cor(&svc(4));
        let six = load_src(&svc(6));
        let mut r = reconcile(&four, &six, &running(&[]));
        r.added.sort();
        assert_eq!(r.added, vec!["bosse.4", "bosse.5"]);

        let six = cor(&svc(6));
        let three = load_src(&svc(3));
        let mut r = reconcile(&six, &three, &running(&[]));
        r.dropped.sort();
        assert_eq!(r.dropped, vec!["bosse.3", "bosse.4", "bosse.5"]);

        // `1→2` is the one count change that renames (lang-v2 §12.5): the bare `bosse`
        // becomes copy `bosse.0`, so it drops and both copies are added.
        let one = cor(&svc(1));
        let two = load_src(&svc(2));
        let mut r = reconcile(&one, &two, &running(&[]));
        r.added.sort();
        assert_eq!(r.added, vec!["bosse.0", "bosse.1"]);
        assert_eq!(r.dropped, vec!["bosse"]);
    }

    #[test]
    fn reconcile_present_in_both_replaces_recipe() {
        let old = cor(&services(&[("a", "x")]));
        let new = load_src(&services(&[("a", "x2")]));
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.added.is_empty() && r.orphaned.is_empty());
    }

    #[test]
    fn reconcile_removed_running_id_is_orphaned() {
        // An id removed from the config but still running is `orphaned` (kept running).
        let old = cor(&services(&[("a", "x"), ("b", "y")]));
        let new = load_src(&services(&[("a", "x")]));
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        assert_eq!(r.orphaned, vec!["b"]);
        assert_eq!(r.replaced, vec!["a"]);
        assert!(r.dropped.is_empty(), "a running removed id is not dropped");
        // A removed id that is NOT running is `dropped`, never `orphaned` — the two are the
        // mutually-exclusive split of "removed".
        let r2 = reconcile(&old, &new, &running(&["a"]));
        assert!(r2.orphaned.is_empty());
        assert_eq!(r2.dropped, vec!["b"]);
    }

    #[test]
    fn reconcile_removed_stopped_id_is_dropped() {
        let old = cor(&services(&[("a", "x"), ("b", "y")]));
        let new = load_src(&services(&[("a", "x")]));
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.dropped, vec!["b"]);
        assert!(
            r.orphaned.is_empty(),
            "a not-running removed id is dropped, not orphaned"
        );
        assert!(r.added.is_empty());
    }

    #[test]
    fn reconcile_transitional_removed_id_is_orphaned_not_dropped() {
        // A removed service caught mid-transition (Starting/Stopping) is `is_running_badge`,
        // so it lands in the running set → `orphaned`, never a second `dropped` variant.
        let old = cor(&services(&[("a", "x")]));
        let new = load_src(&services(&[("z", "y")]));
        // `a` is running (a Starting/Stopping badge is in the running set by membership).
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.orphaned, vec!["a"]);
        assert!(
            r.dropped.is_empty(),
            "a transitional removed id is orphaned, not dropped"
        );
    }

    #[test]
    fn reconcile_returning_id_adopts_the_orphan_without_duplicate() {
        // A returning id (back in the config) that is still running as an orphan is
        // `adopted` (re-bound), never `added` — so no duplicate is inserted.
        let old = cor(&services(&[("a", "x")]));
        // `b` is running (a prior orphan) but absent from old.cor.config; the reload re-adds it.
        let new = load_src(&services(&[("a", "x"), ("b", "y")]));
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        assert_eq!(r.adopted, vec!["b"]);
        assert!(
            r.added.is_empty(),
            "a returning running id is adopted, not added"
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

    #[test]
    fn reconcile_effective_def_drift_via_the_service_block_marks_stale() {
        // An edit to a running service's own body drifts its effective def → stale.
        let old = cor(&services(&[("a", "x")]));
        let new = load_src(&services(&[("a", "EDITED")]));
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.stale, vec!["a"]);
        assert_eq!(
            r.changed,
            vec!["a"],
            "running drift is also counted as changed"
        );
        // The same edit on a STOPPED service is never stale (running-only) but IS counted
        // as changed (drift detection is run-state-agnostic).
        let r2 = reconcile(&old, &new, &running(&[]));
        assert!(r2.stale.is_empty(), "stale is running-only");
        assert_eq!(
            r2.changed,
            vec!["a"],
            "stopped drift still counts as changed"
        );
    }

    #[test]
    fn reconcile_effective_def_drift_via_a_shared_agent_marks_every_referencing_service_stale() {
        // Editing a SHARED agent drifts the effective def of every running service that
        // references it — even though the service blocks themselves are byte-identical.
        // On v1: the drift closure walks v1 steps, and reads no agent a v2 slot sends to.
        let old = ConfigOfRecord {
            config: v1::load_src(
                r#"
            agent shared { worker claude { model opus } }
            service a { trigger interval { } run { run_agent shared } }
            service b { trigger interval { } run { run_agent shared } }
            "#,
            ),
            ..Default::default()
        };
        let new = v1::load_src(
            r#"
            agent shared { worker claude { model sonnet } }
            service a { trigger interval { } run { run_agent shared } }
            service b { trigger interval { } run { run_agent shared } }
            "#,
        );
        let r = reconcile(&old, &new, &running(&["a", "b"]));
        let mut stale = r.stale.clone();
        stale.sort();
        assert_eq!(
            stale,
            vec!["a", "b"],
            "both referencing services drift via the shared agent"
        );
    }

    #[test]
    fn reload_flipping_autostart_on_a_running_service_does_not_stop_it() {
        // ADR-0043: `autostart` is initial-state-only. A reload that flips a
        // RUNNING service's `autostart` to `false` puts it in `replaced` — never
        // `added`/`orphaned` — so the reload issues no stop and no start (it never stops
        // a running service). Its one observable reload effect is the summary's changed
        // count, not the `*` badge: the running instance never reads `autostart`, so it
        // is not stale and a restart would accomplish nothing (ADR-0028 amendment).
        let old = cor(&program(&[service("web", "  autostart true\n", "x")]));
        let new = load_src(&program(&[service("web", "  autostart false\n", "x")]));
        let r = reconcile(&old, &new, &running(&["web"]));
        assert_eq!(r.replaced, vec!["web"]);
        assert!(
            r.added.is_empty() && r.orphaned.is_empty(),
            "an autostart edit is neither an add nor an orphan"
        );
        assert_eq!(
            r.changed,
            vec!["web"],
            "the definition differs → changed (the summary counts it)"
        );
        assert!(
            r.stale.is_empty(),
            "a running instance never reads `autostart` → not stale (and not stopped)"
        );
    }

    #[test]
    fn reconcile_unchanged_running_service_is_not_stale() {
        // An identical reload of a running service is replaced but NOT stale (no drift).
        let old = cor(&services(&[("a", "x")]));
        let new = load_src(&services(&[("a", "x")]));
        let r = reconcile(&old, &new, &running(&["a"]));
        assert_eq!(r.replaced, vec!["a"]);
        assert!(
            r.stale.is_empty(),
            "an unchanged running service is not stale"
        );
        assert!(
            r.changed.is_empty(),
            "an unchanged replaced service is not counted as changed"
        );
    }

    #[test]
    fn effective_def_walks_every_nested_body_and_breaks_run_workflow_cycles() {
        // A service that reaches shared resources through every body-bearing step —
        // `in_sandbox`, both arms of an `if`/`else`, a `times` loop, `in_worktree`,
        // `in_env`, `in_parallel`, and a `run_workflow` whose target self-references
        // (a cycle the walk must break) — collects each distinct name exactly once. On v1:
        // this is the v1 step walk, which a v2 slot's code never reaches.
        let config = v1::load_src(
            r#"
            agent coder { }
            sandbox restricted { network none }
            workflow shared { run_agent coder }
            workflow looper { run_workflow looper }
            service svc {
              trigger interval { }
              init { in_sandbox restricted { run_workflow shared } }
              run {
                if run_cmd "true" {
                  times 3 { run_agent coder }
                } else {
                  run_workflow looper
                }
              }
              cleanup {
                in_worktree origin/main {
                  in_env { LOG "1" } { in_parallel { run_agent coder } }
                }
              }
            }
            "#,
        );
        let svc = config
            .services
            .iter()
            .find(|s| s.name == "svc")
            .expect("service svc");
        let def = effective_def(&config, svc);

        // The sandbox reached inside `init`'s `in_sandbox` body.
        assert_eq!(
            def.sandboxes.iter().map(|s| &s.name).collect::<Vec<_>>(),
            vec!["restricted"]
        );
        // `coder` is referenced several times (the `times` body, the `in_parallel`
        // body, and transitively through `shared`) but appears once, resolved.
        assert_eq!(
            def.agents.iter().map(|a| &a.name).collect::<Vec<_>>(),
            vec!["coder"]
        );
        // Both `shared` (from `init`) and `looper` (from the `else` arm) are reached;
        // `looper`'s self-referential `run_workflow` is cycle-broken, so the walk
        // terminates and each workflow is listed once (sorted by name).
        assert_eq!(
            def.workflows.iter().map(|w| &w.name).collect::<Vec<_>>(),
            vec!["looper", "shared"]
        );
    }

    /// Drift ([`effective_def`]) and confinement ([`crate::confinable_stacks`]) must agree
    /// on which sandboxes a service reaches. They share one walk,
    /// [`collect_reachable_refs`], but differ after it: confinement filters through the
    /// registry, drift resolves and sorts. A `foreach` body is where the two once diverged:
    /// the loop pass expands every `foreach` away before lowering, so a loaded `Config`
    /// cannot hold one and the arm is unreachable in practice — but the walk recurses it
    /// anyway, precisely so the invariant regressing is not silent, and confinement
    /// fails **open** (`select_confiner` ⇒ `Unconfined`, ADR-0011 §5) when it
    /// under-reports. So the node is spliced in by hand, and the assertion is the two
    /// readings of the same fixture, not a hand-written expectation of either.
    #[test]
    fn a_sandbox_reached_only_through_a_foreach_body_is_seen_by_both_walks() {
        // On v1: the two walks read v1 steps, spliced below by hand.
        let mut config = v1::load_src(
            r#"
            map repos { blog x
                        api y }
            sandbox repo-only { network none }
            service svc {
              trigger interval { every 1h }
              run { run_cmd "true" }
            }
            "#,
        );
        // The body is nested — an `in_env` around the `in_sandbox` — so the recursion is
        // exercised, not just the arm.
        let looped = Step::ForEach {
            vars: vec!["repo".into(), "hook".into()],
            map: "repos".into(),
            body: vec![Step::InEnv {
                bindings: vec![afkd_config::EnvBinding {
                    name: "LOG".into(),
                    value: "1".into(),
                    line: 0,
                }],
                body: vec![Step::InSandbox {
                    name: "repo-only".into(),
                    body: vec![Step::RunCmd {
                        cmd: "deploy".into(),
                        timeout: None,
                        detached: false,
                    }],
                }],
            }],
            line: 0,
        };
        let svc = config
            .services
            .iter_mut()
            .find(|s| s.name == "svc")
            .expect("service svc");
        svc.on_trigger = vec![looped];

        let svc = &config.services[0];
        let registry = sandbox_registry(&config.sandboxes);
        assert_eq!(
            effective_def(&config, svc)
                .sandboxes
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>(),
            confinable_stacks(&config, svc, &registry)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            "the drift walk and the confinement walk disagree on the reached sandboxes"
        );
        // And the value both read is the sandbox the loop body asks for — so the parity
        // above is not two empties agreeing.
        assert!(uses_in_sandbox(&config, svc, &registry));
        assert_eq!(
            confinable_stacks(&config, svc, &registry)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            vec!["repo-only"]
        );
    }
}
