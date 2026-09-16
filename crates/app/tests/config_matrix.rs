//! Cross-module **real-world config → plan** integration coverage on the public
//! `afkd_app::{load, validate, service_plan, plan_run}` surface. Unlike the
//! `config_corpus.rs` table walker (which asserts a header verdict per fixture)
//! and the in-src unit tests (which use the private `MemoryLoader`), these load a
//! real `.conf` **from disk** through the whole loader — including cross-file
//! `include` splicing — and assert the resulting multi-service plan, so a mix of
//! vendor + clock + watch services is proven to compose end to end.
//!
//! This dovetails with the `config_corpus` / `tests/fixtures/` infrastructure
//! (it reuses the public load path, not a parallel one); the added `fixtures/`
//! files broaden that walker's coverage without new test functions here.

use std::path::Path;

use afkd_app::{load, plan_run, service_plan, validate, ProviderRegistry, RunPlan};

/// Write `main` (plus any `(name, body)` siblings) into a fresh tempdir and return
/// the dir handle and the path to the main config. Siblings land beside the main
/// file so `include "name"` resolves them.
fn config_dir(main: &str, siblings: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let main_path = dir.path().join("afkd.conf");
    std::fs::write(&main_path, main).expect("write main config");
    for (name, body) in siblings {
        std::fs::write(dir.path().join(name), body).expect("write sibling");
    }
    (dir, main_path)
}

/// Load `main` (+ siblings) and collect its service plan.
fn plan_of(main: &str, siblings: &[(&str, &str)]) -> Vec<afkd_app::ServiceDescription> {
    let (_dir, path) = config_dir(main, siblings);
    let config = load(&path).expect("config loads");
    service_plan(&config).collect()
}

#[test]
fn a_multi_service_config_plans_each_service_in_order() {
    let plan = plan_of(
        r#"
        service ticker {
          work_dir "/a"
          trigger interval { every 5s }
          run { run_cmd "true" }
        }
        service issues {
          work_dir "/b"
          trigger gitea {
            base_url "https://gitea.example.com"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
          }
          run { run_cmd "true" }
        }
        service watcher {
          work_dir "/c"
          trigger fswatch { paths "src" events modify }
          run { run_cmd "true" }
        }
        "#,
        &[],
    );

    assert_eq!(plan.len(), 3, "three services planned");
    assert_eq!(plan[0].name, "ticker");
    assert_eq!(plan[0].trigger_kind, "interval");
    assert_eq!(plan[0].working_location, Path::new("/a"));
    assert_eq!(plan[1].trigger_kind, "gitea");
    assert_eq!(plan[1].working_location, Path::new("/b"));
    assert_eq!(plan[2].trigger_kind, "fswatch");
}

#[test]
fn an_included_file_is_spliced_into_the_plan() {
    let plan = plan_of(
        r#"
        service main_svc {
          trigger interval { every 1s }
          run { run_cmd "true" }
        }
        include "extra.conf"
        "#,
        &[(
            "extra.conf",
            r#"
            service included_svc {
              work_dir "/inc"
              trigger interval { every 2s }
              run { run_cmd "true" }
            }
            "#,
        )],
    );

    let names: Vec<&str> = plan.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"main_svc") && names.contains(&"included_svc"),
        "both the main and included services are planned: {names:?}"
    );
}

#[test]
fn a_nested_include_chain_is_fully_spliced() {
    let plan = plan_of(
        r#"
        include "a.conf"
        "#,
        &[
            (
                "a.conf",
                r#"
                service a { trigger interval { every 1s } run { run_cmd "true" } }
                include "b.conf"
                "#,
            ),
            (
                "b.conf",
                r#"service b { trigger interval { every 1s } run { run_cmd "true" } }"#,
            ),
        ],
    );

    let names: Vec<&str> = plan.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"a") && names.contains(&"b"),
        "a two-hop include chain splices both files: {names:?}"
    );
}

#[test]
fn plan_run_refuses_a_workflow_only_config() {
    let (_dir, path) = config_dir(r#"workflow w { run_cmd "true" }"#, &[]);
    let config = load(&path).expect("loads");
    assert_eq!(
        plan_run(&config),
        RunPlan::NoService,
        "a config with no service is not runnable"
    );
}

#[test]
fn plan_run_describes_every_configured_service() {
    let (_dir, path) = config_dir(
        r#"
        service one { trigger interval { every 1s } run { run_cmd "true" } }
        service two { trigger interval { every 1s } run { run_cmd "true" } }
        "#,
        &[],
    );
    let config = load(&path).expect("loads");
    match plan_run(&config) {
        RunPlan::Describe(lines) => assert_eq!(lines.len(), 2, "both services described"),
        other => panic!("expected Describe, got {other:?}"),
    }
}

#[test]
fn validate_accepts_a_realistic_vendor_plus_clock_plus_watch_mix() {
    let (_dir, path) = config_dir(
        r#"
        sandbox locked {
          network   none
          read_only "/etc/ssl"
        }

        service issues {
          work_dir "/repo"
          trigger gitea {
            base_url "https://gitea.example.com"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
            on_claim { assign_me; label_add "afkd/claimed" }
            on_done { close }
          }
          run {
            in_sandbox locked { run_cmd "true" }
          }
        }
        service nightly {
          trigger interval { every 1h }
          run { run_cmd "true" }
        }
        service watcher {
          work_dir "/repo"
          trigger fswatch { paths "src" events create modify }
          run { run_cmd "true" }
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
fn validate_rejects_an_unknown_vendor_setting_tagged_with_the_kind() {
    let (_dir, path) = config_dir(
        r#"
        service s {
          work_dir "/r"
          trigger gitea { repo "a/b" bogus "x" }
          run { run_cmd "true" }
        }
        "#,
        &[],
    );

    let err = validate(&path, &ProviderRegistry::builtin())
        .expect_err("an unknown gitea setting fails validation");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("gitea"),
        "the diagnostic is tagged with the trigger kind: {msg}"
    );
}

#[test]
fn service_plan_defaults_the_working_location_when_no_root_is_given() {
    // A service with no `root` still plans; its working location is the default
    // (the process CWD), never a hard error.
    let plan = plan_of(
        r#"service rootless { trigger interval { every 1s } run { run_cmd "true" } }"#,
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
        r#"
        service by_interval { trigger interval { every 30s } run { run_cmd "true" } }
        service by_daily    { trigger daily { at "09:00" } run { run_cmd "true" } }
        service by_hourly   { trigger hourly { at 15 } run { run_cmd "true" } }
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

/// One service whose `trigger <kind> { … }` block carries `settings`, with each kind's
/// own required schedule keys already in place — so the only thing under test is the
/// `catch_up` value beside them.
fn timed_config(kind: &str, settings: &str) -> String {
    let schedule = match kind {
        "interval" => "every 24h".to_string(),
        "daily" => "at \"02:00\"".to_string(),
        "hourly" => "at \":15\"".to_string(),
        "monthly" => "day 1; at \"06:00\"".to_string(),
        other => panic!("{other} is not a time kind"),
    };
    format!(
        r#"
        service reports {{
          work_dir "/r"
          trigger {kind} {{ {schedule}; {settings} }}
          run {{ run_cmd "true" }}
        }}
        "#
    )
}

#[test]
fn catch_up_takes_the_whole_boolean_vocabulary_on_every_time_kind() {
    // An ordinary DSL boolean, read through `SettingsTree::bool`, so it takes exactly the
    // words every other on/off setting takes — on all four kinds, since a `catch_up` that
    // parsed only under `daily` would be the sort of gap a per-kind whitelist invites.
    for kind in ["interval", "daily", "hourly", "monthly"] {
        for value in ["yes", "true", "on", "1", "no", "false", "off", "0"] {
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
fn a_non_boolean_catch_up_is_a_load_error_naming_the_key() {
    // "A number is not a value": `catch_up 3` is a load error, like any other malformed
    // boolean — deliberately, since a count would read as "make up three runs", which
    // this feature does not do. `1`/`0` are the exception, being real boolean spellings.
    for kind in ["interval", "daily", "hourly", "monthly"] {
        for value in ["3", "-1", "sometimes", "yes no"] {
            let (_dir, path) = config_dir(&timed_config(kind, &format!("catch_up {value}")), &[]);
            let err = validate(&path, &ProviderRegistry::builtin())
                .expect_err(&format!("`catch_up {value}` must fail to load on {kind}"));
            let msg = format!("{err:?}");
            assert!(
                msg.contains("catch_up"),
                "the diagnostic names the key: {msg}",
            );
        }
    }
}

#[test]
fn catch_up_is_rejected_on_every_kind_that_cannot_catch_up() {
    // Per-trigger rather than a service-level property beside `autostart`: the four time
    // kinds declare it in their own whitelist, and every other kind rejects it for free.
    // No "did you mean …?" tail here on purpose — the shared suggester only offers a
    // candidate that is *near* the typed word, and `catch_up` is near nothing in a
    // `fswatch`/`webhook`/`trello` vocabulary (`none`'s is empty). The hint machinery on
    // these kinds is asserted below over a genuine near miss.
    for (kind, block) in [
        ("fswatch", "trigger fswatch { paths \"src\"; catch_up yes }"),
        (
            "webhook",
            "trigger webhook { id \"s3cret-abc\"; catch_up yes }",
        ),
        ("trello", "trigger trello { board \"b\"; catch_up yes }"),
        ("none", "trigger none { catch_up yes }"),
    ] {
        let (_dir, path) = config_dir(
            &format!(
                r#"
                service reports {{
                  work_dir "/r"
                  {block}
                  run {{ run_cmd "true" }}
                }}
                "#
            ),
            &[],
        );
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err(&format!("{kind} must reject catch_up"));
        let msg = format!("{err:?}");
        assert!(msg.contains("catch_up"), "{kind} names the key: {msg}");
        assert!(msg.contains(kind), "{kind} tags the diagnostic: {msg}");
    }
}

#[test]
fn a_near_miss_of_catch_up_on_a_time_kind_is_hinted() {
    // The other half of the strictness: on the kinds that *do* declare `catch_up`, a
    // misspelling is caught and pointed at the real key rather than silently ignored —
    // the failure mode the whole whitelist change exists to close.
    for kind in ["interval", "daily", "hourly", "monthly"] {
        let (_dir, path) = config_dir(&timed_config(kind, "catch_upp yes"), &[]);
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err("a misspelled catch_up fails to load");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("did you mean `catch_up`"),
            "{kind} hints the real key: {msg}",
        );
    }
}

#[test]
fn a_misspelled_key_inside_an_interval_block_is_now_a_load_error() {
    // ADR-0069's removal: `interval` used to be the one kind that silently ignored an
    // unrecognized key, which would have left a `catch_upp yes` service quietly on the old
    // behaviour it asked to leave. The end-to-end proof that the factory calls the seam.
    for (junk, hinted) in [("catch_upp yes", "catch_up"), ("evry 24h", "every")] {
        let (_dir, path) = config_dir(
            &format!(
                r#"
                service reports {{
                  work_dir "/r"
                  trigger interval {{ every 24h; {junk} }}
                  run {{ run_cmd "true" }}
                }}
                "#
            ),
            &[],
        );
        let err = validate(&path, &ProviderRegistry::builtin())
            .expect_err(&format!("`{junk}` must fail to load"));
        let msg = format!("{err:?}");
        assert!(msg.contains("interval"), "tagged with the kind: {msg}");
        assert!(
            msg.contains(&format!("did you mean `{hinted}`")),
            "the hint names the real key: {msg}",
        );
    }
}
