//! The `afkd status` report: the render of the status document a daemon writes to
//! `status.json` and serves over its wire, so a local report and one read off another
//! daemon print through one renderer. Times are epoch milliseconds, so the reader computes
//! relative ages with no zone handling.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch: the one wall-clock read the snapshot needs.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The config path a status document names: the file the daemon that wrote it started on.
/// `None` for a garbled document or one without the field.
#[must_use]
pub fn config_path(snapshot: &str) -> Option<PathBuf> {
    let value = serde_json::from_str::<serde_json::Value>(snapshot).ok()?;
    value["config_path"].as_str().map(PathBuf::from)
}

/// The `afkd status` rendering: the header and one line per service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusReport {
    /// The lines to print, header first.
    pub lines: Vec<String>,
    /// Whether a daemon is currently running (the run-lock is held).
    pub running: bool,
}

/// Renders a [`StatusReport`] from the status JSON and the live pid, `now_ms` injected. Never
/// fails: a missing or garbled file still yields a truthful report. A remote `endpoint`
/// prefixes the header, so nothing is silent about which daemon reported.
#[must_use]
pub fn render_status(
    snapshot: Option<&str>,
    running_pid: Option<u32>,
    now_ms: u64,
    endpoint: Option<&str>,
) -> StatusReport {
    let running = running_pid.is_some();
    let value = snapshot.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
    let who = endpoint.map_or_else(|| "afkd".to_owned(), |e| format!("afkd@{e}"));

    let mut lines = Vec::new();
    match (&value, running_pid) {
        (Some(v), Some(pid)) => {
            let up = now_ms.saturating_sub(v["started_ms"].as_u64().unwrap_or(now_ms));
            lines.push(format!(
                "{who}: running (pid {pid}, up {})",
                human_duration(up)
            ));
        }
        (Some(v), None) => {
            let ago = now_ms.saturating_sub(v["updated_ms"].as_u64().unwrap_or(now_ms));
            lines.push(format!(
                "{who}: not running (last seen {} ago)",
                human_duration(ago)
            ));
        }
        (None, Some(pid)) => lines.push(format!(
            "{who}: running (pid {pid}); no status snapshot yet"
        )),
        (None, None) => lines.push(format!("{who}: not running")),
    }

    if let Some(v) = &value {
        if let Some(services) = v["services"].as_array() {
            // Tokens and cost summed across services, as the dashboard header folds them. The
            // cost folds from `0.0`: `f64`'s `Sum` starts from `-0.0`, which an empty `services`
            // would print as `$-0.00`.
            let tokens: u64 = services
                .iter()
                .map(|s| s["tokens"].as_u64().unwrap_or(0))
                .sum();
            let cost = services
                .iter()
                .map(|s| s["cost"].as_f64().unwrap_or(0.0))
                .fold(0.0, |total, cost| total + cost);
            let _ = write!(lines[0], " · {tokens} tok · ${cost:.2}");

            for s in services {
                lines.push(render_service_line(s, running, now_ms));
            }
        }
    }

    StatusReport { lines, running }
}

/// Returns how long a busy service's run in flight has gone at `now_ms`, the figure `afkd top`'s
/// Busy badge shows. `None` when the service is not busy, has no run clock, or the daemon is not
/// `running`, since a dead daemon's clock does not tick.
#[must_use]
pub fn current_run_ms(s: &serde_json::Value, running: bool, now_ms: u64) -> Option<u64> {
    if !running || s["state"] != "busy" {
        return None;
    }
    s["run_started_ms"]
        .as_u64()
        .map(|since| now_ms.saturating_sub(since))
}

/// One aligned status line. `running` gates a run's live tail, so a dead daemon's clock does
/// not keep ticking. A busy service follows its total run time with its run in flight.
fn render_service_line(s: &serde_json::Value, running: bool, now_ms: u64) -> String {
    let name = s["name"].as_str().unwrap_or("?");
    let state = s["state"].as_str().unwrap_or("?");
    let runs = s["runs"].as_u64().unwrap_or(0);
    let failures = s["failures"].as_u64().unwrap_or(0);
    let cost = s["cost"].as_f64().unwrap_or(0.0);

    let busy_ms = s["busy_ms"].as_u64().unwrap_or(0);
    let tail = match (running, s["run_started_ms"].as_u64()) {
        (true, Some(since)) => now_ms.saturating_sub(since),
        _ => 0,
    };
    let total_run = busy_ms + tail;

    let mut line = format!("  {name:<20} {state:<9} runs {runs}  fail {failures}");
    // Runs a plugin parked count apart, and print only once there is one.
    let parked = s["parked"].as_u64().unwrap_or(0);
    if parked > 0 {
        let _ = write!(line, "  parked {parked}");
    }
    if total_run > 0 {
        let _ = write!(line, "  run {}", human_duration(total_run));
        if let Some(current) = current_run_ms(s, running, now_ms) {
            let _ = write!(line, "  this run {}", human_duration(current));
        }
    }
    if cost > 0.0 {
        let _ = write!(line, "  ${cost:.2}");
    }
    // Busy shows its step, queued its lane, idle the time since its last run.
    if matches!(state, "busy" | "queued") {
        if let Some(crumb) = s["breadcrumb"].as_str() {
            let _ = write!(line, "  [{crumb}]");
        }
    } else if let Some(lf) = s["last_run"].as_object() {
        let ago = now_ms.saturating_sub(
            lf.get("at_ms")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(now_ms),
        );
        let outcome = lf.get("outcome").and_then(|v| v.as_str()).unwrap_or("");
        let _ = write!(line, "  last {outcome} {} ago", human_duration(ago));
    }
    // A reload changed it mid-run: it restarts on the new config once the run ends.
    if s["restart_after_run"].as_bool() == Some(true) {
        line.push_str("  restarts on its new config after this run");
    }
    line
}

/// A compact human duration: `2h14m`, `3m08s`, `12s`, `450ms`. Shared with [`crate::runs`].
#[must_use]
pub fn human_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs == 0 {
        return format!("{ms}ms");
    }
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_body_shows_the_aggregate_usage_and_the_live_run_time() {
        // The header sums every service's usage. A busy service mid-run shows its 5s of
        // completed runs plus the live tail of a run started at 1000, observed at 11000 (10s
        // in flight), then that run in flight alone; with the daemon gone the dead run's
        // clock is frozen — completed time only, and no run in flight. Never-run services
        // stay calm: no `run` token on their lines.
        let snapshot = r#"{"pid":7,"config_path":"c","started_ms":0,"updated_ms":11000,
            "services":[
              {"name":"a","state":"idle","runs":0,"failures":0,"errors":0,
               "breadcrumb":null,"last_error":null,"last_run":null,
               "tokens":100,"turns":0,"cost":1.20,"busy_ms":0,"run_started_ms":null},
              {"name":"b","state":"idle","runs":0,"failures":0,"errors":0,
               "breadcrumb":null,"last_error":null,"last_run":null,
               "tokens":400,"turns":0,"cost":0.55,"busy_ms":0,"run_started_ms":null},
              {"name":"s","state":"busy","runs":2,"failures":0,"errors":0,
               "breadcrumb":null,"last_error":null,"last_run":null,
               "tokens":0,"turns":0,"cost":0.0,"busy_ms":5000,"run_started_ms":1000}]}"#;
        for (pid, run, this_run) in [
            (Some(7), "run 15s  this run 10s", true),
            (None, "run 5s", false),
        ] {
            let report = render_status(Some(snapshot), pid, 11_000, None);
            assert!(
                report.lines[0].ends_with(" · 500 tok · $1.75"),
                "{:?}",
                report.lines
            );
            assert!(!report.lines[1].contains("run "), "{:?}", report.lines);
            assert!(!report.lines[2].contains("run "), "{:?}", report.lines);
            assert!(report.lines[3].contains(run), "{pid:?}: {:?}", report.lines);
            assert_eq!(
                report.lines[3].contains("this run"),
                this_run,
                "{pid:?}: {:?}",
                report.lines
            );
        }
    }

    #[test]
    fn a_line_counts_parked_runs_apart_and_prints_none_at_zero() {
        const NOW: u64 = 1_800_000_000_000;
        let doc = serde_json::json!({
            "pid": 4123, "config_path": "/h/.config/afkd/afkd.conf",
            "started_ms": NOW - 60_000, "updated_ms": NOW,
            "services": [
                {"name": "planner", "state": "idle", "runs": 1, "failures": 0, "parked": 1,
                 "breadcrumb": null,
                 "last_run": {"at_ms": NOW - 8_000, "outcome": "parked"},
                 "tokens": 0, "cost": 0.0, "busy_ms": 12_000, "run_started_ms": null},
                {"name": "builder", "state": "idle", "runs": 1, "failures": 0, "parked": 0,
                 "breadcrumb": null,
                 "last_run": {"at_ms": NOW - 8_000, "outcome": "ok"},
                 "tokens": 0, "cost": 0.0, "busy_ms": 12_000, "run_started_ms": null}
            ]
        });
        let report = render_status(Some(&doc.to_string()), Some(4123), NOW, None);
        assert_eq!(
            report.lines[1..],
            [
                "  planner              idle      runs 1  fail 0  parked 1  run 12s  \
                 last parked 8s ago",
                "  builder              idle      runs 1  fail 0  run 12s  last ok 8s ago",
            ]
        );
    }

    #[test]
    fn a_busy_line_prints_its_run_in_flight_after_the_total_and_no_other_state_does() {
        // One realistic document, observed with the daemon running. A busy service that has
        // run before follows its total with its run in flight, which is smaller; a first run's
        // two figures agree. An idle or stopped service, a mid-run lane wait (its total still
        // counts the tail) and a busy entry with no run clock print no run in flight.
        const NOW: u64 = 1_800_000_000_000;
        const H: u64 = 3_600_000;
        const M: u64 = 60_000;
        let doc = serde_json::json!({
            "pid": 4123, "config_path": "/h/.config/afkd/afkd.conf",
            "started_ms": NOW - 6 * H - 35 * M, "updated_ms": NOW,
            "services": [
                {"name": "lunchbox.develop", "state": "busy", "runs": 37, "failures": 0,
                 "breadcrumb": "claim card · München", "last_run": null, "tokens": 0,
                 "cost": 3.10, "busy_ms": H + 8 * M, "run_started_ms": NOW - 5 * H},
                {"name": "noodles.discuss", "state": "busy", "runs": 0, "failures": 0,
                 "breadcrumb": null, "last_run": null, "tokens": 0, "cost": 0.0,
                 "busy_ms": 0, "run_started_ms": NOW - 41 * M - 3_000},
                {"name": "older.chore", "state": "idle", "runs": 4, "failures": 1,
                 "breadcrumb": null, "last_run": {"at_ms": NOW - 8_000, "outcome": "ok"},
                 "tokens": 0, "cost": 0.0, "busy_ms": 6 * M + 12_000, "run_started_ms": null},
                {"name": "lun.blocker", "state": "queued", "runs": 2, "failures": 0,
                 "breadcrumb": "queue ops.heavy", "last_run": null, "tokens": 0, "cost": 0.0,
                 "busy_ms": 30_000, "run_started_ms": NOW - 2 * M},
                {"name": "reindexer", "state": "stopped", "runs": 9, "failures": 2,
                 "breadcrumb": null, "last_run": null, "tokens": 0, "cost": 0.0,
                 "busy_ms": 3 * M + 4_000, "run_started_ms": null},
                {"name": "stray", "state": "busy", "runs": 1, "failures": 0,
                 "breadcrumb": null, "last_run": null, "tokens": 0, "cost": 0.0,
                 "busy_ms": 12_000, "run_started_ms": null}
            ]
        });
        let report = render_status(Some(&doc.to_string()), Some(4123), NOW, None);
        assert_eq!(
            report.lines[1..],
            [
                "  lunchbox.develop     busy      runs 37  fail 0  run 6h08m  this run 5h00m  \
                 $3.10  [claim card · München]",
                "  noodles.discuss      busy      runs 0  fail 0  run 41m03s  this run 41m03s",
                "  older.chore          idle      runs 4  fail 1  run 6m12s  last ok 8s ago",
                "  lun.blocker          queued    runs 2  fail 0  run 2m30s  [queue ops.heavy]",
                "  reindexer            stopped   runs 9  fail 2  run 3m04s",
                "  stray                busy      runs 1  fail 0  run 12s",
            ]
        );

        let services = doc["services"].as_array().expect("services");
        assert_eq!(current_run_ms(&services[0], true, NOW), Some(5 * H));
        assert_eq!(current_run_ms(&services[0], false, NOW), None);
        assert_eq!(current_run_ms(&services[2], true, NOW), None);
    }

    #[test]
    fn every_header_arm_reads_its_state_and_names_a_remote_endpoint() {
        // Each of the four header arms formats its own line: a snapshot with a live pid
        // (its uptime), one without (when it was last seen), and both no-snapshot arms. A
        // snapshot appends the run-wide usage. ADR-0079 §2b: a report read off another
        // daemon's wire says whose it is, in the header and nowhere else, so the remote
        // header is the local one with the endpoint inserted — a missed arm would silently
        // report as the local daemon. Over an empty `services` the usage reads
        // `0 tok · $0.00`, not `$-0.00`.
        let running = r#"{"pid":4123,"config_path":"/h/.config/afkd/afkd.conf",
            "started_ms":1000,"updated_ms":5000,
            "services":[{"name":"stlkr2","state":"busy","runs":12,"failures":1,"errors":0,
              "breadcrumb":"run_agent","last_error":null,"last_run":null,
              "tokens":0,"turns":0,"cost":18.4}]}"#;
        let stopped = r#"{"pid":9,"config_path":"c","started_ms":0,"updated_ms":1000,
            "services":[{"name":"noodles.discuss","state":"idle","runs":3,"failures":1,
              "errors":0,"breadcrumb":null,"last_error":null,"last_run":null,
              "tokens":2048,"turns":4,"cost":0.92}]}"#;
        let empty = r#"{"pid":9,"config_path":"c","started_ms":0,"updated_ms":1000,"services":[]}"#;
        let endpoint = "orion:8788";
        for (snapshot, pid, now, header) in [
            (
                Some(running),
                Some(4123),
                1000 + 2 * 3600 * 1000,
                "afkd: running (pid 4123, up 2h00m) · 0 tok · $18.40",
            ),
            (
                Some(stopped),
                None,
                61_000,
                "afkd: not running (last seen 1m00s ago) · 2048 tok · $0.92",
            ),
            (
                Some(empty),
                None,
                61_000,
                "afkd: not running (last seen 1m00s ago) · 0 tok · $0.00",
            ),
            (
                None,
                Some(8123),
                61_000,
                "afkd: running (pid 8123); no status snapshot yet",
            ),
            (None, None, 61_000, "afkd: not running"),
        ] {
            let local = render_status(snapshot, pid, now, None);
            assert_eq!(local.lines[0], header);
            assert_eq!(local.running, pid.is_some(), "{header}");
            let remote = render_status(snapshot, pid, now, Some(endpoint));
            assert_eq!(
                remote.lines,
                [header.replacen("afkd:", &format!("afkd@{endpoint}:"), 1)]
                    .into_iter()
                    .chain(local.lines[1..].iter().cloned())
                    .collect::<Vec<_>>(),
            );
        }
        let line = &render_status(Some(running), Some(4123), 5000, None).lines[1];
        for needle in ["stlkr2", "busy", "[run_agent]", "$18.40"] {
            assert!(line.contains(needle), "{needle}: {line}");
        }
    }

    #[test]
    fn a_service_a_reload_changed_mid_run_says_it_restarts_after_this_run() {
        // The suffix follows everything else on the line, and an entry without the flag, as a
        // daemon before it writes, prints none.
        const NOW: u64 = 1_800_000_000_000;
        let doc = serde_json::json!({
            "pid": 4123, "config_path": "c", "started_ms": NOW - 60_000, "updated_ms": NOW,
            "services": [
                {"name": "lunchbox.develop", "state": "busy", "runs": 3, "failures": 0,
                 "breadcrumb": "claim card · München", "last_run": null, "tokens": 0,
                 "cost": 0.0, "busy_ms": 0, "run_started_ms": NOW - 12_000,
                 "restart_after_run": true},
                {"name": "older.chore", "state": "idle", "runs": 0, "failures": 0,
                 "breadcrumb": null, "last_run": null, "tokens": 0, "cost": 0.0,
                 "busy_ms": 0, "run_started_ms": null, "restart_after_run": false},
                {"name": "reindexer", "state": "idle", "runs": 0, "failures": 0,
                 "breadcrumb": null, "last_run": null, "tokens": 0, "cost": 0.0,
                 "busy_ms": 0, "run_started_ms": null}
            ]
        });
        let report = render_status(Some(&doc.to_string()), Some(4123), NOW, None);
        assert_eq!(
            report.lines[1..],
            [
                "  lunchbox.develop     busy      runs 3  fail 0  run 12s  this run 12s  \
                 [claim card · München]  restarts on its new config after this run",
                "  older.chore          idle      runs 0  fail 0",
                "  reindexer            idle      runs 0  fail 0",
            ]
        );
    }

    #[test]
    fn the_config_path_is_read_off_the_document_or_is_none() {
        let snapshot = r#"{"pid":4123,"config_path":"/home/ゆき/.config/afkd/daemon.afk",
            "started_ms":0,"updated_ms":1000,"services":[]}"#;
        assert_eq!(
            config_path(snapshot),
            Some(PathBuf::from("/home/ゆき/.config/afkd/daemon.afk"))
        );
        for garbled in ["", "{", r#"{"pid":9}"#, r#"{"config_path":7}"#] {
            assert_eq!(config_path(garbled), None, "{garbled}");
        }
    }
}
