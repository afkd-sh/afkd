//! End-to-end **watch trigger** test: a service armed with `trigger fswatch` fires
//! its `on_trigger` when a watched path changes, producing observable side
//! effects — proven through the whole binary (config → watcher → supervisor →
//! interpreter → spawn), complementing the engine-seam `FakeFsWatch` tests.
//!
//! ## Beating watcher-arm timing
//!
//! The OS file watcher arms asynchronously after the service starts, so a single
//! early write could be missed. Instead of guessing a fixed arm delay, the test
//! **repeatedly touches** the watched path until the sentinel marker appears.
//! The sentinel guard (`if run_cmd "test ! -f done.marker" { … }`) makes every fire past
//! the first a no-op, so repeated writes are safe and the observable artifact is
//! stable no matter how many change events land. This keeps the e2e deterministic
//! rather than timing-sensitive (the pre-authorized fallback in the plan — demote
//! to a smoke-level "arms and drains" assertion — proved unnecessary).

mod common;

use std::time::{Duration, Instant};

use common::*;

/// A `watch` trigger fires when a file under a watched path is created/modified:
/// the guarded `on_trigger` writes `result.txt` and touches the marker. We drive
/// the change ourselves and wait on the marker, then drain cleanly on interrupt.
#[test]
fn watch_trigger_fires_when_a_watched_path_changes() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger fswatch {
            paths    "watched"
            events   create modify
            debounce 50ms
          }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo fired > result.txt"
              run_cmd "touch done.marker"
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
    // The guard makes every fire idempotent, so over-writing is harmless and the
    // loop simply outlasts however long the watcher takes to arm.
    let marker = dir.path().join(DONE);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fired = false;
    let mut n = 0u32;
    while Instant::now() < deadline {
        n += 1;
        std::fs::write(watched.join("file.txt"), format!("change {n}\n"))
            .expect("write watched file");
        if wait_for(&marker, Duration::from_millis(300)) {
            fired = true;
            break;
        }
    }

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert!(
        fired,
        "the watch trigger never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "fired");
}

/// A `watch` trigger fires on a **modify** of a pre-existing file when its event
/// set is `modify` alone: the initial content is seeded before the watcher arms,
/// then repeatedly rewritten until the marker appears.
#[test]
fn watch_trigger_fires_on_modify_of_an_existing_file() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger fswatch {
            paths    "watched"
            events   modify
            debounce 50ms
          }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "echo modified > result.txt"
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let watched = dir.path().join("watched");
    std::fs::create_dir_all(&watched).expect("mk watched dir");
    let file = watched.join("tracked.txt");
    std::fs::write(&file, "initial\n").expect("seed watched file");

    let child = spawn_headless(dir.path(), &[]);

    let marker = dir.path().join(DONE);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fired = false;
    let mut n = 0u32;
    while Instant::now() < deadline {
        n += 1;
        std::fs::write(&file, format!("rewrite {n}\n")).expect("modify watched file");
        if wait_for(&marker, Duration::from_millis(300)) {
            fired = true;
            break;
        }
    }

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert!(
        fired,
        "the modify watch never fired; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    assert_eq!(read_trimmed(dir.path(), "result.txt"), "modified");
}

/// A change **outside** the watched path set does not fire the service: the
/// watcher is scoped to `watched/`, so writing a sibling file elsewhere in the
/// service root produces no event and the marker never appears within a bounded
/// window. Proven by the sentinel's *absence*, then a clean drain on interrupt.
#[test]
fn watch_trigger_ignores_changes_outside_the_watched_paths() {
    let dir = dir_with_config(
        r#"
        service worker {
          trigger fswatch {
            paths    "watched"
            events   create modify
            debounce 50ms
          }
          on_trigger {
            if run_cmd "test ! -f done.marker" {
              run_cmd "touch done.marker"
            }
          }
        }
        "#,
    );

    let watched = dir.path().join("watched");
    std::fs::create_dir_all(&watched).expect("mk watched dir");
    // A sibling directory that is NOT part of the watched set.
    let outside = dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("mk outside dir");

    let child = spawn_headless(dir.path(), &[]);

    // Give the watcher time to arm, then repeatedly change a file *outside* the
    // watched root through a bounded window and assert the marker never appears.
    let marker = dir.path().join(DONE);
    let deadline = Instant::now() + Duration::from_millis(1200);
    let mut n = 0u32;
    while Instant::now() < deadline {
        n += 1;
        std::fs::write(outside.join("noise.txt"), format!("noise {n}\n"))
            .expect("write outside file");
        std::thread::sleep(Duration::from_millis(50));
    }
    let fired = marker.exists();

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));

    assert!(
        !fired,
        "a change outside the watched path set must not fire; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
}
