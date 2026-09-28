//! Small v2 programs, loaded, checked, built and lowered for real, then run through
//! the interpreter's `Step::Code` arm over the test doubles: one test per §7
//! statement and per §7.9 row, plus results, trace nodes and §6's runtime values.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afkd_config::{Agent, Config, Step};
use afkd_lang::schema::{KindSchema, PluginSchema, Schema, Schemas};
use afkd_lang::{CheckOptions, InstalledPlugin, LoadOptions, PluginShape, ResolveOptions};

use crate::command::{
    CommandOutcome, CommandRunner, CommandStatus, NoopPluginCommands, ShellEnd, ShellOutcome,
    ShellRequest,
};
use crate::context::{RunContext, RunToken};
use crate::interp::Interpreter;
use crate::logclock::EpochLogClock;
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::SkillPrep;
use crate::sync::StopToken;
use crate::testutil::{FakeClock, MockCommands, MockFs, MockProcessGroups, MockWorktrees};
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceSink};
use crate::worker::MockWorker;

/// The one plugin installed: `@test/kanban`, whose main trigger kind `card` claims
/// work, so a service of it may read `run.claim`.
struct Kanban(PluginSchema);

impl Kanban {
    fn new() -> Self {
        let card = KindSchema {
            settings: Schema::new(Vec::new()),
            claims: true,
        };
        Self(PluginSchema {
            main: Some("card".into()),
            triggers: BTreeMap::from([("card".into(), card)]),
            workers: BTreeMap::new(),
            config: None,
        })
    }
}

impl Schemas for Kanban {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        (install == "@test/kanban").then_some(&self.0)
    }

    fn has_skill(&self, _: &str) -> bool {
        false
    }
}

/// `files` in `dir`, `afkd.conf` its entry, loaded, resolved, checked, built and
/// lowered with `@test/kanban` installed and an empty environment: the config, or
/// every error rendered.
fn lowered(dir: &Path, files: &[(&str, &str)]) -> Result<Config, String> {
    for (name, text) in files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }
    let installed = [InstalledPlugin {
        name: "@test/kanban".into(),
        dir: dir.join("plugins/@test/kanban"),
        shape: PluginShape::Provider,
    }];
    let env = |_: &str| None;
    let program = afkd_lang::load(
        &dir.join("afkd.conf"),
        &LoadOptions {
            installed: &installed,
            runs_dir: None,
        },
    );
    let resolved = afkd_lang::resolve(
        &program,
        &ResolveOptions {
            installed: &installed,
            env: &env,
        },
    );
    let schemas = Kanban::new();
    let opts = CheckOptions {
        installed: &installed,
        schemas: &schemas,
        env: &env,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    let ir = afkd_lang::build(&program, &resolved, &checked, &opts).map_err(|errors| {
        errors
            .iter()
            .map(|d| d.diagnostic.render(program.source(d.file)))
            .collect::<String>()
    })?;
    afkd_config::lower(&ir).map_err(|errors| errors.iter().map(|e| format!("{e}\n")).collect())
}

/// `afkd.conf` holding service `site`, whose `on_run` is `body`, then `rest`.
fn service(body: &str, rest: &str) -> String {
    let body: String = body.lines().map(|line| format!("    {line}\n")).collect();
    format!("package main\n\nsite :: service(manual) {{\n  on_run {{\n{body}  }}\n}}\n{rest}")
}

/// A recording [`TraceSink`].
#[derive(Default)]
struct RecordingTrace(Mutex<Vec<TraceEvent>>);

impl TraceSink for RecordingTrace {
    fn emit(&self, ev: TraceEvent) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).push(ev);
    }
}

/// A lowered program and the doubles its `site` runs over.
struct Harness {
    dir: tempfile::TempDir,
    config: Config,
    commands: MockCommands,
    trace: Arc<RecordingTrace>,
}

impl Harness {
    /// `site` running `body`, with `rest` beside it in `afkd.conf`.
    #[track_caller]
    fn new(body: &str, rest: &str) -> Self {
        Self::files(&[("afkd.conf", &service(body, rest))])
    }

    #[track_caller]
    fn files(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = lowered(dir.path(), files)
            .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"));
        Self {
            dir,
            config,
            commands: MockCommands::new(),
            trace: Arc::default(),
        }
    }

    /// The run's context: `/work`, `/scratch/run1`, service `site`, traced.
    fn ctx(&self) -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
            .with_service("site")
            .with_trace(TraceHandle::new(
                Arc::clone(&self.trace) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(EpochLogClock),
            ))
    }

    fn run(&self) -> Signal {
        self.run_over(&self.commands, &self.ctx())
    }

    /// Runs `site`'s `on_run` through the interpreter, over `commands`, in `ctx`.
    fn run_over(&self, commands: &(dyn CommandRunner + Sync), ctx: &RunContext) -> Signal {
        let svc = self
            .config
            .services
            .iter()
            .find(|s| s.name == "site")
            .unwrap();
        self.run_steps(commands, &svc.on_trigger, ctx)
    }

    fn run_steps(
        &self,
        commands: &(dyn CommandRunner + Sync),
        steps: &[Step],
        ctx: &RunContext,
    ) -> Signal {
        let (worker, fs, worktrees) = (MockWorker::new(), MockFs::new(), MockWorktrees::new());
        let (process, clock) = (MockProcessGroups::new(), FakeClock::new([]));
        let agents: Vec<Agent> = Vec::new();
        let sandboxes: Vec<(String, SandboxPolicy)> = Vec::new();
        let skill_prep = SkillPrep::default();
        let interp = Interpreter::new(
            &worker,
            commands,
            &NoopPluginCommands,
            &fs,
            &worktrees,
            &self.config.workflows,
            &agents,
            &process,
            &clock,
            &sandboxes,
            &skill_prep,
        );
        interp.run(steps, ctx)
    }

    /// `<path>:<line>` of the first line of `afkd.conf` holding `needle`, as a fault
    /// names it.
    #[track_caller]
    fn at(&self, needle: &str) -> String {
        let path = self.dir.path().join("afkd.conf");
        let text = std::fs::read_to_string(&path).unwrap();
        let line = text
            .lines()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line holds {needle:?}"));
        format!("{}:{}", path.display(), line + 1)
    }

    /// The fault `message` at the line holding `needle`.
    #[track_caller]
    fn fault(&self, needle: &str, message: &str) -> Signal {
        Signal::Fault(format!("{}: {message}", self.at(needle)))
    }

    fn events(&self) -> Vec<TraceEvent> {
        self.trace
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Every node opened, as `(id, parent, kind, label)`.
    fn opened(&self) -> Vec<(u64, Option<u64>, NodeKind, String)> {
        self.events()
            .into_iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => {
                    Some((node.id, node.parent, node.kind, node.label))
                }
                _ => None,
            })
            .collect()
    }

    /// The `Closed` of the first node labelled `label`: its status, span and output.
    #[track_caller]
    fn closed(&self, label: &str) -> (NodeStatus, u64, Option<OutSize>) {
        let (id, ..) = self
            .opened()
            .into_iter()
            .find(|(_, _, _, l)| l == label)
            .unwrap_or_else(|| panic!("no node {label:?}"));
        self.events()
            .into_iter()
            .find_map(|ev| match ev {
                TraceEvent::Closed {
                    id: closed,
                    status,
                    elapsed_ms,
                    out,
                    ..
                } if closed == id => Some((status, elapsed_ms, out)),
                _ => None,
            })
            .unwrap_or_else(|| panic!("node {label:?} never closed"))
    }
}

fn exited(code: i32) -> ShellOutcome {
    ShellOutcome {
        end: ShellEnd::Exited(code),
        ..ShellOutcome::ok()
    }
}

// --- §7 statements ---------------------------------------------------------------------

#[test]
fn a_bare_block_scopes_its_locals() {
    let h = Harness::new("{\n  x := 1\n  $ echo #{x}\n}\nx := 2\n$ echo #{x}", "");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '1'", "echo '2'"]);
}

#[test]
fn locals_are_copies() {
    let h = Harness::new(
        "a := [ 1, 2 ]\nb := a\nb += [ 3 ]\n$ echo #{len(a)} #{len(b)}\nxs := [ 1 ]\ngrow(xs)\n$ echo #{len(xs)}",
        "grow :: proc(items: list[int]) {\n  items += [ 9 ]\n  $ echo #{len(items)}\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '2' '3'", "echo '2'", "echo '1'"]);
}

#[test]
fn assignment_mutates_through_the_holding_name() {
    let h = Harness::new(
        r#"m := { k: "a", keep: "z" }
name := "web-ui"
m.k = "b"
$ echo #{m.k}
m[name] = "c"
xs := [ 1, 2 ]
xs[0] = 7
grid := { row: [ 1, 2 ] }
grid.row[1] = 5
n := 1
n += 2
d := 5s
d -= 1500ms
delete_key(m, "k")
delete_key(m, "gone")
$ echo #{m.keep} #{m[name]} #{len(m)} #{xs[0]} #{grid.row[1]} #{n} #{d}"#,
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'b'", "echo 'z' 'c' '2' '7' '5' '3' '3500ms'"]
    );
}

#[test]
fn if_takes_the_first_true_branch() {
    let h = Harness::new(
        "pick(1)\npick(2)\npick(3)",
        "pick :: proc(n: int) {\n  if n == 1 {\n    $ echo one\n  } else if n == 2 {\n    $ echo two\n  } else {\n    $ echo other\n  }\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo one", "echo two", "echo other"]);
}

#[test]
fn for_iterates_lists_maps_and_ranges() {
    let h = Harness::new(
        r#"for v in [ "a", "b" ] {
  $ echo #{v}
}
for i, v in [ "x", "y" ] {
  $ echo #{i} #{v}
}
for k, v in { b: 1, B: 2, a: 3, "日本": 4 } {
  $ echo #{k} #{v}
}
for v in { b: 1, a: 3 } {
  $ echo #{v}
}
for _ in 0..<3 {
  $ echo tick
}
for i in 2..<4 {
  $ echo #{i}
}
for i in 5..<5 {
  $ echo never #{i}
}"#,
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'a'",
            "echo 'b'",
            "echo '0' 'x'",
            "echo '1' 'y'",
            // Byte-wise: `B` < `a` < `b` < `日本`.
            "echo 'B' '2'",
            "echo 'a' '3'",
            "echo 'b' '1'",
            "echo '日本' '4'",
            "echo '3'",
            "echo '1'",
            "echo tick",
            "echo tick",
            "echo tick",
            "echo '2'",
            "echo '3'",
        ]
    );
}

#[test]
fn for_evaluates_its_iterable_once() {
    let h = Harness::new(
        "xs := [ 1, 2 ]\nfor v in xs {\n  xs += [ v ]\n}\n$ echo #{len(xs)}\nn := 2\nfor _ in 0..<n {\n  n += 5\n  $ echo pass\n}\n$ echo #{n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '4'", "echo pass", "echo pass", "echo '12'"]
    );
}

#[test]
fn break_leaves_the_innermost_for() {
    let h = Harness::new(
        "for i in 0..<2 {\n  for j in 0..<5 {\n    if j == 1 {\n      break\n    }\n    $ echo #{i} #{j}\n  }\n  $ echo after #{i}\n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '0' '0'",
            "echo after '0'",
            "echo '1' '0'",
            "echo after '1'"
        ]
    );
}

#[test]
fn return_ends_a_proc_with_its_value() {
    let h = Harness::new(
        "$ echo #{first_big([ 3, 12, 40 ])} #{first_big([ 1 ])}\nmaybe(false)\nmaybe(true)",
        "first_big :: proc(xs: list[int]) -> int {\n  for x in xs {\n    if x > 10 {\n      return x\n    }\n  }\n  return -1\n}\n\nmaybe :: proc(go: bool) {\n  if !go {\n    return\n  }\n  $ echo went\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '12' '-1'", "echo went"]);
}

#[test]
fn bare_return_ends_a_slot_with_success() {
    let h = Harness::new(
        "done := true\n$ echo one\nif done {\n  return\n}\n$ echo two",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo one"]);
}

#[test]
fn fail_ends_the_run_with_its_reason() {
    let h = Harness::new("n := 3\n$ echo before\nfail \"#{n} tests failed: ünï\"", "");
    assert_eq!(h.run(), h.fault("fail ", "3 tests failed: ünï"));
    assert_eq!(h.commands.seen(), ["echo before"]);

    let bare = Harness::new("$ echo before\nfail", "");
    assert_eq!(bare.run(), bare.fault("    fail", "failed"));
}

#[test]
fn a_dollar_line_quotes_each_interpolation() {
    let h = Harness::new(
        "path := \"x/a b;c'd\"\nnote := \"line one\\nline two 日本\"\nempty := \"\"\n$ touch #{path} $AFKD_SCRATCH_DIR/*.ok\n$ printf %s #{note} #{empty}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    let touch = r"touch 'x/a b;c'\''d' $AFKD_SCRATCH_DIR/*.ok";
    assert_eq!(
        h.commands.seen(),
        [touch, "printf %s 'line one\nline two 日本' ''"]
    );
    let opened = h.opened();
    assert_eq!((opened[0].2, opened[0].3.as_str()), (NodeKind::Cmd, touch));
    assert_eq!(h.closed(touch).0, NodeStatus::Ok);
}

#[test]
fn a_failing_dollar_line_fails_the_run() {
    let h = Harness::new("$ make lint\n$ echo next", "");
    h.commands.push_outcome(CommandOutcome {
        status: CommandStatus::code(2),
        elapsed: Duration::from_millis(40),
        out: OutSize::Lines(7),
    });
    assert_eq!(
        h.run(),
        h.fault("make lint", "command failed: make lint (exit status 2)")
    );
    assert_eq!(h.commands.seen(), ["make lint"]);
    assert_eq!(
        h.closed("make lint"),
        (NodeStatus::Failed, 40, Some(OutSize::Lines(7)))
    );

    let killed = Harness::new("$ sleep 60\n$ echo next", "");
    killed.commands.push(CommandStatus::signalled());
    assert_eq!(
        killed.run(),
        killed.fault("sleep 60", "command failed: sleep 60 (killed by a signal)")
    );
    assert_eq!(killed.commands.seen(), ["sleep 60"]);
    assert_eq!(killed.closed("sleep 60").0, NodeStatus::Killed);
}

/// A runner that flips `stop` as the first command runs, as a service stop landing
/// mid-run would.
struct StopsOnFirstRun {
    stop: StopToken,
    inner: MockCommands,
}

impl CommandRunner for StopsOnFirstRun {
    fn run(&self, cmd: &str, ctx: &RunContext) -> CommandOutcome {
        self.stop.stop();
        self.inner.run(cmd, ctx)
    }

    fn spawn_detached(&self, cmd: &str, ctx: &RunContext) -> bool {
        self.inner.spawn_detached(cmd, ctx)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.inner.run_shell(req, ctx)
    }
}

#[test]
fn a_stop_ends_the_code_before_the_next_statement() {
    // Stopped before the run: not even the first statement runs.
    let h = Harness::new("$ echo a", "");
    let ctx = h.ctx();
    ctx.stop.stop();
    assert_eq!(h.run_over(&h.commands, &ctx), h.fault("echo a", "stopped"));
    assert!(h.commands.seen().is_empty());

    // Stopped inside a proc: the fault names the proc's next line.
    let h = Harness::new(
        "tidy()\n$ echo after",
        "tidy :: proc() {\n  $ echo a\n  $ echo b\n}\n",
    );
    let stop = StopToken::new();
    let commands = StopsOnFirstRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    assert_eq!(
        h.run_over(&commands, &h.ctx().with_stop(stop)),
        h.fault("echo b", "stopped")
    );
    assert_eq!(commands.inner.seen(), ["echo a"]);
}

#[test]
fn parallel_and_with_fail_until_their_card() {
    let h = Harness::new("parallel {\n  $ echo a\n  $ echo b\n}", "");
    assert_eq!(
        h.run(),
        h.fault("parallel", "`parallel` cannot run yet (lang-v2 §7.7)")
    );
    let h = Harness::new(
        "$ echo first\nwith sandbox(box) {\n  $ echo a\n}",
        "box :: sandbox {\n  network none\n}\n",
    );
    assert_eq!(
        h.run(),
        h.fault("with", "`with` cannot run yet (lang-v2 §7.8)")
    );
    assert_eq!(h.commands.seen(), ["echo first"]);
}

// --- §7.9: a failure fails the run when nothing uses it ------------------------------

#[test]
fn an_unused_failed_sh_fails_the_run() {
    let h = Harness::new("sh(\"make lint\")\n$ echo next", "");
    h.commands.push_shell(exited(1));
    assert_eq!(
        h.run(),
        h.fault("sh(", "command failed: make lint (exit status 1)")
    );
    assert!(h.commands.seen().is_empty(), "the next line must not run");
}

#[test]
fn a_read_failed_sh_does_not() {
    let h = Harness::new(
        "if sh(\"cargo test\").ok {\n  $ echo yes\n} else {\n  $ echo no\n}",
        "",
    );
    h.commands.push_shell(exited(101));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo no"]);
}

#[test]
fn an_assigned_failed_sh_does_not() {
    let h = Harness::new("r := sh(\"cargo test\")\n$ echo #{r.code} #{r.error}", "");
    h.commands.push_shell(exited(1));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '1' 'exit status 1'"]);
}

#[test]
fn other_failures_always_fail() {
    // A failing proc: its fault reaches the caller unchanged, naming the proc's line.
    let h = Harness::new(
        "boom()\n$ echo after",
        "boom :: proc() {\n  $ echo in\n  fail \"boom\"\n}\n",
    );
    assert_eq!(h.run(), h.fault("fail \"boom\"", "boom"));
    assert_eq!(h.commands.seen(), ["echo in"]);
    assert_eq!(h.closed("boom").0, NodeStatus::Failed);

    let cases = [
        (
            "xs := [ 1, 2 ]\n$ echo #{xs[5]}",
            "index 5 is out of range for a list of 2 items",
        ),
        ("m := { a: 1 }\n$ echo #{m.missing}", "no key \"missing\""),
        (
            "m := { a: 1 }\nkey := \"日本\"\n$ echo #{m[key]}",
            "no key \"日本\"",
        ),
        ("zero := 0\n$ echo #{1 / zero}", "division by zero"),
        (
            "big := 9223372036854775807\n$ echo #{big + 1}",
            "integer overflow",
        ),
    ];
    for (body, message) in cases {
        let h = Harness::new(body, "");
        assert_eq!(h.run(), h.fault("$ echo", message), "{body}");
        assert!(h.commands.seen().is_empty());
    }

    // A timeout on a call nothing uses.
    let h = Harness::new("sh(\"make slow\", timeout=5s)", "");
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::TimedOut,
        ..ShellOutcome::ok()
    });
    assert_eq!(
        h.run(),
        h.fault("sh(", "command failed: make slow (timed out after 5s)")
    );
}

#[test]
fn a_timed_out_assigned_sh_is_a_result() {
    let h = Harness::new(
        "r := sh(\"make slow\", timeout=5s)\n$ echo #{r.ok} #{r.code} #{r.error}",
        "",
    );
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::TimedOut,
        elapsed: Duration::from_secs(5),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' '-1' 'timed out after 5s'"]
    );
    assert_eq!(h.closed("make slow").0, NodeStatus::Killed);
}

// --- Results and trace nodes -----------------------------------------------------------

#[test]
fn sh_returns_a_result() {
    let h = Harness::new(
        "r := sh(\"cargo test\")\n$ printf %s #{r.ok} #{r.code} #{r.stdout} #{r.stderr} #{r.error} #{r.duration}\nk := sh(\"serve\")\n$ echo #{k.ok} #{k.code} #{k.error}\nf := sh(\"x\")\n$ echo #{f.code} #{f.error} #{f.stdout}",
        "",
    );
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(3),
        elapsed: Duration::from_millis(1500),
        out: OutSize::Lines(3),
        stdout: "first line\n日本語 ✓ it's\n".into(),
        stderr: "warn: ünïcode\n".into(),
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Signalled(15),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::HostFailure("could not launch /bin/sh: No such file or directory".into()),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'false' '3' 'first line\n日本語 ✓ it'\\''s\n' 'warn: ünïcode\n' 'exit status 3' '1500ms'",
            "echo 'false' '-1' 'killed by SIGTERM'",
            "echo '-1' 'could not launch /bin/sh: No such file or directory' ''",
        ]
    );
    assert_eq!(
        h.closed("cargo test"),
        (NodeStatus::Failed, 1500, Some(OutSize::Lines(3)))
    );
    assert_eq!(h.closed("serve").0, NodeStatus::Killed);
    assert_eq!(h.closed("x").0, NodeStatus::Failed);
}

#[test]
fn sh_passes_its_options() {
    let h = Harness::new(
        r#"sh("a", capture=false, timeout=10m)
sh("b", detached=true)
sh("c", cwd="web", env={ A: "1", "B-2": "日本" })
sh("d", cwd="/srv/ünï")
sh("e")"#,
        "",
    );
    let base = BTreeMap::from([("BASE".to_string(), "x".to_string())]);
    let ctx = h.ctx().with_env(&base);
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let shells = h.commands.shells();
    let reqs: Vec<&ShellRequest> = shells.iter().map(|call| &call.req).collect();
    let req = |cmd: &str| ShellRequest {
        cmd: cmd.into(),
        cwd: None,
        timeout: None,
        capture: true,
        detached: false,
    };
    assert_eq!(
        reqs,
        [
            &ShellRequest {
                capture: false,
                timeout: Some(Duration::from_secs(600)),
                ..req("a")
            },
            &ShellRequest {
                detached: true,
                ..req("b")
            },
            &ShellRequest {
                cwd: Some(PathBuf::from("/work/web")),
                ..req("c")
            },
            &ShellRequest {
                cwd: Some(PathBuf::from("/srv/ünï")),
                ..req("d")
            },
            // Every default: no cwd, so the run's own dir (§19.3), captured, no limit.
            &req("e"),
        ]
    );
    let overlaid = BTreeMap::from([
        ("A".to_string(), "1".to_string()),
        ("B-2".to_string(), "日本".to_string()),
        ("BASE".to_string(), "x".to_string()),
    ]);
    assert_eq!(shells[2].extra_env, overlaid);
    for call in [&shells[0], &shells[4]] {
        assert_eq!(call.extra_env, base);
        assert_eq!(call.working_dir, PathBuf::from("/work"));
    }
}

#[test]
fn a_detached_sh_is_ok_once_launched() {
    let h = Harness::new(
        "r := sh(\"serve --port 8080\", detached=true)\n$ echo #{r.ok} #{r.code} #{r.error}",
        "",
    );
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Launched,
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' '0' ''"]);
    assert_eq!(h.closed("serve --port 8080"), (NodeStatus::Ok, 0, None));
}

#[test]
fn proc_calls_are_workflow_nodes() {
    let main = service(
        "tidy(\"web\")\ntidy(\"docs ✓\", 3, verbose=true)\nlib.tidy()",
        "\ntidy :: proc(dir: string, tries := 2, ~verbose: bool = false) {\n  $ echo #{dir} #{tries} #{verbose}\n}\n",
    )
    .replacen("package main\n", "package main\n\nimport \"lib\"\n", 1);
    let h = Harness::files(&[
        ("afkd.conf", &main),
        (
            "lib/lib.conf",
            "package lib\n\ntidy :: proc() {\n  $ echo lib\n  r := sh(\"make lint\")\n}\n",
        ),
    ]);
    h.commands.push_shell(exited(2));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'web' '2' 'false'",
            "echo 'docs ✓' '3' 'true'",
            "echo lib"
        ]
    );
    let opened = h.opened();
    let labels: Vec<(NodeKind, &str)> = opened
        .iter()
        .map(|(_, _, kind, label)| (*kind, label.as_str()))
        .collect();
    assert_eq!(
        labels,
        [
            (NodeKind::Workflow, "tidy"),
            (NodeKind::Cmd, "echo 'web' '2' 'false'"),
            (NodeKind::Workflow, "tidy"),
            (NodeKind::Cmd, "echo 'docs ✓' '3' 'true'"),
            (NodeKind::Workflow, "lib.tidy"),
            (NodeKind::Cmd, "echo lib"),
            (NodeKind::Cmd, "make lint"),
        ]
    );
    // Each proc node is a root of the slot; its commands are its children.
    let parent = |i: usize| opened[i].1;
    assert_eq!(parent(0), None);
    assert_eq!(parent(1), Some(opened[0].0));
    assert_eq!(parent(4), None);
    assert_eq!(parent(5), Some(opened[4].0));
    assert_eq!(parent(6), Some(opened[4].0));
    // A used failed `sh` fails its own node, not its proc's.
    assert_eq!(h.closed("make lint").0, NodeStatus::Failed);
    assert_eq!(h.closed("lib.tidy").0, NodeStatus::Ok);
}

#[test]
fn coalesce_supplies_a_missing_key() {
    let h = Harness::new(
        "m := { a: 1 }\nname := \"b\"\n$ echo #{m.k ?? 3} #{m[name] ?? 4} #{m.a ?? 9}\nr := m.a ?? sh(\"never\").code\n$ echo #{r}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '3' '4' '1'", "echo '1'"]);
    assert!(
        h.commands.shells().is_empty(),
        "a present left side leaves the right unevaluated"
    );
}

/// Expressions the constant evaluator folds at load and the evaluator computes at
/// run time, from one fixture: the two must read the same.
const PARITY: [&str; 16] = [
    "7 / -2",
    "-7 / 2",
    "9223372036854775806 + 1",
    "-9223372036854775807 - 1",
    "3 * -4",
    "90m + 30s",
    "-(5s)",
    "1h - 90m",
    "\"b\" < \"a\"",
    "\"é\" < \"z\"",
    "[ 1 ] + [ 2 ] == [ 1, 2 ]",
    "[ 1, 2 ] != [ 2, 1 ]",
    "{ a: [ 1, 2 ] } == { a: [ 1, 2 ] }",
    "\"x\" in { x: 1 }",
    "3 in [ 1, 2, 3 ]",
    "!(2 * 3 == 6) || 2 <= 2 && 3 > 4",
];

#[test]
fn runtime_arithmetic_matches_the_constant_folder() {
    let consts: String = PARITY
        .iter()
        .enumerate()
        .map(|(i, expr)| format!("C{i} :: {expr}\n"))
        .collect();
    let body: String = PARITY
        .iter()
        .enumerate()
        .map(|(i, expr)| format!("v{i} := {expr}\n$ echo #{{C{i}}}\n$ echo #{{v{i}}}\n"))
        .collect();
    let h = Harness::new(&body, &consts);
    assert_eq!(h.run(), Signal::Proceed);
    let seen = h.commands.seen();
    assert_eq!(seen.len(), 2 * PARITY.len());
    for (expr, pair) in PARITY.iter().zip(seen.chunks(2)) {
        assert_eq!(pair[0], pair[1], "{expr}");
    }
    assert_eq!(seen[0], "echo '-3'");
    assert_eq!(seen[10], "echo '5430s'");

    // The faults read the same at load and at run time.
    for (fold, local, run) in [
        (
            "9223372036854775807 + 1",
            "big := 9223372036854775807",
            "big + 1",
        ),
        ("1 / 0", "zero := 0", "1 / zero"),
        (
            "2562047788015h + 2562047788015h",
            "long := 2562047788015h",
            "long + long",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = service("$ true", &format!("BAD :: {fold}\n"));
        let errors = lowered(dir.path(), &[("afkd.conf", &src)]).unwrap_err();
        let at_load = errors
            .lines()
            .next()
            .and_then(|l| l.split("error: ").nth(1))
            .unwrap_or_else(|| panic!("{fold}: {errors}"));
        let h = Harness::new(&format!("{local}\n$ echo #{{{run}}}"), "");
        assert_eq!(h.run(), h.fault("$ echo", at_load), "{fold}");
    }
}

#[test]
fn deferred_run_values_resolve_per_run() {
    let src = service(
        r##"p := "#{run.scratch_dir}/x y"
$ ls #{p} #{run.id}
$ ls #{C.dir ?? "x"}
$ ls #{D}
$ ls #{E.c ?? run.claim}"##,
        "C :: { dir: run.scratch_dir }\nD :: C.dir ?? \"x\"\nE :: { c: run.scratch_dir }\n",
    )
    .replacen(
        "package main\n",
        "package main\n\nimport \"@test/kanban\"\n",
        1,
    )
    .replacen("service(manual)", "service(kanban)", 1);
    let h = Harness::files(&[("afkd.conf", &src)]);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "ls '/scratch/run1/x y' 'run1'",
            "ls '/scratch/run1'",
            "ls '/scratch/run1'",
            // The unclaimed run's `run.claim`, on the unused right side, is never read.
            "ls '/scratch/run1'",
        ]
    );

    // Under a claiming trigger: the claim when the run has one, else a fault.
    let src = service("$ echo #{run.claim}", "")
        .replacen(
            "package main\n",
            "package main\n\nimport \"@test/kanban\"\n",
            1,
        )
        .replacen("service(manual)", "service(kanban)", 1);
    let claim = Harness::files(&[("afkd.conf", &src)]);
    assert_eq!(
        claim.run(),
        claim.fault("$ echo", "run.claim: this run claimed nothing")
    );
    let mut ctx = claim.ctx();
    ctx.claim = Some("card 42: fix ünï".into());
    assert_eq!(claim.run_over(&claim.commands, &ctx), Signal::Proceed);
    assert_eq!(claim.commands.seen(), ["echo 'card 42: fix ünï'"]);
}

#[test]
fn self_names_the_running_service() {
    let h = Harness::new(
        "$ notify #{self.name}\nif self == site {\n  $ echo mine\n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["notify 'site'", "echo mine"]);

    let outside = RunContext::new("/work", "/scratch/run1", RunToken::new("run1"));
    assert_eq!(
        h.run_over(&h.commands, &outside),
        h.fault("notify", "self is not available outside a service run")
    );
}

#[test]
fn a_proc_with_parameters_is_called_from_code_only() {
    let h = Harness::new(
        "$ true",
        "tidy :: proc(dir: string) {\n  $ echo #{dir}\n}\n",
    );
    let tidy = h
        .config
        .workflows
        .iter()
        .find(|w| w.name == "tidy")
        .unwrap();
    assert!(matches!(tidy.steps.as_slice(), [Step::Code { .. }]));
    assert_eq!(
        h.run_steps(&h.commands, &tidy.steps, &h.ctx()),
        h.fault("tidy ::", "a proc takes parameters: call it from code")
    );
    assert!(h.commands.seen().is_empty());
}
