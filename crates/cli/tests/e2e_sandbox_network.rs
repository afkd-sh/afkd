//! A jail reaches only the hosts and ports its network list names (ADR-0084), proven
//! live through the real `afkd jail-net` launcher and, once, through the whole spawn
//! chokepoint with `bwrap`. A loopback server stands in for every place reached: a
//! `.localhost` name is the loopback by definition, so the proxy's name checks run with no
//! network beyond the machine.
//!
//! Gated like `live_bwrap_confinement.rs`: a host whose kernel the launcher refuses, and a
//! run that is itself inside a sandbox with a list, where a nested one fails closed by
//! design, skip loudly; `AFKD_LIVE_SANDBOX=require` turns each skip into a failure.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use afkd_app::bwrap_path;
use afkd_bwrap::{BwrapConfiner, JailNet};
use afkd_engine::sandbox::{SandboxPolicy, SandboxStack};
use afkd_lang::{parse_network_entry, SettingsEntry, SettingsTree, SettingsValue};
use afkd_sandbox::{Confiner, FsMode, Network, ResolvedPolicy};
use afkd_system::{ChildProcessGroups, SpawnSpec, SpawnStdio};

/// The afkd binary under test.
const AFKD: &str = env!("CARGO_BIN_EXE_afkd");

/// The line a refusal writes on the step's stderr.
const REFUSED: &str = "which its network list does not name";

/// Skips loudly, or fails under `AFKD_LIVE_SANDBOX=require`.
fn skip_or_fail(why: &str) {
    assert!(
        std::env::var_os("AFKD_LIVE_SANDBOX").is_none_or(|v| v != "require"),
        "AFKD_LIVE_SANDBOX=require, but the network walls cannot be proven here. {why}"
    );
    eprintln!("{why}");
}

/// Whether the launcher can raise a jail's walls here, and this run is not inside a
/// jail with a list.
fn can_run() -> bool {
    if std::env::var_os("AFKD_SANDBOX_PROXY").is_some() {
        skip_or_fail(
            "SKIP e2e_sandbox_network: this run is inside a jail with a network list, \
             where a nested one fails closed by design (its own test below proves it).",
        );
        return false;
    }
    let check = Command::new(AFKD)
        .args(["jail-net", "--check"])
        .output()
        .expect("the afkd binary runs");
    if !check.status.success() {
        skip_or_fail(&format!(
            "SKIP e2e_sandbox_network: the launcher cannot raise its walls here: {}",
            String::from_utf8_lossy(&check.stderr).trim()
        ));
        return false;
    }
    true
}

/// `afkd jail-net` with `lists`, each a level's entries, running `program`.
fn confined(lists: &[&[&str]], program: &[&str]) -> Output {
    let mut command = Command::new(AFKD);
    command.arg("jail-net");
    for list in lists {
        command.arg("--list").args(*list);
    }
    command
        .arg("--")
        .args(program)
        .stdin(Stdio::null())
        .output()
        .expect("the launcher runs")
}

/// `bash -c script` under `lists`, with what it printed on both streams.
fn bash(lists: &[&[&str]], script: &str) -> (String, String) {
    let out = confined(lists, &["bash", "-c", script]);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A loopback server that answers each connection `pong` to the line it reads; its port.
fn server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().expect("its port").port();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut stream = stream;
                let mut buffer = [0u8; 64];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(b"pong\n");
                let _ = stream.shutdown(Shutdown::Write);
            });
        }
    });
    port
}

/// A loopback port nothing listens on, its listener closed.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a loopback port")
        .local_addr()
        .expect("its port")
        .port()
}

/// The script that asks the proxy for `host:port` through `afkd jail-connect`.
fn through_proxy(host: &str, port: u16) -> String {
    format!("echo ping | '{AFKD}' jail-connect {host} {port}")
}

/// The script that connects straight to `address:port` with bash's `/dev/tcp`.
fn direct(address: &str, port: u16) -> String {
    format!("if (exec 3<>/dev/tcp/{address}/{port}); then echo REACHED; fi")
}

/// Whether `python3` is here to run a client or a server with; skips loudly when it is not.
fn python_here() -> bool {
    let here = Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());
    if !here {
        skip_or_fail("SKIP: no python3 to run a client or a server with");
    }
    here
}

/// Whether an `AF_INET6` socket can be made here and bound to a v4-mapped loopback address,
/// as the dual-stack client's is; skips loudly when it cannot.
fn ipv6_here() -> bool {
    match TcpListener::bind("[::ffff:127.0.0.1]:0") {
        Ok(_) => true,
        Err(err) => {
            skip_or_fail(&format!(
                "SKIP: no IPv6 here to open the dual-stack client's AF_INET6 socket on: {err}"
            ));
            false
        }
    }
}

#[test]
fn a_listed_name_and_port_is_reached_and_an_unlisted_name_refused() {
    if !can_run() {
        return;
    }
    let port = server();
    let listed = format!("svc.localhost:{port}");
    let (out, err) = bash(&[&[&listed]], &through_proxy("svc.localhost", port));
    assert_eq!(out, "pong\n", "stderr={err}");

    let (out, err) = bash(&[&[&listed]], &through_proxy("other.localhost", port));
    assert_eq!(out, "", "an unlisted name went through");
    assert!(
        err.contains(&format!("other.localhost:{port}, {REFUSED}")),
        "{err}"
    );
}

#[test]
fn a_dual_stack_client_reaches_a_listed_name_through_the_proxy() {
    // A client whose socket is `AF_INET6`, as a dual-stack JVM's is, reaches the proxy at
    // `::ffff:127.0.0.1`, the form its supervisor notes the connection in.
    if !can_run() || !python_here() || !ipv6_here() {
        return;
    }
    let port = server();
    let listed = format!("svc.localhost:{port}");
    let client = format!(
        "import os, socket\n\
         proxy = int(os.environ['AFKD_SANDBOX_PROXY'].rsplit(':', 1)[1])\n\
         s = socket.socket(socket.AF_INET6)\n\
         s.connect(('::ffff:127.0.0.1', proxy))\n\
         s.sendall(b'CONNECT svc.localhost:{port} HTTP/1.1\\r\\n\\r\\n')\n\
         head = b''\n\
         while not head.endswith(b'\\r\\n\\r\\n') and (byte := s.recv(1)): head += byte\n\
         print(head.decode().splitlines()[0] if head else 'NO ANSWER')\n\
         s.sendall(b'ping\\n')\n\
         back = b''\n\
         while not back.endswith(b'\\n') and (byte := s.recv(1)): back += byte\n\
         print(back.decode(), end='')\n"
    );
    let out = confined(&[&[&listed]], &["python3", "-c", &client]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "HTTP/1.1 200 Connection established\npong\n",
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_bridge_passes_bytes_on_as_they_come() {
    // An ssh server greets and then waits for the client: a reply with no newline must
    // reach the client while its side of the bridge is still open.
    if !can_run() {
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback port");
    let port = listener.local_addr().expect("its port").port();
    thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.write_all(b"SSH-2.0-probe\r\n\x14binary, no newline");
            thread::sleep(Duration::from_secs(10));
        }
    });
    // The bridge is killed while its stdin is still open: what it had not passed on by then
    // never arrives.
    let listed = format!("svc.localhost:{port}");
    let script =
        format!("(sleep 4) | timeout 3 '{AFKD}' jail-connect svc.localhost {port} | head -c 34");
    let (out, err) = bash(&[&[&listed]], &script);
    assert_eq!(
        out, "SSH-2.0-probe\r\n\x14binary, no newline",
        "stderr={err}"
    );
}

#[test]
fn a_listed_port_at_another_address_is_refused_at_once() {
    if !can_run() {
        return;
    }
    let port = server();
    let listed = format!("svc.localhost:{port}");
    // The name's port, straight to the loopback: only a localhost entry reaches it.
    let (out, err) = bash(&[&[&listed]], &direct("127.0.0.1", port));
    assert_eq!(out, "", "the loopback was reached past its name");
    assert!(
        err.contains(&format!("127.0.0.1:{port}, {REFUSED}")),
        "{err}"
    );
    // An address on the internet's test net, refused by afkd, not timed out by the network.
    let started = Instant::now();
    let (out, err) = bash(&[&[&listed]], &direct("192.0.2.1", port));
    assert_eq!(out, "");
    assert!(
        err.contains(&format!("192.0.2.1:{port}, {REFUSED}")),
        "{err}"
    );
    assert!(err.contains("Permission denied"), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_subdomain_is_reached_through_a_star_entry() {
    if !can_run() {
        return;
    }
    let port = server();
    let star = format!("*.localhost:{port}");
    let (out, err) = bash(&[&[&star]], &through_proxy("api.localhost", port));
    assert_eq!(out, "pong\n", "stderr={err}");
    let (out, err) = bash(&[&[&star]], &through_proxy("deep.api.localhost", port));
    assert_eq!(out, "pong\n", "stderr={err}");
    // The bare name, and the loopback by its own name, are not under it.
    let (out, err) = bash(&[&[&star]], &through_proxy("localhost", port));
    assert_eq!(out, "");
    assert!(err.contains(REFUSED), "{err}");
    // `*` names every host at the port but never the machine's loopback, by any name.
    let any = format!("*:{port}");
    for host in ["api.localhost", "localhost"] {
        let (out, err) = bash(&[&[&any]], &through_proxy(host, port));
        assert_eq!(out, "", "{host}");
        assert!(
            err.contains(&format!("{host}:{port}, {REFUSED}")),
            "{host}: {err}"
        );
    }
}

#[test]
fn an_empty_network_and_no_network_reach_nothing() {
    if !can_run() {
        return;
    }
    let port = server();
    for lists in [&[&[][..]][..], &[]] {
        let script = format!(
            "{}; if (echo x >/dev/udp/127.0.0.1/{port}) 2>/dev/null; then echo SENT; fi",
            direct("127.0.0.1", port)
        );
        let (out, err) = bash(lists, &script);
        assert_eq!(out, "", "{lists:?} reached the machine; stderr={err}");
        assert!(err.contains("Permission denied"), "{lists:?}: {err}");
    }
    if !python_here() {
        return;
    }
    let listen = "import socket\n\
                  try:\n    socket.socket().bind(('127.0.0.1', 0)); print('BOUND')\n\
                  except OSError as e: print('refused', e.errno)\n";
    let out = confined(&[&[]], &["python3", "-c", listen]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "refused 13\n");
}

#[test]
fn a_listed_localhost_port_is_reached_and_an_unlisted_one_refused() {
    if !can_run() {
        return;
    }
    let (port, other) = (server(), server());
    let listed = format!("localhost:{port}");
    for address in ["127.0.0.1", "::1"] {
        let script = format!("exec 3<>/dev/tcp/{address}/{port} && echo ok >&3 && head -1 <&3");
        let (out, err) = bash(&[&[&listed]], &script);
        // A server bound to 127.0.0.1 is not on ::1, which the walls still let through.
        if address == "127.0.0.1" {
            assert_eq!(out, "pong\n", "{address}: stderr={err}");
        } else {
            assert!(!err.contains(REFUSED), "{address}: {err}");
        }
    }
    let (out, err) = bash(&[&[&listed]], &direct("127.0.0.1", other));
    assert_eq!(out, "");
    assert!(
        err.contains(&format!("127.0.0.1:{other}, {REFUSED}")),
        "{err}"
    );
    // `localhost:*` takes every port.
    let (out, _) = bash(&[&["localhost:*"]], &direct("127.0.0.1", other));
    assert_eq!(out, "REACHED\n");
}

#[test]
fn a_server_listens_on_a_listed_port_alone_and_is_reached_from_the_machine() {
    if !can_run() || !python_here() {
        return;
    }
    let (port, other) = (free_port(), free_port());
    let listed = format!("localhost:{port}");
    let serve = format!(
        "import socket, sys\n\
         s = socket.socket(); s.bind(('127.0.0.1', {port})); s.listen(1)\n\
         print('LISTENING', flush=True)\n\
         c, _ = s.accept(); c.sendall(b'from the sandbox'); c.close()\n"
    );
    let mut child = Command::new(AFKD)
        .args(["jail-net", "--list", &listed, "--", "python3", "-c", &serve])
        .stdout(Stdio::piped())
        .spawn()
        .expect("the launcher runs");
    let mut ready = [0u8; 10];
    child
        .stdout
        .as_mut()
        .expect("its stdout")
        .read_exact(&mut ready)
        .expect("it listens");
    let mut reached = String::new();
    TcpStream::connect(("127.0.0.1", port))
        .expect("the machine reaches the sandbox's server")
        .read_to_string(&mut reached)
        .expect("it answers");
    assert_eq!(reached, "from the sandbox");
    assert!(child.wait().expect("it ends").success());

    let refused = format!(
        "import socket\n\
         for at in [('127.0.0.1', {other}), ('0.0.0.0', {port})]:\n\
         \x20   try: socket.socket().bind(at); print('BOUND', at)\n\
         \x20   except OSError as e: print('refused', e.errno)\n\
         try: socket.socket().listen(1); print('LISTENED')\n\
         except OSError as e: print('refused', e.errno)\n"
    );
    let out = confined(&[&[&listed]], &["python3", "-c", &refused]);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "refused 13\nrefused 13\nrefused 13\n",
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn no_udp_leaves_a_sandbox() {
    if !can_run() {
        return;
    }
    let port = free_port();
    let listed = format!("localhost:{port}");
    let (out, err) = bash(
        &[&[&listed, "localhost:*"]],
        &format!("if (echo x >/dev/udp/127.0.0.1/{port}); then echo SENT; fi"),
    );
    assert_eq!(out, "");
    assert!(err.contains("Permission denied"), "{err}");
    if !python_here() {
        return;
    }
    let udp = "import socket\n\
               try: socket.socket(socket.AF_INET, socket.SOCK_DGRAM); print('UDP')\n\
               except PermissionError: print('refused')\n";
    let out = confined(&[&["localhost:*"]], &["python3", "-c", udp]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "refused\n");
}

#[test]
fn a_list_inside_a_list_fails_closed_and_an_empty_one_runs() {
    if !can_run() {
        return;
    }
    let port = server();
    let any = "localhost:*";
    // The inner launcher's proxy is a loopback port, which `localhost:*` lets it open.
    let nested = confined(&[&[any]], &[AFKD, "jail-net", "--list", any, "--", "true"]);
    assert_eq!(nested.status.code(), Some(125));
    assert!(
        String::from_utf8_lossy(&nested.stderr).contains("cannot run inside another jail with one"),
        "{}",
        String::from_utf8_lossy(&nested.stderr)
    );
    let empty_inside = confined(
        &[&[any]],
        &[
            AFKD,
            "jail-net",
            "--",
            "bash",
            "-c",
            &direct("127.0.0.1", port),
        ],
    );
    assert!(empty_inside.status.success());
    assert_eq!(String::from_utf8_lossy(&empty_inside.stdout), "");
    let list_inside_empty = confined(&[&[]], &[AFKD, "jail-net", "--list", any, "--", "true"]);
    assert_eq!(list_inside_empty.status.code(), Some(125));
    assert!(
        String::from_utf8_lossy(&list_inside_empty.stderr)
            .contains("cannot run inside one whose network is empty"),
        "{}",
        String::from_utf8_lossy(&list_inside_empty.stderr)
    );
}

/// The settings tree of a sandbox whose network lists `entries`, read-only on `/usr`.
fn policy(entries: &[&str]) -> SandboxPolicy {
    let entry = |key: &str, values: Vec<String>| SettingsEntry {
        key: key.to_owned(),
        line: 0,
        value: Some(SettingsValue::List(values)),
        block: None,
    };
    SandboxPolicy::new(SettingsTree::from_entries(vec![
        entry("network", entries.iter().map(ToString::to_string).collect()),
        entry("read_only", vec!["/usr".to_owned(), "/etc".to_owned()]),
    ]))
}

/// Whether `bwrap` can make its namespaces here; skips loudly when it cannot.
fn bwrap_works() -> bool {
    let works = Command::new("bwrap")
        .args([
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "true",
        ])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !works {
        skip_or_fail("SKIP: bwrap cannot make its namespaces here");
    }
    works
}

#[test]
fn a_spawn_through_the_chokepoint_and_bwrap_holds_the_list() {
    if !can_run() || !bwrap_works() {
        return;
    }
    let (port, other) = (server(), server());
    let groups = Arc::new(ChildProcessGroups::with_confiner(Box::new(
        BwrapConfiner::new(Some(PathBuf::from(AFKD)), bwrap_path()),
    )));
    let work = tempfile::TempDir::new().expect("a work dir");
    let stack = SandboxStack(vec![policy(&[&format!("localhost:{port}")])]);
    let script = format!(
        "{}; {}",
        direct("127.0.0.1", port).replace("REACHED", "LISTED"),
        direct("127.0.0.1", other).replace("REACHED", "UNLISTED")
    );
    let spec = SpawnSpec::new("/usr/bin/bash")
        .arg("-c")
        .arg(&script)
        .current_dir(work.path())
        .stdio(SpawnStdio::PipedCapture);
    let out = groups
        .output_tracked("e2e-net", &spec, &stack)
        .expect("the confined step runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout, "LISTED\n", "stderr={stderr}");
    assert!(
        stderr.contains(&format!("127.0.0.1:{other}, {REFUSED}")),
        "{stderr}"
    );
}

/// The network of `lists`, each a level's entries.
fn network_of(lists: &[&[&str]]) -> Network {
    Network::of(
        lists
            .iter()
            .map(|list| {
                list.iter()
                    .map(|entry| parse_network_entry(entry).expect("a network entry"))
                    .collect()
            })
            .collect(),
    )
}

/// What a [`nesting`] run saw.
struct Nested {
    /// The proxy the outer jail's child was given, `AFKD_SANDBOX_PROXY`.
    outer_proxy: String,
    /// What the nested step wrote on its stdout.
    stdout: String,
    /// What the whole run wrote on its stderr: the outer launcher's proxies write there too.
    stderr: String,
    /// How the run ended.
    status: ExitStatus,
}

/// A spawn from inside a confined child of `afkd jail-net --nest` with `outer_lists`, as the
/// spawn chokepoint would make it: the confined bash tells its variables, a
/// [`BwrapConfiner`] that learns the jail from them confines a policy with `policy_network`
/// and read-only `/usr` and `/etc`, and the plan runs under the cleared environment the
/// chokepoint gives a confined child, with `script` as `bash -c`.
fn nesting(outer_lists: &[&[&str]], policy_network: Network, script: &str) -> Nested {
    let mut command = Command::new(AFKD);
    command.args(["jail-net", "--nest"]);
    for list in outer_lists {
        command.arg("--list").args(*list);
    }
    let mut child = command
        .args([
            "--",
            "bash",
            "-c",
            "env; echo __PLAN__; mapfile -t argv; exec env -i \"${argv[@]}\"",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the launcher runs");
    let stderr = child.stderr.take().expect("its stderr");
    let stderr = thread::spawn(move || {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text);
        text
    });
    let mut stdout = BufReader::new(child.stdout.take().expect("its stdout"));
    let mut variables = HashMap::new();
    loop {
        let mut line = String::new();
        let read = stdout.read_line(&mut line).expect("its variables");
        assert!(read > 0, "the jail ended before it asked for a plan");
        let line = line.trim_end_matches('\n');
        if line == "__PLAN__" {
            break;
        }
        if let Some((name, value)) = line.split_once('=') {
            variables.insert(name.to_owned(), value.to_owned());
        }
    }
    let jail = JailNet::learn(|name| variables.get(name).cloned())
        .expect("the launcher gave its child a control socket")
        .expect("and its network");
    let confiner = BwrapConfiner::new(Some(PathBuf::from(AFKD)), bwrap_path()).with_jail_net(jail);
    let plan = confiner
        .confine(&ResolvedPolicy {
            network: policy_network,
            fs: vec![
                (PathBuf::from("/etc"), FsMode::ReadOnly),
                (PathBuf::from("/usr"), FsMode::ReadOnly),
            ],
            hidden_working_dir: None,
            env: Vec::new(),
            memory: None,
            swap: None,
        })
        .expect("the policy confines");
    // One argument a line, for the `mapfile` the confined bash reads them with: the plan's
    // variables, its launcher, then the program.
    let request: String = plan
        .env
        .iter()
        .map(|(name, value)| format!("{name}={value}\n"))
        .chain(plan.launcher.iter().map(|arg| format!("{arg}\n")))
        .chain(["/usr/bin/bash\n", "-c\n"].map(str::to_owned))
        .chain([format!("{script}\n")])
        .collect();
    let mut stdin = child.stdin.take().expect("its stdin");
    stdin
        .write_all(request.as_bytes())
        .expect("the plan goes in");
    drop(stdin);
    let mut nested = String::new();
    stdout.read_to_string(&mut nested).expect("its output");
    let status = child.wait().expect("it ends");
    Nested {
        outer_proxy: variables
            .get("AFKD_SANDBOX_PROXY")
            .expect("the outer proxy")
            .clone(),
        stdout: nested,
        stderr: stderr.join().expect("its stderr is read"),
        status,
    }
}

#[test]
fn a_same_list_spawn_nests_inside_a_listed_confined_child() {
    if !can_run() || !bwrap_works() {
        return;
    }
    let port = server();
    let svc = format!("svc.localhost:{port}");
    let script = format!(
        "echo \"$AFKD_SANDBOX_PROXY\"; {}",
        through_proxy("svc.localhost", port)
    );
    let ran = nesting(&[&[&svc]], network_of(&[&[&svc]]), &script);
    assert!(ran.status.success(), "{:?}: {}", ran.status, ran.stderr);
    // The spawn registered nothing: it runs under the outer proxy, and reaches what it names.
    assert_eq!(
        ran.stdout,
        format!("{}\npong\n", ran.outer_proxy),
        "stderr={}",
        ran.stderr
    );
}

#[test]
fn a_narrower_nested_list_refuses_a_host_the_outer_allows() {
    if !can_run() || !bwrap_works() {
        return;
    }
    let port = server();
    let (svc, other) = (
        format!("svc.localhost:{port}"),
        format!("other.localhost:{port}"),
    );
    let script = format!(
        "echo \"$AFKD_SANDBOX_PROXY\"; echo \"svc:$({})\"; echo \"other:[$({})]\"",
        through_proxy("svc.localhost", port),
        through_proxy("other.localhost", port)
    );
    let outer = [svc.as_str(), other.as_str()];
    let ran = nesting(&[&outer], network_of(&[&outer, &[svc.as_str()]]), &script);
    assert!(ran.status.success(), "{:?}: {}", ran.status, ran.stderr);
    let lines: Vec<&str> = ran.stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{:?}; stderr={}", ran.stdout, ran.stderr);
    // A proxy of its own, which lets svc through and not other.
    assert!(lines[0].starts_with("http://127.0.0.1:"), "{lines:?}");
    assert_ne!(lines[0], ran.outer_proxy, "it ran under the outer proxy");
    assert_eq!(lines[1], "svc:pong", "stderr={}", ran.stderr);
    assert_eq!(lines[2], "other:[]", "stderr={}", ran.stderr);
    assert!(
        ran.stderr
            .contains(&format!("other.localhost:{port}, {REFUSED}")),
        "{}",
        ran.stderr
    );
    // The outer list alone still reaches it: the refusal was the nest's.
    let (out, err) = bash(&[&outer], &through_proxy("other.localhost", port));
    assert_eq!(out, "pong\n", "stderr={err}");
}
