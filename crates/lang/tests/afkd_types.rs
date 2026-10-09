//! Built-in types (lang-v2 §5, amendment §5 and §11): the runtime's own live in
//! `import "core"`, `sh`'s `core.Process_Result` among them, and each package that can fail
//! owns its error type (`fs.Error`, `daemon.Error`, a plugin's `<leaf>.Error`), which a call
//! returns as an optional that is `nil` when it worked. A send's reply is its agent kind's
//! (`claude.Reply` from `import "vendor:claude"`) with no subtyping and no kind-neutral
//! agent or reply type, the result, error and reply types go anywhere a type goes but
//! `core.Scope` only after `with`, and a plugin's handle types are opaque. Each load error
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
fn a_handle_of_the_wrong_type_is_an_error() {
    assert_types(
        r##"import "core"
import "@test/kanban"

merge :: proc(pr: kanban.Pull_Request) {
  $ echo merging
}

cards :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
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
        r##"import "core"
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
  on_run(run: core.Run, card: kanban.Card) {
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
        r##"import "core"
import "@test/kanban"

cards :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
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
        r##"import "core"
import "@test/kanban"

same :: proc(a: kanban.Card, b: kanban.Card) -> bool {
  return a == b
}

touch :: proc(card: kanban.Card) {
  $ echo #{card.id}
}

cards :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
    if same(card, card) {
      touch(card)
    }
    card.id = "x"
    r := sh("make")
    r.ok = false
    run.id = "r-2"
    m := { title: "t" }
    m["title"] = "new"
  }
}
"##,
        r##"daemon.afkd:18:5: error: fields of kanban.Card are read-only
    card.id = "x"
    ^^^^^^^
  hint: copy it into a local with :=
daemon.afkd:20:5: error: fields of core.Process_Result are read-only
    r.ok = false
    ^^^^
  hint: copy it into a local with :=
daemon.afkd:21:5: error: fields of core.Run are read-only
    run.id = "r-2"
    ^^^^^^
  hint: copy it into a local with :=
"##,
    );
}

#[test]
fn a_proc_taking_a_codex_agent_cannot_read_cost() {
    assert_types(
        r##"import "core"; import "core:manual"; import "vendor:claude"; import "vendor:codex"

builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

ask :: proc(a: codex.Agent) -> string {
  r := a <- "go"
  return r.cost
}

site :: service(manual) {
  on_run(run: core.Run) {
    b := builder <- "build it"
    $ echo "#{b.cost} #{b.turns} #{b.session} #{ask(reviewer)}"
    c := reviewer <- "review it"
    $ echo "#{c.turns} #{c.cost}"
  }
}
"##,
        r##"daemon.afkd:8:12: error: codex.Reply has no field "cost"
  return r.cost
           ^^^^
  note: cost is a field of claude.Reply
  hint: read it from a claude.Reply
daemon.afkd:16:28: error: codex.Reply has no field "cost"
    $ echo "#{c.turns} #{c.cost}"
                           ^^^^
  note: cost is a field of claude.Reply
  hint: read it from a claude.Reply
"##,
    );
}

#[test]
fn a_claude_replys_cost_is_a_float() {
    assert_types(
        r##"import "core"; import "core:manual"; import "vendor:claude"

coder :: agent(claude) { model "opus" }

work :: proc(a: claude.Agent, tasks: list[string]) {
  spent := 0.0
  for task in tasks {
    reply := a <- task
    spent += reply.cost
    if spent > 5.0 { fail("over budget: #{spent}") }
  }
}

price :: proc(r: claude.Reply) -> float {
  return r.cost
}

site :: service(manual) {
  on_run(run: core.Run) {
    work(coder, ["plan the 日本語 docs", "build it"])
    reply := coder <- "go"
    $ echo "#{reply.cost} $#{price(reply)}"
    if reply.cost == "$0.00" { fail("free") }
    label: string = reply.cost
    if reply.cost > 5 { fail("dear") }
  }
}
"##,
        r##"daemon.afkd:23:8: error: cannot compare float with string
    if reply.cost == "$0.00" { fail("free") }
       ^^^^^^^^^^^^^^^^^^^^^
  hint: compare values of one type
daemon.afkd:24:21: error: expected string, found float
    label: string = reply.cost
                    ^^^^^^^^^^
  note: local label is declared here (daemon.afkd:24)
  hint: interpolate it: "#{reply.cost}"
daemon.afkd:25:8: error: cannot compare float with int
    if reply.cost > 5 { fail("dear") }
       ^^^^^^^^^^^^^^
  hint: write `reply.cost > float(5)`
"##,
    );
}

#[test]
fn an_agent_stored_in_a_local_keeps_its_kind() {
    assert_types(
        r##"import "core"; import "core:manual"; import "vendor:claude"; import "vendor:codex"

builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

site :: service(manual) {
  on_run(run: core.Run) {
    a := builder
    r := a <- "go"
    $ echo #{r.cost}
    for w in [builder] {
      s := w <- "x"
      $ echo #{s.turns}
    }
    a = reviewer
    m := { x: builder }
    m["y"] = reviewer
    l := [builder]
    l += [reviewer]
    r2 := builder <- "go"
    $ echo "#{r2.cost} #{len(m)} #{len(l)}"
  }
}
"##,
        r##"daemon.afkd:15:9: error: expected claude.Agent, found codex.Agent
    a = reviewer
        ^^^^^^^^
  note: a is declared here (daemon.afkd:8)
daemon.afkd:17:14: error: expected claude.Agent, found codex.Agent
    m["y"] = reviewer
             ^^^^^^^^
daemon.afkd:19:11: error: expected claude.Agent, found codex.Agent
    l += [reviewer]
          ^^^^^^^^
"##,
    );
}

#[test]
fn process_result_and_errors_have_their_own_fields() {
    assert_types(
        r##"import "core"; import "core:daemon"; import "core:fs"; import "core:git"; import "core:manual"

site :: service(manual) {
  on_run(run: core.Run) {
    r := sh("cargo test")
    $ echo "#{r.ok} #{r.code} #{r.stdout} #{r.stderr} #{r.error} #{r.duration}"
    d := fs.make_dir("out/ünï 日本")
    if d != nil {
      $ echo "#{d.message} — #{d.path}"
      $ echo #{d.code}
    }
    f := git.fetch("origin", "main")
    $ echo #{f.stdout}
    s := daemon.reload()
    if s != nil {
      $ echo "#{s.message} #{s.service}"
      $ echo #{s.path}
    }
    q := fs.remove_file("x")
    if q != nil {
      $ echo #{q.stdout}
    }
  }
}
"##,
        r##"daemon.afkd:10:18: error: fs.Error has no field "code"
      $ echo #{d.code}
                 ^^^^
  hint: its fields are message and path
daemon.afkd:17:18: error: daemon.Error has no field "path"
      $ echo #{s.path}
                 ^^^^
  hint: its fields are message and service
daemon.afkd:21:18: error: fs.Error has no field "stdout"
      $ echo #{q.stdout}
                 ^^^^^^
  hint: its fields are message and path
"##,
    );
}

#[test]
fn result_and_reply_types_are_ordinary_types() {
    assert_types(
        r##"import "core"; import "core:fs"; import "core:manual"; import "vendor:claude"; import "vendor:codex"

builder :: agent(claude) { model "opus" }
reviewer :: agent(codex) { model "gpt-5.1-codex" }

Ran :: struct {
  result: core.Process_Result,
  replies: list[claude.Reply],
  last: codex.Reply?,
}

check :: proc(r: core.Process_Result) -> bool {
  if !r.ok {
    $ notify "tests failed: #{r.error}"
  }
  return r.ok
}

fetch :: proc() -> (int, fs.Error?) {
  return 1, fs.make_dir("/srv/キャッシュ")
}

ask :: proc(who: codex.Agent, q: string) -> codex.Reply {
  return who <- q
}

draft :: proc(task: string) -> claude.Reply {
  return builder <- task
}

settle :: proc(r: fs.Error? = nil) -> string {
  if r != nil {
    return r.message
  }
  return "nothing failed"
}

tally :: proc(runs: list[Ran], made: map[fs.Error?]) -> int {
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
  on_run(run: core.Run) {
    passed := check(sh("cargo test", timeout=30m))
    n, r := fetch()
    made := { cache: r }
    made["logs"] = fs.make_dir("/var/log/ログ 📦")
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
        r##"import "core"; import "core:daemon"; import "core:fs"; import "core:manual"; import "vendor:claude"; import "vendor:codex"

builder :: agent(claude) { model "opus" }

Ran :: struct { result: core.Process_Result }

said :: proc(r: codex.Reply) -> string {
  return r.text
}

exited :: proc(r: core.Process_Result) -> int {
  return r.code
}

made :: proc() -> fs.Error? {
  return sh("cargo build --release")
}

stopped :: proc() -> daemon.Error? {
  return fs.remove_dir("/srv/キャッシュ", recursive=true)
}

site :: service(manual) {
  on_run(run: core.Run) {
    $ echo #{said(builder <- "plan the release")}
    $ echo #{exited(fs.make_dir("/srv/キャッシュ"))}
    a := Ran{ result: sh("make") }
    b := Ran{ result: sh("make") }
    if a == b {
      $ echo same
    }
    $ echo "#{made() == nil} #{stopped() == nil}"
  }
}
"##,
        r##"daemon.afkd:16:10: error: expected fs.Error?, found core.Process_Result
  return sh("cargo build --release")
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: made returns fs.Error? (daemon.afkd:15)
daemon.afkd:20:10: error: expected daemon.Error?, found fs.Error?
  return fs.remove_dir("/srv/キャッシュ", recursive=true)
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: stopped returns daemon.Error? (daemon.afkd:19)
daemon.afkd:25:19: error: expected codex.Reply, found claude.Reply
    $ echo #{said(builder <- "plan the release")}
                  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: parameter r of said is declared here (daemon.afkd:7)
daemon.afkd:26:21: error: expected core.Process_Result, found fs.Error?
    $ echo #{exited(fs.make_dir("/srv/キャッシュ"))}
                    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: parameter r of exited is declared here (daemon.afkd:11)
daemon.afkd:29:8: error: Ran values cannot be compared
    if a == b {
       ^^^^^^
  hint: compare their fields one by one
"##,
    );
}

#[test]
fn scope_is_never_a_parameter_return_or_field() {
    assert_types(
        r##"import "core"; import "core:fs"; import "vendor:claude"

keep :: proc(r: fs.Error?) { }
proc_out :: proc(p: core.Process_Result) { }
reply_out :: proc() -> claude.Reply {
  fail("never")
}
scoped :: proc(s: core.Scope) { }
replies :: proc(l: list[claude.Reply]) { }
fine :: proc(s: core.Service, q: core.Queue, x: core.Sandbox, a: claude.Agent, run: core.Run) { }
typo :: proc(s: afkd.Servce) { }
widget :: proc(w: afkd.Widget) { }
scopes :: proc() -> list[core.Scope]? {
  return nil
}
Held :: struct { scope: core.Scope? }
"##,
        r##"daemon.afkd:8:19: error: core.Scope cannot be a parameter or return type
scoped :: proc(s: core.Scope) { }
                  ^^^^^^^^^^
  hint: a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
daemon.afkd:11:17: error: unknown type "afkd.Servce"
typo :: proc(s: afkd.Servce) { }
                ^^^^^^^^^^^
  hint: did you mean "core.Service"?
daemon.afkd:12:19: error: unknown type "afkd.Widget"
widget :: proc(w: afkd.Widget) { }
                  ^^^^^^^^^^^
  hint: the core types are core.Run, core.Outcome, core.Scope, core.Service, core.Sandbox, core.Queue, core.Process_Result
daemon.afkd:13:26: error: core.Scope cannot be a parameter or return type
scopes :: proc() -> list[core.Scope]? {
                         ^^^^^^^^^^
  hint: a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
daemon.afkd:16:25: error: core.Scope cannot be a struct field's type
Held :: struct { scope: core.Scope? }
                        ^^^^^^^^^^
  hint: a core.Scope is valid only directly after with: call the withable there, as in with git.worktree(rev) { … }
"##,
    );
}

#[test]
fn lowercase_builtin_type_words_name_their_afkd_spelling() {
    // The parser stops a file at its first bad type, so each word gets a tree.
    let core = |ty: &str| format!("built-in types live in core: write `core.{ty}`");
    for (word, hint) in [
        ("service", core("Service")),
        (
            "agent",
            "an agent's type names its kind: write `claude.Agent`, `codex.Agent` or a \
             plugin's `<leaf>.Agent`"
                .to_string(),
        ),
        ("sandbox", core("Sandbox")),
        ("queue", core("Queue")),
        (
            "reply",
            "a reply's type names its kind: write `claude.Reply`, `codex.Reply` or a \
             plugin's `<leaf>.Reply`"
                .to_string(),
        ),
        ("scope", core("Scope")),
    ] {
        let src = format!("\n\nuse :: proc(x: {word}) {{ }}\n");
        let (dir, installed) = tree(&src);
        let carets = "^".repeat(word.len());
        let expected = format!(
            "daemon.afkd:3:16: error: unknown type `{word}`\n\
             use :: proc(x: {word}) {{ }}\n\
             {:15}{carets}\n  \
             hint: {hint}\n",
            "",
        );
        assert_eq!(typecheck(dir.path(), &installed, &[]), expected, "{word}");
    }
}

#[test]
fn std_signatures_print_afkd_types() {
    assert_types(
        r##"import "core"; import "core:daemon"; import "core:fs"; import "core:git"; import "core:manual"; import "vendor:claude"

builder :: agent(claude) { model "opus" }

code :: proc() -> int {
  return sh("make")
}

made :: proc() -> bool {
  return fs.make_dir("d")
}

site :: service(manual) {
  on_run(run: core.Run) {
    daemon.stop(builder)
    x := git.worktree("main")
    with 3 {
      $ echo never
    }
  }
}
"##,
        r##"daemon.afkd:6:10: error: expected int, found core.Process_Result
  return sh("make")
         ^^^^^^^^^^
  note: code returns int (daemon.afkd:5)
daemon.afkd:10:10: error: expected bool, found fs.Error?
  return fs.make_dir("d")
         ^^^^^^^^^^^^^^^^
  note: made returns bool (daemon.afkd:9)
daemon.afkd:15:5: warning: the daemon.Error? that daemon.stop returns is never used
    daemon.stop(builder)
    ^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := daemon.stop(…) then if err != nil { fail(err.message) }, or drop it with _ = daemon.stop(…)
daemon.afkd:15:17: error: expected core.Service, found claude.Agent
    daemon.stop(builder)
                ^^^^^^^
  note: parameter s of daemon.stop takes a core.Service
daemon.afkd:16:10: error: a core.Scope is valid only directly after with
    x := git.worktree("main")
         ^^^^^^^^^^^^^^^^^^^^
  hint: enter it: with git.worktree("main") { … }
daemon.afkd:17:10: error: with takes a core.Scope, found int
    with 3 {
         ^
  hint: with enters a scope, such as sandbox(…), git.worktree(…) or env.vars(…)
"##,
    );
}

#[test]
fn handle_fields_are_the_manifests_and_id_and_key() {
    // `kanban.Card` declares `title` and `url`, and `kanban.Pull_Request` an int `number`
    // and a `map[string]` `labels`, beyond the `id` and `key` every handle has: each reads
    // as its declared type, and any other field is an error with the nearest. A map field
    // is a map, read with brackets.
    assert_types(
        r##"import "core"
import "@test/kanban"

limit :: proc(text: string) -> int {
  return 1
}

develop :: service(kanban) {
  BOARD
  on_claim(card: kanban.Card) {
    $ echo "#{card.title} — 看板 ✓ #{card.url} #{card.id} #{card.key}"
    $ echo #{card.titel}
    $ echo #{card.number}
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}

reviews :: service(kanban.pr) {
  repo "acme/web"
  on_merged(run: core.Run, pr: kanban.Pull_Request, outcome: core.Outcome) {
    next := pr.number + 1
    $ echo #{next} #{pr.key}
    n := limit(pr.number)
    bug := pr.labels.bug ?? "—"
    area := pr.labels["área 🧭"] ?? pr.labels["bug"] ?? ""
    $ echo #{bug} #{area}
  }
  on_run(run: core.Run, pr: kanban.Pull_Request) {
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
daemon.afkd:26:12: error: a map key is read with brackets
    bug := pr.labels.bug ?? "—"
           ^^^^^^^^^^^^^
  hint: write pr.labels["bug"]
"##,
    );
}

#[test]
fn package_errors_are_optional_returns() {
    assert_types(
        r##"import "core"; import "core:daemon"; import "core:fs"; import "core:git"; import "core:manual"
import "@test/kanban"

NOTES :: "notes/今日 — draft.md"

Tried :: struct {
  last: daemon.Error?,
  moved: kanban.Error?,
  fetched: git.Error?,
}

make :: proc(p: string) -> fs.Error? {
  return fs.make_dir(p, parents=true)
}

exited :: proc(r: core.Process_Result) -> int {
  return r.code
}

develop :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
    err := fs.make_dir("cache ünï", parents=true)
    if err != nil {
      fail("cannot make cache: #{err.message} at #{err.path}")
    }
    text, read_err := fs.read_file(NOTES)
    if read_err != nil {
      $ echo "no notes: #{read_err.message} (#{read_err.path})"
    }
    move_err := kanban.move_to(card, "Review — 着地")
    if move_err != nil {
      $ echo "cannot move #{card.title}: #{move_err.message}"
    }
    tried := Tried{ last: daemon.stop(site), moved: move_err, fetched: nil }
    _ = make("out/日本")
    code := exited(sh("make"))
    $ echo "#{text} #{code} #{tried.moved == nil} #{tried.last == nil}"
  }
}

site :: service(manual) {
  on_run(run: core.Run) {
    stop_err := daemon.stop(develop)
    if stop_err != nil {
      $ echo "#{stop_err.service}: #{stop_err.message}"
    }
  }
}
"##,
        "",
    );
}

#[test]
fn retired_result_types_name_their_replacement() {
    assert_types(
        r##"import "core"; import "core:fs"
import "@test/kanban"

keep :: proc(r: afkd.Result) { }
ran :: proc(p: core.Process_Result) { }
typo :: proc(e: fs.Eror) { }
odd :: proc(w: kanban.Widget, e: kanban.Error?) { }

develop :: service(kanban) {
  BOARD
  on_run(run: core.Run, card: kanban.Card) {
    if fs.make_dir("cache ünï").ok {
      $ echo made
    }
    err := fs.remove_dir("old/日本", recursive=true)
    err2 := fs.remove_file("old/notes — 古い.txt")
    if err != nil {
      $ echo #{err.error}
      $ echo "failed: #{err}"
    }
    if err == err2 {
      $ echo same
    }
    moved := kanban.move_to(card, "Done ✓")
    if moved {
      $ echo moved
    }
  }
}
"##,
        r##"daemon.afkd:4:17: error: unknown type "afkd.Result"
keep :: proc(r: afkd.Result) { }
                ^^^^^^^^^^^
  hint: a call that can fail returns its package's error, nil when it worked: fs.Error, git.Error, daemon.Error, strconv.Error, or <plugin>.Error for a plugin's actions
daemon.afkd:6:17: error: unknown type "fs.Eror"
typo :: proc(e: fs.Eror) { }
                ^^^^^^^
  hint: fs's only type is fs.Error
daemon.afkd:7:16: error: plugin kanban has no handle type "Widget"
odd :: proc(w: kanban.Widget, e: kanban.Error?) { }
               ^^^^^^^^^^^^^
  hint: its handle types are kanban.Card or kanban.Pull_Request, and its worker kinds' types kanban.Fast_Agent or kanban.Fast_Reply
daemon.afkd:12:33: error: fs.Error? has no field "ok"
    if fs.make_dir("cache ünï").ok {
                                ^^
  hint: a call that can fail returns its error, nil when it worked: copy it into a local, err := fs.make_dir("cache ünï"), then test err == nil, and read err.message once err != nil
daemon.afkd:18:20: error: fs.Error has no field "error"
      $ echo #{err.error}
                   ^^^^^
  hint: a call that can fail returns its error, nil when it worked: test err == nil, and read err.message once err != nil
daemon.afkd:19:25: error: cannot interpolate an fs.Error
      $ echo "failed: #{err}"
                        ^^^
  hint: interpolate one of its fields: #{err.<field>}
daemon.afkd:21:8: error: fs.Error? values cannot be compared
    if err == err2 {
       ^^^^^^^^^^^
  hint: an error compares only with nil: err != nil
daemon.afkd:25:8: error: a condition is a bool, found kanban.Error?
    if moved {
       ^^^^^
  hint: compare it with nil: moved != nil
"##,
    );
}
