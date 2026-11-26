//! The plugin-action seam (reference §13.5, §13.8): how code reaches the plugin whose
//! action or withable it calls. An action of the plugin whose trigger stamped a
//! [`PluginActions`] on the context goes over that running child; every other one goes
//! through the interpreter's [`PluginCalls`], which starts the plugin for that one call
//! or scope. An action's call gives its `<leaf>.Error?`, or, for an action whose manifest
//! names what it `returns`, the handle, the list of handles or the value it [`Made`]. Also
//! [`PostRun`], the facts a post-run hook's `outcome` is made of.

use std::sync::Arc;
use std::time::Duration;

use afkd_lang::{Secrets, Value};
use serde::{Deserialize, Serialize};

use crate::context::RunContext;
use crate::payload::Item;

/// How a plugin action call ended, when the plugin answered it or the wire failed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionEnd {
    /// The plugin did the action.
    pub ok: bool,
    /// Why not: the plugin's own text, or the wire's; empty when ok.
    pub error: String,
    /// What the call gives besides its error.
    pub made: Made,
    /// The call's wall-clock span, request to reply.
    pub duration: Duration,
    /// The text of each plugin struct's `secret` field the call's arguments and its reply
    /// held, which the run masks from then on (reference §13.3).
    pub secrets: Secrets,
}

/// What a plugin action's call gives besides its error, which its manifest's `returns`
/// decides (reference §13.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Made {
    /// The action names no `returns`: the call gives `nil`, or its `<leaf>.Error`.
    Nothing,
    /// The action returns a handle: the call gives `Ok` of the handle the plugin made, or
    /// `Err` of its `<leaf>.Error`. `Some` only when the call was ok.
    Handle(Option<Item>),
    /// The action returns a list of handles: the call gives `Ok` of the handles the plugin
    /// made, in its order, or `Err` of its `<leaf>.Error`. `Some` only when the call was ok.
    Handles(Option<Vec<Item>>),
    /// The action returns a value of any type a manifest writes, a `str`, a `list[str]` or one
    /// of the plugin's enums or structs, or a `T?` that came back `nil`, a handle's among them:
    /// the call gives `Ok` of the value the plugin answered, or `Err` of its `<leaf>.Error`.
    /// `Some` only when the call was ok.
    Value(Option<Value>),
}

/// A plugin scope that is set up: what tears it down (reference §13.8).
pub trait PluginScope {
    /// Asks the plugin to tear the scope down.
    ///
    /// # Errors
    ///
    /// `Err` is the teardown's failure, worded in full: `<install>.<withable> teardown: <why>`.
    fn exit(self: Box<Self>) -> Result<(), String>;
}

/// The plugin a trigger's attempts and hooks reach over its running child (reference §13.5).
///
/// The plugin a trigger's attempts and hooks reach over its running child. `Err` is a
/// config fault the checker could not see and fails the call site; a refusal or a broken
/// wire is an [`ActionEnd`] that is not ok, the call's `<leaf>.Error`, and an ok one carries
/// the handle a returning action made.
pub trait PluginActions: Send + Sync {
    /// Whether plugin `install`'s actions go to this handle rather than to a child of
    /// their own: true only for the plugin whose trigger stamped it.
    fn serves(&self, install: &str) -> bool;

    /// Calls `action` of plugin `install` with `args`, in written order, each named or
    /// positional. `action` is the plugin's own name for it, never a file's alias.
    ///
    /// # Errors
    ///
    /// Returns, as the message, a config fault the checker could not see, which fails the call
    /// site. A refusal or a broken wire is an [`ActionEnd`] that is not ok, not an `Err`.
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String>;

    /// Asks plugin `install` to set up the scope of its withable `withable` with `args`, as
    /// [`call`](Self::call) takes them.
    ///
    /// # Errors
    ///
    /// `Err` is the setup's failure, worded in full: `<install>.<withable>: <why>`, a refusal and a
    /// broken wire alike.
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

/// The value carried in the [`RunContext`]: a shared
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
    #[must_use]
    pub fn noop() -> Self {
        Self(Arc::new(NoActions))
    }

    /// A handle forwarding to `actions`.
    pub fn new(actions: Arc<dyn PluginActions>) -> Self {
        Self(actions)
    }

    /// Forwards [`PluginActions::serves`].
    #[must_use]
    pub fn serves(&self, install: &str) -> bool {
        self.0.serves(install)
    }

    /// Forwards [`PluginActions::call`].
    ///
    /// # Errors
    ///
    /// Returns what [`PluginActions::call`] returns.
    pub fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<ActionEnd, String> {
        self.0.call(install, action, args)
    }

    /// Forwards [`PluginActions::enter`].
    ///
    /// # Errors
    ///
    /// Returns what [`PluginActions::enter`] returns.
    pub fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
    ) -> Result<Box<dyn PluginScope>, String> {
        self.0.enter(install, withable, args)
    }
}

/// Plugin actions outside the service's own trigger child: each call or withable scope is
/// one child of the plugin, run under the calling context's sandbox, env, working dir and
/// process group. `Err` and [`ActionEnd`] split as for [`PluginActions::call`].
pub trait PluginCalls {
    /// Calls `action` of plugin `install` with `args`, in written order, from `ctx`.
    ///
    /// # Errors
    ///
    /// Returns, as the message, a config fault the checker could not see, as
    /// [`PluginActions::call`] does.
    fn call(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<ActionEnd, String>;

    /// Sets up the scope of withable `withable` of plugin `install` with `args`, from `ctx`,
    /// as [`PluginActions::enter`] does.
    ///
    /// # Errors
    ///
    /// Returns the setup's failure, worded in full, as [`PluginActions::enter`] does.
    fn enter(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        ctx: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String>;

    /// [`call`](Self::call) for a request a jailed body sent over its channel: `sent` is the
    /// context rebuilt from the frame, which the body wrote and so cannot be trusted, and
    /// `record` the daemon's own record of the scope the body runs in. An adapter that starts
    /// processes overrides this to run the call under `record`'s policy, narrowed by what
    /// `sent` asks for, never `sent`'s alone; the default has nothing to check and calls
    /// under `sent`, as a double that starts no process needs.
    ///
    /// # Errors
    ///
    /// As [`call`](Self::call), and a request the record does not allow, worded in full.
    fn call_jailed(
        &self,
        install: &str,
        action: &str,
        args: Vec<(Option<String>, Value)>,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<ActionEnd, String> {
        let _ = record;
        self.call(install, action, args, sent)
    }

    /// [`enter`](Self::enter) for a request a jailed body sent over its channel, as
    /// [`call_jailed`](Self::call_jailed) is for [`call`](Self::call): an adapter that starts
    /// processes overrides it, and the default enters under `sent`.
    ///
    /// # Errors
    ///
    /// As [`enter`](Self::enter), and a request the record does not allow, worded in full.
    fn enter_jailed(
        &self,
        install: &str,
        withable: &str,
        args: Vec<(Option<String>, Value)>,
        sent: &RunContext,
        record: &RunContext,
    ) -> Result<Box<dyn PluginScope>, String> {
        let _ = record;
        self.enter(install, withable, args, sent)
    }
}

/// The default [`PluginCalls`]: every call faults, naming the action, so an interpreter
/// built without the app's adapter never succeeds a call it could not have made.
#[derive(Debug)]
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

/// What a post-run hook's context carries for its `outcome` parameter. Cost and turns are
/// not among them: they live on the replies of the sends that spent them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

    /// An action's end, in each shape of what it made, and a post-run outcome come back
    /// equal from their JSON, unicode intact.
    #[test]
    fn an_action_end_and_a_post_run_round_trip_through_serde_json() {
        let mut item = Item::new("カード-7", "kanban:カード-7");
        item.plugin = "@acme/kanban".to_owned();
        item.handle = "Card".to_owned();
        let mut secrets = Secrets::default();
        secrets.add("pässwörd-🔑");
        let made = [
            Made::Nothing,
            Made::Handle(Some(item.clone())),
            Made::Handles(Some(vec![item, Item::new("b", "k-b")])),
            Made::Value(Some(Value::Str("Größe ✓".to_owned()))),
            Made::Value(None),
        ];
        for made in made {
            let end = ActionEnd {
                ok: false,
                error: "überlastet: später versuchen".to_owned(),
                made,
                duration: Duration::from_millis(1_250),
                secrets: secrets.clone(),
            };
            let text = serde_json::to_string(&end).unwrap();
            assert_eq!(serde_json::from_str::<ActionEnd>(&text).unwrap(), end);
        }
        let post = PostRun {
            ok: false,
            duration: Duration::new(3, 5_000),
            error: "échec: 失敗".to_owned(),
        };
        let text = serde_json::to_string(&post).unwrap();
        assert_eq!(serde_json::from_str::<PostRun>(&text).unwrap(), post);
    }
}
