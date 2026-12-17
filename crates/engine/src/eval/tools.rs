//! An agent's tools at run time (reference §7.6): each proc of its `~tools`, with the values an
//! `fn.partial` copied, the server a send opens for them while its agent runs, and a tool call run
//! as a call of that proc, in the context of the code that made the agent. A tool call that
//! fails answers the agent with why, and never fails the run. A tool call that runs long tells
//! the agent's CLI what it runs or waits on, so the CLI does not give up on it, and one the
//! CLI gives up on is stopped.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use afkd_lang::consts;
use afkd_lang::{
    by_name_fault, is_inline_proc, std_function_fault, written_name, ProcTool, Tool, ToolDef,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

use super::agent::Tools;
use super::frame::Frame;
use super::json;
use super::parallel::CANCEL_GRACE;
use super::value::{BoundVal, Val};
use super::{Evaluator, Fault, Interpreter, ProcCall, RUN_STACK};
use crate::clock::WaitOutcome;
use crate::context::{RunContext, RunToken};
use crate::mcp::{self, Answer};
use crate::sync::{lock, StopToken};
use crate::tools::{ToolConnection, ToolListener};
use crate::trace::{NodeKind, TraceEvent, TraceHandle, TraceSink};
use crate::worker::{RunOutcome, WorkerError, WorkerTask};

/// How long the server waits for a connection before it looks again whether the agent has
/// ended.
const ACCEPT_WAIT: Duration = Duration::from_millis(50);

/// How often a cancelled tool call's processes are looked for again until its proc returns,
/// so a command that started as the call was stopped is terminated too.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// How often a running tool call tells the agent's CLI what it runs or waits on: several times
/// a minute, so a CLI that gives up on a call it hears nothing from, as Claude Code does after
/// 30 minutes, never sees one go quiet.
pub(super) const PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// A proc an agent may call as a tool (§9.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct LiveTool {
    /// The tool: its name, description and the shapes of what it takes and gives.
    pub(crate) def: ToolDef,
    /// The proc's identity.
    pub(crate) proc: String,
    /// The parameters an `fn.partial` set, by name, each to the copy of its value.
    pub(crate) bound: BTreeMap<String, Val>,
}

impl LiveTool {
    /// The tool `tool` of an agent declared with `::`, its proc known at load; `None` for a
    /// value that is no proc, which the load keeps out of a `~tools`.
    pub(super) fn declared(tool: &Tool) -> Option<Self> {
        let (proc, bound) = match Val::from_value(&tool.proc) {
            Val::Proc(identity) => (identity, BTreeMap::new()),
            Val::Bound(bound) => (bound.proc, bound.values),
            _ => return None,
        };
        Some(Self {
            def: tool.def.clone(),
            proc,
            bound,
        })
    }
}

impl Evaluator<'_, '_> {
    /// The tool `val`, an item of type `ty` of a `~tools`, is (§9.8): a proc value is found
    /// by its identity and the parameters it has bound among the cards of the proc's own
    /// declaration, which hold the tool the load built for it, or the load's words for why it
    /// is none. A std function, a composed value, one no card is found for and anything that
    /// is no proc fault the call.
    pub(super) fn live_tool(
        &self,
        frame: &Frame,
        val: Val,
        ty: &str,
        ctx: &RunContext,
    ) -> Result<LiveTool, Fault> {
        let (proc, bound) = match val {
            Val::Proc(identity) => (identity, BTreeMap::new()),
            Val::Bound(bound) => (bound.proc, bound.values),
            composed @ Val::Composed(_) => {
                return Err(frame.fault(by_name_fault(&shown_proc(&composed), ty)));
            }
            other => {
                let shown = other
                    .to_data()
                    .map_or_else(|| other.describe().to_owned(), |data| data.to_string());
                return Err(frame.fault(format!("tools takes procs, and {shown} is no proc")));
            }
        };
        if let Some((ns, name)) = consts::std_proc(&proc) {
            return Err(frame.fault(std_function_fault(&format!("{ns}.{name}"))));
        }
        let declared = ctx.qualified(&proc);
        let names: Vec<String> = bound.keys().cloned().collect();
        let card = self
            .seams
            .procs
            .iter()
            .find(|workflow| workflow.name == declared)
            .and_then(|workflow| ProcTool::find(&workflow.tools, &names));
        match card {
            Some(ProcTool { tool: Ok(def), .. }) => Ok(LiveTool {
                def: def.clone(),
                proc,
                bound,
            }),
            Some(ProcTool {
                tool: Err(text), ..
            }) => Err(frame.fault(text.clone())),
            None => {
                let val = if bound.is_empty() {
                    Val::Proc(proc)
                } else {
                    Val::Bound(Box::new(BoundVal {
                        proc,
                        values: bound,
                    }))
                };
                Err(frame.fault(by_name_fault(&shown_proc(&val), ty)))
            }
        }
    }
}

/// A proc value as a message writes it: a proc by its identity, an `fn.partial` with what it
/// sets, an `fn.compose` of two. A proc written inline (§6.4), with or without the copies it
/// holds, is no `fn.partial`: it is written by its written name, `review::proc@12`.
fn shown_proc(val: &Val) -> String {
    match val {
        Val::Proc(identity) if is_inline_proc(identity) => written_name(identity).into_owned(),
        Val::Bound(bound) if is_inline_proc(&bound.proc) => written_name(&bound.proc).into_owned(),
        Val::Proc(identity) => identity.clone(),
        Val::Bound(bound) => {
            let set: Vec<String> = bound
                .values
                .iter()
                .map(|(name, value)| {
                    let value = value
                        .to_data()
                        .map_or_else(|| "…".to_owned(), |v| v.to_string());
                    format!(", {name}={value}")
                })
                .collect();
            format!("fn.partial({}{})", bound.proc, set.concat())
        }
        Val::Composed(composed) => format!(
            "fn.compose({}, {})",
            shown_proc(&composed.first),
            shown_proc(&composed.then)
        ),
        other => other.describe().to_owned(),
    }
}

/// What runs an agent's tool calls (§9.8): the evaluator of the code that made the agent.
pub(crate) trait ToolCalls {
    /// Calls `tool` with the `arguments` the agent sent, in `ctx`: its proc's value written
    /// as `json.encode` writes it, `None` for a proc that returns nothing, or why the call
    /// failed, for the agent to read.
    ///
    /// # Errors
    ///
    /// `Err` is the message the agent is answered with: arguments that do not fit the
    /// tool's parameters, or the reason of the fault the proc ended in, as the run would
    /// report it.
    fn call(
        &self,
        tool: &LiveTool,
        arguments: &Json,
        ctx: &RunContext,
    ) -> Result<Option<String>, String>;
}

impl ToolCalls for Evaluator<'_, '_> {
    fn call(
        &self,
        tool: &LiveTool,
        arguments: &Json,
        ctx: &RunContext,
    ) -> Result<Option<String>, String> {
        let def = &tool.def;
        let named = json::arguments(arguments, &def.input, &def.required)
            .map_err(|why| format!("the arguments do not fit {}: {why}", def.name))?;
        let declared = ctx.qualified(&tool.proc);
        let code = self
            .seams
            .procs
            .iter()
            .find(|workflow| workflow.name == declared)
            .map(|workflow| &workflow.code)
            .ok_or_else(|| format!("unknown proc {}", tool.proc))?;
        let frame = Frame::new(code.file.clone(), code.line);
        let call = ProcCall::made(Vec::new(), named, &ctx.mask);
        let value = self
            .call_proc_with(&frame, &tool.proc, tool.bound.clone(), call, ctx)
            .map_err(|fault| fault.reason)?;
        match &def.returns {
            Some(shape) => json::encode(&value, shape, false).map(Some),
            None => Ok(None),
        }
    }
}

/// The tool calls running while an agent runs: the run token of each, and whether the
/// agent's call has ended, which starts no more.
#[derive(Default)]
struct InFlight {
    tokens: Vec<RunToken>,
    ended: bool,
}

/// A tool call one connection has running: what its CLI may cancel it by, and what stops it.
struct RunningCall {
    /// The request's id, which a cancel names.
    id: Json,
    /// The call's run token, under which its processes run.
    token: RunToken,
    /// The call's own stop, a child of the agent's calls' stop.
    stop: StopToken,
    /// Flipped once the call's proc has returned.
    returned: StopToken,
    /// Whether the CLI has cancelled it, so its result is not sent.
    cancelled: bool,
}

impl Interpreter<'_> {
    /// Runs `task` within `timeout` as [`run_within_deadline`](Self::run_within_deadline)
    /// does, serving `tools` on `listener` while it runs (§9.8): each connection read on a
    /// thread of its own, each tool call run on one under a run token of its own, beneath the
    /// send's node in `ctx`. When the agent ends, for any reason, its tool calls still running
    /// are stopped and their processes terminated, and every connection is closed, before
    /// this returns. Every tool call still running when the agent ends has its processes
    /// terminated, even one that returns on the stop.
    pub(super) fn run_serving(
        &self,
        task: &WorkerTask,
        timeout: Duration,
        listener: &dyn ToolListener,
        tools: Tools<'_>,
        ctx: &RunContext,
    ) -> Result<RunOutcome, WorkerError> {
        // Cancelled when the agent ends, and by a service stop on the run's own token.
        let stop = ctx.stop.child();
        let calls_ctx = ctx.clone().with_stop(stop.clone());
        let in_flight = Mutex::new(InFlight::default());
        let closers: Mutex<Vec<Box<dyn FnOnce() + Send>>> = Mutex::new(Vec::new());
        let ended = AtomicBool::new(false);
        thread::scope(|scope| {
            let acceptor = scope.spawn(|| {
                while !ended.load(Ordering::Acquire) {
                    match listener.accept(ACCEPT_WAIT) {
                        Ok(Some(ToolConnection {
                            lines,
                            answers,
                            close,
                        })) => {
                            lock(&closers).push(close);
                            let (in_flight, calls_ctx) = (&in_flight, &calls_ctx);
                            scope.spawn(move || {
                                self.serve(lines, answers, tools, in_flight, calls_ctx);
                            });
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });
            let outcome = self.run_within_deadline(task, timeout, ctx.run_token.as_str());
            ended.store(true, Ordering::Release);
            // The tokens are taken before the stop, so a call the stop wakes cannot leave
            // `in_flight` unterminated: it cannot remove its token before this takes it.
            let running = {
                let mut in_flight = lock(&in_flight);
                in_flight.ended = true;
                std::mem::take(&mut in_flight.tokens)
            };
            stop.stop();
            // One thread per ladder, so a call that ignores SIGTERM does not hold back the
            // next one's.
            for token in running {
                scope.spawn(move || {
                    self.process.terminate_group(token.as_str(), CANCEL_GRACE);
                });
            }
            // Once no connection can arrive, so every closer is in.
            let _ = acceptor.join();
            for close in std::mem::take(&mut *lock(&closers)) {
                close();
            }
            outcome
        })
    }

    /// Serves one connection: answers each line the agent's CLI sends, each tool call on a
    /// thread of its own, the answers written one whole line at a time. A call the CLI cancels
    /// is stopped, its processes terminated, and never answered. At the end of its lines it
    /// waits for its calls still running, then drops its writer.
    fn serve(
        &self,
        lines: Box<dyn BufRead + Send>,
        answers: Box<dyn Write + Send>,
        (tools, calls): Tools<'_>,
        in_flight: &Mutex<InFlight>,
        ctx: &RunContext,
    ) {
        let defs: Vec<&ToolDef> = tools.iter().map(|tool| &tool.def).collect();
        let answers = Mutex::new(answers);
        let answer = |line: &str| {
            let mut answers = lock(&answers);
            // The agent may have gone; a write it cannot read is dropped.
            let _ = writeln!(answers, "{line}").and_then(|()| answers.flush());
        };
        let running: Mutex<Vec<RunningCall>> = Mutex::new(Vec::new());
        thread::scope(|scope| {
            for line in lines.lines() {
                let Ok(line) = line else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                match mcp::answer(&line, &defs) {
                    Answer::Reply(reply) => answer(&reply),
                    Answer::Nothing => {}
                    Answer::Cancel { id } => self.cancel(&id, &running, in_flight, scope),
                    Answer::Call {
                        id,
                        progress,
                        name,
                        arguments,
                    } => {
                        let Some(tool) = tools.iter().find(|tool| tool.def.name == name) else {
                            continue;
                        };
                        // Draw the call's token here, in the order the lines came, so a line
                        // that follows the call finds it running.
                        let token = {
                            let mut in_flight = lock(in_flight);
                            if in_flight.ended {
                                None
                            } else {
                                let token = ctx.next_branch_token();
                                in_flight.tokens.push(token.clone());
                                Some(token)
                            }
                        };
                        let Some(token) = token else {
                            let ended = Err("the agent's call has ended".to_owned());
                            answer(&mcp::call_result(&id, ended));
                            continue;
                        };
                        let (stop, returned) = (ctx.stop.child(), StopToken::new());
                        lock(&running).push(RunningCall {
                            id: id.clone(),
                            token: token.clone(),
                            stop: stop.clone(),
                            returned: returned.clone(),
                            cancelled: false,
                        });
                        let (answer, running) = (&answer, &running);
                        let (call_id, call_token) = (id.clone(), token.clone());
                        let spawned = thread::Builder::new().stack_size(RUN_STACK).spawn_scoped(
                            scope,
                            move || {
                                let called = self.call_telling(
                                    tool,
                                    calls,
                                    &arguments,
                                    &ctx.with_run_token(token.clone()).with_stop(stop),
                                    &returned,
                                    &|sent, message| {
                                        answer(&mcp::progress(&progress, sent, message));
                                    },
                                );
                                lock(in_flight).tokens.retain(|running| *running != token);
                                let cancelled = {
                                    let mut running = lock(running);
                                    let call = running.iter().position(|call| call.token == token);
                                    call.is_some_and(|call| running.remove(call).cancelled)
                                };
                                if !cancelled {
                                    answer(&mcp::call_result(&id, called));
                                }
                            },
                        );
                        // A call that cannot start is answered as one that failed.
                        if let Err(err) = spawned {
                            lock(in_flight)
                                .tokens
                                .retain(|running| *running != call_token);
                            lock(running).retain(|call| call.token != call_token);
                            let failed = Err(format!("cannot start the call: {err}"));
                            answer(&mcp::call_result(&call_id, failed));
                        }
                    }
                }
            }
        });
    }

    /// Stops the call of request `id` among `running` that the CLI has cancelled, if it is
    /// still running and not cancelled already: marks it so it is not answered, stops it, and
    /// on a thread of `scope` terminates its processes, again every [`CANCEL_POLL`] until its
    /// proc has returned. Its token leaves `in_flight`, so the agent's end does not terminate
    /// it a second time.
    fn cancel<'scope>(
        &'scope self,
        id: &Json,
        running: &Mutex<Vec<RunningCall>>,
        in_flight: &Mutex<InFlight>,
        scope: &'scope thread::Scope<'scope, '_>,
    ) {
        let call = lock(running)
            .iter_mut()
            .find(|call| call.id == *id && !call.cancelled)
            .map(|call| {
                call.cancelled = true;
                (call.token.clone(), call.stop.clone(), call.returned.clone())
            });
        let Some((token, stop, returned)) = call else {
            return;
        };
        lock(in_flight).tokens.retain(|running| *running != token);
        stop.stop();
        scope.spawn(move || loop {
            self.process.terminate_group(token.as_str(), CANCEL_GRACE);
            if self.clock.wait(CANCEL_POLL, &returned) == WaitOutcome::Interrupted {
                break;
            }
        });
    }

    /// Calls `tool` through `calls` in `ctx`, and every [`PROGRESS_EVERY`] until `returned`
    /// flips tells `tell` how many notes it has sent, this one included, and what the call runs
    /// or waits on. No note follows the call's return, nor its stop.
    fn call_telling(
        &self,
        tool: &LiveTool,
        calls: &(dyn ToolCalls + Sync),
        arguments: &Json,
        ctx: &RunContext,
        returned: &StopToken,
        tell: &(dyn Fn(u64, &str) + Sync),
    ) -> Result<Option<String>, String> {
        let activity = Arc::new(CallActivity::new(ctx.trace.clone()));
        let ctx = ctx.clone().with_trace(
            ctx.trace
                .through(Arc::clone(&activity) as Arc<dyn TraceSink>),
        );
        thread::scope(|scope| {
            let ticker = scope.spawn(|| {
                let mut sent = 0;
                while self.clock.wait(PROGRESS_EVERY, returned) == WaitOutcome::Elapsed {
                    if returned.is_stopped() || ctx.stop.is_cancelled() {
                        break;
                    }
                    sent += 1;
                    tell(sent, &activity.message(&tool.def.name));
                }
            });
            let called = calls.call(tool, arguments, &ctx);
            returned.stop();
            let _ = ticker.join();
            called
        })
    }
}

/// What one tool call is doing, read off its trace as it passes through to the run's: the
/// queue waits and commands still open under the call, in the order they opened.
struct CallActivity {
    /// The run's own trace, which every event goes on to.
    trace: TraceHandle,
    /// The open queue waits and commands: each node's id, kind and label.
    open: Mutex<Vec<(u64, NodeKind, String)>>,
}

impl CallActivity {
    /// Watches a call whose trace goes on to `trace`.
    fn new(trace: TraceHandle) -> Self {
        Self {
            trace,
            open: Mutex::new(Vec::new()),
        }
    }

    /// What the call of tool `tool` does now, for its CLI to show: `waits on queue <lane>`
    /// or `runs <command>`, the command's first line, after the newest node still open of
    /// the two; `runs <tool>` when neither is open.
    fn message(&self, tool: &str) -> String {
        let open = lock(&self.open);
        match open.last() {
            Some((_, NodeKind::QueueWait, lane)) => format!("waits on queue {lane}"),
            Some((_, _, command)) => {
                let line = command.lines().map(str::trim).find(|line| !line.is_empty());
                format!("runs {}", line.unwrap_or(tool))
            }
            None => format!("runs {tool}"),
        }
    }
}

impl TraceSink for CallActivity {
    /// Records the event, then passes it on unchanged, so once the run's trace holds it,
    /// [`CallActivity::message`] reads it too.
    fn emit(&self, ev: TraceEvent) {
        {
            let mut open = lock(&self.open);
            match &ev {
                TraceEvent::Opened { node, .. }
                    if matches!(node.kind, NodeKind::QueueWait | NodeKind::Cmd) =>
                {
                    open.push((node.id, node.kind, node.label.clone()));
                }
                TraceEvent::Closed { id, .. } => open.retain(|(open, ..)| open != id),
                TraceEvent::Relabeled { id, label } => {
                    if let Some(node) = open.iter_mut().find(|(open, ..)| open == id) {
                        node.2.clone_from(label);
                    }
                }
                TraceEvent::Opened { .. } | TraceEvent::Said { .. } | TraceEvent::Failed { .. } => {
                }
            }
        }
        self.trace.emit(ev);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use std::collections::BTreeMap;

    use super::{shown_proc, CallActivity};
    use crate::eval::value::{BoundVal, Val};
    use crate::logclock::EpochLogClock;
    use crate::sync::lock;
    use crate::trace::{NodeKind, NodeStatus, TraceEvent, TraceHandle, TraceSink};

    #[test]
    fn a_proc_written_inline_is_shown_by_its_written_name_with_or_without_its_copies() {
        // reference §6.4, §9.8: `tools` refuses it by name, and the fault names it as it is
        // written, not by its hidden identity and not as the `fn.partial` its copies make it.
        let plain = Val::Proc("review::proc@12".to_owned());
        assert_eq!(shown_proc(&plain), "review::proc@12");
        let copies = BTreeMap::from([("prefix".to_owned(), Val::Str("日本".to_owned()))]);
        let holding = |proc: &str| {
            Val::Bound(Box::new(BoundVal {
                proc: proc.to_owned(),
                values: copies.clone(),
            }))
        };
        assert_eq!(
            shown_proc(&holding("develop::on_run::proc@4#2")),
            "on_run::proc@4"
        );
        // A bound proc that is no inline one is still the `fn.partial` it was made by.
        assert_eq!(
            shown_proc(&holding("add")),
            "fn.partial(add, prefix=\"日本\")"
        );
    }

    /// A sink recording what reaches it.
    #[derive(Default)]
    struct Recorded(Mutex<Vec<TraceEvent>>);

    impl TraceSink for Recorded {
        fn emit(&self, ev: TraceEvent) {
            lock(&self.0).push(ev);
        }
    }

    /// A call's activity on a run's trace, the handle that opens nodes through it, the run's
    /// own handle, and what reached the run's trace.
    fn watched() -> (Arc<CallActivity>, TraceHandle, TraceHandle, Arc<Recorded>) {
        let run = Arc::new(Recorded::default());
        let trace = TraceHandle::new(
            Arc::clone(&run) as Arc<dyn TraceSink>,
            "svc",
            Arc::new(EpochLogClock),
        );
        let activity = Arc::new(CallActivity::new(trace.clone()));
        let through = trace.through(Arc::clone(&activity) as Arc<dyn TraceSink>);
        (activity, through, trace, run)
    }

    /// Closes node `id` as done.
    fn close(trace: &TraceHandle, id: u64) {
        trace.closed(id, NodeStatus::Ok, 0, None, None, None, None);
    }

    #[test]
    fn a_call_says_what_it_waits_on_or_runs_newest_first() {
        let (activity, trace, ..) = watched();
        assert_eq!(
            activity.message("run_build"),
            "runs run_build",
            "nothing open"
        );
        let call = trace.opened(None, NodeKind::Workflow, "run_build".into(), String::new());
        let wait = trace.opened(
            Some(call),
            NodeKind::QueueWait,
            "build — 重い".into(),
            String::new(),
        );
        assert_eq!(activity.message("run_build"), "waits on queue build — 重い");
        close(&trace, wait);
        let held = trace.opened(
            Some(call),
            NodeKind::Queue,
            "build — 重い".into(),
            String::new(),
        );
        assert_eq!(
            activity.message("run_build"),
            "runs run_build",
            "a held queue is no wait"
        );
        let cmd = trace.opened(
            Some(held),
            NodeKind::Cmd,
            "\n   \n  cargo test --workspace — 日本  \n  --locked\n".into(),
            String::new(),
        );
        assert_eq!(
            activity.message("run_build"),
            "runs cargo test --workspace — 日本",
            "a command inside a held queue, its first line that is not blank"
        );
        let blank = trace.opened(Some(held), NodeKind::Cmd, " \n ".into(), String::new());
        assert_eq!(
            activity.message("run_build"),
            "runs run_build",
            "a blank command"
        );
        trace.relabeled(blank, "make lint\nmake test".into());
        assert_eq!(
            activity.message("run_build"),
            "runs make lint",
            "relabelled"
        );
        close(&trace, blank);
        assert_eq!(
            activity.message("run_build"),
            "runs cargo test --workspace — 日本"
        );
        close(&trace, cmd);
        let other = trace.opened(
            Some(call),
            NodeKind::Workflow,
            "inner".into(),
            String::new(),
        );
        let inner_wait = trace.opened(
            Some(other),
            NodeKind::QueueWait,
            "gpu".into(),
            String::new(),
        );
        let late = trace.opened(Some(call), NodeKind::Cmd, "sleep 1".into(), String::new());
        assert_eq!(
            activity.message("run_build"),
            "runs sleep 1",
            "the newest open"
        );
        close(&trace, late);
        assert_eq!(
            activity.message("run_build"),
            "waits on queue gpu",
            "a closed command falls back to the wait still open"
        );
        close(&trace, inner_wait);
        assert_eq!(activity.message("run_build"), "runs run_build");
    }

    #[test]
    fn a_calls_trace_reaches_the_run_unchanged() {
        let (_, trace, outside, run) = watched();
        let call = trace.opened(None, NodeKind::Workflow, "run_build".into(), String::new());
        let wait = trace.opened(Some(call), NodeKind::QueueWait, "build".into(), "d".into());
        trace.relabeled(wait, "build — 2".into());
        trace.closed(
            wait,
            NodeStatus::Killed,
            7,
            None,
            Some(0.5),
            Some(2),
            Some(9),
        );
        let events = lock(&run.0).clone();
        assert_eq!(events.len(), 4, "{events:?}");
        assert!(
            matches!(&events[1], TraceEvent::Opened { node, .. }
                if node.id == wait && node.parent == Some(call)
                    && node.kind == NodeKind::QueueWait && node.label == "build"
                    && node.detail == "d"),
            "{events:?}"
        );
        assert_eq!(
            events[2],
            TraceEvent::Relabeled {
                id: wait,
                label: "build — 2".into()
            }
        );
        assert_eq!(
            events[3],
            TraceEvent::Closed {
                id: wait,
                status: NodeStatus::Killed,
                elapsed_ms: 7,
                out: None,
                cost: Some(0.5),
                turns: Some(2),
                tokens: Some(9),
            }
        );
        let after = outside.opened(None, NodeKind::Cmd, "true".into(), String::new());
        assert_eq!(
            (call, wait, after),
            (1, 2, 3),
            "the call's nodes draw their ids from the run's"
        );
    }
}
