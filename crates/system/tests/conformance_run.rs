//! The conformance suite's `run` cases (`crates/lang/tests/conformance/`, whose format
//! `crates/lang/tests/conformance.rs` documents): each validated as the lang crate's
//! runner validates a case, then the `on_run` of its one `service(manual)` run once with
//! the real evaluator, the real `/bin/sh` and the real disk, in an empty temporary
//! directory and with no daemon, its stdout and a failure's reason compared with the
//! golden `<name>.out` beside it. `AFKD_BLESS=1` writes the goldens instead.
//!
//! No plugin runs: [`StandInCalls`] answers a case's plugin actions, making the handle an
//! action's arguments spell, so a case can hold handles (`@test/items`). Each field crosses
//! as the JSON a plugin would send and is typed back as the plugin host types it
//! ([`afkd_lang::schema::wire`]), so `nil` is `null`, a time is its unix milliseconds, and
//! `null` for a field that is not optional is malformed.
//!
//! The runner lives here, not beside the lang crate's, because this is where the
//! evaluator ([`afkd_engine`], which depends on the language) and the real shell are both
//! reachable; the case reader and verdict are the lang crate's own, shared by path.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use afkd_engine::action::{ActionEnd, Made, NoPluginCalls, PluginCalls, PluginScope};
use afkd_engine::context::{RunContext, RunToken};
use afkd_engine::eval::{Interpreter, RUN_STACK};
use afkd_engine::log::{LogSink, LogStream};
use afkd_engine::payload::Item;
use afkd_engine::queue::QueueRegistry;
use afkd_engine::sandbox::SandboxPolicy;
use afkd_engine::signal::Signal;
use afkd_engine::skills::SkillPrep;
use afkd_engine::step::Body;
use afkd_engine::sync::StopToken;
use afkd_engine::testutil::{MockWorktrees, RecordingWorker};
use afkd_engine::wallclock::{ClockZone, UnixClock};
use afkd_lang::fence::{build_tree, Plugins, StandIn, DOC_HOME, ENTRY_FILE};
use afkd_lang::ir;
use afkd_lang::manifest;
use afkd_lang::schema::wire::{read_json, to_json, typed_fields, FieldFault};
use afkd_lang::schema::{ParamSchema, ParamType, PluginSchema, Secrets, ValueType};
use afkd_lang::types::Type;
use afkd_lang::{Config, Value};

use afkd_system::clock::SystemClock;
use afkd_system::command::ShellCommandRunner;
use afkd_system::fs::RealFileSystem;
use afkd_system::host::SystemHost;
use afkd_system::http::UreqHttp;
use afkd_system::prefix::LinePrefix;
use afkd_system::random::SystemRandom;
use afkd_system::subprocess::ChildProcessGroups;
use afkd_system::wallclock::{FixedZoneClock, SystemWallClock};

use cases::{Case, Kind, ROOT, SHOWN_ROOT};

#[path = "../../lang/tests/conformance_cases.rs"]
mod cases;

/// The run token a case runs under.
const RUN_TOKEN: &str = "run1";

/// The stdout of a run's commands, in the order they wrote it: each streamed line with
/// its `[source] ` tag taken off, stderr dropped. A case's `// stop:` line winds the run's
/// stop down once a command writes that line, as `afk stop` drains a run.
struct Stdout {
    written: Mutex<Vec<u8>>,
    /// The line, without its newline, and the stop it winds down.
    stop: Option<(String, StopToken)>,
}

impl Stdout {
    /// A sink that winds `stop` down at the line `stop` names, if it does.
    fn new(stop: Option<(String, StopToken)>) -> Self {
        Self {
            written: Mutex::default(),
            stop,
        }
    }
}

impl LogSink for Stdout {
    fn write_line(&self, stream: LogStream, line: &[u8]) {
        if !matches!(stream, LogStream::Stdout) {
            return;
        }
        // The tag is `[<first word>] `, and a first word holds no space, so the first
        // `] ` ends it, whatever the word is (`[[] ` for a `[ … ]` test).
        let chunk = line
            .windows(2)
            .position(|pair| pair == b"] ")
            .map_or(line, |at| &line[at + 2..]);
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(chunk);
        if let Some((line, stop)) = &self.stop {
            if chunk.strip_suffix(b"\n").unwrap_or(chunk) == line.as_bytes() {
                stop.wind_down();
            }
        }
    }
}

/// Where the runner's own output lines go: nowhere.
struct Discard;

impl LogSink for Discard {
    fn write_line(&self, _: LogStream, _: &[u8]) {}
}

/// The plugins a run case calls, standing in for each one's child: an action that returns a
/// handle and is passed an `id` and a `key` ends ok, making the handle its arguments
/// spell, those two and each field its handle type declares from the argument of that
/// name, a field none spells left unsent, a struct's fields and a list's items written at
/// every depth. An action that returns a value and is passed a `value` ends ok with that
/// argument written as JSON by its parameter's type and read back as the type it returns.
/// A field or value that does not type as declared, such as `null` for a `str`, ends the
/// call not ok, as a malformed reply does. Every other call faults as [`NoPluginCalls`]
/// does, so no case passes over a call that nothing answered.
struct StandInCalls {
    /// Each plugin a case sees, by install name.
    schemas: BTreeMap<String, PluginSchema>,
}

impl StandInCalls {
    /// The stand-in for `plugins`, every one a case sees.
    fn new(plugins: &[StandIn]) -> Result<Self, String> {
        let schemas = plugins
            .iter()
            .map(|plugin| {
                manifest::read(&plugin.manifest, &plugin.install, plugin.shape)
                    .map(|read| (plugin.install.clone(), read.schema))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { schemas })
    }

    /// What a call of `action` of plugin `install` made of `args`, with why it did not when
    /// it did not (an empty reason when it did): `None` when the action names no `returns`
    /// the stand-in answers, or its arguments spell what it answers from.
    fn made(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Option<(Made, String)> {
        let schema = self.schemas.get(install)?;
        let call = schema.actions.get(action)?;
        // A positional argument is the parameter declared at its place, as a call passes
        // them before any named one.
        let mut params = call.params.iter();
        let mut spelled = BTreeMap::new();
        for (named, value) in args {
            let param = match named {
                Some(param) => param,
                None => params.next()?.name.clone(),
            };
            spelled.insert(param, value);
        }
        match &call.returns {
            Some(ParamType::Handle(Type::Handle { name, .. })) => {
                Self::handle(schema, install, name, action, &spelled)
            }
            Some(ParamType::Value(returns)) => {
                Self::value(call.params.as_slice(), returns, action, &spelled)
            }
            _ => None,
        }
    }

    /// The value a call of `action` answers: its `value` argument written as JSON by the
    /// parameter's type and read back as the type `returns` declares, as a plugin that
    /// echoes it would answer and the plugin host would type it; or why it does not type.
    /// `None` when no `value` is passed.
    fn value(
        params: &[ParamSchema],
        returns: &ValueType,
        action: &str,
        spelled: &BTreeMap<String, Value>,
    ) -> Option<(Made, String)> {
        let value = spelled.get("value")?;
        let param = params.iter().find(|param| param.name == "value")?;
        let ParamType::Value(ty) = &param.ty else {
            return None;
        };
        let json = to_json(value, ty)?;
        Some(match read_json(&json, returns) {
            Ok(typed) => (Made::Value(Some(typed)), String::new()),
            Err(fault) => (
                Made::Value(None),
                format!(
                    "it answered `{action}` with a `value` whose `{}` is not {}",
                    fault.rooted("value"),
                    returns.checked()
                ),
            ),
        })
    }

    /// The handle `spelled` make for a call of `action`, or why the fields they spell do
    /// not type as the handle's: `None` when its arguments spell no `id` or `key`.
    fn handle(
        schema: &PluginSchema,
        install: &str,
        name: &str,
        action: &str,
        spelled: &BTreeMap<String, Value>,
    ) -> Option<(Made, String)> {
        let call = schema.actions.get(action)?;
        let text = |param: &str| match spelled.get(param) {
            Some(Value::Str(text)) => Some(text.clone()),
            _ => None,
        };
        let (id, key) = (text("id")?, text("key")?);
        let declared = &schema.handles.get(name)?.fields;
        // Write each field an argument spells as the plugin would, by its parameter's type,
        // a struct's fields and a list's items at every depth.
        let mut sent = serde_json::Map::new();
        for param in &call.params {
            let (Some(value), ParamType::Value(ty)) = (spelled.get(&param.name), &param.ty) else {
                continue;
            };
            if declared.contains_key(&param.name) {
                sent.insert(param.name.clone(), to_json(value, ty)?);
            }
        }
        let mut typed = match typed_fields(&sent, declared) {
            Ok(typed) => typed,
            Err(FieldFault::Mistyped {
                name: field,
                json,
                ty,
                fault,
            }) => {
                // A value that holds no struct is quoted, as the plugin host words it; one
                // that does is named by its path, since it may hold a secret.
                let clause = if ty.names_struct() {
                    format!(
                        "`{}` is not {}",
                        fault.rooted(field),
                        fault
                            .expected
                            .as_ref()
                            .map_or_else(|| ty.checked(), |expected| expected.checked())
                    )
                } else {
                    format!(
                        "field `{field}` is {json}, and its manifest declares it {}",
                        ty.checked()
                    )
                };
                return Some((
                    Made::Handle(None),
                    format!("it answered `{action}` with a handle whose {clause}"),
                ));
            }
            Err(FieldFault::Undeclared(field)) => {
                unreachable!("only a declared field `{field}` is sent")
            }
        };
        Some((
            Made::Handle(Some(Item {
                id,
                key,
                fields: declared
                    .keys()
                    .map(|field| (field.clone(), typed.remove(field)))
                    .collect(),
                plugin: install.to_owned(),
                handle: name.to_owned(),
            })),
            String::new(),
        ))
    }
}

impl PluginCalls for StandInCalls {
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        let Some((made, error)) = self.made(install, action, args) else {
            return NoPluginCalls.call(install, action, Vec::new(), ctx);
        };
        Ok(ActionEnd {
            ok: error.is_empty(),
            error,
            made,
            duration: Duration::ZERO,
            secrets: Secrets::default(),
        })
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        NoPluginCalls.enter(install, withable, args, ctx)
    }
}

/// What a case sees: `shared` with its `own` installed, and the stand-in for their
/// actions, or why one of them does not read.
fn installed(shared: &[StandIn], own: &[StandIn]) -> Result<(Plugins, StandInCalls), String> {
    let plugins = cases::installed(shared, own)?;
    Ok((plugins, StandInCalls::new(&cases::merged(shared, own))?))
}

/// What `case` printed, `plugins` installed and their actions answered by `calls`, then
/// its `fail:` line if the run failed, or every way it could not run, each as
/// `path:line: problem`.
fn outcome(case: &Case, plugins: &Plugins, calls: &StandInCalls) -> Result<Vec<u8>, Vec<String>> {
    let env = |name: &str| (name == "HOME").then(|| DOC_HOME.to_owned());
    // The one clock the load and the run read: the case's `// zone:` rule, else the
    // machine's zone, as the daemon's.
    let fixed = case
        .zone
        .as_deref()
        .map(FixedZoneClock::posix)
        .transpose()
        .map_err(|err| vec![format!("{}: its zone line: {err}", case.shown)])?;
    let clock: &(dyn UnixClock + Sync) = match &fixed {
        Some(fixed) => fixed,
        None => &SystemWallClock,
    };
    let (found, built) = build_tree(&case.files, plugins, &env, Some(&ClockZone(clock)));
    let failures = cases::verdict(case, &found);
    if !failures.is_empty() {
        return Err(failures);
    }
    // No error was found, every one being a miss, so the tree built.
    let program = built.expect("a tree with no error builds");
    let service = runnable(case, &program)?;
    let config = afkd_lang::lower(&program).map_err(|errors| {
        errors
            .iter()
            .map(|error| format!("{}: does not lower: {error}", case.shown))
            .collect::<Vec<_>>()
    })?;
    run(case, &config, &service, calls, clock)
}

/// The identity of the one `service(manual)` `program` declares, or why `case` cannot run:
/// it declares an agent, no service, more than one, or one of another kind.
fn runnable(case: &Case, program: &ir::Program) -> Result<String, Vec<String>> {
    let at = |origin: &ir::Origin| {
        format!(
            "{}:{}",
            case.shown_path(&origin.file.to_string_lossy()),
            origin.line
        )
    };
    let mut problems: Vec<String> = program
        .agents
        .iter()
        .map(|agent| {
            format!(
                "{}: agents do not run in run cases, so make it a check case",
                at(&agent.origin)
            )
        })
        .collect();
    let services = &program.services;
    match services.as_slice() {
        [] => problems.push(format!(
            "{}:1: a run case declares one service(manual), and this one none",
            case.shown_path(ENTRY_FILE)
        )),
        [service] => {
            if service.kind != ir::Kind::Builtin("manual".into()) {
                problems.push(format!(
                    "{}: a run case's service is a service(manual)",
                    at(&service.origin)
                ));
            }
        }
        [_, rest @ ..] => problems.extend(rest.iter().map(|service| {
            format!(
                "{}: a run case declares one service(manual), and this is another",
                at(&service.origin)
            )
        })),
    }
    if problems.is_empty() {
        Ok(services[0].origin.identity.clone())
    } else {
        Err(problems)
    }
}

/// Runs the `on_run` of `config`'s service `name` once, in an empty working dir with an
/// empty scratch dir beside it, over the real shell, disk and clocks, monotonic and wall,
/// its plugin actions answered by `calls`. The wall clock is `unix`, the one the case loaded
/// under.
fn run(
    case: &Case,
    config: &Config,
    name: &str,
    calls: &StandInCalls,
    unix: &(dyn UnixClock + Sync),
) -> Result<Vec<u8>, Vec<String>> {
    let service = config
        .services
        .iter()
        .find(|service| service.name == name)
        .ok_or_else(|| vec![format!("{}: lowered no service {name}", case.shown)])?;
    let dir = tempfile::tempdir().expect("a temp dir");
    let (work, scratch) = (dir.path().join("work"), dir.path().join("scratch"));
    for made in [&work, &scratch] {
        std::fs::create_dir(made).expect("the run's dirs");
    }
    // The run's stop, wound down when a command writes the case's `// stop:` line.
    let token = StopToken::new();
    let stop = case.stop.clone().map(|line| (line, token.clone()));
    let stdout = Arc::new(Stdout::new(stop));
    let groups = ChildProcessGroups::new();
    let commands = ShellCommandRunner::new(Arc::clone(&groups), LinePrefix::empty())
        .with_sink(Arc::new(Discard))
        .with_output_sink(Arc::clone(&stdout) as Arc<dyn LogSink>);
    let sandboxes: Vec<(String, SandboxPolicy)> = config
        .sandboxes
        .iter()
        .map(|s| (s.name.clone(), SandboxPolicy::new(s.policy.clone())))
        .collect();
    // No agent is declared, so the worker is never reached; nor is a worktree cut, so
    // one asked for fails the run.
    let (worker, worktrees) = (RecordingWorker::new(), MockWorktrees::failing());
    let fs = RealFileSystem;
    let clock = SystemClock;
    let host = SystemHost;
    let random = SystemRandom;
    // No proxy, so a case's request to a loopback server is never sent to one.
    let http = UreqHttp::new(None);
    let skill_prep = SkillPrep::default();
    // The case's lanes at their declared capacities, as the daemon applies them at boot.
    let lanes = QueueRegistry::new();
    lanes.apply_capacity(&config.queues);
    let interp = Interpreter::new(
        &worker,
        &commands,
        &fs,
        &worktrees,
        &config.workflows,
        &config.agents,
        groups.as_ref(),
        &clock,
        unix,
        &host,
        &random,
        &http,
        &sandboxes,
        &skill_prep,
    )
    .with_queues(&config.queues)
    .with_lanes(&lanes)
    .with_plugin_calls(calls);
    let ctx = RunContext::new(&work, &scratch, RunToken::new(RUN_TOKEN))
        .with_service(name)
        .with_stop(token.clone());
    // On a stack of its own, as the daemon runs a service's code, so a case may nest every
    // call the evaluator allows.
    let body = Body::new(service.on_trigger.clone());
    let signal = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(RUN_STACK)
            .spawn_scoped(scope, || interp.run(&body, &ctx).outcome)
            .expect("the run's thread starts")
            .join()
            .expect("the run does not panic")
    });
    let mut out = std::mem::take(
        &mut *stdout
            .written
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
    );
    match signal {
        Signal::Proceed => {}
        Signal::Fault(reason) => {
            if !out.is_empty() && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(format!("fail: {reason}\n").as_bytes());
        }
        other @ Signal::Break => {
            return Err(vec![format!(
                "{}: the run ended in {other:?}, which no run case can",
                case.shown
            )])
        }
    }
    Ok(out)
}

/// Compares `actual` with the golden at `golden`, or under `bless` writes it there.
fn settle(golden: &Path, actual: &[u8], bless: bool) -> Result<(), String> {
    if bless {
        return std::fs::write(golden, actual)
            .map_err(|err| format!("{}: {err}", golden.display()));
    }
    let shown = shown(golden);
    let Ok(expected) = std::fs::read(golden) else {
        return Err(format!(
            "{shown}: no golden; run with AFKD_BLESS=1 to write it"
        ));
    };
    if expected == actual {
        Ok(())
    } else {
        Err(format!(
            "{shown}: the output differs from the golden (- golden, + run):\n{}",
            diff(
                &String::from_utf8_lossy(&expected),
                &String::from_utf8_lossy(actual)
            )
        ))
    }
}

/// `golden` as a failure shows it, under [`SHOWN_ROOT`] when it is a case's.
fn shown(golden: &Path) -> String {
    match golden.strip_prefix(ROOT) {
        Ok(relative) => format!("{SHOWN_ROOT}/{}", relative.display()),
        Err(_) => golden.display().to_string(),
    }
}

/// The lines that differ between `expected` and `actual`, `-` for the golden's and `+`
/// for the run's, with two lines of context: a longest common subsequence over lines. A
/// line's missing last line break shows as `\ no line break`.
fn diff(expected: &str, actual: &str) -> String {
    const CONTEXT: usize = 2;
    const SHOWN_LINES: usize = 40;
    let lines = |text: &str| -> Vec<String> {
        text.split_inclusive('\n')
            .map(|line| match line.strip_suffix('\n') {
                Some(line) => line.to_owned(),
                None => format!("{line}\n\\ no line break"),
            })
            .collect()
    };
    let (old, new) = (lines(expected), lines(actual));
    // `common[i][j]`: the longest common subsequence of `old[i..]` and `new[j..]`.
    let mut common = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let mut script: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            script.push((' ', &old[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < old.len() && (j == new.len() || common[i + 1][j] >= common[i][j + 1]) {
            script.push(('-', &old[i]));
            i += 1;
        } else {
            script.push(('+', &new[j]));
            j += 1;
        }
    }
    let near = |at: usize| {
        script[at.saturating_sub(CONTEXT)..script.len().min(at + CONTEXT + 1)]
            .iter()
            .any(|(mark, _)| *mark != ' ')
    };
    let shown: Vec<String> = (0..script.len())
        .filter(|&at| near(at))
        .map(|at| format!("{} {}", script[at].0, script[at].1))
        .collect();
    let mut out = shown
        .iter()
        .take(SHOWN_LINES)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if shown.len() > SHOWN_LINES {
        let _ = write!(out, "\n… {} more", shown.len() - SHOWN_LINES);
    }
    out
}

/// Every way the run cases under `root` ([`ROOT`] but in this runner's own tests) miss,
/// run with the shared plugins, and how many ran.
fn run_all(root: &Path, bless: bool) -> (Vec<String>, usize) {
    let shared = cases::shared();
    let mut failures = Vec::new();
    let mut ran = 0;
    for case in cases::cases(root) {
        let case = match case {
            Ok(case) if case.kind == Kind::Run => case,
            Ok(_) => continue,
            Err(problem) => {
                failures.push(problem);
                continue;
            }
        };
        ran += 1;
        let (plugins, calls) = match installed(&shared, &case.plugins) {
            Ok(seen) => seen,
            Err(problem) => {
                failures.push(format!("{}: {problem}", case.shown));
                continue;
            }
        };
        // A skipped case's golden is the spec's, never the run's: it is not blessed.
        let misses = match outcome(&case, &plugins, &calls) {
            Ok(actual) => settle(&case.golden(), &actual, bless && case.skip.is_none())
                .err()
                .into_iter()
                .collect(),
            Err(problems) => problems,
        };
        failures.extend(cases::skipped(&case, misses));
    }
    (failures, ran)
}

#[test]
fn run_cases() {
    let bless = std::env::var_os("AFKD_BLESS").is_some_and(|value| value == "1");
    let (failures, ran) = run_all(Path::new(ROOT), bless);
    assert!(ran > 0, "no run case under {SHOWN_ROOT}");
    assert!(
        failures.is_empty(),
        "{} failure(s) in {ran} run case(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The in-memory run case `text`, shown as `tests/conformance/t/x.afk`.
fn case_of(text: &str) -> Case {
    let shown = "tests/conformance/t/x.afk";
    let header = cases::header(shown, text).unwrap_or_else(|problem| panic!("{problem}"));
    Case::new(
        Path::new(ROOT).join("t/x.afk"),
        shown.to_owned(),
        vec![(ENTRY_FILE.to_owned(), text.to_owned())],
        header,
        Vec::new(),
    )
}

/// What the in-memory run case `text` printed, or every way it could not run.
fn outcome_of(text: &str) -> Result<String, Vec<String>> {
    let (plugins, calls) = installed(&cases::shared(), &[]).unwrap_or_else(|err| panic!("{err}"));
    outcome(&case_of(text), &plugins, &calls).map(|out| String::from_utf8(out).expect("UTF-8"))
}

/// `daemon.afk` with service `site` running `body`, then `rest`.
fn site(body: &str, rest: &str) -> String {
    let body: String = body.lines().fold(String::new(), |mut out, line| {
        let _ = writeln!(out, "    {line}");
        out
    });
    format!(
        "// case: run\nimport \"afkd\"; import \"svc:manual\"\n\nsite :: service(manual) {{\n  \
         on_run proc(_run: afkd.Run) {{\n{body}  }}\n}}\n{rest}"
    )
}

#[test]
fn stdout_is_kept_and_stderr_and_tags_are_dropped() {
    // Unicode, a line written in pieces, a last chunk with no line break, stderr between
    // them, and a command whose first word is `[`, tagged `[[] `.
    let out = outcome_of(&site(
        r#"$ printf 'Zoë 日本 🦀\n'
$ printf 'one ' ; printf 'line\n' ; echo 'to stderr ✗' >&2
$ [ 1 = 1 ] && echo "bracket ] ok"
_ = sh("printf 'no break'")
fail("after the last line")"#,
        "",
    ));
    assert_eq!(
        out,
        Ok("Zoë 日本 🦀\none line\nbracket ] ok\nno break\n\
            fail: daemon.afk:10: after the last line\n"
            .to_owned())
    );
    // A run that ends well prints its stdout alone, even none.
    assert_eq!(outcome_of(&site("$ true", "")), Ok(String::new()));
}

#[test]
fn a_stop_line_winds_the_runs_stop_down_once_a_command_writes_it() {
    // Read before the line and after it, as `afk stop` drains a run in flight.
    let text = site(
        "$ echo \"before #{bool.to_str(afkd.is_stopping())} ✓\"\n$ echo up\n$ echo \"after #{bool.to_str(afkd.is_stopping())} ✓\"",
        "",
    )
    .replacen("// case: run\n", "// case: run\n// stop: up\n", 1)
    .replacen(
        "import \"svc:manual\"",
        "import \"svc:manual\"; import \"std:bool\"",
        1,
    );
    assert_eq!(
        outcome_of(&text),
        Ok("before false ✓\nup\nafter true ✓\n".to_owned())
    );
    // Without the line nothing winds it down.
    let text = text.replacen("// stop: up\n", "", 1);
    assert_eq!(
        outcome_of(&text),
        Ok("before false ✓\nup\nafter false ✓\n".to_owned())
    );
}

#[test]
fn a_run_cases_plugin_answers_only_an_action_that_spells_its_handle() {
    // `@test/items` makes the handle its arguments spell, positional and named. `@test/chat`'s
    // `send` returns a handle too, but its arguments spell no id or key, so nothing answers
    // it and the run fails there, as it would with no stand-in.
    let text = site(
        r#"made := ok(items.card("c-7", "items:c-7", title="Zoë — 看板 ✓")) ?? fail("none")
$ echo #{made.id} #{made.key} #{made.title}
sent := ok(chat.send("ops", "hi")) ?? fail("none")
$ echo #{sent.key}"#,
        "",
    )
    .replace(
        "import \"svc:manual\"",
        "import \"svc:manual\"; import \"@test/items\"; import \"@test/chat\"",
    );
    assert_eq!(
        outcome_of(&text),
        Ok("c-7 items:c-7 Zoë — 看板 ✓\n\
            fail: daemon.afk:8: @test/chat.send: plugin actions are not available here\n"
            .to_owned())
    );
}

#[test]
fn a_run_case_that_cannot_run_is_reported() {
    let failures = |text: &str| outcome_of(text).expect_err("it does not run");
    assert_eq!(
        failures(&site("_x := 1 + 0.5 // error: cannot apply +", "")),
        [
            "tests/conformance/t/x.afk:6: a run case expects no error, so make it a fail case: \
          error: cannot apply +"
        ]
    );
    let unclaimed = failures(&site("len(\"日本\")", ""));
    assert_eq!(unclaimed.len(), 1, "{unclaimed:#?}");
    assert!(
        unclaimed[0].starts_with("tests/conformance/t/x.afk:6: unclaimed: warning: "),
        "{unclaimed:#?}"
    );
    assert_eq!(
        failures(&site(
            "$ true",
            "\nother :: service(manual) {\n  on_run proc(_run: afkd.Run) {\n    $ true\n  }\n}\n"
        )),
        [
            "tests/conformance/t/x.afk:10: a run case declares one service(manual), and this is \
          another"
        ]
    );
    assert_eq!(
        failures(
            "// case: run\nimport \"afkd\"; import \"svc:interval\"\n\nsite :: \
                  service(interval) {\n  every 1h\n  on_run proc(_run: afkd.Run) {\n    $ true\n  \
                  }\n}\n"
        ),
        ["tests/conformance/t/x.afk:4: a run case's service is a service(manual)"]
    );
    assert_eq!(
        failures("// case: run\n\nX :: 1\n"),
        [
            "tests/conformance/t/x.afk:1: a run case declares one service(manual), and this one \
          none"
        ]
    );
    let agent = site("$ true", "\nbuilder :: agent(claude) { timeout 20m }\n").replace(
        "import \"svc:manual\"",
        "import \"svc:manual\"; import \"ai:claude\"",
    );
    assert_eq!(
        failures(&agent),
        ["tests/conformance/t/x.afk:10: agents do not run in run cases, so make it a check case"]
    );
    assert_eq!(
        cases::header("t.afk", "// case: run\n// env: HOME=/x\n").err(),
        Some("t.afk:2: a run case takes no env line: its run reads the real environment".into())
    );
}

/// The case acceptance pins: two lines, then a failure.
const TWO_LINES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../lang/tests/conformance/run/two_lines_then_fail.afk"
);

#[test]
fn a_changed_golden_reddens_with_a_diff_and_bless_rewrites_it() {
    let case = cases::case(Path::new(ROOT), Path::new(TWO_LINES)).expect("the case reads");
    let (plugins, calls) = installed(&cases::shared(), &[]).unwrap_or_else(|err| panic!("{err}"));
    let actual = outcome(&case, &plugins, &calls).expect("the case runs");
    let golden = std::fs::read(case.golden()).expect("the golden reads");
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&golden)
    );
    assert_eq!(settle(&case.golden(), &actual, false), Ok(()));

    // A copy with its second line changed reddens, naming the golden and both lines.
    let dir = tempfile::tempdir().expect("a temp dir");
    let copy: PathBuf = dir.path().join("two_lines_then_fail.out");
    let text = String::from_utf8(golden).expect("UTF-8");
    let second = text.lines().nth(1).expect("a second line");
    std::fs::write(&copy, text.replacen(second, "something else ✗", 1)).unwrap();
    let red = settle(&copy, &actual, false).expect_err("a changed golden reddens");
    assert!(
        red.starts_with(&format!("{}: the output differs", copy.display())),
        "{red}"
    );
    assert!(red.contains("\n- something else ✗\n"), "{red}");
    assert!(red.contains(&format!("\n+ {second}\n")), "{red}");

    // Bless writes the run's output over it, and then it matches.
    assert_eq!(settle(&copy, &actual, true), Ok(()));
    assert_eq!(std::fs::read(&copy).unwrap(), actual);
    assert_eq!(settle(&copy, &actual, false), Ok(()));

    // No golden at all is a miss that says how to write one.
    let missing = dir.path().join("missing.out");
    assert_eq!(
        settle(&missing, &actual, false),
        Err(format!(
            "{}: no golden; run with AFKD_BLESS=1 to write it",
            missing.display()
        ))
    );
}

#[test]
fn a_diff_shows_the_changed_lines_in_their_context() {
    let expected = "1\n2\n3\n4\n5\n6\n7\n8\n";
    let actual = "1\n2\n3\n4 ✓\n5\n6\n7\n8";
    assert_eq!(
        diff(expected, actual),
        "  2\n  3\n- 4\n+ 4 ✓\n  5\n  6\n  7\n- 8\n+ 8\n\\ no line break"
    );
    assert_eq!(diff("", "a\n"), "+ a");
}

#[test]
fn a_skipped_run_case_is_never_blessed_and_reddens_once_it_passes() {
    let root = tempfile::tempdir().expect("a temp dir");
    let topic = root.path().join("run");
    std::fs::create_dir(&topic).unwrap();
    let skipped = |body: &str| {
        site(body, "").replacen(
            "// case: run\n",
            "// case: run\n// spec: 4.10\n// skip: ABC-1234: the shell's line is the spec's ✓\n",
            1,
        )
    };
    // One whose output is its golden: the skip is stale.
    std::fs::write(topic.join("passes.afk"), skipped("$ echo 'Zoë 日本'")).unwrap();
    std::fs::write(topic.join("passes.out"), "Zoë 日本\n").unwrap();
    // One whose output is not: quiet, and its golden, the spec's, stays as written.
    std::fs::write(
        topic.join("differs.afk"),
        skipped("$ echo 'what the code prints'"),
    )
    .unwrap();
    std::fs::write(topic.join("differs.out"), "what the spec says ✓\n").unwrap();
    for bless in [false, true] {
        let (failures, ran) = run_all(root.path(), bless);
        assert_eq!(ran, 2);
        assert_eq!(
            failures,
            ["tests/conformance/run/passes.afk:3: a skipped case passes: drop its skip line"],
            "bless {bless}"
        );
        assert_eq!(
            std::fs::read_to_string(topic.join("differs.out")).unwrap(),
            "what the spec says ✓\n",
            "bless {bless}"
        );
    }
}
