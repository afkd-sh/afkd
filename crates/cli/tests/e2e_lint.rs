//! End-to-end `afkd lint` tests: a config that breaks a rule gets that rule's finding under its
//! name and exit 1, while `afkd validate` passes the same config with no warning and exit 0, for
//! every rule in `LINT_RULES`; a line one character past the limit is one `line-length` finding
//! at column 101, in text and in JSON; a line of exactly 100 characters passes, ASCII or
//! two-byte `å`; a config `validate` refuses gets `validate`'s output byte for byte and no rule
//! runs; a stray `// fmt: on` and a marker inside a call are each a `fmt-marker` finding at
//! the marker; a package file the entry imports is linted too; the `monthly` day,
//! `instances n(N)` pool and webhook secret findings hold their words and their
//! boundaries; and a claude agent's model is found unknown at its own file, hinted with no
//! older generation, while the newest models pass.
//!
//! `lint` is a non-interactive read-only mode, so each case is a straight spawn-and-capture
//! (no PTY) over the default entry [`dir_with_config`] seeds. Every long line is built with
//! `repeat`, so this file keeps the margin it tests.

use std::fmt::Write as _;
use std::path::Path;

use afkd_app::LINT_RULES;

use crate::common::*;

/// The shipped examples, whose tour the package-agent case edits.
const EXAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");

/// `afkd lint` over the seeded default config with `args` after it, returning
/// `(stdout, stderr, code)`.
fn lint(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let mut words = vec!["lint"];
    words.extend(args);
    let out = run_subcommand_args(dir, &words);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// [`NEUTRAL`] with `line` added as its last line, and the 1-based number `line` has there.
fn neutral_with(line: &str) -> (String, usize) {
    let config = format!("{NEUTRAL}{line}\n");
    (config, NEUTRAL.lines().count() + 1)
}

/// `afkd validate` over the seeded default config, returning `(stdout, stderr, code)`.
fn validate(dir: &Path, args: &[&str]) -> (String, String, Option<i32>) {
    let mut words = vec!["validate"];
    words.extend(args);
    let out = run_subcommand_args(dir, &words);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code(),
    )
}

/// The verdict line `lint` prints for the seeded entry of `dir`.
fn verdict(dir: &Path, found: &str, files: &str) -> String {
    let root = daemon_afk(dir);
    format!(
        "{} {}: {found} — {} rules over {files}\n",
        glyph(found),
        root.display(),
        LINT_RULES.len()
    )
}

/// `n` findings, as the verdict counts them.
fn found(n: usize) -> String {
    match n {
        0 => "no findings".to_owned(),
        1 => "1 finding".to_owned(),
        n => format!("{n} findings"),
    }
}

/// The §18.1 headlines on `stderr`.
fn headlines(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter(|l| l.contains(": warning: ") || l.contains(": error: "))
        .collect()
}

/// A `daemon.afk` holding `rest`, with the std imports `rest` uses on its first line.
fn main(rest: &str) -> String {
    format!("{}\n\n{rest}", std_imports(rest))
}

/// A `service(kind)` named `name` holding `settings` (each line indented two spaces) whose
/// `on_run` runs `body` (indented for the slot).
fn service(name: &str, kind: &str, settings: &str, body: &str) -> String {
    let on_run = match kind {
        "webhook" => "on_run proc(_run: afkd.Run, _request: webhook.Request)",
        _ => "on_run proc(_run: afkd.Run)",
    };
    format!("{name} :: service({kind}) {{\n{settings}  {on_run} {{\n{body}  }}\n}}\n")
}

/// A `manual` service whose `on_run` runs `body`, in no jail unless `body` calls an agent,
/// which needs one.
fn manual(body: &str) -> String {
    let jail = if body.contains("ask ") {
        "  jail unconfined\n"
    } else {
        ""
    };
    service("notes", "manual", jail, body)
}

/// One row of the rule table: a tree that breaks `rule` and nothing else, and the headline of
/// its first finding.
struct Case {
    rule: &'static str,
    tree: Vec<(&'static str, String)>,
    headline: &'static str,
}

/// One config per rule in `LINT_RULES`, each breaking that rule alone, with realistic text:
/// wide and accented names, nested paths, a long line.
fn cases() -> Vec<Case> {
    let entry = |text: String| vec![("daemon.afk", text)];
    vec![
        Case {
            rule: "line-length",
            tree: entry(format!("{NEUTRAL}// 夜間 — {}\n", "x".repeat(93))),
            headline: "daemon.afk:8:101: warning: line-length: line is 101 characters long, \
                       over the limit of 100",
        },
        Case {
            rule: "fmt-marker",
            // A stray `// fmt: on`, then a `// fmt: off` among a call's arguments.
            tree: entry(main(&manual(
                "    // fmt: on\n    $ echo \"夜間 — 日本\"\n    _ = sh(\n      // fmt: off\n      \
                 \"echo 日本\",\n    )\n",
            ))),
            headline: "daemon.afk:5:5: warning: fmt-marker: `// fmt: on` has no `// fmt: off` \
                       before it in its block, so it turns nothing back on",
        },
        Case {
            rule: "digit-grouping",
            tree: entry(main(&manual(
                "    limit := 20000\n    $ echo \"上限 #{int.to_str(limit)} — 日本\"\n",
            ))),
            headline: "daemon.afk:5:14: warning: digit-grouping: 20000 has no _ between its \
                       thousands",
        },
        Case {
            rule: "struct-constant-body",
            tree: entry(main(&format!(
                "Team :: struct {{\n  key: str,\n  labels: list[str],\n}}\n\n\
                 DEV_TEAM :: Team{{ key: \"DEV\", labels: [ \"基盤\" ] }}\n\n{}",
                manual("    $ echo \"#{DEV_TEAM.key} — 日本\"\n")
            ))),
            headline: "daemon.afk:8:1: warning: struct-constant-body: write DEV_TEAM as a \
                       settings body",
        },
        Case {
            rule: "unused-value",
            // A value that is no result, which stays a warning where a result is an error.
            tree: entry(main(&manual("    len(\"日本 — ✓\")\n"))),
            headline: "daemon.afk:5:5: warning: unused-value: the int that len returns is never \
                       used",
        },
        Case {
            rule: "never-runs",
            tree: entry(main(&manual(
                "    fail(\"stop — 停止\")\n    $ echo \"after — 後\"\n",
            ))),
            headline: "daemon.afk:6:5: warning: never-runs: code after fail(…) never runs",
        },
        Case {
            rule: "needless-return",
            // A proc that ends on a `return` of its value, which a service calls.
            tree: entry(main(&format!(
                "label :: proc(n: int) -> str {{\n  return \"#{{int.to_str(n)}} 件 — 日本\"\n}}\n\n{}",
                manual("    $ echo \"#{label(7)}\"\n")
            ))),
            headline: "daemon.afk:4:3: warning: needless-return: this return is the body's last \
                       value; write the value alone",
        },
        Case {
            rule: "sh-duplicates-std",
            tree: entry(main(&manual("    _ = sh(\"git fetch origin master\")\n"))),
            headline: "daemon.afk:5:12: warning: sh-duplicates-std: this sh command duplicates \
                       git.fetch",
        },
        Case {
            rule: "split-duplicates-lines",
            tree: entry(main(&format!(
                "import \"std:str\"\n\n{}",
                manual(
                    "    message_text := \"夜間 — 日本\\n✓ klart\\n\"\n    lines := \
                     str.split(message_text, \"\\n\")\n    $ echo \"#{int.to_str(len(lines))} rader — 日本\"\n"
                )
            ))),
            headline: "daemon.afk:8:14: warning: split-duplicates-lines: str.split(…, \"\\n\") \
                       duplicates str.lines",
        },
        Case {
            rule: "push-loop",
            tree: entry(main(&format!(
                "import \"std:list\"\n\n{}",
                manual(
                    "    labels := [ \"日本\", \"Zoë\" ]\n    mut names: list[str] = [ ]\n    for l in \
                     labels {\n      list.push(mut names, \"#{l} ✓\")\n    }\n    $ echo \
                     \"#{int.to_str(len(names))} — 日本\"\n"
                )
            ))),
            headline: "daemon.afk:9:5: warning: push-loop: build names with list.map",
        },
        Case {
            rule: "rebuilt-arm",
            tree: entry(main(&format!(
                "BASE :: \"https://リリース.example/日本\"\n\n\
                 release_tag :: proc(body: str) -> result[str, str] {{\n  if body == \"\" {{\n    \
                 Err(\"夜間 ✓\")\n  }} else {{\n    Ok(body)\n  }}\n}}\n\n\
                 tag_url :: proc(body: str) -> result[str, str] {{\n  match release_tag(body) {{\n    \
                 Err(e) => Err(e)\n    Ok(tag) => Ok(\"#{{BASE}}/#{{tag}} — 日本\")\n  }}\n}}\n\n{}",
                manual(
                    "    match tag_url(\"v1.4\") {\n      Ok(url) => $ echo \"#{url} — 日本\"\n      \
                     Err(why) => $ echo \"#{why} ✓\"\n    }\n"
                )
            ))),
            headline: "daemon.afk:15:5: warning: rebuilt-arm: this arm gives back the value it \
                       took; write e => e",
        },
        Case {
            rule: "sh-interpolation",
            tree: entry(main(&manual(
                "    branch := \"feature/日本-ü\"\n    _ = sh(\"git checkout #{branch} — 確認\")\n",
            ))),
            headline: "daemon.afk:6:26: warning: sh-interpolation: sh pastes #{branch} into the \
                       command unquoted",
        },
        Case {
            rule: "redundant-as",
            tree: entry(main(&format!(
                "import \"std:fs\" as fs\n\n{}",
                manual("    _ = fs.write_file(\"/srv/ノート/today.md\", \"夜間 ✓\")\n")
            ))),
            headline: "daemon.afk:3:20: warning: redundant-as: \"as fs\" renames nothing: the \
                       import binds fs without it",
        },
        Case {
            rule: "too-many-positionals",
            tree: entry(main(&format!(
                "ship :: proc(build: str, site: str, names: list[str], \
                 counts: map[str, int]) {{\n  \
                 $ echo #{{build}} #{{site}} #{{int.to_str(len(names))}} #{{int.to_str(len(counts))}}\n}}\n\n{}",
                manual("    ship(\"v1.4 — 日本\", \"/srv/リポ\", [ \"web\" ], { web: 1 })\n")
            ))),
            headline: "daemon.afk:3:1: warning: too-many-positionals: `ship` takes 4 positional \
                       parameters, and at most 3 read at a call",
        },
        Case {
            rule: "too-many-returns",
            tree: entry(main(&format!(
                "tally :: proc(text: str) -> int, str, bool {{\n  \
                 return len(text), \"集計 — #{{text}}\", text != \"\"\n}}\n\n{}",
                manual(
                    "    size, label, filled := tally(\"リスト ✓\")\n    \
                     $ echo #{int.to_str(size)} #{label} #{bool.to_str(filled)}\n"
                )
            ))),
            headline: "daemon.afk:3:1: warning: too-many-returns: `tally` returns 3 values, and \
                       at most 2 read at a call",
        },
        Case {
            rule: "too-many-lines",
            tree: entry(main(&format!(
                "deploy :: proc(tag: str) {{\n{}}}\n\n{}",
                (0..101).fold(String::new(), |mut text, i| {
                    let _ = writeln!(text, "  $ echo \"steg {i}: #{{tag}} — 日本\"");
                    text
                }),
                manual("    deploy(\"v1.4 — リリース\")\n")
            ))),
            headline: "daemon.afk:3:1: warning: too-many-lines: `deploy` is 101 lines long, and \
                       a proc reads best at 100 or fewer",
        },
        Case {
            rule: "unused-mut",
            // A `mut` local that an `$ echo` only reads, and a `mut` parameter, the caller's
            // variable, that a proc only reads.
            tree: entry(main(&format!(
                "{}\nreads :: proc(mut tally: int) {{\n  $ echo \"合計 #{{int.to_str(tally)}}\"\n}}\n",
                manual(
                    "    mut tries := 0\n    $ echo \"försök #{int.to_str(tries)} — 日本 ✓\"\n    \
                     mut total := 3\n    reads(mut total)\n"
                )
            ))),
            headline: "daemon.afk:5:5: warning: unused-mut: `tries` is mut but never changed",
        },
        Case {
            rule: "unused-parameter",
            // A proc's first parameter that its body never reads; the second it reads.
            tree: entry(main(&format!(
                "ship :: proc(target: str, site: str) {{\n  $ echo \"#{{site}} — 日本\"\n}}\n\n{}",
                manual("    ship(\"/srv/リポ\", \"本番\")\n")
            ))),
            headline: "daemon.afk:3:14: warning: unused-parameter: parameter `target` is never \
                       read",
        },
        Case {
            rule: "unused-declaration",
            // A proc that nothing calls, beside a service that runs.
            tree: entry(main(&format!(
                "list_phase_names :: proc() -> list[str] {{\n  [ \"準備\", \"実行\" ]\n}}\n\n{}",
                manual("    $ echo \"夜間 — 日本 ✓\"\n")
            ))),
            headline: "daemon.afk:3:1: warning: unused-declaration: list_phase_names is declared \
                       but never used",
        },
        Case {
            rule: "unused-import",
            // An import that nothing in the file names, beside a service that runs.
            tree: entry(main(&format!(
                "import \"std:fs\"\n\n{}",
                manual("    $ echo \"夜間 — 日本 ✓\"\n")
            ))),
            headline: "daemon.afk:3:8: warning: unused-import: fs is imported but never used",
        },
        Case {
            rule: "proc-reads-no-locals",
            // A proc written inline after `:=` that reads nothing of the slot around it.
            tree: entry(main(&manual(
                "    double := proc(x: int) -> int { x * 2 }\n    $ echo \"dubbel #{int.to_str(double(21))} — 日本 ✓\"\n",
            ))),
            headline: "daemon.afk:5:5: warning: proc-reads-no-locals: double reads nothing of \
                       the code around it, so name it with ::",
        },
        Case {
            rule: "proc-description",
            // A described proc with an item for `host` and none for `tag`, in unicode text.
            tree: entry(main(&format!(
                "/// Deploys a tag — 日本 ✓.\n///\n/// Parameters:\n///   host : Where it goes — 本番.\n\
                 deploy :: proc(tag: str, host: str) {{\n  $ echo \"デプロイ #{{tag}} #{{host}}\"\n}}\n\n{}",
                manual("    deploy(\"v1.4 — リリース\", \"本番\")\n")
            ))),
            headline: "daemon.afk:7:1: warning: proc-description: the description of deploy has \
                       no item for tag",
        },
        Case {
            rule: "scratch-dir-bound",
            tree: entry(main(&format!(
                "work_jail :: jail {{\n  read_write [ \"/srv/リポ\", run.scratch_dir ]\n}}\n\n{}",
                service(
                    "build",
                    "manual",
                    "  work_dir \"/srv/リポ/app\"\n  jail     work_jail\n",
                    "    $ make\n"
                )
            ))),
            headline: "daemon.afk:4:27: warning: scratch-dir-bound: the run's scratch dir is \
                       bound automatically",
        },
        Case {
            rule: "work-dir-unbound",
            tree: entry(main(&format!(
                "work_jail :: jail {{\n  read_write \"/srv/データ\"\n}}\n\n{}",
                service(
                    "build",
                    "manual",
                    "  work_dir \"/srv/elsewhere\"\n  jail     work_jail\n",
                    "    $ make\n"
                )
            ))),
            headline: "daemon.afk:8:12: warning: work-dir-unbound: work_dir \"/srv/elsewhere\" \
                       is not under a path the jail binds",
        },
        Case {
            rule: "paused-queue",
            tree: entry(main(&format!(
                "idle :: queue {{ capacity 0 }}\n\n{}",
                service("notes", "manual", "  queue idle\n", "    $ true\n")
            ))),
            headline: "daemon.afk:3:26: warning: paused-queue: queue \"idle\" is paused at \
                       capacity 0",
        },
        Case {
            rule: "instances-pool",
            tree: entry(main(&service(
                "bosse",
                "interval",
                "  every     1m\n  instances n(3)\n",
                "    $ true\n",
            ))),
            headline: "daemon.afk:5:13: warning: instances-pool: a pool of up to 3 copies \
                       behind service(interval) adds runs, not capacity",
        },
        Case {
            rule: "monthly-day",
            tree: entry(main(&service(
                "month_end",
                "monthly",
                "  day [ 31 ]\n  at  [ \"09:00\" ]\n",
                "    $ true\n",
            ))),
            headline: "daemon.afk:4:9: warning: monthly-day: day 31 never runs in a month \
                       shorter than 31 days",
        },
        Case {
            rule: "short-webhook-secret",
            tree: entry(main(&service(
                "deploy",
                "webhook",
                "  secret \"deploy-hook\"\n",
                "    $ echo \"デプロイ — deploy ✓\"\n",
            ))),
            headline: "daemon.afk:4:10: warning: short-webhook-secret: webhook secret is \
                       shorter than 32 characters",
        },
        Case {
            rule: "password-nil",
            tree: entry(main(&format!(
                "daemon {{\n  listen   \"127.0.0.1:7878\"\n  password nil\n}}\n\n{}",
                manual("    $ true\n")
            ))),
            headline: "daemon.afk:5:12: warning: password-nil: password nil binds the TCP \
                       endpoint unauthenticated",
        },
        Case {
            rule: "unknown-skill",
            tree: entry(main(&format!(
                "editor :: agent(claude) {{ skills \"house-style\"; allow \"Bash\" }}\n\n{}",
                manual("    $ true\n")
            ))),
            headline: "daemon.afk:3:34: warning: unknown-skill: skill \"house-style\" is not \
                       provided by an installed plugin",
        },
        Case {
            rule: "unread-file",
            tree: vec![
                ("daemon.afk", NEUTRAL.to_owned()),
                (
                    "plugins/@nobody/ghost.afk",
                    "token \"s3cret — 秘密\"\n".to_owned(),
                ),
            ],
            headline: "plugins/@nobody/ghost.afk:1:1: warning: unread-file: no plugin \
                       @nobody/ghost is installed, so this file is ignored",
        },
        Case {
            rule: "skipped-service",
            tree: entry(main(&format!(
                "main :: proc() {{\n  $ echo \"日本 — main\"\n}}\n\n{}",
                manual("    $ true\n")
            ))),
            headline: "daemon.afk:7:1: warning: skipped-service: notes is a service and is \
                       skipped when the file runs as a script",
        },
        Case {
            rule: "unknown-model",
            tree: entry(main(&format!(
                "critic :: agent(claude) {{ model \"claude-sonnet-6\"; allow \"Read\" }}\n\n{}",
                manual("    _ = ask critic(\"レビュー — review ✓\")\n")
            ))),
            headline: "daemon.afk:3:33: warning: unknown-model: unrecognized model \
                       `claude-sonnet-6` in agent `critic` — forwarded to the worker as written",
        },
    ]
}

/// The home `case`'s tree is seeded in: its `daemon.afk` the default entry, its other files
/// beside it.
fn seeded(case: &Case) -> tempfile::TempDir {
    let (_, entry) = &case.tree[0];
    let dir = dir_with_config(entry);
    for (rel, text) in &case.tree[1..] {
        write_sibling(dir.path(), rel, text);
    }
    dir
}

#[test]
fn every_rule_is_found_by_lint_and_passed_by_validate() {
    let cases = cases();
    let rules: Vec<&str> = cases.iter().map(|case| case.rule).collect();
    let named: Vec<&str> = LINT_RULES.iter().map(afkd_app::LintRule::name).collect();
    assert_eq!(rules, named, "one row per rule, in LINT_RULES' order");

    for case in &cases {
        let rule = case.rule;
        let dir = seeded(case);
        let root = daemon_afk(dir.path());

        let (stdout, stderr, code) = lint(dir.path(), &[]);
        assert_eq!(
            code,
            Some(1),
            "{rule}: a finding exits 1:\n{stdout}{stderr}"
        );
        let found_lines = headlines(&stderr);
        assert!(!found_lines.is_empty(), "{rule}: no finding:\n{stderr}");
        for line in &found_lines {
            assert!(
                line.contains(&format!(": warning: {rule}: ")),
                "{rule}: a finding of another rule, or an error: {line}\n{stderr}"
            );
        }
        assert_eq!(found_lines[0], case.headline, "{rule}:\n{stderr}");
        assert_eq!(
            stdout,
            verdict(dir.path(), &found(found_lines.len()), "1 file"),
            "{rule}"
        );

        let (stdout, stderr, code) = validate(dir.path(), &[]);
        assert_eq!(code, Some(0), "{rule}: validate passes:\n{stdout}{stderr}");
        assert_eq!(stdout, format!("✓ {}: valid\n", root.display()), "{rule}");
        assert!(
            !stderr.contains("warning") && !stderr.contains('⚠'),
            "{rule}: validate prints no warning:\n{stderr}"
        );
    }

    // Under `--log-format json`, a load rule's finding leads its message with its name too.
    let case = cases.iter().find(|case| case.rule == "monthly-day");
    let dir = seeded(case.expect("the table has a monthly-day row"));
    let (_, stderr, code) = lint(dir.path(), &["--log-format=json"]);
    assert_eq!(code, Some(1), "{stderr}");
    let objects: Vec<serde_json::Value> = stderr
        .lines()
        .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
        .collect();
    assert_eq!(objects.len(), 1, "{stderr}");
    assert_eq!(
        objects[0]["message"], "monthly-day: day 31 never runs in a month shorter than 31 days",
        "{stderr}"
    );
    assert_eq!(objects[0]["severity"], "warning", "{stderr}");
}

#[test]
fn a_result_nobody_reads_a_local_never_read_and_a_match_missing_a_case_are_load_errors() {
    // `afkd validate` refuses a config that holds a bare `sh(…)`, a local nothing reads and a
    // `match` that leaves a case of its enum with no arm: exit 1, each of the three errors
    // printed with its hint, and the verdict counts them. `afkd lint` runs no rule on it.
    let config = "import \"afkd\"; import \"svc:manual\"\n\n\
                  Level :: enum { Low, High }\n\n\
                  watch :: proc(level: Level) {\n  match level {\n    Low => $ echo 日本\n  }\n}\n\n\
                  notes :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    \
                  sh(\"echo 日本 — ✓\")\n    title := \"eden\"\n    watch(Low)\n  }\n}\n";
    let dir = dir_with_config(config);

    let (stdout, stderr, code) = validate(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    for (message, hint) in [
        (
            "daemon.afk:13:5: error: the result[afkd.Process_Result, afkd.Process_Error] that \
             sh returns is never used",
            "hint: match it, as in match sh(…) { Ok(v) => …; Err(e) => fail(e.message) }, or \
             drop it with _ = sh(…)",
        ),
        (
            "daemon.afk:14:5: error: local `title` is never read",
            "hint: rename it _title if it is unread on purpose",
        ),
        (
            "daemon.afk:6:3: error: match does not cover High",
            "hint: add an arm for it: High => …, or _ => … for the rest",
        ),
    ] {
        assert!(stderr.contains(message), "{message}\n{stderr}");
        assert!(stderr.contains(hint), "{hint}\n{stderr}");
    }
    assert_eq!(headlines(&stderr).len(), 3, "{stderr}");
    assert!(stdout.contains(": invalid — 3 errors"), "{stdout}");

    // The same config, with each fault written on purpose, loads clean.
    let fixed = config
        .replace("    sh(\"echo", "    _ = sh(\"echo")
        .replace("title := ", "_title := ")
        .replace(
            "Low => $ echo 日本\n",
            "Low => $ echo 日本\n    High => $ echo ✓\n",
        );
    let dir = dir_with_config(&fixed);
    let (stdout, stderr, code) = validate(dir.path(), &[]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
}

fn glyph(found: &str) -> char {
    if found == "no findings" {
        '✓'
    } else {
        '✗'
    }
}

#[test]
fn a_line_of_101_characters_is_one_finding_at_column_101() {
    let long = format!("// {}", "x".repeat(98));
    let (config, at) = neutral_with(&long);
    let dir = dir_with_config(&config);

    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "a finding exits 1: {stderr}");
    let message = "line is 101 characters long, over the limit of 100";
    assert_eq!(
        stderr,
        format!(
            "daemon.afk:{at}:101: warning: line-length: {message}\n{long}\n{}^\n",
            " ".repeat(100)
        ),
        "one finding: the headline, the line and one caret under column 101"
    );
    assert_eq!(stdout, verdict(dir.path(), "1 finding", "1 file"));

    // The same finding as one §18.1 JSON object, the verdict unchanged.
    let (json_stdout, json_stderr, json_code) = lint(dir.path(), &["--log-format=json"]);
    assert_eq!(json_code, Some(1), "{json_stderr}");
    assert_eq!(
        json_stdout, stdout,
        "the verdict does not change under json"
    );
    let lines: Vec<&str> = json_stderr.lines().collect();
    assert_eq!(lines.len(), 1, "one JSON line: {json_stderr}");
    let finding: serde_json::Value = serde_json::from_str(lines[0]).expect("a JSON object");
    assert_eq!(finding["file"], "daemon.afk", "{finding}");
    assert_eq!(finding["line"], at, "{finding}");
    assert_eq!(finding["col"], 101, "{finding}");
    assert_eq!(finding["severity"], "warning", "{finding}");
    assert_eq!(
        finding["message"],
        format!("line-length: {message}"),
        "{finding}"
    );
    assert_eq!(finding["source"], long.as_str(), "{finding}");
}

#[test]
fn lines_of_exactly_100_characters_are_clean() {
    // ASCII, and two-byte `å`: 198 bytes, which a byte count would flag.
    for line in [
        format!("// {}", "x".repeat(97)),
        format!("//{}", "å".repeat(98)),
    ] {
        assert_eq!(line.chars().count(), 100, "{line}");
        let (config, _) = neutral_with(&line);
        let dir = dir_with_config(&config);
        let (stdout, stderr, code) = lint(dir.path(), &[]);
        assert_eq!(code, Some(0), "{line}: {stderr}");
        assert!(!stderr.contains("line-length"), "{line}: {stderr}");
        assert_eq!(
            stdout,
            verdict(dir.path(), "no findings", "1 file"),
            "{line}"
        );
    }
}

#[test]
fn a_config_validate_refuses_gets_its_card_and_no_rule_runs() {
    let long = format!("// {}", "x".repeat(117));
    let dir = dir_with_config(&format!(
        "import \"afkd\"; import \"svc:interval\"\n\n{long}\n\
         broken :: service(interval) {{\n  every     1h\n  autostart mabye\n\n  \
         on_run proc(_run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
    ));

    let linted = run_subcommand(dir.path(), "lint");
    let validated = run_subcommand(dir.path(), "validate");
    assert_eq!(linted.status.code(), Some(1), "an invalid config exits 1");
    assert_eq!(linted.stdout, validated.stdout, "the verdict is validate's");
    assert_eq!(linted.stderr, validated.stderr, "the card is validate's");
    let stdout = String::from_utf8_lossy(&linted.stdout);
    let stderr = String::from_utf8_lossy(&linted.stderr);
    assert!(stdout.contains(": invalid — 1 error"), "{stdout}");
    assert!(
        stderr.contains("mabye"),
        "the card names the fault: {stderr}"
    );
    assert!(
        !stdout.contains("line-length") && !stderr.contains("line-length"),
        "no rule ran: {stdout}{stderr}"
    );
}

#[test]
fn a_package_file_is_linted_too() {
    let long = format!("// {}", "å".repeat(120));
    let package = format!(
        "{long}\nnoop :: service(manual) {{\n  \
         on_run proc(_run: afkd.Run) {{\n    $ true\n  }}\n}}\n"
    );
    let dir = dir_with_tree("", &[("lun", &package)]);

    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stderr}");
    let headlines: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains(": warning: "))
        .collect();
    assert_eq!(
        headlines,
        vec![concat!(
            "lun/lun.afk:3:101: warning: line-length: ",
            "line is 123 characters long, over the limit of 100"
        )],
        "the one finding is in the package file: {stderr}"
    );
    assert_eq!(stdout, verdict(dir.path(), "1 finding", "2 files"));
}

#[test]
fn a_test_file_is_linted_too_and_no_test_runs() {
    // `_test.afk` files and test blocks are loaded and linted as any file is (reference §19.4),
    // which runs none of them: a test that would fail changes nothing, and `validate` reads none.
    let long = format!("// {}", "å".repeat(120));
    let dir = dir_with_config(&format!(
        "{NEUTRAL}\ntest \"would fail\" {{\n  fail(\"never run\")\n}}\n"
    ));
    write_sibling(
        dir.path(),
        "daemon_test.afk",
        &format!("{long}\n\ntest \"also\" {{\n}}\n"),
    );

    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(
        headlines(&stderr),
        vec![concat!(
            "daemon_test.afk:1:101: warning: line-length: ",
            "line is 123 characters long, over the limit of 100"
        )],
        "the one finding is in the test file: {stderr}"
    );
    assert_eq!(stdout, verdict(dir.path(), "1 finding", "2 files"));

    let (stdout, stderr, code) = validate(dir.path(), &[]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(!stderr.contains("warning"), "{stderr}");
}

/// `afkd lint` and `afkd validate` over the config `config`: the lint's one finding as its
/// whole §18.1 block, after asserting that validate passes it with no warning.
#[track_caller]
fn lone_finding(config: &str) -> String {
    let dir = dir_with_config(config);
    let (stdout, stderr, code) = validate(dir.path(), &[]);
    assert_eq!(
        code,
        Some(0),
        "a finding never fails validate:\n{stdout}{stderr}"
    );
    assert!(stdout.contains(": valid"), "{stdout}");
    assert!(
        !stderr.contains("warning") && !stderr.contains('⚠') && !stdout.contains('⚠'),
        "validate prints no warning:\n{stdout}{stderr}"
    );

    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(headlines(&stderr).len(), 1, "one finding:\n{stderr}");
    assert_eq!(
        stdout,
        verdict(dir.path(), "1 finding", "1 file"),
        "{stderr}"
    );
    stderr
}

#[test]
fn a_stray_fmt_on_and_a_marker_inside_a_call_are_each_a_finding_at_the_marker() {
    let cases = cases();
    let case = cases.iter().find(|case| case.rule == "fmt-marker");
    let dir = seeded(case.expect("the table has a fmt-marker row"));
    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(
        stderr,
        "daemon.afk:5:5: warning: fmt-marker: `// fmt: on` has no `// fmt: off` before it in its \
         block, so it turns nothing back on\n    // fmt: on\n    ^^^^^^^^^^\n  hint: put \
         `// fmt: off` on a line of its own before the lines to keep, in the same block, or \
         delete this line\n\
         daemon.afk:8:7: warning: fmt-marker: `// fmt: off` is inside an expression, where afkd \
         fmt does not read it\n      // fmt: off\n      ^^^^^^^^^^^\n  hint: put it on a line \
         of its own between two statements, settings, declarations, list items or map entries\n"
    );
    assert_eq!(stdout, verdict(dir.path(), &found(2), "1 file"));
}

/// A `service(monthly)` named `name` on the `day` list `days`, at nine.
fn monthly(name: &str, days: &str) -> String {
    main(&service(
        name,
        "monthly",
        &format!("  day [ {days} ]\n  at  [ \"09:00\" ]\n"),
        "    $ true\n",
    ))
}

#[test]
fn monthly_day_31_is_a_finding_and_stays_valid() {
    // ADR-0048: a `day 31` overshoot is a nudge, not a fault: a finding naming the overshoot,
    // its note and the always-present spelling, while the config stays valid.
    let block = lone_finding(&monthly("month_end", "31"));
    assert_eq!(
        block,
        "daemon.afk:4:9: warning: monthly-day: day 31 never runs in a month shorter than 31 \
         days\n  day [ 31 ]\n        ^^\n  note: such a month is skipped, not shifted to its \
         last day\n  hint: use Last or a Last_<Weekday> token for the end of every month\n"
    );
}

#[test]
fn monthly_fifth_ordinal_is_a_finding_and_stays_valid() {
    // ADR-0054, the load half: a `Fifth_Mon` overshoot names the token and the weekday some
    // months have only four of, with the same hint as `day 31`.
    let block = lone_finding(&monthly("sweep", "Fifth_Mon"));
    assert!(
        block.starts_with(
            "daemon.afk:4:9: warning: monthly-day: Fifth_Mon never runs in a month with only \
             four Mondays\n"
        ),
        "{block}"
    );
    assert!(
        block.contains("hint: use Last or a Last_<Weekday> token for the end of every month"),
        "{block}"
    );
}

#[test]
fn instances_pool_without_claims_is_a_finding_and_stays_valid() {
    // ADR-0047's `auto` amendment: an elastic pool behind a trigger that claims no work is a
    // nudge, not a fault. The pool still loads and runs; the copies add runs, not capacity.
    let block = lone_finding(&main(&service(
        "bosse",
        "interval",
        "  every     1m\n  instances n(3)\n",
        "    $ true\n",
    )));
    assert!(
        block.starts_with(
            "daemon.afk:5:13: warning: instances-pool: a pool of up to 3 copies behind \
             service(interval) adds runs, not capacity\n"
        ),
        "{block}"
    );
    assert!(
        block
            .contains("note: a pool grows with claimed work, and service(interval) claims nothing"),
        "{block}"
    );
}

#[test]
fn a_short_webhook_secret_is_one_finding_in_text_and_json() {
    // reference §11.7: a webhook `secret` under 32 characters is one finding at its span, in
    // text and in JSON; 32 characters is clean. The length is counted in characters, so the
    // boundary rows are wide: 31 and 32 characters in 36 and 37 bytes, which a byte count
    // would get wrong both ways. `validate` prints no warning for any of them.
    for (secret, chars, short) in [
        ("short-id", 8, true),
        ("0123456789abcdef0123456789ab部署ö", 31, true),
        ("0123456789abcdef0123456789abc部署ö", 32, false),
        (
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            64,
            false,
        ),
    ] {
        assert_eq!(secret.chars().count(), chars, "{secret}");
        let config = main(&service(
            "deploy",
            "webhook",
            &format!("  secret \"{secret}\"\n"),
            "    $ echo \"デプロイ — deploy ✓\"\n",
        ));
        let dir = dir_with_config(&config);
        for json in [false, true] {
            let args: &[&str] = if json { &["--log-format=json"] } else { &[] };
            let (stdout, stderr, code) = validate(dir.path(), args);
            assert_eq!(code, Some(0), "{secret}: {stdout}{stderr}");
            assert!(!stderr.contains("warning"), "{secret}: {stderr}");
        }
        if !short {
            let (stdout, stderr, code) = lint(dir.path(), &[]);
            assert_eq!(code, Some(0), "{secret}: {stderr}");
            assert_eq!(stderr, "", "{secret}");
            assert_eq!(
                stdout,
                verdict(dir.path(), "no findings", "1 file"),
                "{secret}"
            );
            continue;
        }
        let block = lone_finding(&config);
        assert!(
            block.starts_with(
                "daemon.afk:4:10: warning: short-webhook-secret: webhook secret is shorter than \
                 32 characters\n"
            ),
            "{secret}: {block}"
        );
        let (_, stderr, code) = lint(dir.path(), &["--log-format=json"]);
        assert_eq!(code, Some(1), "{secret}: {stderr}");
        let objects: Vec<serde_json::Value> = stderr
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
            .collect();
        let [object] = &objects[..] else {
            panic!("{secret}: one object: {stderr}");
        };
        assert_eq!(object["line"], 4, "{secret}: {object}");
        assert_eq!(
            object["message"], "short-webhook-secret: webhook secret is shorter than 32 characters",
            "{secret}: {object}"
        );
    }
}

#[test]
fn an_unknown_sonnet_is_hinted_no_older_generation() {
    // Every sonnet afkd knows is older than 6, so the finding has the caret on the value and
    // no hint at all, where the edit distance alone would offer `claude-sonnet-5`.
    let block = lone_finding(&main(&format!(
        "critic :: agent(claude) {{ model \"claude-sonnet-6\" }}\n\n{}",
        manual("    _ = ask critic(\"レビュー — review ✓\")\n")
    )));
    assert_eq!(
        block,
        "daemon.afk:3:33: warning: unknown-model: unrecognized model `claude-sonnet-6` in agent \
         `critic` — forwarded to the worker as written\ncritic :: \
         agent(claude) { model \"claude-sonnet-6\" }\n                                \
         ^^^^^^^^^^^^^^^^^\n"
    );

    // A typo of the newest sonnet is hinted with it, not with the `claude-sonnet-4-5` the
    // edit distance once found.
    let block = lone_finding(&main(&format!(
        "critic :: agent(claude) {{ model \"claude-sonet-5-5\" }}\n\n{}",
        manual("    _ = ask critic(\"レビュー — review ✓\")\n")
    )));
    assert!(
        block.ends_with("  hint: did you mean `claude-sonnet-5-5`?\n"),
        "{block}"
    );
}

#[test]
fn the_newest_claude_models_lint_clean() {
    let config = main(&format!(
        "critic :: agent(claude) {{ model \"claude-sonnet-5-5\" }}\n\
         scout :: agent(claude) {{ model \"claude-haiku-5-5\" }}\n\n{}",
        manual("    _ = ask critic(\"レビュー — review ✓\")\n    _ = ask scout(\"偵察\")\n")
    ));
    let dir = dir_with_config(&config);
    let (stdout, stderr, code) = lint(dir.path(), &[]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(stderr, "", "no finding");
    assert_eq!(stdout, verdict(dir.path(), "no findings", "1 file"));
}

#[test]
fn every_example_lints_clean() {
    // Each gallery lesson, the tour and the seeded default config, linted by its entry file
    // under the docs' check environment, has no `proc-description`, no `push-loop`, no
    // `rebuilt-arm`, no `split-duplicates-lines`, no `struct-constant-body`, no
    // `needless-return`, no `unused-declaration` and no `unused-import` finding: a described
    // proc in an example has an item for each parameter and a `Returns` paragraph when it
    // returns a value, no example builds a list with `list.push` where `list.map` or
    // `list.filter` gives it, no `match` arm in one takes a value apart only to build it
    // again, no example cuts a text at a line end with `str.split`, a struct constant is
    // written as a settings body, no proc of one ends on a `return` `afkd fmt` takes out, and
    // every declaration and import an example makes is named by it. The tour's `agents/agents.afk`
    // keeps one finding of another rule, a skill no plugin of this test installs, so the
    // assertion holds to these rules alone.
    let mut entries: Vec<std::path::PathBuf> =
        std::fs::read_dir(Path::new(EXAMPLES).join("gallery"))
            .expect("read the gallery")
            .map(|lesson| lesson.expect("a lesson").path().join("daemon.afk"))
            .filter(|entry| entry.is_file())
            .collect();
    entries.push(Path::new(EXAMPLES).join("tour/daemon.afk"));
    entries.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../app/assets/default-config.afk"));
    entries.sort();
    assert!(
        entries.len() >= 26,
        "the walk found only {} examples, so it is broken",
        entries.len()
    );
    let dir = dir_with_config("");
    let secrets = doc_secret_env();
    let mut failures = Vec::new();
    for entry in &entries {
        let shown = entry.display().to_string();
        let out = run_subcommand_args_with_env(dir.path(), &["lint", &shown], &secrets);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let found: Vec<&str> = headlines(&stderr)
            .into_iter()
            .filter(|line| {
                [
                    "proc-description",
                    "push-loop",
                    "rebuilt-arm",
                    "split-duplicates-lines",
                    "struct-constant-body",
                    "needless-return",
                    "unused-declaration",
                    "unused-import",
                ]
                .iter()
                .any(|rule| line.contains(&format!(": warning: {rule}: ")))
            })
            .collect();
        if !found.is_empty() || !matches!(out.status.code(), Some(0 | 1)) {
            failures.push(format!("{shown}:\n{stdout}{stderr}"));
        }
    }
    assert!(
        failures.is_empty(),
        "a shipped example's description is not complete, it builds a list by push where \
         list.map or list.filter gives it, it rebuilds a match arm where a last name => name \
         arm gives it back, it splits a text at a line end instead of calling str.lines, it \
         writes a struct constant as a literal, it ends a proc on a return fmt takes out, or \
         it declares or imports what nothing names:\n{}",
        failures.join("\n")
    );
}

#[test]
fn a_package_agents_unknown_model_is_found_at_its_own_file() {
    // The tour with `agents.coder`'s model changed to one afkd does not know: the finding names
    // `agents/agents.afk`, the file the `model` line is in, not the entry `daemon.afk`, whose
    // line of the same number is something else, and `validate` passes the tree in silence.
    // The files are copied by read and write, so the copies are fresh, and the line is found,
    // so a tour edit moves it along.
    let dir = dir_with_config("");
    let tour = Path::new(EXAMPLES).join("tour");
    let read = |rel: &str| {
        std::fs::read_to_string(tour.join(rel)).unwrap_or_else(|e| panic!("read tour/{rel}: {e}"))
    };
    let agents = read("agents/agents.afk");
    let coder = agents
        .lines()
        .position(|l| l.starts_with("coder :: agent(claude)"))
        .expect("the tour declares `coder`");
    let offset = agents
        .lines()
        .skip(coder)
        .position(|l| l.trim_start().starts_with("model "))
        .expect("`coder` sets a model");
    let line = coder + offset + 1;
    let mut lines: Vec<String> = agents.lines().map(str::to_owned).collect();
    lines[line - 1] = lines[line - 1].replace("\"sonnet\"", "\"claude-sonnet-6\"");
    let edited = lines.join("\n") + "\n";
    assert_ne!(edited, agents, "the `coder` model line is rewritten");
    std::fs::write(dir.path().join("daemon.afk"), read("daemon.afk")).expect("write the entry");
    std::fs::create_dir_all(dir.path().join("agents")).expect("mk the agents package");
    std::fs::write(dir.path().join("agents/agents.afk"), edited).expect("write the package");

    let (stdout, stderr, code) = validate(dir.path(), &["daemon.afk"]);
    assert_eq!(code, Some(0), "a finding is not a fault:\n{stdout}{stderr}");
    assert!(
        !stderr.contains("warning") && !stdout.contains("claude-sonnet-6"),
        "validate prints no warning:\n{stdout}{stderr}"
    );

    let (stdout, stderr, code) = lint(dir.path(), &["daemon.afk"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    let found: Vec<&str> = headlines(&stderr)
        .into_iter()
        .filter(|l| l.contains(": warning: unknown-model: "))
        .collect();
    let [headline] = found[..] else {
        panic!("one unknown-model finding:\n{stderr}");
    };
    assert!(
        headline.starts_with(&format!("agents/agents.afk:{line}:"))
            && headline.contains("unrecognized model `claude-sonnet-6` in agent `agents.coder`"),
        "the finding names the package file:\n{stderr}"
    );
}
