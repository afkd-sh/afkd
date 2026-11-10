//! What a service reaches in a loaded config: the procs it calls or holds, the agents it
//! names and the sandboxes it runs in, found by one syntactic walk over its code. The daemon's
//! reload compares a service's reach to judge whether an edit drifts it, and the install verbs
//! read it to find a service that holds a plugin's worker kind through a nested proc. Pure over
//! the lowered [`Config`]. It sits in the plugin host, the lowest crate both callers reach, and
//! not in the language, which names no vendor: it knows the `claude.session` and
//! `codex.session` calls.

use afkd_lang::ast::DefKind;
use afkd_lang::consts::{BoundProc, Instance, ProcRef};
use afkd_lang::ir;
use afkd_lang::{Config, Value};

/// The distinct shared-resource names a service reaches.
#[derive(Debug, Default)]
pub struct ReachableRefs {
    /// Each proc reached, called or held.
    pub workflows: Vec<String>,
    /// Each agent named, a compiled-in kind's `session` agent too.
    pub agents: Vec<String>,
    /// Each agent named other than as a compiled-in kind's `session` agent: the uses
    /// its `session` setting governs, since a send to a session continues that session
    /// (§7.5).
    pub used_agents: Vec<String>,
    /// Each sandbox named.
    pub sandboxes: Vec<String>,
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
pub fn collect_reachable_refs<'a>(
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
pub fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_owned());
    }
}
