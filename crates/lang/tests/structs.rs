//! User structs (reference §2.5): how a declaration and a literal parse, and
//! the values a struct constant folds to. Whether a program's structs check (every field
//! required unless it has a default or is a `T?`, `==` by fields, no interpolation of a
//! whole struct) is the
//! conformance cases in `tests/conformance/types/`.

use afkd_lang::resolve;

use crate::support::{
    assert_text, config_dir, env_of, load_dir, parse_diagnostics, tree, values, with_env,
};

/// The case `a_struct_literal_builds_a_value`, whose constants the values below are.
const LITERALS: [(&str, &str); 2] = [
    (
        "daemon.afk",
        include_str!("conformance/types/a_struct_literal_builds_a_value/daemon.afk"),
    ),
    (
        "shared/remote.afk",
        include_str!("conformance/types/a_struct_literal_builds_a_value/shared/remote.afk"),
    ),
];

#[test]
fn a_struct_declaration_parses() {
    let src = r"Repo :: struct {
  path:   str,
  branch: str,
  checks: list[str],
}

Stage :: enum { Canary, Stable }

Job :: struct { repo: shared.Repo, tags: map[str, str], stage: Stage }
";
    assert_text(&parse_diagnostics(src), "");
    assert_text(
        &tree(src),
        r"Repo :: struct { path: str, branch: str, checks: list[str] }
Stage :: enum { Canary, Stable }
Job :: struct { repo: shared.Repo, tags: map[str, str], stage: Stage }
",
    );
}

#[test]
fn a_struct_literal_builds_a_value() {
    // `Name{` on the literal's line is a literal, so a condition needs no
    // parentheses around one, and `if ok {` is still a block.
    let src = r#"X :: Repo{ path: "/srv", branch: MASTER, checks: [ "cargo test" ] }
Y :: shared.Remote{
  name: "日本",
  url:  "https://git.example/日本.git",
}
p :: proc(ok: bool, repo: Repo, repos: list[Repo]) {
  if ok {
    $ echo yes
  }
  if repo == Repo{ path: "/srv", branch: "main", checks: [ ] } {
    $ echo same
  }
  for r in [ Repo{ path: "/a", branch: "b", checks: [ ] } ] {
    $ echo #{r.path}
  }
  empty := Repo{}
  spaced := Repo {
    path: "/srv/spaced",
    branch: "main",
    checks: [ ],
  }
}
"#;
    assert_text(&parse_diagnostics(src), "");
    assert_text(
        &tree(src),
        r#"X :: Repo{path: "/srv", branch: MASTER, checks: ["cargo test"]}
Y :: shared.Remote{name: "日本", url: "https://git.example/日本.git"}
p :: proc(ok: bool, repo: Repo, repos: list[Repo])
  if ok
    $ echo yes
  if (repo == Repo{path: "/srv", branch: "main", checks: []})
    $ echo same
  for r in [Repo{path: "/a", branch: "b", checks: []}]
    $ echo #{r.path}
  empty := Repo{}
  spaced := Repo{path: "/srv/spaced", branch: "main", checks: []}
"#,
    );

    let dir = config_dir(&LITERALS);
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    assert_text(
        &values(&resolved, "main"),
        r#"AFKD_REPO [AFKD_REPO] = Repo{ branch: "master", checks: [ "cargo test" ], path: "/srv/日本/afkd" }
CHECK [CHECK] = "cargo test"
MASTER [MASTER] = "master"
MIRROR [MIRROR] = "/srv/mirror \"β\""
ORIGIN [ORIGIN] = shared.Remote{ name: "origin", url: "https://git.example/master" }
PATH [PATH] = "/srv/日本/afkd"
REPOS [REPOS] = [ Repo{ branch: "master", checks: [ "cargo test" ], path: "/srv/日本/afkd" }, Repo{ branch: "main", checks: [ ], path: "/srv/mirror \"β\"" } ]
Repo [Repo] = -
SAME [SAME] = true
site [site] = -
"#,
    );
}

#[test]
fn a_bare_name_fills_its_field() {
    // A name after the `{` of a type-like name opens a literal, so a field may be written
    // alone first; after a value, or a constant's all-capital name, the `{` is a block's, and
    // after `::` a setting line keeps it a settings body.
    let src = r#"X :: Check{ name, ok: true, log }
Y :: shared.Repo{ path }
SITE :: Target {
  host "日本"
}
p :: proc(name: str, ok: bool, log: str, n: int, paths: list[str]) {
  c := Check{ log, name, ok: false }
  spaced := Check {
    ok,
    log: "café — カフェ",
    name,
  }
  if ok { stop() }
  if n == MAX { stop() }
  for path in paths { stop() }
  if c == Check{ name, ok, log } { stop() }
}
"#;
    assert_text(&parse_diagnostics(src), "");
    assert_text(
        &tree(src),
        r#"X :: Check{name, ok: true, log}
Y :: shared.Repo{path}
SITE :: Target
  host "日本"
p :: proc(name: str, ok: bool, log: str, n: int, paths: list[str])
  c := Check{log, name, ok: false}
  spaced := Check{ok, log: "café — カフェ", name}
  if ok
    stop()
  if (n == MAX)
    stop()
  for path in paths
    stop()
  if (c == Check{name, ok, log})
    stop()
"#,
    );
}
