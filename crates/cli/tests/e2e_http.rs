//! End to end through the real daemon: a service's `http.get` calls (lang-v2 §14.17) under
//! each network a sandbox composes to, against a loopback server. Under `off` and
//! `loopback` nothing reaches the server and the call's error names the sandbox; under
//! `host`, and outside any sandbox, the request is answered. Each call is an `http` node
//! of the run's `trace.jsonl`.
//!
//! Gated on `bwrap` on `PATH`: the daemon fails closed on a config that applies a sandbox
//! policy where it cannot confine, whether or not anything spawns inside it. Nothing does
//! here, so usable user namespaces are not needed. The always-on proof of the network rule
//! is `afkd_system::http`'s adapter tests and the run case
//! `conformance/run/http_sandbox_network_off_sends_nothing`.

use common::loopback::Loopback;
use common::*;

mod common;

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
             conformance/run/http_sandbox_network_off_sends_nothing."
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
        r##"import "core"; import "service:interval"; import "core:fs"; import "core:http"

URL :: "{url}"

off_box :: sandbox {{
  network off
}}

lo_box :: sandbox {{
  network loopback
}}

host_box :: sandbox {{
  network host
}}

ping :: proc() -> string {{
  match http.get(URL, headers={{ accept: "application/json" }}) {{
    Ok(resp) => return "#{{resp.status}}|#{{resp.body}}"
    Err(err) => return "Err|#{{err.message}}"
  }}
}}

caller :: service(interval) {{
  every     100ms
  keep_runs always

  on_run proc(run: core.Run) {{
    if sh("test -f done.marker").error != nil {{
      lines: list[string] = [ ]
      with sandbox(off_box) {{
        lines += [ ping() ]
      }}
      with sandbox(lo_box) {{
        lines += [ ping() ]
      }}
      with sandbox(host_box) {{
        lines += [ ping() ]
      }}
      lines += [ ping() ]
      out := ""
      for line in lines {{
        out = out + line + "\n"
      }}
      _ = fs.write_file("http.out", out)
      $ touch done.marker
    }}
  }}
}}
"##
    ));

    let out = run_observing_with_env(dir.path(), &NO_PROXY, DONE);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    let written = std::fs::read_to_string(dir.path().join("http.out")).expect("read http.out");
    assert_eq!(
        written.lines().collect::<Vec<_>>(),
        [
            "Err|not sent: sandbox \"off_box\" has network off".to_owned(),
            "Err|not sent: sandbox \"lo_box\" has network loopback, which reaches only the \
             sandbox's own loopback"
                .to_owned(),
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
    assert_eq!(seen, [ping.clone(), ping], "only host and no sandbox send");

    // The run's tree holds a node per call, labelled with its method and host, and the two
    // answered ones relabelled with their status.
    let host = server.base_url().trim_start_matches("http://").to_owned();
    let trace = run_traces(dir.path(), "caller")
        .into_iter()
        .map(|path| std::fs::read_to_string(path).expect("read a trace"))
        .find(|trace| trace.contains("\"kind\":\"http\""))
        .unwrap_or_else(|| panic!("no run traced an http node; stderr=\n{stderr}"));
    let opened = format!("\"kind\":\"http\",\"label\":\"GET {host}\"");
    let relabeled = format!("\"label\":\"GET {host} 200\"");
    assert_eq!(trace.matches(&opened).count(), 4, "{trace}");
    assert_eq!(trace.matches(&relabeled).count(), 2, "{trace}");
    assert!(
        !trace.contains("/ping"),
        "the path never reaches the trace: {trace}"
    );
}
