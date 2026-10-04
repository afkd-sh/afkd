//! Agent sends (lang-v2 §9.3): `agent <- prompt`, run as the interpreter's own
//! `run_agent`, its outcome its kind's reply (`claude.Reply`, `codex.Reply`, `<leaf>.Reply`);
//! and sends on a session value (§9.5), `chat <- prompt`, the same send continuing the
//! session's conversation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use afkd_lang::ast::DefKind;
use afkd_lang::ir::{DefRef, Expr};
use afkd_lang::Value;

use super::frame::Frame;
use super::value::{dollars, Reply, Session, Val};
use super::{expected, ms, spelled, Evaluator, Fault};
use crate::context::RunContext;
use crate::interp::AgentEnd;
use crate::sync::lock;
use crate::worker::RunOutcome;

impl Evaluator<'_, '_> {
    /// `agent <- prompt` or `session <- prompt`: the target, then the prompt, evaluated,
    /// and the send as an `Agent` node, a session's once its conversation's turn comes.
    /// Its outcome is a reply, never a fault of its own, but for a stop that came while
    /// it waited its turn.
    pub(super) fn send(
        &self,
        frame: &mut Frame,
        agent: &Expr,
        prompt: &Expr,
        ctx: &RunContext,
    ) -> Result<Val, Fault> {
        let (identity, session) = match self.eval(frame, agent, ctx)? {
            Val::Def(DefRef {
                kind: DefKind::Agent,
                identity,
            }) => (identity, None),
            Val::Session(session) => (session.agent.clone(), Some(*session)),
            other => {
                let wanted = "an agent or a session";
                return Err(frame.fault(expected("a send's target", wanted, &other)));
            }
        };
        let prompt = self.text(frame, prompt, ctx)?;
        let sent = match session {
            None => self.seams.interp.send(&identity, prompt, None, ctx),
            Some(Session { key, .. }) => {
                let gate = self.gate(&identity, &key);
                let _turn = lock(&gate);
                if ctx.stop.is_cancelled() {
                    return Err(frame.fault("stopped"));
                }
                self.seams.interp.send(&identity, prompt, Some(key), ctx)
            }
        };
        self.fold_usage(sent.cost, sent.turns, sent.tokens);
        let duration_ms = ms(sent.elapsed);
        let error = match sent.end {
            AgentEnd::Ran {
                outcome:
                    Ok(RunOutcome::Finished {
                        turns,
                        cost,
                        text,
                        session,
                        fields,
                        ..
                    }),
                ..
            } => {
                return Ok(Val::Reply(Box::new(Reply {
                    failure: String::new(),
                    ok: true,
                    text,
                    duration_ms,
                    error: String::new(),
                    cost: dollars(cost.unwrap_or(0.0)),
                    turns: i64::from(turns.unwrap_or(0)),
                    session: session.unwrap_or_default(),
                    fields: vals(&fields),
                })))
            }
            AgentEnd::Ran {
                outcome: Ok(outcome),
                timeout,
            } => unfinished(&outcome, timeout),
            AgentEnd::Ran {
                outcome: Err(error),
                ..
            }
            | AgentEnd::NotRun(error) => error,
        };
        Ok(Val::Reply(Box::new(Reply {
            failure: format!("agent {identity} did not finish: {error}"),
            ok: false,
            text: String::new(),
            duration_ms,
            error,
            cost: dollars(0.0),
            turns: 0,
            session: String::new(),
            fields: vals(&sent.blank_fields),
        })))
    }

    /// The gate of the conversation `key` with agent `agent`, made on its first send.
    fn gate(&self, agent: &str, key: &str) -> Arc<Mutex<()>> {
        let mut gates = lock(&self.sessions);
        let gate = gates
            .entry((agent.to_string(), key.to_string()))
            .or_default();
        Arc::clone(gate)
    }
}

/// A kind's extra reply fields as run-time values.
fn vals(fields: &BTreeMap<String, Value>) -> BTreeMap<String, Val> {
    fields
        .iter()
        .map(|(name, value)| (name.clone(), Val::from_value(value)))
        .collect()
}

/// Why a run that did not finish did not, in v1's narration words.
fn unfinished(outcome: &RunOutcome, timeout: std::time::Duration) -> String {
    match outcome {
        RunOutcome::Unfinished => "stopped at its turn limit".to_string(),
        RunOutcome::CutShort => format!("timed out after {}", spelled(timeout)),
        RunOutcome::Abandoned { pending } => {
            let noun = if *pending == 1 { "task" } else { "tasks" };
            format!("ended with {pending} background {noun} running")
        }
        RunOutcome::NoReply | RunOutcome::Finished { .. } => "no reply".to_string(),
    }
}
