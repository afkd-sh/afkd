//! A script run end to end (lang-v2 §3.7): `afkd FILE [ARGS...]`, or the file executed
//! through its `#!` line, runs its `main` once in the foreground with no daemon. Each case
//! runs the real binary on a script in a temp dir of its own, under a temp `HOME` and a
//! temp `TMPDIR`, so the scratch dirs it mints are this test's to read.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use common::*;
use tempfile::TempDir;

/// A bounded budget for every wait, so a wedged script fails the test rather than
/// hanging it.
const BUDGET: Duration = Duration::from_secs(15);

/// Where a script runs: an empty `HOME`, a `TMPDIR` for its scratch dirs, and a dir of
/// its own for the script and whatever lies beside it.
struct Place {
    home: TempDir,
    files: TempDir,
}

impl Place {
    fn new() -> Self {
        let home = TempDir::new().expect("a temp HOME");
        std::fs::create_dir(home.path().join("tmp")).expect("mk TMPDIR");
        Self {
            home,
            files: TempDir::new().expect("a temp dir for the script"),
        }
    }

    /// Write `text` to `name` in the script's dir and return its path.
    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.files.path().join(name);
        std::fs::create_dir_all(path.parent().expect("has a parent")).expect("mk its dir");
        std::fs::write(&path, text).expect("write the file");
        path
    }

    fn tmp(&self) -> PathBuf {
        self.home.path().join("tmp")
    }

    /// Every scratch dir a run of the script `stem` left, sorted.
    fn scratch_dirs(&self, stem: &str) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(self.tmp().join("afkd/scripts").join(stem))
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        dirs.sort();
        dirs
    }

    /// `afkd args…` in `cwd`, under this place's `HOME` and `TMPDIR` and `env`.
    fn command(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new(bin_path());
        clear_layout_env(&mut cmd)
            .current_dir(cwd)
            .env("HOME", self.home.path())
            .env("TMPDIR", self.tmp())
            .envs(env.iter().copied())
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    /// `afkd args…` run to its end in the script's dir.
    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(self.files.path(), args, env)
            .output()
            .expect("run afkd")
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The arguments every argument case passes: a branch name, words afkd would read as its
/// own flags and target, an empty word and CJK with spaces.
const ARGS: [&str; 6] = [
    "feature/x",
    "--log-format=json",
    "-h",
    "",
    "日本 語 ✓",
    "@orion",
];

#[test]
fn a_script_runs_once_with_its_arguments_verbatim() {
    let place = Place::new();
    let with_run = place.write(
        "do_something.afkd",
        r#"import "core"

main :: proc(run: core.Run, args: list[string]) {
  for a in args {
    $ printf '%s\n' #{a}
  }
  $ echo #{run.scratch_dir}
  $ echo "$AFKD_SCRATCH_DIR"
}
"#,
    );
    let mut argv = vec![with_run.to_str().unwrap()];
    argv.extend(ARGS);
    let out = place.run(&argv);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    // The commands write to stdout bare, every argument one line, exactly as passed.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), ARGS.len() + 2, "stdout=\n{stdout}");
    assert_eq!(lines[..ARGS.len()], ARGS);
    // `run.scratch_dir` and `$AFKD_SCRATCH_DIR` name one fresh dir under the temp dir,
    // gone once the script returned.
    let (scratch, env) = (lines[ARGS.len()], lines[ARGS.len() + 1]);
    assert_eq!(scratch, env);
    let scratch = Path::new(scratch);
    assert_eq!(
        scratch.parent(),
        Some(place.tmp().join("afkd/scripts/do_something").as_path())
    );
    assert!(
        !scratch.exists(),
        "a successful run removes its scratch dir"
    );
    // afkd's narration is on stderr in the console format, under the script's name, and
    // none of it on stdout.
    assert!(
        stderr.contains("[do_something] [RUN] run_cmd: printf"),
        "stderr=\n{stderr}"
    );
    assert!(!stdout.contains("[RUN]"), "stdout=\n{stdout}");

    // `main` may leave the run out.
    let args_only = place.write(
        "words.afkd",
        "main :: proc(words: list[string]) {\n  $ echo #{len(words)} #{words[4]}\n}\n",
    );
    let mut argv = vec![args_only.to_str().unwrap()];
    argv.extend(ARGS);
    let out = place.run(&argv);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "6 日本 語 ✓\n");
    assert_eq!(place.scratch_dirs("words"), Vec::<PathBuf>::new());
}

#[test]
fn a_failing_script_keeps_its_scratch_dir_and_says_where() {
    let place = Place::new();
    // One fails by `fail(…)`, one by a command that fails.
    for (stem, last, reason) in [
        ("failing", "fail(\"boom ✗\")", "failing.afkd:5: boom ✗"),
        ("falsy", "$ false", "falsy.afkd:5:"),
    ] {
        let script = place.write(
            &format!("{stem}.afkd"),
            &format!(
                "main :: proc(args: list[string]) {{\n  $ printf '%s' 日本 > \"$AFKD_SCRATCH_DIR/note.txt\"\n  $ echo before\n\n  {last}\n}}\n"
            ),
        );
        let out = place.run(&[script.to_str().unwrap(), "x"]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
        assert_eq!(text(&out.stdout), "before\n");
        // The reason is located, as the run's fault reads.
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with("afkd: ") && line.contains(reason)),
            "{stem}: stderr=\n{stderr}"
        );
        let kept = place.scratch_dirs(stem);
        assert_eq!(kept.len(), 1, "{stem}: {kept:?}");
        assert!(
            stderr.contains(&format!(
                "afkd: the run's scratch dir is kept: {}",
                kept[0].display()
            )),
            "{stem}: stderr=\n{stderr}"
        );
        assert_eq!(
            std::fs::read_to_string(kept[0].join("note.txt")).unwrap(),
            "日本"
        );
    }
}

#[test]
fn ctrl_c_stops_the_script_after_teardown() {
    let place = Place::new();
    let repo = place.files.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let script = place.write(
        "wedge.afkd",
        r#"import "core:git"

main :: proc(args: list[string]) {
  with git.worktree("HEAD") {
    $ sh -c 'echo $$ > "$0"; exec sleep 30' #{args[0]}
    $ echo never
  }
}
"#,
    );
    let pid_file = place.files.path().join("sleep.pid");
    let child = place
        .command(
            &repo,
            &[script.to_str().unwrap(), pid_file.to_str().unwrap()],
            &[],
        )
        .spawn()
        .expect("spawn the script");
    let child = Daemon::new(child);
    assert!(wait_for(&pid_file, BUDGET), "the step never started");
    // The pid lands before `exec`; wait until it is the `sleep`.
    let sleep: i32 = loop {
        let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        if let Ok(pid) = pid.trim().parse() {
            break pid;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        git(&["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        2,
        "the scope opened its worktree"
    );

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, BUDGET);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(130), "stderr=\n{stderr}");
    assert!(!proc_live(sleep), "the signalled step's group is gone");
    assert!(!text(&out.stdout).contains("never"));
    // The scope tore down: the main worktree is the only one, and its branch is gone.
    let worktrees = git(&["worktree", "list", "--porcelain"]);
    assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
    assert!(
        !git(&["branch"]).contains("afkd/run"),
        "the run's branch is left"
    );
    let kept = place.scratch_dirs("wedge");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(
        stderr.contains("afkd: interrupted")
            && stderr.contains(&format!(
                "afkd: the run's scratch dir is kept: {}",
                kept[0].display()
            )),
        "stderr=\n{stderr}"
    );
}

#[test]
fn a_sibling_afkd_file_is_never_read() {
    let place = Place::new();
    let script = place.write(
        "s.afkd",
        "main :: proc(args: list[string]) {\n  $ echo ran #{args[0]}\n}\n",
    );
    // Each of these is an error or a warning wherever a daemon config's root reads it.
    place.write("broken.afkd", "this is :: not { valid\n");
    place.write(
        "clash.afkd",
        "import \"core\"; import \"core:manual\"\n\nmain :: proc(args: list[string]) {\n}\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo hi\n  }\n}\n",
    );
    place.write("plugins/@x/y.afkd", "token \"t\"\n");
    place.write("shared/shared.afkd", "this is :: not { valid\n");

    let out = place.run(&[script.to_str().unwrap(), "日本"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "ran 日本\n");
    assert!(!stderr.contains("warning"), "stderr=\n{stderr}");

    let out = place.run(&["validate", script.to_str().unwrap()]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("valid"), "{report}");
    assert!(!report.contains("warning"), "{report}");
}

#[test]
fn a_broken_script_prints_what_validate_prints() {
    // Parity: a load error reads the same from the script route as from `afkd validate`,
    // byte for byte on both streams, and both exit 1.
    let place = Place::new();
    place.write("shared/shared.afkd", "X :: 1\n");
    let cases = [
        (
            "both.afkd",
            "import \"core\"; import \"core:manual\"\n\nmain :: proc(args: list[string]) {\n}\n\nhello :: service(manual) {\n  on_run(run: core.Run) {\n    $ echo 日本\n  }\n}\n",
            "a file with a main proc and a service is neither a script nor a daemon config",
        ),
        (
            "local.afkd",
            "import \"shared\"\n\nmain :: proc(args: list[string]) {\n  $ echo #{shared.X}\n}\n",
            "a script is a single file: it cannot import the package \"shared\"",
        ),
        (
            "signature.afkd",
            "main :: proc(args: list[int]) -> int {\n  return len(args)\n}\n",
            "a script's main takes (run: core.Run, args: list[string]) or (args: list[string])",
        ),
    ];
    for (name, source, headline) in cases {
        let path = place.write(name, source);
        let path = path.to_str().unwrap();
        let run = place.run(&[path, "arg"]);
        let validate = place.run(&["validate", path]);
        assert_eq!(run.status.code(), Some(1), "{name}");
        assert_eq!(validate.status.code(), Some(1), "{name}");
        assert_eq!(text(&run.stdout), text(&validate.stdout), "{name}");
        assert_eq!(text(&run.stderr), text(&validate.stderr), "{name}");
        let report = text(&run.stdout) + &text(&run.stderr);
        assert!(report.contains(headline), "{name}: {report}");
    }
}

#[test]
fn a_script_runs_through_its_shebang_line() {
    let place = Place::new();
    let script = place.write(
        "hello.afkd",
        "#!/usr/bin/env afkd\nmain :: proc(args: list[string]) {\n  $ echo #{len(args)} #{args[0]} #{args[1]}\n}\n",
    );
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bin_dir = bin_path().parent().unwrap().to_path_buf();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(&script);
    clear_layout_env(&mut cmd)
        .current_dir(place.files.path())
        .env("HOME", place.home.path())
        .env("TMPDIR", place.tmp())
        .env("PATH", path)
        .args(["a b", "--c"])
        .stdin(Stdio::null());
    // A parallel test's fork can briefly hold the fresh script's write descriptor open.
    let out = (0..5)
        .find_map(|_| match cmd.output() {
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) => {
                std::thread::sleep(Duration::from_millis(50));
                None
            }
            other => Some(other.expect("execute the script")),
        })
        .expect("the script stayed busy");
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "2 a b --c\n");
}

#[test]
fn an_agent_reply_streams_to_stderr_not_stdout() {
    let place = Place::new();
    let stub = place.write(
        "bin/claude",
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"risk: none ✓\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    );
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let script = place.write(
        "review.afkd",
        "import \"vendor:claude\"\n\nreviewer :: agent(claude) {\n}\n\nmain :: proc(args: list[string]) {\n  r := reviewer <- \"go\"\n  $ echo done #{r.ok}\n}\n",
    );
    let path = format!(
        "{}:{}",
        stub.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = place.run_with_env(&[script.to_str().unwrap()], &[("PATH", &path)]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "done true\n", "stderr=\n{stderr}");
    let reply = stderr
        .lines()
        .find(|line| line.contains("risk: none ✓"))
        .unwrap_or_else(|| panic!("the reply is not on stderr:\n{stderr}"));
    assert!(reply.contains("[review] "), "{reply}");
}

#[test]
fn daemon_reload_from_a_script_reaches_the_local_daemon() {
    let place = Place::new();
    let script = place.write(
        "reload.afkd",
        "import \"core:daemon\"\n\nmain :: proc(args: list[string]) {\n  err := daemon.reload()\n  if err != nil {\n    $ echo #{err.message}\n  } else {\n    $ echo reloaded\n  }\n}\n",
    );
    let script = script.to_str().unwrap();

    // No daemon: the call says so, and the script decides; it exits 0.
    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with("daemon.reload: no afkd daemon reachable at "),
        "{stdout}"
    );

    // A daemon under the same HOME: the reload reaches it over its control socket.
    std::fs::create_dir_all(config_dir(place.home.path())).unwrap();
    std::fs::write(daemon_afkd(place.home.path()), NEUTRAL).unwrap();
    let daemon = spawn_headless(place.home.path(), &[]);
    assert!(
        wait_for(&socket_path(place.home.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "reloaded\n");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0));
    let log = std::fs::read_to_string(daemon_log(place.home.path())).unwrap_or_default();
    assert!(
        log.contains(": reload"),
        "the daemon never got the reload; log=\n{log}"
    );
}

#[test]
fn a_script_after_a_flag_is_refused_with_a_hint() {
    // A flag before the path is the daemon route, which runs no script: it refuses
    // before it takes the lock or seeds a home.
    let place = Place::new();
    let script = place.write("s.afkd", "main :: proc(args: list[string]) {\n}\n");
    let script = script.to_str().unwrap();
    for flag in ["--log-format=json", "--managed"] {
        let out = place.run(&[flag, script]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{flag}: stderr=\n{stderr}");
        assert!(
            stderr.contains(&format!("→ run it as afkd {script} [ARGS...]")),
            "{flag}: stderr=\n{stderr}"
        );
        assert!(!config_dir(place.home.path()).exists(), "{flag}: seeded");
        assert!(!state_dir(place.home.path()).exists(), "{flag}: locked");
    }
}
