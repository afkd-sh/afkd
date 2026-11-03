//! Std imports (lang-v2 §3.4, §3.5, §13, §14): the kinds and functions each package
//! provides as the IR lowers them, and the repo gate's missing-import predicate. Whether
//! a name reaches a std package (missing imports, clashes, `as`, unknown or retired
//! packages, names nothing reserves) is the conformance cases in
//! `tests/conformance/packages/`, and the std functions' signatures are those in
//! `tests/conformance/calls/`. Every load result is the full §18.1 text a user reads.

use std::fmt::Write as _;

use afkd_lang::ir::{Callee, Expr, Kind, SettingValue, StmtKind};
use afkd_lang::{
    check_top, imports_a_service_kind_from_core, needs_std_import, parse_settings, resolve,
    SettingsFile, Severity, SourceFile,
};
use support::{
    assert_text, assert_typecheck, build_ir, config_dir, env_of, load_dir, typecheck, with_env,
};

mod support;

/// A daily service over `core:fs`, with `at [ "02:00" ]` and the blank line `afkd fmt` puts before
/// the slot.
const EXAMPLE: &str = r##"import "core"
import "core:fs"
import "service:daily"

nightly :: service(daily) {
  at [ "02:00" ]

  on_run proc(run: core.Run) {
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
        .fold(String::new(), |mut out, line| {
            let _ = writeln!(out, "{line}");
            out
        })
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
    // A renamed `service:webhook` names its kind by the `as` name, and the semantic kind
    // stays `webhook`. What the file reports is `packages/kinds_come_from_their_imports`.
    let dir = config_dir(&[(
        "daemon.afkd",
        r#"import "core"
import "service:webhook" as hook

deploy :: service(hook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run proc(run: core.Run, request: hook.Request) {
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
const SCHEDULE_KINDS: &str = r#"import "core"
import "service:daily"
import "service:hourly"
import "service:interval" as every
import "service:manual"
import "service:monthly" as mo

beat :: service(every) {
  every 30m

  on_run proc(run: core.Run) {
    $ echo alive — 生存確認 ✓
  }
}

nightly :: service(daily) {
  at "02:00"

  on_run proc(run: core.Run) {
    $ make nightly
  }
}

chime :: service(hourly) {
  at ":15"

  on_run proc(run: core.Run) {
    $ echo #{run.id}
  }
}

report :: service(mo) {
  day 28
  at  "09:00"

  on_run proc(run: core.Run) {
    $ make report
  }
}

deploy :: service(manual) {
  on_run proc(run: core.Run) {
    $ ./deploy.sh
  }
}
"#;

#[test]
fn each_schedule_kind_is_its_own_package() {
    // Each schedule kind comes from its own package, which binds its name as
    // `service:fswatch` does: the kind is that name, or the import's `as` name. Beside a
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
    let src = r#"import "core"
import "core:schedule"

nightly :: service(daily) {
  at "02:00"

  on_run proc(run: core.Run) {
    $ echo 夜 — #{run.id}
  }
}

deploy :: service(manual) {
  on_run proc(run: core.Run) {
    $ ./deploy.sh
  }
}
"#;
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

/// One service of each of the seven kinds, each from its `service` package: `interval` as
/// `every` and `webhook` as `hook`, whose slot takes a `hook.Request`.
const SERVICE_KINDS: &str = r#"import "core"
import "service:daily"
import "service:fswatch"
import "service:hourly"
import "service:interval" as every
import "service:manual"
import "service:monthly"
import "service:webhook" as hook

beat :: service(every) {
  every 30m

  on_run proc(run: core.Run) {
    $ echo alive — 生存確認 ✓
  }
}

nightly :: service(daily) {
  at "02:00"

  on_run proc(run: core.Run) {
    $ make nightly
  }
}

chime :: service(hourly) {
  at ":15"

  on_run proc(run: core.Run) {
    $ echo 鐘 #{run.id}
  }
}

report :: service(monthly) {
  day 28
  at  "09:00"

  on_run proc(run: core.Run) {
    $ make report
  }
}

deploy :: service(manual) {
  on_run proc(run: core.Run) {
    $ ./deploy.sh
  }
}

rebuild :: service(fswatch) {
  paths [ "src/", "docs/日本語/" ]

  on_run proc(run: core.Run, changes: list[string]) {
    $ make #{changes[0]}
  }
}

doorbell :: service(hook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run proc(run: core.Run, request: hook.Request) {
    $ echo #{request.method} #{request.headers["x-kanban-event"] ?? "—"}
  }
}
"#;

#[test]
fn the_service_collection_gives_every_service_kind() {
    // Each of the seven compiled-in service kinds comes from its own package of the
    // `service` collection, under its own name or an `as` name, and lowers as that kind.
    let dir = config_dir(&[("daemon.afkd", SERVICE_KINDS)]);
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

/// A file whose std imports are `core` and `import`, and whose one service is of the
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
        "fswatch" => ", changes: list[string]".to_owned(),
        "webhook" => format!(", request: {name}.Request"),
        _ => String::new(),
    };
    format!(
        "import \"core\"\n{import}\n\njob :: service({name}) {{\n{settings}  on_run \
         proc(run: core.Run{params}) {{\n    $ echo 夜 — #{{run.id}}\n  }}\n}}\n"
    )
}

#[test]
fn a_core_kind_import_s_hint_checks_clean_written_over_it() {
    // `import "core:<kind>"` is one error at the whole import, the import still binding the
    // kind, and its hint is the `service` import to write in its place, `as` and all:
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
        let as_alias = alias.map(|a| format!(" as {a}")).unwrap_or_default();
        let name = alias.unwrap_or(kind);
        let src = one_service(&format!("import \"core:{kind}\"{as_alias}"), kind, name);
        let dir = config_dir(&[("daemon.afkd", &src)]);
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
            one_service(&format!("import \"service:{kind}\"{as_alias}"), kind, name)
        );
        assert_text(&diagnostics_of(&fixed), "");
    }
}

#[test]
fn a_bare_hourly_service_does_not_lower() {
    // A schedule kind written with no import is one error, at its first use, and the
    // load fails on it alone. The error is the case
    // `packages/a_bare_hourly_service_is_an_error_naming_service_hourly`.
    let dir = config_dir(&[(
        "daemon.afkd",
        r#"import "core"

chime :: service(hourly) {
  at ":15"

  on_run proc(run: core.Run) {
    $ echo 鐘
  }
}

again :: service(hourly) {
  at ":45"

  on_run proc(run: core.Run) {
    $ echo 鐘
  }
}
"#,
    )]);
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 1, "{errors}");
}

/// A service that polls for a file in `core:time`'s rhythm, the file's std imports
/// `imports` and its wait written `wait(…)`.
fn poller(imports: &str, wait: &str) -> String {
    format!(
        r##"import "core"; import "service:manual"{imports}

poll :: service(manual) {{
  on_run proc(run: core.Run) {{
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

/// A service that reads the clock and the calendar with `core:time` beside procs that take
/// a time and a `time.Error?`, the file's std imports `imports` and the package read off
/// `ns`.
fn stopwatch(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

later :: proc(a: {ns}.Time, b: {ns}.Time) -> bool {{
  return a < b
}}

why :: proc(err: {ns}.Error?) -> string {{
  if err == nil {{ return "" }}
  return err.message
}}

stopwatch :: service(manual) {{
  on_run proc(run: core.Run) {{
    start := {ns}.now()
    took := {ns}.since(start)
    unix := {ns}.to_unix(start)
    then := {ns}.from_unix(unix)
    day := {ns}.today()
    next := {ns}.add(day, 24h)
    weekday := {ns}.weekday(next)
    stamp := {ns}.format(then, "%y%m%d_%H%M — 日本 ✓")
    read, err := {ns}.parse(stamp, "%y%m%d_%H%M — 日本 ✓")
    $ echo "開始 — #{{start}} ✓ #{{took}} #{{unix}} #{{later(start, read)}} #{{weekday}} #{{why(err)}}"
  }}
}}
"#
    )
}

#[test]
fn time_reads_are_core_time() {
    // `time`'s calls, `time.Time` and `time.Error` are `core:time`'s (§14.8), read off the
    // name the file binds. Without the import they are an error:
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
    let imported = config_dir(&[("daemon.afkd", &stopwatch("; import \"core:time\"", "time"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &stopwatch("; import \"core:time\" as clock", "clock"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// The spec's std examples, §14.9's `strconv`, §14.2's `fs.write_file`, §14.8's
/// time-bounded loop and its dated stamp, §14.10's loop over an API answer, §14.11's asking
/// script, §14.12's script that checks for its program, §14.13's review that skips an
/// unchanged diff, §14.14's script that reads its commits, §14.15's script that totals its
/// runs' cost, §14.16's script that totals a price list, §14.5's script that commits and
/// pushes with no `$ git`, §14.17's script that reads and comments on an API, §14.18's script
/// that files a report under its directory and §14.19's script that tidies its branch list, as
/// check cases: each case's body after its two header lines.
const SPEC_EXAMPLES: [&str; 16] = [
    include_str!("conformance/calls/strconv_spec_example.afkd"),
    include_str!("conformance/calls/json_spec_example.afkd"),
    include_str!("conformance/calls/fs_write_file_spec_example.afkd"),
    include_str!("conformance/calls/time_spec_example.afkd"),
    include_str!("conformance/calls/time_calendar_spec_example.afkd"),
    include_str!("conformance/calls/io_spec_example.afkd"),
    include_str!("conformance/calls/io_print_spec_example.afkd"),
    include_str!("conformance/calls/os_spec_example.afkd"),
    include_str!("conformance/calls/hash_spec_example.afkd"),
    include_str!("conformance/calls/re_spec_example.afkd"),
    include_str!("conformance/calls/math_spec_example.afkd"),
    include_str!("conformance/calls/csv_spec_example.afkd"),
    include_str!("conformance/calls/git_spec_example.afkd"),
    include_str!("conformance/calls/http_spec_example.afkd"),
    include_str!("conformance/calls/path_spec_example.afkd"),
    include_str!("conformance/calls/str_spec_example.afkd"),
];

#[test]
fn the_spec_s_std_examples_are_conformance_cases() {
    let spec = include_str!("../../../docs/lang-v2.md");
    for case in SPEC_EXAMPLES {
        let body: String = case.lines().skip(2).fold(String::new(), |mut out, line| {
            let _ = writeln!(out, "{line}");
            out
        });
        assert!(spec.contains(&format!("```\n{body}```\n")), "{body}");
    }
}

/// A service that reads numbers out of text with `core:strconv`, the file's std imports
/// `imports` and the package read off `ns`.
fn tally(imports: &str, ns: &str) -> String {
    format!(
        r##"import "core"; import "service:manual"{imports}

tally :: service(manual) {{
  on_run proc(run: core.Run) {{
    n, _ := {ns}.parse_int(" 42\n")
    f, _ := {ns}.parse_float("日本 — 0.5 ✓")
    $ echo "#{{n}} #{{f}}"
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
            }
            | StmtKind::Expr(Expr::Call {
                callee: Callee::Std { ns, name },
                ..
            }) => Some((*ns, *name)),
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

/// A service that reads a catalog's answer with `core:json`, the file's std imports
/// `imports` and the package read off `ns`.
fn catalog(imports: &str, ns: &str) -> String {
    format!(
        r##"import "core"; import "service:manual"{imports}

catalog :: service(manual) {{
  on_run proc(run: core.Run) {{
    page := sh("printf '%s' '{{\"items\":[{{\"id\":\"6ac7…\"}}],\"total\":690}}'")
    ids, _ := {ns}.strings(page.stdout, "items[].id")
    total, _ := {ns}.int(page.stdout, "total")
    key, _ := {ns}.string(page.stdout, "items[0].key")
    $ echo "#{{len(ids)}} #{{total ?? 0}} #{{key ?? "日本 — ✓"}}"
  }}
}}
"##
    )
}

#[test]
fn json_is_core_json() {
    // `json.strings`, `json.int` and the other getters are `core:json`'s (§14.10), read
    // off the name the file binds. Without the import they are an error, and a misspelt
    // member another: `packages/json_not_imported` and `packages/json_has_no_member`.
    let getters = [
        (None, "sh"),
        (Some("json"), "strings"),
        (Some("json"), "int"),
        (Some("json"), "string"),
    ];
    let imported = config_dir(&[("daemon.afkd", &catalog("; import \"core:json\"", "json"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), getters);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &catalog("; import \"core:json\" as api", "api"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), getters);
}

/// A service that asks for a line with `core:io` and answers it, the file's std imports
/// `imports` and the package read off `ns`.
fn asker(imports: &str, ns: &str) -> String {
    format!(
        r##"import "core"; import "service:manual"{imports}

asker :: service(manual) {{
  on_run proc(run: core.Run) {{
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
fn io_is_core_io() {
    // `io.read_line` and the prints are `core:io`'s (§14.11), read off the name the file
    // binds, the prompt and `println`'s text optional. Without the import it is an error,
    // and so is a bare `read_line` or `println`: `packages/io_not_imported`.
    let reads = [
        (Some("io"), "read_line"),
        (Some("io"), "read_line"),
        (Some("io"), "print"),
        (Some("io"), "println"),
        (Some("io"), "eprintln"),
    ];
    let imported = config_dir(&[("daemon.afkd", &asker("; import \"core:io\"", "io"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &asker("; import \"core:io\" as term", "term"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that checks the host with `core:os` before it deploys, the file's std imports
/// `imports` and the package read off `ns`.
fn deployer(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

deployer :: service(manual) {{
  on_run proc(run: core.Run) {{
    platform := {ns}.platform()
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
fn os_is_core_os() {
    // `os.platform`, `os.hostname` and `os.which` are `core:os`'s (§14.12), read off the
    // name the file binds. Without the import it is an error, and so is a bare `hostname`
    // or `which`: `packages/os_not_imported`.
    let reads = [
        (Some("os"), "platform"),
        (Some("os"), "hostname"),
        (Some("os"), "which"),
    ];
    let imported = config_dir(&[("daemon.afkd", &deployer("; import \"core:os\"", "os"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &deployer("; import \"core:os\" as machine", "machine"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that fingerprints a diff and an archive with `core:hash`, the file's std imports
/// `imports` and the package read off `ns`.
fn fingerprinter(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

fingerprint :: service(manual) {{
  on_run proc(run: core.Run) {{
    diff := $ git diff origin/master
    key := {ns}.sha256(diff.stdout)
    archive, err := {ns}.sha256_file("dist/site — 日本.tar")
    if err != nil {{ fail("cannot hash #{{err.path}}: #{{err.message}}") }}
    $ echo #{{key}} #{{archive}}
  }}
}}
"#
    )
}

#[test]
fn hash_is_core_hash() {
    // `hash.sha256` and `hash.sha256_file` are `core:hash`'s (§14.13), read off the name the
    // file binds. Without the import it is an error, and so is a bare `sha256` or
    // `sha256_file`: `packages/hash_not_imported`.
    let reads = [(Some("hash"), "sha256"), (Some("hash"), "sha256_file")];
    let imported = config_dir(&[(
        "daemon.afkd",
        &fingerprinter("; import \"core:hash\"", "hash"),
    )]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &fingerprinter("; import \"core:hash\" as digests", "digests"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that reads its commit subjects with `core:re`, the file's std imports `imports`
/// and the package read off `ns`.
fn subjects(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

subjects :: service(manual) {{
  on_run proc(run: core.Run) {{
    log := $ git log --format=%s
    breaking, err := {ns}.match("(?m)^\\w+!:", log.stdout)
    if err != nil {{ fail(err.message) }}
    ids, _ := {ns}.find_all("(?i)proj-(\\d+)", log.stdout)
    tidy, _ := {ns}.replace("(?m)^(\\w+)\\(([^)]*)\\):", log.stdout, "[$2] $1:")
    $ echo #{{breaking}} #{{len(ids)}} #{{tidy}} — 日本 ✓
  }}
}}
"#
    )
}

#[test]
fn re_is_core_re() {
    // `re.match`, `re.find_all` and `re.replace` are `core:re`'s (§14.14), read off the name
    // the file binds. Without the import it is an error, and so is a bare `find_all`:
    // `packages/re_not_imported`.
    let reads = [
        (Some("re"), "match"),
        (Some("re"), "find_all"),
        (Some("re"), "replace"),
    ];
    let imported = config_dir(&[("daemon.afkd", &subjects("; import \"core:re\"", "re"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &subjects("; import \"core:re\" as regex", "regex"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that totals and rounds its runs' cost with `core:math`, the file's std imports
/// `imports` and the package read off `ns`.
fn ledger(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

ledger :: service(manual) {{
  on_run proc(run: core.Run) {{
    oere := [ 1250, 87, 3, 4999 ]
    costs := [ 0.42, 1.5, 0.08 ]
    total := {ns}.sum(oere)
    kronor := {ns}.round(float(total) / 100.0, places=2)
    down := {ns}.floor(kronor)
    up := {ns}.ceil(kronor)
    drift := {ns}.abs(-3)
    grows := {ns}.pow(1.05, 10.0)
    low := {ns}.min(costs)
    high := {ns}.max(oere)
    $ echo #{{kronor}} #{{down}} #{{up}} #{{drift}} #{{grows}} #{{low}} #{{high}} — 日本 ✓
  }}
}}
"#
    )
}

#[test]
fn math_is_core_math() {
    // The eight math functions are `core:math`'s (§14.15), read off the name the file binds.
    // Without the import it is an error, and so is a bare `round` or `sum`:
    // `packages/math_not_imported`.
    let reads = ["sum", "round", "floor", "ceil", "abs", "pow", "min", "max"]
        .map(|name| (Some("math"), name));
    let imported = config_dir(&[("daemon.afkd", &ledger("; import \"core:math\"", "math"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &ledger("; import \"core:math\" as numbers", "numbers"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

#[test]
fn csv_is_core_csv() {
    // The three csv functions are `core:csv`'s (§14.16), read off the name the file binds.
    // Without the import it is an error, and so is a bare `decode` or `encode`:
    // `packages/csv_not_imported`.
    let reads = [
        (Some("csv"), "decode"),
        (Some("csv"), "decode_rows"),
        (Some("csv"), "encode"),
    ];
    let imported = config_dir(&[("daemon.afkd", &price_list("; import \"core:csv\"", "csv"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &price_list("; import \"core:csv\" as table", "table"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that reads a price list and writes a report with `core:csv`, the file's std
/// imports `imports` and the package read off `ns`.
fn price_list(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

prices :: service(manual) {{
  on_run proc(run: core.Run) {{
    maps, _ := {ns}.decode("vara;öre\nkaffe — 日本;1250\n", sep=";")
    rows, _ := {ns}.decode_rows("\"a, b\",✓\n")
    report := {ns}.encode(rows, sep="\t")
    $ echo #{{len(maps)}} #{{report}}
  }}
}}
"#
    )
}

#[test]
fn http_is_core_http() {
    // The three http functions are `core:http`'s (§14.17), read off the name the file binds.
    // Without the import it is an error, and so is a bare `post` or `request`:
    // `packages/http_not_imported`.
    let reads = [
        (Some("http"), "get"),
        (Some("http"), "post"),
        (Some("http"), "request"),
    ];
    let imported = config_dir(&[("daemon.afkd", &api_caller("; import \"core:http\"", "http"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &api_caller("; import \"core:http\" as web", "web"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that reads an API and writes back to it with `core:http`, the file's std imports
/// `imports` and the package read off `ns`.
fn api_caller(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

pinger :: service(manual) {{
  on_run proc(run: core.Run) {{
    resp, err := {ns}.get("https://api.example.com/v1/日本", headers={{ accept: "✓" }})
    sent, _ := {ns}.post("https://api.example.com/v1", "{{\"a\": 1}}", timeout=5s)
    gone, _ := {ns}.request("delete", "https://api.example.com/v1/1", body="")
    t: {ns}.Response = resp
    e: {ns}.Error? = err
    $ echo #{{t.status}} #{{sent.body}} #{{gone.headers["etag"] ?? ""}} #{{e == nil}}
  }}
}}
"#
    )
}

#[test]
fn path_is_core_path() {
    // The six path functions are `core:path`'s (§14.18), read off the name the file binds.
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
    let imported = config_dir(&[("daemon.afkd", &archiver("; import \"core:path\"", "path"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &archiver("; import \"core:path\" as paths", "paths"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that files a report under its directory with `core:path`, the file's std
/// imports `imports` and the package read off `ns`.
fn archiver(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

archive :: service(manual) {{
  on_run proc(run: core.Run) {{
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
fn str_is_core_str() {
    // The ten str functions are `core:str`'s (§14.19), read off the name the file binds.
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
    let imported = config_dir(&[("daemon.afkd", &tidier("; import \"core:str\"", "str"))]);
    assert_typecheck(imported.path(), &[], &[], "");
    assert_eq!(std_lets(imported.path()), reads);

    let aliased = config_dir(&[(
        "daemon.afkd",
        &tidier("; import \"core:str\" as text", "text"),
    )]);
    assert_typecheck(aliased.path(), &[], &[], "");
    assert_eq!(std_lets(aliased.path()), reads);
}

/// A service that tidies a command's output with `core:str`, the file's std imports
/// `imports` and the package read off `ns`.
fn tidier(imports: &str, ns: &str) -> String {
    format!(
        r#"import "core"; import "service:manual"{imports}

tidy :: service(manual) {{
  on_run proc(run: core.Run) {{
    rows := {ns}.lines(sh("git branch --list").stdout)
    first := {ns}.trim(rows[0])
    words := {ns}.split(first, "-")
    title := {ns}.join(words, " ")
    plain := {ns}.replace(title, "*", "")
    wip := {ns}.contains(plain, "wip")
    ours := {ns}.starts_with(plain, "afk")
    old := {ns}.ends_with(plain, "old — 日本")
    quiet := {ns}.lower(plain)
    loud := {ns}.upper(plain)
    $ echo #{{wip}} #{{ours}} #{{old}} #{{quiet}} #{{loud}}
  }}
}}
"#
    )
}

#[test]
fn a_list_function_given_no_string_takes_no_str_hint() {
    // A bare `contains` given a string hints `str.contains()`, the case
    // `calls/a_bare_contains_on_a_string_hints_str_contains`. A list of the wrong item type,
    // and `reverse`, which `str` has no twin of, keep their errors without it.
    let src = r#"import "core:str"

go :: proc(xs: list[string]) {
  a := contains([ 1, 2 ], "日本")
  b := contains(xs, "✓")
  c := reverse("rapport — 日本")
  $ echo #{a} #{b} #{len(c)}
}
"#;
    assert_text(
        &diagnostics_of(src),
        r#"daemon.afkd:4:8: error: cannot compare string with int
  a := contains([ 1, 2 ], "日本")
       ^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: the second argument of contains is one item of the list
daemon.afkd:6:16: error: expected a list, found string
  c := reverse("rapport — 日本")
               ^^^^^^^^^^^^^^^^
"#,
    );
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
