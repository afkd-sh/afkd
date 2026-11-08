//! An agent's tools at run time (lang-v2 §9.8): each proc of its `~tools`, with the values a
//! `bind` copied, the server a send opens for them while its agent runs, and a tool call run
//! as a call of that proc, in the context of the code that made the agent. A tool call that
//! fails answers the agent with why, and never fails the run.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use afkd_lang::{Tool, ToolDef};
use serde_json::Value as Json;

use super::agent::Tools;
use super::frame::Frame;
use super::json;
use super::parallel::CANCEL_GRACE;
use super::value::Val;
use super::{Evaluator, Interpreter};
use crate::context::{RunContext, RunToken};
use crate::mcp::{self, Answer};
use crate::sync::lock;
use crate::tools::{ToolConnection, ToolListener};
use crate::worker::{RunOutcome, WorkerError, WorkerTask};

/// How long the server waits for a connection before it looks again whether the agent has
/// ended.
const ACCEPT_WAIT: Duration = Duration::from_millis(50);

/// A proc an agent may call as a tool (§9.8).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LiveTool {
    /// The tool: its name, description and the shapes of what it takes and gives.
    pub(crate) def: ToolDef,
    /// The proc's identity.
    pub(crate) proc: String,
    /// The parameters a `bind` set, by name, each to the copy of its value.
    pub(crate) bound: BTreeMap<String, Val>,
}

impl LiveTool {
    /// The tool `def` that calls `proc`, a proc or a bound one; `None` for any other value,
    /// which the checker keeps out of a `~tools`.
    pub(super) fn new(def: ToolDef, proc: Val) -> Option<Self> {
        let (proc, bound) = match proc {
            Val::Proc(identity) => (identity, BTreeMap::new()),
            Val::Bound(bound) => (bound.proc, bound.values),
            _ => return None,
        };
        Some(Self { def, proc, bound })
    }

    /// The tool `tool` of an agent declared with `::`, its proc known at load.
    pub(super) fn declared(tool: &Tool) -> Option<Self> {
        Self::new(tool.def.clone(), Val::from_value(&tool.proc))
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
        let code = self
            .seams
            .procs
            .iter()
            .find(|workflow| workflow.name == tool.proc)
            .map(|workflow| &workflow.code)
            .ok_or_else(|| format!("unknown proc {}", tool.proc))?;
        let frame = Frame::new(code.file.clone(), code.line);
        let value = self
            .call_proc_with(
                &frame,
                &tool.proc,
                tool.bound.clone(),
                Vec::new(),
                named,
                ctx,
            )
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

impl Interpreter<'_> {
    /// Runs `task` within `timeout` as [`run_within_deadline`](Self::run_within_deadline)
    /// does, serving `tools` on `listener` while it runs (§9.8): each connection read on a
    /// thread of its own, each tool call run on one under a run token of its own, beneath the
    /// send's node in `ctx`. When the agent ends, for any reason, its tool calls still running
    /// are stopped and their processes terminated, and every connection is closed, before
    /// this returns.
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
                                serve(lines, answers, tools, in_flight, calls_ctx);
                            });
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            });
            let outcome = self.run_within_deadline(task, timeout, ctx.run_token.as_str());
            ended.store(true, Ordering::Release);
            stop.stop();
            let running = {
                let mut in_flight = lock(&in_flight);
                in_flight.ended = true;
                std::mem::take(&mut in_flight.tokens)
            };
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
}

/// Serves one connection: answers each line the agent's CLI sends, each tool call on a
/// thread of its own, the answers written one whole line at a time. At the end of its
/// lines it waits for its calls still running, then drops its writer.
fn serve(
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
                Answer::Call {
                    id,
                    name,
                    arguments,
                } => {
                    let Some(tool) = tools.iter().find(|tool| tool.def.name == name) else {
                        continue;
                    };
                    let answer = &answer;
                    scope.spawn(move || {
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
                        let called = match &token {
                            None => Err("the agent's call has ended".to_owned()),
                            Some(token) => {
                                let ctx = ctx.with_run_token(token.clone());
                                let called = calls.call(tool, &arguments, &ctx);
                                lock(in_flight).tokens.retain(|running| running != token);
                                called
                            }
                        };
                        answer(&mcp::call_result(&id, called));
                    });
                }
            }
        }
    });
}
