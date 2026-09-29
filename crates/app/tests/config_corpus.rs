//! The real-world config **contract corpus** (fixture-authoring tier).
//!
//! A directory of hand-written `.conf` fixtures under `tests/fixtures/`, each a
//! self-contained, realistic configuration, walked by two table-driven tests:
//! `valid/` files must load **and** validate and match an in-band expectation,
//! and `invalid/` files must be rejected with a specific [`ConfigError`] category.
//!
//! The expectation for each fixture is baked into the file itself as a small block
//! of `#@ key: tokens` comment lines at the top — DSL `#` comments the lexer
//! ignores, so every fixture is a valid config reusable verbatim. **Adding a
//! fixture is just adding a file**: the header is the case, no new Rust is needed
//! (the lone exception is a genuinely new `Step`/`ConfigError` variant, which the
//! exhaustive matches in [`step_label`]/[`error_category`] deliberately force an
//! edit for).
//!
//! This binds only to the public surface — `afkd_app::{load, validate,
//! service_plan}` and the re-exported config types — so the corpus stays an
//! independent integration test. The reachable-step walk is a local
//! re-implementation of `lib.rs`'s private `count_reachable_action_steps`
//! (acceptable, deliberate duplication for an out-of-crate test); the private
//! helper stays the source of truth for the shipped-examples test.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use afkd_app::afkd_config::{Config, ConfigError, Sandbox, SettingsValue, Step};
use afkd_app::{load, service_plan, validate, ProviderRegistry};

const FAMILIES: [&str; 3] = ["clock", "structural", "watch"];

/// The registered trigger kinds the positive corpus must cover as a union: every
/// kind `ProviderRegistry::builtin` (`crates/app/src/factories.rs`) inserts but
/// `monthly`, which the shipped gallery's `19-monthly-report.conf` exercises instead. If
/// a kind is added or removed there, this set — and a fixture exercising it — moves
/// with it.
const REGISTERED_TRIGGER_KINDS: [&str; 6] =
    ["interval", "daily", "hourly", "fswatch", "webhook", "none"];

///
/// These are the **semantic** rejections — a config that is well-formed as tokens
/// and braces, yet says something the language forbids. The shape/balance faults
/// (`UnclosedBlock`, `UnexpectedBrace`, and ADR-0053's `UnclosedGuardParen`) are
/// deliberately absent: they are covered by grammar unit tests.
const REQUIRED_CATEGORIES: [&str; 12] = [
    "UnknownKind",
    "UnknownWorkflow",
    "UnknownAgent",
    "UnknownSandbox",
    "RelativeSandboxPath",
    "DuplicateDefinition",
    "BadEnvName",
    "WorkerKindAtCallSite",
    "InvalidSetting",
    "UnknownStep",
    "GuardNotCommand",
    "GuardBagInCompound",
];

// --- The in-band header ------------------------------------------------------

/// A fixture's declared outcome: load+validate Ok, or rejected with a named
/// `ConfigError` variant.
enum Expect {
    Ok,
    Err(String),
}

/// One fixture's parsed `#@` header — its in-band contract. The mandatory keys
/// (`family`/`expect`/`services`/`triggers` on a positive; `expect` on a negative)
/// are validated by the per-fixture runner; the rest are asserted only when present.
struct Header {
    family: Option<String>,
    expect: Expect,
    services: Option<usize>,
    triggers: Vec<String>,
    agents: Vec<String>,
    sandboxes: Vec<String>,
    workflows: Vec<String>,
    steps: Vec<String>,
    sandbox_net: Vec<(String, String)>,
    sandbox_rw: Vec<(String, Vec<String>)>,
    sandbox_ro: Vec<(String, Vec<String>)>,
    agent_tools: Vec<(String, Vec<String>)>,
    env: Vec<String>,
}

/// Read a fixture's leading comment block into a [`Header`]. Each `#@ key: tokens`
/// line is one directive; an ordinary `#` comment is skipped; the first
/// non-comment, non-blank line ends the header. An unrecognized directive is a hard
/// test failure (it guards header typos).
fn parse_header(source: &str, file: &str) -> Header {
    let mut family = None;
    let mut expect: Option<Expect> = None;
    let mut services = None;
    let mut triggers = Vec::new();
    let mut agents = Vec::new();
    let mut sandboxes = Vec::new();
    let mut workflows = Vec::new();
    let mut steps = Vec::new();
    let mut sandbox_net = Vec::new();
    let mut sandbox_rw = Vec::new();
    let mut sandbox_ro = Vec::new();
    let mut agent_tools = Vec::new();
    let mut env = Vec::new();

    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        // The first non-comment line ends the header.
        let Some(after_hash) = line.strip_prefix('#') else {
            break;
        };
        // A `#@ …` directive, or an ordinary `#` comment we skip.
        let Some(body) = after_hash.trim_start().strip_prefix('@') else {
            continue;
        };
        let (key, value) = body
            .split_once(':')
            .unwrap_or_else(|| panic!("{file}: header directive missing `:` -> `{}`", body.trim()));
        let key = key.trim();
        let tokens: Vec<String> = value.split_whitespace().map(str::to_string).collect();

        match key {
            "family" => family = Some(req(&tokens, 0, file, key).to_string()),
            "expect" => expect = Some(parse_expect(&tokens, file)),
            "services" => {
                services = Some(
                    req(&tokens, 0, file, key)
                        .parse()
                        .unwrap_or_else(|_| panic!("{file}: `services` is not a number")),
                )
            }
            "triggers" => triggers = tokens,
            "agents" => agents = tokens,
            "sandboxes" => sandboxes = tokens,
            "workflows" => workflows = tokens,
            "steps" => steps = tokens,
            "sandbox-net" => sandbox_net.push((
                req(&tokens, 0, file, key).to_string(),
                req(&tokens, 1, file, key).to_string(),
            )),
            "sandbox-rw" => {
                sandbox_rw.push((req(&tokens, 0, file, key).to_string(), tokens[1..].to_vec()))
            }
            "sandbox-ro" => {
                sandbox_ro.push((req(&tokens, 0, file, key).to_string(), tokens[1..].to_vec()))
            }
            "agent-tools" => {
                agent_tools.push((req(&tokens, 0, file, key).to_string(), tokens[1..].to_vec()))
            }
            "env" => env = tokens,
            other => panic!("{file}: unknown header directive `{other}`"),
        }
    }

    Header {
        family,
        expect: expect.unwrap_or_else(|| panic!("{file}: missing `expect` directive")),
        services,
        triggers,
        agents,
        sandboxes,
        workflows,
        steps,
        sandbox_net,
        sandbox_rw,
        sandbox_ro,
        agent_tools,
        env,
    }
}

/// The `i`th token of a directive, or a hard failure naming the file and key.
fn req<'a>(tokens: &'a [String], i: usize, file: &str, key: &str) -> &'a str {
    tokens
        .get(i)
        .map(String::as_str)
        .unwrap_or_else(|| panic!("{file}: `{key}` directive is missing a token at position {i}"))
}

/// Parse `expect: ok` / `expect: err <Variant>`.
fn parse_expect(tokens: &[String], file: &str) -> Expect {
    match req(tokens, 0, file, "expect") {
        "ok" => Expect::Ok,
        "err" => Expect::Err(req(tokens, 1, file, "expect").to_string()),
        other => panic!("{file}: `expect` must be `ok` or `err <Variant>`, got `{other}`"),
    }
}

// --- The model walks (local, exhaustive) -------------------------------------

/// The keyword label for a step — an exhaustive `match` (no `_` arm), so a newly
/// added [`Step`] variant is a compile error here and the corpus cannot silently
/// fall out of step with the model.
fn step_label(step: &Step) -> &'static str {
    match step {
        Step::RunAgent { .. } => "run_agent",
        Step::RunWorkflow { .. } => "run_workflow",
        Step::RunCmd { .. } => "run_cmd",
        Step::RunPlugin { .. } => "run_plugin",
        Step::PathExists { .. } => "path_exists",
        Step::IsFile { .. } => "is_file",
        Step::IsDir { .. } => "is_dir",
        Step::DeleteFile { .. } => "delete_file",
        Step::DeleteDir { .. } => "delete_dir",
        Step::CreateDir { .. } => "create_dir",
        Step::Break { .. } => "break",
        Step::AfkdQuit { .. } => "afkd_quit",
        Step::AfkdReload { .. } => "afkd_reload",
        Step::AfkdQueue { .. } => "afkd_queue",
        Step::AfkdLifecycle { action, .. } => action.keyword(),
        Step::InWorktree { .. } => "in_worktree",
        Step::InSandbox { .. } => "in_sandbox",
        Step::If { .. } => "if",
        Step::Repeat { .. } => "times",
        Step::Sleep { .. } => "sleep",
        Step::InParallel { .. } => "in_parallel",
        Step::InEnv { .. } => "in_env",
        Step::Fail { .. } => "fail",
        Step::ForEach { .. } => "foreach",
        Step::Code { .. } => "code",
    }
}

/// The labels of every step reachable from `steps` for one run: mirrors the shape
/// of `lib.rs`'s `count_reachable_action_steps` (descend every body-bearing step,
/// follow each `run_workflow` once via a `seen` guard) but collects a label per
/// step rather than counting leaves.
fn reachable_step_kinds<'a>(steps: &'a [Step], config: &'a Config) -> Vec<&'static str> {
    let mut seen: Vec<&'a str> = Vec::new();
    let mut labels: Vec<&'static str> = Vec::new();
    collect_steps(steps, config, &mut seen, &mut labels);
    labels
}

fn collect_steps<'a>(
    steps: &'a [Step],
    config: &'a Config,
    seen: &mut Vec<&'a str>,
    labels: &mut Vec<&'static str>,
) {
    for step in steps {
        labels.push(step_label(step));
        match step {
            Step::RunWorkflow { name } => {
                if !seen.contains(&name.as_str()) {
                    seen.push(name.as_str());
                    if let Some(wf) = config.workflows.iter().find(|w| &w.name == name) {
                        collect_steps(&wf.steps, config, seen, labels);
                    }
                }
            }
            Step::If {
                body, else_body, ..
            } => {
                collect_steps(body, config, seen, labels);
                collect_steps(else_body, config, seen, labels);
            }
            Step::InSandbox { body, .. }
            | Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InEnv { body, .. }
            | Step::InParallel { body }
            // Dead post-expansion (a lowered `Config` holds no `foreach`); recurse the
            // body for totality.
            | Step::ForEach { body, .. } => collect_steps(body, config, seen, labels),
            Step::RunAgent { .. }
            | Step::RunCmd { .. }
            | Step::RunPlugin { .. }
            | Step::PathExists { .. }
            | Step::IsFile { .. }
            | Step::IsDir { .. }
            | Step::DeleteFile { .. }
            | Step::DeleteDir { .. }
            | Step::CreateDir { .. }
            | Step::Sleep { .. }
            | Step::Break { .. }
            | Step::AfkdQuit { .. }
            | Step::AfkdReload { .. }
            | Step::AfkdQueue { .. }
            | Step::AfkdLifecycle { .. }
            | Step::Fail { .. }
            // v2 code, which no corpus config holds.
            | Step::Code { .. } => {}
        }
    }
}

/// Every environment variable name bound anywhere in `config`: a service-level
/// `env` baseline or any `in_env` scope (in a service body or a workflow). Backs
/// the `env:` directive.
fn env_names(config: &Config) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for svc in &config.services {
        for binding in &svc.env {
            names.insert(binding.name.clone());
        }
        collect_env(&svc.init, &mut names);
        collect_env(&svc.on_trigger, &mut names);
        collect_env(&svc.cleanup, &mut names);
    }
    for wf in &config.workflows {
        collect_env(&wf.steps, &mut names);
    }
    names
}

fn collect_env(steps: &[Step], names: &mut BTreeSet<String>) {
    for step in steps {
        match step {
            Step::InEnv { bindings, body } => {
                for binding in bindings {
                    names.insert(binding.name.clone());
                }
                collect_env(body, names);
            }
            Step::If {
                body, else_body, ..
            } => {
                collect_env(body, names);
                collect_env(else_body, names);
            }
            Step::InSandbox { body, .. }
            | Step::Repeat { body, .. }
            | Step::InWorktree { body, .. }
            | Step::InParallel { body } => collect_env(body, names),
            _ => {}
        }
    }
}

/// Each variant's name as a stable category string — an exhaustive `match` (no `_`
/// arm), so a newly added [`ConfigError`] variant is a compile error here: the
/// negative harness can never silently miss a category.
fn error_category(err: &ConfigError) -> &'static str {
    match err {
        ConfigError::ReadMainConfig { .. } => "ReadMainConfig",
        ConfigError::ReadInclude { .. } => "ReadInclude",
        ConfigError::PluginManifest { .. } => "PluginManifest",
        ConfigError::IncludeGlobInDirectory { .. } => "IncludeGlobInDirectory",
        ConfigError::UnclosedBlock { .. } => "UnclosedBlock",
        ConfigError::UnexpectedBrace { .. } => "UnexpectedBrace",
        ConfigError::UnexpectedTopLevel { .. } => "UnexpectedTopLevel",
        ConfigError::RemovedDirective { .. } => "RemovedDirective",
        ConfigError::UnknownDefinitionKind { .. } => "UnknownDefinitionKind",
        ConfigError::UnknownStep { .. } => "UnknownStep",
        ConfigError::UnknownProperty { .. } => "UnknownProperty",
        ConfigError::StrayComma { .. } => "StrayComma",
        ConfigError::MissingSeparator { .. } => "MissingSeparator",
        ConfigError::NestingTooDeep { .. } => "NestingTooDeep",
        ConfigError::ServiceWithoutTrigger { .. } => "ServiceWithoutTrigger",
        ConfigError::IncludeCycle { .. } => "IncludeCycle",
        ConfigError::IncludeTooDeep { .. } => "IncludeTooDeep",
        ConfigError::DuplicateBlock { .. } => "DuplicateBlock",
        ConfigError::DuplicateDefinition { .. } => "DuplicateDefinition",
        ConfigError::UnknownKind { .. } => "UnknownKind",
        ConfigError::UnknownPlugin { .. } => "UnknownPlugin",
        ConfigError::PluginNotCompanion { .. } => "PluginNotCompanion",
        ConfigError::UnknownPluginCommand { .. } => "UnknownPluginCommand",
        ConfigError::NotACommandProvider { .. } => "NotACommandProvider",
        ConfigError::WorkerKindAtCallSite { .. } => "WorkerKindAtCallSite",
        ConfigError::UnknownWorkflow { .. } => "UnknownWorkflow",
        ConfigError::UnknownAgent { .. } => "UnknownAgent",
        ConfigError::UnknownSandbox { .. } => "UnknownSandbox",
        ConfigError::UnknownQueue { .. } => "UnknownQueue",
        ConfigError::RelativeSandboxPath { .. } => "RelativeSandboxPath",
        ConfigError::RelativeServiceWorkDir { .. } => "RelativeServiceWorkDir",
        ConfigError::BreakEscapesParallel { .. } => "BreakEscapesParallel",
        ConfigError::BadEnvName { .. } => "BadEnvName",
        ConfigError::DuplicateEnvKey { .. } => "DuplicateEnvKey",
        ConfigError::InvalidStepProp { .. } => "InvalidStepProp",
        ConfigError::InvalidServiceProp { .. } => "InvalidServiceProp",
        ConfigError::InvalidInstances { .. } => "InvalidInstances",
        ConfigError::InvalidQueuePriority { .. } => "InvalidQueuePriority",
        ConfigError::InvalidQueueParallelism { .. } => "InvalidQueueParallelism",
        ConfigError::ReservedInstanceName { .. } => "ReservedInstanceName",
        ConfigError::InvalidIcon { .. } => "InvalidIcon",
        ConfigError::InvalidDescription { .. } => "InvalidDescription",
        ConfigError::MutuallyExclusiveProps { .. } => "MutuallyExclusiveProps",
        ConfigError::GuardNotCommand { .. } => "GuardNotCommand",
        ConfigError::GuardBagInCompound { .. } => "GuardBagInCompound",
        ConfigError::UnclosedGuardParen { .. } => "UnclosedGuardParen",
        ConfigError::InvalidSetting { .. } => "InvalidSetting",
        ConfigError::DuplicateRunsDir { .. } => "DuplicateRunsDir",
        ConfigError::DuplicateBind { .. } => "DuplicateBind",
        ConfigError::DuplicateTop { .. } => "DuplicateTop",
        ConfigError::MissingRequiredBlock { .. } => "MissingRequiredBlock",
        ConfigError::EmptySandbox { .. } => "EmptySandbox",
        ConfigError::DuplicateConst { .. } => "DuplicateConst",
        ConfigError::UndefinedConst { .. } => "UndefinedConst",
        ConfigError::UndefinedEnv { .. } => "UndefinedEnv",
        ConfigError::IllegalRunRef { .. } => "IllegalRunRef",
        ConfigError::ConstCycle { .. } => "ConstCycle",
        ConfigError::ConstNotScalar { .. } => "ConstNotScalar",
        ConfigError::ConstReferencedBeforeDeclared { .. } => "ConstReferencedBeforeDeclared",
        ConfigError::ConstMissingValue { .. } => "ConstMissingValue",
        ConfigError::MalformedName { .. } => "MalformedName",
        ConfigError::MapEmpty { .. } => "MapEmpty",
        ConfigError::MapEntryMissingValue { .. } => "MapEntryMissingValue",
        ConfigError::DuplicateMapKey { .. } => "DuplicateMapKey",
        ConfigError::DuplicateMap { .. } => "DuplicateMap",
        ConfigError::NamespaceCaseConflict { .. } => "NamespaceCaseConflict",
        ConfigError::UndefinedForeachMap { .. } => "UndefinedForeachMap",
        ConfigError::UndefinedMapKey { .. } => "UndefinedMapKey",
        ConfigError::ForeachArityMismatch { .. } => "ForeachArityMismatch",
        ConfigError::LoopVarShadowsConst { .. } => "LoopVarShadowsConst",
        ConfigError::MapUsedBeforeDeclared { .. } => "MapUsedBeforeDeclared",
        ConfigError::ForeachBodyNotDefinition { .. } => "ForeachBodyNotDefinition",
        ConfigError::ForEachMissingIn { .. } => "ForEachMissingIn",
        ConfigError::BreakBindsForeach { .. } => "BreakBindsForeach",
        ConfigError::ForeachNested { .. } => "ForeachNested",
        ConfigError::MissingLifecycleOperand { .. } => "MissingLifecycleOperand",
        ConfigError::UnknownService { .. } => "UnknownService",
        ConfigError::UnknownNamespace { .. } => "UnknownNamespace",
        ConfigError::SelfStartNotAllowed { .. } => "SelfStartNotAllowed",
        ConfigError::SelfWaitNotAllowed { .. } => "SelfWaitNotAllowed",
        ConfigError::TimeoutWithoutWait { .. } => "TimeoutWithoutWait",
        ConfigError::KeyUnknownScope { .. } => "KeyUnknownScope",
        ConfigError::KeyUnknownAction { .. } => "KeyUnknownAction",
        ConfigError::KeyUnknownToken { .. } => "KeyUnknownToken",
        ConfigError::KeySequenceUnsupported { .. } => "KeySequenceUnsupported",
        ConfigError::KeyCtrlUppercase { .. } => "KeyCtrlUppercase",
        ConfigError::KeyCollision { .. } => "KeyCollision",
        ConfigError::Lang { .. } => "Lang",
    }
}

/// The atoms a sandbox policy carries under `key` (`read_only`/`read_write`),
/// flattening scalar and list shapes the same way `validate.rs::entry_atoms` does.
fn sandbox_paths<'a>(sandbox: &'a Sandbox, key: &str) -> BTreeSet<&'a str> {
    sandbox
        .policy
        .entries()
        .iter()
        .filter(|e| e.key == key)
        .flat_map(|e| match &e.value {
            Some(SettingsValue::Scalar(s)) => vec![s.as_str()],
            Some(SettingsValue::List(items)) => items.iter().map(String::as_str).collect(),
            None => Vec::new(),
        })
        .collect()
}

// --- Per-fixture assertions --------------------------------------------------

/// Assert a positive fixture is a contract: it loads **and** validates (both
/// layers, hermetic), its parsed model matches the header's mandatory facts, every
/// service has a non-empty reachable step set, and each present optional directive
/// holds.
fn run_valid_fixture(path: &Path, header: &Header, name: &str) {
    let config = load(path, &ProviderRegistry::builtin())
        .unwrap_or_else(|e| panic!("{name}: expected to load, got {e:?}"));
    validate(path, &ProviderRegistry::builtin())
        .unwrap_or_else(|e| panic!("{name}: expected to validate, got {e:?}"));

    assert!(
        matches!(header.expect, Expect::Ok),
        "{name}: a valid fixture must declare `expect: ok`"
    );

    let family = header
        .family
        .as_deref()
        .unwrap_or_else(|| panic!("{name}: positive fixture missing `family`"));
    assert!(
        FAMILIES.contains(&family),
        "{name}: `family: {family}` is not one of {FAMILIES:?}"
    );

    let services = header
        .services
        .unwrap_or_else(|| panic!("{name}: positive fixture missing `services`"));
    assert_eq!(
        config.services.len(),
        services,
        "{name}: service count differs"
    );

    assert!(
        !header.triggers.is_empty(),
        "{name}: positive fixture missing `triggers`"
    );
    let kinds: Vec<String> = service_plan(&config).map(|d| d.trigger_kind).collect();
    assert_eq!(kinds, header.triggers, "{name}: trigger kinds differ");

    for svc in &config.services {
        assert!(
            !reachable_step_kinds(&svc.on_trigger, &config).is_empty(),
            "{name}: service `{}` has an empty reachable step set",
            svc.name
        );
    }

    // Optional directives, each checked only when present.
    for agent in &header.agents {
        assert!(
            config.agents.iter().any(|a| &a.name == agent),
            "{name}: `agents` names `{agent}`, which is not defined"
        );
    }
    for sandbox in &header.sandboxes {
        assert!(
            config.sandboxes.iter().any(|s| &s.name == sandbox),
            "{name}: `sandboxes` names `{sandbox}`, which is not defined"
        );
    }
    for workflow in &header.workflows {
        assert!(
            config.workflows.iter().any(|w| &w.name == workflow),
            "{name}: `workflows` names `{workflow}`, which is not defined"
        );
    }
    if !header.steps.is_empty() {
        let mut reachable = BTreeSet::new();
        for svc in &config.services {
            reachable.extend(reachable_step_kinds(&svc.init, &config));
            reachable.extend(reachable_step_kinds(&svc.on_trigger, &config));
            reachable.extend(reachable_step_kinds(&svc.cleanup, &config));
        }
        for step in &header.steps {
            assert!(
                reachable.contains(step.as_str()),
                "{name}: `steps` names `{step}`, not in the reachable set {reachable:?}"
            );
        }
    }
    for (sandbox, value) in &header.sandbox_net {
        let sb = find_sandbox(&config, sandbox, name);
        assert_eq!(
            sb.policy.opt_scalar("network"),
            Some(value.as_str()),
            "{name}: sandbox `{sandbox}` network differs"
        );
    }
    for (sandbox, paths) in &header.sandbox_rw {
        assert_paths(&config, sandbox, "read_write", paths, name);
    }
    for (sandbox, paths) in &header.sandbox_ro {
        assert_paths(&config, sandbox, "read_only", paths, name);
    }
    for (agent, tools) in &header.agent_tools {
        let a = config
            .agents
            .iter()
            .find(|a| &a.name == agent)
            .unwrap_or_else(|| panic!("{name}: `agent-tools` names undefined agent `{agent}`"));
        assert_eq!(
            &a.settings.list("tools"),
            tools,
            "{name}: agent `{agent}` tools differ"
        );
    }
    if !header.env.is_empty() {
        let bound = env_names(&config);
        for key in &header.env {
            assert!(
                bound.contains(key),
                "{name}: `env` names `{key}`, not bound anywhere; bound: {bound:?}"
            );
        }
    }
}

/// Assert a negative fixture fails at `load` **or** `validate` with the exact
/// `ConfigError` category its header declares. Returns the category so the caller
/// can prove the corpus covers the required set. A fixture that loads+validates Ok
/// fails loudly here.
fn run_invalid_fixture(path: &Path, header: &Header, name: &str) -> &'static str {
    let expected = match &header.expect {
        Expect::Err(variant) => variant.as_str(),
        Expect::Ok => panic!("{name}: a negative fixture must declare `expect: err <Variant>`"),
    };
    let err = match load(path, &ProviderRegistry::builtin()) {
        Err(e) => e,
        Ok(_) => validate(path, &ProviderRegistry::builtin()).expect_err(&format!(
            "{name}: expected load or validate to fail, both succeeded"
        )),
    };
    let category = error_category(&err);
    assert_eq!(
        category, expected,
        "{name}: expected error category `{expected}`, got `{category}` ({err:?})"
    );
    category
}

fn find_sandbox<'a>(config: &'a Config, name: &str, file: &str) -> &'a Sandbox {
    config
        .sandboxes
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("{file}: header references undefined sandbox `{name}`"))
}

fn assert_paths(config: &Config, sandbox: &str, key: &str, expected: &[String], name: &str) {
    let sb = find_sandbox(config, sandbox, name);
    let actual = sandbox_paths(sb, key);
    let expected: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(
        actual, expected,
        "{name}: sandbox `{sandbox}` {key} paths differ"
    );
}

// --- The walks ---------------------------------------------------------------

/// The corpus root, anchored at the crate so the walk is hermetic — the same
/// `CARGO_MANIFEST_DIR` idiom the shipped-examples test uses.
const FIXTURES_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

/// The `.conf` files directly inside `dir`, sorted. **Non-recursive**, so the
/// sibling `parts/` fragment dir is never scanned as a case.
fn conf_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("conf"))
        .collect();
    files.sort();
    files
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .expect("utf-8 fixture name")
        .to_string()
}

#[test]
fn config_corpus_valid_fixtures_are_contracts() {
    let dir = Path::new(FIXTURES_ROOT).join("valid");
    let files = conf_files(&dir);

    let mut count = 0usize;
    let mut trigger_union = BTreeSet::new();
    let mut family_set = BTreeSet::new();
    for path in &files {
        let name = file_name(path);
        let source = std::fs::read_to_string(path).expect("fixture is readable");
        let header = parse_header(&source, &name);
        run_valid_fixture(path, &header, &name);
        count += 1;
        trigger_union.extend(header.triggers.iter().cloned());
        if let Some(family) = &header.family {
            family_set.insert(family.clone());
        }
    }

    assert!(
        count >= 30,
        "expected >= 30 positive fixtures, found {count}"
    );
    // The union of trigger kinds covers every registered kind.
    for kind in REGISTERED_TRIGGER_KINDS {
        assert!(
            trigger_union.contains(kind),
            "no positive fixture exercises trigger kind `{kind}`; union: {trigger_union:?}"
        );
    }
    // Every breadth family appears.
    let families: BTreeSet<String> = FAMILIES.iter().map(|s| s.to_string()).collect();
    assert_eq!(
        family_set, families,
        "every breadth family must appear across the corpus"
    );
}

#[test]
fn config_corpus_invalid_fixtures_are_rejected() {
    let dir = Path::new(FIXTURES_ROOT).join("invalid");
    let files = conf_files(&dir);

    let mut categories = BTreeSet::new();
    for path in &files {
        let name = file_name(path);
        let source = std::fs::read_to_string(path).expect("fixture is readable");
        let header = parse_header(&source, &name);
        categories.insert(run_invalid_fixture(path, &header, &name));
    }

    for required in REQUIRED_CATEGORIES {
        assert!(
            categories.contains(required),
            "no negative fixture exercises rejection category `{required}`; covered: {categories:?}"
        );
    }
}
