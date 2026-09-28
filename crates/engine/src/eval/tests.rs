//! Small v2 programs, loaded, checked, built and lowered for real, then run through
//! the interpreter's `Step::Code` arm over the test doubles: one test per §7
//! statement and per §7.9 row, plus results, trace nodes and §6's runtime values, one
//! per `reply` field (§9.3) and one per std function (§14).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use afkd_config::{Config, Queue, Step};
use afkd_lang::schema::{KindSchema, PluginSchema, Schema, Schemas};
use afkd_lang::{CheckOptions, InstalledPlugin, LoadOptions, PluginShape, ResolveOptions};

use crate::clock::{Clock, WaitOutcome};
use crate::command::{
    CommandOutcome, CommandRunner, CommandStatus, NoopPluginCommands, ShellEnd, ShellOutcome,
    ShellRequest,
};
use crate::context::{RunContext, RunToken};
use crate::control::{
    control_channel, ControlHandle, ControlRequest, ControlScope, LifecycleOutcome, ServiceControl,
};
use crate::filesystem::FileSystem;
use crate::interp::Interpreter;
use crate::logclock::EpochLogClock;
use crate::run_ref;
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::SkillPrep;
use crate::step::RunFacts;
use crate::sync::StopToken;
use crate::testutil::{
    FakeClock, MockCommands, MockFs, MockProcessGroups, MockWorktrees, RecordingReporter,
    RecordingWorker, Tick,
};
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceSink};
use crate::worker::RunOutcome;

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

/// A [`Clock`] whose `now` moves on by `step` at each read, so a span measured across
/// one call is `step`, and whose waits are a [`FakeClock`]'s.
struct SteppingClock {
    inner: FakeClock,
    step: Duration,
    reads: Mutex<u32>,
}

impl SteppingClock {
    fn new(ticks: impl IntoIterator<Item = Tick>, step: Duration) -> Self {
        Self {
            inner: FakeClock::new(ticks),
            step,
            reads: Mutex::new(0),
        }
    }
}

impl Clock for SteppingClock {
    fn now(&self) -> Instant {
        let mut reads = self.reads.lock().unwrap_or_else(|p| p.into_inner());
        *reads += 1;
        self.inner.now() + self.step * *reads
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        self.inner.wait(dur, stop)
    }
}

/// A lowered program and the doubles its `site` runs over.
struct Harness {
    dir: tempfile::TempDir,
    config: Config,
    commands: MockCommands,
    trace: Arc<RecordingTrace>,
    /// The agents' worker, recording each task it is handed.
    worker: RecordingWorker,
    /// What `fs.*` sees.
    fs: MockFs,
    /// Stands still unless a test gives it a step.
    clock: SteppingClock,
    /// What the run reported, `daemon.*` and `queue.*` among it.
    reporter: Arc<RecordingReporter>,
    /// The declared queues the interpreter is given: the program's, unless a test
    /// takes them away.
    queues: Vec<Queue>,
    worktrees: MockWorktrees,
    process: MockProcessGroups,
    sandboxes: Vec<(String, SandboxPolicy)>,
    skill_prep: SkillPrep,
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
        let queues = config.queues.clone();
        Self {
            dir,
            config,
            commands: MockCommands::new(),
            trace: Arc::default(),
            worker: RecordingWorker::new(),
            fs: MockFs::new(),
            clock: SteppingClock::new([], Duration::ZERO),
            reporter: RecordingReporter::shared(),
            queues,
            worktrees: MockWorktrees::new(),
            process: MockProcessGroups::new(),
            sandboxes: Vec::new(),
            skill_prep: SkillPrep::default(),
        }
    }

    /// The run's context: `/work`, `/scratch/run1`, service `site`, traced and
    /// reported.
    fn ctx(&self) -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
            .with_service("site")
            .with_trace(TraceHandle::new(
                Arc::clone(&self.trace) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(EpochLogClock),
            ))
            .with_report(self.reporter.handle("site"))
    }

    /// [`Self::ctx`] with a control handle on a fresh channel, and the channel's
    /// receiving end, where the supervisor would be.
    fn controlled(&self) -> (RunContext, Receiver<ControlRequest>) {
        let (sender, rx) = control_channel();
        (self.ctx().with_control(ControlHandle::new(sender)), rx)
    }

    fn run(&self) -> Signal {
        self.run_over(&self.commands, &self.ctx())
    }

    /// Runs `site`'s `on_run` through the interpreter, over `commands`, in `ctx`.
    fn run_over(&self, commands: &(dyn CommandRunner + Sync), ctx: &RunContext) -> Signal {
        self.run_steps(commands, &self.service("site").on_trigger, ctx)
    }

    fn run_steps(
        &self,
        commands: &(dyn CommandRunner + Sync),
        steps: &[Step],
        ctx: &RunContext,
    ) -> Signal {
        self.interp(commands).run(steps, ctx)
    }

    /// Runs `site`'s `on_run` in `ctx`, collecting the run's facts.
    fn facts(&self, ctx: &RunContext) -> RunFacts {
        self.interp(&self.commands)
            .run_collecting(&self.service("site").on_trigger, ctx)
    }

    /// The interpreter over this harness's doubles and the program's registries.
    fn interp<'a>(&'a self, commands: &'a (dyn CommandRunner + Sync)) -> Interpreter<'a> {
        Interpreter::new(
            &self.worker,
            commands,
            &NoopPluginCommands,
            &self.fs,
            &self.worktrees,
            &self.config.workflows,
            &self.config.agents,
            &self.process,
            &self.clock,
            &self.sandboxes,
            &self.skill_prep,
        )
        .with_queues(&self.queues)
    }

    #[track_caller]
    fn service(&self, name: &str) -> &afkd_config::Service {
        self.config
            .services
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no service {name}"))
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

// --- §9.3 agent sends and their `reply` ------------------------------------------------

/// A claude agent and a codex one, beside `site`.
const AGENTS: &str = "\nbuilder :: agent(claude) {\n  timeout 20m\n}\n\nreviewer :: agent(codex) {\n  timeout 5m\n}\n";

/// A finished run reporting `turns`, `cost`, its final `text` and `session`.
fn finished(
    turns: Option<u32>,
    cost: Option<f64>,
    text: &str,
    session: Option<&str>,
) -> RunOutcome {
    RunOutcome::Finished {
        turns,
        cost,
        tokens: None,
        text: text.to_string(),
        session: session.map(str::to_string),
    }
}

#[test]
fn a_send_hands_the_agent_its_prompt_in_the_current_directory() {
    let h = Harness::new(
        "attempt := 2\nr := builder <- \"implement task.md\\ntry #{attempt} — it's ünï 日本\"\n$ echo #{r.ok}",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    let tasks = h.worker.tasks();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(task.prompt, "implement task.md\ntry 2 — it's ünï 日本");
    assert_eq!(
        (task.agent_name.as_str(), task.worker_kind.as_str()),
        ("builder", "claude")
    );
    assert_eq!(task.working_dir, PathBuf::from("/work"));
    assert_eq!(task.scratch_dir, Some(PathBuf::from("/scratch/run1")));
    assert_eq!(task.service_name.as_deref(), Some("site"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
}

#[test]
fn reply_ok_is_whether_the_agent_finished() {
    let h = Harness::new(
        "a := builder <- \"one\"\nb := builder <- \"two\"\n$ echo #{a.ok} #{b.ok}",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::Unfinished);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' 'false'"]);
}

#[test]
fn reply_text_is_the_final_message_verbatim() {
    let h = Harness::new(
        "r := builder <- \"is it safe?\"\n$ printf %s #{r.text}\nf := builder <- \"again\"\n$ printf %s #{f.text}",
        AGENTS,
    );
    let text = "yes\n\nThe diff renames `ünï` — it's safe ✓ 日本";
    h.worker.push(finished(Some(3), None, text, None));
    h.worker.push(RunOutcome::NoReply);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'yes\n\nThe diff renames `ünï` — it'\\''s safe ✓ 日本'",
            // A failed send has no text.
            "printf %s ''",
        ]
    );
}

#[test]
fn reply_duration_is_the_sends_span() {
    let mut h = Harness::new("r := builder <- \"go\"\n$ echo #{r.duration}", AGENTS);
    h.clock = SteppingClock::new([], Duration::from_secs(2));
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '2s'"]);
    assert_eq!(h.closed("builder").1, 2000);
}

#[test]
fn reply_error_says_why_the_agent_did_not_finish() {
    let h = Harness::new(
        "for _ in 0..<6 {\n  r := builder <- \"go\"\n  $ echo #{r.ok} #{r.error}\n}",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::CutShort);
    h.worker.push(RunOutcome::NoReply);
    h.worker.push(RunOutcome::Unfinished);
    h.worker.push(RunOutcome::Abandoned { pending: 2 });
    // The sixth finds the script empty: the worker's own error.
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' ''",
            // The agent's own `timeout`, in the language's spelling.
            "echo 'false' 'timed out after 20m'",
            "echo 'false' 'no reply'",
            "echo 'false' 'stopped at its turn limit'",
            "echo 'false' 'ended with 2 background tasks running'",
            "echo 'false' 'mock worker has no scripted outcome left for this task'",
        ]
    );
    assert_eq!(h.worker.tasks().len(), 6);
}

#[test]
fn reply_cost_reads_as_v1s_run_cost() {
    let h = Harness::new(
        "a := builder <- \"one\"\nb := builder <- \"two\"\nc := builder <- \"three\"\n$ echo #{a.cost} #{b.cost} #{c.cost}",
        AGENTS,
    );
    h.worker.push(finished(Some(1), Some(0.4219), "", None));
    h.worker.push(finished(Some(1), None, "", None));
    h.worker.push(RunOutcome::NoReply);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '$0.42' '$0.00' '$0.00'"]);
}

#[test]
fn reply_turns_counts_the_agents_turns() {
    let h = Harness::new(
        "a := builder <- \"plan\"\nb := reviewer <- \"review\"\nc := builder <- \"again\"\n$ echo #{a.turns} #{b.turns} #{c.turns}",
        AGENTS,
    );
    h.worker.push(finished(Some(7), None, "", None));
    // What the codex worker reports for its one `exec`.
    h.worker.push(finished(Some(1), None, "", None));
    h.worker.push(finished(None, None, "", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '7' '1' '0'"]);
    let kinds: Vec<String> = h
        .worker
        .tasks()
        .into_iter()
        .map(|t| t.worker_kind)
        .collect();
    assert_eq!(kinds, ["claude", "codex", "claude"]);
}

#[test]
fn reply_session_is_the_conversation_or_empty() {
    let h = Harness::new(
        "a := builder <- \"one\"\nb := reviewer <- \"two\"\nc := builder <- \"three\"\n$ echo #{a.session} #{b.session} #{c.session}",
        AGENTS,
    );
    h.worker.push(finished(
        Some(1),
        None,
        "",
        Some("5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2"),
    ));
    h.worker.push(finished(
        Some(1),
        None,
        "",
        Some("0199a213-81c0-7800-8aa1-bbab2a035a53"),
    ));
    h.worker.push(finished(Some(1), None, "", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2' '0199a213-81c0-7800-8aa1-bbab2a035a53' ''"]
    );
}

#[test]
fn a_failed_send_as_a_statement_fails_the_run() {
    let h = Harness::new("builder <- \"fix the build ✓\"\n$ echo next", AGENTS);
    h.worker.push(RunOutcome::NoReply);
    assert_eq!(
        h.run(),
        h.fault("builder <-", "agent builder did not finish: no reply")
    );
    assert!(h.commands.seen().is_empty(), "the next line must not run");
    assert_eq!(h.closed("builder").0, NodeStatus::Failed);

    // A finished one does not.
    let ok = Harness::new("builder <- \"fix the build\"\n$ echo next", AGENTS);
    ok.worker.push(RunOutcome::finished());
    assert_eq!(ok.run(), Signal::Proceed);
    assert_eq!(ok.commands.seen(), ["echo next"]);
}

#[test]
fn an_assigned_failed_send_does_not() {
    let h = Harness::new(
        "r := builder <- \"fix it\"\nif !r.ok {\n  $ echo #{r.error}\n}",
        AGENTS,
    );
    h.worker.push(RunOutcome::CutShort);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'timed out after 20m'"]);
}

#[test]
fn a_send_read_through_ok_does_not() {
    let h = Harness::new(
        "if (builder <- \"fix it\").ok {\n  $ echo yes\n} else {\n  $ echo no\n}",
        AGENTS,
    );
    h.worker.push(RunOutcome::Unfinished);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo no"]);
}

#[test]
fn session_run_claim_keys_by_claim_and_service() {
    let src = service("r := builder <- \"groom the card\"\n$ echo #{r.ok}", "")
        .replacen(
            "package main\n",
            "package main\n\nimport \"@test/kanban\"\n",
            1,
        )
        .replacen("service(manual)", "service(kanban)", 1)
        + "\nbuilder :: agent(claude) {\n  session run.claim\n}\n";
    let h = Harness::files(&[("afkd.conf", &src)]);
    // The key the claude and codex workers resolve against the task's claim.
    let builder = h
        .config
        .agents
        .iter()
        .find(|a| a.name == "builder")
        .unwrap();
    assert_eq!(builder.settings.scalar("session"), Ok("@{run:thread}"));
    let mut ctx = h.ctx();
    ctx.claim = Some("card 42: fix ünï".into());
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let task = &h.worker.tasks()[0];
    assert_eq!(task.claim.as_deref(), Some("card 42: fix ünï"));
    assert_eq!(task.service_name.as_deref(), Some("site"));
    assert_eq!(task.agent_name, "builder");
}

#[test]
fn a_send_is_an_agent_node_whose_usage_folds_into_the_run() {
    let h = Harness::new(
        "builder <- \"top\"\nask()",
        &format!("{AGENTS}\nask :: proc() {{\n  r := reviewer <- \"from a proc\"\n  $ echo #{{r.turns}}\n}}\n"),
    );
    h.worker.push(RunOutcome::Finished {
        turns: Some(3),
        cost: Some(0.25),
        tokens: Some(1000),
        text: String::new(),
        session: None,
    });
    h.worker.push(RunOutcome::Finished {
        turns: Some(1),
        cost: None,
        tokens: Some(24_885),
        text: String::new(),
        session: None,
    });
    let facts = h.facts(&h.ctx());
    assert_eq!(facts.outcome, Signal::Proceed);
    assert_eq!(
        (facts.cost, facts.turns, facts.tokens),
        (0.25, Some(4), Some(25_885))
    );
    let opened = h.opened();
    let labels: Vec<(NodeKind, &str)> = opened
        .iter()
        .map(|(_, _, kind, label)| (*kind, label.as_str()))
        .collect();
    assert_eq!(
        labels,
        [
            (NodeKind::Agent, "builder"),
            (NodeKind::Workflow, "ask"),
            (NodeKind::Agent, "reviewer"),
            (NodeKind::Cmd, "echo '1'"),
        ]
    );
    // The top send is a root of the slot; the proc's send is the proc's child.
    assert_eq!(opened[0].1, None);
    assert_eq!(opened[2].1, Some(opened[1].0));
    // Each agent node closes with its envelope's usage.
    let usage = |label: &str| {
        let (id, ..) = opened.iter().find(|(_, _, _, l)| l == label).unwrap();
        h.events()
            .into_iter()
            .find_map(|ev| match ev {
                TraceEvent::Closed {
                    id: closed,
                    cost,
                    turns,
                    tokens,
                    ..
                } if closed == *id => Some((cost, turns, tokens)),
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(usage("builder"), (Some(0.25), Some(3), Some(1000)));
    assert_eq!(usage("reviewer"), (None, Some(1), Some(24_885)));
}

/// Parity: a `reply`'s `cost` and `turns` read exactly as v1's `@{run:cost}` and
/// `@{run:turns}` render the same run's facts, over one fixture of adversarial
/// envelopes: rounding edges, absent fields, a huge count.
#[test]
fn reply_cost_and_turns_read_as_the_runs_cost_and_turns() {
    let envelopes = [
        (Some(0.4219), Some(7)),
        (None, None),
        (Some(0.005), Some(1)),
        (Some(0.0), Some(0)),
        (Some(12_345.678_9), Some(u32::MAX)),
        (Some(1e-9), None),
    ];
    for (cost, turns) in envelopes {
        let h = Harness::new(
            "r := builder <- \"go\"\n$ echo #{r.cost} #{r.turns}",
            AGENTS,
        );
        h.worker.push(finished(turns, cost, "", None));
        let facts = h.facts(&h.ctx());
        let v1 = run_ref::substitute("echo '@{run:cost}' '@{run:turns}'", &facts);
        assert_eq!(h.commands.seen(), [v1], "{cost:?} {turns:?}");
    }
}

// --- §14 std functions -----------------------------------------------------------------

#[test]
fn fs_read_reads_a_file_against_the_current_directory() {
    let h = Harness::new(
        "p := fs.read(\"prompts/40 commit ✓.md\")\n$ printf %s #{p}\nbuilder <- fs.read(\"/etc/afkd/prompt.md\")\n$ echo #{fs.read(\"gone.md\")}",
        AGENTS,
    );
    h.fs.put("/work/prompts/40 commit ✓.md", "line one\nünï 日本 it's\n");
    h.fs.put("/etc/afkd/prompt.md", "commit the work\n\nthen stop");
    h.worker.push(RunOutcome::finished());
    assert_eq!(
        h.run(),
        h.fault(
            "gone.md",
            "fs.read: cannot read /work/gone.md: no such file"
        )
    );
    assert_eq!(
        h.commands.seen(),
        ["printf %s 'line one\nünï 日本 it'\\''s\n'"]
    );
    assert_eq!(h.worker.tasks()[0].prompt, "commit the work\n\nthen stop");
}

/// A tree under `/work`: `web/` holding `index.html`, and `notes ünï.txt`.
fn tree(h: &Harness) {
    h.fs.mkdir("/work/web");
    h.fs.put("/work/web/index.html", "<p>日本</p>");
    h.fs.put("/work/notes ünï.txt", "");
}

#[test]
fn fs_is_file_answers_for_a_regular_file() {
    let h = Harness::new(
        "$ echo #{fs.is_file(\"web/index.html\")} #{fs.is_file(\"notes ünï.txt\")} #{fs.is_file(\"web\")} #{fs.is_file(\"gone\")}",
        "",
    );
    tree(&h);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' 'true' 'false' 'false'"]);
    // A predicate is no node of its own.
    assert_eq!(h.opened().len(), 1);
}

#[test]
fn fs_is_dir_answers_for_a_directory() {
    let h = Harness::new(
        "$ echo #{fs.is_dir(\"web\")} #{fs.is_dir(\"/work/web\")} #{fs.is_dir(\"web/index.html\")} #{fs.is_dir(\"gone\")}",
        "",
    );
    tree(&h);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' 'true' 'false' 'false'"]);
}

#[test]
fn fs_exists_answers_for_anything() {
    let h = Harness::new(
        "$ echo #{fs.exists(\"web\")} #{fs.exists(\"notes ünï.txt\")} #{fs.exists(\"\")} #{fs.exists(\"gone ünï\")}",
        "",
    );
    tree(&h);
    h.fs.mkdir("/work");
    assert_eq!(h.run(), Signal::Proceed);
    // `""` is the current directory itself.
    assert_eq!(h.commands.seen(), ["echo 'true' 'true' 'true' 'false'"]);
}

#[test]
fn fs_make_dir_makes_a_directory() {
    let h = Harness::new(
        "a := fs.make_dir(\"out/ünï 日本\", parents=true)\nb := fs.make_dir(\"logs/today\")\n$ echo #{a.ok} #{a.code} #{b.ok} #{b.code} #{b.error}\nfs.make_dir(\"logs/today\")\n$ echo never",
        "",
    );
    assert_eq!(
        h.run(),
        h.fault(
            "    fs.make_dir(\"logs",
            "could not create logs/today: parent missing"
        )
    );
    assert_eq!(
        h.commands.seen(),
        ["echo 'true' '0' 'false' '-1' 'could not create logs/today: parent missing'"]
    );
    assert!(h.fs.is_dir(Path::new("/work/out/ünï 日本")));
    assert_eq!(h.opened()[0].2, NodeKind::Fs);
    assert_eq!(h.closed("create_dir out/ünï 日本").0, NodeStatus::Ok);
    assert_eq!(h.closed("create_dir logs/today").0, NodeStatus::Failed);
}

#[test]
fn fs_remove_file_removes_a_file() {
    let h = Harness::new(
        "a := fs.remove_file(\"gone.txt\")\nb := fs.remove_file(\"gone.txt\", force=true)\nc := fs.remove_file(\"notes ünï.txt\")\nd := fs.remove_file(\"web\", force=true)\n$ echo #{a.ok} #{a.error} #{b.ok} #{c.ok} #{d.ok} #{d.error}",
        "",
    );
    tree(&h);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' 'file not found: gone.txt' 'true' 'true' 'false' 'not a file: web'"]
    );
    assert_eq!(
        h.fs.deleted(),
        [
            PathBuf::from("/work/gone.txt"),
            PathBuf::from("/work/gone.txt"),
            PathBuf::from("/work/notes ünï.txt"),
        ]
    );
}

#[test]
fn fs_remove_dir_removes_a_directory() {
    let h = Harness::new(
        "a := fs.remove_dir(\"web\")\nb := fs.remove_dir(\"web\", recursive=true)\nc := fs.remove_dir(\"web\")\nd := fs.remove_dir(\"web\", force=true)\n$ echo #{a.ok} #{a.error} #{b.ok} #{c.error} #{d.ok} #{fs.exists(\"web/index.html\")}",
        "",
    );
    tree(&h);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' 'could not delete web: directory not empty' 'true' 'directory not found: web' 'true' 'false'"]
    );
}

#[test]
fn git_fetch_runs_git_fetch() {
    let h = Harness::new(
        "r := git.fetch(\"origin\", \"feat/ünï it's\")\n$ echo #{r.ok} #{r.code}\ngit.fetch(\"origin\", \"feat/ünï it's\")\n$ echo never",
        "",
    );
    h.commands.push_shell(ShellOutcome::ok());
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(128),
        stderr: "fatal: couldn't find remote ref feat/ünï it's\n".into(),
        ..ShellOutcome::ok()
    });
    let line = "git fetch 'origin' 'feat/ünï it'\\''s'";
    assert_eq!(
        h.run(),
        h.fault(
            "    git.fetch",
            &format!("command failed: {line} (exit status 128)")
        )
    );
    assert_eq!(h.commands.seen(), ["echo 'true' '0'"]);
    let shells = h.commands.shells();
    assert_eq!(
        shells[0].req,
        ShellRequest {
            cmd: line.into(),
            cwd: None,
            timeout: None,
            capture: true,
            detached: false,
        }
    );
    assert_eq!(shells[0].working_dir, PathBuf::from("/work"));
    assert_eq!(h.opened()[0].2, NodeKind::Cmd);
    assert_eq!(h.opened()[0].3, line);
}

#[test]
fn git_is_merged_asks_merge_base() {
    let h = Harness::new(
        "$ echo #{git.is_merged(\"feat/ünï\", into=\"master\")} #{git.is_merged(\"abc123\", into=\"master\")}\n$ echo #{git.is_merged(\"nope\", into=\"master\")}",
        "",
    );
    h.commands.push_shell(ShellOutcome::ok());
    h.commands.push_shell(exited(1));
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(128),
        stderr: "fatal: Not a valid object name nope\n".into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(
        h.run(),
        h.fault(
            "\"nope\"",
            "git.is_merged: exit status 128: fatal: Not a valid object name nope"
        )
    );
    assert_eq!(h.commands.seen(), ["echo 'true' 'false'"]);
    let cmds: Vec<String> = h.commands.shells().into_iter().map(|c| c.req.cmd).collect();
    assert_eq!(
        cmds,
        [
            "git merge-base --is-ancestor 'feat/ünï' 'master'",
            "git merge-base --is-ancestor 'abc123' 'master'",
            "git merge-base --is-ancestor 'nope' 'master'",
        ]
    );
}

/// `web`, another manual service beside `site`.
const WEB: &str = "\nweb :: service(manual) {\n  on_run {\n    $ true\n  }\n}\n";

/// Runs `h`'s `site` with a control handle, answering the one request it sends with
/// `outcome` as the supervisor would: the run's signal, and the request's command
/// and scope.
fn answered(h: &Harness, outcome: LifecycleOutcome) -> (Signal, ServiceControl, ControlScope) {
    let (ctx, rx) = h.controlled();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&h.commands, &ctx));
        let request = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the run sent a request");
        request
            .ack
            .expect("a waiting send carries an ack")
            .resolve(outcome);
        (run.join().unwrap(), request.command, request.scope)
    })
}

#[test]
fn svc_start_starts_another_service_and_waits() {
    let h = Harness::new("r := svc.start(web)\n$ echo #{r.ok} #{r.error}", WEB);
    let (signal, command, scope) = answered(&h, LifecycleOutcome::Completed);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Start { name, recipe: None } if name == "web"));
    // A named service is its whole family.
    assert_eq!(scope, ControlScope::Family);
    assert_eq!(h.commands.seen(), ["echo 'true' ''"]);
    assert_eq!(h.closed("svc.start web").0, NodeStatus::Ok);
    assert_eq!(h.opened()[0].2, NodeKind::Lifecycle);
}

#[test]
fn svc_restart_restarts_another_service_and_waits() {
    let h = Harness::new("r := svc.restart(web)\n$ echo #{r.ok}", WEB);
    let (signal, command, _) = answered(&h, LifecycleOutcome::NoOp);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Restart { name } if name == "web"));
    // Only a timeout is a failure.
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
}

#[test]
fn svc_stop_that_times_out_is_a_failed_result() {
    let mut h = Harness::new(
        "r := svc.stop(web, wait=true, timeout=30s)\n$ echo #{r.ok} #{r.code} #{r.error}\nsvc.stop(web, wait=true, timeout=30s)\n$ echo never",
        WEB,
    );
    h.clock = SteppingClock::new([Tick::Elapsed, Tick::Elapsed], Duration::ZERO);
    let (ctx, rx) = h.controlled();
    assert_eq!(
        h.run_over(&h.commands, &ctx),
        h.fault("    svc.stop", "svc.stop web: timed out after 30s")
    );
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' '-1' 'timed out after 30s'"]
    );
    assert_eq!(
        h.clock.inner.waits(),
        [Duration::from_secs(30), Duration::from_secs(30)]
    );
    let requests: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(requests.len(), 2);
    assert!(matches!(&requests[0].command, ServiceControl::Stop(name) if name == "web"));
    assert!(requests[0].ack.is_some());
    assert_eq!(h.closed("svc.stop web").0, NodeStatus::Failed);
}

#[test]
fn svc_run_without_waiting_sends_and_returns() {
    let h = Harness::new("r := svc.run(web, wait=false)\n$ echo #{r.ok}", WEB);
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    let request = rx.try_recv().expect("the run was sent");
    assert!(matches!(&request.command, ServiceControl::Run { name } if name == "web"));
    assert!(request.ack.is_none());
    assert_eq!(request.scope, ControlScope::Family);
}

/// A runner that takes every control request already sent as each command runs.
struct WatchesControl {
    rx: Mutex<Receiver<ControlRequest>>,
    early: Mutex<Vec<ControlRequest>>,
    inner: MockCommands,
}

impl CommandRunner for WatchesControl {
    fn run(&self, cmd: &str, ctx: &RunContext) -> CommandOutcome {
        let rx = self.rx.lock().unwrap();
        self.early.lock().unwrap().extend(rx.try_iter());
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
fn svc_on_self_is_deferred_until_the_slot_ends() {
    let h = Harness::new("r := svc.stop(self)\n$ echo after #{r.ok}", "");
    let (ctx, rx) = h.controlled();
    let commands = WatchesControl {
        rx: Mutex::new(rx),
        early: Mutex::default(),
        inner: MockCommands::new(),
    };
    // The next line runs, not stopped, and nothing was sent while it did.
    assert_eq!(h.run_over(&commands, &ctx), Signal::Proceed);
    assert_eq!(commands.inner.seen(), ["echo after 'true'"]);
    assert!(commands.early.lock().unwrap().is_empty());
    let sent: Vec<ControlRequest> = commands.rx.lock().unwrap().try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].command, ServiceControl::Stop(name) if name == "site"));
    assert!(sent[0].ack.is_none());
    assert_eq!(sent[0].scope, ControlScope::One);
    assert_eq!(h.closed("svc.stop site").0, NodeStatus::Ok);

    // A copy naming its family base defers too, and reaches every copy; a failed slot
    // still sends what it deferred.
    let h = Harness::new("svc.restart(site)\nfail \"boom\"", "");
    let (ctx, rx) = h.controlled();
    assert_eq!(
        h.run_over(&h.commands, &ctx.with_service("site.1")),
        h.fault("fail", "boom")
    );
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].command, ServiceControl::Restart { name } if name == "site"));
    assert_eq!(sent[0].scope, ControlScope::Family);

    // Waiting on it, through a parameter the checker cannot see through, fails.
    let h = Harness::new(
        "bounce(self)",
        "bounce :: proc(s: service) {\n  svc.restart(s, wait=true)\n}\n",
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(
        h.run_over(&h.commands, &ctx),
        h.fault(
            "svc.restart(s",
            "svc.restart cannot wait on the running service"
        )
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn daemon_reload_asks_for_a_reload() {
    let h = Harness::new("r := daemon.reload()\n$ echo #{r.ok}", "");
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("reload_requested:site"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    // Neither daemon call is a node.
    assert_eq!(h.opened().len(), 1);
}

#[test]
fn daemon_quit_asks_to_quit() {
    let h = Harness::new("r := daemon.quit()\n$ echo #{r.ok}", "");
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("quit_requested:site"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
}

/// A lane declared with 3 slots.
const HEAVY: &str = "\nheavy :: queue {\n  slots 3\n}\n";

#[test]
fn queue_set_slots_sets_a_lanes_slots() {
    let h = Harness::new(
        "queue.set_slots(heavy, 1)\nqueue.set_slots(heavy, 0)\nn := 40\nr := queue.set_slots(heavy, n)\nm := -1\nq := queue.set_slots(heavy, m)\n$ echo #{r.ok} #{r.error} #{q.error}\nqueue.set_slots(heavy, n)\n$ echo never",
        HEAVY,
    );
    assert_eq!(
        h.run(),
        h.fault(
            "    queue.set_slots(heavy, n)",
            "queue.set_slots: slots must be 0 to 32, not 40"
        )
    );
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' 'slots must be 0 to 32, not 40' 'slots must be 0 to 32, not -1'"]
    );
    let requested: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("queue_parallelism_requested"))
        .collect();
    assert_eq!(
        requested,
        [
            "queue_parallelism_requested:site:heavy:1",
            "queue_parallelism_requested:site:heavy:0",
        ]
    );
    assert_eq!(h.closed("afkd_queue heavy").0, NodeStatus::Ok);
}

#[test]
fn queue_reset_slots_restores_the_declared_slots() {
    let h = Harness::new(
        "queue.set_slots(heavy, 1)\nr := queue.reset_slots(heavy)\n$ echo #{r.ok}",
        HEAVY,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("queue_parallelism_requested:site:heavy:3"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);

    // An interpreter given no lanes cannot restore one.
    let mut h = Harness::new(
        "r := queue.reset_slots(heavy)\n$ echo #{r.ok} #{r.error}\nqueue.reset_slots(heavy)",
        HEAVY,
    );
    h.queues.clear();
    assert_eq!(
        h.run(),
        h.fault(
            "    queue.reset_slots",
            "queue.reset_slots: no queue heavy is declared"
        )
    );
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' 'no queue heavy is declared'"]
    );
    assert!(!h.reporter.saw("queue_parallelism_requested"));
}

#[test]
fn env_index_reads_the_daemons_environment_when_evaluated() {
    let h = Harness::new(
        "a := \"PA\"\nname := \"#{a}TH\"\n$ echo #{env[name]}\nmissing := \"AFKD_EVAL_UNSET_7F3A_ÜNÏ\"\n$ echo #{env[missing] ?? \"fallback ünï\"}\n$ echo #{env[missing]}",
        "",
    );
    let path = std::env::var("PATH").expect("the test runs with a PATH");
    assert_eq!(
        h.run(),
        h.fault(
            "$ echo #{env[missing]}",
            "the environment variable AFKD_EVAL_UNSET_7F3A_ÜNÏ is not set"
        )
    );
    assert_eq!(
        h.commands.seen(),
        [
            format!("echo {}", super::value::shell_quote(&path)),
            "echo 'fallback ünï'".to_string(),
        ]
    );
}

#[test]
fn sleep_waits_on_the_clock() {
    let mut h = Harness::new("sleep(90s)\n$ echo woke", "");
    h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(90)]);
    assert_eq!(h.commands.seen(), ["echo woke"]);
    assert_eq!(h.opened()[0].2, NodeKind::Sleep);
}

#[test]
fn self_in_a_proc_is_the_calling_service() {
    let h = Harness::new(
        "notify_done()",
        "notify_done :: proc() {\n  $ notify #{self.name}\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    // A proc called from another service sees that one.
    assert_eq!(
        h.run_over(&h.commands, &h.ctx().with_service("afkd.develop")),
        Signal::Proceed
    );
    assert_eq!(
        h.commands.seen(),
        ["notify 'site'", "notify 'afkd.develop'"]
    );
}
