//! Small v2 programs, loaded, checked, built and lowered for real, then run through
//! the interpreter's code entry over the test doubles: what a run's output cannot
//! show. What a statement, a proc call, a `$` line, `sh`, `parallel`, a `with` scope or a
//! §7.9 rule prints and how it fails is the conformance suite's run cases
//! (`crates/lang/tests/conformance/run/`, run for real by
//! `crates/system/tests/conformance_run.rs`); here are the trace nodes and requests those
//! programs make, stops, wind-downs, timeouts and host failures a real run cannot cause,
//! one test per reply field (§9.3), the std functions (§14), payloads, hooks and plugin
//! actions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use afkd_lang::ir::{self, Callee};
use afkd_lang::schema::{
    hook_params, run_params, CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType,
    PluginSchema, Schema, Schemas, SlotSig, Timing, ValueType,
};
use afkd_lang::types::Type;
use afkd_lang::{
    CheckOptions, Config, InstalledPlugin, LoadOptions, PluginShape, Queue, ResolveOptions, Value,
};

use crate::action::{ActionEnd, ActionHandle, PluginActions, PluginCalls, PluginScope, PostRun};
use crate::clock::{Clock, WaitOutcome};
use crate::command::{
    shell_quote, CommandOutcome, CommandRunner, CommandStatus, ShellCommand, ShellEnd,
    ShellOutcome, ShellRequest,
};
use crate::context::{RunContext, RunToken};
use crate::control::{
    control_channel, ControlHandle, ControlRequest, ControlScope, LifecycleOutcome, ServiceControl,
    QUIT_REFUSAL,
};
use crate::filesystem::FileSystem;
use crate::logclock::EpochLogClock;
use crate::payload::{Item, Payload, WebhookRequest};
use crate::process::ProcessGroups;
use crate::run_ref;
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::SkillPrep;
use crate::step::{Body, RunFacts};
use crate::sync::StopToken;
use crate::testutil::{
    FakeClock, FakeUnixClock, MockCommands, MockFs, MockProcessGroups, MockWorktrees,
    RecordingReporter, RecordingWorker, Tick,
};
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceSink};
use crate::wallclock::UnixTime;
use crate::worker::{RunOutcome, WorkerError};

use super::frame::Frame;
use super::{Evaluator, Fault, Interpreter};

/// The one plugin installed: `@test/kanban`, whose main trigger kind `card` claims
/// work, so an agent of a service of it may keep a `per_claim` session, and has a
/// pre-run hook `on_claim`, passed the card alone, and post-run hooks `on_done`, `on_fail`
/// and `on_park`, each passed the run, the card and the outcome. Its worker kind `scorer` replies
/// four fields beyond the core ones, one of them a `turns` of its own. It declares the
/// handle type `Card` with fields `title`, `url` and `labels`, the value `me`, the withable
/// `lock(card, ~name)`, a `Card` and an optional string, and the actions the tests
/// call: `move_to(list, ~at)`, `add_member(member)`, `comment(text, count, ids)` with the
/// last two optional, `note(text, ~labels)` and `frobnicate()`, which the running plugin
/// refuses.
struct Kanban(PluginSchema);

impl Kanban {
    fn new() -> Self {
        let item = || {
            Some(Type::Handle {
                install: "@test/kanban".into(),
                name: "Card".into(),
            })
        };
        let hook = |timing| ValueType::Slot(SlotSig::new(timing, hook_params(timing, item())));
        let card = KindSchema {
            settings: Schema::new(vec![
                Key::new("on_claim", hook(Timing::PreRun)),
                Key::new("on_done", hook(Timing::PostRun)),
                Key::new("on_fail", hook(Timing::PostRun)),
                Key::new("on_park", hook(Timing::PostRun)),
            ]),
            on_run: run_params(item()),
            claims: true,
            ..KindSchema::default()
        };
        let scorer = KindSchema {
            reply: BTreeMap::from([
                ("verdict".into(), ValueType::string()),
                (
                    "score".into(),
                    ValueType::Int {
                        min: i64::MIN,
                        max: i64::MAX,
                    },
                ),
                (
                    "turns".into(),
                    ValueType::Int {
                        min: i64::MIN,
                        max: i64::MAX,
                    },
                ),
                ("tags".into(), ValueType::list(ValueType::string())),
            ]),
            ..KindSchema::default()
        };
        let param = |name: &str, ty: ValueType, required: bool, named_only: bool| ParamSchema {
            name: name.into(),
            ty: ParamType::Value(ty),
            named_only,
            required,
            default: None,
        };
        let int = || ValueType::Int {
            min: i64::MIN,
            max: i64::MAX,
        };
        let call = |params: Vec<ParamSchema>| CallSchema { params };
        let actions = BTreeMap::from([
            (
                "move_to".into(),
                call(vec![
                    param("list", ValueType::string(), true, false),
                    param("at", ValueType::words(&["top", "bottom"]), false, true),
                ]),
            ),
            (
                "add_member".into(),
                call(vec![param("member", ValueType::string(), true, false)]),
            ),
            (
                "comment".into(),
                call(vec![
                    param("text", ValueType::string(), true, false),
                    param("count", int(), false, false),
                    param("ids", ValueType::list(int()), false, false),
                ]),
            ),
            (
                "note".into(),
                call(vec![
                    param("text", ValueType::string(), true, false),
                    param("labels", ValueType::list(ValueType::string()), false, true),
                ]),
            ),
            ("frobnicate".into(), call(Vec::new())),
        ]);
        Self(PluginSchema {
            main: Some("card".into()),
            triggers: BTreeMap::from([("card".into(), card)]),
            workers: BTreeMap::from([("scorer".into(), scorer)]),
            actions,
            withables: BTreeMap::from([(
                "lock".into(),
                call(vec![
                    ParamSchema {
                        name: "card".into(),
                        ty: ParamType::Handle(item().expect("a handle")),
                        named_only: false,
                        required: true,
                        default: None,
                    },
                    param("name", ValueType::string(), false, true),
                ]),
            )]),
            handles: BTreeMap::from([(
                "Card".into(),
                HandleSchema {
                    fields: BTreeMap::from([
                        ("title".into(), ValueType::string()),
                        ("url".into(), ValueType::string()),
                        ("labels".into(), ValueType::list(ValueType::string())),
                    ]),
                },
            )]),
            ..PluginSchema::default()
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

/// `files` in `dir`, `daemon.afkd` its entry, loaded, resolved, checked, built and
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
        &dir.join("daemon.afkd"),
        &LoadOptions {
            installed: &installed,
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
    afkd_lang::lower(&ir).map_err(|errors| errors.iter().map(|e| format!("{e}\n")).collect())
}

/// `daemon.afkd` holding service `site`, whose `on_run` is `body`, then `rest`, with
/// the std imports they use on its first line.
fn service(body: &str, rest: &str) -> String {
    let mut imports = vec!["core", "core:manual"];
    for (path, uses) in [
        ("core:interval", ["service(interval)"].as_slice()),
        ("core:daily", &["service(daily)"]),
        ("core:hourly", &["service(hourly)"]),
        ("core:monthly", &["service(monthly)"]),
        ("core:fs", &["fs."]),
        ("core:git", &["git."]),
        ("core:env", &["env."]),
        ("core:daemon", &["daemon."]),
        ("core:time", &["time."]),
        ("core:strconv", &["strconv."]),
        ("core:json", &["json."]),
        ("vendor:claude", &["claude.", "agent(claude)"]),
        ("vendor:codex", &["codex.", "agent(codex)"]),
    ] {
        if uses.iter().any(|u| body.contains(u) || rest.contains(u)) {
            imports.push(path);
        }
    }
    let imports: Vec<String> = imports.iter().map(|p| format!("import \"{p}\"")).collect();
    let imports = imports.join("; ");
    let body: String = body.lines().map(|line| format!("    {line}\n")).collect();
    format!("{imports}\n\nsite :: service(manual) {{\n  on_run(run: core.Run) {{\n{body}  }}\n}}\n{rest}")
}

/// The text of the conformance suite's run case `run/<name>.afkd`, whose output the
/// suite's runner checks: a test here reads it for what the output cannot show, so the
/// program is written once.
macro_rules! run_case {
    ($name:literal) => {
        include_str!(concat!(
            "../../../lang/tests/conformance/run/",
            $name,
            ".afkd"
        ))
    };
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
    /// What `time.now` reads beside `clock`: 2026-10-09T15:16:00+02:00 unless a test
    /// scripts it.
    unix: FakeUnixClock,
    /// What the run reported, `afkd.*` and `queue.*` among it.
    reporter: Arc<RecordingReporter>,
    /// The declared queues the interpreter is given: the program's, unless a test
    /// takes them away.
    queues: Vec<Queue>,
    worktrees: MockWorktrees,
    process: MockProcessGroups,
    sandboxes: Vec<(String, SandboxPolicy)>,
    skill_prep: SkillPrep,
    /// The per-call seam the interpreter is given, when a test wires one; `None` leaves
    /// the interpreter's faulting default.
    calls: Option<RecordingCalls>,
}

impl Harness {
    /// `site` running `body`, with `rest` beside it in `daemon.afkd`.
    #[track_caller]
    fn new(body: &str, rest: &str) -> Self {
        Self::files(&[("daemon.afkd", &service(body, rest))])
    }

    /// `site` as the conformance suite's run case `daemon` writes it, its `daemon.afkd`.
    #[track_caller]
    fn case(daemon: &str) -> Self {
        Self::files(&[("daemon.afkd", daemon)])
    }

    #[track_caller]
    fn files(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = lowered(dir.path(), files)
            .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"));
        let queues = config.queues.clone();
        let sandboxes = config
            .sandboxes
            .iter()
            .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
            .collect();
        Self {
            dir,
            config,
            commands: MockCommands::new(),
            trace: Arc::default(),
            worker: RecordingWorker::new(),
            fs: MockFs::new(),
            clock: SteppingClock::new([], Duration::ZERO),
            unix: FakeUnixClock::default(),
            reporter: RecordingReporter::shared(),
            queues,
            worktrees: MockWorktrees::new(),
            process: MockProcessGroups::new(),
            sandboxes,
            skill_prep: SkillPrep::default(),
            calls: None,
        }
    }

    /// This harness with `calls` as the interpreter's per-call plugin seam.
    fn with_plugin_calls(mut self, calls: RecordingCalls) -> Self {
        self.calls = Some(calls);
        self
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
        self.run_body(commands, &self.slot(&self.service("site").on_trigger), ctx)
    }

    fn run_body(
        &self,
        commands: &(dyn CommandRunner + Sync),
        body: &Body,
        ctx: &RunContext,
    ) -> Signal {
        self.interp(commands).run(body, ctx).outcome
    }

    /// A slot's code as the unconfined body a runner runs.
    fn slot(&self, code: &Option<Arc<ir::Code>>) -> Body {
        Body::new(code.clone())
    }

    /// Runs `site`'s `on_run` in `ctx` over `commands` and `process`.
    fn run_gated(
        &self,
        commands: &(dyn CommandRunner + Sync),
        process: &(dyn ProcessGroups + Sync),
        ctx: &RunContext,
    ) -> Signal {
        self.interp_over(commands, process)
            .run(&self.slot(&self.service("site").on_trigger), ctx)
            .outcome
    }

    /// Runs `site`'s `on_run` in `ctx`, collecting the run's facts.
    fn facts(&self, ctx: &RunContext) -> RunFacts {
        self.interp(&self.commands)
            .run(&self.slot(&self.service("site").on_trigger), ctx)
    }

    /// The interpreter over this harness's doubles and the program's registries.
    fn interp<'a>(&'a self, commands: &'a (dyn CommandRunner + Sync)) -> Interpreter<'a> {
        self.interp_over(commands, &self.process)
    }

    /// [`Self::interp`] with `process` in place of the harness's process groups.
    fn interp_over<'a>(
        &'a self,
        commands: &'a (dyn CommandRunner + Sync),
        process: &'a (dyn ProcessGroups + Sync),
    ) -> Interpreter<'a> {
        let interp = Interpreter::new(
            &self.worker,
            commands,
            &self.fs,
            &self.worktrees,
            &self.config.workflows,
            &self.config.agents,
            process,
            &self.clock,
            &self.unix,
            &self.sandboxes,
            &self.skill_prep,
        )
        .with_queues(&self.queues);
        match &self.calls {
            Some(calls) => interp.with_plugin_calls(calls),
            None => interp,
        }
    }

    #[track_caller]
    fn service(&self, name: &str) -> &afkd_lang::Service {
        self.config
            .services
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no service {name}"))
    }

    /// `<path>:<line>` of the first line of `daemon.afkd` holding `needle`, as a fault
    /// names it.
    #[track_caller]
    fn at(&self, needle: &str) -> String {
        let path = self.dir.path().join("daemon.afkd");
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

    /// The first node labelled `label`: its id, parent and kind.
    #[track_caller]
    fn node(&self, label: &str) -> (u64, Option<u64>, NodeKind) {
        self.opened()
            .into_iter()
            .find(|(_, _, _, l)| l == label)
            .map(|(id, parent, kind, _)| (id, parent, kind))
            .unwrap_or_else(|| panic!("no node {label:?}"))
    }

    /// The ids of the nodes closed, in the order they closed.
    fn closed_ids(&self) -> Vec<u64> {
        self.events()
            .into_iter()
            .filter_map(|ev| match ev {
                TraceEvent::Closed { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    }

    /// The policy of the sandbox named `name`, as the interpreter was given it.
    #[track_caller]
    fn policy(&self, name: &str) -> SandboxPolicy {
        self.sandboxes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, policy)| policy.clone())
            .unwrap_or_else(|| panic!("no sandbox {name}"))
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
fn schema_slots_are_call_nodes_named_by_instance() {
    // A slot is a call node of the run tree under its `<instance>::<slot>` identity,
    // called by name or through a value of the schema's type; the run case checks what
    // it prints.
    let h = Harness::case(run_case!("schema_slots_take_arguments_and_return"));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.calls(),
        ["staging::pick", "staging::pick", "production::pick"]
    );
}

#[test]
fn another_packages_slots_are_call_nodes_named_by_qualified_instance() {
    let h = Harness::files(&[
        (
            "daemon.afkd",
            include_str!(
                "../../../lang/tests/conformance/run/schema_instances_run_across_packages/daemon.afkd"
            ),
        ),
        (
            "deploy/targets.afkd",
            include_str!(
                "../../../lang/tests/conformance/run/schema_instances_run_across_packages/deploy/targets.afkd"
            ),
        ),
    ]);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.calls(),
        ["deploy.staging::on_done", "ship", "local_target::on_done"]
    );
}

// --- §8.1: procs as values ------------------------------------------------------------

/// lang-v2 §8.1's example as `afkd fmt` keeps it: checks held in a constant as proc
/// values, run through `retry_with`, and `report`, a proc told of a failure.
const PROC_CHECKS: &str = include_str!("../../../lang/tests/fixtures/proc_values/checks.afkd");

/// A proc type in every position a type goes, each called from `go` with the position's
/// name, and a local proc passed and held in a local constant, from `locals`.
const PROC_POSITIONS: &str =
    include_str!("../../../lang/tests/fixtures/proc_values/positions.afkd");

impl Harness {
    /// The label of every proc call node, in the order the calls opened.
    fn calls(&self) -> Vec<String> {
        self.opened()
            .into_iter()
            .filter(|(_, _, kind, _)| *kind == NodeKind::Workflow)
            .map(|(.., label)| label)
            .collect()
    }

    /// The command line of every `sh` call, in order.
    fn shell_lines(&self) -> Vec<String> {
        self.commands
            .shells()
            .into_iter()
            .map(|call| call.req.cmd.label())
            .collect()
    }
}

#[test]
fn the_examples_proc_values_run_as_their_own_calls() {
    // `run_all` runs each check through `retry_with`, which calls the proc its value
    // holds: in the run tree, each is its own proc's call node (§8.5).
    let h = Harness::new(r#"run_all("/srv/リポ")"#, PROC_CHECKS);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.shell_lines(),
        ["cd /srv/リポ && make lint", "cd /srv/リポ && cargo test"]
    );
    assert_eq!(
        h.calls(),
        ["run_all", "retry_with", "lint", "retry_with", "run_tests"]
    );

    // The tests fail every try: `retry_with` calls through its value three times, then
    // the optional proc, narrowed, is told, and the run fails.
    let h = Harness::new(r#"run_all("/srv/リポ", report)"#, PROC_CHECKS);
    h.commands.push_shell(ShellOutcome::ok());
    for _ in 0..3 {
        h.commands.push_shell(exited(1));
    }
    assert_eq!(
        h.run(),
        h.fault("fail(\"#{c.name} failed\")", "test failed")
    );
    assert_eq!(h.shell_lines().len(), 4);
    assert_eq!(h.commands.seen(), ["echo 'test' failed in チェック"]);
    assert_eq!(
        h.calls(),
        [
            "run_all",
            "retry_with",
            "lint",
            "retry_with",
            "run_tests",
            "run_tests",
            "run_tests",
            "report",
        ]
    );
}

#[test]
fn proc_values_run_from_every_position() {
    let h = Harness::new("go()\nlocals()", PROC_POSITIONS);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            // a parameter, called twice by `twice`
            "echo lint 'parameter'",
            "echo lint 'parameter'",
            "echo lint 'return'",
            "echo test 'テスト 🦀'",
            "echo lint 'annotated local'",
            "echo test 'inferred local'",
            "echo announce 'struct field'",
            "echo lint 'list item'",
            "echo test 'list item'",
            "echo lint 'map item'",
            "echo test 'map key'",
            // `maybe(false)` is nil, so `never` is not called
            "echo announce 'optional'",
            "echo helper 'local proc'",
            "echo helper 'local proc'",
            "echo helper 'local constant'",
        ]
    );
    // A local proc's node carries its hidden identity, as a call by name would.
    let calls = h.calls();
    assert_eq!(
        calls.iter().filter(|c| *c == "locals::helper").count(),
        3,
        "{calls:?}"
    );
}

#[test]
fn a_call_through_a_value_faults_on_what_is_not_a_proc() {
    // The checker refuses this; built by hand, the run fails rather than panicking.
    let h = Harness::new("$ echo before", "");
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
    };
    let mut frame = Frame::new(PathBuf::from("daemon.afkd"), 3);
    let call = ir::Expr::Call {
        callee: Callee::Value(Box::new(ir::Expr::Value(Value::Int(3)))),
        args: Vec::new(),
    };
    assert_eq!(
        evaluator.eval(&mut frame, &call, &h.ctx()),
        Err(Fault {
            reason: "daemon.afkd:3: an int is not callable".into(),
            recorded: false,
        })
    );
}

#[test]
fn a_dollar_line_is_a_cmd_node_labelled_as_it_ran() {
    // The run case checks the words the shell got; the node shows the line quoted.
    let h = Harness::case(run_case!("a_dollar_line_quotes_each_interpolation"));
    assert_eq!(h.run(), Signal::Proceed);
    let line = "printf '[%s]\\n' 'x/a b;c'\\''d' 'line one\nline two 日本' ''";
    assert_eq!(h.commands.seen()[0], line);
    let opened = h.opened();
    assert_eq!((opened[0].2, opened[0].3.as_str()), (NodeKind::Cmd, line));
    assert_eq!(h.closed(line).0, NodeStatus::Ok);
}

#[test]
fn a_failing_dollar_line_closes_its_node_failed_or_killed() {
    let h = Harness::case(run_case!("a_failing_dollar_line_fails_the_run"));
    h.commands.push_outcome(CommandOutcome {
        status: CommandStatus::code(2),
        elapsed: Duration::from_millis(40),
        out: OutSize::Lines(7),
    });
    assert_eq!(
        h.run(),
        h.fault("$ exit 2", "command failed: exit 2 (exit status 2)")
    );
    assert_eq!(
        h.closed("exit 2"),
        (NodeStatus::Failed, 40, Some(OutSize::Lines(7)))
    );

    let killed = Harness::case(run_case!("a_killed_dollar_line_fails_the_run"));
    killed.commands.push(CommandStatus::ok());
    killed.commands.push(CommandStatus::signalled());
    assert!(matches!(killed.run(), Signal::Fault(_)));
    assert_eq!(killed.closed("kill -9 $$").0, NodeStatus::Killed);
}

#[test]
fn a_dollar_statement_runs_under_the_10m_default() {
    let h = Harness::new("$ cargo build --release\n$ echo next", "");
    assert_eq!(h.run(), Signal::Proceed);
    let ten = Some(Duration::from_secs(600));
    assert_eq!(h.commands.run_timeouts(), [ten, ten]);
}

#[test]
fn a_timed_out_dollar_statement_fails_naming_the_timeout() {
    // Not v1's `killed by a signal`: the line's own bound stopped it (§7.11).
    let h = Harness::new("$ sleep 900 # 日本\n$ echo next", "");
    h.commands.push(CommandStatus::timed_out());
    assert_eq!(
        h.run(),
        h.fault(
            "sleep 900",
            "command failed: sleep 900 # 日本 (timed out after 10m)"
        )
    );
    assert_eq!(h.commands.seen(), ["sleep 900 # 日本"]);
    assert_eq!(h.closed("sleep 900 # 日本").0, NodeStatus::Killed);
}

/// A runner that flips `stop` as the first command runs, as a service stop landing
/// mid-run would.
struct StopsOnFirstRun {
    stop: StopToken,
    inner: MockCommands,
}

impl CommandRunner for StopsOnFirstRun {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        self.stop.stop();
        self.inner.run(cmd, timeout, ctx)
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

/// A runner that winds `stop` down as each command runs, as a daemon drain landing
/// mid-run would.
struct WindsDownOnRun {
    stop: StopToken,
    inner: MockCommands,
}

impl CommandRunner for WindsDownOnRun {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        self.stop.wind_down();
        self.inner.run(cmd, timeout, ctx)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.inner.run_shell(req, ctx)
    }
}

#[test]
fn a_wound_down_run_runs_every_statement() {
    // A drain or a service stop only winds the stop down: the run in flight runs to
    // its end, every statement of it, where an abandon would cut it before the first.
    let h = Harness::new(
        "n := 2\nif n > 1 {\n  $ echo #{\"review the ünï 日本 diff\"}\n}\nfor i in 0..<n {\n  $ echo #{i}\n}\n$ echo done",
        "",
    );
    let ctx = h.ctx();
    ctx.stop.wind_down();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'review the ünï 日本 diff'",
            "echo '0'",
            "echo '1'",
            "echo done"
        ]
    );
}

#[test]
fn a_wind_down_mid_run_wakes_sleep_and_the_run_carries_on() {
    // A drain landing mid-run wakes an interruptible `time.sleep` at once, as v1's did,
    // and the statements after it still run.
    let h = Harness::new(
        "$ echo a\ntime.sleep(1h)\nnote := \"after the drain ✓\"\n$ echo #{note}\n$ echo end",
        "",
    );
    let stop = StopToken::new();
    let commands = WindsDownOnRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    assert_eq!(
        h.run_over(&commands, &h.ctx().with_stop(stop.clone())),
        Signal::Proceed
    );
    // The clock's script is empty, so the sleep blocks until its stop flips: it
    // returned only because the wind-down woke it.
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(3600)]);
    assert_eq!(
        commands.inner.seen(),
        ["echo a", "echo 'after the drain ✓'", "echo end"]
    );
    assert!(stop.is_stopped() && !stop.is_cancelled());
}

#[test]
fn parallel_launches_every_branch_under_a_wind_down() {
    // A wound-down run is not cancelled, so `parallel` still launches every branch,
    // one at a time under `max=1`, and the statement passes.
    let h = Harness::new(
        "parallel(max=1) {\n  $ echo a\n  $ echo \"b ünï\"\n  $ echo c\n}\n$ echo after",
        "",
    );
    let ctx = h.ctx();
    ctx.stop.wind_down();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo a", "echo \"b ünï\"", "echo c", "echo after"]
    );
    assert_eq!(h.closed("parallel(max=1)").0, NodeStatus::Ok);
}

// --- §15 `with` ------------------------------------------------------------------------

/// One way out of a `with git.worktree` block, and how the run and the scope's node end.
struct Exit {
    /// `site`'s `on_run`.
    body: &'static str,
    /// Beside it in `daemon.afkd`.
    rest: &'static str,
    /// Scripts the commands the block runs.
    script: fn(&MockCommands),
    /// Whether the first command stops the run.
    stops: bool,
    signal: fn(&Harness) -> Signal,
    status: NodeStatus,
}

#[test]
fn with_tears_down_on_every_exit() {
    let exits = [
        Exit {
            body: "with git.worktree(\"origin/master\") {\n  $ echo in\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
            status: NodeStatus::Ok,
        },
        Exit {
            body: "tidy()\n$ echo after",
            rest: "tidy :: proc() {\n  with git.worktree(\"origin/master\") {\n    return\n    $ echo never\n  }\n}\n",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
            status: NodeStatus::Ok,
        },
        Exit {
            body: "for _ in [ 1, 2 ] {\n  with git.worktree(\"origin/master\") {\n    break\n    $ echo never\n  }\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
            status: NodeStatus::Ok,
        },
        Exit {
            body: "with git.worktree(\"origin/master\") {\n  fail(\"no\")\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("fail(\"no\")", "no"),
            status: NodeStatus::Failed,
        },
        Exit {
            body: "m := { \"web-ui\": \"日本\" }\nwith git.worktree(\"origin/master\") {\n  branch := m[\"api-v2\"] ?? fail(\"no api\")\n  $ echo #{branch}\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("branch :=", "no api"),
            status: NodeStatus::Failed,
        },
        Exit {
            body: "with git.worktree(\"origin/master\") {\n  $ false\n  $ echo never\n}",
            rest: "",
            script: |commands| commands.push(CommandStatus::code(1)),
            stops: false,
            signal: |h| h.fault("$ false", "command failed: false (exit status 1)"),
            status: NodeStatus::Failed,
        },
        Exit {
            body: "with git.worktree(\"origin/master\") {\n  r := sh(\"cargo test\", timeout=1s)\n  if !r.ok { fail(r.error) }\n  $ echo never\n}",
            rest: "",
            script: |commands| {
                commands.push_shell(ShellOutcome {
                    end: ShellEnd::TimedOut,
                    ..ShellOutcome::ok()
                })
            },
            stops: false,
            signal: |h| h.fault("if !r.ok", "timed out after 1s"),
            status: NodeStatus::Failed,
        },
        Exit {
            body: "with git.worktree(\"origin/master\") {\n  $ halt\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: true,
            signal: |h| h.fault("echo never", "stopped"),
            status: NodeStatus::Failed,
        },
    ];
    for exit in exits {
        let h = Harness::new(exit.body, exit.rest);
        let stop = StopToken::new();
        let stopping = StopsOnFirstRun {
            stop: stop.clone(),
            inner: MockCommands::new(),
        };
        let commands = if exit.stops {
            &stopping.inner
        } else {
            &h.commands
        };
        (exit.script)(commands);
        let signal = if exit.stops {
            h.run_over(&stopping, &h.ctx().with_stop(stop))
        } else {
            h.run()
        };
        assert_eq!(signal, (exit.signal)(&h), "{}", exit.body);
        assert_eq!(h.worktrees.created(), ["origin/master"], "{}", exit.body);
        assert_eq!(h.worktrees.teardown_count(), 1, "{}", exit.body);
        assert!(
            !commands.seen().iter().any(|cmd| cmd.contains("never")),
            "{}",
            exit.body
        );
        assert_eq!(h.closed("origin/master").0, exit.status, "{}", exit.body);
        assert_eq!(h.node("origin/master").2, NodeKind::Worktree);
    }
}

#[test]
fn a_stop_tears_scopes_down_innermost_first() {
    let h = Harness::new(
        "with sandbox(box) {\n  with git.worktree(\"main\") {\n    $ halt\n    $ echo never\n  }\n}\n$ echo after",
        "box :: sandbox {\n  network none\n}\n",
    );
    let stop = StopToken::new();
    let commands = StopsOnFirstRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    assert_eq!(
        h.run_over(&commands, &h.ctx().with_stop(stop)),
        h.fault("echo never", "stopped")
    );
    assert_eq!(commands.inner.seen(), ["halt"]);
    assert_eq!(h.worktrees.teardown_count(), 1);
    // The worktree's node closes only once its teardown has run, so it closing
    // before the sandbox's is the worktree torn down first.
    let (worktree, sandbox) = (h.node("main").0, h.node("box").0);
    let closed = h.closed_ids();
    let at = |id| closed.iter().position(|&c| c == id).unwrap();
    assert!(at(worktree) < at(sandbox), "{closed:?}");
    assert_eq!(h.closed("main").0, NodeStatus::Failed);
    assert_eq!(h.closed("box").0, NodeStatus::Failed);
}

#[test]
fn a_worktree_that_cannot_be_cut_fails_at_the_with_and_runs_nothing() {
    let mut h = Harness::new(
        "$ echo first\nwith git.worktree(\"origin/gone\") {\n  $ echo never\n}\n$ echo after",
        "",
    );
    h.worktrees = MockWorktrees::failing();
    assert_eq!(
        h.run(),
        h.fault(
            "with git.worktree",
            "could not create worktree from 'origin/gone': mock failure"
        )
    );
    assert_eq!(h.commands.seen(), ["echo first"]);
    assert_eq!(h.worktrees.teardown_count(), 0);
}

/// The evaluator hands the spawn chokepoint the stack of every enclosing sandbox,
/// outer to inner, which `afkd-sandbox::compose` meets
/// (`network_host_then_none_composes_to_none`,
/// `network_child_cannot_escalate_past_parent`, `fs_three_levels_compose_pointwise`):
/// the engine cannot reach that crate from its tests, which depends on it.
#[test]
fn nested_sandboxes_stack_outer_to_inner_for_the_meet() {
    let h = Harness::new(
        "with sandbox(outer) {\n  $ echo a\n  with sandbox(inner) {\n    $ echo b\n  }\n  $ echo c\n}\n$ echo d",
        "outer :: sandbox {\n  network host\n}\n\ninner :: sandbox {\n  network none\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    let (outer, inner) = (h.policy("outer"), h.policy("inner"));
    assert_ne!(outer, inner);
    assert_eq!(
        h.commands.sandbox_stacks(),
        [
            vec![outer.clone()],
            vec![outer.clone(), inner],
            vec![outer],
            vec![]
        ]
    );
    let (outer_id, outer_parent, outer_kind) = h.node("outer");
    let (_, inner_parent, inner_kind) = h.node("inner");
    assert_eq!(
        (outer_kind, inner_kind),
        (NodeKind::Sandbox, NodeKind::Sandbox)
    );
    assert_eq!(outer_parent, None);
    assert_eq!(inner_parent, Some(outer_id));
}

#[test]
fn a_sandbox_scope_confines_sends_too() {
    let h = Harness::new(
        "with sandbox(box) {\n  builder <- \"fix the ünï 日本 test\"\n}\n$ echo after",
        &format!("box :: sandbox {{\n  network none\n}}\n{AGENTS}"),
    );
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    let tasks = h.worker.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].sandbox.0, [h.policy("box")]);
    assert_eq!(h.commands.sandbox_stacks(), [vec![]]);
}

#[test]
fn an_env_scope_opens_no_node() {
    // The run case checks the values each command sees; the scope opens no node of its
    // own, since its values may be secrets.
    let h = Harness::case(run_case!("env_overlays_stack_with_the_inner_value_winning"));
    assert_eq!(h.run(), Signal::Proceed);
    assert!(
        h.opened()
            .iter()
            .all(|(_, _, kind, _)| *kind == NodeKind::Cmd),
        "{:?}",
        h.opened()
    );
}

#[test]
fn a_worktree_scope_moves_the_current_directory_in() {
    let h = Harness::new(
        "with git.worktree(\"origin/master\") {\n  sh(\"make\")\n  p, _ := fs.read_file(\"notes.md\")\n  $ printf %s #{p}\n}\nsh(\"after\")",
        "",
    );
    h.fs.put("/wt/run1/notes.md", "wt ✓ notes\n日本");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.worktrees.created(), ["origin/master"]);
    let dirs: Vec<PathBuf> = h
        .commands
        .shells()
        .into_iter()
        .map(|call| call.working_dir)
        .collect();
    assert_eq!(dirs, [PathBuf::from("/wt/run1"), PathBuf::from("/work")]);
    assert_eq!(h.commands.seen(), ["printf %s 'wt ✓ notes\n日本'"]);
    let (_, _, kind) = h.node("origin/master");
    assert_eq!(kind, NodeKind::Worktree);
    assert_eq!(h.closed("origin/master").0, NodeStatus::Ok);
}

#[test]
fn a_scope_outside_with_faults_where_the_checker_cannot_reach() {
    // The checker keeps a scope value out of anywhere but `with`, so it is hand-built.
    let h = Harness::new("$ echo a", "");
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
    };
    let mut frame = Frame::new(PathBuf::from("daemon.afkd"), 3);
    let worktree = ir::Expr::Call {
        callee: Callee::Std {
            ns: Some("git"),
            name: "worktree",
        },
        args: Vec::new(),
    };
    assert_eq!(
        evaluator.eval(&mut frame, &worktree, &h.ctx()),
        Err(Fault {
            reason: "daemon.afkd:3: a core.Scope is only valid directly after with (lang-v2 §15.1)"
                .into(),
            recorded: false,
        })
    );
}

// --- §7.7 `parallel` -------------------------------------------------------------------

/// How long a gated double waits before it gives up, so a regression fails rather
/// than hangs.
const GATE_BOUND: Duration = Duration::from_secs(5);

/// What [`GatedCommands`] and [`GatedGroups`] share.
#[derive(Default)]
struct GateState {
    /// The `meet` barrier's generation, and the arrivals in it so far.
    generation: u64,
    arrived: usize,
    /// The commands running now, and the most that ever ran at once.
    in_flight: usize,
    peak: usize,
    /// Whether a `slow` has started.
    slow_started: bool,
    /// The run tokens `terminate_group` was called with.
    terminated: Vec<String>,
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

impl Gate {
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Waits at most [`GATE_BOUND`] for `done` to hold: the guard, and whether it did.
    fn wait<'g>(
        &self,
        state: MutexGuard<'g, GateState>,
        done: impl Fn(&GateState) -> bool,
    ) -> (MutexGuard<'g, GateState>, bool) {
        let (state, _) = self
            .changed
            .wait_timeout_while(state, GATE_BOUND, |state| !done(state))
            .unwrap_or_else(|p| p.into_inner());
        let held = done(&state);
        (state, held)
    }
}

/// A [`CommandRunner`] whose `$` lines wait on a [`Gate`] by their first word: `meet N`
/// until N lines of its generation have arrived, `fail` until a `slow` has started
/// and then exits 1, `slow` until its own run token is terminated and then ends by a
/// signal. Anything else exits 0; a wait that runs out exits 124.
struct GatedCommands {
    gate: Arc<Gate>,
    /// Each line run, and the run token it ran under.
    seen: Mutex<Vec<(String, String)>>,
}

impl GatedCommands {
    fn new(gate: &Arc<Gate>) -> Self {
        Self {
            gate: Arc::clone(gate),
            seen: Mutex::default(),
        }
    }

    fn seen(&self) -> Vec<(String, String)> {
        self.seen.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    #[track_caller]
    fn token_of(&self, cmd: &str) -> String {
        self.seen()
            .into_iter()
            .find(|(line, _)| line == cmd)
            .unwrap_or_else(|| panic!("{cmd} never ran"))
            .1
    }

    fn peak(&self) -> usize {
        self.gate.lock().peak
    }
}

impl CommandRunner for GatedCommands {
    fn run(&self, cmd: &str, _timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        let token = ctx.run_token.as_str().to_string();
        self.seen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((cmd.to_string(), token.clone()));
        let mut state = self.gate.lock();
        state.in_flight += 1;
        state.peak = state.peak.max(state.in_flight);
        let mut words = cmd.split_whitespace();
        let (mut state, status) = match words.next() {
            Some("meet") => {
                let n: usize = words.next().and_then(|n| n.parse().ok()).unwrap_or(1);
                let generation = state.generation;
                state.arrived += 1;
                if state.arrived == n {
                    state.generation += 1;
                    state.arrived = 0;
                    self.gate.changed.notify_all();
                    (state, CommandStatus::ok())
                } else {
                    let (state, met) = self.gate.wait(state, |s| s.generation != generation);
                    let status = if met {
                        CommandStatus::ok()
                    } else {
                        CommandStatus::code(124)
                    };
                    (state, status)
                }
            }
            Some("fail") => {
                let (state, _) = self.gate.wait(state, |s| s.slow_started);
                (state, CommandStatus::code(1))
            }
            Some("slow") => {
                state.slow_started = true;
                self.gate.changed.notify_all();
                let (state, cut) = self.gate.wait(state, |s| s.terminated.contains(&token));
                let status = if cut {
                    CommandStatus::signalled()
                } else {
                    CommandStatus::code(124)
                };
                (state, status)
            }
            _ => (state, CommandStatus::ok()),
        };
        state.in_flight -= 1;
        CommandOutcome {
            status,
            ..CommandOutcome::ok()
        }
    }

    fn run_shell(&self, _: &ShellRequest, _: &RunContext) -> ShellOutcome {
        ShellOutcome::ok()
    }
}

/// A [`ProcessGroups`] recording each `terminate_group` and marking its token
/// terminated on the [`Gate`].
struct GatedGroups {
    gate: Arc<Gate>,
    terminated: Mutex<Vec<(String, Duration)>>,
}

impl GatedGroups {
    fn new(gate: &Arc<Gate>) -> Self {
        Self {
            gate: Arc::clone(gate),
            terminated: Mutex::default(),
        }
    }

    fn terminated(&self) -> Vec<(String, Duration)> {
        self.terminated
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl ProcessGroups for GatedGroups {
    fn kill_group(&self, _: &str) {}

    fn kill_group_now(&self, _: &str) {}

    fn terminate_group(&self, token: &str, grace: Duration) {
        self.terminated
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push((token.to_string(), grace));
        self.gate.lock().terminated.push(token.to_string());
        self.gate.changed.notify_all();
    }

    fn kill_all(&self) {}
}

#[test]
fn parallel_branches_are_numbered_nodes_under_the_statement() {
    let h = Harness::case(run_case!("parallel_max_one_runs_branches_in_written_order"));
    assert_eq!(h.run(), Signal::Proceed);
    let (id, _, kind) = h.node("parallel(max=1)");
    assert_eq!(kind, NodeKind::Parallel);
    let branches: Vec<(Option<u64>, String)> = h
        .opened()
        .into_iter()
        .filter(|(_, _, _, label)| label.starts_with("branch"))
        .map(|(_, parent, _, label)| (parent, label))
        .collect();
    assert_eq!(
        branches,
        [
            (Some(id), "branch 1".to_string()),
            (Some(id), "branch 2".to_string()),
            (Some(id), "branch 3".to_string()),
        ]
    );
    assert_eq!(h.closed("parallel(max=1)").0, NodeStatus::Ok);
}

#[test]
fn parallel_max_caps_branches_in_flight() {
    // `meet 2` releases its branches in pairs, so under `max=2` the first two meet,
    // then the third waits for the fourth, which starts once one of the first two
    // ends. Uncapped, all four would be in flight at once; capped at one, the first
    // would wait alone and time out.
    let h = Harness::new(
        "parallel(max=2) {\n  $ meet 2\n  $ meet 2\n  $ meet 2\n  $ meet 2\n}",
        "",
    );
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate);
    assert_eq!(
        h.run_gated(&commands, &h.process, &h.ctx()),
        Signal::Proceed
    );
    assert_eq!(commands.seen().len(), 4);
    assert_eq!(commands.peak(), 2);
}

#[test]
fn parallel_without_max_starts_every_branch_at_once() {
    // One generation of three: only released once all three are in flight.
    let h = Harness::new("parallel {\n  $ meet 3\n  $ meet 3\n  $ meet 3\n}", "");
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate);
    assert_eq!(
        h.run_gated(&commands, &h.process, &h.ctx()),
        Signal::Proceed
    );
    assert_eq!(commands.peak(), 3);
    assert_eq!(h.node("parallel").2, NodeKind::Parallel);
}

#[test]
fn the_first_failing_branch_cancels_the_rest() {
    let h = Harness::new(
        "parallel(max=2) {\n  $ slow\n  $ fail\n  $ echo never\n}\n$ echo after",
        "",
    );
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate);
    let groups = GatedGroups::new(&gate);
    assert_eq!(
        h.run_gated(&commands, &groups, &h.ctx()),
        h.fault("$ fail", "command failed: fail (exit status 1)")
    );
    let ran: Vec<String> = commands.seen().into_iter().map(|(cmd, _)| cmd).collect();
    assert_eq!(ran.len(), 2, "{ran:?}");
    // Only the sibling still running is terminated, by its own token, with §7.7's grace.
    assert_eq!(
        groups.terminated(),
        [(commands.token_of("slow"), Duration::from_secs(10))]
    );
    assert_eq!(h.closed("branch 1").0, NodeStatus::Killed);
    assert_eq!(h.closed("branch 2").0, NodeStatus::Failed);
    assert!(h
        .opened()
        .iter()
        .all(|(_, _, _, label)| label != "branch 3"));
    assert_eq!(h.closed("parallel(max=2)").0, NodeStatus::Failed);
}

#[test]
fn a_bare_failed_sh_in_a_branch_fails_its_node_alone() {
    // The run case checks the sibling and the statement after ran; the failed `sh`'s
    // node fails while its branch's and the statement's close ok.
    let h = Harness::case(run_case!(
        "a_bare_failed_sh_in_a_branch_neither_fails_nor_cancels"
    ));
    h.commands.push_shell(exited(101));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.closed("exit 101 # cargo test --workspace — 日本").0,
        NodeStatus::Failed
    );
    assert_eq!(h.closed("branch 1").0, NodeStatus::Ok);
    assert_eq!(h.closed("branch 2").0, NodeStatus::Ok);
    assert_eq!(h.closed("parallel(max=1)").0, NodeStatus::Ok);
}

#[test]
fn a_fail_in_an_expression_cancels_the_other_branches() {
    // A branch ended by a `fail(…)` inside an expression cancels its siblings as the
    // statement does (§7.7, §7.10).
    let h = Harness::new(
        "m := { \"web-ui\": \"日本\" }\nparallel(max=2) {\n  $ slow\n  $ echo #{m[\"api-v2\"] ?? fail(\"boom — 決して\")}\n  $ echo never\n}\n$ echo after",
        "",
    );
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate);
    let groups = GatedGroups::new(&gate);
    assert_eq!(
        h.run_gated(&commands, &groups, &h.ctx()),
        h.fault("boom", "boom — 決して")
    );
    let ran: Vec<String> = commands.seen().into_iter().map(|(cmd, _)| cmd).collect();
    assert_eq!(ran, ["slow"]);
    assert_eq!(
        groups.terminated(),
        [(commands.token_of("slow"), Duration::from_secs(10))]
    );
    assert_eq!(h.closed("branch 1").0, NodeStatus::Killed);
    assert_eq!(h.closed("branch 2").0, NodeStatus::Failed);
    assert!(h
        .opened()
        .iter()
        .all(|(_, _, _, label)| label != "branch 3"));
    assert_eq!(h.closed("parallel(max=2)").0, NodeStatus::Failed);
    // The statement's fault is recorded once, when the run ends.
    let recorded: Vec<_> = h
        .opened()
        .into_iter()
        .filter(|(_, _, kind, _)| *kind == NodeKind::Lifecycle)
        .map(|(_, parent, _, label)| (parent, label))
        .collect();
    let fault = h.fault("boom", "boom — 決して");
    assert_eq!(recorded, [(None, reason(&fault).to_string())]);
}

#[test]
fn a_branch_send_runs_under_the_branch_token() {
    let h = Harness::new(
        "parallel {\n  builder <- \"review the ünï 日本 diff\"\n  $ echo b\n}",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate);
    assert_eq!(
        h.run_gated(&commands, &h.process, &h.ctx()),
        Signal::Proceed
    );
    let sent = h.worker.tasks()[0].run_token.clone();
    let echoed = commands.token_of("echo b");
    let mut tokens = [sent.as_str(), echoed.as_str()];
    tokens.sort_unstable();
    assert_eq!(tokens, ["run1+1", "run1+2"]);
}

#[test]
fn branch_tokens_are_unique_across_slots_of_one_run() {
    // Two runs of the code over one context are two slots of one run: a fresh
    // evaluator each, one counter between them.
    let h = Harness::new("parallel {\n  $ echo a\n  $ echo b\n}", "");
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate);
    let ctx = h.ctx();
    assert_eq!(h.run_gated(&commands, &h.process, &ctx), Signal::Proceed);
    assert_eq!(h.run_gated(&commands, &h.process, &ctx), Signal::Proceed);
    let tokens: BTreeSet<String> = commands.seen().into_iter().map(|(_, t)| t).collect();
    assert_eq!(
        tokens,
        BTreeSet::from(["run1+1", "run1+2", "run1+3", "run1+4"].map(String::from))
    );
}

#[test]
fn a_worktree_in_each_branch_gets_its_own_branch() {
    let h = Harness::new(
        "parallel {\n  with git.worktree(\"main\") {\n    sh(\"make\")\n  }\n  with git.worktree(\"main\") {\n    sh(\"make\")\n  }\n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.worktrees.created().len(), 2);
    assert_eq!(h.worktrees.teardown_count(), 2);
    let mut dirs: Vec<PathBuf> = h
        .commands
        .shells()
        .into_iter()
        .map(|call| call.working_dir)
        .collect();
    dirs.sort();
    assert_eq!(
        dirs,
        [PathBuf::from("/wt/run1+1"), PathBuf::from("/wt/run1+2")]
    );
}

// --- §7.9: a failure fails the run when nothing uses it ------------------------------

#[test]
fn a_dollar_value_runs_as_sh_with_its_defaults() {
    // The run case checks what each `$` value hands back; each is `sh`'s captured call
    // under the 10m default, a failed one's node failed.
    let h = Harness::case(run_case!("a_dollar_value_runs_as_sh"));
    h.commands.push_shell(exited(2));
    h.commands.push_shell(exited(1));
    h.commands.push_shell(ShellOutcome::ok());
    assert_eq!(h.run(), Signal::Proceed);
    let req = |cmd: &str| ShellRequest {
        cmd: cmd.into(),
        cwd: None,
        timeout: Some(Duration::from_secs(600)),
        capture: true,
        detached: false,
    };
    let lint = r#"printf '[%s]\n' 'a b;c' "it's // the shell's" && exit 2"#;
    let reqs: Vec<ShellRequest> = h.commands.shells().into_iter().map(|s| s.req).collect();
    assert_eq!(
        reqs,
        [
            req(lint),
            req("false"),
            req("printf '%s\\n' \"日本 ✓\" \\\n    --workspace")
        ]
    );
    assert_eq!(h.opened()[0].2, NodeKind::Cmd);
    assert_eq!(h.opened()[0].3, lint);
    assert_eq!(h.closed(lint).0, NodeStatus::Failed);
    assert_eq!(h.closed("false").0, NodeStatus::Failed);
}

#[test]
fn an_sh_call_runs_as_the_dollar_line_afkd_fmt_writes_for_it() {
    // `afkd fmt` writes these calls as `$` values (§7.11): the program it prints runs
    // the same commands and hands each value form the same result, a failed one too.
    // Both reach the runner's `run_shell`, and the trace, which both write alike, says
    // what ran. A bare `sh(…)` statement it leaves as written, since a `$` line would
    // fail the run where the call does not (§7.9).
    let bare = afkd_lang::format(&service("sh(\"make lint\")\n$ echo after", "")).unwrap();
    assert!(
        bare.contains("    sh(\"make lint\")\n    $ echo after\n"),
        "{bare}"
    );
    let written = service(
        "_ = sh(\"make lint 日本 && echo \\\"ok\\\"\")\nr := sh(\"cargo test --workspace\")\n$ echo #{r.ok} #{r.code}",
        "",
    );
    let formatted = afkd_lang::format(&written).unwrap();
    assert!(
        formatted.contains(
            "    _ = $ make lint 日本 && echo \"ok\"\n    r := $ cargo test --workspace\n"
        ),
        "{formatted}"
    );
    let run = |src: &str, lint: i32, tests: i32| {
        let h = Harness::files(&[("daemon.afkd", src)]);
        h.commands.push_shell(exited(lint));
        h.commands.push_shell(exited(tests));
        let signal = match h.run() {
            Signal::Fault(fault) => {
                let at = format!("{}: ", h.at("make lint"));
                let reason = fault.strip_prefix(&at);
                Some(
                    reason
                        .unwrap_or_else(|| panic!("{fault} is not at {at}"))
                        .to_string(),
                )
            }
            Signal::Proceed => None,
            other => panic!("{other:?}"),
        };
        (signal, h.opened())
    };
    for (lint, tests) in [(0, 0), (2, 0), (0, 1)] {
        let before = run(&written, lint, tests);
        assert_eq!(run(&formatted, lint, tests), before, "{lint} {tests}");
        let (signal, opened) = before;
        let labels: Vec<&str> = opened.iter().map(|(.., label)| label.as_str()).collect();
        assert_eq!(signal, None);
        let echo = format!("echo '{}' '{tests}'", tests == 0);
        assert_eq!(
            labels,
            [
                "make lint 日本 && echo \"ok\"",
                "cargo test --workspace",
                echo.as_str()
            ]
        );
    }
}

#[test]
fn a_failing_proc_closes_its_node_failed() {
    let h = Harness::case(run_case!("a_failing_procs_fault_reaches_the_caller"));
    assert_eq!(h.run(), h.fault("fail(\"boom\")", "boom"));
    assert_eq!(h.closed("boom").0, NodeStatus::Failed);
}

// --- §7.10 a fault on the run's record ---------------------------------------------------

/// A node of a run's record: its id, parent, kind, label and the status it closed with.
type RecordedNode = (u64, Option<u64>, NodeKind, String, Option<NodeStatus>);

/// What a run left on its record: every node it opened, in order, the ids in the order
/// they closed, and every line it narrated.
struct Record {
    nodes: Vec<RecordedNode>,
    closed: Vec<u64>,
    lines: Vec<String>,
}

impl Record {
    /// The nodes a fault was recorded as: the `Lifecycle` ones, as `(parent, label,
    /// status)`, their ids aside so two runs' records compare.
    fn faults(&self) -> Vec<(Option<u64>, String, Option<NodeStatus>)> {
        self.nodes
            .iter()
            .filter(|(_, _, kind, ..)| *kind == NodeKind::Lifecycle)
            .map(|(_, parent, _, label, status)| (*parent, label.clone(), *status))
            .collect()
    }

    /// The narrated lines holding a `[fail]` tag.
    fn fail_lines(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|line| line.contains("[fail]"))
            .map(String::as_str)
            .collect()
    }
}

impl Harness {
    /// Runs `body` in a context traced and narrated afresh: how it ended, and the
    /// record it left.
    fn recorded(&self, body: &Body) -> (Signal, Record) {
        let trace = Arc::new(RecordingTrace::default());
        let sink = crate::testutil::RecordingSink::shared();
        let ctx = self
            .ctx()
            .with_trace(TraceHandle::new(
                Arc::clone(&trace) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(EpochLogClock),
            ))
            .with_narration(Some(crate::log::CapturedOutput {
                sink: Arc::clone(&sink) as Arc<dyn crate::log::LogSink>,
                prefix: Arc::from(&b"[site] "[..]),
                node: None,
            }));
        let signal = self.run_body(&self.commands, body, &ctx);
        let events = trace.0.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let status = |id: u64| {
            events.iter().find_map(|ev| match ev {
                TraceEvent::Closed {
                    id: closed, status, ..
                } if *closed == id => Some(*status),
                _ => None,
            })
        };
        let nodes = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } => Some((
                    node.id,
                    node.parent,
                    node.kind,
                    node.label.clone(),
                    status(node.id),
                )),
                _ => None,
            })
            .collect();
        let closed = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Closed { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        let record = Record {
            nodes,
            closed,
            lines: sink.trimmed(),
        };
        (signal, record)
    }

    /// [`Self::recorded`] over `site`'s `on_run`.
    fn recorded_run(&self) -> (Signal, Record) {
        self.recorded(&self.slot(&self.service("site").on_trigger))
    }
}

// --- the code entry: an empty body, and a body its service confines -----------------

#[test]
fn an_empty_body_proceeds_and_records_nothing() {
    // A slot not written, confined or not: no node, no line, no usage.
    let h = Harness::new("$ echo unused", "jail :: sandbox {\n  network none\n}\n");
    let sink = crate::testutil::RecordingSink::shared();
    let ctx = h.ctx().with_narration(Some(crate::log::CapturedOutput {
        sink: Arc::clone(&sink) as Arc<dyn crate::log::LogSink>,
        prefix: Arc::from(&b"[site] "[..]),
        node: None,
    }));
    for body in [Body::default(), Body::default().confined(Some("jail"))] {
        let facts = h.interp(&h.commands).run(&body, &ctx);
        assert_eq!(facts.outcome, Signal::Proceed);
        assert_eq!((facts.cost, facts.turns, facts.tokens), (0.0, None, None));
    }
    assert!(h.events().is_empty(), "{:?}", h.events());
    assert!(sink.trimmed().is_empty(), "{:?}", sink.trimmed());
    assert!(h.commands.seen().is_empty());
}

#[test]
fn a_confined_body_runs_its_code_inside_the_sandbox_node() {
    // A service's `sandbox` is the outermost scope of its slot's code: the `Sandbox`
    // node is the run's root, every node the code opens — the fault the record did not
    // yet name included — parents under it, the `[fail]` line lands before `[sbox]
    // leave`, and the node closes failed with the send's usage.
    let h = Harness::new(
        "builder <- \"fix the ünï 日本 test\"\n$ echo 'after — 後'\nfail(\"boom — 失敗\")",
        &format!("jail :: sandbox {{\n  network none\n}}\n{AGENTS}"),
    );
    h.worker.push(finished(Some(2), Some(0.25), "done ✓", None));
    let body = h.slot(&h.service("site").on_trigger).confined(Some("jail"));
    let sink = crate::testutil::RecordingSink::shared();
    let ctx = h.ctx().with_narration(Some(crate::log::CapturedOutput {
        sink: Arc::clone(&sink) as Arc<dyn crate::log::LogSink>,
        prefix: Arc::from(&b"[site] "[..]),
        node: None,
    }));
    let facts = h.interp(&h.commands).run(&body, &ctx);
    let fault = h.fault("fail(", "boom — 失敗");
    assert_eq!(facts.outcome, fault);
    assert_eq!((facts.cost, facts.turns), (0.25, Some(2)));

    let (jail, root, kind) = h.node("jail");
    assert_eq!((root, kind), (None, NodeKind::Sandbox));
    let children: Vec<(Option<u64>, NodeKind, String)> = h
        .opened()
        .into_iter()
        .filter(|(id, ..)| *id != jail)
        .map(|(_, parent, kind, label)| (parent, kind, label))
        .collect();
    assert_eq!(
        children,
        [
            (Some(jail), NodeKind::Agent, "builder".to_string()),
            (Some(jail), NodeKind::Cmd, "echo 'after — 後'".to_string()),
            (Some(jail), NodeKind::Lifecycle, reason(&fault).to_string()),
        ]
    );
    let closed = h.events().into_iter().find_map(|ev| match ev {
        TraceEvent::Closed {
            id,
            status,
            cost,
            turns,
            ..
        } if id == jail => Some((status, cost, turns)),
        _ => None,
    });
    assert_eq!(closed, Some((NodeStatus::Failed, Some(0.25), Some(2))));
    assert_eq!(
        h.closed_ids().last(),
        Some(&jail),
        "the sandbox closes last"
    );

    let lines = sink.trimmed();
    assert_eq!(
        lines.first().map(String::as_str),
        Some("[site] [sbox] enter jail")
    );
    assert_eq!(
        lines.last().map(String::as_str),
        Some("[site] [sbox] leave jail")
    );
    let fail = lines
        .iter()
        .position(|l| *l == format!("[site] [fail] {}", reason(&fault)))
        .unwrap_or_else(|| panic!("no [fail] line: {lines:?}"));
    assert_eq!(
        fail,
        lines.len() - 2,
        "[fail] comes just before [sbox] leave"
    );
    // Every spawn the code made ran confined.
    assert_eq!(h.commands.sandbox_stacks(), [vec![h.policy("jail")]]);
    assert_eq!(h.worker.tasks()[0].sandbox.0, [h.policy("jail")]);
}

/// The located reason `signal` faulted with.
#[track_caller]
fn reason(signal: &Signal) -> &str {
    match signal {
        Signal::Fault(reason) => reason,
        other => panic!("the run did not fault: {other:?}"),
    }
}

#[test]
fn fail_after_a_step_records_a_failed_lifecycle_root() {
    // The step's node closed ok, so without a node of its own the run would read ok.
    let h = Harness::new("$ echo before\nfail(\"boom — 失敗\")", "");
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, h.fault("fail(", "boom — 失敗"));
    let located = reason(&signal).to_string();
    let roots: Vec<_> = record
        .nodes
        .iter()
        .map(|(_, parent, kind, label, status)| (*parent, *kind, label.as_str(), *status))
        .collect();
    assert_eq!(
        roots,
        [
            (None, NodeKind::Cmd, "echo before", Some(NodeStatus::Ok)),
            (
                None,
                NodeKind::Lifecycle,
                located.as_str(),
                Some(NodeStatus::Failed)
            ),
        ]
    );
    assert_eq!(record.fail_lines(), [format!("[site] [fail] {located}")]);
}

#[test]
fn fail_before_any_step_still_records_the_run() {
    // The card's `nested`: the fault is the run's first node, so its trace exists.
    let h = Harness::new(
        "x := \"a\"\nif x != \"\" {\n  fail(\"boom in if\")\n}\n$ echo not reached",
        "",
    );
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, h.fault("fail(", "boom in if"));
    assert!(h.commands.seen().is_empty());
    assert_eq!(
        record.faults(),
        [(None, reason(&signal).to_string(), Some(NodeStatus::Failed))]
    );
    assert_eq!(record.nodes.len(), 1, "{:?}", record.nodes);
    assert_eq!(
        record.fail_lines(),
        [format!("[site] [fail] {}", reason(&signal))]
    );
}

#[test]
fn a_fault_in_a_proc_or_a_fallback_is_recorded_once() {
    struct Row {
        body: &'static str,
        rest: &'static str,
        at: &'static str,
        message: &'static str,
    }
    let rows = [
        // Two procs deep: the procs' nodes close failed, then the run records the fault.
        Row {
            body: "outer()\n$ echo never",
            rest: "outer :: proc() {\n  inner()\n}\n\ninner :: proc() {\n  $ echo inside\n  fail(\"deep — 深い\")\n}\n",
            at: "fail(",
            message: "deep — 深い",
        },
        Row {
            body: "m := { \"web-ui\": \"日本\" }\nbranch := m[\"api-v2\"] ?? fail(\"no key — キー\")\n$ echo #{branch}",
            rest: "",
            at: "branch :=",
            message: "no key — キー",
        },
        // A reason over two lines is one node, narrated a line at a time.
        Row {
            body: "fail(\"first line\\nsecond line\")",
            rest: "",
            at: "fail(",
            message: "first line\nsecond line",
        },
        // A fault the evaluator raises of itself, not `fail`.
        Row {
            body: "m := { \"web-ui\": 1 }\nm[\"api\"] += 1\n$ echo never",
            rest: "",
            at: "+=",
            message: "no key \"api\"",
        },
    ];
    for row in rows {
        let h = Harness::new(row.body, row.rest);
        let (signal, record) = h.recorded_run();
        assert_eq!(signal, h.fault(row.at, row.message), "{}", row.body);
        let located = reason(&signal).to_string();
        assert_eq!(
            record.faults(),
            [(None, located.clone(), Some(NodeStatus::Failed))],
            "{}",
            row.body
        );
        // Opened and closed last, after every node it unwound through.
        let (last, ..) = record.nodes.last().unwrap();
        assert_eq!(record.closed.last(), Some(last), "{}", row.body);
        for (_, _, kind, label, status) in &record.nodes {
            if *kind == NodeKind::Workflow {
                assert_eq!(*status, Some(NodeStatus::Failed), "{label}");
            }
        }
        let mut lines = located.lines();
        let mut expected = vec![format!("[site] [fail] {}", lines.next().unwrap())];
        expected.extend(lines.map(|line| format!("[site] {line}")));
        let narrated: Vec<&str> = record
            .lines
            .iter()
            .map(String::as_str)
            .filter(|line| line.contains("[fail]") || line.ends_with("second line"))
            .collect();
        assert_eq!(narrated, expected, "{}", row.body);
    }
}

#[test]
fn a_failed_dollar_line_is_not_recorded_twice() {
    // Its `Cmd` node closed failed is its record, as the command seam's `[ERR]` is.
    let h = Harness::new("$ false\n$ echo never", "");
    h.commands.push(CommandStatus::code(1));
    let (signal, record) = h.recorded_run();
    assert_eq!(
        signal,
        h.fault("$ false", "command failed: false (exit status 1)")
    );
    assert_eq!(record.faults(), []);
    assert!(record.fail_lines().is_empty(), "{:?}", record.lines);
    assert_eq!(
        record
            .nodes
            .iter()
            .map(|(_, _, kind, label, status)| (*kind, label.as_str(), *status))
            .collect::<Vec<_>>(),
        [(NodeKind::Cmd, "false", Some(NodeStatus::Failed))]
    );
    // Nor when it fails inside a proc, whose node closes failed around it.
    let h = Harness::new("tidy()", "tidy :: proc() {\n  $ false\n}\n");
    h.commands.push(CommandStatus::code(1));
    let (_, record) = h.recorded_run();
    assert_eq!(record.faults(), []);
    assert!(record.fail_lines().is_empty(), "{:?}", record.lines);
}

#[test]
fn a_timed_out_sh_closes_its_node_killed() {
    let h = Harness::case(run_case!("a_timed_out_assigned_sh_is_a_result"));
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::TimedOut,
        elapsed: Duration::from_millis(200),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' '-1' 'timed out after 200ms'"]
    );
    assert_eq!(h.closed("sleep 5").0, NodeStatus::Killed);
}

// --- Results and trace nodes -----------------------------------------------------------

#[test]
fn sh_returns_a_result() {
    // The run case checks the fields a real exit and a real signal give; here, the
    // nodes they close, and the ends a run cannot cause: a host failure, and a span.
    let h = Harness::case(run_case!("sh_returns_a_result"));
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(3),
        elapsed: Duration::from_millis(1500),
        out: OutSize::Lines(3),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Signalled(15),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    let first = h.shell_lines()[0].clone();
    assert_eq!(
        h.closed(&first),
        (NodeStatus::Failed, 1500, Some(OutSize::Lines(3)))
    );
    assert_eq!(h.closed("kill -TERM $$").0, NodeStatus::Killed);

    let h = Harness::new(
        "r := sh(\"cargo test\")\nf := sh(\"x\")\n$ echo #{r.duration} #{f.code} #{f.error} #{f.stdout}",
        "",
    );
    h.commands.push_shell(ShellOutcome {
        elapsed: Duration::from_millis(1500),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::HostFailure("could not launch /bin/sh: No such file or directory".into()),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '2s' '-1' 'could not launch /bin/sh: No such file or directory' ''"]
    );
    assert_eq!(h.closed("x").0, NodeStatus::Failed);
}

#[test]
fn a_spans_duration_rounds_to_the_millisecond() {
    let h = Harness::new(
        "up := sh(\"x\")\ndown := sh(\"y\")\n$ echo #{up.duration} #{down.duration}",
        "",
    );
    for micros in [999_600, 999_400] {
        h.commands.push_shell(ShellOutcome {
            elapsed: Duration::from_micros(micros),
            ..ShellOutcome::ok()
        });
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '1s' '999ms'"]);
    // The trace node keeps its own whole milliseconds.
    assert_eq!(h.closed("x").1, 999);
}

#[test]
fn sh_passes_its_options() {
    let h = Harness::new(
        r#"sh("a", capture=false, timeout=1h)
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
        timeout: Some(Duration::from_secs(600)),
        capture: true,
        detached: false,
    };
    assert_eq!(
        reqs,
        [
            &ShellRequest {
                capture: false,
                timeout: Some(Duration::from_secs(3600)),
                ..req("a")
            },
            // Detached: never awaited, so no timeout.
            &ShellRequest {
                detached: true,
                timeout: None,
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
            // Every default: no cwd, so the run's own dir (§19.3), captured, bounded at 10m.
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
fn the_10m_default_bounds_sh_dollar_values_and_git() {
    // One default for every command path that waits (§14.1): an option-less `sh` in either
    // form, a `$` value and `git.*`; a written timeout wins, larger or smaller, and a
    // detached call has none.
    let h = Harness::new(
        r#"_ = sh("make")
_ = sh([ "make", "lint — 日本" ])
_ = $ make check
_ = git.fetch("origin", "master")
merged, _ := git.is_merged("HEAD", into="master")
_ = sh("cargo build", timeout=1h)
_ = sh([ "cargo", "test" ], timeout=1m)
_ = sh("./serve --port 8080", detached=true)
_ = sh([ "./serve", "--port", "8080" ], detached=true)"#,
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    let timeouts: Vec<Option<Duration>> = h
        .commands
        .shells()
        .iter()
        .map(|call| call.req.timeout)
        .collect();
    let ten = Some(Duration::from_secs(600));
    assert_eq!(
        timeouts,
        [
            ten,
            ten,
            ten,
            ten,
            ten,
            Some(Duration::from_secs(3600)),
            Some(Duration::from_secs(60)),
            None,
            None,
        ]
    );
}

#[test]
fn timed_out_calls_read_timed_out_after_10m() {
    // An option-less `sh`, a `$` value and `git.fetch`, each stopped by the default bound:
    // a failed result like any other (§7.9), never a fault.
    let h = Harness::new(
        r#"a := sh([ "sleep", "900" ])
b := $ sleep 900
c := git.fetch("origin", "master")
$ echo #{a.ok} #{a.code} #{a.error} / #{b.error} / #{c.ok} #{c.code} #{c.error}"#,
        "",
    );
    for _ in 0..3 {
        h.commands.push_shell(ShellOutcome {
            end: ShellEnd::TimedOut,
            ..ShellOutcome::ok()
        });
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' '-1' 'timed out after 10m' / 'timed out after 10m' / 'false' '-1' 'timed out after 10m'"]
    );
    assert_eq!(h.closed("sleep 900").0, NodeStatus::Killed);
}

#[test]
fn sh_list_passes_its_items_and_labels_the_node_quoted() {
    // The run case checks the words the command got; here, the argv and the node label,
    // the list shell-quoted.
    let h = Harness::case(run_case!("sh_list_passes_its_items_as_they_are"));
    assert_eq!(h.run(), Signal::Proceed);
    let shells = h.commands.shells();
    let argv = |items: &[&str]| ShellCommand::Argv(items.iter().map(|i| i.to_string()).collect());
    assert_eq!(
        shells[0].req.cmd,
        argv(&["printf", "<%s>\n", "stop", "my box"])
    );
    assert_eq!(
        shells[1].req.cmd,
        argv(&["printf", "[%s]\n", "a b", "$HOME", ";ls", "日本 ✓", ""])
    );
    assert_eq!(
        h.shell_lines(),
        [
            "printf '<%s>\n' stop 'my box'",
            "printf '[%s]\n' 'a b' '$HOME' ';ls' '日本 ✓' ''",
        ]
    );
    // The run tree shows each as the command line it is.
    let (_, _, kind) = h.node("printf '<%s>\n' stop 'my box'");
    assert_eq!(kind, NodeKind::Cmd);
    assert_eq!(h.closed("printf '<%s>\n' stop 'my box'").0, NodeStatus::Ok);
    h.node("printf '[%s]\n' 'a b' '$HOME' ';ls' '日本 ✓' ''");
}

#[test]
fn sh_list_and_string_forms_take_every_option_alike() {
    // One fixture of options, given to both forms, awaited and detached: the requests and
    // the contexts they reach the runner with differ only in the command.
    let options = [
        r#"timeout=1h, capture=false, cwd="sub/日本", env={ K: "v ü", "B-2": "line\ntwo" }"#,
        r#"detached=true, capture=false, cwd="/srv/ünï", env={ K: "v ü" }"#,
        r#"capture=true"#,
    ];
    let body: String = options
        .iter()
        .map(|opts| format!("_ = sh(\"x\", {opts})\n_ = sh([ \"x\" ], {opts})\n"))
        .collect();
    let h = Harness::new(&body, "");
    assert_eq!(h.run(), Signal::Proceed);
    let shells = h.commands.shells();
    assert_eq!(shells.len(), 2 * options.len());
    for pair in shells.chunks(2) {
        let [line, list] = pair else { unreachable!() };
        assert_eq!(line.req.cmd, ShellCommand::Line("x".into()));
        assert_eq!(list.req.cmd, ShellCommand::Argv(vec!["x".into()]));
        assert_eq!(
            ShellRequest {
                cmd: line.req.cmd.clone(),
                ..list.req.clone()
            },
            line.req
        );
        assert_eq!(line.working_dir, list.working_dir);
        assert_eq!(line.extra_env, list.extra_env);
    }
    assert_eq!(shells[0].req.timeout, Some(Duration::from_secs(3600)));
    assert_eq!(shells[0].req.cwd, Some(PathBuf::from("/work/sub/日本")));
    assert_eq!(shells[0].extra_env["B-2"], "line\ntwo");
    assert!(shells[2].req.detached);
    assert_eq!(shells[2].req.timeout, None);
}

#[test]
fn a_detached_sh_closes_its_node_ok_at_once() {
    let h = Harness::case(run_case!("a_detached_sh_is_ok_once_launched"));
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Launched,
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.closed("true"), (NodeStatus::Ok, 0, None));
}

#[test]
fn proc_calls_are_workflow_nodes() {
    let h = Harness::files(&[
        (
            "daemon.afkd",
            include_str!(
                "../../../lang/tests/conformance/run/proc_calls_take_defaults_and_named_arguments/daemon.afkd"
            ),
        ),
        (
            "lib/lib.afkd",
            include_str!(
                "../../../lang/tests/conformance/run/proc_calls_take_defaults_and_named_arguments/lib/lib.afkd"
            ),
        ),
    ]);
    h.commands.push_shell(exited(2));
    assert_eq!(h.run(), Signal::Proceed);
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
            (NodeKind::Cmd, "exit 2 # make lint"),
            (NodeKind::Cmd, "echo lint '2'"),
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
    assert_eq!(h.closed("exit 2 # make lint").0, NodeStatus::Failed);
    assert_eq!(h.closed("lib.tidy").0, NodeStatus::Ok);
}

/// Expressions the constant evaluator folds at load and the evaluator computes at
/// run time, from one fixture: the two must read the same.
const PARITY: [&str; 24] = [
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
    "!(2 * 3 == 6) || 2 <= 2 && 3 > 4",
    "7.0 / 2.0",
    "0.1 + 0.2",
    "1.0 / 3.0",
    "-(0.92)",
    "1_250.50 * 2.0",
    "0.0 * -1.0",
    "1_000_000_000.0 * 1_000_000_000_000.0",
    "1.5 < 2.0",
    "2.0 == 2.0",
    "[ 0.5 ] + [ 1.0 ] == [ 0.5, 1.0 ]",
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
    assert_eq!(seen[10], "echo '1h31m'");
    assert_eq!(seen[2 * 15], "echo '0.30000000000000004'");
    assert_eq!(seen[2 * 19], "echo '-0.0'");
    assert_eq!(seen[2 * 20], "echo '1000000000000000000000.0'");

    // The faults read the same at load and at run time.
    let huge = format!("1{}.0", "0".repeat(308));
    let (overflow_fold, overflow_local) = (format!("{huge} * 10.0"), format!("huge := {huge}"));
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
        ("1.0 / 0.0", "zero := 0.0", "1.0 / zero"),
        (
            overflow_fold.as_str(),
            overflow_local.as_str(),
            "huge * 10.0",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = service("$ true", &format!("BAD :: {fold}\n"));
        let errors = lowered(dir.path(), &[("daemon.afkd", &src)]).unwrap_err();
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
fn run_id_and_scratch_dir_reach_a_slot_and_a_proc_passed_run() {
    // lang-v2 §12.6: every run passes its slot `run`, an ordinary value a proc takes.
    let src = service(
        "$ echo #{run.id} #{run.scratch_dir}\nnote(run)",
        "note :: proc(r: core.Run) {\n  $ note #{r.id} in #{r.scratch_dir}\n}\n",
    );
    let h = Harness::files(&[("daemon.afkd", &src)]);
    let dirs = [
        "/scratch/rün 1 ✓",
        "/home/u/.local/state/afkd/runs/afkd__develop/260930-000705-card-w9LUcJpj-1",
        "/scratch/it's; $(id) `x`",
    ];
    let mut expected = Vec::new();
    for dir in dirs {
        let mut ctx = h.ctx();
        ctx.scratch_dir = dir.into();
        assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed, "{dir}");
        // Parity: `run.id` is the leaf `@{run:name}` renders from the same dir, which is
        // `RunFacts::run_id` and the `afkd runs` RUN column.
        let id = &run_ref::context_map(Path::new(dir))["name"];
        let (id, dir) = (shell_quote(id), shell_quote(dir));
        expected.push(format!("echo {id} {dir}"));
        expected.push(format!("note {id} in {dir}"));
    }
    assert_eq!(h.commands.seen(), expected);
    assert_eq!(
        h.commands.seen()[0],
        "echo 'rün 1 ✓' '/scratch/rün 1 ✓'",
        "the id is the dir's own name"
    );
}

#[test]
fn changes_reach_an_fswatch_slot() {
    let h = Harness::files(&[(
        "daemon.afkd",
        r#"import "core"; import "core:fswatch"

watch :: service(fswatch) {
  paths [ "src", "docs/日本" ]
  on_run(run: core.Run, changes: list[string]) {
    for c in changes {
      $ echo changed #{c}
    }
    $ echo done
  }
}
"#,
    )]);
    let paths = ["/abs/out.txt", "docs/日本/a b.md", "src/it's.rs"];
    let ctx = h
        .ctx()
        .with_payload(Payload::Changes(paths.map(String::from).to_vec()));
    let watch = &h.service("watch").on_trigger;
    assert_eq!(
        h.run_body(&h.commands, &h.slot(watch), &ctx),
        Signal::Proceed
    );
    // A forced run is passed no changes.
    let forced = h.ctx().with_payload(Payload::Changes(Vec::new()));
    assert_eq!(
        h.run_body(&h.commands, &h.slot(watch), &forced),
        Signal::Proceed
    );
    assert_eq!(
        h.commands.seen(),
        [
            "echo changed '/abs/out.txt'",
            "echo changed 'docs/日本/a b.md'",
            "echo changed 'src/it'\\''s.rs'",
            "echo done",
            "echo done",
        ]
    );
}

#[test]
fn the_request_reaches_a_webhook_slot() {
    let h = Harness::files(&[(
        "daemon.afkd",
        r#"import "core"; import "core:webhook"

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run(run: core.Run, request: webhook.Request) {
    event := request.headers["x-forge-event"] ?? "none"
    $ echo #{request.method} #{request.path} #{event} #{len(request.headers)}
    $ echo #{request.body}
  }
}
"#,
    )]);
    let body = "{\"ref\": \"refs/heads/main\",\r\n \"msg\": \"fix ünï 日本 — it's\"}\n";
    let request = WebhookRequest {
        method: "POST".into(),
        path: "/hook/***?source=forge".into(),
        body: body.into(),
        headers: BTreeMap::from([
            ("x-forge-event".into(), "push".into()),
            ("accept".into(), "text/plain, application/json".into()),
        ]),
    };
    let on_run = &h.service("hook").on_trigger;
    let ctx = h.ctx().with_payload(Payload::Request(request));
    assert_eq!(
        h.run_body(&h.commands, &h.slot(on_run), &ctx),
        Signal::Proceed
    );
    // A forced run is passed the empty request.
    let forced = h
        .ctx()
        .with_payload(Payload::Request(WebhookRequest::default()));
    assert_eq!(
        h.run_body(&h.commands, &h.slot(on_run), &forced),
        Signal::Proceed
    );
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'POST' '/hook/***?source=forge' 'push' '2'".to_string(),
            format!("echo {}", shell_quote(body)),
            "echo '' '' 'none' '0'".to_string(),
            "echo ''".to_string(),
        ]
    );
}

#[test]
fn outcome_and_item_reach_the_hooks() {
    let hooks = kanban(
        "import \"@test/kanban\"",
        r#"  on_claim(card: kanban.Card) {
    $ echo claimed #{card.id} #{card.key}
  }
  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {
    $ echo done #{card.key} #{outcome.ok} #{outcome.duration} #{outcome.error}
  }
  on_fail(_: core.Run, card: kanban.Card, outcome: core.Outcome) {
    if !outcome.ok {
      $ echo failed #{card.key} after #{outcome.duration}: #{outcome.error}
    }
  }"#,
    );
    let h = Harness::files(&[("daemon.afkd", &hooks)]);
    let item = Payload::Item(Item::new("7 ✓", "card:7 ✓"));
    let ctx = h.ctx().with_payload(item);
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let done = PostRun {
        ok: true,
        duration: Duration::from_millis(90_000),
        error: String::new(),
    };
    assert_eq!(
        h.run_hook("on_done", &ctx.clone().with_post_run(done)),
        Signal::Proceed
    );
    let error = "daemon.afkd:9: command failed: cargo test — 日本 (exit status 1)\nsecond line";
    let failed = PostRun {
        ok: false,
        duration: Duration::from_micros(999_600),
        error: error.into(),
    };
    assert_eq!(
        h.run_hook("on_fail", &ctx.with_post_run(failed)),
        Signal::Proceed
    );
    assert_eq!(
        h.commands.seen(),
        [
            "echo claimed '7 ✓' 'card:7 ✓'".to_string(),
            "echo done 'card:7 ✓' 'true' '1m30s' ''".to_string(),
            format!("echo failed 'card:7 ✓' after '1s': {}", shell_quote(error)),
        ]
    );
}

/// `daemon.afkd` with service `site` of `@test/kanban`'s `card` kind, every slot of which
/// echoes its name, then `line` over the card.
fn card_slots(line: &str) -> String {
    let slot = |head: &str, name: &str| format!("  {head} {{\n    $ echo {name} {line}\n  }}\n");
    [
        "import \"core\"\n\nimport \"@test/kanban\"\n\nsite :: service(kanban) {\n".to_string(),
        slot("on_claim(card: kanban.Card)", "claim"),
        "  on_run(run: core.Run, card: kanban.Card) {\n    for label in card.labels {\n      $ echo label #{label}\n    }\n".to_string(),
        format!("    $ echo run {line}\n    $ echo ran\n  }}\n"),
        slot("on_done(_: core.Run, card: kanban.Card, _: core.Outcome)", "done"),
        slot("on_fail(_: core.Run, card: kanban.Card, _: core.Outcome)", "fail"),
        slot("on_park(_: core.Run, card: kanban.Card, _: core.Outcome)", "park"),
        "}\n".to_string(),
    ]
    .concat()
}

/// A card handed over by `@test/kanban` with `title`, `url` and `labels` as given, `None`
/// a field it left out.
fn card(title: Option<&str>, url: Option<&str>, labels: &[&str]) -> Payload {
    let text = |t: Option<&str>| t.map(|t| Value::Str(t.into()));
    let mut item = Item::new("c-7", "kanban:c-7");
    item.fields = BTreeMap::from([
        ("title".to_string(), text(title)),
        ("url".to_string(), text(url)),
        (
            "labels".to_string(),
            Some(Value::List(
                labels.iter().map(|l| Value::Str((*l).into())).collect(),
            )),
        ),
    ]);
    item.plugin = "@test/kanban".into();
    item.handle = "Card".into();
    Payload::Item(item)
}

#[test]
fn a_handle_reads_the_fields_its_plugin_sent_in_every_slot() {
    let h = Harness::files(&[(
        "daemon.afkd",
        &card_slots("#{card.key} #{card.title} #{card.url}"),
    )]);
    let title = "カード ✓ \"q\" $(id) — 日本\nsecond line";
    let url = "https://kanban.example/c/7?q=a b";
    let ctx = h
        .ctx()
        .with_payload(card(Some(title), Some(url), &["bug", "優先 ✓"]));
    let outcome = |ok| PostRun {
        ok,
        duration: Duration::from_millis(10),
        error: String::new(),
    };
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    for (slot, ok) in [("on_done", true), ("on_fail", false), ("on_park", true)] {
        let ctx = ctx.clone().with_post_run(outcome(ok));
        assert_eq!(h.run_hook(slot, &ctx), Signal::Proceed, "{slot}");
    }
    let line = |slot: &str| {
        format!(
            "echo {slot} 'kanban:c-7' {} {}",
            shell_quote(title),
            shell_quote(url)
        )
    };
    assert_eq!(
        h.commands.seen(),
        [
            line("claim"),
            "echo label 'bug'".to_string(),
            "echo label '優先 ✓'".to_string(),
            line("run"),
            "echo ran".to_string(),
            line("done"),
            line("fail"),
            line("park"),
        ]
    );
}

#[test]
fn a_field_its_plugin_did_not_send_fails_the_run_naming_it() {
    let h = Harness::files(&[("daemon.afkd", &card_slots("#{card.url}"))]);
    // Sent empty is sent: only a field left out is unreadable.
    let ctx = h.ctx().with_payload(card(Some(""), None, &[]));
    assert_eq!(
        h.run_over(&h.commands, &ctx),
        h.fault("$ echo run", "@test/kanban sent no url for this card")
    );
    assert_eq!(
        h.run_hook("on_claim", &ctx),
        h.fault("$ echo claim", "@test/kanban sent no url for this card")
    );
    // The loop before the read ran, over a list sent empty; the line after it did not.
    assert!(h.commands.seen().is_empty(), "{:?}", h.commands.seen());
    let h = Harness::files(&[("daemon.afkd", &card_slots("#{card.title}"))]);
    let ctx = h.ctx().with_payload(card(Some(""), None, &[]));
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo run ''", "echo ran"]);
}

#[test]
fn a_base_slot_binds_nothing() {
    // `on_start()` takes no run: a context carrying a payload passes it nothing.
    let src = service("$ true", "").replacen(
        "  on_run(run: core.Run) {",
        "  on_start() {\n    $ echo up ✓\n  }\n  on_run(run: core.Run) {",
        1,
    );
    let h = Harness::files(&[("daemon.afkd", &src)]);
    let ctx = h
        .ctx()
        .with_payload(Payload::Changes(vec!["src/a.rs".into()]));
    assert_eq!(
        h.run_body(&h.commands, &h.slot(&h.service("site").init), &ctx),
        Signal::Proceed
    );
    assert_eq!(h.commands.seen(), ["echo up ✓"]);
}

#[test]
fn a_named_parameter_the_run_did_not_pass_fails_when_read() {
    // Only a trigger bug gets here: every trigger stamps what its kind names. A slot that
    // only names the parameter runs; reading it fails the run at that statement.
    let hooks = kanban(
        "import \"@test/kanban\"",
        "  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {\n    $ echo first #{run.id}\n    $ echo #{outcome.ok}\n  }",
    );
    let h = Harness::files(&[("daemon.afkd", &hooks)]);
    let post_run = PostRun {
        ok: true,
        duration: Duration::ZERO,
        error: String::new(),
    };
    // No item stamped: the outcome sits where the card belongs, so `outcome` is past the
    // end of what was passed.
    assert_eq!(
        h.run_hook("on_done", &h.ctx().with_post_run(post_run)),
        h.fault(
            "$ echo #{outcome.ok}",
            "slot parameter outcome is not passed to this run"
        )
    );
    assert_eq!(h.commands.seen(), ["echo first 'run1'"]);
}

/// A sandbox that does not list the scratch dir still binds it read-write (lang-v2
/// §10.1): the lowered policy carries the run's scratch dir as a deferred reference, and
/// the spawn chokepoint binds it against the run's own context
/// (`afkd-sandbox`'s `deferred_scratch_ref_resolves_to_the_current_run_at_spawn`).
#[test]
fn a_sandbox_omitting_scratch_still_binds_it() {
    let src = service(
        "$ echo unconfined\nwith sandbox(jail) {\n  $ touch #{run.scratch_dir}/x\n}",
        "jail :: sandbox {\n  read_only [ \"/usr/\" ]\n  network none\n}\n",
    );
    let h = Harness::files(&[("daemon.afkd", &src)]);
    let mut ctx = h.ctx();
    ctx.scratch_dir = "/scratch/rün 1 ✓".into();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo unconfined", "touch '/scratch/rün 1 ✓'/x"]
    );
    let stacks = h.commands.sandbox_stacks();
    let [policy] = stacks[1].as_slice() else {
        panic!("one sandbox: {stacks:?}");
    };
    let binds: Vec<String> = policy
        .policy()
        .list("read_write")
        .iter()
        .map(|raw| afkd_lang::bind_run_context(raw, &ctx.run_context_map()).unwrap())
        .collect();
    assert_eq!(binds, ["/scratch/rün 1 ✓"]);
}

#[test]
fn self_outside_a_service_run_faults() {
    // The run case checks `self` in a service's run; outside one there is none.
    let h = Harness::case(run_case!("self_names_the_running_service"));
    let outside = RunContext::new("/work", "/scratch/run1", RunToken::new("run1"));
    assert_eq!(
        h.run_over(&h.commands, &outside),
        h.fault("self.name", "self is not available outside a service run")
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
    assert_eq!(
        h.run_body(&h.commands, &Body::new(Some(tidy.code.clone())), &h.ctx()),
        h.fault("tidy ::", "a proc takes parameters: call it from code")
    );
    assert!(h.commands.seen().is_empty());
}

// --- §9.3 agent sends and their replies ----------------------------------------------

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
        fields: BTreeMap::new(),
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

const REVIEW: &str = r#"
review :: proc(run: core.Run, diff: string) -> bool {
  critic :: agent(claude) {
    model  "opus"
    effort high
  }
  MAX_TRIES :: 3

  for _ in 0..<MAX_TRIES {
    r := critic <- "is this diff safe to ship? #{diff}"
    if r.ok && r.text == "yes" { return true }
  }
  return false
}
"#;

/// A local agent and constant run inside their proc: the agent is hoisted under
/// `review::critic` and asked under the running service, the loop bound by the local
/// constant, until it says yes.
#[test]
fn a_local_agent_and_constant_run_inside_their_proc() {
    let h = Harness::new(
        "ok := review(run, \"rename ünï — 日本\")\n$ echo #{ok}",
        REVIEW,
    );
    h.worker.push(finished(Some(1), None, "no", None));
    h.worker.push(finished(Some(1), None, "yes", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    let tasks = h.worker.tasks();
    let sent: Vec<_> = tasks
        .iter()
        .map(|task| {
            (
                task.agent_name.as_str(),
                task.service_name.as_deref(),
                task.prompt.as_str(),
            )
        })
        .collect();
    let ask = (
        "review::critic",
        Some("site"),
        "is this diff safe to ship? rename ünï — 日本",
    );
    assert_eq!(sent, [ask, ask]);
}

/// A backtick block prompt reaches the agent dedented to its closing fence (lang-v2 §2.6):
/// the opener's and closer's newlines dropped, the indentation they share stripped, deeper
/// indentation and an interpolation kept, and a blank line surviving as an empty one. The
/// lexer's own tests pin the dedent; this is the one seam that observes the text a worker
/// actually receives.
#[test]
fn a_backtick_prompt_reaches_the_agent_dedented_to_its_closing_fence() {
    let h = Harness::new(
        "attempt := 2\nbuilder <- `\n  alpha, try #{attempt}\n    beta — ünï 日本\n\n  gamma `x`\n  `",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    let tasks = h.worker.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].prompt,
        "alpha, try 2\n  beta — ünï 日本\n\ngamma `x`"
    );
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
fn reply_cost_reads_the_reported_dollars() {
    let h = Harness::new(
        "costs: list[float] = []\nfor task in [\"plan\", \"日本語 docs\", \"build\", \"review\", \"ship\"] {\n  r := builder <- task\n  costs += [r.cost]\n}\n$ echo #{costs[0]} #{costs[1]} #{costs[2]} #{costs[3]} #{costs[4]}",
        AGENTS,
    );
    h.worker.push(finished(Some(1), Some(0.4213185), "", None));
    h.worker.push(finished(Some(1), None, "", None));
    h.worker.push(finished(Some(2), Some(0.25), "", None));
    h.worker.push(RunOutcome::NoReply);
    h.worker.push(RunOutcome::CutShort);
    assert_eq!(h.run(), Signal::Proceed);
    // Unrounded and without a `$`; unreported and failed sends read `0.0`.
    assert_eq!(
        h.commands.seen(),
        ["echo '0.4213185' '0.0' '0.25' '0.0' '0.0'"]
    );
}

/// The card's budget loop: a float local sums each reply's cost and fails the run once
/// it is over, and the run's own cost still folds every send.
#[test]
fn a_budget_sums_reply_costs_and_fails_over_it() {
    let h = Harness::new(
        "work(builder, [\"plan the 日本語 docs\", \"build it\", \"ship — ✓\"])\n$ echo never",
        &format!(
            "{AGENTS}\nwork :: proc(a: claude.Agent, tasks: list[string]) {{\n  spent := 0.0\n  for task in tasks {{\n    reply := a <- task\n    spent += reply.cost\n    if spent > 0.6 {{ fail(\"over budget: #{{spent}}\") }}\n  }}\n}}\n"
        ),
    );
    h.worker.push(finished(Some(3), Some(0.25), "", None));
    h.worker.push(finished(Some(5), Some(0.5), "", None));
    h.worker.push(finished(Some(1), Some(0.125), "", None));
    let facts = h.facts(&h.ctx());
    assert_eq!(facts.outcome, h.fault("over budget", "over budget: 0.75"));
    assert_eq!(facts.cost, 0.75);
    assert_eq!(h.worker.tasks().len(), 2);
    assert!(h.commands.seen().is_empty());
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
fn a_failed_send_as_a_statement_lets_the_run_continue() {
    // §7.9: a send on its own drops its reply, a failed one too; its node still records
    // the failure.
    let h = Harness::new("builder <- \"fix the build ✓\"\n$ echo next", AGENTS);
    h.worker.push(RunOutcome::NoReply);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo next"]);
    assert_eq!(h.closed("builder").0, NodeStatus::Failed);

    // A finished one continues the same way.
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

/// §9.4's three modes, as the key each agent's worker keeps its conversation under and
/// the `(service, agent, claim)` triple the claude and codex workers fold it with
/// (`plan_session`, whose own tests pin the folding per mode): `none` has no key, a cold
/// start every send; `per_claim` is the claim's thread; `shared` is one constant key.
#[test]
fn session_none_per_claim_and_shared_key_by_service_and_agent() {
    let src = service(
        "a := cold <- \"one\"\nb := groomer <- \"two\"\nc := keeper <- \"three\"\n$ echo #{a.ok} #{b.ok} #{c.ok}",
        "",
    )
    .replacen(
        "\n",
        "\n\nimport \"@test/kanban\"\nimport \"vendor:claude\"\nimport \"vendor:codex\"\n",
        1,
    )
    .replacen("service(manual)", "service(kanban)", 1)
    .replacen("on_run(run: core.Run)", "on_run(run: core.Run, card: kanban.Card)", 1)
        + "\ncold :: agent(claude) {\n  session none\n}\n\ngroomer :: agent(claude) {\n  session per_claim\n}\n\nkeeper :: agent(codex) {\n  session shared\n}\n";
    let h = Harness::files(&[("daemon.afkd", &src)]);
    let session = |name: &str| {
        let agent = h.config.agents.iter().find(|a| a.name == name).unwrap();
        agent.settings.scalar("session").ok().map(str::to_string)
    };
    assert_eq!(session("cold"), None);
    assert_eq!(session("groomer").as_deref(), Some("@{run:thread}"));
    assert_eq!(session("keeper").as_deref(), Some("shared"));
    let mut ctx = h.ctx();
    ctx.claim = Some("card 42: fix ünï".into());
    for _ in 0..3 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let sent: Vec<_> = h
        .worker
        .tasks()
        .iter()
        .map(|task| {
            (
                task.service_name.clone(),
                task.agent_name.clone(),
                task.claim.clone(),
            )
        })
        .collect();
    let claim = Some("card 42: fix ünï".to_string());
    let site = Some("site".to_string());
    assert_eq!(
        sent,
        [
            (site.clone(), "cold".to_string(), claim.clone()),
            (site.clone(), "groomer".to_string(), claim.clone()),
            (site, "keeper".to_string(), claim),
        ]
    );
}

// --- §9.5 session values ----------------------------------------------------------------

/// The claude agent `coder` and the codex agent `reviewer`, beside `site`.
const CODERS: &str =
    "\ncoder :: agent(claude) {\n  timeout 20m\n}\n\nreviewer :: agent(codex) {\n  timeout 5m\n}\n";

/// The session key each task the worker was handed carried, in order.
fn session_keys(h: &Harness) -> Vec<Option<String>> {
    h.worker
        .tasks()
        .into_iter()
        .map(|task| task.session)
        .collect()
}

/// A context for run `run` of `site`, as [`Harness::ctx`] makes run1's.
fn run_ctx(run: &str) -> RunContext {
    RunContext::new("/work", format!("/scratch/{run}"), RunToken::new(run)).with_service("site")
}

/// Each task carries its conversation's key and the plain one none, so the agent's
/// setting decides it as before.
#[test]
fn a_session_continues_its_conversation_and_a_plain_send_is_unaffected() {
    let src = r##"import "core"
import "vendor:claude"
import "@test/kanban"

coder :: agent(claude) {
  model "opus"
}

site :: service(kanban) {
  on_claim(card: kanban.Card) {
    chat := claude.session_open(coder)                 // a new conversation
    chat <- "read task.md and plan the change"
    chat <- `
      now implement the plan — 計画を実装する
      and run the tests
      `
    review(chat)

    memory := claude.session_open(coder, card.key)     // resumes this card's conversation across runs
    memory <- "the reviewer asked for changes, apply them"

    coder <- "summarise the repo"                      // a plain send is unchanged
  }
  on_run(run: core.Run, card: kanban.Card) {
    $ true
  }
}

review :: proc(chat: claude.Session) {
  r := chat <- "list the risks in what you just wrote"
  if !r.ok { fail(r.error) }
}
"##;
    let h = Harness::files(&[("daemon.afkd", src)]);
    let mut item = Item::new("c-7", "kanban:c-7 ✓ 日本");
    item.plugin = "@test/kanban".into();
    item.handle = "Card".into();
    let ctx = h.ctx().with_payload(Payload::Item(item));
    for _ in 0..5 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let chat = Some("run1/session-1".to_string());
    assert_eq!(
        session_keys(&h),
        [
            chat.clone(),
            chat.clone(),
            chat,
            Some("kanban:c-7 ✓ 日本".to_string()),
            None,
        ]
    );
    let tasks = h.worker.tasks();
    assert!(tasks.iter().all(|task| task.agent_name == "coder"));
    assert_eq!(
        tasks[1].prompt,
        "now implement the plan — 計画を実装する\nand run the tests"
    );
    assert_eq!(tasks[2].prompt, "list the risks in what you just wrote");
    // Each send is the same `Agent` node a plain send is.
    let agents = h
        .opened()
        .into_iter()
        .filter(|(_, _, kind, _)| *kind == NodeKind::Agent)
        .count();
    assert_eq!(agents, 5);
}

#[test]
fn a_keyed_session_resumes_across_runs_and_an_open_one_does_not() {
    let h = Harness::new(
        "chat := claude.session_open(coder)\nagain := claude.session_open(coder)\nmemory := claude.session_open(coder, \"notes — メモ ✓\")\nnone := claude.session_open(coder, nil)\npassed := open_with()\nchat <- \"one\"\nagain <- \"two\"\nmemory <- \"three\"\nnone <- \"four\"\npassed <- \"five\"",
        &format!("{CODERS}\nopen_with :: proc(key: string? = nil) -> claude.Session {{\n  return claude.session_open(coder, key)\n}}\n"),
    );
    for run in ["run1", "run2"] {
        for _ in 0..5 {
            h.worker.push(RunOutcome::finished());
        }
        assert_eq!(
            h.run_over(&h.commands, &run_ctx(run)),
            Signal::Proceed,
            "{run}"
        );
    }
    let key = |k: &str| Some(k.to_string());
    assert_eq!(
        session_keys(&h),
        [
            key("run1/session-1"),
            key("run1/session-2"),
            key("notes — メモ ✓"),
            key("run1/session-3"),
            key("run1/session-4"),
            key("run2/session-1"),
            key("run2/session-2"),
            key("notes — メモ ✓"),
            key("run2/session-3"),
            key("run2/session-4"),
        ]
    );
}

#[test]
fn session_keys_are_unique_across_slots_procs_and_branches() {
    let h = Harness::new(
        "a := claude.session_open(coder)\nparallel {\n  open() <- \"in a branch\"\n  open() <- \"in another\"\n}\na <- \"after\"\nopen() <- \"from a proc\"",
        &format!("{CODERS}\nopen :: proc() -> claude.Session {{\n  return claude.session_open(coder)\n}}\n"),
    );
    h.worker.set_dwell(Duration::from_millis(1));
    for _ in 0..8 {
        h.worker.push(RunOutcome::finished());
    }
    // Two slots of one run share its counter, as the run's context's clones do.
    let ctx = h.ctx();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let keys: Vec<String> = session_keys(&h).into_iter().map(Option::unwrap).collect();
    assert_eq!(keys.len(), 8);
    let numbers: BTreeSet<&str> = keys
        .iter()
        .map(|key| key.rsplit_once("/session-").unwrap().1)
        .collect();
    assert_eq!(numbers.len(), 8, "{keys:?}");
    // A branch's sessions are under its own token, the rest under the run's.
    let branched = keys.iter().filter(|key| key.starts_with("run1+")).count();
    assert_eq!(branched, 4, "{keys:?}");
    assert!(keys.iter().all(|key| key.starts_with("run1")), "{keys:?}");
}

#[test]
fn an_empty_session_key_fails_the_run() {
    let h = Harness::new(
        "key := \"\"\nnotes := claude.session_open(coder, key)\nnotes <- \"never sent\"",
        CODERS,
    );
    assert_eq!(
        h.run(),
        h.fault(
            "session_open(coder, key)",
            "claude.session_open: the key is empty"
        )
    );
    assert!(h.worker.tasks().is_empty());
}

#[test]
fn a_failed_send_on_a_session_follows_7_9() {
    let h = Harness::new(
        "chat := codex.session_open(reviewer, \"review ✓\")\nr := chat <- \"assigned\"\n$ echo #{r.ok} #{r.error}\nchat <- \"unused\"\n$ echo after",
        CODERS,
    );
    h.worker.push(RunOutcome::Unfinished);
    h.worker.push(RunOutcome::NoReply);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'false' 'stopped at its turn limit'", "echo after"]
    );
    assert_eq!(
        session_keys(&h),
        [Some("review ✓".to_string()), Some("review ✓".to_string())]
    );
}

#[test]
fn session_equality_is_the_conversation() {
    let h = Harness::new(
        "a := claude.session_open(coder)\ncopy := a\nb := claude.session_open(coder)\nk1 := claude.session_open(coder, \"notes\")\nk2 := claude.session_open(coder, \"notes\")\nother := claude.session_open(critic, \"notes\")\nboth := [a, k1]\n$ echo #{a == copy} #{a == b} #{k1 == k2} #{k1 == other} #{contains(both, b)} #{contains(both, k2)}",
        &format!("{CODERS}\ncritic :: agent(claude) {{\n  timeout 5m\n}}\n"),
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'true' 'false' 'true' 'false' 'false' 'true'"]
    );
}

#[test]
fn a_session_stored_in_a_map_or_a_struct_field_is_the_same_conversation() {
    let h = Harness::new(
        "chat := claude.session_open(coder)\nby_name := { first: chat }\npair := Pair{ chat: chat, label: \"naïve — 素朴\" }\nchat <- \"one\"\n(by_name[\"first\"] ?? chat) <- \"two\"\npair.chat <- \"three\"\n$ echo #{pair.chat == chat} #{pair.label}",
        &format!("{CODERS}\nPair :: struct {{\n  chat: claude.Session,\n  label: string,\n}}\n"),
    );
    for _ in 0..3 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run(), Signal::Proceed);
    let chat = Some("run1/session-1".to_string());
    assert_eq!(session_keys(&h), [chat.clone(), chat.clone(), chat]);
    assert_eq!(h.commands.seen(), ["echo 'true' 'naïve — 素朴'"]);
}

#[test]
fn parallel_sends_on_one_session_run_one_at_a_time() {
    let h = Harness::new(
        "chat := claude.session_open(coder)\nparallel {\n  chat <- \"a ✓\"\n  chat <- \"b ✓\"\n}",
        CODERS,
    );
    h.worker.set_dwell(Duration::from_millis(100));
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.worker.peak_in_flight(), 1);
    let chat = Some("run1/session-1".to_string());
    assert_eq!(session_keys(&h), [chat.clone(), chat]);
}

#[test]
fn parallel_plain_sends_still_overlap() {
    // The control for the test above: without a session the two sends overlap, so the
    // probe can see two at once.
    let h = Harness::new(
        "parallel {\n  coder <- \"a ✓\"\n  coder <- \"b ✓\"\n}",
        CODERS,
    );
    h.worker.set_dwell(Duration::from_millis(300));
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.worker.peak_in_flight(), 2);
    assert_eq!(session_keys(&h), [None, None]);
}

#[test]
fn two_handles_on_one_key_share_a_gate() {
    let h = Harness::new(
        "x := claude.session_open(coder, \"notes\")\ny := claude.session_open(coder, \"notes\")\nz := claude.session_open(critic, \"notes\")\nparallel {\n  x <- \"a\"\n  y <- \"b\"\n}",
        &format!("{CODERS}\ncritic :: agent(claude) {{\n  timeout 5m\n}}\n"),
    );
    h.worker.set_dwell(Duration::from_millis(100));
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.worker.peak_in_flight(), 1);
}

#[test]
fn a_cancelled_branch_waiting_on_a_session_does_not_send() {
    // One branch's send is in the worker, holding the conversation, while the other
    // waits its turn; the run is stopped then. The waiting send ends `stopped` and the
    // worker never sees it, though it got the conversation once the first was done.
    let h = Harness::new(
        "chat := claude.session_open(coder)\nparallel {\n  chat <- \"a ✓\"\n  chat <- \"b ✓\"\n}",
        CODERS,
    );
    h.worker.set_dwell(Duration::from_millis(300));
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::finished());
    let stop = StopToken::new();
    let ctx = h.ctx().with_stop(stop.clone());
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&h.commands, &ctx));
        let started = h.worker.wait_for_runs(1, Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(50));
        stop.stop();
        let signal = run.join().unwrap_or_else(|_| panic!("the run panicked"));
        (started, signal)
    });
    let (started, signal) = signal;
    assert!(started, "a send reached the worker");
    let tasks = h.worker.tasks();
    assert_eq!(tasks.len(), 1);
    let waiting = if tasks[0].prompt == "a ✓" {
        "chat <- \"b ✓\""
    } else {
        "chat <- \"a ✓\""
    };
    assert_eq!(signal, h.fault(waiting, "stopped"));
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
        fields: BTreeMap::new(),
    });
    h.worker.push(RunOutcome::Finished {
        turns: Some(1),
        cost: None,
        tokens: Some(24_885),
        text: String::new(),
        session: None,
        fields: BTreeMap::new(),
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

/// Parity: a `claude.Reply`'s `cost` reads exactly the run's folded cost as a float,
/// and its `turns` as v1's `@{run:turns}` renders the same run's facts, over one fixture
/// of adversarial envelopes: rounding edges, absent fields, a huge count. v1's
/// `@{run:cost}` over those facts keeps its own `$0.42` spelling.
#[test]
fn reply_cost_and_turns_read_as_the_runs_cost_and_turns() {
    let envelopes = [
        (Some(0.4219), Some(7), "$0.42"),
        (None, None, "$0.00"),
        (Some(0.005), Some(1), "$0.01"),
        (Some(0.0), Some(0), "$0.00"),
        (Some(12_345.678_9), Some(u32::MAX), "$12345.68"),
        (Some(1e-9), None, "$0.00"),
    ];
    for (cost, turns, display) in envelopes {
        let h = Harness::new(
            "r := builder <- \"go\"\n$ echo #{r.cost} #{r.turns}",
            AGENTS,
        );
        h.worker.push(finished(turns, cost, "", None));
        let facts = h.facts(&h.ctx());
        let folded = afkd_lang::Float::new(facts.cost).unwrap();
        let v1 = run_ref::substitute(&format!("echo '{folded}' '@{{run:turns}}'"), &facts);
        assert_eq!(h.commands.seen(), [v1], "{cost:?} {turns:?}");
        assert_eq!(
            run_ref::substitute("@{run:cost}", &facts),
            display,
            "{cost:?}"
        );
    }
}

/// `site` running `body` beside a `@test/kanban` scorer agent.
fn scorer_program(body: &str) -> String {
    service(
        body,
        "\nscorer :: agent(kanban.scorer) {\n  timeout 5m\n}\n",
    )
    .replacen("\n", "\n\nimport \"@test/kanban\"\n", 1)
}

/// `@test/kanban`'s scorer fields as a send that did not finish reads them.
fn scorer_blanks() -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("verdict".into(), Value::Str(String::new())),
        ("score".into(), Value::Int(0)),
        ("turns".into(), Value::Int(0)),
        ("tags".into(), Value::List(Vec::new())),
    ])
}

/// A plugin kind's reply reads the fields its manifest declares as the plugin reported
/// them, a `turns` of its own over afkd's, beside its `text` and the compiled-in extras.
#[test]
fn a_plugin_replys_declared_fields_read_as_reported() {
    let h = Harness::files(&[(
        "daemon.afkd",
        &scorer_program(
            "r := scorer <- \"score it\"\n$ echo #{r.text} #{r.verdict} #{r.score} #{r.turns} #{len(r.tags)} #{r.tags[1]} #{r.cost}",
        ),
    )]);
    h.worker.push(RunOutcome::Finished {
        turns: Some(9),
        cost: None,
        tokens: None,
        text: "LGTM — デプロイ ok\nsecond line".into(),
        session: None,
        fields: BTreeMap::from([
            ("verdict".into(), Value::Str("approve ✓".into())),
            ("score".into(), Value::Int(-4)),
            ("turns".into(), Value::Int(3)),
            (
                "tags".into(),
                Value::List(vec![Value::Str("ünï".into()), Value::Str("日本".into())]),
            ),
        ]),
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.worker.tasks()[0].worker_kind, "@test/kanban.scorer");
    assert_eq!(
        h.commands.seen(),
        ["echo 'LGTM — デプロイ ok\nsecond line' 'approve ✓' '-4' '3' '2' '日本' '0.0'"]
    );
}

/// A plugin kind's send that did not finish reads every declared field at its type's
/// zero, as its core fields read empty: no reply, a worker fault, the deadline.
#[test]
fn a_plugin_reply_that_did_not_finish_reads_its_declared_fields_at_zero() {
    let program = scorer_program(
        "r := scorer <- \"score it\"\n$ echo #{r.ok} #{r.error} #{r.verdict} #{r.score} #{r.turns} #{len(r.tags)}",
    );
    let ends: [(Result<RunOutcome, WorkerError>, &str); 3] = [
        (Ok(RunOutcome::NoReply), "no reply"),
        (
            Err(WorkerError::Unavailable(
                "it wrote a malformed outcome envelope".into(),
            )),
            "it wrote a malformed outcome envelope",
        ),
        (Ok(RunOutcome::CutShort), "timed out after 5m"),
    ];
    for (end, error) in ends {
        let h = Harness::files(&[("daemon.afkd", &program)]);
        h.worker
            .set_blank_reply_fields("@test/kanban.scorer", scorer_blanks());
        match end {
            Ok(outcome) => h.worker.push(outcome),
            Err(fault) => h.worker.push_error(fault),
        }
        assert_eq!(h.run(), Signal::Proceed, "{error}");
        assert_eq!(
            h.commands.seen(),
            [format!("echo 'false' '{error}' '' '0' '0' '0'")]
        );
    }
}

/// A field the plugin's manifest does not declare is no field of its reply: it faults
/// at run time as a compiled-in reply's unknown field does.
#[test]
fn a_plugin_reply_has_no_undeclared_field() {
    let program = scorer_program("r := scorer <- \"score it\"\n$ echo #{r.verdikt}");
    let h = Harness::files(&[("daemon.afkd", &program)]);
    h.worker.push(RunOutcome::Finished {
        turns: None,
        cost: None,
        tokens: None,
        text: String::new(),
        session: None,
        fields: scorer_blanks(),
    });
    assert_eq!(
        h.run(),
        h.fault("r.verdikt", "an agent's reply has no field verdikt")
    );
    assert!(h.commands.seen().is_empty());
}

// --- §14 std functions -----------------------------------------------------------------

/// The std imports card's example (lang-v2 §3.4), its service named `site` as the harness
/// runs it.
const STD_IMPORTS_EXAMPLE: &str = r##"import "core"
import "core:fs"
import "core:daily"

site :: service(daily) {
  at [ "02:00" ]

  on_run(run: core.Run) {
    notes, _ := fs.read_file("#{run.scratch_dir}/notes.md")
    $ echo #{notes}
  }
}
"##;

#[test]
fn the_std_imports_example_runs() {
    // With its imports and through an `as` name: one file read, one command, whichever
    // way `fs` is reached.
    let aliased = STD_IMPORTS_EXAMPLE
        .replace("import \"core:fs\"", "import \"core:fs\" as std_fs")
        .replace("fs.read_file(", "std_fs.read_file(");
    for src in [STD_IMPORTS_EXAMPLE.to_string(), aliased] {
        let h = Harness::files(&[("daemon.afkd", &src)]);
        h.fs.put("/scratch/run1/notes.md", "夜間 — ünï's notes\nline two");
        assert_eq!(h.run(), Signal::Proceed, "{src}");
        assert_eq!(
            h.commands.seen(),
            ["echo '夜間 — ünï'\\''s notes\nline two'"],
            "{src}"
        );
    }
}

#[test]
fn fs_read_file_reads_a_file_against_the_current_directory() {
    let h = Harness::new(
        "p, _ := fs.read_file(\"prompts/40 commit ✓.md\")\n$ printf %s #{p}\nprompt, _ := fs.read_file(\"/etc/afkd/prompt.md\")\nbuilder <- prompt\ngone, _ := fs.read_file(\"gone.md\")\n$ echo [#{gone}]",
        AGENTS,
    );
    h.fs.put("/work/prompts/40 commit ✓.md", "line one\nünï 日本 it's\n");
    h.fs.put("/etc/afkd/prompt.md", "commit the work\n\nthen stop");
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["printf %s 'line one\nünï 日本 it'\\''s\n'", "echo ['']"]
    );
    assert_eq!(h.worker.tasks()[0].prompt, "commit the work\n\nthen stop");
}

#[test]
fn fs_read_file_destructured_hands_back_its_error() {
    let h = Harness::new(
        "text, err := fs.read_file(\"gone.md\")\nreason := \"none\"\nif err != nil {\n    text = \"no notes\"\n    reason = \"#{err.message} at #{err.path}\"\n}\nt2, e2 := fs.read_file(\"notes ünï.md\")\nt3, _ := (fs.read_file(\"gone.md\"))\na, y := fs.read_file(\"notes ünï.md\")\na, y = fs.read_file(\"/srv/ノート/gone ✓.md\")\n_ = fs.read_file(\"gone.md\")\n$ printf %s #{text} #{reason} #{t2} #{e2 == nil} [#{t3}] [#{a}] #{y == nil}\nif y != nil {\n    $ printf %s #{y.path} #{y.message}\n}",
        "",
    );
    h.fs.put("/work/notes ünï.md", "line one\nünï 日本 it's\n");
    assert_eq!(h.run(), Signal::Proceed);
    // The error's path is the one the call was given, relative or not; its message the
    // bare reason.
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'no notes' 'no such file at gone.md' 'line one\nünï 日本 it'\\''s\n' 'true' [''] [''] 'false'",
            "printf %s '/srv/ノート/gone ✓.md' 'no such file'",
        ]
    );
}

/// A missing file whose path is unicode and spaced.
const GONE: &str = "notes ünï/gone ✓.md";

#[test]
fn fs_read_file_never_fails_the_run_by_itself() {
    // Dropped, half-taken, or taken with its error read only in passing: a missing file
    // is a value, and the run carries on.
    let h = Harness::new(
        &format!(
            "_ = fs.read_file(\"{GONE}\")\ntext, _ := fs.read_file(\"{GONE}\")\nt, e := fs.read_file(\"{GONE}\")\n$ printf %s [#{{text}}] [#{{t}}] #{{e != nil}}\n$ echo next"
        ),
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["printf %s [''] [''] 'true'", "echo next"]
    );
}

/// A pipeline's prompt reader: a missing or unreadable prompt fails the run through
/// `fail`, naming the path and the reason, as a develop pipeline does.
const PROMPT_PROC: &str = r##"
PROMPTS :: "prompts ünï"

// A prompt file's text; a missing or unreadable one fails the run.
prompt :: proc(name: string) -> string {
  text, err := fs.read_file("#{PROMPTS}/#{name}")
  if err != nil { fail("cannot read #{err.path}: #{err.message}") }
  return text
}
"##;

#[test]
fn a_prompt_proc_fails_the_run_on_a_missing_file() {
    let body = "builder <- prompt(\"40 commit ✓.md\")\n$ echo next";
    let rest = format!("{AGENTS}{PROMPT_PROC}");
    let missing = Harness::new(body, &rest);
    assert_eq!(
        missing.run(),
        missing.fault(
            "fail(\"cannot read",
            "cannot read prompts ünï/40 commit ✓.md: no such file"
        )
    );
    assert!(missing.worker.tasks().is_empty());
    assert!(missing.commands.seen().is_empty());

    let present = Harness::new(body, &rest);
    let text = "# Commit — 日本 ✓\n\nit's `git add`, then stop\n";
    present.fs.put("/work/prompts ünï/40 commit ✓.md", text);
    present.worker.push(RunOutcome::finished());
    assert_eq!(present.run(), Signal::Proceed);
    assert_eq!(present.worker.tasks()[0].prompt, text);
    assert_eq!(present.commands.seen(), ["echo next"]);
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
        "a := fs.make_dir(\"out/ünï 日本\", parents=true)\nb := fs.make_dir(\"logs/today\")\nif b != nil {\n    $ echo #{a == nil} #{b.path} #{b.message}\n}\nfs.make_dir(\"logs/today\")\n$ echo after",
        "",
    );
    // The bare one failed too, and the run went on (§7.9).
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'logs/today' 'could not create logs/today: parent missing'",
            "echo after"
        ]
    );
    assert!(h.fs.is_dir(Path::new("/work/out/ünï 日本")));
    assert_eq!(h.opened()[0].2, NodeKind::Fs);
    assert_eq!(h.closed("create_dir out/ünï 日本").0, NodeStatus::Ok);
    assert_eq!(h.closed("create_dir logs/today").0, NodeStatus::Failed);
}

#[test]
fn fs_remove_file_removes_a_file() {
    let h = Harness::new(
        "a := fs.remove_file(\"gone.txt\")\nb := fs.remove_file(\"gone.txt\", force=true)\nc := fs.remove_file(\"notes ünï.txt\")\nd := fs.remove_file(\"web\", force=true)\n$ echo #{a == nil} #{b == nil} #{c == nil} #{d == nil}\nif a != nil && d != nil {\n    $ echo #{a.path} #{a.message} #{d.path} #{d.message}\n}",
        "",
    );
    tree(&h);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'false' 'true' 'true' 'false'",
            "echo 'gone.txt' 'file not found: gone.txt' 'web' 'not a file: web'",
        ]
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
        "a := fs.remove_dir(\"web\")\nb := fs.remove_dir(\"web\", recursive=true)\nc := fs.remove_dir(\"web\")\nd := fs.remove_dir(\"web\", force=true)\n$ echo #{a == nil} #{b == nil} #{c == nil} #{d == nil} #{fs.exists(\"web/index.html\")}\nif a != nil && c != nil {\n    $ echo #{a.message} #{c.path} #{c.message}\n}",
        "",
    );
    tree(&h);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'false' 'true' 'false' 'true' 'false'",
            "echo 'could not delete web: directory not empty' 'web' 'directory not found: web'",
        ]
    );
}

/// What `fs.write_file` writes and reads back: multi-line, wide, quoted, with a `$`, a
/// backtick and a backslash for the shell to keep.
const NOTES_TEXT: &str = "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n";

#[test]
fn fs_write_file_writes_text_fs_read_file_reads_back() {
    let h = Harness::new(
        r##"text := "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n"
err := fs.write_file("notes ünï/plan ✓.md", text)
back, _ := fs.read_file("notes ünï/plan ✓.md")
$ printf %s #{err == nil} #{back == text} #{back}
fs.write_file("notes ünï/plan ✓.md", "second")
again, _ := fs.read_file("notes ünï/plan ✓.md")
$ printf %s #{again}"##,
        "",
    );
    h.fs.mkdir("/work");
    h.fs.mkdir("/work/notes ünï");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'true' 'true' '# 計画 — \"plan\" ✓\nit'\\''s $HOME and `ls` \\ tail\n'",
            "printf %s 'second'",
        ]
    );
    // The text read back is the text written, byte for byte, and the second write
    // replaced the whole of the first.
    assert!(h.commands.seen()[0].ends_with(&shell_quote(NOTES_TEXT)));
    assert_eq!(
        h.fs.read(Path::new("/work/notes ünï/plan ✓.md")).unwrap(),
        "second"
    );
    // A write is a node of its own, named by the path as given.
    let label = "write_file notes ünï/plan ✓.md";
    assert_eq!(h.node(label).2, NodeKind::Fs);
    assert_eq!(h.closed(label).0, NodeStatus::Ok);
}

#[test]
fn fs_write_file_into_a_missing_directory_is_an_error_and_alone_is_dropped() {
    let h = Harness::new(
        r#"err := fs.write_file("gone ünï/plan ✓.md", "x")
if err != nil {
    $ printf %s #{err.path} #{err.message}
}
d := fs.write_file("web", "x")
if d != nil {
    $ printf %s #{d.message}
}
_ = fs.write_file("gone ünï/plan ✓.md", "x")
fs.write_file("gone ünï/bare ✓.md", "x")
$ echo after"#,
        "",
    );
    tree(&h);
    h.fs.mkdir("/work");
    assert_eq!(h.run(), Signal::Proceed);
    // Assigned, the error names the path as given and the bare reason; `_ =` drops it,
    // and so does a call alone (§7.9).
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'gone ünï/plan ✓.md' 'no such directory'",
            "printf %s 'is a directory'",
            "echo after",
        ]
    );
    assert_eq!(
        h.closed("write_file gone ünï/bare ✓.md").0,
        NodeStatus::Failed
    );
    assert_eq!(
        h.closed("write_file gone ünï/plan ✓.md").0,
        NodeStatus::Failed
    );
    assert!(h.fs.is_dir(Path::new("/work/web")), "the directory is kept");
    assert!(
        !h.fs.exists(Path::new("/work/gone ünï")),
        "a missing parent is never made"
    );
}

#[test]
fn git_fetch_runs_git_fetch() {
    let h = Harness::new(
        "r := git.fetch(\"origin\", \"feat/ünï it's\")\n$ echo #{r.ok} #{r.code}\ngit.fetch(\"origin\", \"feat/ünï it's\")\n$ echo after",
        "",
    );
    h.commands.push_shell(ShellOutcome::ok());
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(128),
        stderr: "fatal: couldn't find remote ref feat/ünï it's\n".into(),
        ..ShellOutcome::ok()
    });
    let line = "git fetch 'origin' 'feat/ünï it'\\''s'";
    // The bare one failed, and the run went on (§7.9).
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' '0'", "echo after"]);
    let shells = h.commands.shells();
    assert_eq!(
        shells[0].req,
        ShellRequest {
            cmd: line.into(),
            cwd: None,
            timeout: Some(Duration::from_secs(600)),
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
    // Each end of `merge-base --is-ancestor` is two values, never a fault: the answer and
    // `nil` for exit 0 or 1, else `false` and a `git.Error` naming the exit and git's stderr.
    let h = Harness::new(
        "m1, e1 := git.is_merged(\"feat/ünï\", into=\"master\")\nm2, e2 := git.is_merged(\"abc123\", into=\"master\")\nm3, e3 := git.is_merged(\"nope\", into=\"master\")\n$ echo #{m1} #{e1 == nil} #{m2} #{e2 == nil} #{m3}\nif e3 != nil {\n    $ printf %s #{e3.message}\n}\n_, e4 := git.is_merged(\"feat/日本 it's\", into=\"main\")\n$ printf %s #{e4 == nil}\nm5, _ := git.is_merged(\"main\", into=\"feat/日本 it's\")\n_ = git.is_merged(\"nope\", into=\"main\")\n$ echo #{m5} next",
        "",
    );
    h.commands.push_shell(ShellOutcome::ok());
    h.commands.push_shell(exited(1));
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(128),
        stderr: "fatal: Not a valid object name nope\n".into(),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Signalled(15),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::HostFailure("could not launch /bin/sh: No such file or directory".into()),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(exited(128));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'true' 'false' 'true' 'false'",
            "printf %s 'exit status 128: fatal: Not a valid object name nope'",
            "printf %s 'false'",
            "echo 'false' next",
        ]
    );
    let cmds: Vec<String> = h
        .commands
        .shells()
        .into_iter()
        .map(|c| c.req.cmd.label())
        .collect();
    assert_eq!(
        cmds,
        [
            "git merge-base --is-ancestor 'feat/ünï' 'master'",
            "git merge-base --is-ancestor 'abc123' 'master'",
            "git merge-base --is-ancestor 'nope' 'master'",
            "git merge-base --is-ancestor 'feat/日本 it'\\''s' 'main'",
            "git merge-base --is-ancestor 'main' 'feat/日本 it'\\''s'",
            "git merge-base --is-ancestor 'nope' 'main'",
        ]
    );
}

#[test]
fn git_is_merged_names_a_killed_git() {
    // With no stderr, the message is the end alone.
    let h = Harness::new(
        "m, err := git.is_merged(\"HEAD\", into=\"origin/master\")\nif err != nil {\n    $ printf %s #{m} #{err.message}\n}",
        "",
    );
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Signalled(15),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["printf %s 'false' 'killed by SIGTERM'"]);
}

/// The develop pipeline's push check after its commit step: a commit that never reached
/// `origin/master`, and git failing to answer, each stop the run with their own reason.
const PUSH_CHECK: &str = "merged, err := git.is_merged(\"HEAD\", into=\"origin/master\")\nif err != nil { fail(\"cannot tell whether HEAD reached origin/master: #{err.message}\") }\nif !merged { fail(\"the commit never reached origin/master - the push did not land\") }\n$ echo pushed";

#[test]
fn a_push_check_fails_the_run_with_its_reason() {
    let unmerged = Harness::new(PUSH_CHECK, "");
    unmerged.commands.push_shell(exited(1));
    assert_eq!(
        unmerged.run(),
        unmerged.fault(
            "if !merged",
            "the commit never reached origin/master - the push did not land"
        )
    );

    let broken = Harness::new(PUSH_CHECK, "");
    broken.commands.push_shell(ShellOutcome {
        end: ShellEnd::Exited(128),
        stderr: "fatal: not a git repository (or any of the parent directories): .git\n".into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(
        broken.run(),
        broken.fault(
            "if err != nil",
            "cannot tell whether HEAD reached origin/master: exit status 128: fatal: not a git repository (or any of the parent directories): .git"
        )
    );

    let pushed = Harness::new(PUSH_CHECK, "");
    pushed.commands.push_shell(ShellOutcome::ok());
    assert_eq!(pushed.run(), Signal::Proceed);
    for h in [&unmerged, &broken] {
        assert!(h.commands.seen().is_empty());
    }
    assert_eq!(pushed.commands.seen(), ["echo pushed"]);
}

/// `web`, another manual service beside `site`.
const WEB: &str = "web :: service(manual) {\n  on_run(run: core.Run) {\n    $ true\n  }\n}\n";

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
fn daemon_start_starts_another_service_and_waits() {
    let h = Harness::new("r := daemon.start(web)\n$ echo #{r == nil}", WEB);
    let (signal, command, scope) = answered(&h, LifecycleOutcome::Completed);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Start { name, recipe: None } if name == "web"));
    // A named service is its whole family.
    assert_eq!(scope, ControlScope::Family);
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    assert_eq!(h.closed("daemon.start web").0, NodeStatus::Ok);
    assert_eq!(h.opened()[0].2, NodeKind::Lifecycle);
}

#[test]
fn daemon_restart_restarts_another_service_and_waits() {
    let h = Harness::new("r := daemon.restart(web)\n$ echo #{r == nil}", WEB);
    let (signal, command, _) = answered(&h, LifecycleOutcome::NoOp);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Restart { name } if name == "web"));
    // Only a timeout is a failure.
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
}

#[test]
fn a_daemon_start_a_quitting_daemon_refuses_is_a_daemon_error() {
    // ADR-0026 (2026-10-07): the quit has stopped `web`, so the start is refused — an
    // error the caller sees, its node failed — and an ignored one is dropped (§7.9).
    let h = Harness::new(
        "r := daemon.start(web)\nif r != nil {\n    $ echo #{r.service} #{r.message}\n}\ndaemon.start(web)\n$ echo after",
        WEB,
    );
    let (ctx, rx) = h.controlled();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&h.commands, &ctx));
        for _ in 0..2 {
            let request = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the run sent a request");
            request
                .ack
                .expect("a waiting send carries an ack")
                .resolve(LifecycleOutcome::Refused);
        }
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'web' 'the daemon is shutting down'", "echo after"]
    );
    assert_eq!(h.closed("daemon.start web").0, NodeStatus::Failed);
}

#[test]
fn daemon_stop_that_times_out_is_a_failed_result() {
    let mut h = Harness::new(
        "r := daemon.stop(web, wait=true, timeout=30s)\nif r != nil {\n    $ echo #{r.service} #{r.message}\n}\ndaemon.stop(web, wait=true, timeout=30s)\n$ echo after",
        WEB,
    );
    h.clock = SteppingClock::new([Tick::Elapsed, Tick::Elapsed], Duration::ZERO);
    let (ctx, rx) = h.controlled();
    // The bare one timed out too, and the run went on (§7.9).
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'web' 'timed out after 30s'", "echo after"]
    );
    assert_eq!(
        h.clock.inner.waits(),
        [Duration::from_secs(30), Duration::from_secs(30)]
    );
    let requests: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(requests.len(), 2);
    assert!(matches!(&requests[0].command, ServiceControl::Stop(name) if name == "web"));
    assert!(requests[0].ack.is_some());
    assert_eq!(h.closed("daemon.stop web").0, NodeStatus::Failed);
}

#[test]
fn daemon_stop_bounds_its_wait_at_ten_minutes_by_default() {
    // `~timeout: duration = 10m` (§14.3): the stop is sent first, and only the waiting
    // on `web`'s drain gives up.
    let mut h = Harness::new(
        "r := daemon.stop(web)\nif r != nil {\n    $ echo #{r.service} #{r.message}\n}\n$ echo after",
        WEB,
    );
    h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'web' 'timed out after 10m'", "echo after"]
    );
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(10 * 60)]);
    let requests: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(requests.len(), 1);
    assert!(matches!(&requests[0].command, ServiceControl::Stop(name) if name == "web"));
    assert!(requests[0].ack.is_some());
    assert_eq!(h.closed("daemon.stop web").0, NodeStatus::Failed);
}

#[test]
fn a_written_timeout_replaces_the_default() {
    let h = Harness::new("r := daemon.stop(web, timeout=1h)\n$ echo #{r == nil}", WEB);
    let (signal, command, _) = answered(&h, LifecycleOutcome::Completed);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Stop(name) if name == "web"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(60 * 60)]);
    assert_eq!(h.closed("daemon.stop web").0, NodeStatus::Ok);
}

#[test]
fn calls_that_do_not_wait_never_use_the_default() {
    let mut h = Harness::new(
        "a := daemon.stop(self)\nb := daemon.run(self)\nc := daemon.restart(web, wait=false)\n$ echo #{a == nil} #{b == nil} #{c == nil}",
        WEB,
    );
    // A wait would time out at once.
    h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
    let (ctx, rx) = h.controlled();
    let commands = WatchesControl {
        rx: Mutex::new(rx),
        early: Mutex::default(),
        inner: MockCommands::new(),
    };
    assert_eq!(h.run_over(&commands, &ctx), Signal::Proceed);
    assert_eq!(commands.inner.seen(), ["echo 'true' 'true' 'true'"]);
    assert!(h.clock.inner.waits().is_empty());
    // Only the restart of `web` went before the slot ended, and none carries an ack.
    let early = commands.early.lock().unwrap();
    assert_eq!(early.len(), 1);
    assert!(matches!(&early[0].command, ServiceControl::Restart { name } if name == "web"));
    let deferred: Vec<ControlRequest> = commands.rx.lock().unwrap().try_iter().collect();
    assert!(matches!(&deferred[..], [
        ControlRequest { command: ServiceControl::Stop(stop), .. },
        ControlRequest { command: ServiceControl::Run { name: run }, .. },
    ] if stop == "site" && run == "site"));
    assert!(early.iter().chain(&deferred).all(|r| r.ack.is_none()));
}

#[test]
fn a_nil_wait_takes_the_automatic_choice() {
    // Another service is waited on…
    let h = Harness::new("r := daemon.stop(web, wait=nil)\n$ echo #{r == nil}", WEB);
    let (signal, command, _) = answered(&h, LifecycleOutcome::Completed);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Stop(name) if name == "web"));
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(10 * 60)]);

    // …and the running one, passed through a `bool?` the checker cannot see through, is
    // deferred.
    let h = Harness::new(
        "halt(self)",
        "halt :: proc(s: core.Service, wait: bool? = nil) {\n  daemon.stop(s, wait=wait)\n}\n",
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].command, ServiceControl::Stop(name) if name == "site"));
    assert!(sent[0].ack.is_none());
    assert_eq!(sent[0].scope, ControlScope::One);
    assert!(h.clock.inner.waits().is_empty());
}

#[test]
fn daemon_run_without_waiting_sends_and_returns() {
    let h = Harness::new("r := daemon.run(web, wait=false)\n$ echo #{r == nil}", WEB);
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
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        let rx = self.rx.lock().unwrap();
        self.early.lock().unwrap().extend(rx.try_iter());
        self.inner.run(cmd, timeout, ctx)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.inner.run_shell(req, ctx)
    }
}

#[test]
fn daemon_on_self_is_deferred_until_the_slot_ends() {
    let h = Harness::new("r := daemon.stop(self)\n$ echo after #{r == nil}", "");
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
    assert_eq!(h.closed("daemon.stop site").0, NodeStatus::Ok);

    // A copy naming its family base defers too, and reaches every copy; a failed slot
    // still sends what it deferred.
    let h = Harness::new("daemon.restart(site)\nfail(\"boom\")", "");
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
        "bounce :: proc(s: core.Service) {\n  daemon.restart(s, wait=true)\n}\n",
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(
        h.run_over(&h.commands, &ctx),
        h.fault(
            "daemon.restart(s",
            "daemon.restart cannot wait on the running service"
        )
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn daemon_reload_asks_for_a_reload() {
    let h = Harness::new("r := daemon.reload()\n$ echo #{r == nil}", "");
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("reload_requested:site"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    // Neither reload nor quit is a node.
    assert_eq!(h.opened().len(), 1);
}

#[test]
fn daemon_reload_while_quitting_is_a_daemon_error() {
    // ADR-0026 (2026-10-07): a quitting daemon queues no reload — the restart reads the
    // config anyway — and says so to the body that asked; ignoring it drops it (§7.9).
    let mut h = Harness::new(
        "r := daemon.reload()\nif r != nil {\n    $ echo #{r.message}\n}\ndaemon.reload()\n$ echo after",
        "",
    );
    h.reporter = Arc::new(RecordingReporter::new().refusing_reload(QUIT_REFUSAL));
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("reload_requested:site"));
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'daemon.reload: the daemon is shutting down'",
            "echo after"
        ]
    );
}

#[test]
fn daemon_quit_asks_to_quit() {
    let h = Harness::new("r := daemon.quit()\n$ echo #{r == nil}", "");
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("quit_requested:site"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
}

/// A lane declared at capacity 3.
const HEAVY: &str = "\nheavy :: queue {\n  capacity 3\n}\n";

#[test]
fn daemon_set_capacity_sets_a_lanes_capacity() {
    let h = Harness::new(
        "daemon.set_capacity(heavy, 1)\ndaemon.set_capacity(heavy, 0)\nn := 40\nr := daemon.set_capacity(heavy, n)\nm := -1\nq := daemon.set_capacity(heavy, m)\nif r != nil && q != nil {\n    $ echo [#{r.service}] #{r.message} #{q.message}\n}\ndaemon.set_capacity(heavy, n)\n$ echo after",
        HEAVY,
    );
    // The bare one out of range is dropped, and the run goes on (§7.9).
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo [''] 'capacity must be 0 to 32, not 40' 'capacity must be 0 to 32, not -1'",
            "echo after"
        ]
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
fn daemon_reset_capacity_restores_the_declared_capacity() {
    let h = Harness::new(
        "daemon.set_capacity(heavy, 1)\nr := daemon.reset_capacity(heavy)\n$ echo #{r == nil}",
        HEAVY,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("queue_parallelism_requested:site:heavy:3"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);

    // An interpreter given no lanes cannot restore one.
    let mut h = Harness::new(
        "r := daemon.reset_capacity(heavy)\nif r != nil {\n    $ echo [#{r.service}] #{r.message}\n}\ndaemon.reset_capacity(heavy)\n$ echo after",
        HEAVY,
    );
    h.queues.clear();
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo [''] 'no queue heavy is declared'", "echo after"]
    );
    assert!(!h.reporter.saw("queue_parallelism_requested"));
}

#[test]
fn env_get_reads_the_daemons_environment_when_evaluated() {
    // A name only this test sets, and never removes: an empty variable is a value, and
    // an unset one is `nil` (§5.7, §14.6).
    std::env::set_var("AFKD_EVAL_EMPTY_7F3A", "");
    let h = Harness::new(
        r##"a := "PA"
name := "#{a}TH"
$ echo #{env.get(name) ?? "no PATH"}
empty := "AFKD_EVAL_EMPTY_7F3A"
$ echo #{env.get(empty) ?? "fallback ünï"}
set := env.get(empty)
if set != nil {
  $ echo [#{set}]
}
missing := "AFKD_EVAL_UNSET_7F3A_ÜNÏ"
$ echo #{env.get(missing) ?? "fallback ünï"}
unset := env.get(missing)
if unset == nil {
  $ echo unset
}"##,
        "",
    );
    let path = std::env::var("PATH").expect("the test runs with a PATH");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            format!("echo {}", shell_quote(&path)),
            "echo ''".to_string(),
            "echo ['']".to_string(),
            "echo 'fallback ünï'".to_string(),
            "echo unset".to_string(),
        ]
    );
}

#[test]
fn time_sleep_waits_on_the_clock() {
    let mut h = Harness::new("time.sleep(90s)\n$ echo woke", "");
    h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(90)]);
    assert_eq!(h.commands.seen(), ["echo woke"]);
    assert_eq!(h.opened()[0].2, NodeKind::Sleep);
}

/// A [`Clock`] that runs backwards by a second at each read, as no real monotonic clock
/// does: a reading taken later is behind the one before it.
struct RewindingClock {
    start: Instant,
    reads: Mutex<u32>,
}

impl Clock for RewindingClock {
    fn now(&self) -> Instant {
        let mut reads = self.reads.lock().unwrap_or_else(|p| p.into_inner());
        *reads += 1;
        self.start - Duration::from_secs(u64::from(*reads))
    }

    fn wait(&self, _: Duration, _: &StopToken) -> WaitOutcome {
        WaitOutcome::Elapsed
    }
}

/// `time.now`'s wall reading at `seconds`, written `text`.
fn wall(seconds: i64, text: &str) -> UnixTime {
    UnixTime {
        seconds,
        rfc3339: text.into(),
    }
}

#[test]
fn time_since_a_fresh_reading_is_under_a_second() {
    // Each read of the clock is 250ms after the one before: `time.now` reads once and
    // `time.since` once more.
    let mut h = Harness::new(
        "$ echo #{time.since(time.now()) < 1s} #{time.since(time.now())}",
        "",
    );
    h.clock = SteppingClock::new([], Duration::from_millis(250));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' '250ms'"]);
    let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
    assert_eq!(kinds, [NodeKind::Cmd], "reading the clock opens no node");
}

#[test]
fn later_readings_order_after_earlier_ones() {
    let mut h = Harness::new(
        "a := time.now()\nb := time.now()\n\
         $ echo #{a == b} #{a != b} #{a < b} #{a <= b} #{a > b} #{a >= b}\n\
         $ echo #{b > a} #{b >= a} #{a == a} #{a <= a} #{a < a} #{time.since(a)}",
        "",
    );
    h.clock = SteppingClock::new([], Duration::from_millis(250));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'false' 'true' 'true' 'true' 'false' 'false'",
            "echo 'true' 'true' 'true' 'true' 'false' '500ms'"
        ]
    );

    // Two readings at one monotonic instant are one reading.
    let h = Harness::new(
        "a := time.now()\nb := time.now()\n$ echo #{a == b} #{a <= b} #{a >= b} #{a < b}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' 'true' 'true' 'false'"]);
}

#[test]
fn to_unix_and_interpolation_read_the_wall_seam() {
    // The text is the adapter's, inserted as is wherever `#{…}` goes: a `$` line, a
    // string with other text around it, a lone interpolation.
    let h = Harness::new(
        r##"t := time.now()
$ echo #{time.to_unix(t)} #{t}
line := "開始 — #{t} ✓"
lone := "#{t}"
$ echo #{line} #{lone} #{time.to_unix(t) + 60}"##,
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '1791551760' '2026-10-09T15:16:00+02:00'",
            "echo '開始 — 2026-10-09T15:16:00+02:00 ✓' '2026-10-09T15:16:00+02:00' '1791551820'"
        ]
    );
}

#[test]
fn a_wall_clock_jump_moves_neither_since_nor_order() {
    // The system clock is set back an hour between the two readings, while the
    // monotonic one moves on a second a read.
    let mut h = Harness::new(
        "a := time.now()\nb := time.now()\n\
         $ echo #{b > a} #{time.since(a)} #{time.since(b)} #{time.to_unix(b) < time.to_unix(a)}\n\
         $ echo #{a} #{b}",
        "",
    );
    h.clock = SteppingClock::new([], Duration::from_secs(1));
    h.unix = FakeUnixClock::new([
        wall(1_791_551_760, "2026-10-09T15:16:00+02:00"),
        wall(1_791_548_161, "2026-10-09T14:16:01+02:00"),
    ]);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' '2s' '2s' 'true'",
            "echo '2026-10-09T15:16:00+02:00' '2026-10-09T14:16:01+02:00'"
        ]
    );
}

#[test]
fn since_a_reading_ahead_of_the_clock_is_zero() {
    let h = Harness::new(
        "t := time.now()\n$ echo #{time.since(t)} #{time.since(t) >= 0s}",
        "",
    );
    let rewinding = RewindingClock {
        start: Instant::now() + Duration::from_secs(3600),
        reads: Mutex::new(0),
    };
    let interp = Interpreter::new(
        &h.worker,
        &h.commands,
        &h.fs,
        &h.worktrees,
        &h.config.workflows,
        &h.config.agents,
        &h.process,
        &rewinding,
        &h.unix,
        &h.sandboxes,
        &h.skill_prep,
    );
    let signal = interp
        .run(&h.slot(&h.service("site").on_trigger), &h.ctx())
        .outcome;
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '0ms' 'true'"]);
}

#[test]
fn a_time_is_held_and_compared_like_a_value() {
    // In a list, a struct field and an optional field, copied, and compared by
    // `==` and `contains` as the order compares them.
    let mut h = Harness::new(
        r#"a := time.now()
b := time.now()
xs := [a, b]
copy := xs
s := Stamp{began: a, ended: nil}
s.ended = b
$ echo #{contains(xs, a)} #{contains([a], b)} #{xs == copy} #{[a] == [b]}
$ echo #{s.began == xs[0]} #{s.ended == b} #{s == Stamp{began: a, ended: b}} #{s.ended != nil}
$ echo #{earlier(xs[1], s.began)} #{earlier(a, b)}"#,
        "Stamp :: struct {\n  began: time.Time,\n  ended: time.Time?,\n}\n\n\
         earlier :: proc(x: time.Time, y: time.Time) -> bool {\n  return x < y\n}\n",
    );
    h.clock = SteppingClock::new([], Duration::from_millis(250));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'false' 'true' 'false'",
            "echo 'true' 'true' 'true' 'true'",
            "echo 'false' 'true'"
        ]
    );
}

#[test]
fn the_spec_example_stops_when_its_time_is_spent() {
    // §14.8's loop over a researcher that never answers `done`: with the clock a
    // minute on at every read (the check's, and the send's own timing), the loop stops
    // on `time.since(start) > 30m` after 8 of its 50 rounds, and the run goes on.
    let mut h = Harness::case(include_str!(
        "../../../lang/tests/conformance/calls/time_spec_example.afkd"
    ));
    h.clock = SteppingClock::new([], Duration::from_secs(60));
    for _ in 0..50 {
        h.worker
            .push(finished(Some(1), None, "row done — 次の行", None));
    }
    let body = h.slot(&h.service("catalogue").on_trigger);
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    assert_eq!(
        h.worker.tasks().len(),
        8,
        "the rounds before 30m were spent"
    );
}

/// Procs showing what a parse gives: the number, then `nil` or its error's `message`.
const SHOW_PARSES: &str = r##"
show_int :: proc(text: string) -> string {
  n, err := strconv.parse_int(text)
  if err != nil { return "#{n}: #{err.message}" }
  return "#{n}: #{err == nil}"
}

show_float :: proc(text: string) -> string {
  f, err := strconv.parse_float(text)
  if err != nil { return "#{f}: #{err.message}" }
  return "#{f}: #{err == nil}"
}
"##;

#[test]
fn strconv_gives_a_number_and_an_error() {
    // The number and `nil`, or `0` and an error whose message is the bare reason (§14.9);
    // dropping the error with `_` lets the run go on.
    let h = Harness::new(
        r#"$ echo #{show_int(" 42\n")} #{show_int("42abc")} #{show_int("日本 42")} #{show_int("")}
$ echo #{show_int("\t-1_000\n")} #{show_int("9223372036854775808")} #{show_int("-99_999_999_999_999_999_999")}
$ echo #{show_float("nan")} #{show_float("inf")} #{show_float(".5")} #{show_float("-2.5e-3")}
$ echo #{show_float("1e309")} #{show_float("1e-400")} #{show_float(" 0.75 — ünï")}
_ = strconv.parse_int("x")
x, _ := strconv.parse_float("合計 — x")
$ echo #{x}"#,
        SHOW_PARSES,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '42: true' '0: not a number' '0: not a number' '0: not a number'",
            "echo '-1000: true' '0: out of range' '0: out of range'",
            "echo '0.0: not a number' '0.0: not a number' '0.5: true' '-0.0025: true'",
            "echo '0.0: out of range' '0.0: true' '0.0: not a number'",
            "echo '0.0'",
        ]
    );
}

/// The §14.9 example, as `on_run` code: `input` and the `reply` it reads are the run's.
const STRCONV_EXAMPLE: &str = r#"input := "12x"
reply := builder <- "how sure are you, from 0 to 1?"
ratio, err := strconv.parse_float(reply.text)
if err != nil { ratio = 0.5 }
n, _ := strconv.parse_int(input)                 // 0 when it does not parse
$ echo #{n + 1} #{ratio}
_, bad := strconv.parse_int(input)
if bad != nil { fail("not a number: #{input}: #{bad.message}") }"#;

#[test]
fn the_strconv_example_runs() {
    let h = Harness::new(STRCONV_EXAMPLE, AGENTS);
    h.worker.push(finished(Some(1), None, "0.75\n", None));
    assert_eq!(h.run(), h.fault("fail(", "not a number: 12x: not a number"));
    assert_eq!(h.commands.seen(), ["echo '1' '0.75'"]);

    // A reply that is not a number falls back.
    let h = Harness::new(STRCONV_EXAMPLE, AGENTS);
    h.worker.push(finished(Some(1), None, "inf", None));
    assert_eq!(h.run(), h.fault("fail(", "not a number: 12x: not a number"));
    assert_eq!(h.commands.seen(), ["echo '1' '0.5'"]);

    // An input that is one passes.
    let h = Harness::new(&STRCONV_EXAMPLE.replace("\"12x\"", "\" 12\\n\""), AGENTS);
    h.worker
        .push(finished(Some(1), None, "I'd say 0.9 — 日本", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '13' '0.5'"]);

    let h = Harness::new(&STRCONV_EXAMPLE.replace("\"12x\"", "\"-7\""), AGENTS);
    h.worker.push(finished(Some(1), None, "\t0.9\n", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '-6' '0.9'"]);
}

/// Procs showing what a getter gives: its value, `nil`, or its error's `path` and
/// `message`.
const SHOW_JSON: &str = r##"
show_string :: proc(text: string, path: string) -> string {
  v, err := json.string(text, path)
  if err != nil { return "#{v == nil} #{err.path} — #{err.message}" }
  if v == nil { return "nil" }
  return v
}

show_int :: proc(text: string, path: string) -> string {
  v, err := json.int(text, path)
  if err != nil { return "#{v == nil} #{err.path} — #{err.message}" }
  if v == nil { return "nil" }
  return "#{v}"
}

show_float :: proc(text: string, path: string) -> string {
  v, err := json.float(text, path)
  if err != nil { return "#{v == nil} #{err.path} — #{err.message}" }
  if v == nil { return "nil" }
  return "#{v}"
}

show_bool :: proc(text: string, path: string) -> string {
  v, err := json.bool(text, path)
  if err != nil { return "#{v == nil} #{err.path} — #{err.message}" }
  if v == nil { return "nil" }
  return "#{v}"
}

show_strings :: proc(text: string, path: string) -> string {
  vs, err := json.strings(text, path)
  if err != nil { return "#{len(vs)} #{err.path} — #{err.message}" }
  out := "#{len(vs)}:"
  for v in vs { out = out + " <" + v + ">" }
  return out
}

show_ints :: proc(text: string, path: string) -> string {
  vs, err := json.ints(text, path)
  if err != nil { return "#{len(vs)} #{err.path} — #{err.message}" }
  out := "#{len(vs)}:"
  for v in vs { out = out + " <#{v}>" }
  return out
}
"##;

#[test]
fn json_getters_give_a_value_and_an_error() {
    // The value and `nil`, `nil` and `nil` where the path reaches nothing, or `nil` or `[]`
    // and an error whose `path` is the path as given (§14.10).
    let h = Harness::new(
        r#"t := sh("cat catalog.json").stdout
$ echo #{show_string(t, "items[0].key")} #{show_string(t, "items[1].id")} #{show_string(t, "items[9].id")}
$ echo #{show_int(t, "total")} #{show_int(t, "items[0].price")} #{show_int(t, "nope.deeper")}
$ echo #{show_float(t, "items[0].price")} #{show_float(t, "total")} #{show_float(t, "items[0].key")}
$ echo #{show_bool(t, "items[0].electric")} #{show_bool(t, "items[1].electric")} #{show_bool(t, "items")}
$ echo #{show_strings(t, "items[].key")} #{show_strings(t, "items[].id")} #{show_strings(t, "nope[].id")}
$ echo #{show_ints(t, "pages[][]")} #{show_ints(t, "pages")} #{show_ints(t, "")}
$ echo #{show_string(t, "items[].id")}
$ echo #{show_string("<html>502 Bad Gateway</html>", "items")}
$ echo #{show_string(t, "[\"a.b\"].名前")} #{show_string(t, "日本 語")}"#,
        SHOW_JSON,
    );
    h.commands.push_shell(ShellOutcome {
        stdout: r#"{
  "items": [
    { "id": "6ac7…", "key": "KIA|Ceed — 日本 ✓", "price": 1.5, "electric": false },
    { "id": null, "key": "VW|ID.3\nline two", "electric": null }
  ],
  "total": 690,
  "pages": [[1, 2], [], [3]],
  "a.b": { "名前": "dotted ✓" },
  "日本 語": "spaced"
}
"#
        .into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'KIA|Ceed — 日本 ✓' 'nil' 'nil'",
            "echo '690' 'true items[0].price — items[0].price is 1.5, not an int' 'nil'",
            "echo '1.5' '690.0' 'true items[0].key — items[0].key is a string, not a float'",
            "echo 'false' 'nil' 'true items — items is an array, not a bool'",
            "echo '2: <KIA|Ceed — 日本 ✓> <VW|ID.3\nline two>' '0 items[].id — items[1].id is null, not a string' '0:'",
            "echo '3: <1> <2> <3>' '0 pages — pages[0] is an array, not an int' '0  — the document is an object, not an array'",
            "echo 'true items[].id — invalid path \"items[].id\" at character 6: [] takes every item, which only json.strings and json.ints read'",
            "echo 'true items — invalid JSON: expected value at line 1 column 1'",
            "echo 'dotted ✓' 'spaced'",
        ]
    );
}

/// The §14.10 example, run with `catalog` as the `sh` call's answer.
fn json_example(catalog: &str) -> Harness {
    let h = Harness::case(include_str!(
        "../../../lang/tests/conformance/calls/json_spec_example.afkd"
    ));
    h.commands.push_shell(ShellOutcome {
        stdout: catalog.into(),
        ..ShellOutcome::ok()
    });
    h
}

#[test]
fn the_json_example_loops_over_the_ids() {
    // One send per id the API's answer lists, in its order.
    let h = json_example(
        r#"{ "items": [
  { "id": "6ac7…", "key": "KIA|Ceed — 日本 ✓" },
  { "id": "b2 \"quoted\"", "key": "VW|ID.3" },
  { "id": "c3\nline two", "key": null }
], "total": 690 }"#,
    );
    for _ in 0..3 {
        h.worker.push(finished(Some(1), None, "row filled ✓", None));
    }
    let body = h.slot(&h.service("catalog").on_trigger);
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    let prompts: Vec<String> = h.worker.tasks().into_iter().map(|t| t.prompt).collect();
    assert_eq!(
        prompts,
        [
            "Fill catalog row 6ac7….",
            "Fill catalog row b2 \"quoted\".",
            "Fill catalog row c3\nline two."
        ]
    );
    let fetch = format!("{:?}", h.commands.shells()[0].req.cmd);
    assert!(
        fetch.contains("'https://catalog.example.com/api/rows?missing=true&limit=50'"),
        "{fetch}"
    );

    // No rows with work left: nothing is sent.
    let h = json_example(r#"{"items":[],"total":0}"#);
    let body = h.slot(&h.service("catalog").on_trigger);
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    assert!(h.worker.tasks().is_empty());

    // An answer that is not JSON, or a row without an id, fails the run before any send.
    for (answer, reason) in [
        (
            "<html>502 Bad Gateway</html>",
            "catalog: invalid JSON: expected value at line 1 column 1",
        ),
        (
            r#"{"items":[{"id":"a"},{"key":"KIA|…"}]}"#,
            "catalog: items[1].id is missing, not a string",
        ),
    ] {
        let h = json_example(answer);
        let body = h.slot(&h.service("catalog").on_trigger);
        assert_eq!(
            h.run_body(&h.commands, &body, &h.ctx()),
            h.fault("if err != nil", reason)
        );
        assert!(h.worker.tasks().is_empty());
    }
}

#[test]
fn self_passed_to_a_proc_is_the_running_service() {
    // The run case checks the service passes; the slot running for another service
    // passes that one.
    let h = Harness::case(run_case!("self_passed_to_a_proc_is_the_running_service"));
    assert_eq!(
        h.run_over(&h.commands, &h.ctx().with_service("afkd.develop")),
        Signal::Proceed
    );
    assert_eq!(h.commands.seen(), ["echo done: 'afkd.develop'"]);
}

// --- §13.8 trigger hooks and §16.3 plugin actions --------------------------------------

/// One call a [`RecordingActions`] was handed: install, action and arguments. A scope's
/// setup and teardown are `enter <withable>` and `exit <withable>`, with the withable's
/// arguments.
type ActionCall = (String, String, Vec<(Option<String>, Value)>);

/// A plugin scope a double set up: its teardown records itself and answers.
struct RecordingScope(Box<dyn FnOnce() -> Result<(), String>>);

impl PluginScope for RecordingScope {
    fn exit(self: Box<Self>) -> Result<(), String> {
        (self.0)()
    }
}

/// What a double answers `enter` with, having logged `entered` into `log`: refused when
/// `refused` holds `enter <withable>`, and otherwise a scope whose teardown logs `exited`
/// and is refused when `refused` holds `exit <withable>`. Each refusal is worded as the
/// app words it.
fn recorded_scope<T: Send + 'static>(
    log: &Arc<Mutex<Vec<T>>>,
    refused: &BTreeMap<String, String>,
    install: &str,
    withable: &str,
    entered: T,
    exited: T,
) -> Result<Box<dyn PluginScope>, String> {
    log.lock().unwrap().push(entered);
    if let Some(text) = refused.get(&format!("enter {withable}")) {
        return Err(format!("{install}.{withable}: {text}"));
    }
    let teardown = refused
        .get(&format!("exit {withable}"))
        .map(|text| format!("{install}.{withable} teardown: {text}"));
    let log = Arc::clone(log);
    Ok(Box::new(RecordingScope(Box::new(move || {
        log.lock().unwrap().push(exited);
        teardown.map_or(Ok(()), Err)
    }))))
}

/// A trigger child that records each action call and scope request in one ordered log,
/// and answers it: `refused` actions and scope requests fail with their text,
/// `frobnicate` is a fault, the rest are ok. It serves `@test/kanban` unless built
/// [`serving`](Self::serving) another plugin.
#[derive(Default)]
struct RecordingActions {
    calls: Arc<Mutex<Vec<ActionCall>>>,
    refused: BTreeMap<String, String>,
    serving: Option<&'static str>,
}

impl RecordingActions {
    fn refusing(action: &str, error: &str) -> Arc<Self> {
        Arc::new(Self {
            refused: BTreeMap::from([(action.to_string(), error.to_string())]),
            ..Self::default()
        })
    }

    /// A trigger child of plugin `install`, so `@test/kanban`'s actions are not its own.
    fn serving(install: &'static str) -> Arc<Self> {
        Arc::new(Self {
            serving: Some(install),
            ..Self::default()
        })
    }

    fn calls(&self) -> Vec<ActionCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl PluginActions for RecordingActions {
    fn serves(&self, install: &str) -> bool {
        install == self.serving.unwrap_or("@test/kanban")
    }

    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        if action == "frobnicate" {
            return Err(format!("{install} has no action {action}"));
        }
        self.calls
            .lock()
            .unwrap()
            .push((install.to_string(), action.to_string(), args));
        let error = self.refused.get(action).cloned().unwrap_or_default();
        Ok(ActionEnd {
            ok: error.is_empty(),
            error,
            duration: Duration::from_millis(1_500),
        })
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        let entry = |verb: &str| {
            (
                install.to_string(),
                format!("{verb} {withable}"),
                args.clone(),
            )
        };
        recorded_scope(
            &self.calls,
            &self.refused,
            install,
            withable,
            entry("enter"),
            entry("exit"),
        )
    }
}

/// `daemon.afkd` importing `@test/kanban` as `import` spells it, with service `site` of
/// its `card` kind holding `hooks` and a trivial `on_run`.
fn kanban(import: &str, hooks: &str) -> String {
    format!("import \"core\"\n\n{import}\n\nsite :: service(kanban) {{\n{hooks}\n  on_run(run: core.Run, card: kanban.Card) {{\n    $ true\n  }}\n}}\n")
}

/// `daemon.afkd` importing `@test/kanban`, with service `site` of its `card` kind whose
/// `on_run` is `body`, then `rest`.
fn kanban_run(body: &str, rest: &str) -> String {
    let body: String = body.lines().map(|line| format!("    {line}\n")).collect();
    format!("import \"core\"\n\nimport \"@test/kanban\"\n\nsite :: service(kanban) {{\n  on_run(run: core.Run, card: kanban.Card) {{\n{body}  }}\n}}\n{rest}")
}

impl Harness {
    /// Runs `site`'s hook `name` in `ctx`.
    #[track_caller]
    fn run_hook(&self, name: &str, ctx: &RunContext) -> Signal {
        let hook = self
            .service("site")
            .hooks
            .iter()
            .find(|hook| hook.name == name)
            .unwrap_or_else(|| panic!("no hook {name}"));
        self.run_body(&self.commands, &self.slot(&hook.body), ctx)
    }
}

#[test]
fn a_hooks_actions_reach_its_plugin_in_written_order() {
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban(
            "import \"@test/kanban\"",
            r#"  on_claim(card: kanban.Card) {
    kanban.move_to("In Progress — 進行中 ✓", at=.top)
    kanban.add_member("afkd-bot ✓")
    r := kanban.comment("two\nlines `$(id)` ✓", 3, [1, 2])
    if r != nil {
      $ echo #{r.message}
    }
  }"#,
        ),
    )]);
    let plugin = RecordingActions::refusing("comment", "board is read-only — 読み取り専用");
    let ctx = h.ctx().with_actions(ActionHandle::new(plugin.clone()));
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let text = |t: &str| Value::Str(t.into());
    assert_eq!(
        plugin.calls(),
        [
            (
                "@test/kanban".to_string(),
                "move_to".to_string(),
                vec![
                    (None, text("In Progress — 進行中 ✓")),
                    (Some("at".into()), text("top")),
                ],
            ),
            (
                "@test/kanban".into(),
                "add_member".into(),
                vec![(None, text("afkd-bot ✓"))],
            ),
            (
                "@test/kanban".into(),
                "comment".into(),
                vec![
                    (None, text("two\nlines `$(id)` ✓")),
                    (None, Value::Int(3)),
                    (None, Value::List(vec![Value::Int(1), Value::Int(2)])),
                ],
            ),
        ]
    );
    // A failed action the code reads is an error, and fails nothing.
    assert_eq!(
        h.commands.seen(),
        ["echo 'board is read-only — 読み取り専用'"]
    );
}

#[test]
fn an_enum_argument_reaches_its_plugin_as_its_members_name() {
    // The run case checks an enum value in code; a plugin's `at=.bottom` reaches the
    // plugin as the member's name too.
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban(
            "import \"@test/kanban\"",
            r#"  on_claim(card: kanban.Card) {
    kanban.move_to("Review — 着地", at=.bottom)
  }"#,
        ),
    )]);
    let plugin = RecordingActions::refusing("comment", "unused");
    let ctx = h.ctx().with_actions(ActionHandle::new(plugin.clone()));
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let text = |t: &str| Value::Str(t.into());
    assert_eq!(
        plugin.calls(),
        [(
            "@test/kanban".to_string(),
            "move_to".to_string(),
            vec![
                (None, text("Review — 着地")),
                (Some("at".into()), text("bottom")),
            ],
        )]
    );
}

#[test]
fn an_unused_failed_action_lets_the_hook_continue() {
    // §7.9: a refused action alone is dropped; the hook fails only when it checks.
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban(
            "import \"@test/kanban\"",
            "  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {\n    kanban.comment(\"landed ✓\")\n    $ echo after\n  }",
        ),
    )]);
    let plugin = RecordingActions::refusing("comment", "no such card");
    let ctx = h.ctx().with_actions(ActionHandle::new(plugin));
    assert_eq!(h.run_hook("on_done", &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo after"]);

    let checked = Harness::files(&[(
        "daemon.afkd",
        &kanban(
            "import \"@test/kanban\"",
            "  on_done(run: core.Run, card: kanban.Card, outcome: core.Outcome) {\n    err := kanban.comment(\"landed ✓\")\n    if err != nil { fail(\"kanban.comment: #{err.message}\") }\n    $ echo after\n  }",
        ),
    )]);
    let plugin = RecordingActions::refusing("comment", "no such card");
    let ctx = checked.ctx().with_actions(ActionHandle::new(plugin));
    assert_eq!(
        checked.run_hook("on_done", &ctx),
        checked.fault("fail(", "kanban.comment: no such card")
    );
    assert!(checked.commands.seen().is_empty());
}

#[test]
fn what_the_plugin_cannot_take_fails_the_hook() {
    // The manifest declares `frobnicate`, which the running plugin refuses. And an
    // error is a value no plugin takes, which the checker lets reach no plugin
    // parameter, so that call is hand-built: the error `move_to` returns when refused,
    // passed to `comment`.
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban(
            "import \"@test/kanban\"",
            "  on_claim(card: kanban.Card) {\n    kanban.frobnicate()\n  }",
        ),
    )]);
    let plugin = RecordingActions::refusing("move_to", "the board is held — 保持中");
    let ctx = h.ctx().with_actions(ActionHandle::new(plugin.clone()));
    assert_eq!(
        h.run_hook("on_claim", &ctx),
        h.fault("kanban.frobnicate", "@test/kanban has no action frobnicate")
    );
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
    };
    let mut frame = Frame::new(PathBuf::from("daemon.afkd"), 7);
    let action = |action: &str, args: Vec<ir::Arg>| ir::Expr::Call {
        callee: Callee::Plugin {
            install: "@test/kanban".into(),
            action: action.into(),
        },
        args,
    };
    let refused = action("move_to", Vec::new());
    let comment = action(
        "comment",
        vec![ir::Arg {
            name: None,
            value: refused,
        }],
    );
    assert_eq!(
        evaluator.eval(&mut frame, &comment, &ctx),
        Err(Fault {
            reason: "daemon.afkd:7: @test/kanban.comment: an error is not a value a plugin takes"
                .into(),
            recorded: false,
        })
    );
    let calls: Vec<String> = plugin.calls().into_iter().map(|c| c.1).collect();
    assert_eq!(calls, ["move_to"]);
}

/// One call a [`RecordingCalls`] was handed: install, action, arguments, and the working
/// dir of the context it was called from.
type PerCall = (String, String, Vec<(Option<String>, Value)>, PathBuf);

/// The per-call seam's double: records each call and scope request with its context's
/// working dir, as [`RecordingActions`] records them, and answers it, `refused` ones
/// failing with their text.
#[derive(Default)]
struct RecordingCalls {
    calls: Arc<Mutex<Vec<PerCall>>>,
    refused: BTreeMap<String, String>,
}

impl RecordingCalls {
    fn refusing(action: &str, error: &str) -> Self {
        Self {
            refused: BTreeMap::from([(action.to_string(), error.to_string())]),
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<PerCall> {
        self.calls.lock().unwrap().clone()
    }
}

impl PluginCalls for RecordingCalls {
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        self.calls.lock().unwrap().push((
            install.to_string(),
            action.to_string(),
            args,
            ctx.working_dir.clone(),
        ));
        let error = self.refused.get(action).cloned().unwrap_or_default();
        Ok(ActionEnd {
            ok: error.is_empty(),
            error,
            duration: Duration::from_millis(250),
        })
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        let entry = |verb: &str| {
            (
                install.to_string(),
                format!("{verb} {withable}"),
                args.clone(),
                ctx.working_dir.clone(),
            )
        };
        recorded_scope(
            &self.calls,
            &self.refused,
            install,
            withable,
            entry("enter"),
            entry("exit"),
        )
    }
}

impl Harness {
    /// The calls the wired per-call seam was handed.
    #[track_caller]
    fn per_calls(&self) -> Vec<PerCall> {
        self.calls
            .as_ref()
            .expect("a per-call seam is wired")
            .calls()
    }
}

/// `daemon.afkd` importing `@test/kanban`, with proc `ping` calling `kanban.note` and
/// service `digest`, of no plugin's kind, calling it from `on_run` and then `ping()`.
const DIGEST: &str = r#"import "core"; import "core:manual"

import "@test/kanban"

ping :: proc() {
  kanban.note("from a proc — プロック ✓\nsecond line `$(id)`", labels=["proc"])
}

digest :: service(manual) {
  on_run(run: core.Run) {
    kanban.note("from on_run — 実行 ✓", labels=["on_run"])
    ping()
  }
}
"#;

#[test]
fn an_action_outside_its_triggers_service_goes_to_the_per_call_seam() {
    let h = Harness::files(&[("daemon.afkd", DIGEST)]).with_plugin_calls(RecordingCalls::default());
    let noop = h.ctx();
    assert!(!noop.actions.serves("@test/kanban"));
    assert_eq!(
        h.run_body(&h.commands, &h.slot(&h.service("digest").on_trigger), &noop),
        Signal::Proceed
    );
    let text = |t: &str| Value::Str(t.into());
    let labels = |l: &str| Value::List(vec![text(l)]);
    assert_eq!(
        h.per_calls(),
        [
            (
                "@test/kanban".to_string(),
                "note".to_string(),
                vec![
                    (None, text("from on_run — 実行 ✓")),
                    (Some("labels".into()), labels("on_run")),
                ],
                PathBuf::from("/work"),
            ),
            (
                "@test/kanban".to_string(),
                "note".to_string(),
                vec![
                    (None, text("from a proc — プロック ✓\nsecond line `$(id)`")),
                    (Some("labels".into()), labels("proc")),
                ],
                PathBuf::from("/work"),
            ),
        ],
        "each call, the proc's too, carries the calling context to the seam"
    );
}

#[test]
fn a_triggers_own_plugin_goes_to_its_child_and_another_plugin_to_the_seam() {
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban(
            "import \"@test/kanban\"",
            "  on_claim(card: kanban.Card) {\n    kanban.comment(\"claimed — 取得 ✓\")\n  }",
        ),
    )])
    .with_plugin_calls(RecordingCalls::default());

    // The service's own trigger child serves its plugin: the call goes over it.
    let own = Arc::new(RecordingActions::default());
    let ctx = h.ctx().with_actions(ActionHandle::new(own.clone()));
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    assert_eq!(own.calls().len(), 1);
    assert!(h.per_calls().is_empty(), "{:?}", h.per_calls());

    // A trigger child of another plugin does not: the call gets a child of its own.
    let other = RecordingActions::serving("@test/other");
    let ctx = h.ctx().with_actions(ActionHandle::new(other.clone()));
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    assert!(other.calls().is_empty(), "{:?}", other.calls());
    let calls = h.per_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        (calls[0].0.as_str(), calls[0].1.as_str()),
        ("@test/kanban", "comment")
    );
}

#[test]
fn a_failed_per_call_action_is_an_error_and_unused_is_dropped() {
    let h = Harness::files(&[(
        "daemon.afkd",
        r#"import "core"; import "core:manual"

import "@test/kanban"

site :: service(manual) {
  on_run(run: core.Run) {
    r := kanban.note("read ✓")
    if r != nil {
      $ echo #{r.message}
    }
    kanban.note("unread ✓")
    $ echo after
  }
}
"#,
    )])
    .with_plugin_calls(RecordingCalls::refusing(
        "note",
        "the board is archived — 保管済み",
    ));
    // Assigned, the error is read; alone, it is dropped and the run goes on (§7.9).
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'the board is archived — 保管済み'", "echo after"]
    );
    assert_eq!(h.per_calls().len(), 2);
}

#[test]
fn package_errors_run_as_the_card_writes_them() {
    let h = Harness::files(&[(
        "daemon.afkd",
        r#"import "core"; import "core:daemon"; import "core:fs"; import "core:manual"

import "@test/kanban"

NOTES :: "notes/今日 — draft.md"

heavy :: queue {
  capacity 3
}

Tried :: struct {
  moved: kanban.Error?,
  made: fs.Error?,
}

make :: proc(p: string) -> fs.Error? {
  return fs.make_dir(p, parents=true)
}

site :: service(manual) {
  on_run(run: core.Run) {
    err := fs.make_dir("cache ünï", parents=true)
    if err != nil {
      fail("cannot make cache: #{err.message} at #{err.path}")
    }
    text, read_err := fs.read_file(NOTES)
    if read_err != nil {
      $ echo no notes: #{read_err.message} #{read_err.path}
    }
    move_err := kanban.move_to("Review — 着地")
    if move_err != nil {
      $ echo cannot move: #{move_err.message}
    }
    capacity := 40
    capacity_err := daemon.set_capacity(heavy, capacity)
    if capacity_err != nil {
      $ echo [#{capacity_err.service}] #{capacity_err.message}
    }
    tried := Tried{ moved: move_err, made: make("out/日本 ✓") }
    reload_err := daemon.reload()
    $ echo #{err == nil} [#{text}] #{tried.moved == nil} #{tried.made == nil} #{reload_err == nil}
    kanban.note("landed ✓")
  }
}
"#,
    )])
    .with_plugin_calls(RecordingCalls::refusing(
        "move_to",
        "board is read-only — 読み取り専用",
    ));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo no notes: 'no such file' 'notes/今日 — draft.md'",
            "echo cannot move: 'board is read-only — 読み取り専用'",
            "echo [''] 'capacity must be 0 to 32, not 40'",
            "echo 'true' [''] 'false' 'true' 'true'",
        ]
    );
    assert!(h.fs.is_dir(Path::new("/work/cache ünï")));
    assert!(h.fs.is_dir(Path::new("/work/out/日本 ✓")));
    let called: Vec<String> = h.per_calls().into_iter().map(|c| c.1).collect();
    assert_eq!(called, ["move_to", "note"]);
}

#[test]
fn an_action_with_no_per_call_seam_wired_faults_naming_it() {
    let h = Harness::files(&[("daemon.afkd", DIGEST)]);
    assert_eq!(
        h.run_body(
            &h.commands,
            &h.slot(&h.service("digest").on_trigger),
            &h.ctx()
        ),
        h.fault(
            "kanban.note(\"from on_run",
            "@test/kanban.note: plugin actions are not available here"
        )
    );
}

// --- §15.2 plugin withables -------------------------------------------------------------

/// The card every plugin-scope test's run is handed: a multi-line, wide title, no url.
fn scope_card() -> Payload {
    card(
        Some("Fix the \"login\" page — 看板 ✓\nsecond line `$(id)`"),
        None,
        &["bug", "優先"],
    )
}

/// [`scope_card`] as a withable's argument reaches the plugin: its `id`, `key` and the
/// fields it was sent.
fn scope_card_arg() -> (Option<String>, Value) {
    let text = |t: &str| Value::Str(t.into());
    let value = Value::Map(afkd_lang::Entries::from([
        ("id".to_string(), text("c-7")),
        ("key".to_string(), text("kanban:c-7")),
        (
            "title".to_string(),
            text("Fix the \"login\" page — 看板 ✓\nsecond line `$(id)`"),
        ),
        (
            "labels".to_string(),
            Value::List(vec![text("bug"), text("優先")]),
        ),
    ]));
    (None, value)
}

impl Harness {
    /// [`Self::ctx`] as `@test/kanban`'s trigger stamps it: [`scope_card`] its payload, and
    /// `plugin` the trigger child its actions and scopes go over.
    fn carded(&self, plugin: &Arc<RecordingActions>) -> RunContext {
        self.ctx()
            .with_payload(scope_card())
            .with_actions(ActionHandle::new(
                Arc::clone(plugin) as Arc<dyn PluginActions>
            ))
    }
}

impl RecordingActions {
    /// The name of every entry logged, in order.
    fn names(&self) -> Vec<String> {
        self.calls().into_iter().map(|call| call.1).collect()
    }
}

/// `site`'s body for the scope tests: a `with kanban.lock(card)` whose first and last
/// statements are actions, so the log shows the scope around them, then a command.
const LOCKED: &str = "with kanban.lock(card) {\n  kanban.note(\"first — 中 ✓\\nline two\")\n  $ echo in\n  kanban.note(\"last\")\n}\n$ echo after";

#[test]
fn a_plugin_withable_runs_its_block_inside_the_plugins_scope() {
    let h = Harness::files(&[("daemon.afkd", &kanban_run(LOCKED, ""))]);
    let plugin = Arc::new(RecordingActions::default());
    assert_eq!(h.run_over(&h.commands, &h.carded(&plugin)), Signal::Proceed);
    let text = |t: &str| Value::Str(t.into());
    let call = |name: &str, args| ("@test/kanban".to_string(), name.to_string(), args);
    assert_eq!(
        plugin.calls(),
        [
            call("enter lock", vec![scope_card_arg()]),
            call("note", vec![(None, text("first — 中 ✓\nline two"))]),
            call("note", vec![(None, text("last"))]),
            call("exit lock", vec![scope_card_arg()]),
        ],
        "set up before the block's first statement, torn down after its last"
    );
    assert_eq!(h.commands.seen(), ["echo in", "echo after"]);
}

#[test]
fn a_withable_outside_its_triggers_service_goes_to_the_per_call_seam() {
    let h = Harness::files(&[("daemon.afkd", &kanban_run(LOCKED, ""))])
        .with_plugin_calls(RecordingCalls::default());
    let other = RecordingActions::serving("@other/kanban");
    assert_eq!(h.run_over(&h.commands, &h.carded(&other)), Signal::Proceed);
    assert!(other.calls().is_empty(), "{:?}", other.calls());
    let calls = h.per_calls();
    let names: Vec<&str> = calls.iter().map(|call| call.1.as_str()).collect();
    assert_eq!(names, ["enter lock", "note", "note", "exit lock"]);
    assert!(
        calls.iter().all(|call| call.3 == Path::new("/work")),
        "every request carries the calling context: {calls:?}"
    );
    assert_eq!(calls[0].2, [scope_card_arg()]);
    assert_eq!(calls[3].2, [scope_card_arg()]);
    assert_eq!(h.commands.seen(), ["echo in", "echo after"]);
}

/// One way out of a `with kanban.lock` block, and how the run ends.
struct ScopeExit {
    /// `site`'s `on_run`.
    body: &'static str,
    /// Beside it in `daemon.afkd`.
    rest: &'static str,
    /// Scripts the commands the block runs.
    script: fn(&MockCommands),
    /// Whether the first command stops the run.
    stops: bool,
    signal: fn(&Harness) -> Signal,
}

#[test]
fn a_plugin_scope_tears_down_on_every_way_out() {
    let exits = [
        ScopeExit {
            body: "tidy(card)\n$ echo after",
            rest: "tidy :: proc(card: kanban.Card) {\n  with kanban.lock(card) {\n    return\n    $ echo never\n  }\n}\n",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        ScopeExit {
            body: "for _ in [ 1, 2 ] {\n  with kanban.lock(card) {\n    break\n    $ echo never\n  }\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        ScopeExit {
            body: "with kanban.lock(card) {\n  fail(\"no — 失敗\")\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("fail(", "no — 失敗"),
        },
        ScopeExit {
            body: "with kanban.lock(card) {\n  $ false\n  $ echo never\n}",
            rest: "",
            script: |commands| commands.push(CommandStatus::code(1)),
            stops: false,
            signal: |h| h.fault("$ false", "command failed: false (exit status 1)"),
        },
        ScopeExit {
            body: "with kanban.lock(card) {\n  kanban.frobnicate()\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("kanban.frobnicate", "@test/kanban has no action frobnicate"),
        },
        ScopeExit {
            body: "with kanban.lock(card) {\n  $ halt\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: true,
            signal: |h| h.fault("echo never", "stopped"),
        },
    ];
    for exit in exits {
        let h = Harness::files(&[("daemon.afkd", &kanban_run(exit.body, exit.rest))]);
        let plugin = Arc::new(RecordingActions::default());
        let stop = StopToken::new();
        let stopping = StopsOnFirstRun {
            stop: stop.clone(),
            inner: MockCommands::new(),
        };
        let commands = if exit.stops {
            &stopping.inner
        } else {
            &h.commands
        };
        (exit.script)(commands);
        let signal = if exit.stops {
            h.run_over(&stopping, &h.carded(&plugin).with_stop(stop))
        } else {
            h.run_over(&h.commands, &h.carded(&plugin))
        };
        assert_eq!(signal, (exit.signal)(&h), "{}", exit.body);
        let names = plugin.names();
        let scopes: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| name.ends_with(" lock"))
            .collect();
        assert_eq!(scopes, ["enter lock", "exit lock"], "{}", exit.body);
        assert_eq!(
            names.last().map(String::as_str),
            Some("exit lock"),
            "{}",
            exit.body
        );
        assert!(
            !commands.seen().iter().any(|cmd| cmd.contains("never")),
            "{}",
            exit.body
        );
    }
}

#[test]
fn nested_plugin_scopes_tear_down_innermost_first() {
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban_run(
            "with kanban.lock(card, name=\"outer — 外\") {\n  with kanban.lock(card, name=\"inner — 内\") {\n    $ halt\n    $ echo never\n  }\n}\n$ echo after",
            "",
        ),
    )]);
    let plugin = Arc::new(RecordingActions::default());
    let stop = StopToken::new();
    let commands = StopsOnFirstRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    assert_eq!(
        h.run_over(&commands, &h.carded(&plugin).with_stop(stop)),
        h.fault("echo never", "stopped")
    );
    assert_eq!(commands.inner.seen(), ["halt"]);
    let named = |name: &str| (Some("name".to_string()), Value::Str(name.into()));
    let scoped: Vec<(String, Value)> = plugin
        .calls()
        .into_iter()
        .map(|(_, verb, args)| {
            assert_eq!(args[0], scope_card_arg(), "{verb}");
            let (_, name) = args[1].clone();
            (verb, name)
        })
        .collect();
    let at = |verb: &str, name: &str| (verb.to_string(), named(name).1);
    assert_eq!(
        scoped,
        [
            at("enter lock", "outer — 外"),
            at("enter lock", "inner — 内"),
            at("exit lock", "inner — 内"),
            at("exit lock", "outer — 外"),
        ]
    );
}

#[test]
fn a_setup_the_plugin_refuses_fails_at_the_with_and_runs_nothing() {
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban_run(
            "$ echo first\nwith kanban.lock(card) {\n  $ echo never\n}\n$ echo after",
            "",
        ),
    )]);
    let plugin = RecordingActions::refusing("enter lock", "card c-7 is held — 保持中");
    assert_eq!(
        h.run_over(&h.commands, &h.carded(&plugin)),
        h.fault(
            "with kanban.lock",
            "@test/kanban.lock: card c-7 is held — 保持中"
        )
    );
    assert_eq!(h.commands.seen(), ["echo first"]);
    assert_eq!(
        plugin.names(),
        ["enter lock"],
        "no teardown of a scope never set up"
    );
}

fn narrated(
    h: &Harness,
    plugin: &Arc<RecordingActions>,
) -> (RunContext, Arc<crate::testutil::RecordingSink>) {
    let sink = crate::testutil::RecordingSink::shared();
    let ctx = h
        .carded(plugin)
        .with_narration(Some(crate::log::CapturedOutput {
            sink: Arc::clone(&sink) as Arc<dyn crate::log::LogSink>,
            prefix: Arc::from(&b"[site] "[..]),
            node: None,
        }));
    (ctx, sink)
}

#[test]
fn a_teardown_the_plugin_refuses_is_logged_and_the_outcome_stands() {
    let refused = "the lock had already expired — 期限切れ";
    let logged = format!("[site] [ERR] @test/kanban.lock teardown: {refused}");

    let h = Harness::files(&[("daemon.afkd", &kanban_run(LOCKED, ""))]);
    let plugin = RecordingActions::refusing("exit lock", refused);
    let (ctx, sink) = narrated(&h, &plugin);
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo in", "echo after"]);
    assert!(sink.trimmed().contains(&logged), "{:?}", sink.trimmed());

    // A block that failed still fails with its own reason, not the teardown's.
    let h = Harness::files(&[(
        "daemon.afkd",
        &kanban_run(
            "with kanban.lock(card) {\n  fail(\"boom\")\n}\n$ echo never",
            "",
        ),
    )]);
    let plugin = RecordingActions::refusing("exit lock", refused);
    let (ctx, sink) = narrated(&h, &plugin);
    assert_eq!(h.run_over(&h.commands, &ctx), h.fault("fail(", "boom"));
    assert!(h.commands.seen().is_empty());
    assert!(sink.trimmed().contains(&logged), "{:?}", sink.trimmed());
    assert_eq!(plugin.names(), ["enter lock", "exit lock"]);
}
