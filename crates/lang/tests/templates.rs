//! Template expansion over real config trees (lang-v2 §4.4, §3.6): the spec's example,
//! nested and range `for`s, lazy expansion, and every §18.2 "Templating" check as the
//! full §18.1 text.

mod support;

use afkd_lang::{resolve, DeclValue, TopName};
use support::{assert_check, assert_text, config_dir, env_of, load_dir, values, with_env};

/// §4.4's example verbatim, plus the `develop` service it runs.
const SPEC_EXAMPLE: &str = r#"import "core"; import "core:daemon"; import "core:env"; import "core:schedule"; import "core:webhook"
REPOS :: {
  blog: env.HOOK_BLOG,
  api:  env.HOOK_API,
}

for repo, hook in REPOS {
  hooks[repo] :: service(webhook) {
    secret hook
    on_run(run: core.Run, request: webhook.Request) { daemon.run(develop) }
  }
}

develop :: service(manual) {
  on_run(run: core.Run) {
    $ make deploy
  }
}
"#;

const HOOKS: [(&str, &str); 2] = [("HOOK_BLOG", "blog-secret"), ("HOOK_API", "api-secret")];

#[test]
fn the_spec_example_expands_to_hooks_blog_and_hooks_api() {
    let dir = config_dir(&[("daemon.afkd", SPEC_EXAMPLE)]);
    assert_check(dir.path(), &[], &HOOKS, "");
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&HOOKS);
    let resolved = resolve(&program, &with_env(&[], &env));
    let TopName::Group(hooks) = &resolved.packages["main"].names["hooks"] else {
        panic!("hooks is not templated");
    };
    assert_eq!(hooks.keys().collect::<Vec<_>>(), ["api", "blog"]);
    let blog = &hooks["blog"];
    assert_eq!(blog.identity, "hooks.blog");
    assert_eq!(hooks["api"].identity, "hooks.api");
    let bindings: Vec<String> = blog
        .bindings
        .iter()
        .map(|(name, value)| format!("{name} = {value}"))
        .collect();
    assert_eq!(bindings, [r#"repo = "blog""#, r#"hook = "blog-secret""#]);
    assert!(matches!(blog.decl.value, DeclValue::Def(_)));

    // In another package the identities carry the package (§3.6).
    let dir = config_dir(&[
        ("daemon.afkd", "\nimport \"web\"\n"),
        ("web/hooks.afkd", SPEC_EXAMPLE),
    ]);
    assert_check(dir.path(), &[], &HOOKS, "");
    let program = load_dir(dir.path(), &[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert_text(
        &values(&resolved, "web"),
        r#"REPOS [web.REPOS] = { api: "api-secret", blog: "blog-secret" }
develop [web.develop] = -
hooks[api] [web.hooks.api] (repo = "api", hook = "api-secret") = -
hooks[blog] [web.hooks.blog] (repo = "blog", hook = "blog-secret") = -
"#,
    );

    // An unset variable the map reads is the one error: the `for` over the failed map
    // expands nothing and reports nothing more.
    assert_check(
        dir.path(),
        &[],
        &HOOKS[..1],
        r#"web/hooks.afkd:4:9: error: environment variable HOOK_API is not set
  api:  env.HOOK_API,
        ^^^^^^^^^^^^
  hint: set it in the daemon's environment, or give a default: env.HOOK_API ?? "…"
"#,
    );
}

#[test]
fn nested_for_ranges_and_lazy_expansion() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

SITES :: {
  blog: { hosts: { eu: 1, us: 2 } },
  shop: { hosts: { ap: 3 } },
}
for site, s in SITES {
  for host, n in s.hosts {
    PORTS["#{site}-#{host}"] :: 8000 + n
  }
}

for i in 0..<3 {
  COPIES[i] :: "copy #{i} of 3"
}
SECOND :: COPIES.1
THIRD  :: COPIES[2]

// `BLOG` reads an expansion of `URLS`, whose `for` comes later in the file.
BLOG :: URLS.blog
for u in [ BLOG ] {
  mirrors[u] :: queue
}
for r in [ "blog", "api" ] {
  URLS[r]  :: "https://#{r}.example"
  ALIAS[r] :: URLS.api
}
"##,
    )]);
    assert_check(dir.path(), &[], &[], "");
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert_text(
        &values(&resolved, "main"),
        r#"ALIAS[api] [ALIAS.api] (r = "api") = "https://api.example"
ALIAS[blog] [ALIAS.blog] (r = "blog") = "https://api.example"
BLOG [BLOG] = "https://blog.example"
COPIES[0] [COPIES.0] (i = 0) = "copy 0 of 3"
COPIES[1] [COPIES.1] (i = 1) = "copy 1 of 3"
COPIES[2] [COPIES.2] (i = 2) = "copy 2 of 3"
PORTS[blog-eu] [PORTS.blog-eu] (site = "blog", s = { hosts: { eu: 1, us: 2 } }, host = "eu", n = 1) = 8001
PORTS[blog-us] [PORTS.blog-us] (site = "blog", s = { hosts: { eu: 1, us: 2 } }, host = "us", n = 2) = 8002
PORTS[shop-ap] [PORTS.shop-ap] (site = "shop", s = { hosts: { ap: 3 } }, host = "ap", n = 3) = 8003
SECOND [SECOND] = "copy 1 of 3"
SITES [SITES] = { blog: { hosts: { eu: 1, us: 2 } }, shop: { hosts: { ap: 3 } } }
THIRD [THIRD] = "copy 2 of 3"
URLS[api] [URLS.api] (r = "api") = "https://api.example"
URLS[blog] [URLS.blog] (r = "blog") = "https://blog.example"
mirrors[https://blog.example] [mirrors.https://blog.example] (u = "https://blog.example") = -
"#,
    );
}

#[test]
fn iterating_a_non_constant() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "vendor:claude"

builder :: agent(claude) { }
NAME    :: "abc"
for r in builder { a[r] :: queue }
for r in len([ 1 ]) { b[r] :: queue }
for r in run.id { c[r] :: queue }
for r in NAME { d[r] :: queue }
for r in 0..<run.turns { e[r] :: queue }
for i, j in 0..<3 { f[i] :: queue }
for r in [ run.id ] { g[r] :: queue }
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:5:10: error: a template for iterates a value known at load
for r in builder { a[r] :: queue }
         ^^^^^^^
  note: this is agent "builder"
  hint: iterate a constant list, map or range
daemon.afkd:6:10: error: a template for iterates a value known at load
for r in len([ 1 ]) { b[r] :: queue }
         ^^^^^^^^^^
  note: this is a call
  hint: iterate a constant list, map or range
daemon.afkd:7:10: error: unknown name "run"
for r in run.id { c[r] :: queue }
         ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:8:10: error: a template for iterates a value known at load
for r in NAME { d[r] :: queue }
         ^^^^
  note: this is a string
  hint: iterate a constant list, map or range
daemon.afkd:9:14: error: unknown name "run"
for r in 0..<run.turns { e[r] :: queue }
             ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
daemon.afkd:10:8: error: a range binds one name
for i, j in 0..<3 { f[i] :: queue }
       ^
  hint: bind one name: for i in …
daemon.afkd:11:12: error: unknown name "run"
for r in [ run.id ] { g[r] :: queue }
           ^^^
  hint: settings and constants are read at load, before any run; commands see the run's scratch dir as $AFKD_SCRATCH_DIR
"#,
    );
}

#[test]
fn un_indexed_and_misplaced_names() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

for repo in [ "blog" ] {
  plain :: queue
  lanes[[ repo ]] :: queue
  for _ in [ 1 ] {
    inner :: queue
  }
}
top["x"] :: queue
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:3: error: a template for declares only indexed names
  plain :: queue
  ^^^^^
  hint: write plain[repo] :: …
daemon.afkd:5:9: error: the index of lanes[…] must be a string or an int
  lanes[[ repo ]] :: queue
        ^^^^^^^^
  note: it is [ "blog" ]
  hint: index it with a string or an int, such as the for's variable
daemon.afkd:7:5: error: a template for declares only indexed names
    inner :: queue
    ^^^^^
  hint: write inner[repo] :: …
daemon.afkd:10:1: error: an indexed name is declared only inside a template for
top["x"] :: queue
^^^^^^^^
  hint: drop the [index], or declare it inside a `for key in …`
"#,
    );
}

#[test]
fn colliding_expansions() {
    let dir = config_dir(&[
        ("daemon.afkd", "\nimport \"apps\"\n"),
        (
            "apps/a.afkd",
            r##"

for r in [ "blog", "blog" ] { dup[r] :: queue }
for k, v in { a: "x", b: "x" } { by_value[v] :: queue }
for r in [ "Blog", "blog" ] { case[r] :: queue }
for r in [ "日本" ] { lanes[r] :: queue }
"##,
        ),
        (
            "apps/b.afkd",
            "\n\nfor r in [ \"日本\" ] { lanes[r] :: queue }\n",
        ),
    ]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"apps/a.afkd:3:31: error: apps.dup.blog is declared twice
for r in [ "blog", "blog" ] { dup[r] :: queue }
                              ^^^^^^
  note: first when r = "blog" (apps/a.afkd:3)
  note: again when r = "blog"
  hint: make each expansion's index distinct
apps/a.afkd:4:34: error: apps.by_value.x is declared twice
for k, v in { a: "x", b: "x" } { by_value[v] :: queue }
                                 ^^^^^^^^^^^
  note: first when k = "a", v = "x" (apps/a.afkd:4)
  note: again when k = "b", v = "x"
  hint: make each expansion's index distinct
apps/a.afkd:5:31: error: apps.case.blog and apps.case.Blog differ only in case
for r in [ "Blog", "blog" ] { case[r] :: queue }
                              ^^^^^^^
  note: first when r = "Blog" (apps/a.afkd:5)
  note: again when r = "blog"
  hint: make the indexes differ by more than case
apps/b.afkd:3:21: error: apps.lanes.日本 is declared twice
for r in [ "日本" ] { lanes[r] :: queue }
                      ^^^^^^^^
  note: first when r = "日本" (apps/a.afkd:6)
  note: again when r = "日本"
  hint: make each expansion's index distinct
"#,
    );
}

#[test]
fn template_binds_follow_the_name_rules() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

REPO :: "/srv"
for REPO in [ "a" ] { a[REPO] :: queue }
for run in [ "a" ] { b[run] :: queue }
for r in [ "a" ] {
  for r in [ "b" ] { c[r] :: queue }
}
for r in [ "a" ] {
  d[r] :: proc() {
    r = "x"
    r := "y"
  }
}
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:5: error: loop variable "REPO" is not lower_snake
for REPO in [ "a" ] { a[REPO] :: queue }
    ^^^^
  hint: rename it to "repo"
daemon.afkd:4:5: error: "REPO" is already declared
for REPO in [ "a" ] { a[REPO] :: queue }
    ^^^^
  note: the top-level REPO is here (daemon.afkd:3)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:7:7: error: "r" is already declared
  for r in [ "b" ] { c[r] :: queue }
      ^
  note: the loop variable r is here (daemon.afkd:6)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
daemon.afkd:11:5: error: cannot assign to loop variable "r"
    r = "x"
    ^
  hint: copy it into a local with :=
daemon.afkd:12:5: error: "r" is already declared
    r := "y"
    ^
  note: the loop variable r is here (daemon.afkd:9)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
"#,
    );
}

#[test]
fn a_for_iterates_a_bounded_number_of_items() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

for i in 0..<9223372036854775807 { huge[i] :: queue }
for a in 0..<100 {
  for b in 0..<100 { grid["#{a}-#{b}"] :: queue }
}
for i in 0..<10_000 { FULL[i] :: i * 2 }
for i in 5..<0 { none[i] :: queue }

// What reads a `for` past the bound reports nothing more.
FIRST :: huge.0
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:3:10: error: a template for iterates at most 10000 items
for i in 0..<9223372036854775807 { huge[i] :: queue }
         ^^^^^^^^^^^^^^^^^^^^^^^
  note: this range has 9223372036854775807 items
  hint: split it into several fors, or iterate fewer items
daemon.afkd:5:12: error: a template for iterates at most 10000 items
  for b in 0..<100 { grid["#{a}-#{b}"] :: queue }
           ^^^^^^^
  note: this range has 100 items
  note: the for around it has iterated 10000 items already
  hint: split it into several fors, or iterate fewer items
"##,
    );
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let names = &resolved.packages["main"].names;
    let group = |name: &str| match &names[name] {
        TopName::Group(expansions) => expansions,
        TopName::Decl(_) => panic!("{name} is not templated"),
    };
    assert!(group("huge").is_empty());
    assert!(group("grid").is_empty());
    assert!(group("none").is_empty());
    let full = group("FULL");
    assert_eq!(full.len(), 10_000);
    let last = &full["9999"];
    assert_eq!(last.identity, "FULL.9999");
    assert_eq!(
        last.value.as_ref().map(ToString::to_string).as_deref(),
        Some("19998")
    );
}

#[test]
fn names_in_a_body_that_expands_to_nothing_still_resolve() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"

REPOS :: { }
for repo, hook in REPOS {
  hooks[repo] :: service(webhok) { secret hook }
  URLS[repo]  :: `
    https://日本.example/#{repp} — docs
  `
}
for r in [ ] {
  X[nope] :: 1
  for s in missing { y[s] :: queue }
}
// Expanded twice, reported once.
for r in [ "a", "b" ] { Z[r] :: typo }
"##,
    )]);
    assert_check(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:5:26: error: unknown service kind "webhok"
  hooks[repo] :: service(webhok) { secret hook }
                         ^^^^^^
  hint: did you mean "webhook"?
daemon.afkd:7:26: error: unknown name "repp"
    https://日本.example/#{repp} — docs
                           ^^^^
  hint: did you mean "repo" (daemon.afkd:4)?
daemon.afkd:11:5: error: unknown name "nope"
  X[nope] :: 1
    ^^^^
daemon.afkd:12:12: error: unknown name "missing"
  for s in missing { y[s] :: queue }
           ^^^^^^^
daemon.afkd:15:33: error: unknown name "typo"
for r in [ "a", "b" ] { Z[r] :: typo }
                                ^^^^
"#,
    );
}
