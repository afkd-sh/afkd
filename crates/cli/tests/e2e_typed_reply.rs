//! End-to-end tests for a call's typed reply (reference §7.4), through the real binary.
//!
//! One leg per compiled-in kind. A service sends one agent, with `[list[Bad_File]]` after it at
//! each call, a prompt per answer a fake CLI on the child's `PATH` gives: one that fits, one in
//! prose instead of the type, one of the wrong shape, for claude one that ran out of its retries
//! to fit, and for codex one that opens as JSON and breaks off.
//! The fake records the schema it was handed, from claude's `--json-schema` argument or
//! codex's `--output-schema` file, and the service writes each item of the `Ok` value and
//! each `Err`'s message to a file. The test reads all three back. `Bad_File` and its fields
//! are described by `///` lines, so the schema carries the descriptions. One more claude leg
//! sends through a proc that takes the agent by its written type, the plain `claude.Agent`,
//! and names the reply type at its own call, and another asks for that type of an agent
//! with no setting, `ask plain[list[Bad_File]](question)`.
//!
//! Hermetic like the other vendor e2e suites: no real agent CLI runs, and the config's
//! sentinel guard makes only the first run do work.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::common::*;

/// The answer that fits: wide text in a path, a reason and a map key, and an empty map.
const FITTING: &str = r#"[{"path":"src/日本.rs","reason":"unchecked unwrap — 未確認","lines":{"日本":7,"ünï":-1}},{"path":"docs/a.md","reason":"stale","lines":{}}]"#;

/// The answer of the wrong shape: a number where a path's string is.
const MISSHAPEN: &str = r#"[{"path":7,"reason":"stale","lines":{}}]"#;

/// What a reply's value is not: prose.
const PROSE: &str = "Here are the invalid files: src/日本.rs";

/// What the `Err` of a reply in prose says.
const PROSE_ERROR: &str = r#"prose the agent answered in text instead of list[Bad_File]: "Here are the invalid files: src/日本.rs""#;

/// A codex reply that opens as JSON and breaks off.
const BROKEN: &str = r#"{"value": ["#;

/// What the service writes for each reply, by prompt.
const VALUES: &str = "values.out";
const ERRORS: &str = "errors.out";

/// The schema the CLI records, beside the config.
const SEEN_SCHEMA: &str = "seen-schema.json";

/// The reply's struct, described by `///` lines over two of its fields and over itself in
/// two lines, with wide text and a quote; `reason` has a `//` comment, which describes
/// nothing.
const BAD_FILE: &str = r#"/// A file the review found wrong — 日本 and "ünï" alike.
/// Each file is reported once.
Bad_File :: struct {
  /// The path, from the repo root.
  path: str,
  // Why it is wrong.
  reason: str,
  /// Lines found wrong, by author.
  lines: map[str, int],
}"#;

/// The description of `BAD_FILE`, as the schema writes it.
const BAD_FILE_DESCRIPTION: &str =
    "A file the review found wrong — 日本 and \"ünï\" alike.\nEach file is reported once.";

/// A config whose one run sends `finder`, an agent of `kind`, each of `prompts` as a call that
/// names `list[Bad_File]`, and writes what each reply holds.
fn config(root: &Path, kind: &str, prompts: &[&str]) -> String {
    let prompts: Vec<String> = prompts.iter().map(|p| format!("\"{p}\"")).collect();
    format!(
        r#"import "afkd"; import "std:int"; import "svc:interval"; import "ai:{kind}"

{BAD_FILE}

finder :: agent({kind}) {{ timeout 5m }}

worker :: service(interval) {{
  every     100ms
  work_dir  "{root}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        for question in [ {prompts} ] {{
          match ask finder[list[Bad_File]](question) {{
            Ok(found) => {{
              for bad in found {{
                $ echo #{{question}} #{{bad.path}} #{{bad.reason}} #{{int.to_str(bad.lines["日本"] ?? 0)}} #{{int.to_str(len(bad.lines))}} >> {VALUES}
              }}
            }}
            Err(e) => $ echo #{{question}} #{{e.message}} >> {ERRORS}
          }}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        root = root.display(),
        prompts = prompts.join(", "),
    )
}

/// Writes an executable `program` stub into a fresh tempdir, answering `--version` for
/// the readiness probe and then running `body`.
fn stub_dir(program: &str, body: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::TempDir::new().expect("tempdir for a stub CLI");
    let path = dir.path().join(program);
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-{program} 0.0.0\"; exit 0; fi\n\
         {body}\n",
    );
    std::fs::write(&path, script).expect("write the stub CLI");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mark +x");
    dir
}

/// Runs the daemon over `dir` with `stub` leading its `PATH` until the run is done, and
/// returns what the service wrote: its values file and its errors file.
fn run(dir: &Path, stub: &Path) -> (String, String) {
    let host_path = std::env::var("PATH").unwrap_or_default();
    let path = format!("{}:{host_path}", stub.display());
    let child = spawn_headless_with_env(dir, &[], &[("PATH", &path)]);
    let appeared = wait_for(&dir.join(DONE), Duration::from_secs(30));
    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, Duration::from_secs(10));
    assert!(
        appeared,
        "the run never finished; stderr=\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(0), "graceful drain exits 0");
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    (read(VALUES), read(ERRORS))
}

/// The schema the stub recorded.
fn seen_schema(dir: &Path) -> Value {
    let text = std::fs::read_to_string(dir.join(SEEN_SCHEMA)).expect("the CLI was handed a schema");
    serde_json::from_str(&text).expect("the schema is JSON")
}

/// An object schema of `properties`, each of `required` required, in declaration order,
/// with no other key.
fn object(properties: &Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// The schema of `list[Bad_File]` with `lines` written as `lines`, each description
/// `BAD_FILE` writes in place.
fn schema(lines: &Value) -> Value {
    let mut root = object(
        &json!({"value": {"type": "array", "items": {"$ref": "#/$defs/Bad_File"}}}),
        &["value"],
    );
    let mut lines = lines.clone();
    lines["description"] = json!("Lines found wrong, by author.");
    let mut bad_file = object(
        &json!({
            "path": {"type": "string", "description": "The path, from the repo root."},
            "reason": {"type": "string"},
            "lines": lines,
        }),
        &["path", "reason", "lines"],
    );
    bad_file["description"] = json!(BAD_FILE_DESCRIPTION);
    root["$defs"] = json!({ "Bad_File": bad_file });
    root
}

/// The values the fitting answer gives, as the service writes them.
const FITTING_LINES: &str =
    "right src/日本.rs unchecked unwrap — 未確認 7 2\nright docs/a.md stale 0 0\n";

/// A claude stub that records the schema it was handed into `dir` and answers by its
/// prompt: `right` with the fitting answer, `prose` with prose, `misshapen` with the
/// wrong shape, and any other with a run out of its retries to fit.
fn claude_stub(dir: &Path) -> tempfile::TempDir {
    let answer = |text: &str| serde_json::from_str::<Value>(text).expect("an answer is JSON");
    let fitting = json!({"value": answer(FITTING)});
    let misshapen = json!({"value": answer(MISSHAPEN)});
    let envelope = |output: &Value| {
        json!({
            "type": "result", "subtype": "success", "is_error": false,
            "result": "Done.", "structured_output": output, "num_turns": 2,
            "total_cost_usd": 0.04,
        })
    };
    let prose = json!({
        "type": "result", "subtype": "success", "is_error": false, "result": PROSE,
        "num_turns": 1,
    });
    let gave_up = json!({
        "type": "result", "subtype": "error_max_structured_output_retries", "is_error": true,
        "num_turns": 5, "total_cost_usd": 0.11,
    });
    // The prompt is the last argument, after `--`; the schema follows `--json-schema`.
    stub_dir(
        "claude",
        &format!(
            "prev=\nfor a; do\n  \
               if [ \"$prev\" = --json-schema ]; then printf '%s' \"$a\" > '{seen}'; fi\n  \
               prev=\"$a\"\n\
             done\n\
             case \"$prev\" in\n  \
               right) printf '%s\\n' '{right}' ;;\n  \
               prose) printf '%s\\n' '{prose}' ;;\n  \
               misshapen) printf '%s\\n' '{misshapen}' ;;\n  \
               *) printf '%s\\n' '{gave_up}' ;;\n\
             esac",
            seen = dir.join(SEEN_SCHEMA).display(),
            right = envelope(&fitting),
            misshapen = envelope(&misshapen),
        ),
    )
}

#[test]
fn a_claude_call_is_handed_the_schema_and_its_reply_fits_or_says_why_not() {
    let dir = dir_with_config("");
    let stub = claude_stub(dir.path());
    let config = config(
        dir.path(),
        "claude",
        &["right", "prose", "misshapen", "give_up"],
    );
    std::fs::write(daemon_afk(dir.path()), config).expect("write config");

    let (values, errors) = run(dir.path(), stub.path());
    assert_eq!(values, FITTING_LINES, "the fitting reply decodes whole");
    assert_eq!(
        errors,
        format!(
            "{PROSE_ERROR}\n\
             misshapen the reply does not fit list[Bad_File]: value[0].path is a number, not a string\n\
             give_up the agent gave up fitting its reply to list[Bad_File]\n"
        ),
        "each misfit reaches Err and says why"
    );
    // claude takes the open form: a map is an object of its values.
    let lines = json!({"type": "object", "additionalProperties": {"type": "integer"}});
    assert_eq!(seen_schema(dir.path()), schema(&lines), "the open schema");
    // The run's log: each send is its agent's line with the prompt, and the line that ends it,
    // beside it: `done in` with its usage for the send that fits, `failed after` with why for
    // each misfit.
    let log: String = run_logs(dir.path(), "worker")
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    let tree: Vec<&str> = log
        .lines()
        .filter_map(|line| line.split_once("[worker] ").map(|(_, rest)| rest))
        .collect();
    for (prompt, end) in [
        ("right", "  finder  done in "),
        ("prose", "  finder  failed after "),
        ("misshapen", "  finder  failed after "),
        ("give_up", "  finder  failed after "),
    ] {
        let line = format!("  finder  {prompt}");
        let at = tree
            .iter()
            .position(|l| *l == line)
            .unwrap_or_else(|| panic!("no {line:?} in:\n{log}"));
        let ended = tree[at + 1];
        assert!(ended.starts_with(end), "{prompt}: {ended:?} in:\n{log}");
        if prompt == "right" {
            assert!(ended.ends_with("s, 2 turns, $0.04"), "{ended:?}");
        } else {
            assert!(ended.contains(": reply does not fit: "), "{ended:?}");
        }
    }
}

#[test]
fn an_agent_passed_into_a_proc_replies_with_the_type_its_call_names() {
    // The send is in a proc that takes the agent as a plain `claude.Agent` and returns its
    // `result[list[Bad_File], claude.Error]`: the call's own schema is handed to the CLI and
    // its reply decodes, as a send where the agent is declared does.
    let dir = dir_with_config("");
    let stub = claude_stub(dir.path());
    let config = format!(
        r#"import "afkd"; import "std:int"; import "svc:interval"; import "ai:claude"

{BAD_FILE}

finder :: agent(claude) {{ timeout 5m }}

relay :: proc(a: claude.Agent, question: str) -> result[list[Bad_File], claude.Error] {{
  return ask a[list[Bad_File]](question)
}}

worker :: service(interval) {{
  every     100ms
  work_dir  "{root}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        question := "right"
        match relay(finder, question) {{
          Ok(found) => {{
            for bad in found {{
              $ echo #{{question}} #{{bad.path}} #{{bad.reason}} #{{int.to_str(bad.lines["日本"] ?? 0)}} #{{int.to_str(len(bad.lines))}} >> {VALUES}
            }}
          }}
          Err(e) => $ echo #{{question}} #{{e.message}} >> {ERRORS}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        root = dir.path().display(),
    );
    std::fs::write(daemon_afk(dir.path()), config).expect("write config");

    let (values, errors) = run(dir.path(), stub.path());
    assert_eq!(
        values, FITTING_LINES,
        "the reply through the proc decodes whole"
    );
    assert_eq!(errors, "", "the reply fits");
    let lines = json!({"type": "object", "additionalProperties": {"type": "integer"}});
    assert_eq!(
        seen_schema(dir.path()),
        schema(&lines),
        "the call's own schema"
    );
}

#[test]
fn a_call_that_names_its_reply_type_hands_the_cli_that_schema() {
    // `plain` has only a timeout: the call's `[list[Bad_File]]` is the type the CLI is handed
    // with `--json-schema`, and the fitting answer decodes into it.
    let dir = dir_with_config("");
    let stub = claude_stub(dir.path());
    let config = format!(
        r#"import "afkd"; import "std:int"; import "svc:interval"; import "ai:claude"

{BAD_FILE}

plain :: agent(claude) {{ timeout 5m }}

worker :: service(interval) {{
  every     100ms
  work_dir  "{root}"
  keep_runs Always
  jail      unconfined

  on_run proc(run: afkd.Run) {{
    match sh("test ! -f done.marker") {{
      Ok(_) => {{
        question := "right"
        match ask plain[list[Bad_File]](question) {{
          Ok(found) => {{
            for bad in found {{
              $ echo #{{question}} #{{bad.path}} #{{bad.reason}} #{{int.to_str(bad.lines["日本"] ?? 0)}} #{{int.to_str(len(bad.lines))}} >> {VALUES}
            }}
          }}
          Err(e) => $ echo #{{question}} #{{e.message}} >> {ERRORS}
        }}
        $ touch done.marker
      }}
      Err(_) => {{ }}
    }}
  }}
}}
"#,
        root = dir.path().display(),
    );
    std::fs::write(daemon_afk(dir.path()), config).expect("write config");

    let (values, errors) = run(dir.path(), stub.path());
    assert_eq!(
        values, FITTING_LINES,
        "the reply decodes into the call's type"
    );
    assert_eq!(errors, "", "the reply fits");
    let lines = json!({"type": "object", "additionalProperties": {"type": "integer"}});
    assert_eq!(
        seen_schema(dir.path()),
        schema(&lines),
        "the call's own schema"
    );
}

#[test]
fn a_codex_call_is_handed_the_schema_file_and_its_reply_fits_or_says_why_not() {
    let dir = dir_with_config("");
    // codex writes a map as key and value pairs, the strict form it was handed.
    let pairs = |answer: &str| {
        let mut value: Value = serde_json::from_str(answer).unwrap();
        for file in value.as_array_mut().unwrap() {
            let lines = file["lines"].as_object().unwrap();
            let pairs: Vec<Value> = lines
                .iter()
                .map(|(key, value)| json!({"key": key, "value": value}))
                .collect();
            file["lines"] = Value::Array(pairs);
        }
        json!({"value": value}).to_string()
    };
    let message = |text: &str| json!({"type": "item.completed", "item": {"id": "item_3", "type": "agent_message", "text": text}});
    let thread = r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
    let turn = r#"{"type":"turn.completed","usage":{"input_tokens":2400,"output_tokens":120}}"#;
    let stub = stub_dir(
        "codex",
        &format!(
            "prev=\nfor a; do\n  \
               if [ \"$prev\" = --output-schema ]; then cp \"$a\" '{seen}'; fi\n  \
               prev=\"$a\"\n\
             done\n\
             case \"$prev\" in\n  \
               right) said='{right}' ;;\n  \
               prose) said='{prose}' ;;\n  \
               broken) said='{broken}' ;;\n  \
               *) said='{misshapen}' ;;\n\
             esac\n\
             printf '%s\\n' '{thread}' \"$said\" '{turn}'",
            seen = dir.path().join(SEEN_SCHEMA).display(),
            right = message(&pairs(FITTING)),
            prose = message(PROSE),
            broken = message(BROKEN),
            misshapen = message(&pairs(MISSHAPEN)),
        ),
    );
    let config = config(
        dir.path(),
        "codex",
        &["right", "prose", "broken", "misshapen"],
    );
    std::fs::write(daemon_afk(dir.path()), config).expect("write config");

    let (values, errors) = run(dir.path(), stub.path());
    assert_eq!(values, FITTING_LINES, "the pairs fold back into a map");
    assert_eq!(
        errors,
        format!(
            "{PROSE_ERROR}\n\
             broken the reply is invalid JSON: EOF while parsing a list at line 1 column 11\n\
             misshapen the reply does not fit list[Bad_File]: value[0].path is a number, not a string\n"
        ),
        "each misfit reaches Err and says why"
    );
    // codex takes the strict form: a map is a list of key and value pairs.
    let pair = object(
        &json!({"key": {"type": "string"}, "value": {"type": "integer"}}),
        &["key", "value"],
    );
    let lines = json!({"type": "array", "items": pair});
    assert_eq!(
        seen_schema(dir.path()),
        schema(&lines),
        "the strict schema file"
    );
}
