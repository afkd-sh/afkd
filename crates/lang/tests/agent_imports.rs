//! Agent kinds are agent packages (lang-v2 §3.4, §5.10, §9.3, §16.3): the repo gate's
//! predicate over a missing agent import. Every agent kind's own agent and reply types
//! are the conformance cases in `tests/conformance/types/`, and whether a kind reaches
//! its agent package (missing imports, clashes, `as`, unknown agent packages) those in
//! `tests/conformance/packages/`.

use afkd_lang::{needs_std_import, resolve, CheckOptions, Diagnostic, InstalledPlugin};
use support::{config_dir, env_of, load_dir, with_env, TestSchemas};

mod support;

/// Every diagnostic the loader, the resolver and the checker give `dir`'s config, in
/// order, with `installed`.
fn diagnostics(dir: &std::path::Path, installed: &[InstalledPlugin]) -> Vec<Diagnostic> {
    let program = load_dir(dir, installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(installed, &env));
    let schemas = TestSchemas::new();
    let opts = CheckOptions {
        installed,
        schemas: &schemas,
        env: &env,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    program
        .diagnostics
        .iter()
        .chain(&resolved.diagnostics)
        .chain(&checked.diagnostics)
        .map(|d| d.diagnostic.clone())
        .collect()
}

#[test]
fn an_agent_kind_without_its_import_is_what_the_repo_gate_reads() {
    // Each missing agent import is an error the repo gate's predicate picks out. The
    // errors are `packages/an_agent_kind_or_its_error_type_without_its_import_is_one_error`.
    let body = r#"
builder :: claude.agent(model="opus")
reviewer :: codex.agent(model="gpt-5.1-codex")

draft :: proc(task: string) -> result[string, claude.Error] {
  return builder(task)
}

again :: proc(task: string) -> result[string, claude.Error] {
  return builder("again: #{task}")
}
"#;
    let dir = config_dir(&[("daemon.afkd", body)]);
    let all = diagnostics(dir.path(), &[]);
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(needs_std_import), "{all:?}");
}
