//! The first-try measurement: **`evals/first-try/tasks/` holds at least twenty everyday
//! job descriptions, and `tools/first-try` has an agent write each one, runs `afkd
//! validate` on it once, and reports how many passed with the errors of the rest.**
//!
//! A real run needs a logged-in agent and money, so these tests stand a `sh` stub in for
//! the agent through `--agent`, and the real `afkd` behind a wrapper that counts its calls.
//! The stub checks what an agent is handed — the docs alone, without a task's `env:` line,
//! from outside any git work tree, with auto-memory off — before it writes anything, so a
//! check that fails turns a pass into a failure the report assertions catch. The default
//! agent's argv is read through `--print-agent-argv`, which builds and runs nothing.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use afkd_lang::fence::DOC_SECRET;
use afkd_lang::schema::MIN_SECRET_LEN;

use crate::common::write_executable;

/// The repository root, reached from this crate the way the `llms.txt` contract reaches it.
const REPO_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The smallest shipped config, measured valid.
const VALID_JOB: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../examples/gallery/02-interval-job/daemon.afk"
);

/// The variable the stub's `job-e` and `job-f` jobs read their webhook secret from at load.
const HOOK_SECRET: &str = "FIRST_TRY_HOOK_SECRET";

/// A variable a task names that no job reads.
const SPARE_TOKEN: &str = "FIRST_TRY_SPARE_TOKEN";

/// The variables the counting `afkd` records on each call: task 07's secret and the two
/// above. [`first_try`] keeps the caller's own values of them out of the harness.
const RECORDED: &[&str] = &["DEPLOY_HOOK_SECRET", HOOK_SECRET, SPARE_TOKEN];

/// Runs `tools/first-try` with `args` from the repository root.
fn first_try(args: &[&str]) -> Output {
    let mut command = Command::new("python3");
    command
        .arg(Path::new(REPO_ROOT).join("tools/first-try"))
        .args(args)
        .current_dir(REPO_ROOT);
    // Leave out a value the caller exported, so a variable the harness does not set is unset.
    for name in RECORDED {
        command.env_remove(name);
    }
    command.output().expect("run tools/first-try")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Writes one task file per `(slug, body)` into a fresh `tasks/` under `root`.
fn write_tasks(root: &Path, tasks: &[(&str, &str)]) -> PathBuf {
    let dir = root.join("tasks");
    fs::create_dir(&dir).expect("make tasks dir");
    for (slug, body) in tasks {
        fs::write(dir.join(format!("{slug}.md")), body).expect("write task");
    }
    dir
}

/// How a [`secret_job`] reads its secret from the environment at load, failing the load when
/// the variable is unset.
#[derive(Debug, Clone, Copy)]
enum SecretRead {
    /// Through a `required_env` proc of the job's own.
    Proc,
    /// Where the secret is written, as `env.get("NAME") ?? fail("NAME is unset")`, the form
    /// the docs teach.
    OneLine,
}

/// A webhook job that reads its secret from the variable `name` at load, in the form `read`.
fn secret_job(name: &str, read: SecretRead) -> String {
    let (helper, secret) = match read {
        SecretRead::Proc => (
            r##"/// Reads the environment variable `name`, failing when it is unset.
///
/// Parameters:
///   name : The variable to read.
///
/// Returns its value.
required_env :: proc(name: str) -> str {
  env.get(name) ?? fail("#{name} is unset")
}

"##,
            format!(r#"required_env("{name}")"#),
        ),
        SecretRead::OneLine => (
            "",
            format!(r#"env.get("{name}") ?? fail("{name} is unset")"#),
        ),
    };
    format!(
        r#"import "afkd"
import "std:env"
import "svc:webhook"

{helper}deploy :: service(webhook) {{
  secret {secret}

  work_dir "/srv/site"

  on_run proc(run: afkd.Run, request: webhook.Request) {{
    $ ./deploy.sh
  }}
}}
"#
    )
}

/// A stub agent that checks its inputs, records its argv in `argv.txt`, then acts on the
/// marker its task holds: `job-a` writes a valid job, `job-b` the same job with `every`
/// misspelt, `job-c` gives up without writing one, `job-d` fails as a logged-out claude
/// does, and `job-e` and `job-f` write a [`secret_job`] reading [`HOOK_SECRET`], `job-e`
/// through a proc and `job-f` in the one-line form. A task whose words name
/// `DEPLOY_HOOK_SECRET`, as task 07's do, gets one reading that through a proc, and a task
/// with none of these fails a check.
fn stub_agent(root: &Path) -> String {
    let path = root.join("agent.sh");
    let hook_job = root.join("hook-secret.afk");
    fs::write(&hook_job, secret_job(HOOK_SECRET, SecretRead::Proc))
        .expect("write the hook secret job");
    let one_line_job = root.join("hook-secret-one-line.afk");
    fs::write(&one_line_job, secret_job(HOOK_SECRET, SecretRead::OneLine))
        .expect("write the one-line hook secret job");
    let deploy_job = root.join("deploy-secret.afk");
    fs::write(
        &deploy_job,
        secret_job("DEPLOY_HOOK_SECRET", SecretRead::Proc),
    )
    .expect("write the deploy job");
    let body = format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > argv.txt
prompt=$(cat)
check() {{ echo "check failed: $1"; exit 0; }}
case "$prompt" in *"Write an afkd configuration"*) ;; *) check "prompt.md not on stdin" ;; esac
printf '%s\n' "$prompt" | grep -q '^env:' && check "the env line reached the agent"
for f in afkd/llms.txt afkd/docs/language/guide.md \
    afkd/examples/gallery/02-interval-job/daemon.afk; do
  [ -f "$f" ] || check "no $f"
done
for f in afkd/docs/adr afkd/spec skills; do
  [ -e "$f" ] && check "$f was handed over"
done
[ -z "$(ls -A job)" ] || check "job/ is not empty"
d=$(pwd -P)
while :; do
  [ -e "$d/.git" ] && check "a git work tree at $d"
  [ "$d" = / ] && break
  d=$(dirname "$d")
done
[ "$CLAUDE_CODE_DISABLE_AUTO_MEMORY" = 1 ] || check "auto-memory is on"
case "$prompt" in
  *job-a*) cp '{VALID_JOB}' job/daemon.afk ;;
  *job-b*) sed 's/every 1h/everyy 1h/' '{VALID_JOB}' > job/daemon.afk ;;
  *job-c*) echo "gave up" ;;
  *job-d*) echo "Not logged in"; exit 1 ;;
  *job-e*) cp '{hook_job}' job/daemon.afk ;;
  *job-f*) cp '{one_line_job}' job/daemon.afk ;;
  *DEPLOY_HOOK_SECRET*) cp '{deploy_job}' job/daemon.afk ;;
  *) check "no task the stub knows on stdin" ;;
esac
"#,
        hook_job = hook_job.display(),
        one_line_job = one_line_job.display(),
        deploy_job = deploy_job.display(),
    );
    write_executable(&path, &body);
    format!("sh {}", path.display())
}

/// An `afkd` that appends its cwd and argv to `calls.txt` under `root`, and its cwd and each
/// [`RECORDED`] variable's value, `(unset)` for one unset, to `env.txt`, then runs the real
/// binary.
fn counting_afkd(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let path = root.join("afkd");
    let calls = root.join("calls.txt");
    let env = root.join("env.txt");
    let mut values = String::new();
    for name in RECORDED {
        let _ = write!(values, " {name}=${{{name}-(unset)}}");
    }
    let body = format!(
        "#!/bin/sh\necho \"$(pwd) $*\" >> '{calls}'\necho \"$(pwd){values}\" >> '{env}'\n\
         exec '{afkd}' \"$@\"\n",
        calls = calls.display(),
        env = env.display(),
        afkd = env!("CARGO_BIN_EXE_afkd"),
    );
    write_executable(&path, &body);
    (path, calls, env)
}

/// The one line of `env`, as [`counting_afkd`] writes it, from a call made in `dir`.
fn env_line_of(env: &str, dir: &Path) -> String {
    let dir = dir.display().to_string();
    let lines: Vec<&str> = env
        .lines()
        .filter(|line| line.split_once(' ').is_some_and(|(cwd, _)| cwd == dir))
        .collect();
    assert_eq!(lines.len(), 1, "not one call from {dir} in {env}");
    lines[0].to_owned()
}

/// Whether `name` is one a task's `env:` line may name: an ASCII letter or `_`, then ASCII
/// letters, digits and `_`.
fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[test]
fn task_set_holds_twenty_everyday_jobs() {
    let dir = Path::new(REPO_ROOT).join("evals/first-try/tasks");
    let mut titles = Vec::new();
    for entry in fs::read_dir(&dir).expect("read the task dir") {
        let path = entry.expect("task entry").path();
        let name = path.display().to_string();
        assert!(
            path.extension().is_some_and(|ext| ext == "md"),
            "{name} is not a .md task"
        );
        let text = fs::read_to_string(&path).expect("read task");
        let (title, body) = text.split_once('\n').unwrap_or((&text, ""));
        let title = title.strip_prefix("# ");
        assert!(
            title.is_some_and(|t| !t.trim().is_empty()),
            "{name} opens with no `# ` title"
        );
        assert!(
            !body.trim().is_empty(),
            "{name} has no description under its title"
        );
        assert!(
            !text.contains("```"),
            "{name} holds a fence, which would hand the agent a config"
        );
        // An `env:` line closes the task, and its words name every variable it lists to the
        // agent, which is not handed the line.
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        for (at, line) in lines.iter().enumerate() {
            let Some(names) = line.trim().strip_prefix("env:") else {
                continue;
            };
            assert_eq!(
                at + 1,
                lines.len(),
                "{name}: an `env:` line before its last"
            );
            let names: Vec<&str> = names.split_whitespace().collect();
            assert!(!names.is_empty(), "{name}: an `env:` line naming nothing");
            for var in names {
                assert!(is_env_name(var), "{name}: {var:?} is not a variable name");
                assert!(
                    text.contains(&format!("`{var}`")),
                    "{name}: its words never name `{var}`, which its `env:` line sets"
                );
            }
        }
        titles.push(title.unwrap_or_default().to_owned());
    }
    assert!(titles.len() >= 20, "only {} tasks", titles.len());
    let count = titles.len();
    titles.sort();
    titles.dedup();
    assert_eq!(titles.len(), count, "two tasks share a title");
}

#[test]
fn reports_passes_and_the_errors_of_the_rest() {
    let root = tempfile::tempdir().expect("temp dir");
    let tasks = write_tasks(
        root.path(),
        &[
            ("a", "# A\n\nAn hourly cleanup, job-a.\n"),
            ("b", "# B\n\nAn hourly cleanup, job-b.\n"),
            ("c", "# C\n\nAn hourly cleanup, job-c.\n"),
            ("d", "# D\n\nAn hourly cleanup, job-d.\n"),
        ],
    );
    let out_dir = root.path().join("out");
    let agent = stub_agent(root.path());
    let (afkd, calls, _) = counting_afkd(root.path());
    let out = first_try(&[
        "--tasks",
        tasks.to_str().expect("utf-8 path"),
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        afkd.to_str().expect("utf-8 path"),
    ]);
    let report = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{report}{}", stderr(&out));

    assert!(
        report.starts_with("first-try: 1/3 passed, 1 not measured — afkd "),
        "{report}"
    );
    assert!(report.contains(&format!(", agent {agent}, ")), "{report}");
    assert!(
        !report.contains("## a "),
        "the valid job is reported: {report}"
    );
    assert!(report.contains("## b — afkd validate exited 1"), "{report}");
    assert!(
        report.contains("error: unknown setting \"everyy\" for service(interval)"),
        "{report}"
    );
    assert!(
        report.contains("## c — the agent wrote no job/daemon.afk"),
        "{report}"
    );
    assert!(report.contains("    gave up"), "{report}");
    assert!(
        report.contains("## d — not measured: the agent exited 1"),
        "{report}"
    );
    assert!(report.contains("    Not logged in"), "{report}");
    assert!(!report.contains("check failed"), "{report}");
    assert_eq!(
        fs::read_to_string(out_dir.join("report.md")).expect("read report.md"),
        report
    );

    // Validate ran once for each job that wrote a file, and never after an agent error.
    let calls = fs::read_to_string(calls).expect("read calls");
    let validated: Vec<&str> = calls
        .lines()
        .filter(|line| line.ends_with(" validate job/daemon.afk"))
        .collect();
    assert_eq!(validated.len(), 2, "{calls}");
    for slug in ["a", "b"] {
        let dir = out_dir.join("tasks").join(slug);
        let line = format!("{} validate job/daemon.afk", dir.display());
        assert!(validated.contains(&line.as_str()), "no {line:?} in {calls}");
    }
}

#[test]
fn validate_reads_the_variables_a_task_names() {
    let root = tempfile::tempdir().expect("temp dir");
    // The doubled spaces, the trailing one and a name no job reads test how the line splits.
    let named = format!("# E\n\nA deploy hook, job-e.\n\nenv:  {HOOK_SECRET}   {SPARE_TOKEN} \n");
    let named_one_line = format!("# G\n\nA deploy hook, job-f.\n\nenv: {HOOK_SECRET}\n");
    let tasks = write_tasks(
        root.path(),
        &[
            ("e", &named),
            ("f", "# F\n\nA deploy hook, job-e.\n"),
            ("g", &named_one_line),
            ("h", "# H\n\nA deploy hook, job-f.\n"),
        ],
    );
    let out_dir = root.path().join("out");
    let agent = stub_agent(root.path());
    let (afkd, _, env) = counting_afkd(root.path());
    let out = first_try(&[
        "--tasks",
        tasks.to_str().expect("utf-8 path"),
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        afkd.to_str().expect("utf-8 path"),
    ]);
    let report = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{report}{}", stderr(&out));

    assert!(
        report.starts_with("first-try: 2/4 passed — afkd "),
        "{report}"
    );
    assert!(
        !report.contains("## e "),
        "the job given its secret is reported: {report}"
    );
    assert!(report.contains("## f — afkd validate exited 1"), "{report}");
    assert!(!report.contains("check failed"), "{report}");
    // The job without its secret fails the load, so the pass of the same job is not vacuous.
    let log = fs::read_to_string(out_dir.join("tasks/f/validate.log")).expect("read f's log");
    assert!(log.contains(&format!("{HOOK_SECRET} is unset")), "{log}");

    // The same holds for the job that reads its secret in the one-line form, which fails the
    // load at its own `fail`, not inside a proc it calls.
    assert!(
        !report.contains("## g "),
        "the one-line job given its secret is reported: {report}"
    );
    assert!(report.contains("## h — afkd validate exited 1"), "{report}");
    let log = fs::read_to_string(out_dir.join("tasks/h/validate.log")).expect("read h's log");
    let failed = format!(": error: failed at load: {HOOK_SECRET} is unset");
    assert!(
        log.lines().any(|line| line.ends_with(&failed)),
        "no line ending {failed:?} in {log}"
    );

    // Validate saw each name the task named set to the docs' placeholder, and no other.
    let env = fs::read_to_string(env).expect("read env.txt");
    let dir = out_dir.join("tasks/e");
    assert_eq!(
        env_line_of(&env, &dir),
        format!(
            "{} DEPLOY_HOOK_SECRET=(unset) {HOOK_SECRET}={DOC_SECRET} {SPARE_TOKEN}={DOC_SECRET}",
            dir.display()
        ),
        "the names e's `env:` line names"
    );
    let dir = out_dir.join("tasks/f");
    assert_eq!(
        env_line_of(&env, &dir),
        format!(
            "{} DEPLOY_HOOK_SECRET=(unset) {HOOK_SECRET}=(unset) {SPARE_TOKEN}=(unset)",
            dir.display()
        ),
        "f names no variable"
    );
}

#[test]
fn the_webhook_task_is_validated_with_its_secret_set() {
    let task = Path::new(REPO_ROOT).join("evals/first-try/tasks/07-webhook-deploy.md");
    let text = fs::read_to_string(task).expect("read task 07");
    assert_eq!(
        text.trim_end().lines().last(),
        Some("env: DEPLOY_HOOK_SECRET"),
        "task 07 does not name its secret: {text}"
    );
    assert!(
        DOC_SECRET.chars().count() >= MIN_SECRET_LEN,
        "the placeholder {DOC_SECRET:?} is shorter than a webhook secret needs"
    );

    let root = tempfile::tempdir().expect("temp dir");
    let out_dir = root.path().join("out");
    let agent = stub_agent(root.path());
    let (afkd, _, env) = counting_afkd(root.path());
    let out = first_try(&[
        "07-webhook-deploy",
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        afkd.to_str().expect("utf-8 path"),
    ]);
    let report = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{report}{}", stderr(&out));
    assert!(report.starts_with("first-try: 1/1 passed — "), "{report}");
    assert!(!report.contains("check failed"), "{report}");
    let env = fs::read_to_string(env).expect("read env.txt");
    let line = env_line_of(&env, &out_dir.join("tasks/07-webhook-deploy"));
    assert!(
        line.contains(&format!(" DEPLOY_HOOK_SECRET={DOC_SECRET} ")),
        "{line}"
    );
}

#[test]
fn agent_argv_cuts_the_agent_off_and_takes_the_model() {
    let isolation = [
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 claude -p",
        " --safe-mode ",
        " --strict-mcp-config ",
        " --restricted ",
        " --tools Read,Glob,Grep,Write ",
    ];
    let default = first_try(&["--print-agent-argv"]);
    let line = stdout(&default);
    assert_eq!(default.status.code(), Some(0), "{line}{}", stderr(&default));
    for flag in isolation {
        assert!(line.contains(flag), "no {flag:?} in {line}");
    }
    assert!(!line.contains("--model"), "{line}");

    let chosen = first_try(&["--print-agent-argv", "--model", "sonnet"]);
    let line = stdout(&chosen);
    assert_eq!(chosen.status.code(), Some(0), "{line}{}", stderr(&chosen));
    for flag in isolation {
        assert!(line.contains(flag), "no {flag:?} in {line}");
    }
    assert!(line.trim_end().ends_with(" --model sonnet"), "{line}");

    // An --agent command is run as written: --model is claude's, never appended to it.
    let root = tempfile::tempdir().expect("temp dir");
    let tasks = write_tasks(root.path(), &[("a", "# A\n\nAn hourly cleanup, job-a.\n")]);
    let out_dir = root.path().join("out");
    let agent = stub_agent(root.path());
    let out = first_try(&[
        "--tasks",
        tasks.to_str().expect("utf-8 path"),
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        env!("CARGO_BIN_EXE_afkd"),
        "--model",
        "sonnet",
    ]);
    let report = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{report}{}", stderr(&out));
    assert!(report.starts_with("first-try: 1/1 passed — "), "{report}");
    assert!(report.contains(&format!(", agent {agent}, ")), "{report}");
    let argv = fs::read_to_string(out_dir.join("tasks/a/argv.txt")).expect("read argv");
    assert!(!argv.contains("--model"), "{argv}");
}

#[test]
fn harness_faults_exit_two() {
    let root = tempfile::tempdir().expect("temp dir");
    let agent = stub_agent(root.path());
    let tasks = write_tasks(root.path(), &[("d", "# D\n\nAn hourly cleanup, job-d.\n")]);

    // No task dir is a fault of the harness, not a 0/0 score.
    let missing = root.path().join("no-tasks");
    let out_dir = root.path().join("out-missing");
    let out = first_try(&[
        "--tasks",
        missing.to_str().expect("utf-8 path"),
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        env!("CARGO_BIN_EXE_afkd"),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(
        stderr(&out).starts_with("first-try: no task directory"),
        "{}",
        stderr(&out)
    );
    assert!(stdout(&out).is_empty(), "{}", stdout(&out));
    assert!(!out_dir.exists(), "a work dir was made");

    // A malformed `env:` line is the task set's fault, found before a work dir is made.
    let bad = root.path().join("bad-env");
    fs::create_dir(&bad).expect("make the bad task set's root");
    let bad_tasks = write_tasks(
        &bad,
        &[(
            "z",
            "# Z\n\nA deploy hook, job-e.\n\nenv: FIRST_TRY_HOOK_SECRET HÄST\n",
        )],
    );
    let out_dir = root.path().join("out-bad-env");
    let out = first_try(&[
        "--tasks",
        bad_tasks.to_str().expect("utf-8 path"),
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        env!("CARGO_BIN_EXE_afkd"),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    let err = stderr(&out);
    assert!(err.starts_with("first-try: "), "{err}");
    assert!(
        err.contains("z.md") && err.contains("bad env line"),
        "{err}"
    );
    assert!(stdout(&out).is_empty(), "{}", stdout(&out));
    assert!(!out_dir.exists(), "a work dir was made");

    // An --out inside a git work tree would hand every agent its CLAUDE.md and memory. A
    // `.git` file marks a worktree; a stand-in repo keeps a regression's output out of
    // this checkout.
    let repo = root.path().join("repo");
    fs::create_dir(&repo).expect("stand-in repo");
    fs::write(repo.join(".git"), "gitdir: /nowhere\n").expect("worktree .git file");
    let inside = repo.join("out");
    let out = first_try(&[
        "--tasks",
        tasks.to_str().expect("utf-8 path"),
        "--out",
        inside.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        env!("CARGO_BIN_EXE_afkd"),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("is inside the git work tree"),
        "{}",
        stderr(&out)
    );
    assert!(!inside.exists(), "the refused --out was made");

    // A run whose every agent errored has no score to report.
    let out_dir = root.path().join("out-unmeasured");
    let out = first_try(&[
        "--tasks",
        tasks.to_str().expect("utf-8 path"),
        "--out",
        out_dir.to_str().expect("utf-8 path"),
        "--agent",
        &agent,
        "--afkd",
        env!("CARGO_BIN_EXE_afkd"),
    ]);
    assert_eq!(out.status.code(), Some(2), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("first-try: no job was measured: Not logged in"),
        "{}",
        stderr(&out)
    );
    assert!(
        out_dir.join("report.md").is_file(),
        "the reasons were not kept"
    );
}
