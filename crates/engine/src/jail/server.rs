//! The daemon end of a jail channel: [`JailServer::serve`] sends the jail its [`Start`], then
//! applies every frame it sends back to the scope's real handles, until the jail is [`Done`].

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::thread::Scope;
use std::time::Instant;

use serde::Serialize;

use super::leaf::{NoLeaves, RemoteLeaves};
use super::link::{decode, encode, JailLink};
use super::wire::{
    absolute, Ask, CallFrame, Done, Down, Event, Reply, ReportEvent, Start, StopKind, Up, WireTask,
};
use crate::action::{PluginCalls, PluginScope};
use crate::clock::Clock;
use crate::context::{RunContext, RunToken};
use crate::daemoncall::DaemonTarget;
use crate::eval::send_deferred;
use crate::log::LogSink;
use crate::queue::{HeldPlace, LaneHost, Place};
use crate::signal::Signal;
use crate::skills::SkillStager;
use crate::sync::{lock, StopToken, STOP_POLL};
use crate::tools::{NoToolHost, ToolHost};
use crate::trace::NodeStatus;
use crate::worker::{Worker, WorkerTask};

/// The id the jail gives the node of the scope it runs for.
pub(crate) const OWN_NODE: u64 = 0;

/// Serves a jail over a [`JailLink`], applying what it sends to the handles of the scope it
/// runs for, and to the parent's lanes, plugin calls and worker.
pub(crate) struct JailServer<'a> {
    /// Runs the agents' tasks the jail sends.
    worker: &'a (dyn Worker + Sync),
    /// Runs the plugin actions and scopes no trigger child serves.
    plugin_calls: &'a (dyn PluginCalls + Sync),
    /// The lanes a place is taken on and a capacity read off; `None` where there are none.
    lanes: Option<&'a dyn LaneHost>,
    /// The clock a wait on a lane or a lifecycle command is timed on.
    clock: &'a (dyn Clock + Sync),
    /// The host the daemon opens its tool servers through, asked whether it holds the directory
    /// a worker task names as its tool mount; the default holds none.
    tools: &'a (dyn ToolHost + Sync),
    /// Where the cgroup leaves a jail asks for come from; the default makes none.
    leaves: &'a dyn RemoteLeaves,
    /// Resolves and stages the skills a jail's send declares, into the scope's scratch dir;
    /// `None` stages nothing.
    skills: Option<&'a dyn SkillStager>,
    /// Where the lines of a jail's command runner go; `None` drops them.
    output: Option<&'a dyn LogSink>,
    /// Says why the jail's process ended, asked when its link ends before it is done, and when
    /// the Start frame cannot be sent; `None` for a jail with no process of its own.
    ended: Option<&'a (dyn Fn() -> String + Sync)>,
}

impl std::fmt::Debug for JailServer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JailServer")
            .field("lanes", &self.lanes)
            .finish_non_exhaustive()
    }
}

/// The [`Down::Start`] frame of a [`Start`] the server only borrows, written as the variant of
/// [`Down`] it is.
#[derive(Serialize)]
enum StartFrame<'a> {
    Start(&'a Start),
}

/// Which handle a scope was set up through, so an exit for the other kind is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    /// The running trigger child's own.
    Trigger,
    /// A child of the plugin started for the one scope.
    Plugin,
}

/// A request to give a held place back: the request's id, and the signal its body ended on.
type Leaving = (u64, Signal);

/// What the receive loop keeps of the jail's ids, which only it reads.
struct Tables {
    /// The real id of each node the jail opened, by the jail's id.
    nodes: HashMap<u64, u64>,
    /// The real id of each node the jail opened and has not closed, with when it opened, oldest
    /// first.
    open: Vec<(u64, Instant)>,
    /// Where the thread that holds a taken place waits for its leave, by place.
    leaves: HashMap<u64, Sender<Leaving>>,
    /// Where the thread that holds a scope waits for its exit, by scope, with the id of the
    /// request that exits it.
    scopes: HashMap<u64, (ScopeKind, Sender<u64>)>,
    /// The number of the next place taken.
    next_place: u64,
    /// The number of the next scope entered.
    next_scope: u64,
}

impl Tables {
    /// The tables of a jail whose context holds `held` places already, which are numbered from 1.
    fn new(held: usize) -> Self {
        Self {
            nodes: HashMap::new(),
            open: Vec::new(),
            leaves: HashMap::new(),
            scopes: HashMap::new(),
            next_place: held as u64 + 1,
            next_scope: 1,
        }
    }

    /// The real id of the node the jail calls `child`: none for none, `own` for the scope's own,
    /// and the id the real handle gave the node the jail opened as `child` otherwise.
    fn real(&self, own: Option<u64>, child: Option<u64>) -> Result<Option<u64>, String> {
        match child {
            None => Ok(None),
            Some(OWN_NODE) => Ok(own),
            Some(id) => self.known(id).map(Some),
        }
    }

    /// The real id of the node the jail opened as `id`.
    fn known(&self, id: u64) -> Result<u64, String> {
        self.nodes
            .get(&id)
            .copied()
            .ok_or_else(|| format!("unknown trace node {id}"))
    }

    /// Asks the thread that holds the scope `scope`, entered through `kind`, to tear it down and
    /// answer the request `request`.
    fn exit(&mut self, scope: u64, kind: ScopeKind, request: u64) -> Result<(), String> {
        match self.scopes.remove(&scope) {
            Some((entered, exit)) if entered == kind && exit.send(request).is_ok() => Ok(()),
            _ => Err(format!("unknown scope {scope}")),
        }
    }
}

/// A place the jail asked for, with what the thread that waits for it and holds it needs.
struct Taking {
    /// The id of the request, which the place taken answers.
    id: u64,
    /// The place's number.
    number: u64,
    /// The lane.
    lane: String,
    /// The member whose pass it spends.
    member: String,
    /// The level and weight it waits at.
    place: Place,
    /// The real trace node the wait is opened under.
    node: Option<u64>,
    /// Where the jail's leave arrives.
    leaving: Receiver<Leaving>,
}

/// One serve: the handles it applies frames to, and the places the jail holds.
struct Serving<'a> {
    server: &'a JailServer<'a>,
    link: &'a dyn JailLink,
    ctx: &'a RunContext,
    /// A child of the context's stop, cancelled when serving ends, which cuts every wait a
    /// request is in the middle of.
    stop: StopToken,
    /// The places the jail holds, by number: those the context held when it started, and those
    /// it has taken since.
    places: Mutex<HashMap<u64, HeldPlace>>,
}

impl<'a> JailServer<'a> {
    /// A server over the parent's `worker`, `plugin_calls`, `lanes` and `clock`.
    #[must_use]
    pub(crate) fn new(
        worker: &'a (dyn Worker + Sync),
        plugin_calls: &'a (dyn PluginCalls + Sync),
        lanes: Option<&'a dyn LaneHost>,
        clock: &'a (dyn Clock + Sync),
    ) -> Self {
        Self {
            worker,
            plugin_calls,
            lanes,
            clock,
            tools: &NoToolHost,
            leaves: &NoLeaves,
            skills: None,
            output: None,
            ended: None,
        }
    }

    /// This server making the cgroup leaves a jail asks for through `leaves`.
    #[must_use]
    pub(crate) fn with_leaves(mut self, leaves: &'a dyn RemoteLeaves) -> Self {
        self.leaves = leaves;
        self
    }

    /// This server staging the skills a jail's send declares through `skills`, into the scratch
    /// dir of the scope it serves. With none, a send's skills are not staged.
    #[must_use]
    pub(crate) fn with_skills(mut self, skills: &'a dyn SkillStager) -> Self {
        self.skills = Some(skills);
        self
    }

    /// This server writing the lines a jail's command runner streams, which a jail sends as
    /// [`Event::Output`], to `output`: the sink the daemon's own command runner writes to. With
    /// none, such a line is dropped.
    #[must_use]
    pub(crate) fn with_output(mut self, output: &'a dyn LogSink) -> Self {
        self.output = Some(output);
        self
    }

    /// This server asking `ended` why the jail's process ended when its link ends before the
    /// jail is done, and failing the scope with that: with none, the link's end is the reason.
    #[must_use]
    pub(crate) fn with_ended(mut self, ended: &'a (dyn Fn() -> String + Sync)) -> Self {
        self.ended = Some(ended);
        self
    }

    /// This server asking `tools` which tool server directories the daemon holds open: the one
    /// directory outside the scope's binds a worker task of the jail may be granted.
    #[must_use]
    pub(crate) fn with_tools(mut self, tools: &'a (dyn ToolHost + Sync)) -> Self {
        self.tools = tools;
        self
    }

    /// Sends the jail `start`, then serves it until it is [`Done`]: each event it sends is
    /// applied to the handles of `ctx`, and each request is answered on a thread of its own, so
    /// a wait never holds another up. A watcher tells the jail when `ctx`'s stop flips. When the
    /// jail is done, or the scope fails, every place it holds is given back, every scope it
    /// entered is torn down and every wait it has open is cut.
    ///
    /// # Errors
    ///
    /// `Err` is why the scope failed: a frame that is no message of the set, a trace node, place
    /// or scope the jail never made or made twice, a place asked for with no lanes to take it
    /// on, a jail that cannot be reached (the reason `ended` gives when the server has one), or
    /// a link that ended before the jail was done. The
    /// failure is recorded on `ctx`'s trace node and the link is closed.
    pub(crate) fn serve(
        &self,
        link: &dyn JailLink,
        start: &Start,
        ctx: &RunContext,
    ) -> Result<Done, String> {
        if let Err(why) = link.send(&encode(&StartFrame::Start(start))) {
            // A jail whose process ended at once has the host's own reason for it; the send's
            // is only that the link is closed.
            let reason = self.ended.map_or_else(
                || format!("the jail cannot be started: {why}"),
                |ended| ended(),
            );
            return Err(failed(link, ctx, reason));
        }
        let held = (1..)
            .zip(&ctx.lanes_held)
            .map(|(number, held)| (number, held.place.clone()))
            .collect();
        let serving = &Serving {
            server: self,
            link,
            ctx,
            stop: ctx.stop.child(),
            places: Mutex::new(held),
        };
        let (ended, watching) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || serving.watch(&watching));
            let received = catch_unwind(AssertUnwindSafe(|| serving.receive(scope)));
            let outcome = match received {
                Ok(outcome) => outcome,
                Err(panic) => {
                    // Nothing is left to serve: cut every wait and end the jail's link, so
                    // the scope joins its threads and the panic goes on out of it.
                    serving.stop.stop();
                    link.close();
                    resume_unwind(panic)
                }
            };
            if let Err(why) = &outcome {
                failed(link, ctx, why.clone());
            }
            lock(&serving.places).clear();
            serving.stop.stop();
            drop(ended);
            outcome
        })
    }
}

/// Records that the scope failed for `why` on the trace node of `ctx`, closes `link` and gives
/// `why` back.
fn failed(link: &dyn JailLink, ctx: &RunContext, why: String) -> String {
    ctx.trace.failed(ctx.trace_node, why.clone());
    link.close();
    why
}

/// Closes the link when it drops during a panic, so a thread of the serve that panics ends the
/// jail's pending requests instead of leaving them to wait for an answer that never comes.
struct CloseOnPanic<'a>(&'a dyn JailLink);

impl Drop for CloseOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.close();
        }
    }
}

/// The answer to a request for an install the context's trigger does not serve.
fn unserved(install: &str, name: &str) -> String {
    format!("{install}.{name}: no plugin trigger serves this context")
}

impl Serving<'_> {
    /// Sends the jail `message`, which a link that is gone drops.
    fn send(&self, message: &Down) {
        let _ = self.link.send(&encode(message));
    }

    /// Answers the request `id` with `reply`.
    fn answer(&self, id: u64, reply: Reply) {
        self.send(&Down::Reply { id, reply });
    }

    /// Answers the request `id` with `reply`, whose frame carries `fds`.
    fn answer_fds(&self, id: u64, reply: Reply, fds: Vec<OwnedFd>) {
        let _ = self.link.send_fds(&encode(&Down::Reply { id, reply }), fds);
    }

    /// Tells the jail when the context's stop flips: a wind-down once it is wound down, an
    /// abandon once it is cancelled. Returns once the scope ends, which drops the sender
    /// of `ended`, or after the abandon.
    fn watch(&self, ended: &Receiver<()>) {
        let mut wound_down = false;
        loop {
            if !wound_down && self.ctx.stop.is_stopped() {
                self.send(&Down::Stop(StopKind::WindDown));
                wound_down = true;
            }
            if self.ctx.stop.is_cancelled() {
                self.send(&Down::Stop(StopKind::Abandon));
                return;
            }
            if let Err(RecvTimeoutError::Disconnected) = ended.recv_timeout(STOP_POLL) {
                return;
            }
        }
    }

    /// Reads frames until the jail is done, applying each as its kind says. However it ends, the
    /// trace nodes the jail left open are closed first.
    fn receive<'s, 'e>(&'e self, scope: &'s Scope<'s, 'e>) -> Result<Done, String> {
        let mut tables = Tables::new(self.ctx.lanes_held.len());
        let outcome = self.frames(scope, &mut tables);
        self.close_open(&mut tables);
        outcome
    }

    /// Closes every trace node the jail opened and left open as [`NodeStatus::Killed`], newest
    /// first.
    fn close_open(&self, tables: &mut Tables) {
        let now = self.server.clock.now();
        while let Some((id, opened)) = tables.open.pop() {
            let elapsed = now.saturating_duration_since(opened).as_millis();
            let elapsed_ms = u64::try_from(elapsed).unwrap_or(u64::MAX);
            self.ctx
                .trace
                .closed(id, NodeStatus::Killed, elapsed_ms, None, None, None, None);
        }
    }

    /// Reads and applies frames until the jail is done or the serve fails.
    fn frames<'s, 'e>(
        &'e self,
        scope: &'s Scope<'s, 'e>,
        tables: &mut Tables,
    ) -> Result<Done, String> {
        loop {
            let Some(frame) = self.link.recv() else {
                return Err(self.server.ended.map_or_else(
                    || "the jail's link ended before it was done".to_owned(),
                    |ended| ended(),
                ));
            };
            let up: Up =
                decode(&frame.bytes).map_err(|why| format!("a frame outside the set: {why}"))?;
            match up {
                Up::Event(event) => self.event(tables, event)?,
                Up::Ask { id, ask } => self.ask(scope, tables, id, ask)?,
                Up::Done(done) => return Ok(*done),
            }
        }
    }

    /// The place the jail holds as `number`.
    fn place(&self, number: u64) -> Result<HeldPlace, String> {
        lock(&self.places)
            .get(&number)
            .cloned()
            .ok_or_else(|| format!("unknown place {number}"))
    }

    /// Applies `event` to the context's handles.
    fn event(&self, tables: &mut Tables, event: Event) -> Result<(), String> {
        let ctx = self.ctx;
        match event {
            Event::Opened {
                id,
                parent,
                kind,
                label,
                detail,
            } => {
                if id == OWN_NODE || tables.nodes.contains_key(&id) {
                    return Err(format!("trace node {id} is opened twice"));
                }
                let parent = tables.real(ctx.trace_node, parent)?;
                let real = ctx.trace.opened(parent, kind, label, detail);
                tables.nodes.insert(id, real);
                tables.open.push((real, self.server.clock.now()));
            }
            Event::Closed {
                id,
                status,
                elapsed_ms,
                out,
                cost,
                turns,
                tokens,
            } => {
                let id = tables.known(id)?;
                tables.open.retain(|(open, _)| *open != id);
                ctx.trace
                    .closed(id, status, elapsed_ms, out, cost, turns, tokens);
            }
            Event::Failed { id, error } => {
                ctx.trace.failed(tables.real(ctx.trace_node, id)?, error);
            }
            Event::Relabeled { id, label } => {
                ctx.trace.relabeled(tables.known(id)?, label);
            }
            Event::Said { parent, text } => {
                ctx.trace.said(tables.real(ctx.trace_node, parent)?, text);
            }
            Event::Report(report) => match report {
                ReportEvent::StepEntered { breadcrumb } => ctx.report.step_entered(&breadcrumb),
                ReportEvent::AgentFinished {
                    turns,
                    tokens,
                    cost,
                } => ctx.report.agent_finished(turns, tokens, cost),
                ReportEvent::RunQueueWaiting { queue } => ctx.report.run_queue_waiting(&queue),
                ReportEvent::RunQueueEntered => ctx.report.run_queue_entered(),
                ReportEvent::ServiceError { reason } => ctx.report.service_error(&reason),
            },
            Event::Log { stream, line, node } => {
                let node = tables.real(ctx.trace_node, node)?;
                ctx.log.write_line_tagged(stream, &line, node);
            }
            Event::Captured { stream, line, node } => {
                let node = tables.real(ctx.trace_node, node)?;
                if let Some(capture) = &ctx.captured_output {
                    capture.sink.write_line_tagged(stream, &line, node);
                }
            }
            Event::Output { stream, line, node } => {
                let node = tables.real(ctx.trace_node, node)?;
                if let Some(output) = self.server.output {
                    output.write_line_tagged(stream, &line, node);
                }
            }
            Event::Mask(texts) => {
                for text in texts.iter() {
                    ctx.mask.add(text);
                }
            }
            Event::StepAside { place } => self.place(place)?.step_aside(),
            Event::Deferred(actions) => send_deferred(ctx, actions),
        }
        Ok(())
    }

    /// Answers `ask`, request `id`, on a thread of the scope of its own when it may block.
    fn ask<'s, 'e>(
        &'e self,
        scope: &'s Scope<'s, 'e>,
        tables: &mut Tables,
        id: u64,
        ask: Ask,
    ) -> Result<(), String> {
        let ctx = self.ctx;
        let own = ctx.trace_node;
        match ask {
            Ask::Machine => self.reply(scope, id, move || Reply::Text(ctx.report.machine())),
            Ask::ReadLine { prompt } => self.reply(scope, id, move || {
                Reply::Text(ctx.report.read_line(&prompt, &self.stop))
            }),
            Ask::TryWriteLine { stream, line, node } => {
                let node = tables.real(own, node)?;
                self.reply(scope, id, move || {
                    let written = ctx.log.try_write_line_tagged(stream, &line, node);
                    Reply::Written(written.map_err(|err| err.to_string()))
                });
            }
            Ask::Take {
                lane,
                member,
                place,
                node,
            } => {
                if self.server.lanes.is_none() {
                    return Err(format!(
                        "a place on {lane} asked for with no lanes to take it on"
                    ));
                }
                let node = tables.real(own, node)?;
                let number = tables.next_place;
                tables.next_place += 1;
                let (leave, leaving) = mpsc::channel();
                tables.leaves.insert(number, leave);
                let taking = Taking {
                    id,
                    number,
                    lane,
                    member,
                    place,
                    node,
                    leaving,
                };
                scope.spawn(move || {
                    let _closing = CloseOnPanic(self.link);
                    self.hold(taking);
                });
            }
            Ask::Leave { place, signal } => match tables.leaves.remove(&place) {
                Some(leave) if leave.send((id, signal)).is_ok() => {}
                _ => return Err(format!("unknown place {place}")),
            },
            Ask::StepBack { place } => {
                let place = self.place(place)?;
                self.reply(scope, id, move || {
                    let mut waited = false;
                    let held = place.step_back(|| waited = true);
                    Reply::Stepped { held, waited }
                });
            }
            Ask::Lifecycle {
                action,
                name,
                wait,
                timeout,
            } => self.reply(scope, id, move || {
                let outcome = ctx.control.lifecycle(
                    action,
                    &name,
                    wait,
                    timeout,
                    self.server.clock,
                    &self.stop,
                );
                Reply::Lifecycle(outcome)
            }),
            Ask::IsStopping => self.reply(scope, id, move || {
                Reply::Flag(ctx.control.is_stopping(&ctx.stop))
            }),
            Ask::Quit => self.reply(scope, id, move || {
                Reply::Requested(ctx.report.quit_requested())
            }),
            Ask::Reload => self.reply(scope, id, move || {
                Reply::Requested(ctx.report.reload_requested())
            }),
            Ask::SetCapacity { queue, capacity } => self.reply(scope, id, move || {
                ctx.report.queue_capacity_requested(&queue, capacity);
                Reply::Ack
            }),
            Ask::GetCapacity { queue } => self.reply(scope, id, move || {
                Reply::Capacity(self.server.lanes.and_then(|lanes| lanes.capacity(&queue)))
            }),
            Ask::NextBranch => self.reply(scope, id, move || {
                Reply::Token(ctx.next_branch_token().as_str().to_owned())
            }),
            Ask::NextSession => self.reply(scope, id, move || Reply::Count(ctx.next_session())),
            Ask::DrainInbox => self.reply(scope, id, move || Reply::Messages(ctx.inbox.drain())),
            Ask::TriggerServes { install } => {
                self.reply(scope, id, move || Reply::Flag(ctx.actions.serves(&install)));
            }
            Ask::TriggerCall {
                install,
                action,
                args,
            } => {
                if ctx.actions.serves(&install) {
                    self.reply(scope, id, move || {
                        Reply::Action(ctx.actions.call(&install, &action, args))
                    });
                } else {
                    self.answer(id, Reply::Action(Err(unserved(&install, &action))));
                }
            }
            Ask::TriggerEnter {
                install,
                withable,
                args,
            } => {
                if ctx.actions.serves(&install) {
                    self.enter(scope, tables, id, ScopeKind::Trigger, move || {
                        ctx.actions.enter(&install, &withable, args)
                    });
                } else {
                    self.answer(id, Reply::Scope(Err(unserved(&install, &withable))));
                }
            }
            Ask::TriggerExit { scope } => tables.exit(scope, ScopeKind::Trigger, id)?,
            Ask::PluginCall {
                install,
                action,
                args,
                frame,
            } => {
                let node = tables.real(own, frame.node)?;
                self.reply(scope, id, move || {
                    // What the body sent is only asked for; the daemon's own record of the
                    // scope is what the call runs under.
                    let sent = self.call_context(frame, node);
                    let ended = self.server.plugin_calls.call_jailed(
                        &install,
                        &action,
                        args,
                        &sent,
                        &self.scoped(node),
                    );
                    Reply::Action(ended)
                });
            }
            Ask::PluginEnter {
                install,
                withable,
                args,
                frame,
            } => {
                let node = tables.real(own, frame.node)?;
                self.enter(scope, tables, id, ScopeKind::Plugin, move || {
                    let sent = self.call_context(frame, node);
                    self.server.plugin_calls.enter_jailed(
                        &install,
                        &withable,
                        args,
                        &sent,
                        &self.scoped(node),
                    )
                });
            }
            Ask::PluginExit { scope } => tables.exit(scope, ScopeKind::Plugin, id)?,
            Ask::Worker(task) => {
                let parent = tables.real(own, task.trace_parent)?;
                self.reply(scope, id, move || {
                    let task = self.worker_task(*task, parent);
                    // The one directory outside the scope's binds a task may be granted is the
                    // mount of a tool server this daemon has open, which only the host knows.
                    let tools_dir = task
                        .tools
                        .as_ref()
                        .map(|mount| mount.dir.as_path())
                        .filter(|dir| self.server.tools.holds(dir));
                    Reply::Ran(self.server.worker.run_jailed(
                        &task,
                        &self.scoped(parent),
                        tools_dir,
                    ))
                });
            }
            Ask::DaemonCall(request) => self.reply(scope, id, move || {
                Reply::Daemon(
                    ctx.report
                        .daemon_call(DaemonTarget::Local, &request, &self.stop),
                )
            }),
            Ask::LeafEnter {
                token,
                memory,
                swap,
            } => {
                scope.spawn(move || {
                    let _closing = CloseOnPanic(self.link);
                    match self.server.leaves.enter(&token, (memory, swap)) {
                        Ok(Some(grant)) => self.answer_fds(
                            id,
                            Reply::Leaf(Ok(Some(grant.number))),
                            vec![grant.procs],
                        ),
                        Ok(None) => self.answer(id, Reply::Leaf(Ok(None))),
                        Err(why) => self.answer(id, Reply::Leaf(Err(why))),
                    }
                });
            }
            Ask::LeafLeft { leaf } => self.reply(scope, id, move || {
                Reply::Left(self.server.leaves.left(leaf))
            }),
            Ask::LeafReleased { leaf } => self.reply(scope, id, move || {
                Reply::Released(self.server.leaves.released(leaf))
            }),
            Ask::StageSkills {
                worker_kind,
                skills,
            } => self.reply(scope, id, move || {
                // Into the serving scope's scratch dir, and the daemon's run log. The dir goes
                // back to a jail whose working directory is not the daemon's, so it is sent
                // absolute, as the snapshot's scratch dir is.
                let staged = RunContext {
                    scratch_dir: absolute(&ctx.scratch_dir),
                    ..ctx.clone()
                };
                Reply::Staged(
                    self.server
                        .skills
                        .and_then(|stager| stager.stage_skills(&worker_kind, &skills, &staged)),
                )
            }),
        }
        Ok(())
    }

    /// Answers the request `id` with what `work` gives, on a thread of the scope of its own.
    fn reply<'s, 'e>(
        &'e self,
        scope: &'s Scope<'s, 'e>,
        id: u64,
        work: impl FnOnce() -> Reply + Send + 's,
    ) {
        scope.spawn(move || {
            let _closing = CloseOnPanic(self.link);
            self.answer(id, work());
        });
    }

    /// Waits for the place `taking` names and holds it until the jail leaves it, answering the
    /// request that took it once it is held, and the one that leaves once it is given back.
    fn hold(&self, taking: Taking) {
        let Taking {
            id,
            number,
            lane,
            member,
            place,
            node,
            leaving,
        } = taking;
        let Some(lanes) = self.server.lanes else {
            self.answer(id, Reply::Taken(None));
            return;
        };
        let ctx = self.scoped(node);
        let mut left = None;
        let held = lanes.hold(
            &lane,
            &member,
            place,
            self.stop.child(),
            &ctx,
            self.server.clock,
            Box::new(|held| {
                lock(&self.places).insert(number, held);
                self.answer(id, Reply::Taken(Some(number)));
                let signal = match leaving.recv() {
                    Ok((request, signal)) => {
                        left = Some(request);
                        signal
                    }
                    Err(_) => Signal::Fault("the jail ended while it held the place".to_owned()),
                };
                lock(&self.places).remove(&number);
                signal
            }),
        );
        match (held, left) {
            (None, _) => {
                // A cancel cut the wait (a drain only waits on): cancel the jail's mirror
                // first. Frames are read in order, so it is cancelled before the jail's `hold`
                // gives `None`, and a run that reads its stop then (§17.6) never races the
                // watcher, which only polls.
                if ctx.stop.is_cancelled() {
                    self.send(&Down::Stop(StopKind::Abandon));
                }
                self.answer(id, Reply::Taken(None));
            }
            (Some(_), Some(request)) => self.answer(request, Reply::Ack),
            (Some(_), None) => {}
        }
    }

    /// Sets up a scope with `make` on a thread of the scope of its own, which keeps it until the
    /// jail exits it, or the serve ends and it is torn down. Answers the request `id` with the
    /// scope's number, or with why it could not be set up.
    fn enter<'s, 'e>(
        &'e self,
        scope: &'s Scope<'s, 'e>,
        tables: &mut Tables,
        id: u64,
        kind: ScopeKind,
        make: impl FnOnce() -> Result<Box<dyn PluginScope>, String> + Send + 's,
    ) {
        let number = tables.next_scope;
        tables.next_scope += 1;
        let (exit, exiting) = mpsc::channel();
        tables.scopes.insert(number, (kind, exit));
        scope.spawn(move || {
            let _closing = CloseOnPanic(self.link);
            match make() {
                Err(why) => self.answer(id, Reply::Scope(Err(why))),
                Ok(entered) => {
                    self.answer(id, Reply::Scope(Ok(number)));
                    match exiting.recv() {
                        Ok(request) => self.answer(request, Reply::Exited(entered.exit())),
                        Err(_) => {
                            let _ = entered.exit();
                        }
                    }
                }
            }
        });
    }

    /// A copy of the context under the trace node `node`, whose stop is this serve's.
    fn scoped(&self, node: Option<u64>) -> RunContext {
        RunContext {
            trace_node: node,
            stop: self.stop.clone(),
            ..self.ctx.clone()
        }
    }

    /// [`scoped`](Self::scoped) under the node `node`, with the directory, token, environment,
    /// confinement and backing store `frame` carries.
    fn call_context(&self, frame: CallFrame, node: Option<u64>) -> RunContext {
        RunContext {
            working_dir: frame.working_dir,
            run_token: RunToken::new(frame.run_token),
            extra_env: frame.extra_env,
            sandbox: frame.sandbox,
            backing_store: frame.backing_store,
            ..self.scoped(node)
        }
    }

    /// The task `task` as the worker takes it: the run's trace handle and inbox, and the capture
    /// sink tagged with `parent`, the real node the task's agent runs under.
    fn worker_task(&self, task: WireTask, parent: Option<u64>) -> WorkerTask {
        let ctx = self.ctx;
        WorkerTask {
            agent_name: task.agent_name,
            worker_kind: task.worker_kind,
            prompt: task.prompt,
            working_dir: task.working_dir,
            run_token: task.run_token,
            extra_env: task.extra_env,
            granted_dirs: task.granted_dirs,
            scratch_dir: task.scratch_dir,
            read_only_carveouts: task.read_only_carveouts,
            read_only_paths: task.read_only_paths,
            skill_staging_dir: task.skill_staging_dir,
            sandbox: task.sandbox,
            sandbox_context: task.sandbox_context,
            log_capture: ctx
                .captured_output
                .as_ref()
                .filter(|_| task.captured)
                .map(|capture| capture.with_node(parent)),
            trace: task.traced.then(|| ctx.trace.clone()),
            trace_parent: parent,
            inbox: ctx.inbox.clone(),
            claim: task.claim,
            service_name: task.service_name,
            session: task.session,
            reply: task.reply,
            made: task.made,
            tools: task.tools,
        }
    }
}
