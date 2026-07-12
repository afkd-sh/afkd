//! `foreach` expansion: the post-merge, pre-const loop pass (ADR-0061 §7).
//!
//! A top-level `foreach k v… in NAME { <definitions> }` directive stamps its body
//! definitions out once per entry of the named `map`, binding each loop variable to
//! one atom of the entry (the first variable to the key, the rest to the value
//! atoms, positionally). This pass performs that expansion by **pure textual
//! substitution** at resolve time, mirroring [`crate::consts`]: after it runs the
//! tree holds ordinary `Service`/`Workflow`/… definitions and every downstream
//! consumer is ignorant that `foreach` was ever written (ADR-0061 §1).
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
use crate::grammar::{Item, RawForEach, RawMap};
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
        // Read-only lookups over the (untouched) merged tree. First occurrence wins
        // for a duplicated map name, matching `consts::collect_defs`; a duplicate map
        // is `validate`'s job, not ours.
        let mut maps: HashMap<&str, &Located<RawMap>> = HashMap::new();
        for located in &raw.maps {
            maps.entry(located.item.name.as_str()).or_insert(located);
        }
        let const_names: HashSet<&str> = raw.consts.iter().map(|c| c.item.name.as_str()).collect();
        let map_names: Vec<&str> = raw.maps.iter().map(|m| m.item.name.as_str()).collect();

        for located in &foreaches {
            expand_one(
                &located.item,
                &located.file,
                &maps,
                &const_names,
                &map_names,
                &mut stamped,
                &mut errors,
            );
        }
    }

    for (item, file) in stamped {
        crate::resolve::stamp_definition(raw, item, &file);
    }
    errors
}

/// Expand one `foreach`: validate its header, then clone + substitute + queue its
/// body definitions once per matching map entry (ADR-0061 §7). Header faults skip the
/// whole directive; an entry-level arity fault skips that entry alone.
#[allow(clippy::too_many_arguments)]
fn expand_one(
    fe: &RawForEach,
    file: &Path,
    maps: &HashMap<&str, &Located<RawMap>>,
    const_names: &HashSet<&str>,
    map_names: &[&str],
    stamped: &mut Vec<(Item, PathBuf)>,
    errors: &mut Vec<Finding>,
) {
    // Shadow (§6): a loop variable may not take the name of a defined const — the
    // two namespaces must not silently overlap.
    for var in &fe.vars {
        if const_names.contains(var.as_str()) {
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
    let Some(located_map) = maps.get(fe.map.as_str()) else {
        errors.push(Finding {
            file: file.to_path_buf(),
            error: ConfigError::UndefinedForeachMap {
                name: fe.map.clone(),
                line: fe.line,
                suggestion: suggest::nearest(&fe.map, map_names),
            },
        });
        return;
    };
    let map = &located_map.item;

    // Declare-before-use (§7): a map spliced after the `foreach` in merged order is a
    // forward reference — the deliberate divergence from order-independent `const`.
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

/// The per-iteration loop-variable binding: name → the entry atom it stands for.
type Binding<'a> = HashMap<&'a str, &'a str>;

/// Substitute the loop variables through one cloned body definition, rewriting its
/// **name** (its identity, §8) and every stringly-typed leaf. The body reader admits
/// only the four definition kinds, so the other [`Item`] arms are unreachable.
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
        // The body reader (`parse_foreach_body`) admits only the four definition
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
        Item::SparklineStyle(_) => "sparkline_style",
        Item::RunsDir(_) => "runs_dir",
        Item::Const(_) => "const",
        Item::Map(_) => "map",
        Item::ForEach(_) => "foreach",
        Item::Bind(_) => "bind",
        Item::Top(_) => "top",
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
/// `RunAgent`'s `name` is left untouched (parity with the const walk's boundary): a
/// templated agent reference is out of ADR-0061 §8's stated operand set, and would
/// survive to a `validate` `UnknownAgent`.
fn subst_step(step: &mut Step, binding: &Binding) {
    match step {
        Step::RunAgent { name: _, over } => {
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
        Step::Break { .. } | Step::AfkdQuit { .. } | Step::Sleep { .. } => {}
        Step::AfkdLifecycle { target, .. } => {
            // A `Named` operand is a definition-name reference (an `afkd_trigger
            // "@{repo}"` sibling, §13); `self` is a reserved literal.
            if let LifecycleTarget::Named(name) = target {
                interp(name, binding);
            }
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
                 trigger gitea { repo \"@{OWNER}/@{repo}\" }\n    \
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
        // 2` yields four services, each with the ADR-0047 `(N)` suffix.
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
            vec!["api (1)", "api (2)", "blog (1)", "blog (2)"]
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
}
