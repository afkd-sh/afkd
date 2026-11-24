//! End to end through the real daemon: a service's `net.http_get` calls (reference §14.17)
//! under sandboxes whose network lists name the loopback server's port or not. Where a list
//! does not name it nothing reaches the server and the call's error names the sandbox; where
//! it does, and outside any sandbox, the request is answered. Each call is an `http` node of
//! the run's `trace.jsonl`.
//!
//! Gated on `bwrap` on `PATH`: the daemon fails closed on a config that applies a sandbox
//! policy where it cannot confine, whether or not anything spawns inside it. Nothing does
//! here, so usable user namespaces are not needed. The always-on proof of the network rule
//! is `afkd_system::http`'s adapter tests and the run case
//! `conformance/run/http_goes_only_where_the_sandbox_lists`.

use crate::common::loopback::Loopback;
use crate::common::*;

/// The proxy settings the daemon runs under: none for the loopback, whatever the host's
/// environment names.
const NO_PROXY: [(&str, &str); 2] = [("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")];

/// What the loopback answers `GET /ping` with.
const PONG: &str = "{\"ok\":\"日本 ✓\"}";

/// Whether `bwrap` is on `PATH`, which the daemon needs to boot a config that applies a
/// sandbox; skips loudly when it is not.
fn bwrap_on_path() -> bool {
    let ok = cfg!(target_os = "linux")
        && std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path).any(|dir| dir.join("bwrap").is_file())
        });
    if !ok {
        eprintln!(
            "SKIP e2e_http: no `bwrap` on PATH, so a config applying a sandbox policy will \
             not boot here. The always-on proof is afkd_system::http's adapter tests and \
             conformance/run/http_goes_only_where_the_sandbox_lists."
        );
    }
    ok
}

#[test]
fn an_http_call_sends_only_where_the_sandbox_network_lets_it() {
    if !bwrap_on_path() {
        return;
    }
    let server = Loopback::builder().route("GET", "/ping", 200, PONG).start();
    let url = format!("{}/ping", server.base_url());
    let dir = dir_with_config(&format!(
        r##"import "afkd"; import "svc:interval"; import "std:fs"; import "std:list"; import "std:net"

URL :: "{url}"

off_box :: sandbox {{
  network []
}}

other_port :: sandbox {{
  network "localhost:1"
}}

local :: sandbox {{
  network "localhost:*"
}}

ping :: proc() -> str {{
  match net.http_get(URL, headers={{ accept: "application/json" }}) {{
    .ok(resp) => return "#{{resp.status}}|#{{resp.body}}"
    .err(err) => return "Err|#{{err.message}}"
  }}
}}

caller :: service(interval) {{
  every     100ms
  keep_runs always

  on_run proc(run: afkd.Run) {{
    match sh("test -f done.marker") {{
      .ok(_) => {{ }}
      .err(_) => {{
        mut lines: list[str] = [ ]
        with sandbox(off_box) {{
          list.push(mut lines, ping())
        }}
        with sandbox(other_port) {{
          list.push(mut lines, ping())
        }}
        with sandbox(local) {{
          list.push(mut lines, ping())
        }}
        list.push(mut lines, ping())
        mut out := ""
        for line in lines {{
          out = out + line + "\n"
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
            format!("Err|not sent: sandbox \"off_box\" does not list {host}"),
            format!("Err|not sent: sandbox \"other_port\" does not list {host}"),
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
        "only the listed port and no sandbox send"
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
