//! Built-in types live in `afkd` (lang-v2 §5, amendment §5 and §11): `afkd.Result` and
//! `afkd.Process_Result` are two types, a send's reply is its agent kind's with no
//! subtyping, the result and reply types go anywhere a type goes but `afkd.Scope` only
//! after `with`, a plugin's
//! handle types are opaque, and `afkd` names nothing a config declares. Each load error
//! is a golden of the full §18.1 text a user reads.
//!
//! A handle "built from a literal" is any literal where a handle is expected, a struct
//! literal naming the handle type (`kanban.Card{…}`) included.

mod support;

use afkd_lang::InstalledPlugin;
use support::{assert_typecheck, config_dir, provider, typecheck};

/// The kanban tracker's settings, which every `service(kanban)` below needs.
const BOARD: &str =
    r#"board "https://kanban.example/b/1"; api_key "k"; token "t"; pick_from "Up for Grabs""#;

/// A tree whose `daemon.afkd` is `src`, with `@test/kanban` installed.
fn tree(src: &str) -> (tempfile::TempDir, Vec<InstalledPlugin>) {
    let dir = config_dir(&[("daemon.afkd", &src.replace("BOARD", BOARD))]);
    let installed = vec![provider(dir.path(), "@test/kanban")];
    (dir, installed)
}

#[track_caller]
fn assert_types(src: &str, expected: &str) {
    let (dir, installed) = tree(src);
    assert_typecheck(dir.path(), &installed, &[], expected);
}

#[test]
fn a_package_named_afkd_is_an_error() {
    let dir = config_dir(&[
        ("daemon.afkd", "import \"afkd\"\n"),
        (
            "afkd/tools.afkd",
            "notes :: proc(text: string) {\n  $ echo #{text}\n}\n",
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:1:8: error: directory "afkd/" cannot be a package: "afkd" is a reserved word
import "afkd"
       ^^^^^^
  hint: afkd holds the built-in types, such as afkd.Run and afkd.Result; rename the directory
"##,
    );
}

#[test]
fn a_plugin_named_afkd_is_an_error_even_renamed() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            "\n\nimport \"tools\"\nimport \"@acme/afkd\"\n",
        ),
        ("tools/tools.afkd", "\n\nimport \"@acme/afkd\" as helpers\n"),
    ]);
    let installed = [provider(dir.path(), "@acme/afkd")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:4:8: error: no plugin may be named afkd: afkd is reserved
import "@acme/afkd"
       ^^^^^^^^^^^^
  hint: afkd holds the built-in types
tools/tools.afkd:3:8: error: no plugin may be named afkd: afkd is reserved
import "@acme/afkd" as helpers
       ^^^^^^^^^^^^
  hint: afkd holds the built-in types
"##,
    );
}

#[test]
fn a_handle_of_the_wrong_type_is_an_error() {
    assert_types(
        r##"
import "@test/kanban"

merge :: proc(pr: kanban.Pull_Request) {
  $ echo merging
}

cards :: service(kanban) {
  BOARD
  on_run(run: afkd.Run, card: kanban.Card) {
    merge(card)
    $ echo "#{run.id}"
  }
}
"##,
        r##"daemon.afkd:11:11: error: expected kanban.Pull_Request, found kanban.Card
    merge(card)
          ^^^^
  note: parameter pr of merge is declared here (daemon.afkd:4)
  note: "card" is a kanban.Card, declared here (daemon.afkd:10)
"##,
    );
}

#[test]
fn a_handle_cannot_be_built_from_a_literal() {
    assert_types(
        r##"
import "@test/kanban"

label :: proc(card: kanban.Card, text: string) {
  $ echo #{text}
}

find :: proc() -> kanban.Card {
  return "c-1"
}

relabel :: proc(c: kanban.Card) {
  c = "カード 42"
  label(c, "ok")
}

cards :: service(kanban) {
  BOARD
  on_run(run: afkd.Run, card: kanban.Card) {
    label({ id: "1" }, "from a map")
    label(("c-2"), "from a string")
    label([card], "from a list")
    label(kanban.Card{ id: "カード 7" }, "from a struct literal")
    label(card, "a real handle")
  }
}
"##,
        r##"daemon.afkd:9:10: error: a kanban.Card cannot be built from a literal
  return "c-1"
         ^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:13:7: error: a kanban.Card cannot be built from a literal
  c = "カード 42"
      ^^^^^^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:20:11: error: a kanban.Card cannot be built from a literal
    label({ id: "1" }, "from a map")
          ^^^^^^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:21:11: error: a kanban.Card cannot be built from a literal
    label(("c-2"), "from a string")
          ^^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:22:11: error: a kanban.Card cannot be built from a literal
    label([card], "from a list")
          ^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
daemon.afkd:23:11: error: a kanban.Card cannot be built from a literal
    label(kanban.Card{ id: "カード 7" }, "from a struct literal")
          ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a handle comes from a slot parameter or a plugin action
"##,
    );
}

#[test]
fn interpolating_a_handle_is_an_error_but_a_field_is_not() {
    assert_types(
        r##"
import "@test/kanban"

cards :: service(kanban) {
  BOARD
  on_run(run: afkd.Run, card: kanban.Card) {
    $ echo "カード #{card}"
    $ echo "カード #{card.title} (#{card.id})"
  }
}
"##,
        r##"daemon.afkd:7:19: error: cannot interpolate a kanban.Card
    $ echo "カード #{card}"
                     ^^^^
  hint: interpolate one of its fields: #{card.<field>}
"##,
    );
}

#[test]
fn handles_pass_compare_and_read_but_fields_are_read_only() {
    assert_types(
        r##"
import "@test/kanban"

same :: proc(a: kanban.Card, b: kanban.Card) -> bool {
  return a == b
}

touch :: proc(card: kanban.Card) {
  $ echo #{card.id}
}

cards :: service(kanban) {
  BOARD
  on_run(run: afkd.Run, card: kanban.Card) {
    if same(card, card) {
      touch(card)
    }
    card.id = "x"
    r := sh("make")
    r.ok = false
    run.id = "r-2"
    m := { title: "t" }
    m.title = "new"
  }
}
"##,
        r##"daemon.afkd:18:5: error: fields of kanban.Card are read-only
    card.id = "x"
    ^^^^^^^
  hint: copy it into a local with :=
daemon.afkd:20:5: error: fields of afkd.Process_Result are read-only
    r.ok = false
    ^^^^
  hint: copy it into a local with :=
daemon.afkd:21:5: error: fields of afkd.Run are read-only
    run.id = "r-2"
    ^^^^^^
  hint: copy it into a local with :=
"##,
    );
}

#[test]
fn a_proc_taking_afkd_agent_cannot_read_cost() {
    assert_types(
        r##"

builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

ask :: proc(a: afkd.Agent) -> string {
  r := a <- "go"
  return r.cost
}

site :: service(manual) {
  on_run(run: afkd.Run) {
    b := builder <- "build it"
    $ echo "#{b.cost} #{b.turns} #{b.session} #{ask(builder)}"
    c := reviewer <- "review it"
    $ echo "#{c.turns} #{c.cost}"
  }
}
"##,
        r##"daemon.afkd:8:12: error: afkd.Reply has no field "cost"
  return r.cost
           ^^^^
  note: cost is a field of afkd.Claude_Reply
  hint: only a send straight to a declared agent returns its kind's reply; a send through a parameter or local returns afkd.Reply, which has only ok, text, duration and error (no subtyping)
daemon.afkd:16:28: error: afkd.Codex_Reply has no field "cost"
    $ echo "#{c.turns} #{c.cost}"
                           ^^^^
  note: cost is a field of afkd.Claude_Reply
  hint: read it from an afkd.Claude_Reply
"##,
    );
}

#[test]
fn an_agent_stored_in_a_local_loses_its_kind() {
    assert_types(
        r##"

builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

site :: service(manual) {
  on_run(run: afkd.Run) {
    a := builder
    r := a <- "go"
    $ echo #{r.cost}
    for w in [builder] {
      s := w <- "x"
      $ echo #{s.turns}
    }
    a = reviewer
    m := { x: builder }
    m.y = reviewer
    l := [builder]
    l += [reviewer]
    r2 := builder <- "go"
    $ echo "#{r2.cost} #{len(m)} #{len(l)}"
  }
}
"##,
        r##"daemon.afkd:10:16: error: afkd.Reply has no field "cost"
    $ echo #{r.cost}
               ^^^^
  note: cost is a field of afkd.Claude_Reply
  hint: only a send straight to a declared agent returns its kind's reply; a send through a parameter or local returns afkd.Reply, which has only ok, text, duration and error (no subtyping)
daemon.afkd:13:18: error: afkd.Reply has no field "turns"
      $ echo #{s.turns}
                 ^^^^^
  note: turns is a field of afkd.Claude_Reply and afkd.Codex_Reply
  hint: only a send straight to a declared agent returns its kind's reply; a send through a parameter or local returns afkd.Reply, which has only ok, text, duration and error (no subtyping)
"##,
    );
}

#[test]
fn process_result_and_result_have_their_own_fields() {
    assert_types(
        r##"

site :: service(manual) {
  on_run(run: afkd.Run) {
    r := sh("cargo test")
    $ echo "#{r.ok} #{r.code} #{r.stdout} #{r.stderr} #{r.error} #{r.duration}"
    d := fs.make_dir("out/ünï")
    $ echo "#{d.ok} #{d.error} #{d.duration}"
    $ echo #{d.code}
    f := git.fetch("origin", "main")
    $ echo #{f.stdout}
    q := fs.remove_file("x")
    $ echo #{q.stdout}
  }
}
"##,
        r##"daemon.afkd:9:16: error: afkd.Result has no field "code"
    $ echo #{d.code}
               ^^^^
  note: code is a field of afkd.Process_Result, which sh and git.fetch return
  hint: its fields are ok, error and duration
daemon.afkd:13:16: error: afkd.Result has no field "stdout"
    $ echo #{q.stdout}
               ^^^^^^
  note: stdout is a field of afkd.Process_Result, which sh and git.fetch return
  hint: its fields are ok, error and duration
"##,
    );
}

#[test]
fn result_and_reply_types_are_ordinary_types() {
    assert_types(
        r##"

builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

Ran :: struct {
  result: afkd.Process_Result,
  replies: list[afkd.Claude_Reply],
  last: afkd.Codex_Reply?,
}

check :: proc(r: afkd.Process_Result) -> bool {
  if !r.ok {
    $ notify "tests failed: #{r.error}"
  }
  return r.ok
}

fetch :: proc() -> (int, afkd.Result) {
  return 1, fs.make_dir("/srv/キャッシュ")
}

ask :: proc(who: afkd.Agent, q: string) -> afkd.Reply {
  return who <- q
}

draft :: proc(task: string) -> afkd.Claude_Reply {
  return builder <- task
}

settle :: proc(r: afkd.Result? = nil) -> string {
  if r != nil {
    return r.error
  }
  return "nothing made"
}

tally :: proc(runs: list[Ran], made: map[afkd.Result]) -> int {
  n := 0
  for ran in runs {
    if ran.result.ok && len(ran.replies) > 0 {
      n += ran.replies[0].turns
    }
    last := ran.last
    if last != nil {
      n += last.turns
    }
  }
  return n + len(made)
}

site :: service(manual) {
  on_run(run: afkd.Run) {
    passed := check(sh("cargo test", timeout=30m))
    n, r := fetch()
    made := { cache: r }
    made.logs = fs.make_dir("/var/log/ログ 📦")
    ran := Ran{ result: sh("make lint"), replies: [ draft("fix the lint"), builder <- "again" ], last: reviewer <- "review it" }
    plain := ask(reviewer, "summarise #{run.id}")
    $ echo "#{passed} #{n} #{settle(r)} #{settle()} #{tally([ ran ], made)} #{plain.text} #{ran.result.code}"
  }
}
"##,
        "",
    );
}

#[test]
fn result_and_reply_types_do_not_fit_each_other() {
    assert_types(
        r##"

builder :: agent(claude) { model "opus" }

Ran :: struct { result: afkd.Process_Result }

said :: proc(r: afkd.Reply) -> string {
  return r.text
}

exited :: proc(r: afkd.Process_Result) -> int {
  return r.code
}

made :: proc() -> afkd.Result {
  return sh("cargo build --release")
}

site :: service(manual) {
  on_run(run: afkd.Run) {
    $ echo #{said(builder <- "plan the release")}
    $ echo #{exited(fs.make_dir("/srv/キャッシュ"))}
    a := Ran{ result: sh("make") }
    b := Ran{ result: sh("make") }
    if a == b {
      $ echo same
    }
    $ echo #{made().ok}
  }
}
"##,
        r##"daemon.afkd:16:10: error: expected afkd.Result, found afkd.Process_Result
  return sh("cargo build --release")
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: made returns afkd.Result (daemon.afkd:15)
daemon.afkd:21:19: error: expected afkd.Reply, found afkd.Claude_Reply
    $ echo #{said(builder <- "plan the release")}
                  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: parameter r of said is declared here (daemon.afkd:7)
daemon.afkd:22:21: error: expected afkd.Process_Result, found afkd.Result
    $ echo #{exited(fs.make_dir("/srv/キャッシュ"))}
                    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: parameter r of exited is declared here (daemon.afkd:11)
daemon.afkd:25:8: error: Ran values cannot be compared
    if a == b {
       ^^^^^^
  hint: compare their fields one by one
"##,
    );
}

#[test]
fn scope_is_never_a_parameter_return_or_field() {
    assert_types(
        r##"

keep :: proc(r: afkd.Result) { }
proc_out :: proc(p: afkd.Process_Result) { }
reply_out :: proc() -> afkd.Claude_Reply {
  fail "never"
}
scoped :: proc(s: afkd.Scope) { }
replies :: proc(l: list[afkd.Reply]) { }
fine :: proc(s: afkd.Service, q: afkd.Queue, x: afkd.Sandbox, a: afkd.Agent, run: afkd.Run) { }
typo :: proc(s: afkd.Servce) { }
widget :: proc(w: afkd.Widget) { }
scopes :: proc() -> list[afkd.Scope]? {
  return nil
}
Held :: struct { scope: afkd.Scope? }
"##,
        r##"daemon.afkd:8:19: error: afkd.Scope cannot be a parameter or return type
scoped :: proc(s: afkd.Scope) { }
                  ^^^^^^^^^^
  hint: an afkd.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
daemon.afkd:11:17: error: unknown type "afkd.Servce"
typo :: proc(s: afkd.Servce) { }
                ^^^^^^^^^^^
  hint: did you mean "afkd.Service"?
daemon.afkd:12:19: error: unknown type "afkd.Widget"
widget :: proc(w: afkd.Widget) { }
                  ^^^^^^^^^^^
  hint: the afkd types are afkd.Run, afkd.Outcome, afkd.Process_Result, afkd.Result, afkd.Reply, afkd.Claude_Reply, afkd.Codex_Reply, afkd.Scope, afkd.Webhook_Request, afkd.Service, afkd.Agent, afkd.Sandbox, afkd.Queue
daemon.afkd:13:26: error: afkd.Scope cannot be a parameter or return type
scopes :: proc() -> list[afkd.Scope]? {
                         ^^^^^^^^^^
  hint: an afkd.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
daemon.afkd:16:25: error: afkd.Scope cannot be a struct field's type
Held :: struct { scope: afkd.Scope? }
                        ^^^^^^^^^^
  hint: an afkd.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
"##,
    );
}

#[test]
fn lowercase_builtin_type_words_name_their_afkd_spelling() {
    // The parser stops a file at its first bad type, so each word gets a tree.
    for (word, write) in [
        ("service", "write `afkd.Service`"),
        (
            "agent",
            "write `afkd.Agent`; an agent's kind is not part of its type",
        ),
        ("sandbox", "write `afkd.Sandbox`"),
        ("queue", "write `afkd.Queue`"),
        ("result", "write `afkd.Result`"),
        ("reply", "write `afkd.Reply`"),
        ("scope", "write `afkd.Scope`"),
    ] {
        let src = format!("\n\nuse :: proc(x: {word}) {{ }}\n");
        let (dir, installed) = tree(&src);
        let carets = "^".repeat(word.len());
        let expected = format!(
            "daemon.afkd:3:16: error: unknown type `{word}`\n\
             use :: proc(x: {word}) {{ }}\n\
             {:15}{carets}\n  \
             hint: built-in types live in afkd: {write}\n",
            "",
        );
        assert_eq!(typecheck(dir.path(), &installed, &[]), expected, "{word}");
    }
}

#[test]
fn std_signatures_print_afkd_types() {
    assert_types(
        r##"

builder :: agent(claude) { model "opus" }

code :: proc() -> int {
  return sh("make")
}

made :: proc() -> bool {
  return fs.make_dir("d")
}

site :: service(manual) {
  on_run(run: afkd.Run) {
    daemon.stop(builder)
    x := git.worktree("main")
    with 3 {
      $ echo never
    }
  }
}
"##,
        r##"daemon.afkd:6:10: error: expected int, found afkd.Process_Result
  return sh("make")
         ^^^^^^^^^^
  note: code returns int (daemon.afkd:5)
daemon.afkd:10:10: error: expected bool, found afkd.Result
  return fs.make_dir("d")
         ^^^^^^^^^^^^^^^^
  note: made returns bool (daemon.afkd:9)
daemon.afkd:15:17: error: expected afkd.Service, found afkd.Agent
    daemon.stop(builder)
                ^^^^^^^
  note: parameter s of daemon.stop takes an afkd.Service
daemon.afkd:16:10: error: an afkd.Scope is valid only directly after with
    x := git.worktree("main")
         ^^^^^^^^^^^^^^^^^^^^
  hint: enter it: with git.worktree("main") { … }
daemon.afkd:17:10: error: with takes an afkd.Scope, found int
    with 3 {
         ^
  hint: with enters a scope, such as sandbox(…), git.worktree(…) or env.vars(…)
"##,
    );
}

#[test]
fn handle_fields_are_the_manifests_and_id_and_key() {
    // `kanban.Card` declares `title` and `url`, and `kanban.Pull_Request` an int `number`,
    // beyond the `id` and `key` every handle has: each reads as its declared type, and any
    // other field is an error with the nearest.
    assert_types(
        r##"
import "@test/kanban"

limit :: proc(text: string) -> int {
  return 1
}

develop :: service(kanban) {
  BOARD
  on_claim(run: afkd.Run, card: kanban.Card) {
    $ echo "#{card.title} — 看板 ✓ #{card.url} #{card.id} #{card.key}"
    $ echo #{card.titel}
    $ echo #{card.number}
  }
  on_run(run: afkd.Run, card: kanban.Card) {
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_merged(run: afkd.Run, pr: kanban.Pull_Request, outcome: afkd.Outcome) {
    next := pr.number + 1
    $ echo #{next} #{pr.key}
    n := limit(pr.number)
  }
  on_run(run: afkd.Run, pr: kanban.Pull_Request) {
    $ make
  }
}
"##,
        r##"daemon.afkd:12:19: error: kanban.Card has no field "titel"
    $ echo #{card.titel}
                  ^^^^^
  hint: did you mean "title"?
daemon.afkd:13:19: error: kanban.Card has no field "number"
    $ echo #{card.number}
                  ^^^^^^
  hint: its fields are id, key, title and url
daemon.afkd:25:16: error: expected string, found int
    n := limit(pr.number)
               ^^^^^^^^^
  note: parameter text of limit is declared here (daemon.afkd:4)
  hint: interpolate it: "#{pr.number}"
"##,
    );
}
