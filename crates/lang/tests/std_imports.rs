//! Std imports (lang-v2 §3.4, §3.5, §13, §14): the kinds and functions each package
//! provides as the IR lowers them, the std functions' signatures, and the repo gate's
//! missing-import predicate. Whether a name reaches a std package (missing imports,
//! clashes, `as`, unknown or retired packages, names nothing reserves) is the
//! conformance cases in `tests/conformance/packages/`. Every load result is the full
//! §18.1 text a user reads.

mod support;

use afkd_lang::ir::{Callee, Expr, Kind, SettingValue, StmtKind};
use afkd_lang::{
    check_top, needs_std_import, parse_settings, resolve, SettingsFile, Severity, SourceFile,
};
use support::{
    assert_text, assert_typecheck, build_ir, check_diagnostics, config_dir, env_of, load_dir,
    typecheck, with_env,
};

const EXAMPLE: &str = r##"import "core"
import "core:fs"
import "core:daily"

nightly :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    notes, _ := fs.read_file("#{run.scratch_dir}/notes.md")
    $ echo #{notes}
  }
}
"##;

/// [`EXAMPLE`] without its three import lines, and the blank line after them.
fn without_imports() -> String {
    EXAMPLE
        .lines()
        .skip(4)
        .map(|line| format!("{line}\n"))
        .collect()
}

#[test]
fn the_example_checks_clean() {
    let dir = config_dir(&[("daemon.afkd", EXAMPLE)]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = build_ir(dir.path(), &[], &[]).expect("the example lowers");
    assert_eq!(program.services[0].kind, Kind::Builtin("daily".into()));
}

#[test]
fn the_example_without_its_imports_does_not_lower() {
    // Its three missing imports fail the load. The errors are the case
    // `packages/the_example_without_its_imports_is_an_error_per_missing_import`.
    let dir = config_dir(&[("daemon.afkd", &without_imports())]);
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 3, "{errors}");
}

#[test]
fn a_renamed_kind_lowers_as_its_own() {
    // A renamed `core:webhook` names its kind by the `as` name, and the semantic kind
    // stays `webhook`. What the file reports is `packages/kinds_come_from_their_imports`.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "core:webhook" as hook

deploy :: service(hook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run(run: core.Run, request: hook.Request) {
    $ echo #{request.path}
  }
}
"##,
    )]);
    let program = build_ir(dir.path(), &[], &[]).expect("a renamed kind lowers");
    assert_eq!(program.services[0].kind, Kind::Builtin("webhook".into()));
}

/// One service of each schedule kind, `service(<kind>)` written under the name each
/// import binds: `interval` as `every`, `monthly` as `mo`, the rest by their own.
const SCHEDULE_KINDS: &str = r##"import "core"
import "core:daily"
import "core:hourly"
import "core:interval" as every
import "core:manual"
import "core:monthly" as mo

beat :: service(every) {
  every 30m

  on_run(run: core.Run) {
    $ echo alive — 生存確認 ✓
  }
}

nightly :: service(daily) {
  at "02:00"

  on_run(run: core.Run) {
    $ make nightly
  }
}

chime :: service(hourly) {
  at ":15"

  on_run(run: core.Run) {
    $ echo #{run.id}
  }
}

report :: service(mo) {
  day 28
  at  "09:00"

  on_run(run: core.Run) {
    $ make report
  }
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    $ ./deploy.sh
  }
}
"##;

#[test]
fn each_schedule_kind_is_its_own_package() {
    // Each schedule kind comes from its own package, which binds its name as
    // `core:fswatch` does: the kind is that name, or the import's `as` name. Beside a
    // renamed import the kind's own name is unknown, the case
    // `packages/a_schedule_kind_beside_its_renamed_import`.
    let dir = config_dir(&[("daemon.afkd", SCHEDULE_KINDS)]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = build_ir(dir.path(), &[], &[]).expect("the schedule kinds lower");
    let kinds: Vec<&Kind> = program.services.iter().map(|s| &s.kind).collect();
    assert_eq!(
        kinds,
        ["interval", "daily", "hourly", "monthly", "manual"]
            .map(|k| Kind::Builtin(k.into()))
            .iter()
            .collect::<Vec<_>>()
    );
}

/// The diagnostics of a one-file config `src`, rendered.
fn diagnostics_of(src: &str) -> String {
    let dir = config_dir(&[("daemon.afkd", src)]);
    typecheck(dir.path(), &[], &[])
}

#[test]
fn the_retired_schedule_import_s_hint_checks_clean_written_over_it() {
    // `import "core:schedule"` is one error at the whole import, whose hint writes the
    // imports of the schedule kinds the file's services write bare, in place of it: written
    // over the import, the file checks clean. The error and its hints, with `as`, twice and
    // with no schedule kind, are `packages/the_retired_schedule_import_*`.
    let src = r##"import "core"
import "core:schedule"

nightly :: service(daily) {
  at "02:00"

  on_run(run: core.Run) {
    $ echo 夜 — #{run.id}
  }
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    $ ./deploy.sh
  }
}
"##;
    let dir = config_dir(&[("daemon.afkd", src)]);
    let program = load_dir(dir.path(), &[]);
    let resolved = resolve(&program, &with_env(&[], &env_of(&[])));
    let [split] = resolved.diagnostics.as_slice() else {
        panic!("one diagnostic: {:?}", resolved.diagnostics);
    };
    let split = &split.diagnostic;
    let text = split.labels[0]
        .message
        .strip_prefix("write ")
        .expect("a write hint");
    let fixed = format!(
        "{}{text}{}",
        &src[..split.span.start],
        &src[split.span.end..]
    );
    assert_text(&diagnostics_of(&fixed), "");
}

#[test]
fn a_bare_hourly_service_does_not_lower() {
    // A schedule kind written with no import is one error, at its first use, and the
    // load fails on it alone. The error is the case
    // `packages/a_bare_hourly_service_is_an_error_naming_core_hourly`.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"

chime :: service(hourly) {
  at ":15"

  on_run(run: core.Run) {
    $ echo 鐘
  }
}

again :: service(hourly) {
  at ":45"

  on_run(run: core.Run) {
    $ echo 鐘
  }
}
"##,
    )]);
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 1, "{errors}");
}

/// A service that polls for a file in `core:time`'s rhythm, the file's std imports
/// `imports` and its wait written `wait(…)`.
fn poller(imports: &str, wait: &str) -> String {
    format!(
        r##"import "core"; import "core:manual"{imports}

poll :: service(manual) {{
  on_run(run: core.Run) {{
    {wait}(90s)
    $ test -f "#{{run.scratch_dir}}/準備完了 — ready ✓"
  }}
}}
"##
    )
}

/// The std functions `poll`'s slot calls as statements, as the IR lowers them.
fn std_calls(dir: &std::path::Path) -> Vec<(Option<&'static str>, &'static str)> {
    let program = build_ir(dir, &[], &[]).unwrap_or_else(|errors| panic!("lowers:\n{errors}"));
    let Some(SettingValue::Code(code)) = program.services[0].settings.get("on_run") else {
        panic!("on_run is a code slot");
    };
    code.body
        .stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Expr(Expr::Call {
                callee: Callee::Std { ns, name },
                ..
            }) => Some((*ns, *name)),
            _ => None,
        })
        .collect()
}

#[test]
fn time_sleep_is_core_time() {
    // `time.sleep` is `core:time`'s one function (§14.8), read off the name the file
    // binds. Without the import it is an error: `packages/time_not_imported`.
    let sleep = [(Some("time"), "sleep")];
    let imported = config_dir(&[(
        "daemon.afkd",
        &poller("; import \"core:time\"", "time.sleep"),
    )]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_calls(imported.path()), sleep);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &poller("; import \"core:time\" as clock", "clock.sleep"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_calls(aliased.path()), sleep);
}

/// The §14.9 example: a ratio from a reply with a fallback, a number that is `0` when it
/// does not parse, and an argument that must be a number.
const STRCONV_EXAMPLE: &str = r##"import "core:strconv"
import "vendor:claude"

budget :: proc(input: string, reply: claude.Reply) -> (int, float) {
  ratio, err := strconv.parse_float(reply.text)
  if err != nil { ratio = 0.5 }

  n, _ := strconv.parse_int(input)                 // 0 when it does not parse

  _, bad := strconv.parse_int(input)
  if bad != nil { fail("not a number: #{input}: #{bad.message}") }
  return n, ratio
}
"##;

#[test]
fn strconv_example_type_checks() {
    let spec = include_str!("../../../docs/lang-v2.md");
    assert!(spec.contains(&format!("```\n{STRCONV_EXAMPLE}```\n")));
    let dir = config_dir(&[("daemon.afkd", STRCONV_EXAMPLE)]);
    assert_typecheck(dir.path(), &[], &[], "");
}

/// The §14.2 `fs.write_file` example: a write whose error is handled, and one whose
/// error is dropped on purpose.
const WRITE_FILE_EXAMPLE: &str = r##"import "core:fs"

save :: proc(dir: string, notes: string) {
  err := fs.write_file("#{dir}/notes.md", notes)
  if err != nil { fail("could not save notes: #{err.message}") }

  _ = fs.write_file("#{dir}/plan.md", notes)   // best effort: a failure is dropped
}
"##;

#[test]
fn fs_write_file_example_type_checks() {
    let spec = include_str!("../../../docs/lang-v2.md");
    assert!(spec.contains(&format!("```\n{WRITE_FILE_EXAMPLE}```\n")));
    let dir = config_dir(&[("daemon.afkd", WRITE_FILE_EXAMPLE)]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn fs_write_file_takes_a_path_and_a_text() {
    // Two strings in, an `fs.Error?` out, and a run-time call: no constant holds one.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:fs"

W :: fs.write_file("ノート/計画 ✓.md", "日本\n")

save :: proc(p: string) {
  fs.write_file(p, 3)
  fs.write_file(p)
}

count :: proc(p: string) -> int {
  return fs.write_file(p, "x")
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:3:6: error: a constant must be known at load: a call is not
W :: fs.write_file("ノート/計画 ✓.md", "日本\n")
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: a constant holds literals, other constants, env.get(…), operators, interpolation, lists, maps and struct literals
daemon.afkd:6:3: warning: the fs.Error? that fs.write_file returns is never used
  fs.write_file(p, 3)
  ^^^^^^^^^^^^^^^^^^^
  hint: check it, as in err := fs.write_file(…) then if err != nil { fail(err.message) }, or drop it with _ = fs.write_file(…)
daemon.afkd:6:20: error: expected string, found int
  fs.write_file(p, 3)
                   ^
  note: parameter text of fs.write_file takes a string
  hint: write "3"
daemon.afkd:7:3: error: missing argument text of fs.write_file
  fs.write_file(p)
  ^^^^^^^^^^^^^^^^
daemon.afkd:7:3: warning: the fs.Error? that fs.write_file returns is never used
  fs.write_file(p)
  ^^^^^^^^^^^^^^^^
  hint: check it, as in err := fs.write_file(…) then if err != nil { fail(err.message) }, or drop it with _ = fs.write_file(…)
daemon.afkd:11:10: error: expected int, found fs.Error?
  return fs.write_file(p, "x")
         ^^^^^^^^^^^^^^^^^^^^^
  note: count returns int (daemon.afkd:10)
"#,
    );
}

/// A service that reads numbers out of text with `core:strconv`, the file's std imports
/// `imports` and the package read off `ns`.
fn tally(imports: &str, ns: &str) -> String {
    format!(
        r##"import "core"; import "core:manual"{imports}

tally :: service(manual) {{
  on_run(run: core.Run) {{
    n, _ := {ns}.parse_int(" 42\n")
    f, _ := {ns}.parse_float("日本 — 0.5 ✓")
    $ echo "#{{n}} #{{f}}"
  }}
}}
"##
    )
}

/// The std functions `tally`'s slot destructures into locals, as the IR lowers them.
fn std_lets(dir: &std::path::Path) -> Vec<(Option<&'static str>, &'static str)> {
    let program = build_ir(dir, &[], &[]).unwrap_or_else(|errors| panic!("lowers:\n{errors}"));
    let Some(SettingValue::Code(code)) = program.services[0].settings.get("on_run") else {
        panic!("on_run is a code slot");
    };
    code.body
        .stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Let {
                value:
                    Expr::Call {
                        callee: Callee::Std { ns, name },
                        ..
                    },
                ..
            }
            | StmtKind::LetMany {
                value:
                    Expr::Call {
                        callee: Callee::Std { ns, name },
                        ..
                    },
                ..
            } => Some((*ns, *name)),
            _ => None,
        })
        .collect()
}

#[test]
fn strconv_is_core_strconv() {
    // `strconv.parse_int` and `strconv.parse_float` are `core:strconv`'s (§14.9), read
    // off the name the file binds. Without the import they are an error, and a misspelt
    // member another: `packages/strconv_not_imported` and `packages/strconv_has_no_member`.
    let parses = [
        (Some("strconv"), "parse_int"),
        (Some("strconv"), "parse_float"),
    ];
    let imported = config_dir(&[(
        "daemon.afkd",
        &tally("; import \"core:strconv\"", "strconv"),
    )]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), parses);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &tally("; import \"core:strconv\" as conv", "conv"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), parses);
}

#[test]
fn strconv_parses_return_a_number_and_an_error() {
    // A parse gives the number and a `strconv.Error?`, `nil` when it worked (§14.9): the
    // error is a package error under whatever name the file imports `core:strconv` as.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core:strconv"

total :: proc(text: string, e: strconv.Error?) -> int {
  n, err := strconv.parse_int(text)
  if err != nil { fail("#{text}: #{err.message}") }
  sure: int = n
  ratio, _ := strconv.parse_float(" 0.5 — 日本 ✓")
  _, bad := strconv.parse_float(text)
  _ = strconv.parse_int(text)
  last: strconv.Error? = bad
  if last != nil { return 0 }
  if e != nil { fail(e.message) }
  return sure + int(ratio)
}
"##,
        ),
        (
            "alias.afkd",
            r##"import "core:strconv" as conv

first :: proc(lines: list[string]) -> (int, conv.Error?) {
  last: conv.Error? = nil
  for line in lines {
    n, err := conv.parse_int(line)
    if err == nil { return n, nil }
    last = err
  }
  return 0, last
}
"##,
        ),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn a_strconv_parse_has_no_one_value_form() {
    // Where one value is expected a parse is the multi-value error, whose hint names the
    // number and its error; the error itself is read as every package error is (§5.4).
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:strconv"

total :: proc(text: string, e: strconv.Eror) -> int {
  x := strconv.parse_int(text)
  sure: int = strconv.parse_int(text)
  $ echo #{strconv.parse_float(text)}
  takes(strconv.parse_int(text))
  strconv.parse_int("合計 — 7")
  n, err := strconv.parse_int(text)
  y := err.message
  $ echo #{err}
  if err == err { return 0 }
  if err != nil {
    if err.ok { return 1 }
  }
  return n
}

takes :: proc(n: int) { }
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:3:32: error: unknown type "strconv.Eror"
total :: proc(text: string, e: strconv.Eror) -> int {
                               ^^^^^^^^^^^^
  hint: strconv's only type is strconv.Error
daemon.afkd:4:8: error: strconv.parse_int returns 2 values, where one value is expected
  x := strconv.parse_int(text)
       ^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: n, err := strconv.parse_int(…)
daemon.afkd:5:15: error: strconv.parse_int returns 2 values, where one value is expected
  sure: int = strconv.parse_int(text)
              ^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: n, err := strconv.parse_int(…)
daemon.afkd:6:12: error: strconv.parse_float returns 2 values, where one value is expected
  $ echo #{strconv.parse_float(text)}
           ^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: n, err := strconv.parse_float(…)
daemon.afkd:7:9: error: strconv.parse_int returns 2 values, where one value is expected
  takes(strconv.parse_int(text))
        ^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: n, err := strconv.parse_int(…)
daemon.afkd:8:3: warning: the 2 values that strconv.parse_int returns are never used
  strconv.parse_int("合計 — 7")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use them: n, err := strconv.parse_int(…), or drop them with _ = strconv.parse_int(…)
daemon.afkd:10:8: error: cannot read .message of a strconv.Error?, which may be nil
  y := err.message
       ^^^^^^^^^^^
  hint: check it first: if err != nil { … err.message … }
daemon.afkd:11:12: error: cannot interpolate a strconv.Error?
  $ echo #{err}
           ^^^
  hint: err is nil when the call worked: check it first, then read a field: if err != nil { … #{err.message} … }
daemon.afkd:12:6: error: strconv.Error? values cannot be compared
  if err == err { return 0 }
     ^^^^^^^^^^
  hint: an error compares only with nil: err != nil
daemon.afkd:14:12: error: strconv.Error has no field "ok"
    if err.ok { return 1 }
           ^^
  hint: a call that can fail returns its error, nil when it worked: test err == nil, and read err.message once err != nil
"#,
    );
}

#[test]
fn old_strconv_spellings_are_load_errors_with_the_destructure_hint() {
    // `??` and `== nil` read absence, never a failure (§5.7): on a call that hands its
    // failure back as a value, `fs.read_file`'s too, each is one error whose hint writes
    // the destructuring; a fallback of the wrong type is still its own error.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core:fs"
import "core:strconv"

spell :: proc(s: string, p: string) -> int {
  a := strconv.parse_int(s) ?? 0
  b := strconv.parse_float(s) ?? 0.5
  c := (strconv.parse_int(s)) ?? -1
  d := fs.read_file(p) ?? "none"
  e := strconv.parse_int("日本 — 42 ✓") ?? "x"
  if strconv.parse_int(s) == nil { return 0 }
  if nil != strconv.parse_float(s) { return 1 }
  if fs.read_file(p) == nil { return 2 }
  return a + c
}
"##,
        ),
        (
            "alias.afkd",
            r##"import "core:strconv" as conv

count :: proc(s: string) -> int {
  return conv.parse_int(s) ?? 0
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:5:8: error: ?? cannot read the error strconv.parse_int returns
  a := strconv.parse_int(s) ?? 0
       ^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: n, err := strconv.parse_int(…), then if err != nil { n = 0 }
daemon.afkd:6:8: error: ?? cannot read the error strconv.parse_float returns
  b := strconv.parse_float(s) ?? 0.5
       ^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: n, err := strconv.parse_float(…), then if err != nil { n = 0.5 }
daemon.afkd:7:8: error: ?? cannot read the error strconv.parse_int returns
  c := (strconv.parse_int(s)) ?? -1
       ^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: n, err := strconv.parse_int(…), then if err != nil { n = -1 }
daemon.afkd:8:8: error: ?? cannot read the error fs.read_file returns
  d := fs.read_file(p) ?? "none"
       ^^^^^^^^^^^^^^^
  hint: destructure it and check the error: text, err := fs.read_file(…), then if err != nil { text = "none" }
daemon.afkd:9:8: error: ?? cannot read the error strconv.parse_int returns
  e := strconv.parse_int("日本 — 42 ✓") ?? "x"
       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: n, err := strconv.parse_int(…), then if err != nil { n = "x" }
daemon.afkd:9:42: error: expected int, found string
  e := strconv.parse_int("日本 — 42 ✓") ?? "x"
                                           ^^^
daemon.afkd:10:6: error: == nil cannot read the error strconv.parse_int returns
  if strconv.parse_int(s) == nil { return 0 }
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and test the error, nil when the call worked: _, err := strconv.parse_int(…), then if err != nil { … }
daemon.afkd:11:6: error: != nil cannot read the error strconv.parse_float returns
  if nil != strconv.parse_float(s) { return 1 }
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and test the error, nil when the call worked: _, err := strconv.parse_float(…), then if err != nil { … }
daemon.afkd:12:6: error: == nil cannot read the error fs.read_file returns
  if fs.read_file(p) == nil { return 2 }
     ^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and test the error, nil when the call worked: _, err := fs.read_file(…), then if err != nil { … }
alias.afkd:4:10: error: ?? cannot read the error conv.parse_int returns
  return conv.parse_int(s) ?? 0
         ^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: n, err := conv.parse_int(…), then if err != nil { n = 0 }
"#,
    );
}

#[test]
fn git_is_merged_has_no_one_value_form() {
    // `git.is_merged` answers and hands back a `git.Error?` beside the answer (§14.5): used
    // where one value is expected it is the multi-value error, whose hint names the answer
    // `merged`; `??` and `== nil` read absence, not its failure.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:git"

landed :: proc(branch: string) -> bool {
  if !git.is_merged("HEAD", into="origin/master") { fail("the push did not land") }
  x := git.is_merged(branch, into="master")
  takes(git.is_merged(branch, into="master"))
  $ echo #{git.is_merged("feat/ünï — 日本", into="master")}
  git.is_merged(branch, into="main")
  y := git.is_merged(branch, into="master") ?? false
  if git.is_merged(branch, into="master") == nil { return false }
  merged, err := git.is_merged(branch, into="master")
  $ echo #{err.message}
  return git.is_merged(branch, into="master")
}

takes :: proc(merged: bool) { }
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:7: error: git.is_merged returns 2 values, where one value is expected
  if !git.is_merged("HEAD", into="origin/master") { fail("the push did not land") }
      ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: merged, err := git.is_merged(…)
daemon.afkd:5:8: error: git.is_merged returns 2 values, where one value is expected
  x := git.is_merged(branch, into="master")
       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: merged, err := git.is_merged(…)
daemon.afkd:6:9: error: git.is_merged returns 2 values, where one value is expected
  takes(git.is_merged(branch, into="master"))
        ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: merged, err := git.is_merged(…)
daemon.afkd:7:12: error: git.is_merged returns 2 values, where one value is expected
  $ echo #{git.is_merged("feat/ünï — 日本", into="master")}
           ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: merged, err := git.is_merged(…)
daemon.afkd:8:3: warning: the 2 values that git.is_merged returns are never used
  git.is_merged(branch, into="main")
  ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: use them: merged, err := git.is_merged(…), or drop them with _ = git.is_merged(…)
daemon.afkd:9:8: error: ?? cannot read the error git.is_merged returns
  y := git.is_merged(branch, into="master") ?? false
       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and check the error: merged, err := git.is_merged(…), then if err != nil { merged = false }
daemon.afkd:10:6: error: == nil cannot read the error git.is_merged returns
  if git.is_merged(branch, into="master") == nil { return false }
     ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure it and test the error, nil when the call worked: _, err := git.is_merged(…), then if err != nil { … }
daemon.afkd:12:12: error: cannot read .message of a git.Error?, which may be nil
  $ echo #{err.message}
           ^^^^^^^^^^^
  hint: check it first: if err != nil { … err.message … }
daemon.afkd:13:10: error: git.is_merged returns 2 values, where one value is expected
  return git.is_merged(branch, into="master")
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: destructure them first, one name per value: merged, err := git.is_merged(…)
"#,
    );
}

#[test]
fn git_is_merged_destructured_loads() {
    // Destructured, half-dropped with `_`, or dropped whole with `_ =`, both values are
    // taken, and the error is a `git.Error?` like any package's (§5.4).
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:git"

pushed :: proc(branch: string, e: git.Error?) -> bool {
  merged, err := git.is_merged("HEAD", into="origin/master")
  if err != nil { fail("cannot tell whether HEAD reached origin/master: #{err.message}") }
  if !merged { fail("the commit never reached origin/master - the push did not land") }
  answer, _ := git.is_merged(branch, into="feat/ünï — 日本 it's")
  _, broken := git.is_merged(branch, into="master")
  _ = git.is_merged(branch, into="main")
  m: bool = false
  m, _ = git.is_merged(branch, into="master")
  last: git.Error? = broken
  if last != nil { return false }
  if e != nil { fail(e.message) }
  return answer && m
}
"##,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn settings_files_read_env_without_an_import() {
    // `top.afkd` takes no imports, so its `env.get(…)` raises no missing-import error.
    let src = "endpoint \"orion:8788\"\npassword env.get(\"AFKD_PASSWORD\") ?? \"REPLACE_ME\"\n";
    let source = SourceFile::new("top.afkd", src);
    let parsed = parse_settings(source.text());
    let file = SettingsFile {
        file: None,
        source,
        body: parsed.body,
        diagnostics: parsed.diagnostics,
    };
    let env = env_of(&[("AFKD_PASSWORD", "s3cret — 日本")]);
    let found = check_top(&file, &env);
    assert!(found.is_empty(), "{found:?}");
    assert!(!found.iter().any(needs_std_import));
}

#[test]
fn a_missing_import_error_is_what_the_repo_gate_reads() {
    // Every diagnostic of the example without its imports is a missing import, an error
    // the repo gate's predicate picks out. That nothing else is reported is
    // `packages/the_example_without_its_imports_is_an_error_per_missing_import`.
    let dir = config_dir(&[("daemon.afkd", &without_imports())]);
    let program = load_dir(dir.path(), &[]);
    let env = env_of(&[]);
    let resolved = resolve(&program, &with_env(&[], &env));
    let found: Vec<_> = resolved.diagnostics.iter().map(|d| &d.diagnostic).collect();
    assert_eq!(found.len(), 3, "{found:?}");
    assert!(
        found
            .iter()
            .all(|d| d.severity == Severity::Error && needs_std_import(d)),
        "{found:?}"
    );
}

/// A nightly service that reads its notes with the old spelling `fs.read`, where one
/// value is expected, destructured and sent, through the namespace `ns` that `imports`
/// binds.
fn reads_notes(imports: &str, ns: &str) -> String {
    format!(
        r##"import "core"; import "core:daily"; import "vendor:claude"{imports}

builder :: agent(claude)

nightly :: service(daily) {{
  at [ "02:00" ]

  on_run(run: core.Run) {{
    notes := {ns}.read("#{{run.scratch_dir}}/メモ — notes ✓.md")
    text, err := {ns}.read("/srv/ノート/40 commit ✓.md")
    _ = builder <- {ns}.read("#{{run.scratch_dir}}/prompt.md")
    $ echo #{{notes}} #{{text}} #{{err == nil}}
  }}
}}
"##
    )
}

#[test]
fn fs_read_is_an_error_whose_hint_writes_fs_read_file() {
    // `fs.read` was renamed `fs.read_file`: each call is an error whose hint writes the new
    // name under the file's own binding, rather than a "has no member" did-you-mean, and the
    // program does not lower.
    let imported = config_dir(&[("daemon.afkd", &reads_notes("; import \"core:fs\"", "fs"))]);
    assert_typecheck(
        imported.path(),
        &[],
        &[],
        r##"daemon.afkd:9:14: error: fs.read is now fs.read_file
    notes := fs.read("#{run.scratch_dir}/メモ — notes ✓.md")
             ^^^^^^^
  hint: write fs.read_file
daemon.afkd:10:18: error: fs.read is now fs.read_file
    text, err := fs.read("/srv/ノート/40 commit ✓.md")
                 ^^^^^^^
  hint: write fs.read_file
daemon.afkd:11:20: error: fs.read is now fs.read_file
    _ = builder <- fs.read("#{run.scratch_dir}/prompt.md")
                   ^^^^^^^
  hint: write fs.read_file
"##,
    );
    let aliased = config_dir(&[(
        "daemon.afkd",
        &reads_notes("; import \"core:fs\" as std_fs", "std_fs"),
    )]);
    let rendered = typecheck(aliased.path(), &[], &[]);
    assert_eq!(
        rendered
            .matches(": error: fs.read is now fs.read_file\n")
            .count(),
        3,
        "{rendered}"
    );
    assert_eq!(
        rendered.matches("  hint: write std_fs.read_file\n").count(),
        3,
        "{rendered}"
    );
    assert!(!rendered.contains(": warning: "), "{rendered}");

    for dir in [&imported, &aliased] {
        let found = check_diagnostics(dir.path());
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(
            found.iter().all(
                |d| d.severity == Severity::Error && d.message == "fs.read is now fs.read_file"
            ),
            "{found:?}"
        );
        assert!(build_ir(dir.path(), &[], &[]).is_err());
    }

    // Read as a value, it is the same error, not "is a function" or "has no member".
    let read_as_value = config_dir(&[(
        "daemon.afkd",
        "import \"core:fs\"\n\ngo :: proc() {\n  reader := fs.read\n}\n",
    )]);
    assert_typecheck(
        read_as_value.path(),
        &[],
        &[],
        "daemon.afkd:4:13: error: fs.read is now fs.read_file
  reader := fs.read
            ^^^^^^^
  hint: write fs.read_file
",
    );
}
