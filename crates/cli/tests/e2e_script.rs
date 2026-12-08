//! A script run end to end (reference §18): `afkd FILE [ARGS...]`, or the file executed
//! through its `#!` line, runs its `main` once in the foreground with no daemon. Each case
//! runs the real binary on a script in a temp dir of its own, under a temp `HOME` and a
//! temp `TMPDIR`, so the scratch dirs it mints are this test's to read.

use std::fmt::Write as _;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use tempfile::TempDir;

use crate::common::*;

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

    /// Writes `text` to `name` in the script's dir and returns its path.
    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.files.path().join(name);
        std::fs::create_dir_all(path.parent().expect("has a parent")).expect("mk its dir");
        std::fs::write(&path, text).expect("write the file");
        path
    }

    /// Plants `text` at `name` as an executable, the way [`write_executable`] does.
    fn write_executable(&self, name: &str, text: &str) -> PathBuf {
        let path = self.files.path().join(name);
        std::fs::create_dir_all(path.parent().expect("has a parent")).expect("mk its dir");
        write_executable(&path, text);
        path
    }

    fn tmp(&self) -> PathBuf {
        self.home.path().join("tmp")
    }

    /// Every scratch dir a run of the script `stem` left, sorted.
    fn scratch_dirs(&self, stem: &str) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(self.tmp().join("afkd/scripts").join(stem))
            .map_or_default(|entries| entries.flatten().map(|entry| entry.path()).collect());
        dirs.sort();
        dirs
    }

    /// `afk args…` in `cwd`, under this place's `HOME` and `TMPDIR` and `env`.
    fn command(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
        self.command_of(&afk_path(), cwd, args, env)
    }

    /// [`command`](Self::command) for the binary at `program`, `afk` or `afkd`.
    fn command_of(
        &self,
        program: &Path,
        cwd: &Path,
        args: &[&str],
        env: &[(&str, &str)],
    ) -> Command {
        let mut cmd = Command::new(program);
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

    /// `afk args…` run to its end in the script's dir.
    fn run(&self, args: &[&str]) -> Output {
        self.run_with_env(args, &[])
    }

    fn run_with_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(self.files.path(), args, env)
            .output()
            .expect("run afk")
    }

    /// `afkd args…` to completion under the same home and files: the daemon binary's own
    /// refusals, which no script reaches.
    fn run_daemon(&self, args: &[&str]) -> Output {
        self.command_of(&afkd_path(), self.files.path(), args, &[])
            .output()
            .expect("run afkd")
    }

    /// The executable `script` run through its `#!` line with `args`, the test binary's
    /// `afk` first on `PATH`.
    fn exec(&self, script: &Path, args: &[&str]) -> Output {
        let bin_dir = afk_path()
            .parent()
            .expect("the binary has a parent")
            .to_path_buf();
        let path = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new(script);
        clear_layout_env(&mut cmd)
            .current_dir(self.files.path())
            .env("HOME", self.home.path())
            .env("TMPDIR", self.tmp())
            .env("PATH", path)
            .args(args)
            .stdin(Stdio::null());
        cmd.output().expect("execute the script")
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
    let script = place.write(
        "do_something.afk",
        r#"main :: proc(args: list[str]) {
  for a in args {
    $ printf '%s\n' #{a}
  }
  $ echo "$AFKD_SCRATCH_DIR"
}
"#,
    );
    let mut argv = vec![script.to_str().unwrap()];
    argv.extend(ARGS);
    let out = place.run(&argv);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    // The commands write to stdout bare, every argument one line, exactly as passed.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), ARGS.len() + 1, "stdout=\n{stdout}");
    assert_eq!(lines[..ARGS.len()], ARGS);
    // `$AFKD_SCRATCH_DIR` names the run's fresh dir under the temp dir, gone once the
    // script returned.
    let scratch = Path::new(lines[ARGS.len()]);
    assert_eq!(
        scratch.parent(),
        Some(place.tmp().join("afkd/scripts/do_something").as_path())
    );
    assert!(
        !scratch.exists(),
        "a successful run removes its scratch dir"
    );
    // Nothing went wrong, so afkd says nothing.
    assert_eq!(stderr, "", "stdout=\n{stdout}");
    // With `-v` afkd's narration is on stderr, the tree of the run's steps with no stamp and
    // no tag, and none of it on stdout, which is what the script printed and nothing else.
    argv.insert(0, "-v");
    let out = place.run(&argv);
    let (verbose_stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(
        stderr,
        "main\n  $ printf '%s\\n' 'feature/x'\n  $ printf '%s\\n' '--log-format=json'\n  \
         $ printf '%s\\n' '-h'\n  $ printf '%s\\n' ''\n  $ printf '%s\\n' '日本 語 ✓'\n  \
         $ printf '%s\\n' '@orion'\n  $ echo \"$AFKD_SCRATCH_DIR\"\n"
    );
    assert_eq!(
        verbose_stdout.lines().take(ARGS.len()).collect::<Vec<_>>(),
        ARGS,
        "stdout=\n{verbose_stdout}"
    );
    assert_eq!(verbose_stdout.lines().count(), ARGS.len() + 1);

    // The parameter name is free.
    let args_only = place.write(
        "words.afk",
        "import \"std:int\"\n\nmain :: proc(words: list[str]) {\n  $ echo #{int.to_str(len(words))} #{words[4] ?? \"\"}\n}\n",
    );
    let mut argv = vec![args_only.to_str().unwrap()];
    argv.extend(ARGS);
    let out = place.run(&argv);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "6 日本 語 ✓\n");
    assert_eq!(place.scratch_dirs("words"), Vec::<PathBuf>::new());
}

#[test]
fn bool_reads_flags_through_a_script() {
    // Each argument reads through `bool.from_str`, which takes only the literals, and
    // `bool.parse_str`, which takes a flag in any case; `bool.to_str` is passed as a proc.
    let place = Place::new();
    let script = place.write(
        "flags.afk",
        r##"import "std:bool"
import "std:io"
import "std:json"
import "std:list"
import "std:str"

apply :: proc(xs: list[bool], f: proc(b: bool) -> str) -> list[str] {
  mut out: list[str] = []
  for x in xs { list.push(mut out, f(x)) }
  out
}

main :: proc(args: list[str]) {
  mut flags: list[bool] = []
  for a in args {
    mut strict := ""
    match bool.from_str(a) {
      Ok(b) => strict = "#{bool.to_str(b)}"
      Err(e) => strict = e.message
    }
    lenient := bool.parse_str(a)
    list.push(mut flags, lenient ?? false)
    io.println("#{json.encode(a)}: #{strict} | nil #{bool.to_str(lenient == nil)} ?? #{bool.to_str(lenient ?? false)}")
  }
  io.println(str.join(apply(flags, bool.to_str), ","))
}
"##,
    );
    let out = place.run(&[
        script.to_str().unwrap(),
        " TRUE\n",
        "Off",
        "日本",
        "false",
        "\ttrue\r\n",
    ]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "\" TRUE\\n\": not a bool | nil false ?? true\n\
         \"Off\": not a bool | nil false ?? false\n\
         \"日本\": not a bool | nil true ?? false\n\
         \"false\": false | nil false ?? false\n\
         \"\\ttrue\\r\\n\": true | nil false ?? true\n\
         true,false,false,false,true\n"
    );
}

#[test]
fn result_checks_read_through_a_script() {
    // reference §14.26: `result.is_ok` and `result.is_err` say which member a result is, here
    // of `int.from_str`, which trims whitespace and gives an `Err` for any other text. Without
    // `import "std:result"` the call is the missing-import error and nothing runs.
    let place = Place::new();
    let script = place.write(
        "checks.afk",
        r##"import "std:bool"
import "std:int"
import "std:io"
import "std:result"

main :: proc(args: list[str]) {
  for a in args {
    io.println("#{bool.to_str(result.is_ok(int.from_str(a)))} #{bool.to_str(result.is_err(int.from_str(a)))}")
  }
}
"##,
    );
    let out = place.run(&[script.to_str().unwrap(), "42", "四十二", " 7\n", ""]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "true false\nfalse true\ntrue false\nfalse true\n"
    );

    let missing = place.write(
        "unchecked.afk",
        r##"import "std:bool"
import "std:int"
import "std:io"

main :: proc(args: list[str]) {
  for a in args {
    io.println("#{bool.to_str(result.is_err(int.from_str(a)))}")
  }
}
"##,
    );
    let out = place.run(&[missing.to_str().unwrap(), "42"]);
    let stderr = text(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "");
    assert!(
        stderr.contains("result is not imported in this file"),
        "stderr=\n{stderr}"
    );
    assert!(
        stderr.contains("add import \"std:result\""),
        "stderr=\n{stderr}"
    );
}

#[test]
fn continue_skips_the_rest_of_an_iteration_in_a_script() {
    // reference §4.7: `continue` ends the innermost `for`'s iteration and goes on with the
    // next. The empty argument and the commented one are skipped, an inner loop's
    // `continue` leaves the outer loop running, and one inside a `with` ends the scope first.
    let place = Place::new();
    let script = place.write(
        "skip.afk",
        r##"import "std:env"
import "std:int"
import "std:io"
import "std:str"

main :: proc(args: list[str]) {
  for a in args {
    if a == "" {
      continue
    }
    if str.starts_with(a, "#") {
      continue
    }
    io.println("arg #{a}")
  }
  for i in 0..<3 {
    for j in 0..<3 {
      if i == j {
        continue
      }
      io.println("#{int.to_str(i)}#{int.to_str(j)}")
    }
  }
  for n in [ 1, 2 ] {
    with env.vars({ SKIP_CASE: "日本 #{int.to_str(n)}" }) {
      $ printf '%s\n' "$SKIP_CASE"
      continue
    }
  }
  $ printf '%s\n' "${SKIP_CASE-unset}"
}
"##,
    );
    let out = place.run(&[
        script.to_str().unwrap(),
        "feature/x",
        "",
        "# skipped",
        "日本 語 ✓",
    ]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "arg feature/x\narg 日本 語 ✓\n01\n02\n10\n12\n20\n21\n日本 1\n日本 2\nunset\n"
    );
}

#[test]
fn a_scripts_constant_holds_a_generic_proc_in_a_struct_field() {
    // reference §6.7: a proc with type parameters in a constant's struct field takes its types
    // from the field's proc type, so the script validates, and its `main` calls the proc
    // through the constant as a list of strings and, through a second one, of ints.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:int"
import "std:io"

Check :: struct { name: str, pick: proc(xs: list[str]) -> str? }

Count :: struct { name: str, pick: proc(xs: list[int]) -> int? }

first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  nil
}

CHECKS :: [ Check{ name: "日本", pick: first } ]

COUNTS :: [ Count{ name: "seats", pick: first } ]

main :: proc() {
  checks := CHECKS[0] ?? fail("no checks")
  counts := COUNTS[0] ?? fail("no counts")
  io.println("#{checks.name} #{checks.pick([ "夜間", "Zoë 🦀" ]) ?? "-"}")
  io.println("#{counts.name} #{int.to_str(counts.pick([ 3, 4 ]) ?? 0)}")
}
"##,
    );

    let out = place.run(&["validate", script.to_str().unwrap()]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");

    let out = place.run(&[script.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "日本 夜間\nseats 3\n");
}

#[test]
fn list_functions_on_std_list_alone_validate() {
    // reference §14.24: `list.filter`, `list.map`, `list.find`, `list.any` and `list.sort_by`
    // need only `import "std:list"`. The example reads none of its last four locals, so each
    // is named with a leading `_`.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r#"import "std:list"

NAMES :: [ "alpha", "bravo", "charlie" ]

main :: proc() {
  long := list.filter(NAMES, proc(n) { len(n) > 5 })
  _sizes := list.map(long, proc(n) { len(n) })
  _first := list.find(NAMES, proc(n) { n == "bravo" })
  _any_long := list.any(NAMES, proc(n) { len(n) > 6 })
  _by_size := list.sort_by(NAMES, proc(n) { len(n) })
}
"#,
    );

    let out = place.run(&["validate", script.to_str().unwrap()]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");
}

#[test]
fn a_script_draws_random_values_from_the_operating_system() {
    // §14.20 through the real binary and the real source: every int stays in its range and
    // every number of it comes up, every float stays below 1.0, and two uuids are version 4
    // and differ. Two runs draw differently, as there is no seed.
    let place = Place::new();
    let script = place.write(
        "draw.afk",
        r##"import "std:bool"
import "std:int"
import "std:io"
import "std:re"
import "std:rnd"

main :: proc() {
  mut inside := true
  mut seen: map[str, bool] = { }
  mut below := true
  for _ in 0..<1000 {
    n := rnd.int(10, 13)
    inside = inside && n >= 10 && n < 13
    seen["#{int.to_str(n)}"] = true
    x := rnd.float()
    below = below && x >= 0.0 && x < 1.0
  }
  first := rnd.uuid_v4()
  second := rnd.uuid_v4()
  v4 := "^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
  formed := (ok(re.match(first, pattern=v4)) ?? false) && (ok(re.match(second, pattern=v4)) ?? false)
  io.println("#{bool.to_str(inside)} #{int.to_str(len(seen))} #{bool.to_str(below)} #{bool.to_str(formed)} #{bool.to_str(first != second)} 日本 ✓")
  io.println(first)
}
"##,
    );
    let runs: Vec<String> = (0..2)
        .map(|_| {
            let out = place.run(&[script.to_str().unwrap()]);
            assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
            text(&out.stdout)
        })
        .collect();
    for run in &runs {
        assert!(
            run.starts_with("true 3 true true true 日本 ✓\n"),
            "stdout=\n{run}"
        );
    }
    assert_ne!(runs[0], runs[1], "two runs drew the same uuid");
}

#[test]
fn a_script_whose_random_range_is_empty_fails() {
    let place = Place::new();
    let script = place.write(
        "empty.afk",
        "import \"std:int\"; import \"std:rnd\"\n\nmain :: proc() {\n  $ echo before 日本\n  $ echo #{int.to_str(rnd.int(2, 1))}\n}\n",
    );
    let out = place.run(&[script.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "before 日本\n");
    assert!(
        stderr.lines().any(|line| line.starts_with("afk: ")
            && line.contains("empty.afk:5: rnd.int: to 1 is not above from 2")),
        "stderr=\n{stderr}"
    );
}

/// A script whose `walk` calls itself once for each node of a chain as long as its argument,
/// in a `for` and an `if` as a walk of a tree is written, and whose `forever` never stops.
const WALKS: &str = r##"import "std:int"
import "std:io"

Node :: struct {
  name: str,
  children: list[Node],
}

walk :: proc(node: Node) -> int {
  mut total := 0
  for child in node.children {
    if child.name != "" && len(child.children) >= 0 {
      total = total + walk(child)
    }
  }
  total + 1
}

forever :: proc(node: Node) -> int {
  mut total := 0
  for child in [ node ] {
    if child.name != "" {
      total = total + forever(child)
    }
  }
  total
}

main :: proc(args: list[str]) {
  mut root := Node{ name: "葉 ✓", children: [] }
  match int.from_str(args[0] ?? "") {
    Ok(n) => {
      for i in 1..<n {
        root = Node{ name: "n#{int.to_str(i)}", children: [ root ] }
      }
      io.println("nodes #{int.to_str(walk(root))}")
    }
    Err(_) => io.println("#{int.to_str(forever(root))}")
  }
}
"##;

#[test]
fn a_script_walks_a_chain_by_calling_itself_up_to_the_depth_limit() {
    // 256 nodes take 256 calls of `walk` open at once, the most a run may have; on the
    // script's own run thread that is no stack overflow, which would abort the process.
    let place = Place::new();
    let script = place.write("walks.afk", WALKS);
    let out = place.run(&[script.to_str().unwrap(), "256"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "nodes 256\n");
}

#[test]
fn a_script_that_calls_itself_past_the_depth_limit_fails_naming_the_proc() {
    // One node more is one call past the limit, and a proc that never stops is stopped there.
    let place = Place::new();
    let script = place.write("walks.afk", WALKS);
    for (arg, reason) in [
        (
            "257",
            "walks.afk:13: walk() nests 257 calls deep, past the limit of 256",
        ),
        (
            "永遠",
            "walks.afk:23: forever() nests 257 calls deep, past the limit of 256",
        ),
    ] {
        let out = place.run(&[script.to_str().unwrap(), arg]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{arg}: stderr=\n{stderr}");
        assert_eq!(text(&out.stdout), "", "{arg}");
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with("afk: ") && line.contains(reason)),
            "{arg}: stderr=\n{stderr}"
        );
    }
}

#[test]
fn a_failing_script_keeps_its_scratch_dir_and_says_where() {
    let place = Place::new();
    // One fails by `fail(…)`, one by a command that fails, which its step in the tree says,
    // under the run's line. The steps that went well are not narrated, and the reason is told
    // once, as the last word.
    for (stem, last, reason, narrated) in [
        (
            "failing",
            "fail(\"boom ✗\")",
            "failing.afk:5: boom ✗",
            vec![],
        ),
        (
            "falsy",
            "$ false",
            "falsy.afk:5:",
            vec!["main", "  $ false", "    ✗ false failed: exit status 1"],
        ),
    ] {
        let script = place.write(
            &format!("{stem}.afk"),
            &format!(
                "main :: proc() {{\n  $ printf '%s' 日本 > \"$AFKD_SCRATCH_DIR/note.txt\"\n  $ echo before\n\n  {last}\n}}\n"
            ),
        );
        let out = place.run(&[script.to_str().unwrap()]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
        assert_eq!(text(&out.stdout), "before\n");
        // The reason is located, as the run's fault reads.
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with("afk: ") && line.contains(reason)),
            "{stem}: stderr=\n{stderr}"
        );
        assert_eq!(
            narration_tree(&stderr, "main"),
            narrated,
            "{stem}: stderr=\n{stderr}"
        );
        let kept = place.scratch_dirs(stem);
        assert_eq!(kept.len(), 1, "{stem}: {kept:?}");
        assert!(
            stderr.contains(&format!(
                "afk: the run's scratch dir is kept: {}",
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
fn a_script_whose_main_takes_nothing_refuses_arguments() {
    let place = Place::new();
    let script = place.write(
        "hello.afk",
        "import \"std:io\"\n\nmain :: proc() {\n  io.println(\"hi ✓\")\n}\n",
    );
    let path = script.to_str().unwrap();
    let out = place.run(&[path]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "hi ✓\n");
    assert_eq!(place.scratch_dirs("hello"), Vec::<PathBuf>::new());

    // A word after the path is a mistyped call: refused before the first statement and
    // before any scratch dir, an empty word counted as one.
    for (args, given) in [(&["日本 語"][..], 1), (&["a", ""][..], 2)] {
        let mut argv = vec![path];
        argv.extend(args);
        let out = place.run(&argv);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: stderr=\n{stderr}");
        assert_eq!(text(&out.stdout), "", "{args:?}: no statement runs");
        assert!(
            stderr
                .lines()
                .any(|line| line == format!("afk: {path} takes no arguments, given {given}")),
            "{args:?}: stderr=\n{stderr}"
        );
        assert_eq!(place.scratch_dirs("hello"), Vec::<PathBuf>::new());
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
        "wedge.afk",
        r#"import "std:git"

main :: proc(args: list[str]) {
  with git.worktree("HEAD") {
    $ sh -c 'echo $$ > "$0"; exec sleep 30' #{args[0] ?? ""}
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
        stderr.contains("afk: interrupted")
            && stderr.contains(&format!(
                "afk: the run's scratch dir is kept: {}",
                kept[0].display()
            )),
        "stderr=\n{stderr}"
    );
}

/// A script reads `afkd.is_stopping()` as `false`: nothing drains a script's run, and its
/// Ctrl-C cancels the run rather than draining it, so the interrupt wakes the sleep and the run
/// ends at the next statement, before it reads the call again.
#[test]
fn a_script_reads_is_stopping_as_false_and_its_ctrl_c_is_no_drain() {
    let place = Place::new();
    let script = place.write(
        "poll.afk",
        r#"import "afkd"
import "std:bool"
import "std:io"
import "std:time"

main :: proc(args: list[str]) {
  io.println("before #{bool.to_str(afkd.is_stopping())} — 前")
  $ touch #{args[0] ?? ""}
  time.sleep(1h)
  io.println("after #{bool.to_str(afkd.is_stopping())}")
}
"#,
    );
    let marker = place.files.path().join("sleeping.marker");
    let child = place
        .command(
            place.files.path(),
            &[script.to_str().unwrap(), marker.to_str().unwrap()],
            &[],
        )
        .spawn()
        .expect("spawn the script");
    let child = Daemon::new(child);
    assert!(
        wait_for(&marker, BUDGET),
        "the script never reached its sleep"
    );

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, BUDGET);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(130), "stderr=\n{stderr}");
    assert_eq!(
        text(&out.stdout),
        "before false — 前\n",
        "stderr=\n{stderr}"
    );
    assert!(stderr.contains("afk: interrupted"), "stderr=\n{stderr}");
}

#[test]
fn a_sibling_afk_file_is_never_read() {
    let place = Place::new();
    let script = place.write(
        "s.afk",
        "main :: proc(args: list[str]) {\n  $ echo ran #{args[0] ?? \"\"}\n}\n",
    );
    // Each of these is an error or a warning wherever a daemon config's root reads it.
    place.write("broken.afk", "this is :: not { valid\n");
    place.write(
        "clash.afk",
        "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(args: list[str]) {\n}\n\nhello :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo hi\n  }\n}\n",
    );
    place.write("plugins/@x/y.afk", "token \"t\"\n");
    place.write("shared/shared.afk", "this is :: not { valid\n");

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
fn the_time_calculators_at_load_print_what_main_prints() {
    // The constants call the calculators at load, directly and through a proc, and `main`
    // prints each beside the same call made in the run: both read the zone `TZ` sets, a POSIX
    // rule that needs no tz database. Five and a half hours east of UTC, the second before the
    // epoch is a Thursday, where UTC says Wednesday.
    let place = Place::new();
    let script = place.write(
        "when.afk",
        r##"import "std:int"
import "std:str"
import "std:time"

STAMP :: time.format(time.from_unix(0), "%H:%M %Z")
DAY :: time.weekday(time.from_unix(-1))

/// The time a second names, and its weekday, as text.
///
/// Parameters:
///   seconds : The second, counted from the epoch.
///
/// Returns the time and the weekday.
describe :: proc(seconds: int) -> str {
  t := time.from_unix(seconds)
  "#{time.to_str(t)} #{str.from_enum(time.weekday(t))}"
}

SHOWN :: describe(0)
FIRST :: time.to_unix(ok(time.parse(" 1970-01-01 05:30 ", "%F %H:%M")) ?? time.from_unix(1))

main :: proc() {
  $ echo #{STAMP} #{time.format(time.from_unix(0), "%H:%M %Z")}
  $ echo #{str.from_enum(DAY)} #{str.from_enum(time.weekday(time.from_unix(-1)))}
  $ echo #{SHOWN} #{describe(0)}
  $ echo #{int.to_str(FIRST)} #{int.to_str(time.to_unix(ok(time.parse(" 1970-01-01 05:30 ", "%F %H:%M")) ?? time.from_unix(1)))}
}
"##,
    );
    let path = script.to_str().unwrap();

    let out = place.run_with_env(&[path], &[("TZ", "IST-5:30")]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(
        stdout,
        "05:30 IST 05:30 IST\n\
         Thu Thu\n\
         1970-01-01T05:30:00+05:30 Thu 1970-01-01T05:30:00+05:30 Thu\n\
         0 0\n"
    );
    assert_eq!(stderr, "");

    // Another zone moves the load's values with the run's: the load reads the zone it runs in.
    let out = place.run_with_env(&[path], &[("TZ", "UTC0")]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "00:00 UTC 00:00 UTC", "stdout=\n{stdout}");
    assert_eq!(lines[1], "Wed Wed", "stdout=\n{stdout}");
    assert_eq!(
        lines[2], "1970-01-01T00:00:00+00:00 Thu 1970-01-01T00:00:00+00:00 Thu",
        "stdout=\n{stdout}"
    );
    // 05:30 read in UTC is 19800 seconds past the epoch, so the parse reads no other zone.
    assert_eq!(lines[3], "19800 19800", "stdout=\n{stdout}");

    // `afk validate` loads in the daemon's zone too, and finds nothing wrong.
    let out = place.run_with_env(&["validate", path], &[("TZ", "IST-5:30")]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("valid"), "{report}");
    assert!(!report.contains("warning"), "{report}");
}

#[test]
fn a_script_that_breaks_lint_rules_runs_with_no_warning() {
    // An agent on a model afkd does not know and an `as` that renames nothing: `afk lint`
    // finds both, and the run prints neither, its `main` running as written.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        "import \"ai:claude\"\nimport \"std:fs\" as fs\n\n\
         critic :: agent(claude) { model \"claude-sonnet-6\" }\n\n\
         main :: proc() {\n  if fs.exists(\"/\") {\n    $ echo ran 日本\n  }\n}\n",
    );

    let out = place.run(&[script.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "ran 日本\n");
    assert!(
        !stderr.contains("warning") && !stderr.contains("claude-sonnet-6"),
        "stderr=\n{stderr}"
    );

    let out = place.run(&["lint", script.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    for rule in ["redundant-as", "unknown-model"] {
        assert!(
            stderr.contains(&format!(": warning: {rule}: ")),
            "lint finds {rule}:\n{stderr}"
        );
    }
}

/// Asserts that the script route ran as `run` printed `validate`'s whole card on stderr: its
/// findings, then its verdict, which `validate` prints on stdout and a script on stderr, since
/// a script's stdout is what the script prints. Both exit 1. Returns the card.
fn the_card_validate_prints(run: &Output, validate: &Output, case: &str) -> String {
    assert_eq!(run.status.code(), Some(1), "{case}");
    assert_eq!(validate.status.code(), Some(1), "{case}");
    assert_eq!(
        text(&run.stdout),
        "",
        "{case}: the script's stdout is its own"
    );
    assert!(
        !text(&validate.stdout).is_empty(),
        "{case}: validate prints its verdict"
    );
    let card = text(&validate.stderr) + &text(&validate.stdout);
    assert_eq!(text(&run.stderr), card, "{case}");
    card
}

#[test]
fn a_broken_script_prints_what_validate_prints() {
    // Parity: a load error reads the same from the script route as from `afk validate`,
    // byte for byte, all of it on stderr, and both exit 1; under `--log-format json` too.
    let place = Place::new();
    place.write("shared/shared.afk", "X :: 1\n");
    let cases = [
        (
            "local.afk",
            "import \"shared\"\nimport \"std:int\"\n\nmain :: proc(args: list[str]) {\n  $ echo #{int.to_str(shared.X)}\n}\n",
            "a script is a single file: it cannot import the package \"shared\"",
        ),
        (
            "signature.afk",
            "main :: proc(args: list[int]) -> int {\n  return len(args)\n}\n",
            "a script's main takes () or (args: list[str])",
        ),
        (
            "re.afk",
            "import \"std:bool\"\nimport \"std:re\"\n\nmain :: proc(args: list[str]) {\n  hit := ok(re.match(args[0] ?? \"\", pattern=\"(日本\")) ?? false\n  $ echo #{bool.to_str(hit)}\n}\n",
            "invalid pattern \"(日本\" at character 1: unclosed group",
        ),
    ];
    for (name, source, headline) in cases {
        let path = place.write(name, source);
        let path = path.to_str().unwrap();
        let run = place.run(&[path, "arg"]);
        let validate = place.run(&["validate", path]);
        let report = the_card_validate_prints(&run, &validate, name);
        assert!(report.contains(headline), "{name}: {report}");
        // `-v` adds nothing to a script that never ran.
        let verbose = place.run(&["-v", path, "arg"]);
        the_card_validate_prints(&verbose, &validate, &format!("-v {name}"));

        let run = place.run(&["--log-format", "json", path, "arg"]);
        let validate = place.run(&["validate", "--log-format=json", path]);
        let report = the_card_validate_prints(&run, &validate, &format!("json {name}"));
        let (rows, verdict) = report
            .trim_end()
            .rsplit_once('\n')
            .unwrap_or_else(|| panic!("{name}: rows, then the verdict: {report}"));
        for row in rows.lines() {
            let row: serde_json::Value = serde_json::from_str(row)
                .unwrap_or_else(|err| panic!("{name}: a JSON row ({err}): {row}"));
            assert!(row.is_object(), "{name}: {row}");
        }
        assert!(verdict.contains("invalid — 1 error"), "{name}: {verdict}");
    }
}

#[test]
fn a_std_package_name_that_begins_one_packages_calls_hints_its_import() {
    // A path no package has, whose name and a `_` begin the calls of one std package, is
    // refused as any unknown package is, the hint writing that package's import and naming its
    // calls; the script route and `afk validate` print the same report.
    let place = Place::new();
    let path = place.write(
        "web.afk",
        "import \"std:http\"\n\nmain :: proc() {\n  $ echo 日本 ✓\n}\n",
    );
    let path = path.to_str().unwrap();
    let run = place.run(&[path]);
    let validate = place.run(&["validate", path]);
    let report = the_card_validate_prints(&run, &validate, "web.afk");
    assert!(
        report.contains("unknown std package \"std:http\""),
        "{report}"
    );
    assert!(
        report.contains(
            "write import \"std:net\" for net.http_get, net.http_post and net.http_request"
        ),
        "{report}"
    );
    assert!(!report.contains("日本"), "the script never ran: {report}");
}

#[test]
fn a_map_type_without_its_key_fails_to_load_with_its_fix() {
    // A map's type names its key and its value: a script that writes one with its value type
    // alone never runs, and the script route and `afk validate` print the same card, its one
    // error over the type with the fix that keys the map by str.
    let place = Place::new();
    let path = place.write(
        "seen.afk",
        "import \"std:int\"\n\nmain :: proc(args: list[str]) {\n  mut seen: map[int] = { }\n  for a in args {\n    \
         seen[a] = (seen[a] ?? 0) + 1\n  }\n  $ echo #{int.to_str(len(seen))} 日本 ✓\n}\n",
    );
    let path = path.to_str().unwrap();
    let run = place.run(&[path, "日本", "Zoë 🦀", "日本"]);
    let validate = place.run(&["validate", path]);
    let card = the_card_validate_prints(&run, &validate, "seen.afk");
    assert!(
        card.contains("error: a map's type names its key and its value"),
        "{card}"
    );
    assert!(card.contains("hint: write map[str, int]"), "{card}");
    assert!(
        card.contains("invalid — 1 error"),
        "one error, nothing cascades: {card}"
    );
    assert!(!card.contains("日本 ✓"), "the script never ran: {card}");
}

#[test]
fn an_agent_called_with_no_jail_fails_to_load_with_its_fix() {
    // A script's `main` calls an agent only where the config says so: one that sends with no
    // jail in force never runs, and the script route and `afk validate` print the same card,
    // its one error at the call with the fix that puts the call in a jail. No agent is
    // installed, since the load refuses the script before it runs.
    let place = Place::new();
    let path = place.write(
        "review.afk",
        "import \"ai:claude\"\n\nreviewer :: agent(claude)\n\nmain :: proc(args: list[str]) {\n  \
         r := ask reviewer(\"go — 行く\")\n  $ echo said #{ok(r) ?? \"nothing\"}\n}\n",
    );
    let path = path.to_str().unwrap();
    let run = place.run(&[path]);
    let validate = place.run(&["validate", path]);
    let card = the_card_validate_prints(&run, &validate, "review.afk");
    assert!(
        card.contains("error: an agent runs unconfined only when the config says so"),
        "{card}"
    );
    assert!(
        card.contains("hint: put `jailed unconfined { … }`, or another jail, around the call"),
        "{card}"
    );
    assert!(!card.contains("said"), "the script never ran: {card}");
}

#[test]
fn a_local_changed_without_mut_fails_to_load_with_its_fix() {
    // A name changes only when it is declared `mut`: a script that changes a local or a
    // parameter without it never runs, and the script route and `afk validate` print the
    // same card, one error at each change, with the fix that declares a local `mut` and the
    // one that copies a parameter into a local.
    let place = Place::new();
    let path = place.write(
        "tries.afk",
        "import \"std:int\"\n\nmain :: proc(args: list[str]) {\n  tries := 0\n  tries = tries + 1\n  args = [ \"x\" ]\n  \
         $ echo försök #{int.to_str(tries)} #{int.to_str(len(args))} 日本 ✓\n}\n",
    );
    let path = path.to_str().unwrap();
    let run = place.run(&[path, "3"]);
    let validate = place.run(&["validate", path]);
    let card = the_card_validate_prints(&run, &validate, "tries.afk");
    assert!(card.contains("error: `tries` is not mut"), "{card}");
    assert!(card.contains("hint: declare it mut tries := …"), "{card}");
    assert!(card.contains("error: `args` is not mut"), "{card}");
    assert!(
        card.contains("hint: copy it into a local with mut copy := args, and change that"),
        "{card}"
    );
    assert!(
        card.contains("invalid — 2 errors"),
        "one error for each change: {card}"
    );
    assert!(!card.contains("日本 ✓"), "the script never ran: {card}");
}

#[test]
fn a_script_with_a_compound_assignment_or_a_list_plus_fails_to_load_with_its_fix() {
    // There is no `+=`, and `+` joins no lists: a script that writes either never runs, and the
    // script route and `afk validate` print the same card, one error at each, with the
    // assignment written out, the push of a lone item and the call that joins two lists.
    let place = Place::new();
    let path = place.write(
        "grow.afk",
        "import \"std:int\"\n\nmain :: proc(args: list[str]) {\n  mut n := 0\n  mut xs: list[str] = [ ]\n  n += 1\n  \
         xs += [ \"日本 ✓\" ]\n  ys := xs + xs\n  $ echo alla körda #{int.to_str(n)} #{int.to_str(len(ys))}\n}\n",
    );
    let path = path.to_str().unwrap();
    let run = place.run(&[path, "3"]);
    let validate = place.run(&["validate", path]);
    let card = the_card_validate_prints(&run, &validate, "grow.afk");
    assert!(card.contains("error: there is no +="), "{card}");
    assert!(card.contains("hint: write n = n + 1"), "{card}");
    assert!(
        card.contains("hint: write list.push(mut xs, \"日本 ✓\")"),
        "{card}"
    );
    assert!(card.contains("error: + takes no lists"), "{card}");
    assert!(card.contains("hint: write list.concat(xs, xs)"), "{card}");
    assert!(
        card.contains("invalid — 3 errors"),
        "one error for each: {card}"
    );
    assert!(!card.contains("alla körda"), "the script never ran: {card}");
}

#[test]
fn a_script_passes_a_variable_to_a_mut_parameter_and_prints_what_it_became() {
    // A `mut` parameter is the variable its caller passes with `mut`: `main` hands its list to
    // a proc that appends to it, and sees the append once the call returns.
    let place = Place::new();
    let path = place.write(
        "names.afk",
        "import \"std:list\"\n\nadd :: proc(mut names: list[str], name: str) {\n  list.push(mut names, name)\n}\n\n\
         main :: proc(args: list[str]) {\n  mut names := args\n  add(mut names, \"日本 ✓\")\n  \
         for n in names {\n    $ printf '%s\\n' #{n}\n  }\n}\n",
    );
    let out = place.run(&[path.to_str().unwrap(), "Zoë 🦀"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stdout, "Zoë 🦀\n日本 ✓\n");
    assert_eq!(stderr, "");
}

#[test]
fn a_script_that_passes_a_mut_parameter_a_plain_variable_fails_to_load_with_its_fix() {
    // The call must say that it changes the variable: a script that does not never runs, and the
    // script route and `afk validate` print the same card.
    let place = Place::new();
    let path = place.write(
        "plain.afk",
        "import \"std:int\"\nimport \"std:list\"\n\nadd :: proc(mut names: list[str], name: str) {\n  list.push(mut names, name)\n}\n\n\
         main :: proc(args: list[str]) {\n  mut names := args\n  add(names, \"日本 ✓\")\n  \
         $ echo #{int.to_str(len(names))}\n}\n",
    );
    let path = path.to_str().unwrap();
    let run = place.run(&[path, "Zoë 🦀"]);
    let validate = place.run(&["validate", path]);
    let card = the_card_validate_prints(&run, &validate, "plain.afk");
    assert!(
        card.contains("error: names of add is mut, so the call changes it"),
        "{card}"
    );
    assert!(card.contains("hint: write add(mut names, …)"), "{card}");
    assert!(!card.contains("日本 ✓\n"), "the script never ran: {card}");
}

#[test]
fn an_enum_keyed_maps_keys_come_back_as_its_members() {
    // `map.keys` of a map keyed by an enum gives the enum's members, which a proc that takes
    // the enum takes and a `match` reads, and `map.has_key`, `map.delete` and an index take a
    // member as the key.
    let place = Place::new();
    let path = place.write(
        "ship.afk",
        r#"import "std:bool"
import "std:int"
import "std:map"
import "std:str"

/// Where a build ships — 出荷先.
Target :: enum { Staging, Production }

deploy :: proc(t: Target) {
  match t {
    Staging => $ echo deploy #{str.from_enum(t)} — 出荷 試験
    Production => $ echo deploy #{str.from_enum(t)} — 出荷 本番
  }
}

main :: proc() {
  mut counts: map[Target, int] = { Production: 2 }
  counts[Staging] = 1
  for t in map.keys(counts) {
    deploy(t)
  }
  map.delete(mut counts, Production)
  $ echo #{bool.to_str(map.has_key(counts, Staging))} #{bool.to_str(map.has_key(counts, Production))} #{int.to_str(counts[Staging] ?? 0)}
}
"#,
    );
    let out = place.run(&[path.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "deploy Production — 出荷 本番\ndeploy Staging — 出荷 試験\ntrue false 1\n"
    );
    assert_eq!(text(&out.stderr), "", "nothing went wrong");
}

#[test]
fn a_script_runs_through_its_shebang_line() {
    let place = Place::new();
    let script = place.write_executable(
        "hello.afk",
        "#!/usr/bin/env afk\nimport \"std:int\"\n\nmain :: proc(args: list[str]) {\n  $ echo #{int.to_str(len(args))} #{args[0] ?? \"\"} #{args[1] ?? \"\"}\n}\n",
    );
    let out = place.exec(&script, &["a b", "--c"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "2 a b --c\n");
}

#[test]
fn an_agent_reply_streams_to_stderr_not_stdout() {
    let place = Place::new();
    let stub = place.write_executable(
        "bin/claude",
        "#!/bin/sh\n\
         if [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"risk: none ✓\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\"num_turns\":1}'\n",
    );
    let script = place.write(
        "review.afk",
        "import \"ai:claude\"\n\nreviewer :: agent(claude)\n\nmain :: proc(args: list[str]) {\n  jailed unconfined {\n    r := ask reviewer(\"go\")\n    $ echo said #{ok(r) ?? \"nothing\"}\n  }\n}\n",
    );
    let path = format!(
        "{}:{}",
        stub.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    // What an agent says is narration, which `-v` shows, indented under its line.
    let out = place.run_with_env(&["-v", script.to_str().unwrap()], &[("PATH", &path)]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "said done\n", "stderr=\n{stderr}");
    let tree = narration_tree(&stderr, "main");
    assert_eq!(
        tree[..3],
        ["main", "  reviewer  go", "    risk: none ✓"],
        "stderr=\n{stderr}"
    );
    assert!(
        tree[3].starts_with("  reviewer  done in ") && tree[3].ends_with(", 1 turns"),
        "{tree:?}"
    );
    assert_eq!(tree[4], "  $ echo said 'done'", "{tree:?}");
    assert_eq!(tree.len(), 5, "{tree:?}");
}

/// The reason claude 2.1.312 gives in its `result` envelope when it cannot authenticate.
const CLAUDE_AUTH_FAILURE: &str =
    "Failed to authenticate. API Error: 401 OAuth access token is invalid.";

/// The reason codex gives for a turn its API refused.
const CODEX_UNAUTHORIZED: &str = r#"unexpected status 401 Unauthorized: {"error":{"message":"Incorrect API key provided: sk-proj-****Qx7w. You can find your API key at https://platform.openai.com/account/api-keys.","type":"invalid_request_error","code":"invalid_api_key"}}"#;

/// Runs a script whose `kind` agent is answered by a stub `kind` CLI printing `lines`, and
/// returns the script's stdout, its call's `Err` message, with its stderr.
fn reply_error_from(kind: &str, lines: &[String]) -> (String, String) {
    let place = Place::new();
    let mut body = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-{kind} 0.0.0\"; exit 0; fi\n"
    );
    for line in lines {
        let _ = writeln!(body, "printf '%s\\n' '{line}'");
    }
    let stub = place.write_executable(&format!("bin/{kind}"), &body);
    let script = place.write(
        "ask.afk",
        &format!(
            "import \"ai:{kind}\"\n\nbot :: agent({kind})\n\nmain :: proc(args: list[str]) {{\n  jailed unconfined {{\n    match ask bot(\"List the first three primes.\") {{\n      Ok(_) => $ echo finished\n      Err(e) => $ echo #{{e.message}}\n    }}\n  }}\n}}\n"
        ),
    );
    let path = format!(
        "{}:{}",
        stub.parent().expect("the stub has a dir").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = place.run_with_env(
        &[script.to_str().expect("a UTF-8 script path")],
        &[("PATH", &path)],
    );
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    // The script handled the failed call, whose end line in the tree is still what went
    // wrong: the agent, its prompt and why it did not finish, the message the script read.
    let stdout = text(&out.stdout);
    let tree = narration_tree(&stderr, "main");
    assert_eq!(
        tree[..2],
        ["main", "  bot  List the first three primes."],
        "stderr=\n{stderr}"
    );
    assert_eq!(tree.len(), 3, "stderr=\n{stderr}");
    // Why it did not finish is the end of its line, cut at the 120 columns of a pipe when it
    // is longer, with an `…`.
    let Some((_, end)) = tree[2]
        .strip_prefix("  bot  failed after ")
        .and_then(|rest| rest.split_once("s: "))
    else {
        panic!("an end line naming why:\n{stderr}");
    };
    let why = stdout.trim_end();
    assert!(
        end == why
            || end
                .strip_suffix('…')
                .is_some_and(|cut| !cut.is_empty() && why.starts_with(cut)),
        "stderr=\n{stderr}"
    );
    (stdout, stderr)
}

#[test]
fn an_agent_that_got_no_reply_says_why() {
    // claude: an error envelope whose subtype still reads `success`, as on a bad token.
    let envelope = serde_json::json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "num_turns": 0,
        "result": CLAUDE_AUTH_FAILURE,
        "total_cost_usd": 0,
        "terminal_reason": "api_error",
        "api_error_status": 401,
    });
    let (stdout, stderr) = reply_error_from("claude", &[envelope.to_string()]);
    assert_eq!(
        stdout,
        format!("no reply: {CLAUDE_AUTH_FAILURE}\n"),
        "stderr=\n{stderr}"
    );

    // codex: the run-level `error`, then the `turn.failed` that ends the turn.
    let thread = r#"{"type":"thread.started","thread_id":"0199a213-81c0-7800-8aa1-bbab2a035a53"}"#;
    let error = serde_json::json!({"type": "error", "message": CODEX_UNAUTHORIZED});
    let failed =
        serde_json::json!({"type": "turn.failed", "error": {"message": CODEX_UNAUTHORIZED}});
    let (stdout, stderr) = reply_error_from(
        "codex",
        &[thread.to_owned(), error.to_string(), failed.to_string()],
    );
    assert_eq!(
        stdout,
        format!("no reply: {CODEX_UNAUTHORIZED}\n"),
        "stderr=\n{stderr}"
    );

    // A CLI that says nothing gives no reason, and the message is the fixed words.
    let (stdout, stderr) = reply_error_from("claude", &[]);
    assert_eq!(stdout, "no reply\n", "stderr=\n{stderr}");
}

/// A script whose `main` asks an agent, its timeout `{timeout}`, for an `int`, to add two
/// numbers, and
/// prints the sum it replies with or fails with the agent's error.
fn adds(timeout: &str) -> String {
    format!(
        r##"import "ai:claude"
import "std:int"
import "std:io"

adder :: agent(claude) {{ timeout {timeout} }}

main :: proc() {{
  jailed unconfined {{
    match ask adder[int]("What is 5 + 6? — 合計") {{
      Ok(sum) => io.println("#{{int.to_str(sum)}}")
      Err(e) => fail("no sum: #{{e.message}}")
    }}
  }}
}}
"##
    )
}

/// What a fake `claude` says on stdout as it works, before its result.
const ADDER_SAYS: &str = "adding them up — 足し算 ✓";

/// The body of a fake `claude` that says [`ADDER_SAYS`], then replies 11 in one turn.
fn adder_replies_11() -> String {
    let said = serde_json::json!({
        "type": "assistant",
        "message": {"content": [{"type": "text", "text": ADDER_SAYS}]},
    });
    let result = serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false, "result": "Done.",
        "structured_output": {"value": 11}, "num_turns": 1, "total_cost_usd": 0.01,
    });
    format!("printf '%s\\n' '{said}'\nprintf '%s\\n' '{result}'\n")
}

/// What a fake `claude` that cannot reach its API writes on stderr before it exits 1.
const ADDER_FAILS: &str = "API Error: 529 overloaded — 過負荷 ✗";

/// Runs `afk [options] adds.afk` with [`adds`]'s script at `timeout`, its agent a fake
/// `claude` on `PATH` whose body after the `--version` probe is `answer`.
fn run_adds(place: &Place, options: &[&str], timeout: &str, answer: &str) -> Output {
    let stub = place.write_executable(
        "bin/claude",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\n{answer}"
        ),
    );
    let script = place.write("adds.afk", &adds(timeout));
    let path = format!(
        "{}:{}",
        stub.parent().expect("the stub has a dir").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut argv = options.to_vec();
    argv.push(script.to_str().expect("a UTF-8 script path"));
    place.run_with_env(&argv, &[("PATH", &path)])
}

#[test]
fn a_script_prints_only_what_it_prints_and_v_adds_the_narration() {
    let place = Place::new();
    // The script's stdout is the reply alone, and nothing went wrong, so stderr is empty.
    let out = run_adds(&place, &[], "5m", &adder_replies_11());
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "11\n", "stderr=\n{stderr}");
    assert_eq!(stderr, "", "a quiet run says nothing");
    assert_eq!(place.scratch_dirs("adds"), Vec::<PathBuf>::new());

    // `-v` adds the narration on stderr, the tree of the run's steps with no stamp and no tag:
    // the agent's start, what it says as it works under it, and its end with its turns, time
    // and cost, in the order it ran. Stdout is still the reply alone.
    let out = run_adds(&place, &["-v"], "5m", &adder_replies_11());
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "11\n", "stderr=\n{stderr}");
    let tree = narration_tree(&stderr, "main");
    assert_eq!(
        tree[..3],
        [
            "main".to_owned(),
            "  adder  What is 5 + 6? — 合計".to_owned(),
            format!("    {ADDER_SAYS}"),
        ],
        "in the order it ran:\n{stderr}"
    );
    assert!(
        tree[3].starts_with("  adder  done in ") && tree[3].ends_with(", 1 turns, $0.01"),
        "{}",
        tree[3]
    );
    assert_eq!(tree.len(), 4, "{stderr}");
    assert_eq!(stderr.lines().count(), 4, "nothing but the tree:\n{stderr}");
}

#[test]
fn v_prints_a_procs_steps_and_its_agents_end_as_a_tree() {
    // The tree the narration is: the run's line, a proc as it was called with its steps
    // indented beneath, an agent's line with its prompt's first line and, when the prompt goes
    // on, an ellipsis, and its end with the figures its reply confirmed, in the forms a reader
    // takes in at a glance. No stamp, no tag, on stderr as it happens.
    let place = Place::new();
    let result = serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false, "result": "Done.",
        "structured_output": {"value": 11}, "num_turns": 2, "total_cost_usd": 0.126,
        "usage": {"input_tokens": 16_000, "output_tokens": 499},
    });
    let stub = place.write_executable(
        "bin/claude",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo \"afkd-stub-claude 0.0.0\"; exit 0; fi\nprintf '%s\\n' '{result}'\n"
        ),
    );
    let script = place.write(
        "test.afk",
        r##"import "ai:claude"
import "std:int"
import "std:io"

ag :: agent(claude)

add :: proc(a: int, b: int) -> int {
  match ask ag[int]("Respond with the sum of #{int.to_str(a)} + #{int.to_str(b)}\nReply with the number alone.") {
    Ok(sum) => return sum
    Err(e) => fail(e.message)
  }
}

main :: proc() {
  jailed unconfined {
    io.println("#{int.to_str(add(1, 10))}")
  }
}
"##,
    );
    let path = format!(
        "{}:{}",
        stub.parent().expect("the stub has a dir").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = place.run_with_env(&["-v", script.to_str().unwrap()], &[("PATH", &path)]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "11\n", "stderr=\n{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines[..3],
        [
            "main",
            "  add(1, 10)",
            "    ag  Respond with the sum of 1 + 10…"
        ],
        "stderr=\n{stderr}"
    );
    assert!(
        lines[3].starts_with("    ag  done in ")
            && lines[3].ends_with("s, 2 turns, 16.5k tokens, $0.13"),
        "{}",
        lines[3]
    );
    assert_eq!(lines.len(), 4, "stderr=\n{stderr}");
    // The same run without `-v` says nothing.
    let out = place.run_with_env(&[script.to_str().unwrap()], &[("PATH", &path)]);
    assert_eq!(text(&out.stderr), "");
}

#[test]
fn a_script_whose_agent_fails_prints_the_failure_without_v() {
    let place = Place::new();
    // The agent's CLI exits 1 with its reason on stderr. The script fails on the call's
    // `Err`: its stdout is empty, and its stderr is what went wrong, the call that failed,
    // the agent's own stderr and the error the run ends with, and nothing that went well.
    let answer = format!("printf '%s\\n' '{ADDER_FAILS}' >&2\nexit 1\n");
    let out = run_adds(&place, &[], "5m", &answer);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "", "stderr=\n{stderr}");
    // The failed call alone is narrated, under the run's line, with why.
    let failed = narration_tree(&stderr, "main");
    assert_eq!(
        failed[..2],
        ["main", "  adder  What is 5 + 6? — 合計"],
        "{stderr}"
    );
    assert!(
        failed.len() == 3
            && failed[2].starts_with("  adder  failed after ")
            && failed[2].ends_with("s: no reply"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "afkd: agent 'adder' did not finish; stderr:\n{ADDER_FAILS}\n"
        )),
        "the agent's own stderr says why:\n{stderr}"
    );
    let kept = place.scratch_dirs("adds");
    assert_eq!(kept.len(), 1, "{kept:?}");
    let closing: Vec<&str> = stderr
        .lines()
        .filter(|line| line.starts_with("afk: "))
        .collect();
    assert_eq!(closing.len(), 2, "{stderr}");
    assert!(
        closing[0].contains("adds.afk:") && closing[0].contains("no sum: "),
        "{stderr}"
    );
    assert_eq!(
        closing[1],
        format!("afk: the run's scratch dir is kept: {}", kept[0].display())
    );

    // An agent past its deadline is killed: its stderr says why, the deadline and the kill.
    let out = run_adds(&place, &[], "1s", "sleep 30\n");
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "", "stderr=\n{stderr}");
    let killed = narration_tree(&stderr, "main");
    assert_eq!(
        killed[..2],
        ["main", "  adder  What is 5 + 6? — 合計"],
        "{stderr}"
    );
    assert!(
        killed.len() == 3
            && killed[2].starts_with("  adder  failed after ")
            && killed[2].ends_with("s: timed out after 1s"),
        "the deadline is what ended it:\n{stderr}"
    );
}

#[test]
fn a_failed_command_a_script_handles_prints_only_its_failure() {
    // A command that fails, handled by the script: its own stderr and its failed step in the
    // tree, under the run's line, are what went wrong, and the command that went well before
    // it says nothing.
    let place = Place::new();
    let script = place.write(
        "handles.afk",
        "import \"std:io\"\n\nmain :: proc() {\n  $ true\n  match sh(\"printf '%s\\\\n' 'oops — 失敗 ✗' >&2; exit 3\") {\n    Ok(_) => io.println(\"passed\")\n    Err(_) => io.println(\"after\")\n  }\n}\n",
    );
    let out = place.run(&[script.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "after\n", "stderr=\n{stderr}");
    let command = "printf '%s\\n' 'oops — 失敗 ✗' >&2; exit 3";
    assert_eq!(
        stderr.lines().collect::<Vec<_>>(),
        [
            "oops — 失敗 ✗".to_owned(),
            "main".to_owned(),
            format!("  $ {command}"),
            format!("    ✗ {command} failed: exit status 3"),
        ],
        "{stderr}"
    );
}

#[test]
fn a_scripts_json_narration_is_one_record_per_line_on_stderr() {
    // `--log-format json` follows the same split: stdout is the reply alone, and each line
    // afkd writes on stderr is a JSON record naming the script in its `service` field, its
    // message carrying no `[name]` label.
    let place = Place::new();
    let out = run_adds(&place, &["--log-format", "json"], "5m", &adder_replies_11());
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "11\n");
    assert_eq!(text(&out.stderr), "", "a quiet run says nothing");

    let records = |stderr: &str| -> Vec<serde_json::Value> {
        stderr
            .lines()
            .filter(|line| line.starts_with('{'))
            .map(|line| {
                let record: serde_json::Value = serde_json::from_str(line)
                    .unwrap_or_else(|err| panic!("not a JSON record ({err}): {line}"));
                for key in ["ts", "stream", "message"] {
                    assert!(record[key].is_string(), "{key}: {line}");
                }
                assert_eq!(record["service"], "adds", "{line}");
                record
            })
            .collect()
    };
    let messages = |records: &[serde_json::Value]| -> Vec<String> {
        records
            .iter()
            .map(|record| record["message"].as_str().unwrap_or_default().to_owned())
            .collect()
    };

    let out = run_adds(
        &place,
        &["--log-format=json", "-v"],
        "5m",
        &adder_replies_11(),
    );
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "11\n", "stderr=\n{stderr}");
    let messages_v = messages(&records(&stderr));
    assert_eq!(stderr.lines().count(), messages_v.len(), "{stderr}");
    // The tree line is the record's message, indentation and all, with no label.
    assert_eq!(
        messages_v[..3],
        [
            "main".to_owned(),
            "  adder  What is 5 + 6? — 合計".to_owned(),
            format!("    {ADDER_SAYS}"),
        ],
        "{messages_v:?}"
    );
    assert!(
        messages_v[3].starts_with("  adder  done in ") && messages_v[3].ends_with(", $0.01"),
        "{messages_v:?}"
    );
    assert_eq!(messages_v.len(), 4, "{messages_v:?}");

    // A failure: its record is JSON too, while the agent's own stderr and the error the run
    // ends with stay plain lines, as every verb's own fault line does.
    let answer = format!("printf '%s\\n' '{ADDER_FAILS}' >&2\nexit 1\n");
    let out = run_adds(&place, &["--log-format=json"], "5m", &answer);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "", "stderr=\n{stderr}");
    let failed = messages(&records(&stderr));
    let [root, agent, end] = &failed[..] else {
        panic!("three records, the failed call's tree: {failed:?}");
    };
    assert_eq!(root, "main");
    assert_eq!(agent, "  adder  What is 5 + 6? — 合計");
    assert!(end.starts_with("  adder  failed after "), "{end}");
    let plain: Vec<&str> = stderr
        .lines()
        .filter(|line| !line.starts_with('{'))
        .collect();
    assert_eq!(plain.len(), 4, "{stderr}");
    assert_eq!(plain[0], "afkd: agent 'adder' did not finish; stderr:");
    assert_eq!(plain[1], ADDER_FAILS);
    assert!(
        plain[2].starts_with("afk: ") && plain[2].contains("no sum: "),
        "{stderr}"
    );
    assert!(
        plain[3].starts_with("afk: the run's scratch dir is kept:"),
        "{stderr}"
    );
}

#[test]
fn daemon_reload_from_a_script_reaches_the_local_daemon() {
    let place = Place::new();
    let script = place.write(
        "reload.afk",
        "import \"afkd\"\n\nmain :: proc(args: list[str]) {\n  match afkd.reload() {\n    Ok() => $ echo reloaded\n    Err(err) => $ echo #{err.message}\n  }\n}\n",
    );
    let script = script.to_str().unwrap();

    // No daemon: the call says so, and the script decides; it exits 0.
    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    assert!(
        stdout.starts_with("afkd.reload: no afkd daemon reachable at "),
        "{stdout}"
    );

    // A daemon under the same HOME: the reload reaches it over its control socket. A paused
    // lane beside its config is an `afk lint` finding, which the reload does not print.
    std::fs::create_dir_all(config_dir(place.home.path())).unwrap();
    std::fs::write(daemon_afk(place.home.path()), NEUTRAL).unwrap();
    write_sibling(
        place.home.path(),
        "stray.afk",
        "stray_lane :: queue { capacity 0 }\n",
    );
    let daemon = spawn_headless(place.home.path(), &[]);
    assert!(
        wait_for(&socket_path(place.home.path()), BUDGET),
        "the daemon never bound its control socket"
    );
    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "reloaded\n");
    let stderr = text(&out.stderr);
    assert!(
        !stderr.contains("is paused") && !stderr.contains("warning"),
        "stderr=\n{stderr}"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0));
    let log = std::fs::read_to_string(daemon_log(place.home.path())).unwrap_or_default();
    assert!(
        log.contains(": reload"),
        "the daemon never got the reload; log=\n{log}"
    );
}

/// The service the daemon cases drive, qualified as the daemon knows it: `develop` in the
/// `lunchbox` package.
const SVC: &str = "lunchbox.develop";

/// The lane [`SVC`] queues on, qualified: `heavy` in the `ops` package, declared at 1.
const LANE: &str = "ops.heavy";

impl Place {
    /// A daemon under this place's `HOME` running [`SVC`] on [`LANE`]: a manual service whose
    /// run touches `ran` and whose stop touches `stopped`, both in the home. Waits for its
    /// control socket.
    fn daemon(&self) -> Daemon {
        let home = self.home.path();
        std::fs::create_dir_all(config_dir(home)).expect("mk the config dir");
        let develop = format!(
            "import \"ops\"; import \"afkd\"; import \"svc:manual\"\n\ndevelop :: service(manual) {{\n  queue ops.heavy\n\n  on_run proc(run: afkd.Run) {{\n    $ touch {ran}\n  }}\n\n  on_stop proc() {{\n    $ touch {stopped}\n  }}\n}}\n",
            ran = home.join("ran").display(),
            stopped = home.join("stopped").display(),
        );
        write_tree(
            home,
            "",
            &[
                ("lunchbox", &develop),
                ("ops", "heavy :: queue {\n  capacity 1\n}\n"),
            ],
        );
        let daemon = spawn_headless(home, &[]);
        assert!(
            wait_for(&socket_path(home), BUDGET),
            "the daemon never bound its control socket"
        );
        daemon
    }

    /// `afkd args…` against this place's daemon, its trimmed stdout and whether it exited 0.
    fn ask(&self, args: &[&str]) -> (bool, String) {
        let out = run_subcommand_args(self.home.path(), args);
        (
            out.status.success(),
            text(&out.stdout).trim_end().to_owned(),
        )
    }

    /// Polls `afk status` within [`BUDGET`] until `service`'s row says `runs 1`. A run is
    /// counted once it has finished, a moment after its last step ran. Panics with the last
    /// status read if the count never appears.
    fn wait_for_one_run(&self, service: &str) {
        let prefix = format!("{service} ");
        let deadline = std::time::Instant::now() + BUDGET;
        loop {
            let (ok, status) = self.ask(&["status"]);
            let row = status
                .lines()
                .find(|line| line.trim_start().starts_with(&prefix));
            if ok && row.is_some_and(|row| row.contains("runs 1")) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the {service} row never counted the run:\n{status}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The daemon's transcript so far.
    fn daemon_log(&self) -> String {
        std::fs::read_to_string(daemon_log(self.home.path())).unwrap_or_default()
    }
}

/// A script printing each `afkd.*` call's error on its own line, behind the service it
/// names, or `nil` for none; every call is written in `calls`, one per line.
fn calls_script(calls: &[&str]) -> String {
    let body: String = calls.iter().fold(String::new(), |mut out, call| {
        let _ = writeln!(out, "  say({call})");
        out
    });
    format!(
        "import \"afkd\"\n\nsay :: proc(r: result[nil, afkd.Daemon_Error]) {{\n  match r {{\n    Ok() => $ echo nil\n    Err(err) => $ echo [#{{err.service}}] #{{err.message}}\n  }}\n}}\n\nmain :: proc(args: list[str]) {{\n{body}}}\n"
    )
}

#[test]
fn with_no_daemon_reload_and_quit_say_so() {
    // No call fails the script: each returns the error saying no daemon is reachable, on the
    // service it names or on none, and the script exits 0 having printed them all.
    let place = Place::new();
    let calls = [
        "afkd.reload()",
        "afkd.quit()",
        "afkd.stop(\"lunchbox.develop\", wait=true)",
        "afkd.set_capacity(\"ops.重い\", 2)",
    ];
    let script = place.write("reload_and_quit.afk", &calls_script(&calls));
    let out = place.run(&[script.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), calls.len(), "{stdout}");
    for (call, line) in calls.iter().zip(lines) {
        let verb = &call["afkd.".len()..call.find('(').unwrap()];
        let service = if verb == "stop" {
            "lunchbox.develop"
        } else {
            ""
        };
        let want = format!("[{service}] afkd.{verb}: no afkd daemon reachable at ");
        assert!(line.starts_with(&want), "{call}: {line}");
    }
}

#[test]
fn a_script_stops_a_service_and_sets_a_lane_by_name() {
    // A script names the daemon's service and lane by a string, and each call goes to the
    // daemon over its control socket, which judges the name: the daemon's own log records
    // the stop and its `on_stop` ran, the lane reads the capacity the script set, folded as
    // `afk queue` folds it, and its declared one after the reset. A name the daemon has no
    // service or lane by is the call's error, naming the socket.
    let place = Place::new();
    let daemon = place.daemon();
    let socket = socket_path(place.home.path());
    let script = place.write(
        "names.afk",
        &format!(
            "import \"afkd\"\nimport \"std:int\"\n\nsay :: proc(r: result[nil, afkd.Daemon_Error]) {{\n  match r {{\n    Ok() => $ echo nil\n    Err(err) => $ echo [#{{err.service}}] #{{err.message}}\n  }}\n}}\n\nmain :: proc(args: list[str]) {{\n  say(afkd.set_capacity(\"OPS.heavy\", 2))\n  say(afkd.stop(\"{SVC}\", wait=true, timeout=10s))\n  say(afkd.stop(\"ウェブ.nope\", wait=true))\n  say(afkd.reset_capacity(\"ops.重い\"))\n  n := ok(afkd.get_capacity(args[0] ?? \"\")) ?? -1\n  $ echo capacity #{{int.to_str(n)}}\n}}\n"
        ),
    );
    let out = place.run(&[script.to_str().unwrap(), LANE]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "nil".to_owned(),
            "nil".to_owned(),
            format!(
                "[ウェブ.nope] afkd.stop: no service named ウェブ.nope at {}",
                socket.display()
            ),
            format!(
                "[] afkd.reset_capacity: no queue named ops.重い at {}",
                socket.display()
            ),
            "capacity 2".to_owned(),
        ],
        "{stdout}"
    );
    assert_eq!(place.ask(&["queue", LANE]), (true, "2".to_owned()));
    assert!(
        place.home.path().join("stopped").is_file(),
        "the stop ran on_stop"
    );
    let log = place.daemon_log();
    let stop = format!(": stop {SVC}");
    assert!(
        log.lines()
            .any(|line| line.contains("control from client #") && line.ends_with(&stop)),
        "the daemon heard the stop:\n{log}"
    );

    let reset = place.write(
        "reset.afk",
        &calls_script(&[&format!("afkd.reset_capacity(\"{LANE}\")")]),
    );
    let out = place.run(&[reset.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "nil\n");
    assert_eq!(place.ask(&["queue", LANE]), (true, "1".to_owned()));
    signal_child(&daemon, libc::SIGINT);
    assert_eq!(wait_or_kill(daemon, BUDGET).status.code(), Some(0));

    // Beside a service, `main` names it by a string, which the daemon loads clean too. By hand
    // the script skips the service, so naming the declared value is the script's error alone.
    // A place of its own, since the daemon's load reads every file beside it.
    let place = Place::new();
    let poke = |run: &str| {
        format!(
            "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(args: list[str]) {{\n  _ = afkd.run({run})\n}}\n\ntick :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    $ echo 日本\n  }}\n}}\n"
        )
    };
    let file = place.write("poke.afk", &poke("tick"));
    let out = place.run(&[file.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert!(
        stderr.contains(
            "poke.afk:4:16: error: a script cannot name the service tick, which it skips"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "hint: name it from a service's code, or delete main to make this file a daemon config"
        ),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches(": error: ").count(),
        1,
        "one mistake, one error:\n{stderr}"
    );
    let file = place.write("poke.afk", &poke("\"tick\""));
    let out = place.run(&["validate", file.to_str().unwrap()]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(!report.contains("warning"), "{report}");
}

#[test]
fn daemon_quit_from_a_script_drains_the_daemon() {
    // The daemon drains and exits as a SIGTERM makes it: its service's `on_stop` runs and it
    // exits 0, gracefully, and the transcript records the quit as a control.
    let place = Place::new();
    let script = place.write(
        "quit.afk",
        "import \"afkd\"\n\nmain :: proc(args: list[str]) {\n  match afkd.quit() {\n    Ok() => $ echo true\n    Err(_) => $ echo false\n  }\n}\n",
    );
    let daemon = place.daemon();
    let out = place.run(&[script.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "true\n");
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert!(
        place.home.path().join("stopped").is_file(),
        "the drain ran on_stop"
    );
    let log = place.daemon_log();
    assert!(log.contains("control from client #"), "{log}");
    assert!(log.contains(": quit\n"), "the quit is audited:\n{log}");
    assert!(
        log.contains("exited: reason=graceful code=0"),
        "it exited as a SIGTERM drain does:\n{log}"
    );
}

#[test]
fn a_script_after_a_flag_is_refused_with_a_hint() {
    // A word before the path other than a script's own options is not a script run: `afk`
    // refuses it, and `afkd`, which runs no script, refuses before it takes the lock or seeds a
    // home and says how a script is run where it can tell a script was meant.
    let place = Place::new();
    let script = place.write("s.afk", "main :: proc(args: list[str]) {\n}\n");
    let script = script.to_str().unwrap();
    let bare = format!(
        "→ run it as afk [-v] [--log-format json] {script} [ARGS...], with no other word \
         before the path"
    );
    let verbose = "→ -v belongs to a script: afk -v FILE [ARGS...]".to_owned();
    // Each row: the binary, the words before the script, the `→` line, and for `afk` the body
    // line above it. A script is never sent to `afkd`, which would send it straight back.
    for (daemon, words, says, body) in [
        (true, &["--managed"][..], bare.clone(), None),
        (
            true,
            &["--log-format=json", "--managed"],
            bare.clone(),
            None,
        ),
        (
            false,
            &["-v", "--managed"],
            verbose.clone(),
            Some(format!(
                "afk: refusing unrecognized input: -v --managed {script}"
            )),
        ),
        (
            false,
            &["--verbose", "-v"],
            verbose,
            Some(format!(
                "afk: refusing unrecognized input: --verbose -v {script}"
            )),
        ),
        (
            false,
            &["-x"],
            bare.clone(),
            Some(format!("afk: refusing unrecognized input: -x {script}")),
        ),
        (
            false,
            &["--managed"],
            bare.clone(),
            Some(format!(
                "afk: refusing unrecognized input: --managed {script}"
            )),
        ),
        (
            false,
            &["@orion"],
            bare,
            Some(format!("afk: refusing unrecognized input: {script} @orion")),
        ),
    ] {
        let mut argv = words.to_vec();
        argv.push(script);
        let out = if daemon {
            place.run_daemon(&argv)
        } else {
            place.run(&argv)
        };
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{words:?}: stderr=\n{stderr}");
        assert!(
            stderr.lines().any(|line| line.trim_start() == says),
            "{words:?}: stderr=\n{stderr}"
        );
        if let Some(body) = body {
            assert!(
                stderr.lines().any(|line| line == body),
                "{words:?}: stderr=\n{stderr}"
            );
        }
        assert!(
            !stderr.contains("afkd "),
            "{words:?}: a script is never sent to afkd: stderr=\n{stderr}"
        );
        assert_eq!(text(&out.stdout), "", "{words:?}");
        assert!(!config_dir(place.home.path()).exists(), "{words:?}: seeded");
        assert!(!state_dir(place.home.path()).exists(), "{words:?}: locked");
    }
    // `-v` with no script at all is refused the same way.
    for argv in [&["-v"][..], &["-v", "validate", script], &["--verbose"]] {
        let out = place.run(argv);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{argv:?}: stderr=\n{stderr}");
        assert!(
            stderr.contains("→ -v belongs to a script: afk -v FILE [ARGS...]"),
            "{argv:?}: stderr=\n{stderr}"
        );
    }
}

/// The §14.11 example: ask for a branch, refuse none, fetch the one typed.
const REVIEW: &str = r#"import "std:io"

main :: proc(args: list[str]) {
  name := io.read_line("branch to review: ") ?? ""
  if name == "" { fail("no branch given") }
  $ git fetch origin #{name}
}
"#;

/// Runs `git args…` in `dir`, panicking on a failure; its stdout.
fn git_in(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
    text(&out.stdout)
}

impl Place {
    /// `afkd script` run in `cwd` with its stdin the slave of a fresh terminal, `typed`
    /// written to that terminal's keyboard up front: a canonical terminal queues it a line
    /// at a time, and `^D` at a line's start is end of input.
    fn run_typing(&self, cwd: &Path, script: &Path, typed: &[u8]) -> Output {
        let (master, slave) = open_pty(None);
        let mut keyboard = std::fs::File::from(master);
        let echo = keyboard.try_clone().expect("dup the pty master");
        let child = self
            .command(cwd, &[script.to_str().expect("a UTF-8 script path")], &[])
            .stdin(Stdio::from(slave))
            .spawn()
            .expect("spawn the script");
        // Open it while the child is unreaped, so its pid cannot have been reused.
        let exited = pidfd(&child);
        let child = Daemon::new(child);
        // The terminal echoes what is typed; draining it keeps its buffer from ever filling,
        // until the script has exited, whoever else holds the slave.
        std::thread::spawn(move || {
            read_pty_until_exit(echo.as_fd(), exited.as_fd(), |_| {});
        });
        std::io::Write::write_all(&mut keyboard, typed).expect("type on the terminal");
        wait_or_kill(child, BUDGET)
    }
}

#[test]
fn the_io_example_reads_typed_input_and_ctrl_d_is_nil() {
    let place = Place::new();
    let upstream = place.files.path().join("upstream");
    let work = place.files.path().join("work");
    for dir in [&upstream, &work] {
        std::fs::create_dir(dir).unwrap();
        git_in(dir, &["init", "-q"]);
    }
    git_in(&upstream, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git_in(&upstream, &["checkout", "-q", "-b", "feature/x"]);
    git_in(
        &upstream,
        &["commit", "-q", "--allow-empty", "-m", "the work"],
    );
    let head = git_in(&upstream, &["rev-parse", "feature/x"]);
    git_in(
        &work,
        &["remote", "add", "origin", upstream.to_str().unwrap()],
    );
    let script = place.write("review.afk", REVIEW);

    // A typed branch is read without its newline and fetched.
    let out = place.run_typing(&work, &script, b"feature/x\n");
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(git_in(&work, &["rev-parse", "FETCH_HEAD"]), head);
    assert!(
        stderr.starts_with("branch to review: "),
        "stderr=\n{stderr}"
    );
    assert!(!stdout.contains("branch to review"), "stdout=\n{stdout}");

    // Ctrl-D is end of input: `nil`, which `?? ""` makes the refused empty name.
    let out = place.run_typing(&work, &script, b"\x04");
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert!(
        stderr.starts_with("branch to review: "),
        "stderr=\n{stderr}"
    );
    assert!(stderr.contains("no branch given"), "stderr=\n{stderr}");
    assert!(!stdout.contains("branch to review"), "stdout=\n{stdout}");
}

impl Place {
    /// `afkd script` run in the script's dir with `input` piped to its stdin, then closed.
    fn run_piped(&self, script: &Path, input: &[u8]) -> Output {
        let mut child = self
            .command(
                self.files.path(),
                &[script.to_str().expect("a UTF-8 script path")],
                &[],
            )
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn the script");
        let mut stdin = child.stdin.take().expect("a piped stdin");
        std::io::Write::write_all(&mut stdin, input).expect("pipe the input");
        drop(stdin);
        wait_or_kill(Daemon::new(child), BUDGET)
    }
}

#[test]
fn piped_lines_are_read_then_nil() {
    // Two lines, the first wide and ended `\r\n`, an empty one, a last one with no newline,
    // then the closed pipe: each is read whole and then `nil` ends the loop, the `break` on
    // it narrowing the line to a `str` for the rest of the body.
    let place = Place::new();
    let script = place.write(
        "lines.afk",
        r#"import "std:io"

main :: proc(args: list[str]) {
  for _ in 0..<10 {
    line := io.read_line("› ")
    if line == nil { break }
    $ printf '[%s]\n' #{line}
  }
  $ echo eof
}
"#,
    );
    let out = place.run_piped(
        &script,
        "feature/日本 ✓\r\n\nlast line with no newline".as_bytes(),
    );
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(
        stdout,
        "[feature/日本 ✓]\n[]\n[last line with no newline]\neof\n"
    );
    // Four prompts: three lines and the read that met the end.
    assert_eq!(stderr.matches("› ").count(), 4, "stderr=\n{stderr}");

    // A read takes its line and no more: a command after it reads the rest of the pipe.
    let script = place.write(
        "then_cat.afk",
        "import \"std:io\"\n\nmain :: proc(args: list[str]) {\n  $ printf '[%s]\\n' #{io.read_line() ?? \"nil\"}\n  $ cat\n}\n",
    );
    let out = place.run_piped(&script, b"one\ntwo\nthree\n");
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "[one]\ntwo\nthree\n");
}

#[test]
fn a_service_run_reads_nil_and_goes_on() {
    // A service run has no user: the read is `nil` at once, with no prompt, and the daemon's
    // own stdin, which holds a line, is never read.
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).expect("mk the config dir");
    let asker = format!(
        "import \"afkd\"; import \"std:bool\"; import \"std:io\"; import \"svc:manual\"\n\nasker :: service(manual) {{\n  on_run proc(run: afkd.Run) {{\n    line := io.read_line(\"branch to review: \")\n    $ echo #{{bool.to_str(line == nil)}} #{{line ?? \"none\"}} > {answer}\n    $ touch {after}\n  }}\n}}\n",
        answer = home.join("answer").display(),
        after = home.join("after").display(),
    );
    write_tree(home, "", &[("lunchbox", &asker)]);
    let mut cmd = Command::new(afkd_path());
    clear_layout_env(&mut cmd)
        .current_dir(home)
        .envs(home_env(home))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    arm_pdeathsig(&mut cmd);
    let mut daemon = Daemon::new(cmd.spawn().expect("spawn afkd (headless)"));
    let mut stdin = daemon.stdin.take().expect("a piped stdin");
    std::io::Write::write_all(&mut stdin, b"leaked line\n").expect("write the daemon's stdin");
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );

    let out = run_subcommand_args(home, &["run", "lunchbox.asker"]);
    assert!(out.status.success(), "afk run:{}", text(&out.stderr));
    assert!(
        wait_for(&home.join("after"), BUDGET),
        "the run never went on"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("answer")).unwrap(),
        "true none\n"
    );
    place.wait_for_one_run("lunchbox.asker");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    drop(stdin);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    for (what, said) in [
        ("stdout", text(&out.stdout)),
        ("stderr", text(&out.stderr)),
        ("daemon.log", place.daemon_log()),
    ] {
        assert!(!said.contains("branch to review"), "{what}:\n{said}");
    }
    assert!(
        place.daemon_log().contains("lunchbox.asker"),
        "{}",
        place.daemon_log()
    );
}

#[test]
fn ctrl_c_while_reading_stops_the_script() {
    // A read waiting on a pipe nobody writes still ends on an interrupt, as any step does.
    let place = Place::new();
    let script = place.write(
        "wait.afk",
        "import \"std:io\"\n\nmain :: proc(args: list[str]) {\n  line := io.read_line(\"waiting: \")\n  $ echo never #{line ?? \"nil\"}\n}\n",
    );
    let mut child = place
        .command(place.files.path(), &[script.to_str().unwrap()], &[])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn the script");
    // Held open, never written, until the script has exited.
    let stdin = child.stdin.take().expect("a piped stdin");
    let mut stderr = child.stderr.take().expect("a piped stderr");
    let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let reader = {
        let said = std::sync::Arc::clone(&said);
        std::thread::spawn(move || {
            let mut chunk = [0; 512];
            while let Ok(n @ 1..) = std::io::Read::read(&mut stderr, &mut chunk) {
                said.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        })
    };
    let child = Daemon::new(child);
    let deadline = std::time::Instant::now() + BUDGET;
    while !text(&said.lock().unwrap()).contains("waiting: ") {
        assert!(
            std::time::Instant::now() < deadline,
            "the prompt never showed"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    signal_child(&child, libc::SIGINT);
    let out = wait_or_kill(child, BUDGET);
    drop(stdin);
    reader.join().expect("the stderr reader");
    let stderr = text(&said.lock().unwrap());
    assert_eq!(out.status.code(), Some(130), "stderr=\n{stderr}");
    assert!(stderr.contains("afk: interrupted"), "stderr=\n{stderr}");
    assert!(
        !text(&out.stdout).contains("never"),
        "{}",
        text(&out.stdout)
    );
}

/// The §14.11 `io.println` example, verbatim.
const PRINTS: &str = r#"import "std:int"; import "std:io"

main :: proc(args: list[str]) {
  io.println("reviewing #{int.to_str(len(args))} branches")
  for branch in args {
    io.println("- #{branch}")
  }
  io.eprintln("done")
}
"#;

#[test]
fn the_io_print_example_writes_stdout_and_stderr() {
    let place = Place::new();
    let script = place.write("review.afk", PRINTS);
    let out = place.run(&[script.to_str().unwrap(), "feature/x", "日本 語 ✓"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    assert_eq!(stdout, "reviewing 2 branches\n- feature/x\n- 日本 語 ✓\n");
    // No `$` line runs, so nothing narrates: stderr is the print alone.
    assert_eq!(stderr, "done\n");

    // Text that looks like shell is written as is, a `print` leaves the line open for a
    // `$` line's output, and `println()` alone is an empty line.
    let script = place.write(
        "verbatim.afk",
        "import \"std:io\"\n\nmain :: proc(args: list[str]) {\n  io.println(\"$HOME `id` 'q' * ; ls\")\n  io.print(\"a: \")\n  $ echo b\n  io.println(\"c\\n日本 ✓\")\n  io.println()\n  io.print(\"\")\n}\n",
    );
    let out = place.run(&[script.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "$HOME `id` 'q' * ; ls\na: b\nc\n日本 ✓\n\n"
    );
}

#[test]
fn re_matches_finds_and_replaces_in_a_script() {
    // The three calls over multi-line, wide text read from a file, and a pattern known only
    // when the script runs, its first argument, handed back as the call's error with the
    // message a literal one gets at load, while the script goes on.
    let place = Place::new();
    place.write(
        "log — 日本.txt",
        "feat(lang): PROJ-41 std:re — 日本 ✓\nfix(app): proj-7 and PROJ-12\n",
    );
    let script = place.write(
        "subjects.afk",
        r##"import "std:bool"; import "std:fs"; import "std:int"
import "std:io"
import "std:re"

main :: proc(args: list[str]) {
  log := ok(fs.read_file("log — 日本.txt")) ?? ""
  fix := ok(re.match(log, pattern="(?m)^fix\\(")) ?? false
  ids := ok(re.find_all(log, pattern="(?i)proj-(\\d+)")) ?? [ ]
  tidy := ok(re.replace(log, pattern="(?m)^(\\w+)\\(([^)]*)\\):", replacement="[$2] ${1}:")) ?? ""
  io.println("#{bool.to_str(fix)} #{int.to_str(len(ids))} #{ids[0] ?? ""} #{ids[2] ?? ""}")
  io.print(tidy)
  match re.match(log, pattern=args[0] ?? "") {
    Ok(hit) => io.println("#{bool.to_str(hit)}")
    Err(err) => io.println("Err: #{err.message}")
  }
  io.println("still running")
}
"##,
    );
    let out = place.run(&[script.to_str().unwrap(), "(日本"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "true 3 41 12\n\
         [lang] feat: PROJ-41 std:re — 日本 ✓\n\
         [app] fix: proj-7 and PROJ-12\n\
         Err: invalid pattern \"(日本\" at character 1: unclosed group\n\
         still running\n"
    );
}

#[test]
fn math_totals_and_rounds_through_a_script() {
    // Öre from the command line, parsed, totalled and shown in kronor, with the least and
    // greatest item and a power; with no öre the list is empty, and `math.min` of it fails
    // the run with its located reason, after the empty sum printed `0`.
    let place = Place::new();
    let script = place.write(
        "ledger — 日本.afk",
        r#"import "std:float"; import "std:int"
import "std:io"; import "std:list"
import "std:math"

main :: proc(args: list[str]) {
  mut oere: list[int] = []
  for arg in args {
    match int.from_str(arg) {
      Ok(n) => list.push(mut oere, n)
      Err(_) => fail("not öre: #{arg}")
    }
  }
  total := math.sum(oere)
  io.println("総計 ✓ #{int.to_str(total)} öre = #{float.to_str(math.round(float(total) / 100.0, places=2))} kr")
  io.println("cheapest #{int.to_str(math.min(oere))}, dearest #{int.to_str(math.max(oere))}")
  io.println("doubled ten times: #{float.to_str(math.pow(2.0, 10.0))}")
}
"#,
    );
    let script = script.to_str().unwrap();
    let out = place.run(&[script, "1250", "87", "3", "4999"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "総計 ✓ 6339 öre = 63.39 kr\ncheapest 3, dearest 4999\ndoubled ten times: 1024.0\n"
    );

    let out = place.run(&[script]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "総計 ✓ 0 öre = 0.0 kr\n");
    let reason = format!("afk: {script}:15: math.min: the list is empty");
    assert!(
        stderr.lines().any(|line| line == reason),
        "stderr=\n{stderr}"
    );
}

#[test]
fn an_empty_sum_at_load_prints_what_the_run_prints() {
    // Constants sum an empty `list[int]` and an empty `list[float]` at load, through a typed
    // local and a parameter, and `main` prints each beside the same call made in the run.
    let place = Place::new();
    let script = place.write(
        "totals — 日本.afk",
        r##"import "std:float"
import "std:int"
import "std:io"
import "std:math"

total :: proc() -> int {
  xs: list[int] = [ ]
  math.sum(xs)
}

added :: proc(costs: list[float]) -> float {
  math.sum(costs)
}

T :: total()
F :: added([ ])

main :: proc() {
  io.println("#{int.to_str(T)} #{int.to_str(total())}")
  io.println("#{float.to_str(F)} #{float.to_str(added([ ]))}")
}
"##,
    );
    let out = place.run(&[script.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "0 0\n0.0 0.0\n");
}

#[test]
fn http_calls_an_api_through_a_script() {
    // A script reads a JSON answer off a loopback API with `net.http_get`, posts a JSON body,
    // patches with a lower-case method, reads a 404 as a response, and gets a refused
    // connection as the call's error, the run going on past each.
    let server = loopback::Loopback::builder()
        .route(
            "GET",
            "/repos/%E6%97%A5%E6%9C%AC",
            200,
            "{\"name\":\"日本 ✓\",\"open\":3}",
        )
        .route("POST", "/comments", 201, "{\"id\":7}")
        .route("GET", "/missing", 404, "{\"message\":\"Not Found\"}")
        .start();
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind a port")
        .local_addr()
        .expect("its address")
        .port();
    let place = Place::new();
    let script = place.write(
        "api — 日本.afk",
        r##"import "std:int"
import "std:io"
import "std:json"
import "std:net"

Repo :: struct { name: str, open: int }

main :: proc(args: list[str]) {
  base := args[0] ?? ""
  match net.http_get("#{base}/repos/日本", headers={ accept: "application/json" }) {
    Ok(repo) => {
      found := ok(json.decode[Repo](repo.body)) ?? Repo{ name: "?", open: 0 }
      io.println("#{int.to_str(repo.status)} #{found.name} #{repo.headers["content-type"] ?? "?"}")
    }
    Err(err) => fail("GET: #{err.message}")
  }
  match net.http_post("#{base}/comments", "{\"body\": \"klart — 日本 ✓\"}") {
    Ok(sent) => io.println("#{int.to_str(sent.status)} #{sent.body}")
    Err(serr) => fail("POST: #{serr.message}")
  }
  patched := ok(net.http_request("patch", "#{base}/issues/7", body="{\"state\": \"closed\"}")) ?? fail("PATCH")
  io.println("#{int.to_str(patched.status)} #{patched.body}")
  gone := ok(net.http_get("#{base}/missing")) ?? fail("GET missing")
  io.println("#{int.to_str(gone.status)} #{gone.body}")
  match net.http_get(args[1] ?? "", timeout=5s) {
    Ok(refused) => io.println("#{int.to_str(refused.status)}")
    Err(rerr) => io.println("Err: #{rerr.message}")
  }
}
"##,
    );
    let script = script.to_str().unwrap();
    let refused = format!("http://127.0.0.1:{closed}/");
    let out = place.run_with_env(
        &[script, server.base_url(), &refused],
        &[("NO_PROXY", "127.0.0.1"), ("no_proxy", "127.0.0.1")],
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "200 日本 ✓ application/json\n\
         201 {\"id\":7}\n\
         200 []\n\
         404 {\"message\":\"Not Found\"}\n\
         Err: connection refused\n"
    );
    let seen: Vec<(String, String, String)> = server
        .captured()
        .into_iter()
        .map(|request| (request.method, request.target, request.body))
        .collect();
    let request = |method: &str, target: &str, body: &str| {
        (method.to_owned(), target.to_owned(), body.to_owned())
    };
    assert_eq!(
        seen,
        [
            request("GET", "/repos/%E6%97%A5%E6%9C%AC", ""),
            request("POST", "/comments", "{\"body\": \"klart — 日本 ✓\"}"),
            request("PATCH", "/issues/7", "{\"state\": \"closed\"}"),
            request("GET", "/missing", ""),
        ]
    );
}

#[test]
fn csv_totals_a_price_list_through_a_script() {
    // A price list exported with `;`, a byte order mark and `\r\n` rows, read off the disk,
    // decoded by its header, totalled and written back as a report; a file with a quote left
    // open is an error naming its line and column; and a separator from the command line that
    // is two characters fails the run with its located reason.
    let place = Place::new();
    let script = place.write(
        "priser — 日本.afk",
        r##"import "std:csv"
import "std:fs"
import "std:int"
import "std:io"; import "std:list"

main :: proc(args: list[str]) {
  text := ok(fs.read_file(args[0] ?? "")) ?? fail("cannot read #{args[0] ?? ""}")
  mut sep := ";"
  if len(args) > 1 { sep = args[1] ?? ";" }
  mut prices: list[map[str, str]] = [ ]
  match csv.decode(text, sep=sep) {
    Ok(rows) => prices = rows
    Err(bad) => {
      io.println("#{int.to_str(bad.line)}:#{int.to_str(bad.column)} #{bad.message}")
      return
    }
  }
  mut total := 0
  mut report := [ [ "vara", "öre" ] ]
  for row in prices {
    name := row["vara"] ?? ""
    match int.from_str(row["öre"] ?? "") {
      Ok(oere) => {
        total = total + oere
        list.push(mut report, [ name, int.to_str(oere) ])
      }
      Err(nan) => fail("#{name}: #{nan.message}")
    }
  }
  list.push(mut report, [ "totalt ✓", "#{int.to_str(total)}" ])
  io.print(csv.encode(report))
}
"##,
    );
    place.write(
        "priser — 日本.csv",
        "\u{feff}vara;öre;not\r\nkaffe — 日本;1250;\"a; b\"\r\n\"te; grönt\";87;\r\n\
         \"mjölk\"\"s\";1599;x\r\n",
    );
    place.write("trasig.csv", "vara;öre\r\nkaffe;\"12\r\n50\r\n");
    let script = script.to_str().unwrap();

    let out = place.run(&[script, "priser — 日本.csv"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "vara,öre\nkaffe — 日本,1250\nte; grönt,87\n\"mjölk\"\"s\",1599\ntotalt ✓,2936\n"
    );

    let out = place.run(&[script, "trasig.csv"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "2:7 line 2, column 7: a quoted field is not closed\n"
    );

    let out = place.run(&[script, "priser — 日本.csv", ";;"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(text(&out.stdout), "");
    let reason = format!(
        "afk: {script}:11: csv.decode: invalid separator \";;\": the separator is one \
         character other than a quote or a line break"
    );
    assert!(
        stderr.lines().any(|line| line == reason),
        "stderr=\n{stderr}"
    );
}

#[test]
fn json_decode_reads_rows_through_a_script() {
    // An API answer saved to a file is decoded whole into a list of its rows, unicode and
    // all, an optional field left out or `null` reading as nil; an answer whose row falls
    // short of the type is a `json.Error` naming where, which the script prints before it
    // fails the run.
    let place = Place::new();
    let script = place.write(
        "rader — 日本.afk",
        r##"import "std:fs"; import "std:int"
import "std:io"
import "std:json"
import "std:str"

Level :: enum { Low, High }

Row :: struct { name: str, level: Level, seats: int?, tags: map[str, int] }

main :: proc(args: list[str]) {
  text := ok(fs.read_file(args[0] ?? "")) ?? fail("cannot read #{args[0] ?? ""}")
  match json.decode[list[Row]](text) {
    Ok(rows) => {
      for row in rows {
        io.println("#{row.name} | #{str.from_enum(row.level)} | #{int.to_str(row.seats ?? 0)} | #{int.to_str(len(row.tags))}")
      }
    }
    Err(bad) => {
      io.println("path=#{bad.path} #{bad.message}")
      fail("#{args[0] ?? ""} is no list of rows")
    }
  }
}
"##,
    );
    place.write(
        "rader.json",
        "[\n  {\"name\": \"Kia Ceed — 日本 ✓\", \"level\": \"High\", \"seats\": 5, \
         \"tags\": {\"日本\": 1, \"a.b\": 2}},\n  {\"name\": \"VW \\\"ID.3\\\"\", \"level\": \
         \"Low\", \"seats\": null, \"tags\": {}},\n  {\"name\": \"Volvo\", \"level\": \"Low\", \
         \"tags\": {}}\n]\n",
    );
    place.write(
        "trasig.json",
        "[{\"name\": \"a\", \"level\": \"Low\", \"tags\": {}}, {\"name\": \"b\", \"level\": \
         \"Urgent\", \"tags\": {}}]",
    );
    let script = script.to_str().unwrap();

    let out = place.run(&[script, "rader.json"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "Kia Ceed — 日本 ✓ | High | 5 | 2\nVW \"ID.3\" | Low | 0 | 0\nVolvo | Low | 0 | 0\n"
    );

    let out = place.run(&[script, "trasig.json"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    assert_eq!(
        text(&out.stdout),
        "path=[1].level [1].level is \"Urgent\", not one of \"Low\", \"High\"\n"
    );
    assert!(
        stderr.contains("trasig.json is no list of rows"),
        "stderr=\n{stderr}"
    );
}

#[test]
fn json_decode_reads_its_type_from_brackets_or_the_local() {
    // The type a `json.decode` reads is in its brackets, a type word there being the type
    // beside a local of that name, or without brackets the type the local it goes to
    // through `??` declares; `afk validate` finds the file valid and the run decodes both.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:int"; import "std:json"
import "std:io"

main :: proc() {
  list := [ "夜間", "Zoë 🦀" ]
  raw := "[\"a\", \"b\"]"
  got := ok(json.decode[list[str]](raw)) ?? [ ]
  also: list[str] = ok(json.decode(raw)) ?? [ ]
  io.println("#{int.to_str(len(got))} #{int.to_str(len(also))} #{list[0] ?? ""}")
}
"##,
    );
    let script = script.to_str().unwrap();

    let out = place.run(&["validate", script]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("valid"), "{report}");
    assert!(!report.contains("warning"), "{report}");

    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "2 2 夜間\n");
}

#[test]
fn a_generic_proc_decodes_json_as_the_type_its_call_gives() {
    // reference §6.7: a proc with type parameters is built once per list of types its uses give
    // it, so `json.decode[T]` inside `parse` reads the text as the `list[int]` the local gives
    // `T`; `afk validate` finds the file valid and the run prints what both procs gave.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:int"; import "std:io"
import "std:json"

first[T] :: proc(xs: list[T]) -> T? {
  for x in xs {
    return x
  }
  return nil
}

parse[T] :: proc(text: str) -> result[T, json.Error] {
  return json.decode[T](text)
}

main :: proc() {
  name := first([ "夜間", "Zoë" ]) ?? "-"
  nums: list[int] = ok(parse("[1, 2, 3]")) ?? [ ]
  io.println("#{name} #{int.to_str(len(nums))} #{int.to_str(first[int](nums) ?? 0)}")
}
"##,
    );
    let script = script.to_str().unwrap();

    let out = place.run(&["validate", script]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");

    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "夜間 3 1\n");
}

#[test]
fn a_generic_struct_holds_any_type_through_a_script() {
    // reference §2.5: a struct takes type parameters in brackets on its name; a literal reads
    // them from its fields or from the local it goes to, and a generic proc takes one, so
    // `afk validate` finds the file valid and the run prints what each box holds.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:int"; import "std:io"

Box[T] :: struct { value: T, seen: list[T] }

unbox[T] :: proc(b: Box[T]) -> T {
  return b.value
}

main :: proc() {
  name := Box{ value: "夜間", seen: [ "a", "b" ] }
  nums: Box[int] = Box{ value: 3, seen: [ ] }
  io.println("#{unbox(name)} #{int.to_str(len(name.seen))} #{int.to_str(unbox(nums))}")
}
"##,
    );
    let script = script.to_str().unwrap();

    let out = place.run(&["validate", script]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");

    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "夜間 2 3\n");
}

#[test]
fn a_type_alias_with_type_parameters_through_a_script() {
    // reference §2.14: an alias takes type parameters on its name, `Slot[str]` is `Box[str]`,
    // an alias with none fills in a generic struct's types, `Ints`, and one fills in one of
    // `result`'s, so `afk validate` finds the file valid and the run prints each value.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:int"; import "std:io"
import "std:json"

Box[T] :: struct { value: T, seen: list[T] }

Slot[T]   :: Box[T]
Ints      :: Box[int]
Parsed[T] :: result[T, json.Error]

main :: proc() {
  n: Ints = Ints{ value: 3, seen: [ ] }
  s: Slot[str] = Slot{ value: "夜間", seen: [ ] }
  m: Parsed[list[int]] = json.decode[list[int]]("[1, 2]")
  io.println("#{int.to_str(n.value)} #{s.value} #{int.to_str(len(ok(m) ?? [ ]))}")
}
"##,
    );
    let script = script.to_str().unwrap();

    let out = place.run(&["validate", script]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");

    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "3 夜間 2\n");
}

#[test]
fn a_type_alias_with_type_parameters_is_read_at_load() {
    // reference §2.14 at load (§5.2): constants built through an alias of a struct, with type
    // parameters or none, a proc run at load that builds one, a struct constant whose fields
    // are typed through aliases with type parameters, so a lone item is a list and a bare
    // word a member, and math.sum's zero of an empty list typed so.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:bool"; import "std:float"; import "std:int"; import "std:io"
import "std:math"

Box[T] :: struct { value: T, seen: list[T] }

Job :: struct { name: str }

Stage :: enum { Canary, Full }

Slot[T]  :: Box[T]
Ints     :: Box[int]
Odd[T]   :: Job
Many[T]  :: list[T]
Outer[U] :: Many[U]

Target :: struct {
  hosts: Many[str],
  stages: Outer[Stage],
}

STAGING :: Target {
  hosts "夜間.example.com"
  stages Canary
}

FIRST  :: Slot{ value: 1, seen: [ ] }
TWO    :: Ints{ value: 2, seen: [ ] }
WORKER :: Odd{ name: "Zoë" }
LIST   :: [ Slot{ value: 3, seen: [ 4 ] } ]

make :: proc() -> Slot[int] {
  Slot{ value: 7, seen: [ ] }
}

total :: proc(xs: Outer[float]) -> float {
  math.sum(xs)
}

MADE    :: make()
NOTHING :: total([ ])

main :: proc() {
  io.println("#{int.to_str(FIRST.value)} #{int.to_str(TWO.value)} #{WORKER.name} #{int.to_str((LIST[0] ?? fail("no item")).seen[0] ?? 0)} #{int.to_str(MADE.value)} #{float.to_str(NOTHING)}")
  for host in STAGING.hosts {
    io.println("#{host} #{int.to_str(len(STAGING.stages))} #{bool.to_str(STAGING.stages[0] == Canary)}")
  }
}
"##,
    );
    let script = script.to_str().unwrap();

    let out = place.run(&["validate", script]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");

    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "1 2 Zoë 4 7 0.0\n夜間.example.com 1 true\n"
    );
}

#[test]
fn a_literal_through_an_alias_of_its_type_parameter_is_built_at_load() {
    // reference §2.14 at load: a literal whose alias is its own type parameter, `Id[T] :: T`,
    // or a chain of such aliases, builds the struct written in its brackets, as a constant,
    // with a field left to its default, and as the result of a proc run at load.
    let place = Place::new();
    let script = place.write(
        "s.afk",
        r##"import "std:int"; import "std:io"

Job :: struct { name: str, seats: int = 1 }

Id[T]  :: T
Id2[T] :: Id[T]

FROM_ID  :: Id[Job]{ name: "konst" }
FROM_ID2 :: Id2[Job]{ name: "夜間 ✓", seats: 3 }

make_id :: proc() -> Job {
  Id2[Job]{ name: "Zoë", seats: 4 }
}

MADE_ID :: make_id()

main :: proc() {
  io.println("#{FROM_ID.name} #{int.to_str(FROM_ID.seats)} #{FROM_ID2.name} #{int.to_str(FROM_ID2.seats)} #{MADE_ID.name} #{int.to_str(MADE_ID.seats)}")
}
"##,
    );
    let script = script.to_str().unwrap();

    let out = place.run(&["validate", script]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(report.contains("s.afk: valid"), "{report}");

    let out = place.run(&[script]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "konst 1 夜間 ✓ 3 Zoë 4\n");
}

#[test]
fn json_encode_writes_rows_through_a_script() {
    // Rows decoded from an API answer saved to a file are changed and written back as JSON
    // text, compact and indented: fields in declaration order, map keys byte-wise, a nil
    // optional as null, a whole float with its fraction, unicode kept and quotes escaped.
    // The compact text decodes back to the same rows.
    let place = Place::new();
    let script = place.write(
        "skriv — 日本.afk",
        r##"import "std:bool"; import "std:fs"
import "std:io"
import "std:json"; import "std:list"

Level :: enum { Low, High }

Row :: struct { name: str, level: Level, seats: int?, tags: map[str, int], price: float }

main :: proc(args: list[str]) {
  text := ok(fs.read_file(args[0] ?? "")) ?? fail("cannot read #{args[0] ?? ""}")
  mut rows: list[Row] = [ ]
  match json.decode[list[Row]](text) {
    Ok(decoded) => rows = decoded
    Err(bad) => fail("#{bad.path}: #{bad.message}")
  }
  mut raised: list[Row] = [ ]
  for row in rows {
    mut copy := row
    copy.price = row.price * 2.0
    list.push(mut raised, copy)
  }
  io.println(json.encode(raised))
  io.println(json.encode(raised[0] ?? fail("no rows"), indent=true))
  back := ok(json.decode[list[Row]](json.encode(raised))) ?? [ ]
  io.println("#{bool.to_str(back == raised)}")
}
"##,
    );
    place.write(
        "rader.json",
        "[\n  {\"tags\": {\"日本\": 1, \"B\": 2, \"a.b\": 3}, \"price\": 345, \"name\": \
         \"Kia Ceed — 日本 ✓\", \"level\": \"High\", \"seats\": 5},\n  {\"name\": \"VW \
         \\\"ID.3\\\"\\ttab\", \"level\": \"Low\", \"seats\": null, \"tags\": {}, \"price\": \
         0.05}\n]\n",
    );
    let script = script.to_str().unwrap();

    let out = place.run(&[script, "rader.json"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "[{\"name\":\"Kia Ceed — 日本 ✓\",\"level\":\"High\",\"seats\":5,\"tags\":{\"B\":2,\
         \"a.b\":3,\"日本\":1},\"price\":690.0},{\"name\":\"VW \\\"ID.3\\\"\\ttab\",\"level\":\
         \"Low\",\"seats\":null,\"tags\":{},\"price\":0.1}]\n\
         {\n  \"name\": \"Kia Ceed — 日本 ✓\",\n  \"level\": \"High\",\n  \"seats\": 5,\n  \
         \"tags\": {\n    \"B\": 2,\n    \"a.b\": 3,\n    \"日本\": 1\n  },\n  \"price\": 690.0\n}\n\
         true\n"
    );
}

/// The lines of `stdout` a script marked as its own with `» `, the marker dropped: a captured
/// git call's output streams to the same stdout, as a captured `sh`'s does.
fn marked(stdout: &[u8]) -> Vec<String> {
    text(stdout)
        .lines()
        .filter_map(|line| line.strip_prefix("» "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn git_calls_build_commit_and_push_through_a_script() {
    // Against a real bare upstream: a clone, then a second one into the same dir refused with
    // git's message; then, inside the clone, a build with no `$ git`. It reads the branch and a
    // clean tree, writes files whose names hold wide glyphs, a quote and a line break, adds and
    // commits them, reads the commit and the paths it changed, each as it was named, pushes,
    // finds nothing to commit, rebases onto a branch, has a conflicting rebase aborted,
    // detaches and comes back, resets hard, and reads a revision that is not there.
    let place = Place::new();
    let up = place.files.path().join("up — 日本.git");
    git_in(
        place.files.path(),
        &["init", "-q", "--bare", "-b", "main", up.to_str().unwrap()],
    );
    let seed = place.files.path().join("seed");
    git_in(
        place.files.path(),
        &["clone", "-q", up.to_str().unwrap(), "seed"],
    );
    std::fs::write(seed.join("README.md"), "# afkd\n").unwrap();
    git_in(&seed, &["add", "README.md"]);
    git_in(&seed, &["commit", "-q", "-m", "init"]);
    git_in(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git_in(&seed, &["checkout", "-q", "-b", "feat/日本"]);
    std::fs::write(seed.join("feat — 日本.md"), "機能\n").unwrap();
    git_in(&seed, &["add", "."]);
    git_in(&seed, &["commit", "-q", "-m", "feat: 日本"]);
    git_in(&seed, &["push", "-q", "origin", "feat/日本"]);
    git_in(&seed, &["checkout", "-q", "-b", "conflict", "main"]);
    std::fs::write(seed.join("notes — メモ.md"), "another text\n").unwrap();
    git_in(&seed, &["add", "."]);
    git_in(&seed, &["commit", "-q", "-m", "conflict"]);
    git_in(&seed, &["push", "-q", "origin", "conflict"]);
    let feat = git_in(&up, &["rev-parse", "feat/日本"]).trim().to_owned();

    let clone = place.write(
        "clone — 日本.afk",
        r#"import "std:bool"
import "std:git"
import "std:io"

// Whether a git write worked.
worked :: proc(r: result[nil, git.Error]) -> bool {
  match r {
    Ok() => true
    Err(_) => false
  }
}

main :: proc(args: list[str]) {
  first := git.clone(args[0] ?? "", "work — 日本")
  io.println("» first #{bool.to_str(worked(first))}")
  match git.clone(args[0] ?? "", "work — 日本") {
    Ok() => { }
    Err(again) => io.println("» again #{again.message}")
  }
}
"#,
    );
    let out = place.run(&[clone.to_str().unwrap(), up.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let lines = marked(&out.stdout);
    assert_eq!(lines[0], "first true", "stdout=\n{}", text(&out.stdout));
    assert!(
        lines[1].starts_with("again exit status 128: fatal: ") && lines[1].contains("work — 日本"),
        "stdout=\n{}",
        text(&out.stdout)
    );
    assert_eq!(lines.len(), 2, "stdout=\n{}", text(&out.stdout));

    let work = place.files.path().join("work — 日本");
    git_in(&work, &["config", "user.name", "t"]);
    git_in(&work, &["config", "user.email", "t@t.example"]);
    let build = place.write(
        "build — 日本.afk",
        r#"import "std:bool"
import "std:fs"
import "std:git"
import "std:io"
import "std:re"

// Whether a git write worked.
worked :: proc(r: result[nil, git.Error]) -> bool {
  match r {
    Ok() => true
    Err(_) => false
  }
}

main :: proc(args: list[str]) {
  on := ok(git.current_branch())
  clean := ok(git.is_clean()) ?? false
  io.println("» on #{on ?? "detached"} #{bool.to_str(clean)}")
  for name in [ "notes — メモ.md", "it's \"quoted\".md", "two\nlines.md" ] {
    match fs.write_file(name, "日本 ✓\n") {
      Ok() => { }
      Err(wrote) => fail(wrote.message)
    }
  }
  dirty := ok(git.is_clean()) ?? true
  staged := git.add([ "." ])
  done := git.commit("docs: 日本 ✓\n\nit's \"quoted\"")
  io.println("» commit #{bool.to_str(dirty)} #{bool.to_str(worked(staged))} #{bool.to_str(worked(done))}")
  sha := ok(git.rev_parse("HEAD")) ?? "?"
  io.println("» sha #{sha}")
  files := ok(git.changed_files("HEAD~1")) ?? [ ]
  for f in files {
    shown := ok(re.replace(f, pattern="\n", replacement="⏎")) ?? f
    io.println("» file <#{shown}>")
  }
  pushed := git.push("origin", "HEAD:refs/heads/main")
  io.println("» pushed #{bool.to_str(worked(pushed))}")
  match git.commit("again") {
    Ok() => { }
    Err(nothing) => io.println("» nothing #{nothing.message}")
  }
  rebased := git.rebase("origin/feat/日本")
  io.println("» rebased #{bool.to_str(worked(rebased))}")
  stopped := git.rebase("origin/conflict")
  after := ok(git.is_clean()) ?? false
  still := ok(git.current_branch())
  if !worked(stopped) { io.println("» stopped #{bool.to_str(after)} #{still ?? "detached"}") }
  moved := git.checkout("HEAD~1")
  match git.current_branch() {
    Ok(detached) => io.println("» detached #{bool.to_str(worked(moved))} #{detached ?? "nil"}")
    Err(err) => io.println("» detached #{bool.to_str(worked(moved))} #{err.message}")
  }
  back := git.checkout("main")
  reset := git.reset("HEAD~1", hard=true)
  parent := ok(git.rev_parse("HEAD")) ?? "?"
  io.println("» reset #{bool.to_str(worked(back))} #{bool.to_str(worked(reset))} #{parent}")
  match git.rev_parse("nope") {
    Ok(none) => io.println("» nope #{none}")
    Err(bad) => io.println("» nope #{bad.message}")
  }
}
"#,
    );
    let out = place
        .command(&work, &[build.to_str().unwrap()], &[])
        .output()
        .expect("run the build script");
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let lines = marked(&out.stdout);
    let pushed = git_in(&up, &["rev-parse", "main"]).trim().to_owned();
    let nothing = lines
        .iter()
        .position(|line| line.starts_with("nothing "))
        .unwrap_or_else(|| panic!("no nothing line in\n{stdout}"));
    assert_eq!(
        lines[..nothing],
        [
            "on main true".to_owned(),
            "commit false true true".to_owned(),
            format!("sha {pushed}"),
            "file <it's \"quoted\".md>".to_owned(),
            "file <notes — メモ.md>".to_owned(),
            "file <two⏎lines.md>".to_owned(),
            "pushed true".to_owned(),
        ],
        "stdout=\n{stdout}"
    );
    assert!(
        lines[nothing].starts_with("nothing exit status 1: On branch main")
            && stdout.contains("nothing to commit, working tree clean\n"),
        "stdout=\n{stdout}"
    );
    let rest: Vec<&str> = lines[nothing + 1..].iter().map(String::as_str).collect();
    assert_eq!(
        rest[..4],
        [
            "rebased true",
            "stopped true main",
            "detached true nil",
            &format!("reset true true {feat}"),
        ],
        "stdout=\n{stdout}"
    );
    assert!(
        rest[4].starts_with("nope exit status 128: fatal: "),
        "stdout=\n{stdout}"
    );
    assert_eq!(rest.len(), 5, "stdout=\n{stdout}");
    // The aborted rebase left none in progress, and the hard reset left the tree clean.
    assert!(!work.join(".git/rebase-merge").exists());
    assert_eq!(git_in(&work, &["status", "--porcelain"]), "");
    assert_eq!(
        git_in(&work, &["symbolic-ref", "HEAD"]),
        "refs/heads/main\n"
    );
}

#[test]
fn git_rebase_leaves_a_rebase_already_in_progress_alone() {
    // In a linked worktree under a dir with a space and wide glyphs, where a rebase's state is
    // an absolute path: a conflicting rebase the call starts is aborted; one a `sh` started
    // and left stopped, its conflict resolved and staged, is refused by git and left in
    // progress, for each of git's two backends.
    let place = Place::new();
    let repo = place.files.path().join("repo — 日本");
    std::fs::create_dir(&repo).unwrap();
    git_in(&repo, &["init", "-q", "-b", "main"]);
    git_in(&repo, &["config", "user.name", "t"]);
    git_in(&repo, &["config", "user.email", "t@t.example"]);
    let notes = "notes — メモ.md";
    std::fs::write(repo.join(notes), "base\n").unwrap();
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "-q", "-m", "base"]);
    git_in(&repo, &["checkout", "-q", "-b", "topic"]);
    std::fs::write(repo.join(notes), "topic ✓\n").unwrap();
    git_in(&repo, &["commit", "-q", "-am", "topic"]);
    git_in(&repo, &["checkout", "-q", "main"]);
    std::fs::write(repo.join(notes), "main\n").unwrap();
    git_in(&repo, &["commit", "-q", "-am", "main"]);
    let wt = place.files.path().join("wt — 日本");
    git_in(
        &repo,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "topic"],
    );
    let state = |backend: &str| {
        let path = git_in(&wt, &["rev-parse", "--git-path", backend]);
        PathBuf::from(path.trim_end_matches('\n'))
    };
    assert!(state("rebase-merge").is_absolute());

    let fresh = place.write(
        "fresh — 日本.afk",
        r#"import "std:bool"
import "std:git"
import "std:io"

main :: proc(args: list[str]) {
  stopped := git.rebase("main")
  clean := ok(git.is_clean()) ?? false
  on := ok(git.current_branch())
  match stopped {
    Ok() => { }
    Err(_) => io.println("» stopped #{bool.to_str(clean)} #{on ?? "detached"}")
  }
}
"#,
    );
    let out = place
        .command(&wt, &[fresh.to_str().unwrap()], &[])
        .output()
        .expect("run the fresh script");
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        marked(&out.stdout),
        ["stopped true topic"],
        "stdout=\n{stdout}"
    );
    assert_eq!(
        std::fs::read_to_string(wt.join(notes)).unwrap(),
        "topic ✓\n"
    );
    assert!(!state("rebase-merge").exists() && !state("rebase-apply").exists());
    assert_eq!(git_in(&wt, &["status", "--porcelain"]), "");

    let stop = place.write(
        "stop — 日本.afk",
        r#"import "std:bool"
import "std:fs"
import "std:git"
import "std:int"
import "std:io"

main :: proc(args: list[str]) {
  stopped := match exec([ "git", "rebase", args[0] ?? "", "main" ]) {
    Ok(_) => 0
    Err(e) => e.code
  }
  match fs.write_file("notes — メモ.md", "resolved — 日本 ✓\n") {
    Ok() => { }
    Err(wrote) => fail(wrote.message)
  }
  staged := match git.add([ "notes — メモ.md" ]) {
    Ok() => true
    Err(_) => false
  }
  match git.rebase("main") {
    Ok() => { }
    Err(again) => io.println("» again #{int.to_str(stopped)} #{bool.to_str(staged)} #{again.message}")
  }
}
"#,
    );
    for (flag, backend) in [("--merge", "rebase-merge"), ("--apply", "rebase-apply")] {
        let out = place
            .command(&wt, &[stop.to_str().unwrap(), flag], &[])
            .output()
            .expect("run the stop script");
        let stdout = text(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
        let lines = marked(&out.stdout);
        assert_eq!(lines.len(), 1, "{flag}: stdout=\n{stdout}");
        assert!(
            lines[0].starts_with("again 1 true exit status 128: fatal: ")
                && stdout.contains(&format!("already a {backend} directory")),
            "{flag}: stdout=\n{stdout}"
        );
        // The rebase is still in progress, its staged resolution as the script left it.
        assert!(state(backend).exists(), "{flag}: no {backend}");
        assert_eq!(
            std::fs::read_to_string(wt.join(notes)).unwrap(),
            "resolved — 日本 ✓\n",
            "{flag}"
        );
        assert_eq!(git_in(&wt, &["ls-files", "--unmerged"]), "", "{flag}");
        assert_eq!(
            git_in(
                &wt,
                &[
                    "-c",
                    "core.quotePath=false",
                    "diff",
                    "--cached",
                    "--name-only"
                ]
            ),
            format!("{notes}\n"),
            "{flag}"
        );
        git_in(&wt, &["rebase", "--abort"]);
        assert_eq!(git_in(&wt, &["symbolic-ref", "HEAD"]), "refs/heads/topic\n");
    }
}

/// Everything `dir`'s repository holds that a git call can change: its refs with their
/// commits, `HEAD`, its worktrees and its status, untracked files included.
fn repo_state(dir: &Path) -> String {
    let refs = git_in(dir, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let head = git_in(dir, &["symbolic-ref", "HEAD"]);
    let sha = git_in(dir, &["rev-parse", "HEAD"]);
    let worktrees = git_in(dir, &["worktree", "list", "--porcelain"]);
    let status = git_in(dir, &["status", "--porcelain", "--untracked-files=all"]);
    format!("{refs}{head}{sha}{worktrees}{status}")
}

/// Makes `dir` a repository whose `main` holds one commit, of a `README.md`.
fn committed_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mk the repository's dir");
    git_in(dir, &["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), "ここ ✓\n").expect("write the README");
    git_in(dir, &["add", "."]);
    git_in(dir, &["commit", "-q", "-m", "init"]);
}

/// Starts a rebase onto `onto` in `dir` that stops on a conflict, as a `$ git rebase` would.
fn stopped_rebase(dir: &Path, onto: &str) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "rebase", onto])
        .output()
        .expect("run git rebase");
    assert!(
        !out.status.success(),
        "the rebase was to stop on its conflict"
    );
}

#[test]
fn git_calls_act_on_the_checkout_repo_names() {
    // From one checkout, `here`, a script reads and writes another, `there`, beside it by a
    // relative path with a space, a quote and wide glyphs, and by its absolute path: each
    // answer is `there`'s, and `here` is left exactly as it was. Then a rebase `there` has in
    // progress is found through `repo` and left alone.
    let place = Place::new();
    let root = place.files.path();
    let up = root.join("up — 日本.git");
    git_in(
        root,
        &["init", "-q", "--bare", "-b", "main", up.to_str().unwrap()],
    );
    git_in(root, &["clone", "-q", up.to_str().unwrap(), "seed"]);
    let seed = root.join("seed");
    std::fs::write(seed.join("README.md"), "# plugins\n").unwrap();
    git_in(&seed, &["add", "."]);
    git_in(&seed, &["commit", "-q", "-m", "init"]);
    git_in(&seed, &["push", "-q", "origin", "HEAD:refs/heads/main"]);
    git_in(&seed, &["checkout", "-q", "-b", "feat/日本"]);
    std::fs::write(seed.join("feat — 日本.md"), "機能\n").unwrap();
    git_in(&seed, &["add", "."]);
    git_in(&seed, &["commit", "-q", "-m", "feat: 日本"]);
    git_in(&seed, &["push", "-q", "origin", "feat/日本"]);
    git_in(&seed, &["checkout", "-q", "-b", "conflict", "main"]);
    std::fs::write(seed.join("notes — メモ.md"), "another text\n").unwrap();
    git_in(&seed, &["add", "."]);
    git_in(&seed, &["commit", "-q", "-m", "conflict"]);
    git_in(&seed, &["push", "-q", "origin", "conflict"]);
    let feat = git_in(&up, &["rev-parse", "feat/日本"]).trim().to_owned();
    let conflict = git_in(&up, &["rev-parse", "conflict"]).trim().to_owned();

    // `there` is on feat/日本, has fetched only that branch, and holds an untracked file.
    let there = root.join("there — 日本 it's");
    git_in(
        root,
        &[
            "clone",
            "-q",
            "--single-branch",
            "--branch",
            "feat/日本",
            up.to_str().unwrap(),
            there.to_str().unwrap(),
        ],
    );
    git_in(&there, &["config", "user.name", "t"]);
    git_in(&there, &["config", "user.email", "t@t.example"]);
    git_in(
        &there,
        &["fetch", "-q", "origin", "main:refs/remotes/origin/main"],
    );
    std::fs::write(there.join("notes — メモ.md"), "日本 ✓\n").unwrap();

    // `here` is a checkout of its own on main, clean, with no remote.
    let here = root.join("here");
    std::fs::create_dir(&here).unwrap();
    git_in(&here, &["init", "-q", "-b", "main"]);
    std::fs::write(here.join("here.md"), "here\n").unwrap();
    git_in(&here, &["add", "."]);
    git_in(&here, &["commit", "-q", "-m", "here"]);
    let before = repo_state(&here);

    let script = place.write(
        "beside.afk",
        r#"import "std:bool"
import "std:git"
import "std:io"

// Whether a git write worked, or git's message.
how :: proc(r: result[nil, git.Error]) -> str {
  match r {
    Ok() => "ok"
    Err(e) => e.message
  }
}

main :: proc(args: list[str]) {
  there := args[0] ?? ""
  abs := args[1] ?? ""
  fetched := match git.fetch("origin", "conflict", repo=there) {
    Ok(_) => "ok"
    Err(e) => e.message
  }
  io.println("» fetch #{fetched} #{ok(git.rev_parse("FETCH_HEAD", repo=there)) ?? "?"}")
  on := ok(git.current_branch(repo=there))
  clean := ok(git.is_clean(repo=there)) ?? true
  sha := ok(git.rev_parse("HEAD", repo=abs)) ?? "?"
  merged := ok(git.is_merged("origin/main", into="HEAD", repo=there)) ?? false
  io.println("» read #{on ?? "detached"} #{bool.to_str(clean)} #{sha} #{bool.to_str(merged)}")
  for f in ok(git.changed_files("origin/main", repo=there)) ?? [ ] {
    io.println("» file #{f}")
  }
  staged := how(git.add([ "notes — メモ.md" ], repo=there))
  committed := how(git.commit("docs: メモ ✓", repo=there))
  pushed := how(git.push("origin", "HEAD:refs/heads/feat/日本", repo=abs))
  after := ok(git.is_clean(repo=there)) ?? false
  io.println("» write #{staged} #{committed} #{pushed} #{bool.to_str(after)}")
  stopped := git.rebase("FETCH_HEAD", repo=there)
  if how(stopped) != "ok" {
    io.println("» stopped #{ok(git.current_branch(repo=there)) ?? "detached"} #{bool.to_str(ok(git.is_clean(repo=there)) ?? false)}")
  }
  moved := how(git.checkout("HEAD~1", repo=there))
  detached := ok(git.current_branch(repo=there))
  back := how(git.checkout("feat/日本", repo=there))
  reset := how(git.reset("HEAD~1", hard=true, repo=abs))
  io.println("» moved #{moved} #{detached ?? "nil"} #{back} #{reset} #{ok(git.rev_parse("HEAD", repo=there)) ?? "?"}")
}
"#,
    );
    let out = place
        .command(
            &here,
            &[
                script.to_str().unwrap(),
                "../there — 日本 it's",
                there.to_str().unwrap(),
            ],
            &[],
        )
        .output()
        .expect("run the script");
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let pushed = git_in(&up, &["rev-parse", "feat/日本"]).trim().to_owned();
    assert_ne!(pushed, feat, "the commit reached there's upstream");
    assert_eq!(
        marked(&out.stdout),
        [
            format!("fetch ok {conflict}"),
            format!("read feat/日本 false {feat} true"),
            "file feat — 日本.md".to_owned(),
            "write ok ok ok true".to_owned(),
            "stopped feat/日本 true".to_owned(),
            format!("moved ok nil ok ok {feat}"),
        ],
        "stdout=\n{stdout}"
    );
    assert_eq!(repo_state(&here), before, "here is left as it was");
    assert!(!here.join(".afkd/worktrees").exists());

    // A rebase `there` has in progress is git's to refuse, and is left as it is.
    git_in(&there, &["reset", "-q", "--hard", &pushed]);
    stopped_rebase(&there, &conflict);
    let merge = there.join(".git/rebase-merge");
    assert!(merge.is_dir(), "the rebase is in progress");
    let again = place.write(
        "again.afk",
        r#"import "std:git"
import "std:io"

main :: proc(args: list[str]) {
  match git.rebase("origin/main", repo=args[0] ?? "") {
    Ok() => io.println("» rebased")
    Err(e) => io.println("» refused #{e.message}")
  }
}
"#,
    );
    let out = place
        .command(
            &here,
            &[again.to_str().unwrap(), "../there — 日本 it's"],
            &[],
        )
        .output()
        .expect("run the rebase script");
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let lines = marked(&out.stdout);
    assert_eq!(lines.len(), 1, "stdout=\n{stdout}");
    assert!(
        lines[0].starts_with("refused exit status 128: fatal: ")
            && stdout.contains("already a rebase-merge directory"),
        "stdout=\n{stdout}"
    );
    assert!(merge.is_dir(), "the rebase in progress is left alone");
    git_in(&there, &["rebase", "--abort"]);
    assert_eq!(repo_state(&here), before, "here is left as it was");
}

#[test]
fn git_worktree_cuts_and_removes_a_worktree_of_the_checkout_repo_names() {
    // From `here`, a script cuts a worktree of its own and, inside it, one of `there` by its
    // absolute path; then one of `there` by a relative path, as a value. Each of `there` sits
    // under there's `.afkd/worktrees/` on the run's branch in there, holds there's files, and is
    // gone with its branch after its block, while `here` holds only its own worktree.
    let place = Place::new();
    let root = place.files.path();
    let here = root.join("here");
    let there = root.join("there — 日本 it's");
    for (dir, file) in [(&here, "here.md"), (&there, "there — 日本.md")] {
        std::fs::create_dir(dir).unwrap();
        git_in(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join(file), "そこ ✓\n").unwrap();
        git_in(dir, &["add", "."]);
        git_in(dir, &["commit", "-q", "-m", "init"]);
    }
    let here_before = repo_state(&here);
    let there_before = repo_state(&there);
    let out_dir = root.join("out");
    std::fs::create_dir(&out_dir).unwrap();

    let script = place.write(
        "beside.afk",
        r#"import "std:fs"
import "std:git"
import "std:io"

main :: proc(args: list[str]) {
  there := args[0] ?? ""
  here := args[1] ?? ""
  out := args[2] ?? ""
  with git.worktree("HEAD") {
    $ pwd > #{out}/outer-pwd
    with git.worktree("main", repo=there) {
      $ pwd > #{out}/inner-pwd
      io.println("» branch #{ok(git.current_branch()) ?? "detached"}")
      io.println("» file #{ok(fs.read_file("there — 日本.md")) ?? "missing"}")
      $ git -C #{here} worktree list --porcelain > #{out}/here-worktrees
      $ git -C #{there} worktree list --porcelain > #{out}/there-worktrees
    }
  }
  read := with git.worktree("main", repo=args[3] ?? "") {
    $ git -C #{here} worktree list --porcelain > #{out}/here-worktrees-plain
    ok(fs.read_file("there — 日本.md")) ?? "missing"
  }
  io.println("» relative #{read}")
}
"#,
    );
    let out = place
        .command(
            &here,
            &[
                script.to_str().unwrap(),
                there.to_str().unwrap(),
                here.to_str().unwrap(),
                out_dir.to_str().unwrap(),
                "../there — 日本 it's",
            ],
            &[],
        )
        .output()
        .expect("run the script");
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let read = |name: &str| std::fs::read_to_string(out_dir.join(name)).unwrap();
    let inner = PathBuf::from(read("inner-pwd").trim_end());
    let token = inner.file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(
        inner,
        there.join(".afkd/worktrees/beside").join(&token),
        "the inner worktree is there's"
    );
    let outer = PathBuf::from(read("outer-pwd").trim_end());
    assert_eq!(outer, here.join(".afkd/worktrees/beside").join(&token));
    let branch = format!("afkd/run/beside/{token}");
    assert_eq!(
        marked(&out.stdout),
        [
            format!("branch {branch}"),
            "file そこ ✓".to_owned(),
            "relative そこ ✓".to_owned(),
        ],
        "stdout=\n{stdout}"
    );
    let worktrees = |listing: &str| {
        listing
            .lines()
            .filter_map(|line| line.strip_prefix("worktree "))
            .map(PathBuf::from)
            .collect::<Vec<_>>()
    };
    assert_eq!(worktrees(&read("here-worktrees")), [here.clone(), outer]);
    assert_eq!(worktrees(&read("there-worktrees")), [there.clone(), inner]);
    assert_eq!(worktrees(&read("here-worktrees-plain")), [here.as_path()]);
    assert_eq!(
        repo_state(&there),
        there_before,
        "there's worktree and branch are gone"
    );
    assert_eq!(repo_state(&here), here_before, "here is left as it was");
}

#[test]
fn a_repo_that_is_no_checkout_gives_gits_own_error() {
    // `repo` naming a plain dir or one that is not there: a read and a write give git's own
    // message, `fetch` a process error, and a worktree fails the run at its `with`. Nothing is
    // made in either dir.
    let place = Place::new();
    let plain = place.files.path().join("plain — 日本");
    std::fs::create_dir(&plain).unwrap();
    let gone = place.files.path().join("gone — 日本");
    let script = place.write(
        "nowhere.afk",
        r#"import "std:git"
import "std:int"
import "std:io"

main :: proc(args: list[str]) {
  for dir in args {
    match git.rev_parse("HEAD", repo=dir) {
      Ok(sha) => io.println("» read #{sha}")
      Err(e) => io.println("» read #{e.message}")
    }
    match git.commit("docs: ✓", repo=dir) {
      Ok() => io.println("» write ok")
      Err(e) => io.println("» write #{e.message}")
    }
    match git.fetch("origin", "main", repo=dir) {
      Ok(_) => io.println("» fetch ok")
      Err(e) => io.println("» fetch #{int.to_str(e.code)}")
    }
  }
}
"#,
    );
    let out = place.run(&[
        script.to_str().unwrap(),
        "plain — 日本",
        gone.to_str().unwrap(),
    ]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let lines = marked(&out.stdout);
    assert_eq!(lines.len(), 6, "stdout=\n{stdout}");
    for line in &lines[..2] {
        assert!(
            line.contains(" exit status 128: fatal: not a git repository"),
            "{line}\nstdout=\n{stdout}"
        );
    }
    let cannot = format!(
        " exit status 128: fatal: cannot change to '{}': No such file or directory",
        gone.display()
    );
    for line in &lines[3..5] {
        assert!(line.ends_with(&cannot), "{line}\nstdout=\n{stdout}");
    }
    assert_eq!([&lines[2], &lines[5]], ["fetch 128", "fetch 128"]);

    let cut = place.write(
        "cut.afk",
        r#"import "std:git"

main :: proc(args: list[str]) {
  with git.worktree("main", repo=args[0] ?? "") {
    $ echo never
  }
}
"#,
    );
    for (dir, said) in [
        (
            "plain — 日本".to_owned(),
            "fatal: not a git repository".to_owned(),
        ),
        (
            gone.to_str().unwrap().to_owned(),
            format!("fatal: cannot change to '{}'", gone.display()),
        ),
    ] {
        let out = place.run(&[cut.to_str().unwrap(), &dir]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
        assert!(
            stderr.contains("could not create worktree from 'main': ") && stderr.contains(&said),
            "stderr=\n{stderr}"
        );
        assert!(!text(&out.stdout).contains("never"));
    }
    assert_eq!(
        std::fs::read_dir(&plain).unwrap().count(),
        0,
        "nothing made in the plain dir"
    );
    assert!(!gone.exists(), "the missing dir stays missing");
}

/// A `git` put ahead of the real one on `PATH`, for afkd's own git to run: it notes in
/// `$WITNESS` what each `git -C <repo> worktree remove --force <dir>` finds of the outer
/// worktree's file, then runs the git after it on `PATH`.
const WITNESS_GIT: &str = r#"#!/bin/sh
if [ "$3" = worktree ] && [ "$4" = remove ]; then
  if [ -f "$6/outer — 日本.txt" ]; then
    printf '%s\t%s\n' "$6" "$(cat "$6/outer — 日本.txt")" >> "$WITNESS"
  else
    printf '%s\tmissing\n' "$6" >> "$WITNESS"
  fi
fi
PATH=${PATH#*:}
exec git "$@"
"#;

#[test]
fn a_worktree_of_the_same_repository_inside_another_fails_at_the_inner_with() {
    // Inside a worktree it has written a file in, a script opens a `with git.worktree` of the
    // same repository: by default, by the repository's path, and as the outer worktree's `.`.
    // Each fails the run at the inner `with`, naming the outer, and neither the inner block
    // nor the line after it runs. The witness git finds the outer's file whole at the outer's
    // teardown, with no removal of it before, and the repository is left as it was.
    let place = Place::new();
    let root = place.files.path();
    let here = root.join("here — 日本 it's");
    committed_repo(&here);
    let before = repo_state(&here);
    let shim = place.write_executable("shims/git", WITNESS_GIT);
    let path = format!(
        "{}:{}",
        shim.parent().unwrap().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = place.write(
        "nest.afk",
        r#"import "std:fs"
import "std:git"
import "std:io"

main :: proc(args: list[str]) {
  with git.worktree("HEAD") {
    $ pwd > #{args[0] ?? ""}
    _ = fs.write_file("outer — 日本.txt", "outer ✓")
    if args[1] == "default" {
      with git.worktree("HEAD") { io.println("» inner ran") }
    } else {
      with git.worktree("HEAD", repo=args[1] ?? "") { io.println("» inner ran") }
    }
    io.println("» after the inner")
  }
}
"#,
    );
    let script = script.to_str().unwrap();

    for (n, (repo, line)) in [("default", 10), (here.to_str().unwrap(), 12), (".", 12)]
        .into_iter()
        .enumerate()
    {
        let pwd = root.join(format!("outer-pwd-{n}"));
        let witness = root.join(format!("witness-{n}"));
        let out = place
            .command(
                &here,
                &[script, pwd.to_str().unwrap(), repo],
                &[("PATH", &path), ("WITNESS", witness.to_str().unwrap())],
            )
            .output()
            .expect("run the script");
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{repo}: stderr=\n{stderr}");
        let outer = PathBuf::from(std::fs::read_to_string(&pwd).unwrap().trim_end());
        assert_eq!(
            outer.parent().unwrap(),
            here.join(".afkd/worktrees/nest"),
            "{repo}"
        );
        let reason = format!(
            "afk: {script}:{line}: could not create worktree from 'HEAD': the run is inside the \
             worktree {} of the same repository; a parallel branch can cut one of its own",
            outer.display()
        );
        assert!(
            stderr.lines().any(|l| l == reason),
            "{repo}: stderr=\n{stderr}"
        );
        assert_eq!(
            marked(&out.stdout),
            Vec::<String>::new(),
            "{repo}: stdout=\n{}",
            text(&out.stdout)
        );
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            format!("{o}\tmissing\n{o}\touter ✓\n", o = outer.display()),
            "{repo}: the outer's own clear, then its teardown"
        );
        assert!(!outer.exists(), "{repo}: the outer is removed");
        assert_eq!(repo_state(&here), before, "{repo}: here is left as it was");
    }
}

#[test]
fn each_parallel_branch_inside_a_worktree_cuts_one_of_its_own() {
    // Inside a worktree, each branch of a `parallel` cuts a worktree of the same repository
    // under its own token, and every one is gone after the run.
    let place = Place::new();
    let root = place.files.path();
    let here = root.join("here — 日本 it's");
    committed_repo(&here);
    let before = repo_state(&here);
    let out_dir = root.join("out");
    std::fs::create_dir(&out_dir).unwrap();
    let script = place.write(
        "fan.afk",
        r#"import "std:git"

main :: proc(args: list[str]) {
  with git.worktree("HEAD") {
    $ pwd > #{args[0] ?? ""}/outer
    parallel {
      with git.worktree("HEAD") {
        $ pwd > #{args[0] ?? ""}/branch-1
      }
      with git.worktree("HEAD") {
        $ pwd > #{args[0] ?? ""}/branch-2
      }
    }
  }
}
"#,
    );
    let out = place
        .command(
            &here,
            &[script.to_str().unwrap(), out_dir.to_str().unwrap()],
            &[],
        )
        .output()
        .expect("run the script");
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let read = |name: &str| {
        PathBuf::from(
            std::fs::read_to_string(out_dir.join(name))
                .unwrap()
                .trim_end(),
        )
    };
    let outer = read("outer");
    let token = outer.file_name().unwrap().to_str().unwrap().to_owned();
    let worktrees = here.join(".afkd/worktrees/fan");
    assert_eq!(outer, worktrees.join(&token));
    assert_eq!(read("branch-1"), worktrees.join(format!("{token}+1")));
    assert_eq!(read("branch-2"), worktrees.join(format!("{token}+2")));
    assert_eq!(repo_state(&here), before, "here is left as it was");
}

#[test]
fn a_worktree_git_refuses_to_remove_is_a_failure_on_its_line_and_the_run_stands() {
    // The body locks its own copy, so teardown's `git worktree remove` is refused: the run
    // still exits 0, the copy and its branch are left as git kept them, and the worktree's
    // line says why. The line is cut to 120 columns, so only its lead and as much of the
    // copy's path as the cut keeps are matched here; git's own words are pinned uncut by the
    // adapter's unit test.
    let place = Place::new();
    let root = place.files.path();
    let here = root.join("here — 日本 it's");
    committed_repo(&here);
    let pwd = root.join("out");
    let script = place.write(
        "held.afk",
        r#"import "std:git"

main :: proc(args: list[str]) {
  with git.worktree("HEAD") {
    $ pwd > #{args[0] ?? ""}
    $ git worktree lock --reason "held — 日本" .
  }
}
"#,
    );
    let out = place
        .command(
            &here,
            &[script.to_str().unwrap(), pwd.to_str().unwrap()],
            &[],
        )
        .output()
        .expect("run the script");
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");

    let copy = PathBuf::from(std::fs::read_to_string(&pwd).unwrap().trim_end());
    let token = copy.file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(copy, here.join(".afkd/worktrees/held").join(&token));
    assert!(copy.exists(), "the copy git kept is still there");
    let branch = format!("afkd/run/held/{token}");
    let listed = Command::new("git")
        .arg("-C")
        .arg(&here)
        .args(["branch", "--list", &branch])
        .output()
        .expect("list the branch");
    assert!(
        text(&listed.stdout).contains(&branch),
        "the branch is left: {}",
        text(&listed.stdout)
    );

    let lead = "✗ git.worktree failed: git.worktree teardown: could not remove ";
    let rest = stderr
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(lead))
        .unwrap_or_else(|| panic!("no line led by `{lead}`: stderr=\n{stderr}"));
    // The copy's path as far as the cut keeps it, then git's words.
    let full = format!("{}: ", copy.display());
    assert!(
        rest.starts_with(&full)
            || rest
                .strip_suffix('…')
                .is_some_and(|kept| full.starts_with(kept)),
        "{rest}\nstderr=\n{stderr}"
    );
}

#[test]
fn os_reads_the_platform_the_host_and_the_path() {
    // `os.which` searches the `PATH` a `$` line would: afkd's own, then an `env.vars`
    // overlay's, in a dir with a space and wide glyphs; a file without an execute bit is no
    // program.
    let place = Place::new();
    let deploy = place.write_executable("tools — 日本/deploy-tool", "#!/bin/sh\n");
    place.write("tools — 日本/notes", "#!/bin/sh\n");
    let extra = place.write_executable("more bin/extra-tool", "#!/bin/sh\n");
    let script = place.write(
        "host.afk",
        r#"import "std:env"
import "std:io"
import "std:os"

main :: proc(args: list[str]) {
  io.println(os.platform())
  io.println(os.hostname())
  io.println(os.which("deploy-tool") ?? "none")
  io.println(os.which("notes") ?? "none")
  io.println(os.which("extra-tool") ?? "none")
  with env.vars({ PATH: "/nonexistent" }) {
    io.println(os.which("deploy-tool") ?? "none")
  }
  with env.vars({ PATH: args[0] ?? "" }) {
    io.println(os.which("extra-tool") ?? "none")
  }
}
"#,
    );
    let tools = deploy.parent().expect("the tools dir");
    let more = extra.parent().expect("the extra dir");
    let path = format!("{}:/usr/bin:/bin", tools.display());
    let out = place.run_with_env(
        &[script.to_str().unwrap(), more.to_str().unwrap()],
        &[("PATH", &path)],
    );
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let uname = Command::new("uname")
        .arg("-n")
        .output()
        .expect("run uname -n");
    let hostname = text(&uname.stdout);
    let expected = [
        std::env::consts::OS,
        hostname.trim_end(),
        deploy.to_str().unwrap(),
        "none",
        "none",
        "none",
        extra.to_str().unwrap(),
    ];
    assert_eq!(text(&out.stdout), format!("{}\n", expected.join("\n")));
}

#[test]
fn path_joins_splits_and_anchors_at_the_scripts_directory() {
    // `path.abs` joins onto the directory the script was started in, and `path.home` reads
    // the `HOME` afkd was started with: a set one, an empty one and none at all.
    let place = Place::new();
    let script = place.write(
        "paths.afk",
        r#"import "std:io"
import "std:path"

main :: proc(args: list[str]) {
  io.println(path.abs("notes/今日.md"))
  io.println(path.join([ "/srv/", "/site" ]))
  report := path.join([ args[0] ?? "", "logs", "", "rapport — 日本.md" ])
  io.println(report)
  io.println(path.base(report))
  io.println(path.dir(report))
  io.println(path.ext(report))
  io.println(path.home() ?? "none")
}
"#,
    );
    let home = place.home.path().join("ホーム — ü");
    std::fs::create_dir(&home).expect("mk the home dir");
    let cwd = std::fs::canonicalize(place.files.path()).expect("the script's dir");
    let args = [script.to_str().unwrap(), "/srv/site — 日本/"];
    let expected = |home: &str| {
        let lines = [
            &format!("{}/notes/今日.md", cwd.display()),
            "/srv/site",
            "/srv/site — 日本/logs/rapport — 日本.md",
            "rapport — 日本.md",
            "/srv/site — 日本/logs",
            ".md",
            home,
        ];
        format!("{}\n", lines.join("\n"))
    };

    let out = place.run_with_env(&args, &[("HOME", home.to_str().unwrap())]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), expected(home.to_str().unwrap()));

    let empty = place.run_with_env(&args, &[("HOME", "")]);
    assert_eq!(
        empty.status.code(),
        Some(0),
        "stderr=\n{}",
        text(&empty.stderr)
    );
    assert_eq!(text(&empty.stdout), expected("none"));

    let unset = place
        .command(place.files.path(), &args, &[])
        .env_remove("HOME")
        .output()
        .expect("run afkd");
    assert_eq!(
        unset.status.code(),
        Some(0),
        "stderr=\n{}",
        text(&unset.stderr)
    );
    assert_eq!(text(&unset.stdout), expected("none"));
}

#[test]
fn str_tidies_a_file_s_lines_through_a_script() {
    // A list saved with Windows line ends reads back as its lines, each trimmed, split,
    // replaced, matched and upper-cased by the script, with no `sed` or `tr`.
    let place = Place::new();
    let script = place.write(
        "tidy.afk",
        r##"import "std:bool"; import "std:fs"; import "std:int"
import "std:io"
import "std:str"

main :: proc(args: list[str]) {
  mut text := ""
  match fs.read_file("branches — 日本.txt") {
    Ok(read) => text = read
    Err(err) => fail(err.message)
  }
  rows := str.lines(text)
  io.println("#{int.to_str(len(rows))}: #{str.join(rows, "|")}")
  for row in rows {
    b := str.trim(str.replace(row, "*", ""))
    io.println("[#{b}] #{bool.to_str(str.starts_with(b, "afk-"))} #{bool.to_str(str.contains(str.lower(b), "wip"))} #{bool.to_str(str.ends_with(b, "日本"))}")
  }
  io.println(str.join(str.split(args[0] ?? "", " — "), " / "))
  io.println(str.upper(str.replace(args[0] ?? "", ".md", "")))
}
"##,
    );
    place.write(
        "branches — 日本.txt",
        "* afk-12-ünï — 日本\r\n  ENG-9-wip\t\r\n\r\n  main ✓\r\n",
    );
    let out = place.run(&[script.to_str().unwrap(), "rapport — straße — 日本.md"]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "4: * afk-12-ünï — 日本|  ENG-9-wip\t||  main ✓\n\
         [afk-12-ünï — 日本] true false true\n\
         [ENG-9-wip] false true false\n\
         [] false false false\n\
         [main ✓] false false false\n\
         rapport / straße / 日本.md\n\
         RAPPORT — STRASSE — 日本\n"
    );
}

/// The digest `sha256sum` prints for the bytes `sh -c script` writes to its stdin: an oracle
/// apart from afkd's own.
fn sha256sum(script: &str) -> String {
    let out = Command::new("sh")
        .args(["-c", &format!("{script} | sha256sum")])
        .output()
        .expect("run sha256sum");
    assert!(out.status.success(), "{script}: {}", text(&out.stderr));
    text(&out.stdout)
        .split_whitespace()
        .next()
        .expect("a digest")
        .to_owned()
}

#[test]
fn sha256_digests_text_and_files_off_the_disk() {
    // A text, a 3 MiB file of every byte value, which is no UTF-8, and a wide-named note
    // hash as `sha256sum` does; a directory, a file that cannot be read and a missing one
    // are each `""` beside the reason and the path as the script gave it.
    let place = Place::new();
    let blob: Vec<u8> = (0..=255u8).cycle().take(3 * 1024 * 1024).collect();
    let blob_path = place.write("blob — 日本.bin", "");
    std::fs::write(&blob_path, &blob).expect("write the blob");
    let notes = place.write("notes — 日本.md", "# 計画 ✓\nit's $HOME and `ls`\n");
    std::fs::create_dir(place.files.path().join("ノート")).expect("mk the dir");
    let locked = place.write("locked.bin", "secret");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("lock the file");
    }
    let script = place.write(
        "digests.afk",
        r##"import "std:fs"
import "std:io"
import "std:str"

main :: proc(args: list[str]) {
  io.println(str.sha256("日本 ✓"))
  for path in args {
    match fs.sha256(path) {
      Ok(digest) => io.println(digest)
      Err(err) => io.println("#{err.message} #{err.path}")
    }
  }
}
"##,
    );
    let out = place.run(&[
        script.to_str().unwrap(),
        "blob — 日本.bin",
        "notes — 日本.md",
        "ノート",
        "locked.bin",
        "gone ✓.bin",
    ]);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let quoted = |path: &Path| format!("cat '{}'", path.display());
    // Root reads a file whatever its mode, so there is no failure to see.
    let locked_line = if std::fs::File::open(&locked).is_ok() {
        sha256sum(&quoted(&locked))
    } else {
        "permission denied locked.bin".to_owned()
    };
    let expected = [
        sha256sum("printf %s '日本 ✓'"),
        sha256sum(&quoted(&blob_path)),
        sha256sum(&quoted(&notes)),
        "is a directory ノート".to_owned(),
        locked_line,
        "no such file gone ✓.bin".to_owned(),
    ];
    assert_eq!(text(&out.stdout), format!("{}\n", expected.join("\n")));
}

/// The central European POSIX rule, which needs no tz database: CET, and CEST from the last
/// Sunday of March to the last Sunday of October.
const CET: &str = "CET-1CEST,M3.5.0,M10.5.0/3";

/// What `date` writes for second `seconds` with `format` in zone `tz`, in the C locale.
fn date_at(tz: &str, seconds: i64, format: &str) -> String {
    let out = Command::new("date")
        .env("TZ", tz)
        .env("LC_ALL", "C")
        .arg("-d")
        .arg(format!("@{seconds}"))
        .arg(format!("+{format}"))
        .output()
        .expect("run date");
    assert!(out.status.success(), "date: {}", text(&out.stderr));
    text(&out.stdout).trim_end().to_owned()
}

#[test]
fn time_formats_parses_and_adds_in_the_zone_the_daemon_runs_in() {
    // Its day is 25 hours long, so a day added to its midnight is 23:00, and its 02:30 comes
    // twice, the first read back. `date` in the same zone is the oracle for what is written;
    // a date no calendar has is the parse's error, quoted as it was given.
    let place = Place::new();
    let script = place.write(
        "stamp.afk",
        r##"import "std:bool"; import "std:int"
import "std:io"
import "std:str"
import "std:time"

main :: proc(args: list[str]) {
  now := time.now()
  io.println(time.format(now, "%F %T %Z — 日本 ✓"))
  day := time.today()
  io.println("#{time.to_str(day)} #{int.to_str(time.to_unix(day))} #{str.from_enum(time.weekday(day))}")
  io.println(time.format(time.add(day, 24h), "%F %T %Z"))
  twice := ok(time.parse("2026-10-25 02:30", "%F %H:%M")) ?? time.from_unix(0)
  io.println("#{time.to_str(twice)} #{bool.to_str(twice == now)} #{int.to_str(time.to_unix(twice))}")
  match time.parse(args[0] ?? "", "%d.%m.%Y") {
    Ok(bad) => io.println("#{int.to_str(time.to_unix(bad))}")
    Err(err) => io.println("Err: #{err.message}")
  }
  io.println(time.format(time.from_unix(0), "%c %Z"))
}
"##,
    );
    let pinned = [("TZ", CET), ("AFKD_FAKE_NOW", "2026-10-25T00:30:00Z")];
    let out = place.run_with_env(&[script.to_str().unwrap(), "31.02.2026 — 日本"], &pinned);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));
    let now = 1_792_888_200;
    let midnight = 1_792_879_200;
    let expected = [
        date_at(CET, now, "%F %T %Z — 日本 ✓"),
        format!(
            "{} {midnight} {}",
            date_at(CET, midnight, "%Y-%m-%dT%H:%M:%S%:z"),
            date_at(CET, midnight, "%a")
        ),
        date_at(CET, midnight + 24 * 3600, "%F %T %Z"),
        format!("{} true {now}", date_at(CET, now, "%Y-%m-%dT%H:%M:%S%:z")),
        "Err: cannot read \"31.02.2026 — 日本\" as \"%d.%m.%Y\": strptime expects to consume the \
         entire input, but ` — 日本` remains unparsed"
            .to_owned(),
        date_at(CET, 0, "%c %Z"),
    ];
    assert_eq!(text(&out.stdout), format!("{}\n", expected.join("\n")));
    assert_eq!(
        expected[..4],
        [
            "2026-10-25 02:30:00 CEST — 日本 ✓",
            "2026-10-25T00:00:00+02:00 1792879200 Sun",
            "2026-10-25 23:00:00 CET",
            "2026-10-25T02:30:00+02:00 true 1792888200",
        ],
        "date agrees with the hand-worked calendar"
    );

    // A second past the calendar's range fails the run, naming the range.
    let script = place.write(
        "far.afk",
        "import \"std:time\"\n\nmain :: proc(args: list[str]) {\n  $ echo #{time.to_str(time.from_unix(999999999999999))}\n}\n",
    );
    let out = place.run_with_env(&[script.to_str().unwrap()], &pinned);
    assert_ne!(out.status.code(), Some(0), "stdout=\n{}", text(&out.stdout));
    let stderr = text(&out.stderr);
    assert!(
        stderr.contains(
            "time.from_unix's seconds must be -377705023201 to 253402207200, not 999999999999999"
        ),
        "stderr=\n{stderr}"
    );
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn a_closed_stdout_ends_the_script_quietly() {
    // As a CLI piped into `head`: once stdout is gone the script ends there with status 0,
    // saying nothing, and its scratch dir goes as a finished run's does.
    let place = Place::new();
    let after = place.files.path().join("after");
    let script = place.write(
        "flood.afk",
        &format!(
            "import \"std:int\"\nimport \"std:io\"\n\nmain :: proc(args: list[str]) {{\n  for i in 0..<10000000 {{\n    io.println(\"line #{{int.to_str(i)}} 日本 ✓\")\n  }}\n  $ touch {}\n}}\n",
            after.display()
        ),
    );
    let mut child = place
        .command(place.files.path(), &[script.to_str().unwrap()], &[])
        .spawn()
        .expect("spawn the script");
    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("a piped stdout"));
    let mut first = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut first).expect("read the first line");
    assert_eq!(first, "line 0 日本 ✓\n");
    drop(stdout);
    let out = wait_or_kill(Daemon::new(child), BUDGET);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{stderr}");
    // Nothing said: no `$` line ran, and the end is no failure.
    assert_eq!(stderr, "");
    assert!(!after.exists(), "the run went on past the closed stdout");
    assert_eq!(place.scratch_dirs("flood"), [] as [PathBuf; 0]);

    // A closed stderr is dropped: the run goes on. The read holds the script until the
    // test has closed its stderr.
    let script = place.write(
        "warn.afk",
        &format!(
            "import \"std:io\"\n\nmain :: proc(args: list[str]) {{\n  _ = io.read_line()\n  io.eprintln(\"warned 日本 ✓\")\n  $ touch {}\n  io.println(\"still here\")\n}}\n",
            after.display()
        ),
    );
    let mut child = place
        .command(place.files.path(), &[script.to_str().unwrap()], &[])
        .stdin(Stdio::piped())
        .spawn()
        .expect("spawn the script");
    drop(child.stderr.take());
    let mut stdin = child.stdin.take().expect("a piped stdin");
    std::io::Write::write_all(&mut stdin, b"go\n").expect("release the read");
    let out = wait_or_kill(Daemon::new(child), BUDGET);
    drop(stdin);
    assert_eq!(out.status.code(), Some(0));
    assert!(after.exists(), "the run stopped at the closed stderr");
    assert_eq!(text(&out.stdout), "still here\n");
}

#[test]
fn a_service_run_s_print_lands_in_its_run_log() {
    // A service run prints where its `$` lines' output goes, the run's own log, each
    // line tagged `[io]` as a command's by its source, in order with them.
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).expect("mk the config dir");
    let speaker = format!(
        "import \"afkd\"; import \"std:io\"; import \"svc:manual\"\n\nspeaker :: service(manual) {{\n  keep_runs Always\n  on_run proc(run: afkd.Run) {{\n    io.println(\"日本 ✓ $HOME `id`\")\n    $ echo between\n    io.print(\"名前: \")\n    io.eprintln(\"warned\")\n    $ touch {after}\n  }}\n}}\n",
        after = home.join("after").display(),
    );
    write_tree(home, "", &[("lunchbox", &speaker)]);
    let mut cmd = Command::new(afkd_path());
    clear_layout_env(&mut cmd)
        .current_dir(home)
        .envs(home_env(home))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    arm_pdeathsig(&mut cmd);
    let daemon = Daemon::new(cmd.spawn().expect("spawn afkd (headless)"));
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );

    let out = run_subcommand_args(home, &["run", "lunchbox.speaker"]);
    assert!(out.status.success(), "afk run:{}", text(&out.stderr));
    assert!(wait_for(&home.join("after"), BUDGET), "the run never ended");
    place.wait_for_one_run("lunchbox.speaker");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "stderr=\n{}", text(&out.stderr));

    let logs = run_logs(home, "lunchbox.speaker");
    let log = logs
        .iter()
        .map(|path| std::fs::read_to_string(path).unwrap())
        .find(|log| log.contains("[echo] between"))
        .unwrap_or_else(|| panic!("no run.log holds the run: {logs:?}"));
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("no {needle:?} in run.log:\n{log}"))
    };
    assert!(
        at("[io] 日本 ✓ $HOME `id`\n") < at("[echo] between\n"),
        "{log}"
    );
    // The unended `print` is a record of its own, not run into the next line.
    assert!(at("[echo] between\n") < at("[io] 名前: \n"), "{log}");
    assert!(at("[io] 名前: \n") < at("[io:err] warned\n"), "{log}");
}

/// A file with `main` and two services, as `<stem>.afk` holds it: `main` echoes its first
/// argument and touches `main-ran` in `home`; `tick`'s and `pool`'s starts touch
/// `<name>-started`, and their runs `<name>-ran`.
fn mixed(home: &Path) -> String {
    let at = |name: &str| home.join(name).display().to_string();
    format!(
        "#!/usr/bin/env afk\nimport \"afkd\"; import \"svc:manual\"\n\ntick :: service(manual) {{\n  on_start proc() {{\n    $ touch {tick_started}\n  }}\n\n  on_run proc(_run: afkd.Run) {{\n    $ touch {tick_ran}\n  }}\n}}\n\nmain :: proc(args: list[str]) {{\n  $ echo main 日本 #{{args[0] ?? \"\"}}\n  $ touch {main_ran}\n}}\n\npool :: service(manual) {{\n  instances n(1)\n  description \"工作 — one copy\"\n\n  on_start proc() {{\n    $ touch {pool_started}\n  }}\n\n  on_run proc(_run: afkd.Run) {{\n    $ touch {pool_ran}\n  }}\n}}\n",
        tick_started = at("tick-started"),
        tick_ran = at("tick-ran"),
        main_ran = at("main-ran"),
        pool_started = at("pool-started"),
        pool_ran = at("pool-ran"),
    )
}

/// The `skipped-service` finding for `service`, as `afk lint` prints it.
fn skipped(service: &str) -> String {
    format!(
        "warning: skipped-service: {service} is a service and is skipped when the file runs as \
         a script"
    )
}

#[test]
fn a_file_with_main_and_services_runs_as_a_script_by_hand() {
    let place = Place::new();
    let home = place.home.path();
    let file = place.write_executable("tool.afk", &mixed(home));
    let markers = ["tick-started", "tick-ran", "pool-started", "pool-ran"];
    for how in ["afkd FILE", "#!"] {
        let out = match how {
            "afkd FILE" => place.run(&[file.to_str().unwrap(), "引数 ✓"]),
            _ => place.exec(&file, &["引数 ✓"]),
        };
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{how}: stderr=\n{stderr}");
        assert_eq!(text(&out.stdout), "main 日本 引数 ✓\n", "{how}");
        // The skipped services are `afk lint`'s to report, not the run's.
        assert!(
            !stderr.contains("is a service") && !stderr.contains("warning"),
            "{how}: stderr=\n{stderr}"
        );
        // No service started or ran.
        for marker in markers {
            assert!(!home.join(marker).exists(), "{how}: {marker}");
        }
        std::fs::remove_file(home.join("main-ran")).expect("main ran");
    }

    // `afk validate` loads it as the daemon does: a daemon config, nothing to say.
    let out = place.run(&["validate", file.to_str().unwrap()]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(!report.contains("warning"), "{report}");

    // `afk lint` finds each declared service skipped, a pool of copies once, in source order.
    let out = place.run(&["lint", file.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr=\n{stderr}");
    let found: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains(": warning: "))
        .collect();
    assert_eq!(
        found,
        vec![
            format!("tool.afk:4:1: {}", skipped("tick")),
            format!("tool.afk:19:1: {}", skipped("pool")),
        ],
        "stderr=\n{stderr}"
    );
}

#[test]
fn a_scripts_service_error_is_reported_by_hand() {
    // The file must stay a valid daemon file: its service's own error is reported by hand
    // as `afk validate` reports it, and neither runs.
    let place = Place::new();
    let file = place.write(
        "beat.afk",
        "import \"afkd\"; import \"svc:interval\"\n\nmain :: proc(args: list[str]) {\n  $ echo never\n}\n\nbeat :: service(interval) {\n  description \"鼓動 — no every\"\n  on_run proc(run: afkd.Run) {\n    $ echo beat\n  }\n}\n",
    );
    let path = file.to_str().unwrap();
    for argv in [vec![path, "x"], vec!["validate", path]] {
        let out = place.run(&argv);
        let report = text(&out.stdout) + &text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{argv:?}: {report}");
        assert!(
            report.contains("missing required setting \"every\""),
            "{argv:?}: {report}"
        );
        assert!(!text(&out.stdout).contains("never"), "{argv:?}: {report}");
    }
}

#[test]
fn a_scripts_per_item_agent_is_refused_before_it_runs() {
    // A script claims nothing, so a `session Per_Item` agent its main sends to has no
    // conversation to keep: the load refuses it, and no agent is called.
    let place = Place::new();
    let file = place.write(
        "kiwi.afk",
        "import \"ai:claude\"\nimport \"std:io\"\n\ncoder :: agent(claude) {\n  model   \"haiku\"\n  session Per_Item\n}\n\nmain :: proc(args: list[str]) {\n  jailed unconfined {\n    a := ask coder(\"remember the word kiwi and answer only ok\")\n    io.println(\"1: #{ok(a) ?? \"\"}\")\n    b := ask coder(\"what word did i ask you to remember? answer with the word only, or none\")\n    io.println(\"2: #{ok(b) ?? \"\"}\")\n  }\n}\n",
    );
    let path = file.to_str().unwrap();
    for argv in [vec![path], vec!["validate", path]] {
        let out = place.run(&argv);
        let report = text(&out.stdout) + &text(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{argv:?}: {report}");
        for want in [
            "session=Per_Item needs a trigger that claims work",
            "agent \"coder\" is used by the script's main (",
            "kiwi.afk:9), and a script claims nothing",
            "write session=Shared, or make a session with claude.session(…)",
        ] {
            assert!(report.contains(want), "{argv:?}: {want}: {report}");
        }
        assert!(!text(&out.stdout).contains("1:"), "{argv:?}: {report}");
    }
}

#[test]
fn a_daemon_entry_with_main_runs_its_services_and_not_main() {
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).unwrap();
    std::fs::write(daemon_afk(home), mixed(home)).unwrap();

    let out = run_subcommand_args(home, &["validate"]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{report}");
    assert!(!report.contains("warning"), "{report}");

    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );
    assert!(
        wait_for(&home.join("tick-started"), BUDGET),
        "tick never started"
    );
    assert!(
        wait_for(&home.join("pool-started"), BUDGET),
        "pool never started"
    );
    let out = run_subcommand_args(home, &["run", "tick"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(wait_for(&home.join("tick-ran"), BUDGET), "tick never ran");
    let out = run_subcommand_args(home, &["reload"]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("warning"), "{stderr}");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!home.join("main-ran").exists(), "the daemon called main");
}

impl Place {
    /// The names in the daemon's config folder, sorted.
    fn config_listing(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(config_dir(self.home.path()))
            .expect("read the config folder")
            .map(|e| {
                e.expect("an entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }
}

/// A file to install: `main` touches `main-ran` and `update`'s run touches `updated`, both
/// in `home`.
fn update_file(home: &Path) -> String {
    format!(
        "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(args: list[str]) {{\n  $ touch {main_ran}\n}}\n\nupdate :: service(manual) {{\n  description \"更新 — by hand or by the daemon\"\n  on_run proc(run: afkd.Run) {{\n    $ touch {updated}\n  }}\n}}\n",
        main_ran = home.join("main-ran").display(),
        updated = home.join("updated").display(),
    )
}

#[test]
fn install_puts_a_files_services_in_the_running_daemon() {
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).unwrap();
    std::fs::write(daemon_afk(home), NEUTRAL).unwrap();
    let text_of = update_file(home);
    let file = place.write("update.afk", &text_of);
    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );

    let out = place.run(&["--install", file.to_str().unwrap()]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout=\n{stdout}\nstderr=\n{stderr}"
    );
    let dest = config_dir(home).join("update.afk");
    assert!(
        stdout.contains(&format!(
            "installed {} as {}",
            file.display(),
            dest.display()
        )),
        "{stdout}"
    );
    // The reload armed it as it added it, and `--install` reports that arm rather than
    // starting it itself.
    assert!(stdout.contains("update: armed"), "{stdout}");
    assert!(!stdout.contains("already running"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), text_of);

    let out = run_subcommand_args(home, &["run", "update"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(wait_for(&home.join("updated"), BUDGET), "update never ran");
    let out = run_subcommand_args(home, &["status"]);
    let status = text(&out.stdout);
    assert!(
        status
            .lines()
            .any(|l| l.trim_start().starts_with("update ")),
        "{status}"
    );
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!home.join("main-ran").exists(), "the daemon called main");
}

#[test]
fn install_refuses_and_copies_nothing() {
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).unwrap();
    std::fs::write(daemon_afk(home), NEUTRAL).unwrap();
    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );
    let before = place.config_listing();

    // A service named as one already in the config: the validate card, then the refusal.
    let clash = place.write(
        "noop.afk",
        "import \"afkd\"; import \"svc:manual\"\n\nmain :: proc(args: list[str]) {\n}\n\nnoop :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ echo 重複\n  }\n}\n",
    );
    let out = place.run(&["--install", clash.to_str().unwrap()]);
    let report = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{report}");
    assert!(report.contains("is declared twice"), "{report}");
    assert!(
        text(&out.stderr)
            .contains("afk --install: the config does not validate with it, so it was not copied"),
        "{report}"
    );
    assert_eq!(place.config_listing(), before);
    let out = run_subcommand_args(home, &["status"]);
    let rows = text(&out.stdout);
    assert_eq!(
        rows.lines()
            .filter(|l| l.trim_start().starts_with("noop "))
            .count(),
        1,
        "{rows}"
    );

    // A file of that name already there is kept as it was.
    let kept = "// 既存 — mine\n";
    std::fs::write(config_dir(home).join("update.afk"), kept).unwrap();
    let file = place.write("update.afk", &update_file(home));
    let out = place.run(&["--install", file.to_str().unwrap()]);
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("is already there: remove or rename it first"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(config_dir(home).join("update.afk")).unwrap(),
        kept
    );

    // No file is a usage refusal.
    let out = place.run(&["--install"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        text(&out.stderr),
        "afk: --install needs a file: afk --install FILE\n"
    );

    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
}

#[test]
fn install_with_no_daemon_copies_and_the_daemon_runs_it() {
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).unwrap();
    std::fs::write(daemon_afk(home), NEUTRAL).unwrap();
    let file = place.write("update.afk", &update_file(home));

    let out = place.run(&["--install", file.to_str().unwrap()]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(
        stdout.contains("no afkd daemon is running: the services start with it"),
        "{stdout}"
    );

    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );
    let out = run_subcommand_args(home, &["run", "update"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(wait_for(&home.join("updated"), BUDGET), "update never ran");
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!home.join("main-ran").exists(), "the daemon called main");
}

/// A file to install as `<stem>.afk`: `main` touches `<stem>-main-ran` and
/// `<stem>_svc`'s run `<stem>-ran`, both in `home`. `main` sits on a line of its own
/// choosing, after the service in `b`.
fn with_main(home: &Path, stem: &str) -> String {
    let main = format!(
        "main :: proc(args: list[str]) {{\n  $ echo {stem} 主 #{{args[0] ?? \"\"}}\n  $ touch {}\n}}\n",
        home.join(format!("{stem}-main-ran")).display(),
    );
    let service = format!(
        "{stem}_svc :: service(manual) {{\n  description \"{stem} — 各ファイルの main はそのファイルだけのもの\"\n  on_run proc(run: afkd.Run) {{\n    $ touch {}\n  }}\n}}\n",
        home.join(format!("{stem}-ran")).display(),
    );
    let (first, second) = if stem == "b" {
        (service, main)
    } else {
        (main, service)
    };
    format!("import \"afkd\"; import \"svc:manual\"\n\n{first}\n{second}")
}

#[test]
fn two_installed_files_each_with_main_run_side_by_side() {
    let place = Place::new();
    let home = place.home.path();
    std::fs::create_dir_all(config_dir(home)).unwrap();
    std::fs::write(daemon_afk(home), NEUTRAL).unwrap();
    let daemon = spawn_headless(home, &[]);
    assert!(
        wait_for(&socket_path(home), BUDGET),
        "the daemon never bound its control socket"
    );

    for stem in ["a", "b"] {
        let file = place.write(&format!("{stem}.afk"), &with_main(home, stem));
        let out = place.run(&["--install", file.to_str().unwrap()]);
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(
            out.status.code(),
            Some(0),
            "{stem}: stdout=\n{stdout}\nstderr=\n{stderr}"
        );
        let dest = config_dir(home).join(format!("{stem}.afk"));
        assert!(
            stdout.contains(&format!(
                "installed {} as {}",
                file.display(),
                dest.display()
            )),
            "{stem}: {stdout}"
        );
        assert!(
            stdout.contains(&format!("{stem}_svc: armed")),
            "{stem}: {stdout}"
        );
        assert!(!stdout.contains("already running"), "{stem}: {stdout}");
    }
    for stem in ["a", "b"] {
        let out = run_subcommand_args(home, &["run", &format!("{stem}_svc")]);
        assert_eq!(out.status.code(), Some(0), "{stem}: {}", text(&out.stderr));
        let ran = home.join(format!("{stem}-ran"));
        assert!(wait_for(&ran, BUDGET), "{stem}_svc never ran");
    }
    signal_child(&daemon, libc::SIGINT);
    let out = wait_or_kill(daemon, BUDGET);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    for stem in ["a", "b"] {
        let main_ran = home.join(format!("{stem}-main-ran"));
        assert!(!main_ran.exists(), "the daemon called {stem}'s main");
    }

    // Each installed copy still runs by hand as a script, its own `main` alone.
    for (stem, other) in [("a", "b"), ("b", "a")] {
        let installed = config_dir(home).join(format!("{stem}.afk"));
        let out = place.run(&[installed.to_str().unwrap(), "引数 ✓"]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stem}: stderr=\n{stderr}");
        assert_eq!(text(&out.stdout), format!("{stem} 主 引数 ✓\n"), "{stem}");
        assert!(!stderr.contains("warning"), "{stem}: {stderr}");
        let other_ran = home.join(format!("{other}-main-ran"));
        assert!(!other_ran.exists(), "{stem} ran {other}'s main");
        std::fs::remove_file(home.join(format!("{stem}-main-ran"))).expect("its main ran");
    }
}

#[test]
fn two_scripts_take_an_fs_lock_one_after_the_other() {
    // Each script appends `<who> in`, holds the lock until `go.flag` appears, then appends
    // `<who> out`. The second script starts while the first holds the lock, so it can only get
    // in once the first lets go, whatever the timing.
    let place = Place::new();
    let script = place.write(
        "locked.afk",
        r##"import "std:fs"
import "std:time"

main :: proc(args: list[str]) {
  who := args[0] ?? ""
  with fs.lock("shared — 日本.lock") {
    _ = fs.append_file("order", "#{who} in\n")
    for _ in 0..<750 {
      if fs.exists("go.flag") {
        break
      }
      time.sleep(20ms)
    }
    _ = fs.append_file("order", "#{who} out\n")
  }
}
"##,
    );
    let script = script.to_str().unwrap();
    let order = place.files.path().join("order");
    let read = || std::fs::read_to_string(&order).unwrap_or_default();
    let spawn = |argv: &[&str]| {
        place
            .command(place.files.path(), argv, &[])
            .spawn()
            .expect("spawn afkd")
    };

    let first = spawn(&[script, "a"]);
    let deadline = std::time::Instant::now() + BUDGET;
    while read() != "a in\n" && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(read(), "a in\n", "the first script took the lock");
    // The second narrates every step, the lock it waits on among them: its line is printed
    // as the block opens, before the wait.
    let second = spawn(&["-v", script, "b"]);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        read(),
        "a in\n",
        "the second script waits while the first holds the lock"
    );
    std::fs::write(place.files.path().join("go.flag"), "").expect("write go.flag");

    let first = first.wait_with_output().expect("wait for a");
    let second = second.wait_with_output().expect("wait for b");
    assert_eq!(first.status.code(), Some(0), "a: {}", text(&first.stderr));
    assert_eq!(second.status.code(), Some(0), "b: {}", text(&second.stderr));
    assert_eq!(read(), "a in\na out\nb in\nb out\n");
    assert_eq!(text(&first.stderr), "", "a quiet run narrates nothing");
    let narrated = text(&second.stderr);
    let steps = narration_tree(&narrated, "main");
    assert_eq!(
        steps[..2],
        ["main", "  fs.lock(\"shared — 日本.lock\")"],
        "the lock is narrated: {narrated}"
    );
    assert!(
        place.files.path().join("shared — 日本.lock").is_file(),
        "the lock file is left"
    );
}
