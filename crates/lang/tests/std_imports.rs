//! Std imports (lang-v2 §3.4, §3.5, §13, §14): the `core` collection a file imports per
//! file, `import "core"` and `import "core:fs"`; the names nothing reserves any more; the
//! `as` that resolves a clash; the kinds and types each package provides; and the error
//! a std name used without its import is. Every load result is the full
//! §18.1 text a user reads.

mod support;

use afkd_lang::ir::{Callee, Expr, Kind, SettingValue, StmtKind};
use afkd_lang::{
    check_top, needs_std_import, parse_settings, resolve, SettingsFile, Severity, SourceFile,
};
use support::{
    assert_text, assert_typecheck, build_ir, check_diagnostics, config_dir, env_of, load_dir,
    provider, typecheck, with_env,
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
fn the_example_without_its_imports_is_an_error_per_missing_import() {
    let dir = config_dir(&[("daemon.afkd", &without_imports())]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:1:20: error: service kind daily is not imported in this file
nightly :: service(daily) {
                   ^^^^^
  hint: add import "core:daily" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:4:15: error: core is not imported in this file
  on_run(run: core.Run) {
              ^^^^
  hint: add import "core" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:5:17: error: fs is not imported in this file
    notes, _ := fs.read_file("#{run.scratch_dir}/notes.md")
                ^^
  hint: add import "core:fs" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
"##,
    );
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 3, "{errors}");
}

#[test]
fn a_second_use_is_not_reported_again() {
    // Two `fs` reads, two schedule kinds, each its own package, and two `core` types: one
    // error per package, each at its first use, in the order the file uses them.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"
check :: proc(run: core.Run, path: string) -> bool {
  return fs.exists("#{run.scratch_dir}/#{path}") && fs.is_file(path)
}

nightly :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    _ = check(run, "メモ — notes.md")
  }
}

weekly :: service(hourly) {
  at [ ":15" ]

  on_run(run: core.Run) {
    _ = check(run, "週報.md")
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r##"daemon.afkd:2:20: error: core is not imported in this file
check :: proc(run: core.Run, path: string) -> bool {
                   ^^^^
  hint: add import "core" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:3:10: error: fs is not imported in this file
  return fs.exists("#{run.scratch_dir}/#{path}") && fs.is_file(path)
         ^^
  hint: add import "core:fs" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:6:20: error: service kind daily is not imported in this file
nightly :: service(daily) {
                   ^^^^^
  hint: add import "core:daily" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:14:19: error: service kind hourly is not imported in this file
weekly :: service(hourly) {
                  ^^^^^^
  hint: add import "core:hourly" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
"##,
    );
}

#[test]
fn old_spellings_name_their_new_type() {
    // Without `import "core"` the hint adds it; with it, it does not. `afkd.Result` is
    // retired outright, an error with its replacement.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "web"

notes :: proc(run: afkd.Run, ran: Process_Result) -> afkd.Outcome? {
  $ echo #{run.id} #{ran.code}
  return nil
}

keep :: proc(r: afkd.Result) { }

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run(run: afkd.Run, request: afkd.Webhook_Request) {
    $ echo #{request.path}
  }
}
"##,
        ),
        (
            "web/web.afkd",
            r##"import "core"

again :: proc(run: afkd.Run) -> core.Process_Result {
  return sh("echo #{run.id} — 再実行")
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:3:20: error: afkd.Run is now core.Run
notes :: proc(run: afkd.Run, ran: Process_Result) -> afkd.Outcome? {
                   ^^^^^^^^
  hint: write core.Run, and add import "core" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:3:35: error: Process_Result is now core.Process_Result
notes :: proc(run: afkd.Run, ran: Process_Result) -> afkd.Outcome? {
                                  ^^^^^^^^^^^^^^
  hint: write core.Process_Result, and add import "core" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:3:54: error: afkd.Outcome is now core.Outcome
notes :: proc(run: afkd.Run, ran: Process_Result) -> afkd.Outcome? {
                                                     ^^^^^^^^^^^^
  hint: write core.Outcome, and add import "core" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:8:17: error: unknown type "afkd.Result"
keep :: proc(r: afkd.Result) { }
                ^^^^^^^^^^^
  hint: a call that can fail returns its package's error, nil when it worked: fs.Error, git.Error, daemon.Error, strconv.Error, or <plugin>.Error for a plugin's actions
daemon.afkd:10:17: error: service kind webhook is not imported in this file
hook :: service(webhook) {
                ^^^^^^^
  hint: add import "core:webhook" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
daemon.afkd:13:34: error: afkd.Webhook_Request is now webhook.Request
  on_run(run: afkd.Run, request: afkd.Webhook_Request) {
                                 ^^^^^^^^^^^^^^^^^^^^
  hint: write webhook.Request, and add import "core:webhook" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
web/web.afkd:3:20: error: afkd.Run is now core.Run
again :: proc(run: afkd.Run) -> core.Process_Result {
                   ^^^^^^^^
  hint: write core.Run
  note: a name from a std collection needs its import in each file that uses it
"#,
    );
}

#[test]
fn a_package_named_fs_beside_core_fs_as_std_fs_checks_clean() {
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core"
import "core:fs" as std_fs
import "core:daily"
import "fs"

tidy :: service(daily) {
  at [ "03:00" ]

  on_run(run: core.Run) {
    fs.archive("#{run.scratch_dir}/ログ")
    text, err := std_fs.read_file("#{run.scratch_dir}/notes.md")
    if err != nil {
      fail("unreadable: #{err.message} (#{err.path})")
    }
    $ echo #{text}
  }
}
"##,
        ),
        (
            "fs/fs.afkd",
            "archive :: proc(path: string) {\n  $ tar czf #{path}.tgz #{path}\n}\n",
        ),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn two_imports_with_one_name_are_an_error_at_the_std_one() {
    // A package, a plugin and another std import each already bind the name: the error is
    // at the std import, and either import's `as` is the fix. A top-level name is the §3.5
    // clash, and a local the shadowing error.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core" as fs
import "core:fs"
import "core:git" as kanban
import "core:env" as tools
import "apps"
import "tools"
import "@test/kanban"
"##,
        ),
        ("tools/tools.afkd", "\n"),
        (
            "apps/apps.afkd",
            r##"import "core:git"
import "core:daemon"

git :: proc() { }

go :: proc() {
  daemon := 1
  $ echo #{daemon}
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/kanban")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:2:8: error: "fs" is also a std package imported in this file
import "core:fs"
       ^^^^^^^^^
  note: the std package import is here (daemon.afkd:1)
  hint: import one of them under another name: import "core:fs" as std_fs or import "core" as std_core
daemon.afkd:3:22: error: "kanban" is also a plugin imported in this file
import "core:git" as kanban
                     ^^^^^^
  note: the plugin import is here (daemon.afkd:7)
  hint: import one of them under another name: import "core:git" as std_git or import "@test/kanban" as test_kanban
daemon.afkd:4:22: error: "tools" is also a package imported in this file
import "core:env" as tools
                     ^^^^^
  note: the package import is here (daemon.afkd:6)
  hint: import one of them under another name: import "core:env" as std_env or import "tools" as tools_pkg
apps/apps.afkd:1:8: error: "git" is both a top-level name of package apps and a name imported in this file
import "core:git"
       ^^^^^^^^^^
  note: the declaration is here (apps/apps.afkd:4)
  hint: rename the declaration, or import the std package under another name: import "core:git" as std_git
apps/apps.afkd:7:3: error: "daemon" is already declared
  daemon := 1
  ^^^^^^
  note: the imported std package daemon is here (apps/apps.afkd:2)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
"#,
    );
}

#[test]
fn std_names_are_free_names() {
    // Package directories, locals, parameters, a proc, a queue and a constant spelled like
    // std packages and kinds, in files that do not import those packages: all clean.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core"
import "core:manual"
import "afkd"
import "git"

daemon_of :: proc(fs: string, env: map[string], time: int) -> string {
  io := "#{fs} #{time}"
  daily := env["home"] ?? "~"
  webhook := [ io, daily ]
  return "#{len(webhook)}"
}

nightly :: service(manual) {
  on_run(run: core.Run) {
    $ echo #{daemon_of("日本", { home: "/home/ünï" }, 3)}
    afkd.note("夜")
    git.sync()
    shown()
  }
}
"##,
        ),
        (
            "extra.afkd",
            r##"import "env"
import "daemon"
import "lib/core"

shown :: proc() {
  $ echo #{env.HOME_DIR} #{daemon.NAME} #{core.LEVEL}
}
"##,
        ),
        (
            "afkd/afkd.afkd",
            "note :: proc(text: string) {\n  $ echo #{text}\n}\n",
        ),
        (
            "git/git.afkd",
            "sync :: proc() {\n  $ git pull --ff-only\n}\n",
        ),
        ("env/env.afkd", "HOME_DIR :: \"/srv/ホーム\"\n"),
        ("daemon/daemon.afkd", "NAME :: \"afkd\"\n"),
        ("lib/core/core.afkd", "LEVEL :: 3\n"),
    ]);
    assert_typecheck(dir.path(), &[], &[], "");
    let apps = config_dir(&[
        ("daemon.afkd", "import \"apps\"\n"),
        (
            "apps/apps.afkd",
            "daemon :: proc() { }\nwebhook :: queue\nFSWATCH :: 1\n",
        ),
    ]);
    assert_typecheck(apps.path(), &[], &[], "");
}

#[test]
fn std_import_errors() {
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:gti"
import "core:filesystem"
import "vendor:gemini"
import "core:fs"
import "core:fs"
import "core:daily" as clock
import "core:git" as StdGit
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:1:8: error: unknown std package "core:gti"
import "core:gti"
       ^^^^^^^^^^
  hint: did you mean import "core:git"?
  note: the core packages are core, core:fs, core:git, core:env, core:daemon, core:time, core:strconv, core:interval, core:daily, core:hourly, core:monthly, core:manual, core:fswatch, core:webhook
daemon.afkd:2:8: error: unknown std package "core:filesystem"
import "core:filesystem"
       ^^^^^^^^^^^^^^^^^
  hint: import one of the packages the note lists
  note: the core packages are core, core:fs, core:git, core:env, core:daemon, core:time, core:strconv, core:interval, core:daily, core:hourly, core:monthly, core:manual, core:fswatch, core:webhook
daemon.afkd:3:8: error: unknown vendor package "vendor:gemini"
import "vendor:gemini"
       ^^^^^^^^^^^^^^^
  hint: import one of the packages the note lists
  note: the vendor packages are vendor:claude, vendor:codex
daemon.afkd:5:8: error: "core:fs" is imported twice in this file
import "core:fs"
       ^^^^^^^^^
  note: the first is here (daemon.afkd:4)
  hint: delete this import
daemon.afkd:7:22: error: std package name "StdGit" is not lower_snake
import "core:git" as StdGit
                     ^^^^^^
  hint: rename it to "std_git"
"#,
    );
}

#[test]
fn kinds_come_from_their_imports() {
    // A renamed `core:webhook` names its kind and its request type by the `as` name, and
    // the semantic kind stays `webhook`: a short secret still warns. The kind's own name
    // is unknown there, with a hint naming the import's.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "core:daily"
import "core:webhook" as hook

nightly :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    $ make nightly
  }
}

deploy :: service(hook) {
  secret "short"

  on_run(run: core.Run, request: hook.Request) {
    $ echo #{request.method} #{request.headers["x-kanban-event"] ?? "—"}
  }
}

stale :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"

  on_run(run: core.Run) {
    $ true
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:21:18: error: unknown service kind "webhook"
stale :: service(webhook) {
                 ^^^^^^^
  hint: this file imports "core:webhook" as hook: write service(hook)
daemon.afkd:14:10: warning: webhook secret is shorter than 32 characters
  secret "short"
         ^^^^^^^
  note: the secret is the only credential the trigger has
"#,
    );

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
    // `core:fswatch` does: the kind is that name, or the import's `as` name.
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

    // Beside a renamed import the kind's own name is unknown, with the hint the renamed
    // `core:webhook` gets.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "core:interval" as every

beat :: service(interval) {
  every 30m

  on_run(run: core.Run) {
    $ echo alive
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:4:17: error: unknown service kind "interval"
beat :: service(interval) {
                ^^^^^^^^
  hint: this file imports "core:interval" as every: write service(every)
"#,
    );
}

#[test]
fn a_schedule_package_clashes_like_any_std_import() {
    // No schedule kind wins over a plugin of its leaf any more: beside one, the import is
    // the ordinary clash, at the std import. A top-level name is the §3.5 clash.
    let dir = config_dir(&[
        (
            "daemon.afkd",
            r##"import "core"
import "core:daily"
import "@test/daily"
import "jobs"

nightly :: service(daily) {
  on_run(run: core.Run) {
    $ make nightly
  }
}
"##,
        ),
        (
            "jobs/jobs.afkd",
            r##"import "core:daily"

daily :: proc() {
  $ echo 毎日
}
"##,
        ),
    ]);
    let installed = [provider(dir.path(), "@test/daily")];
    assert_typecheck(
        dir.path(),
        &installed,
        &[],
        r#"daemon.afkd:2:8: error: "daily" is also a plugin imported in this file
import "core:daily"
       ^^^^^^^^^^^^
  note: the plugin import is here (daemon.afkd:3)
  hint: import one of them under another name: import "core:daily" as std_daily or import "@test/daily" as test_daily
jobs/jobs.afkd:1:8: error: "daily" is both a top-level name of package jobs and a name imported in this file
import "core:daily"
       ^^^^^^^^^^^^
  note: the declaration is here (jobs/jobs.afkd:3)
  hint: rename the declaration, or import the std package under another name: import "core:daily" as std_daily
daemon.afkd:3:1: error: plugin "@test/daily" has no proto 2 manifest
import "@test/daily"
^^^^^^^^^^^^^^^^^^^^
  note: a v2 config reads a plugin's kinds and actions from its proto 2 manifest
  hint: `afkd update @test/daily` once its author ships one
"#,
    );
}

#[test]
fn a_setting_word_is_the_settings_beside_a_std_package_of_that_name() {
    // A setting's bare word is the schema's before a std package of that name, as before
    // the schedule kinds bound names: `permission_mode manual` beside `import
    // "core:manual"` is the word. Where the key takes no such word, the name is the std
    // package, which is no value.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "core:manual"
import "vendor:claude"

careful :: agent(claude) {
  permission_mode manual
}

confused :: agent(claude) {
  model           manual
  effort          manual
  tools           "Bash", manual
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    r := careful <- "デプロイを確認 — check the deploy ✓"
    s := confused <- "again"
    $ echo #{r.text} #{s.text}
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:10:19: error: std package manual is not a value
  model           manual
                  ^^^^^^
  hint: manual declares only service kind manual
daemon.afkd:11:19: error: effort takes a bare word
  effort          manual
                  ^^^^^^
  hint: write one of low, medium, high, xhigh or max
daemon.afkd:12:27: error: std package manual is not a value
  tools           "Bash", manual
                          ^^^^^^
  hint: manual declares only service kind manual
"#,
    );

    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "core:manual"
import "vendor:claude"

careful :: agent(claude) {
  permission_mode manual
}

deploy :: service(manual) {
  on_run(run: core.Run) {
    _ = careful <- "デプロイを確認 — check the deploy ✓"
  }
}
"##,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
    build_ir(dir.path(), &[], &[]).expect("the word lowers");
}

/// The diagnostics of a one-file config `src`, rendered.
fn diagnostics_of(src: &str) -> String {
    let dir = config_dir(&[("daemon.afkd", src)]);
    typecheck(dir.path(), &[], &[])
}

#[test]
fn the_retired_schedule_import_writes_the_files_imports() {
    // `import "core:schedule"` is one error at the whole import, whose hint writes the
    // imports of the schedule kinds the file's services write bare, in place of it. The
    // kinds resolve as if imported: no missing-import error, no unknown kind.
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
    assert_text(
        &diagnostics_of(src),
        r#"daemon.afkd:2:1: error: "core:schedule" was split so that each schedule kind is its own package
import "core:schedule"
^^^^^^^^^^^^^^^^^^^^^^
  hint: write import "core:daily"; import "core:manual"
  note: the schedule kinds' packages are core:interval, core:daily, core:hourly, core:monthly, core:manual
"#,
    );

    // The hint is the text for the import's span: written over it, the file checks clean.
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

    // A kind the file already imports, under any name, is not written again, and `as` on
    // the retired import changes nothing.
    let renamed = src.replace(
        "import \"core:schedule\"",
        "import \"core:schedule\" as sched\nimport \"core:manual\"",
    );
    assert_text(
        &diagnostics_of(&renamed),
        r#"daemon.afkd:2:1: error: "core:schedule" was split so that each schedule kind is its own package
import "core:schedule" as sched
^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  hint: write import "core:daily"
  note: the schedule kinds' packages are core:interval, core:daily, core:hourly, core:monthly, core:manual
"#,
    );

    // A second import of it is the duplicate import, and only the first is the split.
    let twice = src.replace(
        "import \"core:schedule\"",
        "import \"core:schedule\"\nimport \"core:schedule\"",
    );
    assert_text(
        &diagnostics_of(&twice),
        r#"daemon.afkd:2:1: error: "core:schedule" was split so that each schedule kind is its own package
import "core:schedule"
^^^^^^^^^^^^^^^^^^^^^^
  hint: write import "core:daily"; import "core:manual"
  note: the schedule kinds' packages are core:interval, core:daily, core:hourly, core:monthly, core:manual
daemon.afkd:3:8: error: "core:schedule" is imported twice in this file
import "core:schedule"
       ^^^^^^^^^^^^^^^
  note: the first is here (daemon.afkd:2)
  hint: delete this import
"#,
    );

    // A file with no schedule kind deletes it.
    assert_text(
        &diagnostics_of(
            r##"import "core"
import "core:fswatch"
import "core:schedule"

notes :: service(fswatch) {
  paths [ "/srv/ノート" ]

  on_run(run: core.Run, changes: list[string]) {
    $ echo #{len(changes)}
  }
}
"##,
        ),
        r#"daemon.afkd:3:1: error: "core:schedule" was split so that each schedule kind is its own package
import "core:schedule"
^^^^^^^^^^^^^^^^^^^^^^
  hint: delete this import
  note: the schedule kinds' packages are core:interval, core:daily, core:hourly, core:monthly, core:manual
"#,
    );
}

#[test]
fn a_bare_hourly_service_is_an_error_naming_core_hourly() {
    // A schedule kind written with no import is one error, at its first use, naming the
    // kind's own package; the kind still resolves, so nothing else is reported.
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
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:3:18: error: service kind hourly is not imported in this file
chime :: service(hourly) {
                 ^^^^^^
  hint: add import "core:hourly" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
"#,
    );
    let errors = build_ir(dir.path(), &[], &[]).expect_err("a missing import fails the load");
    assert_eq!(errors.matches(": error: ").count(), 1, "{errors}");
}

#[test]
fn a_std_alias_reaches_the_same_function() {
    // `std_fs.read_file` and `std_fs.Error` type as `fs.read_file` and `fs.Error` do; a typo
    // is the std package's own no-member error, under the name the file wrote. `fs` itself is
    // unknown, and its hint names the import's `as` name, never `fs` again.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core:daemon" as std_daemon
import "core:fs" as std_fs

load :: proc(path: string) -> (string, std_fs.Error?) {
  text, err := std_fs.read_file(path)
  return text, err
}

count :: proc(path: string) -> int {
  text, err := load(path)
  if err != nil {
    return 0
  }
  return len(text) + std_fs.reed_file(path)
}

made :: proc() -> int {
  return std_fs.make_dir("キャッシュ")
}

notes :: proc() -> string {
  text, _ := fs.read_file("ノート.md")
  return text
}

stopped :: proc() {
  svc.stop()
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:22:14: error: unknown name "fs"
  text, _ := fs.read_file("ノート.md")
             ^^
  hint: this file imports "core:fs" as std_fs: write std_fs.read_file
daemon.afkd:27:3: error: unknown name "svc"
  svc.stop()
  ^^^
  hint: did you mean "std_daemon.stop()"?
daemon.afkd:14:29: error: std namespace std_fs has no member "reed_file"
  return len(text) + std_fs.reed_file(path)
                            ^^^^^^^^^
  hint: did you mean "read_file"?
daemon.afkd:18:10: error: expected int, found fs.Error?
  return std_fs.make_dir("キャッシュ")
         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
  note: made returns int (daemon.afkd:17)
"#,
    );
}

#[test]
fn a_std_package_without_values_says_what_it_declares() {
    // `core`, `core:webhook` and `core:fswatch` declare types and kinds, no values: a
    // type written as a value, a member read off one, and the package itself as a value
    // each say what the package declares instead, under the name the file binds.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"
import "core:fswatch"
import "core:daily"
import "core:webhook" as hook

DEFAULT_RUN :: core.Run

nightly :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    request := hook.Request
    core.wait(1)
    watcher := fswatch
    all := core
    secret := hook.secret_for("日本語の\nキー")
    hour := daily.at
  }
}
"##,
    )]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"daemon.afkd:6:16: error: core.Run is a type, not a value
DEFAULT_RUN :: core.Run
               ^^^^^^^^
  hint: write it where a type goes, as in p: core.Run
daemon.afkd:14:16: error: std package fswatch is not a value
    watcher := fswatch
               ^^^^^^^
  hint: fswatch declares only service kind fswatch
daemon.afkd:15:12: error: std package core is not a value
    all := core
           ^^^^
  hint: core declares only types, such as core.Run
daemon.afkd:12:16: error: hook.Request is a type, not a value
    request := hook.Request
               ^^^^^^^^^^^^
  hint: write it where a type goes, as in p: hook.Request
daemon.afkd:13:10: error: std package core has no value "wait"
    core.wait(1)
         ^^^^
  hint: core declares only types, such as core.Run
daemon.afkd:16:20: error: std package hook has no value "secret_for"
    secret := hook.secret_for("日本語の\nキー")
                   ^^^^^^^^^^
  hint: hook declares only service kind hook and type hook.Request
daemon.afkd:17:19: error: std package daily has no value "at"
    hour := daily.at
                  ^^
  hint: daily declares only service kind daily
"#,
    );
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
    // binds; without the import it is an error like every `core:` namespace's.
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

    let missing = config_dir(&[("daemon.afkd", &poller("", "time.sleep"))]);
    assert_typecheck(
        missing.path(),
        &[],
        &[],
        r#"daemon.afkd:5:5: error: time is not imported in this file
    time.sleep(90s)
    ^^^^
  hint: add import "core:time" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
"#,
    );
}

#[test]
fn bare_sleep_names_time_sleep() {
    // `sleep` left the prelude (§14.1, §14.8): a bare one that names nothing is one error
    // whose hint writes the call over, under the name the file reads `core:time` by and
    // with the import it lacks. A read that is no call gets the call's shape.
    let dir = config_dir(&[
        ("daemon.afkd", "import \"apps\"\n"),
        (
            "apps/plain.afkd",
            r##"import "core:fs"

wait_for :: proc(path: string) {
  for _ in 0..<10 {
    if fs.exists(path) { return }
    sleep(30s)
  }
}

PAUSE :: sleep
"##,
        ),
        (
            "apps/aliased.afkd",
            r##"import "core:time" as clock

backoff :: proc(tries: int) {
  for i in 0..<tries {
    $ echo "再試行 #{i} — retry ✓"
    sleep(1m)
  }
}
"##,
        ),
        (
            "apps/multi.afkd",
            r##"import "core:time"

settle :: proc(base: duration) {
  sleep(
    base + 5s,
  )
  pause := sleep
}

nap :: proc() {
  sleep := 5s
  time.sleep(sleep)
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/aliased.afkd:6:5: error: sleep is time.sleep
    sleep(1m)
    ^^^^^
  hint: write clock.sleep(1m)
apps/multi.afkd:4:3: error: sleep is time.sleep
  sleep(
  ^^^^^
  hint: write time.sleep(…)
apps/multi.afkd:7:12: error: sleep is time.sleep
  pause := sleep
           ^^^^^
  hint: write time.sleep(d)
apps/plain.afkd:6:5: error: sleep is time.sleep
    sleep(30s)
    ^^^^^
  hint: write time.sleep(30s), and add import "core:time" at the top of the file
apps/plain.afkd:10:10: error: sleep is time.sleep
PAUSE :: sleep
         ^^^^^
  hint: write time.sleep(d), and add import "core:time" at the top of the file
"#,
    );
}

#[test]
fn a_proc_named_sleep_is_the_files_own() {
    // `sleep` is no longer reserved: a proc a config names so is called like any other.
    let dir = config_dir(&[(
        "daemon.afkd",
        r##"import "core"; import "core:manual"

sleep :: proc(d: duration) {
  $ sleep #{d}
}

nightly :: service(manual) {
  on_run(run: core.Run) {
    sleep(5s)
    $ echo "起きた — awake ✓"
  }
}
"##,
    )]);
    assert_typecheck(dir.path(), &[], &[], "");
}

#[test]
fn time_beside_core_time_is_taken() {
    // Where a file imports `core:time`, `time` is the std package's, as `fs` is beside
    // `core:fs`: a local named so is the shadowing error and a top-level name the §3.5
    // clash. Where it is not imported the name is free (`std_names_are_free_names`).
    let dir = config_dir(&[
        ("daemon.afkd", "import \"apps\"\n"),
        (
            "apps/apps.afkd",
            r##"import "core:time"

go :: proc(pause: duration) {
  time := pause
  $ echo "待機 #{time}"
}
"##,
        ),
    ]);
    assert_typecheck(
        dir.path(),
        &[],
        &[],
        r#"apps/apps.afkd:4:3: error: "time" is already declared
  time := pause
  ^^^^
  note: the imported std package time is here (apps/apps.afkd:1)
  hint: a local cannot reuse a name from an enclosing block or the package; pick another name
"#,
    );
    let clash = config_dir(&[
        ("daemon.afkd", "import \"apps\"\n"),
        (
            "apps/apps.afkd",
            "import \"core:time\"\n\ntime :: proc() { }\n",
        ),
    ]);
    assert_typecheck(
        clash.path(),
        &[],
        &[],
        r#"apps/apps.afkd:1:8: error: "time" is both a top-level name of package apps and a name imported in this file
import "core:time"
       ^^^^^^^^^^^
  note: the declaration is here (apps/apps.afkd:3)
  hint: rename the declaration, or import the std package under another name: import "core:time" as std_time
"#,
    );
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
    // off the name the file binds; without the import they are an error like every
    // `core:` namespace's.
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

    let missing = config_dir(&[("daemon.afkd", &tally("", "strconv"))]);
    assert_typecheck(
        missing.path(),
        &[],
        &[],
        r#"daemon.afkd:5:13: error: strconv is not imported in this file
    n, _ := strconv.parse_int(" 42\n")
            ^^^^^^^
  hint: add import "core:strconv" at the top of the file
  note: a name from a std collection needs its import in each file that uses it
"#,
    );

    let misspelt = config_dir(&[(
        "daemon.afkd",
        &tally("; import \"core:strconv\"", "strconv")
            .replace("strconv.parse_float", "strconv.parse_number"),
    )]);
    assert_typecheck(
        misspelt.path(),
        &[],
        &[],
        r#"daemon.afkd:6:21: error: std namespace strconv has no member "parse_number"
    f, _ := strconv.parse_number("日本 — 0.5 ✓")
                    ^^^^^^^^^^^^
  hint: its members are parse_int and parse_float
"#,
    );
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
    // the repo gate's predicate picks out, and nothing else is reported.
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
    let rendered = typecheck(dir.path(), &[], &[]);
    assert_eq!(rendered.matches(": error: ").count(), 3, "{rendered}");
    assert!(!rendered.contains(": warning: "), "{rendered}");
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
