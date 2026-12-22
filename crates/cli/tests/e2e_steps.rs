//! An end-to-end **statement** test through the real binary for the sandbox crossing pinned
//! nowhere else at the process boundary (reference §12.6): a bare sandbox name inside a
//! package resolves to that package's own jail and confines the command.
//!
//! It drives a run with the sentinel-guard idiom from `common`, so its assertions are
//! invariant to how many times the interval runs.

use std::path::Path;

use crate::common::*;

/// The `label` of every node of `kind` the service's runs opened, read off their
/// `trace.jsonl` (ADR-0068), in path order.
///
/// A reference's trace label **is** the identity load resolved it to (`pkg.name`,
/// reference §12.7), so this is where a resolved sandbox name is observable —
/// without a real worker, and without depending on the statement succeeding.
/// `service` is the run-corpus segment, the service's own identity.
fn opened_labels(root: &Path, service: &str, kind: &str) -> Vec<String> {
    run_traces(root, service)
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|body| {
            body.lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|ev| ev["ev"] == "opened" && ev["kind"] == kind)
                .filter_map(|ev| ev["label"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A **bare** `jailed work_jail` inside a package's service resolves to that package's
/// jail at load, so the run-time registry — keyed on the qualified identity — finds
/// it, and the confined command runs.
///
/// Observed on the run's own `trace.jsonl` as well as on disk: the sandbox node's label
/// **is** the identity the scope was handed (`foo.jail`), and `ok.txt` is written from
/// inside the confined child. A second, unconfined service touches the sentinel, so the
/// observation does not depend on the confined statement succeeding. Gated (loud-skip) on
/// `bwrap` on `PATH`, and a preflight that a confined child can actually execute here.
// Proves that a package-local sandbox confines a command that runs.
#[test]
fn a_package_local_sandbox_resolves_to_its_packages_sandbox() {
    if !bwrap_available() {
        eprintln!("skipping: `bwrap` not on PATH (jailed needs a confiner)");
        return;
    }
    if !sandbox_confinement_usable() {
        eprintln!("skipping: confined runs cannot execute here (user namespaces denied?)");
        return;
    }

    let dir = dir_with_config(
        r#"import "afkd"; import "svc:interval"

import "foo"

ticker :: service(interval) {
  every 100ms

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );
    write_sibling(
        dir.path(),
        "foo/foo.afk",
        r#"import "afkd"; import "svc:interval"

work_jail :: jail {
  network    []
  read_write [ "/tmp" ]
  read_only  [ "/usr" ]
}

bosse :: service(interval) {
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {
    $ echo before
    jailed work_jail {
      $ echo OK > ok.txt
    }
  }
}
"#,
    );

    let out = run_observing(dir.path(), DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);

    let labels = opened_labels(dir.path(), "foo.bosse", "sandbox");
    assert!(
        !labels.is_empty(),
        "`foo.bosse` ran and opened its sandbox scope; stderr=\n{stderr}"
    );
    assert!(
        labels.iter().all(|l| l == "foo.work_jail"),
        "every sandbox node carries the package-qualified identity; got {labels:?}"
    );
    // A run-body fault is written to that run's `run.log`; only an `on_start`/`on_stop`
    // one is echoed to the console.
    let logs: String = run_logs(dir.path(), "foo.bosse")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    assert!(
        !logs.contains("unknown jail") && !stderr.contains("unknown jail"),
        "no run faulted on the reference; run.log=\n{logs}\nstderr=\n{stderr}"
    );
    assert_eq!(
        read_trimmed(dir.path(), "ok.txt"),
        "OK",
        "the confined command ran; run.log=\n{logs}"
    );
}
