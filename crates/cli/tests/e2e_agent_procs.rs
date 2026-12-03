//! End-to-end tests for procs as an agent's tools (reference §7.6), through the real binary.
//!
//! A fake `claude` leads the child's `PATH`. Given the prompt `calls NAME`, it reads the
//! JSON-RPC lines of `NAME.calls` in its working directory and pipes them, after the
//! `initialize` and `tools/list` an MCP client opens with, into the tool server its
//! `--mcp-config` names, through the very bridge the real CLI would start, `afkd
//! tool-proxy`. What the server answers lands in `NAME.log`, and its argv in `NAME.args`
//! as one line of `[word]` cells. A line `#pause S` sleeps before the calls, and `#hold S`
//! keeps the bridge's input open S seconds after them. Among the calls, in their place, a
//! line `#await FILE` waits for FILE in the working directory, at most 30 s, and `#sleep S`
//! sleeps. Any other prompt is answered `inner said <prompt>`, the agent a tool's proc makes
//! of its own.
//!
//! Each test runs a script with `afkd FILE` under a temp `HOME` with no daemon, or a
//! service under the daemon, or both, and reads the answers back.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value as Json};
use tempfile::TempDir;

use crate::common::*;

/// A bounded budget for every wait, so a wedged run fails the test rather than hanging it.
const BUDGET: Duration = Duration::from_secs(30);

/// What a service's run writes once its sends are done.
const DONE: &str = "done.marker";

/// The fake `claude` the module doc describes.
const STUB: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo "afkd-stub-claude 0.0.0"; exit 0; fi
config=''; prev=''; prompt=''
for a in "$@"; do
  if [ "$prev" = "--mcp-config" ]; then config="$a"; fi
  prev="$a"; prompt="$a"
done
case "$prompt" in
  'calls '*)
    name=${prompt#calls }
    line=''
    for a in "$@"; do line="$line[$a]"; done
    printf '%s\n' "$line" > "$name.args"
    command=$(printf '%s' "$config" | sed -n 's/.*"command":"\([^"]*\)".*/\1/p')
    socket=$(printf '%s' "$config" | sed -n 's/.*"args":\["tool-proxy","\([^"]*\)"\].*/\1/p')
    pause=$(sed -n 's/^#pause //p' "$name.calls")
    hold=$(sed -n 's/^#hold //p' "$name.calls")
    {
      if [ -n "$pause" ]; then sleep "$pause"; fi
      printf '%s\n' '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"stub","version":"0"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"notifications/initialized"}'
      printf '%s\n' '{"jsonrpc":"2.0","id":"list","method":"tools/list"}'
      while IFS= read -r l; do
        case "$l" in
          '#await '*)
            f=${l#'#await '}; i=0
            while [ ! -e "$f" ] && [ "$i" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done
            ;;
          '#sleep '*) sleep "${l#'#sleep '}" ;;
          '#'*) ;;
          *) printf '%s\n' "$l" ;;
        esac
      done < "$name.calls"
      if [ -n "$hold" ]; then sleep "$hold"; fi
    } | "$command" tool-proxy "$socket" > "$name.log"
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done","num_turns":1}'
    ;;
  *)
    printf '{"type":"result","subtype":"success","is_error":false,"result":"inner said %s","num_turns":1}\n' "$prompt"
    ;;
esac
"#;

/// Where a run happens: a temp `HOME` with a `TMPDIR` in it, the fake CLI's dir, and a work
/// dir the agents and tools run in.
struct Place {
    home: TempDir,
    stubs: TempDir,
    work: PathBuf,
}

impl Place {
    fn new() -> Self {
        let home = TempDir::new().expect("a temp HOME");
        std::fs::create_dir(home.path().join("tmp")).expect("mk TMPDIR");
        let stubs = TempDir::new().expect("a dir for the fake CLI");
        write_executable(&stubs.path().join("claude"), STUB);
        let work = home.path().join("作業 ✓");
        std::fs::create_dir(&work).expect("mk the work dir");
        let work = work.canonicalize().expect("the work dir's real path");
        Self { home, stubs, work }
    }

    /// The child's `PATH`, the fake CLI first.
    fn path(&self) -> String {
        let host = std::env::var("PATH").unwrap_or_default();
        format!("{}:{host}", self.stubs.path().display())
    }

    /// Writes the calls the fake agent makes for the prompt `calls NAME`: each request
    /// one line, after the directives.
    fn calls(&self, name: &str, directives: &[&str], requests: &[Json]) {
        let lines: Vec<String> = directives
            .iter()
            .map(|line| (*line).to_owned())
            .chain(requests.iter().map(Json::to_string))
            .collect();
        self.lines(name, &lines);
    }

    /// Writes `lines` as the calls file of `calls NAME`, in order: requests, and the
    /// directives that stand between them.
    fn lines(&self, name: &str, lines: &[String]) {
        let text = lines.iter().fold(String::new(), |mut text, line| {
            let _ = writeln!(text, "{line}");
            text
        });
        std::fs::write(self.work.join(format!("{name}.calls")), text).expect("write the calls");
    }

    /// Writes the script `name` into the work dir, its placeholders filled.
    fn script(&self, name: &str, source: &str) -> PathBuf {
        let path = self.work.join(name);
        std::fs::write(&path, self.fill(source)).expect("write the script");
        path
    }

    /// `source` with `@WORK@`, `@STUBS@` and `@OUTSIDE@` replaced.
    fn fill(&self, source: &str) -> String {
        source
            .replace("@WORK@", &self.work.display().to_string())
            .replace("@STUBS@", &self.stubs.path().display().to_string())
            .replace("@OUTSIDE@", &self.outside().display().to_string())
    }

    /// A dir no jail here binds.
    fn outside(&self) -> PathBuf {
        self.home.path().join("outside")
    }

    /// `afk FILE` in the work dir, under this place's `HOME`, with no daemon.
    fn command(&self, script: &Path) -> Command {
        let mut cmd = Command::new(afk_path());
        clear_layout_env(&mut cmd)
            .current_dir(&self.work)
            .env("HOME", self.home.path())
            .env("TMPDIR", self.home.path().join("tmp"))
            .env("PATH", self.path())
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// Runs `script` to its end, within the budget.
    fn run(&self, script: &Path) -> Output {
        let child = self.command(script).spawn().expect("spawn afk FILE");
        finish(child, BUDGET)
    }

    /// Starts the afkd binary at `bin` as a daemon running `config`.
    fn daemon(&self, bin: &Path, config: &str) -> Daemon {
        let config_path = daemon_afk(self.home.path());
        std::fs::create_dir_all(config_path.parent().expect("a parent")).expect("mk config dir");
        std::fs::write(&config_path, self.fill(config)).expect("write the config");
        let path = self.path();
        spawn_headless_from(bin, self.home.path(), &[], &[("PATH", &path)])
    }

    /// Runs `config` as the daemon's until every `marker` is in the work dir.
    fn serve(&self, config: &str, markers: &[&str]) -> Output {
        let child = self.daemon(&afkd_path(), config);
        let appeared = markers
            .iter()
            .all(|marker| wait_for(&self.work.join(marker), BUDGET));
        let out = stop(child);
        assert!(
            appeared,
            "the runs never finished; stderr=\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// What the tool server answered the fake agent's `calls NAME`, one JSON value a line.
    fn answers(&self, name: &str) -> Vec<Json> {
        let path = self.work.join(format!("{name}.log"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("no answers at {}: {err}", path.display()));
        text.lines()
            .map(|line| serde_json::from_str(line).expect("each answer is JSON"))
            .collect()
    }

    /// The `[word]` cells of the fake agent's argv for `calls NAME`.
    fn argv(&self, name: &str) -> String {
        std::fs::read_to_string(self.work.join(format!("{name}.args"))).expect("the argv")
    }
}

/// Interrupts `daemon` and collects its output once it has drained.
fn stop(daemon: Daemon) -> Output {
    signal_child(&daemon, libc::SIGINT);
    wait_or_kill(daemon, Duration::from_secs(10))
}

/// Waits for `child` to exit within `budget`, else kills it, and collects its output.
fn finish(mut child: Child, budget: Duration) -> Output {
    let deadline = Instant::now() + budget;
    while child.try_wait().expect("poll the child").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("collect the output")
}

/// The answer to request `id`.
#[track_caller]
fn answer(answers: &[Json], id: impl Into<Json>) -> &Json {
    let id = id.into();
    answers
        .iter()
        .find(|answer| answer["id"] == id)
        .unwrap_or_else(|| panic!("no answer to {id}: {answers:#?}"))
}

/// The text a tool call's answer holds, and whether it is a tool error.
#[track_caller]
fn called(answers: &[Json], id: i64) -> (String, bool) {
    let result = &answer(answers, id)["result"];
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("a text answer to {id}: {result}"))
        .to_owned();
    (text, result["isError"] == true)
}

/// A `tools/call` request `id` of tool `name` with `arguments`.
fn call(id: i64, name: &str, arguments: &Json) -> Json {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    })
}

/// `<file>:<line>` of the first line of `path` holding `needle`, as a fault names it.
#[track_caller]
fn at(file: &str, path: &Path, needle: &str) -> String {
    let text = std::fs::read_to_string(path).expect("read the source");
    let line = text
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no line holds {needle:?}"));
    format!("{file}:{}", line + 1)
}

/// The procs the served agent is given: a check returning a struct, a refusal, a question
/// for an agent of its own, and a comment on a card an `fn.partial` sets.
const PROCS: &str = r##"
Check :: struct { name: str, ok: bool, log: str }

/// Runs one check and says whether it passed — 日本 ✓.
///
/// Parameters:
///   name : The check to run,
///          such as lint.
///
/// Returns whether it passed, and what it printed.
run_check :: proc(name: str) -> Check {
  match exec([ "printf", "checked %s", name ]) {
    Ok(r) => Check{ name, ok: true, log: r.stdout }
    Err(e) => Check{ name, ok: false, log: e.stdout }
  }
}

/// Refuses, always.
///
/// Parameters:
///   why : What to say.
refuse :: proc(why: str) {
  fail("no make: #{why}")
}

/// Consults an agent of its own.
///
/// Parameters:
///   question : What to ask it.
///
/// Returns its answer.
consult :: proc(question: str) -> str {
  inner := claude.agent[str](timeout=1m)
  match ask inner(question) {
    Ok(v) => v
    Err(e) => "inner failed: #{e.message}"
  }
}

/// Says a word about the card.
///
/// Parameters:
///   card : The card.
///   text : What to say about it.
///
/// Returns the card, and the text.
comment :: proc(card: str, text: str) -> str {
  "#{card}: #{text}"
}
"##;

/// The body that makes the served agent, binds the card into its tools, changes the card,
/// and calls the agent: its calls are `NAME`'s.
const SERVED_BODY: &str = r#"mut card := "card-1 — 日本"
fixer := claude.agent[str](
  allow=[ "Read" ],
  permission_mode=Plan,
  timeout=1m,
  tools=[ run_check, refuse, consult, fn.partial(comment, card=card) ],
)
card = "changed"
match ask fixer("calls NAME") {
  Ok(v) => io.println("agent said #{v}, card is #{card}")
  Err(e) => fail(e.message)
}"#;

/// The calls the served agent makes.
fn served_calls(place: &Place, name: &str) {
    place.calls(
        name,
        &[],
        &[
            call(1, "run_check", &json!({"name": "lint"})),
            call(2, "refuse", &json!({"why": "red — 赤"})),
            call(3, "consult", &json!({"question": "hello — 日本?"})),
            call(4, "comment", &json!({"text": "hi"})),
        ],
    );
}

/// `body` indented as a block's statements are.
fn indented(body: &str, depth: usize) -> String {
    let pad = "  ".repeat(depth);
    body.lines().fold(String::new(), |mut out, line| {
        let _ = writeln!(out, "{pad}{line}");
        out
    })
}

/// A script whose `main` runs `body`, with `decls` beside it: in a `jailed unconfined`
/// block unless `body` names a jail of its own, since an agent call needs a jail.
fn script(decls: &str, body: &str) -> String {
    let main = if body.contains("jailed ") {
        indented(body, 1)
    } else {
        format!("  jailed unconfined {{\n{}  }}\n", indented(body, 2))
    };
    format!(
        "import \"afkd\"; import \"ai:claude\"; import \"std:io\"; import \"std:env\"; \
         import \"std:fn\"\n{decls}\nmain :: proc() {{\n{main}}}\n"
    )
}

/// A service named `name` that runs `body` once in the work dir, then writes its marker,
/// with `settings` among its own: `jail unconfined` too unless `settings` names a jail.
fn service(name: &str, settings: &str, body: &str) -> String {
    let jail = if settings.contains("jail") {
        ""
    } else {
        "  jail      unconfined\n"
    };
    format!(
        "{name} :: service(interval) {{\n  every     100ms\n  work_dir  \"@WORK@\"\n  keep_runs Always\n{jail}{settings}\n  on_run proc(run: afkd.Run) {{\n    match sh(\"test ! -f {name}.{DONE}\") {{\n      Ok(_) => {{\n{}        $ touch {name}.{DONE}\n      }}\n      Err(_) => {{ }}\n    }}\n  }}\n}}\n",
        indented(body, 3)
    )
}

/// The imports a daemon config of services and agents takes.
const DAEMON_IMPORTS: &str =
    "import \"afkd\"; import \"svc:interval\"; import \"ai:claude\"; import \"std:io\"; \
     import \"std:fn\"\n";

/// Asserts what the served agent's `calls NAME` got back: each tool's description, its
/// parameters' texts and its `Returns` paragraph in the list, a bound parameter left out; the
/// check's struct as `json.encode` writes it; the refusal's reason as a tool error; the
/// inner agent's answer; and the bound card as it was when `fn.partial` ran.
#[track_caller]
fn assert_served(place: &Place, name: &str, file: &str, source: &Path) {
    let answers = place.answers(name);
    assert_eq!(
        answer(&answers, 0)["result"]["serverInfo"]["name"],
        "afkd",
        "{answers:#?}"
    );
    let tools = answer(&answers, "list")["result"]["tools"]
        .as_array()
        .expect("a list of tools")
        .clone();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(
        names,
        ["run_check", "refuse", "consult", "comment"],
        "every tool, in order"
    );
    assert_eq!(
        tools[0],
        json!({
            "name": "run_check",
            "description": "Runs one check and says whether it passed — 日本 ✓.\n\nReturns whether it passed, and what it printed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The check to run, such as lint."},
                },
                "required": ["name"],
                "additionalProperties": false,
            },
        }),
        "a tool's summary and Returns paragraph, and an item's wrapped lines on one line"
    );
    assert_eq!(
        tools[1]["description"], "Refuses, always.",
        "no Returns line for a proc that returns nothing"
    );
    assert_eq!(
        tools[3]["inputSchema"]["properties"],
        json!({"text": {"type": "string", "description": "What to say about it."}}),
        "the bound card is not the agent's to give"
    );
    assert_eq!(
        called(&answers, 1),
        (
            r#"{"name":"lint","ok":true,"log":"checked lint"}"#.to_owned(),
            false
        ),
        "the check's struct, as json.encode writes it"
    );
    assert_eq!(
        called(&answers, 2),
        (
            format!("{}: no make: red — 赤", at(file, source, "fail(\"no make")),
            true
        ),
        "the refusal's reason, as a tool error"
    );
    assert_eq!(
        called(&answers, 3),
        (r#""inner said hello — 日本?""#.to_owned(), false),
        "the answer of the agent the proc made"
    );
    assert_eq!(
        called(&answers, 4),
        (r#""card-1 — 日本: hi""#.to_owned(), false),
        "the card as it was when fn.partial ran"
    );
    // The agent may call every tool without a prompt, whatever its `allow` and mode say.
    let argv = place.argv(name);
    assert!(argv.contains("[--permission-mode][plan]"), "{argv}");
    assert!(argv.contains("[--mcp-config][{\"mcpServers\""), "{argv}");
    assert!(
        argv.contains("[--allowed-tools][Read][mcp__afkd]"),
        "{argv}"
    );
}

#[test]
fn a_script_serves_its_tools_with_no_daemon() {
    let place = Place::new();
    served_calls(&place, "served");
    let source = place.script(
        "served.afk",
        &script(PROCS, &SERVED_BODY.replace("NAME", "served")),
    );
    let out = place.run(&source);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout=\n{stdout}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("agent said done, card is changed"),
        "the script goes on past its failing tool: {stdout}"
    );
    assert_served(&place, "served", &source.display().to_string(), &source);
    // The server's private directory goes with the send.
    let left: Vec<String> = std::fs::read_dir(place.home.path().join("tmp"))
        .expect("TMPDIR")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("afkd-tools-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_service_serves_its_tools() {
    let place = Place::new();
    served_calls(&place, "served");
    let config = format!(
        "{DAEMON_IMPORTS}{PROCS}\n{}",
        service("worker", "", &SERVED_BODY.replace("NAME", "served"))
    );
    place.serve(&config, &["worker.done.marker"]);
    let source = daemon_afk(place.home.path());
    assert_served(&place, "served", &source.display().to_string(), &source);
}

/// The procs names hold as tools: a sum, a scale, a double and a greeting, each described,
/// and a constant that scales by ten.
const HELD_PROCS: &str = r##"
/// Adds two whole numbers — 足し算.
///
/// Parameters:
///   x : The first number.
///   y : The second number,
///       二.
///
/// Returns the sum.
add :: proc(x: int, y: int) -> int {
  x + y
}

/// Scales a number.
///
/// Parameters:
///   by : The factor.
///   n  : The number to scale — 数.
///
/// Returns the number, scaled.
scale :: proc(by: int, n: int) -> int {
  by * n
}

/// Doubles a number.
///
/// Parameters:
///   n : The number to double.
///
/// Returns twice the number.
double :: proc(n: int) -> int {
  n * 2
}

/// Greets someone.
///
/// Parameters:
///   greeting : What to say first.
///   name     : Whom to greet — 名前.
///
/// Returns the greeting.
greet :: proc(greeting: str, name: str) -> str {
  "#{greeting}, #{name}"
}

TENFOLD :: fn.partial(scale, by=10)
"##;

/// A local holding an `fn.partial`, a constant and a local definition holding one, and a
/// local holding a proc by name, each in a local agent's `tools`.
const HELD_BODY: &str = r#"HELLO :: fn.partial(greet, greeting="hej — こんにちは")
add_one := fn.partial(add, x=1)
twice := double
kept := claude.agent[str](timeout=1m, tools=[ add_one, TENFOLD, twice, HELLO ])
match ask kept("calls kept") {
  Ok(v) => io.println("agent said #{v}")
  Err(e) => fail(e.message)
}"#;

#[test]
fn a_name_that_holds_a_known_proc_serves_its_tool() {
    let place = Place::new();
    place.calls(
        "kept",
        &[],
        &[
            call(1, "add", &json!({"y": 2})),
            call(2, "scale", &json!({"n": 4})),
            call(3, "double", &json!({"n": 5})),
            call(4, "greet", &json!({"name": "Zoë"})),
        ],
    );
    let source = place.script("kept.afk", &script(HELD_PROCS, HELD_BODY));
    let out = place.run(&source);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout=\n{stdout}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("agent said done"), "{stdout}");
    let answers = place.answers("kept");
    let tools = answer(&answers, "list")["result"]["tools"]
        .as_array()
        .expect("a list of tools")
        .clone();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(
        names,
        ["add", "scale", "double", "greet"],
        "each held proc's tool is named for the proc, in order"
    );
    assert_eq!(
        tools[0],
        json!({
            "name": "add",
            "description": "Adds two whole numbers — 足し算.\n\nReturns the sum.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "y": {"type": "integer", "description": "The second number, 二."},
                },
                "required": ["y"],
                "additionalProperties": false,
            },
        }),
        "a held fn.partial's tool: the proc's description, and only the parameter left"
    );
    assert_eq!(
        tools[1]["inputSchema"]["properties"],
        json!({"n": {"type": "integer", "description": "The number to scale — 数."}}),
        "a constant's fn.partial leaves the agent its last parameter"
    );
    assert_eq!(
        tools[2]["inputSchema"]["properties"],
        json!({"n": {"type": "integer", "description": "The number to double."}}),
        "a proc held by name keeps every parameter"
    );
    assert_eq!(
        tools[3]["inputSchema"]["properties"],
        json!({"name": {"type": "string", "description": "Whom to greet — 名前."}}),
        "a local definition's fn.partial leaves the agent its last parameter"
    );
    assert_eq!(
        called(&answers, 1),
        ("3".to_owned(), false),
        "x was bound to 1"
    );
    assert_eq!(
        called(&answers, 2),
        ("40".to_owned(), false),
        "by was bound to 10"
    );
    assert_eq!(
        called(&answers, 3),
        ("10".to_owned(), false),
        "double runs whole"
    );
    assert_eq!(
        called(&answers, 4),
        (r#""hej — こんにちは, Zoë""#.to_owned(), false),
        "the greeting was bound"
    );
}

/// A constant agent declared as a block, whose bare `tools` list holds a constant's
/// `fn.partial` and a proc by name.
const SERVED_BLOCK: &str = "
served :: agent(claude) -> str {
  timeout 1m
  tools   TENFOLD, double
}
";

#[test]
fn a_block_agents_tools_are_served() {
    let place = Place::new();
    place.calls(
        "served",
        &[],
        &[
            call(1, "scale", &json!({"n": 4})),
            call(2, "double", &json!({"n": 5})),
        ],
    );
    let body = r#"match ask served("calls served") {
  Ok(v) => io.println("agent said #{v} — 済")
  Err(e) => fail(e.message)
}"#;
    let decls = format!("{HELD_PROCS}{SERVED_BLOCK}");
    let source = place.script("served.afk", &script(&decls, body));
    let out = place.run(&source);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout=\n{stdout}\nstderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("agent said done — 済"), "{stdout}");
    let answers = place.answers("served");
    let names: Vec<String> = answer(&answers, "list")["result"]["tools"]
        .as_array()
        .expect("a list of tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("a name").to_owned())
        .collect();
    assert_eq!(
        names,
        ["scale", "double"],
        "the block's tools, a constant's fn.partial and a proc, in order"
    );
    assert_eq!(
        called(&answers, 1),
        ("40".to_owned(), false),
        "by was bound to 10"
    );
    assert_eq!(
        called(&answers, 2),
        ("10".to_owned(), false),
        "double runs whole"
    );
}

/// A tool `whoami` answering `word`.
fn whoami(word: &str) -> String {
    format!("/// Says whose tools these are.\n///\n/// Returns whose.\nwhoami :: proc() -> str {{\n  \"{word}\"\n}}\n")
}

/// The calls of an agent that waits a moment, so the other one's server is open too, then
/// asks `whoami`.
fn whoami_calls(place: &Place, name: &str) {
    place.calls(name, &["#pause 0.5"], &[call(1, "whoami", &json!({}))]);
}

#[test]
fn two_scripts_at_once_each_reach_only_their_own_tools() {
    let place = Place::new();
    let body = |name: &str| {
        format!(
            "asker := claude.agent[str](timeout=1m, tools=[ whoami ])\nmatch ask asker(\"calls {name}\") {{\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}}"
        )
    };
    let mut children = Vec::new();
    for word in ["first — 一", "second — 二"] {
        let name = if word.starts_with("first") {
            "first"
        } else {
            "second"
        };
        whoami_calls(&place, name);
        let source = place.script(&format!("{name}.afk"), &script(&whoami(word), &body(name)));
        children.push((word, name, place.command(&source).spawn().expect("spawn")));
    }
    for (word, name, child) in children {
        let out = finish(child, BUDGET);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let answers = place.answers(name);
        assert_eq!(
            called(&answers, 1),
            (format!("\"{word}\""), false),
            "{name}"
        );
    }
    let socket = |name: &str| {
        let argv = place.argv(name);
        let start = argv.find("afkd-tools-").expect("a socket path");
        argv[start..start + 18].to_owned()
    };
    assert_ne!(socket("first"), socket("second"), "two servers");
}

#[test]
fn two_services_at_once_each_reach_only_their_own_tools() {
    let place = Place::new();
    let mut config = DAEMON_IMPORTS.to_owned();
    for (service_name, word) in [("one", "first — 一"), ("two", "second — 二")] {
        whoami_calls(&place, service_name);
        let tool = whoami(word).replace("whoami", &format!("whoami_{service_name}"));
        config.push_str(&tool);
        config.push_str(&service(
            service_name,
            "",
            &format!(
                "asker := claude.agent[str](timeout=1m, tools=[ whoami_{service_name} ])\nmatch ask asker(\"calls {service_name}\") {{\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}}"
            ),
        ));
    }
    // Each fake agent calls `whoami`; the service's own tool is the only one it can reach.
    for name in ["one", "two"] {
        place.calls(
            name,
            &["#pause 0.5"],
            &[
                call(1, &format!("whoami_{name}"), &json!({})),
                call(2, "whoami_one", &json!({})),
                call(3, "whoami_two", &json!({})),
            ],
        );
    }
    place.serve(&config, &["one.done.marker", "two.done.marker"]);
    let one = place.answers("one");
    assert_eq!(called(&one, 1), ("\"first — 一\"".to_owned(), false));
    assert_eq!(
        answer(&one, 3)["error"]["message"],
        "afkd serves no tool whoami_two",
        "{one:#?}"
    );
    let two = place.answers("two");
    assert_eq!(called(&two, 1), ("\"second — 二\"".to_owned(), false));
    assert_eq!(
        answer(&two, 2)["error"]["message"],
        "afkd serves no tool whoami_one",
        "{two:#?}"
    );
}

#[test]
fn a_daemon_whose_binary_was_replaced_still_reaches_its_tools() {
    let place = Place::new();
    let bin = place.home.path().join("bin");
    std::fs::create_dir(&bin).expect("mk the bin dir");
    let copy = bin
        .canonicalize()
        .expect("the bin dir's real path")
        .join("afkd");
    copy_executable(&afkd_path(), &copy);
    for name in ["before", "after"] {
        place.calls(name, &[], &[call(1, "whoami", &json!({}))]);
    }
    // The run waits between its two sends until the test has replaced the binary.
    std::fs::write(
        place.work.join("await.sh"),
        "i=0\nwhile [ ! -e swapped ] && [ \"$i\" -lt 300 ]; do sleep 0.1; i=$((i + 1)); done\n",
    )
    .expect("write the wait");
    let ask = |name: &str| {
        format!("match ask asker(\"calls {name}\") {{\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}}\n")
    };
    let body = format!(
        "asker := claude.agent[str](timeout=1m, tools=[ whoami ])\n{}$ touch before.marker\n$ sh await.sh\n{}",
        ask("before"),
        ask("after")
    );
    let config = format!(
        "{DAEMON_IMPORTS}{}\n{}",
        whoami("mine — 私"),
        service("worker", "", &body)
    );
    let daemon = place.daemon(&copy, &config);
    let exe = PathBuf::from(format!("/proc/{}/exe", daemon.id()));
    let sent = wait_for(&place.work.join("before.marker"), BUDGET);
    if sent {
        // Rename a new file over the running binary, as an install does.
        copy_executable(&afkd_path(), &copy);
    }
    let running = std::fs::read_link(&exe);
    std::fs::write(place.work.join("swapped"), "").expect("write the swap's marker");
    let done = sent && wait_for(&place.work.join("worker.done.marker"), BUDGET);
    let out = stop(daemon);
    assert!(
        done,
        "the runs never finished; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut deleted = copy.clone().into_os_string();
    deleted.push(" (deleted)");
    assert_eq!(
        running.expect("the daemon's binary"),
        PathBuf::from(deleted),
        "the daemon runs the binary the rename replaced"
    );
    let command = format!("\"command\":\"{}\"", copy.display());
    for name in ["before", "after"] {
        let argv = place.argv(name);
        assert!(argv.contains(&command), "{name} the swap: {argv}");
        assert_eq!(
            called(&place.answers(name), 1),
            ("\"mine — 私\"".to_owned(), false),
            "{name} the swap"
        );
    }
}

/// The procs a jailed agent is given: one that answers, one that writes outside the
/// jail, and one that writes inside it.
const JAILED_PROCS: &str = r#"
/// Answers.
///
/// Returns a word.
answer :: proc() -> str {
  "from inside — 内"
}

/// Writes outside the jail.
write_outside :: proc() {
  $ touch "@OUTSIDE@/x"
}

/// Writes in the work dir.
write_inside :: proc() {
  $ touch "@WORK@/y"
}

// Passes on `PATH`, which the fake `claude` leads, so the agent starts inside it.
work_jail :: jail {
  network    []
  read_only  [ "/usr", "/etc", "@STUBS@" ]
  read_write [ "@WORK@" ]
  env        [ "PATH" ]
}
"#;

/// Asserts what the jailed agent's `calls NAME` got back: the answer, a write outside the
/// jail refused, as the proc runs in the agent's jail, and one inside it done.
#[track_caller]
fn assert_jailed(place: &Place, name: &str) {
    let answers = place.answers(name);
    assert_eq!(
        called(&answers, 1),
        ("\"from inside — 内\"".to_owned(), false),
        "the jailed agent reaches its tool"
    );
    let (refused, is_error) = called(&answers, 2);
    assert!(is_error, "{refused}");
    assert!(refused.contains("command failed: touch"), "{refused}");
    assert!(
        !place.outside().join("x").exists(),
        "nothing was written outside"
    );
    assert_eq!(
        answer(&answers, 3)["result"],
        json!({"content": [], "isError": false}),
        "a write inside the jail is done"
    );
    assert!(place.work.join("y").exists(), "the inside write landed");
    std::fs::remove_file(place.work.join("y")).expect("clear the inside write");
}

#[test]
fn a_jailed_agent_with_network_off_reaches_its_tools() {
    if !sandbox_confinement_usable() {
        eprintln!(
            "SKIP e2e_agent_procs jail: `bwrap` and unprivileged user namespaces are not \
             usable here, so no confined agent can run."
        );
        return;
    }
    let place = Place::new();
    std::fs::create_dir(place.outside()).expect("mk the outside dir");
    let requests = [
        call(1, "answer", &json!({})),
        call(2, "write_outside", &json!({})),
        call(3, "write_inside", &json!({})),
    ];
    place.calls("script", &[], &requests);
    place.calls("service", &[], &requests);
    let agent = |name: &str| {
        format!(
            "boxed := claude.agent[str](timeout=1m, tools=[ answer, write_outside, write_inside ])\nmatch ask boxed(\"calls {name}\") {{\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}}"
        )
    };

    let source = place.script(
        "jailed.afk",
        &script(
            JAILED_PROCS,
            &format!(
                "jailed work_jail {{\n{}}}\nio.println(\"left the jail\")",
                indented(&agent("script"), 1)
            ),
        ),
    );
    let out = place.run(&source);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_jailed(&place, "script");

    let config = format!(
        "{DAEMON_IMPORTS}{JAILED_PROCS}\n{}",
        service("worker", "  jail      work_jail", &agent("service"))
    );
    place.serve(&config, &["worker.done.marker"]);
    assert_jailed(&place, "service");
}

/// A tool that prints its working directory and `TOOL_ENV`.
const WHERE: &str = r#"
/// Says where it runs.
///
/// Returns its working directory and TOOL_ENV.
where_am_i :: proc() -> str {
  (ok(exec([ "sh", "-c", "pwd; printf %s \"$TOOL_ENV\"" ])) ?? fail("no output")).stdout
}
"#;

#[test]
fn a_tool_proc_runs_in_the_callers_work_dir_and_env() {
    let place = Place::new();
    let agent = |name: &str| {
        format!(
            "placed := claude.agent[str](timeout=1m, tools=[ where_am_i ])\nmatch ask placed(\"calls {name}\") {{\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}}"
        )
    };
    place.calls("script", &[], &[call(1, "where_am_i", &json!({}))]);
    place.calls("service", &[], &[call(1, "where_am_i", &json!({}))]);

    let source = place.script(
        "placed.afk",
        &script(
            WHERE,
            &format!(
                "with env.vars({{ TOOL_ENV: \"東京-script\" }}) {{\n{}}}",
                indented(&agent("script"), 1)
            ),
        ),
    );
    let out = place.run(&source);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let work = place.work.display().to_string();
    assert_eq!(
        called(&place.answers("script"), 1),
        (json!(format!("{work}\n東京-script")).to_string(), false)
    );

    let config = format!(
        "{DAEMON_IMPORTS}{WHERE}\n{}",
        service(
            "worker",
            "  env {\n    TOOL_ENV: \"東京-service\",\n  }",
            &agent("service")
        )
    );
    place.serve(&config, &["worker.done.marker"]);
    assert_eq!(
        called(&place.answers("service"), 1),
        (json!(format!("{work}\n東京-service")).to_string(), false)
    );
}

#[test]
fn a_tool_proc_past_its_own_timeout_answers_with_its_message() {
    let place = Place::new();
    let procs = r#"
/// Runs a check that takes too long.
///
/// Returns what it printed.
bounded :: proc() -> str {
  r := match exec([ "sleep", "5" ], timeout=300ms) {
    Ok(p) => p
    Err(e) => fail("check ran too long: #{e.message}")
  }
  r.stdout
}

/// Answers.
///
/// Returns a word.
quick :: proc() -> str {
  "still here"
}
"#;
    place.calls(
        "bounded",
        &[],
        &[call(1, "bounded", &json!({})), call(2, "quick", &json!({}))],
    );
    let source = place.script(
        "bounded.afk",
        &script(
            procs,
            "checker := claude.agent[str](timeout=1m, tools=[ bounded, quick ])\nmatch ask checker(\"calls bounded\") {\n  Ok(v) => io.println(\"agent said #{v}\")\n  Err(e) => fail(e.message)\n}",
        ),
    );
    let out = place.run(&source);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("agent said done"), "{stdout}");
    let answers = place.answers("bounded");
    assert_eq!(
        called(&answers, 1),
        (
            format!(
                "{}: check ran too long: timed out after 300ms",
                at(
                    &source.display().to_string(),
                    &source,
                    "fail(\"check ran too long"
                )
            ),
            true
        )
    );
    assert_eq!(called(&answers, 2), ("\"still here\"".to_owned(), false));
}

#[test]
fn the_agents_timeout_stops_a_running_tool() {
    let place = Place::new();
    let procs = r#"
/// Holds on a minute.
///
/// Returns never.
hold :: proc() -> str {
  (ok(exec([ "sh", "-c", "echo $$ > hold.pid; exec sleep 60" ])) ?? fail("no output")).stdout
}
"#;
    place.calls("hold", &["#hold 60"], &[call(1, "hold", &json!({}))]);
    let source = place.script(
        "hold.afk",
        &script(
            procs,
            "waiter := claude.agent[str](timeout=3s, tools=[ hold ])\nmatch ask waiter(\"calls hold\") {\n  Ok(v) => io.println(v)\n  Err(e) => io.println(\"failed: #{e.message}\")\n}",
        ),
    );
    let started = Instant::now();
    let out = place.run(&source);
    let took = started.elapsed();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        took < Duration::from_secs(20),
        "the script ends on the agent's deadline, not the tool's: {took:?}"
    );
    assert!(stdout.contains("failed: timed out after 3s"), "{stdout}");
    let pid: i32 = std::fs::read_to_string(place.work.join("hold.pid"))
        .expect("the tool's command started")
        .trim()
        .parse()
        .expect("a pid");
    let deadline = Instant::now() + Duration::from_secs(5);
    while proc_live(pid) {
        assert!(
            Instant::now() < deadline,
            "the tool's command {pid} outlived the agent"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Two tools on the `build` queue: one that holds it until the CLI has been told the other
/// waits on it, and one that builds once the queue lets it.
const TOLD_PROCS: &str = r#"
build :: queue

/// Holds the build queue until the waiting call's progress has reached the agent. Its own
/// progress quotes this command, so the pattern is one its text does not match.
///
/// Returns told.
hold_until_told :: proc() -> str {
  with queue(build) {
    $ touch holding
    $ i=0; until grep -q 'waits on queue buil[d]' told.log; do i=$((i + 1)); [ "$i" -lt 250 ] || exit 1; sleep 0.1; done
  }
  "told"
}

/// Builds once the build queue lets it.
///
/// Returns what it built.
queued :: proc() -> str {
  with queue(build) {
    $ true
  }
  "built"
}
"#;

#[test]
fn a_call_waiting_in_a_queue_gets_progress_then_its_answer() {
    // The second call waits on the queue the first holds, and the first lets go only once
    // the agent has read the second's progress: the CLI is told, under the token it asked
    // for, what the call waits on, then answered.
    let place = Place::new();
    place.lines(
        "told",
        &[
            call(1, "hold_until_told", &json!({})).to_string(),
            "#await holding".to_owned(),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "queued",
                    "arguments": {},
                    "_meta": {"progressToken": "wait — 日本"},
                },
            })
            .to_string(),
        ],
    );
    let config = format!(
        "{DAEMON_IMPORTS}{TOLD_PROCS}\n{}",
        service(
            "worker",
            "",
            "teller := claude.agent[str](timeout=1m, tools=[ hold_until_told, queued ])\nmatch ask teller(\"calls told\") {\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}",
        )
    );
    place.serve(&config, &["worker.done.marker"]);
    let answers = place.answers("told");
    let told = answers
        .iter()
        .position(|line| {
            line["method"] == "notifications/progress"
                && line["params"]["progressToken"] == "wait — 日本"
        })
        .unwrap_or_else(|| panic!("no progress for the waiting call: {answers:#?}"));
    assert_eq!(
        answers[told]["params"],
        json!({"progressToken": "wait — 日本", "progress": 1, "message": "waits on queue build"}),
        "{answers:#?}"
    );
    let answered = answers
        .iter()
        .position(|line| line["id"] == 2)
        .unwrap_or_else(|| panic!("no answer to the waiting call: {answers:#?}"));
    assert!(told < answered, "{answers:#?}");
    assert_eq!(called(&answers, 2), ("\"built\"".to_owned(), false));
    assert_eq!(called(&answers, 1), ("\"told\"".to_owned(), false));
}

/// Three tools on the `build` queue: one that holds it under a shell that ignores SIGTERM,
/// with a child that ignores it too, one that would build once the queue lets it, and one
/// that takes the queue and says whether the first one's processes are gone.
const CANCEL_PROCS: &str = r#"
build :: queue

/// Holds the build queue under a shell and a sleep that both ignore SIGTERM.
///
/// Returns held.
hold :: proc() -> str {
  with queue(build) {
    $ trap '' TERM; sleep 120 & echo $! > sleeper.pid; echo $$ > hold.pid; wait
  }
  "held"
}

/// Builds once the build queue lets it.
///
/// Returns what it built.
queued :: proc() -> str {
  with queue(build) {
    $ touch queued.ran
  }
  "built"
}

/// Takes the build queue and says whether the held shell and its sleep are gone.
///
/// Returns what it saw.
check_gone :: proc() -> str {
  seen := with queue(build) {
    (ok(sh("sh gone.sh")) ?? fail("no output")).stdout
  }
  "took the lane: #{seen}"
}
"#;

/// Prints `gone` once neither pid in `hold.pid` and `sleeper.pid` is a live process, a
/// zombie counting as gone, or `alive` and the pids still live after 15 s.
const GONE: &str = r#"i=0
while :; do
  alive=''
  for pid in $(cat hold.pid sleeper.pid); do
    state=$(sed 's/.*) //' "/proc/$pid/stat" 2>/dev/null | cut -c1)
    case "$state" in ''|Z) ;; *) alive="$alive $pid" ;; esac
  done
  if [ -z "$alive" ]; then printf gone; exit 0; fi
  i=$((i + 1))
  if [ "$i" -ge 150 ]; then printf 'alive%s' "$alive"; exit 0; fi
  sleep 0.1
done
"#;

/// The line an agent's CLI sends when it gives up on its call `id`.
fn cancel(id: i64) -> Json {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": id, "reason": "gave up — 待てない"},
    })
}

#[test]
fn a_cancelled_call_stops_its_tree_and_frees_its_queue() {
    // The CLI gives up on a call that waits on the queue, then on the one holding it under
    // a shell and a sleep that both ignore SIGTERM. Neither is answered, the waiting one
    // never builds, and a third call takes the queue once the held tree is gone, while the
    // agent is still up, so it is the cancel that ended them and not the agent's end.
    let place = Place::new();
    place.script("gone.sh", GONE);
    place.lines(
        "cancel",
        &[
            call(1, "hold", &json!({})).to_string(),
            "#await hold.pid".to_owned(),
            call(2, "queued", &json!({})).to_string(),
            "#sleep 1".to_owned(),
            cancel(2).to_string(),
            cancel(1).to_string(),
            call(3, "check_gone", &json!({})).to_string(),
        ],
    );
    let config = format!(
        "{DAEMON_IMPORTS}{CANCEL_PROCS}\n{}",
        service(
            "worker",
            "",
            "canceller := claude.agent[str](timeout=1m, tools=[ hold, queued, check_gone ])\nmatch ask canceller(\"calls cancel\") {\n  Ok(v) => io.println(v)\n  Err(e) => fail(e.message)\n}",
        )
    );
    place.serve(&config, &["worker.done.marker"]);
    let answers = place.answers("cancel");
    for id in [1, 2] {
        assert!(
            !answers.iter().any(|line| line["id"] == id),
            "call {id} was answered: {answers:#?}"
        );
    }
    assert_eq!(
        called(&answers, 3),
        ("\"took the lane: gone\"".to_owned(), false)
    );
    assert!(
        !place.work.join("queued.ran").exists(),
        "the cancelled waiting call built"
    );
    for file in ["hold.pid", "sleeper.pid"] {
        let text = std::fs::read_to_string(place.work.join(file)).expect("the pid");
        let pid: i32 = text.trim().parse().expect("a pid");
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_live(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!proc_live(pid), "{file}'s {pid} outlived the cancel");
    }
}
