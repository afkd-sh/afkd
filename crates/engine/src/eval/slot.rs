//! What a run passes its slot (lang-v2 §12.6, §13.8): the run, except to a hook run
//! before the run, which none exists for yet; then the trigger's payload; then after the
//! run the outcome, each the value its built-in or handle type
//! reads as. A struct is a map at run time, so each built-in is a [`Val::Map`] the
//! checker keeps apart from the others and from plain maps; a handle is a [`Val::Handle`],
//! which also knows the declared fields its plugin did not send.

use std::collections::BTreeMap;
use std::path::Path;

use crate::action::PostRun;
use crate::context::RunContext;
use crate::payload::{Item, Payload, WebhookRequest};

use super::value::{CallError, Handle, Val};

/// The arguments `ctx`'s run passes its slot, in the order a slot's parameters name
/// them: `run` when the slot is `passed_run`, the payload when the trigger stamped one,
/// the outcome when the run is over. A slot names every one, though a forced run may
/// pass no payload; the base `on_start proc()`/`on_stop proc()` name none.
pub(super) fn slot_args(ctx: &RunContext, passed_run: bool) -> Vec<Val> {
    let mut args = Vec::new();
    if passed_run {
        args.push(run(&ctx.scratch_dir));
    }
    args.extend(ctx.payload.as_ref().map(payload));
    args.extend(ctx.post_run.as_ref().map(outcome));
    args
}

/// A `core.Run`: its scratch dir, and its id, the dir's name — the same leaf
/// `@{run:name}` renders and `afkd runs` lists.
fn run(scratch_dir: &Path) -> Val {
    let id = scratch_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    record([
        ("id", Val::Str(id)),
        (
            "scratch_dir",
            Val::Str(scratch_dir.to_string_lossy().into_owned()),
        ),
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
        Payload::Item(Item {
            id,
            key,
            fields,
            plugin,
            handle,
        }) => Val::Handle(Box::new(Handle {
            id: id.clone(),
            key: key.clone(),
            fields: fields
                .iter()
                .map(|(name, value)| (name.clone(), value.as_ref().map(Val::from_value)))
                .collect(),
            plugin: plugin.clone(),
            noun: noun(handle),
        })),
    }
}

/// How a message names an item of handle type `name`: lowercased, each `_` a space, so
/// `Card` is `card` and `Pull_Request` is `pull request`.
fn noun(name: &str) -> String {
    name.to_lowercase().replace('_', " ")
}

/// A `core.Outcome`: its `error` a `core.Error` holding the run's fault, `nil` when the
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

/// A built-in value: a map of its fields, as a struct is at run time.
fn record<const N: usize>(fields: [(&str, Val); N]) -> Val {
    Val::Map(
        fields
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect::<BTreeMap<_, _>>(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_types_name_is_spelled_as_a_noun() {
        assert_eq!(noun("Card"), "card");
        assert_eq!(noun("Pull_Request"), "pull request");
        assert_eq!(noun("Item"), "item");
    }
}
