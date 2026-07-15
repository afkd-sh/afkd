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

use afkd_app::{load, plan_run, service_plan, validate, RunPlan};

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
          root "/a"
          trigger interval { every 5s }
          on_trigger { run_cmd "true" }
        }
        service issues {
          root "/b"
          trigger gitea {
            base_url "https://gitea.example.com"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
          }
          on_trigger { run_cmd "true" }
        }
        service watcher {
          root "/c"
          trigger fswatch { paths "src" events modify }
          on_trigger { run_cmd "true" }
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
          on_trigger { run_cmd "true" }
        }
        include "extra.conf"
        "#,
        &[(
            "extra.conf",
            r#"
            service included_svc {
              root "/inc"
              trigger interval { every 2s }
              on_trigger { run_cmd "true" }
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
                service a { trigger interval { every 1s } on_trigger { run_cmd "true" } }
                include "b.conf"
                "#,
            ),
            (
                "b.conf",
                r#"service b { trigger interval { every 1s } on_trigger { run_cmd "true" } }"#,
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
        service one { trigger interval { every 1s } on_trigger { run_cmd "true" } }
        service two { trigger interval { every 1s } on_trigger { run_cmd "true" } }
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
          root "/repo"
          trigger gitea {
            base_url "https://gitea.example.com"
            repo "acme/widgets"
            token "PAT"
            source_label "afkd/ready"
            on_claim { assign_me; label_add "afkd/claimed" }
            on_done { close }
          }
          on_trigger {
            in_sandbox locked { run_cmd "true" }
          }
        }
        service nightly {
          trigger interval { every 1h }
          on_trigger { run_cmd "true" }
        }
        service watcher {
          root "/repo"
          trigger fswatch { paths "src" events create modify }
          on_trigger { run_cmd "true" }
        }
        "#,
        &[],
    );

    assert!(
        validate(&path).is_ok(),
        "a realistic multi-service mix validates: {:?}",
        validate(&path)
    );
}

#[test]
fn validate_rejects_an_unknown_vendor_setting_tagged_with_the_kind() {
    let (_dir, path) = config_dir(
        r#"
        service s {
          root "/r"
          trigger gitea { repo "a/b" bogus "x" }
          on_trigger { run_cmd "true" }
        }
        "#,
        &[],
    );

    let err = validate(&path).expect_err("an unknown gitea setting fails validation");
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
        r#"service rootless { trigger interval { every 1s } on_trigger { run_cmd "true" } }"#,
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
        service by_interval { trigger interval { every 30s } on_trigger { run_cmd "true" } }
        service by_daily    { trigger daily { at "09:00" } on_trigger { run_cmd "true" } }
        service by_hourly   { trigger hourly { at 15 } on_trigger { run_cmd "true" } }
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
