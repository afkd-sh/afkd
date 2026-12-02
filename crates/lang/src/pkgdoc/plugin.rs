//! A plugin's entries for `afkd doc`, read from its manifest's schema: its kinds, actions,
//! withables and the types it declares. A manifest has no doc text, so an entry has a
//! signature and what the schema holds of it, and no summary.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::{short_of, EntryDoc, PackageDoc};
use crate::consts::Value;
use crate::schema::{
    CallSchema, HandleSchema, KindSchema, ParamSchema, ParamType, PluginSchema, SlotSig,
    StructSchema, Timing, ValueType, HANDLE_CORE,
};
use crate::types::Type;

/// The package of each plugin of `schemas`, by install name, that declares something: a
/// plugin that declares nothing, a conf pack's, is left out, so the pack's own package is the
/// only one of its name.
#[must_use]
pub fn plugin_packages(schemas: &BTreeMap<String, PluginSchema>) -> Vec<PackageDoc> {
    schemas
        .iter()
        .filter(|(_, schema)| declares_something(schema))
        .map(|(install, schema)| {
            let leaf = short_of(install);
            let mut entries = Vec::new();
            for (name, kind) in &schema.triggers {
                entries.push(kind_entry("service", leaf, schema, name, kind, true));
            }
            for (name, kind) in &schema.workers {
                entries.push(kind_entry("agent", leaf, schema, name, kind, false));
            }
            for (name, call) in &schema.actions {
                entries.push(action_entry(leaf, name, call));
            }
            for (name, call) in &schema.withables {
                entries.push(withable_entry(leaf, name, call));
            }
            for (name, handle) in &schema.handles {
                entries.push(handle_entry(leaf, name, handle));
            }
            for (name, members) in &schema.enums {
                entries.push(enum_entry(leaf, name, &members.members));
            }
            for (name, structure) in &schema.structs {
                entries.push(struct_entry(leaf, name, structure));
            }
            PackageDoc {
                path: install.clone(),
                short: leaf.to_owned(),
                entries,
            }
        })
        .collect()
}

/// Whether `schema` declares a kind, a call or a type.
fn declares_something(schema: &PluginSchema) -> bool {
    !(schema.triggers.is_empty()
        && schema.workers.is_empty()
        && schema.actions.is_empty()
        && schema.withables.is_empty()
        && schema.handles.is_empty()
        && schema.enums.is_empty()
        && schema.structs.is_empty())
}

/// An entry that is its `signature` and `lines` under it, with no summary.
fn entry(name: &str, signature: String, lines: &str) -> EntryDoc {
    let full = if lines.is_empty() {
        signature.clone()
    } else {
        format!("{signature}\n\n{}", lines.trim_end())
    };
    EntryDoc {
        name: name.to_owned(),
        signature,
        summary: None,
        full,
    }
}

/// A type as a setting or a field writes it.
fn shown(ty: &ValueType) -> String {
    match ty {
        ValueType::Enum(words) => format!("enum {{ {} }}", words.join(", ")),
        ValueType::Or(base, _) => format!("{} or one of its words", shown(base)),
        ValueType::List(item) => format!("list[{}]", shown(item)),
        ValueType::Map(item, keys) => format!("map[{}, {}]", keys.key_type(), shown(item)),
        ValueType::Optional(item, _) => format!("{}?", shown(item)),
        ValueType::Instances => "instances".to_owned(),
        ValueType::Slot(_) => "proc".to_owned(),
        ValueType::Unread => "any".to_owned(),
        other => other.checked().to_string(),
    }
}

/// Whether a value of `ty` is written wide, `name: T = value`, in a signature: its type
/// cannot be told from its default's, as an enum word's or an optional's cannot.
fn is_wide(ty: &ValueType) -> bool {
    matches!(
        ty,
        ValueType::Enum(_)
            | ValueType::DeclaredEnum(_)
            | ValueType::Optional(..)
            | ValueType::Map(..)
    )
}

/// `value`, a default of a thing of type `ty`: a word of an enum bare, as a config writes it.
fn default_text(ty: &ValueType, value: &Value) -> String {
    match (ty, value) {
        (ValueType::Enum(_) | ValueType::DeclaredEnum(_), Value::Str(word)) => word.clone(),
        _ => value.to_string(),
    }
}

/// A parameter as a signature writes it, as the lexicon writes a std function's: `~` before a
/// named-only one, `name := value` for a default whose type is its value's, else
/// `name: T = value`, and `name: T` for one a call must pass.
fn param_text(param: &ParamSchema) -> String {
    let mark = if param.named_only { "~" } else { "" };
    let name = &param.name;
    let (ty, wide, value_type) = match &param.ty {
        ParamType::Value(ty) => (shown(ty), is_wide(ty), Some(ty)),
        ParamType::Handle(ty) | ParamType::Run(ty) => {
            (ty.to_string(), matches!(ty, Type::Optional(_)), None)
        }
    };
    match &param.default {
        None => format!("{mark}{name}: {ty}"),
        Some(value) => {
            let value = match value_type {
                Some(of) => default_text(of, value),
                None => value.to_string(),
            };
            if wide {
                format!("{mark}{name}: {ty} = {value}")
            } else {
                format!("{mark}{name} := {value}")
            }
        }
    }
}

/// The parameters of `call`, comma separated.
fn params_text(call: &CallSchema) -> String {
    let params: Vec<String> = call.params.iter().map(param_text).collect();
    params.join(", ")
}

/// `<leaf>.<name>(params) -> result[nil, <leaf>.Error]`, or the result of what it returns.
pub(crate) fn action_signature(leaf: &str, name: &str, call: &CallSchema) -> String {
    let returns = match &call.returns {
        Some(ParamType::Value(ty)) => shown(ty),
        Some(ParamType::Handle(ty) | ParamType::Run(ty)) => ty.to_string(),
        None => "nil".to_owned(),
    };
    format!(
        "{leaf}.{name}({}) -> result[{returns}, {leaf}.Error]",
        params_text(call)
    )
}

/// `with <leaf>.<name>(params)`.
pub(crate) fn withable_signature(leaf: &str, name: &str, call: &CallSchema) -> String {
    format!("with {leaf}.{name}({})", params_text(call))
}

/// The entry of action `name` of plugin `leaf`.
fn action_entry(leaf: &str, name: &str, call: &CallSchema) -> EntryDoc {
    entry(name, action_signature(leaf, name, call), "")
}

/// The entry of withable `name` of plugin `leaf`.
fn withable_entry(leaf: &str, name: &str, call: &CallSchema) -> EntryDoc {
    entry(name, withable_signature(leaf, name, call), "")
}

/// A setting of a kind: its name, type, and whether it is required or what it defaults to.
fn setting_line(key: &crate::schema::Key) -> String {
    let mut line = format!("  {}: {}", key.name, shown(&key.ty));
    if key.required {
        line.push_str(", required");
    }
    if let Some(value) = &key.default {
        let _ = write!(line, ", default {}", default_text(&key.ty, value));
    }
    if key.jitter {
        line.push_str(", takes a jitter range");
    }
    line
}

/// `service(<leaf>)`, `service(<leaf>.<kind>)`, or the same for an `agent`, its settings and
/// its slots: a trigger's `on_run` and each hook its settings declare.
fn kind_entry(
    role: &str,
    leaf: &str,
    schema: &PluginSchema,
    name: &str,
    kind: &KindSchema,
    trigger: bool,
) -> EntryDoc {
    let spelled = if schema.main.as_deref() == Some(name) {
        leaf.to_owned()
    } else {
        format!("{leaf}.{name}")
    };
    let mut lines = String::from("Settings:\n");
    let settings: Vec<&crate::schema::Key> = kind
        .settings
        .keys
        .iter()
        .filter(|key| !matches!(key.ty, ValueType::Slot(_)))
        .collect();
    if settings.is_empty() {
        lines.push_str("  none\n");
    }
    for key in settings {
        lines.push_str(&setting_line(key));
        lines.push('\n');
    }
    lines.push_str("\nSlots:\n");
    if trigger {
        let run = SlotSig::new(Timing::Run, kind.on_run.clone());
        let _ = writeln!(lines, "  on_run: {}", run.shown());
    }
    for key in &kind.settings.keys {
        if let ValueType::Slot(sig) = &key.ty {
            let _ = writeln!(lines, "  {}: {}", key.name, sig.shown());
        }
    }
    entry(name, format!("{role}({spelled})"), &lines)
}

/// `<leaf>.<Name> :: handle`, its fields: the two every handle has, then the plugin's.
fn handle_entry(leaf: &str, name: &str, handle: &HandleSchema) -> EntryDoc {
    let mut lines = String::from("Fields:\n");
    for core in HANDLE_CORE {
        let _ = writeln!(lines, "  {core}: str");
    }
    for (field, ty) in &handle.fields {
        let _ = writeln!(lines, "  {field}: {}", shown(ty));
    }
    entry(name, format!("{leaf}.{name} :: handle"), &lines)
}

/// `<leaf>.<Name> :: enum`, its members.
fn enum_entry(leaf: &str, name: &str, members: &[String]) -> EntryDoc {
    let mut lines = String::from("Members:\n");
    for member in members {
        let _ = writeln!(lines, "  {member}");
    }
    entry(name, format!("{leaf}.{name} :: enum"), &lines)
}

/// `<leaf>.<Name> :: struct`, its fields with their defaults.
fn struct_entry(leaf: &str, name: &str, structure: &StructSchema) -> EntryDoc {
    let mut lines = String::from("Fields:\n");
    for field in &structure.fields {
        let _ = write!(lines, "  {}: {}", field.name, shown(&field.ty));
        if let Some(value) = &field.default {
            let _ = write!(lines, " = {}", default_text(&field.ty, value));
        }
        if field.secret {
            lines.push_str(" (a secret)");
        }
        lines.push('\n');
    }
    entry(name, format!("{leaf}.{name} :: struct"), &lines)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::schema::{plugin_enum, Key, Schema, SlotParam, StructField};

    fn param(name: &str, ty: ParamType) -> ParamSchema {
        ParamSchema {
            name: name.to_owned(),
            ty,
            named_only: false,
            required: true,
            default: None,
        }
    }

    fn inbox() -> PluginSchema {
        let note = CallSchema {
            params: vec![
                param("text", ParamType::Value(ValueType::string())),
                ParamSchema {
                    named_only: true,
                    required: false,
                    default: Some(Value::Str("Top".to_owned())),
                    ..param("at", ParamType::Value(ValueType::words(&["Top", "Bottom"])))
                },
                ParamSchema {
                    required: false,
                    default: Some(Value::Str("me".to_owned())),
                    ..param("who", ParamType::Value(ValueType::string()))
                },
            ],
            returns: None,
        };
        let lookup = CallSchema {
            params: vec![param("id", ParamType::Value(ValueType::string()))],
            returns: Some(ParamType::Handle(Type::Handle {
                install: "@local/inbox".to_owned(),
                name: "Card".to_owned(),
            })),
        };
        let with_lock = CallSchema {
            params: vec![ParamSchema {
                named_only: true,
                required: false,
                default: Some(Value::Bool(false)),
                ..param("shared", ParamType::Value(ValueType::Bool))
            }],
            returns: None,
        };
        let run = || SlotParam::new("run", Type::Run);
        let card = KindSchema {
            settings: Schema::new(vec![
                Key::new("board", ValueType::string()).required(),
                Key::new("min_age", ValueType::Duration),
                Key::new(
                    "on_done",
                    ValueType::Slot(SlotSig::new(Timing::PostRun, vec![run()])),
                ),
            ]),
            on_run: vec![run()],
            ..KindSchema::default()
        };
        PluginSchema {
            main: Some("card".to_owned()),
            triggers: BTreeMap::from([("card".to_owned(), card)]),
            actions: BTreeMap::from([("note".to_owned(), note), ("lookup".to_owned(), lookup)]),
            withables: BTreeMap::from([("lock".to_owned(), with_lock)]),
            handles: BTreeMap::from([(
                "Card".to_owned(),
                HandleSchema {
                    fields: BTreeMap::from([("title".to_owned(), ValueType::string())]),
                },
            )]),
            enums: BTreeMap::from([(
                "Priority".to_owned(),
                plugin_enum(
                    "@local/inbox",
                    "Priority",
                    vec!["Low".to_owned(), "High".to_owned()],
                ),
            )]),
            structs: BTreeMap::from([(
                "Workspace".to_owned(),
                Arc::new(StructSchema {
                    install: "@local/inbox".to_owned(),
                    name: "Workspace".to_owned(),
                    fields: vec![
                        StructField {
                            name: "api_key".to_owned(),
                            ty: ValueType::string(),
                            default: None,
                            secret: true,
                        },
                        StructField {
                            name: "retries".to_owned(),
                            ty: ValueType::Int {
                                min: 0,
                                max: i64::MAX,
                            },
                            default: Some(Value::Int(3)),
                            secret: false,
                        },
                    ],
                }),
            )]),
            ..PluginSchema::default()
        }
    }

    #[test]
    fn a_plugin_s_entries_are_its_kinds_calls_and_types_each_in_name_order() {
        let schemas = BTreeMap::from([
            ("@local/inbox".to_owned(), inbox()),
            ("@local/pack".to_owned(), PluginSchema::default()),
        ]);
        let packages = plugin_packages(&schemas);
        assert_eq!(
            packages.len(),
            1,
            "a plugin that declares nothing is skipped"
        );
        let package = &packages[0];
        assert_eq!(
            (package.path.as_str(), package.short.as_str()),
            ("@local/inbox", "inbox")
        );
        let signatures: Vec<&str> = package
            .entries
            .iter()
            .map(|e| e.signature.as_str())
            .collect();
        assert_eq!(
            signatures,
            [
                "service(inbox)",
                "inbox.lookup(id: str) -> result[inbox.Card, inbox.Error]",
                "inbox.note(text: str, ~at: enum { Top, Bottom } = Top, who := \"me\") -> result[nil, inbox.Error]",
                "with inbox.lock(~shared := false)",
                "inbox.Card :: handle",
                "inbox.Priority :: enum",
                "inbox.Workspace :: struct",
            ]
        );
        assert!(package.entries.iter().all(|e| e.summary.is_none()));
        let names: Vec<&str> = package.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "card",
                "lookup",
                "note",
                "lock",
                "Card",
                "Priority",
                "Workspace"
            ]
        );
    }

    #[test]
    fn an_entry_s_full_text_is_its_signature_then_what_the_schema_holds() {
        let packages = plugin_packages(&BTreeMap::from([("@local/inbox".to_owned(), inbox())]));
        let full = |name: &str| {
            packages[0]
                .entries
                .iter()
                .find(|e| e.name == name)
                .map(|e| e.full.clone())
                .expect("an entry")
        };
        assert_eq!(
            full("card"),
            "service(inbox)\n\nSettings:\n  board: str, required\n  min_age: duration\n\n\
             Slots:\n  on_run: (run: afkd.Run)\n  on_done: (run: afkd.Run)"
        );
        assert_eq!(
            full("Card"),
            "inbox.Card :: handle\n\nFields:\n  id: str\n  key: str\n  title: str"
        );
        assert_eq!(
            full("Priority"),
            "inbox.Priority :: enum\n\nMembers:\n  Low\n  High"
        );
        assert_eq!(
            full("Workspace"),
            "inbox.Workspace :: struct\n\nFields:\n  api_key: str (a secret)\n  retries: int = 3"
        );
        assert_eq!(full("lock"), "with inbox.lock(~shared := false)");
    }
}
