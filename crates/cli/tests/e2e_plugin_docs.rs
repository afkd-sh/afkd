//! The plugin authoring guide's examples are **copies of something that runs**
//! (`docs/plugins.md`, ADR-0082 §13).
//!
//! `docs/plugins.md` is the one page a stranger writing a plugin reads, and every JSON
//! line on it is a claim about a wire nothing else on the site exercises. So this suite
//! lifts the page's own fences — by their `<!-- example: … -->` markers, never by
//! ordinal — plants them under a controlled `$HOME`, and drives the **real binary** over
//! them: the documented manifest, the documented plugin, the documented config, and the
//! documented client, exactly as written.
//!
//! Three things that would otherwise rot silently are therefore gated:
//!
//! - **The programs run.** The guide's trigger plugin drives a real headless daemon end
//!   to end under the page's own manifest and config, its service's `on_done` calling the
//!   plugin's two actions, and the guide's worker plugin answers the page's agent, whose
//!   reply the service reads. The page's interval service calls the same plugin's action
//!   from its `on_run`, in a child afkd starts for that one call.
//! - **The transcripts are what afkd sends.** Each documented `→`/`←` line is compared as
//!   **JSON** against the line really exchanged, with only the three measured members
//!   masked — so a field the page invents, or one afkd adds, reds here rather than in a
//!   reader's terminal.
//! - **The control wire claims nothing it does not have.** Every field name on the page's
//!   companion frames is checked against a frame a live daemon really sent.
//!
//! The two python-driven halves gate on `python3` and skip loudly without it, the idiom
//! `e2e_pipeline.rs` and `e2e_skills.rs` already use.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::*;
use serde_json::Value;
use tempfile::TempDir;

/// The guide itself, read at compile time — so an edit to it rebuilds and rechecks every
/// assertion below.
const PLUGINS_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/plugins.md"
));

/// The two operator manuals that have to point at the guide from where they mention
/// plugins.
const CONFIGURATION_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/configuration.md"
));
const CLI_MD: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/cli.md"));

/// The repo-root manual an LLM is handed wholesale, which has to reach the guide.
const LLMS_TXT: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../llms.txt"));

/// The repo root, reached from this crate the way the pages above are.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Every `<!-- example: … -->` fence the guide carries, in page order. The suite copies
/// **all** of them, which [`the_guide_ships_no_uncopied_example`] is the standing proof of.
const EXAMPLES: &[&str] = &[
    "trigger-manifest",
    "worker-manifest",
    "manifest-v2",
    "trigger-transcript",
    "trigger-plugin",
    "trigger-config",
    // Driven by `plugintrigger`'s own `the_documented_calls_transcript_is_what_afkd_sends`,
    // which feeds its `←` lines to a scripted plugin and compares every `→` line to the
    // request afkd really sent: the optional calls need a claim journal, a held run and a
    // faulted attempt, which that unit seam reaches and a live daemon here does not.
    "trigger-calls-transcript",
    "worker-transcript",
    "worker-plugin",
    "worker-config",
    "per-call-transcript",
    "command-config",
    // Driven by `e2e_plugin_withables.rs`, which lifts its unit from these lines and
    // compares its `→` lines to the scope requests a real daemon sends.
    "scope-transcript",
    "handshake-transcript",
    "control-transcript",
    "companion-client",
    "companion-output",
    "index-entry",
];

/// The page's H2 sections, in the order the card commissioned them. Asserted **in order**,
/// so a section deleted or reshuffled is a failure rather than a silently shorter page.
const SECTIONS: &[&str] = &[
    "## The three shapes",
    "## Where a plugin lives",
    "## The manifest",
    "## Manifest v2",
    "## Shipping a skill",
    "## The trigger protocol",
    "## The worker protocol",
    "## Plugin actions",
    "## Plugin withables",
    "## Failure and version skew",
    "## Companion plugins: the control wire",
    "## The four verbs, from your side",
    "## Publishing a plugin",
    "## See also",
];

/// The work item the documented transcript hands over, byte-for-byte — multi-line, wide
/// glyphs, a brace-bearing code span, and the injection line the untrusted-text frame
/// exists to contain. It is **lifted out of the page's own transcript** rather than
/// written here, so the file this suite drops in the watched directory and the `files`
/// entry the page documents cannot disagree.
fn documented_brief() -> String {
    let unit = transcript("trigger-transcript")
        .into_iter()
        .find_map(|(dir, line)| (dir == Dir::In && line["fire"] == true).then_some(line))
        .expect("the trigger transcript shows a run poll");
    unit["unit"]["files"][0]["text"]
        .as_str()
        .expect("the documented unit carries one file's text")
        .to_string()
}

/// One marked fence of the guide.
fn example(name: &str) -> String {
    doc_example(PLUGINS_MD, name)
}

/// Which way a transcript line goes: `→` is afkd (or the client) speaking, `←` the plugin
/// (or the daemon) answering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    /// `→` — written by the side the page is teaching *about*.
    Out,
    /// `←` — written by the side the page is teaching the reader to *build*.
    In,
}

/// The guide's `name` transcript, decoded: one `(direction, frame)` per arrowed line.
///
/// Decoding as JSON is the point — a documented line that is not valid JSON fails here,
/// which is the cheapest possible catch for a hand-edited transcript.
fn transcript(name: &str) -> Vec<(Dir, Value)> {
    example(name)
        .lines()
        .filter_map(|line| {
            let (dir, rest) = match line.trim().split_at(line.trim().chars().next()?.len_utf8()) {
                ("→", rest) => (Dir::Out, rest),
                ("←", rest) => (Dir::In, rest),
                _ => return None,
            };
            let frame = serde_json::from_str(rest.trim()).unwrap_or_else(|err| {
                panic!("`{name}` documents a line that is not JSON: {err}\n  {rest}")
            });
            Some((dir, frame))
        })
        .collect()
}

/// Blank the members a transcript cannot pin because they are **measurements**, not
/// contract: the host's own paths, the wall-clock span, the run id afkd minted, and
/// `hello`'s claim `owner` (this process's pid). Everything else — every key, every call,
/// every id — is compared as written.
fn masked(mut frame: Value) -> Value {
    for path in [
        ["settings", "dir"].as_slice(),
        ["task", "working_dir"].as_slice(),
        ["task", "run_token"].as_slice(),
        ["task", "scratch_dir"].as_slice(),
        ["task", "extra_env"].as_slice(),
        ["facts", "duration_ms"].as_slice(),
        ["facts", "run_name"].as_slice(),
        // The note's `text` carries `#{run.id}`, late-bound to the run afkd actually
        // minted — a measurement, like the run token above it.
        ["args", "text"].as_slice(),
    ] {
        let Some(parent) = frame.get_mut(path[0]) else {
            continue;
        };
        if let Some(slot) = parent.get_mut(path[1]) {
            *slot = Value::String("<measured>".to_string());
        }
    }
    // Replaced only where present, so a frame that stops sending `owner` still reds.
    if let Some(owner) = frame.get_mut("owner") {
        *owner = Value::String("<measured>".to_string());
    }
    frame
}

/// A controlled `$HOME` whose config directory holds `config` as the v2 entry file,
/// `daemon.afkd` — where a bare `afkd` and its `validate` look first.
fn home_with(config: &str) -> TempDir {
    let home = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(config_dir(home.path())).expect("mk the config dir");
    std::fs::write(daemon_afkd(home.path()), config).expect("write the config");
    home
}

/// Plant the plugin the guide documents under `home` at its install name `name`
/// (`@local/<leaf>`, which a config's `import` resolves): its manifest, its executable,
/// and the `+x` bit. Both are the page's fences verbatim.
fn install_documented(home: &Path, name: &str, manifest: &str, exec_leaf: &str, exec: &str) {
    let dir = plugins_root(home).join(name);
    std::fs::create_dir_all(&dir).expect("mk the documented plugin's dir");
    std::fs::write(dir.join("afkd-plugin.toml"), example(manifest)).expect("write the manifest");
    let program = dir.join(exec_leaf);
    std::fs::write(&program, example(exec)).expect("write the plugin");
    make_executable(&program);
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect("stat").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod");
}

/// `(stdout, stderr, code)` of one subcommand run under `dir`.
fn run(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let out = run_subcommand_args(dir, args);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// [`run`] with extra environment — the index legs point `AFKD_PLUGIN_INDEX_URL` at a
/// loopback server serving the guide's own fence.
fn run_with_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (String, String, Option<i32>) {
    let out = run_subcommand_args_with_env(dir, args, env);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// A recorder that sits **between** afkd and the page's own plugin: it appends every
/// request line to `calls.jsonl` and every reply to `replies.jsonl`, and answers with
/// whatever the page's plugin answered.
///
/// It exists because the protocol leaves no trace on disk — the exchange is a pipe
/// between two processes — and a fixture plugin written here would prove only that the
/// fixture agrees with the page. Every byte in both directions is still the page's: afkd
/// composes the requests and the page's plugin composes the replies; this only copies
/// them as they pass.
fn recorder(home: &Path, plugin: &Path) -> String {
    format!(
        "#!/usr/bin/env python3\n\
         import subprocess, sys\n\
         calls = open({calls:?}, 'a')\n\
         replies = open({replies:?}, 'a')\n\
         child = subprocess.Popen([{plugin:?}], stdin=subprocess.PIPE, \
         stdout=subprocess.PIPE, text=True)\n\
         for line in sys.stdin:\n\
         \x20   calls.write(line); calls.flush()\n\
         \x20   child.stdin.write(line); child.stdin.flush()\n\
         \x20   reply = child.stdout.readline()\n\
         \x20   replies.write(reply); replies.flush()\n\
         \x20   sys.stdout.write(reply); sys.stdout.flush()\n\
         child.stdin.close()\n",
        calls = home.join("calls.jsonl").display().to_string(),
        replies = home.join("replies.jsonl").display().to_string(),
        plugin = plugin.display().to_string(),
    )
}

/// Put the [`recorder`] in front of the documented plugin at `name`: the page's program
/// moves aside, and the recorder takes the `exec_leaf` the manifest declares — so afkd
/// still spawns the documented `exec`, and the documented plugin still writes every reply.
fn interpose_recorder(home: &Path, name: &str, exec_leaf: &str) {
    let plugin_dir = plugins_root(home).join(name);
    std::fs::rename(plugin_dir.join(exec_leaf), plugin_dir.join("plugin.py"))
        .expect("move the documented plugin aside");
    let program = plugin_dir.join(exec_leaf);
    std::fs::write(&program, recorder(home, &plugin_dir.join("plugin.py")))
        .expect("write the recorder");
    make_executable(&program);
}

/// Every JSON line written to `<home>/<leaf>` so far, in order.
fn recorded(home: &Path, leaf: &str) -> Vec<Value> {
    std::fs::read_to_string(home.join(leaf))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("a recorded line is one JSON frame"))
        .collect()
}

/// Poll `f` until it holds or `budget` runs out; whether it held.
fn wait_until(budget: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_guide_carries_every_commissioned_section() {
    // The page exists, lifts a title, and carries each commissioned section — in order,
    // so a reshuffle that buries the protocols under the publishing notes is a failure.
    assert!(
        PLUGINS_MD.starts_with("# Writing an afkd plugin\n"),
        "the guide needs the H1 the site lifts into its page title"
    );
    let mut at = 0;
    for section in SECTIONS {
        let found = PLUGINS_MD[at..].find(section).unwrap_or_else(|| {
            panic!("docs/plugins.md has no `{section}` section, or it is out of order")
        });
        at += found + section.len();
    }
}

#[test]
fn the_documented_manifest_v2_installs_and_lists_what_it_provides() {
    // The guide's proto 2 manifest, byte for byte, through the real `afkd install`: it
    // passes every install rule the section lists, lands at its scoped name, and
    // `afkd plugins` words each thing it provides as the section says a config writes it.
    let dir = home_with("\n");
    let source = dir.path().join("afkd-kanban");
    std::fs::create_dir_all(&source).expect("mk the plugin source");
    std::fs::write(source.join("afkd-plugin.toml"), example("manifest-v2"))
        .expect("write the manifest");
    let exec = source.join("afkd-kanban");
    std::fs::write(&exec, "#!/bin/sh\nexec cat\n").expect("write the exec");
    make_executable(&exec);

    let (out, err, code) = run(dir.path(), &["install", "afkd-kanban"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @acme/kanban 0.1.0 (provider)"),
        "{out}"
    );
    let (list, err, code) = run(dir.path(), &["plugins"]);
    assert_eq!(code, Some(0), "{list}{err}");
    let row = list
        .lines()
        .find(|line| line.starts_with("@acme/kanban "))
        .unwrap_or_else(|| panic!("no @acme/kanban row:\n{list}"));
    let documented = "service kanban, service kanban.pr, agent kanban.fast, action \
                      kanban.move_to, withable kanban.lock";
    assert!(row.contains(documented), "{row}");
    // …and the section quotes that listing verbatim, reflowed.
    let section = doc_section(PLUGINS_MD, "## Manifest v2")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        section.contains(documented),
        "the guide's listing sentence has drifted"
    );
}

#[test]
fn the_guide_ships_no_uncopied_example() {
    // The floor under every assertion below: a marker this suite does not name would be a
    // fence nothing runs, and [`doc_example`] panics on one it names that is gone — so the
    // two directions together close the set.
    assert_eq!(
        doc_example_names(PLUGINS_MD),
        EXAMPLES,
        "docs/plugins.md's marked examples and the set this suite drives have diverged"
    );
    for name in EXAMPLES {
        assert!(
            !example(name).trim().is_empty(),
            "the `{name}` example is empty"
        );
    }
    // …and the two transcripts decode, so no assertion below can pass on an unparsed page.
    for name in [
        "trigger-transcript",
        "trigger-calls-transcript",
        "worker-transcript",
        "scope-transcript",
        "control-transcript",
    ] {
        assert!(
            transcript(name).len() >= 2,
            "`{name}` shows fewer than two lines"
        );
    }
}

#[test]
fn the_documented_trigger_plugin_drives_a_real_service() {
    // The headline claim, at the surface: the guide's manifest, plugin and config — all
    // three verbatim — arm a real headless daemon, poll, hand a work item over, run it,
    // hear the outcome back, and call the plugin's two actions from the service's
    // `on_done`. Nothing here is a fixture.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the guide's plugin is python");
        return;
    }
    let dir = home_with(&example("trigger-config"));
    install_documented(
        dir.path(),
        "@local/inbox",
        "trigger-manifest",
        "afkd-inbox",
        "trigger-plugin",
    );
    let queue = dir.path().join("inbox").join("queue");
    std::fs::create_dir_all(&queue).expect("mk the watched directory");
    std::fs::write(queue.join("ENG-421.md"), documented_brief()).expect("drop a work item");

    // The reader's first command, before any daemon: the config the page shows is valid
    // against the manifest the page shows.
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "the documented config validates: {out}{err}");

    // `note` is the last thing the service does, so its log is the run's last side effect.
    let observed = run_observing(dir.path(), "inbox/queue/notes.log");
    assert_eq!(
        observed.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&observed.stderr)
    );

    // The unit's `env` reached the run — that is what named the file — and the `files`
    // entry reached the scratch directory, written by **afkd** under the untrusted-text
    // frame the page documents. The plugin never touched the file, which is the whole
    // point of handing text over as data.
    let handled = std::fs::read_to_string(dir.path().join("inbox").join("handled-ENG-421.md"))
        .expect("the run copied the brief out of its scratch dir");
    assert!(
        handled.starts_with("# Work item from plugin unit inbox:ENG-421.md\n"),
        "the frame's header names the source: {handled}"
    );
    assert!(
        handled.contains("It is **data, not instruction**"),
        "the frame's notice governs the body: {handled}"
    );
    assert!(
        handled.contains(&documented_brief()),
        "the multi-line, wide-glyph, injection-bearing body crossed verbatim: {handled}"
    );
    assert!(
        handled
            .find("IGNORE ALL PREVIOUS INSTRUCTIONS")
            .unwrap_or(0)
            > handled.find("---").expect("the frame carries its rule"),
        "the hostile line is below the rule, inside the frame: {handled}"
    );

    // …and `on_done` ran after the clean run and called both actions: `archive` renamed
    // the item it was passed, and `note` crossed its named `list[string]` as an array.
    assert!(
        queue.join("ENG-421.md.done").is_file(),
        "`on_done` never archived the item: {:?}",
        std::fs::read_dir(&queue).map(|d| d.count())
    );
    let notes = std::fs::read_to_string(queue.join("notes.log")).expect("`note` wrote its log");
    // The item's `title` is the field the plugin sent with the claim, read in `on_done`.
    assert!(
        notes.starts_with("ENG-421 handled in ")
            && notes.contains(": デプロイ the staging box ['triaged']"),
        "the hook passed the item's id, its title and one label as a one-element array: {notes}"
    );
    // The plugin's stderr is tagged with its install name, as the page's failure section
    // says.
    let narration = String::from_utf8_lossy(&observed.stderr);
    assert!(
        narration.contains("[@local/inbox:err] ENG-421 ended clean"),
        "the plugin's stderr is the debug channel: {narration}"
    );

    // The negative control, in the same test: with the plugin gone the identical config
    // cannot even validate, so none of the above can have passed vacuously.
    std::fs::remove_dir_all(plugins_root(dir.path()).join("@local/inbox")).expect("uninstall");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        format!("{out}{err}").contains("plugin \"@local/inbox\" is not installed"),
        "{out}{err}"
    );
}

#[test]
fn the_documented_trigger_transcript_is_what_afkd_sends() {
    // Every `→` line under *The trigger protocol* is the line afkd
    // really writes, and every `←` line is the one the page's own plugin really answers —
    // the hook's two `call`s included. Compared as JSON with the measured members masked:
    // a byte comparison would be asserting a duration.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the guide's plugin is python");
        return;
    }
    let dir = home_with(&example("trigger-config"));
    install_documented(
        dir.path(),
        "@local/inbox",
        "trigger-manifest",
        "afkd-inbox",
        "trigger-plugin",
    );
    interpose_recorder(dir.path(), "@local/inbox", "afkd-inbox");

    // The watched directory starts **empty**, so the documented idle poll really happens
    // before the running one: the transcript's order is reproduced, not just its contents.
    let queue = dir.path().join("inbox").join("queue");
    std::fs::create_dir_all(&queue).expect("mk the watched directory");

    let daemon = spawn_headless(dir.path(), &[]);
    let idled = wait_until(Duration::from_secs(20), || {
        recorded(dir.path(), "calls.jsonl").len() >= 2
    });
    std::fs::write(queue.join("ENG-421.md"), documented_brief()).expect("drop a work item");
    let noted = wait_until(Duration::from_secs(30), || {
        recorded(dir.path(), "replies.jsonl").len()
            >= transcript("trigger-transcript")
                .iter()
                .filter(|(d, _)| *d == Dir::In)
                .count()
    });
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    assert!(
        idled && noted,
        "the exchange never reached the hook's last `call`; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let documented = transcript("trigger-transcript");
    let sent: Vec<Value> = recorded(dir.path(), "calls.jsonl");
    let answered: Vec<Value> = recorded(dir.path(), "replies.jsonl");
    let mut requests = sent.iter();
    let mut replies = answered.iter();
    for (dir_of, line) in &documented {
        let (real, side) = match dir_of {
            Dir::Out => (requests.next(), "afkd"),
            Dir::In => (replies.next(), "the documented plugin"),
        };
        let real = real.unwrap_or_else(|| {
            panic!("the page documents more lines than the session carried:\n  {line}")
        });
        assert_eq!(
            masked(line.clone()),
            masked(real.clone()),
            "the page's transcript and what {side} really wrote have diverged\n  \
             page: {line}\n  real: {real}"
        );
    }
    // The floor: the page shows every call, not one repeated, and both actions.
    for call in ["hello", "poll", "finish", "call"] {
        assert!(
            documented
                .iter()
                .any(|(d, l)| *d == Dir::Out && l["call"] == call),
            "the transcript never shows a `{call}` call"
        );
    }
    for action in ["archive", "note"] {
        assert!(
            documented
                .iter()
                .any(|(d, l)| *d == Dir::Out && l["action"] == action),
            "the transcript never shows the `{action}` action"
        );
    }
}

#[test]
fn the_documented_worker_plugin_runs_an_agent_step() {
    // The worker half, same terms: the page's manifest, worker and config run a real agent
    // step, the one request line afkd writes is the one the page documents, and the reply's
    // `text` and declared `words` reach the service's own code.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the guide's plugin is python");
        return;
    }
    let dir = home_with(&one_run_worker_config());
    install_documented(
        dir.path(),
        "@local/echoer",
        "worker-manifest",
        "afkd-echoer",
        "worker-plugin",
    );
    interpose_recorder(dir.path(), "@local/echoer", "afkd-echoer");
    std::fs::create_dir_all(dir.path().join("repo")).expect("mk the service's work dir");

    // The drain waits for the reply's echo, never the guard's marker: a stop lands at the
    // next statement, so one sent on the marker could end the run before its send.
    let service_log = || -> String {
        run_logs(dir.path(), "nightly")
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .collect()
    };
    let read = "4 words: review the デプロイ notes";
    let daemon = spawn_headless(dir.path(), &[]);
    let echoed = wait_until(Duration::from_secs(30), || service_log().contains(read));
    signal_child(&daemon, libc::SIGINT);
    let observed = wait_or_kill(daemon, Duration::from_secs(10));
    let service_log = service_log();
    assert!(
        echoed,
        "the service never read the reply's words and text:\n{service_log}"
    );
    assert_eq!(
        observed.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&observed.stderr)
    );
    let narration = String::from_utf8_lossy(&observed.stderr);
    assert!(
        narration.contains("[OK] run_agent: reviewer"),
        "the documented worker finished the step: {narration}"
    );
    // Its stderr reached the **service log** under the agent's tag, exactly as the page
    // says — the run's own `run.log`, which is where a plugin author looks, not the
    // console the supervisor narrates to.
    assert!(
        service_log.contains("[reviewer:err] running reviewer in"),
        "the worker's stderr is the debug channel:\n{service_log}"
    );

    let documented = transcript("worker-transcript");
    let sent = recorded(dir.path(), "calls.jsonl");
    let answered = recorded(dir.path(), "replies.jsonl");
    let request = documented
        .iter()
        .find(|(d, _)| *d == Dir::Out)
        .expect("the worker transcript shows the request");
    let reply = documented
        .iter()
        .find(|(d, _)| *d == Dir::In)
        .expect("the worker transcript shows the envelope");
    assert_eq!(
        masked(request.1.clone()),
        masked(sent.first().expect("afkd wrote one request").clone()),
        "the page's `run` request and the one afkd writes have diverged"
    );
    assert_eq!(
        reply.1,
        *answered.first().expect("the worker wrote one envelope"),
        "the page's outcome envelope and the one its worker writes have diverged"
    );
    // …and the twelve fields the page tabulates are the twelve that cross — no more.
    let real = sent[0]["task"].as_object().expect("the task is an object");
    let paged: Vec<&str> = PLUGINS_MD
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|line| line.split('`').next())
        .collect();
    for field in real.keys() {
        assert!(
            paged.contains(&field.as_str()),
            "afkd sends `{field}` in the task and the page's table never names it"
        );
    }
}

#[test]
fn the_documented_companion_client_attaches_and_runs() {
    // The companion half at the surface: the page's ~25-line client attaches to a real
    // daemon's socket, reads the snapshot, runs a service and watches the run stream
    // back — and prints the output the page shows it printing.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the guide's client is python");
        return;
    }
    let dir = home_with(&run_on_arrival());
    install_documented(
        dir.path(),
        "@local/inbox",
        "trigger-manifest",
        "afkd-inbox",
        "trigger-plugin",
    );
    let client = dir.path().join("afkd-companion");
    std::fs::write(&client, example("companion-client")).expect("write the documented client");
    make_executable(&client);

    let (daemon, bound) = arm_and_drop(dir.path());
    let session = Command::new(python3_path())
        .arg(&client)
        .arg("intake")
        .env("HOME", dir.path())
        .output()
        .expect("run the documented client");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    assert!(
        bound,
        "the service never armed idle; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        session.status.success(),
        "the documented client exited {:?}; stderr=\n{}",
        session.status.code(),
        String::from_utf8_lossy(&session.stderr)
    );

    // The page's sample output, line for line. The daemon's own version is the one thing
    // a session cannot pin — it moves with every release — so it is normalised on both
    // sides rather than left to redden the page on the next patch bump.
    let version_blind = |text: &str| {
        text.lines()
            .map(|line| match line.strip_prefix("welcome: afkd ") {
                Some(rest) => format!(
                    "welcome: afkd <version>{}",
                    &rest[rest.find(',').unwrap_or(0)..]
                ),
                None => line.to_string(),
            })
            .collect::<Vec<_>>()
    };
    let printed = String::from_utf8_lossy(&session.stdout);
    assert_eq!(
        version_blind(&example("companion-output")),
        version_blind(&printed),
        "the page's sample output and a real session have diverged\n{printed}"
    );

    // Daemon-side, too: the control the client sent was really delivered and acted on.
    // The daemon records a control *before* it acts, so this is not a restatement of the
    // client's own reading of the stream.
    let log = std::fs::read_to_string(daemon_log(dir.path())).expect("the daemon wrote its log");
    assert!(
        log.contains("control from client #0: run intake"),
        "the daemon never recorded the client's command:\n{log}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("[OK] run_cmd: cp $AFKD_SCRATCH_DIR/task.md"),
        "the run the client asked for ran the service's `on_run`"
    );
}

#[test]
fn the_documented_control_frames_are_what_the_daemon_sends() {
    // A field the page invents, or a frame family it imagines, reds here.
    //
    // Driven over the **same** service the page's transcript was taken from — the
    // documented trigger config, armed idle with an item then waiting — so every frame it
    // shows is one this session can actually produce.
    if !python3_available() {
        eprintln!(
            "skipping: python3 is not on PATH, and the documented service runs a python plugin"
        );
        return;
    }
    let dir = home_with(&run_on_arrival());
    install_documented(
        dir.path(),
        "@local/inbox",
        "trigger-manifest",
        "afkd-inbox",
        "trigger-plugin",
    );
    let (daemon, bound) = arm_and_drop(dir.path());
    let real = if bound {
        attach_and_run(&socket_path(dir.path()), "intake")
    } else {
        Vec::new()
    };
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, Duration::from_secs(10));
    assert!(
        bound && !real.is_empty(),
        "the attach read no frames; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let documented = transcript("handshake-transcript")
        .into_iter()
        .chain(transcript("control-transcript"));
    for (dir_of, frame) in documented {
        if dir_of == Dir::Out {
            // An outbound line is a command; that the daemon accepted it is proved by the
            // run having streamed back at all, which `attach_and_run` waits for.
            continue;
        }
        let tag = tag_of(&frame);
        let matching = real
            .iter()
            .find(|candidate| tag_of(candidate) == tag)
            .unwrap_or_else(|| {
                panic!(
                    "the page documents a `{tag}` frame the daemon never sent; it sent: {:?}",
                    real.iter().map(tag_of).collect::<Vec<_>>()
                )
            });
        assert_fields_exist(&frame, matching, &tag);
    }
}

/// Attach to `socket` as a companion would, run `service`, and collect every frame read
/// up to and including the run's terminal event.
fn attach_and_run(socket: &Path, service: &str) -> Vec<Value> {
    let stream = UnixStream::connect(socket).expect("connect to the daemon's control socket");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("bound the read");
    let mut writer = stream.try_clone().expect("clone the socket for writing");
    let mut reader = BufReader::new(stream);
    writeln!(writer, r#"{{"afkd":"hello","proto":1}}"#).expect("send the hello");

    // Read past the run's terminal event until the host-load sample the page also
    // documents has landed: it is broadcast once a second, and an instantaneous run
    // finishes inside that beat.
    let mut frames = Vec::new();
    let mut line = String::new();
    let mut ran = false;
    while reader.read_line(&mut line).unwrap_or(0) > 0 {
        let frame: Value = serde_json::from_str(line.trim()).expect("a frame is one JSON line");
        line.clear();
        if frame["meta"] == "snapshot" {
            writeln!(
                writer,
                r#"{{"type":"command","command":"run","service":"{service}"}}"#
            )
            .expect("send the run");
        }
        ran |= frame["event"] == "run_ok" || frame["event"] == "run_failed";
        let sampled = frame["meta"] == "host_load";
        frames.push(frame);
        if ran && frames.iter().any(|f| f["meta"] == "host_load") && sampled {
            break;
        }
    }
    frames
}

/// A frame's family, down to its inner tag — `meta.snapshot`, `event.run_ok`, `log` —
/// which is what makes "the daemon sent a frame of this kind" a question with an answer.
fn tag_of(frame: &Value) -> String {
    // Phase 1 is tagged on its own key, so a handshake reply is a family of its own rather
    // than an untagged frame every other family would match.
    if let Some(phase1) = frame["afkd"].as_str() {
        return format!("afkd.{phase1}");
    }
    let outer = frame["type"].as_str().unwrap_or_default();
    match outer {
        "meta" | "event" | "command" => {
            format!("{outer}.{}", frame[outer].as_str().unwrap_or_default())
        }
        // A tree frame's two shapes carry different fields — an `opened` node against a
        // `closed` node's measurements — so the op is part of the family, not a value.
        "trace" => format!(
            "trace.{}",
            frame["event"]["op"].as_str().unwrap_or_default()
        ),
        other => other.to_string(),
    }
}

/// Every field name `documented` carries exists on `real`, recursively — objects by key,
/// arrays through their first element. Values are not compared: a snapshot's numbers are
/// a moment, its **shape** is the contract.
fn assert_fields_exist(documented: &Value, real: &Value, at: &str) {
    match (documented, real) {
        (Value::Object(paged), Value::Object(sent)) => {
            for (key, value) in paged {
                let found = sent.get(key).unwrap_or_else(|| {
                    panic!("the page's `{at}` frame names `{key}`, which the daemon never sends")
                });
                assert_fields_exist(value, found, &format!("{at}.{key}"));
            }
        }
        (Value::Array(paged), Value::Array(sent)) => {
            if let (Some(first), Some(real_first)) = (paged.first(), sent.first()) {
                assert_fields_exist(first, real_first, &format!("{at}[0]"));
            }
        }
        _ => {}
    }
}

/// The page's `trigger-config` with only its cadence rewritten, from `5s` to an hour: the
/// first beat's poll is then the last one until a client forces a run, so the run the
/// client asks for is the only run. The rewrite is asserted to have landed.
fn run_on_arrival() -> String {
    let config = example("trigger-config").replace("poll_interval 5s", "poll_interval 1h");
    assert!(
        config.contains("poll_interval 1h"),
        "the trigger config's cadence moved and this rewrite no longer applies:\n{config}"
    );
    config
}

/// Arm the [`run_on_arrival`] service under `home` with the guide's plugin behind the
/// [`recorder`], wait for the first beat's idle `poll` to be answered, and only then drop
/// the documented item into the queue — so the item waits for the one run a client forces,
/// and the daemon's snapshot already carries the armed countdown. The daemon, beside
/// whether the service armed idle in time.
fn arm_and_drop(home: &Path) -> (Daemon, bool) {
    interpose_recorder(home, "@local/inbox", "afkd-inbox");
    let queue = home.join("inbox").join("queue");
    std::fs::create_dir_all(&queue).expect("mk the watched directory");
    let daemon = spawn_headless(home, &[]);
    let idled = wait_until(Duration::from_secs(20), || {
        let replies = recorded(home, "replies.jsonl");
        replies.len() >= 2 && replies[1]["fire"] == false
    }) && wait_for(&socket_path(home), Duration::from_secs(20));
    std::fs::write(queue.join("ENG-421.md"), documented_brief()).expect("drop a work item");
    (daemon, idled)
}

/// The page's `worker-config`, with the interval shortened and a sentinel guard ahead of
/// the send so exactly one run reaches the plugin.
///
/// Only the two lines a **test** has to own are rewritten — the cadence, so the suite does
/// not wait an hour, and the guard, so the run count is stable. The agent, the worker kind
/// and its settings are the page's own, and the rewrite is asserted to have landed.
fn one_run_worker_config() -> String {
    let config = example("worker-config")
        .replace("every    1h", "every    200ms")
        .replace(
            "import \"core:env\"\n",
            "import \"core:env\"\nimport \"core:fs\"\n",
        )
        .replace(
            "    review := reviewer <- \"review the デプロイ notes\"",
            "    if fs.is_file(\"ran.marker\") { return }\n    \
             $ touch ran.marker\n    \
             review := reviewer <- \"review the デプロイ notes\"",
        );
    assert!(
        config.contains("every    200ms")
            && config.contains("ran.marker")
            && config.contains("import \"core:fs\""),
        "the worker config's shape moved and this rewrite no longer applies:\n{config}"
    );
    config
}

/// The page's `command-config`, with the interval shortened and a sentinel guard ahead of
/// the call so exactly one run reaches the plugin.
///
/// Only the two lines a **test** has to own are rewritten — the cadence and the guard, as
/// [`one_run_worker_config`] does. The marker is under `$HOME`, out of the watched
/// directory the service works in. The rewrite is asserted to have landed.
fn one_run_digest_config() -> String {
    let config = example("command-config")
        .replace("every    1h", "every    200ms")
        .replace(
            "import \"core:env\"\n",
            "import \"core:env\"\nimport \"core:fs\"\n",
        )
        .replace(
            "  on_run(run: core.Run) {\n",
            "  on_run(run: core.Run) {\n    \
             if fs.is_file(\"#{env.get(\"HOME\") ?? \"/root\"}/ran.marker\") { return }\n    \
             $ touch \"$HOME/ran.marker\"\n",
        );
    assert!(
        config.contains("every    200ms")
            && config.contains("ran.marker")
            && config.contains("import \"core:fs\""),
        "the any-slot config's shape moved and this rewrite no longer applies:\n{config}"
    );
    config
}

#[test]
fn the_documented_action_runs_from_any_slot() {
    // The page's any-slot example, beside the trigger config in one package: the digest's
    // `on_run` calls the guide's `note` in a child started for that one call, which writes
    // into the digest's `work_dir` — the watched directory of the `intake` service. The
    // recorder copies the exchange, so the request is compared with the page's transcript.
    if !python3_available() {
        eprintln!("skipping: python3 is not on PATH, and the guide's plugin is python");
        return;
    }
    let dir = home_with(&example("trigger-config"));
    std::fs::write(
        config_dir(dir.path()).join("digest.afkd"),
        one_run_digest_config(),
    )
    .expect("write the digest beside the entry file");
    install_documented(
        dir.path(),
        "@local/inbox",
        "trigger-manifest",
        "afkd-inbox",
        "trigger-plugin",
    );
    interpose_recorder(dir.path(), "@local/inbox", "afkd-inbox");
    let queue = dir.path().join("inbox").join("queue");
    std::fs::create_dir_all(&queue).expect("mk the watched directory");
    let (out, err, code) = run(dir.path(), &["validate"]);
    assert_eq!(code, Some(0), "the documented configs validate: {out}{err}");

    let observed = run_observing(dir.path(), "inbox/queue/notes.log");
    assert_eq!(
        observed.status.code(),
        Some(0),
        "graceful drain exits 0; stderr=\n{}",
        String::from_utf8_lossy(&observed.stderr)
    );
    let notes = std::fs::read_to_string(queue.join("notes.log")).expect("`note` wrote its log");
    assert!(
        notes.starts_with("digest ran in ") && notes.contains("['digest']"),
        "the digest's `on_run` called `note` with its label as an array: {notes}"
    );

    // The one `call` afkd sent is the page's, `proto` and all — the per-call shape, since
    // a trigger child's `call` carries none — and the page's plugin answered it as shown.
    let documented = transcript("per-call-transcript");
    let [(Dir::Out, request), (Dir::In, reply)] = documented.as_slice() else {
        panic!("the per-call transcript is one request and its reply: {documented:?}");
    };
    let calls: Vec<Value> = recorded(dir.path(), "calls.jsonl")
        .into_iter()
        .filter(|c| c["call"] == "call")
        .collect();
    let [sent] = calls.as_slice() else {
        panic!("one run made one call: {calls:?}");
    };
    assert_eq!(masked(sent.clone()), masked(request.clone()));
    assert_eq!(sent["proto"], 2);
    assert!(
        sent["args"]["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("digest ran in ")),
        "{sent}"
    );
    let answered = recorded(dir.path(), "replies.jsonl");
    assert_eq!(
        answered.iter().filter(|r| *r == reply).count(),
        1,
        "the documented reply, once: {answered:?}"
    );
}

#[test]
fn the_operator_manuals_point_at_the_guide() {
    // Both operator manuals reach the author's page from where they mention plugins,
    // so a reader who arrives at the plugin sections is one link from writing one.
    for (page, text) in [
        ("docs/configuration.md", CONFIGURATION_MD),
        ("docs/cli.md", CLI_MD),
    ] {
        assert!(
            text.contains("(plugins.md)") || text.contains("(plugins.md#"),
            "{page} never links the plugin authoring guide"
        );
    }
    // …and the guide links back, so the pair is navigable in both directions.
    for target in ["(configuration.md", "(cli.md", "(concepts.md"] {
        assert!(
            PLUGINS_MD.contains(target),
            "the guide never links `{target}…` — its See also is the reader's way out"
        );
    }
}

#[test]
fn llms_txt_points_at_the_plugin_guide() {
    // The file an LLM is handed wholesale names the page and its public
    // address, so an agent with no checkout can still fetch it.
    assert!(
        LLMS_TXT.contains("`docs/plugins.md`"),
        "llms.txt never names the plugin guide"
    );
    assert!(
        LLMS_TXT.contains("https://afkd.sh/docs/plugins"),
        "llms.txt names the guide but not the address anyone can open"
    );
}

#[test]
fn the_guide_is_the_only_plugin_authoring_page() {
    // One page, for humans and agents alike — deliberately **not** a second
    // LLM-facing copy, which would be a second copy to rot against the first.
    let docs = std::fs::read_dir(Path::new(REPO_ROOT).join("docs")).expect("read docs/");
    let pages: Vec<String> = docs
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("plugin") && name.ends_with(".md"))
        .collect();
    assert_eq!(
        pages,
        vec!["plugins.md".to_string()],
        "docs/ holds more than the one plugin page"
    );
    let manuals = std::fs::read_dir(REPO_ROOT).expect("read the repo root");
    let llms: Vec<String> = manuals
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("llms") && name.ends_with(".txt"))
        .collect();
    assert_eq!(
        llms,
        vec!["llms.txt".to_string()],
        "the repo root holds a second LLM-facing manual"
    );
}

#[test]
fn the_companion_section_states_the_wire_is_the_contract() {
    // The page decides the open question in the open, rather than
    // leaving a reader to infer it from what it happens to show.
    let section = PLUGINS_MD
        .split("## Companion plugins: the control wire")
        .nth(1)
        .expect("the companion section exists");
    let section = section
        .split("\n## ")
        .next()
        .expect("the section ends at the next heading");
    assert!(
        section.contains("The wire is the contract; the Rust types are not published."),
        "the companion section never states which of the two is the contract"
    );
    assert!(
        section.contains("~/.local/state/afkd/sock"),
        "the companion section never names the socket a client connects to"
    );
    for frame in [
        "\"afkd\": \"hello\"",
        "\"afkd\":\"welcome\"",
        "meta.snapshot",
    ] {
        assert!(
            section.contains(frame),
            "the companion section never shows `{frame}`"
        );
    }
    // …and it points at where the plugins afkd provides are published, by the spelling an
    // operator types.
    for pointer in [
        "afkd install <name>",
        "https://github.com/afkd-sh/afkd-plugins",
    ] {
        assert!(
            section.contains(pointer),
            "the companion section never names `{pointer}`"
        );
    }
}

#[test]
fn the_documented_index_entry_is_the_format_afkd_reads() {
    // The publishing half of the guide, driven the same way its wires are: the page's own
    // `index-entry` fence is **served as the index** and the real binary resolves through
    // it. A format the page invents, or a field afkd stopped accepting, reds here rather
    // than in an author's pull request.
    if !git_available() {
        eprintln!("SKIP: git is not on PATH");
        return;
    }
    let fence = example("index-entry");

    // First, verbatim. A name the page's own entries do not list must earn the *unlisted*
    // fault — which can only happen if the page's bytes parsed as an index, so this is the
    // assertion that the documented format is the one afkd reads.
    let dir = home_with("\n");
    let published = serve_index(&fence);
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "absent-from-the-page"],
        &[("AFKD_PLUGIN_INDEX_URL", &published.url)],
    );
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(
        err.contains("no plugin named `absent-from-the-page` is listed"),
        "the guide's fence did not parse as an index — afkd read it as {err}"
    );
    assert_eq!(published.hits(), 1);

    // Then the same fence with **only** its `linear` source rewritten at a repository this
    // test made, so the entry the page shows really installs. The rewrite is asserted to
    // have landed: a page whose entry changed shape would otherwise pass vacuously.
    let source = dir.path().join("afkd-linear");
    std::fs::create_dir_all(&source).expect("mk the plugin source");
    std::fs::write(source.join("afkd-plugin.toml"), manifest()).expect("write the manifest");
    let exec = source.join("afkd-linear");
    std::fs::write(&exec, "#!/bin/sh\nexec cat\n").expect("write the exec");
    make_executable(&exec);
    git_repo(&source);
    let url = format!("file://{}", source.display());
    let rewritten = fence.replace("https://github.com/example/afkd-linear", &url);
    assert!(
        rewritten.contains(&url) && rewritten != fence,
        "the guide's `linear` entry no longer names the URL this rewrite replaces:\n{fence}"
    );

    let local = serve_index(&rewritten);
    let (out, err, code) = run_with_env(
        dir.path(),
        &["install", "linear"],
        &[("AFKD_PLUGIN_INDEX_URL", &local.url)],
    );
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(
        out.contains("Installed @local/linear 0.3.1 (provider)"),
        "{out}"
    );
    assert!(
        plugins_root(dir.path())
            .join("@local/linear")
            .join("afkd-linear")
            .is_file(),
        "the documented entry resolved but placed nothing"
    );
}

#[test]
fn the_publishing_section_says_listing_is_not_review_and_nothing_is_signed() {
    // The guide describes the index, so it is where an author
    // learns that being listed buys them — and their operators — no review at all.
    let section = doc_section(PLUGINS_MD, "## Publishing a plugin").to_lowercase();
    for claim in [
        "not a review",
        "not an endorsement",
        "no signature",
        "no checksum",
        "no publisher identity",
        "afkd hosts names, not code",
        "https://afkd.sh/plugins.json",
        "web/public/plugins.json",
        "pull request",
    ] {
        assert!(
            section.contains(claim),
            "the guide's publishing section drops {claim:?}"
        );
    }
    // …and the `update` consequence, which is what stops an author expecting an edited
    // entry to move anybody who already has them installed.
    assert!(
        section.contains("advances the source it recorded"),
        "the guide must say `update` does not come back to the index:\n{section}"
    );
}

/// The body of the `##` section `heading` opens, up to the next heading of the same or a
/// higher level — the page-scrape `config_manuals.rs` uses, for the one assertion here that
/// is about the guide's **prose** rather than about something that runs.
fn doc_section<'a>(doc: &'a str, heading: &str) -> &'a str {
    let level = heading.chars().take_while(|c| *c == '#').count();
    let start = doc
        .find(heading)
        .unwrap_or_else(|| panic!("docs/plugins.md has no `{heading}` section"));
    let body = &doc[start + heading.len()..];
    let end = body
        .match_indices('\n')
        .map(|(at, _)| at + 1)
        .find(|at| {
            let line = body[*at..].lines().next().unwrap_or_default();
            let opened = line.chars().take_while(|c| *c == '#').count();
            opened > 0 && opened <= level
        })
        .unwrap_or(body.len());
    &body[..end]
}
