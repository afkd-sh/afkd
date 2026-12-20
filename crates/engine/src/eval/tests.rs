//! Small v2 programs, loaded, checked, built and lowered for real, then run through
//! the interpreter's code entry over the test doubles: what a run's output cannot
//! show. What a statement, a proc call, a `$` line, `sh`, `parallel`, a `with` scope or a
//! §7.9 rule prints and how it fails is the conformance suite's run cases
//! (`crates/lang/tests/conformance/run/`, run for real by
//! `crates/system/tests/conformance_run.rs`); here are the trace nodes and requests those
//! programs make, stops, wind-downs, timeouts and host failures a real run cannot cause,
//! the reply's fields (§9.3), the std functions (§14), payloads, hooks and plugin actions.
//! A std function's edge cases live in its unit tables (`stdlib.rs`, `json.rs`); here is
//! how the language binds them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use afkd_lang::ir::{self, Callee};
use afkd_lang::schema::{
    hook_params, run_params, CallSchema, HandleSchema, Key, KindSchema, ParamSchema, ParamType,
    PluginSchema, Schema, Schemas, SlotSig, Timing, ValueType,
};
use afkd_lang::types::{EnumType, Type};
use afkd_lang::{
    CheckOptions, Config, InstalledPlugin, LoadOptions, PluginShape, Queue, QueuePriority,
    ResolveOptions, Secrets, Value,
};

use crate::action::{
    ActionEnd, ActionHandle, Made, PluginActions, PluginCalls, PluginScope, PostRun,
};
use crate::clock::{Clock, WaitOutcome};
use crate::command::{
    shell_quote, CommandOutcome, CommandRunner, CommandStatus, ShellCommand, ShellEnd,
    ShellOutcome, ShellRequest,
};
use crate::context::{RunContext, RunToken};
use crate::control::{
    control_channel, ControlHandle, ControlRequest, ControlScope, LifecycleOutcome, Roster,
    ServiceControl, QUIT_REFUSAL,
};
use crate::daemoncall::Daemon;
use crate::filesystem::FileSystem;
use crate::http::{HttpError, HttpResponse};
use crate::log::LogStream;
use crate::logclock::EpochLogClock;
use crate::payload::{Item, Payload, WebhookRequest};
use crate::process::ProcessGroups;
use crate::queue::{HeldPlace, Lane, Place, QueueRegistry, QueueSlot, QueuedRunner, STRIDE};
use crate::report::ReportHandle;
use crate::run_ref;
use crate::sandbox::SandboxPolicy;
use crate::signal::Signal;
use crate::skills::SkillPrep;
use crate::step::{Body, RunFacts, RunVerdict, StepsRunner};
use crate::sync::StopToken;
use crate::testutil::{
    FakeClock, FakeHost, FakeHttp, FakeRandom, FakeToolHost, FakeUnixClock, MockCommands, MockFs,
    MockProcessGroups, MockWorktrees, RecordingReporter, RecordingWorker, Tick,
};
use crate::tools::ToolHost;
use crate::trace::{NodeKind, NodeStatus, OutSize, TraceEvent, TraceHandle, TraceSink};
use crate::wallclock::UnixTime;
use crate::worker::{RunOutcome, Worker, WorkerError, WorkerTask};
use crate::worktree::Worktree;

use super::fixture::finished_spending;
use super::frame::Frame;
use super::tools::{LiveTool, ToolCalls as _, PROGRESS_EVERY};
use super::{Evaluator, Fault, InProcessJail, Interpreter, Jail, JailHost, Jailed, Val};

mod mut_args;
mod parity;
mod recursion;

/// The plugins installed. `@test/kanban`, whose main trigger kind `card` claims
/// work, so an agent of a service of it may keep a `Per_Item` session, and has a
/// pre-run hook `on_claim`, passed the card alone, and post-run hooks `on_done`, `on_fail`
/// and `on_park`, each passed the run, the card and the outcome. Its worker kind `scorer` replies
/// four fields beyond the core ones, one of them a `turns` of its own. It declares the
/// handle type `Card` with fields `title`, `url` and `labels`, the value `me`, the withable
/// `lock(card, ~name)`, a `Card` and an optional string, and the actions the tests
/// call: `move_to(list, ~at)`, `add_member(member)`, `comment(text, count, ids)` with the
/// last two optional, `note(text, ~labels)`, `create(title)`, which returns the `Card` it
/// made, `cards(list)`, which returns a list of them, `archive(card)`, `link(note, card,
/// ~to)`, a handle after a value and an optional one by name, and `frobnicate()`, which the
/// running plugin refuses. Beside it, `@test/tracker`, the conformance cases' tracker, read
/// from its manifest: its enums `Priority` and `State_Type`, its struct `Workspace` with a
/// secret `api_key`, and actions that take and return them (reference §13.3).
struct Kanban(PluginSchema, PluginSchema);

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
        let call = |params: Vec<ParamSchema>| CallSchema {
            params,
            returns: None,
        };
        let actions = BTreeMap::from([
            (
                "move_to".into(),
                call(vec![
                    param("list", ValueType::string(), true, false),
                    param("at", ValueType::words(&["Top", "Bottom"]), false, true),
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
            (
                "create".into(),
                CallSchema {
                    returns: item().map(ParamType::Handle),
                    ..call(vec![param("title", ValueType::string(), true, false)])
                },
            ),
            (
                "cards".into(),
                CallSchema {
                    returns: item().map(|card| ParamType::Handle(Type::List(Box::new(card)))),
                    ..call(vec![param("list", ValueType::string(), true, false)])
                },
            ),
            (
                "archive".into(),
                call(vec![ParamSchema {
                    name: "card".into(),
                    ty: ParamType::Handle(item().expect("a handle")),
                    named_only: false,
                    required: true,
                    default: None,
                }]),
            ),
            (
                "link".into(),
                call(vec![
                    param("note", ValueType::string(), true, false),
                    ParamSchema {
                        name: "card".into(),
                        ty: ParamType::Handle(item().expect("a handle")),
                        named_only: false,
                        required: true,
                        default: None,
                    },
                    ParamSchema {
                        name: "to".into(),
                        ty: ParamType::Handle(item().expect("a handle")),
                        named_only: true,
                        required: false,
                        default: None,
                    },
                ]),
            ),
            ("frobnicate".into(), call(Vec::new())),
        ]);
        let tracker =
            afkd_lang::manifest::read(TRACKER_MANIFEST, "@test/tracker", PluginShape::Provider)
                .expect("the @test/tracker stand-in reads")
                .schema;
        let kanban = PluginSchema {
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
        };
        Self(kanban, tracker)
    }
}

/// `@test/tracker`'s manifest, the conformance cases' own.
const TRACKER_MANIFEST: &str =
    include_str!("../../../lang/tests/conformance_plugins/@test/tracker/afkd-plugin.toml");

impl Schemas for Kanban {
    fn plugin(&self, install: &str) -> Option<&PluginSchema> {
        match install {
            "@test/kanban" => Some(&self.0),
            "@test/tracker" => Some(&self.1),
            _ => None,
        }
    }

    fn has_skill(&self, _: &str) -> bool {
        false
    }

    fn agents(&self) -> &'static [afkd_lang::AgentDecl] {
        agents()
    }
}

/// The manifest of `quill`, an agent kind with sessions that no worker of afkd's is for.
const QUILL: &str = r#"
name = "ai:quill"
proto = 2
shape = "provider"

[agent]
types = ["Agent", "Session", "Error"]
session = true
"#;

/// The agent kinds the tests' loads know: claude's and codex's, then `quill`.
fn agents() -> &'static [afkd_lang::AgentDecl] {
    static AGENTS: std::sync::LazyLock<Vec<afkd_lang::AgentDecl>> =
        std::sync::LazyLock::new(|| {
            crate::testutil::AGENT_MANIFESTS
                .into_iter()
                .chain([QUILL])
                .map(|text| {
                    afkd_lang::manifest::read_agent(text)
                        .unwrap_or_else(|problem| panic!("an agent manifest {problem}"))
                })
                .collect()
        });
    &AGENTS
}

/// `files` in `dir`, `daemon.afk` its entry, loaded, resolved, checked, built and
/// lowered with `@test/kanban` and `@test/tracker` installed and an empty environment: the
/// config, or every error rendered.
fn lowered(dir: &Path, files: &[(&str, &str)]) -> Result<Config, String> {
    for (name, text) in files {
        let path = dir.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }
    let installed = ["@test/kanban", "@test/tracker"].map(|name| InstalledPlugin {
        name: name.into(),
        dir: dir.join("plugins").join(name),
        shape: PluginShape::Provider,
    });
    let env = |_: &str| None;
    let program = afkd_lang::load(
        &dir.join("daemon.afk"),
        &LoadOptions {
            installed: &installed,
            by_hand: false,
            agents: agents(),
            tests: afkd_lang::Tests::Skip,
        },
    );
    let schemas = Kanban::new();
    let resolved = afkd_lang::resolve(
        &program,
        &ResolveOptions {
            installed: &installed,
            schemas: &schemas,
            env: &env,
            hostname: &|| "build-01".to_owned(),
            zone: None,
            evaluation: afkd_lang::Evaluation::Load,
            tests: afkd_lang::Tests::Skip,
        },
    );
    let opts = CheckOptions {
        installed: &installed,
        schemas: &schemas,
        env: &env,
        evaluation: afkd_lang::Evaluation::Load,
    };
    let checked = afkd_lang::check(&program, &resolved, &opts);
    let ir = afkd_lang::build(&program, &resolved, &checked, &opts).map_err(|errors| {
        errors
            .iter()
            .map(|d| d.diagnostic.render(program.source(d.file)))
            .collect::<String>()
    })?;
    afkd_lang::lower(&ir).map_err(|errors| {
        errors.iter().fold(String::new(), |mut out, e| {
            let _ = writeln!(out, "{e}");
            out
        })
    })
}

/// `daemon.afk` holding service `site`, whose `on_run` is `body`, then `rest`, with
/// the std imports they use on its first line.
fn service(body: &str, rest: &str) -> String {
    let mut imports = vec!["afkd", "svc:manual"];
    for (path, uses) in [
        ("svc:interval", ["service(interval)"].as_slice()),
        ("svc:daily", &["service(daily)"]),
        ("svc:hourly", &["service(hourly)"]),
        ("svc:monthly", &["service(monthly)"]),
        ("std:fs", &["fs."]),
        ("std:git", &["git."]),
        ("std:env", &["env."]),
        ("std:time", &["time."]),
        ("std:int", &["int."]),
        ("std:float", &["float."]),
        ("std:bool", &["bool."]),
        ("std:duration", &["duration."]),
        ("std:json", &["json."]),
        ("std:io", &["io."]),
        ("std:os", &["os."]),
        ("std:re", &["re."]),
        ("std:math", &["math."]),
        ("std:csv", &["csv."]),
        ("std:net", &["net."]),
        ("std:path", &["path."]),
        ("std:str", &["str."]),
        ("std:rnd", &["rnd."]),
        ("std:fn", &["fn."]),
        (
            "std:list",
            &[
                "list.push",
                "list.concat",
                "list.contains",
                "list.sort",
                "list.reverse",
                "list.unique",
                "list.slice",
                "list.map",
                "list.filter",
                "list.any",
                "list.all",
                "list.find",
                "list.sort_by",
            ],
        ),
        (
            "std:map",
            &["map.keys", "map.values", "map.has_key", "map.delete"],
        ),
        ("ai:claude", &["claude.", "agent(claude)"]),
        ("ai:codex", &["codex.", "agent(codex)"]),
        ("ai:quill", &["quill.", "agent(quill)"]),
    ] {
        if uses.iter().any(|u| body.contains(u) || rest.contains(u)) {
            imports.push(path);
        }
    }
    let imports: Vec<String> = imports.iter().map(|p| format!("import \"{p}\"")).collect();
    let imports = imports.join("; ");
    let body: String = body.lines().fold(String::new(), |mut out, line| {
        let _ = writeln!(out, "    {line}");
        out
    });
    // `jail unconfined` shares `on_run`'s line, so no line a test names moves.
    format!("{imports}\n\nsite :: service(manual) {{\n  jail unconfined; on_run proc(run: afkd.Run) {{\n{body}  }}\n}}\n{rest}")
}

/// The text of the conformance suite's run case `run/<name>.afk`, whose output the
/// suite's runner checks: a test here reads it for what the output cannot show, so the
/// program is written once.
macro_rules! run_case {
    ($name:literal) => {
        include_str!(concat!(
            "../../../lang/tests/conformance/run/",
            $name,
            ".afk"
        ))
    };
}

/// A recording [`TraceSink`].
#[derive(Default)]
struct RecordingTrace(Mutex<Vec<TraceEvent>>);

impl TraceSink for RecordingTrace {
    fn emit(&self, ev: TraceEvent) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ev);
    }
}

/// A [`Clock`] whose `now` moves on by `step` at each read, so a span measured across
/// one call is `step`, and whose waits are a [`FakeClock`]'s, held back while its hold is
/// shut.
struct SteppingClock {
    inner: FakeClock,
    step: Duration,
    reads: Mutex<u32>,
    hold: Option<Hold>,
}

/// What holds a [`SteppingClock`]'s waits of one length back: each waits until `until`
/// holds once, at most [`GATE_BOUND`], and once it has, none waits again.
struct Hold {
    dur: Duration,
    until: Box<dyn Fn() -> bool + Send + Sync>,
    open: AtomicBool,
}

impl SteppingClock {
    fn new(ticks: impl IntoIterator<Item = Tick>, step: Duration) -> Self {
        Self {
            inner: FakeClock::new(ticks),
            step,
            reads: Mutex::new(0),
            hold: None,
        }
    }

    /// A clock standing still, driven by `ticks`, whose waits of exactly `dur` wait until
    /// `until` holds before they take their tick, so a ticker started with a run cannot
    /// spend its ticks before the run has got where the test wants it.
    fn holding(
        ticks: impl IntoIterator<Item = Tick>,
        dur: Duration,
        until: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            hold: Some(Hold {
                dur,
                until: Box::new(until),
                open: AtomicBool::new(false),
            }),
            ..Self::new(ticks, Duration::ZERO)
        }
    }
}

impl Clock for SteppingClock {
    fn now(&self) -> Instant {
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        *reads += 1;
        self.inner.now() + self.step * *reads
    }

    fn wait(&self, dur: Duration, stop: &StopToken) -> WaitOutcome {
        if let Some(hold) = self.hold.as_ref().filter(|hold| hold.dur == dur) {
            let deadline = Instant::now() + GATE_BOUND;
            while !hold.open.load(Ordering::Acquire) && Instant::now() < deadline {
                if (hold.until)() {
                    hold.open.store(true, Ordering::Release);
                } else if stop.is_stopped() {
                    return WaitOutcome::Interrupted;
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        }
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
    /// What `os.hostname`, `os.which` and `path.home` read: `afkd-test-host`, with no
    /// programs and no home directory, unless a test gives it some.
    host: FakeHost,
    random: FakeRandom,
    /// What the `net` calls send through: `200` with an empty body, unless a test scripts
    /// its answers.
    http: FakeHttp,
    /// What the run reported, `afkd.*` and `queue.*` among it.
    reporter: Arc<RecordingReporter>,
    /// The declared queues the interpreter is given: the program's, unless a test
    /// takes them away.
    queues: Vec<Queue>,
    /// The lanes a `with queue(…)` block takes its place on, at the program's declared
    /// capacities; shared with another harness by [`Harness::on_lanes`].
    lanes: Arc<QueueRegistry>,
    worktrees: MockWorktrees,
    process: MockProcessGroups,
    sandboxes: Vec<(String, SandboxPolicy)>,
    skill_prep: SkillPrep,
    /// The per-call seam the interpreter is given, when a test wires one; `None` leaves
    /// the interpreter's faulting default.
    calls: Option<RecordingCalls>,
    /// The services the daemon runs, which the run's control handle judges a name against:
    /// the program's own, unless a test adds some.
    daemon_services: Vec<String>,
}

impl Harness {
    /// `site` running `body`, with `rest` beside it in `daemon.afk`.
    #[track_caller]
    fn new(body: &str, rest: &str) -> Self {
        Self::files(&[("daemon.afk", &service(body, rest))])
    }

    /// `site` as the conformance suite's run case `daemon` writes it, its `daemon.afk`.
    #[track_caller]
    fn case(daemon: &str) -> Self {
        Self::files(&[("daemon.afk", daemon)])
    }

    #[track_caller]
    fn files(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = lowered(dir.path(), files)
            .unwrap_or_else(|errors| panic!("the program did not lower:\n{errors}"));
        let queues = config.queues.clone();
        let lanes = QueueRegistry::new();
        lanes.apply_capacity(&queues);
        let sandboxes = config
            .sandboxes
            .iter()
            .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
            .collect();
        let daemon_services = config.services.iter().map(|s| s.name.clone()).collect();
        Self {
            dir,
            config,
            commands: MockCommands::new(),
            trace: Arc::default(),
            worker: RecordingWorker::new(),
            fs: MockFs::new(),
            clock: SteppingClock::new([], Duration::ZERO),
            unix: FakeUnixClock::default(),
            host: FakeHost::default(),
            random: FakeRandom::default(),
            http: FakeHttp::default(),
            reporter: RecordingReporter::shared(),
            queues,
            lanes,
            worktrees: MockWorktrees::new(),
            process: MockProcessGroups::new(),
            sandboxes,
            skill_prep: SkillPrep::default(),
            calls: None,
            daemon_services,
        }
    }

    /// This harness's program as the configuration `configuration` runs it beside others:
    /// its definitions, and so its registries and lanes, named under the configuration.
    fn under(mut self, configuration: &str) -> Self {
        self.config = self.config.under(configuration, Path::new("/work"));
        self.queues = self.config.queues.clone();
        self.lanes = QueueRegistry::new();
        self.lanes.apply_capacity(&self.queues);
        self.sandboxes = self
            .config
            .sandboxes
            .iter()
            .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
            .collect();
        self.daemon_services = self
            .config
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect();
        self
    }

    /// This harness taking its `with queue(…)` places on `lanes`.
    fn on_lanes(mut self, lanes: &Arc<QueueRegistry>) -> Self {
        self.lanes = Arc::clone(lanes);
        self
    }

    /// The lane named `name` the run's blocks take their place on.
    fn lane(&self, name: &str) -> Arc<QueueSlot> {
        self.lanes.slot(name)
    }

    /// This harness sending its `net` calls through `http`.
    fn with_http(mut self, http: FakeHttp) -> Self {
        self.http = http;
        self
    }

    /// This harness with `calls` as the interpreter's per-call plugin seam.
    fn with_plugin_calls(mut self, calls: RecordingCalls) -> Self {
        self.calls = Some(calls);
        self
    }

    /// The run's context with no jail in force: `/work`, `/scratch/run1`, service `site`,
    /// traced and reported.
    fn bare_ctx(&self) -> RunContext {
        RunContext::new("/work", "/scratch/run1", RunToken::new("run1"))
            .with_service("site")
            .with_trace(TraceHandle::new(
                Arc::clone(&self.trace) as Arc<dyn TraceSink>,
                "svc",
                Arc::new(EpochLogClock),
            ))
            .with_report(self.reporter.handle("site"))
    }

    /// [`Self::bare_ctx`] standing in `site`'s `jail unconfined`, so an agent may be sent. The
    /// harness runs the body as an unconfined `Body` without its `Sandbox` node, so no trace
    /// shape moves.
    fn ctx(&self) -> RunContext {
        self.bare_ctx().with_unconfined()
    }

    /// [`Self::ctx`] with a control handle on a fresh channel onto a daemon running
    /// `daemon_services`, and the channel's receiving end, where the supervisor would be.
    fn controlled(&self) -> (RunContext, Receiver<ControlRequest>) {
        let (sender, rx) = control_channel();
        let roster = Roster::default();
        for name in &self.daemon_services {
            roster.insert(name.clone());
        }
        (
            self.ctx().with_control(ControlHandle::new(sender, roster)),
            rx,
        )
    }

    fn run(&self) -> Signal {
        self.run_over(&self.commands, &self.ctx())
    }

    /// [`Self::run`] as a daemon's run, whose control handle reaches a supervisor, so its
    /// daemon calls are served in process.
    fn run_in_daemon(&self) -> Signal {
        self.run_over(&self.commands, &self.controlled().0)
    }

    /// Runs `site`'s `on_run` through the interpreter, over `commands`, in `ctx`.
    fn run_over(&self, commands: &(dyn CommandRunner + Sync), ctx: &RunContext) -> Signal {
        self.run_facts_over(commands, ctx).outcome
    }

    /// [`Self::run_over`], the run's facts, its verdict among them.
    fn run_facts_over(&self, commands: &(dyn CommandRunner + Sync), ctx: &RunContext) -> RunFacts {
        self.interp(commands)
            .run(&Self::slot(self.service("site").on_trigger.as_ref()), ctx)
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
    fn slot(code: Option<&Arc<ir::Code>>) -> Body {
        Body::new(code.cloned())
    }

    /// Runs `site`'s `on_run` in `ctx` over `commands` and `process`.
    fn run_gated(
        &self,
        commands: &(dyn CommandRunner + Sync),
        process: &(dyn ProcessGroups + Sync),
        ctx: &RunContext,
    ) -> Signal {
        self.interp_over(commands, process)
            .run(&Self::slot(self.service("site").on_trigger.as_ref()), ctx)
            .outcome
    }

    /// Runs `site`'s `on_run` in `ctx`, collecting the run's facts.
    fn facts(&self, ctx: &RunContext) -> RunFacts {
        self.interp(&self.commands)
            .run(&Self::slot(self.service("site").on_trigger.as_ref()), ctx)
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
        self.interp_of(&self.worker, commands, process)
    }

    /// [`Self::interp`] with `worker` running the agents, serving their tools on `tools`.
    fn interp_serving<'a>(
        &'a self,
        worker: &'a (dyn Worker + Sync),
        tools: &'a (dyn ToolHost + Sync),
    ) -> Interpreter<'a> {
        self.interp_of(worker, &self.commands, &self.process)
            .with_tools(tools)
    }

    /// The interpreter over `worker`, `commands`, `process` and the rest of this harness's
    /// doubles.
    fn interp_of<'a>(
        &'a self,
        worker: &'a (dyn Worker + Sync),
        commands: &'a (dyn CommandRunner + Sync),
        process: &'a (dyn ProcessGroups + Sync),
    ) -> Interpreter<'a> {
        let interp = Interpreter::new(
            worker,
            commands,
            &self.fs,
            &self.worktrees,
            &self.config.workflows,
            &self.config.agents,
            process,
            &self.clock,
            &self.unix,
            &self.host,
            &self.random,
            &self.http,
            &self.sandboxes,
            &self.skill_prep,
        )
        .with_queues(&self.queues)
        .with_lanes(&self.lanes)
        .with_secrets(&self.config.secrets);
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

    /// `<path>:<line>` of the first line of `daemon.afk` holding `needle`, as a fault
    /// names it.
    #[track_caller]
    fn at(&self, needle: &str) -> String {
        let path = self.dir.path().join("daemon.afk");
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
            .unwrap_or_else(PoisonError::into_inner)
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

    /// The detail of the first node labelled `label`.
    #[track_caller]
    fn detail(&self, label: &str) -> String {
        self.events()
            .into_iter()
            .find_map(|ev| match ev {
                TraceEvent::Opened { node, .. } if node.label == label => Some(node.detail),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no node {label:?}"))
    }

    /// The first node labelled `label`: its id, parent and kind.
    #[track_caller]
    fn node(&self, label: &str) -> (u64, Option<u64>, NodeKind) {
        self.opened()
            .into_iter()
            .find(|(_, _, _, l)| l == label)
            .map_or_else(
                || panic!("no node {label:?}"),
                |(id, parent, kind, _)| (id, parent, kind),
            )
    }

    /// The label of the first call node of proc `name`, `name(args)` as that call was written.
    #[track_caller]
    fn proc(&self, name: &str) -> String {
        self.opened()
            .into_iter()
            .filter(|(_, _, kind, _)| *kind == NodeKind::Workflow)
            .map(|(.., label)| label)
            .find(|label| {
                label
                    .split_once('(')
                    .is_some_and(|(called, _)| called == name)
            })
            .unwrap_or_else(|| panic!("no call of {name:?}"))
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

    /// The attachment a scope pushes for the sandbox named `name`: its policy, as the
    /// interpreter was given it, under its name.
    #[track_caller]
    fn policy(&self, name: &str) -> SandboxPolicy {
        self.sandboxes
            .iter()
            .find(|(n, _)| n == name)
            .map_or_else(|| panic!("no sandbox {name}"), |(_, policy)| policy.clone())
            .named(name)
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

    /// The `Closed` usage of the first node labelled `label`: its cost, turns and tokens.
    #[track_caller]
    fn usage(&self, label: &str) -> (Option<f64>, Option<u32>, Option<u64>) {
        let (id, ..) = self.node(label);
        self.events()
            .into_iter()
            .find_map(|ev| match ev {
                TraceEvent::Closed {
                    id: closed,
                    cost,
                    turns,
                    tokens,
                    ..
                } if closed == id => Some((cost, turns, tokens)),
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
fn proc_fields_are_call_nodes_named_by_struct_constant() {
    // A proc field is a call node of the run tree under its `<constant>::<field>` identity,
    // called by name or through a value of the struct's type; the run case checks what
    // it prints.
    let h = Harness::case(run_case!("proc_fields_take_arguments_and_return"));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.call_names(), ["pick", "pick", "pick"]);
    // Each reads as the call is written: its name, then the arguments it was given.
    assert_eq!(
        h.calls(),
        [
            "pick([ \"a\", \"line one\\nline 二\" ])",
            "pick([ \"x\", \"y\" ])",
            "pick([ \"x\", \"y\" ])"
        ]
    );
}

#[test]
fn another_packages_proc_fields_are_call_nodes_named_by_qualified_struct_constant() {
    let h = Harness::files(&[
        (
            "daemon.afk",
            include_str!(
                "../../../lang/tests/conformance/run/a_struct_constant_of_another_package_runs/daemon.afk"
            ),
        ),
        (
            "deploy/targets.afk",
            include_str!(
                "../../../lang/tests/conformance/run/a_struct_constant_of_another_package_runs/deploy/targets.afk"
            ),
        ),
    ]);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.call_names(), ["on_done", "ship", "on_done"]);
    assert_eq!(h.calls(), ["on_done()", "ship({…})", "on_done()"]);
}

// --- §8.1: procs as values ------------------------------------------------------------

/// The example of reference §6.4 as `afk fmt` keeps it: checks held in a constant as proc
/// values, run through `retry_with`, and `report`, a proc told of a failure.
const PROC_CHECKS: &str = include_str!("../../../lang/tests/fixtures/proc_values/checks.afk");

/// A proc type in every position a type goes, each called from `go` with the position's
/// name, and a local proc passed and held in a local constant, from `locals`.
const PROC_POSITIONS: &str = include_str!("../../../lang/tests/fixtures/proc_values/positions.afk");

impl Harness {
    /// The label of every proc call node, in the order the calls opened.
    fn calls(&self) -> Vec<String> {
        self.opened()
            .into_iter()
            .filter(|(_, _, kind, _)| *kind == NodeKind::Workflow)
            .map(|(.., label)| label)
            .collect()
    }

    /// [`Self::calls`] without their arguments: the name each proc was called by.
    fn call_names(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .map(|label| match label.split_once('(') {
                Some((name, _)) => name.to_owned(),
                None => label,
            })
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
fn proc_values_run_as_their_own_calls_from_every_position() {
    // `run_all` runs each check through `retry_with`, which calls the proc its value
    // holds: in the run tree, each is its own proc's call node (§8.5).
    let h = Harness::new(r#"run_all("/srv/リポ")"#, PROC_CHECKS);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.shell_lines(), ["make lint", "cargo test"]);
    for call in h.commands.shells() {
        assert_eq!(
            call.req.cwd.as_deref(),
            Some(Path::new("/srv/リポ")),
            "each check runs in the directory it is given"
        );
    }
    assert_eq!(
        h.call_names(),
        ["run_all", "retry_with", "lint", "retry_with", "run_tests"]
    );
    // A proc passed as a value is written by its name, and each call by what it was given.
    assert_eq!(
        h.calls(),
        [
            "run_all(\"/srv/リポ\")",
            "retry_with(lint, \"/srv/リポ\")",
            "lint(\"/srv/リポ\")",
            "retry_with(run_tests, \"/srv/リポ\")",
            "run_tests(\"/srv/リポ\")",
        ]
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
        h.call_names(),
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

    // A proc type in every position a type goes calls through its value.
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
    let calls = h.call_names();
    assert_eq!(
        calls.iter().filter(|c| *c == "helper").count(),
        3,
        "{calls:?}"
    );
}

/// A proc whose parameters an `fn.partial` sets: positional ones with and without a default, and
/// named-only ones with and without one.
const BOUND_POST: &str = r#"
Card :: struct { id: str, title: str }

post :: proc(card: Card, text: str, tries := 2, ~via: str, ~loud := false) {
  $ echo #{card.id} #{text} #{int.to_str(tries)} #{via} #{bool.to_str(loud)}
}

PAGER :: fn.partial(post, card=Card{ id: "c-0", title: "定数" }, via="pager", loud=true)
"#;

#[test]
fn a_bound_proc_fills_each_parameter_from_its_values_then_the_call() {
    // Each parameter takes what `fn.partial` set, else what the call passes, by position or
    // by name, else the proc's own default (§8.6). The values are copies taken at the partial,
    // so the reassigned `card` reaches neither call.
    let h = Harness::new(
        r#"mut card := Card{ id: "c-1", title: "日本 ✓" }
mail := fn.partial(post, card=card, via="mail", loud=false)
later := fn.partial(post, text="later — 後で", tries=7, via="chat", loud=true)
open := fn.partial(post, card=card, text="open — 開")
card = Card{ id: "changed", title: "after" }
mail("hello", 3)
later(card)
PAGER("up", 1)
open(via="mail ✉")"#,
        BOUND_POST,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'c-1' 'hello' '3' 'mail' 'false'",
            "echo 'changed' 'later — 後で' '7' 'chat' 'true'",
            "echo 'c-0' 'up' '1' 'pager' 'true'",
            "echo 'c-1' 'open — 開' '2' 'mail ✉' 'false'",
        ]
    );
    // A call through a bound proc is its proc's call node (§8.5), written with the arguments
    // the call gave it alone, a map as `{…}`: what `fn.partial` set is not in it.
    assert_eq!(h.call_names(), ["post", "post", "post", "post"]);
    assert_eq!(
        h.calls(),
        [
            "post(\"hello\", 3)",
            "post({…})",
            "post(\"up\", 1)",
            "post(via=\"mail ✉\")"
        ]
    );
}

/// Two procs of one type, each with defaults of its own for a positional and a named-only
/// parameter, and a proc that calls through a value of that type leaving them out.
const OWN_DEFAULTS: &str = r#"
retry :: proc(cmd: str, tries := 3, ~pause := 5s) -> bool {
  $ echo retry #{cmd} #{int.to_str(tries)} #{duration.to_str(pause)}
  true
}

other :: proc(cmd: str, tries := 7, ~pause := 1m) -> bool {
  $ echo other #{cmd} #{int.to_str(tries)} #{duration.to_str(pause)}
  true
}

each :: proc(step: proc(cmd: str, tries: int = _, ~pause: duration = _) -> bool) {
  _ = step("from a parameter — 引数")
  _ = step("paced", pause=3s)
}
"#;

#[test]
fn a_call_through_a_value_takes_the_held_procs_own_defaults() {
    // A parameter a call through a value leaves out takes the default of the proc the value
    // holds, whichever proc that is (§8.1); one the call passes, by position or by name,
    // takes what it passed. Each call is the held proc's own node (§8.5).
    let h = Harness::new(
        r#"f := retry
_ = f("cargo build — ビルド")
_ = f("cargo test", 5, pause=2s)
for step in [ retry, other ] {
  _ = step("each")
}
each(other)"#,
        OWN_DEFAULTS,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo retry 'cargo build — ビルド' '3' '5s'",
            "echo retry 'cargo test' '5' '2s'",
            "echo retry 'each' '3' '5s'",
            "echo other 'each' '7' '1m'",
            "echo other 'from a parameter — 引数' '7' '1m'",
            "echo other 'paced' '7' '3s'",
        ]
    );
    assert_eq!(
        h.call_names(),
        ["retry", "retry", "retry", "other", "each", "other", "other"]
    );
    // Each call's label shows what the call gave it, not the defaults the proc filled in.
    assert_eq!(
        h.calls(),
        [
            "retry(\"cargo build — ビルド\")",
            "retry(\"cargo test\", 5, pause=2s)",
            "retry(\"each\")",
            "other(\"each\")",
            "each(other)",
            "other(\"from a parameter — 引数\")",
            "other(\"paced\", pause=3s)"
        ]
    );
}

#[test]
fn a_calls_arguments_are_written_in_the_order_the_call_writes_them() {
    // The label is the call as written: the positional arguments, then the named ones in the
    // order they were written, not the parameters' or the names' order, each value as an afk
    // literal: a string escaped, a list and a duration as written, and a map as `{…}`.
    let h = Harness::new(
        "pair(\"cargo — \\\"test\\\"\\n日本\", 7, zed=2s, alpha=90m)\npair(\"b\", 1, alpha=5ms, zed=0s)\nsummary([ 1, 2 ], { k: \"v\" }, note=\"x\", keys=[ ])",
        "\npair :: proc(a: str, n: int, ~zed := 1s, ~alpha := 1s) {\n  $ true\n}\n\nsummary :: proc(xs: list[int], m: map[str, str], ~note: str, ~keys: list[str]) {\n  $ true\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.calls(),
        [
            "pair(\"cargo — \\\"test\\\"\\n日本\", 7, zed=2s, alpha=90m)",
            "pair(\"b\", 1, alpha=5ms, zed=0s)",
            "summary([ 1, 2 ], {…}, note=\"x\", keys=[ ])",
        ]
    );
}

#[test]
fn a_bound_proc_is_named_after_its_proc_from_every_position() {
    // The run case's calls: direct, through a parameter, from a constant, from a constant a
    // proc built at load, from a struct field, and a local proc bound by its hidden
    // identity.
    let h = Harness::case(run_case!("a_bound_proc_carries_the_values_bound"));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.call_names(),
        ["comment", "apply", "comment", "comment", "notify", "notify", "label"]
    );
    assert_eq!(
        h.calls(),
        [
            "comment(\"direct\")",
            "apply(comment, \"through a value\")",
            "comment(\"through a value\")",
            "comment(\"from a constant\")",
            "notify(\"from a proc at load\")",
            "notify(\"from a field\")",
            "label(3)"
        ]
    );
}

// --- §9.8: procs as tools --------------------------------------------------------------

/// Tool procs of every way a call ends: one returning a struct that takes a defaulted
/// positional and a defaulted named-only parameter, one that fails, one whose bound card the
/// agent never sees, one that waits on a `$` line, and one that fails on a command's timeout.
const TOOL_PROCS: &str = r#"
Row :: struct { name: str, count: int }

/// Files a row and echoes it.
///
/// Parameters:
///   row  : The row.
///   tag  : A tag for it.
///   loud : Whether to shout it.
///
/// Returns the row, counted once more.
file_row :: proc(row: Row, tag := "none", ~loud := false) -> Row {
  $ echo #{row.name} #{tag} #{bool.to_str(loud)}
  Row{ name: row.name, count: row.count + 1 }
}

/// Refuses, always.
///
/// Parameters:
///   why : What to say.
refuse :: proc(why: str) {
  fail("no make: #{why}")
}

/// Says a word about a card.
///
/// Parameters:
///   card : The card.
///   word : The word.
say :: proc(card: str, word: str) {
  $ echo #{card} #{word}
}

/// Waits on the slow check.
///
/// Returns done.
slow :: proc() -> str {
  $ sleep 900
  "done"
}

/// Runs a check under a short timeout.
///
/// Returns what it printed.
bounded :: proc() -> str {
  match exec([ "sleep", "900" ], timeout=1s) {
    Ok(r) => r.stdout
    Err(e) => fail("check ran too long: #{e.message}")
  }
}

fixer :: agent(claude) { tools file_row, refuse, fn.partial(say, card="c-1 — 日本"), slow, bounded }
"#;

impl Harness {
    /// The tool named `name` that agent `agent` is declared with, as a send hands it over.
    #[track_caller]
    fn tool(&self, agent: &str, name: &str) -> LiveTool {
        let agent = self.config.agents.iter().find(|a| a.name == agent);
        let tool = agent
            .expect("the agent")
            .tools
            .iter()
            .find(|tool| tool.def.name == name);
        LiveTool::declared(tool.expect("the tool")).expect("a proc")
    }
}

/// `note` and `wait`, which each echo their word and give a model and a deadline, and the
/// described `say`, to set by an `fn.partial` in a `~tools` between them.
const NOTED: &str = r#"
note :: proc(word: str) -> str {
  $ echo #{word}
  word
}

wait :: proc(word: str) -> duration {
  $ echo #{word}
  5m
}

/// Says a word about a card.
///
/// Parameters:
///   card : The card.
///   word : The word.
say :: proc(card: str, word: str) {
  $ echo #{card} #{word}
}

fixer :: agent(claude) { model "sonnet" }
"#;

#[test]
fn a_tools_partial_values_are_evaluated_in_its_place_among_the_settings() {
    // A `~tools` written between a call's other settings evaluates its partials' values
    // there, as every argument list reads: after what precedes it, before what follows,
    // at a send and at the call that makes a local agent alike.
    let h = Harness::new(
        "_ = ask fixer(\"one\", model=note(\"model\"), tools=[ fn.partial(say, card=note(\"card — 日本\")) ], timeout=wait(\"timeout\"))\nlocal := claude.agent(model=note(\"made model\"), tools=[ fn.partial(say, card=note(\"made card\")) ], timeout=wait(\"made timeout\"))\n_ = ask local(\"two\")",
        NOTED,
    );
    for _ in 0..2 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'model'",
            "echo 'card — 日本'",
            "echo 'timeout'",
            "echo 'made model'",
            "echo 'made card'",
            "echo 'made timeout'",
        ]
    );
}

#[test]
fn a_tool_call_runs_its_proc_on_the_arguments_the_agent_sent() {
    // Each argument is read as its parameter's type, a named-only one left out takes its
    // default, and the value goes back as `json.encode` writes it; a bound value fills its
    // parameter, and a proc that returns nothing answers with none.
    let h = Harness::new("$ echo ready", TOOL_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let file_row = h.tool("fixer", "file_row");
    let row = serde_json::json!({"name": "日本 ✓", "count": 2});
    assert_eq!(
        evaluator.call(
            &file_row,
            &serde_json::json!({"row": row, "tag": "t-1"}),
            &ctx
        ),
        Ok(Some(r#"{"name":"日本 ✓","count":3}"#.to_owned()))
    );
    assert_eq!(
        evaluator.call(
            &file_row,
            &serde_json::json!({"row": row, "tag": "t-2", "loud": true}),
            &ctx
        ),
        Ok(Some(r#"{"name":"日本 ✓","count":3}"#.to_owned()))
    );
    let say = h.tool("fixer", "say");
    assert_eq!(
        evaluator.call(&say, &serde_json::json!({"word": "hi"}), &ctx),
        Ok(None)
    );
    assert_eq!(
        h.commands.seen(),
        [
            "echo '日本 ✓' 't-1' 'false'",
            "echo '日本 ✓' 't-2' 'true'",
            "echo 'c-1 — 日本' 'hi'",
        ]
    );
    // Each call is its proc's node, under the node of the call that runs it, written with the
    // arguments the agent sent, by name.
    assert_eq!(h.call_names(), ["file_row", "file_row", "say"]);
    assert_eq!(
        h.calls(),
        [
            "file_row(row={…}, tag=\"t-1\")",
            "file_row(loud=true, row={…}, tag=\"t-2\")",
            "say(word=\"hi\")"
        ]
    );
}

#[test]
fn arguments_that_do_not_fit_answer_the_agent_and_run_nothing() {
    // All or nothing: an extra key, which a tool call refuses where `json.decode` skips it, a
    // value of the wrong type, a missing required parameter and arguments that are no object.
    let h = Harness::new("$ echo ready", TOOL_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let file_row = h.tool("fixer", "file_row");
    let row = serde_json::json!({"name": "a", "count": 1});
    let say = h.tool("fixer", "say");
    for (tool, arguments, why) in [
        (
            &file_row,
            serde_json::json!({"row": row, "tag": "t", "extra": 1}),
            "extra is not a parameter of file_row",
        ),
        (
            &file_row,
            serde_json::json!({"row": {"name": 5, "count": 1}, "tag": "t"}),
            "row.name is a number, not a string",
        ),
        (
            &file_row,
            serde_json::json!({"row": row}),
            "tag is missing, not a string",
        ),
        (
            &say,
            serde_json::json!({"word": "w", "card": "c-2"}),
            "card is not a parameter of say",
        ),
        (
            &say,
            serde_json::json!(["w"]),
            "the arguments are an array, not an object",
        ),
    ] {
        let name = &tool.def.name;
        assert_eq!(
            evaluator.call(tool, &arguments, &ctx),
            Err(format!("the arguments do not fit {name}: {why}")),
            "{arguments}"
        );
    }
    assert_eq!(h.commands.seen(), [] as [String; 0], "no proc ran");
}

#[test]
fn a_failing_tool_proc_answers_with_its_reason_and_the_run_goes_on() {
    // A fault in the proc is the agent's tool error, the run's fault reason word for word;
    // its node closes failed, and the next tool call runs as the first would have.
    let h = Harness::new("$ echo ready", TOOL_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let refuse = h.tool("fixer", "refuse");
    assert_eq!(
        evaluator.call(&refuse, &serde_json::json!({"why": "lint — 赤"}), &ctx),
        Err(format!("{}: no make: lint — 赤", h.at("fail(\"no make")))
    );
    assert_eq!(h.closed("refuse(why=\"lint — 赤\")").0, NodeStatus::Failed);
    // Said once, on the node of the proc whose `fail` it was.
    let failures = failures_of(&h);
    let (refuse, ..) = h.node("refuse(why=\"lint — 赤\")");
    assert_eq!(
        failures,
        [(
            Some(refuse),
            format!("{}: no make: lint — 赤", h.at("fail(\"no make"))
        )]
    );
    let say = h.tool("fixer", "say");
    assert_eq!(
        evaluator.call(&say, &serde_json::json!({"word": "after"}), &ctx),
        Ok(None)
    );
    assert_eq!(h.commands.seen(), ["echo 'c-1 — 日本' 'after'"]);
}

/// Every `Failed` event `h`'s run traced: the node it is on, and why.
fn failures_of(h: &Harness) -> Vec<(Option<u64>, String)> {
    h.events()
        .into_iter()
        .filter_map(|ev| match ev {
            TraceEvent::Failed { id, error } => Some((id, error)),
            _ => None,
        })
        .collect()
}

#[test]
fn a_tool_proc_past_its_own_timeout_answers_with_the_timeout() {
    // A `$` line past its timeout fails the proc, and so does a proc that fails on a
    // command's timeout: each is a tool error naming the timeout, its command's node closes
    // killed, and another tool call after it still runs.
    let h = Harness::new("$ echo ready", TOOL_PROCS);
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    h.commands.push(CommandStatus::timed_out());
    let slow = h.tool("fixer", "slow");
    let called = evaluator.call(&slow, &serde_json::json!({}), &ctx);
    assert_eq!(
        called,
        Err(format!(
            "{}: command failed: sleep 900 (timed out after 10m)",
            h.at("$ sleep 900")
        ))
    );
    assert_eq!(h.closed("sleep 900").0, NodeStatus::Killed);
    assert_eq!(h.closed("slow()").0, NodeStatus::Failed);

    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::TimedOut,
        elapsed: Duration::from_secs(1),
        ..ShellOutcome::ok()
    });
    let bounded = h.tool("fixer", "bounded");
    assert_eq!(
        evaluator.call(&bounded, &serde_json::Value::Null, &ctx),
        Err(format!(
            "{}: check ran too long: timed out after 1s",
            h.at("fail(\"check ran too long")
        ))
    );
    let say = h.tool("fixer", "say");
    assert_eq!(
        evaluator.call(&say, &serde_json::json!({"word": "still"}), &ctx),
        Ok(None)
    );
    assert_eq!(
        h.commands.seen(),
        ["sleep 900", "echo 'c-1 — 日本' 'still'"]
    );
}

/// The lines an agent's CLI sends a tool server before it calls `name` with `arguments`.
fn calling(name: &str, arguments: &serde_json::Value) -> Vec<String> {
    vec![
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        })
        .to_string(),
    ]
}

/// How long a stand-in agent waits for what it waits on before it gives up.
const STAND_IN_BOUND: Duration = Duration::from_secs(10);

/// An agent's stand-in that calls its tools: given a tool server, it waits until `until`
/// holds for the number of servers it has been given so far, then holds on `hold` more,
/// and finishes with `text`; given none, it finishes at once.
struct ToolCallingWorker {
    until: Box<dyn Fn(usize) -> bool + Send + Sync>,
    hold: Duration,
    text: &'static str,
    served: Mutex<usize>,
    tasks: Mutex<Vec<WorkerTask>>,
}

impl ToolCallingWorker {
    fn new(until: impl Fn(usize) -> bool + Send + Sync + 'static, text: &'static str) -> Self {
        Self {
            until: Box::new(until),
            hold: Duration::ZERO,
            text,
            served: Mutex::new(0),
            tasks: Mutex::new(Vec::new()),
        }
    }

    fn tasks(&self) -> Vec<WorkerTask> {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Worker for ToolCallingWorker {
    fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task.clone());
        let mut text = self.text;
        if task.tools.is_some() {
            let served = {
                let mut served = self.served.lock().unwrap_or_else(PoisonError::into_inner);
                *served += 1;
                *served
            };
            let deadline = Instant::now() + STAND_IN_BOUND;
            while !(self.until)(served) {
                if Instant::now() >= deadline {
                    text = "the stand-in never saw what it waits on";
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(self.hold);
        }
        Ok(finished(None, None, text, None))
    }
}

impl Harness {
    /// Runs `site`'s `on_run` with `worker` running its agents and `tools` serving their
    /// tools.
    fn run_serving(&self, worker: &(dyn Worker + Sync), tools: &(dyn ToolHost + Sync)) -> Signal {
        self.interp_serving(worker, tools)
            .run(
                &Self::slot(self.service("site").on_trigger.as_ref()),
                &self.ctx(),
            )
            .outcome
    }
}

/// Tool procs that show where they run, wait an hour, refuse, and lint and test.
const SERVED: &str = r#"
/// Shows where it runs.
///
/// Returns what it printed.
locate :: proc() -> str {
  $ pwd
  (ok(exec([ "pwd" ])) ?? fail("no output")).stdout
}

/// Waits an hour.
///
/// Returns done.
hold :: proc() -> str {
  time.sleep(1h)
  "done"
}

/// Refuses, always.
///
/// Parameters:
///   why : What to say.
refuse :: proc(why: str) {
  fail("no make: #{why}")
}

/// Lints.
lint :: proc() {
  $ echo lint
}

/// Tests.
verify :: proc() {
  $ echo test
}

work_jail :: jail {
  network []
  read_only [ "/usr" ]
}

locator :: agent(claude) { tools locate }
waiter :: agent(claude) { timeout 1s; tools hold }
refuser :: agent(claude) { tools refuse }
checker :: agent(claude) { tools lint }
"#;

#[test]
fn a_tool_proc_runs_in_the_callers_work_dir_env_and_sandbox() {
    // The tool call runs in the context of the send that made it: the run's work dir, the
    // env the code set around the send, and the sandbox it stands in, which confines the
    // agent too. The agent reaches the server through the task.
    let h = Harness::new(
        r#"jailed work_jail {
  with env.vars({ TOOL_ENV: "東京" }) {
    match ask locator("where are you?") {
      Ok(v) => $ echo #{v}
      Err(e) => fail(e.message)
    }
  }
}
$ echo after"#,
        SERVED,
    );
    let host = Arc::new(FakeToolHost::new(calling("locate", &serde_json::json!({}))));
    let seen = Arc::clone(&host);
    let worker =
        ToolCallingWorker::new(move |_| seen.wait_for(r#""id":1"#, Duration::ZERO), "here");
    assert_eq!(h.run_serving(&worker, &*host), Signal::Proceed);

    let jail = h.policy("work_jail");
    assert_eq!(h.commands.seen(), ["pwd", "echo 'here'", "echo after"]);
    assert_eq!(
        h.commands.sandbox_stacks(),
        [vec![jail.clone()], vec![jail.clone()], vec![]],
        "the tool's command stands in the jail the send stands in"
    );
    let shells = h.commands.shells();
    assert_eq!(shells.len(), 1, "{shells:?}");
    assert_eq!(shells[0].working_dir, PathBuf::from("/work"));
    assert_eq!(
        shells[0].extra_env.get("TOOL_ENV").map(String::as_str),
        Some("東京")
    );
    let task = &worker.tasks()[0];
    assert_eq!(task.sandbox.0, [jail]);
    assert_eq!(
        task.extra_env.get("TOOL_ENV").map(String::as_str),
        Some("東京")
    );
    let mount = task
        .tools
        .as_ref()
        .expect("the agent is handed its tool server");
    assert_eq!(mount.args, ["tool-proxy", "/tmp/afkd-tools-fake/s"]);
    assert!(
        task.granted_dirs
            .contains(&PathBuf::from("/tmp/afkd-tools-fake")),
        "{:?}",
        task.granted_dirs
    );
    assert_eq!(task.read_only_paths, [PathBuf::from("/usr/local/bin/afkd")]);
    // The tool call is its proc's node, under the send's.
    let (agent, ..) = h.node("locator");
    assert_eq!(h.node(&h.proc("locate")).1, Some(agent));
}

#[test]
fn the_agents_timeout_stops_its_tool_calls() {
    // The agent runs past its 1s timeout while its tool call waits an hour: the send is cut
    // short, the agent's group killed, and the tool call stopped, its group terminated,
    // before the send returns. The tool call is terminated even if it returns on the stop
    // before the send ends.
    let h = Harness::new(
        r#"match ask waiter("wait") {
  Ok(v) => $ echo #{v}
  Err(e) => $ echo #{e.message}
}"#,
        SERVED,
    );
    let host = FakeToolHost::new(calling("hold", &serde_json::json!({})));
    let trace = Arc::clone(&h.trace);
    let mut worker = ToolCallingWorker::new(
        move |_| {
            lock_events(&trace)
                .iter()
                .any(|ev| matches!(ev, TraceEvent::Opened { node, .. } if node.label == "hold()"))
        },
        "too late",
    );
    worker.hold = Duration::from_secs(3);
    let started = Instant::now();
    assert_eq!(h.run_serving(&worker, &host), Signal::Proceed);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the send ended on its deadline, not the tool's: {:?}",
        started.elapsed()
    );
    assert_eq!(h.closed("waiter").0, NodeStatus::Killed);
    assert_eq!(h.closed("hold()").0, NodeStatus::Failed);
    // Each says why it ended once, at the node it ended: the agent's deadline, the tool's wait.
    let (waiter, ..) = h.node("waiter");
    assert!(
        failures_of(&h).contains(&(Some(waiter), "timed out after 1s".to_owned())),
        "{:?}",
        failures_of(&h)
    );
    assert_eq!(h.process.killed_groups(), ["run1"]);
    assert_eq!(h.process.terminated_groups(), ["run1+1"]);
    assert_eq!(h.commands.seen(), ["echo 'timed out after 1s'"]);
}

#[test]
fn a_failing_tool_proc_leaves_the_agents_call_going() {
    // The proc's fault answers the agent's call with `isError` and its reason, and the
    // agent goes on to finish: the send is `Ok`, and the run is not failed.
    let h = Harness::new(
        r#"match ask refuser("make it pass") {
  Ok(v) => $ echo #{v}
  Err(e) => fail(e.message)
}"#,
        SERVED,
    );
    let host = Arc::new(FakeToolHost::new(calling(
        "refuse",
        &serde_json::json!({"why": "lint — 赤"}),
    )));
    let seen = Arc::clone(&host);
    let worker = ToolCallingWorker::new(
        move |_| seen.wait_for(r#""isError":true"#, Duration::ZERO),
        "fixed it anyway",
    );
    assert_eq!(h.run_serving(&worker, &*host), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'fixed it anyway'"]);
    let answers = host.answers();
    let result: serde_json::Value = answers
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON"))
        .find(|answer| answer["id"] == 1)
        .expect("the tool call's answer");
    assert_eq!(
        result["result"],
        serde_json::json!({
            "content": [{
                "type": "text",
                "text": format!("{}: no make: lint — 赤", h.at("fail(\"no make")),
            }],
            "isError": true,
        })
    );
    assert_eq!(h.closed("refuse(why=\"lint — 赤\")").0, NodeStatus::Failed);
}

/// A tool proc that builds once the `build` queue lets it, and an agent that may call it.
const QUEUED: &str = r#"
build :: queue

/// Builds once the build queue lets it.
///
/// Returns what it built.
queued :: proc() -> str {
  with queue(build) {
    $ echo building
  }
  "built"
}

builder :: agent(claude) { tools queued }
"#;

#[test]
fn a_call_waiting_in_a_queue_past_the_clients_idle_timeout_gets_progress_and_its_answer() {
    // The lane is held elsewhere for longer than the 30 minutes a CLI waits on a call it hears
    // nothing from: every `PROGRESS_EVERY` of the wait, the call tells the CLI it waits on
    // the queue, under the token the call asked for, and once the lane frees it builds and
    // is answered, after its last progress.
    let mut h = Harness::new(
        r#"match ask builder("build it") {
  Ok(v) => $ echo #{v}
  Err(e) => fail(e.message)
}"#,
        QUEUED,
    );
    let ticks = usize::try_from(Duration::from_mins(30).as_secs() / PROGRESS_EVERY.as_secs())
        .expect("a count")
        + 1;
    let trace = Arc::clone(&h.trace);
    h.clock = SteppingClock::holding(vec![Tick::Elapsed; ticks], PROGRESS_EVERY, move || {
        let events = lock_events(&trace);
        events.iter().any(|ev| match ev {
            TraceEvent::Opened { node, .. }
                if node.kind == NodeKind::QueueWait && node.label == "build" =>
            {
                !events
                    .iter()
                    .any(|ev| matches!(ev, TraceEvent::Closed { id, .. } if *id == node.id))
            }
            _ => false,
        })
    });
    let mut script = calling("queued", &serde_json::json!({}));
    script[2] = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": "queued", "arguments": {}, "_meta": {"progressToken": "bau — 日本"}},
    })
    .to_string();
    let host = Arc::new(FakeToolHost::new(script));
    let seen = Arc::clone(&host);
    let worker = ToolCallingWorker::new(move |_| seen.wait_for(r#""id":1"#, Duration::ZERO), "ok");
    let lane = h.lane("build");
    let held = lane.hold();
    let progressed = |host: &FakeToolHost| {
        host.answers()
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON"))
            .filter(|line| line["method"] == "notifications/progress")
            .collect::<Vec<_>>()
    };
    let ran = std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + GATE_BOUND;
            while progressed(&host).len() < ticks && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            drop(held);
        });
        h.run_serving(&worker, &*host)
    });
    assert_eq!(ran, Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo building", "echo 'ok'"]);

    let progress = progressed(&host);
    assert_eq!(progress.len(), ticks, "one progress a tick: {progress:#?}");
    for (sent, line) in (1..).zip(&progress) {
        assert_eq!(
            line["params"],
            serde_json::json!({
                "progressToken": "bau — 日本",
                "progress": sent,
                "message": "waits on queue build",
            }),
            "progress {sent}"
        );
    }
    let waits = h.clock.inner.waits();
    assert_eq!(waits.len(), ticks + 1, "{waits:?}");
    assert!(
        waits.iter().all(|wait| *wait == PROGRESS_EVERY),
        "{waits:?}"
    );
    assert!(
        PROGRESS_EVERY <= Duration::from_secs(60),
        "progress at least once a minute"
    );
    let answers = host.answers();
    let last_progress = answers
        .iter()
        .rposition(|line| line.contains("notifications/progress"))
        .expect("progress was sent");
    let answered = answers
        .iter()
        .position(|line| line.contains(r#""id":1"#))
        .expect("the call was answered");
    assert!(last_progress < answered, "{answers:#?}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&answers[answered]).expect("JSON")["result"],
        serde_json::json!({"content": [{"type": "text", "text": "\"built\""}], "isError": false})
    );
}

/// The line an agent's CLI sends when it gives up on its call `id`.
fn cancelling(id: u64) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {"requestId": id, "reason": "gave up — 待てない"},
    })
    .to_string()
}

/// The lines of `host`'s recording that answer request `id`.
fn answering(host: &FakeToolHost, id: u64) -> Vec<String> {
    host.answers()
        .into_iter()
        .filter(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON")["id"] == id)
        .collect()
}

#[test]
fn a_call_cancelled_while_it_waits_never_runs_its_command() {
    // The CLI gives up on a call that waits on a queue held elsewhere: it leaves the line
    // without taking a place, its command never runs, and it is not answered.
    let h = Harness::new(
        r#"match ask builder("build it") {
  Ok(v) => $ echo #{v}
  Err(e) => fail(e.message)
}"#,
        QUEUED,
    );
    let lane = h.lane("build");
    let held = lane.hold();
    let mut script = calling("queued", &serde_json::json!({}));
    script.extend(["#gate".to_owned(), cancelling(1)]);
    let waiting = Arc::clone(&lane);
    let host = FakeToolHost::new(script).with_gate(move || waiting.waiting() == 1);
    let trace = Arc::clone(&h.trace);
    let worker = ToolCallingWorker::new(
        move |_| {
            let events = lock_events(&trace);
            events.iter().any(|ev| match ev {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::QueueWait => events
                    .iter()
                    .any(|ev| matches!(ev, TraceEvent::Closed { id, .. } if *id == node.id)),
                _ => false,
            })
        },
        "gave up",
    );
    assert_eq!(h.run_serving(&worker, &host), Signal::Proceed);

    assert_eq!(h.commands.seen(), ["echo 'gave up'"], "no build ran");
    assert_eq!(answering(&host, 1), Vec::<String>::new(), "no answer");
    assert_eq!(h.closed("build").0, NodeStatus::Killed, "the wait was left");
    assert_eq!(h.closed("queued()").0, NodeStatus::Failed);
    assert_eq!(
        (lane.held(), lane.waiting()),
        (1, 0),
        "only the test's own place"
    );
    assert_eq!(h.process.terminated_groups(), ["run1+1"]);
    drop(held);
}

#[test]
fn a_call_cancelled_while_it_runs_is_terminated_and_unanswered() {
    // The CLI gives up on a call that sleeps an hour: its processes are terminated once, by
    // the cancel and not again by the agent's end, it is not answered, and a call after it
    // on the same connection runs and is answered.
    let h = Harness::new(
        r#"match ask holder("wait") {
  Ok(v) => $ echo #{v}
  Err(e) => fail(e.message)
}"#,
        &format!("{SERVED}\nholder :: agent(claude) {{ tools hold, locate }}\n"),
    );
    let mut script = calling("hold", &serde_json::json!({}));
    script.extend([
        "#gate".to_owned(),
        cancelling(1),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "locate", "arguments": {}},
        })
        .to_string(),
    ]);
    let trace = Arc::clone(&h.trace);
    let host = Arc::new(FakeToolHost::new(script).with_gate(move || {
        lock_events(&trace)
            .iter()
            .any(|ev| matches!(ev, TraceEvent::Opened { node, .. } if node.kind == NodeKind::Sleep))
    }));
    let seen = Arc::clone(&host);
    let worker = ToolCallingWorker::new(move |_| seen.wait_for(r#""id":2"#, Duration::ZERO), "ok");
    assert_eq!(h.run_serving(&worker, &*host), Signal::Proceed);

    assert_eq!(h.process.terminated_groups(), ["run1+1"]);
    assert_eq!(answering(&host, 1), Vec::<String>::new(), "no answer");
    assert_eq!(answering(&host, 2).len(), 1, "{:#?}", host.answers());
    assert_eq!(h.closed("hold()").0, NodeStatus::Failed);
    assert_eq!(h.closed("locate()").0, NodeStatus::Ok);
    assert_eq!(h.commands.seen(), ["pwd", "echo 'ok'"]);
    assert!(
        !host
            .answers()
            .iter()
            .any(|line| line.contains("notifications/progress")),
        "{:#?}",
        host.answers()
    );
}

#[test]
fn a_calls_tools_replace_the_agents() {
    // A call's `~tools` stand in for the agent's in that call alone, and `tools=[ ]` takes
    // them away: no server is opened for it.
    let h = Harness::new(
        r#"_ = ask checker("one", tools=[ verify ])
_ = ask checker("two")
_ = ask checker("three", tools=[ ])"#,
        SERVED,
    );
    let host = Arc::new(FakeToolHost::new([
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#,
        r#"{"jsonrpc":"2.0","id":"list","method":"tools/list"}"#,
    ]));
    let seen = Arc::clone(&host);
    let worker = ToolCallingWorker::new(
        move |served| {
            seen.answers()
                .iter()
                .filter(|line| line.contains(r#""id":"list""#))
                .count()
                >= served
        },
        "done",
    );
    assert_eq!(h.run_serving(&worker, &*host), Signal::Proceed);
    assert_eq!(host.opens(), 2);
    let listed: Vec<Vec<String>> = host
        .answers()
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON"))
        .filter(|answer| answer["id"] == "list")
        .map(|answer| {
            answer["result"]["tools"]
                .as_array()
                .expect("a list of tools")
                .iter()
                .map(|tool| tool["name"].as_str().expect("a name").to_owned())
                .collect()
        })
        .collect();
    assert_eq!(listed, [vec!["verify".to_owned()], vec!["lint".to_owned()]]);
    let tasks = worker.tasks();
    assert_eq!(
        tasks
            .iter()
            .map(|task| task.tools.is_some())
            .collect::<Vec<_>>(),
        [true, true, false]
    );
}

/// A project's own tools: a described proc, and an `fn.partial` of another that sets the
/// jobs, held in a struct's field; and the agent a proc sends to.
const PROJECT_TOOLS: &str = r#"
Project :: struct { name: str, tools: list[proc(target: str) -> str] }

/// Lints a target — 目標.
///
/// Parameters:
///   target : What to lint — 目標.
///
/// Returns what it found.
lint :: proc(target: str) -> str {
  "linted #{target}"
}

/// Builds a target.
///
/// Parameters:
///   target : What to build.
///   jobs   : How many jobs to run at once.
///
/// Returns what it built.
build :: proc(target: str, jobs: int) -> str {
  "built #{target} with #{int.to_str(jobs)}"
}

kit :: agent(claude) { model "haiku" }

picked :: proc() -> list[proc(target: str) -> str] {
  [ fn.partial(build, jobs=3) ]
}

implement :: proc(project: Project, step: proc(target: str) -> str) {
  _ = ask kit("From a field.", tools=project.tools)
  mut xs := [ lint ]
  list.push(mut xs, fn.partial(build, jobs=2))
  _ = ask kit("From a local.", tools=xs)
  _ = ask kit("From a parameter.", tools=[ step ])
  _ = ask kit("From a call.", tools=picked())
}
"#;

#[test]
fn an_agents_tools_are_any_list_of_procs() {
    // A project's own tools, read off a field, then a local list grown as the run goes, a
    // parameter and a call's result: each send hands the agent each proc as the tool its
    // declaration describes, an `fn.partial`'s bound parameter hidden, and a call of the
    // partial runs its proc with the value bound.
    let h = Harness::new(
        "implement(Project{ name: \"demo — デモ\", tools: [ lint, fn.partial(build, jobs=4) ] }, fn.partial(build, jobs=1))",
        PROJECT_TOOLS,
    );
    let host = Arc::new(FakeToolHost::new([
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","id":"list","method":"tools/list"}"#.to_owned(),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "build", "arguments": {"target": "t — 目"}},
        })
        .to_string(),
    ]));
    let seen = Arc::clone(&host);
    let worker = ToolCallingWorker::new(
        move |served| {
            seen.answers()
                .iter()
                .filter(|line| line.contains(r#""id":1"#))
                .count()
                >= served
        },
        "done",
    );
    assert_eq!(h.run_serving(&worker, &*host), Signal::Proceed);
    assert_eq!(host.opens(), 4);

    let answers: Vec<serde_json::Value> = host
        .answers()
        .iter()
        .map(|line| serde_json::from_str(line).expect("JSON"))
        .collect();
    let listed: Vec<&serde_json::Value> = answers
        .iter()
        .filter(|answer| answer["id"] == "list")
        .map(|answer| &answer["result"]["tools"])
        .collect();
    let lint = serde_json::json!({
        "name": "lint",
        "description": "Lints a target — 目標.\n\nReturns what it found.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "target": {"type": "string", "description": "What to lint — 目標."},
            },
            "required": ["target"],
            "additionalProperties": false,
        },
    });
    let build = serde_json::json!({
        "name": "build",
        "description": "Builds a target.\n\nReturns what it built.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "target": {"type": "string", "description": "What to build."},
            },
            "required": ["target"],
            "additionalProperties": false,
        },
    });
    assert_eq!(
        listed,
        [
            &serde_json::json!([lint, build]),
            &serde_json::json!([lint, build]),
            &serde_json::json!([build]),
            &serde_json::json!([build]),
        ],
        "a field, a local grown as the run goes, a parameter and a call's result"
    );
    let called: Vec<&str> = answers
        .iter()
        .filter(|answer| answer["id"] == 1)
        .map(|answer| {
            answer["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
        })
        .collect();
    assert_eq!(
        called,
        [
            r#""built t — 目 with 4""#,
            r#""built t — 目 with 2""#,
            r#""built t — 目 with 1""#,
            r#""built t — 目 with 3""#,
        ],
        "each call of the partial runs build with the jobs it bound"
    );
}

#[test]
fn a_tool_the_run_finds_wanting_fails_the_call() {
    // A proc in a list the load could not look into is looked into as the send is made, and
    // one that is no tool fails the call with the words the load has for it: a proc with no
    // description, a proc that takes type parameters, a std function, a composed proc, and
    // two procs of one name.
    let send = |prompt: &str, kind: &str| {
        format!(
            "\nkit :: agent(claude) {{ model \"haiku\" }}\n\ntry :: proc(tools: list[{kind}]) {{\n  _ = ask kit(\"{prompt}\", tools=tools)\n}}\n"
        )
    };
    let procs = r#"
undescribed :: proc() { }

id[T] :: proc(x: T) -> T {
  x
}

title :: proc(n: int) -> str {
  "n=#{int.to_str(n)}"
}

size :: proc(text: str) -> int {
  len(text)
}

/// Scales a number.
///
/// Parameters:
///   by : The factor.
///   n  : The number.
///
/// Returns the number, scaled.
scale :: proc(by: int, n: int) -> int {
  by * n
}
"#;
    for (call, kind, prompt, message) in [
        (
            "try([ undescribed ])",
            "proc()",
            "Undescribed.",
            "tool undescribed has no /// description",
        ),
        (
            "try([ id ])",
            "proc(x: str) -> str",
            "Generic.",
            "a tool's proc takes no type parameters, and id has T",
        ),
        (
            "try([ int.to_str ])",
            "proc(n: int) -> str",
            "Std.",
            "tools takes procs, and int.to_str is a std function",
        ),
        (
            "try([ fn.compose(title, size) ])",
            "proc(x: int) -> int",
            "Composed.",
            "tools takes procs by name, and fn.compose(title, size) is a proc(x: int) -> int value",
        ),
        (
            "try([ fn.partial(scale, by=2), fn.partial(scale, by=3) ])",
            "proc(n: int) -> int",
            "Twice.",
            "tools holds two tools named scale",
        ),
    ] {
        let h = Harness::new(call, &(procs.to_owned() + &send(prompt, kind)));
        assert_eq!(
            h.run(),
            h.fault(&format!("kit(\"{prompt}\""), message),
            "{call}"
        );
    }
}

#[test]
fn a_send_whose_tools_cannot_be_served_answers_why() {
    // A process that serves no tools runs no agent that has some: the send is `Err`.
    let h = Harness::new(
        r#"match ask checker("one") {
  Ok(v) => $ echo #{v}
  Err(e) => $ echo #{e.message}
}"#,
        SERVED,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'cannot serve its tools: this process serves no tools'"]
    );
    assert!(h.worker.tasks().is_empty(), "the agent never ran");
}

/// The events `trace` recorded so far.
fn lock_events(trace: &RecordingTrace) -> MutexGuard<'_, Vec<TraceEvent>> {
    trace.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the checker keeps out of every program, built or run by hand: each row ends in
/// one located fault rather than a panic or a silent proceed. A value called that is not
/// a proc; a scope value (`git.worktree`) outside `with`; a std call the interpreter does
/// not run, which cites the reference's section of its package; an error passed to a plugin
/// action (the error `move_to` returns when refused, passed to `comment`); a proc's code
/// with parameters run as a slot body; and a hook read past what its run passed (only a
/// trigger bug gets there: every trigger stamps what its kind names).
#[test]
fn what_no_checked_program_reaches_faults_instead_of_panicking() {
    let hooks = kanban(
        "import \"std:bool\"\nimport \"@test/kanban\"",
        "  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {\n    $ echo first #{run.id}\n    $ echo #{bool.to_str(outcome.error == nil)}\n  }",
    );
    let daemon = format!("{hooks}\ntidy :: proc(dir: str) {{\n  $ echo #{{dir}}\n}}\n");
    let h = Harness::files(&[("daemon.afk", &daemon)]);
    let plugin = RecordingActions::refusing("move_to", "the board is held — 保持中");
    let mut ctx = h.ctx();
    ctx.actions = ActionHandle::new(Arc::<RecordingActions>::clone(&plugin));
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let call = |callee, args| ir::Expr::Call { callee, args };
    let plugin_action = |action: &str| Callee::Plugin {
        install: "@test/kanban".into(),
        action: action.into(),
    };
    let rows = [
        (
            call(
                Callee::Value(Box::new(ir::Expr::Value(Value::Int(3)))),
                Vec::new(),
            ),
            "an int is not callable",
        ),
        (
            call(
                Callee::Std {
                    ns: Some("git"),
                    name: "worktree",
                },
                Vec::new(),
            ),
            "an afkd.Scope is only valid directly after with (reference §4.12)",
        ),
        (
            call(
                Callee::Std {
                    ns: Some("fs"),
                    name: "unknown",
                },
                Vec::new(),
            ),
            "`fs.unknown` cannot run yet (reference §14.3)",
        ),
        (
            call(
                plugin_action("comment"),
                vec![ir::Arg {
                    name: None,
                    mutable: false,
                    value: call(plugin_action("move_to"), Vec::new()),
                }],
            ),
            "@test/kanban.comment: an Err result is not a value a plugin takes",
        ),
    ];
    for (expr, reason) in rows {
        let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
        assert_eq!(
            evaluator.eval(&mut frame, &expr, &ctx),
            Err(Fault {
                reason: format!("daemon.afk:3: {reason}"),
                traced: false,
                ends_quietly: false,
                unwinds: None,
                stopped_waiting: false,
            })
        );
    }
    let calls: Vec<String> = plugin.calls().into_iter().map(|c| c.1).collect();
    assert_eq!(calls, ["move_to"], "the error never reached the plugin");

    let tidy = h
        .config
        .workflows
        .iter()
        .find(|w| w.name == "tidy")
        .unwrap();
    assert_eq!(
        h.run_body(
            &h.commands,
            &Body::new(Some(Arc::clone(&tidy.code))),
            &h.ctx()
        ),
        h.fault("tidy ::", "a proc takes parameters: call it from code")
    );
    assert_eq!(h.commands.seen(), [] as [String; 0]);
    // No item stamped: the outcome sits where the card belongs, so `outcome` is past the
    // end of what was passed. The statement before it runs.
    let post_run = PostRun {
        ok: true,
        duration: Duration::ZERO,
        error: String::new(),
    };
    assert_eq!(
        h.run_hook("on_done", &h.ctx().with_post_run(post_run)),
        h.fault(
            "$ echo #{bool.to_str(outcome.error == nil)}",
            "slot parameter outcome is not passed to this run"
        )
    );
    assert_eq!(h.commands.seen(), ["echo first 'run1'"]);
}

/// A match arm's name is bound in that arm alone: read after the match, it is an unknown
/// local. A value no arm takes faults, located, rather than running none. No checked
/// program reaches either, so the statements are built by hand.
#[test]
fn a_match_binds_its_arms_name_in_that_arm_alone() {
    let h = Harness::new("$ echo 日本", "");
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let stmt = |kind| ir::Stmt { kind, line: 3 };
    let echo = |name: &str| {
        stmt(ir::StmtKind::Shell(ir::ShellLine::new(vec![
            ir::ShellPart::Text("echo ".into()),
            ir::ShellPart::Interp {
                value: ir::Expr::Local(name.into()),
                quote: ir::Quote::Bare,
            },
        ])))
    };
    let arm = |pattern, stmts| ir::MatchArm {
        pattern,
        guard: None,
        body: ir::Block { stmts },
    };
    let lane = ir::Expr::Ok(Box::new(ir::Expr::Value(Value::Str(
        "lane 1 — 日本".into(),
    ))));
    let fault = |reason: &str| Fault {
        reason: format!("daemon.afk:3: {reason}"),
        traced: false,
        ends_quietly: false,
        unwinds: None,
        stopped_waiting: false,
    };
    let bound_then_read = vec![
        stmt(ir::StmtKind::Match {
            value: lane,
            arms: vec![
                arm(
                    ir::Pattern::Err(ir::Place::Bind("e".into())),
                    vec![echo("e")],
                ),
                arm(
                    ir::Pattern::Ok(ir::Place::Bind("v".into())),
                    vec![echo("v")],
                ),
            ],
        }),
        echo("v"),
    ];
    let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
    let ran = evaluator.stmts(&mut frame, &bound_then_read, &ctx);
    assert_eq!(ran.err(), Some(fault("unknown local v")));
    assert_eq!(h.commands.seen(), ["echo 'lane 1 — 日本'"]);

    let untaken = vec![stmt(ir::StmtKind::Match {
        value: ir::Expr::Value(Value::Int(3)),
        arms: vec![arm(
            ir::Pattern::Member {
                name: "low".into(),
                places: Vec::new(),
            },
            vec![echo("x")],
        )],
    })];
    let ran = evaluator.stmts(&mut frame, &untaken, &ctx);
    assert_eq!(ran.err(), Some(fault("no arm of the match takes an int")));
    assert_eq!(h.commands.seen().len(), 1, "no arm ran");
}

/// A literal place takes only a value equal to it: `Ok([ ])` runs for an empty list and a
/// later `Ok(w)` for any other, an enum's `Failed(_, 1)` for the code 1 alone.
#[test]
fn a_literal_place_takes_only_the_value_equal_to_it() {
    let h = Harness::new("$ echo 日本", "");
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let stmt = |kind| ir::Stmt { kind, line: 3 };
    let said = |text: &str| {
        stmt(ir::StmtKind::Shell(ir::ShellLine::new(vec![
            ir::ShellPart::Text(format!("echo {text}")),
        ])))
    };
    let arm = |pattern, stmts| ir::MatchArm {
        pattern,
        guard: None,
        body: ir::Block { stmts },
    };
    let ok = |items: Vec<Value>| ir::Expr::Ok(Box::new(ir::Expr::Value(Value::List(items))));
    let on_list = |items| {
        stmt(ir::StmtKind::Match {
            value: ok(items),
            arms: vec![
                arm(
                    ir::Pattern::Ok(ir::Place::Literal(Value::List(Vec::new()))),
                    vec![said("empty")],
                ),
                arm(
                    ir::Pattern::Ok(ir::Place::Bind("w".into())),
                    vec![said("some")],
                ),
                arm(ir::Pattern::Err(ir::Place::Skip), vec![said("err")]),
            ],
        })
    };
    let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
    let ran = evaluator.stmts(
        &mut frame,
        &[
            on_list(Vec::new()),
            on_list(vec![Value::Str("クリップ".into())]),
        ],
        &ctx,
    );
    assert!(ran.is_ok(), "{:?}", ran.err());
    assert_eq!(h.commands.seen(), ["echo empty", "echo some"]);

    let failed = |code: i64| {
        ir::Expr::Value(Value::Member {
            name: "Failed".into(),
            values: vec![Value::Str("赤".into()), Value::Int(code)],
        })
    };
    let on_failed = |code| {
        stmt(ir::StmtKind::Match {
            value: failed(code),
            arms: vec![
                arm(
                    ir::Pattern::Member {
                        name: "Failed".into(),
                        places: vec![ir::Place::Skip, ir::Place::Literal(Value::Int(1))],
                    },
                    vec![said("one")],
                ),
                arm(
                    ir::Pattern::Member {
                        name: "Failed".into(),
                        places: vec![
                            ir::Place::Bind("why".into()),
                            ir::Place::Bind("code".into()),
                        ],
                    },
                    vec![said("other")],
                ),
            ],
        })
    };
    let ran = evaluator.stmts(&mut frame, &[on_failed(1), on_failed(2)], &ctx);
    assert!(ran.is_ok(), "{:?}", ran.err());
    assert_eq!(
        h.commands.seen()[2..],
        ["echo one", "echo other"],
        "{:?}",
        h.commands.seen()
    );
}

/// A name that binds the whole value takes any value, an error result and an enum's member
/// alike, and hands it on as it is; the arm may assign it.
#[test]
fn a_name_binds_the_whole_value_and_the_arm_may_change_it() {
    let h = Harness::new("$ echo 日本", "");
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let stmt = |kind| ir::Stmt { kind, line: 3 };
    let echo = |name: &str| {
        stmt(ir::StmtKind::Shell(ir::ShellLine::new(vec![
            ir::ShellPart::Text("echo ".into()),
            ir::ShellPart::Interp {
                value: ir::Expr::Local(name.into()),
                quote: ir::Quote::Bare,
            },
        ])))
    };
    let arm = |pattern, stmts| ir::MatchArm {
        pattern,
        guard: None,
        body: ir::Block { stmts },
    };
    let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);

    // An error result no arm above names reaches `e` unchanged, and `e` is the result.
    let failed = ir::Expr::Err(Box::new(ir::Expr::Value(Value::Str("赤 failed".into()))));
    let on_result = stmt(ir::StmtKind::Match {
        value: failed,
        arms: vec![
            arm(
                ir::Pattern::Ok(ir::Place::Bind("v".into())),
                vec![echo("v")],
            ),
            arm(
                ir::Pattern::Bind("e".into()),
                vec![stmt(ir::StmtKind::Return(vec![ir::Expr::Local(
                    "e".into(),
                )]))],
            ),
        ],
    });
    let ran = evaluator.stmts(&mut frame, &[on_result], &ctx);
    assert_eq!(
        ran.ok(),
        Some(super::Ctl::Return(Some(Val::Err(Box::new(Val::Str(
            "赤 failed".into()
        ))))))
    );
    assert!(h.commands.seen().is_empty(), "the Ok arm did not run");

    // An enum's member the arms above do not name is bound whole, and read in the arm.
    let on_member = stmt(ir::StmtKind::Match {
        value: ir::Expr::Value(Value::Str("High".into())),
        arms: vec![
            arm(
                ir::Pattern::Member {
                    name: "Low".into(),
                    places: Vec::new(),
                },
                vec![echo("never")],
            ),
            arm(ir::Pattern::Bind("other".into()), vec![echo("other")]),
        ],
    });
    let ran = evaluator.stmts(&mut frame, &[on_member], &ctx);
    assert!(ran.is_ok(), "{:?}", ran.err());
    assert_eq!(h.commands.seen(), ["echo 'High'"]);

    // A name the arm changes: the assignment reaches the arm's local, and no other.
    let assign = stmt(ir::StmtKind::Assign {
        target: ir::Expr::Local("other".into()),
        value: ir::Expr::Value(Value::Str("Low".into())),
        secret: false,
    });
    let on_change = stmt(ir::StmtKind::Match {
        value: ir::Expr::Value(Value::Str("High".into())),
        arms: vec![arm(
            ir::Pattern::Bind("other".into()),
            vec![assign, echo("other")],
        )],
    });
    let ran = evaluator.stmts(&mut frame, &[on_change, echo("other")], &ctx);
    assert_eq!(
        ran.err(),
        Some(Fault {
            reason: "daemon.afk:3: unknown local other".into(),
            traced: false,
            ends_quietly: false,
            unwinds: None,
            stopped_waiting: false,
        })
    );
    assert_eq!(h.commands.seen(), ["echo 'High'", "echo 'Low'"]);
}

/// A guard that does not hold hands the value on to the next arm, even of the same member,
/// and sees what its pattern binds. A guard is evaluated only for a value its pattern
/// takes, so one that would fault on an `Err` arm is never run for an `Ok`; a guard that
/// faults leaves no scope behind.
#[test]
fn a_false_guard_falls_through_to_the_next_arm() {
    let h = Harness::new("$ echo 日本", "");
    let interp = h.interp(&h.commands);
    let evaluator = Evaluator {
        seams: &interp,
        usage: Mutex::default(),
        deferred: Mutex::default(),
        sessions: Mutex::default(),
        spent: Mutex::default(),
    };
    let ctx = h.ctx();
    let stmt = |kind| ir::Stmt { kind, line: 3 };
    let said = |text: &str| {
        stmt(ir::StmtKind::Shell(ir::ShellLine::new(vec![
            ir::ShellPart::Text(format!("echo {text}")),
        ])))
    };
    let guarded = |pattern, guard, stmts| ir::MatchArm {
        pattern,
        guard: Some(guard),
        body: ir::Block { stmts },
    };
    let plain = |pattern, stmts| ir::MatchArm {
        pattern,
        guard: None,
        body: ir::Block { stmts },
    };
    let on = |value, arms| stmt(ir::StmtKind::Match { value, arms });
    // The guard reads `v`, which the pattern bound; it is the bool the result carries.
    let arms = || {
        vec![
            guarded(
                ir::Pattern::Ok(ir::Place::Bind("v".into())),
                ir::Expr::Local("v".into()),
                vec![said("taken")],
            ),
            plain(ir::Pattern::Ok(ir::Place::Skip), vec![said("fell")]),
            // An int is no condition, so this guard would fault if it ever ran.
            guarded(
                ir::Pattern::Err(ir::Place::Skip),
                ir::Expr::Value(Value::Int(1)),
                vec![said("never")],
            ),
        ]
    };
    let mut frame = Frame::new(PathBuf::from("daemon.afk"), 3);
    let ok = |holds| ir::Expr::Ok(Box::new(ir::Expr::Value(Value::Bool(holds))));
    let ran = evaluator.stmts(
        &mut frame,
        &[on(ok(true), arms()), on(ok(false), arms())],
        &ctx,
    );
    assert!(ran.is_ok(), "{:?}", ran.err());
    assert_eq!(h.commands.seen(), ["echo taken", "echo fell"]);

    // A false guard on an `Err` arm moves on to the next arm of the member.
    let on_err = on(
        ir::Expr::Err(Box::new(ir::Expr::Value(Value::Str("赤".into())))),
        vec![
            guarded(
                ir::Pattern::Err(ir::Place::Skip),
                ir::Expr::Value(Value::Bool(false)),
                vec![said("guarded")],
            ),
            plain(ir::Pattern::Err(ir::Place::Skip), vec![said("plain")]),
        ],
    );
    let ran = evaluator.stmts(&mut frame, &[on_err], &ctx);
    assert!(ran.is_ok(), "{:?}", ran.err());
    assert_eq!(h.commands.seen()[2..], ["echo plain"]);

    // A guard that faults ends the run, with its arm's scope popped.
    let faulty = on(
        ok(true),
        vec![guarded(
            ir::Pattern::Ok(ir::Place::Bind("v".into())),
            ir::Expr::Value(Value::Int(1)),
            vec![said("never")],
        )],
    );
    let ran = evaluator.stmts(&mut frame, &[faulty], &ctx);
    assert_eq!(
        ran.err().map(|fault| fault.reason),
        Some("daemon.afk:3: a condition must be a bool, not an int".to_owned())
    );
    let read = stmt(ir::StmtKind::Shell(ir::ShellLine::new(vec![
        ir::ShellPart::Interp {
            value: ir::Expr::Local("v".into()),
            quote: ir::Quote::Bare,
        },
    ])));
    let ran = evaluator.stmts(&mut frame, &[read], &ctx);
    assert_eq!(
        ran.err().map(|fault| fault.reason),
        Some("daemon.afk:3: unknown local v".to_owned())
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
        error: None,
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
fn a_dollar_line_failure_the_adapter_explains_says_it_as_the_adapter_does() {
    // A spawn that failed, a signal and a memory kill have more to say than the status: the
    // adapter's account is the `Failed` text and the fault's, not `exit status 127`.
    for (status, why) in [
        (
            CommandStatus::code(127),
            "could not start the shell: no such file",
        ),
        (CommandStatus::signalled(), "killed by SIGTERM"),
    ] {
        let h = Harness::new("$ build 日本\n$ echo never", "");
        h.commands.push_outcome(CommandOutcome {
            status,
            error: Some(why.to_owned()),
            ..CommandOutcome::ok()
        });
        assert_eq!(
            h.run(),
            h.fault("$ build", &format!("command failed: build 日本 ({why})"))
        );
        assert_eq!(failures_of(&h), [(Some(1), why.to_owned())], "{why}");
        assert_eq!(h.commands.seen(), ["build 日本"]);
    }
}

#[test]
fn a_timed_out_dollar_statement_fails_naming_the_timeout() {
    // Name the timeout, not a signal: the line's own bound stopped it (§7.11).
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

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.inner.print(stream, text, ctx)
    }
}

#[test]
fn a_stop_ends_the_code_before_the_next_statement() {
    // Stopped before the run: not even the first statement runs.
    let h = Harness::new("$ echo a", "");
    let ctx = h.ctx();
    ctx.stop.stop();
    assert_eq!(h.run_over(&h.commands, &ctx), h.fault("echo a", "stopped"));
    assert_eq!(h.commands.seen(), [] as [String; 0]);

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

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.inner.print(stream, text, ctx)
    }
}

#[test]
fn a_wound_down_run_runs_to_its_end() {
    // A drain or a service stop only winds the stop down: the run in flight runs to its
    // end, every statement of it, where an abandon would cut it before the first. A
    // wound-down run is not cancelled, so `parallel` still launches every branch, one at
    // a time under `max=1`, and the statement passes.
    let h = Harness::new(
        "n := 2\nif n > 1 {\n  $ echo #{\"review the ünï 日本 diff\"}\n}\nfor i in 0..<n {\n  $ echo #{int.to_str(i)}\n}\nparallel(max=1) {\n  $ echo a\n  $ echo \"b ünï\"\n  $ echo c\n}\n$ echo done",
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
            "echo a",
            "echo \"b ünï\"",
            "echo c",
            "echo done"
        ]
    );
    assert_eq!(h.closed("parallel(max=1)").0, NodeStatus::Ok);

    // A drain landing mid-run wakes an interruptible `time.sleep` at once,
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
fn afkd_is_stopping_reads_whether_a_drain_has_wound_the_run_down() {
    // Read before the first command winds the run down, and after it.
    let h = Harness::new(
        "$ echo 日本 #{bool.to_str(afkd.is_stopping())}\n$ echo \"ünï ✓\" #{bool.to_str(afkd.is_stopping())}",
        "",
    );
    let stop = StopToken::new();
    let commands = WindsDownOnRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    assert_eq!(
        h.run_over(&commands, &h.ctx().with_stop(stop)),
        Signal::Proceed
    );
    assert_eq!(
        commands.inner.seen(),
        ["echo 日本 'false'", "echo \"ünï ✓\" 'true'"]
    );

    // A `parallel` branch runs under a child of the run's token, born wound down under a
    // wound-down run.
    let h = Harness::new(
        "parallel(max=1) {\n  $ echo a #{bool.to_str(afkd.is_stopping())}\n  $ echo b #{bool.to_str(afkd.is_stopping())}\n}",
        "",
    );
    let ctx = h.ctx();
    ctx.stop.wind_down();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo a 'true'", "echo b 'true'"]);

    // A tracker's hook runs under a live token of its own, which the drain of the run it
    // brackets never reaches; and a run no stop drains reads false.
    let h = Harness::new("$ echo #{bool.to_str(afkd.is_stopping())}", "");
    let drained = h.ctx();
    drained.stop.wind_down();
    for ctx in [drained.with_live_stop(), h.ctx()] {
        assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    }
    assert_eq!(h.commands.seen(), ["echo 'false'", "echo 'false'"]);
}

#[test]
fn a_polling_loop_that_checks_is_stopping_ends_when_a_drain_wakes_its_sleep() {
    // The guide's idiom: the check at the top of each try ends the loop once the drain has
    // woken the sleep, where without it the four tries left would run back to back.
    let h = Harness::new(
        "for i in 0..<5 {\n  if afkd.is_stopping() {\n    $ echo stopping at #{int.to_str(i)}\n    break\n  }\n  $ echo poll #{int.to_str(i)}\n  time.sleep(1h)\n}",
        "",
    );
    let stop = StopToken::new();
    let commands = WindsDownOnRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    assert_eq!(
        h.run_over(&commands, &h.ctx().with_stop(stop)),
        Signal::Proceed
    );
    assert_eq!(
        commands.inner.seen(),
        ["echo poll '0'", "echo stopping at '1'"]
    );
    // The clock's script is empty, so the one sleep returned only because the drain woke it.
    assert_eq!(h.clock.inner.waits(), [Duration::from_secs(3600)]);
}

// --- §15 `with` ------------------------------------------------------------------------

/// The scope kinds a `with` block opens, each torn down in its own code (`worktree_scope`,
/// `in_plugin_scope`, the lane guard `in_queue` holds) after `with_` handles the ways out once
/// for all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScopeKind {
    Worktree,
    Lock,
    Queue,
}

impl ScopeKind {
    fn text(self) -> &'static str {
        match self {
            Self::Worktree => "git.worktree(\"origin/master\")",
            Self::Lock => "kanban.lock(card)",
            Self::Queue => "queue(heavy)",
        }
    }
}

/// One way out of a `with` block: `site`'s `on_run` and what sits beside it, both with
/// `SCOPE` standing for the scope the row opens; how its commands are scripted; whether
/// the first command stops the run; and how the run ends.
struct WayOut {
    body: &'static str,
    rest: &'static str,
    script: fn(&MockCommands),
    stops: bool,
    signal: fn(&Harness) -> Signal,
}

/// Every (scope kind) × (way out of its block): the block's end, `return` from a proc,
/// `break`, `continue`, `fail`, `?? fail`, a failing `$` line, a timed-out `sh` read and failed, a
/// plugin action the plugin refuses, and a stop mid-block. Each sets up once, tears down
/// once, runs nothing after the way out, and a worktree's and a lane's node close as the run
/// ended; a lane's place is given back, so the lane is free after every way out. A setup
/// that is refused fails at the `with`, runs nothing inside it, and tears down nothing it
/// never set up.
#[test]
fn every_scope_tears_down_however_its_block_ends() {
    let ways = [
        WayOut {
            body: "with SCOPE {\n  $ echo in\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "tidy(card)\n$ echo after",
            rest: "tidy :: proc(card: kanban.Card) {\n  with SCOPE {\n    return\n    $ echo never\n  }\n}\n",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "for _ in [ 1, 2 ] {\n  with SCOPE {\n    break\n    $ echo never\n  }\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "for _ in [ 1 ] {\n  with SCOPE {\n    continue\n    $ echo never\n  }\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "for _ in [ 1 ] {\n  n := with SCOPE {\n    if len(\"日本\") > 0 { continue } else { 1 }\n  }\n  $ echo never #{int.to_str(n)}\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "word := with SCOPE {\n  $ echo in\n  \"日本\"\n}\n$ echo after #{word}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "tidy(card)\n$ echo after",
            rest: "tidy :: proc(card: kanban.Card) {\n  word := with SCOPE {\n    if len(\"日本\") > 0 { return }\n    \"日本\"\n  }\n  $ echo never #{word}\n}\n",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "tidy(card)\n$ echo after",
            rest: "tidy :: proc(card: kanban.Card) {\n  word := with SCOPE {\n    if len(\"日本\") > 0 { return } else { \"日本\" }\n  }\n  $ echo never #{word}\n}\n",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "for _ in [ 1, 2 ] {\n  n := with SCOPE {\n    if len(\"日本\") > 0 { break } else { 1 }\n  }\n  $ echo never #{int.to_str(n)}\n}\n$ echo after",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |_| Signal::Proceed,
        },
        WayOut {
            body: "with SCOPE {\n  fail(\"no — 失敗\")\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("fail(", "no — 失敗"),
        },
        WayOut {
            body: "m := { \"web-ui\": \"日本\" }\nwith SCOPE {\n  branch := m[\"api-v2\"] ?? fail(\"no api\")\n  $ echo #{branch}\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("branch :=", "no api"),
        },
        WayOut {
            body: "with SCOPE {\n  $ false\n  $ echo never\n}",
            rest: "",
            script: |commands| commands.push(CommandStatus::code(1)),
            stops: false,
            signal: |h| h.fault("$ false", "command failed: false (exit status 1)"),
        },
        WayOut {
            body: "with SCOPE {\n  match sh(\"cargo test\", timeout=1s) {\n    Ok(_) => { }\n    Err(r) => fail(r.message)\n  }\n  $ echo never\n}",
            rest: "",
            script: |commands| {
                commands.push_shell(ShellOutcome {
                    end: ShellEnd::TimedOut,
                    ..ShellOutcome::ok()
                });
            },
            stops: false,
            signal: |h| h.fault("Err(r) => fail(r.message)", "timed out after 1s"),
        },
        WayOut {
            body: "with SCOPE {\n  _ = kanban.frobnicate()\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: false,
            signal: |h| h.fault("kanban.frobnicate", "@test/kanban has no action frobnicate"),
        },
        WayOut {
            body: "with SCOPE {\n  $ halt\n  $ echo never\n}",
            rest: "",
            script: |_| {},
            stops: true,
            signal: |h| h.fault("echo never", "stopped"),
        },
    ];
    for kind in [ScopeKind::Worktree, ScopeKind::Lock, ScopeKind::Queue] {
        for way in &ways {
            let h = Harness::files(&[(
                "daemon.afk",
                &scoped_run(
                    &way.body.replace("SCOPE", kind.text()),
                    &way.rest.replace("SCOPE", kind.text()),
                ),
            )]);
            let plugin = Arc::new(RecordingActions::default());
            let stop = StopToken::new();
            let stopping = StopsOnFirstRun {
                stop: stop.clone(),
                inner: MockCommands::new(),
            };
            let commands = if way.stops {
                &stopping.inner
            } else {
                &h.commands
            };
            (way.script)(commands);
            let signal = if way.stops {
                h.run_over(&stopping, &h.carded(&plugin).with_stop(stop))
            } else {
                h.run_over(&h.commands, &h.carded(&plugin))
            };
            let label = format!("{kind:?}: {}", way.body);
            let expected = (way.signal)(&h);
            let status = match expected {
                Signal::Proceed => NodeStatus::Ok,
                _ => NodeStatus::Failed,
            };
            assert_eq!(signal, expected, "{label}");
            assert_eq!(
                h.scopes(kind, &plugin),
                (1, 1),
                "{label}: setups, teardowns"
            );
            assert!(
                !commands.seen().iter().any(|cmd| cmd.contains("never")),
                "{label}"
            );
            match kind {
                ScopeKind::Worktree => {
                    let node = "git.worktree(\"origin/master\")";
                    assert_eq!(h.closed(node).0, status, "{label}");
                    assert_eq!(h.node(node).2, NodeKind::Worktree);
                    assert_eq!(h.detail(node), "/wt/run1", "{label}");
                }
                ScopeKind::Lock => assert_eq!(
                    plugin.names().last().map(String::as_str),
                    Some("exit lock"),
                    "{label}: the teardown is the last thing the plugin heard"
                ),
                ScopeKind::Queue => {
                    assert_eq!(h.closed("heavy").0, status, "{label}");
                    assert_eq!(h.node("heavy").2, NodeKind::Queue);
                    let lane = h.lane("heavy");
                    assert_eq!(
                        (lane.held(), lane.waiting()),
                        (0, 0),
                        "{label}: the place was not given back"
                    );
                }
            }
        }

        let body = "$ echo first\nwith SCOPE {\n  $ echo never\n}\n$ echo after"
            .replace("SCOPE", kind.text());
        let mut h = Harness::files(&[("daemon.afk", &scoped_run(&body, ""))]);
        let (plugin, needle, reason) = match kind {
            ScopeKind::Worktree => {
                h.worktrees = MockWorktrees::failing();
                (
                    Arc::new(RecordingActions::default()),
                    "with git.worktree",
                    "could not create worktree from 'origin/master': mock failure",
                )
            }
            ScopeKind::Lock => (
                RecordingActions::refusing("enter lock", "card c-7 is held — 保持中"),
                "with kanban.lock",
                "@test/kanban.lock: card c-7 is held — 保持中",
            ),
            // A lane's setup is its wait, refused only by a cancel, which
            // `a_cancel_cuts_a_blocks_lane_wait_and_fails_at_the_with` covers.
            ScopeKind::Queue => continue,
        };
        assert_eq!(
            h.run_over(&h.commands, &h.carded(&plugin)),
            h.fault(needle, reason),
            "{kind:?}"
        );
        assert_eq!(h.commands.seen(), ["echo first"], "{kind:?}");
        assert_eq!(
            h.scopes(kind, &plugin).1,
            0,
            "{kind:?}: no teardown of a scope never set up"
        );
        if kind == ScopeKind::Worktree {
            let node = "git.worktree(\"origin/master\")";
            assert_eq!(h.node(node).2, NodeKind::Worktree);
            assert_eq!(h.detail(node), "", "a refused cut names no copy");
            assert_eq!(h.closed(node).0, NodeStatus::Failed);
            // The refusal is said once, on the node the cut failed.
            let (id, ..) = h.node(node);
            assert_eq!(
                failures_of(&h),
                [(
                    Some(id),
                    "could not create worktree from 'origin/master': mock failure".to_owned()
                )]
            );
        } else {
            // A plugin's scope refused at its setup is a `Call` node, failed with why.
            let calls: Vec<_> = h
                .opened()
                .into_iter()
                .filter(|(_, _, kind, _)| *kind == NodeKind::Call)
                .collect();
            let [(id, _, _, label)] = calls.as_slice() else {
                panic!("one Call node: {calls:?}");
            };
            assert!(label.starts_with("kanban.lock("), "{label}");
            assert_eq!(h.closed(label).0, NodeStatus::Failed);
            assert_eq!(failures_of(&h), [(Some(*id), reason.to_owned())]);
        }
    }
}

/// [`kanban_run`], importing `std:git` when the code uses it. Code taking a lane runs
/// something after its block, since a whole `on_run` inside one `queue(…)` belongs on the
/// service, and declares the lane `heavy`.
fn scoped_run(body: &str, rest: &str) -> String {
    let program = if body.contains("queue(") || rest.contains("queue(") {
        kanban_run(
            &format!("{body}\n$ echo tail"),
            &format!("{rest}\nheavy :: queue {{ capacity 2 }}\n"),
        )
    } else {
        kanban_run(body, rest)
    };
    if body.contains("git.") || rest.contains("git.") {
        program.replace(
            "import \"@test/kanban\"",
            "import \"@test/kanban\"\n\nimport \"std:git\"",
        )
    } else {
        program
    }
}

impl Harness {
    /// How many times the run set up a `kind` scope, and how many it tore down.
    fn scopes(&self, kind: ScopeKind, plugin: &RecordingActions) -> (usize, usize) {
        match kind {
            ScopeKind::Worktree => (
                self.worktrees.created().len(),
                self.worktrees.teardown_count(),
            ),
            ScopeKind::Lock => {
                let names = plugin.names();
                let count = |name: &str| names.iter().filter(|n| *n == name).count();
                (count("enter lock"), count("exit lock"))
            }
            // The place is taken with the `Queue` node opened and given back as it closes.
            ScopeKind::Queue => {
                let queue = |(_, _, kind, _): &(u64, Option<u64>, NodeKind, String)| {
                    *kind == NodeKind::Queue
                };
                let opened: Vec<u64> = self
                    .opened()
                    .into_iter()
                    .filter(queue)
                    .map(|(id, ..)| id)
                    .collect();
                let closed = self.closed_ids();
                let shut = opened.iter().filter(|id| closed.contains(id)).count();
                (opened.len(), shut)
            }
        }
    }
}

#[test]
fn a_stop_tears_scopes_down_innermost_first() {
    let h = Harness::new(
        "jailed box {\n  with git.worktree(\"main\") {\n    $ halt\n    $ echo never\n  }\n}\n$ echo after",
        "box :: jail {\n  network []\n}\n",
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
    let worktree_node = "git.worktree(\"main\")";
    let (worktree, sandbox) = (h.node(worktree_node).0, h.node("box").0);
    let closed = h.closed_ids();
    let at = |id| closed.iter().position(|&c| c == id).unwrap();
    assert!(at(worktree) < at(sandbox), "{closed:?}");
    assert_eq!(h.closed(worktree_node).0, NodeStatus::Failed);
    assert_eq!(h.closed("box").0, NodeStatus::Failed);
}

#[test]
fn a_jailed_block_gives_its_value() {
    // The block is a value where an expression stands: the inner command is confined, the
    // one after it is not and sees what the block gave.
    let h = Harness::new(
        "report := jailed box {\n  $ make\n  \"レポート — ✓\"\n}\n$ echo #{report}",
        "box :: jail {\n  network []\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["make", "echo 'レポート — ✓'"]);
    assert_eq!(h.commands.sandbox_stacks(), [vec![h.policy("box")], vec![]]);
    assert_eq!(h.node("box").2, NodeKind::Sandbox);
}

#[test]
fn a_jailed_block_reads_a_copy_of_a_local() {
    // What the block reads of a local is what it held when the block started, and the
    // local is the code's own again after: the block gives its change back as its value.
    let h = Harness::new(
        "mut dir := \"/srv/日本\"\nseen := jailed box {\n  $ echo #{dir}\n  \"#{dir} ✓\"\n}\ndir = \"/elsewhere\"\n$ echo #{seen}\n$ echo #{dir}",
        "box :: jail {\n  network []\n}\n",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '/srv/日本'",
            "echo '/srv/日本 ✓'",
            "echo '/elsewhere'"
        ]
    );
    assert_eq!(
        h.commands.sandbox_stacks(),
        [vec![h.policy("box")], vec![], vec![]]
    );
}

/// The evaluator hands the spawn chokepoint the stack of every enclosing sandbox,
/// outer to inner, which `afkd-sandbox::compose` meets (the level rows of its
/// `compose_meets_every_level`): the engine cannot reach that crate from its tests, which
/// depends on it.
#[test]
fn nested_sandboxes_stack_outer_to_inner_for_the_meet() {
    let h = Harness::new(
        "jailed outer {\n  $ echo a\n  jailed inner {\n    $ echo b\n  }\n  $ echo c\n}\n$ echo d",
        "outer :: jail {\n  network \"*:443\"\n}\n\ninner :: jail {\n  network []\n}\n",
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
        "jailed box {\n  _ = ask builder(\"fix the ünï 日本 test\")\n}\n$ echo after",
        &format!("box :: jail {{\n  network []\n}}\n{AGENTS}"),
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
        "with git.worktree(\"origin/master\") {\n  _ = sh(\"make\")\n  p := ok(fs.read_file(\"notes.md\")) ?? \"\"\n  $ printf %s #{p}\n}\n_ = sh(\"after\")",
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
    let node = "git.worktree(\"origin/master\")";
    let (_, _, kind) = h.node(node);
    assert_eq!(kind, NodeKind::Worktree);
    assert_eq!(h.detail(node), "/wt/run1");
    assert_eq!(h.closed(node).0, NodeStatus::Ok);
}

/// A worktree's `repo` reaches the adapter resolved against the current directory: the
/// service's `work_dir`, or the worktree a `with git.worktree` moved it to; an absolute one as
/// written, and none at all without one (§14.5).
#[test]
fn a_worktree_of_another_checkout_is_cut_where_repo_names_it() {
    let h = Harness::new(
        "with git.worktree(\"main\", repo=\"../plugins — 日本 it's\") {\n  _ = sh(\"make\")\n}\nwith git.worktree(\"main\") {\n  with git.worktree(\"origin/main\", repo=\"sub/プラグイン\") {\n    _ = sh(\"bump\")\n  }\n}\nwith git.worktree(\"main\", repo=\"/srv/plugins\") {\n  _ = sh(\"make\")\n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.worktrees.created(),
        ["main", "main", "origin/main", "main"]
    );
    assert_eq!(
        h.worktrees.created_in(),
        [
            Some(PathBuf::from("/work/../plugins — 日本 it's")),
            None,
            Some(PathBuf::from("/wt/run1/sub/プラグイン")),
            Some(PathBuf::from("/srv/plugins")),
        ]
    );
    assert_eq!(h.worktrees.teardown_count(), 4);
}

/// A worktree is cut knowing the copies whose blocks it stands in: an inner one is told of the
/// outer, a `parallel` branch's too, under its own token, and one after the outer's block is
/// told of none.
#[test]
fn a_worktree_is_cut_knowing_the_worktrees_around_it() {
    let h = Harness::new(
        "with git.worktree(\"main\") {\n  with git.worktree(\"origin/main\", repo=\"../plugins — 日本\") {\n    _ = sh(\"bump\")\n  }\n  parallel {\n    with git.worktree(\"main\") {\n      _ = sh(\"make\")\n    }\n  }\n}\nwith git.worktree(\"main\") {\n  _ = sh(\"make\")\n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    let outer = Worktree::new("/work", "/wt/run1", "run/run1");
    assert_eq!(
        h.worktrees.enclosing(),
        [vec![], vec![outer.clone()], vec![outer], vec![]]
    );
    let dirs: Vec<PathBuf> = h
        .commands
        .shells()
        .into_iter()
        .map(|call| call.working_dir)
        .collect();
    assert_eq!(
        dirs,
        [
            PathBuf::from("/wt/run1"),
            PathBuf::from("/wt/run1+1"),
            PathBuf::from("/wt/run1"),
        ]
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
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
            .unwrap_or_else(PoisonError::into_inner);
        let held = done(&state);
        (state, held)
    }
}

/// A [`CommandRunner`] whose `$` lines wait on a [`Gate`] by their first word: `meet N`
/// until N lines of its generation have arrived, `fail` until a `slow` has started
/// and then exits 1, `slow` until its own run token is terminated and then ends by a
/// signal, `trail` until another branch's node has closed on the trace it was given by
/// [`GatedCommands::trailing`], with the gate free meanwhile. Anything else exits 0; a wait
/// that runs out exits 124.
struct GatedCommands {
    gate: Arc<Gate>,
    /// Each line run, and the run token it ran under.
    seen: Mutex<Vec<(String, String)>>,
    /// The trace a `trail` polls for a branch that has closed.
    trace: Option<Arc<RecordingTrace>>,
}

impl GatedCommands {
    fn new(gate: &Arc<Gate>) -> Self {
        Self {
            gate: Arc::clone(gate),
            seen: Mutex::default(),
            trace: None,
        }
    }

    /// These commands, a `trail` of them waiting on `trace`.
    fn trailing(mut self, trace: &Arc<RecordingTrace>) -> Self {
        self.trace = Some(Arc::clone(trace));
        self
    }

    /// Waits, at most [`GATE_BOUND`], for a `branch` node to close on the trace: whether
    /// one did. The branch that trails is still running, so one that closed is another's.
    fn branch_closed(&self) -> bool {
        let Some(trace) = &self.trace else {
            return false;
        };
        let deadline = Instant::now() + GATE_BOUND;
        loop {
            let events = lock_events(trace);
            let branches: Vec<u64> = events
                .iter()
                .filter_map(|ev| match ev {
                    TraceEvent::Opened { node, .. } if node.label.starts_with("branch ") => {
                        Some(node.id)
                    }
                    _ => None,
                })
                .collect();
            let closed = events
                .iter()
                .any(|ev| matches!(ev, TraceEvent::Closed { id, .. } if branches.contains(id)));
            drop(events);
            if closed {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn seen(&self) -> Vec<(String, String)> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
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
        let token = ctx.run_token.as_str().to_owned();
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((cmd.to_owned(), token.clone()));
        let mut state = self.gate.lock();
        state.in_flight += 1;
        state.peak = state.peak.max(state.in_flight);
        let mut words = cmd.split_whitespace();
        // A word that is an interpolation arrives quoted, and is the word it quotes.
        let (mut state, status) = match words.next().map(|word| word.trim_matches('\'')) {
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
            // Polls with the gate free, so the branches it waits on can run their lines.
            Some("trail") => {
                drop(state);
                let status = if self.branch_closed() {
                    CommandStatus::ok()
                } else {
                    CommandStatus::code(124)
                };
                (self.gate.lock(), status)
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

    fn print(&self, _: LogStream, _: &str, _: &RunContext) -> io::Result<()> {
        Ok(())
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
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ProcessGroups for GatedGroups {
    fn kill_group(&self, _: &str) {}

    fn kill_group_now(&self, _: &str) {}

    fn terminate_group(&self, token: &str, grace: Duration) {
        self.terminated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((token.to_owned(), grace));
        self.gate.lock().terminated.push(token.to_owned());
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
            (Some(id), "branch 1".to_owned()),
            (Some(id), "branch 2".to_owned()),
            (Some(id), "branch 3".to_owned()),
        ]
    );
    assert_eq!(h.closed("parallel(max=1)").0, NodeStatus::Ok);
}

#[test]
fn a_parallel_gives_each_branchs_value_in_written_order_whichever_ends_first() {
    // The first branch trails until the second has closed, yet its value, a str, is the
    // first name's, the second's, an int, the second's.
    let h = Harness::new(
        "a, b := parallel {\n  {\n    $ trail\n    \"日本 ✓\"\n  }\n  len(\"ünï\")\n}\n$ echo #{a} #{int.to_str(b)}",
        "",
    );
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate).trailing(&h.trace);
    assert_eq!(
        h.run_gated(&commands, &h.process, &h.ctx()),
        Signal::Proceed
    );
    let ran: Vec<String> = commands.seen().into_iter().map(|(cmd, _)| cmd).collect();
    assert_eq!(ran, ["trail", "echo '日本 ✓' '3'"]);
    let closed = h.closed_ids();
    let at = |label: &str| {
        let (id, ..) = h.node(label);
        closed.iter().position(|closed| *closed == id).unwrap()
    };
    assert!(at("branch 2") < at("branch 1"), "{closed:?}");
    assert_eq!(h.closed("parallel").0, NodeStatus::Ok);
}

#[test]
fn a_parallel_for_gives_its_list_in_loop_order_whichever_item_ends_first() {
    // Under `max=2` the first item trails until the second has closed, and the third starts
    // after: the list is still the items' values in the loop's order.
    let h = Harness::new(
        "words := parallel(max=2) for w in [ \"trail\", \"日本\", \"ü\" ] {\n  $ #{w}\n  w\n}\n$ echo #{int.to_str(len(words))} #{words[0] ?? \"\"} #{words[1] ?? \"\"} #{words[2] ?? \"\"}",
        "",
    );
    let gate = Arc::default();
    let commands = GatedCommands::new(&gate).trailing(&h.trace);
    assert_eq!(
        h.run_gated(&commands, &h.process, &h.ctx()),
        Signal::Proceed
    );
    let ran: Vec<String> = commands.seen().into_iter().map(|(cmd, _)| cmd).collect();
    assert_eq!(
        ran.last().map(String::as_str),
        Some("echo '3' 'trail' '日本' 'ü'")
    );
    assert_eq!(ran.len(), 4, "{ran:?}");
    let closed = h.closed_ids();
    let at = |label: &str| {
        let (id, ..) = h.node(label);
        closed.iter().position(|closed| *closed == id).unwrap()
    };
    assert!(at("branch 2") < at("branch 1"), "{closed:?}");
    assert_eq!(h.closed("parallel(max=2)").0, NodeStatus::Ok);
}

#[test]
fn parallel_max_caps_branches_in_flight() {
    // `meet N` releases its branches N at a time. Under `max=2` the first two meet, then
    // the third waits for the fourth, which starts once one of the first two ends:
    // uncapped, all four would be in flight at once; capped at one, the first would wait
    // alone and time out. Uncapped, one generation of three is only released once all
    // three are in flight.
    let rows = [
        (
            "parallel(max=2) {\n  $ meet 2\n  $ meet 2\n  $ meet 2\n  $ meet 2\n}",
            4,
            2,
        ),
        ("parallel {\n  $ meet 3\n  $ meet 3\n  $ meet 3\n}", 3, 3),
    ];
    for (body, branches, peak) in rows {
        let h = Harness::new(body, "");
        let gate = Arc::default();
        let commands = GatedCommands::new(&gate);
        assert_eq!(
            h.run_gated(&commands, &h.process, &h.ctx()),
            Signal::Proceed
        );
        assert_eq!(
            (commands.seen().len(), commands.peak()),
            (branches, peak),
            "{body}"
        );
        assert_eq!(h.opened()[0].2, NodeKind::Parallel, "{body}");
    }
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
fn a_dropped_failed_sh_in_a_branch_fails_its_node_alone() {
    // The run case checks the sibling and the statement after ran; the failed `sh`'s
    // node fails while its branch's and the statement's close ok.
    let h = Harness::case(run_case!(
        "a_dropped_failed_sh_in_a_branch_neither_fails_nor_cancels"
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
fn a_branch_send_runs_under_the_branch_token() {
    let h = Harness::new(
        "parallel {\n  _ = ask builder(\"review the ünï 日本 diff\")\n  $ echo b\n}",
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
        "parallel {\n  with git.worktree(\"main\") {\n    _ = sh(\"make\")\n  }\n  with git.worktree(\"main\") {\n    _ = sh(\"make\")\n  }\n}",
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
fn a_failing_proc_closes_its_node_failed() {
    let h = Harness::case(run_case!("a_failing_procs_fault_reaches_the_caller"));
    assert_eq!(h.run(), h.fault("fail(\"boom\")", "boom"));
    assert_eq!(h.closed("boom()").0, NodeStatus::Failed);
}

// --- §7.10 a fault on the run's record ---------------------------------------------------

/// A node of a run's record: its id, parent, kind, label and the status it closed with.
type RecordedNode = (u64, Option<u64>, NodeKind, String, Option<NodeStatus>);

/// What a run left on its record: every node it opened, in order, and every `Failed` event.
struct Record {
    nodes: Vec<RecordedNode>,
    /// Each `Failed` event: the node it is on, or `None` for the run's root, and why.
    failed: Vec<(Option<u64>, String)>,
}

impl Record {
    /// Each failure the record holds, as `(label of the node it is on, why)`: `None` for the
    /// run's root, which no node stands for.
    fn failures(&self) -> Vec<(Option<&str>, &str)> {
        self.failed
            .iter()
            .map(|(id, why)| {
                let label = id.map(|id| {
                    let node = self.nodes.iter().find(|(node, ..)| *node == id);
                    node.map_or("<no such node>", |(_, _, _, label, _)| label.as_str())
                });
                (label, why.as_str())
            })
            .collect()
    }

    /// Whether the run opened a node of `kind`.
    fn opened_kind(&self, kind: NodeKind) -> bool {
        self.nodes.iter().any(|(_, _, found, ..)| *found == kind)
    }
}

impl Harness {
    /// Runs `body` in a context traced afresh: how it ended, and the record it left.
    fn recorded(&self, body: &Body) -> (Signal, Record) {
        let trace = Arc::new(RecordingTrace::default());
        let ctx = self.ctx().with_trace(TraceHandle::new(
            Arc::clone(&trace) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        ));
        let signal = self.run_body(&self.commands, body, &ctx);
        let events = trace
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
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
        let failed = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Failed { id, error } => Some((*id, error.clone())),
                _ => None,
            })
            .collect();
        let record = Record { nodes, failed };
        (signal, record)
    }

    /// [`Self::recorded`] over `site`'s `on_run`.
    fn recorded_run(&self) -> (Signal, Record) {
        self.recorded(&Self::slot(self.service("site").on_trigger.as_ref()))
    }
}

// --- the code entry: an empty body, and a body its service confines -----------------

#[test]
fn an_empty_body_proceeds_and_records_nothing() {
    // A slot not written, confined or not: no node, no usage.
    let h = Harness::new("$ echo unused", "work_jail :: jail {\n  network []\n}\n");
    let ctx = h.ctx();
    for body in [Body::default(), Body::default().confined(Some("work_jail"))] {
        let facts = h.interp(&h.commands).run(&body, &ctx);
        assert_eq!(facts.outcome, Signal::Proceed);
        assert_eq!((facts.cost, facts.turns, facts.tokens), (0.0, None, None));
    }
    assert!(h.events().is_empty(), "{:?}", h.events());
    assert_eq!(h.commands.seen(), [] as [String; 0]);
}

#[test]
fn a_confined_body_runs_its_code_inside_the_sandbox_node() {
    // A service's `jail` is the outermost scope of its slot's code: the `Sandbox`
    // node is the run's root, every node the code opens parents under it, the fault the
    // record did not yet name is its `Failed`, and the node closes failed with the send's
    // usage.
    let h = Harness::new(
        "_ = ask builder(\"fix the ünï 日本 test\")\n$ echo 'after — 後'\nfail(\"boom — 失敗\")",
        &format!("work_jail :: jail {{\n  network []\n}}\n{AGENTS}"),
    );
    h.worker.push(finished(Some(2), Some(0.25), "done ✓", None));
    let body = Harness::slot(h.service("site").on_trigger.as_ref()).confined(Some("work_jail"));
    let ctx = h.ctx();
    let facts = h.interp(&h.commands).run(&body, &ctx);
    let fault = h.fault("fail(", "boom — 失敗");
    assert_eq!(facts.outcome, fault);
    assert_eq!((facts.cost, facts.turns), (0.25, Some(2)));

    let (jail, root, kind) = h.node("work_jail");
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
            (Some(jail), NodeKind::Agent, "builder".to_owned()),
            (Some(jail), NodeKind::Cmd, "echo 'after — 後'".to_owned()),
        ]
    );
    assert_eq!(
        failures_of(&h),
        [(Some(jail), reason(&fault).to_owned())],
        "the fault is the sandbox node's, said once"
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

    // Every spawn the code made ran confined.
    assert_eq!(h.commands.sandbox_stacks(), [vec![h.policy("work_jail")]]);
    assert_eq!(h.worker.tasks()[0].sandbox.0, [h.policy("work_jail")]);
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
fn a_fault_is_recorded_once_as_a_failed_root() {
    // However the run faults, the fault is recorded once, as one `Failed` event, on the
    // node of the step it arose in: a run with no node before it holds it as the run's
    // own (`None`), with no node of its own opened for it. `ran` is the steps whose root
    // nodes closed ok before it, and `on` the label of the node that holds the `Failed`.
    struct Row {
        body: &'static str,
        rest: &'static str,
        at: &'static str,
        message: &'static str,
        ran: &'static [&'static str],
        on: Option<&'static str>,
    }
    let rows = [
        Row {
            body: "$ echo before\nfail(\"boom — 失敗\")",
            rest: "",
            at: "fail(",
            message: "boom — 失敗",
            ran: &["echo before"],
            on: None,
        },
        // Nested: the fault is the run's first node.
        Row {
            body: "x := \"a\"\nif x != \"\" {\n  fail(\"boom in if\")\n}\n$ echo not reached",
            rest: "",
            at: "fail(",
            message: "boom in if",
            ran: &[],
            on: None,
        },
        // Two procs deep: the procs' nodes close failed, and the `Failed` is the innermost's,
        // where `fail` ran.
        Row {
            body: "outer()\n$ echo never",
            rest: "outer :: proc() {\n  inner()\n}\n\ninner :: proc() {\n  $ echo inside\n  fail(\"deep — 深い\")\n}\n",
            at: "fail(",
            message: "deep — 深い",
            ran: &[],
            on: Some("inner()"),
        },
        Row {
            body: "m := { \"web-ui\": \"日本\" }\nbranch := m[\"api-v2\"] ?? fail(\"no key — キー\")\n$ echo #{branch}",
            rest: "",
            at: "branch :=",
            message: "no key — キー",
            ran: &[],
            on: None,
        },
        // A reason over two lines is one event.
        Row {
            body: "fail(\"first line\\nsecond line\")",
            rest: "",
            at: "fail(",
            message: "first line\nsecond line",
            ran: &[],
            on: None,
        },
        // A fault the evaluator raises of itself, not `fail`: the run's own.
        Row {
            body: "mut _xs := [ 1 ]\n_xs[3] = 2\n$ echo never",
            rest: "",
            at: "_xs[3] =",
            message: "index 3 is out of range for a list of 1 item",
            ran: &[],
            on: None,
        },
        // The same, raised inside a proc: the proc's node closes failed, and the run holds why.
        Row {
            body: "tidy()\n$ echo never",
            rest: "tidy :: proc() {\n  mut _xs := [ 1 ]\n  _xs[3] = 2\n}\n",
            at: "_xs[3] =",
            message: "index 3 is out of range for a list of 1 item",
            ran: &[],
            on: None,
        },
    ];
    for row in rows {
        let h = Harness::new(row.body, row.rest);
        let (signal, record) = h.recorded_run();
        assert_eq!(signal, h.fault(row.at, row.message), "{}", row.body);
        let located = reason(&signal).to_owned();
        assert_eq!(
            record.failures(),
            [(row.on, located.as_str())],
            "{}",
            row.body
        );
        assert!(
            !record.opened_kind(NodeKind::Lifecycle),
            "no node is opened for a fault: {:?}",
            record.nodes
        );
        let ran: Vec<_> = record
            .nodes
            .iter()
            .filter(|(_, parent, kind, ..)| parent.is_none() && *kind == NodeKind::Cmd)
            .map(|(.., label, status)| (label.as_str(), *status))
            .collect();
        let expected: Vec<_> = row
            .ran
            .iter()
            .map(|label| (*label, Some(NodeStatus::Ok)))
            .collect();
        assert_eq!(ran, expected, "{}", row.body);
        for (_, _, kind, label, status) in &record.nodes {
            if *kind == NodeKind::Workflow {
                assert_eq!(*status, Some(NodeStatus::Failed), "{label}");
            }
        }
    }
}

#[test]
fn a_failed_dollar_line_is_not_recorded_twice() {
    // Its `Cmd` node closed failed, holding why, is its record: nothing more is said of the
    // fault on the run.
    let h = Harness::new("$ false\n$ echo never", "");
    h.commands.push(CommandStatus::code(1));
    let (signal, record) = h.recorded_run();
    assert_eq!(
        signal,
        h.fault("$ false", "command failed: false (exit status 1)")
    );
    assert_eq!(record.failures(), [(Some("false"), "exit status 1")]);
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
    assert_eq!(record.failures(), [(Some("false"), "exit status 1")]);
}

/// A config's own scope: `up` whose setup runs `setup`, and whose `cleanup` runs `cleanup`
/// (reference §4.12).
fn own_scope(setup: &str, cleanup: &str) -> String {
    format!(
        "up :: proc() -> afkd.Scope {{\n{setup}  afkd.Scope {{\n    cleanup: proc() {{\n{cleanup}    }},\n  }}\n}}\n"
    )
}

#[test]
fn a_block_and_a_cleanup_that_both_fail_end_with_the_blocks_fault() {
    let h = Harness::new(
        "with up() {\n  $ false\n}",
        &own_scope("", "      $ docker stop 東京\n"),
    );
    h.commands.push(CommandStatus::code(1));
    h.commands.push(CommandStatus::code(2));
    let sink = crate::testutil::RecordingSink::shared();
    let mut ctx = h.ctx();
    ctx.log = Arc::clone(&sink) as Arc<dyn crate::log::LogSink>;
    assert_eq!(
        h.run_over(&h.commands, &ctx),
        h.fault("$ false", "command failed: false (exit status 1)")
    );
    assert_eq!(h.commands.seen(), ["false", "docker stop 東京"]);
    let written = sink.text();
    assert!(
        written.contains("the scope's cleanup failed too: ")
            && written.contains("command failed: docker stop 東京 (exit status 2)"),
        "the cleanup's fault is in the run's log: {written}"
    );

    // A cleanup that fails after a block that did not is the run's fault.
    let h = Harness::new(
        "with up() {\n  $ echo block\n}",
        &own_scope("", "      $ docker stop 東京\n"),
    );
    h.commands.push(CommandStatus::code(0));
    h.commands.push(CommandStatus::code(2));
    assert_eq!(
        h.run(),
        h.fault(
            "$ docker stop",
            "command failed: docker stop 東京 (exit status 2)"
        )
    );
}

#[test]
fn a_cleanup_runs_its_command_under_a_drain_when_the_run_was_abandoned_in_its_block() {
    let h = Harness::new(
        "with up() {\n  $ echo block\n}",
        &own_scope(
            "",
            "      $ echo cleanup #{bool.to_str(afkd.is_stopping())}\n",
        ),
    );
    let stop = StopToken::new();
    let commands = StopsOnFirstRun {
        stop: stop.clone(),
        inner: MockCommands::new(),
    };
    let signal = h.run_over(&commands, &h.ctx().with_stop(stop.clone()));
    assert_eq!(
        commands.inner.seen(),
        ["echo block", "echo cleanup 'true'"],
        "the cleanup ran its command and read itself drained: {signal:?}"
    );
    assert!(stop.is_cancelled(), "the run's own stop stays cancelled");
}

#[test]
fn a_setup_that_fails_before_its_scope_runs_neither_block_nor_cleanup() {
    let h = Harness::new(
        "with up() {\n  $ echo block\n}",
        &own_scope("  $ false\n", "      $ echo down\n"),
    );
    h.commands.push(CommandStatus::code(1));
    assert_eq!(
        h.run(),
        h.fault("$ false", "command failed: false (exit status 1)")
    );
    assert_eq!(h.commands.seen(), ["false"]);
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
    assert_eq!(h.commands.seen(), ["echo '-1' 'timed out after 200ms'"]);
    assert_eq!(h.closed("sleep 5").0, NodeStatus::Killed);
}

#[test]
fn an_argv_command_is_a_cmd_node_detailed_exec() {
    // Only a command no shell reads says so: `sh` and a `$` line keep the detail empty.
    let h = Harness::new(
        "_ = exec([ \"make\", \"lint\" ])\n_ = sh(\"echo hi\")\n$ echo done",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    let cmds: Vec<(String, String)> = h
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            TraceEvent::Opened { node, .. } if node.kind == NodeKind::Cmd => {
                Some((node.label, node.detail))
            }
            _ => None,
        })
        .collect();
    let pair = |label: &str, detail: &str| (label.to_owned(), detail.to_owned());
    assert_eq!(
        cmds,
        [
            pair("make lint", "exec"),
            pair("echo hi", ""),
            pair("echo done", "")
        ]
    );
}

#[test]
fn a_command_that_does_not_succeed_fails_its_node_saying_why() {
    // Each way a command can end without success is a `Failed` on its own `Cmd` node, in the
    // words the run's fault would use, once.
    let h = Harness::new(
        "_ = sh(\"a\")\n_ = sh(\"b\")\n_ = sh(\"c\", timeout=90s)\n_ = exec([ \"d\" ])\n_ = sh(\"e\")\n_ = sh(\"f\")",
        "",
    );
    h.commands.push_shell(exited(7));
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Signalled(15),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::TimedOut,
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::HostFailure("could not launch d: No such file or directory".into()),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome::ok());
    // A memory kill reads as a SIGKILL, and the adapter's word names the ceiling.
    h.commands.push_shell(ShellOutcome {
        end: ShellEnd::Signalled(9),
        error: Some("out of memory: killed at its 3G memory ceiling".into()),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    let id = |label: &str| Some(h.node(label).0);
    assert_eq!(
        failures_of(&h),
        [
            (id("a"), "exit status 7".to_owned()),
            (id("b"), "killed by SIGTERM".to_owned()),
            (id("c"), "timed out after 90s".to_owned()),
            (
                id("d"),
                "could not launch d: No such file or directory".to_owned()
            ),
            (
                id("f"),
                "out of memory: killed at its 3G memory ceiling".to_owned()
            ),
        ]
    );
    assert_eq!(h.closed("f").0, NodeStatus::Killed);
    assert_eq!(h.closed("a").0, NodeStatus::Failed);
    assert_eq!(h.closed("b").0, NodeStatus::Killed);
    assert_eq!(h.closed("c").0, NodeStatus::Killed);
    assert_eq!(h.closed("d").0, NodeStatus::Failed);
    assert_eq!(h.closed("e").0, NodeStatus::Ok);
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
        "r := sh(\"cargo test\")\nf := sh(\"x\")\nmatch r {\n  Ok(ran) => match f {\n    Ok(_) => { }\n    Err(e) => {\n      $ echo #{duration.to_str(ran.duration)} #{int.to_str(e.code)} #{e.message} #{e.stdout}\n    }\n  }\n  Err(_) => { }\n}",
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

    // A span rounds to the millisecond in the language; the node keeps its own whole ones.
    let h = Harness::new(
        "up := ok(sh(\"x\")) ?? fail(\"x failed\")\ndown := ok(sh(\"y\")) ?? fail(\"y failed\")\n$ echo #{duration.to_str(up.duration)} #{duration.to_str(down.duration)}",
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
    assert_eq!(h.closed("x").1, 999);
}

#[test]
fn sh_and_exec_pass_their_options_alike() {
    // One fixture of options, each given to both `sh` and `exec`: the requests and the
    // contexts they reach the runner with differ only in the command.
    let calls = [
        ("a", "capture=false, timeout=1h"),
        ("b", "detached=true"),
        ("c", r#"cwd="web", env={ A: "1", "B-2": "日本\ntwo" }"#),
        ("d", r#"cwd="/srv/ünï""#),
        ("e", ""),
    ];
    let body: String = calls.iter().fold(String::new(), |mut out, (cmd, opts)| {
        let opts = if opts.is_empty() {
            String::new()
        } else {
            format!(", {opts}")
        };
        let _ = writeln!(
            out,
            "_ = sh(\"{cmd}\"{opts})\n_ = exec([ \"{cmd}\" ]{opts})"
        );
        out
    });
    let h = Harness::new(&body, "");
    let base = BTreeMap::from([("BASE".to_owned(), "x".to_owned())]);
    let ctx = h.ctx().with_env(&base);
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let shells = h.commands.shells();
    assert_eq!(shells.len(), 2 * calls.len());
    for (pair, (cmd, _)) in shells.chunks(2).zip(calls) {
        let [line, list] = pair else { unreachable!() };
        assert_eq!(line.req.cmd, ShellCommand::Line(cmd.into()));
        assert_eq!(list.req.cmd, ShellCommand::Argv(vec![cmd.into()]));
        assert_eq!(
            ShellRequest {
                cmd: line.req.cmd.clone(),
                ..list.req.clone()
            },
            line.req,
            "{cmd}"
        );
        assert_eq!(line.working_dir, list.working_dir, "{cmd}");
        assert_eq!(line.extra_env, list.extra_env, "{cmd}");
    }

    let reqs: Vec<&ShellRequest> = shells.iter().step_by(2).map(|call| &call.req).collect();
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
        ("A".to_owned(), "1".to_owned()),
        ("B-2".to_owned(), "日本\ntwo".to_owned()),
        ("BASE".to_owned(), "x".to_owned()),
    ]);
    assert_eq!(shells[4].extra_env, overlaid);
    for call in [&shells[0], &shells[8]] {
        assert_eq!(call.extra_env, base);
        assert_eq!(call.working_dir, PathBuf::from("/work"));
    }
}

#[test]
fn a_dollar_line_quotes_each_interpolation_for_the_quote_it_stands_in() {
    // Inside the author's `"…"` or `'…'` a value is text of that quoted word, written so the
    // shell reads back what it holds; outside them it is one word of its own.
    let h = Harness::new(
        r##"m := "it's $(touch pwned) `id` \"q\" \\ 日本"
x := "a b; 'c'"
$ notify "tests failed: #{m}"
$ echo '日本 #{x}'
$ echo --name="#{x}"x #{x}"##,
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            r#"notify "tests failed: it's \$(touch pwned) \`id\` \"q\" \\ 日本""#,
            r"echo '日本 a b; '\''c'\'''",
            r#"echo --name="a b; 'c'"x 'a b; '\''c'\'''"#,
        ]
    );
}

#[test]
fn the_10m_default_bounds_sh_dollar_values_and_git() {
    // One default for every command path that waits (§14.1): an option-less `sh` or `exec`,
    // a `$` value, `git.*` and a `$` statement (which goes through `run`, not `run_shell`); a
    // written timeout wins, larger or smaller, and a detached call has none.
    let h = Harness::new(
        r#"_ = sh("make")
_ = exec([ "make", "lint — 日本" ])
_ = $ make check
_ = git.fetch("origin", "master")
_ = git.is_merged("HEAD", into="master")
_ = git.push("origin", "HEAD:refs/heads/main")
_ = git.changed_files("origin/main")
_ = sh("cargo build", timeout=1h)
_ = exec([ "cargo", "test" ], timeout=1m)
_ = sh("./serve --port 8080", detached=true)
_ = exec([ "./serve", "--port", "8080" ], detached=true)
$ cargo build --release"#,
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
            ten,
            ten,
            Some(Duration::from_secs(3600)),
            Some(Duration::from_secs(60)),
            None,
            None,
        ]
    );
    assert_eq!(h.commands.run_timeouts(), [ten]);

    // Each value form stopped by the default bound names it: a failed result like any
    // other (§7.9), never a fault, its node `Killed`.
    let h = Harness::new(
        r#"a := exec([ "sleep", "900" ])
b := $ sleep 900
c := git.fetch("origin", "master")
match a {
  Ok(_) => { }
  Err(ae) => match b {
    Ok(_) => { }
    Err(be) => match c {
      Ok(_) => { }
      Err(ce) => {
        $ echo #{int.to_str(ae.code)} #{ae.message} / #{be.message} / #{int.to_str(ce.code)} #{ce.message}
      }
    }
  }
}"#,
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
        ["echo '-1' 'timed out after 10m' / 'timed out after 10m' / '-1' 'timed out after 10m'"]
    );
    assert_eq!(h.closed("sleep 900").0, NodeStatus::Killed);
}

#[test]
fn exec_passes_its_items_and_labels_the_node_quoted() {
    // The run case checks the words the command got; here, the argv and the node label,
    // the list shell-quoted.
    let h = Harness::case(run_case!("exec_passes_its_items_as_they_are"));
    assert_eq!(h.run(), Signal::Proceed);
    let shells = h.commands.shells();
    let argv = |items: &[&str]| ShellCommand::Argv(items.iter().map(ToString::to_string).collect());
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
            "daemon.afk",
            include_str!(
                "../../../lang/tests/conformance/run/proc_calls_take_defaults_and_named_arguments/daemon.afk"
            ),
        ),
        (
            "lib/lib.afk",
            include_str!(
                "../../../lang/tests/conformance/run/proc_calls_take_defaults_and_named_arguments/lib/lib.afk"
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
            (NodeKind::Workflow, "tidy(\"web\")"),
            (NodeKind::Cmd, "echo 'web' '2' 'false'"),
            (NodeKind::Workflow, "tidy(\"docs ✓\", 3, verbose=true)"),
            (NodeKind::Cmd, "echo 'docs ✓' '3' 'true'"),
            (NodeKind::Workflow, "lib.tidy()"),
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
    assert_eq!(h.closed("lib.tidy()").0, NodeStatus::Ok);
}

#[test]
fn an_inline_proc_call_is_a_workflow_node_named_for_what_holds_it() {
    let h = Harness::files(&[(
        "daemon.afk",
        include_str!(
            "../../../lang/tests/conformance/run/an_inline_proc_copies_the_locals_it_reads.afk"
        ),
    )]);
    assert_eq!(h.run(), Signal::Proceed);
    let workflows: Vec<String> = h
        .opened()
        .iter()
        .filter(|(_, _, kind, _)| *kind == NodeKind::Workflow)
        .map(|(_, _, _, label)| label.clone())
        .collect();
    // One returned from `starting`, called through the local that holds it: named for the proc
    // that made it and its line, as a declared proc's call is for its own name.
    let from = |holder: &str| -> Vec<&str> {
        workflows
            .iter()
            .map(String::as_str)
            .filter(|label| label.starts_with(holder))
            .collect()
    };
    assert_eq!(
        from("starting"),
        [
            "starting(\"ö\")",
            "starting::proc@20(\"önsker\")",
            "starting::proc@20(\"ärger\")"
        ]
    );
    // `keep`, made in `kept`, is called by hand twice and then by `list.filter` on each word.
    let kept = from("kept::proc@32");
    assert_eq!(kept.len(), 7);
    assert_eq!(kept[0], "kept::proc@32(\"ärger\")");
    // One written in a service's slot is named for the slot, `on_run`: the four passed to
    // `list.filter` and `list.map` on five words each, the struct field's two calls and `double`.
    assert!(workflows.contains(&"on_run::proc@56(21)".to_owned()));
    assert_eq!(from("on_run::proc@").len(), 4 * 5 + 2 + 1);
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
    "[ 1, 2 ] == [ 1, 2 ]",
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
    "[ 0.5, 1.0 ] == [ 0.5, 1.0 ]",
];

/// The proc that writes each of [`PARITY`]'s values as text.
const PARITY_TO_STR: [&str; 24] = [
    "int.to_str",
    "int.to_str",
    "int.to_str",
    "int.to_str",
    "int.to_str",
    "duration.to_str",
    "duration.to_str",
    "duration.to_str",
    "bool.to_str",
    "bool.to_str",
    "bool.to_str",
    "bool.to_str",
    "bool.to_str",
    "bool.to_str",
    "float.to_str",
    "float.to_str",
    "float.to_str",
    "float.to_str",
    "float.to_str",
    "float.to_str",
    "float.to_str",
    "bool.to_str",
    "bool.to_str",
    "bool.to_str",
];

#[test]
fn runtime_arithmetic_matches_the_constant_folder() {
    let consts: String = PARITY
        .iter()
        .enumerate()
        .fold(String::new(), |mut out, (i, expr)| {
            let _ = writeln!(out, "C{i} :: {expr}");
            out
        });
    let body: String = PARITY.iter().zip(PARITY_TO_STR).enumerate().fold(
        String::new(),
        |mut out, (i, (expr, to_str))| {
            let _ = writeln!(
                out,
                "v{i} := {expr}\n$ echo #{{{to_str}(C{i})}}\n$ echo #{{{to_str}(v{i})}}"
            );
            out
        },
    );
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
    for (fold, local, run, to_str) in [
        (
            "9223372036854775807 + 1",
            "big := 9223372036854775807",
            "big + 1",
            "int.to_str",
        ),
        ("1 / 0", "zero := 0", "1 / zero", "int.to_str"),
        (
            "2562047788015h + 2562047788015h",
            "long := 2562047788015h",
            "long + long",
            "duration.to_str",
        ),
        ("1.0 / 0.0", "zero := 0.0", "1.0 / zero", "float.to_str"),
        (
            overflow_fold.as_str(),
            overflow_local.as_str(),
            "huge * 10.0",
            "float.to_str",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = service("$ true", &format!("BAD :: {fold}\n"));
        let errors = lowered(dir.path(), &[("daemon.afk", &src)]).unwrap_err();
        let at_load = errors
            .lines()
            .next()
            .and_then(|l| l.split("error: ").nth(1))
            .unwrap_or_else(|| panic!("{fold}: {errors}"));
        let h = Harness::new(&format!("{local}\n$ echo #{{{to_str}({run})}}"), "");
        assert_eq!(h.run(), h.fault("$ echo", at_load), "{fold}");
    }
}

#[test]
fn run_id_and_scratch_dir_reach_a_slot_and_a_proc_passed_run() {
    // reference §10.3: every run passes its slot `run`, an ordinary value a proc takes.
    let src = service(
        "$ echo #{run.id} #{run.scratch_dir}\nnote(run)",
        "note :: proc(r: afkd.Run) {\n  $ note #{r.id} in #{r.scratch_dir}\n}\n",
    );
    let h = Harness::files(&[("daemon.afk", &src)]);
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
        // `RunFacts::run_id` and the `afk runs` RUN column.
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
fn machine_service_and_instance_reach_a_slot_and_a_proc_passed_run() {
    // reference §17.2: a run names its machine, its service as `afk trace` takes it, and its
    // copy's `AFKD_INSTANCE`, "0" for a service that carries none.
    let src = service(
        "$ echo #{run.machine} #{run.service} #{run.instance}\nnote(run)",
        "note :: proc(r: afkd.Run) {\n  copy: str = r.instance\n  \
         $ note #{r.service} copy #{copy} on #{r.machine}\n}\n",
    );
    let joined = Arc::new(RecordingReporter::new().joined_as("orbit ✓ 日本"));
    for (configuration, service, segment, env, instance) in [
        // A pool's copy: its index, from its own `AFKD_INSTANCE`, under a name folded for the
        // run dir's segment.
        (
            None,
            "Lunchbox.Develop.1",
            "lunchbox.develop.1",
            Some("1"),
            "1",
        ),
        // An `each` copy reads its string.
        (None, "accounts.2", "accounts.2", Some("b"), "b"),
        // A joined configuration's copy, which `afk trace` resolves before its last slash.
        (
            Some("develop"),
            "develop/builder.0",
            "develop/builder.0",
            Some("0"),
            "0",
        ),
        // A service that carries no `AFKD_INSTANCE` is not copied, and is copy 0.
        (None, "afkd.review", "afkd.review", None, "0"),
        // A tail no mint makes is part of the name, not an index.
        (None, "worker.10", "worker.10", None, "0"),
    ] {
        let h = Harness::files(&[("daemon.afk", &src)]);
        let (h, site) = match configuration {
            Some(configuration) => (h.under(configuration), format!("{configuration}/site")),
            None => (h, "site".to_owned()),
        };
        let body = Harness::slot(h.service(&site).on_trigger.as_ref());
        let mut expected = Vec::new();
        // Unjoined, the machine is the host's name; joined, its name in the organization.
        for (report, machine) in [
            (h.reporter.handle(service), "afkd-test-host"),
            (joined.handle(service), "orbit ✓ 日本"),
        ] {
            let mut ctx = h.ctx().with_service(service).with_report(report);
            if let Some(configuration) = configuration {
                ctx = ctx.with_configuration(configuration);
            }
            if let Some(env) = env {
                ctx.extra_env
                    .insert(afkd_lang::ENV_INSTANCE.to_owned(), env.to_owned());
            }
            assert_eq!(
                h.run_body(&h.commands, &body, &ctx),
                Signal::Proceed,
                "{service}"
            );
            let (machine, segment) = (shell_quote(machine), shell_quote(segment));
            let instance = shell_quote(instance);
            expected.push(format!("echo {machine} {segment} {instance}"));
            expected.push(format!("note {segment} copy {instance} on {machine}"));
        }
        assert_eq!(h.commands.seen(), expected, "{service}");
    }
}

#[test]
fn a_slot_naming_a_proc_runs_it_in_the_services_sandbox_and_work_dir() {
    // reference §10.3: `on_run build` runs `build` as the slot's code, built and confined
    // as the daemon builds a service's body, in the service's work_dir; its `return`
    // ends the slot.
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"; import "svc:manual"

work_jail :: jail {
  network    []
  read_write [ "/srv/app — 日本" ]
}

site :: service(manual) {
  work_dir "/srv/app — 日本"
  jail     work_jail
  on_run   build
}

/// Builds the release, then stops before the line it never reaches.
///
/// Parameters:
///   r : The run it builds for.
build :: proc(r: afkd.Run) {
  $ echo #{r.id} 'ビルド ✓'
  _ = sh("pwd")
  if r.id != "" {
    return
  }
  $ echo never
}
"#,
    )]);
    let site = h.service("site");
    assert_eq!(site.root, PathBuf::from("/srv/app — 日本"));
    let body = Harness::slot(site.on_trigger.as_ref()).confined(site.sandbox.as_deref());
    let mut ctx = h.ctx();
    ctx.working_dir.clone_from(&site.root);
    assert_eq!(h.run_body(&h.commands, &body, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'run1' 'ビルド ✓'"]);
    let dirs: Vec<PathBuf> = h
        .commands
        .shells()
        .into_iter()
        .map(|call| call.working_dir)
        .collect();
    assert_eq!(dirs, [PathBuf::from("/srv/app — 日本")]);
    assert_eq!(h.commands.sandbox_stacks(), [vec![h.policy("work_jail")]]);
}

#[test]
fn a_sandboxed_command_reaches_the_dirs_a_setting_computes_at_load() {
    // reference §5.3: the sandbox's `read_write` and the service's `work_dir` call procs at
    // load, on this machine, `build-01`; the service's commands run in the dir they gave,
    // the `$` line confined by a policy that binds both computed dirs and the run's
    // scratch dir.
    let h = Harness::files(&[(
        "daemon.afk",
        r##"import "afkd"; import "svc:manual"
import "std:env"
import "std:os"

HOME :: env.get("HOME") ?? "/root"

/// The repo and its cache, where this machine keeps them.
///
/// Returns the repo's dir and its cache's.
repo_dirs :: proc() -> list[str] {
  mut root := env.get("REPO_DIR") ?? "#{HOME}/src/app"
  if os.hostname() == "build-01" {
    root = "/srv/app — 日本"
  }
  [ root, "#{root}/.cache" ]
}

/// The repo itself.
///
/// Returns its dir.
app_dir :: proc() -> str {
  repo_dirs()[0] ?? ""
}

repo_jail :: jail {
  network    "localhost:*"
  read_write repo_dirs()
  read_only  "/usr/", "/etc/ssl/"
}

site :: service(manual) {
  work_dir app_dir()
  jail     repo_jail
  on_run proc(run: afkd.Run) {
    $ touch .cache/stamp
    _ = sh("pwd")
  }
}
"##,
    )]);
    let site = h.service("site");
    assert_eq!(site.root, PathBuf::from("/srv/app — 日本"));
    let body = Harness::slot(site.on_trigger.as_ref()).confined(site.sandbox.as_deref());
    let mut ctx = h.ctx();
    ctx.working_dir.clone_from(&site.root);
    ctx.scratch_dir = "/scratch/rün 1 ✓".into();
    assert_eq!(h.run_body(&h.commands, &body, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["touch .cache/stamp"]);
    let dirs: Vec<PathBuf> = h
        .commands
        .shells()
        .into_iter()
        .map(|call| call.working_dir)
        .collect();
    assert_eq!(dirs, [PathBuf::from("/srv/app — 日本")]);
    let jail = h.policy("repo_jail");
    assert_eq!(h.commands.sandbox_stacks(), [vec![jail.clone()]]);
    let binds: Vec<String> = jail
        .policy()
        .list("read_write")
        .iter()
        .map(|raw| afkd_lang::bind_run_context(raw, &ctx.run_context_map()).unwrap())
        .collect();
    assert_eq!(
        binds,
        [
            "/srv/app — 日本",
            "/srv/app — 日本/.cache",
            "/scratch/rün 1 ✓"
        ]
    );
}

#[test]
fn changes_reach_an_fswatch_slot() {
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"; import "svc:fswatch"

watch :: service(fswatch) {
  paths [ "src", "docs/日本" ]
  on_run proc(run: afkd.Run, changes: list[str]) {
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
        h.run_body(&h.commands, &Harness::slot(watch.as_ref()), &ctx),
        Signal::Proceed
    );
    // A forced run is passed no changes.
    let forced = h.ctx().with_payload(Payload::Changes(Vec::new()));
    assert_eq!(
        h.run_body(&h.commands, &Harness::slot(watch.as_ref()), &forced),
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
fn a_scripts_arguments_reach_its_main() {
    // §3.7: a script's `main` runs as a slot whose payload is its arguments, verbatim: an
    // empty one, a flag and CJK with spaces among them, under the name `main` gives them.
    let h = Harness::case(
        "import \"std:int\"\n\nmain :: proc(words: list[str]) {\n  $ echo #{int.to_str(len(words))}\n  for w in words {\n    $ echo #{w}\n  }\n}\n",
    );
    assert_eq!(
        run_script(&h, &["", "--log-format=json", "日本 語 ✓"]),
        Signal::Proceed
    );
    assert_eq!(
        h.commands.seen(),
        [
            "echo '3'",
            "echo ''",
            "echo '--log-format=json'",
            "echo '日本 語 ✓'"
        ]
    );

    // A `main` that takes nothing binds nothing, and runs.
    let h = Harness::case("main :: proc() {\n  $ echo none\n}\n");
    assert_eq!(run_script(&h, &[]), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo none"]);
}

#[test]
fn the_request_reaches_a_webhook_slot() {
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"; import "std:int"; import "svc:webhook"

hook :: service(webhook) {
  secret "0123456789abcdef0123456789abcdef"
  on_run proc(run: afkd.Run, request: webhook.Request) {
    event := request.headers["x-forge-event"] ?? "none"
    $ echo #{request.method} #{request.path} #{event} #{int.to_str(len(request.headers))}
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
        h.run_body(&h.commands, &Harness::slot(on_run.as_ref()), &ctx),
        Signal::Proceed
    );
    // A forced run is passed the empty request.
    let forced = h
        .ctx()
        .with_payload(Payload::Request(WebhookRequest::default()));
    assert_eq!(
        h.run_body(&h.commands, &Harness::slot(on_run.as_ref()), &forced),
        Signal::Proceed
    );
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'POST' '/hook/***?source=forge' 'push' '2'".to_owned(),
            format!("echo {}", shell_quote(body)),
            "echo '' '' 'none' '0'".to_owned(),
            "echo ''".to_owned(),
        ]
    );
}

#[test]
fn outcome_and_item_reach_the_hooks() {
    let hooks = kanban(
        "import \"std:bool\"\nimport \"std:duration\"\nimport \"@test/kanban\"",
        r"  on_claim proc(card: kanban.Card) {
    $ echo claimed #{card.id} #{card.key}
  }
  on_done proc(run: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    $ echo done #{card.key} #{bool.to_str(outcome.error == nil)} #{duration.to_str(outcome.duration)}
  }
  on_fail proc(_: afkd.Run, card: kanban.Card, outcome: afkd.Outcome) {
    if outcome.error != nil {
      $ echo failed #{card.key} after #{duration.to_str(outcome.duration)}: #{outcome.error.message}
    }
  }",
    );
    let h = Harness::files(&[("daemon.afk", &hooks)]);
    let item = Payload::Item(Item::new("7 ✓", "card:7 ✓"));
    let ctx = h.ctx().with_payload(item);
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let done = PostRun {
        ok: true,
        duration: Duration::from_secs(90),
        error: String::new(),
    };
    assert_eq!(
        h.run_hook("on_done", &ctx.clone().with_post_run(done)),
        Signal::Proceed
    );
    let error = "daemon.afk:9: command failed: cargo test — 日本 (exit status 1)\nsecond line";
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
            "echo claimed '7 ✓' 'card:7 ✓'".to_owned(),
            "echo done 'card:7 ✓' 'true' '1m30s'".to_owned(),
            format!("echo failed 'card:7 ✓' after '1s': {}", shell_quote(error)),
        ]
    );
}

/// `daemon.afk` with service `site` of `@test/kanban`'s `card` kind, every slot of which
/// echoes its name, then `line` over the card.
fn card_slots(line: &str) -> String {
    let slot = |head: &str, name: &str| format!("  {head} {{\n    $ echo {name} {line}\n  }}\n");
    [
        "import \"afkd\"\n\nimport \"@test/kanban\"\n\nsite :: service(kanban) {\n".to_owned(),
        slot("on_claim proc(card: kanban.Card)", "claim"),
        "  on_run proc(run: afkd.Run, card: kanban.Card) {\n    for label in card.labels {\n      $ echo label #{label}\n    }\n".to_owned(),
        format!("    $ echo run {line}\n    $ echo ran\n  }}\n"),
        slot("on_done proc(_: afkd.Run, card: kanban.Card, _: afkd.Outcome)", "done"),
        slot("on_fail proc(_: afkd.Run, card: kanban.Card, _: afkd.Outcome)", "fail"),
        slot("on_park proc(_: afkd.Run, card: kanban.Card, _: afkd.Outcome)", "park"),
        "}\n".to_owned(),
    ]
    .concat()
}

/// A card handed over by `@test/kanban` with `title`, `url` and `labels` as given, `None`
/// a field it left out.
fn card(title: Option<&str>, url: Option<&str>, labels: &[&str]) -> Payload {
    let text = |t: Option<&str>| t.map(|t| Value::Str(t.into()));
    let mut item = Item::new("c-7", "kanban:c-7");
    item.fields = BTreeMap::from([
        ("title".to_owned(), text(title)),
        ("url".to_owned(), text(url)),
        (
            "labels".to_owned(),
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
        "daemon.afk",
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
            "echo label 'bug'".to_owned(),
            "echo label '優先 ✓'".to_owned(),
            line("run"),
            "echo ran".to_owned(),
            line("done"),
            line("fail"),
            line("park"),
        ]
    );
}

#[test]
fn a_field_its_plugin_did_not_send_fails_the_run_naming_it() {
    let h = Harness::files(&[("daemon.afk", &card_slots("#{card.url}"))]);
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
    let h = Harness::files(&[("daemon.afk", &card_slots("#{card.title}"))]);
    let ctx = h.ctx().with_payload(card(Some(""), None, &[]));
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo run ''", "echo ran"]);
}

/// A sandbox that does not list the scratch dir still binds it read-write (reference
/// §8.1): the lowered policy carries the run's scratch dir as a deferred reference, and
/// the spawn chokepoint binds it against the run's own context
/// (the deferred-scratch rows of `afkd-sandbox`'s `compose_meets_every_level`).
#[test]
fn a_sandbox_omitting_scratch_still_binds_it() {
    let src = service(
        "$ echo unconfined\njailed work_jail {\n  $ touch #{run.scratch_dir}/x\n}",
        "work_jail :: jail {\n  read_only [ \"/usr/\" ]\n  network []\n}\n",
    );
    let h = Harness::files(&[("daemon.afk", &src)]);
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

// --- §9.3 agent sends and their replies ----------------------------------------------

/// A claude agent and a codex one, beside `site`.
const AGENTS: &str =
    "\nbuilder :: agent(claude) {\n  timeout 20m\n}\n\nreviewer :: agent(codex) {\n  timeout 5m\n}\n";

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
        text: text.to_owned(),
        session: session.map(str::to_owned),
        fields: BTreeMap::new(),
    }
}

#[test]
fn a_send_hands_the_agent_its_prompt_in_the_current_directory() {
    let h = Harness::new(
        "attempt := 2\nmatch ask builder(\"implement task/README.md\\ntry #{int.to_str(attempt)} — it's ünï 日本\") {\n  Ok(_) => $ echo worked\n  Err(e) => $ echo #{e.message}\n}",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    let tasks = h.worker.tasks();
    assert_eq!(tasks.len(), 1);
    let task = &tasks[0];
    assert_eq!(
        task.prompt,
        "implement task/README.md\ntry 2 — it's ünï 日本"
    );
    assert_eq!(
        (task.agent_name.as_str(), task.worker_kind.as_str()),
        ("builder", "claude")
    );
    assert_eq!(task.working_dir, PathBuf::from("/work"));
    assert_eq!(task.scratch_dir, Some(PathBuf::from("/scratch/run1")));
    assert_eq!(task.service_name.as_deref(), Some("site"));
    assert_eq!(h.commands.seen(), ["echo worked"]);
}

/// The reference §5.4 example: `review` declares its agent and its bound locally.
const REVIEW: &str = r#"
review :: proc(run: afkd.Run, diff: str) -> bool {
  critic :: agent(claude) {
    model  "opus"
    effort High
  }
  MAX_TRIES :: 3

  for _ in 0..<MAX_TRIES {
    r := ok(ask critic("is this diff safe to ship? #{diff}")) ?? ""
    if r == "yes" { return true }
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
        "approved := review(run, \"rename ünï — 日本\")\n$ echo #{bool.to_str(approved)}",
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

#[test]
fn a_sends_value_is_its_final_message_and_its_span_the_agents_duration() {
    // A finished send of an agent without a reply type gives its final message verbatim as
    // its value, multi-line and all, and its span (each read of the stepping clock is 2 s
    // on) is what the agent has spent; its node closes at that span. A failed send gives
    // the fallback.
    let mut h = Harness::new(
        "r := ask builder(\"is it safe?\")\n$ printf %s #{ok(r) ?? \"\"}\n$ echo #{duration.to_str(builder.duration)}\nf := ask builder(\"again\")\n$ printf %s #{ok(f) ?? \"(nil)\"}",
        AGENTS,
    );
    h.clock = SteppingClock::new([], Duration::from_secs(2));
    let text = "yes\n\nThe diff renames `ünï` — it's safe ✓ 日本";
    h.worker.push(finished(Some(3), None, text, None));
    h.worker.push(RunOutcome::no_reply());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'yes\n\nThe diff renames `ünï` — it'\\''s safe ✓ 日本'",
            "echo '2s'",
            "printf %s '(nil)'",
        ]
    );
    assert_eq!(h.closed("builder").1, 2000);
}

/// An agent (§9.3) and the types its calls reply with: a struct of each JSON type there is,
/// a map keyed by wide text, an optional field, and a list of the struct as the reply.
const FINDER: &str = "\nLevel :: enum { Low, High }\n\nBad_File :: struct { path: str, level: Level, lines: map[str, int], note: str? }\n\nfinder :: agent(claude) {\n  timeout 20m\n}\n";

#[test]
fn a_typed_reply_reads_as_the_calls_type() {
    // The task carries the shape, the reply decodes whole, and `match` reads its value: an
    // absent or `null` optional is nil, a map key keeps its wide text.
    let h = Harness::new(
        "match ask finder[list[Bad_File]](\"find the invalid files\") {\n  Ok(files) => {\n    for bad in files {\n      $ echo #{bad.path} #{str.from_enum(bad.level)} #{int.to_str(bad.lines[\"日本\"] ?? -1)} #{bad.note ?? \"none\"}\n    }\n    $ echo #{int.to_str(finder.turns)} #{int.to_str(len(files))}\n  }\n  Err(e) => fail(e.message)\n}",
        FINDER,
    );
    let text = r#"{"value":[{"path":"src/ünï.rs","level":"High","lines":{"日本":7,"a":1},"note":null},{"path":"docs/a b.md","level":"Low","lines":{},"note":"line one\nline two ✓"},{"path":"x","level":"Low","lines":{"日本":-3}}]}"#;
    h.worker.push(finished(Some(4), Some(0.5), text, None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'src/ünï.rs' 'High' '7' 'none'",
            "echo 'docs/a b.md' 'Low' '-1' 'line one\nline two ✓'",
            "echo 'x' 'Low' '-3' 'none'",
            "echo '4' '3'",
        ]
    );
    let tasks = h.worker.tasks();
    let shape = tasks[0]
        .reply
        .as_ref()
        .expect("the task carries the reply's shape");
    assert_eq!(shape.shown, "list[Bad_File]");
    assert_eq!(h.closed("finder").0, NodeStatus::Ok);
}

#[test]
fn a_local_agent_replies_with_its_calls_type() {
    // An agent declared inside the slot is hoisted, and its call's reply shape is the call's.
    let h = Harness::new(
        "counter :: agent(codex) {\n  timeout 5m\n}\nr := ask counter[map[str, int]](\"count the files — 日本\")\nm := ok(r) ?? {}\n$ echo #{int.to_str(m[\"日本\"] ?? 0)} #{int.to_str(len(m))}",
        "",
    );
    h.worker.push(finished(
        Some(1),
        None,
        r#"{"value":{"日本":3,"a":1}}"#,
        None,
    ));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '3' '2'"]);
    let tasks = h.worker.tasks();
    let shape = tasks[0].reply.as_ref().expect("the call carries its shape");
    assert_eq!(shape.shown, "map[str, int]");
}

/// What the tasks the worker was handed asked their reply to be, as the shape's `shown`
/// shows it, in order; `None` for text.
fn reply_types(h: &Harness) -> Vec<Option<String>> {
    h.worker
        .tasks()
        .into_iter()
        .map(|task| task.reply.map(|shape| shape.shown))
        .collect()
}

#[test]
fn a_call_that_names_its_reply_type_decodes_it() {
    // `ask agent[int](…)` sends `int`'s schema with that call alone and reads the reply as an
    // `int`, on a claude agent and on a codex one; a reply that does not fit is an `Err`.
    for agent in ["builder", "reviewer"] {
        let body = format!(
            "for _ in 0..<2 {{\n  match ask {agent}[int](\"1+1 — 日本\") {{\n    Ok(n) => $ echo #{{int.to_str(n + 1)}}\n    Err(e) => $ echo #{{e.message}}\n  }}\n}}"
        );
        let h = Harness::new(&body, AGENTS);
        h.worker
            .push(finished(Some(1), None, r#"{"value":2}"#, None));
        h.worker
            .push(finished(Some(1), None, r#"{"value":"two"}"#, None));
        assert_eq!(h.run(), Signal::Proceed, "{agent}");
        let seen = h.commands.seen();
        assert_eq!(seen[0], "echo '3'", "{agent}");
        assert!(
            seen[1].contains("the reply does not fit int"),
            "{agent}: {seen:?}"
        );
        assert_eq!(
            reply_types(&h),
            [Some("int".to_owned()), Some("int".to_owned())],
            "{agent}"
        );
    }
}

#[test]
fn a_call_without_brackets_replies_with_text() {
    let h = Harness::new(
        "r := ask builder(\"is it safe?\")\n$ printf %s #{ok(r) ?? \"\"}",
        AGENTS,
    );
    h.worker.push(finished(Some(1), None, "yes ✓", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["printf %s 'yes ✓'"]);
    assert_eq!(reply_types(&h), [None]);
}

#[test]
fn each_turn_of_a_session_names_its_own_reply_type() {
    // One conversation, three turns: `[int]`, `[list[str]]`, then none. Each task carries its
    // own reply type and each reply decodes as it.
    let h = Harness::new(
        "chat := claude.session(builder)\nmatch ask chat[int](\"how many?\") {\n  Ok(n) => $ echo #{int.to_str(n)}\n  Err(e) => $ echo #{e.message}\n}\nmatch ask chat[list[str]](\"which?\") {\n  Ok(names) => $ echo #{str.join(names, \"+\")}\n  Err(e) => $ echo #{e.message}\n}\nmatch ask chat(\"anything else?\") {\n  Ok(text) => $ echo #{text}\n  Err(e) => $ echo #{e.message}\n}",
        AGENTS,
    );
    h.worker
        .push(finished(Some(1), None, r#"{"value":2}"#, None));
    h.worker
        .push(finished(Some(1), None, r#"{"value":["a","日本"]}"#, None));
    h.worker
        .push(finished(Some(1), None, "no, that is all", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '2'", "echo 'a+日本'", "echo 'no, that is all'"]
    );
    assert_eq!(
        reply_types(&h),
        [Some("int".to_owned()), Some("list[str]".to_owned()), None]
    );
    let keys = session_keys(&h);
    assert!(keys[0].is_some(), "{keys:?}");
    assert_eq!(keys[0], keys[1]);
    assert_eq!(keys[1], keys[2]);
}

#[test]
fn a_proc_on_a_plain_agent_and_session_decodes_each_calls_type() {
    // The proc takes a plain `claude.Agent` and `claude.Session`, which carry no reply type:
    // each call in it names its own, and a call with none replies with text.
    let h = Harness::new(
        "chat := claude.session(builder)\n$ echo #{survey(builder, chat)}",
        &format!(
            "{AGENTS}\nsurvey :: proc(a: claude.Agent, s: claude.Session) -> str {{\n  n := ok(ask a[int](\"count\")) ?? 0\n  names := ok(ask s[list[str]](\"names\")) ?? []\n  text := ok(ask s(\"more\")) ?? \"\"\n  \"#{{int.to_str(n)}} #{{str.join(names, \"+\")}} #{{text}}\"\n}}\n"
        ),
    );
    h.worker
        .push(finished(Some(1), None, r#"{"value":2}"#, None));
    h.worker
        .push(finished(Some(1), None, r#"{"value":["a","日本"]}"#, None));
    h.worker.push(finished(Some(1), None, "that is all", None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '2 a+日本 that is all'"]);
    assert_eq!(
        reply_types(&h),
        [Some("int".to_owned()), Some("list[str]".to_owned()), None]
    );
}

#[test]
fn each_call_on_one_agent_names_its_own_reply_type() {
    // `[str]` asks for prose, with no schema; `[int]` with a `model` of its own sends `int`'s
    // schema and the model; `[list[Bad_File]]` sends the struct's. One agent, three types.
    let h = Harness::new(
        "match ask finder[str](\"describe them\") {\n  Ok(text) => $ echo #{text}\n  Err(e) => $ echo #{e.message}\n}\nmatch ask finder[int](\"how many?\", model=\"opus\") {\n  Ok(n) => $ echo #{int.to_str(n)}\n  Err(e) => $ echo #{e.message}\n}\nmatch ask finder[list[Bad_File]](\"find them\") {\n  Ok(files) => $ echo #{int.to_str(len(files))}\n  Err(e) => $ echo #{e.message}\n}",
        FINDER,
    );
    h.worker
        .push(finished(Some(1), None, "two files are stale", None));
    h.worker
        .push(finished(Some(1), None, r#"{"value":2}"#, None));
    h.worker.push(finished(
        Some(1),
        None,
        r#"{"value":[{"path":"a","level":"Low","lines":{}}]}"#,
        None,
    ));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'two files are stale'", "echo '2'", "echo '1'"]
    );
    assert_eq!(
        reply_types(&h),
        [
            None,
            Some("int".to_owned()),
            Some("list[Bad_File]".to_owned())
        ]
    );
    let models: Vec<Option<String>> = h
        .worker
        .tasks()
        .iter()
        .map(|task| {
            task.made
                .as_deref()
                .and_then(|agent| agent.settings.opt_scalar("model"))
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(models, [None, Some("opus".to_owned()), None]);
}

/// A reply that is not JSON, does not fit the type, that the agent gave up fitting or
/// answered in text instead is a failed send (§9.3): its result is an `Err` whose message
/// says where it falls short, it keeps the usage the agent spent, on the agent too, its node
/// closes failed with that usage, holding why, and the run goes on.
#[test]
fn a_reply_that_does_not_fit_is_a_failed_send_that_keeps_its_usage() {
    let unfit = |text: Option<&str>| RunOutcome::Unfit {
        turns: Some(4),
        cost: Some(0.5),
        tokens: Some(120),
        session: Some("5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2".into()),
        text: text.map(str::to_owned),
    };
    // What the agent said is trimmed, then cut to 200 characters, never inside one: the
    // head is 39, the filler 160, and the 200th is the wide `日`.
    let head = "Here are the invalid files: src/日本.rs\n\n";
    let long = format!("  \n{head}{}日本 is stale too.\n ", "a".repeat(160));
    let long_message = format!(
        r#"the agent answered in text instead of list[Bad_File]: "Here are the invalid files: src/日本.rs\n\n{}日…""#,
        "a".repeat(160)
    );
    let whole = format!("{head}{}\t ", "a".repeat(161));
    let whole_message = format!(
        r#"the agent answered in text instead of list[Bad_File]: "Here are the invalid files: src/日本.rs\n\n{}""#,
        "a".repeat(161)
    );
    let rows: [(RunOutcome, &str); 9] = [
        (
            finished(
                Some(4),
                Some(0.5),
                "Found two: src/ünï.rs and docs/a.md",
                Some("5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2"),
            ),
            "the reply is invalid JSON: expected value at line 1 column 1",
        ),
        (
            finished(
                Some(4),
                Some(0.5),
                r#"{"value":[{"path":"a","level":"Low","lines":{}},{"path":7,"level":"Low","lines":{}}]}"#,
                Some("5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2"),
            ),
            "the reply does not fit list[Bad_File]: value[1].path is a number, not a string",
        ),
        (
            finished(
                Some(4),
                Some(0.5),
                r#"{"value":[{"path":"a","level":"Low","lines":{"日本":1.5}}]}"#,
                Some("5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2"),
            ),
            "the reply does not fit list[Bad_File]: value[0].lines[\"日本\"] is 1.5, not an int",
        ),
        (
            finished(
                Some(4),
                Some(0.5),
                r#"[{"path":"a","level":"Low","lines":{}}]"#,
                Some("5c3e0bd6-1f47-5a8e-9b2d-7e61f0a4c9d2"),
            ),
            "the reply does not fit list[Bad_File]: the document is an array, not an object",
        ),
        (
            unfit(None),
            "the agent gave up fitting its reply to list[Bad_File]",
        ),
        // What the agent answered in text instead stays on one line, escaped as JSON
        // writes a string.
        (
            unfit(Some(
                "Here are the invalid files: src/ünï.rs\n\nBoth \"look\" stale.",
            )),
            r#"the agent answered in text instead of list[Bad_File]: "Here are the invalid files: src/ünï.rs\n\nBoth \"look\" stale.""#,
        ),
        (unfit(Some(&long)), &long_message),
        (unfit(Some(&whole)), &whole_message),
        (
            unfit(Some("  \n")),
            "the agent answered with empty text instead of list[Bad_File]",
        ),
    ];
    for (outcome, message) in rows {
        let h = Harness::new(
            "match ask finder[list[Bad_File]](\"find the invalid files\") {\n  Ok(_) => $ echo fits\n  Err(e) => $ echo #{e.message}\n}\n$ echo #{int.to_str(finder.turns)} #{float.to_str(finder.cost)}",
            FINDER,
        );
        h.worker.push(outcome);
        let body = Harness::slot(h.service("site").on_trigger.as_ref());
        let ctx = h.ctx();
        let facts = h.interp(&h.commands).run(&body, &ctx);
        assert_eq!(facts.outcome, Signal::Proceed, "{message}");
        assert_eq!((facts.cost, facts.turns), (0.5, Some(4)), "{message}");
        assert_eq!(
            h.commands.seen(),
            [
                format!("echo {}", shell_quote(message)),
                "echo '4' '0.5'".to_owned(),
            ],
            "{message}"
        );
        let closed = h.events().into_iter().find_map(|ev| match ev {
            TraceEvent::Closed {
                status,
                cost,
                turns,
                ..
            } => Some((status, cost, turns)),
            _ => None,
        });
        assert_eq!(
            closed,
            Some((NodeStatus::Failed, Some(0.5), Some(4))),
            "{message}"
        );
        // The agent's node says why the reply does not fit, once.
        assert_eq!(
            failures_of(&h),
            [(Some(1), format!("reply does not fit: {message}"))],
            "{message}"
        );
    }
}

/// A send that does not finish gives an `Err` whose message says why (§9.3), and so does a
/// reply that does not fit the call's type.
#[test]
fn a_failed_send_reaches_err_with_its_message() {
    let h = Harness::new(
        "for _ in 0..<7 {\n  match ask builder(\"go\") {\n    Ok(_) => $ echo worked\n    Err(e) => $ echo #{e.message}\n  }\n}",
        AGENTS,
    );
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::CutShort);
    h.worker.push(RunOutcome::no_reply());
    h.worker.push(RunOutcome::NoReply {
        reason: Some(
            "Failed to authenticate. API Error: 401 OAuth access token is invalid.".to_owned(),
        ),
    });
    h.worker.push(RunOutcome::Unfinished);
    h.worker.push(RunOutcome::Abandoned { pending: 2 });
    // The seventh finds the script empty: the worker's own error.
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo worked",
            // The agent's own `timeout`, in the language's spelling.
            "echo 'timed out after 20m'",
            "echo 'no reply'",
            // The provider's own reason, after the fixed words.
            "echo 'no reply: Failed to authenticate. API Error: 401 OAuth access token is invalid.'",
            "echo 'stopped at its turn limit'",
            "echo 'ended with 2 background tasks running'",
            "echo 'mock worker has no scripted outcome left for this task'",
        ]
    );
    assert_eq!(h.worker.tasks().len(), 7);

    let h = Harness::new(
        "match ask finder[list[Bad_File]](\"find the invalid files — 日本\") {\n  Ok(files) => $ echo #{int.to_str(len(files))}\n  Err(e) => $ echo #{e.message}\n}",
        FINDER,
    );
    let text = r#"{"value":[{"path":"src/ünï.rs","level":"Urgent","lines":{}}]}"#;
    h.worker.push(finished(Some(2), Some(0.25), text, None));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'the reply does not fit list[Bad_File]: value[0].level is \"Urgent\", not one of \"Low\", \"High\"'"]
    );
}

/// Agents (§9.3) whose calls reply with enums with members that carry values (§5.2): a
/// list, a string, several values, and a struct.
const VERDICTS: &str = "\nVerdict :: enum { Approve, Change(list[str]), Reject(str) }\n\nRan :: struct { sha: str, took: int }\n\nBuild :: enum { Queued, Running(int), Failed(str, int), Done(Ran) }\n\nreviewer :: agent(claude) {\n  timeout 20m\n}\n\nbuilder :: agent(codex) {\n  timeout 20m\n}\n";

#[test]
fn a_typed_reply_decodes_into_the_member_it_names() {
    // Each reply reaches the arm of the member it names, which reads the values it carries;
    // one that names no member is an `Err` that says where it falls short.
    let h = Harness::new(
        "for _ in 0..<5 {\n  match ask reviewer[Verdict](\"review the diff — 日本\") {\n    Ok(verdict) => {\n      match verdict {\n        Approve => $ echo approve\n        Change(items) => {\n          for item in items {\n            $ echo change #{item}\n          }\n        }\n        Reject(why) => $ echo reject #{why}\n      }\n    }\n    Err(e) => $ echo #{e.message}\n  }\n}",
        VERDICTS,
    );
    for text in [
        r#"{"value":"Approve"}"#,
        r#"{"value":{"Change":["rename x","line one\nline two ✓"]}}"#,
        r#"{"value":{"Reject":"it breaks ünï paths"}}"#,
        r#"{"value":"Merge"}"#,
        r#"{"value":{"Merge":["x"]}}"#,
    ] {
        h.worker.push(finished(Some(1), Some(0.25), text, None));
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo approve",
            "echo change 'rename x'",
            "echo change 'line one\nline two ✓'",
            "echo reject 'it breaks ünï paths'",
            "echo 'the reply does not fit Verdict: value is \"Merge\", not \"Approve\", or an object keyed by \"Change\" or \"Reject\"'",
            "echo 'the reply does not fit Verdict: value.Merge is not a member of Verdict that carries values; those are \"Change\" and \"Reject\"'",
        ]
    );

    let h = Harness::new(
        "for _ in 0..<5 {\n  b := ok(ask builder[Build](\"build it\")) ?? Build.Queued\n  match b {\n    Queued => $ echo queued\n    Running(lane) => $ echo running #{int.to_str(lane)}\n    Failed(why, code) => $ echo failed #{why} #{int.to_str(code)}\n    Done(ran) => $ echo done #{ran.sha} #{int.to_str(ran.took)}\n  }\n}",
        VERDICTS,
    );
    for text in [
        r#"{"value":{"Failed":{"0":"red","1":101}}}"#,
        r#"{"value":{"Running":2}}"#,
        r#"{"value":{"Done":{"sha":"6ac7e1f","took":95}}}"#,
        r#"{"value":"Queued"}"#,
        // A misfit falls back to the `??`.
        r#"{"value":{"Failed":{"0":"red"}}}"#,
    ] {
        h.worker.push(finished(Some(1), None, text, None));
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo failed 'red' '101'",
            "echo running '2'",
            "echo done '6ac7e1f' '95'",
            "echo queued",
            "echo queued",
        ]
    );
}

/// §7.9: a send never fails the run, whatever shape it takes. On its own it drops its
/// result, a failed one too, though its node still records the failure; matched, the
/// `Err` arm reads the error; read through `??`, the fallback is taken; and on a keyed
/// session, matched and then unused, both tasks still carry the session's key.
#[test]
fn a_failed_send_never_fails_the_run() {
    struct Row {
        body: &'static str,
        rest: &'static str,
        replies: &'static [fn() -> RunOutcome],
        seen: &'static [&'static str],
        check: fn(&Harness),
    }
    let rows = [
        Row {
            body: "_ = ask builder(\"fix the build ✓\")\n$ echo next",
            rest: AGENTS,
            replies: &[RunOutcome::no_reply],
            seen: &["echo next"],
            check: |h| assert_eq!(h.closed("builder").0, NodeStatus::Failed),
        },
        Row {
            body: "r := ask builder(\"fix it\")\nmatch r {\n  Ok(_) => $ echo fixed\n  Err(e) => $ echo #{e.message}\n}",
            rest: AGENTS,
            replies: &[|| RunOutcome::CutShort],
            seen: &["echo 'timed out after 20m'"],
            check: |_| {},
        },
        Row {
            body: "if (ok(ask builder(\"fix it\")) ?? \"\") != \"\" {\n  $ echo yes\n} else {\n  $ echo no\n}",
            rest: AGENTS,
            replies: &[|| RunOutcome::Unfinished],
            seen: &["echo no"],
            check: |_| {},
        },
        Row {
            body: "chat := codex.session(reviewer, key=\"review ✓\")\nmatch ask chat(\"assigned\") {\n  Ok(_) => $ echo worked\n  Err(e) => $ echo failed #{e.message}\n}\n_ = ask chat(\"unused\")\n$ echo after",
            rest: CODERS,
            replies: &[|| RunOutcome::Unfinished, RunOutcome::no_reply],
            seen: &["echo failed 'stopped at its turn limit'", "echo after"],
            check: |h| {
                assert_eq!(
                    session_keys(h),
                    [Some("review ✓".to_owned()), Some("review ✓".to_owned())]
                );
            },
        },
    ];
    for row in rows {
        let h = Harness::new(row.body, row.rest);
        for reply in row.replies {
            h.worker.push(reply());
        }
        assert_eq!(h.run(), Signal::Proceed, "{}", row.body);
        assert_eq!(h.commands.seen(), row.seen, "{}", row.body);
        (row.check)(&h);
    }
}

/// §9.4's three modes, as the key each agent's worker keeps its conversation under and
/// the `(service, agent, claim)` triple the claude and codex workers fold it with
/// (`plan_session`, whose own tests pin the folding per mode): `Fresh` has no key, a cold
/// start every send; `Per_Item` is the claim's thread; `Shared` is one constant key.
#[test]
fn session_fresh_per_item_and_shared_key_by_service_and_agent() {
    let src = service(
        "a := ask cold(\"one\")\nb := ask groomer(\"two\")\nc := ask keeper(\"three\")\n$ echo #{ok(a) ?? \"\"} #{ok(b) ?? \"\"} #{ok(c) ?? \"\"}",
        "",
    )
    .replacen(
        '\n',
        "\n\nimport \"@test/kanban\"\nimport \"ai:claude\"\nimport \"ai:codex\"\n",
        1,
    )
    .replacen("service(manual)", "service(kanban)", 1)
    .replacen(
        "on_run proc(run: afkd.Run)",
        "on_run proc(run: afkd.Run, card: kanban.Card)",
        1,
    )
        + "\ncold :: agent(claude) {\n  session Fresh\n}\n\ngroomer :: agent(claude) {\n  session Per_Item\n}\n\nkeeper :: agent(codex) {\n  session Shared\n}\n";
    let h = Harness::files(&[("daemon.afk", &src)]);
    let session = |name: &str| {
        let agent = h.config.agents.iter().find(|a| a.name == name).unwrap();
        agent.settings.scalar("session").ok().map(str::to_owned)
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
    let claim = Some("card 42: fix ünï".to_owned());
    let site = Some("site".to_owned());
    assert_eq!(
        sent,
        [
            (site.clone(), "cold".to_owned(), claim.clone()),
            (site.clone(), "groomer".to_owned(), claim.clone()),
            (site, "keeper".to_owned(), claim),
        ]
    );
}

// --- §9.5 session values ----------------------------------------------------------------

/// The claude agent `coder` and the codex agent `reviewer`, beside `site`.
const CODERS: &str =
    "\ncoder :: agent(claude) { timeout 20m }\n\nreviewer :: agent(codex) { timeout 5m }\n";

/// The session key each task the worker was handed carried, in order.
fn session_keys(h: &Harness) -> Vec<Option<String>> {
    h.worker
        .tasks()
        .into_iter()
        .map(|task| task.session)
        .collect()
}

/// A context for run `run` of `site`, as [`Harness::ctx`] makes run1's, in `jail unconfined`.
fn run_ctx(run: &str) -> RunContext {
    RunContext::new("/work", format!("/scratch/{run}"), RunToken::new(run))
        .with_service("site")
        .with_unconfined()
}

/// The reference §7.5 example over `@test/kanban`: two sends on `chat`, a third through
/// `review`, one on `memory` keyed by the card, and a plain send. Each task carries its
/// conversation's key and the plain one none, so the agent's setting decides it.
#[test]
fn a_session_continues_its_conversation_and_a_plain_send_is_unaffected() {
    let src = r#"import "afkd"
import "ai:claude"
import "@test/kanban"

coder :: agent(claude) {
  model "opus"
}

site :: service(kanban) {
  jail unconfined
  on_claim proc(card: kanban.Card) {
    chat := claude.session(coder)                 // a new conversation
    _ = ask chat("read task/README.md and plan the change")
    _ = ask chat(`
      now implement the plan — 計画を実装する
      and run the tests
      `
    )
    review(chat)

    memory := claude.session(coder, key=card.key)     // resume the card's conversation across runs
    _ = ask memory("the reviewer asked for changes, apply them")

    _ = ask coder("summarise the repo")              // a call to the agent is unchanged
  }
  on_run proc(run: afkd.Run, card: kanban.Card) {
    $ true
  }
}

review :: proc(chat: claude.Session) {
  match ask chat("list the risks in what you just wrote") {
    Ok(_) => { }
    Err(e) => fail(e.message)
  }
}
"#;
    let h = Harness::files(&[("daemon.afk", src)]);
    let mut item = Item::new("c-7", "kanban:c-7 ✓ 日本");
    item.plugin = "@test/kanban".into();
    item.handle = "Card".into();
    let ctx = h.ctx().with_payload(Payload::Item(item));
    for _ in 0..5 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let chat = Some("run1/session-1".to_owned());
    assert_eq!(
        session_keys(&h),
        [
            chat.clone(),
            chat.clone(),
            chat,
            Some("kanban:c-7 ✓ 日本".to_owned()),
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
        "chat := claude.session(coder)\nagain := claude.session(coder)\nmemory := claude.session(coder, key=\"notes — メモ ✓\")\nnone := claude.session(coder, key=nil)\npassed := open_with()\n_ = ask chat(\"one\")\n_ = ask again(\"two\")\n_ = ask memory(\"three\")\n_ = ask none(\"four\")\n_ = ask passed(\"five\")",
        &format!("{CODERS}\nopen_with :: proc(key: str? = nil) -> claude.Session {{\n  return claude.session(coder, key=key)\n}}\n"),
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
    let key = |k: &str| Some(k.to_owned());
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
        "a := claude.session(coder)\nparallel {\n  _ = ask (open())(\"in a branch\")\n  _ = ask (open())(\"in another\")\n}\n_ = ask a(\"after\")\n_ = ask (open())(\"from a proc\")",
        &format!("{CODERS}\nopen :: proc() -> claude.Session {{\n  return claude.session(coder)\n}}\n"),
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
        "key := \"\"\nnotes := claude.session(coder, key=key)\n_ = ask notes(\"never sent\")",
        CODERS,
    );
    assert_eq!(
        h.run(),
        h.fault(
            "session(coder, key=key)",
            "claude.session: the key is empty"
        )
    );
    assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
}

/// A session opens for `quill`, a declared kind the engine knows nothing of: its sends carry
/// their conversation's key to quill's worker, keyed, bare and on a made agent alike, and an
/// empty key's fault names the call's own kind.
#[test]
fn a_session_opens_for_any_declared_kind_that_has_one() {
    let h = Harness::new(
        "chat := quill.session(scribe, key=\"notes — メモ ✓\")\n_ = ask chat(\"one\")\n_ = ask chat(\"two\")\nfresh := quill.session(scribe)\n_ = ask fresh(\"three\")\nlocal := quill.agent(timeout=1m)\n_ = ask (quill.session(local))(\"four\")\n_ = ask scribe(\"five\")",
        "\nscribe :: agent(quill) { timeout 5m }\n",
    );
    for _ in 0..5 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run(), Signal::Proceed);
    let key = |k: &str| Some(k.to_owned());
    assert_eq!(
        session_keys(&h),
        [
            key("notes — メモ ✓"),
            key("notes — メモ ✓"),
            key("run1/session-1"),
            key("run1/session-2"),
            None,
        ]
    );
    let tasks = h.worker.tasks();
    assert!(
        tasks.iter().all(|task| task.worker_kind == "quill"),
        "every send goes to quill's worker: {tasks:?}"
    );
    let names: Vec<&str> = tasks.iter().map(|task| task.agent_name.as_str()).collect();
    assert_eq!(
        names,
        [
            "scribe",
            "scribe",
            "scribe",
            "site::on_run::local",
            "scribe"
        ]
    );

    let h = Harness::new(
        "key := \"\"\nnotes := quill.session(scribe, key=key)\n_ = ask notes(\"never sent\")",
        "\nscribe :: agent(quill) { timeout 5m }\n",
    );
    assert_eq!(
        h.run(),
        h.fault(
            "session(scribe, key=key)",
            "quill.session: the key is empty"
        )
    );
    assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
}

#[test]
fn a_session_value_is_its_conversation_wherever_it_is_held() {
    // Two session values are equal when they are one conversation: a copy, and two
    // handles opened on one key for one agent, but not two opened bare, nor one key for
    // two agents. Held in a map or a struct field, a session sends on the same
    // conversation.
    let h = Harness::new(
        "a := claude.session(coder)\ncopy := a\nb := claude.session(coder)\nk1 := claude.session(coder, key=\"notes\")\nk2 := claude.session(coder, key=\"notes\")\nother := claude.session(critic, key=\"notes\")\nboth := [a, k1]\n$ echo #{bool.to_str(a == copy)} #{bool.to_str(a == b)} #{bool.to_str(k1 == k2)} #{bool.to_str(k1 == other)} #{bool.to_str(list.contains(both, b))} #{bool.to_str(list.contains(both, k2))}\nby_name := { first: a }\npair := Pair{ chat: a, label: \"naïve — 素朴\" }\n_ = ask a(\"one\")\n_ = ask (by_name[\"first\"] ?? a)(\"two\")\n_ = ask pair.chat(\"three\")\n$ echo #{bool.to_str(pair.chat == a)} #{pair.label}",
        &format!("{CODERS}\ncritic :: agent(claude) {{ timeout 5m }}\n\nPair :: struct {{\n  chat: claude.Session,\n  label: str,\n}}\n"),
    );
    for _ in 0..3 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'false' 'true' 'false' 'false' 'true'",
            "echo 'true' 'naïve — 素朴'"
        ]
    );
    let chat = Some("run1/session-1".to_owned());
    assert_eq!(session_keys(&h), [chat.clone(), chat.clone(), chat]);
}

#[test]
fn a_local_agent_runs_with_the_settings_its_call_was_made_with() {
    // `writer := claude.agent(model=model, effort=effort)` in a proc: each call makes it
    // with the values it was passed, which ride on the task under the local's identity,
    // through a parameter and a session as well. A local of values known at load is the
    // agent the load declared, as a `::` one is.
    let h = Harness::new(
        "$ echo #{pick(\"claude-sonnet-5 — 日本 ✓\")} #{pick(\"opus\")}\nplain := claude.agent(model=\"haiku\")\n_ = ask plain(\"hi\")",
        "\npick :: proc(model: str) -> str {\n  effort := claude.Effort.High\n  writer := claude.agent(model=model, effort=effort, timeout=5m)\n  consult(writer)\n  chat := claude.session(writer)\n  _ = ask chat(\"again\")\n  return ok(ask writer(\"write one line about #{model}\")) ?? fail(\"no line\")\n}\n\nconsult :: proc(a: claude.Agent) {\n  _ = ask a(\"through a parameter\")\n}\n",
    );
    for _ in 0..7 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run(), Signal::Proceed);
    let tasks = h.worker.tasks();
    let made: Vec<(&str, Option<&str>, Option<&str>)> = tasks
        .iter()
        .map(|task| {
            let made = task.made.as_deref();
            (
                task.agent_name.as_str(),
                made.and_then(|agent| agent.settings.opt_scalar("model")),
                made.and_then(|agent| agent.settings.opt_scalar("effort")),
            )
        })
        .collect();
    let sonnet = (
        "pick::writer",
        Some("claude-sonnet-5 — 日本 ✓"),
        Some("high"),
    );
    let opus = ("pick::writer", Some("opus"), Some("high"));
    assert_eq!(
        made,
        [
            sonnet,
            sonnet,
            sonnet,
            opus,
            opus,
            opus,
            ("site::on_run::plain", None, None)
        ]
    );
    // The deadline known at load is the made agent's too.
    assert!(tasks[..6].iter().all(|task| task
        .made
        .as_ref()
        .is_some_and(|agent| agent.timeout == Duration::from_secs(300))));
    let chat = |n: u32| Some(format!("run1/session-{n}"));
    assert_eq!(
        session_keys(&h),
        [None, chat(1), None, None, chat(2), None, None]
    );
    // Each send is an `Agent` node labelled with the local's identity, `pick::writer`, which
    // the worker is handed too, and `site::on_run::plain` for the one in the slot.
    let agents: Vec<String> = h
        .opened()
        .into_iter()
        .filter(|(_, _, kind, _)| *kind == NodeKind::Agent)
        .map(|(_, _, _, label)| label)
        .collect();
    assert_eq!(agents.len(), 7);
    assert!(
        agents[..6].iter().all(|label| label == "pick::writer"),
        "{agents:?}"
    );
    assert_eq!(agents[6], "site::on_run::plain");
}

#[test]
fn a_local_agent_whose_timeout_is_no_time_fails_the_run_when_it_is_made() {
    let h = Harness::new(
        "t := 0s\nwriter := claude.agent(model=\"opus\", timeout=t)\n_ = ask writer(\"never sent\")",
        "",
    );
    assert_eq!(
        h.run(),
        h.fault("writer := claude.agent", "timeout must be longer than 0s")
    );
    assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
}

#[test]
fn a_local_agent_whose_allow_rule_refuses_nothing_fails_the_run_when_it_is_made() {
    // The rule is known only when the run makes the agent, so the checker cannot see it;
    // the made agent fails with the words the checker would have used.
    let h = Harness::new(
        "rules := [ \"Read\", \"Bash(make — 日本 *)\" ]\nwriter := claude.agent(permission_mode=Bypass_Permissions, allow=rules)\n_ = ask writer(\"never sent\")",
        "",
    );
    assert_eq!(
        h.run(),
        h.fault(
            "writer := claude.agent",
            "under Bypass_Permissions the rule \"Bash(make — 日本 *)\" refuses nothing"
        )
    );
    assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
}

/// The claude agent `coder` and the codex agent `reviewer` with a model and an effort each,
/// and `consult`, which asks an agent it is passed with settings of its own, then without.
const TUNED: &str = "\ncoder :: agent(claude) { model \"sonnet\"; effort Medium; timeout 20m }\n\nreviewer :: agent(codex) { model \"gpt-5.1-codex\"; effort Low }\n\nconsult :: proc(a: claude.Agent) {\n  _ = ask a(\"through a parameter\", model=\"claude-opus-5 — 日本 ✓\", effort=Max)\n  _ = ask a(\"again\")\n}\n";

#[test]
fn a_call_sets_its_own_model_and_effort_for_that_call_alone() {
    // A call with `model` and `effort` runs the agent with them, under its own name; the
    // next call without them runs it as declared, or as a local's call made it. On a
    // session, the conversation is the same either way.
    let h = Harness::new(
        "_ = ask coder(\"one\", model=\"opus\", effort=High)\n_ = ask coder(\"two\")\n_ = ask reviewer(\"three\", model=\"gpt-5.1-codex-mini\", effort=Xhigh)\n_ = ask reviewer(\"four\")\nconsult(coder)\nchat := claude.session(coder, key=\"notes — メモ\")\n_ = ask chat(\"five\", effort=Low)\n_ = ask chat(\"six\")\ne := claude.Effort.Low\nlocal := claude.agent(model=\"haiku\", effort=e)\n_ = ask local(\"seven\", effort=High)\n_ = ask local(\"eight\")",
        TUNED,
    );
    for _ in 0..10 {
        h.worker.push(RunOutcome::finished());
    }
    assert_eq!(h.run(), Signal::Proceed);
    let tasks = h.worker.tasks();
    let made: Vec<(&str, &str, Option<&str>, Option<&str>)> = tasks
        .iter()
        .map(|task| {
            let made = task.made.as_deref();
            (
                task.agent_name.as_str(),
                task.prompt.as_str(),
                made.and_then(|agent| agent.settings.opt_scalar("model")),
                made.and_then(|agent| agent.settings.opt_scalar("effort")),
            )
        })
        .collect();
    assert_eq!(
        made,
        [
            ("coder", "one", Some("opus"), Some("high")),
            ("coder", "two", None, None),
            (
                "reviewer",
                "three",
                Some("gpt-5.1-codex-mini"),
                Some("xhigh")
            ),
            ("reviewer", "four", None, None),
            (
                "coder",
                "through a parameter",
                Some("claude-opus-5 — 日本 ✓"),
                Some("max")
            ),
            ("coder", "again", None, None),
            ("coder", "five", Some("sonnet"), Some("low")),
            ("coder", "six", None, None),
            ("site::on_run::local", "seven", Some("haiku"), Some("high")),
            ("site::on_run::local", "eight", Some("haiku"), Some("low")),
        ]
    );
    // The rest of the agent rides along: its deadline, and its kind.
    assert!(tasks.iter().all(|task| task
        .made
        .as_ref()
        .is_none_or(|agent| agent.worker_kind == task.worker_kind)));
    assert_eq!(
        tasks[0].made.as_ref().map(|agent| agent.timeout),
        Some(Duration::from_mins(20))
    );
    let notes = Some("notes — メモ".to_owned());
    assert_eq!(
        session_keys(&h)[6..8],
        [notes.clone(), notes],
        "one conversation"
    );
}

#[test]
fn a_call_with_a_timeout_times_out_at_it() {
    // `coder` is given 20m; a call that sets 50ms times out at it, and the next call has
    // the agent's own deadline again.
    let h = Harness::new(
        "r := ask coder(\"slow\", timeout=50ms)\nagain := ask coder(\"again\")\nmatch r {\n  Ok(_) => $ echo finished\n  Err(e) => $ echo #{e.message}\n}\nmatch again {\n  Ok(_) => $ echo finished\n  Err(e) => $ echo #{e.message}\n}",
        TUNED,
    );
    h.worker.set_dwell(Duration::from_millis(300));
    h.worker.push(RunOutcome::finished());
    h.worker.push(RunOutcome::finished());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'timed out after 50ms'", "echo finished"]
    );
    let tasks = h.worker.tasks();
    assert_eq!(
        tasks[0].made.as_ref().map(|agent| agent.timeout),
        Some(Duration::from_millis(50))
    );
    assert_eq!(tasks[1].made, None);
}

#[test]
fn a_call_timeout_known_when_it_runs_must_be_above_0s() {
    let h = Harness::new("t := 0s\n_ = ask coder(\"never sent\", timeout=t)", TUNED);
    assert_eq!(
        h.run(),
        h.fault("coder(\"never sent\"", "timeout must be longer than 0s")
    );
    assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
}

#[test]
fn sends_on_one_conversation_run_one_at_a_time() {
    // Two sends on one conversation take turns, even from `parallel` branches: on one session
    // value, and on two handles opened on one key. (A third handle, the same key for
    // another agent, is another conversation.)
    let critic = format!("{CODERS}\ncritic :: agent(claude) {{ timeout 5m }}\n");
    let rows = [
        "chat := claude.session(coder)\nparallel {\n  _ = ask chat(\"a ✓\")\n  _ = ask chat(\"b ✓\")\n}",
        "x := claude.session(coder, key=\"notes\")\ny := claude.session(coder, key=\"notes\")\n_z := claude.session(critic, key=\"notes\")\nparallel {\n  _ = ask x(\"a\")\n  _ = ask y(\"b\")\n}",
    ];
    for body in rows {
        let h = Harness::new(body, &critic);
        h.worker.set_dwell(Duration::from_millis(100));
        h.worker.push(RunOutcome::finished());
        h.worker.push(RunOutcome::finished());
        assert_eq!(h.run(), Signal::Proceed, "{body}");
        assert_eq!(h.worker.peak_in_flight(), 1, "{body}");
        let keys = session_keys(&h);
        assert_eq!(keys.len(), 2, "{body}");
        assert_eq!(keys[0], keys[1], "{body}: one conversation");
    }
}

#[test]
fn a_cancelled_branch_waiting_on_a_session_does_not_send() {
    // One branch's send is in the worker, holding the conversation, while the other
    // waits its turn; the run is stopped then. The waiting send ends `stopped` and the
    // worker never sees it, though it got the conversation once the first was done.
    let h = Harness::new(
        "chat := claude.session(coder)\nparallel {\n  _ = ask chat(\"a ✓\")\n  _ = ask chat(\"b ✓\")\n}",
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
        "chat(\"b ✓\")"
    } else {
        "chat(\"a ✓\")"
    };
    assert_eq!(signal, h.fault(waiting, "stopped"));
}

#[test]
fn a_send_is_an_agent_node_whose_usage_folds_into_the_run() {
    let h = Harness::new(
        "_ = ask builder(\"top\")\nconsult()",
        &format!("{AGENTS}\nconsult :: proc() {{\n  _ = ask reviewer(\"from a proc\")\n  $ echo #{{int.to_str(reviewer.turns)}}\n}}\n"),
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
            (NodeKind::Workflow, "consult()"),
            (NodeKind::Agent, "reviewer"),
            (NodeKind::Cmd, "echo '1'"),
        ]
    );
    // An agent node's detail is its prompt's first line.
    assert_eq!(h.detail("builder"), "top");
    assert_eq!(h.detail("reviewer"), "from a proc");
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

/// What `finished_spending(7, 0.4375, 18 342)` closes a node with.
const SEVEN_TURNS: (Option<f64>, Option<u32>, Option<u64>) = (Some(0.4375), Some(7), Some(18_342));

#[test]
fn a_proc_node_closes_with_the_usage_of_its_sends() {
    let h = Harness::new(
        "relay()",
        &format!("{AGENTS}\nrelay :: proc() {{\n  _ = ask builder(\"from a proc\")\n}}\n"),
    );
    h.worker
        .push(finished_spending(Some(7), Some(0.4375), Some(18_342)));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.usage("builder"), SEVEN_TURNS);
    assert_eq!(h.usage("relay()"), SEVEN_TURNS);
}

#[test]
fn a_jailed_node_closes_with_the_usage_of_its_sends() {
    for jail in ["box", "unconfined"] {
        let h = Harness::new(
            "wrap()",
            &format!(
                "{AGENTS}\nbox :: jail {{\n  network []\n}}\nwrap :: proc() {{\n  jailed {jail} {{\n    _ = ask builder(\"ünï 日本\")\n  }}\n}}\n"
            ),
        );
        h.worker
            .push(finished_spending(Some(7), Some(0.4375), Some(18_342)));
        let facts = h.facts(&h.ctx());
        assert_eq!(facts.outcome, Signal::Proceed, "{jail}");
        assert_eq!(h.usage("builder"), SEVEN_TURNS, "{jail}");
        assert_eq!(h.usage(jail), SEVEN_TURNS, "{jail}");
        assert_eq!(h.usage("wrap()"), SEVEN_TURNS, "{jail}");
        assert_eq!(
            (facts.cost, facts.turns, facts.tokens),
            (0.4375, Some(7), Some(18_342)),
            "{jail}"
        );
    }
}

#[test]
fn a_worktree_node_closes_with_the_usage_of_its_sends() {
    let h = Harness::new(
        "with git.worktree(\"main\") {\n  _ = ask builder(\"fix the ünï 日本 test\")\n}",
        AGENTS,
    );
    h.worker
        .push(finished_spending(Some(7), Some(0.4375), Some(18_342)));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.usage("git.worktree(\"main\")"), SEVEN_TURNS);
}

#[test]
fn a_parallel_and_its_branch_close_with_the_usage_of_their_sends() {
    let h = Harness::new("parallel {\n  _ = ask builder(\"ünï 日本\")\n}", AGENTS);
    h.worker
        .push(finished_spending(Some(7), Some(0.4375), Some(18_342)));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.usage("builder"), SEVEN_TURNS);
    assert_eq!(h.usage("parallel"), SEVEN_TURNS);
    assert_eq!(h.usage("branch 1"), SEVEN_TURNS);
}

#[test]
fn branches_carry_their_own_sends_usage_and_their_parents_the_sum() {
    let h = Harness::new(
        "with git.worktree(\"main\") {\n  fan()\n}",
        &format!(
            "{AGENTS}\nfan :: proc() {{\n  parallel {{\n    _ = ask builder(\"a — 日本\")\n    _ = ask reviewer(\"b ✓\")\n  }}\n}}\n"
        ),
    );
    // One send reports no cost, the other no tokens.
    h.worker
        .push(finished_spending(Some(4), None, Some(12_480)));
    h.worker.push(finished_spending(Some(2), Some(0.375), None));
    let facts = h.facts(&h.ctx());
    assert_eq!(facts.outcome, Signal::Proceed);

    // Whichever envelope each agent got, its branch closes with the usage of the send under it.
    let opened = h.opened();
    let mut branches = Vec::new();
    for branch in ["branch 1", "branch 2"] {
        let (id, ..) = h.node(branch);
        let sends: Vec<&str> = opened
            .iter()
            .filter(|(_, parent, kind, _)| *parent == Some(id) && *kind == NodeKind::Agent)
            .map(|(.., label)| label.as_str())
            .collect();
        let [send] = sends.as_slice() else {
            panic!("one send under {branch}: {sends:?}");
        };
        assert_eq!(h.usage(branch), h.usage(send), "{branch}");
        branches.push(h.usage(branch));
    }
    branches.sort_by_key(|(_, turns, _)| *turns);
    assert_eq!(
        branches,
        [(Some(0.375), Some(2), None), (None, Some(4), Some(12_480))]
    );

    let sum = (Some(0.375), Some(6), Some(12_480));
    assert_eq!(h.usage("parallel"), sum);
    assert_eq!(h.usage("fan()"), sum);
    assert_eq!(h.usage("git.worktree(\"main\")"), sum);
    assert_eq!(
        (facts.cost, facts.turns, facts.tokens),
        (0.375, Some(6), Some(12_480))
    );
}

#[test]
fn a_node_with_no_send_under_it_closes_with_no_usage() {
    let h = Harness::new(
        "quiet()\nwith git.worktree(\"main\") {\n  $ echo b\n}\njailed box {\n  $ echo c\n}\nwith queue(heavy) {\n  $ echo d\n}\nwith fs.temp_dir() {\n  $ echo e\n}\nwith fs.lock(\"build.lock\") {\n  $ echo f\n}",
        "heavy :: queue { capacity 1 }\nbox :: jail {\n  network []\n}\nquiet :: proc() {\n  parallel {\n    $ echo a\n    $ echo a2\n  }\n}\n",
    );
    h.fs.mkdir("/work");
    h.fs.mkdir("/scratch/run1");
    assert_eq!(h.run(), Signal::Proceed);
    for label in [
        "quiet()",
        "parallel",
        "branch 1",
        "branch 2",
        "git.worktree(\"main\")",
        "box",
        "heavy",
        "fs.temp_dir()",
        "fs.lock(\"build.lock\")",
    ] {
        assert_eq!(h.usage(label), (None, None, None), "{label}");
    }

    // An `unqueue` of the service's place and a plugin's scope, which need a place held and a
    // plugin to run.
    let h = Harness::new(
        "with unqueue(heavy) {\n  $ echo g\n}",
        "heavy :: queue { capacity 1 }\n",
    );
    let lane = h.lane("heavy");
    assert_eq!(
        on_service_place(&h, &lane, &h.commands, &h.ctx()),
        Signal::Proceed
    );
    assert_eq!(h.usage("heavy"), (None, None, None), "unqueue");
    let h = Harness::files(&[(
        "daemon.afk",
        &kanban_run("with kanban.lock(card) {\n  $ echo h\n}", ""),
    )]);
    let plugin = Arc::new(RecordingActions::default());
    assert_eq!(h.run_over(&h.commands, &h.carded(&plugin)), Signal::Proceed);
    assert_eq!(h.usage("kanban.lock({…})"), (None, None, None), "plugin");
}

#[test]
fn a_scope_node_closes_with_the_usage_of_its_sends() {
    let send = "_ = ask builder(\"ünï 日本 ✓\")";
    let envelope = || finished_spending(Some(7), Some(0.4375), Some(18_342));

    // The scopes a plain run enters: the node each opens, labelled as written.
    for (scope, label) in [
        ("queue(heavy)", "heavy"),
        ("fs.temp_dir()", "fs.temp_dir()"),
        ("fs.lock(\"build.lock\")", "fs.lock(\"build.lock\")"),
    ] {
        let h = Harness::new(
            &format!("$ echo before\nwith {scope} {{\n  {send}\n}}"),
            &format!("{AGENTS}\nheavy :: queue {{ capacity 1 }}\n"),
        );
        h.fs.mkdir("/work");
        h.fs.mkdir("/scratch/run1");
        h.worker.push(envelope());
        assert_eq!(h.run(), Signal::Proceed, "{scope}");
        assert_eq!(h.usage("builder"), SEVEN_TURNS, "{scope}");
        assert_eq!(h.usage(label), SEVEN_TURNS, "{scope}");
    }

    // An `unqueue` of the place the service holds.
    let h = Harness::new(
        &format!("with unqueue(heavy) {{\n  {send}\n}}"),
        &format!("{AGENTS}\nheavy :: queue {{ capacity 1 }}\n"),
    );
    h.worker.push(envelope());
    let lane = h.lane("heavy");
    assert_eq!(
        on_service_place(&h, &lane, &h.commands, &h.ctx()),
        Signal::Proceed
    );
    assert_eq!(h.usage("heavy"), SEVEN_TURNS, "unqueue");

    // A plugin's scope.
    let program = format!(
        "import \"afkd\"; import \"ai:claude\"; import \"ai:codex\"\n\nimport \"@test/kanban\"\n\nsite :: service(kanban) {{\n  jail unconfined\n  on_run proc(run: afkd.Run, card: kanban.Card) {{\n    with kanban.lock(card) {{\n      {send}\n    }}\n  }}\n}}\n{AGENTS}"
    );
    let h = Harness::files(&[("daemon.afk", &program)]);
    h.worker.push(envelope());
    let plugin = Arc::new(RecordingActions::default());
    assert_eq!(h.run_over(&h.commands, &h.carded(&plugin)), Signal::Proceed);
    assert_eq!(h.usage("kanban.lock({…})"), SEVEN_TURNS, "plugin");
}

/// Parity: a claude agent's `cost` reads exactly the run's folded cost as a float, and its
/// `turns` the same run's folded turns (`0` when no envelope confirmed a count), over one
/// fixture of adversarial envelopes: rounding edges, absent fields, a huge count, and a
/// send that did not finish, which reads `0.0` and `0`.
#[test]
fn an_agents_cost_and_turns_read_as_the_runs_cost_and_turns() {
    let replies = [
        finished(Some(7), Some(0.4219), "", None),
        finished(None, None, "", None),
        finished(Some(1), Some(0.005), "", None),
        finished(Some(0), Some(0.0), "", None),
        finished(Some(u32::MAX), Some(12_345.678_9), "", None),
        finished(None, Some(1e-9), "", None),
        RunOutcome::no_reply(),
    ];
    for reply in replies {
        let label = format!("{reply:?}");
        let failed = matches!(reply, RunOutcome::NoReply { .. });
        let h = Harness::new(
            "_ = ask builder(\"go\")\n$ echo #{float.to_str(builder.cost)} #{int.to_str(builder.turns)}",
            AGENTS,
        );
        h.worker.push(reply);
        let facts = h.facts(&h.ctx());
        let folded = afkd_lang::Float::new(facts.cost).unwrap();
        let expected = format!("echo '{folded}' '{}'", facts.turns.unwrap_or(0));
        assert_eq!(h.commands.seen(), [expected.as_str()], "{label}");
        if failed {
            assert_eq!(expected, "echo '0.0' '0'");
        }
    }
}

#[test]
fn an_agent_and_its_session_sum_what_their_sends_spent() {
    // Every read of the stepping clock is 2 s on, so each send spans 2 s. The agent's sums
    // take both sends, the one on its session too; the session's take only its own, and a
    // copy of it reads the same. Before the first send each reads zero, a duration `0s`,
    // which `duration.to_str` writes `0ms`.
    let mut h = Harness::new(
        "chat := claude.session(builder, key=\"notes — メモ ✓\")\n$ echo #{float.to_str(builder.cost)} #{int.to_str(builder.turns)} #{bool.to_str(builder.duration == 0s)} #{float.to_str(chat.cost)} #{int.to_str(chat.turns)} #{bool.to_str(chat.duration == 0s)}\n_ = ask builder(\"one\")\n_ = ask chat(\"two — 二\")\ncopy := chat\n$ echo #{float.to_str(builder.cost)} #{int.to_str(builder.turns)} #{duration.to_str(builder.duration)} #{float.to_str(chat.cost)} #{int.to_str(chat.turns)} #{duration.to_str(chat.duration)} #{float.to_str(copy.cost)} #{int.to_str(copy.turns)}\n$ echo #{int.to_str(reviewer.turns)} #{duration.to_str(reviewer.duration)}",
        AGENTS,
    );
    h.clock = SteppingClock::new([], Duration::from_secs(2));
    h.worker.push(finished(Some(3), Some(0.25), "", None));
    h.worker
        .push(finished(Some(4), Some(0.5), "", Some("conv-1")));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '0.0' '0' 'true' '0.0' '0' 'true'",
            "echo '0.75' '7' '4s' '0.5' '4' '2s' '0.5' '4'",
            "echo '0' '0ms'",
        ]
    );
}

#[test]
fn a_local_agent_sums_its_own_sends() {
    // A made agent's sums are its own, apart from the declared agent's, and a failed send
    // adds no usage.
    let h = Harness::new(
        "w := claude.agent(timeout=5m)\n_ = ask w(\"one\")\n_ = ask w(\"two\")\n_ = ask builder(\"three\")\n_ = ask w(\"four\")\n$ echo #{float.to_str(w.cost)} #{int.to_str(w.turns)} #{float.to_str(builder.cost)} #{int.to_str(builder.turns)}",
        AGENTS,
    );
    h.worker.push(finished(Some(2), Some(0.125), "", None));
    h.worker.push(finished(Some(5), Some(1.5), "", None));
    h.worker.push(finished(Some(1), Some(0.01), "", None));
    h.worker.push(RunOutcome::no_reply());
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '1.625' '7' '0.01' '1'"]);
}

/// `site` running `body` beside a `@test/kanban` scorer agent.
fn scorer_program(body: &str) -> String {
    service(
        body,
        "\nscorer :: agent(kanban.scorer) {\n  timeout 5m\n}\n",
    )
    .replacen('\n', "\n\nimport \"@test/kanban\"\n", 1)
}

/// `@test/kanban`'s scorer fields, each at its zero.
fn scorer_blanks() -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("verdict".into(), Value::Str(String::new())),
        ("score".into(), Value::Int(0)),
        ("turns".into(), Value::Int(0)),
        ("tags".into(), Value::List(Vec::new())),
    ])
}

/// A plugin kind's finished send gives its reply, which holds its value, the text, and the
/// fields its manifest declares as the plugin reported them, a `turns` of its own among
/// them, or at its type's zero. A send that did not finish reaches `Err` with its message
/// and no fields: no reply, a worker fault, the deadline.
#[test]
fn a_plugin_reply_holds_its_value_and_declared_fields() {
    let h = Harness::files(&[(
        "daemon.afk",
        &scorer_program(
            "match ask scorer(\"score it\") {\n  Ok(r) => $ echo #{r.value} #{r.verdict} #{int.to_str(r.score)} #{int.to_str(r.turns)} #{int.to_str(len(r.tags))} #{r.tags[1] ?? \"\"}\n  Err(e) => fail(e.message)\n}",
        ),
    )]);
    h.worker
        .set_blank_reply_fields("@test/kanban.scorer", scorer_blanks());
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
        ["echo 'LGTM — デプロイ ok\nsecond line' 'approve ✓' '-4' '3' '2' '日本'"]
    );

    let program = scorer_program(
        "match ask scorer(\"score it\") {\n  Ok(r) => $ echo #{r.verdict}\n  Err(e) => $ echo #{e.message}\n}",
    );
    let ends: [(Result<RunOutcome, WorkerError>, &str); 4] = [
        (Ok(RunOutcome::no_reply()), "no reply"),
        (
            Ok(RunOutcome::NoReply {
                reason: Some("quota spent — retry after 14:00 ✓".into()),
            }),
            "no reply: quota spent — retry after 14:00 ✓",
        ),
        (
            Err(WorkerError::Unavailable(
                "it wrote a malformed outcome envelope".into(),
            )),
            "it wrote a malformed outcome envelope",
        ),
        (Ok(RunOutcome::CutShort), "timed out after 5m"),
    ];
    for (end, error) in ends {
        let h = Harness::files(&[("daemon.afk", &program)]);
        h.worker
            .set_blank_reply_fields("@test/kanban.scorer", scorer_blanks());
        match end {
            Ok(outcome) => h.worker.push(outcome),
            Err(fault) => h.worker.push_error(fault),
        }
        assert_eq!(h.run(), Signal::Proceed, "{error}");
        assert_eq!(h.commands.seen(), [format!("echo '{error}'")]);
    }
}

// --- §14 std functions -----------------------------------------------------------------

/// The std imports example (reference §12.5), its service named `site` as the harness runs it.
const STD_IMPORTS_EXAMPLE: &str = r##"import "afkd"
import "std:fs"
import "svc:daily"

site :: service(daily) {
  at [ "02:00" ]

  on_run proc(run: afkd.Run) {
    notes := ok(fs.read_file("#{run.scratch_dir}/notes.md")) ?? ""
    $ echo #{notes}
  }
}
"##;

#[test]
fn the_std_imports_example_runs() {
    // Through an `as` name: the aliased import reaches the same std callee at run time
    // (the conformance case `packages/a_std_alias_reaches_the_same_function` only checks
    // it, and every other `fs` test is the plain spelling).
    let aliased = STD_IMPORTS_EXAMPLE
        .replace("import \"std:fs\"", "import \"std:fs\" as std_fs")
        .replace("fs.read_file(", "std_fs.read_file(");
    let h = Harness::files(&[("daemon.afk", &aliased)]);
    h.fs.put("/scratch/run1/notes.md", "夜間 — ünï's notes\nline two");
    assert_eq!(h.run(), Signal::Proceed, "{aliased}");
    assert_eq!(
        h.commands.seen(),
        ["echo '夜間 — ünï'\\''s notes\nline two'"]
    );
}

#[test]
fn fs_read_file_gives_ok_or_err() {
    let h = Harness::new(
        "mut text := \"no notes\"\nmut reason := \"none\"\nmatch fs.read_file(\"gone.md\") {\n  Ok(read) => text = read\n  Err(err) => reason = \"#{err.message} at #{err.path}\"\n}\nt2 := ok(fs.read_file(\"notes ünï.md\")) ?? \"unread\"\nt3 := ok((fs.read_file(\"gone.md\"))) ?? \"\"\nmut a: result[str, fs.Error] = fs.read_file(\"notes ünï.md\")\na = fs.read_file(\"/srv/ノート/gone ✓.md\")\n_ = fs.read_file(\"gone.md\")\n$ printf %s #{text} #{reason} #{t2} [#{t3}]\nmatch a {\n  Ok(read) => $ printf %s #{read}\n  Err(y) => $ printf %s #{y.path} #{y.message}\n}",
        "",
    );
    h.fs.put("/work/notes ünï.md", "line one\nünï 日本 it's\n");
    assert_eq!(h.run(), Signal::Proceed);
    // The error's path is the one the call was given, relative or not; its message the
    // bare reason.
    assert_eq!(
        h.commands.seen(),
        [
            "printf %s 'no notes' 'no such file at gone.md' 'line one\nünï 日本 it'\\''s\n' ['']",
            "printf %s '/srv/ノート/gone ✓.md' 'no such file'",
        ]
    );
}

#[test]
fn sha256_digests_text_and_files_or_hands_back_why() {
    // A text's digest, a file's by its relative and its absolute path, and an `Err` of an
    // `fs.Error` worded as `fs.read_file`'s for a missing file, a directory and a file
    // that cannot be read, whose path is the one the call was given. Neither call is a
    // node of its own.
    let h = Harness::new(
        "$ echo #{str.sha256(\"日本 ✓\")}\nrel := ok(fs.sha256(\"notes ünï.md\")) ?? \"unread\"\nabs := ok(fs.sha256(\"/srv/ノート/abc.txt\")) ?? \"unread\"\n$ echo #{rel} #{abs}\nfor path in [\"gone ✓.md\", \"web\", \"/srv/ノート/locked.bin\"] {\n  match fs.sha256(path) {\n    Ok(digest) => $ echo #{digest}\n    Err(err) => $ echo #{err.message} #{err.path}\n  }\n}\n_ = fs.sha256(\"gone ✓.md\")",
        "",
    );
    h.fs.put("/work/notes ünï.md", "日本 ✓");
    h.fs.put("/srv/ノート/abc.txt", "abc");
    h.fs.mkdir("/work/web");
    h.fs.touch("/srv/ノート/locked.bin");
    assert_eq!(h.run(), Signal::Proceed);
    let ja = "c6fdf59212b060b3987c3ea4ccb94d60bdd17b21faf2bc99be823925b6ef1564";
    let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(
        h.commands.seen(),
        [
            format!("echo '{ja}'"),
            format!("echo '{ja}' '{abc}'"),
            "echo 'no such file' 'gone ✓.md'".to_owned(),
            "echo 'is a directory' 'web'".to_owned(),
            "echo 'permission denied' '/srv/ノート/locked.bin'".to_owned(),
        ]
    );
    assert!(h
        .opened()
        .iter()
        .all(|(_, _, kind, _)| *kind == NodeKind::Cmd));
}

/// A tree under `/work`: `web/` holding `index.html`, and `notes ünï.txt`.
fn tree(h: &Harness) {
    h.fs.mkdir("/work/web");
    h.fs.put("/work/web/index.html", "<p>日本</p>");
    h.fs.put("/work/notes ünï.txt", "");
}

#[test]
fn fs_predicates_answer_without_opening_a_node() {
    // `is_file` answers for a regular file, `is_dir` for a directory (relative or
    // absolute), `exists` for anything, `""` being the current directory itself. A
    // predicate is no node of its own.
    let h = Harness::new(
        "$ echo #{bool.to_str(fs.is_file(\"web/index.html\"))} #{bool.to_str(fs.is_file(\"notes ünï.txt\"))} #{bool.to_str(fs.is_file(\"web\"))} #{bool.to_str(fs.is_file(\"gone\"))}\n$ echo #{bool.to_str(fs.is_dir(\"web\"))} #{bool.to_str(fs.is_dir(\"/work/web\"))} #{bool.to_str(fs.is_dir(\"web/index.html\"))} #{bool.to_str(fs.is_dir(\"gone\"))}\n$ echo #{bool.to_str(fs.exists(\"web\"))} #{bool.to_str(fs.exists(\"notes ünï.txt\"))} #{bool.to_str(fs.exists(\"\"))} #{bool.to_str(fs.exists(\"gone ünï\"))}",
        "",
    );
    tree(&h);
    h.fs.mkdir("/work");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'true' 'false' 'false'",
            "echo 'true' 'true' 'false' 'false'",
            "echo 'true' 'true' 'true' 'false'",
        ]
    );
    assert!(h
        .opened()
        .iter()
        .all(|(_, _, kind, _)| *kind == NodeKind::Cmd));
}

/// One `fs` write and how it ends: the call, `None` for a nil result or the error's
/// message, its verb and path, and what the disk holds after.
struct FsWrite {
    call: &'static str,
    error: Option<&'static str>,
    label: &'static str,
    disk: fn(&MockFs),
}

/// Each `fs` write ends as its target and its flags say, at the language level, where
/// `stdlib.rs`'s routing of each flag to its seam parameter is seen. Over a tree of `web/`
/// (holding `index.html`), an empty `empty/` and `notes ünï.txt`, one row per call
/// `r := <call>`: `r` reads `nil` or `<path> — <message>` (the path as given, the
/// message the bare reason), the call opens one `Fs` node labelled as it is written, which
/// closes ok or failed, holding why when it failed, and the disk is left as the row says.
/// `force` restores the no-op-on-absent reading but not a wrong-kind
/// target, `recursive` takes a non-empty tree, `parents` is idempotent and makes missing
/// parents, and a write never makes its parent. A write's text reads back byte for
/// byte, and a second write replaces the whole of the first. Dropped with `_ =`, a failing
/// call leaves the run going (§7.9).
#[test]
fn each_fs_write_ends_as_its_target_and_flags_say() {
    let rows = [
        FsWrite {
            call: "fs.remove_file(\"gone.txt\")",
            error: Some("file not found: gone.txt"),
            label: "delete_file gone.txt",
            disk: |fs| assert_eq!(fs.deleted(), [PathBuf::from("/work/gone.txt")]),
        },
        FsWrite {
            call: "fs.remove_file(\"gone.txt\", force=true)",
            error: None,
            label: "delete_file gone.txt",
            disk: |fs| assert_eq!(fs.deleted(), [PathBuf::from("/work/gone.txt")]),
        },
        FsWrite {
            call: "fs.remove_file(\"web\", force=true)",
            error: Some("not a file: web"),
            label: "delete_file web",
            disk: |fs| assert!(fs.is_dir(Path::new("/work/web"))),
        },
        FsWrite {
            call: "fs.remove_file(\"notes ünï.txt\")",
            error: None,
            label: "delete_file notes ünï.txt",
            disk: |fs| assert!(!fs.exists(Path::new("/work/notes ünï.txt"))),
        },
        FsWrite {
            call: "fs.remove_dir(\"empty\")",
            error: None,
            label: "delete_dir empty",
            disk: |fs| assert!(!fs.exists(Path::new("/work/empty"))),
        },
        FsWrite {
            call: "fs.remove_dir(\"web\")",
            error: Some("could not delete web: directory not empty"),
            label: "delete_dir web",
            disk: |fs| assert!(fs.exists(Path::new("/work/web/index.html"))),
        },
        FsWrite {
            call: "fs.remove_dir(\"web\", recursive=true)",
            error: None,
            label: "delete_dir web",
            disk: |fs| {
                assert!(!fs.exists(Path::new("/work/web")));
                assert!(!fs.exists(Path::new("/work/web/index.html")));
            },
        },
        FsWrite {
            call: "fs.remove_dir(\"gone\")",
            error: Some("directory not found: gone"),
            label: "delete_dir gone",
            disk: |_| {},
        },
        FsWrite {
            call: "fs.remove_dir(\"gone\", force=true)",
            error: None,
            label: "delete_dir gone",
            disk: |_| {},
        },
        FsWrite {
            call: "fs.remove_dir(\"notes ünï.txt\", force=true)",
            error: Some("not a directory: notes ünï.txt"),
            label: "delete_dir notes ünï.txt",
            disk: |fs| assert!(fs.is_file(Path::new("/work/notes ünï.txt"))),
        },
        FsWrite {
            call: "fs.make_dir(\"new\")",
            error: None,
            label: "create_dir new",
            disk: |fs| assert!(fs.is_dir(Path::new("/work/new"))),
        },
        FsWrite {
            call: "fs.make_dir(\"logs/today\")",
            error: Some("could not create logs/today: parent missing"),
            label: "create_dir logs/today",
            disk: |fs| assert!(!fs.exists(Path::new("/work/logs"))),
        },
        FsWrite {
            call: "fs.make_dir(\"web\")",
            error: Some("could not create web: already exists"),
            label: "create_dir web",
            disk: |fs| assert!(fs.exists(Path::new("/work/web/index.html"))),
        },
        FsWrite {
            call: "fs.make_dir(\"web\", parents=true)",
            error: None,
            label: "create_dir web",
            disk: |fs| assert!(fs.exists(Path::new("/work/web/index.html"))),
        },
        FsWrite {
            call: "fs.make_dir(\"out/ünï 日本\", parents=true)",
            error: None,
            label: "create_dir out/ünï 日本",
            disk: |fs| assert!(fs.is_dir(Path::new("/work/out/ünï 日本"))),
        },
        FsWrite {
            call: "fs.make_dir(\"notes ünï.txt\", parents=true)",
            error: Some("could not create notes ünï.txt: not a directory"),
            label: "create_dir notes ünï.txt",
            disk: |fs| assert!(fs.is_file(Path::new("/work/notes ünï.txt"))),
        },
        FsWrite {
            call: "fs.write_file(\"gone ünï/plan ✓.md\", \"x\")",
            error: Some("no such directory"),
            label: "write_file gone ünï/plan ✓.md",
            disk: |fs| assert!(!fs.exists(Path::new("/work/gone ünï"))),
        },
        FsWrite {
            call: "fs.write_file(\"web\", \"x\")",
            error: Some("is a directory"),
            label: "write_file web",
            disk: |fs| assert!(fs.is_dir(Path::new("/work/web"))),
        },
    ];
    for row in rows {
        let body = format!(
            "match {} {{\n  Ok() => $ echo nil\n  Err(r) => $ echo #{{r.path}} — #{{r.message}}\n}}",
            row.call
        );
        let h = Harness::new(&body, "");
        tree(&h);
        h.fs.mkdir("/work");
        h.fs.mkdir("/work/empty");
        let (signal, record) = h.recorded_run();
        assert_eq!(signal, Signal::Proceed, "{}", row.call);
        let path = row.label.split_once(' ').unwrap().1;
        let (read, status) = match row.error {
            None => ("echo nil".to_owned(), NodeStatus::Ok),
            Some(message) => (
                format!("echo {} — {}", shell_quote(path), shell_quote(message)),
                NodeStatus::Failed,
            ),
        };
        assert_eq!(h.commands.seen(), [read], "{}", row.call);
        let fs_nodes: Vec<_> = record
            .nodes
            .iter()
            .filter(|(_, _, kind, ..)| *kind == NodeKind::Fs)
            .map(|(_, _, _, label, status)| (label.as_str(), *status))
            .collect();
        assert_eq!(fs_nodes, [(row.call, Some(status))], "{}", row.call);
        // A failed one says why on its node, once: the leaf's own fault, or the write's
        // reason, which is the error's message, perhaps with the path before it.
        let failed = record.failures();
        match row.error {
            None => assert_eq!(failed, [], "{}", row.call),
            Some(message) => {
                assert_eq!(failed.len(), 1, "{}: {failed:?}", row.call);
                assert_eq!(failed[0].0, Some(row.call), "{}", row.call);
                assert!(failed[0].1.ends_with(message), "{}: {failed:?}", row.call);
            }
        }
        (row.disk)(&h.fs);
    }

    // The text read back is the text written, byte for byte, and the second write
    // replaced the whole of the first.
    let h = Harness::new(
        r##"text := "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n"
wrote := match fs.write_file("notes ünï/plan ✓.md", text) {
  Ok() => true
  Err(_) => false
}
back := ok(fs.read_file("notes ünï/plan ✓.md")) ?? "unread"
$ printf %s #{bool.to_str(wrote)} #{bool.to_str(back == text)} #{back}
_ = fs.write_file("notes ünï/plan ✓.md", "second")
again := ok(fs.read_file("notes ünï/plan ✓.md")) ?? "unread"
$ printf %s #{again}"##,
        "",
    );
    h.fs.mkdir("/work");
    h.fs.mkdir("/work/notes ünï");
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.commands.seen()[0].ends_with(&shell_quote(NOTES_TEXT)));
    assert_eq!(h.commands.seen()[1], "printf %s 'second'");
    assert_eq!(
        h.fs.read(Path::new("/work/notes ünï/plan ✓.md")).unwrap(),
        "second"
    );
    assert_eq!(
        h.closed("fs.write_file(\"notes ünï/plan ✓.md\", \"second\")")
            .0,
        NodeStatus::Ok
    );

    // Dropped with `_ =`, one failing call of each verb leaves the run going (§7.9).
    let h = Harness::new(
        "_ = fs.remove_file(\"gone.txt\")\n_ = fs.remove_dir(\"gone\")\n_ = fs.make_dir(\"logs/today\")\n_ = fs.write_file(\"gone ünï/bare ✓.md\", \"x\")\n_ = fs.write_file(\"gone ünï/plan ✓.md\", \"x\")\n$ echo after",
        "",
    );
    h.fs.mkdir("/work");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo after"]);
    assert_eq!(
        h.closed("fs.write_file(\"gone ünï/bare ✓.md\", \"x\")").0,
        NodeStatus::Failed
    );
}

/// What a listing, a glob or a stat reads, each as its own `$ echo` line: the value's items
/// or fields, then `nil` or the error's `<path> — <message>`.
const FS_READS: &str = r#"match fs.list_dir("docs") {
  Ok(names) => {
    for name in names {
      $ echo #{name}
    }
  }
  Err(err) => $ echo #{err.message}
}
for pattern in [ "docs/**/*.md", "*.md", "none/*", "a**", "" ] {
  match fs.glob(pattern) {
    Ok(paths) => {
      for p in paths {
        $ echo #{p}
      }
    }
    Err(bad) => $ echo #{bad.path} — #{bad.message}
  }
}
for path in [ "gone", "top.md", "secret", "odd" ] {
  match fs.list_dir(path) {
    Ok(names) => $ echo #{int.to_str(len(names))}
    Err(why) => $ echo #{why.path} — #{why.message}
  }
}
for path in [ "docs/rapport — 日本.md", "docs", "current", "gone ✓" ] {
  match fs.stat(path) {
    Ok(stat) => $ echo #{int.to_str(stat.size)} #{time.to_str(stat.modified)} #{time.to_str(stat.changed)} #{bool.to_str(stat.is_file)} #{bool.to_str(stat.is_dir)} #{bool.to_str(stat.is_link)}
    Err(serr) => $ echo #{serr.path} — #{serr.message}
  }
}"#;

/// The tree [`FS_READS`] reads: unicode and spaced names, a hidden file, a dir it cannot
/// read, a link, and a dir holding a name that is not UTF-8.
fn read_tree(h: &Harness) {
    use std::os::unix::ffi::OsStrExt as _;

    for dir in [
        "/work",
        "/work/docs",
        "/work/docs/日本",
        "/work/secret",
        "/work/odd",
    ] {
        h.fs.mkdir(dir);
    }
    h.fs.put("/work/docs/rapport — 日本.md", "# 計画\n✓\n");
    h.fs.put("/work/docs/日本/b.md", "x");
    h.fs.put("/work/docs/.hidden", "x");
    h.fs.put("/work/docs/Zeta.txt", "x");
    h.fs.put("/work/top.md", "x");
    h.fs.link("/work/current", "docs");
    h.fs.forbid("/work/secret");
    h.fs.put(
        Path::new("/work/odd").join(std::ffi::OsStr::from_bytes(b"bad\xff")),
        "x",
    );
    h.fs.set_modified("/work/docs/rapport — 日本.md", 1_760_015_760);
    // The file changed after it was modified, and the link changed apart from its target.
    h.fs.set_changed("/work/docs/rapport — 日本.md", 1_760_020_000);
    h.fs.set_changed("/work/docs", 1_760_030_000);
    h.fs.set_changed("/work/current", 1_760_040_000);
}

/// `fs.list_dir`, `fs.glob` and `fs.stat` return `Ok` of their value, or `Err` of an `fs.Error`
/// whose `path` is the path as given and whose `message` is the bare reason, and none opens a
/// node. A listing is every name sorted byte-wise, a hidden one too; a glob
/// skips hidden names; a stat reads the entry itself, a link not followed, its `modified` and
/// `changed` each a `time.Time`, a link's `changed` its own and not its target's.
#[test]
fn fs_reads_give_their_value_or_an_error() {
    let h = Harness::new(FS_READS, "");
    read_tree(&h);
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, Signal::Proceed);
    let echoed: Vec<String> = h
        .commands
        .seen()
        .iter()
        .map(|line| line.trim_start_matches("echo ").replace('\'', ""))
        .collect();
    assert_eq!(
        echoed,
        [
            ".hidden",
            "Zeta.txt",
            "rapport — 日本.md",
            "日本",
            "docs/rapport — 日本.md",
            "docs/日本/b.md",
            "top.md",
            "a** — ** must be a whole name between separators, as in \"docs/**/*.md\"",
            " — the pattern is empty",
            "gone — no such directory",
            "top.md — not a directory",
            "secret — permission denied",
            "odd — a name in it is not UTF-8",
            "13 @1760015760 @1760020000 true false false",
            "0 @0 @1760030000 false true false",
            "4 @0 @1760040000 false false true",
            "gone ✓ — no such file",
        ]
    );
    assert!(
        !record
            .nodes
            .iter()
            .any(|(_, _, kind, ..)| *kind == NodeKind::Fs),
        "a read opens no node: {:?}",
        record.nodes
    );
}

/// One row of [`each_fs_copy_move_append_and_link_ends_as_it_says`]: the call, the error's
/// `path` and `message` or `None`, its verb and paths, which a failing row names, and what
/// the disk holds after.
struct FsTransfer {
    call: &'static str,
    error: Option<(&'static str, &'static str)>,
    label: &'static str,
    disk: fn(&MockFs),
}

/// Each `fs.copy`, `fs.move`, `fs.append_file` and `fs.symlink` ends as its row says, over a
/// tree of `web/` (holding `index.html`), an empty `empty/`, `notes ünï.txt` and a link
/// `current` to `web`: `r` reads `nil` or `<path> — <message>`, the path the one of the two
/// that failed, as given; the call opens one `Fs` node labelled with its verb and its paths,
/// closed ok or failed.
#[test]
fn each_fs_copy_move_append_and_link_ends_as_it_says() {
    let rows = [
        FsTransfer {
            call: "fs.copy(\"notes ünï.txt\", \"copie ✓.txt\")",
            error: None,
            label: "copy notes ünï.txt copie ✓.txt",
            disk: |fs| {
                assert_eq!(fs.read(Path::new("/work/copie ✓.txt")).unwrap(), "一\n");
                assert!(fs.exists(Path::new("/work/notes ünï.txt")));
            },
        },
        FsTransfer {
            call: "fs.copy(\"web\", \"site 日本\")",
            error: None,
            label: "copy web site 日本",
            disk: |fs| {
                let copied = fs.read(Path::new("/work/site 日本/index.html")).unwrap();
                assert_eq!(copied, "<p>日本</p>");
                assert!(fs.is_dir(Path::new("/work/web")));
            },
        },
        FsTransfer {
            call: "fs.copy(\"gone.txt\", \"x.txt\")",
            error: Some(("gone.txt", "no such file")),
            label: "copy gone.txt x.txt",
            disk: |fs| assert!(!fs.exists(Path::new("/work/x.txt"))),
        },
        FsTransfer {
            call: "fs.copy(\"web\", \"empty\")",
            error: Some(("empty", "already exists")),
            label: "copy web empty",
            disk: |fs| assert!(!fs.exists(Path::new("/work/empty/index.html"))),
        },
        FsTransfer {
            call: "fs.copy(\"notes ünï.txt\", \"web\")",
            error: Some(("web", "is a directory")),
            label: "copy notes ünï.txt web",
            disk: |fs| assert!(fs.is_dir(Path::new("/work/web"))),
        },
        FsTransfer {
            call: "fs.copy(\"web\", \"web/inner\")",
            error: Some(("web/inner", "cannot copy a directory into itself")),
            label: "copy web web/inner",
            disk: |fs| assert!(!fs.exists(Path::new("/work/web/inner"))),
        },
        FsTransfer {
            call: "fs.copy(\"notes ünï.txt\", \"notes ünï.txt\")",
            error: Some(("notes ünï.txt", "from and to are the same file")),
            label: "copy notes ünï.txt notes ünï.txt",
            disk: |fs| assert_eq!(fs.read(Path::new("/work/notes ünï.txt")).unwrap(), "一\n"),
        },
        FsTransfer {
            call: "fs.copy(\"notes ünï.txt\", \"gone/x.txt\")",
            error: Some(("gone/x.txt", "no such directory")),
            label: "copy notes ünï.txt gone/x.txt",
            disk: |fs| assert!(!fs.exists(Path::new("/work/gone"))),
        },
        FsTransfer {
            call: "fs.move(\"notes ünï.txt\", \"déplacé ✓.txt\")",
            error: None,
            label: "move notes ünï.txt déplacé ✓.txt",
            disk: |fs| {
                assert!(!fs.exists(Path::new("/work/notes ünï.txt")));
                assert_eq!(fs.read(Path::new("/work/déplacé ✓.txt")).unwrap(), "一\n");
            },
        },
        FsTransfer {
            call: "fs.move(\"web\", \"empty\")",
            error: Some(("empty", "already exists")),
            label: "move web empty",
            disk: |fs| assert!(fs.exists(Path::new("/work/web/index.html"))),
        },
        FsTransfer {
            call: "fs.move(\"web\", \"web/inner\")",
            error: Some(("web/inner", "cannot move a directory into itself")),
            label: "move web web/inner",
            disk: |fs| assert!(fs.exists(Path::new("/work/web/index.html"))),
        },
        FsTransfer {
            call: "fs.move(\"gone.txt\", \"x.txt\")",
            error: Some(("gone.txt", "no such file")),
            label: "move gone.txt x.txt",
            disk: |_| {},
        },
        FsTransfer {
            call: "fs.append_file(\"notes ünï.txt\", \"二 — \\\"two\\\"\\n\")",
            error: None,
            label: "append_file notes ünï.txt",
            disk: |fs| {
                let text = fs.read(Path::new("/work/notes ünï.txt")).unwrap();
                assert_eq!(text, "一\n二 — \"two\"\n");
            },
        },
        FsTransfer {
            call: "fs.append_file(\"new ✓.log\", \"x\")",
            error: None,
            label: "append_file new ✓.log",
            disk: |fs| assert_eq!(fs.read(Path::new("/work/new ✓.log")).unwrap(), "x"),
        },
        FsTransfer {
            call: "fs.append_file(\"gone/x.log\", \"x\")",
            error: Some(("gone/x.log", "no such directory")),
            label: "append_file gone/x.log",
            disk: |fs| assert!(!fs.exists(Path::new("/work/gone"))),
        },
        FsTransfer {
            call: "fs.append_file(\"web\", \"x\")",
            error: Some(("web", "is a directory")),
            label: "append_file web",
            disk: |fs| assert!(fs.is_dir(Path::new("/work/web"))),
        },
        FsTransfer {
            call: "fs.symlink(\"../web\", \"empty/lien ✓\")",
            error: None,
            label: "symlink ../web empty/lien ✓",
            disk: |fs| {
                let target = fs.link_target(Path::new("/work/empty/lien ✓"));
                assert_eq!(target, Some(PathBuf::from("../web")), "written as given");
            },
        },
        FsTransfer {
            call: "fs.symlink(\"empty\", \"current\")",
            error: None,
            label: "symlink empty current",
            disk: |fs| {
                let target = fs.link_target(Path::new("/work/current"));
                assert_eq!(target, Some(PathBuf::from("empty")), "a link is re-pointed");
            },
        },
        FsTransfer {
            call: "fs.symlink(\"web\", \"notes ünï.txt\")",
            error: Some(("notes ünï.txt", "already exists")),
            label: "symlink web notes ünï.txt",
            disk: |fs| assert!(fs.link_target(Path::new("/work/notes ünï.txt")).is_none()),
        },
        FsTransfer {
            call: "fs.symlink(\"web\", \"gone/lien\")",
            error: Some(("gone/lien", "no such directory")),
            label: "symlink web gone/lien",
            disk: |_| {},
        },
    ];
    for row in rows {
        let body = format!(
            "match {} {{\n  Ok() => $ echo nil\n  Err(r) => $ echo #{{r.path}} — #{{r.message}}\n}}",
            row.call
        );
        let h = Harness::new(&body, "");
        h.fs.mkdir("/work");
        h.fs.mkdir("/work/web");
        h.fs.mkdir("/work/empty");
        h.fs.put("/work/web/index.html", "<p>日本</p>");
        h.fs.put("/work/notes ünï.txt", "一\n");
        h.fs.link("/work/current", "web");
        let (signal, record) = h.recorded_run();
        assert_eq!(signal, Signal::Proceed, "{}", row.call);
        let (read, status) = match row.error {
            None => ("echo nil".to_owned(), NodeStatus::Ok),
            Some((path, message)) => (
                format!("echo {} — {}", shell_quote(path), shell_quote(message)),
                NodeStatus::Failed,
            ),
        };
        assert_eq!(h.commands.seen(), [read], "{}", row.call);
        let fs_nodes: Vec<_> = record
            .nodes
            .iter()
            .filter(|(_, _, kind, ..)| *kind == NodeKind::Fs)
            .map(|(_, _, _, label, status)| (label.as_str(), *status))
            .collect();
        assert_eq!(
            fs_nodes,
            [(row.call, Some(status))],
            "{} ({})",
            row.call,
            row.label
        );
        match row.error {
            None => assert_eq!(record.failures(), [], "{}", row.call),
            Some((_, message)) => assert_eq!(
                record.failures(),
                [(Some(row.call), message)],
                "{}",
                row.call
            ),
        }
        (row.disk)(&h.fs);
    }
}

/// `with fs.temp_dir()` moves the current directory into a fresh directory under the scratch
/// dir, as `path.abs` and a `$` line inside read it, and removes it after, a `return` out of
/// the block included; `with fs.lock(…)` runs its block holding the lock, a nested one on the
/// same file taking no second lock. Each scope is an `Fs` node holding its block's nodes.
#[test]
fn fs_scopes_move_into_a_temp_dir_and_hold_a_lock() {
    let h = Harness::new(
        r#"with fs.temp_dir() {
  _ = fs.write_file("rapport — 日本.md", "x")
  $ echo #{path.abs("rapport — 日本.md")}
}
leave()
with fs.lock("ビルド.lock") {
  with fs.lock("/work/ビルド.lock") {
    $ echo locked
  }
}"#,
        "leave :: proc() {\n  with fs.temp_dir() {\n    return\n  }\n}\n",
    );
    h.fs.mkdir("/work");
    h.fs.mkdir("/scratch/run1");
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '/scratch/run1/temp-1/rapport — 日本.md'",
            "echo locked"
        ]
    );
    assert!(!h.fs.exists(Path::new("/scratch/run1/temp-1")));
    assert!(!h.fs.exists(Path::new("/scratch/run1/temp-2")));
    assert_eq!(h.fs.lock_calls(), [PathBuf::from("/work/ビルド.lock")]);
    assert!(
        h.fs.exists(Path::new("/work/ビルド.lock")),
        "the lock file is left"
    );
    let node = |label: &str| {
        record
            .nodes
            .iter()
            .find(|(.., l, _)| l == label)
            .unwrap_or_else(|| panic!("no node {label:?} in {:?}", record.nodes))
            .clone()
    };
    let (temp, ..) = node("fs.temp_dir()");
    let (_, written_in, ..) = node("fs.write_file(\"rapport — 日本.md\", \"x\")");
    assert_eq!(written_in, Some(temp));
    let (lock, _, kind, _, status) = node("fs.lock(\"ビルド.lock\")");
    assert_eq!((kind, status), (NodeKind::Fs, Some(NodeStatus::Ok)));
    let (_, echoed_in, ..) = node("echo locked");
    assert_eq!(echoed_in, Some(lock));
}

/// What `fs.write_file` writes and reads back: multi-line, wide, quoted, with a `$`, a
/// backtick and a backslash for the shell to keep.
const NOTES_TEXT: &str = "# 計画 — \"plan\" ✓\nit's $HOME and `ls` \\ tail\n";

/// `git.fetch` runs its command line (each argument quoted, bounded at 10m, in the run's
/// directory) as a `Cmd` node, reads `ok` and `code`, and dropped with `_ =` a failure
/// leaves the run going (§7.9). Each end of `git.is_merged`'s `merge-base --is-ancestor` is a
/// result, never a fault: `Ok` of the answer for exit 0 or 1, else `Err` of a `git.Error` naming
/// the exit and git's stderr, or the end alone when there is no stderr.
#[test]
fn git_calls_run_their_command_line_and_read_its_end() {
    let h = Harness::new(
        "r := git.fetch(\"origin\", \"feat/ünï it's\")\nfetched := match r {\n  Ok(_) => true\n  Err(_) => false\n}\ncode := match r {\n  Ok(_) => 0\n  Err(e) => e.code\n}\n$ echo #{bool.to_str(fetched)} #{int.to_str(code)}\n_ = git.fetch(\"origin\", \"feat/ünï it's\")\n$ echo after",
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
    // The call is a `Call` node as it was written, and the command line runs beneath it as
    // a `Cmd` node.
    let call = "git.fetch(\"origin\", \"feat/ünï it's\")";
    let opened = h.opened();
    assert_eq!((opened[0].2, opened[0].3.as_str()), (NodeKind::Call, call));
    assert_eq!((opened[1].2, opened[1].3.as_str()), (NodeKind::Cmd, line));
    assert_eq!((opened[0].1, opened[1].1), (None, Some(opened[0].0)));
    // The failed one, the bare call, holds why on its command's node, where it arose, and
    // its own node closes failed with it.
    assert_eq!((opened[3].2, opened[3].3.as_str()), (NodeKind::Call, call));
    assert_eq!((opened[4].2, opened[4].3.as_str()), (NodeKind::Cmd, line));
    assert_eq!(
        failures_of(&h),
        [(Some(opened[4].0), "exit status 128".to_owned())]
    );
    let statuses: Vec<_> = h
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            TraceEvent::Closed { id, status, .. } if id == opened[0].0 || id == opened[3].0 => {
                Some(status)
            }
            _ => None,
        })
        .collect();
    assert_eq!(statuses, [NodeStatus::Ok, NodeStatus::Failed]);

    let h = Harness::new(
        "m1 := ok(git.is_merged(\"feat/ünï\", into=\"master\")) ?? false\nm2 := ok(git.is_merged(\"abc123\", into=\"master\")) ?? true\n$ echo #{bool.to_str(m1)} #{bool.to_str(m2)}\nmatch git.is_merged(\"nope\", into=\"master\") {\n  Ok(m3) => $ echo #{bool.to_str(m3)}\n  Err(e3) => $ printf %s #{e3.message}\n}\nmatch git.is_merged(\"feat/日本 it's\", into=\"main\") {\n  Ok(m4) => $ echo #{bool.to_str(m4)}\n  Err(e4) => $ printf %s #{e4.message}\n}\nm5 := ok(git.is_merged(\"main\", into=\"feat/日本 it's\")) ?? false\n_ = git.is_merged(\"nope\", into=\"main\")\n$ echo #{bool.to_str(m5)} next",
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
            "echo 'true' 'false'",
            "printf %s 'exit status 128: fatal: Not a valid object name nope'",
            "printf %s 'killed by SIGTERM'",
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

/// What a git command that ended with `end` wrote to stdout and stderr.
fn git_said(end: ShellEnd, stdout: &str, stderr: &str) -> ShellOutcome {
    ShellOutcome {
        end,
        stdout: stdout.into(),
        stderr: stderr.into(),
        ..ShellOutcome::ok()
    }
}

/// The git reads run their command lines (each argument quoted, a revision after
/// `--end-of-options`, bounded at 10m, in the run's directory) as `Cmd` nodes, and read
/// their answers from git's stdout: the trimmed hash, the branch without `refs/heads/` and
/// `nil` on a detached head, whether `status --porcelain` listed nothing, and each path,
/// unquoted where git quoted it. A failure is an `Err` of a `git.Error` of the exit status and
/// git's stderr (§14.5).
#[test]
fn git_reads_run_their_command_lines_and_read_their_answers() {
    let h = Harness::new(
        r#"sha := ok(git.rev_parse("--hard")) ?? "failed"
match git.rev_parse("feat/日本 it's") {
  Ok(other) => $ printf %s #{sha} #{other}
  Err(e2) => $ printf %s #{sha} #{e2.message}
}
b1 := ok(git.current_branch())
b2 := ok(git.current_branch())
b3 := ok(git.current_branch())
match git.current_branch() {
  Ok(b4) => $ printf %s #{b4 ?? "detached"}
  Err(e4) => $ printf %s #{b1 ?? "none"} #{b2 ?? "none"} #{b3 ?? "detached"} #{e4.message}
}
c1 := ok(git.is_clean()) ?? false
c2 := ok(git.is_clean()) ?? true
match git.is_clean() {
  Ok(c3) => $ printf %s #{bool.to_str(c3)}
  Err(e6) => $ printf %s #{bool.to_str(c1)} #{bool.to_str(c2)} #{e6.message}
}
f1 := ok(git.changed_files("--hard")) ?? [ ]
for f in f1 {
  $ printf '<%s>' #{f}
}
match git.changed_files("main", to="feat/日本 it's") {
  Ok(f2) => $ printf %s #{int.to_str(len(f2))}
  Err(e7) => $ printf %s #{int.to_str(len(f1))} #{e7.message}
}"#,
        "",
    );
    let hash = "3f2a9c41d0b7e85f6a1c2d3e4f5a6b7c8d9e0f12";
    let not_a_repo = "fatal: not a git repository (or any of the parent directories): .git\n";
    for outcome in [
        git_said(ShellEnd::Exited(0), &format!("{hash}\n"), ""),
        git_said(
            ShellEnd::Exited(128),
            "",
            "fatal: Needed a single revision\n",
        ),
        git_said(ShellEnd::Exited(0), "refs/heads/feat/日本\n", ""),
        git_said(ShellEnd::Exited(0), "refs/remotes/origin/main\n", ""),
        exited(1),
        git_said(ShellEnd::Exited(128), "", not_a_repo),
        ShellOutcome::ok(),
        git_said(ShellEnd::Exited(0), "?? 日本.md\n", ""),
        git_said(ShellEnd::Exited(128), "", not_a_repo),
        git_said(
            ShellEnd::Exited(0),
            " notes — メモ.md\n\"it's a \\\"file\\\".md\"\n\"two\\nlines\\t\\001\\\\.md\"\n",
            "",
        ),
        git_said(
            ShellEnd::Exited(128),
            "",
            "fatal: ambiguous argument 'main': unknown revision or path not in the working tree.\n",
        ),
    ] {
        h.commands.push_shell(outcome);
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            format!("printf %s '{hash}' 'exit status 128: fatal: Needed a single revision'"),
            "printf %s 'feat/日本' 'refs/remotes/origin/main' 'detached' 'exit status \
             128: fatal: not a git repository (or any of the parent directories): .git'"
                .to_owned(),
            "printf %s 'true' 'false' 'exit status 128: fatal: not a git repository (or \
             any of the parent directories): .git'"
                .to_owned(),
            "printf '<%s>' ' notes — メモ.md'".to_owned(),
            "printf '<%s>' 'it'\\''s a \"file\".md'".to_owned(),
            "printf '<%s>' 'two\nlines\t\u{1}\\.md'".to_owned(),
            "printf %s '3' 'exit status 128: fatal: ambiguous argument '\\''main'\\'': \
             unknown revision or path not in the working tree.'"
                .to_owned(),
        ]
    );
    let lines = [
        "git rev-parse --verify --end-of-options '--hard'",
        "git rev-parse --verify --end-of-options 'feat/日本 it'\\''s'",
        "git symbolic-ref --quiet HEAD",
        "git symbolic-ref --quiet HEAD",
        "git symbolic-ref --quiet HEAD",
        "git symbolic-ref --quiet HEAD",
        "git status --porcelain --untracked-files=normal",
        "git status --porcelain --untracked-files=normal",
        "git status --porcelain --untracked-files=normal",
        "git -c core.quotePath=false diff --name-only --no-renames --end-of-options '--hard' \
         'HEAD' --",
        "git -c core.quotePath=false diff --name-only --no-renames --end-of-options 'main' \
         'feat/日本 it'\\''s' --",
    ];
    let shells = h.commands.shells();
    for (call, line) in shells.iter().zip(lines) {
        assert_eq!(
            call.req,
            ShellRequest {
                cmd: line.into(),
                cwd: None,
                timeout: Some(Duration::from_secs(600)),
                capture: true,
                detached: false,
            }
        );
        assert_eq!(call.working_dir, PathBuf::from("/work"), "{line}");
    }
    assert_eq!(shells.len(), lines.len());
    let cmds: Vec<_> = h
        .opened()
        .into_iter()
        .filter(|(_, _, kind, label)| *kind == NodeKind::Cmd && label.starts_with("git "))
        .map(|(.., label)| label)
        .collect();
    assert_eq!(cmds, lines);
}

/// The git writes run their command lines, `hard=true` and `force=true` adding their flag,
/// `add`'s paths after `--` and `rebase`'s abort of a rebase it started that stops. Each is
/// `nil` when git exits 0, whatever it wrote, else a `git.Error` of how git ended and its
/// stderr, its stdout when stderr is empty, or the end alone when it wrote nothing (§14.5).
#[test]
fn git_writes_run_their_command_lines_and_hand_back_gits_message() {
    let h = Harness::new(
        r#"worked :: proc(r: result[nil, git.Error]) -> bool {
  match r {
    Ok() => true
    Err(_) => false
  }
}
why :: proc(r: result[nil, git.Error]) -> str {
  match r {
    Ok() => "worked"
    Err(e) => e.message
  }
}
e1 := git.checkout("--hard")
e2 := git.checkout("feat/日本 it's")
e3 := git.reset("HEAD~1")
e4 := git.reset("--hard", hard=true)
e5 := git.rebase("origin/feat/日本 it's")
e6 := git.add([ "notes — メモ.md", "it's.md", "-n" ])
e7 := git.add([ ])
e8 := git.commit("docs: 日本 ✓\n\nit's \"quoted\", $HOME and `ls`")
e9 := git.commit("again")
e10 := git.push("origin", "HEAD:refs/heads/main")
e11 := git.push("--force", "feat/日本 it's", force=true)
e12 := git.clone("https://example.com/r.git", "work — 日本")
e13 := git.clone("https://example.com/r.git", "work — 日本")
$ echo #{bool.to_str(worked(e1))} #{bool.to_str(worked(e3))} #{bool.to_str(worked(e4))} #{bool.to_str(worked(e6))} #{bool.to_str(worked(e7))} #{bool.to_str(worked(e8))} #{bool.to_str(worked(e12))}
$ printf '%s\n' #{why(e2)} #{why(e5)} #{why(e9)} #{why(e10)} #{why(e11)} #{why(e13)}"#,
        "",
    );
    for outcome in [
        ShellOutcome::ok(),
        git_said(
            ShellEnd::Exited(1),
            "",
            "error: pathspec 'feat/日本 it's' did not match any file(s) known to git\n",
        ),
        git_said(
            ShellEnd::Exited(0),
            "Unstaged changes after reset:\nM\tnotes.md\n",
            "",
        ),
        ShellOutcome::ok(),
        git_said(
            ShellEnd::Exited(1),
            "Auto-merging notes.md\nCONFLICT (content): Merge conflict in notes.md\n",
            "error: could not apply 1a2b3c4... docs: 日本\n",
        ),
        ShellOutcome::ok(),
        ShellOutcome::ok(),
        git_said(ShellEnd::Exited(0), "[main 1a2b3c4] docs: 日本 ✓\n", ""),
        git_said(
            ShellEnd::Exited(1),
            "On branch main\nnothing to commit, working tree clean\n",
            "",
        ),
        git_said(ShellEnd::Signalled(15), "", ""),
        git_said(ShellEnd::TimedOut, "", "Enumerating objects: 5, done.\n"),
        git_said(ShellEnd::Exited(0), "", "Cloning into 'work — 日本'...\n"),
        exited(128),
    ] {
        h.commands.push_shell(outcome);
    }
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'true' 'true' 'true' 'true' 'true' 'true'",
            "printf '%s\\n' 'exit status 1: error: pathspec '\\''feat/日本 it'\\''s'\\'' did not \
             match any file(s) known to git' 'exit status 1: error: could not apply 1a2b3c4... \
             docs: 日本' 'exit status 1: On branch main\nnothing to commit, working tree clean' \
             'killed by SIGTERM' 'timed out after 10m: Enumerating objects: 5, done.' 'exit \
             status 128'",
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
            "git checkout --end-of-options '--hard' --",
            "git checkout --end-of-options 'feat/日本 it'\\''s' --",
            "git reset --end-of-options 'HEAD~1' --",
            "git reset --hard --end-of-options '--hard' --",
            "git rev-parse --path-format=absolute --git-path rebase-merge --git-path \
             rebase-apply 2>/dev/null | { IFS= read -r merge; IFS= read -r apply; started=; \
             test -e \"$merge\" || test -e \"$apply\" || started=1; git rebase \
             --end-of-options 'origin/feat/日本 it'\\''s' || { s=$?; test -n \"$started\" && \
             git rebase --abort >/dev/null 2>&1; exit $s; }; }",
            "git add -- 'notes — メモ.md' 'it'\\''s.md' '-n'",
            "git add --",
            "git commit -m 'docs: 日本 ✓\n\nit'\\''s \"quoted\", $HOME and `ls`'",
            "git commit -m 'again'",
            "git push --end-of-options 'origin' 'HEAD:refs/heads/main'",
            "git push --force --end-of-options '--force' 'feat/日本 it'\\''s'",
            "git clone --end-of-options 'https://example.com/r.git' 'work — 日本'",
            "git clone --end-of-options 'https://example.com/r.git' 'work — 日本'",
        ]
    );
    for call in h.commands.shells() {
        assert_eq!(call.req.timeout, Some(Duration::from_secs(600)));
        assert!(call.req.capture && !call.req.detached && call.req.cwd.is_none());
        assert_eq!(call.working_dir, PathBuf::from("/work"));
    }
}

/// Every git call but `clone` given a `repo` runs its line as `git -C <repo>`, the checkout one
/// quoted word, relative or absolute as written, so git resolves it against the run's directory
/// and refuses one that is no checkout itself. The rebase line moves each of its gits there, and
/// reads the state paths absolute, so a rebase in progress is found in that checkout. A `nil`
/// `repo`, written or a `str?` local, is the current directory, as a call without one (§14.5).
#[test]
fn git_calls_given_a_repo_run_in_that_checkout() {
    let h = Harness::new(
        r#"dir := "../plugins — 日本 it's"
none: str? = nil
_ = git.fetch("origin", "main", repo=dir)
_ = git.is_merged("HEAD", into="main", repo=dir)
_ = git.rev_parse("HEAD", repo=dir)
_ = git.current_branch(repo=dir)
_ = git.is_clean(repo="/srv/plugins")
_ = git.changed_files("main", repo=dir)
_ = git.checkout("main", repo=dir)
_ = git.reset("HEAD~1", hard=true, repo=dir)
_ = git.rebase("main", repo=dir)
_ = git.add([ "." ], repo=dir)
_ = git.commit("chore: ✓", repo=dir)
_ = git.push("origin", "HEAD", force=true, repo=dir)
_ = git.rev_parse("HEAD", repo=nil)
_ = git.is_clean(repo=none)"#,
        "",
    );
    let at = "git -C '../plugins — 日本 it'\\''s'";
    let lines = [
        format!("{at} fetch 'origin' 'main'"),
        format!("{at} merge-base --is-ancestor 'HEAD' 'main'"),
        format!("{at} rev-parse --verify --end-of-options 'HEAD'"),
        format!("{at} symbolic-ref --quiet HEAD"),
        "git -C '/srv/plugins' status --porcelain --untracked-files=normal".to_owned(),
        format!(
            "{at} -c core.quotePath=false diff --name-only --no-renames --end-of-options 'main' \
             'HEAD' --"
        ),
        format!("{at} checkout --end-of-options 'main' --"),
        format!("{at} reset --hard --end-of-options 'HEAD~1' --"),
        format!(
            "{at} rev-parse --path-format=absolute --git-path rebase-merge --git-path \
             rebase-apply 2>/dev/null | {{ IFS= read -r merge; IFS= read -r apply; started=; \
             test -e \"$merge\" || test -e \"$apply\" || started=1; {at} rebase \
             --end-of-options 'main' || {{ s=$?; test -n \"$started\" && {at} rebase --abort \
             >/dev/null 2>&1; exit $s; }}; }}"
        ),
        format!("{at} add -- '.'"),
        format!("{at} commit -m 'chore: ✓'"),
        format!("{at} push --force --end-of-options 'origin' 'HEAD'"),
        "git rev-parse --verify --end-of-options 'HEAD'".to_owned(),
        "git status --porcelain --untracked-files=normal".to_owned(),
    ];
    for _ in &lines {
        h.commands.push_shell(ShellOutcome::ok());
    }
    assert_eq!(h.run(), Signal::Proceed);
    let shells = h.commands.shells();
    let cmds: Vec<String> = shells.iter().map(|c| c.req.cmd.label()).collect();
    assert_eq!(cmds, lines);
    for call in &shells {
        assert!(call.req.cwd.is_none(), "{:?}", call.req);
        assert_eq!(call.working_dir, PathBuf::from("/work"));
    }
}

/// A proc a daemon call's test body prints the call's result with: `true` when it worked.
const WORKED: &str = "worked :: proc(r: result[nil, afkd.Daemon_Error]) -> bool {\n  match r {\n    Ok() => true\n    Err(_) => false\n  }\n}\n";

/// `body` after [`WORKED`], which it calls.
fn with_worked(body: &str) -> String {
    format!("{WORKED}{body}")
}

/// `web`, another manual service beside `site`.
const WEB: &str = "web :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n";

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
fn daemon_start_and_restart_send_their_control_and_wait() {
    // Each sends its control to `web`'s whole family (a named service is its whole
    // family) and waits for the answer: anything but a timeout reads `nil`, its
    // `Lifecycle` node closing ok.
    let rows = [
        (
            "start",
            LifecycleOutcome::Completed,
            r#"Start { name: "web", recipe: None }"#,
        ),
        (
            "restart",
            LifecycleOutcome::NoOp,
            r#"Restart { name: "web" }"#,
        ),
    ];
    for (verb, outcome, sent) in rows {
        let h = Harness::new(
            &format!("r := match afkd.{verb}(\"web\", wait=true) {{\n  Ok() => true\n  Err(_) => false\n}}\n$ echo #{{bool.to_str(r)}}"),
            WEB,
        );
        let (signal, command, scope) = answered(&h, outcome);
        assert_eq!(signal, Signal::Proceed, "{verb}");
        assert_eq!(format!("{command:?}"), sent);
        assert_eq!(scope, ControlScope::Family, "{verb}");
        assert_eq!(h.commands.seen(), ["echo 'true'"], "{verb}");
        let label = format!("afkd.{verb}(\"web\", wait=true)");
        assert_eq!(h.closed(&label).0, NodeStatus::Ok, "{verb}");
        assert_eq!(h.node(&label).2, NodeKind::Lifecycle, "{verb}");
    }
}

#[test]
fn a_quitting_daemon_refuses_start_and_reload_as_daemon_errors() {
    // Refuse a start and a reload on a quitting daemon (ADR-0026), each by its own route. The
    // quit has stopped `web`, so the start is refused by the supervisor's ack: an error the
    // caller sees, its node failed, and an ignored one dropped (§7.9).
    let h = Harness::new(
        "r := afkd.start(\"web\", wait=true)\nmatch r {\n  Ok() => { }\n  Err(e) => {\n    $ echo #{e.service} #{e.message}\n  }\n}\n_ = afkd.start(\"web\", wait=true)\n$ echo after",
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
    assert_eq!(
        h.closed("afkd.start(\"web\", wait=true)").0,
        NodeStatus::Failed
    );

    // A quitting daemon queues no reload (the restart reads the config anyway), and its
    // reporter says so to the body that asked.
    let mut h = Harness::new(
        "r := afkd.reload()\nmatch r {\n  Ok() => { }\n  Err(e) => {\n    $ echo #{e.message}\n  }\n}",
        "",
    );
    h.reporter = Arc::new(RecordingReporter::new().refusing_reload(QUIT_REFUSAL));
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("reload_requested:site"));
    assert_eq!(
        h.commands.seen(),
        ["echo 'afkd.reload: the daemon is shutting down'"]
    );
    assert_eq!(h.closed("afkd.reload()").0, NodeStatus::Failed);
}

#[test]
fn daemon_stop_that_times_out_is_a_failed_result() {
    let mut h = Harness::new(
        "r := afkd.stop(\"web\", wait=true, timeout=30s)\nmatch r {\n  Ok() => { }\n  Err(e) => {\n    $ echo #{e.service} #{e.message}\n  }\n}\n_ = afkd.stop(\"web\", wait=true, timeout=30s)\n$ echo after",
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
    let stop = "afkd.stop(\"web\", wait=true, timeout=30s)";
    assert_eq!(h.closed(stop).0, NodeStatus::Failed);
}

#[test]
fn daemon_stop_waits_ten_minutes_unless_a_timeout_is_written() {
    // `~timeout: duration = 10m` (§14.3): the stop is sent first, and only the waiting
    // on `web`'s drain gives up, failing its node.
    let mut h = Harness::new(
        "r := afkd.stop(\"web\", wait=true)\nmatch r {\n  Ok() => { }\n  Err(e) => {\n    $ echo #{e.service} #{e.message}\n  }\n}\n$ echo after",
        WEB,
    );
    h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'web' 'timed out after 10m'", "echo after"]
    );
    assert_eq!(h.clock.inner.waits(), [Duration::from_mins(10)]);
    let requests: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(requests.len(), 1);
    assert!(matches!(&requests[0].command, ServiceControl::Stop(name) if name == "web"));
    assert!(requests[0].ack.is_some());
    assert_eq!(
        h.closed("afkd.stop(\"web\", wait=true)").0,
        NodeStatus::Failed
    );

    // A written timeout replaces the default.
    let h = Harness::new(
        &with_worked(
            "r := afkd.stop(\"web\", wait=true, timeout=1h)\n$ echo #{bool.to_str(worked(r))}",
        ),
        WEB,
    );
    let (signal, command, _) = answered(&h, LifecycleOutcome::Completed);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Stop(name) if name == "web"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    assert_eq!(h.clock.inner.waits(), [Duration::from_hours(1)]);
    assert_eq!(
        h.closed("afkd.stop(\"web\", wait=true, timeout=1h)").0,
        NodeStatus::Ok
    );
}

#[test]
fn calls_that_do_not_wait_never_use_the_default() {
    let mut h = Harness::new(
        &with_worked("a := afkd.stop(self)\nb := afkd.run(self)\nc := afkd.restart(\"web\", wait=false)\nd := afkd.run(\"web\", wait=false)\ne := afkd.stop(\"web\")\n$ echo #{bool.to_str(worked(a))} #{bool.to_str(worked(b))} #{bool.to_str(worked(c))} #{bool.to_str(worked(d))} #{bool.to_str(worked(e))}"),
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
    assert_eq!(
        commands.inner.seen(),
        ["echo 'true' 'true' 'true' 'true' 'true'"]
    );
    assert_eq!(h.clock.inner.waits(), [] as [Duration; 0]);
    // Only the calls on `web` went before the slot ended, to its whole family, and none
    // carries an ack.
    let early = commands.early.lock().unwrap();
    assert!(matches!(&early[..], [
        ControlRequest { command: ServiceControl::Restart { name: restart }, scope: ControlScope::Family, .. },
        ControlRequest { command: ServiceControl::Run { name: run }, scope: ControlScope::Family, .. },
        ControlRequest { command: ServiceControl::Stop(stop), scope: ControlScope::Family, .. },
    ] if restart == "web" && run == "web" && stop == "web"));
    let deferred: Vec<ControlRequest> = commands.rx.lock().unwrap().try_iter().collect();
    assert!(matches!(&deferred[..], [
        ControlRequest { command: ServiceControl::Stop(stop), .. },
        ControlRequest { command: ServiceControl::Run { name: run }, .. },
    ] if stop == "site" && run == "site"));
    assert!(early.iter().chain(&deferred).all(|r| r.ack.is_none()));
}

#[test]
fn a_computed_name_the_daemon_has_no_service_by_is_a_no_op() {
    // §14.3: each verb on a computed name the daemon runs no service by returns `nil` and
    // changes nothing. Nothing reaches the supervisor, so it reports no state for the name,
    // and a waiting call starts no wait (one would time out at once here). The call is still
    // the `Lifecycle` node it opened, closed ok.
    for verb in ["start", "stop", "restart", "run"] {
        for wait in [false, true] {
            let mut h = Harness::new(
                &format!(
                    "who := \"nosuch\"\nr := match afkd.{verb}(\"#{{who}}\", wait={wait}) {{\n  Ok() => true\n  Err(_) => false\n}}\n$ echo #{{bool.to_str(r)}}"
                ),
                WEB,
            );
            h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
            let (ctx, rx) = h.controlled();
            let label = format!("afkd.{verb} wait={wait}");
            assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed, "{label}");
            assert_eq!(h.commands.seen(), ["echo 'true'"], "{label}");
            let sent: Vec<ControlRequest> = rx.try_iter().collect();
            assert!(sent.is_empty(), "{label}: sent {sent:?}");
            assert_eq!(h.clock.inner.waits(), [] as [Duration; 0], "{label}");
            assert_eq!(
                h.closed(&format!("afkd.{verb}(\"nosuch\", wait={wait})")).0,
                NodeStatus::Ok,
                "{label}"
            );
        }
    }
}

#[test]
fn a_computed_name_of_a_service_the_daemon_runs_still_reaches_it() {
    // A computed name the daemon runs a service by is sent as a literal one is: `web`
    // itself, the base of `pool`'s live copies, and one copy by its own name, each to its
    // whole family.
    let mut h = Harness::new(
        "w := \"web\"\n_ = afkd.stop(\"#{w}\")\np := \"pool\"\n_ = afkd.restart(\"#{p}\")\ni := 1\n_ = afkd.run(\"pool.#{int.to_str(i)}\")",
        WEB,
    );
    h.daemon_services
        .extend(["pool.0".to_owned(), "pool.1".to_owned()]);
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert!(
        matches!(&sent[..], [
        ControlRequest { command: ServiceControl::Stop(stop), scope: ControlScope::Family, .. },
        ControlRequest { command: ServiceControl::Restart { name: restart }, scope: ControlScope::Family, .. },
        ControlRequest { command: ServiceControl::Run { name: run }, scope: ControlScope::Family, .. },
    ] if stop == "web" && restart == "pool" && run == "pool.1"),
        "{sent:?}"
    );
    assert!(sent.iter().all(|r| r.ack.is_none()));
}

#[test]
fn a_call_waits_only_when_it_says_wait_true() {
    // Another service, without `wait=true`, is sent to its whole family and not waited on:
    // the next line runs, and no clock wait starts…
    let mut h = Harness::new(
        &with_worked("r := afkd.stop(\"web\")\n$ echo #{bool.to_str(worked(r))}"),
        WEB,
    );
    // A wait would time out at once.
    h.clock = SteppingClock::new([Tick::Elapsed], Duration::ZERO);
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    assert_eq!(h.clock.inner.waits(), [] as [Duration; 0]);
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert!(matches!(&sent[..], [
        ControlRequest { command: ServiceControl::Stop(name), scope: ControlScope::Family, ack: None },
    ] if name == "web"));
    assert_eq!(h.closed("afkd.stop(\"web\")").0, NodeStatus::Ok);

    // …with it, the call waits, bounded by the 10m default…
    let h = Harness::new(
        &with_worked("r := afkd.stop(\"web\", wait=true)\n$ echo #{bool.to_str(worked(r))}"),
        WEB,
    );
    let (signal, command, _) = answered(&h, LifecycleOutcome::Completed);
    assert_eq!(signal, Signal::Proceed);
    assert!(matches!(command, ServiceControl::Stop(name) if name == "web"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);
    assert_eq!(h.clock.inner.waits(), [Duration::from_mins(10)]);

    // …and the running one, passed through a `bool` the checker cannot see through, is
    // deferred.
    let h = Harness::new(
        "halt(self)",
        "halt :: proc(s: afkd.Service, wait := false) {\n  _ = afkd.stop(s.name, wait=wait)\n}\n",
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].command, ServiceControl::Stop(name) if name == "site"));
    assert!(sent[0].ack.is_none());
    assert_eq!(sent[0].scope, ControlScope::One);
    assert_eq!(h.clock.inner.waits(), [] as [Duration; 0]);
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

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.inner.print(stream, text, ctx)
    }
}

#[test]
fn daemon_on_self_is_deferred_until_the_slot_ends() {
    let h = Harness::new(
        &with_worked("r := afkd.stop(self)\n$ echo after #{bool.to_str(worked(r))}"),
        "",
    );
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
    assert_eq!(h.closed("afkd.stop(site)").0, NodeStatus::Ok);
    assert_eq!(h.detail("afkd.stop(site)"), "deferred");

    // A copy naming its family base defers too, and reaches every copy; a failed slot
    // still sends what it deferred.
    let h = Harness::new("_ = afkd.restart(\"site\")\nfail(\"boom\")", "");
    let (ctx, rx) = h.controlled();
    assert_eq!(
        h.run_over(&h.commands, &ctx.with_service("site.1")),
        h.fault("fail", "boom")
    );
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].command, ServiceControl::Restart { name } if name == "site"));
    assert!(sent[0].ack.is_none());
    assert_eq!(sent[0].scope, ControlScope::Family);

    // Waiting on it, through a parameter the checker cannot see through, fails.
    let h = Harness::new(
        "bounce(self)",
        "bounce :: proc(s: afkd.Service) {\n  _ = afkd.restart(s.name, wait=true)\n}\n",
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(
        h.run_over(&h.commands, &ctx),
        h.fault(
            "afkd.restart(s.name",
            "afkd.restart cannot wait on the running service"
        )
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn the_running_service_named_by_its_identity_is_deferred_as_self_is() {
    // A string naming the running copy itself reaches that copy alone, as `self` does.
    let h = Harness::new(
        &with_worked("r := afkd.stop(\"site\")\n$ echo after #{bool.to_str(worked(r))}"),
        "",
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo after 'true'"]);
    let sent: Vec<ControlRequest> = rx.try_iter().collect();
    assert_eq!(sent.len(), 1);
    assert!(matches!(&sent[0].command, ServiceControl::Stop(name) if name == "site"));
    assert!(sent[0].ack.is_none());
    assert_eq!(sent[0].scope, ControlScope::One);
}

#[test]
fn a_scripts_service_calls_go_to_its_daemon_through_the_reporter() {
    // A script's run has no supervisor, so each call leaves the process through the run's
    // reporter, aimed at the local daemon, which judges the name: a qualified one, a
    // computed copy sent without a wait, and one the daemon has no service by, whose
    // message is the call's error, `service` the name as written.
    let mut h = Harness::new(
        &with_worked("svc := \"lunchbox.develop\"\na := afkd.stop(svc, wait=true, timeout=2h)\ni := 1\nb := afkd.run(\"develop.#{int.to_str(i)}\", wait=false)\nweb := \"ウェブ\"\nc := afkd.restart(web)\nmatch c {\n  Ok() => { }\n  Err(e) => {\n    $ echo #{bool.to_str(worked(a))} #{bool.to_str(worked(b))} [#{e.service}] #{e.message}\n  }\n}"),
        "",
    );
    h.reporter = Arc::new(RecordingReporter::new().answering([
        Ok(None),
        Ok(None),
        Err("afkd.restart: no service named ウェブ at /run/user/1000/afkd/sock".to_owned()),
    ]));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'true' 'true' ['ウェブ'] 'afkd.restart: no service named ウェブ at /run/user/1000/afkd/sock'"]
    );
    let calls: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("daemon_call"))
        .collect();
    assert_eq!(
        calls,
        [
            "daemon_call:site:Local:Lifecycle { action: Stop, service: \"lunchbox.develop\", wait: true, timeout: 7200s }",
            "daemon_call:site:Local:Lifecycle { action: Trigger, service: \"develop.1\", wait: false, timeout: 600s }",
            "daemon_call:site:Local:Lifecycle { action: Restart, service: \"ウェブ\", wait: false, timeout: 600s }",
        ]
    );
    // Each is one `Lifecycle` node, as in a daemon's run, failed when the call is.
    let stop = "afkd.stop(\"lunchbox.develop\", wait=true, timeout=2h)";
    assert_eq!(h.node(stop).2, NodeKind::Lifecycle);
    assert_eq!(h.closed(stop).0, NodeStatus::Ok);
    assert_eq!(
        h.closed("afkd.run(\"develop.1\", wait=false)").0,
        NodeStatus::Ok
    );
    assert_eq!(h.closed("afkd.restart(\"ウェブ\")").0, NodeStatus::Failed);
}

#[test]
fn a_scripts_lane_calls_go_to_its_daemon_through_the_reporter() {
    // The read is the daemon's answer, the set and the reset are sent, and a capacity out
    // of range is refused before anything is sent, as in a daemon's run.
    let mut h = Harness::new(
        &with_worked("lane := \"ops.重い\"\nn := ok(afkd.get_capacity(lane)) ?? -1\ns := afkd.set_capacity(lane, 2)\nr := afkd.reset_capacity(lane)\nwide := 40\nbig := afkd.set_capacity(lane, wide)\nnope := \"nope\"\nmissing := ok(afkd.get_capacity(nope)) ?? -1\nmatch r {\n  Ok() => { }\n  Err(r_err) => match big {\n    Ok() => { }\n    Err(big_err) => {\n      $ echo #{int.to_str(n)} #{bool.to_str(worked(s))} #{int.to_str(missing)} [#{r_err.service}] #{r_err.message} / #{big_err.message}\n    }\n  }\n}"),
        "",
    );
    h.reporter = Arc::new(RecordingReporter::new().answering([
        Ok(Some(3)),
        Ok(None),
        Err("afkd.reset_capacity: the daemon at orion:8788 did not answer".to_owned()),
        Err("afkd.get_capacity: no queue named nope at orion:8788".to_owned()),
    ]));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '3' 'true' '-1' [''] 'afkd.reset_capacity: the daemon at orion:8788 did not answer' / 'capacity must be 0 to 32, not 40'"]
    );
    let calls: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("daemon_call"))
        .collect();
    assert_eq!(
        calls,
        [
            "daemon_call:site:Local:GetCapacity(\"ops.重い\")",
            "daemon_call:site:Local:SetCapacity { queue: \"ops.重い\", capacity: 2 }",
            "daemon_call:site:Local:ResetCapacity(\"ops.重い\")",
            "daemon_call:site:Local:GetCapacity(\"nope\")",
        ]
    );
    // Nothing went to an in-process lane.
    assert!(!h.reporter.saw("queue_capacity_requested"));
}

/// A password with a space and wide characters, which no record may show.
const SECRET: &str = "s3cret 秘密";

#[test]
fn a_call_with_a_daemon_goes_to_that_daemon_even_from_a_daemons_run() {
    // Even with a supervisor at hand, a call that names a daemon leaves the process for it,
    // and the running service's own name there is another daemon's service: sent and waited
    // on, never deferred.
    let mut h = Harness::new(
        &with_worked(&format!(
            "orion := afkd.connect(\"orion\", password=\"{SECRET}\")\na := afkd.stop(\"site\", daemon=orion, wait=true, timeout=2h)\nb := afkd.set_capacity(\"ops.重い\", 2, daemon=orion)\nn := ok(afkd.get_capacity(\"ops.重い\", daemon=orion)) ?? -1\nr := afkd.reset_capacity(\"ops.重い\", daemon=orion)\nl := afkd.reload(daemon=orion)\nq := afkd.quit(daemon=orion)\nmatch l {{\n  Ok() => {{ }}\n  Err(e) => {{\n    $ echo #{{bool.to_str(worked(a))}} #{{bool.to_str(worked(b))}} #{{int.to_str(n)}} #{{bool.to_str(worked(r))}} #{{bool.to_str(worked(q))}} [#{{e.service}}] #{{e.message}}\n  }}\n}}"
        )),
        "",
    );
    h.reporter = Arc::new(
        RecordingReporter::new().answering([
            Ok(None),
            Ok(None),
            Ok(Some(3)),
            Ok(None),
            Err(
                "afkd.reload: the daemon at orion:8788 refused it: the daemon is shutting down"
                    .to_owned(),
            ),
            Ok(None),
        ]),
    );
    let (ctx, rx) = h.controlled();
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'true' 'true' '3' 'true' 'true' [''] 'afkd.reload: the daemon at orion:8788 refused it: the daemon is shutting down'"]
    );
    let remote = "Remote { addr: \"orion:8788\", has_password: true, .. }";
    let calls: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("daemon_call"))
        .collect();
    assert_eq!(
        calls,
        [
            format!("daemon_call:site:{remote}:Lifecycle {{ action: Stop, service: \"site\", wait: true, timeout: 7200s }}"),
            format!("daemon_call:site:{remote}:SetCapacity {{ queue: \"ops.重い\", capacity: 2 }}"),
            format!("daemon_call:site:{remote}:GetCapacity(\"ops.重い\")"),
            format!("daemon_call:site:{remote}:ResetCapacity(\"ops.重い\")"),
            format!("daemon_call:site:{remote}:Reload"),
            format!("daemon_call:site:{remote}:Quit"),
        ]
    );
    // Nothing reached this daemon: no control, no deferred stop of the running service,
    // no lane, no reload and no quit.
    assert!(rx.try_iter().next().is_none());
    assert!(!h.reporter.saw("queue_capacity_requested"));
    assert!(!h.reporter.saw("reload_requested"));
    assert!(!h.reporter.saw("quit_requested"));
    // Each node reads as the call is written, the daemon `{…}`, with the endpoint after it.
    let stop = "afkd.stop(\"site\", daemon={…}, wait=true, timeout=2h) at orion:8788";
    assert_eq!(h.closed(stop).0, NodeStatus::Ok);
    let reload = "afkd.reload(daemon={…}) at orion:8788";
    assert_eq!(h.closed(reload).0, NodeStatus::Failed);
}

#[test]
fn a_daemons_password_shows_in_no_trace_or_message() {
    // The trace labels name the endpoint, and an error the daemon's message; the password,
    // written or in a computed endpoint's daemon, is in none of them.
    let mut h = Harness::new(
        &format!(
            "d := afkd.connect(\"build-box.lan:9000\", password=\"{SECRET}\")\nr := afkd.restart(\"ウェブ\", wait=true, daemon=d)\nep := \"東京:http\"\nbad := afkd.connect(ep, password=\"{SECRET}\")\ns := afkd.stop(\"ウェブ\", wait=true, daemon=bad)\nmatch r {{\n  Ok() => {{ }}\n  Err(r_err) => match s {{\n    Ok() => {{ }}\n    Err(s_err) => {{\n      $ echo #{{r_err.message}} / [#{{s_err.service}}] #{{s_err.message}}\n    }}\n  }}\n}}"
        ),
        "",
    );
    h.reporter = Arc::new(
        RecordingReporter::new().answering([Err(
            "afkd.restart: the daemon at build-box.lan:9000 refused the connection: wrong password"
                .to_owned(),
        )]),
    );
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'afkd.restart: the daemon at build-box.lan:9000 refused the connection: wrong password' / ['ウェブ'] 'afkd.stop: \"東京:http\" is not a host[:port]: a host name holds only ASCII letters, digits, hyphens and dots'"]
    );
    // The daemon is `{…}` in the call as the trace writes it, so its password is never in it.
    let restart = "afkd.restart(\"ウェブ\", wait=true, daemon={…}) at build-box.lan:9000";
    assert_eq!(
        record.failures(),
        [(
            Some(restart),
            "the daemon at build-box.lan:9000 refused the connection: wrong password"
        )]
    );
    // The endpoint that is no host[:port] never reached the reporter.
    let shown = h.reporter.snapshot().join("\n");
    assert_eq!(shown.matches("daemon_call").count(), 1, "{shown}");
    for seen in [
        shown,
        format!("{:?}", record.nodes),
        format!("{:?}", record.failed),
    ] {
        assert!(!seen.contains(SECRET), "{seen}");
    }
}

#[test]
fn a_daemon_value_never_shows_its_password_and_compares_by_what_named_it() {
    // `connect` never fails, even on an endpoint no call could dial; copies are one daemon,
    // and a daemon does not interpolate.
    let h = Harness::new(
        &format!(
            "a := afkd.connect(\"orion\", password=\"{SECRET}\")\nb := a\nc := afkd.connect(\"orion\")\nempty := \"\"\nbad := afkd.connect(empty)\n$ echo #{{bool.to_str(a == b)}} #{{bool.to_str(a == c)}} #{{bool.to_str(bad == bad)}}"
        ),
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' 'false' 'true'"]);
    let daemon = Val::Daemon(Box::new(Daemon::new(
        "orion".to_owned(),
        Some(SECRET.to_owned()),
    )));
    let shown = format!("{daemon:?}");
    assert!(!shown.contains(SECRET), "{shown}");
    assert_eq!(daemon.describe(), "a daemon");
    assert_eq!(
        daemon.interp_text(),
        Err("a daemon does not interpolate".to_owned())
    );
    assert_eq!(daemon.to_data(), None);
}

#[test]
fn a_run_that_reaches_no_daemon_says_so_in_its_error() {
    // The reporter's default: a detached run with nobody to serve its call.
    let h = Harness::new(
        "r := afkd.stop(\"web\", wait=true)\nmatch r {\n  Ok() => { }\n  Err(e) => {\n    $ echo [#{e.service}] #{e.message}\n  }\n}",
        WEB,
    );
    let ctx = h.ctx().with_report(ReportHandle::noop());
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo ['web'] 'afkd.stop: this run reaches no daemon'"]
    );
}

#[test]
fn daemon_reload_and_quit_are_nodes_of_their_own() {
    let h = Harness::new(
        "r := match afkd.reload() {\n  Ok() => true\n  Err(_) => false\n}\nq := match afkd.quit() {\n  Ok() => true\n  Err(_) => false\n}\n$ echo #{bool.to_str(r)} #{bool.to_str(q)}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("reload_requested:site"));
    assert!(h.reporter.saw("quit_requested:site"));
    assert_eq!(h.commands.seen(), ["echo 'true' 'true'"]);
    // Each is a `Lifecycle` node of its own, closed ok, as the call is written.
    for label in ["afkd.reload()", "afkd.quit()"] {
        assert_eq!(h.node(label).2, NodeKind::Lifecycle, "{label}");
        assert_eq!(h.closed(label).0, NodeStatus::Ok, "{label}");
    }
    assert_eq!(h.opened().len(), 3);
}

#[test]
fn daemon_quit_that_reaches_no_daemon_is_a_daemon_error() {
    // A script has no daemon in its process: its reporter says the quit reached none,
    // and the body decides; the run carries on.
    let mut h = Harness::new(
        "q := afkd.quit()\nmatch q {\n  Ok() => { }\n  Err(e) => {\n    $ echo #{e.message}\n  }\n}\n$ echo after",
        "",
    );
    h.reporter = Arc::new(RecordingReporter::new().refusing_quit("no afkd daemon reachable"));
    assert_eq!(h.run(), Signal::Proceed);
    assert!(h.reporter.saw("quit_requested:site"));
    assert_eq!(
        h.commands.seen(),
        ["echo 'afkd.quit: no afkd daemon reachable'", "echo after"]
    );
    // The refusal is the node's failure, said once where it arose.
    assert_eq!(h.closed("afkd.quit()").0, NodeStatus::Failed);
    let (id, ..) = h.node("afkd.quit()");
    let failed: Vec<_> = h
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            TraceEvent::Failed { id, error } => Some((id, error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        failed,
        [(Some(id), "afkd.quit: no afkd daemon reachable".to_owned())]
    );
}

/// A script whose `main` runs `body`, its arguments `args`.
#[track_caller]
fn run_script(h: &Harness, args: &[&str]) -> Signal {
    let ctx = h.ctx().with_payload(Payload::Args(
        args.iter().map(ToString::to_string).collect(),
    ));
    h.run_body(&h.commands, &Harness::slot(h.config.main.as_ref()), &ctx)
}

/// The events `reporter` recorded whose tag starts with `prefix`.
fn recorded(reporter: &RecordingReporter, prefix: &str) -> Vec<String> {
    reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with(prefix))
        .collect()
}

#[test]
fn io_read_line_in_a_service_run_is_nil_at_once() {
    // §14.11: a service run has no user, so the reporter's default answers `nil` without
    // a prompt, and the run goes on as at end of input.
    let h = Harness::new(
        "a := io.read_line(\"名前: \")\nb := io.read_line()\n$ echo #{bool.to_str(a == nil)} #{bool.to_str(b == nil)}\n$ echo after",
        "",
    );
    let ctx = h.ctx().with_report(ReportHandle::noop());
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' 'true'", "echo after"]);
}

#[test]
fn a_scripts_read_line_asks_its_reporter() {
    // A script's reporter reads the terminal: each call shows its prompt, `""` when left
    // out, and once the typed lines run out it is end of input. An empty line is `""`.
    let mut h = Harness::case(
        "import \"std:bool\"\nimport \"std:io\"\n\nmain :: proc() {\n  a := io.read_line(\"branch: \")\n  b := io.read_line()\n  c := io.read_line(\"x\")\n  $ echo [#{a ?? \"nil\"}] [#{b ?? \"nil\"}] #{bool.to_str(c == nil)}\n}\n",
    );
    h.reporter = Arc::new(RecordingReporter::new().typing(&["feature/日本 ✓", ""]));
    assert_eq!(run_script(&h, &[]), Signal::Proceed);
    assert_eq!(
        recorded(&h.reporter, "read_line"),
        [
            "read_line:site:branch: ",
            "read_line:site:",
            "read_line:site:x"
        ]
    );
    assert_eq!(h.commands.seen(), ["echo ['feature/日本 ✓'] [''] 'true'"]);
}

#[test]
fn io_prints_go_through_the_command_seam() {
    // §14.11: `print` writes its text as is, `println` and `eprintln` add the newline,
    // a left-out text writes an empty line, and a multi-line text is one write.
    let h = Harness::new(
        "io.print(\"a \")\nio.println(\"日本 ✓\\nsecond\")\nio.println()\n$ echo between\nio.print(\"\")\nio.eprintln(\"done\")",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.printed(),
        [
            (LogStream::Stdout, "a ".to_owned()),
            (LogStream::Stdout, "日本 ✓\nsecond\n".to_owned()),
            (LogStream::Stdout, "\n".to_owned()),
            (LogStream::Stdout, String::new()),
            (LogStream::Stderr, "done\n".to_owned()),
        ]
    );
    assert_eq!(h.commands.seen(), ["echo between"]);
    // No node of its own, as `io.read_line`'s.
    assert_eq!(
        h.opened()
            .into_iter()
            .map(|(.., label)| label)
            .collect::<Vec<_>>(),
        ["echo between"]
    );
}

#[test]
fn a_failed_stdout_print_ends_the_run_quietly() {
    // Stdout is gone, as a script piped into `head` finds: the run ends there as a
    // success, with no fault recorded, and nothing after it runs.
    let mut h = Harness::new("io.println(\"x\")\n$ echo never", "");
    h.commands = MockCommands::new().failing_prints();
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(h.commands.seen(), [] as [String; 0]);
    assert!(record.failures().is_empty(), "{:?}", record.failures());

    // From inside a scope in a `parallel` branch: the scope tears down, no later branch
    // launches and nothing after the statement runs.
    let mut h = Harness::new(
        "parallel(max=1) {\n  with git.worktree(\"main\") {\n    io.print(\"日本 ✓ \")\n    $ echo never\n  }\n  $ echo sibling\n}\n$ echo after",
        "",
    );
    h.commands = MockCommands::new().failing_prints();
    let (signal, record) = h.recorded_run();
    assert_eq!(signal, Signal::Proceed);
    assert!(h.commands.seen().is_empty(), "{:?}", h.commands.seen());
    assert_eq!(
        (h.worktrees.created().len(), h.worktrees.teardown_count()),
        (1, 1)
    );
    assert!(record.failures().is_empty(), "{:?}", record.failures());
}

#[test]
fn a_failed_stderr_print_is_dropped() {
    // Only a gone stdout ends the run: a line stderr could not take is dropped.
    let mut h = Harness::new("io.eprintln(\"warned\")\n$ echo after", "");
    h.commands = MockCommands::new().failing_prints();
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.printed(),
        [(LogStream::Stderr, "warned\n".to_owned())]
    );
    assert_eq!(h.commands.seen(), ["echo after"]);
}

/// A lane declared at capacity 3.
const HEAVY: &str = "\nheavy :: queue {\n  capacity 3\n}\n";

#[test]
fn daemon_set_capacity_sets_a_lanes_capacity() {
    let h = Harness::new(
        "_ = afkd.set_capacity(\"heavy\", 1)\n_ = afkd.set_capacity(\"heavy\", 0)\nn := 40\nr := afkd.set_capacity(\"heavy\", n)\nm := -1\nq := afkd.set_capacity(\"heavy\", m)\nmatch r {\n  Ok() => { }\n  Err(r_err) => match q {\n    Ok() => { }\n    Err(q_err) => {\n      $ echo [#{r_err.service}] #{r_err.message} #{q_err.message}\n    }\n  }\n}\n_ = afkd.set_capacity(\"heavy\", n)\n$ echo after",
        HEAVY,
    );
    // The bare one out of range is dropped, and the run goes on (§7.9).
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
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
        .filter(|e| e.starts_with("queue_capacity_requested"))
        .collect();
    assert_eq!(
        requested,
        [
            "queue_capacity_requested:site:heavy:1",
            "queue_capacity_requested:site:heavy:0",
        ]
    );
    let set = "afkd.set_capacity(\"heavy\", 1)";
    assert_eq!(h.closed(set).0, NodeStatus::Ok);
    assert_eq!(h.node(set).2, NodeKind::Lifecycle);
    assert_eq!(h.detail(set), "capacity 1");
}

#[test]
fn daemon_reset_capacity_restores_the_declared_capacity() {
    let h = Harness::new(
        &with_worked("_ = afkd.set_capacity(\"heavy\", 1)\nr := afkd.reset_capacity(\"heavy\")\n$ echo #{bool.to_str(worked(r))}"),
        HEAVY,
    );
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    assert!(h.reporter.saw("queue_capacity_requested:site:heavy:3"));
    assert_eq!(h.commands.seen(), ["echo 'true'"]);

    // An interpreter given no lanes cannot restore one.
    let mut h = Harness::new(
        "r := afkd.reset_capacity(\"heavy\")\nmatch r {\n  Ok() => { }\n  Err(e) => {\n    $ echo [#{e.service}] #{e.message}\n  }\n}\n_ = afkd.reset_capacity(\"heavy\")\n$ echo after",
        HEAVY,
    );
    h.queues.clear();
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo [''] 'no queue heavy is declared'", "echo after"]
    );
    assert!(!h.reporter.saw("queue_capacity_requested"));
}

/// What a configuration's run names: a service and a lane both configurations declare, a
/// name spelling another configuration's, itself, and a proc that sends to an agent in a
/// sandbox.
const NAMED_WITHIN: [&str; 2] = [
    "_ = afkd.start(\"builder\")\nother := \"ops/builder\"\n_ = afkd.stop(other)\n_ = afkd.set_capacity(\"heavy\", 3)\nn := ok(afkd.get_capacity(\"heavy\")) ?? -1\nr := afkd.reset_capacity(\"heavy\")\nwith queue(heavy) {\n  helper()\n}\n_ = afkd.restart(self)\n$ echo #{int.to_str(n)} #{bool.to_str(worked(r))}",
    "\nbuilder :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n\nheavy :: queue {\n  capacity 2\n}\n\nstrict :: jail {\n  network []\n}\n\nreviewer :: agent(claude) {\n  timeout 5m\n}\n\nhelper :: proc() {\n  jailed strict {\n    _ = ask reviewer(\"レビュー — 見直し\")\n  }\n}\n",
];

/// Runs `h`'s service `service` with a control handle: its signal, and every control request
/// it sent, the deferred ones last.
fn run_controlled(h: &Harness, service: &str) -> (Signal, Vec<ControlRequest>) {
    let (ctx, rx) = h.controlled();
    let declared = h.service(service);
    let body = Harness::slot(declared.on_trigger.as_ref());
    // The supervisor stamps the configuration the service carries, never one read off its name.
    let mut ctx = ctx.with_service(service);
    if let Some(configuration) = &declared.configuration {
        ctx = ctx.with_configuration(configuration.clone());
    }
    let signal = h.run_body(&h.commands, &body, &ctx);
    (signal, rx.try_iter().collect())
}

/// A service of a package named by a path, which calls its package's proc and names `self`.
const NESTED_PACKAGE: &str = "import \"afkd\"; import \"svc:manual\"\n\nhelper :: proc() {\n  $ echo helped\n}\n\nsite :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    helper()\n    _ = afkd.restart(self)\n  }\n}\n";

#[test]
fn a_service_of_a_package_named_by_a_path_resolves_its_names_bare_and_under_a_configuration() {
    // `harbor/webapp.site` holds a `/` that no configuration put there: bare, its run
    // resolves `helper` and `self` to the package's own, and under `develop` to `develop`'s.
    let files = [
        ("daemon.afk", "import \"harbor/webapp\"\n"),
        ("harbor/webapp/app.afk", NESTED_PACKAGE),
    ];
    let h = Harness::files(&files);
    let (signal, sent) = run_controlled(&h, "harbor/webapp.site");
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(lifecycle_names(&sent), ["restart harbor/webapp.site"]);
    assert_eq!(h.commands.seen(), ["echo helped"]);

    let h = Harness::files(&files).under("develop");
    let (signal, sent) = run_controlled(&h, "develop/harbor/webapp.site");
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        lifecycle_names(&sent),
        ["restart develop/harbor/webapp.site"]
    );
    assert_eq!(h.commands.seen(), ["echo helped"]);
}

/// The `name` of each lifecycle command in `sent`, as `stop develop/ops/builder`.
fn lifecycle_names(sent: &[ControlRequest]) -> Vec<String> {
    sent.iter()
        .map(|request| match &request.command {
            ServiceControl::Start { name, .. } => format!("start {name}"),
            ServiceControl::Stop(name) => format!("stop {name}"),
            ServiceControl::Restart { name } => format!("restart {name}"),
            other => format!("{other:?}"),
        })
        .collect()
}

#[test]
fn a_configurations_run_resolves_every_name_within_its_configuration() {
    // Under `develop`, every name the run writes is `develop`'s: the service and the lane
    // `ops` declares too are never reached, and `ops/builder` names `develop`'s
    // `ops/builder`, which is nothing, so its stop is a no-op the supervisor never sees.
    let mut h = Harness::new(&with_worked(NAMED_WITHIN[0]), NAMED_WITHIN[1]).under("develop");
    h.daemon_services.push("ops/builder".to_owned());
    h.worker.push(RunOutcome::finished());
    let (signal, sent) = run_controlled(&h, "develop/site");
    // The proc and the sandbox resolved: an unknown one fails the run.
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        lifecycle_names(&sent),
        ["start develop/builder", "restart develop/site"]
    );
    assert_eq!(sent[1].scope, ControlScope::One);
    // A node is the call as written; the name it reached is the control's.
    assert_eq!(h.closed("afkd.start(\"builder\")").0, NodeStatus::Ok);
    assert_eq!(h.closed("afkd.stop(\"ops/builder\")").0, NodeStatus::Ok);
    let requested: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("queue_capacity_requested"))
        .collect();
    assert_eq!(
        requested,
        [
            "queue_capacity_requested:site:develop/heavy:3",
            "queue_capacity_requested:site:develop/heavy:2",
        ]
    );
    // The capacity read is `develop/heavy`'s, and the block took its place on that lane,
    // making no lane of the bare name.
    assert_eq!(h.commands.seen(), ["echo '2' 'true'"]);
    assert!(h.lanes.existing("heavy").is_none());
    let tasks = h.worker.tasks();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].agent_name, "develop/reviewer");
    let strict = h
        .sandboxes
        .iter()
        .find(|(name, _)| name == "develop/strict")
        .map(|(_, policy)| policy.clone().named("strict"));
    assert_eq!(tasks[0].sandbox.0, Vec::from_iter(strict));

    // A daemon on its own files runs the same code on the names as written.
    let h = Harness::new(&with_worked(NAMED_WITHIN[0]), NAMED_WITHIN[1]);
    h.worker.push(RunOutcome::finished());
    let (signal, sent) = run_controlled(&h, "site");
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(lifecycle_names(&sent), ["start builder", "restart site"]);
    assert_eq!(h.closed("afkd.stop(\"ops/builder\")").0, NodeStatus::Ok);
    assert!(h.reporter.saw("queue_capacity_requested:site:heavy:3"));
    assert_eq!(h.worker.tasks()[0].agent_name, "reviewer");
}

#[test]
fn daemon_get_capacity_reads_the_lanes_capacity_as_it_is_now() {
    const READ: &str = "match afkd.get_capacity(\"heavy\") {\n  Ok(n) => $ echo #{int.to_str(n)}\n  Err(err) => $ echo [#{err.service}] #{err.message}\n}";
    // Assert the call is a read: it opens no node and asks the daemon for nothing.
    #[track_caller]
    fn read_only(h: &Harness) {
        let opened = h.opened();
        assert!(
            opened.iter().all(|(.., label)| !label.starts_with("afkd.")),
            "{opened:?}"
        );
        assert!(!h.reporter.saw("queue_capacity_requested"));
    }

    // The declared capacity, as the lanes were built at.
    let h = Harness::new(READ, HEAVY);
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '3'"]);
    read_only(&h);

    // The capacity the CLI or the dashboard set on the lane, then the declared one a
    // reload writes back.
    let h = Harness::new(READ, HEAVY);
    h.lane("heavy").set_capacity(1);
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    h.lanes.apply_capacity(&h.queues);
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '1'", "echo '3'"]);
    read_only(&h);

    // A lane the run was not given is an `Err`, and the run goes on.
    let mut h = Harness::new(READ, HEAVY);
    h.queues.clear();
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo [''] 'no queue heavy is declared'"]
    );
    read_only(&h);
}

#[test]
fn daemon_capacity_calls_find_a_lane_written_in_another_case() {
    // The load check folds a lane's name, so a daemon's run finds the lane the same way and
    // names it as declared.
    let h = Harness::new(
        &with_worked("a := afkd.set_capacity(\"HEAVY\", 1)\nb := ok(afkd.get_capacity(\"Heavy\")) ?? -1\nc := afkd.reset_capacity(\"hEAVY\")\n$ echo #{bool.to_str(worked(a))} #{int.to_str(b)} #{bool.to_str(worked(c))}"),
        HEAVY,
    );
    h.lane("heavy").set_capacity(2);
    assert_eq!(h.run_in_daemon(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'true' '2' 'true'"]);
    let requested: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("queue_capacity_requested"))
        .collect();
    assert_eq!(
        requested,
        [
            "queue_capacity_requested:site:heavy:1",
            "queue_capacity_requested:site:heavy:3",
        ]
    );
    // Each node is the call as written, though the lane is the one as declared.
    assert_eq!(
        h.closed("afkd.set_capacity(\"HEAVY\", 1)").0,
        NodeStatus::Ok
    );
    assert_eq!(h.closed("afkd.reset_capacity(\"hEAVY\")").0, NodeStatus::Ok);
}

#[test]
fn env_get_reads_the_daemons_environment_when_evaluated() {
    // A name computed at run time, and one only this test sets, and never removes: an
    // empty variable is a value, not `nil` (§5.7, §14.6). Unset reading `nil` is the run
    // case `missing_keys_and_unset_env_read_as_nil`.
    std::env::set_var("AFKD_EVAL_EMPTY_7F3A", "");
    let h = Harness::new(
        r##"a := "PA"
name := "#{a}TH"
$ echo #{env.get(name) ?? "no PATH"}
empty := "AFKD_EVAL_EMPTY_7F3A"
$ echo #{env.get(empty) ?? "fallback ünï"}"##,
        "",
    );
    let path = std::env::var("PATH").expect("the test runs with a PATH");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [format!("echo {}", shell_quote(&path)), "echo ''".to_owned()]
    );
}

#[test]
fn env_get_of_a_non_unicode_value_faults() {
    // A run case reads the real environment and cannot set a value that is not UTF-8
    // (§14.5). The variable is this test's own, so no other test reads it.
    use std::os::unix::ffi::OsStringExt;
    let name = "AFKD_EVAL_NON_UNICODE_2C9E";
    std::env::set_var(name, std::ffi::OsString::from_vec(vec![b'o', b'k', 0xFF]));
    let h = Harness::new(&format!("env.get(\"{name}\")\n$ echo never"), "");
    assert_eq!(
        h.run(),
        h.fault(
            "env.get",
            &format!("the environment variable {name} is not valid unicode")
        )
    );
    assert_eq!(h.commands.seen(), [] as [String; 0]);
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
        let mut reads = self.reads.lock().unwrap_or_else(PoisonError::into_inner);
        *reads += 1;
        self.start
            .checked_sub(Duration::from_secs(u64::from(*reads)))
            .unwrap()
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
fn time_readings_compare_and_measure_on_the_monotonic_clock() {
    // Rows (each clock read's step, the wall readings, the program) → what it echoes.
    // At 250ms a read, `time.now` reads once and `time.since` once more, so a fresh
    // reading is under a second, and a later reading orders after an earlier one under
    // all six comparisons. At one monotonic instant two readings are one, held in a list
    // too (a list's `==` agrees with the order). With the system
    // clock set back an hour between two readings while the monotonic one moves on a
    // second a read, neither `since` nor the order moves, though `to_unix` reverses and
    // each reading's text is its own wall time.
    let quarter = Duration::from_millis(250);
    let jumped = || {
        FakeUnixClock::new([
            wall(1_791_551_760, "2026-10-09T15:16:00+02:00"),
            wall(1_791_548_161, "2026-10-09T14:16:01+02:00"),
        ])
    };
    let rows: [(Duration, Option<FakeUnixClock>, &str, &[&str]); 4] = [
        (
            quarter,
            None,
            "$ echo #{bool.to_str(time.since(time.now()) < 1s)} #{duration.to_str(time.since(time.now()))}",
            &["echo 'true' '250ms'"],
        ),
        (
            quarter,
            None,
            "a := time.now()\nb := time.now()\n$ echo #{bool.to_str(a == b)} #{bool.to_str(a != b)} #{bool.to_str(a < b)} #{bool.to_str(a <= b)} #{bool.to_str(a > b)} #{bool.to_str(a >= b)} #{bool.to_str([a] == [b])}\n$ echo #{bool.to_str(b > a)} #{bool.to_str(b >= a)} #{bool.to_str(a == a)} #{bool.to_str(a <= a)} #{bool.to_str(a < a)} #{duration.to_str(time.since(a))}",
            &[
                "echo 'false' 'true' 'true' 'true' 'false' 'false' 'false'",
                "echo 'true' 'true' 'true' 'true' 'false' '500ms'",
            ],
        ),
        (
            Duration::ZERO,
            None,
            "a := time.now()\nb := time.now()\n$ echo #{bool.to_str(a == b)} #{bool.to_str(a <= b)} #{bool.to_str(a >= b)} #{bool.to_str(a < b)} #{bool.to_str([a] == [b])}",
            &["echo 'true' 'true' 'true' 'false' 'true'"],
        ),
        (
            Duration::from_secs(1),
            Some(jumped()),
            "a := time.now()\nb := time.now()\n$ echo #{bool.to_str(b > a)} #{duration.to_str(time.since(a))} #{duration.to_str(time.since(b))} #{bool.to_str(time.to_unix(b) < time.to_unix(a))}\n$ echo #{time.to_str(a)} #{time.to_str(b)}",
            &[
                "echo 'true' '2s' '2s' 'true'",
                "echo '2026-10-09T15:16:00+02:00' '2026-10-09T14:16:01+02:00'",
            ],
        ),
    ];
    for (step, unix, body, seen) in rows {
        let mut h = Harness::new(body, "");
        h.clock = SteppingClock::new([], step);
        if let Some(unix) = unix {
            h.unix = unix;
        }
        assert_eq!(h.run(), Signal::Proceed, "{body}");
        assert_eq!(h.commands.seen(), seen, "{body}");
        let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
        assert!(
            kinds.iter().all(|kind| *kind == NodeKind::Cmd),
            "reading the clock opens no node: {kinds:?}"
        );
    }
}

#[test]
fn time_calendar_calls_go_through_the_unix_seam() {
    // The fake calendar spells what reached it: second `s` reads `@s`, a format is
    // `<layout>@s`, a day starts at a multiple of 86 400 and 1970-01-01 is a Thursday. Its
    // now is 1 791 551 760, a Friday, whose day starts at 1 791 504 000.
    let h = Harness::new(
        r#"t := time.from_unix(5)
$ echo #{time.to_str(t)} #{int.to_str(time.to_unix(t))} #{time.format(t, "%A %-d — 日本 ✓")} #{time.format(t, "")}
$ echo #{str.from_enum(time.weekday(t))} #{str.from_enum(time.weekday(time.from_unix(-1)))} #{str.from_enum(time.weekday(time.now()))}
d := time.today()
$ echo #{time.to_str(d)} #{int.to_str(time.to_unix(d))} #{time.format(d, "%F")}"#,
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '@5' '5' '%A %-d — 日本 ✓@5' '@5'",
            "echo 'Thu' 'Wed' 'Fri'",
            "echo '@1791504000' '1791504000' '%F@1791504000'",
        ]
    );
    let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
    assert_eq!(kinds, [NodeKind::Cmd; 3], "a time call opens no node");
}

#[test]
fn time_weekday_gives_the_members_of_time_weekday() {
    // The fake calendar's 1970-01-01 is a Thursday and its now a Friday. A day read is its
    // `time.Weekday` member, written as its name, which `==` and `!=` compare with a member
    // and a member in full.
    let h = Harness::new(
        r"for k in 0..<7 {
  $ echo #{str.from_enum(time.weekday(time.from_unix(k * 86400)))}
}
now := time.weekday(time.now())
$ echo #{bool.to_str(now == Fri)} #{bool.to_str(now == time.Weekday.Thu)} #{bool.to_str(now != Sat)} #{str.from_enum(now)}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    let seen = h.commands.seen();
    assert_eq!(
        seen,
        [
            "echo 'Thu'",
            "echo 'Fri'",
            "echo 'Sat'",
            "echo 'Sun'",
            "echo 'Mon'",
            "echo 'Tue'",
            "echo 'Wed'",
            "echo 'true' 'false' 'true' 'Fri'",
        ]
    );
    let mut week: Vec<&str> = seen[..7]
        .iter()
        .map(|line| line.trim_start_matches("echo '").trim_end_matches('\''))
        .collect();
    week.sort_unstable();
    let mut members = EnumType::weekday().members;
    members.sort_unstable();
    assert_eq!(
        week, members,
        "a week of days gives each member of the checker's time.Weekday once"
    );
}

/// A proc showing what `time.parse` gives: the time its `Ok` holds, or `Err:` and its error's
/// `message`.
const SHOW_PARSE: &str = r##"
show_parse :: proc(text: str, layout: str) -> str {
  match time.parse(text, layout) {
    Ok(t) => return "#{time.to_str(t)}"
    Err(err) => return "Err: #{err.message}"
  }
}
"##;

#[test]
fn time_parse_gives_a_time_or_why() {
    // The fake reads a text as its seconds. The text reaches it trimmed, and the error quotes
    // it as it was given, a newline inside it escaped.
    let h = Harness::new(
        r#"$ echo #{show_parse(" 42\n", "%s")} #{show_parse("-7", "%s")}
$ echo #{show_parse("soon ✓", "%s")}
$ echo #{show_parse(" 4\n2 ", "%F %H:%M")}"#,
        SHOW_PARSE,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '@42' '@-7'",
            "echo 'Err: cannot read \"soon ✓\" as \"%s\": no digits in soon ✓'",
            "echo 'Err: cannot read \" 4\\n2 \" as \"%F %H:%M\": no digits in 4\n2'",
        ]
    );
}

#[test]
fn time_add_moves_both_readings() {
    // The wall reading moves by `d`'s whole seconds, rounded down, and the monotonic one by
    // `d` exactly, so `since` and the order read the exact move. The clock stands still.
    let mut h = Harness::new(
        r"now := time.now()
later := time.add(now, 1500ms)
earlier := time.add(now, -500ms)
$ echo #{int.to_str(time.to_unix(later) - time.to_unix(now))} #{int.to_str(time.to_unix(earlier) - time.to_unix(now))} #{time.to_str(later)}
$ echo #{bool.to_str(later > now)} #{bool.to_str(earlier < now)} #{bool.to_str(time.add(now, 0s) == now)} #{bool.to_str(time.add(later, -1500ms) == now)}
$ echo #{duration.to_str(time.since(time.add(now, -2s)))} #{duration.to_str(time.since(time.add(now, -1ms)))} #{duration.to_str(time.since(later))}
epoch := time.from_unix(0)
$ echo #{int.to_str(time.to_unix(time.add(epoch, 24h)))} #{time.to_str(time.add(epoch, -1ms))} #{time.to_str(time.add(epoch, 999ms))}",
        "",
    );
    h.clock = SteppingClock::new([], Duration::ZERO);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '1' '-1' '@1791551761'",
            "echo 'true' 'true' 'true' 'true'",
            "echo '2s' '1ms' '0ms'",
            "echo '86400' '@-1' '@0'",
        ]
    );
}

#[test]
fn time_moments_without_a_monotonic_reading_compare_by_the_wall() {
    // A time made from seconds holds no monotonic reading, so it compares, and `since`
    // measures it, by its wall seconds; the fake's now is 1 791 551 760.
    let mut h = Harness::new(
        r"a := time.from_unix(5)
b := time.from_unix(5)
now := time.now()
$ echo #{bool.to_str(a == b)} #{bool.to_str(a != b)} #{bool.to_str(a <= b)} #{bool.to_str(a < b)} #{bool.to_str([a] == [b])} #{bool.to_str(list.contains([a], b))}
$ echo #{bool.to_str(a < now)} #{bool.to_str(now > a)} #{bool.to_str(time.from_unix(1791551760) == now)} #{bool.to_str(time.add(a, 1s) > b)}
$ echo #{duration.to_str(time.since(time.from_unix(1791551700)))} #{duration.to_str(time.since(time.from_unix(1791551820)))} #{duration.to_str(time.since(time.today()))}",
        "",
    );
    h.clock = SteppingClock::new([], Duration::from_secs(1));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'true' 'false' 'true' 'false' 'true' 'true'",
            "echo 'true' 'true' 'true' 'true'",
            "echo '1m' '0ms' '13h16m'",
        ]
    );
}

#[test]
fn time_from_unix_and_add_fault_outside_the_range() {
    // Each end of the range is a time; a second past either fails the run.
    let range = "-377705023201 to 253402207200";
    for (line, message) in [
        (
            "$ echo #{time.to_str(time.from_unix(253402207201))}",
            format!("time.from_unix's seconds must be {range}, not 253402207201"),
        ),
        (
            "$ echo #{time.to_str(time.from_unix(-377705023202))}",
            format!("time.from_unix's seconds must be {range}, not -377705023202"),
        ),
        (
            "$ echo #{time.to_str(time.add(time.from_unix(253402207200), 1s))}",
            format!("time.add's result must be {range} seconds, not 253402207201"),
        ),
        (
            "$ echo #{time.to_str(time.add(time.from_unix(-377705023201), -1ms))}",
            format!("time.add's result must be {range} seconds, not -377705023202"),
        ),
        (
            "$ echo #{time.to_str(time.add(time.from_unix(0), 9223372036854775807ms))}",
            format!("time.add's result must be {range} seconds, not 9223372036854775"),
        ),
    ] {
        let h = Harness::new(line, "");
        assert_eq!(h.run(), h.fault("time.", &message), "{line}");
        assert!(h.commands.seen().is_empty(), "{line}");
    }
    let h = Harness::new(
        "$ echo #{time.to_str(time.from_unix(253402207200))} #{time.to_str(time.add(time.from_unix(-377705023201), 999ms))}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '@253402207200' '@-377705023201'"]);
}

#[test]
fn os_reads_the_platform_the_host_and_which_through_the_host() {
    // The platform is afkd's build target; the name and the programs are the host seam's,
    // and an empty name or one holding a `/` is `nil` before the host is asked.
    let mut h = Harness::new(
        "$ echo #{os.platform()} #{os.hostname()} #{os.which(\"git\") ?? \"none\"} #{os.which(\"nope\") ?? \"none\"} #{os.which(\"\") ?? \"none\"} #{os.which(\"./git\") ?? \"none\"}",
        "",
    );
    h.host = FakeHost::new("build-01-日本", [("git", "/opt/my tools/git")]);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [format!(
            "echo '{}' 'build-01-日本' '/opt/my tools/git' 'none' 'none' 'none'",
            std::env::consts::OS
        )]
    );
    assert_eq!(
        h.host.seen(),
        [("git".to_owned(), None), ("nope".to_owned(), None)]
    );
    let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
    assert_eq!(kinds, [NodeKind::Cmd], "an os call opens no node");
}

#[test]
fn os_which_searches_the_path_a_dollar_line_would() {
    // Inside `env.vars` the overlay's `PATH`, after it the daemon's own (`None`).
    let mut h = Harness::new(
        "with env.vars({ PATH: \"/opt/bin:/usr/bin\" }) {\n  $ echo #{os.which(\"git\") ?? \"none\"}\n}\n$ echo #{os.which(\"git\") ?? \"none\"}",
        "",
    );
    h.host = FakeHost::new("afkd-test-host", [("git", "/usr/bin/git")]);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '/usr/bin/git'", "echo '/usr/bin/git'"]
    );
    assert_eq!(
        h.host.seen(),
        [
            ("git".to_owned(), Some("/opt/bin:/usr/bin".to_owned())),
            ("git".to_owned(), None)
        ]
    );
}

#[test]
fn path_takes_text_apart_and_anchors_at_the_current_directory() {
    // The text calls read their argument alone; `abs` joins onto the current directory, the
    // service's `/work` and then the worktree's, and keeps an absolute path as written.
    let h = Harness::new(
        "report := path.join([ \"/srv/\", \"/logs — 日本\", \"\", \"rapport — ü.md\" ])\n$ echo #{report} #{path.base(report)} #{path.dir(report)} #{path.ext(report)}\n$ echo #{path.join([])} #{path.base(\"/a/b/\")} #{path.dir(\"b\")} #{path.dir(\"/\")} #{path.ext(\".bashrc\")}\n$ echo #{path.abs(\"notes/今日.md\")} #{path.abs(\"/etc/hosts\")} #{path.abs(\"../x\")}\nwith git.worktree(\"main\") {\n  $ echo #{path.abs(\"notes/今日.md\")}\n}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '/srv/logs — 日本/rapport — ü.md' 'rapport — ü.md' '/srv/logs — 日本' '.md'",
            "echo '' 'b' '.' '/' ''",
            "echo '/work/notes/今日.md' '/etc/hosts' '/work/../x'",
            "echo '/wt/run1/notes/今日.md'",
        ]
    );
    let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
    assert_eq!(
        kinds,
        [
            NodeKind::Cmd,
            NodeKind::Cmd,
            NodeKind::Cmd,
            NodeKind::Worktree,
            NodeKind::Cmd
        ],
        "a path call opens no node"
    );
}

#[test]
fn path_abs_makes_a_relative_work_dir_absolute() {
    // A service with no `work_dir` runs in `.`: `abs` anchors at afkd's own working
    // directory, where its commands start, never at a relative `./`.
    let h = Harness::new("$ echo #{path.abs(\"rapport — 日本.md\")}", "");
    let mut ctx = h.ctx();
    ctx.working_dir = PathBuf::from(".");
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let cwd = std::env::current_dir().unwrap();
    let want = format!("{}/rapport — 日本.md", cwd.display());
    assert_eq!(h.commands.seen(), [format!("echo {}", shell_quote(&want))]);
}

#[test]
fn path_home_reads_the_host() {
    let body = "$ echo #{path.home() ?? \"none\"} #{bool.to_str(path.home() == nil)}";
    let h = Harness::new(body, "");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo 'none' 'true'"]);

    let mut h = Harness::new(body, "");
    h.host = FakeHost::default().with_home("/home/ünï 日本");
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '/home/ünï 日本' 'false'"]);
}

#[test]
fn str_calls_work_on_a_command_s_output_and_open_no_node() {
    // The calls read the text a command wrote, CRLF line ends and all, and open no node of
    // their own: only the `sh` and the `$` lines do.
    let h = Harness::new(
        r#"out := (ok(sh("git branch --list")) ?? fail("no output")).stdout
rows := str.lines(out)
$ echo #{int.to_str(len(rows))} #{str.join(rows, "|")}
for row in rows {
  b := str.trim(str.replace(row, "*", ""))
  $ echo #{b} #{bool.to_str(str.starts_with(b, "afk-"))} #{bool.to_str(str.contains(str.lower(b), "wip"))} #{bool.to_str(str.ends_with(b, "日本"))}
}
$ echo #{str.join(str.split("afk-12 — 日本", "-"), " ")} #{int.to_str(len(str.split("", ",")))} #{str.upper("straße")}"#,
        "",
    );
    h.commands.push_shell(git_said(
        ShellEnd::Exited(0),
        "* afk-12 — 日本\r\n  ENG-9-WIP\r\n\n  main ✓\n",
        "",
    ));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '4' '* afk-12 — 日本|  ENG-9-WIP||  main ✓'",
            "echo 'afk-12 — 日本' 'true' 'false' 'true'",
            "echo 'ENG-9-WIP' 'false' 'true' 'false'",
            "echo '' 'false' 'false' 'false'",
            "echo 'main ✓' 'false' 'false' 'false'",
            "echo 'afk 12 — 日本' '1' 'STRASSE'",
        ]
    );
    let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
    assert_eq!(kinds, [NodeKind::Cmd; 7], "a str call opens no node");
}

#[test]
fn since_a_reading_ahead_of_the_clock_is_zero() {
    let h = Harness::new(
        "t := time.now()\n$ echo #{duration.to_str(time.since(t))} #{bool.to_str(time.since(t) >= 0s)}",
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
        &h.host,
        &h.random,
        &h.http,
        &h.sandboxes,
        &h.skill_prep,
    );
    let signal = interp
        .run(
            &Harness::slot(h.service("site").on_trigger.as_ref()),
            &h.ctx(),
        )
        .outcome;
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '0ms' 'true'"]);
}

#[test]
fn the_spec_example_stops_when_its_time_is_spent() {
    // §14.8's loop over a researcher that never answers `done`: with the clock a
    // minute on at every read (the check's, and the send's own timing), the loop stops
    // on `time.since(start) > 30m` after 8 of its 50 rounds, and the run goes on.
    let mut h = Harness::case(include_str!(
        "../../../lang/tests/conformance/calls/time_spec_example.afk"
    ));
    h.clock = SteppingClock::new([], Duration::from_secs(60));
    for _ in 0..50 {
        h.worker
            .push(finished(Some(1), None, "row done — 次の行", None));
    }
    let body = Harness::slot(h.service("catalogue").on_trigger.as_ref());
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    assert_eq!(
        h.worker.tasks().len(),
        8,
        "the rounds before 30m were spent"
    );
}

/// Procs showing what a parse gives: the number its `Ok` holds, or `Err:` and its error's
/// `message`.
const SHOW_PARSES: &str = r##"
show_int :: proc(text: str) -> str {
  match int.from_str(text) {
    Ok(n) => return "#{int.to_str(n)}"
    Err(err) => return "Err: #{err.message}"
  }
}

show_float :: proc(text: str) -> str {
  match float.from_str(text) {
    Ok(f) => return "#{float.to_str(f)}"
    Err(err) => return "Err: #{err.message}"
  }
}
"##;

#[test]
fn number_from_str_gives_a_result() {
    // `Ok` of the number, or `Err` of an error whose message is the bare reason (§14.9); a
    // dropped result, or one read with `??`, lets the run go on. The spellings each parse
    // takes are `stdlib.rs`'s tables; here is how the language reads the result.
    let h = Harness::new(
        r#"$ echo #{show_int(" 42\n")} #{show_int("42abc")} #{show_int("9223372036854775808")}
$ echo #{show_float("-2.5e-3")} #{show_float("nan")} #{show_float("1e309")}
_ = int.from_str("x")
x := ok(float.from_str("合計 — x")) ?? 0.0
$ echo #{float.to_str(x)}"#,
        SHOW_PARSES,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '42' 'Err: not a number' 'Err: out of range'",
            "echo '-0.0025' 'Err: not a number' 'Err: out of range'",
            "echo '0.0'",
        ]
    );
}

#[test]
fn number_to_str_gives_the_text_interpolation_gives() {
    // One datum, two spellings: `to_str` and `#{…}` write each number the same (§14.9).
    let h = Harness::new(
        r"n := -7
x := 0.5
big := 9223372036854775807
$ echo #{int.to_str(n)} #{int.to_str(n)}
$ echo #{float.to_str(x)} #{float.to_str(x)}
$ echo #{int.to_str(big)} #{float.to_str(-0.0025)}",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '-7' '-7'",
            "echo '0.5' '0.5'",
            "echo '9223372036854775807' '-0.0025'",
        ]
    );
}

#[test]
fn a_to_str_held_as_a_proc_runs_as_its_call_and_opens_no_node() {
    // A `to_str` passed, held in a local and called through it writes `#{…}`'s text (§8.1,
    // §14.9), in the caller's node: only the procs of the program and the `$` line open one.
    let h = Harness::new(
        r"write := int.to_str
$ echo #{apply(-7, int.to_str)} #{apply_float(-0.0025, float.to_str)} #{write(1_000)}",
        r"
apply :: proc(n: int, f: proc(n: int) -> str) -> str { f(n) }
apply_float :: proc(x: float, f: proc(x: float) -> str) -> str { f(x) }
",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo '-7' '-0.0025' '1000'"]);
    let labels: Vec<String> = h.opened().into_iter().map(|(.., label)| label).collect();
    assert_eq!(
        labels,
        [
            "apply(-7, int.to_str)",
            "apply_float(-0.0025, float.to_str)",
            "echo '-7' '-0.0025' '1000'"
        ],
        "the std values open no node, and are written as the config names them"
    );
}

/// Procs showing what an `re` call gives: the value its `Ok` holds, or `Err:` and its error's
/// `message`.
const SHOW_RE: &str = r##"
show_match :: proc(pattern: str, text: str) -> str {
  match re.match(text, pattern=pattern) {
    Ok(matched) => return "#{bool.to_str(matched)}"
    Err(err) => return "Err: #{err.message}"
  }
}

show_found :: proc(pattern: str, text: str) -> str {
  match re.find_all(text, pattern=pattern) {
    Ok(found) => {
      mut out := "#{int.to_str(len(found))}:"
      for f in found { out = "#{out} <#{f}>" }
      return out
    }
    Err(err) => return "Err: #{err.message}"
  }
}

show_replaced :: proc(pattern: str, text: str, with_text: str) -> str {
  match re.replace(text, pattern=pattern, replacement=with_text) {
    Ok(replaced) => return replaced
    Err(err) => return "Err: #{err.message}"
  }
}
"##;

#[test]
fn re_calls_give_a_result() {
    // `Ok` of the value, or `Err` of an `re.Error` for a pattern built at run time, which the
    // checker cannot see (§14.14); the run goes on past it. Pattern syntax and the matching
    // rules are `re.rs`'s tables; here is how the language reads the result.
    let h = Harness::new(
        r##"log := (ok(sh("git log --format=%s")) ?? fail("no output")).stdout
open := "("
$ echo #{show_match("(?m)^fix\\(", log)} #{show_match("^deploy", log)} #{show_match("#{open}日本", log)}
$ echo #{show_found("PROJ-[0-9]+", log)} #{show_found("(?i)proj-([0-9]+)", log)} #{show_found(open, log)}
$ echo #{show_replaced("(?m)^(\\w+)\\(([^)]*)\\):", log, "[$2] $1:")} #{show_replaced(open, log, "x")}"##,
        SHOW_RE,
    );
    h.commands.push_shell(ShellOutcome {
        stdout: "feat(lang): PROJ-41 std:re — 日本 ✓\nfix(app): proj-7 and PROJ-12\n".into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    let unclosed =
        |pattern: &str| format!("invalid pattern \"{pattern}\" at character 1: unclosed group");
    assert_eq!(
        h.commands.seen(),
        [
            format!("echo 'true' 'false' 'Err: {}'", unclosed("(日本")),
            format!(
                "echo '2: <PROJ-41> <PROJ-12>' '3: <41> <7> <12>' 'Err: {}'",
                unclosed("(")
            ),
            format!(
                "echo '[lang] feat: PROJ-41 std:re — 日本 ✓\n[app] fix: proj-7 and PROJ-12\n' \
                 'Err: {}'",
                unclosed("(")
            ),
        ]
    );
    // The `show_*` procs open their own nodes; the calls inside them open none.
    let kinds: Vec<NodeKind> = h
        .opened()
        .into_iter()
        .map(|(.., kind, _)| kind)
        .filter(|kind| *kind != NodeKind::Workflow)
        .collect();
    assert_eq!(
        kinds,
        [NodeKind::Cmd; 4],
        "an re call opens no node of its own"
    );
}

#[test]
fn math_gives_numbers_of_its_arguments_type() {
    // Each function's value as the run shows it: a sum of an empty `list[float]` is `0.0`
    // and of an empty `list[int]` is `0`, the zero the builder lowered beside it, since the
    // list itself carries no item type. No call is a node of its own.
    let h = Harness::new(
        r"oere := [ 1250, 87, 3, 4999 ]
none: list[int] = []
nothing: list[float] = []
$ echo #{int.to_str(math.sum(oere))} #{int.to_str(math.min(oere))} #{int.to_str(math.max(oere))} #{int.to_str(math.sum(none))} #{float.to_str(math.sum(nothing))}
$ echo #{float.to_str(math.round(float(math.sum(oere)) / 100.0, places=1))} #{float.to_str(math.round(-2.5))} #{float.to_str(math.floor(-2.7))} #{float.to_str(math.ceil(-0.5))}
$ echo #{int.to_str(math.abs(-3))} #{float.to_str(math.abs(-2.5))} #{float.to_str(math.pow(2.0, 10.0))} #{float.to_str(math.sum([ 0.1, 0.2 ]))} — 日本 ✓",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '6339' '3' '4999' '0' '0.0'",
            "echo '63.4' '-3.0' '-3.0' '0.0'",
            "echo '3' '2.5' '1024.0' '0.30000000000000004' — 日本 ✓",
        ]
    );
    assert!(h
        .opened()
        .iter()
        .all(|(_, _, kind, _)| *kind == NodeKind::Cmd));
}

#[test]
fn rnd_draws_from_the_random_seam() {
    // §14.20: each call reads the bytes it needs off the seam, a word of 8 for `int` and
    // `float` and 16 for `uuid_v4`, and opens no node. The word 5 is 2 in `0..<3`, the top
    // bit alone is 0.5, and the uuid keeps every bit but its version and variant.
    let mut h = Harness::new(
        "$ echo #{int.to_str(rnd.int(0, 3))} #{float.to_str(rnd.float())} #{rnd.uuid_v4()} — 日本 ✓",
        "",
    );
    let mut bytes = vec![5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80];
    bytes.extend([
        0x9b, 0x2c, 0x4f, 0x1e, 0x3a, 0x7d, 0xac, 0x58, 0x4e, 0x21, 0x6f, 0x0d, 0x4b, 0x7a, 0x1c,
        0x93,
    ]);
    h.random = FakeRandom::new(bytes);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo '2' '0.5' '9b2c4f1e-3a7d-4c58-8e21-6f0d4b7a1c93' — 日本 ✓"]
    );
    let kinds: Vec<NodeKind> = h.opened().into_iter().map(|(.., kind, _)| kind).collect();
    assert_eq!(kinds, [NodeKind::Cmd], "an rnd call opens no node");
}

#[test]
fn list_functions_call_their_proc_on_each_item_as_its_own_node() {
    // §14.24: each call through the proc is a node named after the proc it holds, in order;
    // on an empty list none is opened, and a composed proc opens its first proc's node, then
    // its second's. A std value runs as its function does, opening none.
    let h = Harness::case(run_case!("list_functions_call_their_proc_on_each_item"));
    assert_eq!(h.run(), Signal::Proceed);
    let each = |proc: &str| vec![proc.to_owned(); 3];
    let mut calls = each("said");
    calls.extend(each("old"));
    calls.push("title".to_owned());
    for key in ["age", "rank", "word"] {
        calls.extend(each(key));
        calls.extend(each("title"));
    }
    calls.extend(["young", "young"].map(str::to_owned));
    calls.extend(["old", "old", "old"].map(str::to_owned));
    calls.extend(each("title_set"));
    for _ in 0..3 {
        calls.extend(["title", "shout"].map(str::to_owned));
    }
    calls.extend(["title", "shout"].map(str::to_owned));
    assert_eq!(h.call_names(), calls);
    // A call `list.map` makes is written with the item it passed, a map as `{…}`.
    let labels = h.calls();
    assert_eq!(labels[0], "said({…})");
    assert!(
        labels.contains(&"shout(\"web — 日本\")".to_owned()),
        "{labels:?}"
    );
}

#[test]
fn list_any_all_and_find_call_no_further_than_the_item_that_settles_them() {
    // §14.24: `any` stops at the first item that passes, `all` at the first that does not,
    // `find` at the first that passes, so `check` runs on two items of each list and never
    // on the third, where it would fail.
    let h = Harness::case(run_case!(
        "list_any_all_and_find_stop_at_the_item_that_settles_them"
    ));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.call_names(), vec!["check".to_owned(); 6]);
    assert_eq!(
        h.calls(),
        ["check(1)", "check(2)", "check(2)", "check(1)", "check(1)", "check(3)"]
    );
}

#[test]
fn a_fail_in_a_list_proc_fails_the_run_at_the_fail() {
    // §14.24: the proc's `fail` is the caller's, at its own line with its own reason, and
    // `list.map` calls nothing after it.
    let h = Harness::case(run_case!("a_fail_in_a_list_proc_fails_the_run"));
    assert_eq!(
        h.run(),
        h.fault("fail(\"an empty name", "an empty name — 空")
    );
    assert_eq!(h.calls(), ["size(\"a\")", "size(\"\")"]);
    assert_eq!(h.commands.seen(), ["echo before"]);
}

#[test]
fn rnd_faults_fail_the_run() {
    // No rnd function hands back an error (§14.20): a range that holds no number, and a
    // source that cannot be read, fail the run, named for the function.
    for (body, message, shown) in [
        (
            "x := rnd.int(5, 5)",
            "rnd.int: to 5 is not above from 5",
            "int.to_str(x)",
        ),
        (
            "x := rnd.int(2, -1)",
            "rnd.int: to -1 is not above from 2",
            "int.to_str(x)",
        ),
        (
            "x := rnd.int(0, 10)",
            "rnd.int: the random source failed: the fake source has run dry",
            "int.to_str(x)",
        ),
        (
            "x := rnd.float()",
            "rnd.float: the random source failed: the fake source has run dry",
            "float.to_str(x)",
        ),
        (
            "x := rnd.uuid_v4()",
            "rnd.uuid_v4: the random source failed: the fake source has run dry",
            "x",
        ),
    ] {
        let h = Harness::new(&format!("{body}\n$ echo #{{{shown}}}"), "");
        assert_eq!(h.run(), h.fault("x :=", message), "{body}");
        assert_eq!(h.commands.seen(), Vec::<String>::new(), "{body}");
    }
}

#[test]
fn math_faults_fail_the_run() {
    // No math function hands back an error (§14.15): each of these fails the run, its
    // message named for the function.
    for (body, message, to_str) in [
        (
            "costs: list[int] = []\nlow := math.min(costs)",
            "math.min: the list is empty",
            "int.to_str",
        ),
        (
            "costs: list[float] = []\nlow := math.max(costs)",
            "math.max: the list is empty",
            "float.to_str",
        ),
        (
            "big := [ 9223372036854775807, 1, -2 ]\nlow := math.sum(big)",
            "math.sum: integer overflow",
            "int.to_str",
        ),
        (
            "big := math.pow(10.0, 308.0)\nlow := math.sum([ big, big ])",
            "math.sum: float overflow",
            "float.to_str",
        ),
        (
            "least := -9223372036854775807 - 1\nlow := math.abs(least)",
            "math.abs: integer overflow",
            "int.to_str",
        ),
        (
            "low := math.pow(10.0, 400.0)",
            "math.pow: float overflow",
            "float.to_str",
        ),
        (
            "low := math.pow(0.0, -1.0)",
            "math.pow: division by zero",
            "float.to_str",
        ),
        (
            "low := math.pow(-8.0, 0.5)",
            "math.pow: -8.0 to the power 0.5 is not a real number",
            "float.to_str",
        ),
        (
            "n := -1\nlow := math.round(2.5, places=n)",
            "math.round: places cannot be negative, found -1",
            "float.to_str",
        ),
    ] {
        let h = Harness::new(&format!("{body}\n$ echo #{{{to_str}(low)}}"), "");
        assert_eq!(h.run(), h.fault("low :=", message), "{body}");
        assert_eq!(h.commands.seen(), Vec::<String>::new(), "{body}");
    }
}

/// Procs showing what a csv decoder gives: the rows its `Ok` holds, or its error's `line` and
/// `column` as one int, and its `message`.
const SHOW_CSV: &str = r##"
show_maps :: proc(text: str, sep: str) -> str {
  match csv.decode(text, sep=sep) {
    Ok(rows) => {
      mut out := "#{int.to_str(len(rows))}:"
      for row in rows { out = "#{out} <#{row["vara"] ?? "?"}=#{row["öre"] ?? "?"}>" }
      return out
    }
    Err(err) => return "#{int.to_str(err.line * 1000 + err.column)} #{err.message}"
  }
}

show_rows :: proc(text: str, sep: str) -> str {
  match csv.decode_rows(text, sep=sep) {
    Ok(rows) => {
      mut out := "#{int.to_str(len(rows))}:"
      for row in rows { out = "#{out} [#{row[0] ?? "?"}|#{row[1] ?? "?"}]" }
      return out
    }
    Err(err) => return "#{int.to_str(err.line * 1000 + err.column)} #{err.message}"
  }
}
"##;

#[test]
fn csv_calls_give_a_result() {
    // `Ok` of the rows, or `Err` of a `csv.Error` whose `line` and `column` are ints; the run
    // goes on past it (§14.16). The reader's rules are `csv.rs`'s tables; here is how the
    // language reads the result, over text with a byte order mark and `\r\n` rows that only
    // a process can hand a run.
    let h = Harness::new(
        r#"text := (ok(sh("cat priser.csv")) ?? fail("no output")).stdout
$ echo #{show_maps(text, ";")} #{show_rows(text, ";")}
bad := (ok(sh("cat trasig.csv")) ?? fail("no output")).stdout
$ echo #{show_maps(bad, ",")} #{show_rows(bad, ",")} #{show_maps("id;id\n1;2\n", ";")}
$ echo #{csv.encode([ [ "vara", "öre" ], [ "kaffe; 日本", "say \"hej\"" ] ], sep=";")}"#,
        SHOW_CSV,
    );
    h.commands.push_shell(ShellOutcome {
        stdout: "\u{feff}vara;öre\r\nkaffe — 日本;1250\r\n\"te; grönt\";87\r\n".into(),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        stdout: "id,namn\n1,\"Åsa\n2,Bo\n".into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '2: <kaffe — 日本=1250> <te; grönt=87>' \
             '3: [vara|öre] [kaffe — 日本|1250] [te; grönt|87]'",
            "echo '2003 line 2, column 3: a quoted field is not closed' \
             '2003 line 2, column 3: a quoted field is not closed' \
             '1004 line 1, column 4: header field 2 repeats \"id\" from line 1, column 1'",
            "echo 'vara;öre\n\"kaffe; 日本\";\"say \"\"hej\"\"\"\n'",
        ]
    );
    let kinds: Vec<NodeKind> = h
        .opened()
        .into_iter()
        .map(|(.., kind, _)| kind)
        .filter(|kind| *kind != NodeKind::Workflow)
        .collect();
    assert_eq!(
        kinds,
        [NodeKind::Cmd; 5],
        "a csv call opens no node of its own"
    );
}

#[test]
fn csv_separator_faults_fail_the_run() {
    // A separator made at run time that is not one character other than a quote or a line
    // break fails the run, named for the function, for `encode` too (§14.16).
    for (call, name) in [
        (r#"_out := csv.decode("a;b\n", sep=sep)"#, "decode"),
        (
            r#"_out := csv.decode_rows("a;b\n", sep=sep)"#,
            "decode_rows",
        ),
        (r#"_out := csv.encode([ [ "a" ] ], sep=sep)"#, "encode"),
    ] {
        for (stdout, shown) in [(";;", r#"";;""#), ("\r", r#""\r""#), ("日本", r#""日本""#)] {
            let h = Harness::new(
                &format!("sep := (ok(sh(\"cat sep.txt\")) ?? fail(\"no output\")).stdout\n{call}\n$ echo done"),
                "",
            );
            h.commands.push_shell(ShellOutcome {
                stdout: stdout.into(),
                ..ShellOutcome::ok()
            });
            let message = format!(
                "csv.{name}: invalid separator {shown}: the separator is one character other \
                 than a quote or a line break"
            );
            assert_eq!(h.run(), h.fault("csv.", &message), "{call} over {stdout:?}");
            assert_eq!(h.commands.seen(), Vec::<String>::new(), "{call}");
        }
    }
}

/// An answer of `status` with `body` and the one header `content-type: application/json`.
fn answer(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
        body: body.into(),
    }
}

#[test]
fn http_calls_send_their_request_and_give_a_result() {
    // Each call gives `Ok` of its response, a 4xx as much as a 2xx, or `Err` of a
    // `net.Http_Error` when no answer came; the run goes on past either (§14.17).
    let h = Harness::new(
        r##"api := "https://api.example.com/v1"
auth := { authorization: "Bearer s3cret", accept: "application/json" }
resp := ok(net.http_get("#{api}/rader/日本", headers=auth)) ?? fail("no answer")
$ echo #{int.to_str(resp.status)} #{resp.body} #{resp.headers["content-type"] ?? "?"}
sent := ok(net.http_post(api, "{\"namn\": \"Åsa ✓\"}", timeout=5s)) ?? fail("no answer")
$ echo #{int.to_str(sent.status)} #{sent.body}
_ = net.http_post(api, "hej — 日本", headers={ "Content-Type": "text/csv" })
patched := ok(net.http_request("patch", "#{api}/1", body="[1, 2]")) ?? fail("no answer")
$ echo #{int.to_str(patched.status)}
match net.http_request("DELETE", "#{api}/1") {
  Ok(gone) => $ echo #{int.to_str(gone.status)}
  Err(gerr) => $ echo #{gerr.message}
}"##,
        "",
    )
    .with_http(FakeHttp::answering([
        Ok(answer(200, "{\"ok\":\"日本 ✓\"}")),
        Ok(answer(404, "not found")),
        Ok(answer(201, "")),
        Ok(answer(204, "")),
        Err(HttpError::Failed("connection refused".into())),
    ]));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '200' '{\"ok\":\"日本 ✓\"}' 'application/json'",
            "echo '404' 'not found'",
            "echo '204'",
            "echo 'connection refused'",
        ]
    );
    let sent: Vec<_> = h
        .http
        .seen()
        .into_iter()
        .map(|(request, sandboxes)| {
            assert_eq!(sandboxes, Vec::<Option<String>>::new());
            (
                request.method,
                request.url,
                request.headers,
                request.body,
                request.timeout,
            )
        })
        .collect();
    let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
    let api = "https://api.example.com/v1";
    let thirty = Duration::from_secs(30);
    assert_eq!(
        sent,
        [
            (
                "GET".to_owned(),
                format!("{api}/rader/日本"),
                vec![
                    header("accept", "application/json"),
                    header("authorization", "Bearer s3cret"),
                ],
                None,
                thirty,
            ),
            (
                "POST".to_owned(),
                api.to_owned(),
                vec![header("content-type", "application/json")],
                Some("{\"namn\": \"Åsa ✓\"}".to_owned()),
                Duration::from_secs(5),
            ),
            (
                "POST".to_owned(),
                api.to_owned(),
                vec![header("Content-Type", "text/csv")],
                Some("hej — 日本".to_owned()),
                thirty,
            ),
            (
                "PATCH".to_owned(),
                format!("{api}/1"),
                vec![header("content-type", "application/json")],
                Some("[1, 2]".to_owned()),
                thirty,
            ),
            (
                "DELETE".to_owned(),
                format!("{api}/1"),
                Vec::new(),
                None,
                thirty,
            ),
        ]
    );
}

#[test]
fn an_http_call_is_a_node_labelled_as_written_and_with_its_status() {
    // The node opens as `net.<name>(args)`, as the call is written, and an answer relabels it
    // with its status and closes it with the body's size, ok, or failed for a status of 400
    // or more, a 404 here; a call with no answer closes failed under its first label. Each
    // failed one says why, once.
    let h = Harness::new(
        r#"_ = net.http_get("http://127.0.0.1:8080/ping")
_ = net.http_request("put", "https://user:tok@api.例え.jp:8443/v1?token=secret", body="✓")
_ = net.http_post("https://api.example.com/hook", "{}")"#,
        "",
    )
    .with_http(FakeHttp::answering([
        Ok(answer(200, "{\"ok\":\"日本 ✓\"}")),
        Ok(answer(404, "nej")),
        Err(HttpError::TimedOut {
            after: Duration::from_secs(30),
        }),
    ]));
    assert_eq!(h.run(), Signal::Proceed);
    let opened: Vec<(NodeKind, String)> = h
        .opened()
        .into_iter()
        .map(|(_, _, kind, label)| (kind, label))
        .filter(|(kind, _)| *kind != NodeKind::Workflow)
        .collect();
    let get = "net.http_get(\"http://127.0.0.1:8080/ping\")";
    // The URL's userinfo password never reaches the label: `tok` is `***`.
    let put = "net.http_request(\"put\", \"https://user:***@api.例え.jp:8443/v1?token=secret\", body=\"✓\")";
    let post = "net.http_post(\"https://api.example.com/hook\", \"{}\")";
    assert_eq!(
        opened,
        [
            (NodeKind::Http, get.to_owned()),
            (NodeKind::Http, put.to_owned()),
            (NodeKind::Http, post.to_owned()),
        ]
    );
    let relabels: Vec<(u64, String)> = h
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            TraceEvent::Relabeled { id, label } => Some((id, label)),
            _ => None,
        })
        .collect();
    let id = |label: &str| h.node(label).0;
    assert_eq!(
        relabels,
        [
            (id(get), format!("{get} 200")),
            (id(put), format!("{put} 404")),
        ]
    );
    let closed = |label: &str| {
        let (status, _, out) = h.closed(label);
        (status, out)
    };
    let body = "{\"ok\":\"日本 ✓\"}".len() as u64;
    assert_eq!(closed(get), (NodeStatus::Ok, Some(OutSize::Bytes(body))));
    assert_eq!(closed(put), (NodeStatus::Failed, Some(OutSize::Bytes(3))));
    assert_eq!(closed(post), (NodeStatus::Failed, None));
    let timed_out = HttpError::TimedOut {
        after: Duration::from_secs(30),
    };
    assert_eq!(
        failures_of(&h),
        [
            (Some(id(put)), "HTTP 404".to_owned()),
            (Some(id(post)), timed_out.to_string()),
        ]
    );
    let shown = format!("{:?}", h.events());
    assert!(!shown.contains("tok@"), "{shown}");
}

#[test]
fn an_http_transport_error_quoting_the_url_shows_no_password() {
    // The client's `invalid url "<url>"` carries the URL as it was given, userinfo and all;
    // the node's `Failed` writes its password `***`, as the label does.
    let url = "not a url://user:hunter2@api.example.com/v1";
    let h =
        Harness::new(&format!("_ = net.http_get(\"{url}\")"), "").with_http(FakeHttp::answering([
            Err(HttpError::Failed(format!(
                "invalid url \"{url}\": relative URL without a base"
            ))),
        ]));
    assert_eq!(h.run(), Signal::Proceed);
    let (node, _, _) = h.node("net.http_get(\"not a url://user:***@api.example.com/v1\")");
    assert_eq!(
        failures_of(&h),
        [(
            Some(node),
            "invalid url \"not a url://user:***@api.example.com/v1\": relative URL without a base"
                .to_owned()
        )]
    );
    let shown = format!("{:?}", h.events());
    assert!(!shown.contains("hunter2"), "{shown}");
}

#[test]
fn an_http_calls_headers_are_never_shown_in_its_node() {
    // The headers, which carry the credentials, are `{…}` in the call as the trace writes
    // it, so none reaches a label.
    let h = Harness::new(
        &format!(
            "_ = net.http_get(\"https://api.example.com/v1\", headers={{ Authorization: \"Bearer {SECRET}\", \"X-Key\": \"k\" }})"
        ),
        "",
    )
    .with_http(FakeHttp::answering([Ok(answer(200, "ok"))]));
    assert_eq!(h.run(), Signal::Proceed);
    let labels: Vec<String> = h.opened().into_iter().map(|(.., label)| label).collect();
    assert_eq!(
        labels,
        ["net.http_get(\"https://api.example.com/v1\", headers={…})"]
    );
    let shown = format!("{:?}", h.events());
    assert!(
        !shown.contains(SECRET) && !shown.contains("Bearer"),
        "{shown}"
    );
}

#[test]
fn an_http_call_is_sent_with_the_sandboxes_it_runs_in() {
    // The client is handed the run's stack, each attachment under its sandbox's name, so it
    // can apply the network lists and say which sandbox refused (§14.17, §10.2); the refusal
    // is the call's error, and the run goes on.
    let h = Harness::new(
        r#"jailed lab {
  jailed offline {
    match net.http_get("https://api.example.com") {
      Ok(resp) => $ echo #{int.to_str(resp.status)}
      Err(err) => $ echo #{err.message}
    }
  }
}
_ = net.http_get("https://api.example.com")"#,
        "lab :: jail {\n  network \"*:443\"\n}\n\noffline :: jail {\n  network []\n}\n",
    )
    .with_http(FakeHttp::answering([Err(HttpError::Confined {
        sandbox: Some("offline".into()),
        endpoint: "api.example.com:443".into(),
    })]));
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo 'not sent: jail \"offline\" does not list api.example.com:443'"]
    );
    let stacks: Vec<_> = h.http.seen().into_iter().map(|(_, names)| names).collect();
    assert_eq!(
        stacks,
        [
            vec![Some("lab".to_owned()), Some("offline".to_owned())],
            vec![]
        ]
    );
    assert_eq!(
        h.closed("net.http_get(\"https://api.example.com\")").0,
        NodeStatus::Failed
    );
}

#[test]
fn a_negative_http_timeout_fails_the_run() {
    // A timeout made at run time that is below zero is a fault in the program, worded as
    // `afkd.*`'s, and nothing is sent; `0s` is the client's to answer (§14.17).
    for (call, name) in [
        (r"_r := net.http_get(u, timeout=t)", "http_get"),
        (r#"_r := net.http_post(u, "{}", timeout=t)"#, "http_post"),
        (
            r#"_r := net.http_request("PUT", u, timeout=t)"#,
            "http_request",
        ),
    ] {
        let h = Harness::new(
            &format!("u := \"https://api.example.com\"\nt := 0s - 1s\n{call}\n$ echo never"),
            "",
        );
        let message = format!("net.{name}'s timeout cannot be negative");
        assert_eq!(h.run(), h.fault("net.", &message), "{call}");
        assert_eq!(h.http.seen().len(), 0, "{call}");
        assert_eq!(h.commands.seen(), Vec::<String>::new(), "{call}");
    }
    let h = Harness::new(
        "_ = net.http_get(\"https://api.example.com\", timeout=0s)",
        "",
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.http.seen()[0].0.timeout, Duration::ZERO);
}

/// The key the §14.10 example reads from `CATALOG_KEY`.
const CATALOG_KEY: &str = "ck_7f3a9e1b5d2c";

/// The §14.10 example, run with `catalog` as the answer of its `$` value and
/// [`CATALOG_KEY`] in the daemon's environment.
fn json_example(catalog: &str) -> Harness {
    // The example fails its run when the key is unset, as a machine without it does. Only
    // this helper sets the variable, always to the same value, and never removes it.
    std::env::set_var("CATALOG_KEY", CATALOG_KEY);
    let h = Harness::case(include_str!(
        "../../../lang/tests/conformance/calls/json_spec_example.afk"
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
    let body = Harness::slot(h.service("catalog").on_trigger.as_ref());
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
    assert!(
        fetch.contains(&format!("'Authorization: Bearer {CATALOG_KEY}'")),
        "{fetch}"
    );

    // No rows with work left: nothing is sent.
    let h = json_example(r#"{"items":[],"total":0}"#);
    let body = Harness::slot(h.service("catalog").on_trigger.as_ref());
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);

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
        let body = Harness::slot(h.service("catalog").on_trigger.as_ref());
        assert_eq!(
            h.run_body(&h.commands, &body, &h.ctx()),
            h.fault("fail(\"catalog: #{err", reason)
        );
        assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
    }
}

/// The §14.10 `json.decode` example, run with `catalog` as the `sh` call's answer.
fn json_decode_example(catalog: &str) -> Harness {
    let h = Harness::case(include_str!(
        "../../../lang/tests/conformance/calls/json_decode_spec_example.afk"
    ));
    h.commands.push_shell(ShellOutcome {
        stdout: catalog.into(),
        ..ShellOutcome::ok()
    });
    h
}

#[test]
fn the_json_decode_example_sends_each_high_row() {
    // One send per row of a high level, in the answer's order, its optional seats read as 0
    // where the answer leaves them out or writes null.
    let h = json_decode_example(
        r#"[
  { "id": "6ac7…", "title": "Kia Ceed — 日本 ✓", "level": "High", "seats": 5, "labels": {} },
  { "id": "b2", "title": "VW \"ID.3\"", "level": "Low", "labels": { "fuel": "el" } },
  { "id": "c3", "title": "line one\nline two", "level": "High", "seats": null, "labels": {} }
]"#,
    );
    for _ in 0..2 {
        h.worker.push(finished(Some(1), None, "row filled ✓", None));
    }
    let body = Harness::slot(h.service("catalog").on_trigger.as_ref());
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    let prompts: Vec<String> = h.worker.tasks().into_iter().map(|t| t.prompt).collect();
    assert_eq!(
        prompts,
        [
            "Fill row 6ac7…, Kia Ceed — 日本 ✓: 5 seats.",
            "Fill row c3, line one\nline two: 0 seats."
        ]
    );

    // An answer that falls short of the rows fails the run before any send, naming where.
    for (answer, reason) in [
        (
            "<html>502 Bad Gateway</html>",
            "catalog: : invalid JSON: expected value at line 1 column 1",
        ),
        (
            r#"[{"id":"a","title":"t","level":"High","labels":{}},{"id":"b","level":"Low","labels":{}}]"#,
            "catalog: [1].title: [1].title is missing, not a string",
        ),
        (
            r#"[{"id":"a","title":"t","level":"Urgent","labels":{}}]"#,
            r#"catalog: [0].level: [0].level is "Urgent", not one of "Low", "High""#,
        ),
        (
            r#"{"items":[]}"#,
            "catalog: : the document is an object, not an array",
        ),
    ] {
        let h = json_decode_example(answer);
        let body = Harness::slot(h.service("catalog").on_trigger.as_ref());
        assert_eq!(
            h.run_body(&h.commands, &body, &h.ctx()),
            h.fault("fail(\"catalog: #{err", reason)
        );
        assert_eq!(h.worker.tasks(), [] as [WorkerTask; 0]);
    }
}

const SHOW_DECODED: &str = r##"
Level :: enum { Low, High }
Seat_Row :: struct { name: str, level: Level, seats: int?, tags: map[str, int] }

show_rows :: proc(text: str) -> str {
  match json.decode[list[Seat_Row]](text) {
    Ok(rows) => {
      mut out := "#{int.to_str(len(rows))}:"
      for row in rows {
        out = "#{out} [#{row.name}|#{str.from_enum(row.level)}|#{int.to_str(row.seats ?? -1)}|#{int.to_str(len(row.tags))}]"
      }
      return out
    }
    Err(err) => return "<#{err.path}> #{err.message}"
  }
}
"##;

#[test]
fn json_decode_gives_a_result() {
    // `Ok` of the value, or `Err` of a `json.Error` whose `path` says where the text falls
    // short and whose `message` says why; the run goes on past it (§14.10). The walk's rules
    // are `json.rs`'s tables; here is how the language reads the result, over text only a
    // process hands a run.
    let h = Harness::new(
        r#"good := (ok(sh("cat rows.json")) ?? fail("no output")).stdout
$ echo #{show_rows(good)}
bad := (ok(sh("cat bad.json")) ?? fail("no output")).stdout
$ echo #{show_rows(bad)} #{show_rows("null")} #{show_rows("[")}"#,
        SHOW_DECODED,
    );
    h.commands.push_shell(ShellOutcome {
        stdout:
            "[{\"name\":\"Kia — 日本 ✓\",\"level\":\"High\",\"seats\":5,\"tags\":{\"日本\":1}},\n\
                 {\"name\":\"VW\",\"level\":\"Low\",\"tags\":{}}]\n"
                .into(),
        ..ShellOutcome::ok()
    });
    h.commands.push_shell(ShellOutcome {
        stdout: "[{\"name\":\"a\",\"level\":\"Low\",\"tags\":{}},{\"level\":\"Low\",\"tags\":{}}]"
            .into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '2: [Kia — 日本 ✓|High|5|1] [VW|Low|-1|0]'",
            "echo '<[1].name> [1].name is missing, not a string' \
             '<> the document is null, not an array' \
             '<> invalid JSON: EOF while parsing a list at line 1 column 1'",
        ]
    );
    let kinds: Vec<NodeKind> = h
        .opened()
        .into_iter()
        .map(|(.., kind, _)| kind)
        .filter(|kind| *kind != NodeKind::Workflow)
        .collect();
    assert_eq!(
        kinds,
        [NodeKind::Cmd; 4],
        "a json.decode call opens no node of its own"
    );
}

#[test]
fn the_json_encode_example_posts_the_row() {
    // The body curl is handed is the row's compact text, one argument however it is quoted.
    let h = Harness::case(include_str!(
        "../../../lang/tests/conformance/calls/json_encode_spec_example.afk"
    ));
    h.commands.push_shell(ShellOutcome::ok());
    let body = Harness::slot(h.service("catalog").on_trigger.as_ref());
    assert_eq!(h.run_body(&h.commands, &body, &h.ctx()), Signal::Proceed);
    assert_eq!(
        h.shell_lines(),
        [
            "curl -fsS -X POST -H 'Content-Type: application/json' --data \
             '{\"id\":\"6ac7\",\"title\":\"Kia Ceed — 日本 ✓\",\"level\":\"High\",\"seats\":null,\
             \"labels\":{\"body\":\"hatch\",\"fuel\":\"electric\"}}' \
             https://catalog.example.com/api/rows"
        ]
    );
}

const SHOW_ENCODED: &str = r"
Level :: enum { Low, High }
Seat_Row :: struct { name: str, level: Level, seats: int?, tags: map[str, int], price: float }
";

#[test]
fn json_encode_writes_text_and_round_trips() {
    // The text of a row a process handed the run, compact and indented, and the row read
    // back from it (§14.10). The text's rules are `json.rs`'s tables; here is the call as
    // the language makes it, over a value only a process hands a run.
    let h = Harness::new(
        r#"mut rows: list[Seat_Row] = [ ]
match json.decode[list[Seat_Row]]((ok(sh("cat rows.json")) ?? fail("no output")).stdout) {
  Ok(decoded) => rows = decoded
  Err(err) => fail(err.message)
}
row := rows[0]
$ echo #{json.encode(row)}
$ echo #{json.encode(row, indent=true)}
back := ok(json.decode[list[Seat_Row]](json.encode(rows))) ?? [ ]
$ echo #{bool.to_str(back == rows)} #{json.encode([1.5, 690.0])}"#,
        SHOW_ENCODED,
    );
    h.commands.push_shell(ShellOutcome {
        stdout: "[{\"tags\":{\"日本\":1,\"\":2},\"name\":\"Kia — \\\"日本\\\" ✓\\n\",\"level\":\"High\",\
                 \"price\":690,\"seats\":5},\n\
                 {\"name\":\"VW\",\"level\":\"Low\",\"tags\":{},\"price\":0.1}]\n"
            .into(),
        ..ShellOutcome::ok()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '{\"name\":\"Kia — \\\"日本\\\" ✓\\n\",\"level\":\"High\",\"seats\":5,\
             \"tags\":{\"\":2,\"日本\":1},\"price\":690.0}'",
            "echo '{\n  \"name\": \"Kia — \\\"日本\\\" ✓\\n\",\n  \"level\": \"High\",\n  \
             \"seats\": 5,\n  \"tags\": {\n    \"\": 2,\n    \"日本\": 1\n  },\n  \
             \"price\": 690.0\n}'",
            "echo 'true' '[1.5,690.0]'",
        ]
    );
    let kinds: Vec<NodeKind> = h
        .opened()
        .into_iter()
        .map(|(.., kind, _)| kind)
        .filter(|kind| *kind != NodeKind::Workflow)
        .collect();
    assert_eq!(
        kinds,
        [NodeKind::Cmd; 4],
        "a json.encode call opens no node of its own"
    );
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
/// `frobnicate` is a fault, the rest are ok, each one in `made` giving its item and each
/// one in `listed` its items. It serves `@test/kanban` unless built
/// [`serving`](Self::serving) another plugin.
#[derive(Default)]
struct RecordingActions {
    calls: Arc<Mutex<Vec<ActionCall>>>,
    refused: BTreeMap<String, String>,
    made: BTreeMap<String, Item>,
    listed: BTreeMap<String, Vec<Item>>,
    serving: Option<&'static str>,
}

impl RecordingActions {
    fn refusing(action: &str, error: &str) -> Arc<Self> {
        Arc::new(Self {
            refused: BTreeMap::from([(action.to_owned(), error.to_owned())]),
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
            .push((install.to_owned(), action.to_owned(), args));
        Ok(recorded_end(
            &self.refused,
            (&self.made, &self.listed),
            action,
            Duration::from_millis(1_500),
        ))
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        let entry = |verb: &str| {
            (
                install.to_owned(),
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

/// How a double answers `action`: refused with its text in `refused`, else ok, and for an
/// action in `made` the item it made when ok, or in `listed` the items, as a returning
/// action's adapter answers.
fn recorded_end(
    refused: &BTreeMap<String, String>,
    (made, listed): (&BTreeMap<String, Item>, &BTreeMap<String, Vec<Item>>),
    action: &str,
    duration: Duration,
) -> ActionEnd {
    let error = refused.get(action).cloned().unwrap_or_default();
    let ok = error.is_empty();
    let made = match (made.get(action), listed.get(action)) {
        (Some(item), _) => Made::Handle(ok.then(|| item.clone())),
        (None, Some(items)) => Made::Handles(ok.then(|| items.clone())),
        (None, None) => Made::Nothing,
    };
    ActionEnd {
        ok,
        error,
        made,
        duration,
        secrets: Secrets::default(),
    }
}

/// `daemon.afk` importing `@test/kanban` as `import` spells it, with service `site` of
/// its `card` kind holding `hooks` and a trivial `on_run`.
fn kanban(import: &str, hooks: &str) -> String {
    format!("import \"afkd\"\n\n{import}\n\nsite :: service(kanban) {{\n{hooks}\n  on_run proc(run: afkd.Run, card: kanban.Card) {{\n    $ true\n  }}\n}}\n")
}

/// `daemon.afk` importing `@test/kanban`, with service `site` of its `card` kind whose
/// `on_run` is `body`, then `rest`.
fn kanban_run(body: &str, rest: &str) -> String {
    let body: String = body.lines().fold(String::new(), |mut out, line| {
        let _ = writeln!(out, "    {line}");
        out
    });
    format!("import \"afkd\"; import \"std:bool\"; import \"std:duration\"; import \"std:int\"; import \"std:list\"\n\nimport \"@test/kanban\"\n\nsite :: service(kanban) {{\n  on_run proc(run: afkd.Run, card: kanban.Card) {{\n{body}  }}\n}}\n{rest}")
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
        self.run_body(&self.commands, &Self::slot(hook.body.as_ref()), ctx)
    }
}

#[test]
fn a_hooks_actions_reach_its_plugin_in_written_order() {
    let h = Harness::files(&[(
        "daemon.afk",
        &kanban(
            "import \"@test/kanban\"",
            r#"  on_claim proc(card: kanban.Card) {
    _ = kanban.move_to("In Progress — 進行中 ✓", at=Top)
    _ = kanban.add_member("afkd-bot ✓")
    match kanban.comment("two\nlines `$(id)` ✓", 3, [1, 2]) {
      Ok() => { }
      Err(r) => {
        $ echo #{r.message}
      }
    }
  }"#,
        ),
    )]);
    let plugin = RecordingActions::refusing("comment", "board is read-only — 読み取り専用");
    let mut ctx = h.ctx();
    ctx.actions = ActionHandle::new(Arc::<RecordingActions>::clone(&plugin));
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    let text = |t: &str| Value::Str(t.into());
    assert_eq!(
        plugin.calls(),
        [
            (
                "@test/kanban".to_owned(),
                "move_to".to_owned(),
                vec![
                    (None, text("In Progress — 進行中 ✓")),
                    (Some("at".into()), text("Top")),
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

/// One call a [`RecordingCalls`] was handed: install, action, arguments, and the working
/// dir of the context it was called from.
type PerCall = (String, String, Vec<(Option<String>, Value)>, PathBuf);

/// The per-call seam's double: records each call and scope request with its context's
/// working dir, as [`RecordingActions`] records them, and answers it, `refused` ones
/// failing with their text, each one in `made` giving its item and each one in `listed`
/// its items.
#[derive(Default)]
struct RecordingCalls {
    calls: Arc<Mutex<Vec<PerCall>>>,
    refused: BTreeMap<String, String>,
    made: BTreeMap<String, Item>,
    listed: BTreeMap<String, Vec<Item>>,
}

impl RecordingCalls {
    fn refusing(action: &str, error: &str) -> Self {
        Self {
            refused: BTreeMap::from([(action.to_owned(), error.to_owned())]),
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
            install.to_owned(),
            action.to_owned(),
            args,
            ctx.working_dir.clone(),
        ));
        Ok(recorded_end(
            &self.refused,
            (&self.made, &self.listed),
            action,
            Duration::from_millis(250),
        ))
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
                install.to_owned(),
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

/// `daemon.afk` importing `@test/kanban`, with proc `ping` calling `kanban.note` and
/// service `digest`, of no plugin's kind, calling it from `on_run` and then `ping()`.
const DIGEST: &str = r#"import "afkd"; import "svc:manual"

import "@test/kanban"

ping :: proc() {
  _ = kanban.note("from a proc — プロック ✓\nsecond line `$(id)`", labels=["proc"])
}

digest :: service(manual) {
  on_run proc(run: afkd.Run) {
    _ = kanban.note("from on_run — 実行 ✓", labels=["on_run"])
    ping()
  }
}
"#;

#[test]
fn a_triggers_own_plugin_goes_to_its_child_and_another_plugin_to_the_seam() {
    let h = Harness::files(&[(
        "daemon.afk",
        &kanban(
            "import \"@test/kanban\"",
            "  on_claim proc(card: kanban.Card) {\n    _ = kanban.comment(\"claimed — 取得 ✓\")\n  }",
        ),
    )])
    .with_plugin_calls(RecordingCalls::default());

    // The service's own trigger child serves its plugin: the call goes over it.
    let own = Arc::new(RecordingActions::default());
    let mut ctx = h.ctx();
    ctx.actions = ActionHandle::new(Arc::<RecordingActions>::clone(&own));
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    assert_eq!(own.calls().len(), 1);
    assert!(h.per_calls().is_empty(), "{:?}", h.per_calls());

    // A trigger child of another plugin does not: the call gets a child of its own.
    let other = RecordingActions::serving("@test/other");
    let mut ctx = h.ctx();
    ctx.actions = ActionHandle::new(Arc::<RecordingActions>::clone(&other));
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
        "daemon.afk",
        r#"import "afkd"; import "svc:manual"

import "@test/kanban"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    match kanban.note("read ✓") {
      Ok() => { }
      Err(r) => {
        $ echo #{r.message}
      }
    }
    _ = kanban.note("unread ✓")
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
fn an_action_with_no_per_call_seam_wired_faults_naming_it() {
    let h = Harness::files(&[("daemon.afk", DIGEST)]);
    assert_eq!(
        h.run_body(
            &h.commands,
            &Harness::slot(h.service("digest").on_trigger.as_ref()),
            &h.ctx()
        ),
        h.fault(
            "kanban.note(\"from on_run",
            "@test/kanban.note: plugin actions are not available here"
        )
    );

    // A withable reaches the same unwired seam, because the default no-op handle serves
    // no plugin: the `with` faults before its block runs.
    let h = Harness::files(&[("daemon.afk", &kanban_run(LOCKED, ""))]);
    assert_eq!(
        h.run_over(&h.commands, &h.ctx().with_payload(scope_card())),
        h.fault(
            "with kanban.lock",
            "@test/kanban.lock: plugin withables are not available here"
        )
    );
    assert_eq!(h.commands.seen(), [] as [String; 0]);
}

// --- §16.3 an action that returns a handle ----------------------------------------------

/// [`scope_card`]'s item, as a returning action makes it.
fn made_card() -> Item {
    let Payload::Item(item) = scope_card() else {
        panic!("scope_card is a card")
    };
    item
}

#[test]
fn a_returning_actions_handle_reads_as_a_received_one() {
    // `create` makes the very card the run was handed: the two read, compare and reach
    // another action alike, and a field the plugin left out fails the read naming it.
    let body = r#"match kanban.create("Fix the \"login\" page — 看板 ✓") {
  Ok(made) => {
    $ echo #{made.key} #{made.title}
    $ echo #{card.key} #{card.title}
    if made == card {
      $ echo same
    }
    _ = kanban.archive(made)
    _ = kanban.archive(card)
    $ echo #{made.url}
  }
  Err(e) => fail(e.message)
}"#;
    let h = Harness::files(&[("daemon.afk", &kanban_run(body, ""))]);
    let plugin = Arc::new(RecordingActions {
        made: BTreeMap::from([("create".to_owned(), made_card())]),
        ..RecordingActions::default()
    });
    assert_eq!(
        h.run_over(&h.commands, &h.carded(&plugin)),
        h.fault(
            "$ echo #{made.url}",
            "@test/kanban sent no url for this card"
        )
    );
    let line = format!(
        "echo 'kanban:c-7' {}",
        shell_quote("Fix the \"login\" page — 看板 ✓\nsecond line `$(id)`")
    );
    assert_eq!(
        h.commands.seen(),
        [line.clone(), line, "echo same".to_owned()]
    );
    let archive = (
        "@test/kanban".to_owned(),
        "archive".to_owned(),
        vec![scope_card_arg()],
    );
    assert_eq!(plugin.calls()[1..], [archive.clone(), archive]);
}

#[test]
fn a_claimed_handle_equals_its_item_read_again_after_a_change() {
    // `create` hands back the card the run claimed, its title and url changed since: one
    // item, so the two are `==` and each is found in a list of the other, while each reads
    // the fields it was sent. The same card under another key is another item.
    let body = r#"match kanban.create("Fix the login page") {
  Ok(again) => {
    if again == card {
      $ echo same
    }
    if again != card {
      $ echo apart
    }
    if list.contains([card], again) && list.contains([again], card) {
      $ echo found
    }
    $ echo #{again.title}
  }
  Err(e) => fail(e.message)
}"#;
    let run = |made: Item| {
        let h = Harness::files(&[("daemon.afk", &kanban_run(body, ""))]);
        let plugin = Arc::new(RecordingActions {
            made: BTreeMap::from([("create".to_owned(), made)]),
            ..RecordingActions::default()
        });
        assert_eq!(h.run_over(&h.commands, &h.carded(&plugin)), Signal::Proceed);
        h.commands.seen()
    };
    let text = |t: &str| Some(Value::Str(t.into()));
    let mut again = made_card();
    again
        .fields
        .insert("title".to_owned(), text("Fixed — 看板 ✓"));
    again
        .fields
        .insert("url".to_owned(), text("https://kanban.example/c/7"));
    let title = format!("echo {}", shell_quote("Fixed — 看板 ✓"));
    assert_eq!(
        run(again.clone()),
        ["echo same", "echo found", title.as_str()]
    );

    again.key = "kanban:c-8".to_owned();
    assert_eq!(run(again), ["echo apart", title.as_str()]);
}

#[test]
fn a_returning_action_is_ok_of_its_handle_or_err_of_its_error() {
    // Over the per-call seam: an ok call reads through `match` and `??`; a refused one is
    // `Err` with the plugin's text, and `??` takes its fallback.
    let program = r#"import "afkd"; import "svc:manual"

import "@test/kanban"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    match kanban.create("first — 一 ✓") {
      Ok(c) => {
        $ echo made #{c.key}
      }
      Err(e) => {
        $ echo refused #{e.message}
      }
    }
    second := ok(kanban.create("second")) ?? fail("no card made — 未作成")
    $ echo #{second.title}
  }
}
"#;
    let h = Harness::files(&[("daemon.afk", program)]).with_plugin_calls(RecordingCalls {
        made: BTreeMap::from([("create".to_owned(), made_card())]),
        ..RecordingCalls::default()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo made 'kanban:c-7'".to_owned(),
            format!(
                "echo {}",
                shell_quote("Fix the \"login\" page — 看板 ✓\nsecond line `$(id)`")
            ),
        ]
    );

    let h = Harness::files(&[("daemon.afk", program)]).with_plugin_calls(RecordingCalls {
        made: BTreeMap::from([("create".to_owned(), made_card())]),
        ..RecordingCalls::refusing("create", "the board is archived — 保管済み")
    });
    assert_eq!(
        h.run(),
        h.fault("fail(\"no card made", "no card made — 未作成")
    );
    assert_eq!(
        h.commands.seen(),
        ["echo refused 'the board is archived — 保管済み'"]
    );
    assert_eq!(h.per_calls().len(), 2);
}

#[test]
fn a_listing_action_is_ok_of_its_list_or_err_of_its_error() {
    // Over the per-call seam: each card the list holds reads as a received one and passes
    // to an action taking one, by position after a value or by name; a refused call is
    // `Err` with the plugin's text.
    let program = r#"import "afkd"; import "std:int"; import "svc:manual"

import "@test/kanban"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    match kanban.cards("Todo — 未着手") {
      Ok(cards) => {
        $ echo #{int.to_str(len(cards))}
        for c in cards {
          $ echo #{c.key} #{c.title}
        }
        if len(cards) > 1 {
          _ = kanban.link("blocks — 先", cards[1] ?? fail("no second"), to=cards[0] ?? fail("no first"))
        }
        _ = kanban.link("alone", cards[0] ?? fail("no first"))
      }
      Err(e) => {
        $ echo refused #{e.message}
      }
    }
  }
}
"#;
    let second_title = "Second — 二枚目\nline 2";
    let mut second = Item::new("c-8", "kanban:c-8");
    second.fields = BTreeMap::from([
        ("title".to_owned(), Some(Value::Str(second_title.into()))),
        ("url".to_owned(), None),
        ("labels".to_owned(), Some(Value::List(Vec::new()))),
    ]);
    second.plugin = "@test/kanban".into();
    second.handle = "Card".into();
    let listed = || BTreeMap::from([("cards".to_owned(), vec![made_card(), second.clone()])]);
    let h = Harness::files(&[("daemon.afk", program)]).with_plugin_calls(RecordingCalls {
        listed: listed(),
        ..RecordingCalls::default()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo '2'".to_owned(),
            format!(
                "echo 'kanban:c-7' {}",
                shell_quote("Fix the \"login\" page — 看板 ✓\nsecond line `$(id)`")
            ),
            format!("echo 'kanban:c-8' {}", shell_quote(second_title)),
        ]
    );
    let text = |t: &str| Value::Str(t.into());
    let second_arg = Value::Map(afkd_lang::Entries::from([
        ("id".to_owned(), text("c-8")),
        ("key".to_owned(), text("kanban:c-8")),
        ("title".to_owned(), text(second_title)),
        ("labels".to_owned(), Value::List(Vec::new())),
    ]));
    let (_, first_arg) = scope_card_arg();
    let calls: Vec<ActionCall> = h
        .per_calls()
        .into_iter()
        .map(|(install, action, args, _)| (install, action, args))
        .collect();
    let call = |action: &str, args| ("@test/kanban".to_owned(), action.to_owned(), args);
    assert_eq!(
        calls,
        [
            call("cards", vec![(None, text("Todo — 未着手"))]),
            call(
                "link",
                vec![
                    (None, text("blocks — 先")),
                    (None, second_arg),
                    (Some("to".to_owned()), first_arg.clone()),
                ]
            ),
            call("link", vec![(None, text("alone")), (None, first_arg)]),
        ]
    );

    let h = Harness::files(&[("daemon.afk", program)]).with_plugin_calls(RecordingCalls {
        listed: listed(),
        ..RecordingCalls::refusing("cards", "the board is archived — 保管済み")
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        ["echo refused 'the board is archived — 保管済み'"]
    );
}

#[test]
fn a_time_a_plugin_sent_reads_as_a_time_and_a_time_reaches_a_plugin_as_one() {
    // `lookup` hands back an issue whose `due` is a time and whose `estimate` is `nil`. The
    // time orders against `time.now()`, which has a monotonic reading it lacks, by its wall
    // second, and `time.to_str` writes it through the calendar seam, as a time `time.from_unix`
    // made. A time passed to an action reaches the plugin as its wall second, `nil` as `nil`.
    let program = r#"import "afkd"; import "std:int"; import "std:time"; import "svc:manual"

import "@test/tracker"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    issue := ok(tracker.lookup("ENG-1", "tracker:ENG-1")) ?? fail("no issue")
    due := issue.due
    if due != nil && due < time.now() {
      $ echo due #{time.to_str(due)} #{int.to_str(time.to_unix(due))} #{time.format(due, "%F — 日本")}
    }
    estimate := issue.estimate
    if estimate == nil {
      $ echo no estimate
    }
    _ = tracker.lookup("ENG-2", "tracker:ENG-2", due=time.now(), estimate=nil)
    _ = tracker.lookup("ENG-3", "tracker:ENG-3", due=due)
  }
}
"#;
    let text = |t: &str| Some(Value::Str(t.into()));
    let issue = Item {
        id: "ENG-1".into(),
        key: "tracker:ENG-1".into(),
        fields: BTreeMap::from([
            ("title".to_owned(), text("Fix login — ログイン")),
            ("priority".to_owned(), text("Urgent")),
            ("state_type".to_owned(), None),
            ("weights".to_owned(), None),
            ("estimate".to_owned(), Some(Value::Nil)),
            (
                "due".to_owned(),
                Some(Value::Time {
                    unix: 1_767_268_800,
                    text: None,
                }),
            ),
        ]),
        plugin: "@test/tracker".into(),
        handle: "Issue".into(),
    };
    let h = Harness::files(&[("daemon.afk", program)]).with_plugin_calls(RecordingCalls {
        made: BTreeMap::from([("lookup".to_owned(), issue)]),
        ..RecordingCalls::default()
    });
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo due '@1767268800' '1767268800' '%F — 日本@1767268800'",
            "echo no estimate",
        ]
    );
    let args: Vec<Vec<(Option<String>, Value)>> = h
        .per_calls()
        .into_iter()
        .map(|(_, _, args, _)| args)
        .collect();
    let named = |name: &str, value: Value| (Some(name.to_owned()), value);
    assert_eq!(
        args[1][2..],
        [
            // `time.now()` reads the wall clock, so what is sent keeps the reading's text.
            named(
                "due",
                Value::Time {
                    unix: 1_791_551_760,
                    text: Some("2026-10-09T15:16:00+02:00".into())
                }
            ),
            named("estimate", Value::Nil),
        ]
    );
    // A time a plugin sent has no text.
    assert_eq!(
        args[2][2..],
        [named(
            "due",
            Value::Time {
                unix: 1_767_268_800,
                text: None
            }
        )]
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
        ("id".to_owned(), text("c-7")),
        ("key".to_owned(), text("kanban:c-7")),
        (
            "title".to_owned(),
            text("Fix the \"login\" page — 看板 ✓\nsecond line `$(id)`"),
        ),
        (
            "labels".to_owned(),
            Value::List(vec![text("bug"), text("優先")]),
        ),
    ]));
    (None, value)
}

impl Harness {
    /// [`Self::ctx`] as `@test/kanban`'s trigger stamps it: [`scope_card`] its payload, and
    /// `plugin` the trigger child its actions and scopes go over.
    fn carded(&self, plugin: &Arc<RecordingActions>) -> RunContext {
        let mut ctx = self.ctx().with_payload(scope_card());
        ctx.actions = ActionHandle::new(Arc::clone(plugin) as Arc<dyn PluginActions>);
        ctx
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
const LOCKED: &str = "with kanban.lock(card) {\n  _ = kanban.note(\"first — 中 ✓\\nline two\")\n  $ echo in\n  _ = kanban.note(\"last\")\n}\n$ echo after";

#[test]
fn a_plugin_withable_runs_its_block_inside_the_plugins_scope() {
    let h = Harness::files(&[("daemon.afk", &kanban_run(LOCKED, ""))]);
    let plugin = Arc::new(RecordingActions::default());
    assert_eq!(h.run_over(&h.commands, &h.carded(&plugin)), Signal::Proceed);
    let text = |t: &str| Value::Str(t.into());
    let call = |name: &str, args| ("@test/kanban".to_owned(), name.to_owned(), args);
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
    // The scope is a `Call` node as the call is written, holding the block's nodes: the
    // actions it makes, and its commands.
    let nodes = h.opened();
    let (scope, None, NodeKind::Call, label) = &nodes[0] else {
        panic!("the scope opens first, as a Call node: {nodes:?}");
    };
    assert_eq!(label, "kanban.lock({…})");
    let inside: Vec<_> = nodes[1..]
        .iter()
        .map(|(_, parent, kind, label)| (*parent, *kind, label.as_str()))
        .collect();
    assert_eq!(
        inside,
        [
            (
                Some(*scope),
                NodeKind::Call,
                "kanban.note(\"first — 中 ✓\\nline two\")"
            ),
            (Some(*scope), NodeKind::Cmd, "echo in"),
            (Some(*scope), NodeKind::Call, "kanban.note(\"last\")"),
            (None, NodeKind::Cmd, "echo after"),
        ]
    );
    assert_eq!(h.closed(label).0, NodeStatus::Ok);
    assert_eq!(failures_of(&h), []);
}

/// A trigger child whose every action succeeds and whose reply registers `secret`, as a
/// plugin's reply holding a `secret` field does.
struct SecretReply {
    secret: &'static str,
}

impl PluginActions for SecretReply {
    fn serves(&self, install: &str) -> bool {
        install == "@test/kanban"
    }

    fn call(
        &self,
        _install: &str,
        _action: &str,
        _args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        let mut secrets = Secrets::default();
        secrets.add(self.secret);
        Ok(ActionEnd {
            ok: true,
            error: String::new(),
            made: Made::Nothing,
            duration: Duration::from_millis(40),
            secrets,
        })
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        _args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        Err(format!("{install}.{withable}: not served"))
    }
}

#[test]
fn a_plugin_call_is_a_node_opened_after_its_reply_masked_what_the_reply_registered() {
    // The call's own argument carries what the reply then registers as a secret, a `"` and a
    // newline in it: the node opens only once the call has returned, so its label shows
    // `***`, and the secret is in no event the run traces.
    let secret = "pa\"ss\nword — 日本";
    let h = Harness::files(&[(
        "daemon.afk",
        &kanban_run(
            "_ = kanban.note(\"pa\\\"ss\\nword — 日本\", labels=[\"a\"])\n$ echo after",
            "",
        ),
    )]);
    let mut ctx = h.carded(&Arc::default());
    ctx.actions = ActionHandle::new(Arc::new(SecretReply { secret }));
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    let calls: Vec<_> = h
        .opened()
        .into_iter()
        .filter(|(_, _, kind, _)| *kind == NodeKind::Call)
        .collect();
    let [(id, None, NodeKind::Call, label)] = calls.as_slice() else {
        panic!("one root Call node: {calls:?}");
    };
    assert_eq!(label, "kanban.note(\"***\", labels=[ \"a\" ])");
    // The span is the one the call measured.
    assert_eq!(h.closed(label), (NodeStatus::Ok, 40, None));
    let traced = format!("{:?}", h.events());
    assert!(
        !traced.contains("pa\\\"ss") && !traced.contains("word — 日本"),
        "{traced} (call node {id})"
    );
}

#[test]
fn a_plugin_action_that_fails_closes_its_node_failed_with_why() {
    let h = Harness::files(&[(
        "daemon.afk",
        &kanban_run(
            "match kanban.comment(\"hej — 日本\", 3) {\n  Ok() => { }\n  Err(r) => {\n    $ echo #{r.message}\n  }\n}\n_ = kanban.frobnicate()\n$ echo never",
            "",
        ),
    )]);
    let plugin = RecordingActions::refusing("comment", "board is read-only — 読み取り専用");
    assert_eq!(
        h.run_over(&h.commands, &h.carded(&plugin)),
        h.fault("kanban.frobnicate", "@test/kanban has no action frobnicate")
    );
    // The refused action is a value the code read, its node failed with the plugin's text and
    // the span the plugin measured; the call that never reached the plugin is a fault, its
    // node failed with it, once.
    let comment = "kanban.comment(\"hej — 日本\", 3)";
    assert_eq!(h.node(comment).2, NodeKind::Call);
    assert_eq!(h.closed(comment), (NodeStatus::Failed, 1500, None));
    let (comment_id, ..) = h.node(comment);
    let (frob_id, ..) = h.node("kanban.frobnicate()");
    let failed = failures_of(&h);
    assert_eq!(
        failed[0],
        (
            Some(comment_id),
            "board is read-only — 読み取り専用".to_owned()
        )
    );
    assert_eq!(
        failed[1],
        (
            Some(frob_id),
            h.at("kanban.frobnicate") + ": @test/kanban has no action frobnicate"
        )
    );
    assert_eq!(failed.len(), 2, "{failed:?}");
}

#[test]
fn a_withable_outside_its_triggers_service_goes_to_the_per_call_seam() {
    let h = Harness::files(&[("daemon.afk", &kanban_run(LOCKED, ""))])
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

fn traced_carded(h: &Harness, plugin: &Arc<RecordingActions>) -> (RunContext, Arc<RecordingTrace>) {
    let trace = Arc::new(RecordingTrace::default());
    let ctx = h.carded(plugin).with_trace(TraceHandle::new(
        Arc::clone(&trace) as Arc<dyn TraceSink>,
        "svc",
        Arc::new(EpochLogClock),
    ));
    (ctx, trace)
}

/// The `Failed` events a recording trace holds: the node each is on, and its text.
fn failed_in(trace: &RecordingTrace) -> Vec<(Option<u64>, String)> {
    trace
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter_map(|ev| match ev {
            TraceEvent::Failed { id, error } => Some((*id, error.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn a_teardown_the_plugin_refuses_is_a_failure_on_the_scope_and_the_outcome_stands() {
    let refused = "the lock had already expired — 期限切れ";
    let said = format!("@test/kanban.lock teardown: {refused}");

    let h = Harness::files(&[("daemon.afk", &kanban_run(LOCKED, ""))]);
    let plugin = RecordingActions::refusing("exit lock", refused);
    let (ctx, trace) = traced_carded(&h, &plugin);
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.commands.seen(), ["echo in", "echo after"]);
    // The scope's own node, the first the run opened, holds it.
    assert_eq!(failed_in(&trace), [(Some(1), said.clone())]);

    // A block that failed still fails with its own reason, not the teardown's.
    let h = Harness::files(&[(
        "daemon.afk",
        &kanban_run(
            "with kanban.lock(card) {\n  fail(\"boom\")\n}\n$ echo never",
            "",
        ),
    )]);
    let plugin = RecordingActions::refusing("exit lock", refused);
    let (ctx, trace) = traced_carded(&h, &plugin);
    assert_eq!(h.run_over(&h.commands, &ctx), h.fault("fail(", "boom"));
    assert_eq!(h.commands.seen(), [] as [String; 0]);
    assert!(
        failed_in(&trace).contains(&(Some(1), said)),
        "{:?}",
        failed_in(&trace)
    );
    assert_eq!(plugin.names(), ["enter lock", "exit lock"]);
}

// --- §15.2 `with queue(q)` --------------------------------------------------------------

/// A [`CommandRunner`] that records each `$` line with how many places lane `lane` had out
/// as it ran, into a log a test may share between runs.
struct LaneProbe {
    lane: Arc<QueueSlot>,
    log: Arc<Mutex<Vec<(String, usize)>>>,
    inner: MockCommands,
}

impl LaneProbe {
    fn new(lane: Arc<QueueSlot>) -> Self {
        Self::logging(lane, &Arc::default())
    }

    fn logging(lane: Arc<QueueSlot>, log: &Arc<Mutex<Vec<(String, usize)>>>) -> Self {
        Self {
            lane,
            log: Arc::clone(log),
            inner: MockCommands::new(),
        }
    }

    fn seen(&self) -> Vec<(String, usize)> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CommandRunner for LaneProbe {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((cmd.to_owned(), self.lane.held()));
        self.inner.run(cmd, timeout, ctx)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.inner.run_shell(req, ctx)
    }

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.inner.print(stream, text, ctx)
    }
}

/// Spins until `cond` holds, and cuts `stop` rather than panicking past [`GATE_BOUND`]: a
/// panic here would unwind into `thread::scope`'s join and hang behind a run parked on a
/// lane, where the cut lets every waiter abandon and the test's assertions fail out loud.
fn settle_or_cut(stop: &StopToken, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + GATE_BOUND;
    while !cond() {
        if Instant::now() >= deadline {
            stop.stop();
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The `site` run of `body` beside the card's lane `heavy`, `capacity` places wide.
fn lane_run(body: &str, capacity: usize) -> Harness {
    Harness::new(body, &format!("heavy :: queue {{ capacity {capacity} }}\n"))
}

#[test]
fn a_block_holds_one_place_while_it_runs_and_none_before_or_after() {
    // On a free lane two places wide, the block takes exactly one place for its own steps,
    // none for the run's steps around it, and no wait: no `QueueWait` node and nothing
    // reported but its breadcrumb.
    let h = lane_run(
        "$ ./fetch.sh\nwith queue(heavy) {\n  $ ./build.sh --target 'x86_64 — 重い'\n}\n$ ./report.sh",
        2,
    );
    let probe = LaneProbe::new(h.lane("heavy"));
    assert_eq!(h.run_over(&probe, &h.ctx()), Signal::Proceed);
    assert_eq!(
        probe.seen(),
        [
            ("./fetch.sh".to_owned(), 0),
            ("./build.sh --target 'x86_64 — 重い'".to_owned(), 1),
            ("./report.sh".to_owned(), 0),
        ]
    );
    let (queue, parent, kind) = h.node("heavy");
    assert_eq!((parent, kind), (None, NodeKind::Queue));
    assert_eq!(h.node("./build.sh --target 'x86_64 — 重い'").1, Some(queue));
    assert_eq!(h.closed("heavy").0, NodeStatus::Ok);
    assert!(
        !h.opened()
            .iter()
            .any(|(.., kind, _)| *kind == NodeKind::QueueWait),
        "an uncontended block waited: {:?}",
        h.opened()
    );
    assert!(h
        .reporter
        .snapshot()
        .contains(&"step:site:queue heavy".to_owned()));
    assert!(
        !h.reporter
            .snapshot()
            .iter()
            .any(|e| e.starts_with("run_queue")),
        "{:?}",
        h.reporter.snapshot()
    );
}

#[test]
fn a_block_on_a_full_lane_waits_for_its_place_and_reports_the_wait() {
    // Another run holds the lane's one place: the block's step does not run while the block
    // waits in the line, the run is reported waiting on the lane until the place is taken,
    // and the wait is a `QueueWait` node beside the `Queue` node, timed on the run's clock.
    let mut h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  $ echo inside\n}\n$ echo after",
        1,
    );
    h.clock = SteppingClock::new([], Duration::from_millis(250));
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let ctx = h.ctx();
    let held = lane.hold();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        std::thread::sleep(crate::sync::STOP_POLL * 2);
        assert_eq!(probe.seen(), [("echo before".to_owned(), 1)]);
        assert_eq!(
            h.reporter.snapshot().last().unwrap(),
            "run_queued:site:heavy"
        );
        drop(held);
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        probe.seen(),
        [
            ("echo before".to_owned(), 1),
            ("echo inside".to_owned(), 1),
            ("echo after".to_owned(), 0),
        ]
    );
    let lane_events: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("run_queue") || e.starts_with("step:"))
        .collect();
    assert_eq!(
        lane_events,
        [
            "run_queued:site:heavy",
            "run_queue_entered:site",
            "step:site:queue heavy"
        ]
    );
    let kinds: Vec<(Option<u64>, NodeKind, String)> = h
        .opened()
        .into_iter()
        .filter(|(.., kind, _)| matches!(kind, NodeKind::Queue | NodeKind::QueueWait))
        .map(|(_, parent, kind, label)| (parent, kind, label))
        .collect();
    assert_eq!(
        kinds,
        [
            (None, NodeKind::QueueWait, "heavy".to_owned()),
            (None, NodeKind::Queue, "heavy".to_owned()),
        ]
    );
    let wait = h
        .events()
        .into_iter()
        .find_map(|ev| match ev {
            TraceEvent::Closed {
                id,
                status,
                elapsed_ms,
                ..
            } if id == kinds_id(&h, NodeKind::QueueWait) => Some((status, elapsed_ms)),
            _ => None,
        })
        .expect("the wait closed");
    assert_eq!(wait, (NodeStatus::Ok, 250));
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

/// The id of the first node of `kind` the run opened.
#[track_caller]
fn kinds_id(h: &Harness, kind: NodeKind) -> u64 {
    h.opened()
        .into_iter()
        .find(|(_, _, k, _)| *k == kind)
        .unwrap_or_else(|| panic!("no {kind:?} node"))
        .0
}

/// A run of a service on the lane, as its [`QueuedRunner`] runs it: it logs `low` into the
/// order log with the lane's places out.
struct LowRun(Arc<Mutex<Vec<(String, usize)>>>, Arc<QueueSlot>);

impl StepsRunner for LowRun {
    fn run_once(&self, _base: &RunContext) -> Signal {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(("low".to_owned(), self.1.held()));
        Signal::Proceed
    }

    fn run_body(&self, _base: &RunContext, _body: &Body) -> Signal {
        Signal::Proceed
    }
}

#[test]
fn blocks_take_the_lane_by_priority_then_arrival_beside_service_runs() {
    // One line for blocks and runs: a `normal` block arrives first, a `high` block after it
    // and a `low` service run last; the freed lane goes to the `high`, then the `normal`,
    // then the `low`, each alone on the lane of one. A block waits at its own call's place.
    let body = |tag: &str, place: &str| {
        format!("with queue(heavy{place}) {{\n  $ echo in-{tag}\n}}\n$ echo done")
    };
    let lanes = QueueRegistry::new();
    let normal = lane_run(&body("normal", ""), 1).on_lanes(&lanes);
    lanes.apply_capacity(&normal.config.queues);
    let high = lane_run(&body("high", ", priority=High"), 1).on_lanes(&lanes);
    let lane = lanes.slot("heavy");
    let log = Arc::default();
    let (normal_probe, high_probe) = (
        LaneProbe::logging(Arc::clone(&lane), &log),
        LaneProbe::logging(Arc::clone(&lane), &log),
    );
    let low = QueuedRunner::new(
        Arc::new(LowRun(Arc::clone(&log), Arc::clone(&lane))),
        Lane::new(
            Arc::clone(&lane),
            "low",
            Place::new(QueuePriority::Low, NonZeroU32::MIN),
        ),
        ReportHandle::noop(),
    );
    let stop = StopToken::new();
    let (normal_ctx, high_ctx, low_ctx) = (
        normal.ctx().with_stop(stop.clone()),
        high.ctx().with_stop(stop.clone()),
        high.ctx().with_stop(stop.clone()),
    );
    let held = lane.hold();
    std::thread::scope(|scope| {
        scope.spawn(|| normal.run_over(&normal_probe, &normal_ctx));
        settle_or_cut(&stop, || lane.waiting() == 1);
        scope.spawn(|| high.run_over(&high_probe, &high_ctx));
        settle_or_cut(&stop, || lane.waiting() == 2);
        scope.spawn(|| low.run_once(&low_ctx));
        settle_or_cut(&stop, || lane.waiting() == 3);
        drop(held);
    });
    let order: Vec<(String, usize)> = log
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(cmd, _)| cmd != "echo done")
        .cloned()
        .collect();
    assert_eq!(
        order,
        [
            ("echo in-high".to_owned(), 1),
            ("echo in-normal".to_owned(), 1),
            ("low".to_owned(), 1),
        ]
    );
}

#[test]
fn a_blocks_weight_reaches_the_lane_under_its_service() {
    // A block spends its service's share of the lane at its own call's weight: one grant at
    // weight 4 adds a quarter of a stride to `site`'s pass, and a bare block a whole one.
    let h = lane_run(
        "with queue(heavy, weight=4) {\n  $ echo in\n}\n$ echo out",
        1,
    );
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.lane("heavy").pass("site"), Some(STRIDE.div_ceil(4)));
    let h = lane_run("with queue(heavy) {\n  $ echo in\n}\n$ echo out", 1);
    assert_eq!(h.run(), Signal::Proceed);
    assert_eq!(h.lane("heavy").pass("site"), Some(STRIDE));
}

#[test]
fn a_block_weight_outside_its_range_at_run_time_fails_at_the_with() {
    // A weight only known at run time is judged at the `with`: the block takes no place and
    // its body does not run.
    for (weight, shown) in [("0", "0"), ("1001", "1001"), ("-3", "-3")] {
        let h = Harness::new(
            &format!("fill({weight})"),
            "heavy :: queue { capacity 1 }\n\
             fill :: proc(w: int) {\n  with queue(heavy, weight=w) {\n    $ echo in\n  }\n}\n",
        );
        assert_eq!(
            h.run(),
            h.fault(
                "with queue(heavy, weight=w)",
                &format!("queue(heavy): weight must be 1 to 1000, not {shown}")
            ),
            "weight {weight}"
        );
        assert_eq!(
            h.lane("heavy").pass("site"),
            None,
            "weight {weight} took a place"
        );
        assert!(
            !h.opened()
                .iter()
                .any(|(.., kind, _)| *kind == NodeKind::Queue),
            "weight {weight} ran its block: {:?}",
            h.opened()
        );
    }
}

#[test]
fn a_paused_lane_holds_a_block_until_its_capacity_lets_it_in() {
    // At capacity 0 nobody holds the lane, yet the block waits; a capacity set, the call
    // `afkd.set_capacity` and `afk queue` both end in, lets it in, and it then fills the
    // place it took like any run.
    let h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  $ echo inside\n}\n$ echo after",
        0,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let ctx = h.ctx();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        std::thread::sleep(crate::sync::STOP_POLL * 2);
        assert_eq!(lane.held(), 0, "the paused lane granted a place");
        assert_eq!(probe.seen(), [("echo before".to_owned(), 0)]);
        lane.set_capacity(1);
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        probe.seen(),
        [
            ("echo before".to_owned(), 0),
            ("echo inside".to_owned(), 1),
            ("echo after".to_owned(), 0),
        ]
    );
}

#[test]
fn a_lane_the_run_holds_takes_no_second_place() {
    // On a lane of one, held elsewhere: a run whose context holds the lane, its service's
    // own, goes straight through its block, with no node, no wait and nothing reported.
    let h = lane_run("with queue(heavy) {\n  $ echo in\n}\n$ echo out", 1);
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let held = lane.hold();
    let ctx = h.ctx();
    let ctx = ctx.with_lane_held(HeldPlace::new(
        Arc::clone(&lane),
        "site",
        Place::default(),
        ctx.stop.clone(),
    ));
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || run.is_finished());
        run.join().unwrap()
    });
    drop(held);
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(probe.seen().len(), 2, "{:?}", probe.seen());
    assert!(
        !h.opened()
            .iter()
            .any(|(.., kind, _)| matches!(kind, NodeKind::Queue | NodeKind::QueueWait)),
        "{:?}",
        h.opened()
    );
    assert!(!h
        .reporter
        .snapshot()
        .iter()
        .any(|e| e.starts_with("run_queue")));

    // A block inside a block on the same lane, and `parallel` branches inside it, each on
    // the lane again: every step runs on the one place the outer block took, and the run
    // ends rather than deadlocking the lane of one on itself.
    let h = lane_run(
        "with queue(heavy) {\n  with queue(heavy) {\n    $ echo inner\n  }\n  parallel {\n    with queue(heavy) {\n      $ echo 'a — 並列'\n    }\n    with queue(heavy) {\n      $ echo b\n    }\n  }\n}\n$ echo out",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let ctx = h.ctx();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || run.is_finished());
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    let mut seen = probe.seen();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("echo 'a — 並列'".to_owned(), 1),
            ("echo b".to_owned(), 1),
            ("echo inner".to_owned(), 1),
            ("echo out".to_owned(), 0),
        ]
    );
    let queues = h
        .opened()
        .into_iter()
        .filter(|(.., kind, _)| *kind == NodeKind::Queue)
        .count();
    assert_eq!(queues, 1, "a block on a held lane opened a node");
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_drain_leaves_a_blocks_lane_wait_to_take_its_place_and_finish_ok() {
    // A drain or a service stop winds the run down while its block waits: the run is left to
    // finish, so the wait goes on through any number of polls, takes its place once the lane
    // frees, and the block and the rest of the run go through.
    let h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  $ echo never\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let ctx = h.ctx();
    let held = lane.hold();
    let facts = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_facts_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        ctx.stop.wind_down();
        std::thread::sleep(crate::sync::STOP_POLL * 4);
        assert_eq!(lane.waiting(), 1, "a drain cut the wait");
        drop(held);
        run.join().unwrap()
    });
    assert_eq!(facts.verdict(), RunVerdict::Ok);
    assert_eq!(
        probe.seen(),
        [
            ("echo before".to_owned(), 1),
            ("echo never".to_owned(), 1),
            ("echo after".to_owned(), 0),
        ]
    );
    assert_eq!(h.closed("heavy").0, NodeStatus::Ok);
    assert!(!ctx.stop.is_cancelled(), "a drain was taken for a cancel");
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_cancel_cuts_a_blocks_lane_wait_and_fails_at_the_with() {
    // A cancel, as an abandon sends, ends the wait at once: the run fails at the `with` with
    // its block not run, the wait closes killed and is reported over, and the line is left
    // empty for the runs behind it.
    let h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  $ echo never\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let ctx = h.ctx();
    let held = lane.hold();
    let facts = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_facts_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        ctx.stop.stop();
        run.join().unwrap()
    });
    drop(held);
    // The fault is the same text as ever; what changes is that the run ends stopped, not
    // failed (§17.6).
    assert_eq!(
        facts.outcome,
        h.fault("with queue(heavy)", "stopped while waiting on queue heavy")
    );
    assert_eq!(facts.verdict(), RunVerdict::Stopped);
    assert_eq!(probe.seen(), [("echo before".to_owned(), 1)]);
    assert_eq!(h.closed("heavy").0, NodeStatus::Killed);
    assert_eq!(h.node("heavy").2, NodeKind::QueueWait);
    let lane_events: Vec<String> = h
        .reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("run_queue"))
        .collect();
    assert_eq!(
        lane_events,
        ["run_queued:site:heavy", "run_queue_entered:site"]
    );
    assert_eq!((lane.held(), lane.waiting()), (0, 0));

    // A cancel cuts the wait, not the block: on a free lane a wound-down run still takes its
    // place and runs its block to the end, as it runs every other statement.
    let h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  $ echo inside\n}\n$ echo after",
        1,
    );
    let probe = LaneProbe::new(h.lane("heavy"));
    let ctx = h.ctx();
    ctx.stop.wind_down();
    assert_eq!(h.run_over(&probe, &ctx), Signal::Proceed);
    assert_eq!(probe.seen()[1], ("echo inside".to_owned(), 1));
}

#[test]
fn a_cancel_cutting_a_lane_wait_in_a_proc_the_run_calls_ends_the_run_stopped() {
    // The wait is in a proc, so the fault passes up through a call to reach the slot.
    let h = Harness::new(
        "$ echo before\nwaits()\n$ echo after",
        "\nwaits :: proc() {\n  with queue(heavy) {\n    $ echo never\n  }\n}\n\nheavy :: queue { capacity 1 }\n",
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    let ctx = h.ctx();
    let held = lane.hold();
    let facts = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_facts_over(&probe, &ctx));
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        ctx.stop.stop();
        run.join().unwrap()
    });
    drop(held);
    let Signal::Fault(reason) = &facts.outcome else {
        panic!("a cut wait is a fault: {:?}", facts.outcome);
    };
    assert!(
        reason.ends_with("stopped while waiting on queue heavy"),
        "{reason}"
    );
    assert_eq!(facts.verdict(), RunVerdict::Stopped);
    assert_eq!(probe.seen(), [("echo before".to_owned(), 1)]);
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_drain_leaves_a_lock_wait_to_take_the_lock_and_finish_ok() {
    // A wound-down run keeps polling a lock someone else holds, and takes it when it frees.
    let mut h = Harness::new(
        "$ echo before\nwith fs.lock(\"build.lock\") {\n  $ echo inside\n}",
        "",
    );
    h.fs.mkdir("/work");
    h.fs.contend("/work/build.lock", 2);
    h.clock = SteppingClock::new([Tick::Elapsed, Tick::Elapsed], Duration::ZERO);
    let ctx = h.ctx();
    ctx.stop.wind_down();
    let facts = h.run_facts_over(&h.commands, &ctx);
    assert_eq!(facts.verdict(), RunVerdict::Ok);
    assert_eq!(h.commands.seen(), ["echo before", "echo inside"]);
    assert!(!ctx.stop.is_cancelled());
}

#[test]
fn a_cancel_cutting_a_lock_wait_ends_the_run_stopped() {
    let h = Harness::new(
        "$ echo before\nwith fs.lock(\"build.lock\") {\n  $ echo never\n}",
        "",
    );
    let mut h = h;
    h.fs.mkdir("/work");
    let _theirs = h.fs.hold_lock("/work/build.lock");
    // The poll of the lock waits until the stop flips, as a real one does.
    h.clock = SteppingClock::holding([], Duration::from_millis(25), || false);
    let ctx = h.ctx();
    let facts = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_facts_over(&h.commands, &ctx));
        settle_or_cut(&ctx.stop, || !h.fs.lock_calls().is_empty());
        ctx.stop.stop();
        run.join().unwrap()
    });
    assert_eq!(
        facts.outcome,
        h.fault(
            "with fs.lock(\"build.lock\")",
            "stopped while waiting on lock build.lock"
        )
    );
    assert_eq!(facts.verdict(), RunVerdict::Stopped);
    assert_eq!(h.commands.seen(), ["echo before"], "the block did not run");
}

#[test]
fn a_stop_that_lands_inside_a_with_queue_block_that_then_fails_leaves_the_run_failed() {
    // The block ran, so the stop cut no wait: its own fault stands, a failed run.
    let h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  $ echo inside\n  fail(\"boom\")\n}\n$ echo after",
        1,
    );
    let ctx = h.ctx();
    let commands = StopsAt {
        stop: ctx.stop.clone(),
        at: "echo inside",
        inner: MockCommands::new(),
    };
    let facts = h.run_facts_over(&commands, &ctx);
    assert!(ctx.stop.is_stopped(), "the stop landed inside the block");
    assert_eq!(facts.outcome, h.fault("fail(", "boom"));
    assert_eq!(facts.verdict(), RunVerdict::Failed);
    assert_eq!(commands.inner.seen(), ["echo before", "echo inside"]);
}

/// A [`CommandRunner`] that winds `stop` down as it runs the line `at`.
struct StopsAt {
    stop: StopToken,
    at: &'static str,
    inner: MockCommands,
}

impl CommandRunner for StopsAt {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        if cmd == self.at {
            self.stop.wind_down();
        }
        self.inner.run(cmd, timeout, ctx)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.inner.run_shell(req, ctx)
    }

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.inner.print(stream, text, ctx)
    }
}

// --- §9.4 `with unqueue(q)` -------------------------------------------------------------

/// Runs `h`'s `site` in `ctx` over `commands` on the calling thread as a service's run on
/// `lane` is run: its place taken here, as its `QueuedRunner` takes it, and stamped on the
/// context for the body, which gives it back and takes it again for this thread.
fn on_service_place(
    h: &Harness,
    lane: &Arc<QueueSlot>,
    commands: &(dyn CommandRunner + Sync),
    ctx: &RunContext,
) -> Signal {
    on_service_facts(h, lane, commands, ctx).outcome
}

/// [`on_service_place`], the run's facts.
fn on_service_facts(
    h: &Harness,
    lane: &Arc<QueueSlot>,
    commands: &(dyn CommandRunner + Sync),
    ctx: &RunContext,
) -> RunFacts {
    let _place = lane
        .acquire("site", Place::default(), &StopToken::new())
        .expect("a free lane");
    // As `ServiceRunner::run_in` stamps it: under a child of the run's stop, which a cut
    // retake cancels, so the cancel stays in the run.
    let run_stop = ctx.stop.child();
    let held = HeldPlace::new(Arc::clone(lane), "site", Place::default(), run_stop.clone());
    h.run_facts_over(commands, &ctx.with_lane_held(held).with_stop(run_stop))
}

/// A [`LaneProbe`] that parks at the `$` line `at`, once it has said it is there, until the
/// test releases it: the run stands inside its block while the test takes the lane it gave
/// back.
struct GatedProbe {
    probe: LaneProbe,
    at: &'static str,
    reached: AtomicBool,
    release: AtomicBool,
}

impl GatedProbe {
    fn new(lane: &Arc<QueueSlot>, at: &'static str) -> Self {
        Self {
            probe: LaneProbe::new(Arc::clone(lane)),
            at,
            reached: AtomicBool::new(false),
            release: AtomicBool::new(false),
        }
    }

    /// Lets the parked line go on.
    fn release(&self) {
        self.release.store(true, Ordering::SeqCst);
    }

    /// Spins until the run is at the line, cutting `stop` past the bound.
    fn reached(&self, stop: &StopToken) {
        settle_or_cut(stop, || self.reached.load(Ordering::SeqCst));
    }
}

impl CommandRunner for GatedProbe {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        let outcome = self.probe.run(cmd, timeout, ctx);
        if cmd == self.at {
            self.reached.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + GATE_BOUND;
            while !self.release.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        outcome
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.probe.run_shell(req, ctx)
    }

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.probe.print(stream, text, ctx)
    }
}

/// How `h`'s lane events read, in the order they came: the run queued on a lane, and in.
fn lane_events(h: &Harness) -> Vec<String> {
    h.reporter
        .snapshot()
        .into_iter()
        .filter(|e| e.starts_with("run_queue"))
        .collect()
}

#[test]
fn an_unqueue_gives_back_the_services_place_for_its_block_and_takes_it_again() {
    // The service's place is free inside the block, so the lane's count reads 0 there and
    // 1 on both sides of it, and the block's steps hang under an `Unqueue` node. The lane
    // was free, so the place is taken again with no wait.
    let h = lane_run(
        "$ echo before\nwith unqueue(heavy) {\n  $ echo inside\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    assert_eq!(
        on_service_place(&h, &lane, &probe, &h.ctx()),
        Signal::Proceed
    );
    assert_eq!(
        probe.seen(),
        [
            ("echo before".to_owned(), 1),
            ("echo inside".to_owned(), 0),
            ("echo after".to_owned(), 1),
        ]
    );
    let (unqueue, parent, kind) = h.node("heavy");
    assert_eq!((parent, kind), (None, NodeKind::Unqueue));
    assert_eq!(h.node("echo inside").1, Some(unqueue));
    assert_eq!(h.closed("heavy").0, NodeStatus::Ok);
    assert!(
        !h.opened()
            .iter()
            .any(|(.., kind, _)| matches!(kind, NodeKind::Queue | NodeKind::QueueWait)),
        "{:?}",
        h.opened()
    );
    assert_eq!(lane_events(&h), [] as [String; 0]);
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn an_unqueue_gives_back_a_blocks_place_in_a_called_proc_and_on_every_exit() {
    // A `with queue` block's place is given back the same way, by an `unqueue` in a proc the
    // block calls, and when the `unqueue` block is left by a `return` or a `break`: the
    // place is taken again as the block ends, so the code after it holds it.
    let h = Harness::new(
        "with queue(heavy) {\n  $ echo in\n  gap()\n  $ echo back\n}\n\
         leave()\n\
         for i in [ 1, 2 ] {\n  with queue(heavy) {\n    with unqueue(heavy) {\n      $ echo loop #{int.to_str(i)}\n      break\n    }\n  }\n}\n\
         $ echo done",
        "heavy :: queue { capacity 1 }\n\
         gap :: proc() {\n  with unqueue(heavy) {\n    $ echo out\n  }\n}\n\
         leave :: proc() {\n  with queue(heavy) {\n    with unqueue(heavy) {\n      $ echo returned\n      return\n    }\n  }\n  $ echo never\n}\n",
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    assert_eq!(h.run_over(&probe, &h.ctx()), Signal::Proceed);
    assert_eq!(
        probe.seen(),
        [
            ("echo in".to_owned(), 1),
            ("echo out".to_owned(), 0),
            ("echo back".to_owned(), 1),
            ("echo returned".to_owned(), 0),
            ("echo loop '1'".to_owned(), 0),
            ("echo done".to_owned(), 0),
        ]
    );
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_block_on_the_same_lane_inside_an_unqueue_takes_a_place_of_its_own() {
    // Inside the block the run holds no place on the lane, so a `with queue` there takes
    // one, as a `Queue` node says, and gives it back at its end, before the block's own
    // place is taken again.
    let h = lane_run(
        "with unqueue(heavy) {\n  with queue(heavy) {\n    $ echo nested\n  }\n  $ echo between\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    assert_eq!(
        on_service_place(&h, &lane, &probe, &h.ctx()),
        Signal::Proceed
    );
    assert_eq!(
        probe.seen(),
        [
            ("echo nested".to_owned(), 1),
            ("echo between".to_owned(), 0),
            ("echo after".to_owned(), 1),
        ]
    );
    let (unqueue, ..) = h.node("heavy");
    let queue = h
        .opened()
        .into_iter()
        .find(|(.., kind, _)| *kind == NodeKind::Queue)
        .expect("the block took a place of its own");
    assert_eq!(queue.1, Some(unqueue));
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_contended_retake_waits_in_the_unqueue_node_and_reports_the_wait() {
    // The place the run gave back goes to the next in line, here the test, so the run queues
    // for it again once its block ends: a `QueueWait` node as the `Unqueue` node's last
    // child, the run reported queued on the lane and in again when it is taken.
    let h = lane_run(
        "$ echo before\nwith unqueue(heavy) {\n  $ echo inside\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = GatedProbe::new(&lane, "echo inside");
    let ctx = h.ctx();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| on_service_place(&h, &lane, &probe, &ctx));
        probe.reached(&ctx.stop);
        let other = lane.hold();
        probe.release();
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        assert_eq!(
            h.reporter.snapshot().last().unwrap(),
            "run_queued:site:heavy"
        );
        drop(other);
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        probe.probe.seen(),
        [
            ("echo before".to_owned(), 1),
            ("echo inside".to_owned(), 0),
            ("echo after".to_owned(), 1),
        ]
    );
    assert_eq!(
        lane_events(&h),
        ["run_queued:site:heavy", "run_queue_entered:site"]
    );
    let opened = h.opened();
    let (unqueue, ..) = h.node("heavy");
    let wait = opened
        .iter()
        .position(|(.., kind, _)| *kind == NodeKind::QueueWait)
        .expect("the retake waited");
    assert_eq!(opened[wait].1, Some(unqueue));
    let inside = opened
        .iter()
        .position(|(.., label)| label == "echo inside")
        .expect("the block ran");
    assert!(inside < wait, "the wait opened before the block ran");
    assert_eq!(
        opened
            .iter()
            .rposition(|(_, parent, ..)| *parent == Some(unqueue)),
        Some(wait),
        "the wait is not the node's last child"
    );
    assert_eq!(h.closed("heavy").0, NodeStatus::Ok);
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_cancel_during_the_retake_fails_the_run_and_leaves_the_lane_whole() {
    // A cancel that cuts the wait for the place again fails the run at the `with`, the wait
    // closed killed. The service's guard drops after, and gives back a place it no longer
    // holds: the lane is left with the test's place alone, and then none.
    let h = lane_run(
        "$ echo before\nwith unqueue(heavy) {\n  $ echo inside\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = GatedProbe::new(&lane, "echo inside");
    let ctx = h.ctx();
    let (facts, other) = std::thread::scope(|scope| {
        let run = scope.spawn(|| on_service_facts(&h, &lane, &probe, &ctx));
        probe.reached(&ctx.stop);
        let other = lane.hold();
        probe.release();
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        ctx.stop.stop();
        (run.join().unwrap(), other)
    });
    assert_eq!(
        facts.outcome,
        h.fault(
            "with unqueue(heavy)",
            "stopped while waiting on queue heavy"
        )
    );
    // The block has run, so a cut retake is a failure, not a stopped run (§17.6).
    assert_eq!(facts.verdict(), RunVerdict::Failed);
    assert_eq!(
        probe.probe.seen(),
        [("echo before".to_owned(), 1), ("echo inside".to_owned(), 0)]
    );
    assert_eq!((lane.held(), lane.waiting()), (1, 0));
    assert!(ctx.stop.is_cancelled(), "the abandon cancelled the run");
    drop(other);
    assert_eq!(lane.held(), 0);
    let wait = kinds_id(&h, NodeKind::QueueWait);
    let closed = h.events().into_iter().find_map(|ev| match ev {
        TraceEvent::Closed { id, status, .. } if id == wait => Some(status),
        _ => None,
    });
    assert_eq!(closed, Some(NodeStatus::Killed));
    assert_eq!(h.closed("heavy").0, NodeStatus::Failed);
}

#[test]
fn a_blocks_own_fault_stands_over_a_cancel_that_cuts_the_retake() {
    let h = lane_run(
        "with unqueue(heavy) {\n  $ echo inside\n  fail(\"boom\")\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = GatedProbe::new(&lane, "echo inside");
    let ctx = h.ctx();
    let (signal, other) = std::thread::scope(|scope| {
        let run = scope.spawn(|| on_service_place(&h, &lane, &probe, &ctx));
        probe.reached(&ctx.stop);
        let other = lane.hold();
        probe.release();
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        ctx.stop.stop();
        (run.join().unwrap(), other)
    });
    assert_eq!(signal, h.fault("fail(", "boom"));
    drop(other);
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_drain_during_a_blocks_retake_waits_for_the_place_and_never_cancels_the_run() {
    // A drain leaves the run to finish: the retake waits until the lane frees, the block goes
    // on, and the token the run was given, which `on_stop` runs under after a drain, is
    // wound down and never cancelled.
    let h = lane_run(
        "$ echo before\nwith queue(heavy) {\n  with unqueue(heavy) {\n    $ echo inside\n  }\n  $ echo never\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = GatedProbe::new(&lane, "echo inside");
    let ctx = h.ctx();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| h.run_over(&probe, &ctx));
        probe.reached(&ctx.stop);
        let other = lane.hold();
        probe.release();
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        ctx.stop.wind_down();
        std::thread::sleep(crate::sync::STOP_POLL * 4);
        assert_eq!(lane.waiting(), 1, "a drain cut the retake");
        drop(other);
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    assert!(ctx.stop.is_stopped());
    assert!(
        !ctx.stop.is_cancelled(),
        "a drain cancelled the run's token"
    );
    assert_eq!(
        probe.probe.seen(),
        [
            ("echo before".to_owned(), 0),
            ("echo inside".to_owned(), 0),
            ("echo never".to_owned(), 1),
            ("echo after".to_owned(), 0),
        ]
    );
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

/// A tool proc that gives the service's place on `heavy` back while it runs, and an agent
/// that may call it.
const AWAY: &str = r#"
heavy :: queue { capacity 1 }

/// Runs away from the lane.
///
/// Returns what it did.
away :: proc() -> str {
  with unqueue(heavy) {
    $ echo away
  }
  "back"
}

caller :: agent(claude) { tools away }
"#;

/// A service's run on `heavy` whose agent calls a tool that gives the run's place back, and
/// whose retake waits on a lane the test holds. The call is cancelled by the CLI while it
/// waits when `cancel`; the agent ends while it waits either way. Neither may cut the retake:
/// the run goes on only once it holds the place again.
fn a_retake_in_a_tool_call_waits_for_the_place(cancel: bool) {
    let h = Harness::new(
        "match ask caller(\"go\") {\n  Ok(_) => $ echo done\n  Err(e) => fail(e.message)\n}",
        AWAY,
    );
    let lane = h.lane("heavy");
    let probe = GatedProbe::new(&lane, "echo away");
    let mut script = calling("away", &serde_json::json!({}));
    if cancel {
        script.extend(["#gate".to_owned(), cancelling(1)]);
    }
    let waiting = Arc::clone(&lane);
    let host = FakeToolHost::new(script).with_gate(move || waiting.waiting() == 1);
    let ends = Arc::new(AtomicBool::new(false));
    let worker = {
        let ends = Arc::clone(&ends);
        ToolCallingWorker::new(move |_| ends.load(Ordering::SeqCst), "ok")
    };
    let ctx = h.ctx();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            // The service's place, taken here as its runner takes it.
            let _place = lane
                .acquire("site", Place::default(), &StopToken::new())
                .expect("a free lane");
            let run_stop = ctx.stop.child();
            let held = HeldPlace::new(
                Arc::clone(&lane),
                "site",
                Place::default(),
                run_stop.clone(),
            );
            h.interp_of(&worker, &probe, &h.process)
                .with_tools(&host)
                .run(
                    &Harness::slot(h.service("site").on_trigger.as_ref()),
                    &ctx.with_lane_held(held).with_stop(run_stop),
                )
                .outcome
        });
        // The tool is in its block, with the place given back: the test takes it.
        probe.reached(&ctx.stop);
        let other = lane.hold();
        probe.release();
        settle_or_cut(&ctx.stop, || lane.waiting() == 1);
        if cancel {
            // The cancel stopped the call, which the retake is on the thread of.
            settle_or_cut(&ctx.stop, || !h.process.terminated_groups().is_empty());
        }
        std::thread::sleep(crate::sync::STOP_POLL * 3);
        assert_eq!(lane.waiting(), 1, "the retake gave up on the call's stop");
        assert!(!run.is_finished());
        // The agent ends: its calls are stopped, and the run still waits for its place.
        ends.store(true, Ordering::SeqCst);
        std::thread::sleep(crate::sync::STOP_POLL * 3);
        assert_eq!(lane.waiting(), 1, "the retake gave up when the agent ended");
        assert!(!run.is_finished(), "the run went on without its place");
        drop(other);
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    // The run's own step after the agent holds the place again.
    assert_eq!(
        probe.probe.seen(),
        [("echo away".to_owned(), 0), ("echo done".to_owned(), 1)]
    );
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn a_tool_calls_retake_outlives_the_calls_cancel() {
    a_retake_in_a_tool_call_waits_for_the_place(true);
}

#[test]
fn a_tool_calls_retake_outlives_the_agents_end() {
    a_retake_in_a_tool_call_waits_for_the_place(false);
}

#[test]
fn nested_unqueues_on_two_lanes_take_the_inner_lane_back_first() {
    // The blocks end innermost first, so the lane given back last is taken again first: the
    // test holds both lanes, frees `gpu`, and only then does the run queue on `heavy`.
    let h = Harness::new(
        "with queue(gpu) {\n  with unqueue(heavy) {\n    with unqueue(gpu) {\n      $ echo inside\n    }\n    $ echo middle\n  }\n  $ echo back\n}\n$ echo after",
        "heavy :: queue { capacity 1 }\ngpu :: queue { capacity 1 }\n",
    );
    let (heavy, gpu) = (h.lane("heavy"), h.lane("gpu"));
    let probe = GatedProbe::new(&heavy, "echo inside");
    let ctx = h.ctx();
    let signal = std::thread::scope(|scope| {
        let run = scope.spawn(|| on_service_place(&h, &heavy, &probe, &ctx));
        probe.reached(&ctx.stop);
        let (other_heavy, other_gpu) = (heavy.hold(), gpu.hold());
        probe.release();
        settle_or_cut(&ctx.stop, || gpu.waiting() == 1);
        assert_eq!(heavy.waiting(), 0, "the outer lane was asked for first");
        drop(other_gpu);
        settle_or_cut(&ctx.stop, || heavy.waiting() == 1);
        assert_eq!(gpu.held(), 1, "the inner lane is not held again");
        drop(other_heavy);
        run.join().unwrap()
    });
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        lane_events(&h),
        [
            "run_queued:site:gpu",
            "run_queue_entered:site",
            "run_queued:site:heavy",
            "run_queue_entered:site",
        ]
    );
    assert_eq!(
        probe.probe.seen(),
        [
            ("echo inside".to_owned(), 0),
            // The one place on `heavy` out is the test's, which it still holds.
            ("echo middle".to_owned(), 1),
            ("echo back".to_owned(), 1),
            ("echo after".to_owned(), 1),
        ]
    );
    assert_eq!((heavy.held(), gpu.held()), (0, 0));
}

#[test]
fn an_unqueue_of_a_lane_the_run_holds_no_place_on_fails_and_runs_nothing() {
    let h = lane_run("with unqueue(heavy) {\n  $ echo never\n}", 1);
    let probe = LaneProbe::new(h.lane("heavy"));
    assert_eq!(
        h.run_over(&probe, &h.ctx()),
        h.fault(
            "with unqueue(heavy)",
            "unqueue(heavy): the run holds no place on it"
        )
    );
    assert_eq!(probe.seen(), []);
}

#[test]
fn an_unqueue_in_a_branch_of_a_place_held_outside_fails_and_runs_nothing() {
    // The other branches still run on the place, so no branch may give it back.
    let h = lane_run(
        "with queue(heavy) {\n  parallel {\n    with unqueue(heavy) {\n      $ echo never\n    }\n    $ echo other\n  }\n}\n$ echo after",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    assert_eq!(
        h.run_over(&probe, &h.ctx()),
        h.fault(
            "with unqueue(heavy)",
            "unqueue(heavy): the other branches run on this place"
        )
    );
    assert!(
        !probe.seen().iter().any(|(cmd, _)| cmd == "echo never"),
        "{:?}",
        probe.seen()
    );
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

#[test]
fn an_unqueue_inside_a_branch_of_its_own_place_runs() {
    // A place taken inside the branch is the branch's own, so it can give it back.
    let h = lane_run(
        "parallel {\n  with queue(heavy) {\n    with unqueue(heavy) {\n      $ echo out\n    }\n    $ echo back\n  }\n}",
        1,
    );
    let lane = h.lane("heavy");
    let probe = LaneProbe::new(Arc::clone(&lane));
    assert_eq!(h.run_over(&probe, &h.ctx()), Signal::Proceed);
    assert_eq!(
        probe.seen(),
        [("echo out".to_owned(), 0), ("echo back".to_owned(), 1)]
    );
    assert_eq!((lane.held(), lane.waiting()), (0, 0));
}

// --- §16.3: a plugin's enums and structs, and its secrets ------------------------------

/// A per-call seam that writes each request it is sent to the calling context's captured
/// output, as a plugin child's stderr reaches it, and refuses it, quoting what it was sent:
/// the worst a plugin can do with a secret it is handed.
struct EchoingCalls;

impl PluginCalls for EchoingCalls {
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        let sent: Vec<String> = args.iter().map(|(_, value)| value.to_string()).collect();
        let request = format!("{install}.{action}({})", sent.join(", "));
        if let Some(capture) = &ctx.captured_output {
            capture.emit(LogStream::Stderr, &format!("request: {request}"));
        }
        Ok(ActionEnd {
            ok: false,
            error: format!("refused {request}"),
            made: Made::Value(None),
            duration: Duration::from_millis(40),
            secrets: Secrets::default(),
        })
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        Err(format!("{install}.{withable}: no scopes here"))
    }
}

/// A run of `site`'s `on_run` over `calls`, its children's output captured into one sink: how
/// it ended, every line it wrote, and every trace label, detail and error.
fn masked_run(h: &Harness, calls: &(dyn PluginCalls + Sync)) -> (Signal, String, Vec<String>) {
    let sink = crate::testutil::RecordingSink::shared();
    let mut ctx = h.ctx();
    ctx.captured_output = Some(crate::log::CapturedOutput {
        sink: Arc::clone(&sink) as Arc<dyn crate::log::LogSink>,
        prefix: Arc::from(&b"[site] "[..]),
        node: None,
    });
    let signal = h
        .interp(&h.commands)
        .with_plugin_calls(calls)
        .run(&Harness::slot(h.service("site").on_trigger.as_ref()), &ctx)
        .outcome;
    let labels = h
        .events()
        .into_iter()
        .filter_map(|ev| match ev {
            TraceEvent::Opened { node, .. } => Some(format!("{} {}", node.label, node.detail)),
            TraceEvent::Relabeled { label, .. } => Some(label),
            TraceEvent::Failed { error, .. } => Some(error),
            TraceEvent::Closed { .. } | TraceEvent::Said { .. } => None,
        })
        .collect();
    (signal, sink.text(), labels)
}

#[test]
fn a_value_assigned_to_a_secret_field_is_masked_from_then_on() {
    // A plugin struct's `secret` field (reference §13.3): its text is masked from the moment it
    // enters the field, whichever way it enters: a constant's literal, `=`, `=` of the field's
    // own text and more (the whole text it stores), a nested place, and a destructuring's
    // target. The command still gets
    // the real value; only what afkd shows is masked: the trace's labels and errors, the
    // plugin's own output and the fault the plugin's refusal ends the run with. A plain local
    // assigned a text is not a secret.
    let h = Harness::files(&[(
        "daemon.afk",
        r##"import "afkd"; import "std:int"; import "svc:manual"
import "@test/tracker"

WS :: tracker.Workspace{ api_key: "tok-first" }

pair :: proc() -> str, int {
  return "tok-fourth", 1
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    mut plain := "plain-before"
    plain = "plain-after 平文"
    $ echo #{plain}
    mut ws := WS
    $ echo #{ws.api_key}
    ws.api_key = "tok-second-秘密"
    $ echo #{ws.api_key}
    ws.api_key = "#{ws.api_key}-tail"
    $ echo #{ws.api_key}
    mut wss: list[tracker.Workspace] = [ ws ]
    wss[0].api_key = "tok-third"
    $ echo #{(wss[0] ?? ws).api_key}
    mut n := 0
    ws.api_key, n = pair()
    $ echo #{ws.api_key} n=#{int.to_str(n)}
    match tracker.me(ws) {
      Ok(_) => { }
      Err(e) => fail(e.message)
    }
  }
}
"##,
    )]);
    let (signal, lines, labels) = masked_run(&h, &EchoingCalls);
    let tokens = [
        "tok-first",
        "tok-second-秘密",
        "tok-second-秘密-tail",
        "tok-third",
        "tok-fourth",
    ];
    let Signal::Fault(reason) = &signal else {
        panic!("the refusal fails the run: {signal:?}");
    };
    for token in tokens {
        assert!(!reason.contains(token), "{token} in the fault: {reason}");
        assert!(!lines.contains(token), "{token} in a line:\n{lines}");
        for label in &labels {
            assert!(!label.contains(token), "{token} in a trace label: {label}");
        }
    }
    assert!(
        reason.ends_with("refused @test/tracker.me({ api_key: \"***\", base_url: \"https://tracker.example.com\", team: nil, watch: [ \"Urgent\" ] })"),
        "{reason}"
    );
    assert!(
        lines.contains("[site] request: @test/tracker.me({ api_key: \"***\""),
        "the plugin's own output is masked: {lines}"
    );
    assert!(
        labels
            .iter()
            .any(|text| text.ends_with("refused @test/tracker.me({ api_key: \"***\", base_url: \"https://tracker.example.com\", team: nil, watch: [ \"Urgent\" ] })")),
        "the fault is on the trace, masked: {labels:?}"
    );
    let echoes: Vec<&str> = labels
        .iter()
        .map(|label| label.trim_end())
        .filter(|label| label.starts_with("echo"))
        .collect();
    assert_eq!(
        echoes,
        [
            "echo 'plain-after 平文'",
            "echo '***'",
            "echo '***'",
            "echo '***'",
            "echo '***'",
            "echo '***' n='1'",
        ]
    );
    // The commands themselves got the real values.
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'plain-after 平文'",
            "echo 'tok-first'",
            "echo 'tok-second-秘密'",
            "echo 'tok-second-秘密-tail'",
            "echo 'tok-third'",
            "echo 'tok-fourth' n='1'",
        ]
    );
}

#[test]
fn a_struct_literal_registers_its_secret_and_a_plugin_returns_a_value_of_its_own_type() {
    // A secret written in a literal in code is masked from then on; an action that returns
    // one of the plugin's own types gives `Ok` of the value it answered with (reference §13.3).
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"; import "std:str"; import "svc:manual"
import "@test/tracker"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    ws := tracker.Workspace{ api_key: "lin_api_#{run.id}-秘密" }
    ranks := ok(tracker.ranks(ws)) ?? [ tracker.Priority.Low ]
    for p in ranks {
      $ echo #{str.from_enum(p)} via #{ws.api_key}
    }
  }
}
"#,
    )]);
    let answered = ValueCalls(Value::List(vec![
        Value::Str("Urgent".into()),
        Value::Str("High".into()),
    ]));
    let (signal, _, labels) = masked_run(&h, &answered);
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo 'Urgent' via 'lin_api_run1-秘密'",
            "echo 'High' via 'lin_api_run1-秘密'",
        ]
    );
    let echoes: Vec<&str> = labels
        .iter()
        .map(|label| label.trim_end())
        .filter(|label| label.starts_with("echo"))
        .collect();
    assert_eq!(echoes, ["echo 'Urgent' via '***'", "echo 'High' via '***'"]);
}

#[test]
fn a_plugin_struct_through_an_alias_holds_its_defaults_and_masks_its_secret() {
    // An alias of a plugin's struct builds it as the plugin's own name does (reference §2.14,
    // §13.3), in a constant and in code, declared at the top level, in another package or in
    // a block: every field the literal leaves out holds its default, the fields run in the
    // order written, and the secret it holds is masked.
    let h = Harness::files(&[
        (
            "daemon.afk",
            r#"import "afkd"; import "std:str"; import "svc:manual"
import "@test/tracker"
import "accounts"

Acct :: tracker.Workspace

HOME_WS :: Acct{ api_key: "tok-const-秘密" }

watched :: proc() -> list[tracker.Priority] {
  $ echo watch first
  return [ Low ]
}

keyed :: proc() -> str {
  $ echo key second
  return "tok-keyed"
}

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    both := tracker.Workspace{ watch: watched(), api_key: keyed() }
    ws := Acct{ watch: [ High ], api_key: "tok-alias" }
    $ echo #{ws.api_key} #{ws.base_url} #{str.from_enum(ws.watch[0] ?? tracker.Priority.Low)}
    $ echo #{HOME_WS.api_key} #{HOME_WS.base_url} #{str.from_enum(HOME_WS.watch[0] ?? tracker.Priority.Low)}
    if ws.base_url == HOME_WS.base_url && both.base_url == ws.base_url {
      $ echo same
    }
    far := accounts.Acct{ api_key: "tok-package" }
    $ echo #{far.api_key} #{str.from_enum(far.watch[0] ?? accounts.Prio.Low)} #{str.from_enum(accounts.Prio.Low)}
    Local :: tracker.Workspace
    near := Local{ api_key: "tok-local" }
    $ echo local #{near.api_key} #{near.base_url} #{str.from_enum(near.watch[0] ?? tracker.Priority.Low)}
  }
}
"#,
        ),
        (
            "accounts/accounts.afk",
            "import \"@test/tracker\"\n\nAcct :: tracker.Workspace\nPrio :: tracker.Priority\n",
        ),
    ]);
    let (signal, lines, labels) = masked_run(&h, &EchoingCalls);
    assert_eq!(signal, Signal::Proceed, "{lines}");
    assert_eq!(
        h.commands.seen(),
        [
            "echo watch first",
            "echo key second",
            "echo 'tok-alias' 'https://tracker.example.com' 'High'",
            "echo 'tok-const-秘密' 'https://tracker.example.com' 'Urgent'",
            "echo same",
            "echo 'tok-package' 'Urgent' 'Low'",
            "echo local 'tok-local' 'https://tracker.example.com' 'Urgent'",
        ]
    );
    let echoes: Vec<&str> = labels
        .iter()
        .map(|label| label.trim_end())
        .filter(|label| label.starts_with("echo"))
        .collect();
    assert_eq!(
        echoes,
        [
            "echo watch first",
            "echo key second",
            "echo '***' 'https://tracker.example.com' 'High'",
            "echo '***' 'https://tracker.example.com' 'Urgent'",
            "echo same",
            "echo '***' 'Urgent' 'Low'",
            "echo local '***' 'https://tracker.example.com' 'Urgent'",
        ]
    );
    assert!(!lines.contains("tok-"), "a secret in a line:\n{lines}");
}

#[test]
fn an_alias_of_a_plugin_enum_names_its_members() {
    // An alias of a plugin's enum names its members as the enum does (reference §2.14, §13.3),
    // in a constant and in code, each the member's name at run time.
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"; import "std:str"; import "svc:manual"
import "@test/tracker"

Prio :: tracker.Priority

FIRST :: Prio.High

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    now := Prio.Urgent
    if FIRST == tracker.Priority.High && now != FIRST {
      $ echo #{str.from_enum(now)} #{str.from_enum(FIRST)}
    }
  }
}
"#,
    )]);
    let (signal, lines, _) = masked_run(&h, &EchoingCalls);
    assert_eq!(signal, Signal::Proceed, "{lines}");
    assert_eq!(h.commands.seen(), ["echo 'Urgent' 'High'"]);
}

#[test]
fn a_secret_holding_quotes_and_a_backslash_is_masked_in_every_form_afkd_writes_it_in() {
    // A credential may hold `'`, `"` and `\`. afkd writes it shell-quoted into a `$` line,
    // each `'` as `'\''`, and in its source form, `"` and `\` escaped, into a plugin's
    // refusal of a struct it was sent: neither form shows any of it (reference §13.3).
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"; import "svc:manual"
import "@test/tracker"

site :: service(manual) {
  on_run proc(run: afkd.Run) {
    ws := tracker.Workspace{ api_key: "tok-it's-\"秘密\"-c:\\key" }
    $ echo using #{ws.api_key}
    match tracker.me(ws) {
      Ok(_) => { }
      Err(e) => fail(e.message)
    }
  }
}
"#,
    )]);
    let (signal, lines, labels) = masked_run(&h, &EchoingCalls);
    let Signal::Fault(reason) = &signal else {
        panic!("the refusal fails the run: {signal:?}");
    };
    // The command got the real text, quoted for the shell.
    assert_eq!(
        h.commands.seen(),
        [r#"echo using 'tok-it'\''s-"秘密"-c:\key'"#]
    );
    for part in ["tok-it", "秘密", "c:"] {
        assert!(!reason.contains(part), "{part} in the fault: {reason}");
        assert!(!lines.contains(part), "{part} in a line:\n{lines}");
        for label in &labels {
            assert!(!label.contains(part), "{part} in a trace label: {label}");
        }
    }
    assert!(
        labels
            .iter()
            .any(|label| label.trim_end() == "echo using '***'"),
        "{labels:?}"
    );
    assert!(
        reason.ends_with("refused @test/tracker.me({ api_key: \"***\", base_url: \"https://tracker.example.com\", team: nil, watch: [ \"Urgent\" ] })"),
        "{reason}"
    );
}

/// A per-call seam that answers every call ok with the value it holds, as a returning
/// action's adapter answers one that returns a value.
struct ValueCalls(Value);

impl PluginCalls for ValueCalls {
    fn call(
        &self,
        _install: &str,
        _action: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        Ok(ActionEnd {
            ok: true,
            error: String::new(),
            made: Made::Value(Some(self.0.clone())),
            duration: Duration::from_millis(40),
            secrets: Secrets::default(),
        })
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        Err(format!("{install}.{withable}: no scopes here"))
    }
}

#[test]
fn a_slot_is_passed_its_units_values_between_the_run_and_the_item() {
    // A plugin trigger's unit hands every slot of its kind its values (reference §11.9): after
    // the run and before the item, a secret among them masked; a hook run before the run is
    // passed them first.
    let h = Harness::files(&[(
        "daemon.afk",
        r#"import "afkd"
import "std:str"
import "@test/tracker"

site :: service(tracker) {
  team "ENG"
  on_claim proc(workspace, issue) {
    $ echo claim #{issue.title} on #{workspace.base_url} as #{workspace.api_key}
  }
  on_run proc(run, workspace, issue) {
    $ echo run #{run.id} #{issue.title} #{str.from_enum(issue.priority)} on #{workspace.base_url}
  }
}
"#,
    )]);
    let workspace = Value::Map(afkd_lang::Entries::from([
        ("api_key".to_owned(), Value::Str("lin_api_unit-秘密".into())),
        (
            "base_url".to_owned(),
            Value::Str("https://eu.tracker.example.com".into()),
        ),
        (
            "watch".to_owned(),
            Value::List(vec![Value::Str("Urgent".into())]),
        ),
    ]));
    let issue = Item {
        id: "ENG-421".into(),
        key: "tracker:ENG-421".into(),
        fields: BTreeMap::from([
            (
                "title".to_owned(),
                Some(Value::Str("Fix login — ログイン".into())),
            ),
            ("priority".to_owned(), Some(Value::Str("Urgent".into()))),
            ("state_type".to_owned(), None),
            ("weights".to_owned(), None),
        ]),
        plugin: "@test/tracker".into(),
        handle: "Issue".into(),
    };
    let mut ctx = h.ctx().with_payload(Payload::Item(issue));
    ctx.slot_values = vec![workspace];
    ctx.mask.add("lin_api_unit-秘密");
    assert_eq!(h.run_over(&h.commands, &ctx), Signal::Proceed);
    assert_eq!(h.run_hook("on_claim", &ctx), Signal::Proceed);
    assert_eq!(
        h.commands.seen(),
        [
            "echo run 'run1' 'Fix login — ログイン' 'Urgent' on 'https://eu.tracker.example.com'",
            "echo claim 'Fix login — ログイン' on 'https://eu.tracker.example.com' as 'lin_api_unit-秘密'",
        ]
    );
    let claimed: Vec<String> = h
        .opened()
        .into_iter()
        .map(|(.., label)| label)
        .filter(|label| label.starts_with("echo claim"))
        .collect();
    assert_eq!(
        claimed,
        ["echo claim 'Fix login — ログイン' on 'https://eu.tracker.example.com' as '***'"]
    );
}

// --- jails over the channel -------------------------------------------------------------

/// `site` running `body` bare, and `site` running it inside `jailed box { … }`, each with
/// `rest` beside it, and the jail `box` beside the second. Both begin with a local that
/// nothing reads and that opens no node, so a slot that is the jail alone, which belongs in the
/// service's own setting, does not fail the load.
#[track_caller]
fn bare_and_jailed(body: &str, rest: &str) -> [Harness; 2] {
    const LEAD: &str = "_ = true\n";
    let inside = body.lines().fold(String::new(), |mut out, line| {
        let _ = writeln!(out, "  {line}");
        out
    });
    [
        Harness::new(&format!("{LEAD}{body}"), rest),
        Harness::new(
            &format!("{LEAD}jailed box {{\n{inside}}}"),
            &format!("{rest}\nbox :: jail {{\n  network []\n}}\n"),
        ),
    ]
}

/// The status the node `id` closed with.
#[track_caller]
fn closed_status(h: &Harness, id: u64) -> NodeStatus {
    h.events()
        .into_iter()
        .find_map(|ev| match ev {
            TraceEvent::Closed {
                id: closed, status, ..
            } if closed == id => Some(status),
            _ => None,
        })
        .unwrap_or_else(|| panic!("node {id} never closed"))
}

#[test]
fn a_jailed_runs_lifecycle_calls_as_a_bare_one() {
    let [bare, jailed] = bare_and_jailed(
        "_ = afkd.start(\"builder\")\n_ = afkd.stop(\"builder\")\n_ = afkd.stop(self)\n$ echo after",
        "\nbuilder :: service(manual) {\n  on_run proc(run: afkd.Run) {\n    $ true\n  }\n}\n",
    );
    let mut runs = Vec::new();
    for h in [&bare, &jailed] {
        let (signal, sent) = run_controlled(h, "site");
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            lifecycle_names(&sent),
            ["start builder", "stop builder", "stop site"]
        );
        assert_eq!(h.commands.seen(), ["echo after"]);
        let scopes: Vec<ControlScope> = sent.iter().map(|request| request.scope).collect();
        let nodes: Vec<(String, NodeStatus)> = h
            .opened()
            .into_iter()
            .filter(|(_, _, kind, _)| *kind == NodeKind::Lifecycle)
            .map(|(id, _, _, label)| (label, closed_status(h, id)))
            .collect();
        assert_eq!(nodes.len(), 3, "{nodes:?}");
        // The self-stop is deferred until the code has ended, in the jail as out of it.
        assert_eq!(h.detail("afkd.stop(site)"), "deferred");
        runs.push((scopes, nodes));
    }
    assert_eq!(runs[0], runs[1]);
    let box_node = jailed.node("box").0;
    for (_, parent, kind, label) in jailed.opened() {
        if kind == NodeKind::Lifecycle {
            assert_eq!(parent, Some(box_node), "{label}");
        }
    }
}

#[test]
fn a_jailed_queue_block_holds_one_place_and_waits_under_the_sandbox() {
    let [bare, jailed] = bare_and_jailed(
        "with queue(heavy) {\n  $ inside\n}\n$ echo after",
        "heavy :: queue { capacity 1 }\n",
    );
    for h in [&bare, &jailed] {
        let lane = h.lane("heavy");
        let probe = LaneProbe::new(Arc::clone(&lane));
        let ctx = h.ctx();
        // Paused, the lane makes the block wait; restored, it lets it in.
        lane.set_capacity(0);
        let signal = std::thread::scope(|scope| {
            let run = scope.spawn(|| h.run_over(&probe, &ctx));
            settle_or_cut(&ctx.stop, || lane.waiting() == 1);
            lane.set_capacity(1);
            run.join().unwrap()
        });
        assert_eq!(signal, Signal::Proceed);
        assert_eq!(
            probe.seen(),
            [("inside".to_owned(), 1), ("echo after".to_owned(), 0)]
        );
        assert_eq!(lane.held(), 0);
    }
    let nodes = |h: &Harness| -> Vec<(Option<u64>, NodeKind, NodeStatus)> {
        h.opened()
            .into_iter()
            .filter(|(.., kind, _)| matches!(kind, NodeKind::QueueWait | NodeKind::Queue))
            .map(|(id, parent, kind, _)| (parent, kind, closed_status(h, id)))
            .collect()
    };
    assert_eq!(
        nodes(&bare),
        [
            (None, NodeKind::QueueWait, NodeStatus::Ok),
            (None, NodeKind::Queue, NodeStatus::Ok),
        ]
    );
    let box_node = Some(jailed.node("box").0);
    assert_eq!(
        nodes(&jailed),
        [
            (box_node, NodeKind::QueueWait, NodeStatus::Ok),
            (box_node, NodeKind::Queue, NodeStatus::Ok),
        ]
    );
}

/// What `h`'s run opened, as `(label path from the root, kind, closed status)` for each node,
/// every label as it stood once the run had relabelled it, sorted. With `root`, the node of
/// that label is left out and its label is taken off the front of every path under it.
#[track_caller]
fn tree_shape(h: &Harness, root: Option<&str>) -> Vec<(String, String, String)> {
    type Seen = (Option<u64>, NodeKind, String, Option<NodeStatus>);
    let mut nodes: BTreeMap<u64, Seen> = BTreeMap::new();
    for ev in h.events() {
        match ev {
            TraceEvent::Opened { node, .. } => {
                nodes.insert(node.id, (node.parent, node.kind, node.label, None));
            }
            TraceEvent::Relabeled { id, label } => {
                nodes.get_mut(&id).expect("a relabel of an open node").2 = label;
            }
            TraceEvent::Closed { id, status, .. } => {
                nodes.get_mut(&id).expect("a close of an open node").3 = Some(status);
            }
            _ => {}
        }
    }
    let path = |mut id: u64| {
        let mut labels = Vec::new();
        loop {
            let (parent, _, label, _) = &nodes[&id];
            labels.push(label.as_str());
            match parent {
                Some(parent) => id = *parent,
                None => break,
            }
        }
        labels.reverse();
        labels.join(" / ")
    };
    let mut shape: Vec<(String, String, String)> = nodes
        .iter()
        .filter_map(|(id, (_, kind, _, status))| {
            let path = path(*id);
            let path = match root {
                None => path,
                Some(root) if path == root => return None,
                Some(root) => path
                    .strip_prefix(&format!("{root} / "))
                    .unwrap_or_else(|| panic!("{path} is not under {root}"))
                    .to_owned(),
            };
            Some((path, format!("{kind:?}"), format!("{status:?}")))
        })
        .collect();
    shape.sort();
    shape
}

#[test]
fn a_jailed_body_keeps_the_bare_trace_tree_on_unique_ids() {
    let [bare, jailed] = bare_and_jailed(
        "$ echo ünï 日本\ngreet(\"Zoë ✓\")\nwith fs.temp_dir() {\n  $ echo drin — 中\n}\n_ = sh(\"false — 失敗\")\nparallel {\n  $ echo a\n  $ echo b\n}\njailed inner {\n  $ echo innen — 内\n}",
        "\ngreet :: proc(who: str) {\n  $ echo hallo #{who}\n}\n\ninner :: jail {\n  network []\n}\n",
    );
    for h in [&bare, &jailed] {
        h.fs.mkdir("/scratch/run1");
        h.commands.push_shell(exited(1));
        assert_eq!(h.run(), Signal::Proceed);
    }
    let shape = tree_shape(&bare, None);
    // The body made each kind of node the jail has to carry over.
    for kind in ["Cmd", "Workflow", "Sandbox", "Parallel", "Fs"] {
        assert!(
            shape.iter().any(|(_, k, _)| k == kind),
            "no {kind} node: {shape:#?}"
        );
    }
    assert!(
        shape
            .iter()
            .any(|(path, ..)| path.ends_with("fs.temp_dir() /scratch/run1/temp-1")),
        "the temp dir's node holds its directory: {shape:#?}"
    );
    assert_eq!(shape, tree_shape(&jailed, Some("box")));
    // Sorted, because the `parallel` branches finish in either order.
    let (mut bare_seen, mut jailed_seen) = (bare.commands.seen(), jailed.commands.seen());
    bare_seen.sort();
    jailed_seen.sort();
    assert_eq!(bare_seen, jailed_seen);

    // Every id the jailed run opens is its own, and each closes once.
    let ids: Vec<u64> = jailed.opened().into_iter().map(|(id, ..)| id).collect();
    assert_eq!(
        ids.iter().collect::<BTreeSet<_>>().len(),
        ids.len(),
        "{ids:?}"
    );
    let closed = jailed.closed_ids();
    for id in &ids {
        assert_eq!(closed.iter().filter(|c| *c == id).count(), 1, "node {id}");
    }
    assert_eq!(closed.len(), ids.len());
}

#[test]
fn branch_tokens_and_session_keys_stay_unique_across_a_jail() {
    // A key-less session and a `parallel` in the jail, and the same after it, draw from the
    // run's one pair of counters, however far the jail's own snapshot of them had got.
    let h = Harness::new(
        "jailed box {\n  one := claude.session(coder)\n  _ = ask one(\"in the jail — 中\")\n  parallel {\n    $ echo a\n    $ echo b\n  }\n}\ntwo := claude.session(coder)\n_ = ask two(\"after the jail\")\nparallel {\n  $ echo c\n  $ echo d\n}",
        &format!("{CODERS}\nbox :: jail {{\n  network []\n}}\n"),
    );
    for _ in 0..2 {
        h.worker.push(RunOutcome::finished());
    }
    let commands = GatedCommands::new(&Arc::default());
    assert_eq!(
        h.run_gated(&commands, &h.process, &h.ctx()),
        Signal::Proceed
    );
    let key = |n: usize| Some(format!("run1/session-{n}"));
    assert_eq!(session_keys(&h), [key(1), key(2)]);
    let tokens: Vec<String> = commands
        .seen()
        .into_iter()
        .map(|(_, token)| token)
        .collect();
    assert_eq!(tokens.len(), 4);
    assert_eq!(
        tokens.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(["run1+1", "run1+2", "run1+3", "run1+4"].map(String::from))
    );
}

#[test]
fn a_jails_spending_and_usage_fold_into_the_run() {
    let h = Harness::new(
        "_ = ask builder(\"before\")\njailed box {\n  _ = ask builder(\"inside\")\n  $ echo #{int.to_str(builder.turns)}\n}\n$ echo #{int.to_str(builder.turns)}",
        &format!("{AGENTS}\nbox :: jail {{\n  network []\n}}\n"),
    );
    h.worker.push(finished(Some(3), Some(0.25), "", None));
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
    // The jail read the turns of the send before it, and the run those of the send inside.
    assert_eq!(h.commands.seen(), ["echo '4'", "echo '4'"]);
    assert_eq!(
        (facts.cost, facts.turns, facts.tokens),
        (0.25, Some(4), Some(24_885))
    );
}

/// A jail host that counts the jails it runs, each on the in-process host.
#[derive(Default)]
struct CountingJails {
    runs: AtomicUsize,
}

impl JailHost for CountingJails {
    fn run(&self, jail: &Jail<'_, '_>) -> Jailed {
        self.runs.fetch_add(1, Ordering::SeqCst);
        InProcessJail.run(jail)
    }
}

#[test]
fn nested_jails_run_on_the_interpreters_own_host() {
    let h = Harness::new(
        "_ = true\njailed box {\n  $ echo a\n  jailed inner {\n    $ echo b\n  }\n}",
        "box :: jail {\n  network \"*:443\"\n}\n\ninner :: jail {\n  network []\n}\n",
    );
    let counting = CountingJails::default();
    let body = Harness::slot(h.service("site").on_trigger.as_ref());
    let signal = h
        .interp(&h.commands)
        .with_jails(&counting)
        .run(&body, &h.ctx())
        .outcome;
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(counting.runs.load(Ordering::SeqCst), 2);
    assert_eq!(h.commands.seen(), ["echo a", "echo b"]);
    let (outer, inner) = (h.policy("box"), h.policy("inner"));
    assert_eq!(
        h.commands.sandbox_stacks(),
        [vec![outer.clone()], vec![outer, inner]]
    );
}

/// The payload of the panic [`PanicsOnBoom`] raises.
#[derive(Debug, PartialEq)]
struct Boom(&'static str);

/// A command runner that panics at `boom`, and runs every other line as the mock does.
struct PanicsOnBoom(MockCommands);

impl CommandRunner for PanicsOnBoom {
    fn run(&self, cmd: &str, timeout: Option<Duration>, ctx: &RunContext) -> CommandOutcome {
        if cmd == "boom" {
            std::panic::panic_any(Boom("boom — 爆"));
        }
        self.0.run(cmd, timeout, ctx)
    }

    fn run_shell(&self, req: &ShellRequest, ctx: &RunContext) -> ShellOutcome {
        self.0.run_shell(req, ctx)
    }

    fn print(&self, stream: LogStream, text: &str, ctx: &RunContext) -> io::Result<()> {
        self.0.print(stream, text, ctx)
    }
}

#[test]
fn a_panic_in_a_jails_child_is_raised_in_the_run() {
    let h = Harness::new(
        "jailed box {\n  $ echo before\n  $ boom\n}\n$ echo never",
        "box :: jail {\n  network []\n}\n",
    );
    let commands = PanicsOnBoom(MockCommands::new());
    let ctx = h.ctx();
    let caught =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h.run_over(&commands, &ctx)));
    let payload = caught.expect_err("the jail's panic reached the run");
    assert_eq!(payload.downcast_ref::<Boom>(), Some(&Boom("boom — 爆")));
    assert_eq!(commands.0.seen(), ["echo before"]);
}

/// A worker whose kind runs in the daemon and whose run panics: sent from a jail, the task is
/// run on a request thread of the serve.
struct PanickingWorker;

impl Worker for PanickingWorker {
    fn run(&self, _: &WorkerTask) -> Result<RunOutcome, WorkerError> {
        panic!("the daemon's worker panicked — 崩");
    }

    fn runs_in_daemon(&self, _: &str) -> bool {
        true
    }
}

#[test]
fn a_panic_in_a_jails_request_is_raised_in_the_run() {
    let h = Harness::new(
        "_ = true\njailed box {\n  _ = ask builder(\"go — 行\")\n}",
        &format!("{AGENTS}\nbox :: jail {{\n  network []\n}}\n"),
    );
    let body = Harness::slot(h.service("site").on_trigger.as_ref());
    let ctx = h.ctx();
    // A serve that kept waiting for the jail would hang here instead of panicking.
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.interp_of(&PanickingWorker, &h.commands, &h.process)
            .run(&body, &ctx)
    }));
    assert!(caught.is_err(), "the run survived a panic in the serve");
}

// --- the built-in jail `unconfined` (reference §8.3) --------------------------------

/// `site` with `jail` as its `jail` setting, if any, running `slot` in its `on_run`, beside
/// the jail `box` and the agents.
fn built_in_jail_service(jail: Option<&str>, slot: &str) -> String {
    let setting = jail.map_or_else(String::new, |jail| format!("  jail {jail}\n"));
    let body: String = slot.lines().fold(String::new(), |mut out, line| {
        let _ = writeln!(out, "    {line}");
        out
    });
    format!(
        "import \"afkd\"; import \"svc:manual\"; import \"ai:claude\"; import \"ai:codex\"\n\nbox :: jail {{\n  network []\n}}\n\nsite :: service(manual) {{\n{setting}  on_run proc(run: afkd.Run) {{\n{body}  }}\n}}\n{AGENTS}"
    )
}

/// Runs `site`'s `on_run` of `h` confined as its service is, over a context holding a variable
/// only the daemon has, on a jail host that counts its runs: how it ended, and the jails it ran.
fn run_counting_jails(h: &Harness) -> (Signal, usize) {
    let site = h.service("site");
    let body = Harness::slot(site.on_trigger.as_ref()).confined(site.sandbox.as_deref());
    let mut ctx = h.bare_ctx();
    ctx.extra_env.insert(
        "AFKD_DAEMON_ONLY".to_owned(),
        "外 — daemon only ✓".to_owned(),
    );
    let counting = CountingJails::default();
    let signal = h
        .interp(&h.commands)
        .with_jails(&counting)
        .run(&body, &ctx)
        .outcome;
    (signal, counting.runs.load(Ordering::SeqCst))
}

/// The environments a run's one shell and one task were given.
#[derive(Debug, PartialEq)]
struct Environments {
    shell: BTreeMap<String, String>,
    task: BTreeMap<String, String>,
}

/// The environments `h`'s one shell and one task ran with.
#[track_caller]
fn environments(h: &Harness) -> Environments {
    let shells = h.commands.shells();
    let tasks = h.worker.tasks();
    assert_eq!((shells.len(), tasks.len()), (1, 1));
    Environments {
        shell: shells[0].extra_env.clone(),
        task: tasks[0].extra_env.clone(),
    }
}

/// The `Sandbox` nodes labelled `unconfined` in `h`'s trace, each with the labels of its `Cmd`
/// children.
fn unconfined_nodes(h: &Harness) -> Vec<Vec<String>> {
    let opened = h.opened();
    opened
        .iter()
        .filter(|(_, _, kind, label)| *kind == NodeKind::Sandbox && label == "unconfined")
        .map(|(id, ..)| {
            opened
                .iter()
                .filter(|(_, parent, kind, _)| *parent == Some(*id) && *kind == NodeKind::Cmd)
                .map(|(.., label)| label.clone())
                .collect()
        })
        .collect()
}

const IN_PLACE_SLOT: &str =
    "_ = ask builder(\"fix the ünï 日本 test\")\n$ echo 外\n_ = sh(\"pwd\")";

#[test]
fn a_service_in_the_built_in_jail_runs_in_place() {
    let jailed = Harness::files(&[(
        "daemon.afk",
        &built_in_jail_service(Some("unconfined"), IN_PLACE_SLOT),
    )]);
    assert_eq!(
        jailed.service("site").sandbox.as_deref(),
        Some("unconfined")
    );
    jailed.worker.push(RunOutcome::finished());
    let (signal, runs) = run_counting_jails(&jailed);
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(runs, 0, "no jail host ran it");
    assert_eq!(jailed.worker.tasks()[0].sandbox.0, [] as [SandboxPolicy; 0]);
    assert_eq!(jailed.commands.sandbox_stacks(), [vec![]]);
    assert_eq!(jailed.commands.seen(), ["echo 外"]);
    assert_eq!(
        unconfined_nodes(&jailed),
        [vec!["echo 外".to_owned(), "pwd".to_owned()]]
    );
    let (_, parent, kind) = jailed.node("unconfined");
    assert_eq!((parent, kind), (None, NodeKind::Sandbox));

    // The same slot in a `jailed unconfined` block, in a service with no jail, gives its
    // shell and its task the same environment: an agent call has no jail-free form to
    // compare with.
    let blocked = format!("jailed unconfined {{\n{IN_PLACE_SLOT}\n}}");
    let bare = Harness::files(&[("daemon.afk", &built_in_jail_service(None, &blocked))]);
    bare.worker.push(RunOutcome::finished());
    assert_eq!(run_counting_jails(&bare).0, Signal::Proceed);
    assert_eq!(environments(&jailed), environments(&bare));
    assert_eq!(
        environments(&jailed).shell.get("AFKD_DAEMON_ONLY"),
        Some(&"外 — daemon only ✓".to_owned())
    );
}

#[test]
fn a_jailed_unconfined_block_runs_in_place() {
    let slot = "jailed unconfined {\n  _ = ask builder(\"fix the ünï 日本 test\")\n  $ echo 外\n  _ = sh(\"pwd\")\n}\nr := jailed unconfined {\n  $ make\n  \"レポート ✓\"\n}\n$ echo #{r}";
    let h = Harness::files(&[("daemon.afk", &built_in_jail_service(None, slot))]);
    h.worker.push(RunOutcome::finished());
    let (signal, runs) = run_counting_jails(&h);
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(runs, 0, "no jail host ran it");
    assert_eq!(h.worker.tasks()[0].sandbox.0, [] as [SandboxPolicy; 0]);
    assert_eq!(h.commands.sandbox_stacks(), [vec![], vec![], vec![]]);
    // The value of the block reached the line after it.
    assert_eq!(h.commands.seen(), ["echo 外", "make", "echo 'レポート ✓'"]);
    assert_eq!(
        unconfined_nodes(&h),
        [
            vec!["echo 外".to_owned(), "pwd".to_owned()],
            vec!["make".to_owned()]
        ]
    );

    // The block gives what the built-in jail as the service's own gives: no jail-free form
    // of an agent call remains to compare with.
    let bare = Harness::files(&[(
        "daemon.afk",
        &built_in_jail_service(Some("unconfined"), IN_PLACE_SLOT),
    )]);
    bare.worker.push(RunOutcome::finished());
    assert_eq!(run_counting_jails(&bare).0, Signal::Proceed);
    assert_eq!(environments(&h), environments(&bare));
}

#[test]
fn a_jailed_unconfined_inside_a_jail_keeps_the_jail() {
    let slot = "$ echo before\njailed box {\n  jailed unconfined {\n    _ = ask builder(\"fix the ünï 日本 test\")\n    $ echo b\n  }\n}";
    let h = Harness::files(&[("daemon.afk", &built_in_jail_service(None, slot))]);
    h.worker.push(RunOutcome::finished());
    let (signal, runs) = run_counting_jails(&h);
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(runs, 1, "box ran it, unconfined added no jail");
    let boxed = h.policy("box");
    assert_eq!(h.worker.tasks()[0].sandbox.0, std::slice::from_ref(&boxed));
    assert_eq!(h.commands.sandbox_stacks(), [vec![], vec![boxed]]);
    assert_eq!(h.commands.seen(), ["echo before", "echo b"]);
}

#[test]
fn a_jailed_unconfined_in_a_jailed_service_keeps_its_jail() {
    let slot = "jailed unconfined {\n  _ = ask builder(\"fix the ünï 日本 test\")\n  $ echo b\n}";
    let h = Harness::files(&[("daemon.afk", &built_in_jail_service(Some("box"), slot))]);
    assert_eq!(h.service("site").sandbox.as_deref(), Some("box"));
    h.worker.push(RunOutcome::finished());
    let (signal, runs) = run_counting_jails(&h);
    assert_eq!(signal, Signal::Proceed);
    assert_eq!(runs, 1, "the service's jail ran it, unconfined added none");
    let boxed = h.policy("box");
    assert_eq!(h.worker.tasks()[0].sandbox.0, std::slice::from_ref(&boxed));
    assert_eq!(h.commands.sandbox_stacks(), [vec![boxed]]);
}

/// A proc that sends `builder` and reads the answer, for a slot to reach only through a value.
const CONSULT: &str = "\nconsult :: proc(p: str) {\n  match ask builder(p) {\n    Ok(_) => $ echo ran\n    Err(e) => fail(e.message)\n  }\n}\n";

/// A program whose `site` runs `slot` with `jail`, beside [`CONSULT`].
fn consulting_service(jail: Option<&str>, slot: &str) -> String {
    format!("{}{CONSULT}", built_in_jail_service(jail, slot))
}

#[test]
fn an_agent_reached_only_through_a_proc_value_needs_a_jail_at_run_time() {
    let call = "f := consult\nf(\"fix the ünï 日本 test\")";

    // No jail in force: load accepts it, the run does not start the agent.
    let bare = Harness::files(&[("daemon.afk", &consulting_service(None, call))]);
    assert_eq!(bare.service("site").sandbox, None);
    let why = "an agent runs unconfined only when the config says so (hint: `jail unconfined`, or `jailed …` around the call)";
    let (signal, runs) = run_counting_jails(&bare);
    assert_eq!(signal, bare.fault("fail(e.message)", why));
    assert_eq!(runs, 0);
    assert!(bare.worker.tasks().is_empty(), "the agent never ran");
    assert_eq!(bare.commands.seen(), [] as [String; 0]);
    let (status, ..) = bare.closed("builder");
    assert_eq!(status, NodeStatus::Failed);
    let (agent, ..) = bare.node("builder");
    assert!(
        failures_of(&bare).contains(&(Some(agent), why.to_owned())),
        "{:?}",
        failures_of(&bare)
    );

    // The same call under `jailed unconfined`, and in a service with `jail unconfined`, runs.
    let wrapped = format!("jailed unconfined {{\n{call}\n}}");
    for (jail, slot) in [(None, wrapped.as_str()), (Some("unconfined"), call)] {
        let h = Harness::files(&[("daemon.afk", &consulting_service(jail, slot))]);
        h.worker.push(RunOutcome::finished());
        assert_eq!(run_counting_jails(&h).0, Signal::Proceed, "{jail:?}");
        let tasks = h.worker.tasks();
        assert_eq!(tasks.len(), 1, "{jail:?}");
        assert_eq!(tasks[0].sandbox.0, [] as [SandboxPolicy; 0], "{jail:?}");
        assert_eq!(h.commands.seen(), ["echo ran"], "{jail:?}");
    }
}
