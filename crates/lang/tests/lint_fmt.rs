//! `afkd lint` and `afkd fmt` over a config tree held in memory (`afkd_lang::lint`,
//! `afkd_lang::fmt`), as a caller with no disk runs them.

use std::fmt::Write as _;

use afkd_lang::fence::{build_tree, Found, Plugins};
use afkd_lang::fmt::{format_tree, FmtFault, FmtOutcome};
use afkd_lang::lint::lint_tree;
use afkd_lang::{format, format_settings, resolve, LabelKind, Lint, Severity, Tests, Value};

use crate::support;

/// The tree `files` as `(path, text)` pairs.
fn tree(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect()
}

/// Every finding `lint_tree` gives for `files`, with no plugin installed and no variable set.
fn lint(files: &[(&str, &str)]) -> Vec<Found> {
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    lint_tree(&tree(files), &plugins, &|_| None)
}

/// Each finding's rule, file and 1-based line.
fn placed(found: &[Found]) -> Vec<(&str, &str, usize)> {
    found
        .iter()
        .map(|f| {
            let rule = f.diagnostic.lint.map_or("(none)", |lint| lint.name());
            let line = f.file.position(f.diagnostic.span.start).line;
            (rule, f.file.path(), line)
        })
        .collect()
}

#[test]
fn lint_tree_lints_an_in_memory_tree() {
    // A line of wide glyphs past the margin, a stray `// fmt: on`, a dropped call value (not a
    // result, which is an error and no finding) and a PascalCase type in the entry file, which
    // is cased as a type and so proves no finding, and a redundant `as` in a package it imports.
    let long = format!("// 夜間ビルド {}", "日".repeat(92));
    let daemon = format!(
        "import \"afkd\"; import \"svc:manual\"\nimport \"jobs\"\n\n{long}\n\n\
         DeployTarget :: struct {{\n  path: str,\n}}\n\nnotes :: service(manual) {{\n  \
         on_run proc(_run: afkd.Run) {{\n    // fmt: on\n    len(\"echo 媒体 ✓\")\n    \
         target := DeployTarget{{ path: \"/srv/リポ\" }}\n    jobs.ship(target.path)\n  }}\n}}\n"
    );
    let jobs = "import \"std:fs\" as fs\n\nship :: proc(path: str) {\n  \
                _ = fs.write_file(\"#{path}/ノート.md\", \"夜間 ✓\")\n}\n";
    let found = lint(&[("daemon.afk", &daemon), ("jobs/jobs.afk", jobs)]);
    assert_eq!(
        placed(&found),
        [
            ("line-length", "daemon.afk", 4),
            ("fmt-marker", "daemon.afk", 12),
            ("unused-value", "daemon.afk", 13),
            ("redundant-as", "jobs/jobs.afk", 1),
        ],
        "{found:#?}"
    );
    // The message is the checker's, without the rule's name; `named` leads with it.
    let first = &found[0].diagnostic;
    assert_eq!(
        first.message,
        "line is 101 characters long, over the limit of 100"
    );
    assert_eq!(
        first.clone().named().render(&found[0].file).lines().next(),
        Some(
            "daemon.afk:4:101: warning: line-length: line is 101 characters long, over the \
             limit of 100"
        )
    );
}

#[test]
fn lint_tree_asks_for_digit_grouping_and_fmt_leaves_a_number_as_written() {
    // A long float in a setting-like constant, a long int in a condition among wide glyphs,
    // and a line past the margin, so the rule's place after `line-length` and `fmt-marker`
    // shows.
    let long = format!("// 夜間ビルド {}", "日".repeat(92));
    let daemon = format!(
        "import \"afkd\"\n\n{long}\n\ncapacity :: 12345.5\n\n\
         check :: proc(output: str) {{\n  if len(output) > 20000 {{\n    $ echo 日本 ✓\n  }}\n}}\n"
    );
    let found = lint(&[("daemon.afk", &daemon)]);
    assert_eq!(
        placed(&found),
        [
            ("line-length", "daemon.afk", 3),
            ("digit-grouping", "daemon.afk", 5),
            ("digit-grouping", "daemon.afk", 8),
        ],
        "{found:#?}"
    );
    let heads: Vec<(String, Vec<String>)> = found[1..]
        .iter()
        .map(|f| {
            let named = f.diagnostic.clone().named();
            let hints = named.labels.iter().map(|l| l.message.clone()).collect();
            (named.message, hints)
        })
        .collect();
    assert_eq!(
        heads,
        [
            (
                "digit-grouping: 12345.5 has no _ between its thousands".to_owned(),
                vec!["write 12_345.5".to_owned()]
            ),
            (
                "digit-grouping: 20000 has no _ between its thousands".to_owned(),
                vec!["write 20_000".to_owned()]
            ),
        ]
    );
    let rendered = found[2].diagnostic.clone().named().render(&found[2].file);
    assert_eq!(
        rendered,
        "daemon.afk:8:20: warning: digit-grouping: 20000 has no _ between its thousands\n  \
         if len(output) > 20000 {\n                   ^^^^^\n  hint: write 20_000\n"
    );

    // `afkd fmt` leaves each number as it is written.
    let formatted = format(&daemon, support::agents()).expect("the file parses");
    assert!(formatted.contains("capacity :: 12345.5\n"), "{formatted}");
    assert!(formatted.contains("> 20000 {"), "{formatted}");
}

#[test]
fn lint_tree_takes_skipped_service_from_the_by_hand_pass() {
    // A file with `main` beside a service: the daemon's load reports nothing, and the load by
    // hand skips the service once.
    let found = lint(&[(
        "daemon.afk",
        "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc() {\n  $ echo 日本\n}\n\n\
         tick :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ echo 工作\n  }\n}\n",
    )]);
    assert_eq!(
        placed(&found),
        [("skipped-service", "daemon.afk", 7)],
        "{found:#?}"
    );
    assert_eq!(
        found[0].diagnostic.message,
        "tick is a service and is skipped when the file runs as a script"
    );
}

#[test]
fn split_duplicates_lines_flags_a_split_on_either_line_end_and_nothing_else() {
    // The language has no `\r` escape, so `"\r\n"` is written as a raw CR and the `\n` escape:
    // here the Rust string `\r\\n` gives those bytes. A wide text and a piped value ride along.
    let daemon = "import \"std:str\"\n\n\
        lf :: proc(note_text: str) {\n  _ = str.split(note_text, \"\\n\")\n}\n\n\
        crlf :: proc(note_text: str) {\n  _ = str.split(note_text, \"\r\\n\")\n}\n\n\
        piped :: proc() {\n  _ = \"夜間 — 日本\\n✓\" |> str.split(\"\r\\n\")\n}\n\n\
        comma :: proc(note_text: str) {\n  _ = str.split(note_text, \",\")\n}\n\n\
        escaped :: proc(note_text: str) {\n  _ = str.split(note_text, \"\\\\n\")\n}\n\n\
        held :: proc(note_text: str, separator: str) {\n  \
          _ = str.split(note_text, separator)\n}\n\n\
        lines :: proc(note_text: str) {\n  _ = str.lines(note_text)\n}\n\n\
        main :: proc() {\n  lf(\"夜間\")\n  crlf(\"夜間\")\n  piped()\n  comma(\"夜間\")\n  \
          escaped(\"夜間\")\n  held(\"夜間\", \"✓\")\n  lines(\"夜間\")\n}\n";
    let found = lint(&[("daemon.afk", daemon)]);
    assert_eq!(
        placed(&found),
        [
            ("split-duplicates-lines", "daemon.afk", 4),
            ("split-duplicates-lines", "daemon.afk", 8),
            ("split-duplicates-lines", "daemon.afk", 12),
        ],
        "{found:#?}"
    );
    let hint = |f: &Found| {
        f.diagnostic
            .labels
            .iter()
            .find(|label| label.kind == LabelKind::Hint)
            .expect("a split-duplicates-lines finding has a hint")
            .message
            .clone()
    };
    let tail = "splits on \\n and \\r\\n and leaves no empty last line after a final line end";
    assert_eq!(
        found[0].diagnostic.message,
        "str.split(…, \"\\n\") duplicates str.lines"
    );
    assert_eq!(hint(&found[0]), format!("str.lines(note_text) {tail}"));
    assert_eq!(
        found[1].diagnostic.message,
        "str.split(…, \"\\r\\n\") duplicates str.lines"
    );
    assert_eq!(hint(&found[1]), format!("str.lines(note_text) {tail}"));
    assert_eq!(
        found[2].diagnostic.message,
        "str.split(…, \"\\r\\n\") duplicates str.lines"
    );
    assert_eq!(
        hint(&found[2]),
        format!("str.lines(\"夜間 — 日本\\n✓\") {tail}")
    );
}

/// One proc of `push_loop_flags_a_list_map_or_filter_loop_and_nothing_else`: its name, its
/// parameters, the arguments `main` calls it with, and its body.
type PushCase = (&'static str, &'static str, &'static str, &'static str);

/// The `echo` line every case ends on, which reads what it built.
const PUSH_ECHO: &str = "  $ echo \"#{len(names)} — 日本\"\n";

#[test]
fn push_loop_flags_a_list_map_or_filter_loop_and_nothing_else() {
    let mapped = "  mut names: list[str] = [ ]\n  for l in labels {\n    \
                  list.push(mut names, \"#{l} ✓\")\n  }\n";
    let filtered = "  mut names: list[str] = [ ]\n  for l in labels {\n    if len(l) > 3 {\n      \
                    list.push(mut names, l)\n    }\n  }\n";
    // The two loops that are flagged, then every one that is not.
    let flagged: [PushCase; 2] = [
        (
            "mapped",
            "labels: list[str]",
            "[ \"日本\", \"Zoë\" ]",
            mapped,
        ),
        (
            "filtered",
            "labels: list[str]",
            "[ \"日本語\", \"Zoë\", \"✓\" ]",
            filtered,
        ),
    ];
    let left: [PushCase; 21] = [
        (
            "assigns_another_local",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  mut total := 0\n  for l in labels {\n    \
             list.push(mut names, l)\n    total = total + 1\n  }\n  $ echo \"#{total}\"\n",
        ),
        (
            "assigns_in_the_item",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  mut total := 0\n  for l in labels {\n    \
             list.push(mut names, if l == \"\" { total = 1\n \"a\" } else { \"b\" })\n  }\n  \
             $ echo \"#{total}\"\n",
        ),
        (
            "passes_a_second_mut",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  mut total := 0\n  for l in labels {\n    \
             list.push(mut names, bump(mut total, l))\n  }\n  $ echo \"#{total}\"\n",
        ),
        (
            "two_statements",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    list.push(mut names, l)\n    \
             $ echo \"#{l} ✓\"\n  }\n",
        ),
        (
            "two_pushes",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    list.push(mut names, l)\n    \
             list.push(mut names, \"#{l} ✓\")\n  }\n",
        ),
        (
            "an_else",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    if len(l) > 3 {\n      \
             list.push(mut names, l)\n    } else {\n      $ echo \"skip #{l} ✓\"\n    }\n  }\n",
        ),
        (
            "an_else_if",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    if len(l) > 3 {\n      \
             list.push(mut names, l)\n    } else if len(l) > 1 {\n      \
             $ echo \"skip #{l} ✓\"\n    }\n  }\n",
        ),
        (
            "a_pattern_if",
            "rs: list[result[str, str]]",
            "[ Ok(\"日本\"), Err(\"✓\") ]",
            "  mut names: list[str] = [ ]\n  for r in rs {\n    if Ok(v) := r {\n      \
             list.push(mut names, v)\n    }\n  }\n",
        ),
        (
            "filters_another_item",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    if len(l) > 3 {\n      \
             list.push(mut names, \"#{l} ✓\")\n    }\n  }\n",
        ),
        (
            "reads_the_list_in_the_item",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    \
             list.push(mut names, \"#{l} #{len(names)}\")\n  }\n",
        ),
        (
            "reads_the_list_in_the_condition",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    if len(names) < 3 {\n      \
             list.push(mut names, l)\n    }\n  }\n",
        ),
        (
            "reads_the_list_in_the_iterated_value",
            "_labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in list.map(names, proc(n) { n }) {\n    \
             list.push(mut names, l)\n  }\n",
        ),
        (
            "reads_before_the_loop",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  $ echo \"#{len(names)} ✓\"\n  for l in labels {\n    \
             list.push(mut names, l)\n  }\n",
        ),
        (
            "pushes_after_the_loop",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for l in labels {\n    list.push(mut names, l)\n  }\n  \
             list.push(mut names, \"end ✓\")\n",
        ),
        (
            "starts_non_empty",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ \"✓\" ]\n  for l in labels {\n    \
             list.push(mut names, l)\n  }\n",
        ),
        (
            "pushes_into_a_field",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut card := Card{ labels: [ ] }\n  for l in labels {\n    \
             list.push(mut card.labels, l)\n  }\n  $ echo \"#{len(card.labels)} ✓\"\n",
        ),
        (
            "loops_over_a_range",
            "n: int",
            "3",
            "  mut ids: list[int] = [ ]\n  for i in 0..<n {\n    list.push(mut ids, i)\n  }\n  \
             $ echo \"#{len(ids)} — 日本\"\n",
        ),
        (
            "loops_over_a_map",
            "table: map[str, str]",
            "{ \"日本\": \"Zoë\" }",
            "  mut names: list[str] = [ ]\n  for v in table {\n    list.push(mut names, v)\n  }\n",
        ),
        (
            "binds_two_names",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  for _i, l in labels {\n    list.push(mut names, l)\n  }\n",
        ),
        (
            "nests_in_an_if",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  if len(labels) > 0 {\n    for l in labels {\n      \
             list.push(mut names, l)\n    }\n  }\n",
        ),
        (
            "runs_in_parallel",
            "labels: list[str]",
            "[ \"日本\" ]",
            "  mut names: list[str] = [ ]\n  parallel for l in labels {\n    \
             list.push(mut names, l)\n  }\n",
        ),
    ];
    let mut src = String::from(
        "import \"std:list\"\n\nCard :: struct {\n  labels: list[str],\n}\n\n\
         bump :: proc(mut n: int, label: str) -> str {\n  n = n + 1\n  \"#{label} #{n} ✓\"\n}\n\n",
    );
    let mut expected = Vec::new();
    for (i, (name, params, _, body)) in flagged.iter().chain(&left).enumerate() {
        let at = src.lines().count();
        if i < flagged.len() {
            let offset = body
                .lines()
                .position(|line| line.trim_start().starts_with("for "))
                .expect("a flagged case has a for");
            expected.push(("push-loop", "daemon.afk", at + 2 + offset));
        }
        let body = if body.contains("echo") {
            (*body).to_owned()
        } else {
            format!("{body}{PUSH_ECHO}")
        };
        let _ = write!(src, "{name} :: proc({params}) {{\n{body}}}\n\n");
    }
    src.push_str("main :: proc() {\n");
    for (name, _, args, _) in flagged.iter().chain(&left) {
        let _ = writeln!(src, "  {name}({args})");
    }
    src.push_str("}\n");
    let found = lint(&[("daemon.afk", &src)]);
    assert_eq!(placed(&found), expected, "{found:#?}\n{src}");
    let hint = |f: &Found| {
        f.diagnostic
            .labels
            .iter()
            .find(|label| label.kind == LabelKind::Hint)
            .expect("a push-loop finding has a hint")
            .message
            .clone()
    };
    assert_eq!(found[0].diagnostic.message, "build names with list.map");
    assert_eq!(hint(&found[0]), "list.map(labels, proc(l) { … })");
    assert_eq!(found[1].diagnostic.message, "build names with list.filter");
    assert_eq!(hint(&found[1]), "list.filter(labels, proc(l) { … })");

    // The hint names std:list by whatever name the file binds it as.
    let aliased = "import \"std:list\" as l\n\n\
        main :: proc() {\n  labels := [ \"日本\", \"Zoë\" ]\n  mut names: list[str] = [ ]\n  \
        for label in labels {\n    l.push(mut names, \"#{label} ✓\")\n  }\n  \
        $ echo \"#{len(names)} — 日本\"\n}\n";
    let found = lint(&[("daemon.afk", aliased)]);
    assert_eq!(
        placed(&found),
        [("push-loop", "daemon.afk", 6)],
        "{found:#?}"
    );
    assert_eq!(hint(&found[0]), "l.map(labels, proc(label) { … })");
}

/// The enum the `rebuilt-arm` cases match on.
const BUILD: &str = "Build :: enum { Queued, Running(int), Failed(str, int) }\n\n";

/// The proc the result cases of the `rebuilt-arm` test match on.
const TAG: &str = "release_tag :: proc(body: str) -> result[str, str] {\n  \
                   if body == \"\" {\n    Err(\"夜間 ✓\")\n  } else {\n    Ok(body)\n  }\n}\n\n";

/// A proc matching `release_tag(body)` with `arms`, and the `main` that calls it.
fn tagged(ret: &str, arms: &str) -> String {
    format!(
        "{TAG}check :: proc(body: str) -> {ret} {{\n  match release_tag(body) {{\n{arms}  }}\n}}\n\n\
         main :: proc() {{\n  _ = check(\"日本\")\n}}\n"
    )
}

/// A proc matching a `Build` with a middle arm and `last`, and the `main` that calls it.
/// `params` are its parameters after `b`, `setup` the lines before the `match` and `queued`
/// what the `Queued` arm runs.
fn settle(params: &str, setup: &str, queued: &str, last: &str) -> String {
    let (decl, arg) = if params.is_empty() {
        ("b: Build", "Running(2)")
    } else {
        ("b: Build, e: int", "Running(2), 3")
    };
    format!(
        "{BUILD}settle :: proc({decl}) -> Build {{\n{setup}  match b {{\n    \
         Queued => Running({queued})\n    Running(n) => Running(n + 1)\n{last}  }}\n}}\n\n\
         main :: proc() {{\n  _ = settle({arg})\n}}\n"
    )
}

/// `settle` with the match inside a `for` over `e`.
fn settle_in_loop(last: &str) -> String {
    format!(
        "{BUILD}settle :: proc(b: Build) -> Build {{\n  mut out := b\n  for e in [ 1, 2 ] {{\n    \
         out = match b {{\n      Queued => Running(e)\n      Running(n) => Running(n + 1)\n\
         {last}    }}\n  }}\n  out\n}}\n\n\
         main :: proc() {{\n  _ = settle(Running(2))\n}}\n"
    )
}

/// One case of the `rebuilt-arm` test: its source, the flagged arm as written with the name
/// its message gives, and the source with that arm written as the hint says.
type RebuiltCase = (
    &'static str,
    String,
    Option<(&'static str, &'static str)>,
    Option<String>,
);

#[test]
fn rebuilt_arm_flags_an_arm_that_gives_back_its_value_and_nothing_else() {
    let ok_arm = "    Ok(tag) => Ok(\"#{tag} — 日本\")\n";
    let failed = "    Failed(why, code) => Failed(why, code)\n";
    let cases: Vec<RebuiltCase> = vec![
        (
            "err_first",
            tagged("result[str, str]", &format!("    Err(e) => Err(e)\n{ok_arm}")),
            Some(("Err(e) => Err(e)", "e")),
            Some(tagged("result[str, str]", &format!("{ok_arm}    e => e\n"))),
        ),
        (
            "err_last",
            tagged("result[str, str]", &format!("{ok_arm}    Err(e) => Err(e)\n")),
            Some(("Err(e) => Err(e)", "e")),
            Some(tagged("result[str, str]", &format!("{ok_arm}    e => e\n"))),
        ),
        (
            "one_value_keeps_its_name",
            tagged("result[str, str]", &format!("    Err(why) => Err(why)\n{ok_arm}")),
            Some(("Err(why) => Err(why)", "why")),
            Some(tagged("result[str, str]", &format!("{ok_arm}    why => why\n"))),
        ),
        (
            "ok_is_rebuilt_too",
            tagged(
                "result[str, str]",
                "    Ok(tag) => Ok(tag)\n    Err(e) => Err(\"#{e} ✓\")\n",
            ),
            Some(("Ok(tag) => Ok(tag)", "tag")),
            Some(tagged(
                "result[str, str]",
                "    Err(e) => Err(\"#{e} ✓\")\n    tag => tag\n",
            )),
        ),
        (
            "a_block_of_the_value_and_parentheses",
            tagged(
                "result[str, str]",
                &format!("    Err(e) => {{ (Err(e)) }}\n{ok_arm}"),
            ),
            Some(("Err(e) => { (Err(e)) }", "e")),
            Some(tagged("result[str, str]", &format!("{ok_arm}    e => e\n"))),
        ),
        (
            "two_values_in_order",
            settle("", "", "1", failed),
            Some(("Failed(why, code) => Failed(why, code)", "e")),
            Some(settle("", "", "1", "    e => e\n")),
        ),
        (
            "e_is_a_local",
            settle("", "  e := 7\n", "e", failed),
            Some(("Failed(why, code) => Failed(why, code)", "e2")),
            Some(settle("", "  e := 7\n", "e", "    e2 => e2\n")),
        ),
        (
            "e_is_a_parameter",
            settle("e", "", "e", failed),
            Some(("Failed(why, code) => Failed(why, code)", "e2")),
            Some(settle("e", "", "e", "    e2 => e2\n")),
        ),
        (
            "e_is_a_loop_variable",
            settle_in_loop(failed),
            Some(("Failed(why, code) => Failed(why, code)", "e2")),
            Some(settle_in_loop("      e2 => e2\n")),
        ),
        (
            "e_is_a_local_definition",
            settle("", "  e :: proc() -> int { 7 }\n", "e()", failed),
            Some(("Failed(why, code) => Failed(why, code)", "e2")),
            Some(settle("", "  e :: proc() -> int { 7 }\n", "e()", "    e2 => e2\n")),
        ),
        (
            "e_and_e2_are_taken",
            settle("e", "  e2 := 7\n", "e + e2", failed),
            Some(("Failed(why, code) => Failed(why, code)", "e3")),
            Some(settle("e", "  e2 := 7\n", "e + e2", "    e3 => e3\n")),
        ),
        (
            "two_flagged_arms_flag_the_last",
            format!(
                "{BUILD}settle :: proc(b: Build) -> Build {{\n  match b {{\n    Queued => Running(1)\n    \
                 Running(n) => Running(n)\n{failed}  }}\n}}\n\n\
                 main :: proc() {{\n  _ = settle(Running(2))\n}}\n"
            ),
            Some(("Failed(why, code) => Failed(why, code)", "e")),
            Some(format!(
                "{BUILD}settle :: proc(b: Build) -> Build {{\n  match b {{\n    Queued => Running(1)\n    \
                 Running(n) => Running(n)\n    e => e\n  }}\n}}\n\n\
                 main :: proc() {{\n  _ = settle(Running(2))\n}}\n"
            )),
        ),
        (
            "another_result_type",
            tagged("result[nil, str]", "    Err(e) => Err(e)\n    Ok(_) => Ok()\n"),
            None,
            None,
        ),
        (
            "names_swapped",
            "Pair :: enum { Empty, Both(str, str) }\n\n\
             swap :: proc(p: Pair) -> Pair {\n  match p {\n    Empty => Both(\"夜間\", \"✓\")\n    \
             Both(a, b) => Both(b, a)\n  }\n}\n\n\
             main :: proc() {\n  _ = swap(Both(\"日本\", \"Zoë\"))\n}\n"
                .to_owned(),
            None,
            None,
        ),
        (
            "a_place_that_is_skipped",
            settle("", "", "1", "    Failed(why, _) => Failed(why, 0)\n"),
            None,
            None,
        ),
        (
            "a_guarded_arm",
            tagged(
                "result[str, str]",
                "    Err(e) if e == \"\" => Err(e)\n    Err(e) => Err(\"#{e} ✓\")\n    \
                 Ok(tag) => Ok(\"#{tag} ✓\")\n",
            ),
            None,
            None,
        ),
        (
            "another_member",
            tagged("result[str, str]", "    Err(e) => Ok(e)\n    Ok(v) => Err(v)\n"),
            None,
            None,
        ),
        (
            "a_statement_before_the_value",
            tagged(
                "result[str, str]",
                &format!("    Err(e) => {{\n      _ = len(e)\n      Err(e)\n    }}\n{ok_arm}"),
            ),
            None,
            None,
        ),
        (
            "a_mut_place",
            tagged("result[str, str]", &format!("    Err(mut e) => Err(e)\n{ok_arm}")),
            None,
            None,
        ),
        (
            "a_match_with_a_catch_all",
            tagged(
                "result[str, str]",
                "    Err(e) => Err(e)\n    _ => Ok(\"夜間 ✓\")\n",
            ),
            None,
            None,
        ),
        (
            "a_match_with_a_last_name",
            tagged("result[str, str]", "    Err(e) => Err(e)\n    rest => rest\n"),
            None,
            None,
        ),
        (
            "a_guarded_catch_all",
            tagged(
                "result[str, str]",
                "    Err(e) => Err(e)\n    other if len(body) > 3 => other\n    _ => Ok(\"✓\")\n",
            ),
            None,
            None,
        ),
        (
            "a_match_used_as_a_statement",
            format!(
                "{TAG}check :: proc(body: str) {{\n  match release_tag(body) {{\n    \
                 Err(e) => $ echo #{{e}}\n    Ok(tag) => $ echo #{{tag}}\n  }}\n}}\n\n\
                 main :: proc() {{\n  check(\"日本\")\n}}\n"
            ),
            // A statement `match` gives no value, and an arm of one cannot build a result.
            None,
            None,
        ),
    ];
    let hint = |f: &Found| {
        f.diagnostic
            .labels
            .iter()
            .find(|label| label.kind == LabelKind::Hint)
            .expect("a rebuilt-arm finding has a hint")
            .message
            .clone()
    };
    for (name, src, flagged, rewritten) in &cases {
        let found = lint(&[("daemon.afk", src)]);
        if let Some((arm, written)) = flagged {
            let line = src
                .lines()
                .position(|line| line.trim() == *arm)
                .expect("the flagged arm is in the source");
            assert_eq!(
                placed(&found),
                [("rebuilt-arm", "daemon.afk", line + 1)],
                "{name}: {found:#?}\n{src}"
            );
            assert_eq!(
                found[0].diagnostic.message,
                format!("this arm gives back the value it took; write {written} => {written}"),
                "{name}"
            );
            assert_eq!(
                hint(&found[0]),
                format!("write {written} => {written} as the last arm"),
                "{name}"
            );
        } else {
            // The `mut` place of its case is never changed, which is its own finding.
            let rest: Vec<_> = placed(&found)
                .into_iter()
                .filter(|(rule, ..)| *rule != "unused-mut")
                .collect();
            assert_eq!(rest, [], "{name}: {found:#?}\n{src}");
        }
        // The hand rewrite loads, and warns of nothing more: the picked name is free.
        if let Some(rewritten) = rewritten {
            let found = lint(&[("daemon.afk", rewritten)]);
            assert_eq!(
                placed(&found),
                [],
                "{name} rewritten: {found:#?}\n{rewritten}"
            );
        }
    }
}

#[test]
fn sh_interpolation_spares_a_safe_constant_whatever_the_environment() {
    // A `pkg.NAME` of a constant written as a safe literal is no paste. One that reads
    // `env.get(…)`, like the call written inline, is, whether or not the linting machine has
    // the variable: the daemon's environment can differ from lint's.
    let daemon = "import \"afkd\"\nimport \"svc:manual\"\nimport \"tools\"\nimport \"std:env\"\n\n\
        notes :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    \
          _ = sh(\"make #{tools.TARGET}\")\n    \
          _ = sh(\"make #{tools.FROM_ENV}\")\n    \
          _ = sh(\"make #{env.get(\"X\") ?? \"safe\"}\")\n  }\n}\n";
    let tools =
        "import \"std:env\"\n\nTARGET :: \"release\"\nFROM_ENV :: env.get(\"X\") ?? \"safe\"\n";
    let files = tree(&[("daemon.afk", daemon), ("tools/tools.afk", tools)]);
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    let bare = lint_tree(&files, &plugins, &|_| None);
    let set = lint_tree(&files, &plugins, &|name| {
        (name == "X").then(|| "safe".to_owned())
    });
    let expected = [
        ("sh-interpolation", "daemon.afk", 9),
        ("sh-interpolation", "daemon.afk", 10),
    ];
    assert_eq!(placed(&bare), expected, "{bare:#?}");
    assert_eq!(placed(&set), expected, "{set:#?}");
}

#[test]
fn every_sh_interpolation_hint_that_writes_code_loads_and_does_not_warn() {
    // Each proc runs one command whose hint writes code: an `exec` list with its options for a
    // call that writes them, a `$` line with a `#{…}` lifted out of its quotes, one reading a
    // field, an `exec` list with its options for a local given one string, and an `exec` list
    // for a local built up by `cmd = "#{cmd} …"`, with a `str`, an `int` written as text and a
    // field.
    let daemon = "import \"afkd\"\nimport \"std:int\"\n\n\
        literal :: proc(branch: str, dir: str) {\n  \
          _ = sh(\"git -C #{dir} checkout '日本 #{branch}'\", timeout=1h, cwd=dir)\n}\n\n\
        quoted :: proc(name: str) {\n  \
          _ = sh(\"notify \\\"Zoë: #{name} ✓\\\" --tag='#{name}'\")\n}\n\n\
        field :: proc(run: afkd.Run) {\n  \
          _ = sh(\"ls #{run.scratch_dir}/日本\")\n}\n\n\
        held :: proc(branch: str) {\n  \
          line := \"git checkout #{branch} — 確認\"\n  \
          _ = sh(line, timeout=5m)\n  \
          $ echo #{line}\n}\n\n\
        built :: proc(pkg: str) {\n  \
          mut args := \"cargo test\"\n  \
          args = \"#{args} -p #{pkg}\"\n  \
          _ = sh(args, timeout=30m)\n}\n\n\
        counted :: proc(jobs: int) {\n  \
          mut cmd := \"make\"\n  \
          n := int.to_str(jobs)\n  \
          cmd = \"#{cmd} -j #{n} --message='日本 ✓'\"\n  \
          _ = sh(cmd)\n}\n\n\
        scratch :: proc(run: afkd.Run) {\n  \
          mut cmd := \"ls\"\n  \
          cmd = \"#{cmd} -la #{run.scratch_dir}\"\n  \
          _ = sh(cmd)\n}\n";
    let found = lint(&[("daemon.afk", daemon)]);
    // The code each hint writes, by the line of the call it stands in for.
    let mut written: Vec<(usize, String)> = found
        .iter()
        .filter(|f| f.diagnostic.lint == Some(Lint::ShInterpolation))
        .map(|f| {
            let hint = f
                .diagnostic
                .labels
                .iter()
                .find(|label| label.kind == LabelKind::Hint)
                .expect("an sh-interpolation finding has a hint");
            let (_, code) = hint.message.split_once(": ").expect("the hint writes code");
            (
                f.file.position(f.diagnostic.span.start).line,
                code.to_owned(),
            )
        })
        .collect();
    written.dedup();
    let codes: Vec<&str> = written.iter().map(|(_, code)| code.as_str()).collect();
    assert_eq!(
        codes,
        [
            "exec([ \"git\", \"-C\", dir, \"checkout\", \"日本 #{branch}\" ], timeout=1h, cwd=dir)",
            "$ notify \"Zoë: \"#{name}\" ✓\" --tag=#{name}",
            "$ ls #{run.scratch_dir}/日本",
            "exec([ \"git\", \"checkout\", branch, \"—\", \"確認\" ], timeout=5m)",
            "exec([ \"cargo\", \"test\", \"-p\", pkg ], timeout=30m)",
            "exec([ \"make\", \"-j\", n, \"--message=日本 ✓\" ])",
            "exec([ \"ls\", \"-la\", \"#{run.scratch_dir}\" ])",
        ],
        "{found:#?}"
    );
    let mut lines: Vec<String> = daemon.lines().map(str::to_owned).collect();
    for (line, code) in &written {
        lines[line - 1] = format!("  _ = {code}");
    }
    let fixed = lines.join("\n") + "\n";
    let plugins = Plugins::new(&[], support::agents()).expect("no stand-in to read");
    let (checked, _) = build_tree(&tree(&[("daemon.afk", &fixed)]), &plugins, &|_| None, None);
    let errors: Vec<&Found> = checked
        .iter()
        .filter(|f| f.diagnostic.severity == Severity::Error)
        .collect();
    assert!(errors.is_empty(), "{fixed}\n{errors:#?}");
    let warned: Vec<Found> = lint(&[("daemon.afk", &fixed)])
        .into_iter()
        .filter(|f| f.diagnostic.lint == Some(Lint::ShInterpolation))
        .collect();
    assert!(warned.is_empty(), "{fixed}\n{warned:#?}");
}

#[test]
fn format_tree_formats_each_file_by_its_printer() {
    // A package file with a misaligned trailing comment and wide glyphs, a plugin's config file
    // the package printer cannot read, and a package file that does not parse.
    let daemon = "A :: 1   // 夜間ビルド\nLONG_NAME :: \"媒体 ✓ ingest\" // ok\n";
    let settings = "board   \"媒体 — ingest\"\ntoken \"REPLACE_ME\"   // 秘密\n";
    let broken = "// 夜間ビルド\nTOOLS :: [ \"Bash\",\nA :: 1\n";
    let files = tree(&[
        ("daemon.afk", daemon),
        ("plugins/@acme/kanban.afk", settings),
        ("jobs/broken.afk", broken),
    ]);
    assert!(
        format(settings, support::agents()).is_err(),
        "the package printer cannot read a settings file"
    );

    let formatted = format_tree(&files, support::agents());
    let outcomes: Vec<(&str, &FmtOutcome)> = formatted
        .report
        .files
        .iter()
        .map(|f| (f.path.as_str(), &f.outcome))
        .collect();
    let [(_, FmtOutcome::Changed), (_, FmtOutcome::Changed), (_, FmtOutcome::Faulted(fault))] =
        outcomes.as_slice()
    else {
        panic!("{outcomes:#?}");
    };
    let FmtFault::Syntax(lines) = fault else {
        panic!("{fault:?}");
    };
    assert!(lines[0].starts_with("jobs/broken.afk:3:"), "{lines:?}");
    let paths: Vec<&str> = outcomes.iter().map(|(path, _)| *path).collect();
    assert_eq!(
        paths,
        ["daemon.afk", "plugins/@acme/kanban.afk", "jobs/broken.afk"]
    );
    assert!(formatted.report.changed() && formatted.report.faulted());

    assert_eq!(
        formatted.files,
        tree(&[
            ("daemon.afk", &format(daemon, support::agents()).unwrap()),
            (
                "plugins/@acme/kanban.afk",
                &format_settings(settings, support::agents()).unwrap()
            ),
            ("jobs/broken.afk", broken),
        ])
    );
}

/// The package `team`: the structs, a generic box and an alias that gives its type, and two
/// constants written as literals.
const TEAM_PACKAGE: &str = r#"import "std:fn"

Remote :: struct { name: str, url: str }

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

scale :: proc(x: int, ~by: int) -> int {
  x * by
}

Box[T] :: struct { value: T }

IntBox :: Box[int]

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
  tier: 3,
  // closing remark
}

BOXED :: IntBox{ value: 7 }
"#;

/// The entry file: a literal of `team`'s struct, and one of its own box.
const TEAM_DAEMON: &str = r#"import "std:fn"
import "team"

OPS :: team.Team{
  key: "OPS 夜間",
  remote: team.Remote{ name: "up", url: "u" },
  labels: [ "a" ],
  more: [],
  limits: {},
  none: {},
  hook: fn.partial(team.scale, by=2),
}
"#;

/// The test file of package `team`, which may hold no settings body (§3.8): a constant
/// written as a literal that fmt leaves so, and a test that reads it.
const TEAM_TESTS: &str = r#"import "std:fn"

// The team the tests run against.
FIXTURE :: Team{
  key: "FIX",
  remote: Remote{ name: "origin", url: "u" },
  labels: ["a", "b"],
  limits: { "wide key": 1, small: 2 }, // two limits
  hook: fn.partial(scale, by=3),
  more: [],
  none: {},
}

test "the fixture's key" {
  if FIXTURE.key != "FIX" {
    fail("the key is #{FIXTURE.key}")
  }
}
"#;

/// The value of each `(package, constant)` of the tree `files`, loaded from disk.
#[track_caller]
fn values(files: &[(String, String)], names: &[(&str, &str)]) -> Vec<Value> {
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let dir = support::config_dir(&files);
    let program = support::load_dir(dir.path(), &[]);
    let env = support::env_of(&[]);
    let resolved = resolve(&program, &support::with_env(&[], &env));
    names
        .iter()
        .map(|(pkg, name)| {
            resolved.packages[*pkg].names[*name]
                .value
                .clone()
                .unwrap_or_else(|| panic!("{pkg}.{name} has no value"))
        })
        .collect()
}

#[test]
fn a_struct_constant_is_flagged_rewritten_as_a_body_and_holds_the_same_value() {
    let files = tree(&[
        ("daemon.afk", TEAM_DAEMON),
        ("team/teams.afk", TEAM_PACKAGE),
        ("team/teams_test.afk", TEAM_TESTS),
    ]);
    let names = [("main", "OPS"), ("team", "DEV_TEAM"), ("team", "BOXED")];
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let before = values(&files, &names);

    // One finding per constant, in each package file; the test file's constant has none.
    let found: Vec<Found> = lint(&borrowed)
        .into_iter()
        .filter(|f| f.diagnostic.lint == Some(Lint::StructConstantBody))
        .collect();
    assert_eq!(
        placed(&found),
        [
            ("struct-constant-body", "daemon.afk", 4),
            ("struct-constant-body", "team/teams.afk", 27),
            ("struct-constant-body", "team/teams.afk", 41),
        ],
        "{found:#?}"
    );
    let words: Vec<(String, Vec<String>)> = found
        .iter()
        .map(|f| {
            let finding = f.diagnostic.clone().named();
            let hints = finding.labels.iter().map(|l| l.message.clone()).collect();
            (finding.message, hints)
        })
        .collect();
    for (word, name) in words.iter().zip(["OPS", "DEV_TEAM", "BOXED"]) {
        assert_eq!(
            word,
            &(
                format!("struct-constant-body: write {name} as a settings body"),
                vec!["afkd fmt writes it so".to_owned()]
            )
        );
    }

    // fmt changes both package files and leaves the test file byte for byte, and the
    // constants hold what they held.
    let formatted = format_tree(&files, support::agents());
    let outcomes: Vec<&FmtOutcome> = formatted.report.files.iter().map(|f| &f.outcome).collect();
    assert_eq!(
        outcomes,
        [
            &FmtOutcome::Changed,
            &FmtOutcome::Changed,
            &FmtOutcome::Unchanged
        ],
        "{outcomes:#?}"
    );
    assert_ne!(formatted.files, files);
    assert_eq!(formatted.files[2], files[2]);
    assert_eq!(formatted.files[2].1, TEAM_TESTS);
    assert_eq!(values(&formatted.files, &names), before);

    // The formatted tree loads, test file included, with no diagnostic.
    let loaded: Vec<(&str, &str)> = formatted
        .files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let dir = support::config_dir(&loaded);
    let (report, _) = support::typecheck_tests(dir.path(), Tests::Check);
    assert_eq!(report, "");

    // A second pass changes nothing, and the result lints clean of the rule.
    let again = format_tree(&formatted.files, support::agents());
    let outcomes: Vec<&FmtOutcome> = again.report.files.iter().map(|f| &f.outcome).collect();
    assert_eq!(
        outcomes,
        [
            &FmtOutcome::Unchanged,
            &FmtOutcome::Unchanged,
            &FmtOutcome::Unchanged
        ],
        "{outcomes:#?}"
    );
    assert_eq!(again.files, formatted.files);
    let borrowed: Vec<(&str, &str)> = formatted
        .files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let left: Vec<Found> = lint(&borrowed)
        .into_iter()
        .filter(|f| f.diagnostic.lint == Some(Lint::StructConstantBody))
        .collect();
    assert!(left.is_empty(), "{left:#?}");
}

/// The entry file of the tree the structs below are declared in: a literal of a struct of the
/// package, of one another file declares, of a generic one and one of an imported package.
const KIND_DAEMON: &str = r#"import "team"

G :: Box{ value: 7 }

H :: team.Box{ value: 7 }

DEV :: Team{ key: "DEV" }

OPS :: team.Team{ key: "OPS" }
"#;

/// The structs of the entry file's package, a generic alias and a literal through it.
const KIND_TYPES: &str = r"Box[T] :: struct {
  value: T,
}

Team :: struct {
  key: str,
}

Slot[T] :: Box[T]

S :: Slot{ value: 1 }
";

/// Package `team`, which declares a generic `Box` and a plain `Team` of its own.
const KIND_TEAM: &str = r"Box[T] :: struct {
  value: T,
}

Team :: struct {
  key: str,
}
";

/// The names of `files`' constants written as a settings body.
fn bodies(files: &[(String, String)]) -> Vec<String> {
    let mut names = Vec::new();
    // Every file of these trees is a package file.
    for (_, text) in files {
        let parsed = afkd_lang::parse(text, support::agents());
        for item in &parsed.file.items {
            if let afkd_lang::Item::Decl(decl) = item {
                if matches!(decl.value, afkd_lang::DeclValue::StructBody(_)) {
                    names.push(decl.name.name.clone());
                }
            }
        }
    }
    names.sort();
    names
}

/// The constants `afkd lint` asks a settings body for in `files`, loaded from disk with the
/// provider `plugin` installed, if one, by name.
fn asked_for(files: &[(String, String)], plugin: Option<&str>) -> Vec<String> {
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let dir = support::config_dir(&borrowed);
    let installed: Vec<_> = plugin
        .map(|name| support::provider(dir.path(), name))
        .into_iter()
        .collect();
    let program = support::load_dir(dir.path(), &installed);
    let env = support::env_of(&[]);
    let resolved = resolve(&program, &support::with_env(&installed, &env));
    let mut names: Vec<String> = resolved
        .diagnostics
        .iter()
        .filter(|d| d.diagnostic.lint == Some(Lint::StructConstantBody))
        .map(|d| {
            let message = &d.diagnostic.message;
            let name = message
                .strip_prefix("write ")
                .and_then(|m| m.strip_suffix(" as a settings body"));
            name.unwrap_or_else(|| panic!("{message}")).to_owned()
        })
        .collect();
    names.sort();
    names
}

#[test]
fn only_the_literals_a_load_reads_as_a_body_are_flagged_and_rewritten() {
    let files = tree(&[
        ("daemon.afk", KIND_DAEMON),
        ("types.afk", KIND_TYPES),
        ("team/team.afk", KIND_TEAM),
    ]);
    let names = [
        ("main", "G"),
        ("main", "H"),
        ("main", "DEV"),
        ("main", "OPS"),
        ("main", "S"),
    ];
    let before = values(&files, &names);

    // A generic struct's literal, whichever file or package declares it, and one through an
    // alias that takes a type, are no body's header; the others are.
    assert_eq!(asked_for(&files, None), ["DEV", "OPS"]);

    let formatted = format_tree(&files, support::agents());
    assert_eq!(bodies(&formatted.files), ["DEV", "OPS"]);
    let daemon = &formatted.files[0].1;
    for kept in ["G :: Box{ value: 7 }", "H :: team.Box{ value: 7 }"] {
        assert!(daemon.contains(kept), "{daemon}");
    }
    assert!(daemon.contains("DEV :: Team {"), "{daemon}");
    assert!(daemon.contains("OPS :: team.Team {"), "{daemon}");
    assert_eq!(formatted.files[1], files[1], "S stays as written");
    assert_eq!(formatted.files[2], files[2]);

    // The formatted tree loads with the values it held.
    let loaded: Vec<(&str, &str)> = formatted
        .files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let dir = support::config_dir(&loaded);
    let (report, _) = support::typecheck_tests(dir.path(), Tests::Check);
    assert_eq!(report, "");
    assert_eq!(values(&formatted.files, &names), before);

    // A second pass changes nothing.
    let again = format_tree(&formatted.files, support::agents());
    assert_eq!(again.files, formatted.files);
    assert!(!again.report.changed(), "{again:?}");
    assert_eq!(asked_for(&formatted.files, None), Vec::<String>::new());
}

/// The entry file of the parity fixture: every kind of literal the rule and `afkd fmt` judge.
const PARITY_DAEMON: &str = r#"import "team"

PLAIN :: Team{ key: "a" }

QUALIFIED :: team.Team{ key: "b" }

GENERIC :: Box{ value: 7 }

QUALIFIED_GENERIC :: team.Box{ value: 7 }

THROUGH_ALIAS :: Slot{ value: 1 }

PLUGGED :: Acct{ api_key: "lin_api_x" }

UNDECLARED :: Nowhere{ key: "n" }

INLINE_PROC :: Hooked{ hook: proc(x: int) -> int { return x } }

IF_FIELD :: Team{
  key: if true {
    "a"
  } else {
    "b"
  },
}

MARKER_INSIDE :: Team{
  key: "m",
  // fmt: off
}

// fmt: off
KEPT :: Team{ key: "k" }
// fmt: on

AFTER :: Team{ key: "z" }
"#;

/// The `types.afk` of the parity fixture, in the entry's package: plain and generic structs,
/// an alias that gives a plugin's struct and one with a proc field.
const PARITY_TYPES: &str = r#"import "@test/tracker"

Box[T] :: struct {
  value: T,
}

Team :: struct {
  key: str,
}

Hooked :: struct {
  hook: proc(x: int) -> int,
}

Slot[T] :: Box[T]

Acct :: tracker.Workspace
"#;

#[test]
fn the_lint_skips_a_literal_with_a_match_field() {
    // A `match` is code, which a settings body cannot hold. `afkd fmt` cannot lay one out in
    // a literal's braces, so it never reaches a rewrite, and the lint must not ask for one.
    // (A `$` line is no field value: the parser refuses one.)
    let files = tree(&[(
        "daemon.afk",
        r#"Team :: struct {
  key: str,
}

MATCHED :: Team{
  key: match r {
    Ok(v) => v;
    Err(_) => "y"
  },
}

PLAIN :: Team{ key: "a" }
"#,
    )]);
    assert_eq!(asked_for(&files, None), ["PLAIN"]);
}

#[test]
fn the_lint_flags_exactly_the_constants_fmt_rewrites() {
    let files = tree(&[
        ("daemon.afk", PARITY_DAEMON),
        ("types.afk", PARITY_TYPES),
        ("team/team.afk", KIND_TEAM),
    ]);
    let flagged = asked_for(&files, Some("@test/tracker"));
    let formatted = format_tree(&files, support::agents());
    assert!(!formatted.report.faulted(), "{:?}", formatted.report);
    let rewritten = bodies(&formatted.files);
    assert_eq!(flagged, rewritten, "the lint and fmt disagree");
    assert_eq!(flagged, ["AFTER", "PLAIN", "QUALIFIED"]);
}

/// The entry file of the `needless-return` tree: a nil proc that ends on a `return`, called
/// from a service, and the package `jobs`, which the service reads.
const NEEDLESS_DAEMON_BEFORE: &str = r#"import "afkd"
import "std:io"
import "std:str"
import "svc:manual"

import "jobs"

Lane :: enum { Fast, Slow }

note :: proc(lane: Lane) {
  io.println("レーン — #{str.from_enum(lane)}")
  return // 済み
}

build :: service(manual) {
  on_run proc(_run: afkd.Run) {
    note(Fast)
    io.println(jobs.outer("ε"))
    io.println(jobs.shown(5))
  }
}
"#;

/// The package `jobs` of the `needless-return` tree: each tail shape the rule flags, and the
/// shapes it leaves, which a constant calls at load.
const NEEDLESS_JOBS_BEFORE: &str = r##"import "std:int"

parse_port :: proc(s: str) -> result[int, str] {
  if s == "" {
    return Err("空 — empty")
  }
  Ok(len(s))
}

label :: proc(n: int) -> str {
  return "#{int.to_str(n)} 件 — 日本"
}

sign :: proc(n: int) -> str {
  if n < 0 {
    return "負"
  } else if n == 0 {
    return "零" // 正
  } else {
    return "正"
  }
}

route :: proc(s: str) -> int {
  match parse_port(s) {
    Ok(v) => return v
    Err(e) => {
      msg := "✗ #{e}"
      return -len(msg)
    }
  }
}

outer :: proc(s: str) -> str {
  inner :: proc(t: str) -> str {
    return "内 #{t}"
  }
  inner(s)
}

apply :: proc(n: int, f: proc(n: int) -> str) -> str {
  f(n)
}

shown :: proc(n: int) -> str {
  apply(
    n,
    proc(m: int) -> str {
      return "#{int.to_str(m)} ✓"
    },
  )
}

first_word :: proc(s: str) -> str {
  if s == "" {
    return "—"
  }
  s
}

find :: proc(xs: list[str], want: str) -> bool {
  for x in xs {
    if x == want {
      return true
    }
  }
  false
}

size :: proc(s: str) -> int {
  match parse_port(s) {
    Ok(v) => _ = v
    Err(_) => return 0
  }
  len(s)
}

count :: proc(s: str) -> int {
  n := match parse_port(s) {
    Ok(v) => v
    Err(_) => return 0
  }
  n + 1
}

// fmt: off
kept :: proc() -> int {
  return 7
}
// fmt: on

TEXT   :: label(7)
SIGNS  :: [sign(-1), sign(0), sign(1)]
ROUTES :: [route("80"), route("")]
FIRSTS :: [first_word(""), first_word("x")]
FOUND  :: find(["a"], "a")
SIZES  :: [size(""), size("abc")]
COUNTS :: [count(""), count("ab")]
HELD   :: kept()
"##;

/// What `afkd fmt` writes of [`NEEDLESS_DAEMON_BEFORE`], by hand: the `return` gone, its
/// comment kept on a line of its own.
const NEEDLESS_DAEMON_AFTER: &str = r#"import "afkd"
import "std:io"
import "std:str"
import "svc:manual"

import "jobs"

Lane :: enum { Fast, Slow }

note :: proc(lane: Lane) {
  io.println("レーン — #{str.from_enum(lane)}")
  // 済み
}

build :: service(manual) {
  on_run proc(_run: afkd.Run) {
    note(Fast)
    io.println(jobs.outer("ε"))
    io.println(jobs.shown(5))
  }
}
"#;

/// What `afkd fmt` writes of [`NEEDLESS_JOBS_BEFORE`], by hand: each flagged `return` is its
/// value alone, with the comment on the line kept, and the rest is as it was.
const NEEDLESS_JOBS_AFTER: &str = r##"import "std:int"

parse_port :: proc(s: str) -> result[int, str] {
  if s == "" {
    return Err("空 — empty")
  }
  Ok(len(s))
}

label :: proc(n: int) -> str {
  "#{int.to_str(n)} 件 — 日本"
}

sign :: proc(n: int) -> str {
  if n < 0 {
    "負"
  } else if n == 0 {
    "零" // 正
  } else {
    "正"
  }
}

route :: proc(s: str) -> int {
  match parse_port(s) {
    Ok(v) => v
    Err(e) => {
      msg := "✗ #{e}"
      -len(msg)
    }
  }
}

outer :: proc(s: str) -> str {
  inner :: proc(t: str) -> str {
    "内 #{t}"
  }
  inner(s)
}

apply :: proc(n: int, f: proc(n: int) -> str) -> str {
  f(n)
}

shown :: proc(n: int) -> str {
  apply(
    n,
    proc(m: int) -> str {
      "#{int.to_str(m)} ✓"
    },
  )
}

first_word :: proc(s: str) -> str {
  if s == "" {
    return "—"
  }
  s
}

find :: proc(xs: list[str], want: str) -> bool {
  for x in xs {
    if x == want {
      return true
    }
  }
  false
}

size :: proc(s: str) -> int {
  match parse_port(s) {
    Ok(v) => _ = v
    Err(_) => return 0
  }
  len(s)
}

count :: proc(s: str) -> int {
  n := match parse_port(s) {
    Ok(v) => v
    Err(_) => return 0
  }
  n + 1
}

// fmt: off
kept :: proc() -> int {
  return 7
}
// fmt: on

TEXT   :: label(7)
SIGNS  :: [sign(-1), sign(0), sign(1)]
ROUTES :: [route("80"), route("")]
FIRSTS :: [first_word(""), first_word("x")]
FOUND  :: find(["a"], "a")
SIZES  :: [size(""), size("abc")]
COUNTS :: [count(""), count("ab")]
HELD   :: kept()
"##;

/// The constants of the `needless-return` tree, which call each of its procs a load can run;
/// `outer` and `shown`, which it cannot, the service calls.
const NEEDLESS_NAMES: [(&str, &str); 8] = [
    ("jobs", "TEXT"),
    ("jobs", "SIGNS"),
    ("jobs", "ROUTES"),
    ("jobs", "FIRSTS"),
    ("jobs", "FOUND"),
    ("jobs", "SIZES"),
    ("jobs", "COUNTS"),
    ("jobs", "HELD"),
];

/// The `needless-return` findings of `files`.
fn needless_returns(files: &[(String, String)]) -> Vec<Found> {
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    lint(&borrowed)
        .into_iter()
        .filter(|f| f.diagnostic.lint == Some(Lint::NeedlessReturn))
        .collect()
}

#[test]
fn needless_return_is_flagged_where_fmt_takes_it_out_and_nowhere_else() {
    let files = tree(&[
        ("daemon.afk", NEEDLESS_DAEMON_BEFORE),
        ("jobs/jobs.afk", NEEDLESS_JOBS_BEFORE),
    ]);
    let after = tree(&[
        ("daemon.afk", NEEDLESS_DAEMON_AFTER),
        ("jobs/jobs.afk", NEEDLESS_JOBS_AFTER),
    ]);

    // Every shape loads as written, with nothing to report, and each constant holds a value.
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let dir = support::config_dir(&borrowed);
    let (report, _) = support::typecheck_tests(dir.path(), Tests::Check);
    assert_eq!(report, "");
    let before = values(&files, &NEEDLESS_NAMES);

    // The flagged `return`s are the ones that end a body, a branch or an arm of a tail `if` or
    // `match`, a nested or inline proc's, and a nil proc's bare one; no early one is.
    let found = needless_returns(&files);
    assert_eq!(
        placed(&found),
        [
            ("needless-return", "daemon.afk", 12),
            ("needless-return", "jobs/jobs.afk", 11),
            ("needless-return", "jobs/jobs.afk", 16),
            ("needless-return", "jobs/jobs.afk", 18),
            ("needless-return", "jobs/jobs.afk", 20),
            ("needless-return", "jobs/jobs.afk", 26),
            ("needless-return", "jobs/jobs.afk", 29),
            ("needless-return", "jobs/jobs.afk", 36),
            ("needless-return", "jobs/jobs.afk", 49),
        ],
        "{found:#?}"
    );

    // One finding's whole render: the caret under `return`, and the hint.
    let first = &found[1];
    assert_eq!(
        first.diagnostic.clone().named().render(&first.file),
        "jobs/jobs.afk:11:3: warning: needless-return: this return is the body's last value; \
         write the value alone\n  return \"#{int.to_str(n)} 件 — 日本\"\n  ^^^^^^\n  hint: afkd fmt takes it out\n"
    );

    // The lint and fmt read one judgement: each file's findings start where
    // `droppable_returns` says a `return` goes.
    for (path, text) in &files {
        let mut starts: Vec<usize> = afkd_lang::droppable_returns(text)
            .iter()
            .map(|span| span.start)
            .collect();
        starts.sort_unstable();
        let flagged: Vec<usize> = found
            .iter()
            .filter(|f| f.file.path() == path)
            .map(|f| f.diagnostic.span.start)
            .collect();
        assert_eq!(flagged, starts, "{path}");
    }

    // fmt writes the hand-written text, comments kept, and the values are the same.
    let formatted = format_tree(&files, support::agents());
    assert!(!formatted.report.faulted(), "{:?}", formatted.report);
    assert_eq!(formatted.files, after);
    assert_eq!(values(&formatted.files, &NEEDLESS_NAMES), before);
    assert_eq!(values(&after, &NEEDLESS_NAMES), before);

    // The formatted tree loads clean, a second pass changes nothing, and nothing is flagged.
    let loaded: Vec<(&str, &str)> = formatted
        .files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect();
    let dir = support::config_dir(&loaded);
    let (report, _) = support::typecheck_tests(dir.path(), Tests::Check);
    assert_eq!(report, "");
    let again = format_tree(&formatted.files, support::agents());
    let outcomes: Vec<&FmtOutcome> = again.report.files.iter().map(|f| &f.outcome).collect();
    assert_eq!(
        outcomes,
        [&FmtOutcome::Unchanged, &FmtOutcome::Unchanged],
        "{outcomes:#?}"
    );
    assert_eq!(again.files, formatted.files);
    let left = needless_returns(&formatted.files);
    assert!(left.is_empty(), "{left:#?}");
}
