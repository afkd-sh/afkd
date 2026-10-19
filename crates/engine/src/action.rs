//! The plugin-action seam (lang-v2 §13.8, §16.3): how code reaches the plugin whose
//! action it calls.
//!
//! A `kanban.move_to(card, "In Progress", at=.top)` is one request to that plugin. The
//! engine knows neither the wire nor the manifest, and an action goes one of two ways:
//!
//! - **Over the service's trigger child.** A plugin trigger stamps a [`PluginActions`] onto
//!   the [`RunContext`](crate::context::RunContext) of every attempt and hook it runs, and
//!   an action of the plugin it [`serves`](PluginActions::serves) is sent over its running
//!   child.
//! - **To a child for that one call.** Every other action goes through the interpreter's
//!   [`PluginCalls`], which starts the plugin for the call under the calling context's
//!   sandbox, env and working dir, and ends it after the reply.
//!
//! Everywhere a trigger stamps nothing, the context carries [`ActionHandle::noop`], which
//! serves no plugin.
//!
//! A plugin's withable (lang-v2 §15.2) takes the same two routes: `with kanban.lock(card)
//! { … }` asks the plugin to set the scope up before the block and returns a
//! [`PluginScope`], which asks it to tear the scope down after. On the second route the
//! child is started for the scope and lives for the whole block.
//!
//! It also defines [`PostRun`], the facts of the attempt that decided a run's outcome,
//! which a post-run hook's context carries for its `outcome` parameter (§12.6, §13.8).

use std::sync::Arc;
use std::time::Duration;

use afkd_lang::Value;

use crate::context::RunContext;

/// How a plugin action call ended, when the plugin answered it or the wire failed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionEnd {
    /// The plugin did the action.
    pub ok: bool,
    /// Why not: the plugin's own text, or the wire's; empty when ok.
    pub error: String,
    /// The call's wall-clock span, request to reply.
    pub duration: Duration,
}

/// A plugin scope that is set up: what tears it down (lang-v2 §15.2).
pub trait PluginScope {
    /// Ask the plugin to tear the scope down. `Err` is the teardown's failure, worded in
    /// full: `<install>.<withable> teardown: <why>`.
    fn exit(self: Box<Self>) -> Result<(), String>;
}

/// The plugin a trigger's attempts and hooks reach over its running child (lang-v2 §16.3).
///
/// `Err` is a fault of the config the checker could not see — an action the plugin does
/// not declare, an argument that binds to no parameter or has the wrong type
/// — and fails the call site. A refusal or a broken wire is an [`ActionEnd`] that is not
/// ok: the call's `<leaf>.Error`, which the code may use; an ok one is `nil`.
pub trait PluginActions: Send + Sync {
    /// Whether plugin `install`'s actions go to this handle rather than to a child of
    /// their own: true only for the plugin whose trigger stamped it.
    fn serves(&self, install: &str) -> bool;

    /// Call `action` of plugin `install` with `args`, in written order, each named or
    /// positional. `action` is the plugin's own name for it, never a file's alias.
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String>;

    /// Ask plugin `install` to set up the scope of its withable `withable` with `args`, as
    /// [`call`](Self::call) takes them. `Err` is the setup's failure, worded in full:
    /// `<install>.<withable>: <why>`, a refusal and a broken wire alike.
    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String>;
}

/// The [`PluginActions`] wherever no plugin trigger runs the code: it serves no plugin.
struct NoActions;

impl PluginActions for NoActions {
    fn serves(&self, _install: &str) -> bool {
        false
    }

    /// Unreached: the evaluator sends an action this handle does not serve to
    /// [`PluginCalls`]. Answered as a fault rather than a panic.
    fn call(
        &self,
        install: &str,
        action: &str,
        _args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        Err(format!(
            "{install}.{action}: no plugin trigger serves this context"
        ))
    }

    /// Unreached, as [`call`](Self::call) is.
    fn enter(
        &self,
        install: &str,
        withable: &str,
        _args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        Err(format!(
            "{install}.{withable}: no plugin trigger serves this context"
        ))
    }
}

/// The value carried in the [`RunContext`](crate::context::RunContext): a shared
/// [`PluginActions`]. Cloned freely, so the context's `..self.clone()` builders carry it.
#[derive(Clone)]
pub struct ActionHandle(Arc<dyn PluginActions>);

impl std::fmt::Debug for ActionHandle {
    /// A placeholder for the trait object, which is not `Debug`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ActionHandle(<plugin-actions>)")
    }
}

impl ActionHandle {
    /// The context default: it serves no plugin, and every value fails naming where
    /// values are read.
    pub fn noop() -> Self {
        Self(Arc::new(NoActions))
    }

    /// A handle forwarding to `actions`.
    pub fn new(actions: Arc<dyn PluginActions>) -> Self {
        Self(actions)
    }

    /// Forward [`PluginActions::serves`].
    pub fn serves(&self, install: &str) -> bool {
        self.0.serves(install)
    }

    /// Forward [`PluginActions::call`].
    pub fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        self.0.call(install, action, args)
    }

    /// Forward [`PluginActions::enter`].
    pub fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        self.0.enter(install, withable, args)
    }
}

/// Plugin actions outside the service's own trigger child (lang-v2 §16.3): each call is
/// one child of the plugin, started for it and ended after its reply.
///
/// Takes the calling [`RunContext`], as [`CommandRunner`](crate::command::CommandRunner)
/// does, so the child runs under the context's sandbox, env and working dir and in its
/// run's process group.
/// `Err` and [`ActionEnd`] split as for [`PluginActions::call`].
///
/// A withable's scope is one child too, started at [`enter`](Self::enter) and ended when
/// its [`PluginScope`] exits, so it lives for the whole block.
pub trait PluginCalls {
    /// Call `action` of plugin `install` with `args`, in written order, from `ctx`.
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String>;

    /// Set up the scope of withable `withable` of plugin `install` with `args`, from `ctx`,
    /// as [`PluginActions::enter`] does.
    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String>;
}

/// The default [`PluginCalls`]: every call faults, naming the action.
///
/// The seam is only wired in the app, so an interpreter built without it (a unit test,
/// a headless embedding) never *succeeds* a call it could not have made — the shape
/// [`ManualTrigger`](crate::trigger::ManualTrigger)/[`NoopReporter`](crate::report::NoopReporter)
/// take for their own "nothing is wired here" defaults.
pub struct NoPluginCalls;

impl PluginCalls for NoPluginCalls {
    fn call(
        &self,
        install: &str,
        action: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<ActionEnd, String> {
        Err(format!(
            "{install}.{action}: plugin actions are not available here"
        ))
    }

    fn enter(
        &self,
        install: &str,
        withable: &str,
        _args: Vec<(Option<String>, Value)>,
        _ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        Err(format!(
            "{install}.{withable}: plugin withables are not available here"
        ))
    }
}

/// What a post-run hook's context carries for its `outcome` parameter (§12.6, §13.8),
/// a `core.Outcome`'s facts: the hook's verdict, and the attempt that decided it, as
/// [`RunFacts::post_run`](crate::step::RunFacts::post_run) takes them. Cost and turns are
/// not among them: they live on the replies of the sends that spent them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRun {
    /// Whether the run went well: `true` for `on_done` and `on_park`, `false` for
    /// `on_fail`.
    pub ok: bool,
    /// The deciding attempt's wall-clock duration.
    pub duration: Duration,
    /// Why it did not go well: the run's fault, or `failed` when it failed with none;
    /// empty when ok.
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_noop_handle_serves_no_plugin() {
        let noop = ActionHandle::noop();
        assert!(!noop.serves("@acme/kanban"));
        let args = vec![(None, Value::Str("In Progress — 進行中".into()))];
        let err = noop
            .call("@acme/kanban", "move_to", args)
            .expect_err("no trigger child to call over");
        assert_eq!(
            err,
            "@acme/kanban.move_to: no plugin trigger serves this context"
        );
        let card = vec![(None, Value::Str("kanban:42 — 看板".into()))];
        let Err(err) = noop.enter("@acme/kanban", "lock", card) else {
            panic!("no trigger child to set a scope up over");
        };
        assert_eq!(
            err,
            "@acme/kanban.lock: no plugin trigger serves this context"
        );
    }

    #[test]
    fn the_unwired_per_call_seam_faults_rather_than_succeeding() {
        let ctx = RunContext::new("/work", "/scratch", crate::context::RunToken::new("run-1"));
        let err = NoPluginCalls
            .call("@acme/kanban", "note", Vec::new(), &ctx)
            .expect_err("nothing is wired");
        assert_eq!(
            err,
            "@acme/kanban.note: plugin actions are not available here"
        );
        let Err(err) = NoPluginCalls.enter("@acme/kanban", "lock", Vec::new(), &ctx) else {
            panic!("nothing is wired");
        };
        assert_eq!(
            err,
            "@acme/kanban.lock: plugin withables are not available here"
        );
    }
}
