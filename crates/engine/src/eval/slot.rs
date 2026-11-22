//! What a run passes its slot (reference §10.3, §11.9, §13.3): the run, except to a hook run
//! before the run, which none exists for yet; then the values a plugin trigger's unit hands
//! its kind's slots; then the trigger's payload; then after the run the outcome, each the
//! value its built-in, plugin or handle type reads as. A struct is a map at run time, so
//! each built-in is a [`Val::Map`] the checker keeps apart from the others and from plain
//! maps; a handle is a [`Val::Handle`], which also knows the declared fields its plugin did
//! not send.

use crate::action::PostRun;
use crate::context::RunContext;
use crate::host::Host;
use crate::payload::{Item, Payload, WebhookRequest};

use super::value::{record, CallError, Handle, Val};

/// The arguments `ctx`'s run passes its slot, in the order a slot's parameters name
/// them: `run` when the slot is `passed_run`, the slot values a plugin trigger's unit
/// handed over, the payload when the trigger stamped one, the outcome when the run is over.
/// A slot names every one, though a forced run may pass no payload; the base
/// `on_start proc()`/`on_stop proc()` name none. `host` names the machine while it has
/// joined no organization.
pub(super) fn slot_args(ctx: &RunContext, passed_run: bool, host: &dyn Host) -> Vec<Val> {
    let mut args = Vec::new();
    if passed_run {
        args.push(run(ctx, host));
    }
    args.extend(ctx.slot_values.iter().map(Val::from_value));
    args.extend(ctx.payload.as_ref().map(payload));
    args.extend(ctx.post_run.as_ref().map(outcome));
    args
}

/// An `afkd.Run`: its scratch dir, and its id, the dir's name — the same leaf
/// `@{run:name}` renders and `afkd runs` lists; the machine it runs on, by its name in the
/// organization it joined or else its hostname; and its service as its run dir's segment, the
/// part `afkd trace` takes before the slash, with the copy's `AFKD_INSTANCE`, the copy's
/// string under `each` and its index under `n(N)`, "0" for a service that is not copied.
fn run(ctx: &RunContext, host: &dyn Host) -> Val {
    let scratch_dir = &ctx.scratch_dir;
    let id = scratch_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let service = ctx.service.as_deref().unwrap_or_default();
    let instance = ctx
        .extra_env
        .get(afkd_lang::ENV_INSTANCE)
        .cloned()
        .unwrap_or_else(|| "0".to_owned());
    record([
        ("id", Val::Str(id)),
        (
            "scratch_dir",
            Val::Str(scratch_dir.to_string_lossy().into_owned()),
        ),
        (
            "machine",
            Val::Str(ctx.report.machine().unwrap_or_else(|| host.hostname())),
        ),
        ("service", Val::Str(afkd_lang::name_segment(service))),
        ("instance", Val::Str(instance)),
    ])
}

/// The value a payload reads as: `changes` a list of paths, `request` an
/// `webhook.Request`, `item` the claimed unit's handle with the fields its plugin
/// sent, a script's `args` a list of strings.
fn payload(payload: &Payload) -> Val {
    match payload {
        Payload::Changes(paths) | Payload::Args(paths) => {
            Val::List(paths.iter().cloned().map(Val::Str).collect())
        }
        Payload::Request(WebhookRequest {
            method,
            path,
            body,
            headers,
        }) => record([
            ("method", Val::Str(method.clone())),
            ("path", Val::Str(path.clone())),
            ("body", Val::Str(body.clone())),
            (
                "headers",
                Val::Map(
                    headers
                        .iter()
                        .map(|(name, value)| (name.clone(), Val::Str(value.clone())))
                        .collect(),
                ),
            ),
        ]),
        Payload::Item(item) => handle(item),
    }
}

/// The handle `item` names, with the fields its plugin sent: a claimed unit's, and the one
/// a returning action made, alike.
pub(super) fn handle(item: &Item) -> Val {
    Val::Handle(Box::new(Handle {
        id: item.id.clone(),
        key: item.key.clone(),
        fields: item
            .fields
            .iter()
            .map(|(name, value)| (name.clone(), value.as_ref().map(Val::from_value)))
            .collect(),
        plugin: item.plugin.clone(),
        ty: item.handle.clone(),
    }))
}

/// An `afkd.Outcome`: its `error` an `afkd.Error` holding the run's fault, `nil` when the
/// run worked.
fn outcome(post_run: &PostRun) -> Val {
    let error = if post_run.ok {
        Val::Nil
    } else {
        Val::Error(Box::new(CallError::new(post_run.error.clone())))
    };
    record([
        ("duration", Val::Duration(super::ms(post_run.duration))),
        ("error", error),
    ])
}
