//! One run, one tree, on every surface that tells it: the `-v` narration a script prints on
//! stderr, the lines a service's `run.log` keeps and the `afkd trace` of the run the service
//! kept. The three print the same text, for a run that went well and for one that failed, and
//! the failure shows beneath the step that failed.
//!
//! Hermetic like the other vendor e2e suites: the agent is a fake `claude` on `PATH` that
//! answers `--version` and then streams a canned conversation, so the tree holds what an
//! agent says and the tools it calls. The same body of steps runs as a script's `main` and
//! as a service's `on_run`, so the trees differ in their root line alone.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use crate::common::*;

/// A bounded budget for every wait, so a wedged run fails the test rather than hanging it.
const BUDGET: Duration = Duration::from_secs(20);

/// The CJK text `prep` prints, wider than the 120 columns a line is cut at off a terminal.
macro_rules! wide_text {
    () => {
        "吾輩は猫である名前はまだ無いどこで生れたかとんと見当がつかぬ何でも薄暗いじめじめした所でニャーニャー泣いていた事だけは記憶している"
    };
}

/// [`wide_text!`] as a value, what a run prints on stdout.
const WIDE: &str = wide_text!();

/// The steps both runs take: a proc that prints wide text, a proc that calls it, writes a file
/// and sends the agent a typed prompt that goes on past its first line.
const BODY: &str = concat!(
    r##"ag :: agent(claude) -> int

prep :: proc() {
  $ printf '"##,
    wide_text!(),
    r##"\n'
}

add :: proc(a: int, b: int) -> int {
  prep()
  _ = fs.write_file("notes — メモ.md", "#{int.to_str(a)} + #{int.to_str(b)}\n")
  match ask ag("Respond with the sum of #{int.to_str(a)} + #{int.to_str(b)}\nReply with the number alone.") {
    Ok(sum) => return sum
    Err(e) => fail(e.message)
  }
}
"##
);

/// A proc whose second command fails, so the run does.
const CHECK: &str = "check :: proc() {\n  $ echo checking\n  $ false\n}\n";

/// The longest service name of [`package`], which the labels of `run.log` are padded to.
const WIDEST: &str = "lunchbox.narrated";

/// What the agent says, as the fake `claude` streams it.
const SAID: &str = "足し算を準備します — adding 1 + 10 ✓";

/// The first line of the tree the run narrates, cut at the 120 columns off a terminal: the
/// `$ printf` of [`WIDE`], its end an ellipsis.
const CUT_PRINTF: &str = "      $ printf '吾輩は猫である名前はまだ無いどこで生れたかとんと見当がつかぬ何でも薄暗いじめじめした所でニャーニャー泣…";

/// A port nothing listens on: bound, then let go.
fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind an ephemeral port");
    listener.local_addr().expect("local_addr").port()
}

/// The stream the fake `claude` prints: what the agent says, a `Read` and a `Bash` call each
/// with its result, a `StructuredOutput` call and the envelope of the reply, 11 in two turns.
fn stream() -> String {
    let tool_use = |id: &str, name: &str, input: serde_json::Value| {
        json!({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]},
        })
    };
    let tool_result = |id: &str, content: &str| {
        json!({
            "type": "user",
            "message": {"content": [{
                "type": "tool_result", "tool_use_id": id, "is_error": false, "content": content,
            }]},
        })
    };
    let frames = [
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": SAID}]}}),
        tool_use("t1", "Read", json!({"file_path": "src/メモ.rs"})),
        tool_result("t1", "fn main() {}\n"),
        tool_use("t2", "Bash", json!({"command": "cargo test --workspace"})),
        tool_result("t2", "test result: ok\n"),
        tool_use("t3", "StructuredOutput", json!({"value": 11})),
        tool_result("t3", "Structured output provided successfully"),
        json!({
            "type": "result", "subtype": "success", "is_error": false, "result": "Done.",
            "structured_output": {"value": 11}, "num_turns": 2, "total_cost_usd": 0.126,
            "usage": {"input_tokens": 16_000, "output_tokens": 499},
        }),
    ];
    frames.iter().fold(String::new(), |mut out, frame| {
        let _ = writeln!(out, "{frame}");
        out
    })
}

/// Plants the fake `claude` and its stream in `dir/bin`, and returns a `PATH` it leads.
fn claude_on_path(dir: &Path) -> String {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).expect("mk the stub's dir");
    std::fs::write(bin.join("stream.jsonl"), stream()).expect("write the stream");
    write_executable(
        &bin.join("claude"),
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         cat \"$(dirname \"$0\")/stream.jsonl\"\n",
    );
    format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

/// The steps the failing run takes: an HTTP call to `port`, refused, whose result it ignores,
/// then `check`.
fn failing_steps(port: u16) -> String {
    format!(
        "    match net.http_get(\"http://127.0.0.1:{port}/\") {{\n      Ok(_) => {{ }}\n      \
         Err(_) => {{ }}\n    }}\n    check()\n"
    )
}

/// A script whose `main` prints what `add(1, 10)` returns.
fn adding_script() -> String {
    format!(
        "import \"ai:claude\"\nimport \"std:fs\"\nimport \"std:int\"\nimport \"std:io\"\n\n{BODY}\n\
         main :: proc() {{\n  jailed unconfined {{\n    io.println(\"#{{int.to_str(add(1, 10))}}\")\n  }}\n}}\n"
    )
}

/// A script whose `main` takes the failing steps.
fn failing_script(port: u16) -> String {
    format!(
        "import \"std:net\"\n\n{CHECK}\nmain :: proc() {{\n{}}}\n",
        failing_steps(port).replace("    ", "  ")
    )
}

/// The `lunchbox` package: [`BODY`] run by the service `narrated`, and the failing steps by
/// the service `failing`, each on its own run by hand and kept.
fn package(port: u16) -> String {
    format!(
        r##"import "afkd"; import "ai:claude"; import "std:fs"; import "std:int"; import "std:io"; import "std:net"; import "svc:manual"

{BODY}
{CHECK}
narrated :: service(manual) {{
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    io.println("#{{int.to_str(add(1, 10))}}")
  }}
}}

failing :: service(manual) {{
  keep_runs Always

  on_run proc(run: afkd.Run) {{
{steps}  }}
}}
"##,
        steps = failing_steps(port)
    )
}

/// Runs `afkd args…` on a script in `home`, the fake `claude` leading its `PATH`.
fn afkd_script(home: &Path, path: &str, args: &[&str]) -> Output {
    run_subcommand_args_with_env(home, args, &[("PATH", path)])
}

/// The lines of `run.log` that narrate the run of `service`: each a 19-character stamp, a
/// space, `[service] `, then the text, indentation first. The label is padded to that of the
/// daemon's longest service name, `widest`. The lines a step printed carry a tag of their own
/// after the label, and are left out.
fn run_log_tree(run_log: &str, service: &str, widest: &str) -> Vec<String> {
    let label = format!("[{service}]{} ", " ".repeat(widest.len() - service.len()));
    let mut tree = Vec::new();
    for line in run_log.lines() {
        let (stamp, rest) = line
            .split_at_checked(19)
            .unwrap_or_else(|| panic!("a line with no stamp: {line:?}"));
        let b = stamp.as_bytes();
        assert!(
            b[..6].iter().all(u8::is_ascii_digit)
                && b[6] == b' '
                && b[7..9].iter().all(u8::is_ascii_digit)
                && b[9] == b':'
                && b[10..12].iter().all(u8::is_ascii_digit)
                && b[12] == b':'
                && b[13..15].iter().all(u8::is_ascii_digit)
                && b[15] == b'.'
                && b[16..19].iter().all(u8::is_ascii_digit),
            "not a stamp: {line:?}"
        );
        let text = rest
            .strip_prefix(' ')
            .and_then(|rest| rest.strip_prefix(label.as_str()))
            .unwrap_or_else(|| panic!("a line with no `{label}`: {line:?}"));
        if !text.starts_with('[') {
            tree.push(text.to_owned());
        }
    }
    tree
}

/// `line` with the time an agent's end line reports replaced by `_`, since it differs from run
/// to run.
fn without_duration(line: &str) -> String {
    match line.split_once("done in ") {
        Some((head, tail)) => {
            let (_, rest) = tail.split_once(',').expect("a duration ends in a comma");
            format!("{head}done in _,{rest}")
        }
        None => line.to_owned(),
    }
}

/// A daemon over `home`'s tree with `package` as its `lunchbox`, the fake `claude` leading its
/// `PATH`, up to where it takes a run by hand.
fn daemon_over(package: &str) -> (TempDir, Daemon) {
    let home = dir_with_tree("", &[("lunchbox", package)]);
    let path = claude_on_path(home.path());
    let daemon = spawn_headless_with_env(home.path(), &[], &[("PATH", &path)]);
    assert!(
        wait_for(&socket_path(home.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    let loaded = |home: &Path| {
        std::fs::read_to_string(daemon_log(home))
            .unwrap_or_default()
            .contains("loaded:")
    };
    let deadline = std::time::Instant::now() + BUDGET;
    while !loaded(home.path()) {
        assert!(
            std::time::Instant::now() < deadline,
            "the daemon never loaded; stderr is its to say"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    (home, daemon)
}

/// Runs `service` once by hand on the daemon and waits for its run to end, then drains the
/// daemon and returns the kept run's directory.
fn run_once(home: &Path, daemon: Daemon, service: &str) -> PathBuf {
    let out = run_subcommand_args(home, &["run", service]);
    assert!(
        out.status.success(),
        "afkd run {service}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = std::time::Instant::now() + BUDGET;
    let trace = loop {
        let ended = run_traces(home, service).into_iter().find(|trace| {
            std::fs::read_to_string(trace)
                .unwrap_or_default()
                .contains("\"ev\":\"ended\"")
        });
        if let Some(trace) = ended {
            break trace;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the run of {service} never ended"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the daemon drains cleanly; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    trace.parent().expect("a trace has a run dir").to_path_buf()
}

/// What `afkd trace` prints for the run kept in `run_dir` of `service`.
fn trace_of(home: &Path, service: &str, run_dir: &Path) -> String {
    let run = run_dir.file_name().expect("a run dir has a name");
    let pair = format!("{service}/{}", run.to_string_lossy());
    let out = run_subcommand_args(home, &["trace", &pair]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "afkd trace {pair}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn v_run_log_and_trace_print_one_tree() {
    // A script's procs go by the names they are written under; a package's by the package's,
    // `lunchbox.add`, so the two trees differ in their root line and the names of the procs
    // and the agent.
    let want = |root: &str, package: &str| {
        vec![
            root.to_owned(),
            format!("  {package}add(1, 10)"),
            format!("    {package}prep()"),
            CUT_PRINTF.to_owned(),
            "    fs.write_file(\"notes — メモ.md\", \"1 + 10\\n\")".to_owned(),
            format!("    {package}ag  Respond with the sum of 1 + 10…"),
            format!("      {SAID}"),
            "      Read  src/メモ.rs".to_owned(),
            "      Bash  cargo test --workspace".to_owned(),
            format!("    {package}ag  done in _, 2 turns, 16.5k tokens, $0.13"),
        ]
    };

    // `-v`: stdout is the script's own, stderr the tree and nothing else.
    let place = TempDir::new().expect("a temp HOME");
    let path = claude_on_path(place.path());
    std::fs::write(place.path().join("narrated.afk"), adding_script()).expect("write the script");
    let out = afkd_script(place.path(), &path, &["-v", "narrated.afk"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{WIDE}\n11\n"),
        "stderr=\n{stderr}"
    );
    let tree: Vec<String> = narration_tree(&stderr, "main")
        .into_iter()
        .map(without_duration)
        .collect();
    assert_eq!(tree, want("main", ""), "stderr=\n{stderr}");
    assert_eq!(stderr.lines().count(), tree.len(), "nothing but the tree");

    // The same steps as a service's run: `run.log` keeps the tree with a stamp and the
    // service's label before each line, and `afkd trace` of the kept run prints it without.
    let (home, daemon) = daemon_over(&package(closed_port()));
    let run_dir = run_once(home.path(), daemon, "lunchbox.narrated");
    let run_log = std::fs::read_to_string(run_dir.join("run.log")).expect("the run's run.log");
    let kept = run_log_tree(&run_log, "lunchbox.narrated", WIDEST);
    let normal: Vec<String> = kept.iter().map(|line| without_duration(line)).collect();
    assert_eq!(normal, want("on_run", "lunchbox."), "run.log=\n{run_log}");
    let printed = trace_of(home.path(), "lunchbox.narrated", &run_dir);
    assert_eq!(printed, format!("{}\n", kept.join("\n")));
}

#[test]
fn a_failure_shows_beneath_its_step_on_every_surface() {
    let port = closed_port();
    let want = |root: &str, package: &str, every: bool| {
        let mut tree = vec![
            root.to_owned(),
            format!("  net.http_get(\"http://127.0.0.1:{port}/\")"),
            "    ✗ net.http_get failed: connection refused".to_owned(),
            format!("  {package}check()"),
        ];
        if every {
            tree.push("    $ echo checking".to_owned());
        }
        tree.push("    $ false".to_owned());
        tree.push("      ✗ false failed: exit status 1".to_owned());
        tree
    };

    // As a script: `-v` prints every step, and without it only the failed ones show, with the
    // lines above them, ahead of afkd's own account of why the run ended.
    let place = TempDir::new().expect("a temp HOME");
    let path = claude_on_path(place.path());
    std::fs::write(place.path().join("failing.afk"), failing_script(port))
        .expect("write the script");
    for (options, every) in [(&["-v"][..], true), (&[][..], false)] {
        let mut args = options.to_vec();
        args.push("failing.afk");
        let out = afkd_script(place.path(), &path, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{options:?}: stderr=\n{stderr}");
        let tree = narration_tree(&stderr, "main");
        assert_eq!(
            tree,
            want("main", "", every),
            "{options:?}: stderr=\n{stderr}"
        );
        assert!(
            stderr
                .lines()
                .skip(tree.len())
                .all(|line| line.starts_with("afkd: ")),
            "{options:?}: only afkd's own lines follow:\n{stderr}"
        );
    }

    // As a service's run, `run.log` and `afkd trace` tell it the same.
    let (home, daemon) = daemon_over(&package(port));
    let run_dir = run_once(home.path(), daemon, "lunchbox.failing");
    let run_log = std::fs::read_to_string(run_dir.join("run.log")).expect("the run's run.log");
    let kept = run_log_tree(&run_log, "lunchbox.failing", WIDEST);
    assert_eq!(
        kept,
        want("on_run", "lunchbox.", true),
        "run.log=\n{run_log}"
    );
    let printed = trace_of(home.path(), "lunchbox.failing", &run_dir);
    assert_eq!(printed, format!("{}\n", kept.join("\n")));
}
