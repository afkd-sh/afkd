//! End to end through the real daemon: a service's `net.http_get` calls (reference §14.17)
//! under jails whose network lists name the loopback server's port or not. Where a list
//! does not name it nothing reaches the server and the call's error names the jail; where
//! it does, and outside any jail, the request is answered. Each call is an `http` node of
//! the run's `trace.jsonl`.
//!
//! Gated on a host that confines (`bwrap` and usable unprivileged user namespaces): every
//! jailed block here runs in a confined `afkd jail-eval` process (ADR-0086), which a host
//! without them cannot start, so its whole block fails closed. The call's list is checked
//! first, naming the jail that refuses, and a call that passes is then sent from the jail's own
//! process. The always-on proof of the network rule is `afkd_system::http`'s adapter tests and
//! the run case `conformance/run/http_goes_only_where_the_jail_lists`.

use crate::common::loopback::Loopback;
use crate::common::*;

/// The proxy settings the daemon runs under: none for the loopback, whatever the host's
/// environment names.
const NO_PROXY: [(&str, &str); 2] = [("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")];

/// What the loopback answers `GET /ping` with.
const PONG: &str = "{\"ok\":\"日本 ✓\"}";

/// What proves the network rule where this file skips.
const ALWAYS_ON: &str = "The always-on proof is afkd_system::http's adapter tests and \
                         conformance/run/http_goes_only_where_the_jail_lists.";

/// Whether this host confines, which a jailed block needs to start its process, and whether a
/// jailed block with a network list starts here, which it does not inside another jail with
/// one, as a build in an afkd jail is; skips loudly when either fails.
fn confines() -> bool {
    if !sandbox_confinement_usable() {
        eprintln!(
            "SKIP e2e_http: `bwrap` and unprivileged user namespaces are not usable here, so \
             no jailed block can start its process. {ALWAYS_ON}"
        );
        return false;
    }
    if !listed_jail_starts() {
        eprintln!(
            "SKIP e2e_http: a jailed block with a network list does not start here, as inside \
             another jail with one. {ALWAYS_ON}"
        );
        return false;
    }
    true
}

/// Whether the daemon starts a jailed block whose jail has a network list, which a bare
/// `afkd jail-net` cannot tell: inside an afkd jail it nests on the outer jail's control
/// socket, where the daemon's own launch is refused.
fn listed_jail_starts() -> bool {
    let dir = dir_with_config("");
    let home = dir.path().display().to_string();
    let config = r#"import "afkd"; import "svc:interval"

listed :: jail {
  network "localhost:1"
}

worker :: service(interval) {
  every    100ms
  work_dir "{home}"

  on_run proc(run: afkd.Run) {
    match sh("test ! -f done.marker") {
      Ok(_) => {
        _ = jailed listed {
          "ran"
        }
        $ touch done.marker
      }
      Err(_) => { }
    }
  }
}
"#
    .replace("{home}", &home);
    std::fs::write(daemon_afk(dir.path()), config).expect("write the probe config");
    let child = spawn_headless(dir.path(), &[]);
    let started = wait_for(&dir.path().join(DONE), std::time::Duration::from_secs(10));
    signal_child(&child, libc::SIGINT);
    let _ = wait_or_kill(child, std::time::Duration::from_secs(10));
    started
}

#[test]
fn an_http_call_sends_only_where_the_jail_network_lets_it() {
    if !confines() {
        return;
    }
    let server = Loopback::builder().route("GET", "/ping", 200, PONG).start();
    let url = format!("{}/ping", server.base_url());
    let dir = dir_with_config(&format!(
        r##"import "afkd"; import "svc:interval"; import "std:fs"; import "std:int"; import "std:net"

URL :: "{url}"

off_box :: jail {{
  network []
}}

other_port :: jail {{
  network "localhost:1"
}}

local :: jail {{
  network "localhost:*"
}}

ping :: proc() -> str {{
  match net.http_get(URL, headers={{ accept: "application/json" }}) {{
    Ok(resp) => return "#{{int.to_str(resp.status)}}|#{{resp.body}}"
    Err(err) => return "Err|#{{err.message}}"
  }}
}}

caller :: service(interval) {{
  every     100ms
  keep_runs Always

  on_run proc(run: afkd.Run) {{
    match sh("test -f done.marker") {{
      Ok(_) => {{ }}
      Err(_) => {{
        refused := jailed off_box {{
          ping()
        }}
        wrong_port := jailed other_port {{
          ping()
        }}
        reached := jailed local {{
          ping()
        }}
        lines: list[str] = [ refused, wrong_port, reached, ping() ]
        mut out := ""
        for line in lines {{
          out = "#{{out}}#{{line}}\n"
        }}
        _ = fs.write_file("http.out", out)
        $ touch done.marker
      }}
    }}
  }}
}}
"##
    ));

    let out = run_observing_with_env(dir.path(), &NO_PROXY, DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    let written = std::fs::read_to_string(dir.path().join("http.out")).expect("read http.out");
    let host = server.base_url().trim_start_matches("http://").to_owned();
    assert_eq!(
        written.lines().collect::<Vec<_>>(),
        [
            format!("Err|not sent: jail \"off_box\" does not list {host}"),
            format!("Err|not sent: jail \"other_port\" does not list {host}"),
            format!("200|{PONG}"),
            format!("200|{PONG}"),
        ],
        "stderr=\n{stderr}"
    );
    let seen: Vec<(String, String)> = server
        .captured()
        .into_iter()
        .map(|request| (request.method, request.target))
        .collect();
    let ping = ("GET".to_owned(), "/ping".to_owned());
    assert_eq!(
        seen,
        [ping.clone(), ping],
        "only the listed port and no jail send"
    );

    // The run's tree holds a node per call, labelled as the call is written with its headers
    // elided, and the two answered ones relabelled with their status.
    let trace = run_traces(dir.path(), "caller")
        .into_iter()
        .map(|path| std::fs::read_to_string(path).expect("read a trace"))
        .find(|trace| trace.contains("\"kind\":\"http\""))
        .unwrap_or_else(|| panic!("no run traced an http node; stderr=\n{stderr}"));
    let events: Vec<serde_json::Value> = trace
        .lines()
        .map(|line| serde_json::from_str(line).expect("a trace line is JSON"))
        .collect();
    let written = format!("net.http_get(\"http://{host}/ping\", headers={{…}})");
    let opened = events
        .iter()
        .filter(|event| event["ev"] == "opened" && event["kind"] == "http")
        .filter(|event| event["label"] == written.as_str())
        .count();
    let answered = format!("{written} 200");
    let relabeled = events
        .iter()
        .filter(|event| event["ev"] == "relabeled" && event["label"] == answered.as_str())
        .count();
    assert_eq!(opened, 4, "{trace}");
    assert_eq!(relabeled, 2, "{trace}");
    assert!(
        !trace.contains("application/json"),
        "a header's value never reaches the trace: {trace}"
    );
}
