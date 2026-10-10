//! Agent kinds are vendor packages (lang-v2 §3.4, §5.10, §9.3, §16.3): `import
//! "vendor:claude"` gives the kind `agent(claude)` and its types `claude.Agent` and
//! `claude.Reply`, and `vendor:codex` the same for codex. Every agent kind, compiled in
//! or a plugin's worker, has its own agent and reply type, and there is no kind-neutral
//! one: a parameter that takes an agent names its kind, so a send through it has its
//! kind's reply. A local may name the type it holds, `reply: claude.Reply = a <- task`.
//! Every load result is the full §18.1 text a user reads. Whether a kind reaches its
//! vendor package (missing imports, clashes, `as`, unknown vendors) is the conformance
//! cases in `tests/conformance/packages/`.

mod support;

use afkd_lang::{needs_std_import, resolve, CheckOptions, Diagnostic, InstalledPlugin};
use support::{
    assert_typecheck, build_ir, config_dir, env_of, load_dir, provider, with_env, TestSchemas,
};

const EXAMPLE: &str = r##"import "vendor:claude"

coder :: agent(claude) { model "opus"; effort high }

implement :: proc(a: claude.Agent, task: string) -> bool {
  reply: claude.Reply = a <- task
  return reply.ok
}
"##;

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
fn the_cards_example_validates() {
    let dir = config_dir(&[("daemon.afkd", EXAMPLE)]);
    assert_typecheck(dir.path(), &[], &[], "");
    build_ir(dir.path(), &[], &[]).expect("the example lowers");
}

#[test]
fn a_codex_agent_passed_to_a_claude_parameter_names_both_kinds() {
    let src = EXAMPLE.replace(
        "import \"vendor:claude\"\n",
        "import \"core\"; import \"core:manual\"; import \"vendor:claude\"; import \"vendor:codex\"\n",
    ) + r##"
reviewer :: agent(codex) { model "gpt-5.1-codex" }

nightly :: service(manual) {
  on_run(run: core.Run) {
    task := `
      Implement the next item in TODO.md — 次の項目を実装する.
      Scratch: #{run.scratch_dir}
      `
    done := implement(coder, task)
    checked := implement(reviewer, "review the diff ✓")
    $ echo "#{done} #{checked}"
  }
}
"##;
    let dir = config_dir(&[("daemon.afkd", &src)]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:19:26: error: expected claude.Agent, found codex.Agent
    checked := implement(reviewer, "review the diff ✓")
                         ^^^^^^^^
  note: parameter a of implement is declared here (daemon.afkd:5)
"##,
    );
}

#[test]
fn an_agent_keeps_its_kind_in_locals_loops_and_lists() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"; import "core:manual"; import "vendor:claude"; import "vendor:codex"

builder :: agent(claude) { model "opus" }
critic :: agent(claude) { model "sonnet" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

site :: service(manual) {
  on_run(run: core.Run) {
    a := builder
    r := a <- `
      Build the café menu — メニュー.
      `
    for w in [builder, critic] {
      s := w <- "check #{run.id}"
      $ echo "#{r.cost} #{s.cost} #{s.session}"
    }
    q := reviewer <- "review"
    $ echo "#{q.turns} #{q.cost}"
    team := [builder, reviewer]
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:18:28: error: codex.Reply has no field "cost"
    $ echo "#{q.turns} #{q.cost}"
                           ^^^^
  note: cost is a field of claude.Reply
  hint: read it from a claude.Reply
daemon.afkd:19:23: error: list items share one type: expected claude.Agent, found codex.Agent
    team := [builder, reviewer]
                      ^^^^^^^^
  hint: every item has the first item's type, claude.Agent
"##,
    );
}

#[test]
fn the_kind_neutral_agent_and_reply_types_are_gone() {
    let removed = r##"daemon.afkd:3:16: error: unknown type "core.Agent"
ask :: proc(a: core.Agent, q: string) -> core.Reply {
               ^^^^^^^^^^
  hint: an agent's type names its kind: claude.Agent from import "vendor:claude", codex.Agent from import "vendor:codex", or a plugin worker kind's <leaf>.Agent
daemon.afkd:3:42: error: unknown type "core.Reply"
ask :: proc(a: core.Agent, q: string) -> core.Reply {
                                         ^^^^^^^^^^
  hint: a reply's type names its kind: claude.Reply from import "vendor:claude", codex.Reply from import "vendor:codex", or a plugin worker kind's <leaf>.Reply
"##;
    for first in ["import \"core\"", ""] {
        let src = format!(
            "{first}\n\nask :: proc(a: core.Agent, q: string) -> core.Reply {{\n  return a <- q\n}}\n"
        );
        let dir = config_dir(&[("daemon.afkd", &src)]);
        assert_typecheck(dir.path(), &[], &[], removed);
    }
    let dir = config_dir(&[(
        "daemon.afkd",
        "\n\nask :: proc(a: afkd.Agent, q: string) -> afkd.Reply {\n  return a <- q\n}\n",
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        &removed
            .replace("core.Agent", "afkd.Agent")
            .replace("\"core.Reply", "\"afkd.Reply")
            .replace("-> core.Reply", "-> afkd.Reply"),
    );
}

#[test]
fn an_agent_kind_without_its_import_is_what_the_repo_gate_reads() {
    // Each missing vendor import is an error the repo gate's predicate picks out. The
    // errors are `packages/an_agent_kind_or_old_reply_spelling_without_its_import_is_one_error`.
    let body = r##"
builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

draft :: proc(task: string) -> core.Claude_Reply {
  return builder <- task
}

again :: proc(task: string) -> core.Claude_Reply {
  return builder <- "again: #{task}"
}
"##;
    let dir = config_dir(&[("daemon.afkd", body)]);
    let all = diagnostics(dir.path(), &[]);
    assert_eq!(all.len(), 3);
    assert!(all.iter().all(needs_std_import), "{all:?}");
}

/// A tree whose `daemon.afkd` is `src`, with `@test/scribe` and `@test/kanban` installed.
fn plugin_tree(src: &str) -> (tempfile::TempDir, Vec<InstalledPlugin>) {
    let dir = config_dir(&[("daemon.afkd", src)]);
    let installed = vec![
        provider(dir.path(), "@test/scribe"),
        provider(dir.path(), "@test/kanban"),
    ];
    (dir, installed)
}

/// `@test/scribe`'s two worker kinds, a proc taking each, and a slot calling `draft` and
/// `ponder` with what `CALLS` names.
const SCRIBE: &str = r##"import "core"; import "core:manual"; import "@test/scribe"

writer :: agent(scribe) { model "scribe-2" }
thinker :: agent(scribe.deep) { tier large }

draft :: proc(a: scribe.Agent, task: string) -> scribe.Reply {
  return a <- `
    Draft the release notes — リリースノート.
    #{task}
    `
}

ponder :: proc(a: scribe.Deep_Agent) -> bool {
  r: scribe.Deep_Reply = a <- "think it over ✓"
  return r.ok
}

site :: service(manual) {
  on_run(run: core.Run) {
    notes := draft(CALLS)
    $ echo "#{notes.text} #{notes.score}"
  }
}
"##;

#[test]
fn a_plugin_worker_kind_has_its_own_agent_and_reply_types() {
    let (dir, installed) = plugin_tree(&SCRIBE.replace(
        "draft(CALLS)",
        "draft(writer, run.id)\n    _ = ponder(thinker)",
    ));
    assert_typecheck(dir.path(), &installed, &[], "");

    let (dir, installed) = plugin_tree(&SCRIBE.replace("draft(CALLS)", "draft(thinker, run.id)"));
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:20:20: error: expected scribe.Agent, found scribe.Deep_Agent
    notes := draft(thinker, run.id)
                   ^^^^^^^
  note: parameter a of draft is declared here (daemon.afkd:6)
"##,
    );

    let (dir, installed) = plugin_tree(
        r##"import "@test/scribe"; import "@test/kanban"

typo :: proc(a: scribe.Agnt) { }
trigger_only :: proc(r: kanban.Reply) { }
fast :: proc(a: kanban.Fast_Agent) -> kanban.Fast_Reply {
  return a <- "go"
}
"##,
    );
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:3:17: error: plugin scribe has no handle type "Agnt"
typo :: proc(a: scribe.Agnt) { }
                ^^^^^^^^^^^
  hint: did you mean "scribe.Agent"?
daemon.afkd:4:25: error: plugin kanban has no handle type "Reply"
trigger_only :: proc(r: kanban.Reply) { }
                        ^^^^^^^^^^^^
  hint: its handle types are kanban.Card or kanban.Pull_Request, and its worker kinds' types kanban.Fast_Agent or kanban.Fast_Reply
"##,
    );
}

#[test]
fn a_send_to_a_definition_and_through_a_parameter_have_one_reply_type() {
    // Parity: a send straight to the definition and one through a `claude.Agent`
    // parameter read the same type, as the checker reports each.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"; import "core:manual"; import "vendor:claude"

builder :: agent(claude) { model "opus" }

count :: proc(n: int) -> int {
  return n
}

through :: proc(a: claude.Agent) -> int {
  return count(a <- "via the parameter — 経由")
}

site :: service(manual) {
  on_run(run: core.Run) {
    prompt := `
      Straight to the definition — 定義へ直接.
      `
    $ echo "#{count(builder <- prompt)} #{through(builder)}"
  }
}
"##,
    )]);
    let found: Vec<String> = diagnostics(dir.path(), &[])
        .into_iter()
        .map(|d| d.message)
        .collect();
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0], found[1]);
    assert_eq!(found[0], "expected int, found claude.Reply");
}

#[test]
fn a_typed_local_checks_its_value_against_its_type() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"; import "core:manual"; import "vendor:claude"

builder :: agent(claude) { model "opus" }

site :: service(manual) {
  on_run(run: core.Run) {
    ratio: float = 1
    home: string? = nil
    dir := home ?? "/srv/ホーム"
    status: core.Process_Result = $ git status --short
    if status.ok { reply: claude.Reply = builder <- "summarise #{dir}" }
    count: int = 1
    count := 2
    wrong: claude.Reply = "not a reply"
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:13:5: error: "count" is already declared in this block
    count := 2
    ^^^^^
  note: the first is here (daemon.afkd:12)
  hint: use `=` to reassign
daemon.afkd:7:20: error: expected float, found int
    ratio: float = 1
                   ^
  note: local ratio is declared here (daemon.afkd:7)
  hint: write 1.0
daemon.afkd:14:27: error: expected claude.Reply, found string
    wrong: claude.Reply = "not a reply"
                          ^^^^^^^^^^^^^
  note: local wrong is declared here (daemon.afkd:14)
"##,
    );
}
