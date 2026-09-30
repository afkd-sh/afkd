//! The plugin-action seam (lang-v2 §13.8, §16.3): how code in a trigger hook reaches the
//! plugin that provides its service's trigger.
//!
//! A hook's `kanban.move_to(card, "In Progress", at=top)` is one request over that plugin's
//! wire, and `kanban.me` a value its handshake supplied. The engine knows neither the
//! wire nor the manifest: the trigger that runs a hook stamps a [`PluginActions`] onto the
//! hook's [`RunContext`](crate::context::RunContext), and the evaluator calls through it.
//! Everywhere else the context carries [`ActionHandle::noop`], which refuses every call, so
//! an action written outside a hook fails the run with a sentence naming the rule.
//!
//! It also defines [`PostRun`], the facts of the attempt that decided a run's outcome,
//! which a post-run hook's context carries for its `outcome` parameter (§12.6, §13.8).

use std::sync::Arc;
use std::time::Duration;

use afkd_lang::Value;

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

/// The plugin a hook's actions and values go to (lang-v2 §16.3).
///
/// `Err` is a fault of the config the checker could not see — an action or value the
/// plugin does not declare, an argument that binds to no parameter or has the wrong type,
/// another plugin's action — and fails the hook. A refusal or a broken wire is an
/// [`ActionEnd`] that is not ok: the call's `afkd.Result`, which the code may use.
pub trait PluginActions: Send + Sync {
    /// Call `action` of plugin `install` with `args`, in written order, each named or
    /// positional. `action` is the plugin's own name for it, never a file's alias.
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String>;

    /// Value `name` of plugin `install`.
    fn value(&self, install: &str, name: &str) -> Result<Value, String>;
}

/// The [`PluginActions`] everywhere but a trigger hook: nothing to call.
struct NoActions;

/// Why an action or value outside a trigger hook fails.
fn outside(install: &str, member: &str) -> String {
    format!(
        "{install}.{member}: a plugin's actions and values run only in the trigger hooks of a service its trigger kind runs (lang-v2 §13.8)"
    )
}

impl PluginActions for NoActions {
    fn call(
        &self,
        install: &str,
        action: &str,
        _args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        Err(outside(install, action))
    }

    fn value(&self, install: &str, name: &str) -> Result<Value, String> {
        Err(outside(install, name))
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
    /// The context default: every call and value fails, naming where they run.
    pub fn noop() -> Self {
        Self(Arc::new(NoActions))
    }

    /// A handle forwarding to `actions`.
    pub fn new(actions: Arc<dyn PluginActions>) -> Self {
        Self(actions)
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

    /// Forward [`PluginActions::value`].
    pub fn value(&self, install: &str, name: &str) -> Result<Value, String> {
        self.0.value(install, name)
    }
}

/// What a post-run hook's context carries for its `outcome` parameter (§12.6, §13.8),
/// an `afkd.Outcome`'s facts: the hook's verdict, and the attempt that decided it, as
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
    fn the_noop_handle_refuses_actions_and_values_naming_the_rule() {
        let noop = ActionHandle::noop();
        let args = vec![(None, Value::Str("In Progress — 進行中".into()))];
        let err = noop
            .call("@acme/kanban", "move_to", args)
            .expect_err("no plugin outside a hook");
        assert_eq!(
            err,
            "@acme/kanban.move_to: a plugin's actions and values run only in the trigger hooks of a service its trigger kind runs (lang-v2 §13.8)"
        );
        let err = noop
            .value("@acme/kanban", "me")
            .expect_err("no value either");
        assert!(err.starts_with("@acme/kanban.me: "), "{err}");
    }
}
