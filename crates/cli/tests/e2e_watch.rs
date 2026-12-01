//! End-to-end **watch trigger** test: a `service(fswatch)` runs
//! its `on_run` when a watched path changes, producing observable side
//! effects — proven through the whole binary (config → watcher → supervisor →
//! interpreter → spawn), complementing the engine-seam `FakeFsWatch` tests.
//!
//! ## Beating watcher-arm timing
//!
//! The OS file watcher arms asynchronously after the service starts, so a single early write could
//! be missed. Instead of guessing a fixed arm delay, the test **repeatedly touches** the watched
//! path until the sentinel marker appears. The sentinel guard (`match sh("test ! -f done.marker") {
//! Ok(_) => { … } … }`) makes every run past the first a no-op, so repeated writes are safe and
//! the observable artifact is stable no matter how many change events land. This keeps the e2e
//! deterministic rather than timing-sensitive (the pre-authorized fallback in the plan — demote to
//! a smoke-level "arms and drains" assertion — proved unnecessary).

use std::path::Path;
use std::time::{Duration, Instant};

use crate::common::*;

/// Writes `file`, under a watched path, again and again until `marker` appears or ten seconds
/// pass, and says whether it appeared. The service's guard makes every run past the first a
/// no-op, so over-writing is harmless and the loop simply outlasts however long the watcher
/// takes to arm.
fn touch_until_marker(file: &Path, marker: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut n = 0u32;
    while Instant::now() < deadline {
        n += 1;
        std::fs::write(file, format!("change {n} ✓\n")).expect("write watched file");
        if wait_for(marker, Duration::from_millis(300)) {
            return true;
        }
    }
    false
}

/// A `watch` trigger runs when a file under a watched path is created/modified:
/// the guarded `on_run` writes `result.txt` and touches the marker. We drive
/// the change ourselves and wait on the marker, then drain cleanly on interrupt.
#[test]
fn watch_trigger_runs_when_a_watched_path_changes() {
    let dir = dir_with_config(
        r#"import "afkd"; import "svc:fswatch"

worker :: service(fswatch) {
  paths    [ "watched" ]
  events   [ Create, Modify ]
  debounce 50ms

  on_run proc(run: afkd.Run, changes: list[str]) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        $ echo ran > result.txt
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    // The watched root must exist when the watcher arms (the watcher refuses a
    // missing path); create it before spawning.
    let watched = dir.path().join("watched");
    std::fs::create_dir_all(&watched).expect("mk watched dir");

    let child = spawn_headless(dir.path(), &[]);

    let ran = touch_until_marker(&watched.join("file.txt"), &dir.path().join(DONE));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert!(
        ran,
        "the watch trigger never ran; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "ran");
}

/// A slot whose parameters leave out their types runs with what its kind passes (reference
/// §10.3): `afkd validate` takes `on_run proc(run, changes)`, and the daemon's run reads the
/// untyped `changes` as the kind's `list[str]` of changed paths, writing each into `seen.txt`,
/// and the untyped `run` as the run.
#[test]
fn an_untyped_watch_slot_reads_the_changes_its_kind_passes() {
    let dir = dir_with_config(
        r#"import "std:bool"; import "svc:fswatch"

worker :: service(fswatch) {
  paths    [ "watched" ]
  events   [ Create, Modify ]
  debounce 50ms

  on_run proc(run, changes) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        for c in changes {
          $ echo #{c} >> seen.txt
        }
        $ echo #{bool.to_str(run.id != "")} > result.txt
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#,
    );

    let validated = run_subcommand(dir.path(), "validate");
    let report = String::from_utf8_lossy(&validated.stdout).into_owned()
        + &String::from_utf8_lossy(&validated.stderr);
    assert_eq!(validated.status.code(), Some(0), "{report}");
    assert!(report.contains("valid"), "{report}");

    let watched = dir.path().join("watched");
    std::fs::create_dir_all(&watched).expect("mk watched dir");
    let child = spawn_headless(dir.path(), &[]);

    let ran = touch_until_marker(&watched.join("ノート.txt"), &dir.path().join(DONE));

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert!(
        ran,
        "the watch trigger never ran; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "true");
    let seen = read_trimmed(dir.path(), "seen.txt");
    assert!(
        seen.lines().any(|path| path.ends_with("ノート.txt")),
        "the run's changes named no ノート.txt: {seen:?}"
    );
}
