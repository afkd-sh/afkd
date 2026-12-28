//! Std imports (reference §12.5, §12.6, §11, §14): the kinds and functions each package
//! provides as the IR lowers them, and the repo gate's missing-import predicate. Whether
//! a name reaches a std package (missing imports, clashes, `as`, unknown or retired
//! packages, names nothing reserves) is the conformance cases in
//! `tests/conformance/packages/`, and the std functions' signatures are those in
//! `tests/conformance/calls/`. Every load result is the full §16.2 text a user reads.

use std::fmt::Write as _;

use afkd_lang::ir::{Callee, Expr, Kind, SettingValue, StmtKind};
use afkd_lang::{
    imports_a_service_kind_from_core, needs_std_import, resolve, writes_core, Severity,
};

use crate::support::{
    assert_text, assert_typecheck, build_ir, config_dir, env_of, load_dir, typecheck, with_env,
    SettingsGet as _,
};

/// A daily service over `std:fs`, with `at [ "02:00" ]` and the blank line `afk fmt` puts before
/// the slot.
const EXAMPLE: &str = r##"import "afkd"
import "std:fs"
import "svc:daily"

nightly :: service(daily) {
  at [ "02:00" ]

  on_run proc(run: afkd.Run) {
    notes := ok(fs.read_file("#{run.scratch_dir}/notes.md")) ?? ""
    $ echo #{notes}
  }
}
"##;

/// [`EXAMPLE`] without its three import lines, and the blank line after them.
fn without_imports() -> String {
    EXAMPLE
        .lines()
        .skip(4)
        .fold(String::new(), |mut out, line| {
            let _ = writeln!(out, "{line}");
            out
        })
}

#[test]
fn the_example_checks_clean() {
    let dir = config_dir(&[("daemon.afk", EXAMPLE)]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = build_ir(dir.path(), &[], &[]).expect("the example lowers");
    assert_eq!(program.services[0].kind, Kind::Builtin("daily".into()));
}

#[test]
fn the_example_without_its_imports_does_not_lower() {
    // Its three missing imports fail the load. The errors are the case
    // `packages/the_example_without_its_imports_is_an_error_per_missing_import`.
    let dir = config_dir(&[("daemon.afk", &without_imports())]);
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 3, "{errors}");
}

#[test]
fn a_renamed_kind_lowers_as_its_own() {
    // A renamed `svc:webhook` names its kind by the `as` name, and the semantic kind
    // stays `webhook`. What the file reports is `packages/kinds_come_from_their_imports`.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"import "afkd"
import "svc:webhook" as hook

deploy :: service(hook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run proc(_run: afkd.Run, request: hook.Request) {
    $ echo #{request.path}
  }
}
"#,
    )]);
    let program = build_ir(dir.path(), &[], &[]).expect("a renamed kind lowers");
    assert_eq!(program.services[0].kind, Kind::Builtin("webhook".into()));
}

/// One service of each schedule kind, `service(<kind>)` written under the name each
/// import binds: `interval` as `every`, `monthly` as `mo`, the rest by their own.
const SCHEDULE_KINDS: &str = r#"import "afkd"
import "svc:daily"
import "svc:hourly"
import "svc:interval" as every
import "svc:manual"
import "svc:monthly" as mo

beat :: service(every) {
  every 30m

  on_run proc(_run: afkd.Run) {
    $ echo alive — 生存確認 ✓
  }
}

nightly :: service(daily) {
  at "02:00"

  on_run proc(_run: afkd.Run) {
    $ make nightly
  }
}

chime :: service(hourly) {
  at ":15"

  on_run proc(run: afkd.Run) {
    $ echo #{run.id}
  }
}

report :: service(mo) {
  day 28
  at  "09:00"

  on_run proc(_run: afkd.Run) {
    $ make report
  }
}

deploy :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ ./deploy.sh
  }
}
"#;

#[test]
fn each_schedule_kind_is_its_own_package() {
    // Each schedule kind comes from its own package, which binds its name as
    // `svc:fswatch` does: the kind is that name, or the import's `as` name. Beside a
    // renamed import the kind's own name is unknown, the case
    // `packages/a_schedule_kind_beside_its_renamed_import`.
    let dir = config_dir(&[("daemon.afk", SCHEDULE_KINDS)]);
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
    let dir = config_dir(&[("daemon.afk", src)]);
    typecheck(dir.path(), &[], &[])
}

#[test]
fn the_core_schedule_import_s_hint_checks_clean_written_over_it() {
    // `import "core:schedule"` is one error at the whole import, whose hint writes the
    // imports of the schedule kinds the file's services write bare, in place of it: written
    // over the import, the file checks clean. The error and its hints, with `as`, twice and
    // with no schedule kind, are `packages/the_core_schedule_import_*`.
    let src = r#"import "afkd"
import "core:schedule"

nightly :: service(daily) {
  at "02:00"

  on_run proc(run: afkd.Run) {
    $ echo 夜 — #{run.id}
  }
}

deploy :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ ./deploy.sh
  }
}
"#;
    let dir = config_dir(&[("daemon.afk", src)]);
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

/// One service of each of the seven kinds, each from its `svc` package: `interval` as
/// `every` and `webhook` as `hook`, whose slot takes a `hook.Request`.
const SERVICE_KINDS: &str = r#"import "afkd"
import "svc:daily"
import "svc:fswatch"
import "svc:hourly"
import "svc:interval" as every
import "svc:manual"
import "svc:monthly"
import "svc:webhook" as hook

beat :: service(every) {
  every 30m

  on_run proc(_run: afkd.Run) {
    $ echo alive — 生存確認 ✓
  }
}

nightly :: service(daily) {
  at "02:00"

  on_run proc(_run: afkd.Run) {
    $ make nightly
  }
}

chime :: service(hourly) {
  at ":15"

  on_run proc(run: afkd.Run) {
    $ echo 鐘 #{run.id}
  }
}

report :: service(monthly) {
  day 28
  at  "09:00"

  on_run proc(_run: afkd.Run) {
    $ make report
  }
}

deploy :: service(manual) {
  on_run proc(_run: afkd.Run) {
    $ ./deploy.sh
  }
}

rebuild :: service(fswatch) {
  paths [ "src/", "docs/日本語/" ]

  on_run proc(_run: afkd.Run, changes: list[str]) {
    $ make #{changes[0] ?? ""}
  }
}

doorbell :: service(hook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run proc(_run: afkd.Run, request: hook.Request) {
    $ echo #{request.method} #{request.headers["x-kanban-event"] ?? "—"}
  }
}
"#;

#[test]
fn the_svc_collection_gives_every_service_kind() {
    // Each of the seven compiled-in service kinds comes from its own package of the
    // `svc` collection, under its own name or an `as` name, and lowers as that kind.
    let dir = config_dir(&[("daemon.afk", SERVICE_KINDS)]);
    assert_typecheck(dir.path(), &[], &[], "");
    let program = build_ir(dir.path(), &[], &[]).expect("the service kinds lower");
    let kinds: Vec<&Kind> = program.services.iter().map(|s| &s.kind).collect();
    assert_eq!(
        kinds,
        ["interval", "daily", "hourly", "monthly", "manual", "fswatch", "webhook"]
            .map(|k| Kind::Builtin(k.into()))
            .iter()
            .collect::<Vec<_>>()
    );
}

/// A file whose std imports are `afkd` and `import`, and whose one service is of the
/// kind the file names `name`, compiled-in kind `kind`.
fn one_service(import: &str, kind: &str, name: &str) -> String {
    let settings = match kind {
        "interval" => "  every 30m\n\n",
        "daily" => "  at \"02:00\"\n\n",
        "hourly" => "  at \":15\"\n\n",
        "monthly" => "  day 28\n  at  \"09:00\"\n\n",
        "fswatch" => "  paths [ \"src/\" ]\n\n",
        "webhook" => "  secret \"0123456789abcdef0123456789abcdef\"\n\n",
        _ => "",
    };
    let params = match kind {
        "fswatch" => ", _changes: list[str]".to_owned(),
        "webhook" => format!(", _request: {name}.Request"),
        _ => String::new(),
    };
    format!(
        "import \"afkd\"\n{import}\n\njob :: service({name}) {{\n{settings}  on_run \
         proc(run: afkd.Run{params}) {{\n    $ echo 夜 — #{{run.id}}\n  }}\n}}\n"
    )
}

#[test]
fn a_core_kind_import_s_hint_checks_clean_written_over_it() {
    // `import "core:<kind>"` is one error at the whole import, the import still binding the
    // kind, and its hint is the `svc` import to write in its place, `as` and all:
    // written over the import, the file checks clean. Every kind's error is the case
    // `packages/a_service_kind_imported_from_core_is_one_error`.
    for (kind, alias) in [
        ("interval", Some("every")),
        ("daily", None),
        ("daily", Some("clock")),
        ("hourly", None),
        ("monthly", None),
        ("manual", None),
        ("fswatch", None),
        ("webhook", None),
        ("webhook", Some("hook")),
    ] {
        let as_alias = alias.map_or_default(|a| format!(" as {a}"));
        let name = alias.unwrap_or(kind);
        let src = one_service(&format!("import \"core:{kind}\"{as_alias}"), kind, name);
        let dir = config_dir(&[("daemon.afk", &src)]);
        let program = load_dir(dir.path(), &[]);
        let [moved] = program.diagnostics.as_slice() else {
            panic!("one diagnostic for core:{kind}: {:?}", program.diagnostics);
        };
        let moved = &moved.diagnostic;
        assert!(imports_a_service_kind_from_core(moved), "{moved:?}");
        assert_eq!(
            diagnostics_of(&src).matches(": error: ").count(),
            1,
            "core:{kind}{as_alias} is one error and nothing else:\n{}",
            diagnostics_of(&src)
        );
        let text = moved.labels[0]
            .message
            .strip_prefix("write ")
            .expect("a write hint");
        let fixed = format!(
            "{}{text}{}",
            &src[..moved.span.start],
            &src[moved.span.end..]
        );
        assert_eq!(
            fixed,
            one_service(&format!("import \"svc:{kind}\"{as_alias}"), kind, name)
        );
        assert_text(&diagnostics_of(&fixed), "");
    }
}

/// A file over the runtime's own package whose import line is `import`, which writes its
/// run's type `<ty>.Run` and calls `<call>.reload()`.
fn runtime_user(import: &str, ty: &str, call: &str) -> String {
    format!(
        "{import}\nimport \"svc:manual\"\n\nnightly :: service(manual) {{\n  on_run \
         proc(run: {ty}.Run) {{\n    match {call}.reload() {{\n      Ok() => {{ }}\n      \
         Err(err) => {{\n        $ echo \"再読込 #{{run.id}}: #{{err.message}}\"\n      }}\n    \
         }}\n  }}\n}}\n"
    )
}

#[test]
fn a_core_import_s_hints_check_clean_written_over_it() {
    // `import "core"` and `import "core:daemon"` are each one error at the whole import,
    // which binds `afkd` under the name its hint writes, so a `core.Run` reports its own
    // unknown type and nothing else is reported: every hint written over its span gives the
    // file that checks clean. The errors are the case
    // `packages/core_is_an_unknown_collection_whose_hint_writes_afkd`.
    for (import, alias, ty) in [
        ("core", None, "core"),
        ("core", Some("rt"), "rt"),
        ("core:daemon", None, "afkd"),
        ("core:daemon", Some("d"), "d"),
    ] {
        let as_alias = alias.map_or_default(|a| format!(" as {a}"));
        let name = alias.unwrap_or("afkd");
        let src = runtime_user(&format!("import \"{import}\"{as_alias}"), ty, name);
        let dir = config_dir(&[("daemon.afk", &src)]);
        let program = load_dir(dir.path(), &[]);
        let [moved] = program.diagnostics.as_slice() else {
            panic!(
                "one load error for {import}{as_alias}: {:?}",
                program.diagnostics
            );
        };
        let moved = &moved.diagnostic;
        assert!(writes_core(moved), "{moved:?}");
        let mut hints = vec![(
            moved.span.start..moved.span.end,
            moved.labels[0]
                .message
                .strip_prefix("write ")
                .expect("a write hint"),
        )];
        let report = diagnostics_of(&src);
        let renamed = report.contains("error: unknown type \"core.Run\"");
        assert_eq!(renamed, ty == "core", "{import}{as_alias}:\n{report}");
        assert_eq!(
            report.matches(": error: ").count(),
            1 + usize::from(renamed),
            "{import}{as_alias}:\n{report}"
        );
        if renamed {
            let at = src.find("core.Run").expect("the core.Run type");
            hints.push((at..at + "core.Run".len(), "afkd.Run"));
        }
        hints.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        let mut fixed = src.clone();
        for (range, text) in hints {
            fixed.replace_range(range, text);
        }
        let written = format!("import \"afkd\"{as_alias}");
        assert_eq!(fixed, runtime_user(&written, name, name));
        assert_text(&diagnostics_of(&fixed), "");
    }
}

#[test]
fn a_bare_hourly_service_does_not_lower() {
    // A schedule kind written with no import is one error, at its first use, and the
    // load fails on it alone. The error is the case
    // `packages/a_bare_hourly_service_is_an_error_naming_svc_hourly`.
    let dir = config_dir(&[(
        "daemon.afk",
        r#"import "afkd"

chime :: service(hourly) {
  at ":15"

  on_run proc(run: afkd.Run) {
    $ echo 鐘
  }
}

again :: service(hourly) {
  at ":45"

  on_run proc(run: afkd.Run) {
    $ echo 鐘
  }
}
"#,
    )]);
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 1, "{errors}");
}

/// A service that polls for a file in `std:time`'s rhythm, the file's std imports
/// `imports` and its wait written `wait(…)`.
fn poller(imports: &str, wait: &str) -> String {
    format!(
        r##"import "afkd"; import "svc:manual"{imports}

poll :: service(manual) {{
  on_run proc(run: afkd.Run) {{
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
fn time_sleep_is_std_time() {
    // `time.sleep` is `std:time`'s one function (§14.8), read off the name the file
    // binds. Without the import it is an error: `packages/time_not_imported`.
    let sleep = [(Some("time"), "sleep")];
    let imported = config_dir(&[("daemon.afk", &poller("; import \"std:time\"", "time.sleep"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_calls(imported.path()), sleep);

    let aliased = config_dir(&[(
        "daemon.afk",
        &poller("; import \"std:time\" as clock", "clock.sleep"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_calls(aliased.path()), sleep);
}

/// A service that reads the clock and the calendar with `std:time` beside procs that take
/// a time, a `time.Error?` and a `time.Weekday`, the file's std imports `imports` and the
/// package read off `ns`.
fn stopwatch(imports: &str, ns: &str) -> String {
    format!(
        r##"import "afkd"; import "std:bool"; import "std:duration"; import "std:int"; import "std:str"; import "svc:manual"{imports}

later :: proc(a: {ns}.Time, b: {ns}.Time) -> bool {{
  return a < b
}}

why :: proc(err: {ns}.Error?) -> str {{
  if err == nil {{ return "" }}
  return err.message
}}

weekend :: proc(day: {ns}.Weekday) -> bool {{
  return day == Sat || day == Sun
}}

stopwatch :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    start := {ns}.now()
    took := {ns}.since(start)
    unix := {ns}.to_unix(start)
    then := {ns}.from_unix(unix)
    day := {ns}.today()
    next := {ns}.add(day, 24h)
    weekday := {ns}.weekday(next)
    stamp := {ns}.format(then, "%y%m%d_%H%M — 日本 ✓")
    read := {ns}.parse(stamp, "%y%m%d_%H%M — 日本 ✓")
    match read {{
      Ok(t) => $ echo "開始 —#{{{ns}.to_str(start)}} ✓ #{{duration.to_str(took)}} #{{int.to_str(unix)}} #{{bool.to_str(later(start, t))}} #{{str.from_enum(weekday)}} #{{bool.to_str(weekday == {ns}.Weekday.Sat)}} #{{bool.to_str(weekend(weekday))}}"
      Err(err) => $ echo "#{{why(err)}}"
    }}
  }}
}}
"##
    )
}

#[test]
fn time_reads_are_std_time() {
    // `time`'s calls, `time.Time`, `time.Weekday` and `time.Error` are `std:time`'s (§14.8),
    // read off the name the file binds. Without the import they are an error:
    // `packages/time_now_without_its_import`.
    let reads = [
        (Some("time"), "now"),
        (Some("time"), "since"),
        (Some("time"), "to_unix"),
        (Some("time"), "from_unix"),
        (Some("time"), "today"),
        (Some("time"), "add"),
        (Some("time"), "weekday"),
        (Some("time"), "format"),
        (Some("time"), "parse"),
    ];
    let imported = config_dir(&[("daemon.afk", &stopwatch("; import \"std:time\"", "time"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &stopwatch("; import \"std:time\" as clock", "clock"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// The spec's std examples, §14.9's `int` and `float`, §14.2's `fs.write_file`, §14.8's
/// time-bounded loop and its dated stamp, §14.10's loop over an API answer, §14.11's asking
/// script, §14.12's script that checks for its program, §14.13's review that skips an
/// unchanged diff, §14.14's script that reads its commits, §14.15's script that totals its
/// runs' cost, §14.16's script that totals a price list, §14.5's script that commits and
/// pushes with no `$ git`, §14.17's script that reads and comments on an API, §14.18's script
/// that files a report under its directory, §14.19's script that tidies its branch list,
/// §14.20's script that names and samples a run at random, §14.22's script that lists its
/// bugs by age, §14.22's script that grows and joins lists and §14.23's script that checks
/// whether its calls failed, as check cases: each case's body after its two header lines.
const SPEC_EXAMPLES: [&str; 21] = [
    include_str!("conformance/calls/int_float_spec_example.afk"),
    include_str!("conformance/calls/bool_spec_example.afk"),
    include_str!("conformance/calls/json_spec_example.afk"),
    include_str!("conformance/calls/fs_write_file_spec_example.afk"),
    include_str!("conformance/calls/time_spec_example.afk"),
    include_str!("conformance/calls/time_calendar_spec_example.afk"),
    include_str!("conformance/calls/io_spec_example.afk"),
    include_str!("conformance/calls/io_print_spec_example.afk"),
    include_str!("conformance/calls/os_spec_example.afk"),
    include_str!("conformance/calls/sha256_spec_example.afk"),
    include_str!("conformance/calls/re_spec_example.afk"),
    include_str!("conformance/calls/math_spec_example.afk"),
    include_str!("conformance/calls/csv_spec_example.afk"),
    include_str!("conformance/calls/git_spec_example.afk"),
    include_str!("conformance/calls/http_spec_example.afk"),
    include_str!("conformance/calls/path_spec_example.afk"),
    include_str!("conformance/calls/str_spec_example.afk"),
    include_str!("conformance/calls/rnd_spec_example.afk"),
    include_str!("conformance/calls/list_procs_spec_example.afk"),
    include_str!("conformance/calls/list_spec_example.afk"),
    include_str!("conformance/calls/result_spec_example.afk"),
];

#[test]
fn the_spec_s_std_examples_are_conformance_cases() {
    let spec = include_str!("../../../docs/lang-design.md");
    for case in SPEC_EXAMPLES {
        let body: String = case.lines().skip(2).fold(String::new(), |mut out, line| {
            let _ = writeln!(out, "{line}");
            out
        });
        assert!(spec.contains(&format!("```\n{body}```\n")), "{body}");
    }
}

#[test]
fn fn_offers_compose_and_partial_alone() {
    // §14.21: `std:fn` holds `compose` and `partial`; `map`, `filter`, `any`, `all`, `find`
    // and `sort_by` are `std:list`'s (§14.24), and check clean there.
    for name in ["map", "filter", "any", "all", "find", "sort_by"] {
        let proc = if name == "sort_by" { "key" } else { "keep" };
        let procs = "keep :: proc(n: int) -> bool { n > 1 }\nkey :: proc(n: int) -> int { n }\n";
        let call = format!("go :: proc() {{\n  _ = NS.{name}([ 1, 2 ], {proc})\n}}\n");
        let through_fn = format!("import \"std:fn\"\n\n{procs}\n{}", call.replace("NS", "fn"));
        let dir = config_dir(&[("daemon.afk", &through_fn)]);
        let found = typecheck(dir.path(), &[], &[]);
        assert!(
            found.contains(&format!("error: std namespace fn has no member \"{name}\"")),
            "fn.{name}: {found}"
        );
        let through_list = format!(
            "import \"std:list\"\n\n{procs}\n{}",
            call.replace("NS", "list")
        );
        let dir = config_dir(&[("daemon.afk", &through_list)]);
        assert_typecheck(dir.path(), &[], &[], "");
    }
}

#[test]
fn the_spec_s_library_paragraph_names_every_std_package() {
    // §14 opens with one paragraph that names each package of `afkd` and `std` with its
    // import, so a package the collection gains reddens it until the paragraph names it.
    let spec = include_str!("../../../docs/lang-design.md");
    let paragraph = spec
        .split_once("## 14. Standard library\n\n")
        .and_then(|(_, rest)| rest.split("\n\n").next())
        .expect("lang-design.md has a §14");
    assert!(
        paragraph.starts_with("The prelude is unqualified"),
        "{paragraph}"
    );
    let missing: Vec<&str> = afkd_lang::collection::PACKAGES
        .iter()
        .filter(|package| package.kind.is_none())
        .filter(|package| {
            !paragraph.contains(&format!("`{}`", package.binds))
                || !paragraph.contains(&format!("`import \"{}\"`", package.path))
        })
        .map(|package| package.path)
        .collect();
    assert!(
        missing.is_empty(),
        "lang-design §14's opening paragraph does not name {missing:?}"
    );
}

/// A service that reads numbers out of text and writes one back with `std:int` and
/// `std:float`, the file's std imports `imports` and the packages read off `int` and `float`.
fn tally(imports: &str, int: &str, float: &str) -> String {
    format!(
        r##"import "afkd"; import "svc:manual"{imports}

tally :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    n := {int}.from_str(" 42\n")
    f := {float}.from_str("日本 — 0.5 ✓")
    t := {float}.to_str(float(ok(n) ?? 0))
    $ echo "#{{{int}.to_str(int(ok(f) ?? 0.0))}} #{{t}} #{{{int}.to_str(1)}}"
  }}
}}
"##
    )
}

/// The std calls the one service's `on_run` binds to locals or runs as statements, as the
/// IR lowers them.
fn std_lets(dir: &std::path::Path) -> Vec<(Option<&'static str>, &'static str)> {
    let program = build_ir(dir, &[], &[]).unwrap_or_else(|errors| panic!("lowers:\n{errors}"));
    let Some(SettingValue::Code(code)) = program.services[0].settings.get("on_run") else {
        panic!("on_run is a code slot");
    };
    code.body
        .stmts
        .iter()
        .filter_map(|stmt| match &stmt.kind {
            StmtKind::Let { value, .. } | StmtKind::Expr(value) => std_call(value),
            _ => None,
        })
        .collect()
}

/// The std function `expr` calls, as the IR lowers it: a `Std` callee, or `json.decode` and
/// `json.encode`, which lower to expressions of their own.
fn std_call(expr: &Expr) -> Option<(Option<&'static str>, &'static str)> {
    match expr {
        Expr::Call {
            callee: Callee::Std { ns, name },
            ..
        } => Some((*ns, *name)),
        Expr::JsonDecode { .. } => Some((Some("json"), "decode")),
        Expr::JsonEncode { .. } => Some((Some("json"), "encode")),
        _ => None,
    }
}

#[test]
fn int_and_float_are_std_int_and_std_float() {
    // `int.from_str`, `int.to_str` and `float`'s are `std:int`'s and `std:float`'s (§14.9),
    // read off the names the file binds, while a bare `int(x)` and `float(n)` stay the
    // prelude's. Without the imports they are an error, and a misspelt member another:
    // `packages/int_and_float_not_imported` and `packages/int_has_no_member`.
    let reads = [
        (Some("int"), "from_str"),
        (Some("float"), "from_str"),
        (Some("float"), "to_str"),
    ];
    let imported = config_dir(&[(
        "daemon.afk",
        &tally("; import \"std:float\"; import \"std:int\"", "int", "float"),
    )]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &tally(
            "; import \"std:float\" as real; import \"std:int\" as whole",
            "whole",
            "real",
        ),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

#[test]
fn bool_is_std_bool() {
    // `bool.from_str`, `bool.parse_str` and `bool.to_str` are `std:bool`'s (§14.9), read off
    // the name the file binds, while `bool` where a type is written stays the type. Without
    // the import they are an error: `packages/bool_not_imported`.
    let reads = [
        (Some("bool"), "from_str"),
        (Some("bool"), "parse_str"),
        (Some("bool"), "to_str"),
    ];
    let imported = config_dir(&[("daemon.afk", &flags("; import \"std:bool\"", "bool"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &flags("; import \"std:bool\" as flag", "flag"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

#[test]
fn duration_is_std_duration() {
    // `duration.to_str` is `std:duration`'s (§14.27), read off the name the file binds, while
    // `duration` where a type is written stays the type. Without the import it is an error:
    // `packages/duration_not_imported`.
    let reads = [(Some("duration"), "to_str")];
    let imported = config_dir(&[(
        "daemon.afk",
        &spans("; import \"std:duration\"", "duration"),
    )]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &spans("; import \"std:duration\" as span", "span"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that writes a duration as text with `std:duration`, the file's std imports
/// `imports` and the package read off `ns`; its `took` is typed `duration`, the type.
fn spans(imports: &str, ns: &str) -> String {
    format!(
        r##"import "afkd"; import "svc:manual"{imports}

spans :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    took: duration = 1h + 59m + 31s
    label := {ns}.to_str(took)
    $ echo "#{{label}} 日本 ✓"
  }}
}}
"##
    )
}

/// A service that reads its flags from text with `std:bool`, the file's std imports
/// `imports` and the package read off `ns`.
fn flags(imports: &str, ns: &str) -> String {
    format!(
        r##"import "afkd"; import "svc:manual"{imports}

flags :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    dry: result[bool, {ns}.Error] = {ns}.from_str(" false\n")
    loud: bool? = {ns}.parse_str("日本 — On ✓")
    t := {ns}.to_str(ok(dry) ?? false)
    $ echo "#{{{ns}.to_str(loud ?? false)}} #{{t}}"
  }}
}}
"##
    )
}

/// A service that reads a catalog's answer with `std:json` and writes it back, the file's std
/// imports `imports` and the package read off `ns`.
fn catalog(imports: &str, ns: &str) -> String {
    format!(
        r##"import "afkd"; import "svc:manual"{imports}

Row :: struct {{ id: str }}

Page :: struct {{ items: list[Row], total: int }}

catalog :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    ran := sh("printf '%s' '{{\"items\":[{{\"id\":\"6ac7…\"}}],\"total\":690}}'")
    page := ok(ran) ?? fail("no page")
    found := {ns}.decode[Page](page.stdout)
    text := {ns}.encode(ok(found) ?? Page{{ items: [ ], total: 0 }})
    $ echo "#{{text}} — 日本 ✓"
  }}
}}
"##
    )
}

#[test]
fn json_is_std_json() {
    // `json.decode` and `json.encode` are `std:json`'s (§14.10), read off the name the file
    // binds. Without the import they are an error, and a name `std:json` does not hold
    // another: `packages/json_not_imported` and `packages/json_has_no_member`.
    let calls = [
        (None, "sh"),
        (Some("json"), "decode"),
        (Some("json"), "encode"),
    ];
    let imported = config_dir(&[("daemon.afk", &catalog("; import \"std:json\"", "json"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), calls);

    let aliased = config_dir(&[(
        "daemon.afk",
        &catalog("; import \"std:json\" as api", "api"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), calls);
}

/// A service that asks for a line with `std:io` and answers it, the file's std imports
/// `imports` and the package read off `ns`.
fn asker(imports: &str, ns: &str) -> String {
    format!(
        r##"import "afkd"; import "svc:manual"{imports}

asker :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    name := {ns}.read_line("名前 — branch to review: ")
    rest := {ns}.read_line()
    {ns}.print("got: ")
    {ns}.println("#{{name ?? "日本 ✓"}} #{{rest ?? ""}}")
    {ns}.eprintln()
  }}
}}
"##
    )
}

#[test]
fn io_is_std_io() {
    // `io.read_line` and the prints are `std:io`'s (§14.11), read off the name the file
    // binds, the prompt and `println`'s text optional. Without the import it is an error,
    // and so is a bare `read_line` or `println`: `packages/io_not_imported`.
    let reads = [
        (Some("io"), "read_line"),
        (Some("io"), "read_line"),
        (Some("io"), "print"),
        (Some("io"), "println"),
        (Some("io"), "eprintln"),
    ];
    let imported = config_dir(&[("daemon.afk", &asker("; import \"std:io\"", "io"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[("daemon.afk", &asker("; import \"std:io\" as term", "term"))]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that checks the host with `std:os` before it deploys, the file's std imports
/// `imports` and the package read off `ns`.
fn deployer(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "svc:manual"{imports}

deployer :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    platform :={ns}.platform()
    host := {ns}.hostname()
    rsync := {ns}.which("rsync")
    if rsync == nil {{ fail("rsync is missing on #{{host}} — 日本 ✓") }}
    $ #{{rsync}} -a ./site/ deploy@#{{host}}:/srv/#{{platform}}/
  }}
}}
"#
    )
}

#[test]
fn os_is_std_os() {
    // `os.platform`, `os.hostname` and `os.which` are `std:os`'s (§14.12), read off the
    // name the file binds. Without the import it is an error, and so is a bare `hostname`
    // or `which`: `packages/os_not_imported`.
    let reads = [
        (Some("os"), "platform"),
        (Some("os"), "hostname"),
        (Some("os"), "which"),
    ];
    let imported = config_dir(&[("daemon.afk", &deployer("; import \"std:os\"", "os"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &deployer("; import \"std:os\" as machine", "machine"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that fingerprints a diff and an archive with `std:str` and `std:fs`, the file's
/// std imports `imports` and the packages read off `text_ns` and `fs_ns`.
fn fingerprinter(imports: &str, text_ns: &str, fs_ns: &str) -> String {
    format!(
        r#"import "afkd"; import "svc:manual"{imports}

fingerprint :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    ran := $ git diff origin/master
    diff := ok(ran) ?? fail("git diff failed")
    key := {text_ns}.sha256(diff.stdout)
    archive := {fs_ns}.sha256("dist/site — 日本.tar")
    match archive {{
      Ok(digest) => $ echo #{{key}} #{{digest}}
      Err(err) => fail("cannot hash #{{err.path}}: #{{err.message}}")
    }}
  }}
}}
"#
    )
}

#[test]
fn sha256_is_str_and_fs() {
    // `str.sha256` is `std:str`'s and `fs.sha256` is `std:fs`'s (§14.13), each read off the
    // name the file binds. Without the import it is an error, and so is a bare `sha256`:
    // `packages/sha256_not_imported`.
    let reads = [(Some("str"), "sha256"), (Some("fs"), "sha256")];
    let imported = config_dir(&[(
        "daemon.afk",
        &fingerprinter("; import \"std:fs\"; import \"std:str\"", "str", "fs"),
    )]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &fingerprinter(
            "; import \"std:fs\" as files; import \"std:str\" as text",
            "text",
            "files",
        ),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that reads its commit subjects with `std:re`, the file's std imports `imports`
/// and the package read off `ns`.
fn subjects(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "std:bool"; import "std:int"; import "svc:manual"{imports}

subjects :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    ran := $ git log --format=%s
    log := ok(ran) ?? fail("git log failed")
    breaking := {ns}.match(log.stdout, pattern="(?m)^\\w+!:")
    ids := {ns}.find_all(log.stdout, pattern="(?i)proj-(\\d+)")
    tidy := {ns}.replace(log.stdout, pattern="(?m)^(\\w+)\\(([^)]*)\\):", replacement="[$2] $1:")
    $ echo #{{bool.to_str(ok(breaking) ?? false)}} #{{int.to_str(len(ok(ids) ?? [ ]))}} #{{ok(tidy) ?? ""}} — 日本 ✓
  }}
}}
"#
    )
}

#[test]
fn re_is_std_re() {
    // `re.match`, `re.find_all` and `re.replace` are `std:re`'s (§14.14), read off the name
    // the file binds. Without the import it is an error, and so is a bare `find_all`:
    // `packages/re_not_imported`.
    let reads = [
        (Some("re"), "match"),
        (Some("re"), "find_all"),
        (Some("re"), "replace"),
    ];
    let imported = config_dir(&[("daemon.afk", &subjects("; import \"std:re\"", "re"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &subjects("; import \"std:re\" as regex", "regex"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that totals and rounds its runs' cost with `std:math`, the file's std imports
/// `imports` and the package read off `ns`.
fn ledger(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "std:float"; import "std:int"; import "svc:manual"{imports}

ledger :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    oere :=[ 1250, 87, 3, 4999 ]
    costs := [ 0.42, 1.5, 0.08 ]
    total := {ns}.sum(oere)
    kronor := {ns}.round(float(total) / 100.0, places=2)
    down := {ns}.floor(kronor)
    up := {ns}.ceil(kronor)
    drift := {ns}.abs(-3)
    grows := {ns}.pow(1.05, 10.0)
    low := {ns}.min(costs)
    high := {ns}.max(oere)
    $ echo #{{float.to_str(kronor)}} #{{float.to_str(down)}} #{{float.to_str(up)}} #{{int.to_str(drift)}} #{{float.to_str(grows)}} #{{float.to_str(low)}} #{{int.to_str(high)}} — 日本 ✓
  }}
}}
"#
    )
}

#[test]
fn math_is_std_math() {
    // The eight math functions are `std:math`'s (§14.15), read off the name the file binds.
    // Without the import it is an error, and so is a bare `round` or `sum`:
    // `packages/math_not_imported`.
    let reads = ["sum", "round", "floor", "ceil", "abs", "pow", "min", "max"]
        .map(|name| (Some("math"), name));
    let imported = config_dir(&[("daemon.afk", &ledger("; import \"std:math\"", "math"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &ledger("; import \"std:math\" as numbers", "numbers"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

#[test]
fn csv_is_std_csv() {
    // The three csv functions are `std:csv`'s (§14.16), read off the name the file binds.
    // Without the import it is an error, and so is a bare `decode` or `encode`:
    // `packages/csv_not_imported`.
    let reads = [
        (Some("csv"), "decode"),
        (Some("csv"), "decode_rows"),
        (Some("csv"), "encode"),
    ];
    let imported = config_dir(&[("daemon.afk", &price_list("; import \"std:csv\"", "csv"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &price_list("; import \"std:csv\" as table", "table"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that reads a price list and writes a report with `std:csv`, the file's std
/// imports `imports` and the package read off `ns`.
fn price_list(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "std:int"; import "svc:manual"{imports}

prices :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    maps :={ns}.decode("vara;öre\nkaffe — 日本;1250\n", sep=";")
    rows := {ns}.decode_rows("\"a, b\",✓\n")
    report := {ns}.encode(ok(rows) ?? [ ], sep="\t")
    $ echo #{{int.to_str(len(ok(maps) ?? [ ]))}} #{{report}}
  }}
}}
"#
    )
}

#[test]
fn net_is_std_net() {
    // The three http functions are `std:net`'s (§14.17), read off the name the file binds.
    // Without the import it is an error, and so is a bare `http_get`, `http_post` or
    // `http_request`: `packages/net_not_imported`.
    let reads = [
        (Some("net"), "http_get"),
        (Some("net"), "http_post"),
        (Some("net"), "http_request"),
    ];
    let imported = config_dir(&[("daemon.afk", &api_caller("; import \"std:net\"", "net"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &api_caller("; import \"std:net\" as web", "web"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that reads an API and writes back to it with `std:net`, the file's std imports
/// `imports` and the package read off `ns`.
fn api_caller(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "std:int"; import "svc:manual"{imports}

pinger :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    resp :={ns}.http_get("https://api.example.com/v1/日本", headers={{ accept: "✓" }})
    sent := {ns}.http_post("https://api.example.com/v1", "{{\"a\": 1}}", timeout=5s)
    gone := {ns}.http_request("delete", "https://api.example.com/v1/1", body="")
    match resp {{
      Ok(got) => {{
        t: {ns}.Http_Response = got
        $ echo #{{int.to_str(t.status)}}
      }}
      Err(err) => {{
        e: {ns}.Http_Error = err
        $ echo #{{e.message}}
      }}
    }}
    $ echo #{{(ok(sent) ?? fail()).body}} #{{(ok(gone) ?? fail()).headers["etag"] ?? ""}}
  }}
}}
"#
    )
}

#[test]
fn path_is_std_path() {
    // The six path functions are `std:path`'s (§14.18), read off the name the file binds.
    // Without the import it is an error, and so is a bare `join` or `home`:
    // `packages/path_not_imported`.
    let reads = [
        (Some("path"), "join"),
        (Some("path"), "base"),
        (Some("path"), "dir"),
        (Some("path"), "ext"),
        (Some("path"), "abs"),
        (Some("path"), "home"),
    ];
    let imported = config_dir(&[("daemon.afk", &archiver("; import \"std:path\"", "path"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &archiver("; import \"std:path\" as paths", "paths"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that files a report under its directory with `std:path`, the file's std
/// imports `imports` and the package read off `ns`.
fn archiver(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "svc:manual"{imports}

archive :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    report := {ns}.join([ "reports", "日本", "rapport — ü.md" ])
    name := {ns}.base(report)
    parent := {ns}.dir(report)
    kind := {ns}.ext(name)
    full := {ns}.abs(parent)
    home := {ns}.home()
    $ echo #{{name}} #{{kind}} #{{full}} #{{home ?? "/tmp"}}
  }}
}}
"#
    )
}

#[test]
fn str_is_std_str() {
    // The ten str functions are `std:str`'s (§14.19), read off the name the file binds.
    // Without the import it is an error, and so is a bare `split` or `trim`:
    // `packages/str_not_imported`.
    let reads = [
        (Some("str"), "lines"),
        (Some("str"), "trim"),
        (Some("str"), "split"),
        (Some("str"), "join"),
        (Some("str"), "replace"),
        (Some("str"), "contains"),
        (Some("str"), "starts_with"),
        (Some("str"), "ends_with"),
        (Some("str"), "lower"),
        (Some("str"), "upper"),
    ];
    let imported = config_dir(&[("daemon.afk", &tidier("; import \"std:str\"", "str"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &tidier("; import \"std:str\" as text", "text"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that tidies a command's output with `std:str`, the file's std imports
/// `imports` and the package read off `ns`.
fn tidier(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "std:bool"; import "svc:manual"{imports}

tidy :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    rows := {ns}.lines((ok(sh("git branch --list")) ?? fail("no branches")).stdout)
    first := {ns}.trim(rows[0] ?? "")
    words := {ns}.split(first, "-")
    title := {ns}.join(words, " ")
    plain := {ns}.replace(title, "*", "")
    wip := {ns}.contains(plain, "wip")
    ours := {ns}.starts_with(plain, "afk")
    old := {ns}.ends_with(plain, "old — 日本")
    quiet := {ns}.lower(plain)
    loud := {ns}.upper(plain)
    $ echo #{{bool.to_str(wip)}} #{{bool.to_str(ours)}} #{{bool.to_str(old)}} #{{quiet}} #{{loud}}
  }}
}}
"#
    )
}

#[test]
fn rnd_is_std_rnd() {
    // The three rnd functions are `std:rnd`'s (§14.20), read off the name the file binds.
    // Without the import it is an error, and so is a bare `uuid_v4`:
    // `packages/rnd_not_imported`.
    let reads = [
        (Some("rnd"), "uuid_v4"),
        (Some("rnd"), "int"),
        (Some("rnd"), "float"),
    ];
    let imported = config_dir(&[("daemon.afk", &sampler("; import \"std:rnd\"", "rnd"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afk",
        &sampler("; import \"std:rnd\" as chance", "chance"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that names a run and samples a tenth of them with `std:rnd`, the file's std
/// imports `imports` and the package read off `ns`.
fn sampler(imports: &str, ns: &str) -> String {
    format!(
        r#"import "afkd"; import "std:bool"; import "std:int"; import "svc:manual"{imports}

sample :: service(manual) {{
  on_run proc(_run: afkd.Run) {{
    id :={ns}.uuid_v4()
    wait := {ns}.int(5, 30)
    roll := {ns}.float()
    $ echo #{{id}} #{{int.to_str(wait)}} #{{bool.to_str(roll < 0.1)}} — 日本 ✓
  }}
}}
"#
    )
}

#[test]
fn a_list_function_given_no_string_takes_no_str_hint() {
    // `list.contains` given a str hints `str.contains()`, the case
    // `calls/a_list_contains_on_a_string_hints_str_contains`. A list of the wrong item type,
    // and `list.reverse`, which `str` has no twin of, keep their errors without it.
    let src = r#"import "std:bool"; import "std:int"; import "std:str"
import "std:list"

go :: proc(xs: list[str]) {
  a := list.contains([ 1, 2 ], "日本")
  b := list.contains(xs, "✓")
  c := list.reverse("rapport — 日本")
  $ echo #{bool.to_str(a)} #{bool.to_str(b)} #{int.to_str(len(c))}
}
"#;
    assert_text(
        &diagnostics_of(src),
        r#"daemon.afk:5:8: error: cannot compare str with int
  a := list.contains([ 1, 2 ], "日本")
       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: the second argument of list.contains is one item of the list
daemon.afk:7:21: error: expected a list, found str
  c := list.reverse("rapport — 日本")
                    ^^^^^^^^^^^^^^^^
"#,
    );
}

#[test]
fn a_missing_import_error_is_what_the_repo_gate_reads() {
    // Every diagnostic of the example without its imports is a missing import, an error
    // the repo gate's predicate picks out. That nothing else is reported is
    // `packages/the_example_without_its_imports_is_an_error_per_missing_import`.
    let dir = config_dir(&[("daemon.afk", &without_imports())]);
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
