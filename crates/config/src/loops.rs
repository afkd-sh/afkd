//! `foreach` expansion: the post-merge, pre-const loop pass (ADR-0061 §7).
//!
//! `foreach k v… in NAME { … }` iterates a named `map`, binding each loop variable to
//! one atom of an entry (the first variable to the key, the rest to the value atoms,
//! positionally) and cloning its body once per entry, in map order — **one mechanism,
//! two body kinds** (ADR-0061 §4):
//!
//! - **top-level** (`expand`/`expand_collecting` → [`expand_one`]): the body is
//!   definitions, stamped into `raw` via [`crate::resolve::stamp_definition`];
//! - **step position, inside a workflow/service body** (phase 2,
//!   [`expand_step_foreaches`] → [`expand_one_step_foreach`]): the body is steps,
//!   spliced inline in place of the `foreach` node.
//!
//! Both are **pure textual substitution** at resolve time, mirroring [`crate::consts`]:
//! after the pass the tree holds ordinary `Service`/`Workflow`/… definitions and
//! ordinary `Step`s, and every downstream consumer — the const pass, `validate`, the
//! interpreter, the TUI — is ignorant that `foreach` was ever written (ADR-0061 §1). A
//! step `foreach` additionally enforces the §9 `break` rule and the §14 no-nesting rule.
//!
//! It runs **after** the include walk merges every file into one [`RawConfig`] and
//! **immediately before** [`crate::consts::resolve`] (`resolve.rs`). The order is
//! load-bearing (ADR-0061 §7): the loop pass substitutes **only** the declared loop
//! variables and is otherwise `@`-blind — an entry's `@{env:…}`/`@{CONST}` atoms and
//! a body's `@{CONST}` references are injected as literal text and resolved **once**,
//! later, by the single const/env pass. A body's `@{repo}` (a loop var) is replaced
//! here; its `@{OWNER}` (a const) and `@{MAP:key}` (a lookup) are left verbatim.
//!
//! Per authored `foreach`, in stamp order, the pass:
//! 1. rejects a loop variable that **shadows a const** (`LoopVarShadowsConst`, §6);
//! 2. looks the **map** up by name (`UndefinedForeachMap` + `suggest::nearest`, §10);
//! 3. rejects a map declared **after** the `foreach` in merged order
//!    (`MapUsedBeforeDeclared`, §7 — the deliberate divergence from order-independent
//!    `const`);
//! 4. per entry, **arity-checks** it against the variable count
//!    (`ForeachArityMismatch`, §3) and, on a match, clones the body, substitutes the
//!    loop variables, and stamps the cloned definitions back into `raw` through
//!    [`crate::resolve::stamp_definition`].
//!
//! ## Its own substitution walk (not shared with `consts`)
//!
//! This pass owns a small walk that visits every string leaf and applies
//! loop-variable interpolation. It deliberately does **not** reuse `consts`'
//! `substitute_tree`: the semantics differ — interpolate-only vs. also atom-splice,
//! leave-literal-**no-error** vs. `UndefinedConst`, and the loop pass must additionally
//! rewrite definition **names** (a definition's identity, not a value leaf the const
//! walk visits, §8). Like [`crate::consts::walk_step`], the [`Step`] match is
//! **exhaustive (no wildcard)** so a future variant is a compile error in both passes.
//!
//! Two entry points share a collecting core, mirroring [`crate::consts`]: [`expand`]
//! (first fault, the run path) and [`expand_collecting`] (gather all, behind
//! `validate`). Both drain `raw.foreaches`; the run path discards the tree on its
//! first `Err`, so its best-effort partial expansion is never observed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::error::ConfigError;
use crate::grammar::{Item, RawConst, RawForEach, RawMap};
use crate::model::{Guard, LifecycleTarget, Prompt, Step};
use crate::raw::{Located, RawConfig};
use crate::report::Finding;
use crate::settings::{SettingsTree, SettingsValue};
use crate::suggest;

/// Expand every top-level `foreach` across `raw`, returning the **first** fault (the
/// run path). Findings are appended in stamp order (shadow → undefined → used-before
/// → arity), so the first collected is the first a short-circuiting walk would hit.
pub(crate) fn expand(raw: &mut RawConfig) -> Result<(), ConfigError> {
    match expand_collecting(raw).into_iter().next() {
        Some(finding) => Err(finding.error),
        None => Ok(()),
    }
}

/// Expand every top-level `foreach` across `raw`, gathering **every** fault as a
/// [`Finding`] located at its file. Best-effort: a `foreach` with a header-level
/// fault is skipped whole, and a single mismatched entry is skipped alone (its
/// siblings still expand), so the const and semantic passes still run and co-report.
pub(crate) fn expand_collecting(raw: &mut RawConfig) -> Vec<Finding> {
    // Drain the foreaches regardless of faults — nothing lingers for validate.
    let foreaches = std::mem::take(&mut raw.foreaches);
    let mut errors: Vec<Finding> = Vec::new();
    // The definitions to stamp back once the read-only borrows of `raw` are dropped:
    // each is a cloned, already-substituted body item plus the `foreach`'s file.
    let mut stamped: Vec<(Item, PathBuf)> = Vec::new();

    {
        // Read-only lookups over the (untouched) merged tree; see [`Lookups`].
        let lookups = Lookups::new(&raw.maps, &raw.consts);
        for located in &foreaches {
            expand_one(
                &located.item,
                &located.file,
                &lookups,
                &mut stamped,
                &mut errors,
            );
        }
    }

    for (item, file) in stamped {
        crate::resolve::stamp_definition(raw, item, &file);
    }

    // Phase 2 (ADR-0061 §4, step position): expand every workflow-body `foreach` over
    // the definition step lists — both hand-written and produced by the phase-1 stamp
    // above (so a step `foreach` inside a top-level-`foreach`-stamped workflow expands
    // too). It runs after the stamp loop and before returning, so downstream stays
    // foreach-free exactly as the top-level form leaves it.
    expand_step_foreaches(raw, &mut errors);

    errors
}

/// The read-only namespace snapshot a `foreach` validates against: the map lookup
/// (first occurrence wins for a duplicated name, matching `consts::collect_defs`; a
/// duplicate map is `validate`'s job, not ours), the defined-const names (the §6
/// shadow check), and the map-name list (the `suggest::nearest` did-you-mean). Shared
/// by both expansion phases.
struct Lookups<'a> {
    maps: HashMap<&'a str, &'a Located<RawMap>>,
    const_names: HashSet<&'a str>,
    map_names: Vec<&'a str>,
}

impl<'a> Lookups<'a> {
    fn new(maps: &'a [Located<RawMap>], consts: &'a [Located<RawConst>]) -> Self {
        let mut lookup: HashMap<&str, &Located<RawMap>> = HashMap::new();
        for located in maps {
            lookup.entry(located.item.name.as_str()).or_insert(located);
        }
        Lookups {
            maps: lookup,
            const_names: consts.iter().map(|c| c.item.name.as_str()).collect(),
            map_names: maps.iter().map(|m| m.item.name.as_str()).collect(),
        }
    }
}

/// Expand one `foreach`: validate its header, then clone + substitute + queue its
/// body definitions once per matching map entry (ADR-0061 §7). Header faults skip the
/// whole directive; an entry-level arity fault skips that entry alone.
fn expand_one(
    fe: &RawForEach,
    file: &Path,
    lookups: &Lookups,
    stamped: &mut Vec<(Item, PathBuf)>,
    errors: &mut Vec<Finding>,
) {
    // Shadow (§6): a loop variable may not take the name of a defined const — the
    // two namespaces must not silently overlap.
    for var in &fe.vars {
        if lookups.const_names.contains(var.as_str()) {
            errors.push(Finding {
                file: file.to_path_buf(),
                error: ConfigError::LoopVarShadowsConst {
                    var: var.clone(),
                    line: fe.line,
                },
            });
            return;
        }
    }

    // Undefined map (§7/§10): the named map must exist, with a did-you-mean.
    let Some(located_map) = lookups.maps.get(fe.map.as_str()) else {
        errors.push(Finding {
            file: file.to_path_buf(),
            error: ConfigError::UndefinedForeachMap {
                name: fe.map.clone(),
                line: fe.line,
                suggestion: suggest::nearest(&fe.map, &lookups.map_names),
            },
        });
        return;
    };
    let map = &located_map.item;

    // Declare-before-use (§7): a map spliced after the `foreach` in merged order is a
    // forward reference — the same rule a `const` body reference now follows (ADR-0051).
    if map.order > fe.order {
        errors.push(Finding {
            file: file.to_path_buf(),
            error: ConfigError::MapUsedBeforeDeclared {
                name: fe.map.clone(),
                line: fe.line,
            },
        });
        return;
    }

    for entry in &map.entries {
        // Arity (§3): the entry's atom count (key + value atoms) must equal the loop
        // variable count. A mismatch faults at the **entry's** line and skips that
        // entry only — a best-effort so the map's other entries still expand.
        let expected = fe.vars.len();
        let found = 1 + entry.value.len();
        if found != expected {
            errors.push(Finding {
                // The offending entry lives in the map's file, not the `foreach`'s.
                file: located_map.file.clone(),
                error: ConfigError::ForeachArityMismatch {
                    map: fe.map.clone(),
                    key: entry.key.clone(),
                    expected,
                    found,
                    line: entry.line,
                },
            });
            continue;
        }

        // The per-iteration binding: the first variable to the key, the rest to the
        // value atoms, positionally. Arity matched, so `fe.vars[0]` and each
        // `fe.vars[i + 1]` exist.
        let mut binding: HashMap<&str, &str> = HashMap::with_capacity(expected);
        binding.insert(fe.vars[0].as_str(), entry.key.as_str());
        for (i, val) in entry.value.iter().enumerate() {
            binding.insert(fe.vars[i + 1].as_str(), val.as_str());
        }

        for body_item in &fe.body {
            let mut item = body_item.clone();
            subst_item(&mut item, &binding);
            stamped.push((item, file.to_path_buf()));
        }
    }
}

/// Phase 2 (ADR-0061 §4, step position): expand every workflow-body `foreach` across
/// each definition's step lists, in place. It walks `raw.workflows` and each service's
/// `init`/`on_trigger`/`cleanup` — disjoint fields from the `maps`/`consts` the
/// [`Lookups`] borrow, so the read and the mutation split cleanly. Findings are
/// located at the enclosing definition's file (an entry-arity fault at the **map's**
/// file, mirroring phase 1).
fn expand_step_foreaches(raw: &mut RawConfig, errors: &mut Vec<Finding>) {
    // Split-borrow the four fields we touch: `maps`/`consts` feed the lookups
    // (immutable), `workflows`/`services` carry the step lists (mutated).
    let RawConfig {
        maps,
        consts,
        workflows,
        services,
        ..
    } = raw;
    let lookups = Lookups::new(maps, consts);

    for wf in workflows.iter_mut() {
        expand_steps(&mut wf.item.steps, &wf.file, &lookups, errors);
    }
    for svc in services.iter_mut() {
        // `svc.file` and each step body are disjoint fields of the one `&mut svc`.
        expand_steps(&mut svc.init, &svc.file, &lookups, errors);
        expand_steps(&mut svc.on_trigger, &svc.file, &lookups, errors);
        expand_steps(&mut svc.cleanup, &svc.file, &lookups, errors);
    }
}

/// Expand every `Step::ForEach` in `steps` (and inside every body-bearing wrapper),
/// in place, so downstream sees a foreach-free step list.
///
/// Two passes over the list: first recurse into every **non-`foreach`** wrapper so a
/// step `foreach` nested in a `times`/`if`/`in_*` expands; then splice each `foreach`
/// standing at this level. A `foreach`'s own body is deliberately **not** recursed in
/// the first pass — [`expand_one_step_foreach`] owns it, so its §14 nested-foreach scan
/// still sees an un-expanded inner `foreach`. The splice's output is already
/// foreach-free (§14 guarantees no nested one survived), so it needs no re-walk.
fn expand_steps(steps: &mut Vec<Step>, file: &Path, lookups: &Lookups, errors: &mut Vec<Finding>) {
    for step in steps.iter_mut() {
        match step {
            Step::If {
                body, else_body, ..
            } => {
                expand_steps(body, file, lookups, errors);
                expand_steps(else_body, file, lookups, errors);
            }
            Step::Repeat { body, .. }
            | Step::InParallel { body }
            | Step::InEnv { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InSandbox { body, .. } => expand_steps(body, file, lookups, errors),
            // A `foreach` is spliced below; a leaf has no body. A guard holds only
            // command steps (ADR-0038), never a `foreach`, so it is not walked.
            _ => {}
        }
    }

    let mut i = 0;
    while i < steps.len() {
        if !matches!(steps[i], Step::ForEach { .. }) {
            i += 1;
            continue;
        }
        let Step::ForEach {
            vars,
            map,
            body,
            line,
        } = steps.remove(i)
        else {
            unreachable!("guarded by the `matches!` above")
        };
        let expanded = expand_one_step_foreach(&vars, &map, line, &body, file, lookups, errors);
        let n = expanded.len();
        steps.splice(i..i, expanded);
        i += n;
    }
}

/// Validate and expand one step `foreach` into its 0..N replacement steps (empty on
/// any header/body fault, so the faulted node vanishes — no residue for the const
/// pass). Checks run in order: nested-foreach (§14) → break-binds (§9) → const-shadow
/// (§6) → undefined-map (§10) → per-entry arity + clone-and-substitute (§3/§4). There
/// is **no** declare-before-use check: a step `foreach` carries no merged order to
/// compare, so it may name any defined map (mirroring order-independent `@{MAP:key}`).
fn expand_one_step_foreach(
    vars: &[String],
    map_name: &str,
    line: usize,
    body: &[Step],
    file: &Path,
    lookups: &Lookups,
    errors: &mut Vec<Finding>,
) -> Vec<Step> {
    let fault = |errors: &mut Vec<Finding>, error: ConfigError| {
        errors.push(Finding {
            file: file.to_path_buf(),
            error,
        });
    };

    // §14: a nested `foreach` anywhere in the body (through any wrapper, including
    // `times`) is banned — reject against the inner directive and drop.
    if let Some(inner_line) = find_nested_foreach(body) {
        fault(errors, ConfigError::ForeachNested { line: inner_line });
        return Vec::new();
    }

    // §9: a `break` whose nearest enclosing loop is this `foreach` has no loop to bind
    // to. A `break` inside a nested `times` binds to that `times` and is left alone.
    if let Some(break_line) = find_binding_break(body) {
        fault(errors, ConfigError::BreakBindsForeach { line: break_line });
        return Vec::new();
    }

    // §6: a loop variable may not shadow a defined const.
    for var in vars {
        if lookups.const_names.contains(var.as_str()) {
            fault(
                errors,
                ConfigError::LoopVarShadowsConst {
                    var: var.clone(),
                    line,
                },
            );
            return Vec::new();
        }
    }

    // §10: the named map must exist, with a did-you-mean.
    let Some(located_map) = lookups.maps.get(map_name) else {
        fault(
            errors,
            ConfigError::UndefinedForeachMap {
                name: map_name.to_string(),
                line,
                suggestion: suggest::nearest(map_name, &lookups.map_names),
            },
        );
        return Vec::new();
    };
    let map = &located_map.item;

    let expected = vars.len();
    let mut out: Vec<Step> = Vec::new();
    for entry in &map.entries {
        // Arity (§3): a mismatch faults at the entry's line and skips that entry only,
        // so the map's other entries still expand (phase-1 parity).
        let found = 1 + entry.value.len();
        if found != expected {
            errors.push(Finding {
                file: located_map.file.clone(),
                error: ConfigError::ForeachArityMismatch {
                    map: map_name.to_string(),
                    key: entry.key.clone(),
                    expected,
                    found,
                    line: entry.line,
                },
            });
            continue;
        }

        // The per-iteration binding: first variable to the key, the rest to the value
        // atoms, positionally. Arity matched, so every indexed variable exists.
        let mut binding: Binding = HashMap::with_capacity(expected);
        binding.insert(vars[0].as_str(), entry.key.as_str());
        for (i, val) in entry.value.iter().enumerate() {
            binding.insert(vars[i + 1].as_str(), val.as_str());
        }

        for step in body {
            let mut cloned = step.clone();
            subst_step(&mut cloned, &binding);
            out.push(cloned);
        }
    }
    out
}

/// The line of the first `foreach` nested anywhere in `steps` — through every wrapper,
/// **including** `times` (a nested `foreach` at any depth is banned, §14).
fn find_nested_foreach(steps: &[Step]) -> Option<usize> {
    steps.iter().find_map(|step| match step {
        Step::ForEach { line, .. } => Some(*line),
        Step::If {
            body, else_body, ..
        } => find_nested_foreach(body).or_else(|| find_nested_foreach(else_body)),
        Step::Repeat { body, .. }
        | Step::InParallel { body }
        | Step::InEnv { body, .. }
        | Step::InWorktree { body, .. }
        | Step::InSandbox { body, .. } => find_nested_foreach(body),
        _ => None,
    })
}

/// The line of the first `break` whose nearest enclosing loop is *this* `foreach`:
/// recurse through non-loop wrappers, but **stop** at a `Repeat` (a `break` there binds
/// to the `times`) and at a nested `Step::ForEach` (already faulted by §14, so its
/// interior is not ours). §9.
fn find_binding_break(steps: &[Step]) -> Option<usize> {
    steps.iter().find_map(|step| match step {
        Step::Break { line } => Some(*line),
        // A nested loop captures its own `break`s; do not descend.
        Step::Repeat { .. } | Step::ForEach { .. } => None,
        Step::If {
            body, else_body, ..
        } => find_binding_break(body).or_else(|| find_binding_break(else_body)),
        Step::InParallel { body }
        | Step::InEnv { body, .. }
        | Step::InWorktree { body, .. }
        | Step::InSandbox { body, .. } => find_binding_break(body),
        _ => None,
    })
}

/// The per-iteration loop-variable binding: name → the entry atom it stands for.
type Binding<'a> = HashMap<&'a str, &'a str>;

/// Substitute the loop variables through one cloned body definition, rewriting its
/// **name** (its identity, §8) and every stringly-typed leaf. The body reader admits
/// only the five definition kinds, so the other [`Item`] arms are unreachable.
fn subst_item(item: &mut Item, binding: &Binding) {
    match item {
        Item::Workflow(wf) => {
            interp(&mut wf.name, binding);
            subst_steps(&mut wf.steps, binding);
        }
        Item::Service(svc) => {
            interp(&mut svc.name, binding);
            subst_path(&mut svc.root, binding);
            if let Some(trigger) = &mut svc.trigger {
                subst_settings(&mut trigger.settings, binding);
            }
            for b in &mut svc.env {
                interp(&mut b.value, binding);
            }
            if let Some(name) = &mut svc.sandbox {
                interp(name, binding);
            }
            if let Some(name) = &mut svc.queue {
                interp(name, binding);
            }
            if let Some(i) = &mut svc.icon {
                interp(i, binding);
            }
            if let Some(d) = &mut svc.description {
                interp(d, binding);
            }
            subst_steps(&mut svc.init, binding);
            subst_steps(&mut svc.on_trigger, binding);
            subst_steps(&mut svc.cleanup, binding);
        }
        Item::Agent(ag) => {
            interp(&mut ag.name, binding);
            subst_settings(&mut ag.settings, binding);
            for skill in &mut ag.skills {
                interp(skill, binding);
            }
        }
        Item::Sandbox(sb) => {
            interp(&mut sb.name, binding);
            subst_settings(&mut sb.policy, binding);
        }
        Item::Queue(q) => {
            // A queue's only interpolable part is its name, which is also its identity
            // (§8): `parallelism` is parsed as a number at the grammar, exactly as a
            // service's `instances` is, so no `@CONST` can reach it.
            interp(&mut q.name, binding);
        }
        // The body reader (`parse_foreach_body`) admits only the five definition
        // kinds, so no other item can reach the clone-and-substitute walk.
        other => unreachable!(
            "foreach body holds only definitions, got a non-definition item: {}",
            item_kind(other)
        ),
    }
}

/// A short name for the unreachable [`subst_item`] arm's panic message.
fn item_kind(item: &Item) -> &'static str {
    match item {
        Item::Workflow(_) => "workflow",
        Item::Service(_) => "service",
        Item::Agent(_) => "agent",
        Item::Sandbox(_) => "sandbox",
        Item::Queue(_) => "queue",
        Item::RunsDir(_) => "runs_dir",
        Item::Const(_) => "const",
        Item::Map(_) => "map",
        Item::ForEach(_) => "foreach",
        Item::Bind(_) => "bind",
        Item::Top(_) => "top",
        Item::Keys(_) => "keys",
        Item::Plugin(_) => "plugin",
        Item::Include { .. } => "include",
    }
}

/// Substitute every step in a body.
fn subst_steps(steps: &mut [Step], binding: &Binding) {
    for step in steps {
        subst_step(step, binding);
    }
}

/// Substitute the command leaves of a guard expression, through `not`/`&&`/`||`.
fn subst_guard(guard: &mut Guard, binding: &Binding) {
    match guard {
        Guard::Cmd(step) => subst_step(step, binding),
        Guard::Not(inner) => subst_guard(inner, binding),
        Guard::And(lhs, rhs) | Guard::Or(lhs, rhs) => {
            subst_guard(lhs, binding);
            subst_guard(rhs, binding);
        }
    }
}

/// Substitute one step's string operands, recursing into body-bearing variants.
///
/// The `match` has **no wildcard**, mirroring [`crate::consts::walk_step`]: a step
/// variant added later cannot be silently skipped — the compiler forces a decision.
/// `RunAgent`'s `name` substitutes like `RunWorkflow`'s and `InSandbox`'s: all three
/// are definition references [`crate::validate::resolve_step_refs`] resolves at load,
/// so an unsubstituted `@{var}` would no longer survive the load — it would fault as
/// an unknown agent naming the template text.
fn subst_step(step: &mut Step, binding: &Binding) {
    match step {
        Step::RunAgent { name, over } => {
            interp(name, binding);
            match &mut over.prompt {
                Prompt::Inline(s) | Prompt::File(s) => interp(s, binding),
                Prompt::Empty => {}
            }
            if let Some(list) = &mut over.skills {
                for skill in list {
                    interp(skill, binding);
                }
            }
            subst_settings(&mut over.worker, binding);
        }
        Step::RunWorkflow { name } => interp(name, binding),
        Step::RunCmd {
            cmd,
            timeout: _,
            detached: _,
        } => interp(cmd, binding),
        Step::PathExists { path } => interp(path, binding),
        Step::IsFile { path } => interp(path, binding),
        Step::IsDir { path } => interp(path, binding),
        Step::DeleteFile { path, props } => {
            interp(path, binding);
            subst_settings(props, binding);
        }
        Step::DeleteDir { path, props } => {
            interp(path, binding);
            subst_settings(props, binding);
        }
        Step::CreateDir { path, props } => {
            interp(path, binding);
            subst_settings(props, binding);
        }
        Step::RunPlugin {
            name,
            verb,
            props,
            line: _,
        } => {
            interp(name, binding);
            interp(verb, binding);
            subst_settings(props, binding);
        }
        Step::Break { .. }
        | Step::AfkdQuit { .. }
        | Step::AfkdReload { .. }
        | Step::Sleep { .. } => {}
        // v2 code has no `foreach`: a checked program's templates are expanded already.
        Step::Code { .. } => {}
        Step::AfkdLifecycle { target, .. } => {
            // A `Named` operand is a definition-name reference (an `afkd_trigger
            // "@{repo}"` sibling, §13); `self` is a reserved literal.
            if let LifecycleTarget::Named(name) = target {
                interp(name, binding);
            }
        }
        Step::AfkdQueue { queue, .. } => {
            // A definition-name reference, so a `foreach` variable interpolates into
            // the lane exactly as it does into `in_sandbox NAME`. The width is a
            // `usize` by here and takes no substitution.
            interp(queue, binding);
        }
        Step::InWorktree { rev, body } => {
            interp(rev, binding);
            subst_steps(body, binding);
        }
        Step::InSandbox { name, body } => {
            interp(name, binding);
            subst_steps(body, binding);
        }
        Step::If {
            guard,
            body,
            else_body,
        } => {
            subst_guard(guard, binding);
            subst_steps(body, binding);
            subst_steps(else_body, binding);
        }
        Step::Repeat { times: _, body } => subst_steps(body, binding),
        Step::InParallel { body } => subst_steps(body, binding),
        Step::InEnv { bindings, body } => {
            for b in bindings {
                interp(&mut b.value, binding);
            }
            subst_steps(body, binding);
        }
        Step::Fail { reason, .. } => {
            if let Some(r) = reason {
                interp(r, binding);
            }
        }
        Step::ForEach {
            vars, map, body, ..
        } => {
            // A step `foreach` nested in a definition a **top-level** `foreach` stamps
            // (the composition edge). The outer loop variables substitute into the
            // inner map name and body, but an inner loop variable **shadows** the outer
            // binding within its own body — it is rebound per entry by phase 2, which
            // then expands this node away. So drop each inner var from the binding
            // before recursing.
            interp(map, binding);
            let mut inner = binding.clone();
            for v in vars.iter() {
                inner.remove(v.as_str());
            }
            subst_steps(body, &inner);
        }
    }
}

/// Recurse a settings tree, substituting every entry's value and nested block.
fn subst_settings(tree: &mut SettingsTree, binding: &Binding) {
    for entry in tree.entries_mut() {
        if let Some(value) = &mut entry.value {
            match value {
                SettingsValue::Scalar(s) => interp(s, binding),
                SettingsValue::List(items) => {
                    for it in items {
                        interp(it, binding);
                    }
                }
            }
        }
        if let Some(block) = &mut entry.block {
            subst_settings(block, binding);
        }
    }
}

/// Substitute a `PathBuf` slot (a service `work_dir`/`root`) through its string form,
/// rewriting only when the substitution changed it.
fn subst_path(p: &mut PathBuf, binding: &Binding) {
    let mut s = p.to_string_lossy().into_owned();
    interp(&mut s, binding);
    if Path::new(&s) != p.as_path() {
        *p = PathBuf::from(s);
    }
}

/// Interpolate bound `@{var}` references in place, leaving every other `@`-reference
/// verbatim for the const pass. The overwhelmingly common no-`@` string scans nothing.
fn interp(s: &mut String, binding: &Binding) {
    if !s.contains('@') {
        return;
    }
    let new = interpolate_loop_vars(s, binding);
    if new != *s {
        *s = new;
    }
}

/// Scan `s` for `@{name}` and replace it **only** when `name` is a bound loop
/// variable, else copy it verbatim; leave a `@@{` escape and a bare `@name` untouched
/// (both the const pass's to resolve). An unterminated `@{` (no `}`) stays literal.
///
/// `@@{` is left **as written** (not unescaped to `@{`): the const pass runs after and
/// performs the single unescape, so touching it here would double-process it.
fn interpolate_loop_vars(s: &str, binding: &Binding) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        // `@@{` — a const-pass escape; copy it verbatim (inner `@{` consumed, so it
        // cannot re-trigger) and leave the unescape to the const pass.
        if chars[i] == '@' && chars.get(i + 1) == Some(&'@') && chars.get(i + 2) == Some(&'{') {
            out.push_str("@@{");
            i += 3;
            continue;
        }
        // `@{…}` — interpolate up to the first `}` when it names a loop variable.
        if chars[i] == '@' && chars.get(i + 1) == Some(&'{') {
            match chars[i + 2..].iter().position(|&c| c == '}') {
                Some(rel) => {
                    let name: String = chars[i + 2..i + 2 + rel].iter().collect();
                    match binding.get(name.as_str()) {
                        Some(val) => out.push_str(val),
                        // Not a loop variable — leave it for the const pass.
                        None => {
                            out.push_str("@{");
                            out.push_str(&name);
                            out.push('}');
                        }
                    }
                    i += 2 + rel + 1; // past the closing `}`
                }
                None => {
                    out.push_str("@{");
                    i += 2;
                }
            }
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    //! End-to-end expansion tests driving the whole pass through the public load
    //! surface — [`ConfigLoader::load`] / `load_collecting` / `load` with a pinned
    //! env over a [`MemoryLoader`] — the same idiom as [`crate::consts`]'s tests.

    use crate::*;

    /// Load a single in-memory main file, returning the first fault on error.
    fn load(src: &str) -> Result<Config, ConfigError> {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .load()
    }

    /// Load a single in-memory main file in collecting mode.
    fn collect(src: &str) -> LoadOutcome {
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .load_collecting()
    }

    /// Load a single in-memory main file against a **pinned** environment.
    fn load_env(src: &str, vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let env: std::collections::HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        ConfigLoader::builder()
            .loader(MemoryLoader::new().with("afkd.conf", src))
            .root("afkd.conf")
            .env(env)
            .load()
    }

    /// The first finding matching `pred`, or a panic naming the outcome.
    fn find(o: &LoadOutcome, pred: impl Fn(&ConfigError) -> bool) -> &Finding {
        o.errors
            .iter()
            .find(|f| pred(&f.error))
            .unwrap_or_else(|| panic!("no matching finding in {:?}", o.errors))
    }

    /// The loaded services' names, sorted for a stable assertion.
    fn service_names(cfg: &Config) -> Vec<String> {
        let mut names: Vec<String> = cfg.services.iter().map(|s| s.name.clone()).collect();
        names.sort();
        names
    }

    /// The one service named `name`, or a panic.
    fn service<'a>(cfg: &'a Config, name: &str) -> &'a crate::Service {
        cfg.services
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no service `{name}` in {:?}", service_names(cfg)))
    }

    /// The steps of the one workflow named `name`, or a panic.
    fn workflow_steps<'a>(cfg: &'a Config, name: &str) -> &'a [crate::Step] {
        cfg.workflows
            .iter()
            .find(|w| w.name == name)
            .map(|w| w.steps.as_slice())
            .unwrap_or_else(|| panic!("no workflow `{name}`"))
    }

    /// The `run_cmd` command of a step, or a panic — the step body tests below emit
    /// only `run_cmd`s, so this reads the one operand the assertion cares about.
    fn cmd(step: &crate::Step) -> &str {
        match step {
            crate::Step::RunCmd { cmd, .. } => cmd,
            other => panic!("expected a run_cmd, got {other:?}"),
        }
    }

    /// The `run_cmd` commands of a whole step list, in order.
    fn cmds(steps: &[crate::Step]) -> Vec<&str> {
        steps.iter().map(cmd).collect()
    }

    // --- §4 stamping one definition per entry ----------------------------------

    #[test]
    fn foreach_stamps_one_definition_per_entry() {
        // A two-entry map, a body service templated on the key, stamps two services
        // named after the keys with the key interpolated into `work_dir`.
        let cfg = load(
            "map repos {\n  blog x\n  api y\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" {\n    \
                 work_dir \"/w/@{repo}\"\n    \
                 trigger interval { every 1h }\n    \
                 run { run_cmd \"deploy @{repo}\" }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(service_names(&cfg), vec!["api", "blog"]);
        assert_eq!(
            service(&cfg, "blog").root,
            std::path::PathBuf::from("/w/blog")
        );
        let Step::RunCmd { cmd, .. } = &service(&cfg, "api").on_trigger[0] else {
            panic!("expected a run_cmd");
        };
        assert_eq!(cmd, "deploy api");
    }

    #[test]
    fn foreach_substitutes_the_loop_variable_into_an_icon() {
        // `icon` is walked by the loop pass, so an `icon "@{hook}"` inside a `foreach` body
        // carries the expanded loop variable, not the literal.
        let cfg = load(
            "map repos {\n  blog 📝\n  api 🔌\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" {\n    \
                 icon \"@{hook}\"\n    \
                 trigger interval { every 1h }\n    \
                 run { run_cmd \"true\" }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(service(&cfg, "blog").icon, "📝");
        assert_eq!(service(&cfg, "api").icon, "🔌");
    }

    /// §8: the substitution walk reaches **every** stringly-typed position of every
    /// definition kind the body admits — not just the name/icon/`run_cmd` operand the
    /// tests above sample. One kitchen-sink `foreach` over a two-entry map, asserted
    /// through the public `load` (so every value read is production-produced), for
    /// both entries: a leftover `@{` anywhere reds it.
    ///
    /// The map's value atoms are deliberately awkward — an emoji and a quoted string
    /// carrying a space and non-ASCII text — so a position that drops the
    /// substitution, or applies it twice, is visible rather than absorbed.
    ///
    /// `run_agent`'s **name** is the one documented non-substitution (see
    /// [`subst_step`]); it is asserted as such, so the boundary cannot drift silently.
    #[test]
    fn a_foreach_substitutes_its_variable_in_every_position_of_every_definition() {
        let cfg = load(
            "map repos {\n  \
               blog 📝 \"重要 notes\"\n  \
               api 🔌 \"ingest ✓\"\n\
             }\n\
             foreach repo icon note in repos {\n  \
               sandbox \"@{repo}-box\" { network none; read_only \"/w/@{repo}\" }\n  \
               queue \"@{repo}-lane\"\n  \
               workflow \"@{repo}-setup\" { run_cmd \"setup @{note}\" }\n  \
               agent \"@{repo}-bot\" {\n    \
                 worker claude { model \"@{note}\"; skills \"@{repo}/review\" }\n  \
               }\n  \
               service \"@{repo}-sibling\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n  \
               service \"@{repo}\" {\n    \
                 work_dir \"/w/@{repo}\"\n    \
                 icon \"@{icon}\"\n    \
                 description \"@{note}\"\n    \
                 sandbox \"@{repo}-box\"\n    \
                 queue \"@{repo}-lane\"\n    \
                 trigger kanban { repo \"@{repo}\"; filter { branch \"@{note}\" } }\n    \
                 env { NOTE \"@{note}\" }\n    \
                 init {\n      \
                   run_workflow \"@{repo}-setup\"\n      \
                   create_dir \"/w/@{repo}/logs\" { create_parents true }\n    \
                 }\n    \
                 run {\n      \
                   if is_file \"/w/@{repo}/README.md\" { run_cmd \"echo @{note}\" } \
                     else { fail \"@{note}\" }\n      \
                   times 2 { path_exists \"/w/@{repo}\" }\n      \
                   in_parallel { is_dir \"/w/@{repo}\"; delete_file \"/w/@{repo}/tmp\" { force true } }\n      \
                   in_env { NOTE \"@{note}\" } { delete_dir \"/w/@{repo}/old\" { recurse true } }\n      \
                   in_sandbox \"@{repo}-box\" { run_cmd \"in box @{note}\" }\n      \
                   in_worktree \"@{repo}-branch\" { run_cmd \"in tree @{note}\" }\n      \
                   afkd_trigger \"@{repo}-sibling\"\n      \
                   run_agent \"@{repo}-bot\" { prompt \"@{note}\"; worker { model \"@{icon}\"; skills \"@{repo}/lint\" } }\n    \
                 }\n    \
                 cleanup { run_cmd \"cleanup @{note}\" }\n  \
               }\n\
             }",
        )
        .unwrap();

        for (repo, icon, note) in [("blog", "📝", "重要 notes"), ("api", "🔌", "ingest ✓")]
        {
            // --- the sandbox definition: name and policy value -----------------
            let sandbox = cfg
                .sandboxes
                .iter()
                .find(|s| s.name == format!("{repo}-box"))
                .unwrap_or_else(|| panic!("no sandbox `{repo}-box`"));
            assert_eq!(
                sandbox.policy.opt_scalar("read_only"),
                Some(&*format!("/w/{repo}"))
            );

            // --- the queue declaration: its name IS the whole definition -------
            assert!(
                cfg.queues.iter().any(|q| q.name == format!("{repo}-lane")),
                "no queue `{repo}-lane`"
            );

            // --- the workflow definition: name and body ------------------------
            assert_eq!(
                cmds(workflow_steps(&cfg, &format!("{repo}-setup"))),
                vec![format!("setup {note}")]
            );

            // --- the agent definition: name, nested settings, typed skills -----
            let agent = cfg
                .agents
                .iter()
                .find(|a| a.name == format!("{repo}-bot"))
                .unwrap_or_else(|| panic!("no agent `{repo}-bot`"));
            assert_eq!(agent.settings.opt_scalar("model"), Some(note));
            assert_eq!(agent.skills, vec![format!("{repo}/review")]);

            // --- the service definition: every scalar slot ---------------------
            let svc = service(&cfg, repo);
            assert_eq!(svc.root, std::path::PathBuf::from(format!("/w/{repo}")));
            assert_eq!(svc.icon, icon);
            // `description` is walked by the same `Item::Service` arm, and — like
            // `icon` — is not exhaustively destructured, so a missing arm would lower the
            // literal `@{note}` (which `description_fault` happily accepts). Only this
            // assertion catches it.
            assert_eq!(svc.description, note);
            assert_eq!(svc.sandbox.as_deref(), Some(&*format!("{repo}-box")));
            // The `queue` *reference* on the service — a second substitution site from
            // the declaration above, and one the compiler cannot notice is missing (the
            // `Item::Service` arm is not exhaustively destructured). An un-substituted
            // `@{repo}-lane` would reach `validate` literal and fault `UnknownQueue`,
            // so the `load()` above is itself half the assertion.
            assert_eq!(
                svc.queue.as_ref().map(|q| q.name.as_str()),
                Some(&*format!("{repo}-lane"))
            );
            assert_eq!(svc.trigger.settings.opt_scalar("repo"), Some(repo));
            // A nested settings block substitutes too (the recursion in `subst_settings`).
            assert_eq!(
                svc.trigger
                    .settings
                    .block("filter")
                    .and_then(|b| b.opt_scalar("branch")),
                Some(note)
            );
            assert_eq!(svc.env[0].value, note);

            // --- init: a workflow reference and a command step's path ----------
            match &svc.init[..] {
                [Step::RunWorkflow { name }, Step::CreateDir { path, .. }] => {
                    assert_eq!(name, &format!("{repo}-setup"));
                    assert_eq!(path, &format!("/w/{repo}/logs"));
                }
                other => panic!("unexpected init body: {other:?}"),
            }

            // --- run: every wrapper, guard leaf, and operand -------------------
            match &svc.on_trigger[..] {
                [Step::If {
                    guard,
                    body,
                    else_body,
                }, Step::Repeat { body: repeat, .. }, Step::InParallel { body: parallel }, Step::InEnv {
                    bindings,
                    body: env_body,
                }, Step::InSandbox {
                    name: box_name,
                    body: box_body,
                }, Step::InWorktree {
                    rev,
                    body: tree_body,
                }, Step::AfkdLifecycle { target, .. }, Step::RunAgent { name, over }] => {
                    // The guard leaf is reached through `subst_guard`.
                    assert_eq!(
                        *guard,
                        Guard::Cmd(Box::new(Step::IsFile {
                            path: format!("/w/{repo}/README.md")
                        }))
                    );
                    assert_eq!(cmds(body), vec![format!("echo {note}")]);
                    match &else_body[..] {
                        [Step::Fail { reason, .. }] => assert_eq!(reason.as_deref(), Some(note)),
                        other => panic!("unexpected else body: {other:?}"),
                    }
                    assert_eq!(
                        repeat[..],
                        [Step::PathExists {
                            path: format!("/w/{repo}")
                        }]
                    );
                    match &parallel[..] {
                        [Step::IsDir { path }, Step::DeleteFile { path: tmp, .. }] => {
                            assert_eq!(path, &format!("/w/{repo}"));
                            assert_eq!(tmp, &format!("/w/{repo}/tmp"));
                        }
                        other => panic!("unexpected in_parallel body: {other:?}"),
                    }
                    assert_eq!(bindings[0].value, note);
                    match &env_body[..] {
                        [Step::DeleteDir { path, .. }] => {
                            assert_eq!(path, &format!("/w/{repo}/old"))
                        }
                        other => panic!("unexpected in_env body: {other:?}"),
                    }
                    assert_eq!(box_name, &format!("{repo}-box"));
                    assert_eq!(cmds(box_body), vec![format!("in box {note}")]);
                    assert_eq!(rev, &format!("{repo}-branch"));
                    assert_eq!(cmds(tree_body), vec![format!("in tree {note}")]);
                    assert_eq!(*target, LifecycleTarget::Named(format!("{repo}-sibling")));
                    // A `run_agent` **name** is a definition reference, so it
                    // substitutes like the `in_sandbox` name above — and must, since
                    // `validate` resolves it against the expanded `agent "@{repo}-bot"`
                    // definition; an unsubstituted name would fault as an unknown
                    // agent. Its prompt/settings/skills substitute alongside.
                    assert_eq!(name, &format!("{repo}-bot"));
                    assert_eq!(over.prompt, Prompt::Inline(note.to_string()));
                    assert_eq!(over.worker.opt_scalar("model"), Some(icon));
                    assert_eq!(over.skills.as_deref(), Some(&[format!("{repo}/lint")][..]));
                }
                other => panic!("unexpected run body: {other:?}"),
            }

            // --- cleanup -------------------------------------------------------
            assert_eq!(cmds(&svc.cleanup), vec![format!("cleanup {note}")]);
        }
    }

    // --- §8/§13 templated name, sibling suffix, afkd_trigger target ------------

    #[test]
    fn templated_name_and_sibling_suffix() {
        // `service "@{repo}_pr"` yields `blog_pr`; an `afkd_trigger "@{repo}"` in a
        // sibling body resolves to the primary service — validate resolves the target
        // against the expanded set, so a suffix that matched loads.
        let cfg = load(
            "map repos {\n  blog x\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n  \
               service \"@{repo}_pr\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n  \
               service \"@{repo}_hook\" {\n    \
                 trigger interval { every 1h }\n    \
                 init { afkd_trigger \"@{repo}\"; afkd_trigger \"@{repo}_pr\" }\n    \
                 run { run_cmd \"true\" }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(service_names(&cfg), vec!["blog", "blog_hook", "blog_pr"]);
        match &service(&cfg, "blog_hook").init[..] {
            [Step::AfkdLifecycle { target: a, .. }, Step::AfkdLifecycle { target: b, .. }] => {
                assert_eq!(*a, LifecycleTarget::Named("blog".into()));
                assert_eq!(*b, LifecycleTarget::Named("blog_pr".into()));
            }
            other => panic!("expected two afkd_trigger steps, got {other:?}"),
        }
    }

    // --- §6 loop var first, then const fallthrough ----------------------------

    #[test]
    fn loop_var_then_const_fallthrough() {
        // `@{repo}` binds the loop var (this pass); `@{OWNER}` falls through to the
        // const (the next pass), yielding `marisa/blog`.
        let cfg = load(
            "const OWNER marisa\n\
             map repos {\n  blog x\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" {\n    \
                 trigger kanban { repo \"@{OWNER}/@{repo}\" }\n    \
                 run { run_cmd \"true\" }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(
            service(&cfg, "blog").trigger.settings.opt_scalar("repo"),
            Some("marisa/blog")
        );
    }

    // --- §7 the entry's env/const atoms resolve once, after the loop pass ------

    #[test]
    fn map_value_env_ref_resolves_once() {
        // A map value carrying `@{env:…}` rides through the loop pass verbatim and is
        // resolved by the single env pass afterwards; a body `@{REPOS}/@{repo}` has
        // its loop var replaced first, then the const finishes it.
        let cfg = load_env(
            "const REPOS /srv\n\
             map repos {\n  blog \"@{env:HOOK_BLOG}\"\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" {\n    \
                 work_dir \"@{REPOS}/@{repo}\"\n    \
                 trigger webhook { id \"@{hook}\" }\n    \
                 run { run_cmd \"true\" }\n  \
               }\n\
             }",
            &[("HOOK_BLOG", "s3cr3t")],
        )
        .unwrap();
        assert_eq!(
            service(&cfg, "blog").root,
            std::path::PathBuf::from("/srv/blog")
        );
        assert_eq!(
            service(&cfg, "blog").trigger.settings.opt_scalar("id"),
            Some("s3cr3t")
        );
    }

    // --- decision 3/6 semantics (regression lock) -----------------------------

    #[test]
    fn at_at_escape_and_bare_at_survive_the_loop_pass() {
        // `@@{repo}` survives the loop pass and is unescaped to a literal `@{repo}` by
        // the const pass — the loop pass must NOT unescape it itself (double-process).
        let cfg = load(
            "map repos {\n  blog x\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" {\n    \
                 trigger interval { every 1h\nnote \"@@{repo}\" }\n    \
                 run { run_cmd \"true\" }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(
            service(&cfg, "blog").trigger.settings.opt_scalar("note"),
            Some("@{repo}")
        );

        // A bare `@repo` in a body is not spliced by the loop pass (it is not a
        // `@{…}` string reference), so it survives to fault as an undefined const.
        let o = collect(
            "map repos {\n  blog x\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" { trigger interval { every 1h\nnote @repo } run { run_cmd \"true\" } }\n\
             }",
        );
        assert!(
            o.errors.iter().any(
                |f| matches!(&f.error, ConfigError::UndefinedConst { name, .. } if name == "repo")
            ),
            "{:?}",
            o.errors
        );
    }

    // --- §7/§10 undefined map -------------------------------------------------

    #[test]
    fn undefined_map_faults_with_suggestion() {
        let o = collect(
            "map repos {\n  blog x\n}\n\
             foreach a b in reposs {\n  \
               service \"@{a}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             }",
        );
        match &find(&o, |e| matches!(e, ConfigError::UndefinedForeachMap { .. })).error {
            ConfigError::UndefinedForeachMap {
                name, suggestion, ..
            } => {
                assert_eq!(name, "reposs");
                assert_eq!(suggestion.as_deref(), Some("repos"));
            }
            other => panic!("expected UndefinedForeachMap, got {other:?}"),
        }
    }

    // --- §7 declare-before-use ------------------------------------------------

    #[test]
    fn map_used_before_declaration_faults() {
        // The `foreach` above its `map` (same file) faults; the map first loads.
        assert!(matches!(
            load(
                "foreach repo hook in repos {\n  \
                   service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                 }\n\
                 map repos {\n  blog x\n}",
            ),
            Err(ConfigError::MapUsedBeforeDeclared { name, .. }) if name == "repos"
        ));

        // And with the map first, the same config loads.
        assert!(load(
            "map repos {\n  blog x\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             }",
        )
        .is_ok());

        // Across an include: a map in a sibling included AFTER the foreach faults on
        // merged order, exactly as an inline forward reference does.
        let loader = MemoryLoader::new()
            .with(
                "main.conf",
                "foreach repo hook in repos {\n  \
                   service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                 }\n\
                 include \"maps.conf\"\n",
            )
            .with("maps.conf", "map repos {\n  blog x\n}\n");
        let err = ConfigLoader::builder()
            .loader(loader)
            .root("main.conf")
            .load()
            .unwrap_err();
        assert!(
            matches!(err, ConfigError::MapUsedBeforeDeclared { .. }),
            "{err:?}"
        );
    }

    // --- §3/§10 arity ---------------------------------------------------------

    #[test]
    fn arity_mismatch_faults_at_the_entry_line() {
        // A two-variable foreach over a map whose entry carries one value atom too
        // many faults at the entry's line, naming expected/found.
        let o = collect(
            "map repos {\n  blog x\n  api y z\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             }",
        );
        match &find(&o, |e| {
            matches!(e, ConfigError::ForeachArityMismatch { .. })
        })
        .error
        {
            ConfigError::ForeachArityMismatch {
                key,
                expected,
                found,
                line,
                ..
            } => {
                assert_eq!(key, "api");
                assert_eq!(*expected, 2);
                assert_eq!(*found, 3);
                assert_eq!(*line, 3);
            }
            other => panic!("expected ForeachArityMismatch, got {other:?}"),
        }
    }

    // --- §6/§10 loop var shadows a const --------------------------------------

    #[test]
    fn loop_var_shadowing_a_const_faults() {
        assert!(matches!(
            load(
                "const repo x\n\
                 map m {\n  blog y\n}\n\
                 foreach repo h in m {\n  \
                   service \"@{repo}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                 }",
            ),
            Err(ConfigError::LoopVarShadowsConst { var, .. }) if var == "repo"
        ));
    }

    // --- §10 duplicate expanded names (proxy, not guarantee) ------------------

    #[test]
    fn duplicate_expanded_names_fault() {
        // A body name not derived from the key produces the same name per entry, so
        // the existing DuplicateDefinition guard catches the collision.
        assert!(matches!(
            load(
                "map repos {\n  blog x\n  api y\n}\n\
                 foreach repo hook in repos {\n  \
                   service \"fixed\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
                 }",
            ),
            Err(ConfigError::DuplicateDefinition { .. })
        ));
    }

    // --- §12 composition with instances ---------------------------------------

    #[test]
    fn instances_compose_with_foreach() {
        // `foreach` expands first, then `instances` — a two-entry map with `instances
        // 2` yields four services: each entry's two copies take the `.0`/`.1` suffixes
        // (lang-v2 §12.5).
        let cfg = load(
            "map repos {\n  blog x\n  api y\n}\n\
             foreach repo hook in repos {\n  \
               service \"@{repo}\" {\n    \
                 instances 2\n    \
                 trigger interval { every 1h }\n    \
                 run { run_cmd \"true\" }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(
            service_names(&cfg),
            vec!["api.0", "api.1", "blog.0", "blog.1"]
        );
    }

    // --- §11 collecting parity: a loop fault and a semantic fault co-reported --

    #[test]
    fn collecting_co_reports_a_loop_and_a_semantic_fault() {
        // An undefined-map foreach AND an unrelated trigger-less service surface
        // together, each located at the (single) file.
        let o = collect(
            "map repos {\n  blog x\n}\n\
             foreach a b in nope {\n  \
               service \"@{a}\" { trigger interval { every 1h } run { run_cmd \"true\" } }\n\
             }\n\
             service loose { run { run_cmd \"true\" } }",
        );
        let undef = find(&o, |e| matches!(e, ConfigError::UndefinedForeachMap { .. }));
        assert_eq!(undef.file, std::path::Path::new("afkd.conf"));
        let no_trigger = find(&o, |e| {
            matches!(e, ConfigError::ServiceWithoutTrigger { .. })
        });
        assert_eq!(no_trigger.file, std::path::Path::new("afkd.conf"));
    }

    // --- §12 foreach → instances → const-pass order (no residue) --------------

    #[test]
    fn a_foreach_free_config_is_untouched() {
        // A config with a map but no foreach loads with the map dropped and its lone
        // service intact — the pass is a no-op when nothing iterates.
        let cfg = load(
            "map repos {\n  blog x\n}\n\
             service s { trigger interval { every 1h } run { run_cmd \"true\" } }",
        )
        .unwrap();
        assert_eq!(service_names(&cfg), vec!["s"]);
    }

    // === ADR-0061 §4 (step position) — a `foreach` in a workflow/service body ====

    #[test]
    fn step_foreach_expands_to_n_inline_steps_in_map_order() {
        // §4: a workflow-body `foreach` expands to N inline steps, in map order — the
        // same clone-and-substitute the top-level form uses, emitting steps not defs.
        let cfg = load(
            "map repos {\n  blog x\n  api y\n}\n\
             workflow deploy_all {\n  \
               foreach repo hook in repos {\n    run_cmd \"deploy @{repo}\"\n  }\n\
             }",
        )
        .unwrap();
        assert_eq!(
            cmds(workflow_steps(&cfg, "deploy_all")),
            vec!["deploy blog", "deploy api"]
        );
    }

    #[test]
    fn step_foreach_interpolates_loop_var_then_const_fallthrough() {
        // A body reference to a loop var resolves this pass; a const `@{OWNER}` falls
        // through to the next pass — exactly the top-level form's boundary, in a step.
        let cfg = load(
            "const OWNER marisa\n\
             map repos {\n  blog x\n}\n\
             workflow w {\n  \
               foreach repo hook in repos {\n    run_cmd \"@{OWNER}/@{repo}\"\n  }\n\
             }",
        )
        .unwrap();
        assert_eq!(cmds(workflow_steps(&cfg, "w")), vec!["marisa/blog"]);
    }

    #[test]
    fn step_foreach_splice_preserves_surrounding_order() {
        // The expansion is spliced **in place**: the steps before and after the
        // `foreach` keep their positions around the N entries.
        let cfg = load(
            "map m {\n  one a\n  two b\n}\n\
             workflow w {\n  \
               run_cmd \"before\"\n  \
               foreach k v in m {\n    run_cmd \"@{k}\"\n  }\n  \
               run_cmd \"after\"\n\
             }",
        )
        .unwrap();
        assert_eq!(
            cmds(workflow_steps(&cfg, "w")),
            vec!["before", "one", "two", "after"]
        );
    }

    #[test]
    fn step_foreach_nested_in_a_wrapper_expands() {
        // A `foreach` inside a `times`/`if` expands; the wrapper is kept, its body now
        // holding the spliced steps.
        let cfg = load(
            "map m {\n  one a\n}\n\
             workflow w {\n  \
               times 2 {\n    foreach k v in m {\n      run_cmd \"@{k}\"\n    }\n  }\n  \
               if is_file \"p\" {\n    foreach k v in m {\n      run_cmd \"in-if @{k}\"\n    }\n  }\n\
             }",
        )
        .unwrap();
        let steps = workflow_steps(&cfg, "w");
        match steps {
            [Step::Repeat { times: 2, body }, Step::If { body: if_body, .. }] => {
                assert_eq!(cmds(body), vec!["one"]);
                assert_eq!(cmds(if_body), vec!["in-if one"]);
            }
            other => panic!("expected [times, if], got {other:?}"),
        }
    }

    #[test]
    fn step_foreach_expands_in_a_service_lifecycle_body() {
        // §4 is the same mechanism in a service body: an `init` step `foreach` expands
        // just like a workflow one (the phase-2 walk covers every lifecycle list).
        let cfg = load(
            "map m {\n  one a\n  two b\n}\n\
             service s {\n  \
               trigger interval { every 1h }\n  \
               init { foreach k v in m { run_cmd \"start @{k}\" } }\n  \
               run { run_cmd \"true\" }\n\
             }",
        )
        .unwrap();
        assert_eq!(
            cmds(&service(&cfg, "s").init),
            vec!["start one", "start two"]
        );
    }

    #[test]
    fn step_foreach_inside_a_top_level_foreach_composes() {
        // The composition edge: a step `foreach` living in a workflow that a **top-level**
        // `foreach` stamps. Phase 1's `subst_step` arm substitutes the outer var into the
        // inner map name and body (shadowing the inner loop vars), then phase 2 expands
        // the produced workflow's step `foreach`.
        let cfg = load(
            "map outer {\n  blog x\n}\n\
             map inner {\n  one a\n}\n\
             foreach repo hook in outer {\n  \
               workflow \"@{repo}_wf\" {\n    \
                 run_cmd \"outer @{repo}\"\n    \
                 foreach k v in inner {\n      run_cmd \"inner @{k} @{repo}\"\n    }\n  \
               }\n\
             }",
        )
        .unwrap();
        assert_eq!(
            cmds(workflow_steps(&cfg, "blog_wf")),
            vec!["outer blog", "inner one blog"]
        );
    }

    // --- §9 the `break` rule --------------------------------------------------

    #[test]
    fn break_binding_to_a_step_foreach_faults() {
        // §9: a `break` whose nearest enclosing loop is the `foreach` has no loop to
        // bind to — a hard error against the `break`'s line.
        assert!(matches!(
            load(
                "map m {\n  one a\n}\n\
                 workflow w {\n  \
                   foreach k v in m {\n    break\n  }\n\
                 }",
            ),
            // `break` sits on line 6 (map=1..3, workflow=4, foreach=5, break=6).
            Err(ConfigError::BreakBindsForeach { line }) if line == 6
        ));
    }

    #[test]
    fn break_inside_a_nested_times_binds_to_the_times_not_the_foreach() {
        // §9 negative: a `break` inside a `times` that is itself nested in the
        // `foreach` binds to that `times` and loads clean.
        let cfg = load(
            "map m {\n  one a\n}\n\
             workflow w {\n  \
               foreach k v in m {\n    times 2 {\n      break\n    }\n  }\n\
             }",
        )
        .unwrap();
        match workflow_steps(&cfg, "w") {
            [Step::Repeat { times: 2, body }] => {
                assert!(matches!(body[..], [Step::Break { .. }]));
            }
            other => panic!("expected a single times, got {other:?}"),
        }
    }

    // --- §14 no nested `foreach` ----------------------------------------------

    #[test]
    fn a_foreach_nested_in_a_step_foreach_faults() {
        assert!(matches!(
            load(
                "map m {\n  one a\n}\n\
                 map n {\n  two b\n}\n\
                 workflow w {\n  \
                   foreach k v in m {\n    foreach j w in n {\n      run_cmd \"@{j}\"\n    }\n  }\n\
                 }",
            ),
            Err(ConfigError::ForeachNested { .. })
        ));

        // Nested at any depth (through a `times`) faults too.
        assert!(matches!(
            load(
                "map m {\n  one a\n}\n\
                 map n {\n  two b\n}\n\
                 workflow w {\n  \
                   foreach k v in m {\n    times 2 {\n      foreach j w in n {\n        run_cmd \"true\"\n      }\n    }\n  }\n\
                 }",
            ),
            Err(ConfigError::ForeachNested { .. })
        ));
    }

    // --- reused map faults, now in step position ------------------------------

    #[test]
    fn step_foreach_reuses_the_undefined_map_fault_with_suggestion() {
        let o = collect(
            "map repos {\n  blog x\n}\n\
             workflow w {\n  foreach k v in reposs { run_cmd \"@{k}\" }\n }",
        );
        match &find(&o, |e| matches!(e, ConfigError::UndefinedForeachMap { .. })).error {
            ConfigError::UndefinedForeachMap {
                name, suggestion, ..
            } => {
                assert_eq!(name, "reposs");
                assert_eq!(suggestion.as_deref(), Some("repos"));
            }
            other => panic!("expected UndefinedForeachMap, got {other:?}"),
        }
    }

    #[test]
    fn step_foreach_reuses_the_arity_mismatch_fault() {
        // A two-variable `foreach` over a map whose second entry carries one atom too
        // many faults at that entry's line; the sibling entry still expands (the fault
        // skips one entry, best-effort, exactly as the top-level form).
        let o = collect(
            "map m {\n  one a\n  two b c\n}\n\
             workflow w {\n  foreach k v in m { run_cmd \"@{k}\" }\n }",
        );
        match &find(&o, |e| {
            matches!(e, ConfigError::ForeachArityMismatch { .. })
        })
        .error
        {
            ConfigError::ForeachArityMismatch {
                key,
                expected,
                found,
                line,
                ..
            } => {
                assert_eq!(key, "two");
                assert_eq!(*expected, 2);
                assert_eq!(*found, 3);
                assert_eq!(*line, 3);
            }
            other => panic!("expected ForeachArityMismatch, got {other:?}"),
        }
    }

    #[test]
    fn step_foreach_reuses_the_loop_var_shadows_const_fault() {
        assert!(matches!(
            load(
                "const repo x\n\
                 map m {\n  blog y\n}\n\
                 workflow w {\n  foreach repo h in m { run_cmd \"@{repo}\" }\n }",
            ),
            Err(ConfigError::LoopVarShadowsConst { var, .. }) if var == "repo"
        ));
    }

    // --- §11 collecting parity: a step-foreach fault beside a semantic one -----

    #[test]
    fn collecting_co_reports_a_step_foreach_and_a_semantic_fault() {
        // An undefined-map step `foreach` AND an unrelated trigger-less service surface
        // together — the loop pass drops the faulted `foreach` yet the semantic pass
        // still runs and co-reports, both located at the (single) file.
        let o = collect(
            "map repos {\n  blog x\n}\n\
             workflow w {\n  foreach k v in nope { run_cmd \"@{k}\" }\n }\n\
             service loose { run { run_cmd \"true\" } }",
        );
        let undef = find(&o, |e| matches!(e, ConfigError::UndefinedForeachMap { .. }));
        assert_eq!(undef.file, std::path::Path::new("afkd.conf"));
        let no_trigger = find(&o, |e| {
            matches!(e, ConfigError::ServiceWithoutTrigger { .. })
        });
        assert_eq!(no_trigger.file, std::path::Path::new("afkd.conf"));
    }
}
