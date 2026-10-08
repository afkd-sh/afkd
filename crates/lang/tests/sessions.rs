//! A conversation is a value (lang-v2 §9.5): `claude.session_open(agent)` opens a new
//! one and `claude.session_open(agent, key)` resumes the one stored under `key`, each a
//! `claude.Session` that `<-` sends to as it sends to an agent, with the agent's reply
//! type. A session is a handle: it is passed, returned and stored, compares with `==`,
//! and does not interpolate. No plugin worker kind has sessions. Every load result is
//! the full §18.1 text a user reads.

mod support;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{Arg, Callee, DefRef, Expr, StmtKind};
use afkd_lang::{InstalledPlugin, Value};
use support::{assert_typecheck, build_ir, config_dir, provider};

const EXAMPLE: &str = r##"import "core"
import "vendor:claude"
import "@test/kanban"

coder :: agent(claude) {
  model "opus"
}

develop :: service(kanban) {
  board     "b"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"
  on_claim(card: kanban.Card) {
    chat := claude.session_open(coder)                 // a new conversation
    _ = chat <- "read task.md and plan the change"
    _ = chat <- "now implement the plan"               // same conversation
    review(chat)

    memory := claude.session_open(coder, card.key)     // resumes this card's conversation across runs
    _ = memory <- "the reviewer asked for changes, apply them"

    _ = coder <- "summarise the repo"                  // a plain send is unchanged
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ echo "#{card.key}"
  }
}

review :: proc(chat: claude.Session) {
  r := chat <- "list the risks in what you just wrote"
  if !r.ok { fail(r.error) }
}
"##;

/// A tree whose `daemon.afkd` is `src`, with `@test/kanban`, `@test/scribe` and
/// `@test/plain` installed.
fn tree(src: &str) -> (tempfile::TempDir, Vec<InstalledPlugin>) {
    let dir = config_dir(&[("daemon.afkd", src)]);
    let installed = vec![
        provider(dir.path(), "@test/kanban"),
        provider(dir.path(), "@test/scribe"),
        provider(dir.path(), "@test/plain"),
    ];
    (dir, installed)
}

/// What `body` reports, as the statements of a slot over agents `coder` (claude) and
/// `reviewer` (codex), beside `procs`.
#[track_caller]
fn assert_slot(procs: &str, body: &str, expected: &str) {
    let src = format!(
        r##"import "core"; import "core:schedule"; import "vendor:claude"; import "vendor:codex"

coder :: agent(claude) {{ model "opus" }}
reviewer :: agent(codex) {{ model "gpt-5.1-codex" }}
{procs}
site :: service(manual) {{
  on_run(run: core.Run) {{
{body}
  }}
}}
"##
    );
    let (dir, installed) = tree(&src);
    assert_typecheck(dir.path(), &installed, &[], expected);
}

fn coder() -> Expr {
    Expr::Def(DefRef {
        kind: DefKind::Agent,
        identity: "coder".into(),
    })
}

#[test]
fn the_cards_example_validates_and_a_send_on_a_session_is_a_send() {
    let (dir, installed) = tree(EXAMPLE);
    assert_typecheck(dir.path(), &installed, &[], "");
    let program = build_ir(dir.path(), &installed, &[]).expect("the example lowers");
    let [review] = program.procs.as_slice() else {
        panic!("one proc: {:?}", program.procs);
    };
    let StmtKind::Let { name, value } = &review.code.body.stmts[0].kind else {
        panic!("a let: {:?}", review.code.body.stmts[0]);
    };
    assert_eq!(name, "r");
    let Expr::Send { agent, .. } = value else {
        panic!("a send: {value:?}");
    };
    assert_eq!(**agent, Expr::Local("chat".into()));
}

#[test]
fn session_open_lowers_to_the_vendor_packages_proc_under_any_import_name() {
    for (import, name) in [("", "claude"), (" as claude_agent", "claude_agent")] {
        let src = format!(
            r##"import "vendor:claude"{import}

coder :: agent(claude_agent) {{ model "opus" }}

notes :: proc() -> {name}.Session {{
  return {name}.session_open(coder, "notes — メモ ✓")
}}
"##
        )
        .replace("agent(claude_agent)", &format!("agent({name})"));
        let (dir, installed) = tree(&src);
        assert_typecheck(dir.path(), &installed, &[], "");
        let program = build_ir(dir.path(), &installed, &[]).expect("it lowers");
        let StmtKind::Return(values) = &program.procs[0].code.body.stmts[0].kind else {
            panic!("a return: {:?}", program.procs[0]);
        };
        assert_eq!(
            values.as_slice(),
            [Expr::Call {
                callee: Callee::Std {
                    ns: Some("claude"),
                    name: "session_open",
                },
                args: vec![
                    Arg {
                        name: None,
                        value: coder(),
                    },
                    Arg {
                        name: None,
                        value: Expr::Value(Value::Str("notes — メモ ✓".into())),
                    },
                ],
            }],
            "{import}"
        );
    }
}

#[test]
fn a_session_is_a_handle_passed_returned_and_stored() {
    assert_slot(
        r##"
Pair :: struct {
  chat: claude.Session,
  label: string,
}

open :: proc(a: claude.Agent, key: string) -> claude.Session {
  return claude.session_open(a, key)
}

critique :: proc(s: codex.Session) -> codex.Reply {
  return s <- `
    Review the diff — 差分を確認.
    Line two.
    `
}
"##,
        r##"    chat := claude.session_open(coder)
    keyed := open(coder, "card-#{run.id}")
    both := [chat, keyed]
    by_name := { first: chat, second: keyed }
    pair := Pair{ chat: chat, label: "naïve" }
    maybe: claude.Session? = nil
    maybe = chat
    r := pair.chat <- "plan"
    s := by_name.first ?? chat
    t := both[1] <- "again"
    u := critique(codex.session_open(reviewer, "review"))
    same := chat == keyed && both[0] != chat
    $ echo "#{r.cost} #{r.session} #{t.turns} #{u.session} #{same} #{pair.label}"
    _ = s <- "and once more""##,
        "",
    );
}

#[test]
fn a_session_does_not_interpolate_has_no_fields_and_is_not_discarded() {
    assert_slot(
        "",
        r##"    chat := claude.session_open(coder)
    $ echo "#{chat}"
    $ echo "#{chat.text}"
    claude.session_open(coder, "notes")"##,
        r##"daemon.afkd:9:15: error: cannot interpolate a claude.Session
    $ echo "#{chat}"
              ^^^^
  hint: #{…} takes a string, int, duration or bool
daemon.afkd:10:20: error: claude.Session has no field "text"
    $ echo "#{chat.text}"
                   ^^^^
  hint: a field is read off a struct, a handle, a map or an afkd value
daemon.afkd:11:5: warning: the claude.Session that claude.session_open returns is never used
    claude.session_open(coder, "notes")
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use it, as in a condition or an assignment, or drop it with _ = claude.session_open(…)
"##,
    );
}

#[test]
fn a_nil_key_is_a_left_out_one() {
    // `key: string? = nil` (§9.5): `nil`, written or passed on from a `string?`, loads as
    // a left-out key does.
    assert_slot(
        r##"
open_with :: proc(key: string? = nil) -> claude.Session {
  return claude.session_open(coder, key)
}
"##,
        r##"    fresh := claude.session_open(coder)
    none := claude.session_open(coder, nil)
    passed := open_with()
    keyed := open_with("card — カード #{run.id}")
    $ echo "#{fresh == none} #{passed == keyed}""##,
        "",
    );
}

#[test]
fn the_first_argument_is_an_agent_of_the_packages_kind() {
    assert_slot(
        "",
        r##"    a := claude.session_open(reviewer)
    b := codex.session_open(coder, "key")
    c := claude.session_open("coder")
    d := claude.session_open(coder, 3)
    e := claude.session_open()
    $ echo "#{a == a} #{b == b} #{c == c} #{d == d} #{e == e}""##,
        r##"daemon.afkd:8:30: error: expected claude.Agent, found codex.Agent
    a := claude.session_open(reviewer)
                             ^^^^^^^^
  note: parameter agent of claude.session_open takes a claude.Agent
daemon.afkd:9:29: error: expected codex.Agent, found claude.Agent
    b := codex.session_open(coder, "key")
                            ^^^^^
  note: parameter agent of codex.session_open takes a codex.Agent
daemon.afkd:10:30: error: expected claude.Agent, found string
    c := claude.session_open("coder")
                             ^^^^^^^
  note: parameter agent of claude.session_open takes a claude.Agent
daemon.afkd:11:37: error: expected string?, found int
    d := claude.session_open(coder, 3)
                                    ^
  note: parameter key of claude.session_open takes a string?
daemon.afkd:12:10: error: missing argument agent of claude.session_open
    e := claude.session_open()
         ^^^^^^^^^^^^^^^^^^^^^
"##,
    );
}

#[test]
fn a_misspelt_session_name_points_at_the_package() {
    assert_slot(
        "\nask :: proc(s: claude.Sesion) { }\n",
        r##"    a := claude.sesion_open(coder)
    b := claude.session_open
    c := claude.Session
    d := claude
    e := claude.history"##,
        r##"daemon.afkd:6:16: error: unknown type "claude.Sesion"
ask :: proc(s: claude.Sesion) { }
               ^^^^^^^^^^^^^
  hint: did you mean "claude.Session"?
daemon.afkd:13:10: error: std package claude is not a value
    d := claude
         ^^^^^^
  hint: claude declares only agent kind claude, types, such as claude.Agent, and the proc claude.session_open
daemon.afkd:10:17: error: std package claude has no value "sesion_open"
    a := claude.sesion_open(coder)
                ^^^^^^^^^^^
  hint: did you mean "claude.session_open"?
daemon.afkd:11:10: error: claude.session_open is a function
    b := claude.session_open
         ^^^^^^^^^^^^^^^^^^^
  hint: call it: claude.session_open(…)
daemon.afkd:12:10: error: claude.Session is a type, not a value
    c := claude.Session
         ^^^^^^^^^^^^^^
  hint: write it where a type goes, as in p: claude.Session
daemon.afkd:14:17: error: std package claude has no value "history"
    e := claude.history
                ^^^^^^^
  hint: claude declares only agent kind claude, types, such as claude.Agent, and the proc claude.session_open
"##,
    );
}

#[test]
fn only_an_agent_or_a_session_is_sent_to() {
    assert_slot(
        "",
        r##"    maybe: claude.Session? = nil
    maybe <- "plan"
    "notes" <- "plan""##,
        r##"daemon.afkd:9:5: error: only an agent or a session can be sent to, found claude.Session?
    maybe <- "plan"
    ^^^^^
  hint: maybe may be nil: check it first with if maybe != nil { … }, or give a fallback: maybe ?? …
daemon.afkd:10:5: error: only an agent or a session can be sent to, found string
    "notes" <- "plan"
    ^^^^^^^
  hint: send to an agent definition: <agent> <- prompt
"##,
    );
}

#[test]
fn a_plugin_worker_kind_has_no_sessions() {
    let (dir, installed) = tree(
        r##"import "core"; import "core:schedule"; import "vendor:claude"
import "@test/scribe"; import "@test/kanban"; import "@test/plain"

writer :: agent(scribe) { model "scribe-2" }
quick :: agent(kanban.fast) { }

site :: service(manual) {
  on_run(run: core.Run) {
    a := scribe.session_open(writer)
    b := kanban.session_open(quick, "card ✓")
    c := claude.session_open(writer)
    plain.session_open()
  }
}
"##,
    );
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"daemon.afkd:9:10: error: plugin scribe has no sessions
    a := scribe.session_open(writer)
         ^^^^^^^^^^^^^^^^^^^
  note: its worker kinds deep and scribe declare no session support
  hint: send to the agent itself: <agent> <- prompt, which its session setting governs
daemon.afkd:10:10: error: plugin kanban has no sessions
    b := kanban.session_open(quick, "card ✓")
         ^^^^^^^^^^^^^^^^^^^
  note: its worker kind fast declares no session support
  hint: send to the agent itself: <agent> <- prompt, which its session setting governs
daemon.afkd:11:30: error: expected claude.Agent, found scribe.Agent
    c := claude.session_open(writer)
                             ^^^^^^
  note: parameter agent of claude.session_open takes a claude.Agent
daemon.afkd:12:11: error: plugin plain has no action "session_open"
    plain.session_open()
          ^^^^^^^^^^^^
  hint: plugin @test/plain declares no actions
"##,
    );
}
