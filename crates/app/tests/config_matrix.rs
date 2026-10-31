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

#![allow(
    clippy::match_wildcard_for_single_variants,
    reason = "cleared by the next change"
)]

use std::path::Path;

use afkd_app::{load, plan_run, service_plan, validate, ProviderRegistry, RunPlan};

/// Writes `main` as `daemon.afkd` (plus any `(relative path, body)` package files) into a
/// fresh tempdir and returns the dir handle and the path to the entry file. A package file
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

/// Loads `main` (+ siblings) and collects its service plan.
fn plan_of(main: &str, siblings: &[(&str, &str)]) -> Vec<afkd_app::ServiceDescription> {
    let (_dir, path) = config_dir(main, siblings);
    let config = load(&path, &ProviderRegistry::builtin()).expect("config loads");
    service_plan(&config).collect()
}

#[test]
fn a_realistic_config_validates_and_plans_every_service_in_order() {
    // A realistic inbound + clock + watch mix — a sandboxed webhook, every clock kind, a
    // file watcher, and a service with no `work_dir` — validates and plans each service in
    // the order written, each on its own kind and working location. A service with no
    // `work_dir` still plans: its working location is the default (the process CWD), a
    // concrete path, never a hard error.
    let (_dir, path) = config_dir(
        r#"import "core"; import "core:daily"; import "core:fswatch"; import "core:hourly"
import "core:interval"; import "core:webhook"

locked :: sandbox {
  network   off
  read_only [ "/etc/ssl", "/repo" ]
}

doorbell :: service(webhook) {
  secret "a-long-enough-webhook-id-000000000"; listen "127.0.0.1:8789"
  work_dir "/repo"
  sandbox  locked
  on_run proc(run: core.Run, request: webhook.Request) {
    $ true
  }
}

ticker :: service(interval) {
  every 5s
  work_dir "/a"
  on_run proc(run: core.Run) {
    $ true
  }
}

by_daily :: service(daily) {
  at  [ "09:00" ]
  day [ sat, sun ]
  work_dir "/b"
  on_run proc(run: core.Run) {
    $ true
  }
}

by_hourly :: service(hourly) {
  at [ ":15" ]
  work_dir "/c"
  on_run proc(run: core.Run) {
    $ true
  }
}

watcher :: service(fswatch) {
  paths [ "src" ]; events [ create, modify, delete ]
  work_dir "/repo"
  on_run proc(run: core.Run, changes: list[string]) {
    $ true
  }
}

rootless :: service(interval) {
  every 1s
  on_run proc(run: core.Run) {
    $ true
  }
}
"#,
        &[],
    );
    let registry = ProviderRegistry::builtin();
    assert!(
        validate(&path, &registry).is_ok(),
        "{:?}",
        validate(&path, &registry)
    );
    let config = load(&path, &registry).expect("config loads");
    let plan: Vec<_> = service_plan(&config).collect();
    let planned: Vec<(&str, &str)> = plan
        .iter()
        .map(|s| (s.name.as_str(), s.trigger_kind.as_str()))
        .collect();
    assert_eq!(
        planned,
        [
            ("doorbell", "webhook"),
            ("ticker", "interval"),
            ("by_daily", "daily"),
            ("by_hourly", "hourly"),
            ("watcher", "fswatch"),
            ("rootless", "interval"),
        ]
    );
    for (service, root) in plan[..5].iter().zip(["/repo", "/a", "/b", "/c", "/repo"]) {
        assert_eq!(
            service.working_location,
            Path::new(root),
            "{}",
            service.name
        );
    }
    assert!(
        !plan[5].working_location.as_os_str().is_empty(),
        "a rootless service still has a concrete working location"
    );
}

#[test]
fn an_imported_package_is_spliced_into_the_plan() {
    let plan = plan_of(
        r#"import "core"; import "core:interval"

import "extra"

main_svc :: service(interval) {
  every 1s
  on_run proc(run: core.Run) {
    $ true
  }
}
"#,
        &[(
            "extra/extra.afkd",
            r#"import "core"; import "core:interval"

included_svc :: service(interval) {
  every 2s
  work_dir "/inc"
  on_run proc(run: core.Run) {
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
fn plan_run_describes_every_service_and_refuses_a_proc_only_config() {
    let (_dir, path) = config_dir("\n\nw :: proc() {\n  $ true\n}\n", &[]);
    let config = load(&path, &ProviderRegistry::builtin()).expect("loads");
    assert_eq!(
        plan_run(&config),
        RunPlan::NoService,
        "a config with no service is not runnable"
    );

    let (_dir, path) = config_dir(
        r#"import "core"; import "core:interval"

one :: service(interval) {
  every 1s
  on_run proc(run: core.Run) {
    $ true
  }
}

two :: service(interval) {
  every 1s
  on_run proc(run: core.Run) {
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
