//! Cross-module **real-world config → plan** integration coverage on the public
//! `afkd_app::{load, validate, service_plan, plan_run}` surface. Unlike the
//! `config_corpus.rs` table walker (which asserts a header verdict per fixture), these
//! load a real v2 package tree **from disk** through the whole loader — including an
//! imported package — and assert the resulting multi-service plan, so a mix of
//! inbound + clock + watch services is proven to compose end to end.
//!
//! This dovetails with the `config_corpus` / `tests/fixtures/` infrastructure
//! (it reuses the public load path, not a parallel one); the added `fixtures/`
//! files broaden that walker's coverage without new test functions here.

use std::path::Path;

use afkd_app::afkd_config::ConfigError;
use afkd_app::{load, plan_run, service_plan, validate, ProviderRegistry, RunPlan};

/// Write `main` as `daemon.afkd` (plus any `(relative path, body)` package files) into a
/// fresh tempdir and return the dir handle and the path to the entry file. A package file
/// lands in its own directory under the entry's, so `import "name"` finds it.
fn config_dir(main: &str, siblings: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main_path = dir.path().join("daemon.afkd");
    std::fs::write(&main_path, main).expect("write main config");
    for (name, body) in siblings {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("mk a package dir");
        std::fs::write(path, body).expect("write sibling");
    }
    (dir, main_path)
}

/// The §18.1 message and rendered text of a v2 load fault: the message alone, and the
/// whole diagnostic, whose source line shows the setting it points into.
fn diagnostic(err: &ConfigError) -> (&str, &str) {
    match err {
        ConfigError::Lang {
            message, rendered, ..
        } => (message, rendered),
        other => panic!("expected a v2 diagnostic, got {other:?}"),
    }
}

/// Load `main` (+ siblings) and collect its service plan.
fn plan_of(main: &str, siblings: &[(&str, &str)]) -> Vec<afkd_app::ServiceDescription> {
    let (_dir, path) = config_dir(main, siblings);
    let config = load(&path, &ProviderRegistry::builtin()).expect("config loads");
    service_plan(&config).collect()
}

#[test]
fn a_multi_service_config_plans_each_service_in_order() {
    let plan = plan_of(
        r#"import "core"; import "core:fswatch"; import "core:schedule"; import "core:webhook"

ticker :: service(interval) {
  every 5s
  work_dir "/a"
  on_run(run: core.Run) {
    $ true
  }
}

doorbell :: service(webhook) {
  secret "a-long-enough-webhook-id-000000000"
  work_dir "/b"
  on_run(run: core.Run, request: webhook.Request) {
    $ true
  }
}

watcher :: service(fswatch) {
  paths [ "src" ]; events [ modify ]
  work_dir "/c"
  on_run(run: core.Run, changes: list[string]) {
    $ true
  }
}
"#,
        &[],
    );

    assert_eq!(plan.len(), 3, "three services planned");
    assert_eq!(plan[0].name, "ticker");
    assert_eq!(plan[0].trigger_kind, "interval");
    assert_eq!(plan[0].working_location, Path::new("/a"));
    assert_eq!(plan[1].trigger_kind, "webhook");
    assert_eq!(plan[1].working_location, Path::new("/b"));
    assert_eq!(plan[2].trigger_kind, "fswatch");
}

#[test]
fn an_imported_package_is_spliced_into_the_plan() {
    let plan = plan_of(
        r#"import "core"; import "core:schedule"

import "extra"

main_svc :: service(interval) {
  every 1s
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[(
            "extra/extra.afkd",
            r#"import "core"; import "core:schedule"

included_svc :: service(interval) {
  every 2s
  work_dir "/inc"
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        )],
    );

    let names: Vec<&str> = plan.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"main_svc") && names.contains(&"extra.included_svc"),
        "both the main and the imported services are planned: {names:?}"
    );
}

#[test]
fn plan_run_refuses_a_proc_only_config() {
    let (_dir, path) = config_dir("\n\nw :: proc() {\n  $ true\n}\n", &[]);
    let config = load(&path, &ProviderRegistry::builtin()).expect("loads");
    assert_eq!(
        plan_run(&config),
        RunPlan::NoService,
        "a config with no service is not runnable"
    );
}

#[test]
fn plan_run_describes_every_configured_service() {
    let (_dir, path) = config_dir(
        r#"import "core"; import "core:schedule"

one :: service(interval) {
  every 1s
  on_run(run: core.Run) {
    $ true
  }
}

two :: service(interval) {
  every 1s
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );
    let config = load(&path, &ProviderRegistry::builtin()).expect("loads");
    match plan_run(&config) {
        RunPlan::Describe(lines) => assert_eq!(lines.len(), 2, "both services described"),
        other => panic!("expected Describe, got {other:?}"),
    }
}

#[test]
fn validate_accepts_a_realistic_webhook_plus_clock_plus_watch_mix() {
    let (_dir, path) = config_dir(
        r#"import "core"; import "core:fswatch"; import "core:schedule"; import "core:webhook"

locked :: sandbox {
  network   none
  read_only [ "/etc/ssl", "/repo" ]
}

doorbell :: service(webhook) {
  secret "a-long-enough-webhook-id-000000000"; listen "127.0.0.1:8789"
  work_dir "/repo"
  sandbox  locked
  on_run(run: core.Run, request: webhook.Request) {
    $ true
  }
}

nightly :: service(interval) {
  every 1h
  on_run(run: core.Run) {
    $ true
  }
}

watcher :: service(fswatch) {
  paths [ "src" ]; events [ create, modify ]
  work_dir "/repo"
  on_run(run: core.Run, changes: list[string]) {
    $ true
  }
}
"#,
        &[],
    );

    assert!(
        validate(&path, &ProviderRegistry::builtin()).is_ok(),
        "a realistic multi-service mix validates: {:?}",
        validate(&path, &ProviderRegistry::builtin())
    );
}

#[test]
fn validate_rejects_an_unknown_trigger_setting_tagged_with_the_kind() {
    let (_dir, path) = config_dir(
        r#"import "core"; import "core:webhook"

s :: service(webhook) {
  secret "a-long-enough-webhook-id-000000000"; bogus "x"
  work_dir "/r"
  on_run(run: core.Run, request: webhook.Request) {
    $ true
  }
}
"#,
        &[],
    );

    let err = validate(&path, &ProviderRegistry::builtin())
        .expect_err("an unknown webhook setting fails validation");
    let (message, _) = diagnostic(&err);
    assert_eq!(
        message, "unknown setting \"bogus\" for service(webhook)",
        "the diagnostic is tagged with the trigger kind"
    );
}

#[test]
fn service_plan_defaults_the_working_location_when_no_root_is_given() {
    // A service with no `root` still plans; its working location is the default
    // (the process CWD), never a hard error.
    let plan = plan_of(
        "import \"core\"; import \"core:schedule\"\n\nrootless :: service(interval) {\n  every 1s\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n",
        &[],
    );
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].name, "rootless");
    // The default working location is a concrete path (the CWD), not empty.
    assert!(
        !plan[0].working_location.as_os_str().is_empty(),
        "a rootless service still has a concrete working location"
    );
}

#[test]
fn a_config_mixing_every_clock_trigger_kind_plans_them_all() {
    let plan = plan_of(
        r#"import "core"; import "core:schedule"

by_interval :: service(interval) {
  every 30s
  on_run(run: core.Run) {
    $ true
  }
}

by_daily :: service(daily) {
  at [ "09:00" ]
  on_run(run: core.Run) {
    $ true
  }
}

by_hourly :: service(hourly) {
  at [ ":15" ]
  on_run(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );

    let kinds: Vec<&str> = plan.iter().map(|s| s.trigger_kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["interval", "daily", "hourly"],
        "all three clock kinds plan"
    );
}

// --- `catch_up`: the four time kinds' opt-in boolean -------------------------

/// One `service(<kind>)` carrying `settings`, with each kind's own required schedule
/// keys already in place — so the only thing under test is the `catch_up` value beside
/// them.
fn timed_config(kind: &str, settings: &str) -> String {
    let schedule = match kind {
        "interval" => "every 24h",
        "daily" => "at [ \"02:00\" ]",
        "hourly" => "at [ \":15\" ]",
        "monthly" => "day [ 1 ]; at [ \"06:00\" ]",
        other => panic!("{other} is not a time kind"),
    };
    service_config(kind, &format!("{schedule}\n  {settings}"))
}

/// One `service(<kind>)` named `reports` whose settings are `settings`, importing the std
/// package its kind comes from.
fn service_config(kind: &str, settings: &str) -> String {
    let package = match kind {
        "fswatch" | "webhook" => kind,
        _ => "schedule",
    };
    format!(
        "import \"core\"\nimport \"core:{package}\"\n\nreports :: service({kind}) {{\n  {settings}\n  \
         work_dir \"/r\"\n  on_run(run: core.Run) {{\n    $ true\n  }}\n}}\n"
    )
}

#[test]
fn catch_up_takes_a_boolean_on_every_time_kind() {
    // An ordinary v2 `bool`, so it takes exactly `true` and `false` — on all four kinds,
    // since a `catch_up` that typed only under `daily` would be the sort of gap a per-kind
    // whitelist invites.
    for kind in ["interval", "daily", "hourly", "monthly"] {
        for value in ["true", "false"] {
            let (_dir, path) = config_dir(&timed_config(kind, &format!("catch_up {value}")), &[]);
            assert!(
                validate(&path, &ProviderRegistry::builtin()).is_ok(),
                "`catch_up {value}` must load on {kind}: {:?}",
                validate(&path, &ProviderRegistry::builtin()),
            );
        }
        // Absent is the default (off) and must stay clean — the byte-for-byte case.
        let (_dir, path) = config_dir(&timed_config(kind, ""), &[]);
        assert!(
            validate(&path, &ProviderRegistry::builtin()).is_ok(),
            "{kind} without catch_up loads"
        );
    }
}

#[test]
fn a_non_boolean_catch_up_is_a_load_error_at_the_key() {
    // "A number is not a value": `catch_up 3` is a load error, like any other mistyped
    // boolean — deliberately, since a count would read as "make up three runs", which
    // this feature does not do. v1's `yes` is no v2 word at all.
    for kind in ["interval", "daily", "hourly", "monthly"] {
        for (value, want) in [
            ("3", "expected bool, found int"),
            ("\"sometimes\"", "expected bool, found string"),
            ("yes", "unknown name \"yes\""),
        ] {
            let (_dir, path) = config_dir(&timed_config(kind, &format!("catch_up {value}")), &[]);
            let err = validate(&path, &ProviderRegistry::builtin())
                .expect_err(&format!("`catch_up {value}` must fail to load on {kind}"));
            let (message, rendered) = diagnostic(&err);
            assert_eq!(message, want, "{kind}: `catch_up {value}`");
            assert!(
                rendered.contains(&format!("catch_up {value}")),
                "the diagnostic shows the key's line: {rendered}",
            );
        }
    }
}

#[test]
fn catch_up_is_rejected_on_every_kind_that_cannot_catch_up() {
    // Per-trigger rather than a service-level setting beside `autostart`: the four time
    // kinds declare it in their own schema, and every other kind rejects it for free.
    // No "did you mean …?" tail here on purpose — the shared suggester only offers a
    // candidate that is *near* the typed word, and `catch_up` is near nothing in a
    // `fswatch`/`webhook` vocabulary (`manual`'s is empty). The hint machinery on
    // these kinds is asserted below over a genuine near miss.
    for (kind, schedule) in [
        ("fswatch", "paths [ \"src\" ]"),
        ("webhook", "secret \"s3cret-abc\""),
        ("manual", ""),
    ] {
        let (_dir, path) = config_dir(
            &service_config(kind, &format!("{schedule}\n  catch_up true")),
            &[],
        );
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err(&format!("{kind} must reject catch_up"));
        let (message, rendered) = diagnostic(&err);
        assert_eq!(
            message,
            format!("unknown setting \"catch_up\" for service({kind})"),
            "{kind} names the key and tags the diagnostic"
        );
        assert!(!rendered.contains("did you mean"), "{kind}: {rendered}");
    }
}

#[test]
fn a_near_miss_of_catch_up_on_a_time_kind_is_hinted() {
    // The other half of the strictness: on the kinds that *do* declare `catch_up`, a
    // misspelling is caught and pointed at the real key rather than silently ignored —
    // the failure mode the whole whitelist change exists to close.
    for kind in ["interval", "daily", "hourly", "monthly"] {
        let (_dir, path) = config_dir(&timed_config(kind, "catch_upp true"), &[]);
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err("a misspelled catch_up fails to load");
        let (_, rendered) = diagnostic(&err);
        assert!(
            rendered.contains("hint: did you mean \"catch_up\"?"),
            "{kind} hints the real key: {rendered}",
        );
    }
}

#[test]
fn a_misspelled_key_inside_an_interval_block_is_now_a_load_error() {
    // ADR-0069's removal: `interval` used to be the one kind that silently ignored an
    // unrecognized key, which would have left a `catch_upp true` service quietly on the
    // old behaviour it asked to leave. The end-to-end proof that the checker reads the
    // kind's schema.
    for (junk, key, hinted) in [
        ("every 24h\n  catch_upp true", "catch_upp", "catch_up"),
        ("evry 24h", "evry", "every"),
    ] {
        let (_dir, path) = config_dir(&service_config("interval", junk), &[]);
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err(&format!("`{junk}` must fail to load"));
        let (message, rendered) = diagnostic(&err);
        assert_eq!(
            message,
            format!("unknown setting \"{key}\" for service(interval)"),
            "tagged with the kind"
        );
        assert!(
            rendered.contains(&format!("hint: did you mean \"{hinted}\"?")),
            "the hint names the real key: {rendered}",
        );
    }
}
