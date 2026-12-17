//! Agent sends (reference §7.3): `agent(prompt)`, and a send on a session value (§7.5),
//! run as an `Agent` node over the worker seam. The deadline is core-guaranteed: the
//! worker call races the agent's `timeout` on a scoped thread, and on expiry the run's
//! process group is killed, so even a hung provider is bounded.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{DefRef, Expr, MadeAgent, MadeArg, SendReply, ToolItems, ToolList};
use afkd_lang::{two_tools_fault, written_owner, Agent, ReplyShape, Value};
use serde::{Deserialize, Serialize};

use super::frame::Frame;
use super::json;
use super::node::Flow;
use super::tools::{LiveTool, ToolCalls};
use super::value::{dollars, outcome, CallError, MadeVal, Val};
use super::{expected, ms, spelled, Evaluator, Fault, Interpreter, Usage};
use crate::context::RunContext;
use crate::signal::Signal;
use crate::skills::SkillStager;
use crate::sync::lock;
use crate::trace::{NodeKind, NodeStatus};
use crate::worker::{RunOutcome, WorkerError, WorkerTask};

/// [`Spending::sessions`] as serde reads and writes it: a sequence of `[(agent, key), spent]`
/// pairs, since `serde_json` can key an object only by a string.
mod session_pairs {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::Spent;

    pub(super) fn serialize<S: Serializer>(
        sessions: &BTreeMap<(String, String), Spent>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(sessions)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<(String, String), Spent>, D::Error> {
        Ok(Vec::<((String, String), Spent)>::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}

/// Why a send with no jail in force does not start its agent.
const UNJAILED_MESSAGE: &str = "an agent runs unconfined only when the config says so";

/// What the config can say, to take a send out of [`UNJAILED_MESSAGE`].
const UNJAILED_HINT: &str = "`jail unconfined`, or `jailed …` around the call";

impl Evaluator<'_, '_> {
    /// `agent(prompt)` or `session(prompt)`: the target, then the prompt, then the settings
    /// the call sets for itself, evaluated, and the send as an `Agent` node, a session's
    /// once its conversation's turn comes. A call that sets its own `timeout`, `model` or
    /// `effort` runs the agent with them in place of its own, under its name. Its outcome
    /// is a result (§9.3): `Ok` of the reply's value, or `Err` of why the send failed, never
    /// a fault of its own, but for a setting's value that fails the run as a made agent's
    /// does, or a stop that came while it waited its turn. Every send folds what it spent
    /// into the run's sums, its agent's and its conversation's. A call that names its reply
    /// type, `agent[T](prompt)`, runs a clone of the agent whose reply is `reply`'s: `T`, or
    /// text for `Text`, which a call without brackets has, an agent taking no reply type of
    /// its own. The clone keeps the agent's name, so its conversations and spend are the
    /// agent's, and a session's turn is unchanged.
    #[expect(
        clippy::too_many_arguments,
        reason = "a send is its target, prompt, settings, tools and reply type, in the run's context"
    )]
    pub(super) fn send(
        &self,
        frame: &mut Frame,
        agent: &Expr,
        prompt: &Expr,
        settings: &[MadeArg],
        tools: Option<&ToolList>,
        reply: &SendReply,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (identity, made, session) = match self.eval(frame, agent, ctx)? {
            Val::Def(DefRef {
                kind: DefKind::Agent,
                identity,
            }) => (identity, None, None),
            Val::Made(made) => (made.agent.name.clone(), Some(made), None),
            Val::Session(session) => (session.agent.clone(), session.made.clone(), Some(*session)),
            other => {
                let wanted = "an agent or a session";
                return Err(frame.fault(expected("a send's target", wanted, &other)));
            }
        };
        let prompt = self.text(frame, prompt, ctx)?;
        let declared_name = ctx.qualified(&identity);
        let declared = || self.seams.agents.iter().find(|a| a.name == declared_name);
        let (values, tools) = self.args_and_tools(frame, settings, tools, ctx)?;
        // The call's tools take the place of the agent's for this call (§9.8).
        let tools = match (tools, &made) {
            (Some(tools), _) => tools,
            (None, Some(made)) => made.tools.clone(),
            (None, None) => declared().map_or_default(|agent| {
                agent.tools.iter().filter_map(LiveTool::declared).collect()
            }),
        };
        let made = made.map(|made| Arc::clone(&made.agent));
        // An agent takes no reply type, so none of its own is set: with no settings and a text
        // reply the agent is sent as it is.
        let made = if settings.is_empty() && matches!(reply, SendReply::Text) {
            made
        } else {
            // An unknown agent is `run_agent`'s to report.
            match made.as_deref().or_else(declared) {
                Some(base) => {
                    let mut called = if settings.is_empty() {
                        base.clone()
                    } else {
                        afkd_lang::agent_for_call(base, settings, values)
                            .map_err(|message| frame.fault(message))?
                    };
                    // The reply type the call names is the agent's for this call alone.
                    match reply {
                        SendReply::Text => called.reply = None,
                        SendReply::Typed(shape) => called.reply = Some(ReplyShape::clone(shape)),
                    }
                    Some(Arc::new(called))
                }
                None => made,
            }
        };
        let made = made.as_ref();
        let tools =
            (!tools.is_empty()).then_some((tools.as_slice(), self as &(dyn ToolCalls + Sync)));
        let key = session.map(|session| session.key);
        let sent = match &key {
            None => self.seams.send(&identity, prompt, None, made, tools, ctx),
            Some(key) => {
                let gate = self.gate(&identity, key);
                let _turn = lock(&gate);
                if ctx.stop.is_cancelled() {
                    return Err(frame.fault("stopped"));
                }
                self.seams
                    .send(&identity, prompt, Some(key.clone()), made, tools, ctx)
            }
        };
        self.fold_usage(sent.usage);
        let duration_ms = ms(sent.elapsed);
        self.fold_spent(identity, key, sent.usage, duration_ms);
        let result = match sent.end {
            AgentEnd::Ran {
                outcome: Ok(RunOutcome::Finished { fields, .. }),
                value: Some(value),
                ..
            } => value.map(|value| replied(value, &sent.blank_fields, &fields)),
            // A reply that does not fit keeps the usage the agent spent on it, folded above.
            AgentEnd::Ran {
                outcome: Ok(RunOutcome::Unfit { .. }),
                value: Some(value),
                ..
            } => value,
            AgentEnd::Ran {
                outcome: Ok(outcome),
                timeout,
                ..
            } => Err(unfinished(&outcome, timeout)),
            AgentEnd::Ran {
                outcome: Err(error),
                ..
            }
            | AgentEnd::NotRun(error) => Err(error),
        };
        Ok(outcome(result.map_err(CallError::new)))
    }

    /// The call that makes a local agent (§9.1): each argument known only now evaluated
    /// and set over the agent's base, then lowered as a declared agent is, and its tools,
    /// each proc evaluated now (§9.8). A `timeout` not above `0s`, or a value the agent
    /// cannot hold, fails the run.
    pub(super) fn make_agent(
        &self,
        frame: &mut Frame,
        made: &MadeAgent,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (values, tools) = self.args_and_tools(frame, &made.args, made.tools.as_ref(), ctx)?;
        let agent = afkd_lang::lower_agent(&made.with_values(values))
            .map_err(|message| frame.fault(message))?;
        Ok(Val::Made(Arc::new(MadeVal {
            agent: Arc::new(agent),
            tools: tools.unwrap_or_default(),
        })))
    }

    /// The values of `args` and the tools of `tools`, a call's arguments known only when
    /// it runs, each evaluated in source order: `tools` after the `at` of `args` that stand
    /// before it.
    fn args_and_tools(
        &self,
        frame: &mut Frame,
        args: &[MadeArg],
        tools: Option<&ToolList>,
        ctx: &RunContext,
    ) -> Result<(Vec<Value>, Option<Vec<LiveTool>>), Fault> {
        let at = tools.map_or(args.len(), |tools| tools.at.min(args.len()));
        let (before, after) = args.split_at(at);
        let mut values = self.setting_values(frame, before, ctx)?;
        let tools = match tools {
            Some(tools) => Some(self.live_tools(frame, tools, ctx)?),
            None => None,
        };
        values.extend(self.setting_values(frame, after, ctx)?);
        Ok((values, tools))
    }

    /// The tools of `tools`, a `~tools` (§9.8), each proc evaluated, an `fn.partial`'s
    /// values copied now.
    fn live_tools(
        &self,
        frame: &mut Frame,
        tools: &ToolList,
        ctx: &RunContext,
    ) -> Result<Vec<LiveTool>, Fault> {
        let mut vals: Vec<(Val, &str)> = Vec::new();
        match &tools.items {
            ToolItems::Written(items) => {
                for item in items {
                    vals.push((self.eval(frame, &item.proc, ctx)?, item.ty.as_str()));
                }
            }
            ToolItems::Listed { list, ty } => match self.eval(frame, list, ctx)? {
                Val::List(items) => vals.extend(items.into_iter().map(|val| (val, ty.as_str()))),
                other => return Err(frame.fault(expected("tools", "a list of procs", &other))),
            },
        }
        let mut live: Vec<LiveTool> = Vec::with_capacity(vals.len());
        for (val, ty) in vals {
            let tool = self.live_tool(frame, val, ty, ctx)?;
            if live.iter().any(|held| held.def.name == tool.def.name) {
                return Err(frame.fault(two_tools_fault(&tool.def.name)));
            }
            live.push(tool);
        }
        Ok(live)
    }

    /// The values of `args`, settings known only when their call runs, in order. A value
    /// that is not data, or a `timeout` not above `0s`, fails the run.
    fn setting_values(
        &self,
        frame: &mut Frame,
        args: &[MadeArg],
        ctx: &RunContext,
    ) -> Result<Vec<Value>, Fault> {
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            let val = self.eval(frame, &arg.value, ctx)?;
            let Some(value) = val.to_data() else {
                let what = format!("setting {}", arg.key);
                return Err(frame.fault(expected(&what, "a value", &val)));
            };
            if let ("timeout", Value::Duration(ms)) = (arg.key.as_str(), &value) {
                if *ms <= 0 {
                    return Err(frame.fault("timeout must be longer than 0s"));
                }
            }
            values.push(value);
        }
        Ok(values)
    }

    /// Folds a send's usage and span into what agent `agent` has spent, and into what
    /// its conversation `key` has, for a send on a session.
    fn fold_spent(&self, agent: String, key: Option<String>, usage: Usage, duration_ms: i64) {
        let mut spent = lock(&self.spent);
        if let Some(key) = key {
            let conversation = spent.sessions.entry((agent.clone(), key)).or_default();
            conversation.fold(usage, duration_ms);
        }
        spent
            .agents
            .entry(agent)
            .or_default()
            .fold(usage, duration_ms);
    }

    /// Field `name` of agent `agent`, or of its conversation `key` for a session (§9.3,
    /// §9.5): what its sends have spent this run, `0` before the first. `None` for a name
    /// that is no such field.
    pub(super) fn spent(&self, agent: &str, key: Option<&str>, name: &str) -> Option<Val> {
        let spent = lock(&self.spent);
        let found = match key {
            None => spent.agents.get(agent),
            Some(key) => spent.sessions.get(&(agent.to_owned(), key.to_owned())),
        };
        found.copied().unwrap_or_default().field(name)
    }

    /// The gate of the conversation `key` with agent `agent`, made on its first send.
    fn gate(&self, agent: &str, key: &str) -> Arc<Mutex<()>> {
        let mut gates = lock(&self.sessions);
        let gate = gates.entry((agent.to_owned(), key.to_owned())).or_default();
        Arc::clone(gate)
    }
}

/// What the run's sends have spent (§9.3, §9.5): each agent's, by its identity, and each
/// conversation's, by its agent and key, so every copy of a session reads the same sums.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Spending {
    agents: BTreeMap<String, Spent>,
    /// Written as a sequence of `[(agent, key), spent]` pairs: JSON cannot key an object by
    /// a pair.
    #[serde(with = "session_pairs")]
    sessions: BTreeMap<(String, String), Spent>,
}

impl Spending {
    /// What was spent since `start`, an earlier reading of the same run's sums: each entry
    /// less `start`'s. The cost and the span are subtracted, a turn or token count where both
    /// readings have one, and the later one's where only it has.
    #[must_use]
    pub(crate) fn since(&self, start: &Self) -> Self {
        fn less<K: Ord + Clone>(
            end: &BTreeMap<K, Spent>,
            start: &BTreeMap<K, Spent>,
        ) -> BTreeMap<K, Spent> {
            end.iter()
                .map(|(key, end)| {
                    let spent = match start.get(key) {
                        Some(start) => end.less(start),
                        None => *end,
                    };
                    (key.clone(), spent)
                })
                .collect()
        }
        Self {
            agents: less(&self.agents, &start.agents),
            sessions: less(&self.sessions, &start.sessions),
        }
    }

    /// Adds what `other` has spent to these sums, entry by entry.
    pub(crate) fn absorb(&mut self, other: &Self) {
        for (agent, spent) in &other.agents {
            self.agents
                .entry(agent.clone())
                .or_default()
                .fold(spent.usage, spent.duration_ms);
        }
        for (conversation, spent) in &other.sessions {
            self.sessions
                .entry(conversation.clone())
                .or_default()
                .fold(spent.usage, spent.duration_ms);
        }
    }
}

/// What an agent's or a conversation's sends have spent: their usage summed, and their
/// spans.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Spent {
    usage: Usage,
    duration_ms: i64,
}

impl Spent {
    /// Adds one send's usage and span.
    fn fold(&mut self, usage: Usage, duration_ms: i64) {
        self.usage = self.usage.plus(usage);
        self.duration_ms = self.duration_ms.saturating_add(duration_ms);
    }

    /// What was spent beyond `start`, an earlier reading of the same entry.
    fn less(&self, start: &Self) -> Self {
        fn take<T>(end: Option<T>, start: Option<T>, less: fn(T, T) -> T) -> Option<T> {
            match (end, start) {
                (Some(end), Some(start)) => Some(less(end, start)),
                (end, _) => end,
            }
        }
        Self {
            usage: Usage {
                cost: self.usage.cost - start.usage.cost,
                turns: take(self.usage.turns, start.usage.turns, u32::saturating_sub),
                tokens: take(self.usage.tokens, start.usage.tokens, u64::saturating_sub),
            },
            duration_ms: self.duration_ms.saturating_sub(start.duration_ms),
        }
    }

    /// The agent field `name` reads: the cost in dollars, the turns, or the time spent.
    fn field(&self, name: &str) -> Option<Val> {
        match name {
            "cost" => Some(Val::Float(dollars(Some(self.usage.cost)))),
            "turns" => Some(Val::Int(i64::from(self.usage.turns.unwrap_or(0)))),
            "duration" => Some(Val::Duration(self.duration_ms)),
            _ => None,
        }
    }
}

/// A finished send's `Ok` value (§9.3): the reply's own `value` for a kind that declares no
/// reply fields, else its reply record, the value beside each of its kind's `blank` fields
/// as the run `reported` it, or at its zero.
fn replied(value: Val, blank: &BTreeMap<String, Value>, reported: &BTreeMap<String, Value>) -> Val {
    if blank.is_empty() {
        return value;
    }
    let mut record: BTreeMap<String, Val> = blank
        .iter()
        .map(|(name, zero)| {
            let value = reported.get(name).unwrap_or(zero);
            (name.clone(), Val::from_value(value))
        })
        .collect();
    record.insert("value".to_owned(), value);
    Val::Map(record)
}

/// A finished run's final message `text` as its reply's value: the text itself for an
/// agent that replies with text, else decoded into `shape`, or why it does not fit.
fn decode(text: &str, shape: Option<&ReplyShape>) -> Result<Val, String> {
    match shape {
        None => Ok(Val::Str(text.to_owned())),
        Some(shape) => json::reply(text, shape),
    }
}

/// Why a run that ended without a reply that fits its `shape` has no value: the agent gave up
/// fitting one, or `said` this in text instead, which is trimmed, cut to a set length and
/// quoted.
fn gave_up(shape: Option<&ReplyShape>, said: Option<&str>) -> String {
    /// Enough of what the agent said to show why, without spilling a whole answer into one
    /// line.
    const SAID: usize = 200;
    let shown = shape.map_or("its type", |shape| shape.shown.as_str());
    let Some(said) = said.map(str::trim) else {
        return format!("the agent gave up fitting its reply to {shown}");
    };
    if said.is_empty() {
        return format!("the agent answered with empty text instead of {shown}");
    }
    let mut cut: String = said.chars().take(SAID).collect();
    if cut.len() < said.len() {
        cut.push('…');
    }
    format!(
        "the agent answered in text instead of {shown}: {}",
        json::quoted(&cut)
    )
}

/// Why a run that did not finish did not, as a send's `Err` message says it.
fn unfinished(outcome: &RunOutcome, timeout: Duration) -> String {
    match outcome {
        RunOutcome::Unfinished => "stopped at its turn limit".to_owned(),
        RunOutcome::CutShort => format!("timed out after {}", spelled(timeout)),
        RunOutcome::Abandoned { pending } => {
            let noun = if *pending == 1 { "task" } else { "tasks" };
            format!("ended with {pending} background {noun} running")
        }
        RunOutcome::NoReply {
            reason: Some(reason),
        } => format!("no reply: {reason}"),
        RunOutcome::NoReply { reason: None }
        | RunOutcome::Finished { .. }
        | RunOutcome::Unfit { .. } => "no reply".to_owned(),
    }
}

/// What a send's `Agent` node shows beside the agent's name: the prompt's first line with any
/// text on it, trimmed, and `…` after it when more text follows on later lines.
fn prompt_summary(prompt: &str) -> String {
    let mut lines = prompt
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return String::new();
    };
    match lines.next() {
        Some(_) => format!("{first}…"),
        None => first.to_owned(),
    }
}

/// The procs a send's agent may call as tools (reference §7.6), and what runs a call of one.
pub(crate) type Tools<'t> = (&'t [LiveTool], &'t (dyn ToolCalls + Sync));

/// How the agent a send named ended, for its result (reference §7.3).
pub(crate) enum AgentEnd {
    /// The worker was never handed the task, and why: an unknown agent.
    NotRun(String),
    /// The worker ran it: its outcome, or its error's text, and the deadline the run
    /// was bounded by. A run that finished, or ended without a reply that fits, has its
    /// reply's value, decoded into the agent's type, or why it does not fit.
    Ran {
        outcome: Result<RunOutcome, String>,
        timeout: Duration,
        value: Option<Result<Val, String>>,
    },
}

/// A send ([`Interpreter::send`]): how its agent ended, the send's span, the usage its
/// envelope reported, and its kind's declared reply fields at their zero.
pub(crate) struct Sent {
    pub(crate) end: AgentEnd,
    pub(crate) elapsed: Duration,
    pub(crate) usage: Usage,
    /// [`Worker::blank_reply_fields`](crate::worker::Worker::blank_reply_fields) of the
    /// agent's kind, which a finished send's reply record starts from; empty for a kind
    /// that declares none and for an unknown agent.
    pub(crate) blank_fields: BTreeMap<String, Value>,
}

impl Interpreter<'_> {
    /// Sends `prompt` to the agent named `agent` (reference §7.3) as an `Agent` node, so
    /// the task carries the agent's facts, skills and deadline. `session` is the
    /// conversation key of a send on a session value (§7.5), `None` for a plain send;
    /// `made` the agent when a local's call made it as its code ran (§7.1), or the one a
    /// call runs with its own `timeout`, `model` or `effort` (§7.3), `None` for a declared
    /// one as it is declared; `tools` the procs it may call in this send (§7.6), with what
    /// runs a call of one, `None` for none.
    pub(crate) fn send(
        &self,
        agent: &str,
        prompt: String,
        session: Option<String>,
        made: Option<&Arc<Agent>>,
        tools: Option<Tools<'_>>,
        ctx: &RunContext,
    ) -> Sent {
        // Label the node with the identity as the source writes its owner, so a local shows
        // its owner and slot, and a file's `main` shows as `main`, never its hidden name.
        let node = (
            NodeKind::Agent,
            written_owner(agent).into_owned(),
            prompt_summary(&prompt),
        );
        let mut end = AgentEnd::NotRun(String::new());
        let (flow, elapsed) = self.traced(Some(node), ctx, |ctx| {
            let (flow, ended) = self.run_agent(agent, prompt, session, made, tools, ctx);
            end = ended;
            flow
        });
        let declared = ctx.qualified(agent);
        let blank_fields = self
            .agents
            .iter()
            .find(|a| a.name == declared)
            .map_or_default(|a| self.worker.blank_reply_fields(&a.worker_kind));
        Sent {
            end,
            elapsed,
            usage: flow.usage,
            blank_fields,
        }
    }

    /// Runs the agent named `name` on `prompt`, continuing the conversation keyed
    /// `session` when a send on a session value names one: the send's [`Flow`], and how
    /// the agent ended, for the send to read its reply from. An agent a local's call
    /// `made`, or a call set settings of, runs as it was made, its settings on the task and
    /// its deadline its own. With `tools`, the procs it may call (§9.8), the send opens a
    /// server of its own for them, which the agent's CLI reaches through the task and which
    /// closes when the agent ends; a server that cannot open ends the send without running
    /// the agent. So does a run with no jail in force, one whose `sandbox` stack is empty
    /// and that is not [`unconfined`](RunContext::unconfined): an agent runs unconfined
    /// only when the config says so (§8.2).
    fn run_agent(
        &self,
        name: &str,
        prompt: String,
        session: Option<String>,
        made: Option<&Arc<Agent>>,
        tools: Option<Tools<'_>>,
        ctx: &RunContext,
    ) -> (Flow, AgentEnd) {
        // Breadcrumb for an attached observer.
        ctx.report.step_entered(&format!("▶ {name}"));
        let declared_name = ctx.qualified(name);
        let declared = || self.agents.iter().find(|a| a.name == declared_name);
        let Some(agent) = made.map(|made| &**made).or_else(declared) else {
            let flow = Flow::of(Signal::Fault(format!(
                "agent '{name}' did not finish its run: unknown agent"
            )))
            .failing("unknown agent");
            return (flow, AgentEnd::NotRun("unknown agent".to_owned()));
        };
        // Refuse a send that no jail covers: load cannot see one reached through a proc
        // value, an inline proc or a struct constant, so it is refused here.
        if ctx.sandbox.0.is_empty() && !ctx.unconfined {
            let why = format!("{UNJAILED_MESSAGE} (hint: {UNJAILED_HINT})");
            let flow = Flow::of(Signal::Fault(format!(
                "agent '{name}' did not finish its run: {why}"
            )))
            .failing(why.clone());
            return (flow, AgentEnd::NotRun(why));
        }
        let server = match tools {
            None => None,
            Some(tools) => match self.tools.open() {
                Ok(listener) => Some((listener, tools)),
                Err(why) => {
                    let why = format!("cannot serve its tools: {why}");
                    let flow = Flow::of(Signal::Fault(format!(
                        "agent '{name}' did not finish its run: {why}"
                    )))
                    .failing(why.clone());
                    return (flow, AgentEnd::NotRun(why));
                }
            },
        };
        let mount = server.as_ref().map(|(listener, _)| listener.mount());
        let skill_staging_dir = self.stage_skills(&agent.worker_kind, &agent.skills, ctx);
        // Inside a worktree body the structural grant is the copy's backing store, so the
        // agent can commit past teardown; its read-only carve-outs keep a confined agent
        // from planting a hook to escape. The scratch dir is not granted: a sandbox reaches
        // it only by naming `@{run:scratch_dir}`, and the staged skills inherit that.
        // A confined agent reaches its tool server's socket read-write and the program it
        // starts read-only.
        let mut granted = ctx.backing_store.read_write.clone();
        granted.extend(mount.iter().map(|mount| mount.dir.clone()));
        let carveouts = ctx.backing_store.read_only.clone();
        let read_only_paths = mount
            .as_ref()
            .map_or_default(|mount| mount.read_only.clone());
        let task = WorkerTask {
            run_token: ctx.run_token.as_str().to_owned(),
            extra_env: ctx.extra_env.clone(),
            granted_dirs: granted,
            scratch_dir: Some(ctx.scratch_dir.clone()),
            read_only_carveouts: carveouts,
            read_only_paths,
            skill_staging_dir,
            sandbox: ctx.sandbox.clone(),
            // The run-context map, so `@{run:scratch_dir}` late-binds at the agent spawn as
            // it does at the shell spawn.
            sandbox_context: ctx.run_context_map(),
            // Tagged with this send's own node, so streamed agent output scopes under it.
            log_capture: ctx
                .captured_output
                .clone()
                .map(|c| c.with_node(ctx.trace_node)),
            // `ctx.trace_node` is this send's `Agent` node, the parent for the agent's tool
            // nodes; ids come from the same per-service sequence.
            trace: Some(ctx.trace.clone()),
            trace_parent: ctx.trace_node,
            // A trigger watching its claimed unit stamped a producing handle here, so a
            // provider that accepts mid-run input delivers it into the live conversation.
            inbox: ctx.inbox.clone(),
            // `WorkerTask::session_key` resolves an `@{run:thread}` key against it.
            claim: ctx.claim.clone(),
            // Each provider folds `<service>/<agent>/<key>`, so two services grooming one
            // unit never share a conversation.
            service_name: ctx.service.clone(),
            // A session value's key, which the provider prefers over the agent's setting.
            session,
            reply: agent.reply.clone(),
            made: made.cloned(),
            tools: mount,
            ..WorkerTask::new(
                &agent.name,
                &agent.worker_kind,
                prompt,
                ctx.working_dir.clone(),
            )
        };
        // The span is measured through the `Clock` seam, so a fake clock is deterministic.
        let start = self.clock.now();
        let outcome = match &server {
            None => self.run_within_deadline(&task, agent.timeout, ctx.run_token.as_str()),
            Some((listener, tools)) => {
                self.run_serving(&task, agent.timeout, &**listener, *tools, ctx)
            }
        }
        .map_err(|err| err.to_string());
        let dur = self.clock.now().saturating_duration_since(start);
        let value = match &outcome {
            Ok(RunOutcome::Finished { text, .. }) => Some(decode(text, agent.reply.as_ref())),
            Ok(RunOutcome::Unfit { text, .. }) => {
                Some(Err(gave_up(agent.reply.as_ref(), text.as_deref())))
            }
            _ => None,
        };
        // A send that did not finish: its fault names the agent, then `why`, and its node says
        // `failure`.
        let failed = |why: &str, failure: String| {
            Flow::of(Signal::Fault(format!(
                "agent '{name}' did not finish its run{why}"
            )))
            .timed(dur)
            .failing(failure)
        };
        let flow = match (&outcome, &value) {
            (
                &Ok(RunOutcome::Finished {
                    turns,
                    cost,
                    tokens,
                    ..
                }),
                Some(Ok(_)),
            ) => {
                // One event per send, so a multi-agent run accumulates naturally.
                ctx.report.agent_finished(turns, tokens, cost);
                Flow {
                    usage: Usage {
                        cost: cost.unwrap_or(0.0),
                        turns,
                        tokens,
                    },
                    ..Flow::proceed()
                }
                // The node closes with the span measured here.
                .timed(dur)
            }
            // The agent ran, and its reply does not fit the agent's type: a failed send
            // that keeps the usage it spent.
            (
                &Ok(
                    RunOutcome::Finished {
                        turns,
                        cost,
                        tokens,
                        ..
                    }
                    | RunOutcome::Unfit {
                        turns,
                        cost,
                        tokens,
                        ..
                    },
                ),
                misfit,
            ) => {
                ctx.report.agent_finished(turns, tokens, cost);
                let why = match misfit {
                    Some(Err(why)) => why.clone(),
                    _ => gave_up(agent.reply.as_ref(), None),
                };
                Flow {
                    usage: Usage {
                        cost: cost.unwrap_or(0.0),
                        turns,
                        tokens,
                    },
                    ..Flow::of(Signal::Fault(format!("agent '{name}': {why}")))
                }
                .timed(dur)
                .failing(format!("reply does not fit: {why}"))
            }
            (Ok(RunOutcome::Unfinished), _) => {
                failed(" (Unfinished)", "ran out of turns".to_owned())
            }
            (Ok(RunOutcome::Abandoned { pending }), _) => {
                let noun = if *pending == 1 { "task" } else { "tasks" };
                let detail = format!("ended with {pending} background {noun} running");
                failed(" (Abandoned)", detail)
            }
            (Ok(RunOutcome::NoReply { reason }), _) => {
                let failure = match reason {
                    Some(reason) => format!("no reply: {reason}"),
                    None => "no reply".to_owned(),
                };
                failed(" (NoReply)", failure)
            }
            (Ok(RunOutcome::CutShort), _) => {
                Flow::of(Signal::Fault(format!(
                    "agent '{name}' did not finish its run (CutShort)"
                )))
                // afkd killed the child on its deadline: a `Killed` node, not `Failed`.
                .timed(dur)
                .status(NodeStatus::Killed)
                .failing(format!("timed out after {}", spelled(agent.timeout)))
            }
            (Err(err), _) => failed(&format!(": {err}"), format!("no reply: {err}")),
        };
        (
            flow,
            AgentEnd::Ran {
                outcome,
                timeout: agent.timeout,
                value,
            },
        )
    }

    /// Runs a [`Worker`](crate::worker::Worker) against `task`, bounded by the agent's
    /// `timeout`. The scope joins the worker thread before returning, so a child killed on
    /// the deadline is always reaped.
    pub(super) fn run_within_deadline(
        &self,
        task: &WorkerTask,
        timeout: Duration,
        run_token: &str,
    ) -> Result<RunOutcome, WorkerError> {
        let worker = self.worker;
        let (tx, rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _ = tx.send(worker.run(task));
            });
            match rx.recv_timeout(timeout) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => {
                    self.process.kill_group(run_token);
                    Ok(RunOutcome::CutShort)
                }
                Err(RecvTimeoutError::Disconnected) => Ok(RunOutcome::no_reply()),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use afkd_lang::Agent;

    use super::*;
    use crate::eval::fixture::{bare_ctx, ctx, traced_ctx, Parts};
    use crate::filesystem::FileSystem;
    use crate::log::CapturedOutput;
    use crate::sandbox::{SandboxPolicy, SandboxStack};
    use crate::skills::SkillPrep;
    use crate::testutil::agent;
    use crate::trace::TraceEvent;
    use crate::worker::Worker;

    /// What two agents and two of their conversations have spent, with unicode names and keys,
    /// comes back from its JSON as the same sums. `Spending` has no `PartialEq`, so the two
    /// are compared as `serde_json` values and as what they read.
    #[test]
    fn a_spending_round_trips_through_serde_json() {
        let usage = |cost, turns, tokens| Usage {
            cost,
            turns,
            tokens,
        };
        let mut spending = Spending::default();
        spending.agents.insert(
            "写手".to_owned(),
            Spent {
                usage: usage(0.25, Some(4), Some(1_200)),
                duration_ms: 3_500,
            },
        );
        spending.agents.insert(
            "critic-é".to_owned(),
            Spent {
                usage: usage(0.5, None, None),
                duration_ms: 90,
            },
        );
        spending.sessions.insert(
            ("写手".to_owned(), "thread/ü-1".to_owned()),
            Spent {
                usage: usage(0.125, Some(2), Some(600)),
                duration_ms: 1_000,
            },
        );
        spending.sessions.insert(
            ("critic-é".to_owned(), "thread/ü-2".to_owned()),
            Spent {
                usage: usage(0.5, None, None),
                duration_ms: 90,
            },
        );
        let text = serde_json::to_string(&spending).unwrap();
        let back: Spending = serde_json::from_str(&text).unwrap();
        assert_eq!(
            serde_json::to_value(&back).unwrap(),
            serde_json::to_value(&spending).unwrap()
        );
        assert_eq!(back.sessions.len(), 2);
        let key = ("写手".to_owned(), "thread/ü-1".to_owned());
        assert_eq!(back.sessions[&key].duration_ms, 1_000);
        assert_eq!(back.sessions[&key].usage.turns, Some(2));
        assert_eq!(back.agents["critic-é"].usage.tokens, None);
    }

    /// A worker that records the task it was handed and finishes.
    struct CapturingWorker(Mutex<Option<WorkerTask>>);

    impl CapturingWorker {
        fn new() -> Self {
            Self(Mutex::new(None))
        }

        #[track_caller]
        fn task(&self) -> WorkerTask {
            lock(&self.0).clone().expect("worker saw a task")
        }
    }

    impl Worker for CapturingWorker {
        fn run(&self, task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
            *lock(&self.0) = Some(task.clone());
            Ok(RunOutcome::finished())
        }
    }

    /// A worker that blocks past any 20ms deadline and would otherwise succeed.
    struct SlowWorker;

    impl Worker for SlowWorker {
        fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
            // A duration fixture, not a sequencer: it orders no two threads. The
            // assertion is only that the 20ms deadline fired, and host load can only
            // lengthen this block — never shorten it — so it cannot pass for the
            // wrong reason nor red for a cosmetic one.
            std::thread::sleep(Duration::from_millis(200));
            Ok(RunOutcome::finished())
        }
    }

    /// An agent named `slow` whose deadline is far shorter than [`SlowWorker`]'s block.
    fn slow_agent() -> Agent {
        Agent {
            timeout: Duration::from_millis(20),
            ..agent("slow")
        }
    }

    /// A finished envelope carrying `turns`, `cost` and `tokens`.
    fn finished(turns: Option<u32>, cost: Option<f64>, tokens: Option<u64>) -> RunOutcome {
        RunOutcome::Finished {
            turns,
            cost,
            tokens,
            text: String::new(),
            session: None,
            fields: BTreeMap::new(),
        }
    }

    #[test]
    fn run_agent_deadline_cuts_short_and_kills_the_group() {
        // A worker that blocks past the agent's deadline: the engine must cut it short,
        // not wait it out, and kill the run's group, keyed by the run token. The agent's node
        // says why it was killed: its deadline, in the language's spelling.
        let mut p = Parts::new();
        p.agents.push(slow_agent());
        let (c, rec) = traced_ctx();
        let sent = p
            .interp_with(&SlowWorker)
            .send("slow", "fix it".into(), None, None, None, &c);
        assert!(
            matches!(
                sent.end,
                AgentEnd::Ran {
                    outcome: Ok(RunOutcome::CutShort),
                    timeout,
                    value: None,
                    ..
                } if timeout == Duration::from_millis(20)
            ),
            "cut short on its own deadline"
        );
        assert_eq!(p.process.killed_groups(), vec!["run1".to_owned()]);
        // The `Agent` node closes killed, with no usage: a cut-short envelope has none.
        let closed: Vec<_> = lock(&rec.0)
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Closed {
                    status,
                    cost,
                    turns,
                    tokens,
                    ..
                } => Some((*status, *cost, *turns, *tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(closed, [(NodeStatus::Killed, None, None, None)]);
        assert_eq!(
            agent_nodes(&rec).1,
            [(Some(1), "timed out after 20ms".to_owned())]
        );
    }

    #[test]
    fn run_agent_unknown_agent_faults() {
        // The checker resolves the name at load, so this backstop is unreachable from a
        // loaded config but still pinned: the worker is never handed a task.
        let p = Parts::new();
        let sent = p
            .interp()
            .send("ghost", "hi".into(), None, None, None, &ctx());
        assert!(matches!(&sent.end, AgentEnd::NotRun(why) if why == "unknown agent"));
        assert!(sent.blank_fields.is_empty());
    }

    #[test]
    fn run_agent_with_no_jail_in_force_runs_nothing() {
        // No jail on the stack and none named `unconfined`: the send ends before the
        // worker is handed a task.
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let worker = CapturingWorker::new();
        let sent = p.interp_with(&worker).send(
            "planner",
            "fix the ünï 日本 test".into(),
            None,
            None,
            None,
            &bare_ctx(),
        );
        let AgentEnd::NotRun(why) = &sent.end else {
            panic!("expected the agent not to run");
        };
        assert!(why.contains(UNJAILED_MESSAGE), "{why}");
        assert!(why.contains(UNJAILED_HINT), "{why}");
        assert!(lock(&worker.0).is_none(), "the worker was handed a task");
    }

    #[test]
    fn run_agent_inside_a_jail_runs_without_the_flag() {
        // A jail host rebuilds its context from a snapshot with a non-empty stack, and
        // not `unconfined`: the agent still runs.
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let worker = CapturingWorker::new();
        let jailed = bare_ctx().with_sandbox(SandboxStack(vec![SandboxPolicy::new(
            afkd_lang::SettingsTree::default(),
        )]));
        let sent = p
            .interp_with(&worker)
            .send("planner", "go".into(), None, None, None, &jailed);
        assert!(matches!(sent.end, AgentEnd::Ran { outcome: Ok(_), .. }));
        assert_eq!(worker.task().sandbox.0.len(), 1);
    }

    #[test]
    fn run_agent_stages_skills_under_scratch_and_hands_the_staging_dir() {
        // ADR-0017 Revision §1/§2/§3, ADR-0062 amendment: a resolved skill is staged
        // (by copy) FLAT under the run's scratch plugin area (never under the working
        // dir or `.claude/`), and the staged plugin dir reaches the task's
        // (vendor-blind) `skill_staging_dir`. No separate reachable/read-only grant is
        // contributed — the copy lives in already-granted scratch.
        let mut p = Parts::new();
        // A resolvable skill under the (only) search root.
        p.fs.touch("/skills-root/code/review/SKILL.md");
        p.agents.push(Agent {
            skills: vec!["code/review".into()],
            ..agent("reviewer")
        });
        // The wiring's skill-prep config: one root, the test-worker kind's opaque
        // staging subdir beneath scratch (no `.claude`/`plugin.json` in the engine).
        let subdirs = HashMap::from([("test-worker".to_owned(), PathBuf::from("stage"))]);
        p.skill_prep = SkillPrep::new(vec![PathBuf::from("/skills-root")], subdirs);
        let worker = CapturingWorker::new();
        let sent =
            p.interp_with(&worker)
                .send("reviewer", "review".into(), None, None, None, &ctx());
        assert!(matches!(sent.end, AgentEnd::Ran { outcome: Ok(_), .. }));

        // Staged FLAT under <scratch>/<subdir>/skills/<flat>, NOT under the working dir.
        assert!(p
            .fs
            .exists(Path::new("/scratch/run1/stage/skills/code-review")));
        assert!(!p.fs.exists(Path::new("/work/.claude/skills/code/review")));

        let task = worker.task();
        // The resolved dir is NOT granted separately (ADR-0062 amendment): the copy
        // lives inside scratch, which the agent reaches.
        let resolved = PathBuf::from("/skills-root/code/review");
        assert!(
            !task.granted_dirs.contains(&resolved),
            "{:?}",
            task.granted_dirs
        );
        assert!(
            task.read_only_carveouts.is_empty(),
            "{:?}",
            task.read_only_carveouts
        );
        assert_eq!(
            task.skill_staging_dir,
            Some(PathBuf::from("/scratch/run1/stage"))
        );
        // The scratch dir is NOT in the bind set — a sandbox reaches it only by naming
        // it (ADR-0011 §4.3) — but it IS in the agent-reachable set, which is what keeps
        // the skills staged under it usable on an unconfined run.
        let scratch = PathBuf::from("/scratch/run1");
        assert!(
            !task.granted_dirs.contains(&scratch),
            "{:?}",
            task.granted_dirs
        );
        assert_eq!(task.scratch_dir, Some(scratch.clone()));
        assert!(task.add_dir_paths().contains(&scratch));
    }

    #[test]
    fn captured_output_and_the_trace_flow_onto_the_worker_task() {
        // ADR-0027: a send copies the context's `captured_output` onto the
        // `WorkerTask.log_capture`, so the interactive wiring's capturing payload reaches
        // the worker. (Headless/unit ctx is `None`, unchanged.) ADR-0068: it hands the
        // provider the run's trace handle and its OWN `Agent` node as the parent for any
        // tool node the provider projects, and tags the capture with that node, so a
        // projected tool node and the streamed output nest under this agent, not at the
        // run root.
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let worker = CapturingWorker::new();
        let (mut c, rec) = traced_ctx();
        c.captured_output = Some(CapturedOutput {
            sink: crate::log::stdio_sink(),
            prefix: Arc::from(&b"[svc] "[..]),
            node: None,
        });
        p.interp_with(&worker)
            .send("planner", "plan".into(), None, None, None, &c.with_node(7));
        let agent_node = lock(&rec.0)
            .iter()
            .find_map(|e| match e {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Agent => {
                    assert_eq!(node.parent, Some(7));
                    Some(node.id)
                }
                _ => None,
            })
            .expect("an Agent node opened");
        let task = worker.task();
        assert!(
            task.trace.is_some(),
            "the task carries the run's trace handle"
        );
        assert_eq!(task.trace_parent, Some(agent_node));
        assert_eq!(
            task.log_capture.map(|capture| capture.node),
            Some(Some(agent_node)),
            "the ctx capture flowed onto the worker task, tagged with the send's node",
        );
    }

    // ---- the agent's node ---------------------------------------------------

    #[test]
    fn a_prompt_summary_is_its_first_line_with_text_and_an_ellipsis_when_more_follows() {
        assert_eq!(prompt_summary("fix it"), "fix it");
        assert_eq!(prompt_summary("  fix it — 日本  \n"), "fix it — 日本");
        // The first line with any text, past blank ones, and the mark for what follows.
        assert_eq!(
            prompt_summary("\n  \t\n  レビュー the diff ✓\nthen file a card"),
            "レビュー the diff ✓…"
        );
        // Blank lines after it are no text.
        assert_eq!(prompt_summary("one\n\n   \n"), "one");
        assert_eq!(prompt_summary(""), "");
        assert_eq!(prompt_summary("\n \n"), "");
        // Whole, however wide: the renderer truncates to the width.
        let wide = "あ".repeat(120);
        assert_eq!(prompt_summary(&wide), wide);
    }

    /// The agent nodes a trace recorded, as `(id, label, detail)`, and every `Failed` it holds,
    /// as `(node, error)`.
    type Recorded = (Vec<(u64, String, String)>, Vec<(Option<u64>, String)>);

    /// The `Opened` agent nodes and every `Failed` of what `rec` recorded.
    fn agent_nodes(rec: &crate::eval::fixture::RecordingTrace) -> Recorded {
        let events = lock(&rec.0);
        let nodes = events
            .iter()
            .filter_map(|ev| match ev {
                TraceEvent::Opened { node, .. } if node.kind == NodeKind::Agent => {
                    Some((node.id, node.label.clone(), node.detail.clone()))
                }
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
        (nodes, failed)
    }

    #[test]
    fn an_agent_node_is_its_identity_and_its_prompts_first_line() {
        let mut p = Parts::new();
        p.agents.push(agent("add::on_run::ag"));
        p.agents.push(agent("shared.reviewer"));
        let worker = CapturingWorker::new();
        let (c, rec) = traced_ctx();
        let interp = p.interp_with(&worker);
        interp.send(
            "add::on_run::ag",
            "\n  レビュー the diff — 日本 ✓\nthen file a card\n".into(),
            None,
            None,
            None,
            &c,
        );
        interp.send("shared.reviewer", "go".into(), None, None, None, &c);
        let (nodes, failed) = agent_nodes(&rec);
        let shown: Vec<_> = nodes
            .iter()
            .map(|(_, label, detail)| (label.as_str(), detail.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("add::on_run::ag", "レビュー the diff — 日本 ✓…"),
                ("shared.reviewer", "go"),
            ]
        );
        assert_eq!(failed, []);
        // The worker is handed the agent by its identity too.
        assert_eq!(worker.task().agent_name, "shared.reviewer");
    }

    #[test]
    fn a_file_mains_local_agent_node_is_labelled_with_main_not_its_hidden_name() {
        let mut p = Parts::new();
        p.agents.push(agent("main~a::critic"));
        p.agents.push(agent("main~deploy~2Ev2::critic"));
        let worker = CapturingWorker::new();
        let (c, rec) = traced_ctx();
        let interp = p.interp_with(&worker);
        interp.send("main~a::critic", "go".into(), None, None, None, &c);
        interp.send(
            "main~deploy~2Ev2::critic",
            "go".into(),
            None,
            None,
            None,
            &c,
        );
        let (nodes, _) = agent_nodes(&rec);
        let labels: Vec<_> = nodes.iter().map(|(_, label, _)| label.as_str()).collect();
        assert_eq!(labels, ["main::critic", "main::critic"]);
        // The worker is still handed the agent by its identity.
        assert_eq!(worker.task().agent_name, "main~deploy~2Ev2::critic");
    }

    /// A worker that ends every run as `outcome` or the error `error`.
    struct Ending(Mutex<Option<Result<RunOutcome, String>>>);

    impl Worker for Ending {
        fn run(&self, _task: &WorkerTask) -> Result<RunOutcome, WorkerError> {
            match lock(&self.0).take().expect("one run") {
                Ok(outcome) => Ok(outcome),
                Err(error) => Err(WorkerError::Unavailable(error)),
            }
        }
    }

    #[test]
    fn an_agent_that_does_not_finish_says_why_once_on_its_node() {
        let rows: [(Result<RunOutcome, String>, &str); 6] = [
            (Ok(RunOutcome::Unfinished), "ran out of turns"),
            (
                Ok(RunOutcome::Abandoned { pending: 1 }),
                "ended with 1 background task running",
            ),
            (
                Ok(RunOutcome::Abandoned { pending: 3 }),
                "ended with 3 background tasks running",
            ),
            (Ok(RunOutcome::no_reply()), "no reply"),
            (
                Ok(RunOutcome::NoReply {
                    reason: Some("Failed to authenticate — 認証 401".to_owned()),
                }),
                "no reply: Failed to authenticate — 認証 401",
            ),
            (
                Err("the worker could not start".to_owned()),
                "no reply: the worker could not start",
            ),
        ];
        for (end, why) in rows {
            let mut p = Parts::new();
            p.agents.push(agent("planner"));
            let (c, rec) = traced_ctx();
            p.interp_with(&Ending(Mutex::new(Some(end)))).send(
                "planner",
                "plan".into(),
                None,
                None,
                None,
                &c,
            );
            let (nodes, failed) = agent_nodes(&rec);
            assert_eq!(failed, [(Some(nodes[0].0), why.to_owned())], "{why}");
        }

        // A reply that does not fit its type says so, with how.
        let mut p = Parts::new();
        p.agents.push(agent("planner"));
        let (c, rec) = traced_ctx();
        let unfit = RunOutcome::Unfit {
            turns: Some(2),
            cost: None,
            tokens: None,
            session: None,
            text: Some("not json — 日本".to_owned()),
        };
        p.interp_with(&Ending(Mutex::new(Some(Ok(unfit))))).send(
            "planner",
            "plan".into(),
            None,
            None,
            None,
            &c,
        );
        let (nodes, failed) = agent_nodes(&rec);
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].0, Some(nodes[0].0));
        assert!(
            failed[0].1.starts_with("reply does not fit: "),
            "{:?}",
            failed[0]
        );

        // An agent no declaration names.
        let p = Parts::new();
        let (c, rec) = traced_ctx();
        p.interp().send("ghost", "hi".into(), None, None, None, &c);
        let (nodes, failed) = agent_nodes(&rec);
        assert_eq!(failed, [(Some(nodes[0].0), "unknown agent".to_owned())]);

        // A deadline: the node closes killed, and says how long it was given.
        let mut p = Parts::new();
        p.agents.push(slow_agent());
        let (c, rec) = traced_ctx();
        p.interp_with(&SlowWorker)
            .send("slow", "fix it".into(), None, None, None, &c);
        let (nodes, failed) = agent_nodes(&rec);
        assert_eq!(
            failed,
            [(Some(nodes[0].0), "timed out after 20ms".to_owned())]
        );
    }

    /// A send closes its node with the usage the envelope confirmed, whichever of turns,
    /// tokens and cost it carried, so the tree's end line shows no more; a send that does not
    /// finish closes it failed, an unfit reply with the usage it spent.
    #[test]
    fn a_send_closes_its_node_with_the_usage_its_envelope_confirmed() {
        type Spent = (Option<u32>, Option<u64>, Option<f64>);
        let rows: [(RunOutcome, NodeStatus, Spent); 8] = [
            (
                finished(Some(3), Some(0.05), Some(1234)),
                NodeStatus::Ok,
                (Some(3), Some(1234), Some(0.05)),
            ),
            (
                finished(Some(3), Some(0.05), None),
                NodeStatus::Ok,
                (Some(3), None, Some(0.05)),
            ),
            (
                finished(Some(3), None, None),
                NodeStatus::Ok,
                (Some(3), None, None),
            ),
            (
                finished(None, None, None),
                NodeStatus::Ok,
                (None, None, None),
            ),
            (
                RunOutcome::Unfinished,
                NodeStatus::Failed,
                (None, None, None),
            ),
            (
                RunOutcome::Abandoned { pending: 2 },
                NodeStatus::Failed,
                (None, None, None),
            ),
            (
                RunOutcome::no_reply(),
                NodeStatus::Failed,
                (None, None, None),
            ),
            (
                RunOutcome::Unfit {
                    turns: Some(9),
                    cost: Some(0.21),
                    tokens: None,
                    session: None,
                    text: None,
                },
                NodeStatus::Failed,
                (Some(9), None, Some(0.21)),
            ),
        ];
        for (outcome, status, usage) in rows {
            let label = format!("{outcome:?}");
            let mut p = Parts::new();
            p.agents.push(agent("coder"));
            p.worker.push(outcome);
            let events = p.traced(|interp, c| {
                interp.send("coder", "go".into(), None, None, None, c);
            });
            let closed: Vec<_> = events
                .iter()
                .filter_map(|ev| match ev {
                    TraceEvent::Closed {
                        status,
                        turns,
                        tokens,
                        cost,
                        ..
                    } => Some((*status, (*turns, *tokens, *cost))),
                    _ => None,
                })
                .collect();
            assert_eq!(closed, [(status, usage)], "{label}");
        }
    }
}
