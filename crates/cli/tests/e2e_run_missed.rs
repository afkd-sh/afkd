//! End-to-end **`run_missed`** test through the real `afkd` binary: the four time kinds,
//! `interval`, `daily`, `hourly` and `monthly`, each set to `run_missed true`, keep their
//! schedule across restarts of the daemon. An `interval` restores its countdown rather than
//! starting a fresh period, and a calendar kind makes up an instant that passed while afkd was
//! down exactly once, never again on a later start.
//!
//! Every start pins the civil clock with `AFKD_FAKE_NOW` at an instant hours from each
//! calendar target, and `every 1h` runs on the real clock, so nothing fires on its own: every
//! line a service logs is a make-up. Each start waits for a real arm signal, never a fixed
//! sleep: a service's `next_ms` in the attach snapshot.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::common::*;

/// The four services, one per time kind.
const NAMES: [&str; 4] = ["pulse", "nightly", "sweep", "ledger"];

/// The three calendar services, the ones that make up an instant.
const CALENDAR: [&str; 3] = ["nightly", "sweep", "ledger"];

/// The env of every start: a DST-free zone, and a civil now that never moves and is hours from
/// `18:00`, `:30` and the first of the month at `06:00`.
const ENV: [(&str, &str); 2] = [("TZ", "UTC0"), ("AFKD_FAKE_NOW", "2026-06-24T12:00:30Z")];

const MINUTE_MS: u64 = 60_000;

const CONFIG: &str = r#"import "afkd"
import "svc:daily"
import "svc:hourly"
import "svc:interval"
import "svc:monthly"

pulse :: service(interval) {
  every      1h
  run_missed true

  on_run proc(run: afkd.Run) {
    $ echo "ran ✓" >> pulse.log
  }
}

nightly :: service(daily) {
  at         "18:00"
  timezone   "UTC"
  run_missed true

  on_run proc(run: afkd.Run) {
    $ echo "ran ✓" >> nightly.log
  }
}

sweep :: service(hourly) {
  at         ":30"
  timezone   "UTC"
  run_missed true

  on_run proc(run: afkd.Run) {
    $ echo "ran ✓" >> sweep.log
  }
}

ledger :: service(monthly) {
  day        1
  at         "06:00"
  timezone   "UTC"
  run_missed true

  on_run proc(run: afkd.Run) {
    $ echo "ran ✓" >> ledger.log
  }
}
"#;

/// The real epoch-ms now, the clock `due.json` is written against.
fn real_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is past the epoch")
        .as_millis() as u64
}

/// Each service's `next_ms` in the attach snapshot a fresh client reads off the daemon at
/// `home`, as `hello`, `welcome`, `snapshot` go; `None` while no daemon accepts on the control
/// socket yet.
fn snapshot_next_ms(home: &Path) -> Option<BTreeMap<String, Option<u64>>> {
    let stream = std::os::unix::net::UnixStream::connect(socket_path(home)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("bound the read");
    let mut writer = stream.try_clone().expect("clone the socket for writing");
    let mut reader = BufReader::new(stream);
    writeln!(writer, r#"{{"afkd":"hello","proto":1}}"#).expect("send the hello");
    let mut next_frame = || {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).expect("read a frame") > 0,
            "the daemon hung up"
        );
        serde_json::from_str::<serde_json::Value>(line.trim()).expect("a frame is one JSON line")
    };
    assert_eq!(
        next_frame()["afkd"],
        "welcome",
        "the daemon answers the hello"
    );
    let snapshot = next_frame();
    assert_eq!(snapshot["meta"], "snapshot", "{snapshot}");
    let services = snapshot["services"]
        .as_array()
        .expect("the snapshot lists its services");
    Some(
        services
            .iter()
            .map(|s| {
                let name = s["name"].as_str().expect("a service has a name");
                (name.to_owned(), s["next_ms"].as_u64())
            })
            .collect(),
    )
}

/// Each start's arm signal: re-attaches every 50 ms until every one of `names` reports a
/// `next_ms`, and returns them. A calendar trigger reports one only on its first beat, after any
/// make-up run has finished, and a run in flight clears it, so a start that has armed has also
/// made up whatever it was going to. Each trigger journals its due instant before it reports the
/// countdown, so `due.json` is current once this returns. Panics with the last snapshot after
/// 15 s.
fn armed(home: &Path, names: &[&str]) -> BTreeMap<String, u64> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let last = snapshot_next_ms(home);
        if let Some(snapshot) = &last {
            let all: Option<BTreeMap<String, u64>> = names
                .iter()
                .map(|name| Some(((*name).to_owned(), (*snapshot.get(*name)?)?)))
                .collect();
            if let Some(all) = all {
                return all;
            }
        }
        assert!(
            Instant::now() < deadline,
            "{names:?} never all armed; last snapshot {last:?}; log=\n{}",
            std::fs::read_to_string(daemon_log(home)).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The due journal, `owner` → the epoch-ms instant it is next due; empty when there is no file.
fn due(home: &Path) -> BTreeMap<String, u64> {
    std::fs::read_to_string(state_dir(home).join("due.json"))
        .map_or_default(|body| serde_json::from_str(&body).expect("due.json is a map of epoch ms"))
}

/// How many times `name` has run: the lines of `<name>.log`, none when it was never written.
fn runs(home: &Path, name: &str) -> usize {
    std::fs::read_to_string(home.join(format!("{name}.log"))).map_or(0, |log| log.lines().count())
}

/// Interrupts `daemon` and asserts it drains clean.
fn drain(daemon: Daemon) {
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(15));
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The time kinds keep their schedule across a restart of afkd. Start 1, on a fresh home,
/// arms a fresh hour for `interval` and a future instant for each calendar kind, and makes up
/// nothing. Start 2 follows `due.json` rewritten as a stop of an hour or more would leave it,
/// `pulse` 20 minutes out and the others an hour past: `pulse` restores its remainder, a fresh
/// hour would read as 55 minutes or more, and each calendar kind makes up its instant once.
/// Start 3 seeds nothing, and makes up nothing again.
#[test]
fn the_time_kinds_keep_their_schedule_across_a_restart() {
    let dir = dir_with_config(CONFIG);
    let home = dir.path();

    // Start 1: a fresh home.
    let daemon = spawn_headless_with_env(home, &[], &ENV);
    let next = armed(home, &NAMES);
    assert!(
        (55 * MINUTE_MS..=60 * MINUTE_MS).contains(&next["pulse"]),
        "a fresh interval waits a whole period: {next:?}"
    );
    let now = real_now_ms();
    let records = due(home);
    for name in NAMES {
        assert!(
            records.get(name).is_some_and(|at| *at > now),
            "{name} has a future due instant: {records:?}"
        );
    }
    for name in NAMES {
        assert_eq!(runs(home, name), 0, "{name} ran with nothing missed");
    }
    drain(daemon);
    let records = due(home);
    for name in NAMES {
        assert!(
            records.contains_key(name),
            "{name}'s record survives the drain: {records:?}"
        );
    }

    // Down for a while: `pulse` due in 20 minutes, the rest an hour ago.
    let now = real_now_ms();
    let seeded: BTreeMap<&str, u64> = [
        ("pulse", now + 20 * MINUTE_MS),
        ("nightly", now - 60 * MINUTE_MS),
        ("sweep", now - 60 * MINUTE_MS),
        ("ledger", now - 60 * MINUTE_MS),
    ]
    .into();
    std::fs::write(
        state_dir(home).join("due.json"),
        serde_json::to_string_pretty(&seeded).expect("serialize the seeded journal"),
    )
    .expect("seed due.json");

    // Start 2: each calendar kind makes up its instant once, `pulse` restores its countdown.
    let daemon = spawn_headless_with_env(home, &[], &ENV);
    let next = armed(home, &NAMES);
    assert!(
        (18 * MINUTE_MS..=20 * MINUTE_MS).contains(&next["pulse"]),
        "the interval's countdown was restored, not reset: {next:?}"
    );
    let now = real_now_ms();
    let records = due(home);
    for name in CALENDAR {
        assert_eq!(
            runs(home, name),
            1,
            "{name} made up its missed instant once"
        );
        assert!(
            records.get(name).is_some_and(|at| *at > now),
            "{name}'s due instant moved from the past into the future: {records:?}"
        );
    }
    assert!(
        !home.join("pulse.log").exists(),
        "the interval had no period end to make up"
    );
    drain(daemon);

    // Start 3: nothing seeded, nothing made up again.
    let daemon = spawn_headless_with_env(home, &[], &ENV);
    let next = armed(home, &NAMES);
    for name in CALENDAR {
        assert_eq!(
            runs(home, name),
            1,
            "{name}'s missed instant was made up once, not again on a later start"
        );
    }
    assert!(
        next["pulse"] <= 20 * MINUTE_MS,
        "the interval's countdown was restored again: {next:?}"
    );
    assert!(!home.join("pulse.log").exists(), "the interval never ran");
    drain(daemon);
}
