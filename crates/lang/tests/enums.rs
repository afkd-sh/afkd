//! User enums (lang-v2 §5.2): `Name :: enum { member, … }`, values written `.member`
//! where the type is known and `Name.member` anywhere, `lower_snake` members, `==` and
//! `!=` only, interpolation as the member's name, map keys and list items, and no
//! conversion to or from `string`. afkd's and plugins' enums are written `.word` in code
//! and bare in settings. A set of strings is not a type. Each load error is a golden of
//! the full §18.1 text a user reads.

mod support;

use afkd_lang::ir::{Arg, Callee, Expr, StmtKind};
use afkd_lang::{format, resolve, Value};
use support::{
    assert_typecheck, build_ir, config_dir, env_of, load_dir, provider, values, with_env,
};

/// The main file of a tree whose package `apps` holds the files under test, and the
/// kanban plugin its services use.
const MAIN: (&str, &str) = ("daemon.afkd", "\nimport \"apps\"\n");

/// Package `shared`, whose enum another package names as `shared.Stage`.
const SHARED: (&str, &str) = (
    "shared/stage.afkd",
    r#"

// How far a rollout has gone.
Stage :: enum { canary, stable }

roll :: proc(stage: Stage) -> bool {
  return stage == .stable
}
"#,
);

const CARD: &str = r##"import "core"
import "shared"
import "@test/kanban"

// Where a build ships.
Target :: enum { staging, production }

// The locales a release is cut for, 日本語 first.
Locale :: enum {
  ja_jp, // 日本語
  en_gb,
  pt_br,
}

Release :: struct { target: Target, locale: Locale }

FIRST :: Release{ target: .staging, locale: Locale.ja_jp }
PROD  :: Target.production

PORTS :: { staging: 8080, production: 443 }

ship :: proc(target: Target) {
  if target == .production {
    $ ./deploy --prod
  }
  $ ./deploy --target #{target} --label "出荷 — #{target}"
}

ship_all :: proc(targets: list[Target], ~locale: Locale = .ja_jp) {
  for target in targets {
    if .staging != target {
      ship(target)
    }
  }
}

pick :: proc(urgent: bool) -> Target {
  if urgent {
    return .production
  }
  return .staging
}

develop :: service(kanban) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"

  on_claim(card: kanban.Card) {
    ship(.staging)
    t := Target.production
    $ echo shipped to #{t}
    _ = kanban.move_to(card, "Review — 着地", at=.bottom)
    ship_all([ .staging, .production ], locale=.pt_br)
    mixed := [ Target.staging, .production ]
    x := pick(false)
    x = .production
    release := Release{ target: x, locale: .en_gb }
    if release.target == FIRST.target || release == FIRST {
      $ echo same
    }
    counts := { staging: 1, production: 2 }
    if has_key(counts, t) {
      $ echo #{counts[t] ?? 0} on #{PORTS[t] ?? 0}
    }
    if contains(mixed, .staging) && !contains(mixed, x) {
      $ echo listed
    }
    counts[t] = 3
    delete_key(counts, t)
    label := "#{t}"
    $ echo #{label} #{len(mixed)} #{PROD}
    if shared.roll(.canary) && shared.Stage.stable != .canary {
      $ echo rolled
    }
  }

  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}
"##;

#[test]
fn the_cards_example_checks_clean_and_formats_as_written() {
    let dir = config_dir(&[MAIN, ("apps/ship.afkd", CARD), SHARED]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(dir.path(), &installed, &[], "");
    assert_eq!(format(CARD).as_deref(), Ok(CARD));
    assert_eq!(
        format(SHARED.1.trim_start()).as_deref(),
        Ok(SHARED.1.trim_start())
    );

    // A value known at load is its member's name.
    let program = load_dir(dir.path(), &installed);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&installed, &env));
    let consts: Vec<String> = values(&resolved, "apps")
        .lines()
        .filter(|line| line.starts_with(['F', 'P']))
        .map(String::from)
        .collect();
    assert_eq!(
        consts,
        [
            r#"FIRST [apps.FIRST] = apps.Release{ locale: "ja_jp", target: "staging" }"#,
            r#"PORTS [apps.PORTS] = { production: 443, staging: 8080 }"#,
            r#"PROD [apps.PROD] = "production""#,
        ]
    );
}

#[test]
fn an_enum_value_lowers_to_its_members_name() {
    let dir = config_dir(&[MAIN, ("apps/ship.afkd", CARD), SHARED]);
    let installed = [provider(dir.path(), "@test/kanban")];
    let program = build_ir(dir.path(), &installed, &[]).unwrap_or_else(|errors| panic!("{errors}"));
    let develop = program
        .services
        .iter()
        .find(|s| s.origin.identity == "apps.develop")
        .expect("the develop service");
    let Some(afkd_lang::ir::SettingValue::Code(code)) = develop.settings.get("on_claim") else {
        panic!("on_claim is a code slot");
    };
    let text = |s: &str| Expr::Value(Value::Str(s.into()));
    let StmtKind::Expr(Expr::Call { args, .. }) = &code.body.stmts[0].kind else {
        panic!("ship(.staging) is a call");
    };
    assert_eq!(
        args,
        &[Arg {
            name: None,
            value: text("staging")
        }]
    );
    let StmtKind::Let { value, .. } = &code.body.stmts[1].kind else {
        panic!("t := Target.production");
    };
    assert_eq!(value, &text("production"));
    let StmtKind::Discard(Expr::Call { callee, args }) = &code.body.stmts[3].kind else {
        panic!("kanban.move_to is a call");
    };
    assert!(matches!(callee, Callee::Plugin { action, .. } if action == "move_to"));
    assert_eq!(
        args.last(),
        Some(&Arg {
            name: Some("at".into()),
            value: text("bottom"),
        })
    );
}

#[test]
fn misuses_are_errors_with_hints() {
    let dir = config_dir(&[
        MAIN,
        (
            "apps/misuse.afkd",
            r##"import "core"; import "vendor:claude"
import "shared"
import "@test/kanban"

Target :: enum { staging, production }
Method :: enum { get, POST }
Http :: enum { get, post }
Empty :: enum { }
Twice :: enum { a, b, a }
Cased :: enum { draft, Draft }

ship :: proc(target: Target) {
  $ ./deploy #{target}
}

label :: proc(text: string) {
  $ echo #{text}
}

coder :: agent(claude) {
  effort .high
  model  "opus"
}

legacy :: proc(target: "staging" | "production") -> "ok" | "no — いいえ" {
  return "ok"
}

develop :: service(kanban) {
  board     "https://kanban.example/b/1"
  api_key   "k"
  token     "t"
  pick_from "Up for Grabs"

  on_claim(card: kanban.Card) {
    ship("staging")
    ship(.stagng)
    m := Http.get
    m = .POST
    x := .staging
    y := .get
    t := Target.production
    if t == "production" {
      $ echo prod
    }
    late := t < .staging
    mixed := t == Http.post
    label(t)
    v := Target
    built := Target{}
    gone := Target.canary
    far := shared.Stage.canry
    kanban.move_to(card, "Review — 査読", at=top)
    kanban.move_to(card, "Review — 査読", at=.middle)
    Target = t
  }

  on_run(run: core.Run, card: kanban.Card) {
    $ make
  }
}
"##,
        ),
        SHARED,
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r##"apps/misuse.afkd:8:10: error: an enum declares at least one member
Empty :: enum { }
         ^^^^^^^^
  hint: write its members: `Name :: enum { a, b }`
apps/misuse.afkd:25:24: error: a type is not a set of strings
legacy :: proc(target: "staging" | "production") -> "ok" | "no — いいえ" {
                       ^^^^^^^^^^^^^^^^^^^^^^^^
  hint: declare an enum and name it here: `Target :: enum { staging, production }`
apps/misuse.afkd:25:53: error: a type is not a set of strings
legacy :: proc(target: "staging" | "production") -> "ok" | "no — いいえ" {
                                                    ^^^^^^^^^^^^^^^^^^^^
  hint: declare an enum and name it here: `Legacy :: enum { ok, no }`
apps/misuse.afkd:6:23: error: enum member "POST" is not lower_snake
Method :: enum { get, POST }
                      ^^^^
  hint: rename it to "post"
apps/misuse.afkd:9:23: error: member "a" is declared twice
Twice :: enum { a, b, a }
                      ^
  note: the first is here (apps/misuse.afkd:9)
  hint: delete one
apps/misuse.afkd:10:24: error: "Draft" and "draft" differ only in case
Cased :: enum { draft, Draft }
                       ^^^^^
  note: "draft" is declared here (apps/misuse.afkd:10)
  hint: names are case-sensitive but must not differ only in case; rename one
apps/misuse.afkd:55:5: error: cannot assign to enum "Target"
    Target = t
    ^^^^^^
  hint: an enum is a type
apps/misuse.afkd:21:10: error: .high is written bare in a setting
  effort .high
         ^^^^^
  hint: write effort high
apps/misuse.afkd:36:10: error: expected Target, found string
    ship("staging")
         ^^^^^^^^^
  note: parameter target of ship is declared here (apps/misuse.afkd:12)
  hint: write .staging
apps/misuse.afkd:37:11: error: Target has no member "stagng"
    ship(.stagng)
          ^^^^^^
  hint: did you mean .staging?
apps/misuse.afkd:39:10: error: Http has no member "POST"
    m = .POST
         ^^^^
  hint: did you mean .post?
apps/misuse.afkd:40:10: error: cannot tell which enum .staging belongs to
    x := .staging
         ^^^^^^^^
  hint: write it in full: Target.staging
apps/misuse.afkd:41:10: error: cannot tell which enum .get belongs to
    y := .get
         ^^^^
  hint: write it in full, as in Http.get or Method.get
apps/misuse.afkd:43:8: error: cannot compare Target with string
    if t == "production" {
       ^^^^^^^^^^^^^^^^^
  hint: write .production
apps/misuse.afkd:46:13: error: cannot order Target
    late := t < .staging
            ^^^^^^^^^^^^
  hint: enum values are not ordered: compare them with == or !=
apps/misuse.afkd:47:14: error: cannot compare Target with Http
    mixed := t == Http.post
             ^^^^^^^^^^^^^^
  hint: compare values of one type
apps/misuse.afkd:48:11: error: expected string, found Target
    label(t)
          ^
  note: parameter text of label is declared here (apps/misuse.afkd:16)
  note: "t" is a Target, declared here (apps/misuse.afkd:42)
  hint: interpolate it: "#{t}"
apps/misuse.afkd:49:10: error: enum "Target" is a type, not a value
    v := Target
         ^^^^^^
  hint: write one of its members: Target.staging
apps/misuse.afkd:50:14: error: a Target cannot be built from a literal
    built := Target{}
             ^^^^^^^^
  hint: an enum value is Name.member, or .member where its type is known
apps/misuse.afkd:51:20: error: Target has no member "canary"
    gone := Target.canary
                   ^^^^^^
  hint: its members are Target.staging and Target.production
apps/misuse.afkd:52:25: error: Stage has no member "canry"
    far := shared.Stage.canry
                        ^^^^^
  hint: did you mean shared.Stage.canary?
apps/misuse.afkd:53:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "Review — 査読", at=top)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
apps/misuse.afkd:53:44: error: unknown name "top"
    kanban.move_to(card, "Review — 査読", at=top)
                                             ^^^
  note: an enum value is written with a leading dot
  hint: write .top
apps/misuse.afkd:54:5: warning: the kanban.Error? that kanban.move_to returns is never used
    kanban.move_to(card, "Review — 査読", at=.middle)
    ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := kanban.move_to(…) then if err != nil { fail(err.message) }, or drop it with _ = kanban.move_to(…)
apps/misuse.afkd:54:45: error: enum { top, bottom } has no member "middle"
    kanban.move_to(card, "Review — 査読", at=.middle)
                                              ^^^^^^
  hint: its members are .top and .bottom
"##,
    );
}
