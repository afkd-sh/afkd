//! The canonical printer (`afkd_lang::format`, `afk fmt`): every v2 file
//! in the repo prints to a fixed point that reparses to the same tree, and a
//! before/after golden for each rule of the style.

use std::fs;
use std::path::Path;

use afkd_lang::{
    fmt_markers, format, format_settings, Diagnostic, FormatError, Label, LabelKind, Lint,
    Severity, SourceFile,
};

use crate::support::{self, config_dir, tree, typecheck, v2_files};

/// The main file of a tree whose package `apps` holds the files under test.
const MAIN: (&str, &str) = ("daemon.afk", "\nimport \"apps\"\n");

/// Asserts `before` formats to `after`, and `after` to itself.
#[track_caller]
fn assert_format(before: &str, after: &str) {
    assert_eq!(
        format(before, support::agents()).as_deref(),
        Ok(after),
        "formatting {before:?}"
    );
    assert_eq!(
        format(after, support::agents()).as_deref(),
        Ok(after),
        "formatting {after:?}"
    );
}

/// [`assert_format`], and the two parse to the same tree, every string's value
/// included.
#[track_caller]
fn assert_format_keeps_values(before: &str, after: &str) {
    assert_format(before, after);
    assert_eq!(tree(before), tree(after), "the tree of {before:?}");
}

/// [`assert_format`] for a settings file.
#[track_caller]
fn assert_settings_format(before: &str, after: &str) {
    assert_eq!(
        format_settings(before, support::agents()).as_deref(),
        Ok(after),
        "formatting {before:?}"
    );
    assert_eq!(
        format_settings(after, support::agents()).as_deref(),
        Ok(after),
        "formatting {after:?}"
    );
}

// --- Every file in the repo ----------------------------------------------------------

#[test]
fn every_v2_file_prints_to_a_fixed_point_and_reparses_equal() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let name = |path: &Path| {
        let rel = path.strip_prefix(&root).unwrap();
        rel.to_string_lossy().replace('\\', "/")
    };
    let mut files = Vec::new();
    v2_files(&root, &mut files);
    let found: Vec<String> = files.iter().map(|path| name(path)).collect();
    for expected in [
        "crates/app/assets/default-config.afk",
        "crates/lang/tests/fixtures/selfdev/selfdev/selfdev.afk",
        "crates/cli/tests/fixtures/v2/tools/tools.afk",
    ] {
        assert!(
            found.iter().any(|f| f == expected),
            "{expected} not in {found:?}"
        );
    }
    for (path, name) in files.iter().zip(&found) {
        let src = fs::read_to_string(path).unwrap();
        let out = format(&src, support::agents()).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(
            format(&out, support::agents()).as_ref(),
            Ok(&out),
            "{name} is a fixed point"
        );
        assert_eq!(tree(&out), tree(&src), "{name} reparses to its tree");
    }
}

/// The repo keeps itself formatted: every v2 file is already what `afk fmt` would write, so a
/// file edited out of style fails here rather than drifting until the next sweep.
#[test]
fn every_v2_file_in_the_repo_is_formatted() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut packages = Vec::new();
    v2_files(&root, &mut packages);
    assert!(packages.len() > 50, "the walk found the repo's files");
    let unformatted: Vec<String> = packages
        .iter()
        .filter(|path| {
            let src = fs::read_to_string(path).unwrap();
            format(&src, support::agents()).as_ref() != Ok(&src)
        })
        .map(|path| {
            let rel = path.strip_prefix(&root).unwrap();
            rel.to_string_lossy().into_owned()
        })
        .collect();
    assert!(
        unformatted.is_empty(),
        "{} file(s) are not formatted; run: afk fmt {}",
        unformatted.len(),
        unformatted.join(" ")
    );
}

/// The conformance cases, the spec's examples and the manuals' `afk` fences, which `afk fmt`
/// does not hold to its style, still write a proc's last value without `return`: no `return`
/// there is one fmt drops. A case or fence that does not parse is read all the same.
#[test]
fn no_case_or_spec_fence_ends_a_proc_on_a_return_fmt_drops() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut sources = Vec::new();
    let mut dirs = vec![root.join("crates/lang/tests/conformance")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|ext| ext == "afk") {
                let rel = path.strip_prefix(&root).unwrap().to_string_lossy();
                sources.push((
                    rel.replace('\\', "/"),
                    0,
                    fs::read_to_string(&path).unwrap(),
                ));
            }
        }
    }
    assert!(sources.len() > 500, "the walk found the cases");
    // Each fenced block of the spec, each `afk` one of a manual, and each `afk` or `conf` one
    // of the pages that show configs, with the line of the page it starts on.
    for page in [
        "docs/lang-v2.md",
        "docs/cli.md",
        "docs/language/guide.md",
        "docs/language/overview.md",
        "docs/language/reference.md",
        "README.md",
        "llms.txt",
        "docs/configuration.md",
        "docs/concepts.md",
        "docs/plugins.md",
        "docs/getting-started.md",
        "docs/glossary.md",
    ] {
        let text = fs::read_to_string(root.join(page)).unwrap();
        let shows_configs = !page.starts_with("docs/language/")
            && !matches!(page, "docs/lang-v2.md" | "docs/cli.md");
        let opens = |line: &str| {
            let info = line.trim_start().strip_prefix("```");
            info.is_some_and(|info| {
                page == "docs/lang-v2.md" || info == "afk" || (shows_configs && info == "conf")
            })
        };
        let mut fence: Option<(usize, String)> = None;
        for (i, line) in text.lines().enumerate() {
            match fence.take() {
                None if opens(line) => fence = Some((i + 1, String::new())),
                None => {}
                Some((start, block)) if line.trim_start().starts_with("```") => {
                    sources.push((page.to_owned(), start, block));
                }
                Some((start, mut block)) => {
                    block.push_str(line);
                    block.push('\n');
                    fence = Some((start, block));
                }
            }
        }
    }
    let mut found = Vec::new();
    for (path, first, src) in &sources {
        for span in afkd_lang::droppable_returns(src) {
            let before = &src[..span.start];
            let line = first + before.matches('\n').count() + 1;
            let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            found.push(format!("{path}:{line}:{col}"));
        }
    }
    found.sort();
    assert!(
        found.is_empty(),
        "{} return(s) that end a proc's body; write the value alone:\n{}",
        found.len(),
        found.join("\n")
    );
}

// --- Layout --------------------------------------------------------------------------

#[test]
fn fmt_keeps_a_type_argument_as_written() {
    // A type in a call's brackets (§3.7) prints as the type it is, and an expression that
    // spells one prints as the expression, either way a type once more when read again.
    let before = "import \"std:json\" as j\n\nmain :: proc(args: list[str]) {\n  \
                  a := j.decode[ list[ Row? ] ](args[0])\n  \
                  b := j.decode[map[ str,int ]](args[0])\n  \
                  c := j.decode[shared.Repo](args[0])\n  \
                  d := j.decode[( Row )?](args[0])\n}\n";
    let after = "import \"std:json\" as j\n\nmain :: proc(args: list[str]) {\n  \
                 a := j.decode[list[Row?]](args[0])\n  \
                 b := j.decode[map[str, int]](args[0])\n  \
                 c := j.decode[shared.Repo](args[0])\n  \
                 d := j.decode[Row?](args[0])\n}\n";
    assert_format(before, after);
    let tree = tree(after);
    for ty in ["[<type list[Row?]>]", "[<type Row?>]"] {
        assert!(tree.contains(ty), "{ty} in {tree}");
    }
}

#[test]
fn fmt_keeps_a_structs_type_parameters_and_its_types_as_written() {
    // A struct's type parameters print in brackets on its name, its types in a type's
    // brackets and in a literal's before its fields (§5.8), reading the same once more.
    let before = "Pair[ A,B ] :: struct { first: A, second: B }\n\n\
                  Bag[T] :: struct { items: list[ T ] }\n\n\
                  go :: proc(p: Pair[ int,str ]) -> int {\n  b := Bag[ int ]{ items: [ ] }\n  \
                  p.first + len(b.items)\n}\n";
    let after = "Pair[A, B] :: struct { first: A, second: B }\n\n\
                 Bag[T] :: struct { items: list[T] }\n\n\
                 go :: proc(p: Pair[int, str]) -> int {\n  b := Bag[int]{ items: [] }\n  \
                 p.first + len(b.items)\n}\n";
    assert_format(before, after);
}

#[test]
fn fmt_keeps_type_parameters_and_a_calls_types_as_written() {
    // A proc's type parameters print in brackets on its name (§8.7), and a call's types in
    // its brackets, several ones among them, reading as types once more.
    let before = "pair[ A,B ] :: proc(a: A, b: B) -> B,A {\n  return b, a\n}\n\n\
                  first[T] :: proc(xs: list[ T ]) -> T? {\n  for x in xs {\n    return x\n  }\n  \
                  nil\n}\n\n\
                  go :: proc() -> int {\n  n, word := pair[ str,int ](\"夜間\", 1)\n  \
                  n + (first[ int ]([ 1 ]) ?? 0)\n}\n";
    let after = "pair[A, B] :: proc(a: A, b: B) -> B, A {\n  return b, a\n}\n\n\
                 first[T] :: proc(xs: list[T]) -> T? {\n  for x in xs {\n    return x\n  }\n  \
                 nil\n}\n\n\
                 go :: proc() -> int {\n  n, word := pair[str, int](\"夜間\", 1)\n  \
                 n + (first[int]([1]) ?? 0)\n}\n";
    assert_format(before, after);
    let tree = tree(after);
    for shown in [
        "pair[A, B] :: proc",
        "first[T] :: proc",
        "[<types str, int>]",
    ] {
        assert!(tree.contains(shown), "{shown} in {tree}");
    }
}

#[test]
fn a_proc_written_inline_prints_as_a_declared_proc_does() {
    // A block that spans lines, with a comment and unicode text, keeps its lines, and the call
    // that holds it takes one argument to a line, as it does for any argument that spans lines;
    // its header is spaced as a declared proc's.
    let before = "go :: proc(words: list[str], min: int) -> list[str] {
list.filter(words,   proc(n:str)->bool {
      // 長さを見る — the length check
  len(n) > min   // 日本語 ✓
})
}
";
    let after = "go :: proc(words: list[str], min: int) -> list[str] {
  words
    |> list.filter(
      proc(n: str) -> bool {
        // 長さを見る — the length check
        len(n) > min // 日本語 ✓
      },
    )
}
";
    assert_format_keeps_values(before, after);
    // One that is written on a line stays on it, whatever the spacing of its header.
    assert_format_keeps_values(
        "go :: proc(xs: list[str]) -> list[int] {\n  list.map(xs,proc( n )  {len(n)})\n}\n",
        "go :: proc(xs: list[str]) -> list[int] {\n  xs |> list.map(proc(n) { len(n) })\n}\n",
    );
    // A `return` that ends one of one written return type is dropped as a declared proc's is;
    // one with none written keeps it.
    assert_format(
        "go :: proc() {\n  f := proc(n: str) -> str { return n }\n  g := proc(n) { return n }\n}\n",
        "go :: proc() {\n  f := proc(n: str) -> str { n }\n  g := proc(n) { return n }\n}\n",
    );
}

#[test]
fn indent_is_two_spaces() {
    let before = "builder :: claude.agent(\n\tmodel=\"opus\",\n\tskills=[ \"review\" ],\n)

sync :: proc(run: afkd.Run) {
    if run.ok {
        git.fetch(\"origin\", \"master\")
    }
    for repo in REPOS {
\tbuild(repo)
    }
}
";
    let after = r#"builder :: claude.agent(model="opus", skills=["review"])

sync :: proc(run: afkd.Run) {
  if run.ok {
    git.fetch("origin", "master")
  }
  for repo in REPOS {
    build(repo)
  }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn blank_lines_cap_at_one_and_none_at_block_edges() {
    let before = "

RETRIES :: 3

TIMEOUT :: 4h
nightly :: proc() {

  fetch()

  build()

}
heavy :: queue {

  capacity 2

  // a spare for hotfixes

}

";
    let after = "RETRIES :: 3

TIMEOUT :: 4h

nightly :: proc() {
  fetch()

  build()
}

heavy :: queue {
  capacity 2

  // a spare for hotfixes
}
";
    assert_format_keeps_values(before, after);
    assert_format("RETRIES :: 3", "RETRIES :: 3\n");
    assert_format("RETRIES :: 3\n\n\n", "RETRIES :: 3\n");
    assert_format("", "");
}

#[test]
fn a_slot_naming_a_proc_stays_on_one_line_lined_up() {
    let before = r#"import "afkd"; import "svc:manual"; import "deploy"

ship :: service(manual) {
  work_dir "/srv/app"
  on_run build
}

site :: service(manual) {
  work_dir "/srv/アプリ — 日本"
  on_start proc() {
    $ echo "予熱 ✓"
  }
  on_run deploy.build
  jail work_jail
  on_stop warm_down
}
"#;
    let after = r#"import "afkd"
import "svc:manual"

import "deploy"

ship :: service(manual) {
  work_dir "/srv/app"
  on_run   build
}

site :: service(manual) {
  work_dir "/srv/アプリ — 日本"

  on_start proc() {
    $ echo "予熱 ✓"
  }

  on_run  deploy.build
  jail    work_jail
  on_stop warm_down
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn slots_get_one_blank_line_between_them_and_after_the_settings() {
    let back_to_back = r#"REPO :: "/srv/リポジトリ"

nightly :: service(daily) {
  at "02:30"
  work_dir REPO
  description "夜間ビルド 🌙"
  on_start proc() { fs.make_dir("cache", parents=true) }
  on_run proc(run: afkd.Run) {
    ship(run)
  }
  on_stop proc() { fs.remove_dir("cache", recursive=true, force=true) }
}

develop :: service(kanban) {
  on_claim proc(card: kanban.Card) {
    kanban.move_to(card, "In Progress", at=Top)
  }
  // back for review: 再確認 ✅
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    kanban.comment(card, "landed in #{outcome.duration} 🚀")
  }
  pick_from "Up for Grabs"
  min_age 1m

  max_attempts 2
  on_run proc(run: afkd.Run, card: kanban.Card) { ship(run) }
}
"#;
    let spread_out = r#"REPO :: "/srv/リポジトリ"

nightly :: service(daily) {
  at "02:30"
  work_dir REPO
  description "夜間ビルド 🌙"

  on_start proc() { fs.make_dir("cache", parents=true) }

  on_run proc(run: afkd.Run) {
    ship(run)
  }

  on_stop proc() { fs.remove_dir("cache", recursive=true, force=true) }
}

develop :: service(kanban) {
  on_claim proc(card: kanban.Card) {
    kanban.move_to(card, "In Progress", at=Top)
  }

  // back for review: 再確認 ✅
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    kanban.comment(card, "landed in #{outcome.duration} 🚀")
  }

  pick_from "Up for Grabs"
  min_age 1m

  max_attempts 2

  on_run proc(run: afkd.Run, card: kanban.Card) { ship(run) }
}
"#;
    let after = r#"REPO :: "/srv/リポジトリ"

nightly :: service(daily) {
  at          "02:30"
  work_dir    REPO
  description "夜間ビルド 🌙"

  on_start proc() { fs.make_dir("cache", parents=true) }

  on_run proc(run: afkd.Run) {
    ship(run)
  }

  on_stop proc() { fs.remove_dir("cache", recursive=true, force=true) }
}

develop :: service(kanban) {
  on_claim proc(card: kanban.Card) {
    kanban.move_to(card, "In Progress", at=Top)
  }

  // back for review: 再確認 ✅
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    kanban.comment(card, "landed in #{outcome.duration} 🚀")
  }

  pick_from "Up for Grabs"
  min_age   1m

  max_attempts 2

  on_run proc(run: afkd.Run, card: kanban.Card) { ship(run) }
}
"#;
    assert_format_keeps_values(back_to_back, after);
    assert_format_keeps_values(spread_out, after);
}

/// Asserts `before` formats to `after`, keeping its values, and `after` reads as the file
/// described by `description`, as `before` did.
#[track_caller]
fn assert_format_keeps_description(before: &str, after: &str, description: &str) {
    assert_format_keeps_values(before, after);
    for src in [before, after] {
        let parsed = afkd_lang::parse(src, support::agents());
        assert_eq!(
            parsed.file.description.as_deref(),
            Some(description),
            "the description of {src:?}"
        );
    }
}

#[test]
fn a_files_description_stays_at_the_top_with_one_blank_line_after_it() {
    let description = "Daily jobs, 日本 ✓.\nA second line of text here.";
    let block = "/// Daily jobs, 日本 ✓.\n/// A second line of text here.\n";

    // Two blank lines after the block, and imports in two sections with no blank line
    // between them.
    let before = format!("{block}\n\nimport \"std:fs\"\nimport \"apps\"\n\nA :: 1\n");
    let after = format!("{block}\nimport \"std:fs\"\n\nimport \"apps\"\n\nA :: 1\n");
    assert_format_keeps_description(&before, &after, description);

    // A `//` header comment after the blank line stays below it.
    let before = format!("{block}\n\n\n// the imports\nimport \"std:fs\"\n\nA :: 1\n");
    let after = format!("{block}\n// the imports\nimport \"std:fs\"\n\nA :: 1\n");
    assert_format_keeps_description(&before, &after, description);

    // No imports.
    let before = format!("{block}\n\n\nA :: 1\n");
    let after = format!("{block}\nA :: 1\n");
    assert_format_keeps_description(&before, &after, description);
    let before = format!("{block}\n\n/// A is one.\nA :: 1\n");
    let after = format!("{block}\n/// A is one.\nA :: 1\n");
    assert_format_keeps_description(&before, &after, description);
}

#[test]
fn a_procs_description_is_formatted_as_it_is_written() {
    // A wrapped item, a colon lined up by hand, `name: text` with no space before the colon,
    // a deeper `Default:` line and wide text: `afk fmt` neither moves a colon nor wraps a
    // line, so the file comes back byte for byte.
    let src = "\
/// Fetches a page over HTTP — 日本 ✓, however ｗｉｄｅ this summary line is and how long it goes on.
/// A second summary line.
///
/// Parameters:
///   url: The address to fetch.
///   timeout   : How long to wait for an answer, in seconds, before giving up,
///               and 日本 ✓ besides.
///               Default: 30 when nil.
///   retries:How many times to try again.
///
/// Returns the page's body.
fetch :: proc(url: str, timeout: int?, ~retries := 1) -> result[str, str] {
  _ = timeout
  _ = retries
  Ok(url)
}

/// Posts a comment on the card.
///
/// Parameters:
///   card : The card to comment on.
///   text : The comment, in markdown.
comment :: proc(card: str, text: str) {
  $ echo \"#{card}: #{text}\"
}

holder :: proc() {
  /// Reads a line.
  ///
  /// Parameters:
  ///   line :   The line,
  ///      however it wraps.
  ///
  /// Returns it.
  read :: proc(line: str) -> str {
    line
  }
  _ = read(\"x\")
}
";
    assert_format(src, src);
}

#[test]
fn a_block_or_body_value_keeps_the_authors_spacing() {
    let before = r#"svc :: service(interval) {
  every 1h
  env { }
  keys { global { quit "ctrl-q" } }
  queue heavy
}
"#;
    let after = r#"svc :: service(interval) {
  every 1h
  env {}
  keys { global { quit "ctrl-q" } }
  queue heavy
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn an_empty_block_body_or_map_prints_as_empty_braces() {
    // Written `{ }` or `{` and `}` on separate lines, each comes out `{}`.
    let after = r"svc :: service(manual) {
  env {}
}

run :: proc(r: result[int, str]) {
  match r {
    Ok(_) => {}
    Err(_) => {}
  }
  if r == r {} else {}
  counts: map[str, int] = {}
}
";
    for before in [
        r"svc :: service(manual) {
  env { }
}

run :: proc(r: result[int, str]) {
  match r {
    Ok(_) => { }
    Err(_) => { }
  }
  if r == r { } else { }
  counts: map[str, int] = { }
}
",
        r"svc :: service(manual) {
  env {
  }
}

run :: proc(r: result[int, str]) {
  match r {
    Ok(_) => {
    }
    Err(_) => {

    }
  }
  if r == r {
  } else {
  }
  counts: map[str, int] = {
  }
}
",
    ] {
        assert_format_keeps_values(before, after);
    }
}

#[test]
fn empty_braces_format_to_themselves() {
    let text = r"svc :: service(manual) {
  env {}
}

run :: proc(r: result[int, str]) {
  match r {
    Ok(_) => {}
    Err(_) => {}
  }
  if r == r {} else {}
  counts: map[str, int] = {}
}
";
    assert_format_keeps_values(text, text);
}

#[test]
fn an_empty_declaration_is_refused_not_printed() {
    // A struct or enum declares at least one field or member, so `afk fmt`
    // never reaches the printer's empty form for one: it reports the load error.
    for text in [
        "Empty :: struct {}\n",
        "Empty :: struct { }\n",
        "Empty :: struct {\n}\n",
        "Empty :: enum {}\n",
        "Empty :: enum { }\n",
    ] {
        let Err(FormatError::Syntax(diagnostics)) = format(text, support::agents()) else {
            panic!("an empty declaration formats: {text:?}");
        };
        assert_ne!(diagnostics, Vec::<Diagnostic>::new(), "{text:?}");
    }
}

#[test]
fn braces_with_something_in_them_keep_their_layout() {
    let text = r#"run :: proc(r: result[int, str]) {
  match r {
    Ok(_) => { fail("one") }
    Err(_) => {
      fail("two")
      fail("three")
    }
  }
  counts: map[str, int] = { a: 1 }
}
"#;
    assert_format_keeps_values(text, text);
}

#[test]
fn different_kinds_get_one_blank_line_same_kind_keeps_the_authors() {
    let before = r#"MODEL :: "opus"
builder :: claude.agent(model=MODEL)
critic :: claude.agent(model=MODEL)

fixer :: codex.agent(model=MODEL)
HOOKS :: "/srv/日本/hooks"
// one build an hour
build :: service(interval) { every 1h }
"#;
    let after = r#"MODEL :: "opus"

builder :: claude.agent(model=MODEL)
critic  :: claude.agent(model=MODEL)

fixer :: codex.agent(model=MODEL)

HOOKS :: "/srv/日本/hooks"

// one build an hour
build :: service(interval) { every 1h }
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_test_block_prints_like_a_proc_and_keeps_its_comments_and_its_name() {
    // The name prints as written, unicode and escapes included; the body's comments and blank
    // lines are kept to one between statements and none at the edges; a test sits a blank
    // line from a proc and a constant, as a proc does.
    let before = "// 検査\nhelper :: proc() -> int {\n  1\n}\ntest   \"rejects a full stop — 日本 \\\"x\\\"\"   {\n\n  x := helper() // one\n  /* two */\n  _ = x\n\n\n  // last\n}\n\n\ntest \"b\" { }\nLIMIT :: 72\n";
    let after = "// 検査\nhelper :: proc() -> int {\n  1\n}\n\ntest \"rejects a full stop — 日本 \\\"x\\\"\" {\n  x := helper() // one\n  /* two */\n  _ = x\n\n  // last\n}\n\ntest \"b\" {}\n\nLIMIT :: 72\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn imports_lay_out_plugins_before_packages_keeping_header_alias_and_trailing_comment() {
    let before = r#"// release.afk - ships a tagged build.

import "@acme/kanban" as kanban
// shared helpers: git and the toolchain
import "shared" as common
import "@acme/chat"
import "lib" // vendored
RELEASE :: "v1.2.0"
"#;
    let after = r#"// release.afk - ships a tagged build.

import "@acme/chat"
import "@acme/kanban" as kanban

import "lib" // vendored
// shared helpers: git and the toolchain
import "shared" as common

RELEASE :: "v1.2.0"
"#;
    assert_format(before, after);
}

#[test]
fn std_imports_sort_first_then_plugins_then_packages_a_blank_line_apart() {
    // A std import keeps its `as`; `afkd` sorts before `std:fs` and that before
    // `svc:webhook`, as their paths do, and two imports on one line split onto their own.
    let before = r#"import "@acme/kanban"; import "shared"
import "svc:webhook" as hook
import "lib/日本" // vendored
import "std:fs" as std_fs
import "afkd"
RELEASE :: "v1.2.0"
"#;
    let after = r#"import "afkd"
import "std:fs" as std_fs
import "svc:webhook" as hook

import "@acme/kanban"

import "lib/日本" // vendored
import "shared"

RELEASE :: "v1.2.0"
"#;
    assert_format(before, after);
}

/// The imports of a file with every section, as `afk fmt` lays them out, from any order.
const SECTIONS_AFTER: &str = r#"import "afkd"
import "ai:claude"
import "std:env"
import "std:git"

import "@afkd/linear"

import "shop_fsm"
"#;

#[test]
fn imports_come_out_in_sections_from_any_order_and_any_blank_lines() {
    let lines = [
        r#"import "shop_fsm""#,
        r#"import "std:git""#,
        r#"import "@afkd/linear""#,
        r#"import "afkd""#,
        r#"import "ai:claude""#,
        r#"import "std:env""#,
    ];
    let mut orders: Vec<Vec<&str>> = vec![lines.to_vec()];
    let mut reversed = lines.to_vec();
    reversed.reverse();
    orders.push(reversed);
    for by in 1..lines.len() {
        let mut rotated = lines.to_vec();
        rotated.rotate_left(by);
        orders.push(rotated);
    }
    // `afkd` last.
    let mut last = lines.to_vec();
    let at = last.iter().position(|line| *line == r#"import "afkd""#);
    let runtime = last.remove(at.expect("the runtime import is there"));
    last.push(runtime);
    orders.push(last);

    for order in orders {
        for gap in ["\n", "\n\n", "\n\n\n\n"] {
            let before = format!("{}{gap}DONE :: 1\n", order.join(gap));
            let after = format!("{SECTIONS_AFTER}\nDONE :: 1\n");
            assert_format(&before, &after);
        }
    }
}

#[test]
fn std_imports_alone_are_one_run_with_afkd_first_and_no_blank_line() {
    let before = r#"import "svc:webhook"

import "std:fs" as std_fs

import "ai:claude"

import "afkd"
DONE :: 1
"#;
    let after = r#"import "afkd"
import "ai:claude"
import "std:fs" as std_fs
import "svc:webhook"

DONE :: 1
"#;
    assert_format(before, after);
}

#[test]
fn an_empty_section_adds_no_blank_line() {
    assert_format(
        "import \"shared\"\nimport \"std:env\"\nDONE :: 1\n",
        "import \"std:env\"\n\nimport \"shared\"\n\nDONE :: 1\n",
    );
    assert_format(
        "import \"shared\"\nimport \"@acme/chat\"\nDONE :: 1\n",
        "import \"@acme/chat\"\n\nimport \"shared\"\n\nDONE :: 1\n",
    );
    assert_format(
        "import \"@acme/chat\"\nimport \"std:env\"\nDONE :: 1\n",
        "import \"std:env\"\n\nimport \"@acme/chat\"\n\nDONE :: 1\n",
    );
}

#[test]
fn a_header_stays_on_top_and_a_comment_moves_with_its_import_below_the_sections_blank_line() {
    // The comment above `shared` follows the header's blank line, so it is the import's
    // own: it moves with `shared`, which sorts after `std:git`, and the sections' blank
    // line sits above it, below the header's.
    let before = r#"// release.afk — 日本の出荷
// ships a tagged build

// 共有のヘルパー
import "shared" // 共有
import "std:git"
DONE :: 1
"#;
    let after = r#"// release.afk — 日本の出荷
// ships a tagged build

import "std:git"

// 共有のヘルパー
import "shared" // 共有

DONE :: 1
"#;
    assert_format(before, after);
}

#[test]
fn blank_lines_inside_a_section_go_even_around_an_imports_comments() {
    let before = r#"import "std:fs"
// 一つ目

// 二つ目

import "std:git" // 最後
import "std:env"
DONE :: 1
"#;
    let after = r#"import "std:env"
import "std:fs"
// 一つ目
// 二つ目
import "std:git" // 最後

DONE :: 1
"#;
    assert_format(before, after);
}

// --- Alignment -----------------------------------------------------------------------

#[test]
fn settings_values_align_in_a_run() {
    let before = "work_jail :: jail {
  network []
  read_only \"/srv/リポジトリ\"
  memory \"8G\"
}
";
    let after = "work_jail :: jail {
  network   []
  read_only \"/srv/リポジトリ\"
  memory    \"8G\"
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_jitter_range_prints_lo_tilde_hi() {
    // §2.6: the spaces around `~` drop, and the aligned run keeps its column.
    let before = "import \"svc:interval\"

brownout :: service(interval) {
  every 4m ~ 7m
  run_missed true
}
";
    let after = "import \"svc:interval\"

brownout :: service(interval) {
  every      4m~7m
  run_missed true
}
";
    assert_format_keeps_values(before, after);
    assert_settings_format(
        "every 1m ~ 3m\nmax_attempts 3\n",
        "every        1m~3m\nmax_attempts 3\n",
    );
}

#[test]
fn compound_durations_print_as_written() {
    // §2.6: a part may exceed the next unit up, and fmt leaves each literal as written.
    let before = "import \"svc:interval\"

X :: 1h90m + 1h30m + 90m

brownout :: service(interval) {
  every 4m30s ~ 7m
  timeout 2d12h
}
";
    let after = "import \"svc:interval\"

X :: 1h90m + 1h30m + 90m

brownout :: service(interval) {
  every   4m30s~7m
  timeout 2d12h
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn proc_types_print_in_every_position_and_redundant_parentheses_drop() {
    // `?` binds to the nearest type, so only an optional proc that returns something
    // keeps its parentheses (§5.1), even one returning an optional, `(proc() -> bool?)?`;
    // every other pair changes nothing and is dropped. A parameter's `~` and `= _` stay.
    assert_format_keeps_values(
        r#"Steps :: struct {
  run: proc(dir: str) -> bool,
  hooks: list[(proc(name: str))],
  retry: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool,
}

nightly :: proc(step: proc(cmd:str, tries:int=_, ~pause:duration=_, ~via: str) -> bool) {
  _ = step("cargo test — テスト", via="mail")
}

make :: proc() -> proc(x: int) -> bool {
  lint
}

pair :: proc() -> str, proc(dir: str) -> bool {
  return "テスト", lint
}

maybe :: proc(a: (proc() -> bool)?, b: proc() -> bool?, c: (proc())?, e: proc() -> (bool)?, g: (proc() -> bool?)?) -> (proc() -> bool)? {
  x: (int) = 1
  names: list[(str)] = [ "日本 🦀" ]
  by_key: map[str, proc() -> int] = { }
  f: proc(x: int) -> proc() -> bool = make
  nil
}
"#,
        r#"Steps :: struct {
  run: proc(dir: str) -> bool,
  hooks: list[proc(name: str)],
  retry: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool,
}

nightly :: proc(step: proc(cmd: str, tries: int = _, ~pause: duration = _, ~via: str) -> bool) {
  _ = step("cargo test — テスト", via="mail")
}

make :: proc() -> proc(x: int) -> bool {
  lint
}

pair :: proc() -> str, proc(dir: str) -> bool {
  return "テスト", lint
}

maybe :: proc(
  a: (proc() -> bool)?,
  b: proc() -> bool?,
  c: proc()?,
  e: proc() -> bool?,
  g: (proc() -> bool?)?,
) -> (proc() -> bool)? {
  x: int = 1
  names: list[str] = ["日本 🦀"]
  by_key: map[str, proc() -> int] = {}
  f: proc(x: int) -> proc() -> bool = make
  nil
}
"#,
    );
}

#[test]
fn the_brackets_of_a_refused_agent_call_print_as_any_brackets_do() {
    // The checker refuses brackets on the call that makes an agent, an agent takes no reply
    // type (§9.3), but the printer formats what was written, so the file reads the same
    // after: the brackets hug the member and the type, as a list's do, with a redundant pair
    // of parentheses dropped; a call short enough for one line joins it.
    assert_format_keeps_values(
        r#"import "ai:claude"

Bad_File :: struct { path: str, reason: str, lines: map[str, int] }

finder :: claude.agent[list[Bad_File]](
  model="sonnet",
)
worst :: claude.agent[ (Bad_File?) ]()
plain :: claude.agent(model="opus — 日本")
"#,
        r#"import "ai:claude"

Bad_File :: struct { path: str, reason: str, lines: map[str, int] }

finder :: claude.agent[list[Bad_File]](model="sonnet")
worst  :: claude.agent[Bad_File?]()
plain  :: claude.agent(model="opus — 日本")
"#,
    );
}

#[test]
fn a_block_agent_prints_as_a_block() {
    // A block agent stays a block: one setting a line with the keys lined up as any body's, a
    // bare list kept bare, and no braces for no body. A block written as a local's value keeps
    // its `:=`, which the checker refuses.
    assert_format_keeps_values(
        r#"import "ai:claude"

critic :: agent(claude) {
  model "opus"
  effort High
  timeout 30m
  allow "Read", "Grep — 日本"
}
notes :: agent(claude) { model "sonnet" }
quick :: agent(claude)

go :: proc() -> str {
  writer := agent(claude) { model "haiku" }
  ok(ask writer("draft")) ?? ""
}
"#,
        r#"import "ai:claude"

critic :: agent(claude) {
  model   "opus"
  effort  High
  timeout 30m
  allow   "Read", "Grep — 日本"
}
notes :: agent(claude) { model "sonnet" }
quick :: agent(claude)

go :: proc() -> str {
  writer := agent(claude) { model "haiku" }
  ok(ask writer("draft")) ?? ""
}
"#,
    );
}

#[test]
fn a_refused_block_reply_type_prints_after_its_arrow() {
    // An agent takes no reply type (§9.3), and the checker refuses a block's `-> T`, but the
    // printer formats what was written: the type stays after the arrow.
    assert_format_keeps_values(
        r#"import "ai:claude"

Bad_File :: struct { path: str, reason: str }

critic :: agent(claude)->list[Bad_File] {
  model "opus — 日本"
}
"#,
        r#"import "ai:claude"

Bad_File :: struct { path: str, reason: str }

critic :: agent(claude) -> list[Bad_File] {
  model "opus — 日本"
}
"#,
    );
}

#[test]
fn an_agents_call_prints_as_any_call_does() {
    // A call that makes an agent prints as a call: on one line while it fits, else one
    // argument a line with a trailing comma, a comment above an argument kept above it.
    assert_format_keeps_values(
        r#"import "ai:claude"

quick :: claude.agent(
  model="haiku",
)
reviewer :: claude.agent(model="opus — 日本", timeout=20m, effort=High, permission_mode=Dont_Ask, allow=["Read", "Grep", "Bash(cargo test:*)"])
critic :: claude.agent(
  model="opus",
  // reads the diff, never writes it
  allow=["Read"], effort=Max,
)
"#,
        r#"import "ai:claude"

quick :: claude.agent(model="haiku")
reviewer :: claude.agent(
  model="opus — 日本",
  timeout=20m,
  effort=High,
  permission_mode=Dont_Ask,
  allow=["Read", "Grep", "Bash(cargo test:*)"],
)
critic :: claude.agent(
  model="opus",
  // reads the diff, never writes it
  allow=["Read"],
  effort=Max,
)
"#,
    );
}

#[test]
fn the_brackets_after_an_agent_type_print_as_any_types_do() {
    // An agent or session type takes no type in brackets (§9.3), and the checker refuses
    // them, but the printer formats what was written: the brackets hug the name and the
    // type, as a list's do, and a redundant pair of parentheses is dropped; a `?` after the
    // brackets needs none.
    assert_format_keeps_values(
        r#"import "ai:claude"; import "ai:codex"

Bad_File :: struct { path: str, reason: str, lines: map[str, int] }
Crew :: struct { finder: claude.Agent[ list[Bad_File] ], counts: list[codex.Reply[map[str, int]]] }

finder :: claude.agent[list[Bad_File]]()

review :: proc(a:claude.Agent [list[Bad_File]], b: claude.Agent[(list[Bad_File])?], s: ((codex.Session[int]))?, t: claude.Session[list[Bad_File]]?) -> claude.Agent[  list[Bad_File]] {
  r: claude.Reply[list[Bad_File] ] = a("find the invalid files — 日本 ✓")
  finder
}
"#,
        r#"import "ai:claude"
import "ai:codex"

Bad_File :: struct { path: str, reason: str, lines: map[str, int] }
Crew :: struct { finder: claude.Agent[list[Bad_File]], counts: list[codex.Reply[map[str, int]]] }

finder :: claude.agent[list[Bad_File]]()

review :: proc(
  a: claude.Agent[list[Bad_File]],
  b: claude.Agent[list[Bad_File]?],
  s: codex.Session[int]?,
  t: claude.Session[list[Bad_File]]?,
) -> claude.Agent[list[Bad_File]] {
  r: claude.Reply[list[Bad_File]] = a("find the invalid files — 日本 ✓")
  finder
}
"#,
    );
}

#[test]
fn a_jitter_range_written_with_to_is_refused() {
    // A range written `lo to hi` is an error on the range itself, whose hint writes it `lo~hi`.
    let src = "import \"svc:interval\"\n\nbrownout :: service(interval) {\n  every 4m to 7m\n}\n";
    let Err(FormatError::Syntax(diagnostics)) = format(src, support::agents()) else {
        panic!("a `to` range formats");
    };
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("one diagnostic, not {diagnostics:?}");
    };
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(
        diagnostic.message,
        "a jitter range is written lo~hi, not lo to hi"
    );
    assert_eq!(&src[diagnostic.span.start..diagnostic.span.end], "4m to 7m");
    assert_eq!(
        diagnostic.labels,
        [Label {
            kind: LabelKind::Hint,
            message: "write 4m~7m".into(),
            at: None,
        }]
    );
}

#[test]
fn a_slot_prints_as_a_proc() {
    // A slot is a setting whose value is a proc (reference §10.3): however it is spaced,
    // it prints `key proc(params) {`, its parameter list broken one to a line when it
    // runs past the width.
    assert_format_keeps_values(
        "go :: service(manual) {\n  on_run   proc( run : afkd.Run ){\n    $ echo 日本 🚀\n  }\n  on_start proc ( ) { fs.make_dir(\"キャッシュ\", parents=true) }\n}\n",
        "go :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 日本 🚀\n  }\n\n  on_start proc() { fs.make_dir(\"キャッシュ\", parents=true) }\n}\n",
    );
    assert_format_keeps_values(
        "cards :: service(kanban) {\n  on_done proc(_: afkd.Run, card: kanban.Card_With_A_Very_Long_Name_To_Break, outcome: afkd.Outcome) {\n    kanban.comment(card, \"landed ✓ — 着地\")\n  }\n}\n",
        "cards :: service(kanban) {\n  on_done proc(\n    _: afkd.Run,\n    card: kanban.Card_With_A_Very_Long_Name_To_Break,\n    outcome: afkd.Outcome,\n  ) {\n    kanban.comment(card, \"landed ✓ — 着地\")\n  }\n}\n",
    );
}

#[test]
fn an_old_form_slot_is_refused_not_rewritten() {
    // A slot written without its proc is an error (reference §10.3), and `afk fmt` leaves
    // the file as written rather than add the proc behind the author's back.
    let src = "go :: service(manual) {\n  // 毎晩 ✓\n  on_run(run: afkd.Run) {\n    $ echo 日本 🚀\n  }\n}\n";
    let Err(FormatError::Syntax(diagnostics)) = format(src, support::agents()) else {
        panic!("a slot without its proc formats");
    };
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("one diagnostic, not {diagnostics:?}");
    };
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(
        diagnostic.message,
        "slot \"on_run\" needs proc before its parameters"
    );
    assert!(afkd_lang::writes_a_slot_without_proc(diagnostic));
    assert_eq!(
        &src[diagnostic.span.start..diagnostic.span.end],
        "(run: afkd.Run)"
    );
    assert_eq!(
        diagnostic.labels,
        [Label {
            kind: LabelKind::Hint,
            message: "write on_run proc(run: afkd.Run) { … }".into(),
            at: None,
        }]
    );
}

#[test]
fn a_queue_written_with_slots_is_refused_not_rewritten() {
    // A queue's `slots N` is an unknown setting whose hint writes `capacity` (reference §9.1),
    // and `afk fmt` leaves the file as written rather than change the key behind the
    // author's back.
    let src = "// 共有 lane ✓\nheavy :: queue {\n  slots 2 // two at once\n}\n";
    let Err(FormatError::Syntax(diagnostics)) = format(src, support::agents()) else {
        panic!("a queue's `slots` formats");
    };
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("one diagnostic, not {diagnostics:?}");
    };
    assert_eq!(diagnostic.severity, Severity::Error);
    assert_eq!(diagnostic.message, "unknown setting \"slots\" for queue");
    assert_eq!(&src[diagnostic.span.start..diagnostic.span.end], "slots");
    assert_eq!(
        diagnostic.labels,
        [Label {
            kind: LabelKind::Hint,
            message: "write capacity".into(),
            at: None,
        }]
    );
    assert_format(
        "// 共有 lane ✓\nheavy :: queue {\n  capacity 2 // two at once\n}\n",
        "// 共有 lane ✓\nheavy :: queue {\n  capacity 2 // two at once\n}\n",
    );
}

#[test]
fn ok_and_err_called_as_a_value_print_as_written() {
    // `Ok(…)` and `Err(…)` are names called like any member's, and `afk fmt` prints them as
    // written, as it prints `Okk(…)`.
    for src in [
        "half :: proc(n: int) -> result[int, str] {\n  if n < 0 {\n    return Ok(0) // 半分 ✓\n  }\n  Ok(n / 2)\n}\n",
        "go :: proc() {\n  report(Err(\"失敗 — 日本\"), Ok(1))\n}\n",
        "Ok :: struct { lane: int }\n\nlane :: proc() -> result[int, str] {\n  Ok(1)\n}\n",
        "half :: proc(n: int) -> result[int, str] {\n  Okk(n / 2)\n}\n",
        "half :: proc(n: int) -> result[int, str] {\n  Ok(n / 2)\n}\n",
    ] {
        assert_format(src, src);
    }
    assert_eq!(
        format_settings("token Ok(\"x\")\n", support::agents()).as_deref(),
        Ok("token Ok(\"x\")\n")
    );
}

#[test]
fn constants_align_their_double_colon() {
    let before = r##"PROMPTS :: "docs/agents"
REPO :: "/home/user/Projects/webshop"
PNPM_STORE      ::      "/home/user/.pnpm-store"

HOOKS_DIR :: "#{REPO}/hooks"
LIMIT :: 3
"##;
    let after = r##"PROMPTS    :: "docs/agents"
REPO       :: "/home/user/Projects/webshop"
PNPM_STORE :: "/home/user/.pnpm-store"

HOOKS_DIR :: "#{REPO}/hooks"
LIMIT     :: 3
"##;
    assert_format_keeps_values(before, after);
}

#[test]
fn an_alias_keeps_its_line_and_aligns_with_the_constants_beside_it() {
    // An alias prints on one line however long, lines its `::` up with the aliases and
    // constants of its run, keeps its description above it, and takes a blank line before
    // a struct, as a constant does (§5.12).
    let before = r"/// One step of a check: a command, tried until it passes — 日本 ✓.
Step :: proc(cmd: str, tries: int = _, ~pause: duration = _, ~timeout: duration = _, ~retry_after: duration = _) -> (bool)
Paths    ::    list[str]
Owners :: map[str, str] ?
MAX :: 3
Check :: struct { name: str, step: Step }

run_all :: proc(checks: list[Check]) {
  Pair :: list[ int ]
  Pick :: proc(n: int) -> bool
  LIMIT :: 2
  $ echo #{len(checks)}
}
";
    let after = r"/// One step of a check: a command, tried until it passes — 日本 ✓.
Step   :: proc(cmd: str, tries: int = _, ~pause: duration = _, ~timeout: duration = _, ~retry_after: duration = _) -> bool
Paths  :: list[str]
Owners :: map[str, str]?
MAX    :: 3

Check :: struct { name: str, step: Step }

run_all :: proc(checks: list[Check]) {
  Pair  :: list[int]
  Pick  :: proc(n: int) -> bool
  LIMIT :: 2
  $ echo #{len(checks)}
}
";
    assert_format(before, after);
    assert!(
        after
            .lines()
            .nth(1)
            .is_some_and(|line| line.chars().count() > 100),
        "the proc-type alias is past the margin, so its one line is not a wrap's"
    );
}

#[test]
fn an_alias_with_type_parameters_aligns_past_its_brackets() {
    // An alias's type parameters print in brackets on its name, spaced as a list is, and
    // its run lines `::` up past them, the alias with none beside them too (§5.12).
    let before = "Slot[ T ] :: Box[T]\nSwap[A,B]  ::  Pair[B, A]\nInts :: Box[int]\n\n\
                  Box[T] :: struct { value: T }\n\nPair[A, B] :: struct { first: A, second: B }\n";
    let after = "Slot[T]    :: Box[T]\nSwap[A, B] :: Pair[B, A]\nInts       :: Box[int]\n\n\
                 Box[T] :: struct { value: T }\n\nPair[A, B] :: struct { first: A, second: B }\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn local_definitions_print_as_top_level_ones() {
    // Comments before, after and inside a local agent's body stay put; consecutive local
    // constants align their `::`; a local proc's `_ = sh(…)` is a `$` value and its block
    // breaks; a block holding only a constant may stay on one line (§4.4).
    let before = r#"import "ai:claude"

review :: proc(diff: str) -> bool {
  // the critic, local to review
  critic :: claude.agent(
    model="opus", // the strongest
    effort=High,
    // more settings to come
  )
  MAX_TRIES :: 3
  BACKOFF_SECONDS     ::     30
  helper :: proc(text: str) { _ = sh("echo ünï — 日本") }
  {
    LIMIT :: 1
  }
  { DEPTH :: 2 }
  for _ in 0..<MAX_TRIES {
    r := ask critic("is this safe? #{diff}") // asked each time
    if (ok(r) ?? "") == "yes" { return true }
  }
  false
}
"#;
    let after = r#"import "ai:claude"

review :: proc(diff: str) -> bool {
  // the critic, local to review
  critic :: claude.agent(
    model="opus", // the strongest
    effort=High,
    // more settings to come
  )
  MAX_TRIES       :: 3
  BACKOFF_SECONDS :: 30
  helper :: proc(text: str) {
    _ = $ echo ünï — 日本
  }
  {
    LIMIT :: 1
  }
  { DEPTH :: 2 }
  for _ in 0..<MAX_TRIES {
    r := ask critic("is this safe? #{diff}") // asked each time
    if (r |> ok ?? "") == "yes" { return true }
  }
  false
}
"#;
    assert_format(before, after);
}

#[test]
fn trailing_comments_align_in_a_run() {
    let before = r#"labels :: service(interval) {
  every 1h // hourly
  description "名前 🦀" // shown in afk top
  tint "🧩" /* one glyph */
}
"#;
    // The widest commented line is the description's, 21 columns once its key is
    // padded: its CJK glyphs and emoji are two columns each.
    let after = r#"labels :: service(interval) {
  every       1h        // hourly
  description "名前 🦀" // shown in afk top
  tint        "🧩"      /* one glyph */
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_queue_place_is_one_value_aligned_with_its_siblings() {
    // The call is the setting's value whole: its arguments keep their order and take the
    // spacing a call's do, and the column the run's keys align to counts the key alone.
    let before = r#"builder :: service(fswatch) {
  paths "src — 日本"
  queue   heavy( priority = High,weight=99 )
  autostart false

  on_run proc(run: afkd.Run, changes: list[str]) {
    with queue( heavy,weight = 2 ) {
      $ ./build.sh
    }
  }
}
"#;
    let after = r#"builder :: service(fswatch) {
  paths     "src — 日本"
  queue     heavy(priority=High, weight=99)
  autostart false

  on_run proc(run: afkd.Run, changes: list[str]) {
    with queue(heavy, weight=2) {
      $ ./build.sh
    }
  }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_blank_line_comment_or_multiline_item_ends_a_run() {
    let before = r#"svc :: service(interval) {
  every 1h // a
  queue heavy // b

  autostart false // c
  // on its own line
  timeout 30m // d
  tags "nightly" // e
  on_run proc(run: afkd.Run) { task(run) } // f
  keep_runs On_Fail // g
  description "the nightly build" // h
  env {
    LANG: "ja_JP.UTF-8", // i
  }
  tint "🌙" // j
}
"#;
    let after = r#"svc :: service(interval) {
  every 1h    // a
  queue heavy // b

  autostart false // c
  // on its own line
  timeout 30m       // d
  tags    "nightly" // e

  on_run proc(run: afkd.Run) { task(run) } // f

  keep_runs   On_Fail             // g
  description "the nightly build" // h
  env {
    LANG: "ja_JP.UTF-8", // i
  }
  tint "🌙" // j
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn misaligned_sends_are_unaligned() {
    let before = r#"Repo :: struct {
  path:   str,
  branch: str,
}

review :: proc() {
  ask builder("Build the card.")
  ask critic("Review the tree.")
  env      :=   { HOME:    "/home/user", LANG: "C" }
}
"#;
    let after = r#"Repo :: struct {
  path: str,
  branch: str,
}

review :: proc() {
  ask builder("Build the card.")
  ask critic("Review the tree.")
  env := { HOME: "/home/user", LANG: "C" }
}
"#;
    assert_format_keeps_values(before, after);
}

// --- Spacing -------------------------------------------------------------------------

#[test]
fn operators_and_commas_get_one_space() {
    let before = r#"N::1
add :: proc(a:int,b:int)->int {
  mut x:=a+b*2
  x=x-1
  x=x+1
  y := ask reviewer("Look again.")
  ask reviewer("Done?")
  if a==b&&!ok||(d??e)!=f { break }
  for i in 0..<n { x=x-i }
  add(a,b)
}
"#;
    let after = r#"N :: 1

add :: proc(a: int, b: int) -> int {
  mut x := a + b * 2
  x = x - 1
  x = x + 1
  y := ask reviewer("Look again.")
  ask reviewer("Done?")
  if a == b && !ok || (d ?? e) != f { break }
  for i in 0..<n { x = x - i }
  add(a, b)
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn several_return_values_and_destructurings_get_one_space_after_each_comma() {
    let before = r#"split::proc(s:str)->str,str {
  return s,"日本 x"
}

one::proc()->(int) {
  1
}

pair::proc()->str,list[int] {
  mut head,_:=split("it's")
  mut m:={k:""}
  head ,m.k=split(head)
  _=sh("cargo fmt --check",timeout=5m)
  return head,[one()]
}
"#;
    let after = r#"split :: proc(s: str) -> str, str {
  return s, "日本 x"
}

one :: proc() -> int {
  1
}

pair :: proc() -> str, list[int] {
  mut head, _ := split("it's")
  mut m := { k: "" }
  head, m.k = split(head)
  _ = sh("cargo fmt --check", timeout=5m)
  return head, [one()]
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_bare_return_list_is_kept_on_a_declaration_an_alias_and_an_inline_proc() {
    // Several return types are a bare list after the `->`: on a proc declaration, a proc
    // type alias, and an inline proc held in a local. One type in parentheses is the type
    // itself, and an optional proc keeps its parentheses.
    let before = r#"Pair_Source::proc()->int,str

convert::proc(root:str)->int,list[str],Pair_Source {
  split:=proc(n:str)->int,str {
    return len(n),n
  }
  _=split
  return 1,[ ],proc() {
    return 1,"x"
  }
}

one::proc()->(int) {
  1
}

maybe::proc(a:(proc()->bool)?)->(proc()->bool)? {
  a
}
"#;
    let after = r#"Pair_Source :: proc() -> int, str

convert :: proc(root: str) -> int, list[str], Pair_Source {
  split := proc(n: str) -> int, str {
    return len(n), n
  }
  _ = split
  return 1, [], proc() {
    return 1, "x"
  }
}

one :: proc() -> int {
  1
}

maybe :: proc(a: (proc() -> bool)?) -> (proc() -> bool)? {
  a
}
"#;
    assert_format(before, after);
}

#[test]
fn mut_stays_on_a_local_a_destructured_name_a_parameter_and_an_arm_place() {
    // A `mut` stands before the name it marks: a local, a typed one, each name of a
    // destructuring, a parameter and an arm's place.
    let before = r#"retry::proc(mut  tries:int,~pause:=5s) {
  mut  n:=0
  mut hint:str?=nil
  a,mut  b:=split("日本 x")
  match lookup(a) {
    Ok( mut v )=>v=v+1
    Err(e)=>fail(e)
  }
  $ echo #{tries} #{pause}
}

site::service(manual) {
  on_run proc( run:afkd.Run,card ) { }
}
"#;
    let after = r#"retry :: proc(mut tries: int, ~pause := 5s) {
  mut n := 0
  mut hint: str? = nil
  a, mut b := split("日本 x")
  match lookup(a) {
    Ok(mut v) => v = v + 1
    Err(e) => fail(e)
  }
  $ echo #{tries} #{pause}
}

site :: service(manual) {
  on_run proc(run: afkd.Run, card) {}
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_literal_place_prints_as_its_source_beside_the_names_and_discards() {
    // An arm's place may be a literal (§4.14): each prints as an expression of its kind
    // does, `[]` and `{}` both without a space, and `Failed(_, 1)` keeps its `_`.
    let before = r#"go::proc(r:result[list[str],str],b:Build) {
  match r {
    Ok( [] )=>stop()
    Ok( "完了 — done" )=>stop()
    Ok( nil )=>stop()
    Ok( w )=>stop()
    Err(_)=>stop()
  }
  match b {
    Failed(_,1)=>stop()
    Failed( "赤",true )=>stop()
    Tagged( {},[] )=>stop()
    Failed( mut why,code )=>stop()
    Queued=>stop()
  }
}
"#;
    let after = r#"go :: proc(r: result[list[str], str], b: Build) {
  match r {
    Ok([]) => stop()
    Ok("完了 — done") => stop()
    Ok(nil) => stop()
    Ok(w) => stop()
    Err(_) => stop()
  }
  match b {
    Failed(_, 1) => stop()
    Failed("赤", true) => stop()
    Tagged({}, []) => stop()
    Failed(mut why, code) => stop()
    Queued => stop()
  }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_name_that_binds_the_whole_value_keeps_its_arm() {
    // A last arm's bare name (§4.14), with or without the `mut` that lets the arm change it,
    // prints as it is written, beside the member arms above it.
    let before = r"go::proc(r:result[int,str],b:Build) {
  match r {
    Ok(v)=>stop()
    e=>stop()
  }
  match b {
    Queued=>stop()
    mut   other=>stop()
  }
}
";
    let after = r"go :: proc(r: result[int, str], b: Build) {
  match r {
    Ok(v) => stop()
    e => stop()
  }
  match b {
    Queued => stop()
    mut other => stop()
  }
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn mut_stays_on_a_call_s_argument_and_a_proc_type_s_parameter() {
    // A `mut` stands before the value of an argument, after the name given to it, and before
    // the name of a proc type's parameter, which a type of a parameter and a type of a
    // struct's field both keep.
    let before = r#"Hook::struct{run:proc(mut  xs:list[str],x:str)}

push::proc(mut xs:list[str],x:str) {
  list.push(mut xs,x)
}

go::proc(f:proc(mut  xs:list[str],~tag:str=_)->int) {
  mut problems:=["日本"]
  mut card:=Card{id:"c-1",labels:[]}
  push(mut  problems,"x")
  push(xs=mut  problems,x="y")
  push(mut card.labels,"ünï")
  f(mut  problems)
  runs |> push("z")
}
"#;
    let after = r#"Hook :: struct { run: proc(mut xs: list[str], x: str) }

push :: proc(mut xs: list[str], x: str) {
  list.push(mut xs, x)
}

go :: proc(f: proc(mut xs: list[str], ~tag: str = _) -> int) {
  mut problems := ["日本"]
  mut card := Card{ id: "c-1", labels: [] }
  push(mut problems, "x")
  push(xs=mut problems, x="y")
  push(mut card.labels, "ünï")
  f(mut problems)
  runs |> push("z")
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn optional_types_print_their_mark_and_nil_keeps_its_annotation() {
    // A `nil` default says nothing of its type, so its `T?` annotation stays; a `??`
    // default takes the type of its fallback.
    let before = r#"Problem::struct{reason:str,hint:str?}

check::proc(path:str?,repos:list[str?]?,by:map[str, Problem?],~hint:str?=nil,~label:str=env.get("LABEL")??"日本")->int,Problem? {
  if path!=nil&&path!="" {
    return 1,nil
  }
  return 0,Problem{reason:path??by.x??"missing",hint:nil}
}
"#;
    let after = r#"Problem :: struct { reason: str, hint: str? }

check :: proc(
  path: str?,
  repos: list[str?]?,
  by: map[str, Problem?],
  ~hint: str? = nil,
  ~label := env.get("LABEL") ?? "日本",
) -> int, Problem? {
  if path != nil && path != "" {
    return 1, nil
  }
  return 0, Problem{ reason: path ?? by.x ?? "missing", hint: nil }
}
"#;
    assert_format(before, after);
}

#[test]
fn lists_are_tight_maps_and_struct_literals_keep_their_inner_space() {
    let before = r#"A :: [1,2]
B :: {lang:"ja"}
C :: []
D :: {}
E :: max( a, b )
F :: [Repo{path:"."}]
G :: [Repo{}]
H :: (  1 + 2  ) * 3
I :: xs[ 0 ]
"#;
    let after = r#"A :: [1, 2]
B :: { lang: "ja" }
C :: []
D :: {}
E :: max(a, b)
F :: [Repo{ path: "." }]
G :: [Repo{}]
H :: (1 + 2) * 3
I :: xs[0]
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_spaced_list_is_written_tight() {
    assert_format_keeps_values("X :: [ \"a\", \"b\" ]\n", "X :: [\"a\", \"b\"]\n");
}

#[test]
fn an_empty_spaced_list_is_written_tight() {
    assert_format_keeps_values("E :: [ ]\n", "E :: []\n");
}

#[test]
fn a_tight_list_stays_as_it_is() {
    for src in [
        "X :: [\"a\"]\n",
        "X :: [\"日本 🦀\", \"\"]\n",
        "X :: []\n",
        "go :: proc() {\n  xs := [\"a\"]\n  ys := [\"日本 🦀\", \"\"]\n  zs := []\n}\n",
        "go :: proc() {\n  f([], [\"a\"])\n}\n",
        "X :: [[1], []]\n",
    ] {
        assert_format_keeps_values(src, src);
    }
}

#[test]
fn a_spaced_list_in_every_place_is_written_tight() {
    let before =
        "go :: proc() {\n  xs := [ \"a\" ]\n  f( [ ], [ \"a\" ] )\n  ys := [ [ 1 ], [ ] ]\n}\n";
    let after = "go :: proc() {\n  xs := [\"a\"]\n  f([], [\"a\"])\n  ys := [[1], []]\n}\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_tight_list_too_long_for_a_line_breaks_one_item_a_line() {
    let items = [quoted(40), quoted(41), quoted(42)];
    let before = format!("CHECKS :: [{}, {}, {}]\n", items[0], items[1], items[2]);
    let after = format!(
        "CHECKS :: [\n  {},\n  {},\n  {},\n]\n",
        items[0], items[1], items[2]
    );
    assert_format_keeps_values(&before, &after);
}

#[test]
fn parentheses_in_a_constant_read_are_kept() {
    // They do not change the read (reference §3.6), and fmt keeps them as written.
    let src = r#"SITES :: { blog: { dir: "/srv/日本 blog" }, "web-ui": { dir: "/srv/ui" } }

go :: proc() {
  a := (SITES)["blog"]["dir"]
  b := (SITES["blog"])["dir"]
  c := ((SITES))["web-ui"]["dir"]
  d := SITES[("web-ui")]["dir"]
  $ echo #{a} #{b} #{c} #{d}
}
"#;
    assert_format_keeps_values(src, src);
}

#[test]
fn named_args_stay_unspaced() {
    let before = r#"ship :: proc() {
  git.is_merged("HEAD", into = "origin/master")
  parallel( max = 2 ) { build() }
}
"#;
    let after = r#"ship :: proc() {
  git.is_merged("HEAD", into="origin/master")
  parallel(max=2) { build() }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_pipe_gets_one_space_each_side_and_a_short_chain_one_line() {
    // Empty parentheses after `|>` say nothing the tree keeps (§6.8), but after a name with
    // types in brackets they make it a call.
    let before = r#"go :: proc(text: str, xs: list[int]) {
  n := xs|>len
  m := xs  |>  list.sort()
  k := xs |> list.slice(1,2)
  rows := text|>json.decode[ list[str] ]()
  parts := text |> str.trim
    |> str.split("-") |> len
  if !( xs|>list.contains(n) ) { fail(text |> str.trim) }
}
"#;
    let after = r#"go :: proc(text: str, xs: list[int]) {
  n := xs |> len
  m := xs |> list.sort
  k := xs |> list.slice(1, 2)
  rows := text |> json.decode[list[str]]()
  parts := text |> str.trim |> str.split("-") |> len
  if !(xs |> list.contains(n)) { fail(text |> str.trim) }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_long_chain_breaks_before_each_pipe_one_step_a_line() {
    // Each step one level under the line the chain starts on, in a block and as a call's
    // argument alike; the wide glyphs count two columns each.
    let before = r#"go :: proc(text: str) {
  if text != "" {
    parts := text |> str.trim |> str.split("、日本語の区切り文字、") |> list.sort |> list.unique |> list.slice(0, 10) |> str.join("・")
    fail(text |> str.trim |> str.split("、日本語の区切り文字、") |> list.sort |> list.unique |> list.slice(0, 10) |> str.join("・"))
  }
}
"#;
    let after = r#"go :: proc(text: str) {
  if text != "" {
    parts := text
      |> str.trim
      |> str.split("、日本語の区切り文字、")
      |> list.sort
      |> list.unique
      |> list.slice(0, 10)
      |> str.join("・")
    fail(
      text
        |> str.trim
        |> str.split("、日本語の区切り文字、")
        |> list.sort
        |> list.unique
        |> list.slice(0, 10)
        |> str.join("・"),
    )
  }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_chain_keeps_the_comments_between_its_steps() {
    let before = r#"go :: proc(text: str) {
  n := text
      // trimmed first — 先に
  |> str.trim   // then split
      |> str.split("-")
  m := n
}
"#;
    let after = r#"go :: proc(text: str) {
  n := text
    // trimmed first — 先に
    |> str.trim // then split
    |> str.split("-")
  m := n
}
"#;
    assert_format(before, after);
    assert_eq!(tree(before), tree(after));
}

#[test]
fn a_piped_call_keeps_its_pipe_where_fmt_would_rewrite_the_call() {
    // A piped `sh` stays a call, not a `$` line, and a returned map piped on keeps its
    // `return`, whose value alone would start a block.
    let src = r#"go :: proc() {
  "make" |> sh
  r := "make test" |> sh
}

ks :: proc() -> list[str] {
  return { a: 1 } |> map.keys
}
"#;
    assert_format_keeps_values(src, src);
    // A returned pipe that reads back alone loses its `return`, as any value does.
    assert_format(
        "n :: proc(xs: list[int]) -> int {\n  return xs |> len\n}\n",
        "n :: proc(xs: list[int]) -> int {\n  xs |> len\n}\n",
    );
}

#[test]
fn fmt_keeps_a_named_argument_of_its_own_name_whole() {
    // A call has no short form (§6.6): `x=x` is kept as written, as every other named argument
    // is, and only the spaces around its `=` go.
    let before = r#"ship :: proc(name: str, pause: duration, extra: list[str]) {
  _ = deploy(name, staging=staging, pause=pause, notes=extra, tries=(tries))
  _ = deploy(
    name,
    // the last word on it — 最後 ✓
    staging=staging,
    tail="the end — 日本 ✓",
    pause = pause,
  )
}
"#;
    let after = r#"ship :: proc(name: str, pause: duration, extra: list[str]) {
  _ = deploy(name, staging=staging, pause=pause, notes=extra, tries=(tries))
  _ = deploy(
    name,
    // the last word on it — 最後 ✓
    staging=staging,
    tail="the end — 日本 ✓",
    pause=pause,
  )
}
"#;
    assert_format(before, after);
}

#[test]
fn fmt_writes_a_field_of_its_own_name_alone() {
    // `x: x` fills the field from the `x` in scope, which `x` alone says (§5.8); a value that
    // is any other name, or the name in parentheses, is kept as written, and so is a map's
    // key. A literal of a type that is not type-like keeps its first field written, since
    // `T{ name` would not open one.
    let before = r#"Check :: struct { name: str, ok: bool, log: str }

T :: struct { name: str, ok: bool }

run_check :: proc(name: str, other: str) -> list[Check] {
  log := "名前 — 日本 ✓\nsecond line"
  ok := true
  t := T{ name: name, ok: ok }
  m := { name: name, log: log }
  [
    Check{ name: name, ok: log == "", log: log },
    Check{ name: other, ok: ok, log: (log) },
    Check{
      // the one it ran — 最後 ✓
      name : name,
      ok,
      log:log,
    },
    shared.Check{ log: log, ok: t.ok, name: m["name"] },
  ]
}
"#;
    let after = r#"Check :: struct { name: str, ok: bool, log: str }

T :: struct { name: str, ok: bool }

run_check :: proc(name: str, other: str) -> list[Check] {
  log := "名前 — 日本 ✓\nsecond line"
  ok := true
  t := T{ name: name, ok }
  m := { name: name, log: log }
  [
    Check{ name, ok: log == "", log },
    Check{ name: other, ok, log: (log) },
    Check{
      // the one it ran — 最後 ✓
      name,
      ok,
      log,
    },
    shared.Check{ log, ok: t.ok, name: m["name"] },
  ]
}
"#;
    assert_format(before, after);
}

// --- Wrapping ------------------------------------------------------------------------

/// A sentence cut to `columns` characters, between quotes.
fn quoted(columns: usize) -> String {
    let sentence = "Review the tree and write review.ok to the scratch dir once every check \
                    passes, then stop and say why if one does not";
    format!("\"{}\"", &sentence[..columns - 2])
}

#[test]
fn a_list_over_100_columns_wraps_one_item_per_line() {
    // `CHECKS :: [` and `]` take 12 columns, so an 88-column item makes 100.
    let fits = format!("CHECKS :: [ {} ]\n", quoted(88));
    assert_format(&fits, &format!("CHECKS :: [{}]\n", quoted(88)));
    let over = format!("CHECKS :: [ {} ]\n", quoted(89));
    assert_format(&over, &format!("CHECKS :: [\n  {},\n]\n", quoted(89)));
}

#[test]
fn a_wrapped_list_that_fits_joins() {
    let before = r#"TOOLS :: [
  "Bash",
  "Edit",
  "名前",
]
"#;
    assert_format_keeps_values(before, "TOOLS :: [\"Bash\", \"Edit\", \"名前\"]\n");
}

#[test]
fn a_list_holding_a_comment_wraps() {
    let before = r#"TOOLS :: [ "Bash", /* the shell */ "Edit" ]
SAFE :: [ // read-only
  "Read",
  // writes
  "Edit",
  // the end
]
"#;
    let after = r#"TOOLS :: [
  "Bash", /* the shell */
  "Edit",
]
SAFE :: [
  // read-only
  "Read",
  // writes
  "Edit",
  // the end
]
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn an_empty_list_holding_comments_prints_them_inside() {
    // A comment on the opener's line goes on a line of its own, as in a list with items, and a
    // block comment between the brackets too.
    let before = r"Y :: [ // c
  // d
]
B :: [ /* 未定 — none yet ✓ */ ]
X :: [[ // c
]]
V :: [ // in
] /* after */
";
    let after = r"Y :: [
  // c
  // d
]
B :: [
  /* 未定 — none yet ✓ */
]
X :: [
  [
    // c
  ],
]
V :: [
  // in
] /* after */
";
    assert_format_keeps_values(before, after);
}

#[test]
fn an_empty_container_holding_a_comment_keeps_it_inside() {
    let before = r"Y :: [
  // 未定 ✓
]
M :: {
  // none yet 🚀
}
X :: f(
  // a
  // b
)

f :: proc() {
  r := Repo{
    // later
  }
  g(
    // why 媒体
  )
  x := g( // why
  )
  h(1, [
    // 媒体
  ])
}
";
    let after = r"Y :: [
  // 未定 ✓
]
M :: {
  // none yet 🚀
}
X :: f(
  // a
  // b
)

f :: proc() {
  r := Repo{
    // later
  }
  g(
    // why 媒体
  )
  x := g(
    // why
  )
  h(
    1,
    [
      // 媒体
    ],
  )
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn an_empty_settings_list_holding_a_comment_keeps_it_inside() {
    // The list breaks its setting over lines, so the next setting is not padded into a run
    // with it.
    let text = r#"import "svc:manual"

top :: service(manual) {
  ignore [
    // 未定 ✓
  ]
  every 1h
}
"#;
    assert_format_keeps_values(text, text);
}

#[test]
fn an_empty_container_without_comments_keeps_its_one_line_form() {
    // A comment after the closer is not inside the container, and stays after it.
    let text = r"A :: []
B :: {}
D :: now()
Z :: [] // after

f :: proc() {
  c := Repo{}
  g() // after
}
";
    assert_format_keeps_values(text, text);
}

#[test]
fn arguments_maps_struct_literals_and_params_wrap() {
    let before = r##"gate :: proc(run: afkd.Run, phase: str, build: str, critique_text: str, verdict: Verdict) -> Verdict {
  notify(run, "the nightly release is blocked on review by #{REVIEWER}", channel="#releases", mention=true)
  Approved
}

ENV :: { HOME: "/home/user", PATH: "/usr/local/bin:/usr/bin", LANG: "ja_JP.UTF-8", TZ: "Asia/Tokyo" }

main_repo :: proc() -> Repo {
  Repo{ path: "/home/user/Projects/shop-flow", branch: "master", remote: "git@github.com:acme-co/shop-flow" }
}
"##;
    let after = r##"gate :: proc(
  run: afkd.Run,
  phase: str,
  build: str,
  critique_text: str,
  verdict: Verdict,
) -> Verdict {
  notify(
    run,
    "the nightly release is blocked on review by #{REVIEWER}",
    channel="#releases",
    mention=true,
  )
  Approved
}

ENV :: {
  HOME: "/home/user",
  PATH: "/usr/local/bin:/usr/bin",
  LANG: "ja_JP.UTF-8",
  TZ: "Asia/Tokyo",
}

main_repo :: proc() -> Repo {
  Repo{
    path: "/home/user/Projects/shop-flow",
    branch: "master",
    remote: "git@github.com:acme-co/shop-flow",
  }
}
"##;
    assert_format_keeps_values(before, after);
}

#[test]
fn nested_lists_wrap_outer_first() {
    let before = r#"MATRIX :: [ [ "ubuntu-24.04", "x86_64", "stable" ], [ "macos-15", "aarch64", "beta" ], [ "windows-2025", "x86_64", "nightly" ] ]
"#;
    let after = r#"MATRIX :: [
  ["ubuntu-24.04", "x86_64", "stable"],
  ["macos-15", "aarch64", "beta"],
  ["windows-2025", "x86_64", "nightly"],
]
"#;
    assert_format_keeps_values(before, after);
}

// --- Short blocks --------------------------------------------------------------------

#[test]
fn a_one_line_block_stays_on_one_line() {
    let before = r#"watch :: service(webhook) {
  on_run proc(run: afkd.Run) {   task(run)   }
}

retry :: proc(ok: bool) {
  for _ in 0..<3 {
    if ok {break}
  }
  for name in [ "日本", "" ] {
    if name == ""   {   continue   }
    fetch(name)
  }
}

heavy :: queue {capacity 2}
"#;
    let after = r#"watch :: service(webhook) {
  on_run proc(run: afkd.Run) { task(run) }
}

retry :: proc(ok: bool) {
  for _ in 0..<3 {
    if ok { break }
  }
  for name in ["日本", ""] {
    if name == "" { continue }
    fetch(name)
  }
}

heavy :: queue { capacity 2 }
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_one_line_block_over_100_columns_breaks() {
    let before = r#"ship :: proc(ok: bool) {
  if ok { notify("the nightly release is blocked until a maintainer signs off on its changelog and notes") }
}

heavy :: queue { description "the lane every nightly build, release and docs deploy shares, two at a time" }
"#;
    let after = r#"ship :: proc(ok: bool) {
  if ok {
    notify("the nightly release is blocked until a maintainer signs off on its changelog and notes")
  }
}

heavy :: queue {
  description "the lane every nightly build, release and docs deploy shares, two at a time"
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_multiline_one_statement_block_stays_multiline() {
    let before = r"retry :: proc(ok: bool) {
  if ok {
    break
  } else { fetch() }
}
";
    assert_format_keeps_values(before, before);
}

#[test]
fn two_statements_on_one_line_split() {
    let before = r#"f :: proc() { fetch(); build() }
b :: claude.agent(model="opus", effort=High)
"#;
    let after = r#"f :: proc() {
  fetch()
  build()
}

b :: claude.agent(model="opus", effort=High)
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn struct_declarations_keep_the_authors_layout() {
    let before = r"Point :: struct {x: int,y: int}
Repo :: struct {
  path: str, // where it is cloned

  branch: str,
}
Wide :: struct { description: str, maintainers: list[str], labels: map[str, str], homepage: str, since: duration }
";
    let after = r"Point :: struct { x: int, y: int }
Repo :: struct {
  path: str, // where it is cloned

  branch: str,
}
Wide :: struct {
  description: str,
  maintainers: list[str],
  labels: map[str, str],
  homepage: str,
  since: duration,
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn doc_comments_stay_where_they_stand() {
    // Every `///` line keeps its place above its node, re-indented, and gives the same
    // description after the print. A described field breaks its struct onto lines, as
    // any comment inside it does, and a described one-line struct stays on its line.
    let before = r#"  /// A point.
Point :: struct {   /// Across.
x: int,
      /// Down, in 画素.
  y: int,}
    /// How bad.
Level :: enum {
      /// A plain comment on a member.
  Low, High, }

/// A plain comment on a proc.
sweep :: proc() {
/// A local row.
      ///
  Row :: struct { cell: str }
      /// A local cap.
  CAP   ::   4
        /// A local critic.
  critic :: claude.agent(model=  "opus")
  $ true
}

    /// The cap.
LIMIT   ::   3

Target :: struct {
      /// The host.
  host: str,
   /// What runs after.
    on_done: proc(),
}

  /// The lane.
heavy :: queue { capacity 2 }

     /// Runs by hand.
nightly :: service(manual) {
  on_run proc(run) {
    $ true
  }
}
"#;
    let after = r#"/// A point.
Point :: struct {
  /// Across.
  x: int,
  /// Down, in 画素.
  y: int,
}

/// How bad.
Level :: enum {
  /// A plain comment on a member.
  Low,
  High,
}

/// A plain comment on a proc.
sweep :: proc() {
  /// A local row.
  ///
  Row :: struct { cell: str }
  /// A local cap.
  CAP :: 4
  /// A local critic.
  critic :: claude.agent(model="opus")
  $ true
}

/// The cap.
LIMIT :: 3

Target :: struct {
  /// The host.
  host: str,
  /// What runs after.
  on_done: proc(),
}

/// The lane.
heavy :: queue { capacity 2 }

/// Runs by hand.
nightly :: service(manual) {
  on_run proc(run) {
    $ true
  }
}
"#;
    assert_format_keeps_values(before, after);
    let dump = tree(after);
    for described in [
        r#"Point :: struct { x: int /// "Across.", y: int /// "Down, in 画素." } /// "A point.""#,
        r#"CAP :: 4 /// "A local cap.""#,
        r#"/// "A local critic.""#,
        r#"LIMIT :: 3 /// "The cap.""#,
        r#"Target :: struct { host: str /// "The host.", on_done: proc() /// "What runs after." }"#,
        r#"heavy :: queue /// "The lane.""#,
        r#"nightly :: service(manual) /// "Runs by hand.""#,
    ] {
        assert!(dump.contains(described), "{described} in {dump}");
    }
}

#[test]
fn struct_fields_keep_the_spelling_they_are_given() {
    // `name := default` stays so, and a field written with its type keeps it, even where
    // the default shows it, a proc default and a trailing comment included.
    let before = r#"Job :: struct {name: str,retries:=3,
  tries: int = 3, // 日本 ✓
  stage: Stage=Canary,
  label :=  "café — カフェ",
  tags := [ Stage.Canary ],
  on_done: proc( )=notify_done,
  after :=  notify_done,
  hook: proc()?,
}
"#;
    let after = r#"Job :: struct {
  name: str,
  retries := 3,
  tries: int = 3, // 日本 ✓
  stage: Stage = Canary,
  label := "café — カフェ",
  tags := [Stage.Canary],
  on_done: proc() = notify_done,
  after := notify_done,
  hook: proc()?,
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn structs_and_their_constants_print_as_declarations_and_settings_bodies() {
    // A struct is laid out with each field's `= default` and a proc field's
    // `proc(…) -> T`; a constant's body is a settings body: keys aligned in a run, one
    // blank line around each proc, and on one line when written on a quiet one.
    let before = r#"Target :: struct {host:str,retries:int=3, // how often
  notify: str?=nil,
  on_done: proc( ),
  pick: proc(xs:list[str],n:int)->str,
}
Pair :: struct {a: int,b: proc(x: int)->str}

STAGING :: Target {
  host "staging.example.com" // 日本 ✓
  retries 5
  on_done proc() {
    $ ./notify.sh "stäging"
  }
  notify "ops"
  pick proc(xs: list[str], _: int) {
    return xs[0]
  }
}
PRODUCTION :: Target { host "example.com" }
LOCAL :: deploy.Target {
  host "localhost"; retries 1
}
"#;
    let after = r#"Target :: struct {
  host: str,
  retries: int = 3, // how often
  notify: str? = nil,
  on_done: proc(),
  pick: proc(xs: list[str], n: int) -> str,
}
Pair :: struct { a: int, b: proc(x: int) -> str }

STAGING :: Target {
  host    "staging.example.com" // 日本 ✓
  retries 5

  on_done proc() {
    $ ./notify.sh "stäging"
  }

  notify "ops"

  pick proc(xs: list[str], _: int) {
    return xs[0]
  }
}
PRODUCTION :: Target { host "example.com" }
LOCAL :: deploy.Target {
  host    "localhost"
  retries 1
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn enum_declarations_keep_the_authors_layout_and_members_print_bare() {
    // An enum is laid out as a struct is: on one line when written on a quiet one, else
    // one member per line, each keeping its comments. A member prints bare, as an
    // argument, a return, a list item, a comparison and a named argument.
    let before = r"Target :: enum {Staging,Production}
Locale :: enum {
  Ja_Jp, // 日本語 — the default

  En_Gb,
  /* last */ Pt_Br,
}
Wide :: enum { A_Very_Long_Member_Name, Another_Quite_Long_Member_Name, And_A_Third_Long_Member_Name }

ship :: proc(target: Target, locales: list[Locale]) -> Target {
  if target==Production {
    $ ./deploy --prod
  }
  pick(target, [ Ja_Jp,En_Gb ], at=Top)
  Staging
}
";
    let after = r"Target :: enum { Staging, Production }
Locale :: enum {
  Ja_Jp, // 日本語 — the default

  En_Gb,
  /* last */
  Pt_Br,
}
Wide :: enum {
  A_Very_Long_Member_Name,
  Another_Quite_Long_Member_Name,
  And_A_Third_Long_Member_Name,
}

ship :: proc(target: Target, locales: list[Locale]) -> Target {
  if target == Production {
    $ ./deploy --prod
  }
  pick(target, [Ja_Jp, En_Gb], at=Top)
  Staging
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn enum_members_that_carry_values_keep_their_types_descriptions_and_places() {
    // A member's types print after its name, its description stays above it, and a
    // build and a pattern print their values and places glued to the member.
    let before = r#"/// Where a build stands.
Build :: enum {
  Queued,
  /// It builds, on the lane it was given.
  Running( int ),
  /// The gate said no — 赤: why, and the exit code.
  Failed(str,int),
  Changes(list[str]), // one line each
}
Short :: enum {Idle,Ran(int,map[str, str])}

report :: proc(b: Build = Running( 7 )) -> int {
  match b {
    Queued => $ echo waits
    Running( lane ) => $ echo #{lane}
    Failed(why,_) => $ echo #{why}
    Changes(_) => $ echo changes
  }
  if b==Build.Failed("red",101) {
    return 1
  }
  0
}
"#;
    let after = r#"/// Where a build stands.
Build :: enum {
  Queued,
  /// It builds, on the lane it was given.
  Running(int),
  /// The gate said no — 赤: why, and the exit code.
  Failed(str, int),
  Changes(list[str]), // one line each
}
Short :: enum { Idle, Ran(int, map[str, str]) }

report :: proc(b: Build = Running(7)) -> int {
  match b {
    Queued => $ echo waits
    Running(lane) => $ echo #{lane}
    Failed(why, _) => $ echo #{why}
    Changes(_) => $ echo changes
  }
  if b == Build.Failed("red", 101) {
    return 1
  }
  0
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_comment_inside_a_members_types_stays_on_the_type_it_was_written_by() {
    // A member's type list with a comment in it breaks one type per line, as an argument
    // list does, each comment kept before or after its type.
    let before = "Build :: enum {
  Queued,
  Failed( // opens
    // why it failed
    str,
    /* the code */ int , // the exit code, 終了
    // closes
  ), // after the member
}
";
    let after = "Build :: enum {
  Queued,
  Failed(
    // opens
    // why it failed
    str,
    /* the code */ int, // the exit code, 終了
    // closes
  ), // after the member
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_comment_inside_a_patterns_places_stays_on_the_place_it_was_written_by() {
    // A pattern's place list with a comment in it breaks one place per line, each comment
    // kept before or after its place, and the arm's statement follows the `)`.
    let before = "Build :: enum { Queued, Failed(str, int) }

go :: proc(b: Build) {
  match b {
    Failed(
      why , // the reason, 理由
      /* the code */ _,
    ) => $ echo #{why}
    _ => $ echo rest
  }
}
";
    let after = "Build :: enum { Queued, Failed(str, int) }

go :: proc(b: Build) {
  match b {
    Failed(
      why, // the reason, 理由
      /* the code */ _,
    ) => $ echo #{why}
    _ => $ echo rest
  }
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn an_if_keeps_its_pattern_and_its_places_comments() {
    // A pattern `if` stays `if <pattern> := <value>`, on a result, on a member with and
    // without places, with a literal place and with `mut`, in a chain either way round with
    // a plain `if`, and as a value; a place list with a comment in it breaks one place per
    // line, each comment kept by its place, and the block follows the `)` and the value.
    let canonical = "Build :: enum { Queued, Failed(str, int) }

go :: proc(b: Build, n: str) -> str {
  if Err(e) := read(n) {
    io.println(e)
  } else if Failed(why, _) := b {
    io.println(why)
  } else if n == \"日本\" {
    io.println(\"ü\")
  } else {
    io.println(\"none\")
  }
  if n == \"\" {
    io.println(\"empty\")
  } else if Ok(mut text) := read(n) {
    text = \"#{text}!\"
  }
  if Queued := b {
    io.println(\"queued\")
  }
  if Failed(\"赤\", code) := b {
    io.println(\"#{code}\")
  }
  if Failed(
    why, // the reason, 理由
    /* the code */ _,
  ) := b {
    io.println(why)
  }
  if Ok() := touch(n) { io.println(\"touched\") }
  label := if Ok(t) := read(n) { t } else { \"none — なし\" }
  label
}
";
    assert_format_keeps_values(canonical, canonical);
    let messy = "Build :: enum { Queued, Failed(str, int) }

go :: proc(b: Build, n: str) -> str {
  if  Err( e ) :=read(n)   {
    io.println(e)
  }   else   if Failed( why,_ ):=b {
    io.println(why)
  } else if n==\"日本\" {
    io.println(\"ü\")
  } else {
    io.println(\"none\")
  }
  if n==\"\" {
    io.println(\"empty\")
  } else if Ok( mut text ):=read(n) {
    text=\"#{text}!\"
  }
  if Queued:=b {
    io.println(\"queued\")
  }
  if Failed(\"赤\",code):=b {
    io.println(\"#{code}\")
  }
  if Failed(
    why , // the reason, 理由
    /* the code */ _,
  ):=b {
    io.println(why)
  }
  if Ok( ) :=touch(n) { io.println(\"touched\") }
  label := if Ok(t):=read(n) { t } else { \"none — なし\" }
  label
}
";
    assert_format_keeps_values(messy, canonical);
}

// --- The two spellings -----------------------------------------------------------------

#[test]
fn the_specs_retry_signature_writes_both_defaults_inferred() {
    let before = r"retry :: proc(cmd: str, tries := 3, ~pause: duration = 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd) {
      Ok(_) => return true
      Err(_) => time.sleep(pause)
    }
  }
  false
}
";
    let after = r"retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  for _ in 0..<tries {
    match sh(cmd) {
      Ok(_) => return true
      Err(_) => time.sleep(pause)
    }
  }
  false
}
";
    assert_format(before, after);
}

#[test]
fn param_defaults_drop_a_type_their_value_gives() {
    let before = r#"TRIES :: 3
LOOP_A :: LOOP_B
LOOP_B :: LOOP_A
retry :: proc(tries: int = 3, ratio: float = 0.5, name: str = "nightly", verbose: bool = !false, tags: list[str] = [ "a", "b" ], repo: Repo = Repo{ path: "." }, limit: int = TRIES, labels: map[str, str] = { lang: "ja" }, total: int = (2 + 3) * 4, late: bool = 1 < 2, home: str = env.get("HOME") ?? "/root", ~pause: duration = -5s) {}
open :: proc(mode: Mode = Fast, stage: Mode = Mode.Full, none: list[str] = [ ], empty: map[str, int] = { }, ratio: float = 1, mixed: list[float] = [ 1, 2.5 ], loop: int = LOOP_A, other: int = shared.TRIES, home: str? = env.get("HOME")) {}
poll :: proc(cmd: str, limit := shared.TRIES, home := env.get("HOME"), tries := 3) {}
"#;
    // An annotation stays where it says more than the value: an enum value, an empty list
    // or map, an int under float, items of two types, or a type only the checker
    // knows (a cycle, another file's constant, `env.get(…)`). A `:=` never gains a type.
    let after = r#"TRIES  :: 3
LOOP_A :: LOOP_B
LOOP_B :: LOOP_A

retry :: proc(
  tries := 3,
  ratio := 0.5,
  name := "nightly",
  verbose := !false,
  tags := ["a", "b"],
  repo := Repo{ path: "." },
  limit := TRIES,
  labels := { lang: "ja" },
  total := (2 + 3) * 4,
  late := 1 < 2,
  home := env.get("HOME") ?? "/root",
  ~pause := -5s,
) {}
open :: proc(
  mode: Mode = Fast,
  stage: Mode = Mode.Full,
  none: list[str] = [],
  empty: map[str, int] = {},
  ratio: float = 1,
  mixed: list[float] = [1, 2.5],
  loop: int = LOOP_A,
  other: int = shared.TRIES,
  home: str? = env.get("HOME"),
) {}
poll :: proc(cmd: str, limit := shared.TRIES, home := env.get("HOME"), tries := 3) {}
"#;
    assert_format(before, after);
}

#[test]
fn a_proc_that_never_returns_prints_its_bang() {
    // `-> !` (reference §6.1) prints as written, after a proc and after a proc type, and an
    // optional proc type that returns `!` keeps its parentheses.
    let src = r#"stop :: proc(why: str) -> ! {
  fail("stopped: #{why} — 日本 ✓")
}

through :: proc(on_err: proc(why: str) -> !, later: (proc() -> !)?) -> ! {
  on_err("through")
}
"#;
    assert_format(src, src);
    assert_format(
        "stop :: proc(why: str)  ->  ! {\n  fail(why)\n}\n",
        "stop :: proc(why: str) -> ! {\n  fail(why)\n}\n",
    );
}

#[test]
fn the_fail_expression_form_round_trips() {
    // `fail(…)` inside an expression (reference §4.9) prints as written.
    let src = r##"import "std:env"

greet :: proc(name: str) {}

count :: proc(state: map[str, str]) -> int {
  branch := state["web-ui"] ?? fail("no branch for 日本 ✓")
  greet(fail())
  names := [fail("a"), "b"]
  channel := env.get("RELEASE_CHANNEL") ?? fail(
    "RELEASE_CHANNEL is unset; set it to stable or beta",
  )
  $ echo "#{fail()} #{branch} #{channel}"
  fail("no count — 決して")
}
"##;
    assert_format(src, src);
    // Among list items a `fail(…)` takes the others' type, so a default's annotation
    // drops as the checker would type it; alone it gives no type, so its own stays.
    assert_format(
        "retry :: proc(tries: list[int] = [ 1, fail() ], limit: int = fail()) {}\n",
        "retry :: proc(tries := [1, fail()], limit: int = fail()) {}\n",
    );
}

#[test]
fn a_comment_beside_a_dropped_annotation_survives() {
    let before = r#"retry :: proc(
  command_line: str,
  tries: int /* attempts */ = 3,
  label: str = "夜間ビルド ✓", // 媒体 ✓
  ~pause: /* between */ duration = 5s,
) -> bool {
  false
}
"#;
    // Each comment stays beside its parameter, after the comma.
    let after = r#"retry :: proc(
  command_line: str,
  tries := 3, /* attempts */
  label := "夜間ビルド ✓", // 媒体 ✓
  ~pause := 5s, /* between */
) -> bool {
  false
}
"#;
    assert_format(before, after);
}

#[test]
fn dropping_an_annotation_keeps_the_program_checking_clean() {
    let retry = r#"import "afkd"
import "std:env"
import "svc:manual"
import "std:time"

TRIES :: 3

Repo :: struct {
  path: str,
}

retry :: proc(cmd: str, tries: int = TRIES, ~pause: duration = 5s, ~tags: list[str] = [ "ci", "夜間" ], ~repo: Repo = Repo{ path: "." }, ~labels: map[str, str] = { lang: "ja" }, ~verbose: bool = !false, ~ratio: float = 0.5, ~home: str = env.get("HOME") ?? "/root") -> bool {
  for _ in 0..<tries {
    match sh(cmd) {
      Ok(_) => return true
      Err(_) => time.sleep(pause)
    }
  }
  return len(tags) > 0 && repo.path == "." && labels["lang"] == "ja" && verbose && ratio < 1.0 && home != ""
}

nightly :: service(manual) {
  on_run proc(_run: afkd.Run) {
    if retry("cargo test", 5, pause=1s) { return }
    built := retry("cargo build")
    if !built { fail("cargo build failed") }
  }
}
"#;
    let annotated = config_dir(&[MAIN, ("apps/retry.afk", retry)]);
    assert_eq!(typecheck(annotated.path(), &[], &[]), "");
    let formatted = format(retry, support::agents()).unwrap();
    for given in [
        "tries := TRIES",
        "~pause := 5s",
        "~repo := Repo{",
        "~home := env.get(\"HOME\") ??",
    ] {
        assert!(formatted.contains(given), "{given} is not in {formatted}");
    }
    assert!(!formatted.contains(": float ="), "{formatted}");
    let inferred = config_dir(&[MAIN, ("apps/retry.afk", &formatted)]);
    assert_eq!(typecheck(inferred.path(), &[], &[]), "");
}

#[test]
fn quoted_identifier_keys_unquote() {
    let before = r#"SITES :: { "blog": 1, "web-ui": 2, "if": 3, "true": 4, "_x9": 5, "名前": 6 }
"#;
    let after = r#"SITES :: { blog: 1, "web-ui": 2, "if": 3, "true": 4, _x9: 5, "名前": 6 }
"#;
    assert_format(before, after);
}

// --- sh calls as $ lines ---------------------------------------------------------------

#[test]
fn a_bare_sh_statement_stays_a_call() {
    // A `$` line fails the run on a failure where a bare `sh(…)` does not (§7.9), so fmt
    // leaves the statement a call, wherever it stands.
    let before = r#"ship :: proc() {
  sh("git fetch origin master")
  sh(  "mkdir -p /srv/キャッシュ"  )
  sh("echo \"hi 日本\" && printf 'a\\tb' > \"$AFKD_SCRATCH_DIR/out.txt\"")
  with git.worktree("origin/main") {
    parallel {
      sh("cargo build --release --target x86_64-unknown-linux-gnu")
      sh("cargo doc --no-deps; echo } // done")
    }
  }
}
"#;
    let after = r#"ship :: proc() {
  sh("git fetch origin master")
  sh("mkdir -p /srv/キャッシュ")
  sh("echo \"hi 日本\" && printf 'a\\tb' > \"$AFKD_SCRATCH_DIR/out.txt\"")
  with git.worktree("origin/main") {
    parallel {
      sh("cargo build --release --target x86_64-unknown-linux-gnu")
      sh("cargo doc --no-deps; echo } // done")
    }
  }
}
"#;
    assert_format(before, after);
    assert_format(after, after);
}

#[test]
fn sh_values_become_dollar_values() {
    let before = r#"import "afkd"

ship :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  mut r := sh("cargo test --workspace")
  r = sh("cargo test --doc -- 名前")
  r = sh("(cd web && make)")
  _ = sh("make lint")
  mut _m := { k: r }
  _m["k"] = sh("make check")
  health := sh("curl -fsS http://localhost:8080/health")
  match health {
    Ok(_) => { }
    Err(_) => return health
  }
  return sh("cargo build --release")
}
"#;
    let after = r#"import "afkd"

ship :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  mut r := $ cargo test --workspace
  r = $ cargo test --doc -- 名前
  r = $ (cd web && make)
  _ = $ make lint
  mut _m := { k: r }
  _m["k"] = $ make check
  health := $ curl -fsS http://localhost:8080/health
  match health {
    Ok(_) => {}
    Err(_) => return health
  }
  return $ cargo build --release
}
"#;
    assert_format(before, after);
    // The `//` of the URL stayed shell text: no comment came out of it.
    assert!(!tree(after).contains("comment"), "{}", tree(after));
    for src in [before, after] {
        let dir = config_dir(&[MAIN, ("apps/ship.afk", src)]);
        assert_eq!(typecheck(dir.path(), &[], &[]), "", "{src}");
    }
}

#[test]
fn sh_inside_an_expression_stays_a_call() {
    let before = r#"probe :: proc() -> int {
  match sh("test -f v2.flag") {
    Ok(_) => {
      report(sh("git status --porcelain"))
    }
    Err(_) => {}
  }
  built := ok(sh("cargo check")) ?? fail("no check")
  out := (ok(sh("make")) ?? fail("no make")).stdout
  rs := [sh("make a"), sh("make b")]
  head, tail := split((ok(sh("ls")) ?? fail("no ls")).stdout)
  total = total + len((ok(sh("wc -l")) ?? fail("no wc")).stdout)
  len((ok(sh("make")) ?? fail("no make")).stdout)
}
"#;
    // The `sh` calls stay calls; the `ok` around them is a step.
    let canonical = r#"probe :: proc() -> int {
  match sh("test -f v2.flag") {
    Ok(_) => {
      report(sh("git status --porcelain"))
    }
    Err(_) => {}
  }
  built := sh("cargo check") |> ok ?? fail("no check")
  out := (sh("make") |> ok ?? fail("no make")).stdout
  rs := [sh("make a"), sh("make b")]
  head, tail := split((sh("ls") |> ok ?? fail("no ls")).stdout)
  total = total + len((sh("wc -l") |> ok ?? fail("no wc")).stdout)
  len((sh("make") |> ok ?? fail("no make")).stdout)
}
"#;
    assert_format(before, canonical);
}

#[test]
fn sh_with_options_stays_a_call() {
    let canonical = r#"ship :: proc() {
  sh("cargo test", timeout=30m)
  sh("npm run dev", detached=true)
  out := sh("git rev-parse HEAD", capture=true)
  sh("make", cwd="/srv/リポジトリ")
  _ = sh("make", env={ CI: "1" })
}
"#;
    assert_format(canonical, canonical);
}

#[test]
fn exec_stays_a_call() {
    // An `exec` list is data, never a `$` line, and an option keeps any `sh` call: fmt
    // rewrites only an option-less plain `sh` string.
    let canonical = r##"import "afkd"

ship :: proc(dir: str) -> result[afkd.Process_Result, afkd.Process_Error] {
  mut _r := exec(["cargo", "test", "--manifest-path", "#{dir}/Cargo.toml"])
  _ = exec(["make", "lint — 日本"])
  _r = exec(["a b", "$HOME", ";ls"], timeout=1h)
  _r = sh("cargo test", timeout=30m)
  _ = sh("make", capture=false)
  exec(["make"])
}
"##;
    assert_format(canonical, canonical);
    let dir = config_dir(&[MAIN, ("apps/ship.afk", canonical)]);
    assert_eq!(typecheck(dir.path(), &[], &[]), "");
}

#[test]
fn sh_of_a_constant_stays_a_call() {
    let canonical = r#"CMD :: "make"

ship :: proc(cmd: str) {
  sh(CMD)
  r := sh(cmd)
}
"#;
    assert_format(canonical, canonical);
}

#[test]
fn sh_of_a_backtick_string_stays_a_call() {
    let canonical = "deploy :: proc() {
  sh(`
    ./upload target/release/app
    `
  )
}
";
    assert_format(canonical, canonical);
}

#[test]
fn sh_with_interpolation_stays_a_call() {
    // `sh` inserts `#{path}` as it is, a `$` line shell-quotes it; a literal `#{` keeps
    // the call too.
    let canonical = r#"ship :: proc(path: str) {
  sh("touch #{path}")
  r := sh("cp -r #{path} /srv/キャッシュ")
  sh("echo ##{x}")
}
"#;
    assert_format(canonical, canonical);
}

#[test]
fn an_sh_call_through_a_local_named_sh_stays_a_call() {
    // A proc that binds `sh` anywhere, as a parameter, a loop variable or a local in the
    // block of an `if` value, keeps every `sh("…")` in it as written; one that binds none
    // has its call become the `$` value.
    let kept = r#"ship :: proc(sh: proc(cmd: str) -> str) {
  out := sh("make check")
  $ echo #{out}
}

tidy :: proc(cmds: list[str]) {
  for sh in cmds {
    $ echo #{sh}
  }
  r := sh("make lint")
  _ = r
}

gate :: proc(ok: bool, runner: proc(cmd: str) -> str) -> str {
  x := if ok {
    sh := runner
    out := sh("make check — 日本")
    out
  } else {
    ""
  }
  x
}
"#;
    let before =
        format!("{kept}\nbuild :: proc() {{\n  out := sh(\"make check\")\n  _ = out\n}}\n");
    let after = format!("{kept}\nbuild :: proc() {{\n  out := $ make check\n  _ = out\n}}\n");
    assert_format(&before, &after);
}

#[test]
fn sh_a_dollar_line_cannot_spell_stays_a_call() {
    let canonical = "ship :: proc() {
  sh(\"printf 'a\\nb'\")
  sh(\"cut -d '\\t' -f1 data.tsv\")
  sh(\"cut -d '\t' -f1 data.tsv\")
  sh(\" make\")
  sh(\"make \")
  sh(\"\")
  sh(\"echo \\\\\")
}
";
    assert_format(canonical, canonical);
}

#[test]
fn a_trailing_comment_moves_above_the_dollar_line() {
    let before = r#"ship :: proc() {
  fetch()

  // the build itself
  _ = sh("make") // runs the build

  _ = sh("make install") /* as root */
  r := sh("make test") // the suite, 日本
  match r {
    Ok(_) => { }
    Err(_) => {
      _ = sh("make clean")   // start over
    }
  }
}
"#;
    let after = r"ship :: proc() {
  fetch()

  // the build itself
  // runs the build
  _ = $ make

  /* as root */
  _ = $ make install
  // the suite, 日本
  r := $ make test
  match r {
    Ok(_) => {}
    Err(_) => {
      // start over
      _ = $ make clean
    }
  }
}
";
    assert_format(before, after);
    // A blank line between the leading comment and the call stays before the moved one.
    assert_format(
        "ship :: proc() {\n  // first\n\n  _ = sh(\"make\") // why\n}\n",
        "ship :: proc() {\n  // first\n\n  // why\n  _ = $ make\n}\n",
    );
}

#[test]
fn a_comment_inside_the_call_keeps_the_call() {
    let canonical = r#"ship :: proc() {
  sh(
    "make", // why
  )
  sh(
    // why
    "make",
  )
  sh(
    /* why */ "make",
  )
}
"#;
    assert_format(canonical, canonical);
}

#[test]
fn a_one_line_block_holding_the_call_expands() {
    let before = r#"nightly :: service(daily) {
  at [ "02:30" ]
  on_run proc(run: afkd.Run) { _ = sh("make") }
}

watch :: service(manual) { on_run proc(run: afkd.Run) { _ = sh("make watch") } }

ship :: proc(ok: bool) -> afkd.Process_Result? {
  if ok { return sh("make") }
  for _ in 0..<2 { _ = sh("cargo test -- --nocapture 名前") }
  with git.worktree("origin/main") { parallel { _ = sh("make a") } }
  nil
}
"#;
    let after = r#"nightly :: service(daily) {
  at "02:30"

  on_run proc(run: afkd.Run) {
    _ = $ make
  }
}

watch :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = $ make watch
  }
}

ship :: proc(ok: bool) -> afkd.Process_Result? {
  if ok {
    return $ make
  }
  for _ in 0..<2 {
    _ = $ cargo test -- --nocapture 名前
  }
  with git.worktree("origin/main") {
    parallel {
      _ = $ make a
    }
  }
  nil
}
"#;
    assert_format(before, after);
}

// --- As written ----------------------------------------------------------------------

#[test]
fn if_else_keeps_close_brace_and_else_on_one_line() {
    let before = r#"plan :: proc(verdict: str) {
  if verdict == "blocked" {
    fail("card unimplementable as written")
  }   else if verdict == "rejected" {
    fail("plan not approved within retries")
  }else{
    fail("no verdict")
  }
}
"#;
    let after = r#"plan :: proc(verdict: str) {
  if verdict == "blocked" {
    fail("card unimplementable as written")
  } else if verdict == "rejected" {
    fail("plan not approved within retries")
  } else {
    fail("no verdict")
  }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_result_of_nil_prints_as_written() {
    let before = "import \"std:fs\"\n\nmake :: proc(p: str) -> result[  nil,fs.Error ] {\n  \
                  match fs.make_dir(p) {Ok()=>Ok();Err(e)=>Err(e)}\n}\n";
    let after = "import \"std:fs\"\n\nmake :: proc(p: str) -> result[nil, fs.Error] {\n  \
                 match fs.make_dir(p) {\n    Ok() => Ok()\n    Err(e) => Err(e)\n  }\n}\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn an_ok_with_no_value_is_kept_as_a_value_and_as_a_pattern() {
    // `Ok()` is how a result that gives nothing is built and matched: `fmt` writes no space in
    // the empty parentheses and adds no `nil` or `_` inside them.
    let before = "tidy :: proc(dir: str) -> result[nil, str] {\n  if dir == \"\" {\n    return Err( \"no directory — ディレクトリなし\" )\n  }\n  Ok( )\n}\n\n\
                  said :: proc(r: result[nil, str]) -> str {\n  match r {Ok( )=>\"done ✓\";Err(why)=>why}\n}\n";
    let after = "tidy :: proc(dir: str) -> result[nil, str] {\n  if dir == \"\" {\n    return Err(\"no directory — ディレクトリなし\")\n  }\n  Ok()\n}\n\n\
                 said :: proc(r: result[nil, str]) -> str {\n  match r {\n    Ok() => \"done ✓\"\n    Err(why) => why\n  }\n}\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_match_prints_one_arm_per_line_and_keeps_its_comments() {
    let before = r#"lane_of :: proc(name: str) -> result[  int,str ] {
  Err("no lane — 日本")
}

route :: proc(name: str) -> int {
  match lane_of(name) {Ok(_)=>fail("known")
  Err(_)=>{}}
  match lane_of(name) { Ok(lane)=>lane;Err( e )=>{ fail("✗ #{e}") } }
}

watch :: proc(name: str) {
  // before the match
  match lane_of(name) {
      Ok(lane)  =>  $ echo #{lane}

      // leading the err arm
      Err(e)=>{ // after its brace
        $ echo #{e}
      }   // trailing the err arm
      // before the close
  }
}
"#;
    let after = r#"lane_of :: proc(name: str) -> result[int, str] {
  Err("no lane — 日本")
}

route :: proc(name: str) -> int {
  match lane_of(name) {
    Ok(_) => fail("known")
    Err(_) => {}
  }
  match lane_of(name) {
    Ok(lane) => lane
    Err(e) => { fail("✗ #{e}") }
  }
}

watch :: proc(name: str) {
  // before the match
  match lane_of(name) {
    Ok(lane) => $ echo #{lane}

    // leading the err arm
    Err(e) => {
      // after its brace
      $ echo #{e}
    } // trailing the err arm
    // before the close
  }
}
"#;
    assert_format_keeps_values(before, after);
}

/// An `if`, `match` or `with` value prints as its statement does: a one-line `if` stays on
/// one line, a `match` lays its arms out one per line under the statement, and a block
/// laid out over lines inside a call's arguments or a map lines up one indent in, its
/// comments kept. A one-line block holding a `match` value is laid out over lines.
#[test]
fn fmt_prints_if_match_and_with_values() {
    let before = r##"label :: proc(name: str, urgent: bool, r: result[int, str]) -> str {
  word := if urgent {"!"}else{ "." }
  lane := match r { Ok(v)=>v; Err(_)=>0 }
  io.println(if urgent {
      tag := "!"
      "#{tag}#{name}"
  } else {
          name
  })
  m := { title: if urgent {
    // a comment inside a value branch
    prefix := "至急"
    "#{prefix} #{name}"
  } else { name }, lane: "ops" }
  if urgent { x := match r { Ok(v) => v; Err(_) => 0 } }
  size := with fs.temp_dir() {  len(name)  }
  "#{word} #{lane} #{size}"
}
"##;
    let after = r##"label :: proc(name: str, urgent: bool, r: result[int, str]) -> str {
  word := if urgent { "!" } else { "." }
  lane := match r {
    Ok(v) => v
    Err(_) => 0
  }
  io.println(
    if urgent {
      tag := "!"
      "#{tag}#{name}"
    } else {
      name
    },
  )
  m := {
    title: if urgent {
      // a comment inside a value branch
      prefix := "至急"
      "#{prefix} #{name}"
    } else { name },
    lane: "ops",
  }
  if urgent {
    x := match r {
      Ok(v) => v
      Err(_) => 0
    }
  }
  size := with fs.temp_dir() { len(name) }
  "#{word} #{lane} #{size}"
}
"##;
    assert_format_keeps_values(before, after);
}

/// A `jailed` block prints as `with` does: `jailed NAME { … }` as a statement and as a value,
/// a bare name or a package's, a one-line block staying on one line.
#[test]
fn fmt_prints_a_jailed_block_as_a_statement_and_as_a_value() {
    let before = r##"build :: proc(dir: str) -> str {
  jailed   work_jail{
    $ cargo test
  }
  report := jailed ops.locked {  len(dir)  }
  note := jailed work_jail {
    // read back what the build wrote
    path := "#{dir}/日本.txt"
    "#{path} ✓"
  }
  "#{report} #{note}"
}
"##;
    let after = r##"build :: proc(dir: str) -> str {
  jailed work_jail {
    $ cargo test
  }
  report := jailed ops.locked { len(dir) }
  note := jailed work_jail {
    // read back what the build wrote
    path := "#{dir}/日本.txt"
    "#{path} ✓"
  }
  "#{report} #{note}"
}
"##;
    assert_format_keeps_values(before, after);
}

/// A `parallel` value prints as the statement does, its branches one per line, and a
/// `return` of one stays, for the statement it would read back as gives no value.
#[test]
fn fmt_prints_a_parallel_value_and_keeps_the_return_of_one() {
    let before = r#"fetch :: proc(sites: list[str]) -> list[str] {
  web, api := parallel {   build("web")
    {
      $ cargo build
      fs.read_file("日本.txt")
    }
  }
  reports := parallel(max=4) for site in sites {  fetch(site)  }
  _ = parallel { build("docs") }
  if urgent { docs := parallel { build("docs") } }
  return parallel for site in sites { fetch(site) }
}
"#;
    // A block that holds a `parallel` value is never one line, as its own block may be.
    let after = r#"fetch :: proc(sites: list[str]) -> list[str] {
  web, api := parallel {
    build("web")
    {
      $ cargo build
      fs.read_file("日本.txt")
    }
  }
  reports := parallel(max=4) for site in sites { fetch(site) }
  _ = parallel { build("docs") }
  if urgent {
    docs := parallel { build("docs") }
  }
  return parallel for site in sites { fetch(site) }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn fmt_drops_a_trailing_return_and_keeps_an_early_one() {
    let before = r##"import "afkd"
import "std:fs"
import "std:int"
import "std:io"

Repo :: struct { name: str, stars: int }

Lane :: enum { Fast, Slow }

count :: proc(xs: list[str]) -> int {
  if len(xs) == 0 {
    return 0 // 空のとき
  }
  return len(xs) // 件数
}

sign :: proc(n: int) -> str {
  if n < 0 {
    return "minus — 負"
  } else if n == 0 {
    return "zero"
  } else {
    io.println("plus #{int.to_str(n)}")
    return "plus"
  }
}

parse :: proc(s: str) -> result[int, str] {
  helper :: proc(why: str) -> str {
    return "no — #{why}"
  }
  return Err(helper(s))
}

route :: proc(s: str) -> int {
  match parse(s) {
    Ok(v) => return v
    Err(e) => {
      io.println("✗ #{e}")
      return -1
    }
  }
}

make_repo :: proc(name: str) -> Repo {
  return Repo{ name, stars: 0 }
}

pick_lane :: proc() -> Lane {
  return Fast
}

version :: proc() -> str {
  with fs.temp_dir() {
    return ok(fs.read_file("VERSION")) ?? "0.0.0"
  }
}

pair :: proc() -> int, str {
  return 1, "二"
}

check :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  return sh("cargo test")
}

workspace :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  return $ cargo test --workspace
}

table :: proc() -> map[str, str] {
  return { "日本": "✓" }
}

leave :: proc(n: int) {
  if n > 0 {
    return
  }
  io.println("#{int.to_str(n)}")
}

Target :: struct { pick: proc(xs: list[str]) -> str }

STAGING :: Target {
  pick proc(xs: list[str]) {
    return xs[0] ?? ""
  }
}
"##;
    let after = r##"import "afkd"
import "std:fs"
import "std:int"
import "std:io"

Repo :: struct { name: str, stars: int }

Lane :: enum { Fast, Slow }

count :: proc(xs: list[str]) -> int {
  if len(xs) == 0 {
    return 0 // 空のとき
  }
  len(xs) // 件数
}

sign :: proc(n: int) -> str {
  if n < 0 {
    "minus — 負"
  } else if n == 0 {
    "zero"
  } else {
    io.println("plus #{int.to_str(n)}")
    "plus"
  }
}

parse :: proc(s: str) -> result[int, str] {
  helper :: proc(why: str) -> str {
    "no — #{why}"
  }
  Err(helper(s))
}

route :: proc(s: str) -> int {
  match parse(s) {
    Ok(v) => v
    Err(e) => {
      io.println("✗ #{e}")
      -1
    }
  }
}

make_repo :: proc(name: str) -> Repo {
  Repo{ name, stars: 0 }
}

pick_lane :: proc() -> Lane {
  Fast
}

version :: proc() -> str {
  with fs.temp_dir() {
    fs.read_file("VERSION") |> ok ?? "0.0.0"
  }
}

pair :: proc() -> int, str {
  return 1, "二"
}

check :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  return $ cargo test
}

workspace :: proc() -> result[afkd.Process_Result, afkd.Process_Error] {
  return $ cargo test --workspace
}

table :: proc() -> map[str, str] {
  return { "日本": "✓" }
}

leave :: proc(n: int) {
  if n > 0 {
    return
  }
  io.println("#{int.to_str(n)}")
}

Target :: struct { pick: proc(xs: list[str]) -> str }

STAGING :: Target {
  pick proc(xs: list[str]) {
    return xs[0] ?? ""
  }
}
"##;
    assert_format(before, after);
    assert_eq!(afkd_lang::droppable_returns(before).len(), 11, "{before}");
    assert_eq!(afkd_lang::droppable_returns(after), [], "{after}");
    // Either way the program checks clean and means the same.
    for src in [before, after] {
        let dir = config_dir(&[MAIN, ("apps/ship.afk", src)]);
        assert_eq!(typecheck(dir.path(), &[], &[]), "", "{src}");
    }
}

#[test]
fn fmt_drops_a_bare_return_that_ends_a_proc_that_returns_nothing() {
    let before = r##"import "std:io"

Lane :: enum { Fast, Slow }

note :: proc(lane: Lane) {
  io.println("レーン #{lane}")
  return // 済み
}

outer :: proc() {
  inner :: proc(n: int) {
    io.println("内 #{n}")
    // 終わり
    return // 済み
  }
  inner(1)
}

pick :: proc(n: int) {
  if n > 0 {
    io.println("正")
    return // 済み
  } else {
    io.println("負")
  }
}

on :: proc(lane: Lane) {
  match lane {
    Fast => io.println("速")
    Slow => return // 済み
  }
}

early :: proc(n: int) {
  if n < 0 {
    return
  }
  io.println("#{n}")
}

inline :: proc() {
  f := proc() {
    io.println("中")
    return
  }
  f()
}

stop :: proc() -> ! {
  return
}
"##;
    let after = r##"import "std:io"

Lane :: enum { Fast, Slow }

note :: proc(lane: Lane) {
  io.println("レーン #{lane}")
  // 済み
}

outer :: proc() {
  inner :: proc(n: int) {
    io.println("内 #{n}")
    // 終わり
    // 済み
  }
  inner(1)
}

pick :: proc(n: int) {
  if n > 0 {
    io.println("正")
    // 済み
  } else {
    io.println("負")
  }
}

on :: proc(lane: Lane) {
  match lane {
    Fast => io.println("速")
    Slow => {} // 済み
  }
}

early :: proc(n: int) {
  if n < 0 {
    return
  }
  io.println("#{n}")
}

inline :: proc() {
  f := proc() {
    io.println("中")
    return
  }
  f()
}

stop :: proc() -> ! {
  return
}
"##;
    // The statement goes, so the two trees differ by it alone, and the comments stay.
    assert_format(before, after);
    // The four that end a declared proc, one of them nested, in a branch and in an arm:
    // `note`, `inner`, `pick` and `on`.
    assert_eq!(afkd_lang::droppable_returns(before).len(), 4, "{before}");
    assert_eq!(afkd_lang::droppable_returns(after), [], "{after}");
}

#[test]
fn a_return_nil_that_ends_a_proc_formats_to_a_nil_that_loads() {
    // A proc that returns early and ends in `return nil`: the last one drops to a bare `nil`.
    let before = r#"f :: proc(x: int) -> str? { if x > 0 { return "y" }; return nil }
"#;
    let after = r#"f :: proc(x: int) -> str? {
  if x > 0 { return "y" }
  nil
}
"#;
    assert_format(before, after);
    for src in [before, after] {
        let dir = config_dir(&[MAIN, ("apps/f.afk", src)]);
        assert_eq!(typecheck(dir.path(), &[], &[]), "", "{src}");
    }

    // Each block of a trailing `if`/`else`, `match` and `with`, a local proc, and an inline
    // proc with a written `-> str?`, whose values hold non-ASCII text.
    let before = r#"import "std:fs"
import "std:int"

lane_of :: proc(x: int) -> result[int, str] {
  Ok(x)
}

by_if :: proc(x: int) -> str? {
  if x > 0 {
    return "正 — #{int.to_str(x)}"
  } else {
    return nil
  }
}

by_match :: proc(x: int) -> str? {
  match lane_of(x) {
    Ok(v) => return "値 #{int.to_str(v)}"
    Err(_) => return nil
  }
}

by_match_block :: proc(x: int) -> str? {
  match lane_of(x) {
    Ok(_) => return nil
    Err(e) => {
      return "誤 — #{e}"
    }
  }
}

by_with :: proc(x: int) -> str? {
  with fs.temp_dir() {
    if x > 0 {
      return "温 ✓"
    }
    return nil
  }
}

with_local :: proc(x: int) -> str? {
  inner :: proc(y: int) -> str? {
    if y > 0 { return "内 ✓" }
    return nil
  }
  return inner(x)
}

apply :: proc(pick: proc(y: int) -> str?, x: int) -> str? {
  return pick(x)
}

with_inline :: proc(x: int) -> str? {
  return apply(proc(y: int) -> str? {
    if y > 0 { return "中 — ✓" }
    return nil
  }, x)
}
"#;
    let after = format(before, support::agents()).unwrap();
    assert_eq!(
        after.matches("return nil").count(),
        0,
        "every trailing `return nil` drops: {after}"
    );
    assert_eq!(format(&after, support::agents()).as_deref(), Ok(&*after));
    for src in [before, after.as_str()] {
        let dir = config_dir(&[MAIN, ("apps/f.afk", src)]);
        assert_eq!(typecheck(dir.path(), &[], &[]), "", "{src}");
    }
}

#[test]
fn a_proc_type_that_does_not_fit_breaks_its_parameters_one_a_line() {
    // A struct whose proc-typed field is 137 columns on one line.
    let before = r#"import "afkd"

Project :: struct {
  run_tool_command: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> result[afkd.Process_Result, afkd.Process_Error],
}
"#;
    let after = r#"import "afkd"

Project :: struct {
  run_tool_command: proc(
    cmd: str,
    cwd: str,
    ~env: map[str, str],
    ~timeout: duration,
  ) -> result[afkd.Process_Result, afkd.Process_Error],
}
"#;
    assert_format(before, after);
    for src in [before, after] {
        assert!(
            src.lines().any(|line| line.chars().count() > 100) == (src == before),
            "{src}"
        );
        let dir = config_dir(&[MAIN, ("apps/f.afk", src)]);
        assert_eq!(typecheck(dir.path(), &[], &[]), "", "{src}");
    }

    // A short proc type stays on one line.
    let short = "Hooks :: struct {\n  done: proc(code: int, why: str) -> bool,\n}\n";
    assert_format(short, short);

    // A long one is a struct field too, and a trailing comment goes after its last line.
    let before = r#"import "afkd"

Tools :: struct {
  run_tool_command: proc(cmd: str, cwd: str, env: map[str, str], timeout: duration, label: str) -> result[afkd.Process_Result, afkd.Process_Error], // 道具 ✓
  name: str,
}
"#;
    let after = r#"import "afkd"

Tools :: struct {
  run_tool_command: proc(
    cmd: str,
    cwd: str,
    env: map[str, str],
    timeout: duration,
    label: str,
  ) -> result[afkd.Process_Result, afkd.Process_Error], // 道具 ✓
  name: str,
}
"#;
    assert_format(before, after);

    // A proc declaration's parameter: the outer list breaks first, the inner one only when
    // its line still does not fit.
    let before = r#"import "afkd"

run_with :: proc(label: str, _runner: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> result[afkd.Process_Result, afkd.Process_Error]) {
  $ echo #{label}
}
"#;
    let after = r#"import "afkd"

run_with :: proc(
  label: str,
  _runner: proc(
    cmd: str,
    cwd: str,
    ~env: map[str, str],
    ~timeout: duration,
  ) -> result[afkd.Process_Result, afkd.Process_Error],
) {
  $ echo #{label}
}
"#;
    assert_format(before, after);
    let dir = config_dir(&[MAIN, ("apps/f.afk", after)]);
    assert_eq!(typecheck(dir.path(), &[], &[]), "", "{after}");

    // An optional proc, in parentheses, and a proc type nested in a proc type's parameter.
    let before = r#"import "afkd"

Hooks :: struct {
  after_command: (proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> result[afkd.Process_Result, afkd.Process_Error])?,
  wrap: proc(inner: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> bool, label: str) -> bool,
}
"#;
    let after = r#"import "afkd"

Hooks :: struct {
  after_command: (proc(
    cmd: str,
    cwd: str,
    ~env: map[str, str],
    ~timeout: duration,
  ) -> result[afkd.Process_Result, afkd.Process_Error])?,
  wrap: proc(
    inner: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration) -> bool,
    label: str,
  ) -> bool,
}
"#;
    assert_format(before, after);
    let dir = config_dir(&[MAIN, ("apps/f.afk", after)]);
    assert_eq!(typecheck(dir.path(), &[], &[]), "", "{after}");

    // An alias keeps its type on its line, however long (§5.12).
    let alias = "Step :: proc(cmd: str, cwd: str, ~env: map[str, str], ~timeout: duration, ~label: str) -> bool\n";
    assert_format(alias, alias);
}

#[test]
fn shell_lines_are_untouched() {
    let before = "prep :: proc() {
      $   git reset   --hard   // not a comment
    $ touch $AFKD_SCRATCH_DIR/plan.md \\
        $AFKD_SCRATCH_DIR/*.ok   \t
    $ echo \"#{RELEASE}\" ; echo 名前 }
}
";
    let after = "prep :: proc() {
  $   git reset   --hard   // not a comment
  $ touch $AFKD_SCRATCH_DIR/plan.md \\
        $AFKD_SCRATCH_DIR/*.ok   \t
  $ echo \"#{RELEASE}\" ; echo 名前 }
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn shell_values_are_untouched_after_their_operator() {
    // One blank follows the operator; from `$` on, every byte is the shell's, a line
    // past the width limit and a continuation's own indentation included.
    let long = "x".repeat(110);
    let before = format!(
        "prep :: proc(name: str) -> result[afkd.Process_Result, afkd.Process_Error] {{
  status :=$   git status   --porcelain   // the shell's
     _ =   $ docker stop #{{name}}
  m := {{ k: status }}
  m.k   =  $ echo 名前 }} ; echo \"#{{name}}\" {long}
  a, b := $ ls
    return    $ cargo test \\
        --workspace   \t
}}
"
    );
    let after = format!(
        "prep :: proc(name: str) -> result[afkd.Process_Result, afkd.Process_Error] {{
  status := $   git status   --porcelain   // the shell's
  _ = $ docker stop #{{name}}
  m := {{ k: status }}
  m.k = $ echo 名前 }} ; echo \"#{{name}}\" {long}
  a, b := $ ls
  return $ cargo test \\
        --workspace   \t
}}
"
    );
    assert_format_keeps_values(&before, &after);
}

#[test]
fn backtick_strings_reindent_with_their_block() {
    let before = r##"deploy :: proc() {
    out := sh(```
        set -e

        echo "#{RELEASE}" → 出力
          cargo test --workspace
        ```
    )
    doc := ``````
          ```
          fenced, two deeper than its fence
          ```
        ``````
}
"##;
    let after = r##"deploy :: proc() {
  out := sh(```
      set -e

      echo "#{RELEASE}" → 出力
        cargo test --workspace
      ```
  )
  doc := ``````
        ```
        fenced, two deeper than its fence
        ```
      ``````
}
"##;
    assert_format_keeps_values(before, after);
}

#[test]
fn an_agent_call_keeps_its_backtick_prompt_inside_the_parentheses() {
    // A backtick string's closing fence ends its line, so the call's `)` goes on the line
    // after it, at the statement's indent, as for `sh(```…```)`.
    let before = r#"import "ai:claude"

critic :: claude.agent(model="opus")

review :: proc(diff: str) -> str {
      reply := ask critic(``
          Is this plan safe to ship? — 出荷できる?
            `#{diff}` is the diff.
          ``
            )
  ok(reply) ?? fail("critic: no reply")
}
"#;
    let after = r#"import "ai:claude"

critic :: claude.agent(model="opus")

review :: proc(diff: str) -> str {
  reply := ask critic(``
      Is this plan safe to ship? — 出荷できる?
        `#{diff}` is the diff.
      ``
  )
  reply |> ok ?? fail("critic: no reply")
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn an_ask_prints_before_its_call_and_round_trips() {
    // `ask` stays in front of the call it marks, whatever sits around it: a field read off
    // the agent, settings for the one call, a `??` fallback and a `match` over the reply.
    let before = r#"review :: proc(c: Crew, p: str) -> str {
  said :=   ok(ask   c.critic( p,model="opus",timeout=2h ))   ??   ""
  match   ask   chat( "and now?" )   {
    Ok(v) => said + v
    Err(e) => fail(e.message)
  }
}
"#;
    let after = r#"review :: proc(c: Crew, p: str) -> str {
  said := ok(ask c.critic(p, model="opus", timeout=2h)) ?? ""
  match ask chat("and now?") {
    Ok(v) => said + v
    Err(e) => fail(e.message)
  }
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn quoted_strings_and_numbers_keep_their_spelling() {
    let before = r#"LIMITS :: [1_000, 1_250.50, 500ms, -0.0, 007]
TAB :: "a\tb ##{x} \"q\" #{  LIMITS[0]  }"
"#;
    let after = r#"LIMITS :: [1_000, 1_250.50, 500ms, -0.0, 007]
TAB    :: "a\tb ##{x} \"q\" #{  LIMITS[0]  }"
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn backtick_strings_in_tab_indented_blocks_copy_verbatim() {
    // The lexer compares a backtick string's indentation byte for byte, so one indented
    // with tabs is copied as written; only the line its opening fence is on moves.
    let before = "build :: proc() {\n\tsh(```\n\t\tcargo build\n\t\t  --release\n\t\t```\n\t)\n}\n";
    let after = "build :: proc() {\n  sh(```\n\t\tcargo build\n\t\t  --release\n\t\t```\n  )\n}\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn shebang_crlf_and_comment_placements() {
    // `/* the field */` trails `cfg.name`, which ends where its statement does, so it
    // is the statement's own trailing comment and aligns with `w`'s.
    let before = "#!/usr/bin/env afk\r\n// top\r\nA :: [\r\n  1, // one\r\n  // before two\r\n  2,\r\n  // end of list\r\n]\r\nf :: proc() {\r\n  x := (1 /* mid */ + 2)\r\n  y := (1 + // why\r\n    2)\r\n  z := max(/* lo */ 1, 2)\r\n  v := cfg./* the field */name\r\n  w := 1 // after v's\r\n  /* a block\r\n     comment */\r\n  // end of block\r\n}\r\n";
    let after = "#!/usr/bin/env afk
// top
A :: [
  1, // one
  // before two
  2,
  // end of list
]

f :: proc() {
  x := (1 /* mid */ + 2)
  y := (
    1 + // why
    2
  )
  z := max(
    /* lo */ 1,
    2,
  )
  v := cfg.name /* the field */
  w := 1        // after v's
  /* a block
     comment */
  // end of block
}
";
    assert_format_keeps_values(before, after);
}

// --- What follows a backtick string --------------------------------------------------

#[test]
fn a_fenced_argument_hugs_its_call() {
    // The proc of `tests/conformance/syntax/line_break_inside_an_item.afk`, its second
    // call bare, which the parser reads as one-line argument lists.
    let canonical = "p :: proc() {
  r := sh(`
    cargo build --release
    `
  )
  sh(`
    echo 名前 🦀
    `
  , timeout=5m)
}
";
    assert_format_keeps_values(canonical, canonical);
    // Four-space statements: the strings move with their opening line, by -2.
    let four = "p :: proc() {
    r := sh(`
      cargo build --release
      `
    )
    sh(`
      echo 名前 🦀
      `
    , timeout=5m)
}
";
    assert_format_keeps_values(four, canonical);
    // A string four deeper than its opening line stays four deeper.
    let deeper = "p :: proc() {
    r := sh(`
        cargo build --release
        `
    )
}
";
    let after = "p :: proc() {
  r := sh(`
      cargo build --release
      `
  )
}
";
    assert_format_keeps_values(deeper, after);
}

#[test]
fn a_call_written_broken_around_a_fenced_argument_joins() {
    let before = "p :: proc() {
  sh(
    `
      echo 名前 🦀
      `
    ,
  )
}
";
    let after = "p :: proc() {
  sh(`
    echo 名前 🦀
    `
  )
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn fenced_list_items() {
    let one = "ONE :: [
  `
    make all
    `
  ,
]
";
    let one_after = "ONE :: [`
  make all
  `
]
";
    assert_format_keeps_values(one, one_after);
    let two = "TWO :: [
  `
    make all
    `
  ,
  `
    make install
    `
  ,
]
";
    let two_after = "TWO :: [`
  make all
  `
, `
  make install
  `
]
";
    assert_format_keeps_values(two, two_after);
}

#[test]
fn fenced_map_and_struct_literal_values() {
    let before = "HOOKS :: {
  run: `
    make all
    `
  ,
}
main :: proc() -> Repo {
  Repo{
    script: `
    make all
    `
  ,
    n: 1,
  }
}
";
    let after = "HOOKS :: { run: `
  make all
  `
}

main :: proc() -> Repo {
  Repo{ script: `
  make all
  `
  , n: 1 }
}
";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_fenced_left_operand_leads_the_follower_with_its_operator() {
    let before = "PROMPT :: (`
  Review the tree.
  `
  == \"Write review.ok if sound.\")
TRIMMED :: (`
  名前 🦀
  `
    .trim())
";
    let after = "PROMPT :: (`
  Review the tree.
  `
== \"Write review.ok if sound.\")
TRIMMED :: (`
  名前 🦀
  `
.trim())
";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_broken_list_puts_a_fenced_items_comma_on_its_own_line() {
    let long = quoted(99);
    let before = format!("STEPS :: [ `\n  make all\n  `\n, {long} ]\n");
    let after = format!("STEPS :: [\n  `\n    make all\n    `\n  ,\n  {long},\n]\n");
    assert_format_keeps_values(&before, &after);
    let before = "CHECKS :: [ `\n  make check\n  `\n, \"lint\" /* fast */ ]\n";
    let after = "CHECKS :: [\n  `\n    make check\n    `\n  ,\n  \"lint\", /* fast */\n]\n";
    assert_format_keeps_values(before, after);
}

#[test]
fn a_trailing_comment_after_a_fenced_call_stays_on_the_follower_line() {
    let before = "p :: proc() {
  sh(`
    echo 名前 🦀
    `
  )   // why
  done := 1 // short
}
";
    let after = "p :: proc() {
  sh(`
    echo 名前 🦀
    `
  ) // why
  done := 1 // short
}
";
    assert_format_keeps_values(before, after);
}

// --- Settings lists -------------------------------------------------------------------

#[test]
fn settings_lists_print_bare() {
    // The first spelling formats to the second, whose hand-wrapped `ignore`
    // joins since it fits; both read as the same settings (`ir.rs`).
    assert_format(support::BRACKETED_LISTS, support::FORMATTED_LISTS);
    assert_format(support::BARE_LISTS, support::FORMATTED_LISTS);
    // A list of one is its item, and the empty list keeps its brackets, in a nested body
    // as in a definition's.
    assert_format(
        "top :: service(manual) {\n  match [ \"設計/**/*.md\" ]\n  ignore [ ]\n  keys { global { quit [ \"ctrl-q\" ] } }\n}\n",
        "top :: service(manual) {\n  match  \"設計/**/*.md\"\n  ignore []\n  keys { global { quit \"ctrl-q\" } }\n}\n",
    );
}

#[test]
fn a_settings_list_too_long_for_a_line_wraps_under_its_first_item() {
    let before = r##"work_jail :: jail {
  network    "*:443"
  read_only  [ "/usr/", "/etc/ssl/", "/etc/resolv.conf", "/srv/リポジトリ/設計 ノート/", "#{HOME}/.cargo/" ]
  read_write [ REPO ]
}
"##;
    let after = r##"work_jail :: jail {
  network "*:443"
  read_only "/usr/",
            "/etc/ssl/",
            "/etc/resolv.conf",
            "/srv/リポジトリ/設計 ノート/",
            "#{HOME}/.cargo/"
  read_write REPO
}
"##;
    assert_format(before, after);
}

#[test]
fn comments_in_a_settings_list_stay_with_their_items() {
    // A comment after an item breaks the list, and one on a line of its own stays there;
    // one after the last item is the setting's, so the list joins and the comment aligns.
    let before = r#"w :: service(fswatch) {
  paths [
    "docs", // the manual
    "README.md",
  ]
  ignore [
    "a",
    // build output
    "target/**",
  ]
  match [
    "**/*.md",
    "**/*.rs", // top level ✓
  ]
  events [ ]
}
"#;
    let after = r#"w :: service(fswatch) {
  paths "docs", // the manual
        "README.md"
  ignore "a",
         // build output
         "target/**"
  match  "**/*.md", "**/*.rs" // top level ✓
  events []
}
"#;
    assert_format(before, after);
}

#[test]
fn a_settings_list_keeps_brackets_where_bare_would_read_otherwise() {
    // A map first would open a body, a comment before the first item has no place after
    // the key, a list or map alone or a commented item alone would lose what it is, and
    // a backtick string before the last item ends its line before the `,`. One ending
    // the list prints bare.
    let before = r#"w :: service(fswatch) {
  env [ { a: 1 }, { b: 2 } ]
  paths [ /* the docs */ "docs", "README.md" ]
  match [ "**/*.md", // markdown
  ]
  deep [ [ "a" ] ]
  one [ { a: 1 } ]
  prompts [ ```
    first
    ```
    , "second" ]
  last [ "first", ```
    second
    ```
  ]
}
"#;
    let after = r#"w :: service(fswatch) {
  env [{ a: 1 }, { b: 2 }]
  paths [
    /* the docs */ "docs",
    "README.md",
  ]
  match [
    "**/*.md", // markdown
  ]
  deep [["a"]]
  one  [{ a: 1 }]
  prompts [```
    first
    ```
  , "second"]
  last "first", ```
    second
    ```
}
"#;
    assert_format(before, after);
}

#[test]
fn code_and_constants_keep_their_list_brackets() {
    let src = r#"PATHS :: ["docs", "日本"]
ONE   :: ["a"]

go :: proc() {
  xs := ["a", "b"]
  for x in ["c"] {
    $ echo #{x}
  }
}
"#;
    assert_format_keeps_values(src, src);
}

#[test]
fn fmt_keeps_a_settings_member_as_written() {
    // A member in a setting keeps the spelling it is written in, bare or in full (§5.2,
    // §5.3): fmt reads no types, and a member of an enum whose members carry values has no
    // bare spelling. A list of them drops its brackets as any settings list does.
    let before = r#"import "afkd"
import "svc:fswatch"

Stage :: enum { Canary, Stable }

Target :: struct {
  stage: Stage,
  order: list[Stage],
}

STAGING :: Target {
  stage Stage.Canary
  order [ Canary, Stage.Stable ]
}

docs :: service(fswatch) {
  paths     "docs — 日本"
  keep_runs Always
  events    [ Create, Modify ]

  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;
    let after = r#"import "afkd"
import "svc:fswatch"

Stage :: enum { Canary, Stable }

Target :: struct {
  stage: Stage,
  order: list[Stage],
}

STAGING :: Target {
  stage Stage.Canary
  order Canary, Stage.Stable
}

docs :: service(fswatch) {
  paths     "docs — 日本"
  keep_runs Always
  events    Create, Modify

  on_run proc(run: afkd.Run, changes: list[str]) {
    $ make docs
  }
}
"#;
    assert_format_keeps_values(before, after);
}

// --- Settings files and safety ---------------------------------------------------------

#[test]
fn settings_files_format() {
    let before = r#"// web_ui.afk - the dashboard's port, and its panels.

port 8080   // the dashboard
theme Dark
panels {
  // Board: the cards in flight.
  board {
    origins [ "https://ウェブ.example", "https://b.example" ]      // who may embed it
    limit [ 50 ]   // cards shown
  }
  logs { tail [ "200", "wrap" ] }    // the log panel
  modal { "accept": [ "y" ] }
}
"#;
    let after = r#"// web_ui.afk - the dashboard's port, and its panels.

port  8080 // the dashboard
theme Dark
panels {
  // Board: the cards in flight.
  board {
    origins "https://ウェブ.example", "https://b.example" // who may embed it
    limit   50                                            // cards shown
  }
  logs { tail "200", "wrap" } // the log panel
  modal { accept: ["y"] }
}
"#;
    assert_settings_format(before, after);
}

#[test]
fn a_file_with_a_syntax_error_is_not_formatted() {
    let Err(FormatError::Syntax(diagnostics)) =
        format("TOOLS :: [ \"Bash\",\nA :: 1\n", support::agents())
    else {
        panic!("a syntax error formats");
    };
    assert_ne!(diagnostics, Vec::<Diagnostic>::new());
    assert!(matches!(
        format_settings("import \"shared\"\n", support::agents()),
        Err(FormatError::Syntax(_))
    ));
}

#[test]
fn a_lone_interpolation_stays_as_written() {
    // fmt never rewrites `"#{s}"` to `s`: it cannot tell a string from an int in
    // general, and the spelling means `x`'s text whatever the type (§2.6).
    assert_format_keeps_values(
        r##"import "ai:claude"

MODEL :: "opus"

Target :: enum { Staging, Production }

builder :: claude.agent(model="#{MODEL}")

go :: proc(name: str, t: Target) {
  label :=  "#{name}"
  member:="#{t}"
  $ echo #{label} #{member}
}
"##,
        r##"import "ai:claude"

MODEL :: "opus"

Target :: enum { Staging, Production }

builder :: claude.agent(model="#{MODEL}")

go :: proc(name: str, t: Target) {
  label := "#{name}"
  member := "#{t}"
  $ echo #{label} #{member}
}
"##,
    );
}

#[test]
fn a_typed_local_keeps_its_annotation() {
    // Unlike a parameter's default, a local's type is the author's: fmt never drops it.
    assert_format_keeps_values(
        r#"import "ai:claude"

implement :: proc(a: claude.Agent, task: str) -> bool {
  reply:str=ok(ask a(task))??""
  notes :   list[str]  = [ "café",   "日本" ]
  prompt: str = `
    Review the diff — 差分を確認.
    #{task}
    `
  if reply != "" { last: str? = nil }
  reply != "" && len(notes) > 0 && prompt != ""
}
"#,
        r#"import "ai:claude"

implement :: proc(a: claude.Agent, task: str) -> bool {
  reply: str = ok(ask a(task)) ?? ""
  notes: list[str] = ["café", "日本"]
  prompt: str = `
    Review the diff — 差分を確認.
    #{task}
    `
  if reply != "" { last: str? = nil }
  reply != "" && len(notes) > 0 && prompt != ""
}
"#,
    );
}

// --- fmt: off ------------------------------------------------------------------------

#[test]
fn a_hand_aligned_list_between_markers_is_kept_and_its_neighbours_formatted() {
    // The kept lines hold a tab, wide glyphs and trailing blanks, each written back.
    let kept = "MATRIX :: [\n  \
                // model      tier   tokens\n  \
                [ \"opus\",     \"高\",   200000 ],\n  \
                [ \"sonnet\",   \"中\",   200000 ],\n\
                \t[ \"haiku\",    \"低\",    48000 ],   \n\
                ]\n";
    let before = format!(
        "import \"@acme/chat\"\nimport \"std:text\"\n\nA ::   1   // first\n\
         // fmt: off\n{kept}// fmt: on\nLIMIT ::    3\nNAME::\"日本\"\n"
    );
    let after = format!(
        "import \"std:text\"\n\nimport \"@acme/chat\"\n\nA :: 1 // first\n\
         // fmt: off\n{kept}// fmt: on\nLIMIT :: 3\nNAME  :: \"日本\"\n"
    );
    assert_format(&before, &after);
    assert!(after.contains(kept), "the kept lines in {after:?}");
}

#[test]
fn kept_statements_keep_their_layout_in_a_slot() {
    // Outside the markers `sh("…")` assigned whole becomes a `$` line; inside it stays
    // the call, and two statements on one line stay on it.
    let before = r##"nightly :: service(daily) {
  at     "02:30"
  on_run proc(run: afkd.Run) {
    head  :=  sh("git rev-parse HEAD")
    // fmt: off
    tag  := sh("git describe --tags")
    a := 1;   b := 2      // 夜間 — 日本
    // fmt: on
    when  :=  sh("date -u")
    io.println("#{head} #{tag} #{a + b} #{when}")
  }
}
"##;
    let after = r##"nightly :: service(daily) {
  at "02:30"

  on_run proc(run: afkd.Run) {
    head := $ git rev-parse HEAD
    // fmt: off
    tag  := sh("git describe --tags")
    a := 1;   b := 2      // 夜間 — 日本
    // fmt: on
    when := $ date -u
    io.println("#{head} #{tag} #{a + b} #{when}")
  }
}
"##;
    assert_format(before, after);
}

#[test]
fn a_proc_whose_last_statement_is_kept_keeps_its_return() {
    let before = r"pick :: proc(xs: list[str]) -> str {
  first :=   xs[0]
  // fmt: off
  return   first
}

last :: proc(xs: list[str]) -> str {
  return xs[len(xs) - 1]
}
";
    let after = r"pick :: proc(xs: list[str]) -> str {
  first := xs[0]
  // fmt: off
  return   first
}

last :: proc(xs: list[str]) -> str {
  xs[len(xs) - 1]
}
";
    assert_format(before, after);
    // Only the `return` outside the markers is one `afk lint` reports.
    let dropped = afkd_lang::droppable_returns(before);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    assert!(
        before[dropped[0].start..].starts_with("return xs"),
        "{dropped:?}"
    );
}

#[test]
fn an_unclosed_off_keeps_the_rest_of_its_block() {
    // The `}` and the statements before the `// fmt: off` are formatted.
    assert_format(
        "go :: proc() {\n  a  :=  1\n  // fmt: off\n  b   :=   2\n\n    c := [1,2]\n}\n\
         after :: proc() { x  :=  1 }\n",
        "go :: proc() {\n  a := 1\n  // fmt: off\n  b   :=   2\n\n    c := [1,2]\n}\n\
         after :: proc() { x := 1 }\n",
    );
    // A closer after code on the last kept line goes on a line of its own.
    assert_format(
        "go :: proc() {\n  // fmt: off\n  b   :=   2\n  io.println(\"日本\")   }\n",
        "go :: proc() {\n  // fmt: off\n  b   :=   2\n  io.println(\"日本\")\n}\n",
    );
    // At the top level the rest of the file is kept, its blank lines at the end too.
    assert_format(
        "A  ::  1\n// fmt: off\nB  ::  2\nfn  ::  proc() {   }\n\n",
        "A :: 1\n// fmt: off\nB  ::  2\nfn  ::  proc() {   }\n\n",
    );
    // A file whose last kept line has no line break gets one.
    assert_format("// fmt: off\nB  ::  2", "// fmt: off\nB  ::  2\n");
}

#[test]
fn settings_struct_fields_and_match_arms_take_markers() {
    let before = r#"Row :: struct {
  name:   str,
  // fmt: off
  model:  str,
  tier:   int,
  // fmt: on
  note:   str,
}

Tier :: enum {
  // fmt: off
  Low,   Mid,
  High,
  // fmt: on
}

label :: proc(t: Tier) -> str {
  match t {
    // fmt: off
    Low  => "低"
    Mid  => "中"
    // fmt: on
    High   =>   "高"
  }
}

nightly :: service(daily) {
  at "02:30"
  // fmt: off
  work_dir     "/srv/リポジトリ"
  description  "夜間ビルド 🌙"
  // fmt: on
  max_attempts    2
}
"#;
    let after = r#"Row :: struct {
  name: str,
  // fmt: off
  model:  str,
  tier:   int,
  // fmt: on
  note: str,
}

Tier :: enum {
  // fmt: off
  Low,   Mid,
  High,
  // fmt: on
}

label :: proc(t: Tier) -> str {
  match t {
    // fmt: off
    Low  => "低"
    Mid  => "中"
    // fmt: on
    High => "高"
  }
}

nightly :: service(daily) {
  at "02:30"
  // fmt: off
  work_dir     "/srv/リポジトリ"
  description  "夜間ビルド 🌙"
  // fmt: on
  max_attempts 2
}
"#;
    assert_format(before, after);
    // A settings file takes them at its top level and in its bodies.
    assert_settings_format(
        "port   8080\n// fmt: off\norigins  \"https://ウェブ.example\",\n         \"https://b.example\"\n// fmt: on\ntheme   Dark\npanels {\n  // fmt: off\n  board  { rows 3 }\n}\n",
        "port 8080\n// fmt: off\norigins  \"https://ウェブ.example\",\n         \"https://b.example\"\n// fmt: on\ntheme Dark\npanels {\n  // fmt: off\n  board  { rows 3 }\n}\n",
    );
}

#[test]
fn a_stray_on_and_a_marker_inside_an_expression_are_plain_comments() {
    assert_format(
        "go :: proc() {\n  // fmt: on\n  a  :=  1\n  io.println(\n    // fmt: off\n    \"日本\",   a,\n  )\n}\n",
        "go :: proc() {\n  // fmt: on\n  a := 1\n  io.println(\n    // fmt: off\n    \"日本\",\n    a,\n  )\n}\n",
    );
    // Neither a marker after code nor another spelling is one.
    assert_format(
        "A  ::  1 // fmt: off\n//fmt: off\n/* fmt: off */\nB  ::  2\n",
        "A :: 1 // fmt: off\n//fmt: off\n/* fmt: off */\nB :: 2\n",
    );
}

#[test]
fn two_stretches_in_one_block_and_markers_on_adjacent_lines() {
    // Blank lines inside a stretch and before its `// fmt: on` are kept lines; the
    // blank line before a `// fmt: off` is formatted, at most one.
    let before = "go :: proc() {\n  a  :=  1\n\n\n  // fmt: off\n  b   :=   2\n\n  // fmt: on\n  c  :=  3\n  \
                  // fmt: off\n  // fmt: on\n  // fmt: off\n\n  // fmt: on\n  d  :=  4\n}\n";
    let after =
        "go :: proc() {\n  a := 1\n\n  // fmt: off\n  b   :=   2\n\n  // fmt: on\n  c := 3\n  \
                 // fmt: off\n  // fmt: on\n  // fmt: off\n\n  // fmt: on\n  d := 4\n}\n";
    assert_format(before, after);
    // Comments before a `// fmt: off` and after a `// fmt: on` are formatted, and a
    // stretch may close before the `}`, where the comments after it stay.
    assert_format(
        "go :: proc() {\n  a  :=  1\n     // 前\n  // fmt: off\n  b   :=   2 // 中\n  \
         // fmt: on\n      // 後\n  c  :=  3\n  // fmt: off\n  d   :=   4\n\n  // fmt: on\n\n  \
         // done ✓\n}\n",
        "go :: proc() {\n  a := 1\n  // 前\n  // fmt: off\n  b   :=   2 // 中\n  \
         // fmt: on\n  // 後\n  c := 3\n  // fmt: off\n  d   :=   4\n\n  // fmt: on\n\n  \
         // done ✓\n}\n",
    );
}

#[test]
fn a_crlf_file_keeps_its_kept_lines_with_lf_line_ends() {
    assert_format(
        "A  ::  1\r\n// fmt: off\r\nB  ::  2   \r\n\tC  ::  3\r\n// fmt: on\r\nD  ::  4\r\n",
        "A :: 1\n// fmt: off\nB  ::  2   \n\tC  ::  3\n// fmt: on\nD :: 4\n",
    );
}

#[test]
fn list_items_and_map_entries_between_markers_are_kept() {
    // Items before and after the markers go one per line; the rows between stay as
    // written, a quoted identifier key among them quoted.
    let before = r#"TIERS :: [
  "free",   "pro",
  // fmt: off
  [ "opus",    "高",   200000 ],
  [ "haiku",   "低",    48000 ],   // 速い
  // fmt: on
  "team"  ,
]

MODELS :: {
  "opus":   1,
  // fmt: off
  "sonnet": 2,
  haiku:    "夜間 — 日本",
  // fmt: on
  "fable":  4,
}
"#;
    let after = r#"TIERS :: [
  "free",
  "pro",
  // fmt: off
  [ "opus",    "高",   200000 ],
  [ "haiku",   "低",    48000 ],   // 速い
  // fmt: on
  "team",
]

MODELS :: {
  opus: 1,
  // fmt: off
  "sonnet": 2,
  haiku:    "夜間 — 日本",
  // fmt: on
  fable: 4,
}
"#;
    assert_format(before, after);
    // A stretch may close just before the `]`, after the last item.
    assert_format(
        "X :: [\n  1  ,\n  // fmt: off\n  2,    3,\n\n  // fmt: on\n]\n",
        "X :: [\n  1,\n  // fmt: off\n  2,    3,\n\n  // fmt: on\n]\n",
    );
    // An unclosed one runs to the `]`, which goes on a line of its own.
    assert_format(
        "go :: proc() {\n  xs := [\n    1  ,\n    // fmt: off\n    2,    3,\n    4,  ]\n}\n",
        "go :: proc() {\n  xs := [\n    1,\n    // fmt: off\n    2,    3,\n    4,\n  ]\n}\n",
    );
    // One opening after the last item keeps nothing, and that item takes its `,`.
    assert_format(
        "X :: {\n  a:  1 ,  // 一\n  // fmt: off\n}\n",
        "X :: {\n  a: 1, // 一\n  // fmt: off\n}\n",
    );
}

#[test]
fn a_bare_settings_list_holding_a_marker_prints_in_brackets() {
    let before = r#"nightly :: service(daily) {
  at    "02:30"
  paths "docs",
        // fmt: off
        "設計",   "README.md",
        // fmt: on
        "src"
  tags  "a",  "b"
}
"#;
    let after = r#"nightly :: service(daily) {
  at "02:30"
  paths [
    "docs",
    // fmt: off
        "設計",   "README.md",
    // fmt: on
    "src",
  ]
  tags "a", "b"
}
"#;
    assert_format(before, after);

    // An unclosed `// fmt: off` keeps the list to its last item, which takes the `,` a
    // list in brackets over lines ends with; the comment after it is the setting's.
    let before = r#"nightly :: service(daily) {
  at    "02:30"
  paths "docs",
        // fmt: off
        "設計",   "README.md",
        "src",    "日本"   // the last
  ports 8080,
        // fmt: off
        8081,   8443
}
"#;
    let after = r#"nightly :: service(daily) {
  at "02:30"
  paths [
    "docs",
    // fmt: off
        "設計",   "README.md",
        "src",    "日本",
  ] // the last
  ports [
    8080,
    // fmt: off
        8081,   8443,
  ]
}
"#;
    assert_format(before, after);

    // A stray `// fmt: on` is read in brackets too, as a plain comment.
    assert_format(
        "nightly :: service(daily) {
  tags  \"夜間\",
        // fmt: on
        \"b\"
}
",
        "nightly :: service(daily) {
  tags [
    \"夜間\",
    // fmt: on
    \"b\",
  ]
}
",
    );
}

#[test]
fn fmt_markers_report_a_stray_on_and_a_marker_inside_an_expression() {
    // A stray `// fmt: on` in a slot, a marker among a call's arguments and one among the
    // imports are each found. A pair, an unclosed `// fmt: off`, the markers inside a
    // kept stretch, nested block and all, and a marker read in a list are not.
    let src = r#"import "std:io"
// fmt: off
import "@acme/chat"

go :: proc() {
  // fmt: on
  a  :=  1
  io.println(
    // fmt: off
    "日本",   a,
  )
  // fmt: off
  b   :=   2
  // fmt: off
  if b > 1 {
    // fmt: on
  }
  // fmt: on
  c  :=  [
    1,
    // fmt: off
    2,   3,
  ]
  // fmt: off
  d  :=  4
}

nightly :: service(daily) {
  tags  "夜間",
        // fmt: on
        "b"
}
"#;
    let file = SourceFile::new("daemon.afk", src);
    let found: Vec<(usize, &str, String, Vec<String>)> = fmt_markers(src)
        .into_iter()
        .map(|d| {
            assert_eq!(d.lint, Some(Lint::FmtMarker), "{d:?}");
            assert_eq!(d.severity, Severity::Warning, "{d:?}");
            assert!(
                d.labels
                    .iter()
                    .all(|l| l.kind == LabelKind::Hint && l.at.is_none()),
                "{d:?}"
            );
            let hints = d.labels.into_iter().map(|l| l.message).collect();
            let line = file.position(d.span.start).line;
            (line, &src[d.span.start..d.span.end], d.message, hints)
        })
        .collect();
    let stray = |line| {
        (
            line,
            "// fmt: on",
            "`// fmt: on` has no `// fmt: off` before it in its block, so it turns nothing back \
             on"
            .to_owned(),
            vec![
                "put `// fmt: off` on a line of its own before the lines to keep, in the same \
                 block, or delete this line"
                    .to_owned(),
            ],
        )
    };
    assert_eq!(
        found,
        vec![
            (
                2,
                "// fmt: off",
                "`// fmt: off` is among the imports, which afk fmt always sorts".to_owned(),
                vec!["put it after the last import".to_owned()],
            ),
            stray(6),
            (
                9,
                "// fmt: off",
                "`// fmt: off` is inside an expression, where afk fmt does not read it".to_owned(),
                vec![
                    "put it on a line of its own between two statements, settings, \
                     declarations, list items or map entries"
                        .to_owned()
                ],
            ),
            stray(30),
        ],
        "{src}"
    );

    // A file with no marker, or one that does not parse, has no finding.
    assert_eq!(fmt_markers("A :: 1 // fmt: off\n"), vec![], "no marker");
    assert_eq!(fmt_markers("// fmt: on\nA :: (\n"), vec![], "no parse");
}

#[test]
fn a_match_arm_keeps_its_value_on_the_line_after_its_arrow() {
    // A value the author put on the line after the `=>` stays there, one step past the
    // pattern, whatever it is, and a block laid out over lines lines up under it; a
    // same-line arm in the same match stays on its line.
    let canonical = "go :: proc(n: int) -> str? {
  card: str? = match cards(n) {
    Ok(c) =>
      if len(c) > 0 {
        c[0]
      } else {
        nil
      }
    Err(e) => fail(\"could not fetch cards: #{e}\")
  }
  match cards(n) {
    Ok(_) => // 理由
      \"日本\"
    Err(_) =>
      {
        stop(\"ü\")
        stop(\"again\")
      }
  }
  card
}
";
    assert_format_keeps_values(canonical, canonical);
    let messy = "go :: proc(n: int) -> str? {
  card: str? = match cards(n) {
  Ok(c) =>
            if len(c)>0 {
      c[0]
        } else {
   nil
    }
  Err(e) =>   fail(\"could not fetch cards: #{e}\")
  }
  match cards(n) {
        Ok(_) =>    // 理由
   \"日本\"
     Err(_) =>
  {
          stop(\"ü\")
 stop(\"again\")
  }
  }
  card
}
";
    assert_format_keeps_values(messy, canonical);
}

#[test]
fn a_match_arm_keeps_its_guard() {
    // A guard stays between the pattern and the `=>`, laid out as an expression is, whether
    // the arm's value is on the `=>`'s line or the next, and a unicode string in it is kept
    // whole.
    let canonical = "go :: proc(n: int) -> str? {
  card: str? = match cards(n) {
    Ok(c) if len(c) > 0 => c[0]
    Err(e) if e != \"日本 — ü\" => fail(\"could not fetch cards: #{e}\")
    Err(_) if n > 0 =>
      fail(\"later\")
    _ => nil
  }
  card
}
";
    assert_format_keeps_values(canonical, canonical);
    let messy = "go :: proc(n: int) -> str? {
  card: str? = match cards(n) {
   Ok(c)   if   len(c)>0   =>   c[0]
    Err(e) if e!=\"日本 — ü\" => fail(\"could not fetch cards: #{e}\")
     Err(_) if n>0 =>
          fail(\"later\")
  _ => nil
  }
  card
}
";
    assert_format_keeps_values(messy, canonical);
}

#[test]
fn a_match_arm_with_a_block_comment_on_its_arrow_formats_to_what_reparses() {
    // A line break inside a `/* */` is none, but a `/* */` that spans lines ends its line,
    // so the value after it is the next line's and stays there: the output reparses, to the
    // same tree, and formats to itself.
    let before = "go :: proc(n: int) -> int {
  match half(n) {
    Ok(v) => /* 半分
 ü */ v
    Err(_) => /* ü */
      0
    _ => /* 日本
 */
        1
  }
}
";
    let after = "go :: proc(n: int) -> int {
  match half(n) {
    Ok(v) => /* 半分
 ü */
      v
    Err(_) => /* ü */
      0
    _ => /* 日本
 */
      1
  }
}
";
    assert_format_keeps_values(before, after);
}

/// The structs, the alias and the import the struct-constant goldens share.
const BODY_DECLS: &str = r#"import "team"

Remote :: struct {
  name: str,
  url: str,
}

Team :: struct {
  key: str,
  remote: Remote,
  labels: list[str],
  more: list[str],
  limits: map[str, int],
  none: map[str, int],
  hook: proc(x: int) -> int,
  note: str?,
  tier: int = 2,
}

Box[T] :: struct { value: T }

IntBox :: Box[int]
"#;

#[test]
fn a_top_level_struct_literal_constant_is_written_as_a_settings_body() {
    let before = [
        BODY_DECLS,
        r#"
BOXED :: IntBox{ value: 7 }

/// The ingest team.
// Owned by platform.
DEV_TEAM :: Team{
  // the key
  key: "DEV",
  remote: Remote{ name: "origin", url: "git@example.com:ing.git" },
  labels: [ "基盤" ],
  more: [ "a", "b", "c" ],
  limits: { "wide key": 1, small: 2 },
  none: {},
  hook: fn.partial(scale, by=4),
  note: nil, // nothing yet
  tier: tier,
  // closing remark
}

OPS :: team.Team{ key: "OPS" }
"#,
    ]
    .concat();
    let after = [
        BODY_DECLS,
        r#"
BOXED :: IntBox { value 7 }

/// The ingest team.
// Owned by platform.
DEV_TEAM :: Team {
  // the key
  key    "DEV"
  remote Remote{ name: "origin", url: "git@example.com:ing.git" }
  labels "基盤"
  more   "a", "b", "c"
  limits { "wide key": 1, small: 2 }
  none {}
  hook fn.partial(scale, by=4)
  note nil // nothing yet
  tier tier
  // closing remark
}

OPS :: team.Team{ key: "OPS" }
"#,
    ]
    .concat();
    // The file alone does not say what package `team` declares, so OPS stays a literal.
    assert_format(&before, &after);
}

#[test]
fn a_struct_literal_constant_keeps_its_comments_and_odd_values_in_the_body() {
    let before = r#"Team :: struct {
  key: str,
  n: int,
  m: int,
}

E :: Team{
  // later
}

F :: Team{ key: "a" } // trailing

G :: Team{
  key: `
    text
    `
  ,

  // before n
  n: 1, // after n

  m: 2 /* block */,
}

H :: Team{ key: "k", // note
  n: 1,
}

J :: Team{ key: "a very long string that cannot fit on the line with its key and the braces around it ok" }
"#;
    let after = r#"Team :: struct {
  key: str,
  n: int,
  m: int,
}

E :: Team {
  // later
}

F :: Team { key "a" } // trailing

G :: Team {
  key `
    text
    `

  // before n
  n 1 // after n

  m 2 /* block */
}

H :: Team {
  key "k" // note
  n   1
}

J :: Team {
  key "a very long string that cannot fit on the line with its key and the braces around it ok"
}
"#;
    assert_format(before, after);
}

#[test]
fn a_literal_is_rewritten_through_the_aliases_its_file_declares_and_only_so() {
    // An alias chain to a struct the file declares is a body; a name the file does not
    // declare or an alias that leaves it, a package's qualified name, a cycle, an alias of a
    // plugin's type through another alias, of a name that is no struct, an unimported
    // qualifier and a generic alias keep the literal: the file alone does not place them.
    let before = r#"import "@local/helpdesk"
import "team" as squad

Team :: struct { key: str }
Mid :: Team
Top :: Mid
Acct :: helpdesk.Account
Twice :: Acct
P :: Q
Q :: P
Gen[T] :: Team
ToProc :: make
Out :: elsewhere.Thing
Away :: Elsewhere

make :: proc() -> Team {
  Team{ key: "p" }
}

CHAIN :: Top{ key: "a" }
UNKNOWN :: Elsewhere{ key: "b" }
PACKAGE :: squad.Team{ key: "c" }
LEFT :: Away{ key: "d" }
CYCLE :: P{ key: "e" }
PLUGIN :: Twice{ key: "g" }
NOT_A_STRUCT :: ToProc{ key: "h" }
UNBOUND :: other.Team{ key: "i" }
GENERIC :: Gen{ key: "j" }
OUT :: Out{ key: "k" }
"#;
    let formatted = format(before, support::agents()).expect("it formats");
    let lines: Vec<&str> = formatted.lines().collect();
    let body = "CHAIN :: Top { key \"a\" }";
    assert!(lines.contains(&body), "{body}\n{formatted}");
    for (name, header, key) in [
        ("UNKNOWN", "Elsewhere", "b"),
        ("PACKAGE", "squad.Team", "c"),
        ("LEFT", "Away", "d"),
        ("CYCLE", "P", "e"),
        ("PLUGIN", "Twice", "g"),
        ("NOT_A_STRUCT", "ToProc", "h"),
        ("UNBOUND", "other.Team", "i"),
        ("GENERIC", "Gen", "j"),
        ("OUT", "Out", "k"),
    ] {
        let literal = format!("{header}{{ key: \"{key}\" }}");
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(name) && line.ends_with(&literal)),
            "{name} :: {literal}\n{formatted}"
        );
    }
    assert_format(&formatted, &formatted);
}

#[test]
fn a_struct_literal_a_settings_body_cannot_name_stays_as_written() {
    // What the file's text says a body may not name, and what is no top-level constant's
    // whole value: all as written, and a second pass changes nothing.
    let src = r#"import "afkd"

import "@local/helpdesk"

Team :: struct {
  key: str,
  labels: list[str],
}

Box[T] :: struct { value: T }

Slot[T] :: Box[T]

Acct :: helpdesk.Account

GENERIC :: Box{ value: 7 }

TYPED :: Box[int]{ value: 7 }

THROUGH_ALIAS :: Slot{ value: 7 }

ACCOUNT :: Acct{ id: "a" }

PLUGIN :: helpdesk.Account{ id: "a" }

RUN :: afkd.Run{ id: "r" }

INSIDE :: Team{
  key: "k",
  // fmt: off
  labels: ["x", "y"],
}

TEAMS :: [Team{ key: "a", labels: [] }, Team{ key: "b", labels: [] }]

KEY :: Team{ key: "k", labels: [] }.key

make :: proc() -> Team {
  Team{ key: "p", labels: [] }
}

test "a literal in a test" {
  t := Team{ key: "t", labels: [] }
  print(t.key)
}
"#;
    assert_format(src, src);
}

#[test]
fn a_struct_literal_with_a_code_field_value_stays_as_written() {
    // A field value that is an inline proc or an `if` is code, which a settings body
    // cannot hold as a setting's value, so these keep their literals, while the plain one
    // beside them is written as a body. (A `match` field does not format at all, and a `$` line
    // is no field value: the parser refuses one. The lint skips both, as the test in
    // `lint_fmt.rs` shows.)
    let src = r#"Team :: struct {
  key: str,
  hook: proc(x: int) -> int,
}

INLINE :: Team{ key: "a", hook: proc(x: int) -> int { return x } }

BRANCH :: Team{
  key: if true {
    "a"
  } else {
    "b"
  },
  hook: id,
}

PLAIN :: Team{ key: "a", hook: id }
"#;
    let formatted = format(src, support::agents()).expect("it formats");
    for name in ["INLINE", "BRANCH"] {
        let literal = format!("{name} :: Team{{");
        assert!(formatted.contains(&literal), "{literal}\n{formatted}");
    }
    assert!(formatted.contains("PLAIN :: Team {"), "{formatted}");
    assert_format(&formatted, &formatted);
}

// --- A call on its own type's value is a `|>` step ----------------------------------------

#[test]
fn a_call_on_its_own_types_value_prints_as_a_pipe_step() {
    assert_format_keeps_values(
        "import \"std:str\"\n\ntrimmed :: proc(s: str) -> str {\n  str.trim(s)\n}\n",
        "import \"std:str\"\n\ntrimmed :: proc(s: str) -> str {\n  s |> str.trim\n}\n",
    );
    // A nested call is one chain, and `ok(…)` is a step whose `??` reads on after it.
    let before = r#"import "std:fs"
import "std:int"
import "std:str"

read :: proc(build: Build, lines: list[str], file: str) {
  member := str.lower(str.from_enum(build))
  n := int.from_str(str.trim(lines[1]))
  text := ok(fs.read_file(file)) ?? ""
}
"#;
    let after = r#"import "std:fs"
import "std:int"
import "std:str"

read :: proc(build: Build, lines: list[str], file: str) {
  member := str.from_enum(build) |> str.lower
  n := lines[1] |> str.trim |> int.from_str
  text := fs.read_file(file) |> ok ?? ""
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_call_in_each_type_package_prints_as_a_pipe_step() {
    let before = r#"import "std:bool"
import "std:duration"
import "std:float"
import "std:int"
import "std:list"
import "std:map"
import "std:result"
import "std:str"
import "std:time"

each :: proc(s: str, n: int, x: float, flag: bool, d: duration, xs: list[int], m: map[str, int], r: result[int, str], t: time.Time) {
  a := str.upper(s)
  b := int.to_str(n)
  c := float.to_str(x)
  d2 := float.from_str(s)
  e := bool.to_str(flag)
  f := bool.parse_str(s)
  g := bool.from_str(s)
  h := duration.to_str(d)
  i := list.sort(xs)
  j := map.keys(m)
  k := result.is_ok(r)
  l := time.weekday(t)
  o := time.parse(s, "%Y-%m-%d")
}
"#;
    let after = r#"import "std:bool"
import "std:duration"
import "std:float"
import "std:int"
import "std:list"
import "std:map"
import "std:result"
import "std:str"
import "std:time"

each :: proc(
  s: str,
  n: int,
  x: float,
  flag: bool,
  d: duration,
  xs: list[int],
  m: map[str, int],
  r: result[int, str],
  t: time.Time,
) {
  a := s |> str.upper
  b := n |> int.to_str
  c := x |> float.to_str
  d2 := s |> float.from_str
  e := flag |> bool.to_str
  f := s |> bool.parse_str
  g := s |> bool.from_str
  h := d |> duration.to_str
  i := xs |> list.sort
  j := m |> map.keys
  k := r |> result.is_ok
  l := t |> time.weekday
  o := s |> time.parse("%Y-%m-%d")
}
"#;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_call_on_another_type_or_one_fmt_cannot_rewrite_stays_a_call() {
    let src = r#"import "std:fs"
import "std:list"
import "std:map"
import "std:re"
import "std:str"
import "std:time"

stays :: proc(parts: list[str], build: Build, file: str, line: str, n: int, s: str) {
  joined := str.join(parts, ",")
  member := str.from_enum(build)
  text := fs.read_file(file)
  found := re.match(line, pattern="^a")
  list.push(mut errors, "e")
  map.delete(mut m, "k")
  written := s |> str.trim
  named := str.trim(s=line)
  time.sleep(5s)
  at := time.from_unix(n)
  now := time.now()
  reply := ask str.trim(s)
  quoted := "got #{str.trim(s)}"
  keys := map.keys({ a: 1 })
  picked := str.trim(if n > 0 { "a" } else { "b" })
  // fmt: off
  kept := str.trim(  s  )
  // fmt: on
}

binds :: proc(ok: proc(r: int) -> int, r: int) -> int {
  ok(r)
}
"#;
    assert_format_keeps_values(src, src);
}

#[test]
fn a_call_through_an_alias_prints_as_a_pipe_step_and_one_through_a_package_does_not() {
    // `import "std:str" as text` binds `text` to the package, so its calls are steps; a
    // `str` the file does not bind is the package's own name only where nothing else
    // imports the package, so `str.trim` is no step beside it.
    assert_format_keeps_values(
        "import \"std:str\" as text\n\nf :: proc(s: str) -> str {\n  text.trim(s)\n}\n",
        "import \"std:str\" as text\n\nf :: proc(s: str) -> str {\n  s |> text.trim\n}\n",
    );
    let aliased = "import \"std:str\" as text\n\nf :: proc(s: str) -> str {\n  str.trim(s)\n}\n";
    assert_format_keeps_values(aliased, aliased);
    // A config package named `str` is no std package.
    let package = "import \"str\"\n\nf :: proc(s: str) -> str {\n  str.trim(s)\n}\n";
    assert_format_keeps_values(package, package);
    // A file with no imports, as a doc fence is, reads the package by its own name.
    assert_format_keeps_values(
        "f :: proc(s: str) -> str {\n  str.trim(s)\n}\n",
        "f :: proc(s: str) -> str {\n  s |> str.trim\n}\n",
    );
    assert_settings_format("name str.upper(\"x\")\n", "name \"x\" |> str.upper\n");
}

#[test]
fn a_chain_in_an_operand_or_a_looser_first_argument_is_parenthesized() {
    let before = r#"import "std:str"
import "std:time"

parens :: proc(m: str, t: time.Time, s: str, a: str?, b: str) {
  ends := !str.ends_with(m, ".")
  late := time.since(t) + 5m
  first := str.split(s, "-")[0]
  size := str.lower(s).len
  tidy := str.trim(a ?? "")
  both := str.trim(a + b)
  same := str.trim(a == b || a != b)
}
"#;
    let after = r#"import "std:str"
import "std:time"

parens :: proc(m: str, t: time.Time, s: str, a: str?, b: str) {
  ends := !(m |> str.ends_with("."))
  late := (t |> time.since) + 5m
  first := (s |> str.split("-"))[0]
  size := (s |> str.lower).len
  tidy := (a ?? "") |> str.trim
  both := a + b |> str.trim
  same := (a == b || a != b) |> str.trim
}
"#;
    // The parentheses are new nodes, so the two trees differ by them alone.
    assert_format(before, after);
}

#[test]
fn an_if_and_a_for_head_hold_a_pipe_step() {
    let before = r##"import "std:str"

each :: proc(line: str) {
  if str.starts_with(line, "#") {
    return
  }
  for part in str.split(line, ",") {
    use(part)
  }
}
"##;
    let after = r##"import "std:str"

each :: proc(line: str) {
  if line |> str.starts_with("#") {
    return
  }
  for part in line |> str.split(",") {
    use(part)
  }
}
"##;
    assert_format_keeps_values(before, after);
}

#[test]
fn a_chain_past_100_columns_breaks_before_each_pipe() {
    let before = r#"import "std:list"

report :: proc(items: list[str]) -> list[str] {
  list.sort(list.unique(list.map(list.filter(items, keep_the_items_we_care_about_in_this_report), describe_each_item_the_way_the_report_wants_it)))
}
"#;
    let after = r#"import "std:list"

report :: proc(items: list[str]) -> list[str] {
  items
    |> list.filter(keep_the_items_we_care_about_in_this_report)
    |> list.map(describe_each_item_the_way_the_report_wants_it)
    |> list.unique
    |> list.sort
}
"#;
    assert_format_keeps_values(before, after);
}
