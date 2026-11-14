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
//! .ok(_) => { … } … }`) makes every run past the first a no-op, so repeated writes are safe and
//! the observable artifact is stable no matter how many change events land. This keeps the e2e
//! deterministic rather than timing-sensitive (the pre-authorized fallback in the plan — demote to
//! a smoke-level "arms and drains" assertion — proved unnecessary).

use std::time::{Duration, Instant};

use crate::common::*;

/// A `watch` trigger runs when a file under a watched path is created/modified:
/// the guarded `on_run` writes `result.txt` and touches the marker. We drive
/// the change ourselves and wait on the marker, then drain cleanly on interrupt.
#[test]
fn watch_trigger_runs_when_a_watched_path_changes() {
    let dir = dir_with_config(
        r#"import "afkd"; import "service:fswatch"

worker :: service(fswatch) {
  paths    [ "watched" ]
  events   [ create, modify ]
  debounce 50ms

  on_run proc(run: afkd.Run, changes: list[str]) {
    match sh("test ! -f done.marker") {
      .ok(_) => {
        $ echo ran > result.txt
        $ touch done.marker
      }
      .err(_) => { }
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

    // Repeatedly touch a file under the watched path until the marker appears.
    // The guard makes every run idempotent, so over-writing is harmless and the
    // loop simply outlasts however long the watcher takes to arm.
    let marker = dir.path().join(DONE);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ran = false;
    let mut n = 0u32;
    while Instant::now() < deadline {
        n += 1;
        std::fs::write(watched.join("file.txt"), format!("change {n}\n"))
            .expect("write watched file");
        if wait_for(&marker, Duration::from_millis(300)) {
            ran = true;
            break;
        }
    }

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
