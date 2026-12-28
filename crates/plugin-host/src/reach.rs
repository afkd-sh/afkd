//! What a service reaches in a loaded config: the procs it calls or holds, the agents it
//! names and the sandboxes it runs in, found by one syntactic walk over its code. The daemon's
//! reload compares a service's reach to judge whether an edit drifts it, and the install verbs
//! read it to find a service that holds a plugin's worker kind through a nested proc. Pure over
//! the lowered [`Config`]. It sits in the plugin host, the lowest crate both callers reach, and
//! not in the language, which names no vendor: it knows the `claude.session` and
//! `codex.session` calls.

use afkd_lang::ast::DefKind;
use afkd_lang::consts::{BoundProc, ProcRef};
use afkd_lang::ir;
use afkd_lang::{qualified, Config, Service, Value};

/// A loaded config as a service of the configuration `configuration` reads it: a name its code
/// writes resolves to that configuration's definition, [`qualified`]. `None` for a config of no
/// configuration, a daemon's own files or a script, whose names are as written.
#[derive(Debug, Clone, Copy)]
pub struct Within<'a> {
    /// The config the names resolve in.
    pub config: &'a Config,
    /// The configuration the names are declared under, or `None`.
    pub configuration: Option<&'a str>,
}

impl<'a> Within<'a> {
    /// `config` as `service` reads it, within the configuration its name is declared under,
    /// which the service carries: a package path in the name holds `/` too, so it is no
    /// reading of the name.
    #[must_use]
    pub fn service(config: &'a Config, service: &'a Service) -> Self {
        Self {
            config,
            configuration: service.configuration.as_deref(),
        }
    }

    /// The name of the definition the code's `name` resolves to.
    #[must_use]
    pub fn named(self, name: &str) -> String {
        qualified(self.configuration, name)
    }
}

/// The distinct shared-resource names a service reaches, each as the config names the
/// definition: under the service's configuration, when it has one.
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
fn reach_workflow(
    name: &str,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    let name = config.named(name);
    if seen_workflows.contains(&name) {
        return;
    }
    push_unique(&mut refs.workflows, &name);
    let workflow = config.config.workflows.iter().find(|w| w.name == name);
    seen_workflows.push(name);
    if let Some(wf) = workflow {
        collect_reachable_refs(&wf.code, config, refs, seen_workflows);
    }
}

/// Walks a code body for the shared resources it names: agents and sandboxes by identity, and
/// each proc it calls or holds, in turn, each resolved within `config`'s configuration.
/// Syntactic: a reference in a branch that never runs still counts. Deliberately exhaustive, no
/// `_ =>` and no `..`: staleness must have no false negatives, so a new IR form does not build
/// until it is classified.
#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
pub fn collect_reachable_refs(
    code: &ir::Code,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    let ir::Code {
        file: _,
        name: _,
        line: _,
        params,
        slot_params: _,
        passed_run: _,
        body,
    } = code;
    for ir::Param {
        name: _,
        mutable: _,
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
fn block_refs(
    block: &ir::Block,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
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
fn stmt_refs(
    stmt: &ir::StmtKind,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    match stmt {
        ir::StmtKind::Let { name: _, value }
        | ir::StmtKind::LetMany { names: _, value }
        | ir::StmtKind::Discard(value)
        | ir::StmtKind::Expr(value) => expr_refs(value, config, refs, seen_workflows),
        ir::StmtKind::Assign {
            target,
            value,
            secret: _,
        } => {
            expr_refs(target, config, refs, seen_workflows);
            expr_refs(value, config, refs, seen_workflows);
        }
        ir::StmtKind::AssignMany {
            targets,
            value,
            secret: _,
        } => {
            for target in targets.iter().flatten() {
                expr_refs(target, config, refs, seen_workflows);
            }
            expr_refs(value, config, refs, seen_workflows);
        }
        ir::StmtKind::If(stmt) => if_refs(stmt, config, refs, seen_workflows),
        ir::StmtKind::Match { value, arms } => {
            expr_refs(value, config, refs, seen_workflows);
            for ir::MatchArm {
                pattern: _,
                guard,
                body,
            } in arms
            {
                if let Some(guard) = guard {
                    expr_refs(guard, config, refs, seen_workflows);
                }
                block_refs(body, config, refs, seen_workflows);
            }
        }
        ir::StmtKind::For(stmt) => for_refs(stmt, config, refs, seen_workflows),
        ir::StmtKind::Parallel { max, body } => {
            parallel_refs(max.as_ref(), body, config, refs, seen_workflows);
        }
        ir::StmtKind::With { scope, body } => {
            expr_refs(scope, config, refs, seen_workflows);
            block_refs(body, config, refs, seen_workflows);
        }
        ir::StmtKind::Jailed { jail, body } => {
            def_ref(jail, config, refs, seen_workflows);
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
        ir::StmtKind::Shell(line) => shell_refs(line, config, refs, seen_workflows),
        ir::StmtKind::Break | ir::StmtKind::Continue => {}
    }
}

fn if_refs(
    stmt: &ir::If,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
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
fn for_refs(
    stmt: &ir::For,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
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
fn expr_refs(
    expr: &ir::Expr,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    match expr {
        ir::Expr::Value(value) => value_refs(value, config, refs, seen_workflows),
        ir::Expr::Def(def) => def_ref(def, config, refs, seen_workflows),
        // A local's agent, made as its code runs, is reached as a declared one is.
        ir::Expr::Agent(made) => {
            let ir::MadeAgent { base, args, tools } = &**made;
            tool_item_refs(tools.as_ref(), config, refs, seen_workflows);
            let agent = config.named(&base.origin.identity);
            push_unique(&mut refs.agents, &agent);
            push_unique(&mut refs.used_agents, &agent);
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
        // A proc written inline is a proc of the program as any, and its body reaches what a
        // call of it does; the locals it copies are walked where they are bound.
        ir::Expr::Inline { proc, copies: _ } => {
            reach_workflow(proc, config, refs, seen_workflows);
        }
        ir::Expr::EnvGet(inner)
        | ir::Expr::Secret(inner)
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
        ir::Expr::Str(parts) => part_refs(parts, config, refs, seen_workflows),
        ir::Expr::Shell(line) => shell_refs(line, config, refs, seen_workflows),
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
            let rest = match opened_agent(callee, args) {
                Some(identity) => {
                    push_unique(&mut refs.agents, &config.named(identity));
                    agent_tool_refs(identity, config, refs, seen_workflows);
                    &args[1..]
                }
                None => args,
            };
            for ir::Arg {
                name: _,
                mutable: _,
                value,
            } in rest
            {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
        ir::Expr::Send {
            agent,
            prompt,
            settings,
            tools,
            reply: _,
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
            for ir::MatchArm {
                pattern: _,
                guard,
                body,
            } in arms
            {
                if let Some(guard) = guard {
                    expr_refs(guard, config, refs, seen_workflows);
                }
                block_refs(body, config, refs, seen_workflows);
            }
        }
        ir::Expr::With { scope, body } => {
            expr_refs(scope, config, refs, seen_workflows);
            block_refs(body, config, refs, seen_workflows);
        }
        ir::Expr::Jailed { jail, body } => {
            def_ref(jail, config, refs, seen_workflows);
            block_refs(body, config, refs, seen_workflows);
        }
        ir::Expr::Parallel { max, body } => {
            parallel_refs(max.as_deref(), body, config, refs, seen_workflows);
        }
    }
}

/// Walks a `parallel`'s `max`, then its branches or its loop, a statement or a value.
fn parallel_refs(
    max: Option<&ir::Expr>,
    body: &ir::ParallelBody,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    if let Some(max) = max {
        expr_refs(max, config, refs, seen_workflows);
    }
    match body {
        ir::ParallelBody::Block(block) => block_refs(block, config, refs, seen_workflows),
        ir::ParallelBody::For(stmt) => for_refs(stmt, config, refs, seen_workflows),
    }
}

#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn callee_refs(
    callee: &ir::Callee,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    match callee {
        ir::Callee::Proc(identity) => reach_workflow(identity, config, refs, seen_workflows),
        ir::Callee::Value(value) => expr_refs(value, config, refs, seen_workflows),
        // A std function or a plugin action names no config definition.
        ir::Callee::Std { ns: _, name: _ }
        | ir::Callee::Plugin {
            install: _,
            action: _,
        } => {}
    }
}

/// Walks a `$` line's command's parts.
fn shell_refs(
    line: &ir::ShellLine,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    for part in &line.parts {
        match part {
            ir::ShellPart::Text(_) => {}
            ir::ShellPart::Interp { value, .. } => {
                expr_refs(value, config, refs, seen_workflows);
            }
        }
    }
}

fn part_refs(
    parts: &[ir::Part],
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    for part in parts {
        match part {
            ir::Part::Text(_) => {}
            ir::Part::Interp(value) => expr_refs(value, config, refs, seen_workflows),
        }
    }
}

/// Walks a value known at load for the procs it holds, in a list, map, struct, enum member,
/// instance, bound proc or composed one.
#[expect(
    clippy::unneeded_field_pattern,
    reason = "the destructure is exhaustive, so a new field does not build until it is handled"
)]
fn value_refs(
    value: &Value,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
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
        Value::Bound(bound) => {
            let BoundProc { proc, values } = &**bound;
            if let ProcRef::Named(identity) = proc {
                reach_workflow(identity, config, refs, seen_workflows);
            }
            for item in values.values() {
                value_refs(item, config, refs, seen_workflows);
            }
        }
        Value::Composed(composed) => {
            value_refs(&composed.first, config, refs, seen_workflows);
            value_refs(&composed.then, config, refs, seen_workflows);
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
        | Value::Time { .. }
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
fn def_ref(
    def: &ir::DefRef,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    let ir::DefRef { kind, identity } = def;
    match kind {
        DefKind::Agent => {
            let agent = config.named(identity);
            push_unique(&mut refs.agents, &agent);
            push_unique(&mut refs.used_agents, &agent);
            agent_tool_refs(identity, config, refs, seen_workflows);
        }
        // The built-in jail (§8.3) is no definition: nothing of it is reachable.
        DefKind::Sandbox if identity == afkd_lang::UNCONFINED => {}
        DefKind::Sandbox => push_unique(&mut refs.sandboxes, &config.named(identity)),
        DefKind::Queue | DefKind::Service => {}
    }
}

/// Walks the procs agent `identity` calls as tools (§9.8), each with the values an `fn.partial`
/// set.
fn agent_tool_refs(
    identity: &str,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    let name = config.named(identity);
    let tools = config
        .config
        .agents
        .iter()
        .filter(|agent| agent.name == name);
    for tool in tools.flat_map(|agent| &agent.tools) {
        value_refs(&tool.proc, config, refs, seen_workflows);
    }
}

/// Walks the procs of `tools`, a `~tools` given in code (§9.8): each item of a list written in
/// place, or the expression of a list given as a value.
fn tool_item_refs(
    tools: Option<&ir::ToolList>,
    config: Within<'_>,
    refs: &mut ReachableRefs,
    seen_workflows: &mut Vec<String>,
) {
    // A tool's definition names nothing: only its proc reaches code.
    for item in tools.into_iter().flat_map(|tools| tools.items.exprs()) {
        expr_refs(item, config, refs, seen_workflows);
    }
}

/// Pushes `name` onto `out` unless present.
pub fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|n| n == name) {
        out.push(name.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;
    use crate::plugins::Plugins;

    /// A proc that sends to an agent inside a sandbox, called from a service's run.
    const HELPER: &str = r#"import "afkd"; import "svc:interval"; import "ai:claude"

strict :: jail { network [] }
reviewer :: agent(claude) { model "opus" }

helper :: proc() {
  jailed strict {
    _ = ask reviewer("レビュー — once more")
  }
}

builder :: service(interval) {
  every 1m
  on_run proc(run: afkd.Run) {
    helper()
  }
}
"#;

    /// What `config`'s first service reaches, read within `configuration`.
    fn reached(config: &Config, configuration: Option<&str>) -> ReachableRefs {
        let within = Within {
            config,
            configuration,
        };
        let mut refs = ReachableRefs::default();
        let mut seen = Vec::new();
        for body in config.services[0].bodies() {
            collect_reachable_refs(body, within, &mut refs, &mut seen);
        }
        refs
    }

    /// A service of a configuration reaches its configuration's definitions: the proc it
    /// calls, and through it the agent and the sandbox the proc names, each under the
    /// configuration's name. With no configuration the names are as written.
    #[test]
    fn a_walk_within_a_configuration_names_what_it_reaches_under_it() {
        let files = BTreeMap::from([("daemon.afk".to_owned(), HELPER.to_owned())]);
        let agents = crate::testutil::agents();
        let config = crate::configload::collecting_memory(&files, &Plugins::default(), agents)
            .config
            .expect("the config loads");

        let plain = reached(&config, None);
        assert_eq!(plain.workflows, ["helper"]);
        assert_eq!(plain.agents, ["reviewer"]);
        assert_eq!(plain.used_agents, ["reviewer"]);
        assert_eq!(plain.sandboxes, ["strict"]);

        let develop = config.under("develop", Path::new("/w"));
        let within = reached(&develop, Some("develop"));
        assert_eq!(within.workflows, ["develop/helper"]);
        assert_eq!(within.agents, ["develop/reviewer"]);
        assert_eq!(within.used_agents, ["develop/reviewer"]);
        assert_eq!(within.sandboxes, ["develop/strict"]);
        assert_eq!(
            Within::service(&develop, &develop.services[0]).configuration,
            Some("develop")
        );

        // Read as no configuration's, the renamed config holds no `helper`, so the walk
        // stops at the call: it is the proc found under `develop` that reaches the rest.
        let outside = reached(&develop, None);
        assert_eq!(outside.workflows, ["helper"]);
        assert!(outside.agents.is_empty(), "{:?}", outside.agents);
        assert!(outside.sandboxes.is_empty(), "{:?}", outside.sandboxes);
    }

    /// A service of a package named by a path, `harbor/webapp`, reads no configuration out of
    /// its name: bare, it reaches `harbor/webapp.helper`, and under `develop`, whose
    /// configuration it carries, `develop/harbor/webapp.helper`.
    #[test]
    fn a_service_of_a_nested_package_reads_the_configuration_it_carries() {
        let files = BTreeMap::from([
            (
                "daemon.afk".to_owned(),
                "import \"harbor/webapp\"\n".to_owned(),
            ),
            ("harbor/webapp/app.afk".to_owned(), HELPER.to_owned()),
        ]);
        let agents = crate::testutil::agents();
        let config = crate::configload::collecting_memory(&files, &Plugins::default(), agents)
            .config
            .expect("the config loads");
        assert_eq!(config.services[0].name, "harbor/webapp.builder");

        let bare = Within::service(&config, &config.services[0]);
        assert_eq!(bare.configuration, None);
        let mut refs = ReachableRefs::default();
        let mut seen = Vec::new();
        for body in config.services[0].bodies() {
            collect_reachable_refs(body, bare, &mut refs, &mut seen);
        }
        assert_eq!(refs.workflows, ["harbor/webapp.helper"]);
        assert_eq!(refs.agents, ["harbor/webapp.reviewer"]);
        assert_eq!(refs.sandboxes, ["harbor/webapp.strict"]);

        let develop = config.under("develop", Path::new("/w"));
        assert_eq!(develop.services[0].name, "develop/harbor/webapp.builder");
        let within = Within::service(&develop, &develop.services[0]);
        assert_eq!(within.configuration, Some("develop"));
        let mut refs = ReachableRefs::default();
        let mut seen = Vec::new();
        for body in develop.services[0].bodies() {
            collect_reachable_refs(body, within, &mut refs, &mut seen);
        }
        assert_eq!(refs.workflows, ["develop/harbor/webapp.helper"]);
        assert_eq!(refs.agents, ["develop/harbor/webapp.reviewer"]);
        assert_eq!(refs.sandboxes, ["develop/harbor/webapp.strict"]);
    }

    /// A service whose slot writes a proc inline reaches what that proc's body names, as it
    /// reaches what a proc it calls does.
    #[test]
    fn a_service_holding_an_inline_proc_reaches_the_agent_its_body_names() {
        let source = r#"import "afkd"; import "svc:interval"; import "ai:claude"; import "std:list"

reviewer :: agent(claude) { model "opus" }

builder :: service(interval) {
  every 1m
  on_run proc(run: afkd.Run) {
    topics := ["レビュー", "once more"]
    asked := list.map(topics, proc(t: str) -> bool {
      _ = ask reviewer("go over #{t}")
      true
    })
    _ = asked
  }
}
"#;
        let files = BTreeMap::from([("daemon.afk".to_owned(), source.to_owned())]);
        let agents = crate::testutil::agents();
        let config = crate::configload::collecting_memory(&files, &Plugins::default(), agents)
            .config
            .expect("the config loads");
        let refs = reached(&config, None);
        assert_eq!(refs.agents, ["reviewer"]);
        assert_eq!(refs.used_agents, ["reviewer"]);
        assert_eq!(refs.workflows, ["builder::on_run::proc@9"]);
    }
}
